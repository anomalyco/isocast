//! Crash-safe recording (PLAN G.3b, GitHub #3): Isocast's own encoders
//! feeding a fragmented QuickTime/MP4 file that is playable up to its last
//! fragment at every moment, committed on demand (a pause) and finished
//! into an ordinary movie at Stop or, after a crash, at the next launch.
//!
//! On by default: `ISOCAST_CRASH_SAFE=0` temporarily selects the legacy
//! writer for every file of a recording. `ISOCAST_CRASH_SAFE_INTERVAL_MS` (default 500) is
//! the fragment length in media time, the crash-loss bound while recording;
//! `ISOCAST_CRASH_SAFE_FSYNC_SECONDS` (default 0: full flush only on commit
//! and Stop) also runs `F_FULLFSYNC` (`sync_data`) at that cadence, checked
//! whenever a fragment is written. Between full flushes, a periodic
//! `F_BARRIERFSYNC` ordering barrier (every 3 s, falling back to `sync_data`
//! only when unsupported) orders fragments without flushing the whole drive
//! cache.
//!
//! Timing: a picture lasts until the next one. The newest encoded picture
//! is held back until its successor arrives (or a commit/finish releases it
//! with its nominal duration), so every fragment's `trun` carries true
//! durations and a gap where frames were dropped stays in the file, in the
//! fragments and in the finished table alike.

mod encoder;
pub mod mp4;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use isocast_engine::{
    AudioEncoder, FileWriter, Finished, Kept, LiveAudioSpec, RepairedFile, SAMPLE_RATE, Time,
    WriterSpec,
};
use isocast_mux::file::kept::Keeper;
use isocast_protocol::Codec;
use objc2::rc::autoreleasepool;

use self::encoder::{SampleFormat, VideoSession};
use self::mp4::{AAC_PRIMING, FragmentTrack, MOVIE_TIMESCALE, Track, TrackKind};
use crate::PixelBuffer;
use crate::stream::AacEncoder;
use crate::writer::{
    EncoderPressure, PENDING_ISO, PENDING_VIDEO, PRIORITY_OUTPUTS, PRIORITY_PRESSURE,
    cancel_encoder_start, claim_encoder_start, encoder_start_rank, request_encoder_start,
    update_encoder_pressure,
};

/// Frames submitted to the encoder at once.
const MAX_IN_FLIGHT: u64 = 8;
/// Bound how long queued inputs may remain stalled during Stop.
const FINISH_WAIT: Duration = Duration::from_secs(10);
/// A fragment is written when it holds this much, whatever its length
/// (ProRes at 4K60 fills it in a fraction of a second).
const FRAGMENT_BYTES: usize = 24 << 20;
/// Samples in one AAC packet.
const AAC_FRAME: u64 = 1024;
/// Keep the reusable fragment buffer up to this capacity across flushes so
/// steady 24 MiB ProRes fragments do not reallocate, while shrinking spikes.
const FRAGMENT_RETAIN_BYTES: usize = FRAGMENT_BYTES + (8 << 20);
/// Keep each audio track's reusable pending byte buffer up to this capacity.
const AUDIO_RETAIN_BYTES: usize = 256 << 10;
/// How long a commit waits for the encoder to take the pictures still
/// queued for it before it gives up on them (they stay queued).
const COMMIT_DRAIN: Duration = Duration::from_secs(2);
/// Bound `complete_frames` during a commit (pause/split): generous enough for
/// a busy software/VM encoder, bounded against a hung `VTEncoderXPCService`.
const COMMIT_COMPLETE_WAIT: Duration = Duration::from_secs(5);
/// Cadence for periodic `F_BARRIERFSYNC` ordering barriers between fragments.
const BARRIER_INTERVAL: Duration = Duration::from_secs(3);
/// Maximum transient VideoToolbox session reopens per [`VIDEO_REOPEN_WINDOW`]
/// (and consecutively without producing an encoded picture).
const MAX_VIDEO_REOPENS: usize = 3;
/// Rolling window bounding transient VideoToolbox session reopens.
const VIDEO_REOPEN_WINDOW: Duration = Duration::from_secs(60);

/// Whether recordings use this writer (`ISOCAST_CRASH_SAFE`).
pub fn enabled() -> bool {
    std::env::var("ISOCAST_CRASH_SAFE")
        .map(|v| !matches!(v.trim(), "0" | "false" | "no" | "off"))
        .unwrap_or(true)
}

#[derive(Clone, Copy, Debug)]
struct Config {
    interval: Duration,
    fsync_every: Option<Duration>,
}

impl Config {
    fn from_env() -> Self {
        let number = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite())
        };
        Self {
            interval: Duration::from_millis(
                number("ISOCAST_CRASH_SAFE_INTERVAL_MS")
                    .map_or(500, |ms| ms.clamp(50.0, 10_000.0) as u64),
            ),
            fsync_every: number("ISOCAST_CRASH_SAFE_FSYNC_SECONDS")
                .filter(|s| *s > 0.0)
                .map(|s| Duration::from_secs_f64(s.min(86_400.0))),
        }
    }
}

/// One AAC track: its encoder and what it has produced.
struct AudioTrack {
    encoder: AacEncoder,
    channels: usize,
    /// Sample frames fed to the encoder so far.
    fed: u64,
    /// Packets written to the file so far.
    written_packets: u64,
    /// Encoded packet descriptions `(size, time, duration, sync)` waiting for
    /// the next fragment, reused across flushes.
    pending_samples: Vec<(u32, u64, u32, bool)>,
    /// Encoded packet bytes matching `pending_samples`, reused across flushes.
    pending_data: Vec<u8>,
}

impl AudioTrack {
    fn push_packet(&mut self, packet: &[u8]) {
        let index = self.written_packets + self.pending_samples.len() as u64;
        self.pending_samples.push((
            packet.len() as u32,
            index * AAC_FRAME,
            AAC_FRAME as u32,
            true,
        ));
        self.pending_data.extend_from_slice(packet);
    }

    fn clear_pending(&mut self) {
        self.written_packets += self.pending_samples.len() as u64;
        self.pending_samples.clear();
        self.pending_data.clear();
        if self.pending_data.capacity() > AUDIO_RETAIN_BYTES {
            self.pending_data.shrink_to(AUDIO_RETAIN_BYTES);
        }
    }
}

/// Samples waiting for the next fragment. `video_data[..video_len]` holds the
/// bytes for `video`; any trailing bytes `video_data[video_len..]` belong to
/// `CrashSafeWriter::held` so each `CMBlockBuffer` is copied once and
/// released immediately.
#[derive(Default)]
struct Fragment {
    /// (size, time, duration, sync), in order.
    video: Vec<(u32, u64, u32, bool)>,
    video_data: Vec<u8>,
    video_len: usize,
    bytes: usize,
}

impl Fragment {
    fn clear_written(&mut self) {
        self.video.clear();
        self.video_data.drain(..self.video_len);
        self.video_len = 0;
        if self.video_data.capacity() > FRAGMENT_RETAIN_BYTES {
            self.video_data
                .shrink_to(FRAGMENT_BYTES.max(self.video_data.len()));
        }
        self.bytes = 0;
    }
}

/// The newest encoded picture, whose duration is known only once the next
/// one arrives. Its bytes sit at `fragment.video_data[fragment.video_len..]`.
struct Held {
    size: u32,
    time: u64,
    sync: bool,
}

/// One .mov or .mp4 file written by Isocast's own encoders and muxer.
pub struct CrashSafeWriter {
    file: Option<mp4::Writer>,
    video: VideoSession,
    audio: Vec<AudioTrack>,
    path: PathBuf,
    keeper: Keeper,
    spec: WriterSpec,
    config: Config,
    /// Video media timescale; frame times are exact multiples of it.
    timescale: i32,
    frame_ticks: u32,
    start: Option<Time>,
    pending_video: VecDeque<(PixelBuffer, i64)>,
    /// A tail repeat preserves audio if the final video slots were refused.
    last_video: Option<(PixelBuffer, i64)>,
    priority: Option<EncoderPressure>,
    /// A native video submission exceeded its frame budget. Keep this
    /// pressure through audio-only drains until the next video submission.
    submission_stalled: bool,
    fragment: Fragment,
    held: Option<Held>,
    format: Option<SampleFormat>,
    /// End of the last video sample written to the file, in ticks.
    committed_video: Option<u64>,
    /// Decode time of the newest encoded video sample.
    newest_video: Option<u64>,
    last_sync: Instant,
    last_barrier: Instant,
    fragments: u64,
    failed: Option<String>,
    /// Set when an orphan header-only file was already unlinked on finish.
    removed_empty: bool,
    /// Encoder-side drops (null or FrameDropped callbacks, plus frames lost
    /// when a dead session was reopened) already reported through `lost_frames`.
    reported_drops: u64,
    /// Drops accumulated from retired `VideoSession`s and skipped non-sync
    /// frames after a reopen.
    prior_drops: u64,
    /// Frames accepted by `VideoSession::encode` across all sessions for this file.
    submitted_frames: u64,
    /// Timestamps of transient encoder session reopens in the current window.
    reopens: VecDeque<Instant>,
    /// Consecutive reopens since the last collected encoded picture.
    reopens_without_output: usize,
    /// After a reopen, discard any non-sync picture until a keyframe arrives.
    awaiting_sync: bool,
    /// After a reopen, confirm the new session's `SampleFormat` matches the
    /// file's existing `stsd` before accepting its first picture.
    verify_format: bool,
    /// The first picture places this session on a hardware encoder. Use
    /// the same start gate as AVAssetWriter and the shared stream encoder.
    encoding: bool,
    start_ticket: Option<u64>,
    /// Do not refuse the pictures queued while waiting for the start gate.
    backlog: bool,
    /// The initial keyframe can return well before the following pictures.
    /// Keep the startup queue until a second encoded picture has returned.
    encoded_frames: u64,
}

// SAFETY: the VideoToolbox session and AudioConverters are used by one
// thread at a time; the file is a plain descriptor.
unsafe impl Send for CrashSafeWriter {}

impl Drop for CrashSafeWriter {
    fn drop(&mut self) {
        if !self.encoding
            && let Some(ticket) = self.start_ticket
        {
            cancel_encoder_start(ticket);
        }
    }
}

impl CrashSafeWriter {
    pub fn create(spec: &WriterSpec) -> Result<Self> {
        autoreleasepool(|_| Self::make(spec))
    }

    fn make(spec: &WriterSpec) -> Result<Self> {
        if let Some(problem) = spec.video.encoder.codec.container_problem(spec.container) {
            bail!("encoder.container: {problem}");
        }
        let timescale = crate::writer::video_timescale(spec.video.fps);
        let video = VideoSession::new(&spec.video, timescale)?;
        let mut audio = Vec::new();
        for track in &spec.audio {
            let channels = track.channels.clamp(1, 2);
            let encoder = AacEncoder::new(&LiveAudioSpec {
                channels,
                bitrate_kbps: 128 * channels,
            })?;
            // Recovery has no encoder to ask, so the priming the edit lists
            // and fragment timing assume must be the one this encoder has.
            if u64::from(encoder.delay()) != AAC_PRIMING {
                bail!(
                    "the AAC encoder primes with {} samples, not the {AAC_PRIMING} crash-safe \
                     files assume",
                    encoder.delay()
                );
            }
            audio.push(AudioTrack {
                encoder,
                channels: channels as usize,
                fed: 0,
                written_packets: 0,
                pending_samples: Vec::new(),
                pending_data: Vec::new(),
            });
        }
        let file = mp4::Writer::create(&spec.path, spec.container, spec.created)?;
        Ok(Self {
            file: Some(file),
            video,
            audio,
            path: spec.path.clone(),
            keeper: Keeper::new(&spec.path),
            spec: spec.clone(),
            config: Config::from_env(),
            timescale,
            frame_ticks: (timescale as u32) / spec.video.fps,
            start: None,
            pending_video: VecDeque::new(),
            last_video: None,
            priority: None,
            submission_stalled: false,
            fragment: Fragment::default(),
            held: None,
            format: None,
            committed_video: None,
            newest_video: None,
            last_sync: Instant::now(),
            last_barrier: Instant::now(),
            fragments: 0,
            failed: None,
            removed_empty: false,
            reported_drops: 0,
            prior_drops: 0,
            submitted_frames: 0,
            reopens: VecDeque::new(),
            reopens_without_output: 0,
            awaiting_sync: false,
            verify_format: false,
            encoding: false,
            start_ticket: None,
            backlog: false,
            encoded_frames: 0,
        })
    }

    fn ticks(&self, at: Time, timescale: u32) -> i64 {
        let start = self.start.expect("started");
        at.ticks_since(start, timescale)
    }

    fn is_h26x(&self) -> bool {
        matches!(self.spec.video.encoder.codec, Codec::H264 | Codec::Hevc)
    }

    /// Hardware ProRes runs on its own dedicated media engine and must not
    /// publish or yield to H.264/HEVC `EncoderPressure`. Software ProRes (and
    /// a session whose backend is not yet known) stays protected.
    fn shares_pressure(&self) -> bool {
        self.is_h26x() || self.video.hardware_accelerated() != Some(true)
    }

    fn append_frame(&mut self, frame: &PixelBuffer, pts: Time) -> Result<bool> {
        let h26x = self.is_h26x();
        if self.last_video.is_some()
            && self.priority.as_mut().is_some_and(|p| {
                if h26x {
                    !p.admit()
                } else {
                    !p.admit_governor()
                }
            })
        {
            self.drain_ready(false, false)?;
            if self.pending_video.len() <= 2 && self.video.in_flight() <= 2 {
                self.clear_pressure();
            }
            return Ok(false);
        }
        let shares = self.shares_pressure();
        let limit = if shares
            && self.encoding
            && !self.backlog
            && self.priority.is_none()
            && PRIORITY_OUTPUTS.load(Ordering::Relaxed) > 0
        {
            PENDING_ISO
        } else {
            PENDING_VIDEO
        };
        // The engine admits ISO frames by the ISO share before drawing
        // them (#29). Pressure that rose since then still pauses them.
        if shares
            && self.priority.is_none()
            && self.last_video.is_some()
            && PRIORITY_PRESSURE.load(Ordering::Relaxed) > 0
        {
            self.drain_ready(false, false)?;
            return Ok(false);
        }
        if self.pending_video.len() >= limit {
            self.drain_ready(false, false)?;
            if self.pending_video.len() >= limit {
                return Ok(false);
            }
        }
        let time = self.ticks(pts, self.timescale as u32);
        let Some(frame) = frame.retain(isocast_engine::FrameUse::Recording) else {
            self.drain_ready(false, false)?;
            return Ok(false);
        };
        self.pending_video.push_back((frame.clone(), time));
        self.last_video = Some((frame, time));
        self.drain_ready(false, true)?;
        Ok(true)
    }

    fn append_samples(&mut self, track: usize, samples: &[f32], _pts: Time) -> Result<bool> {
        let audio = &mut self.audio[track];
        let packets = audio.encoder.encode(samples)?;
        audio.fed += (samples.len() / audio.channels) as u64;
        for packet in packets {
            self.fragment.bytes += packet.len();
            audio.push_packet(&packet);
        }
        self.drain_ready(false, false)?;
        Ok(true)
    }

    fn may_start(&mut self) -> bool {
        if !self.is_h26x() {
            return true;
        }
        let ticket = *self.start_ticket.get_or_insert_with(|| {
            request_encoder_start(encoder_start_rank(
                self.priority.as_ref().map(|p| p.canvas),
                self.spec.video.width,
                self.spec.video.height,
            ))
        });
        claim_encoder_start(ticket)
    }

    /// Feed the encoder what it can take, collect what it has produced, and
    /// write a fragment when one is due. A commit/finalization must drain
    /// accepted pictures even while another protected output is stalled.
    /// `video_fed` is true only when `append_frame` just accepted a picture.
    fn drain_ready(&mut self, force_video: bool, video_fed: bool) -> Result<()> {
        if let Some(failed) = &self.failed {
            bail!("the file writer failed: {failed}");
        }
        let h26x = self.is_h26x();
        let mut shares = self.shares_pressure();
        let mut submitted_any = false;
        while !self.pending_video.is_empty()
            && self.video.in_flight() < MAX_IN_FLIGHT
            // Admission also applies to pictures queued for startup. Feeding
            // that backlog under pressure can block an ISO's audio for >500 ms.
            // Keep the accepted pictures; audio and encoded output still drain.
            && (force_video
                || self.priority.as_ref().map_or_else(
                    || !shares || PRIORITY_PRESSURE.load(Ordering::Relaxed) == 0,
                    |p| !h26x || !p.held(),
                ))
            && (self.encoding || self.may_start())
        {
            // The first picture initializes the native session even with
            // spare capacity; as with the stream encoder, don't time it.
            let submitted = (shares && self.encoding && self.priority.is_some()).then(Instant::now);
            if !self.encoding {
                self.encoding = true;
                self.backlog = true;
            }
            let (frame, time) = self.pending_video.pop_front().expect("not empty");
            if self.priority.is_none() && self.encoded_frames >= 2 {
                crate::frames::stall_consumer("iso");
            }
            if let Err(err) = self.video.encode(&frame, time) {
                if let Some(status) = encoder::recoverable_status(&err) {
                    self.reopen_video(status, err, Some((frame, time)))?;
                    shares = self.shares_pressure();
                    continue;
                }
                let (encoded, _) = self.video.drain();
                let _ = self.collect(encoded);
                return Err(err);
            }
            self.submitted_frames = self.submitted_frames.saturating_add(1);
            submitted_any = true;
            if let Some(submitted) = submitted {
                // VideoToolbox can block before MAX_IN_FLIGHT is reached.
                // Our pending queue stays empty while the upstream mixed A/V
                // channel fills, losing audio as well as program pictures.
                self.submission_stalled =
                    submitted.elapsed() >= Duration::from_secs(1) / self.spec.video.fps;
            }
        }
        // Waiting for placement is not encoder pressure (#41). Only refresh
        // `last_feed` on an actual submission or an accepted non-held frame;
        // do not clear `submission_stalled` on audio drains (poll_device
        // clears it once stale and drained).
        if shares
            && self.encoding
            && let Some(priority) = &mut self.priority
        {
            let fed_video = submitted_any || (video_fed && (!h26x || !priority.held()));
            let stalled = self.submission_stalled || self.pending_video.len() > 2;
            update_encoder_pressure(priority, fed_video, stalled);
        }
        let (encoded, encode_err) = self.video.drain();
        // If re-probing after frame 1 just revealed hardware ProRes, release
        // any H.26x pressure published while its backend was still unknown.
        if shares && !self.shares_pressure() {
            self.clear_pressure();
        }
        let collect_res = self.collect(encoded);
        if let Some(err) = encode_err {
            if let Some(status) = encoder::recoverable_status(&err) {
                collect_res?;
                self.reopen_video(status, err, None)?;
            } else {
                let _ = self.flush(false);
                return Err(err);
            }
        } else {
            collect_res?;
        }
        // The first keyframe alone does not mean startup has drained: on
        // M4 a session can hold eight following pictures for ~200 ms. Do
        // not turn that startup latency into ISO refusals at the four-frame
        // steady-state limit. The normal 32-picture bound still applies.
        if self.backlog && self.encoded_frames >= 2 && self.pending_video.len() < PENDING_ISO {
            self.backlog = false;
        }
        if self.fragment_due() {
            self.flush(!force_video)?;
        }
        Ok(())
    }

    /// Take the encoder's output: each picture goes into the fragment once
    /// the next one says how long it lasted; the newest waits in `held` with
    /// its bytes already copied into `fragment.video_data` so the
    /// `CMBlockBuffer` is released at once.
    fn collect(&mut self, encoded: Vec<encoder::Encoded>) -> Result<()> {
        for sample in encoded {
            if self.awaiting_sync && !sample.sync {
                self.prior_drops = self.prior_drops.saturating_add(1);
                if self.is_h26x() {
                    self.video.force_next_keyframe();
                }
                continue;
            }
            if self.format.is_none() || self.encoded_frames == 0 {
                self.format = Some(encoder::sample_format(&sample.format)?);
                self.verify_format = false;
            } else if self.verify_format {
                let next = match encoder::sample_format(&sample.format) {
                    Ok(next) => next,
                    Err(err) => {
                        self.abort_and_seal(&err);
                        return Err(err);
                    }
                };
                if self.format.as_ref() != Some(&next) {
                    let err = anyhow::anyhow!(
                        "{}: the reopened recording encoder changed its sample format (stsd); \
                         stopping to keep earlier fragments intact",
                        self.path.display()
                    );
                    self.abort_and_seal(&err);
                    return Err(err);
                }
                self.verify_format = false;
            }
            let size = u32::try_from(sample.data.byte_len())
                .context("encoded video frame exceeds 4 GiB")?;
            let time = sample.time.max(0) as u64;
            if let Some(held) = self.held.take() {
                let duration = if time > held.time {
                    (time - held.time).min(u64::from(u32::MAX)) as u32
                } else {
                    self.frame_ticks
                };
                self.push_video(held, duration);
            }
            sample.data.append_to(&mut self.fragment.video_data)?;
            self.encoded_frames += 1;
            self.awaiting_sync = false;
            self.reopens_without_output = 0;
            self.held = Some(Held {
                size,
                time,
                sync: sample.sync,
            });
            self.newest_video = Some(time);
        }
        Ok(())
    }

    fn push_video(&mut self, held: Held, duration: u32) {
        let len = held.size as usize;
        self.fragment.video_len += len;
        self.fragment.bytes += len;
        self.fragment
            .video
            .push((held.size, held.time, duration, held.sync));
    }

    /// Put the held picture into the fragment with its nominal duration:
    /// at a commit the cut is on the frame grid (and the picture after a
    /// resume continues exactly there), at the finish the tail is padded.
    fn release_held(&mut self) {
        if let Some(held) = self.held.take() {
            self.push_video(held, self.frame_ticks);
        }
    }

    fn fragment_due(&self) -> bool {
        if self.format.is_none() {
            return false;
        }
        // The first fragment goes out as soon as it has a picture (which
        // takes the second picture's arrival to fix the first one's
        // duration): a take is on disk from its second frame, not its
        // first interval, and even its first picture carries true timing.
        if (self.fragments == 0 && !self.fragment.video.is_empty())
            || self.fragment.bytes >= FRAGMENT_BYTES
        {
            return true;
        }
        let interval = self.config.interval.as_secs_f64();
        if let (Some((_, first, ..)), Some(newest)) =
            (self.fragment.video.first(), self.newest_video)
            && newest.saturating_sub(*first) as f64 / f64::from(self.timescale) >= interval
        {
            return true;
        }
        self.audio.iter().any(|a| {
            a.pending_samples.len() as f64 * AAC_FRAME as f64 / f64::from(SAMPLE_RATE) >= interval
        })
    }

    /// Write the samples held so far as one fragment.
    fn flush(&mut self, periodic_sync: bool) -> Result<()> {
        let Some(format) = &self.format else {
            return Ok(());
        };
        if self.fragment.video.is_empty() && self.audio.iter().all(|a| a.pending_samples.is_empty())
        {
            return Ok(());
        }
        debug_assert_eq!(
            self.fragment.video_data.len(),
            self.fragment.video_len + self.held.as_ref().map_or(0, |h| h.size as usize)
        );
        let file = self.file.as_mut().context("the file is finished")?;
        if !file.has_tracks() {
            let name = match self.spec.video.encoder.codec {
                Codec::H264 => "H.264",
                Codec::Hevc => "HEVC",
                Codec::Prores422Proxy => "Apple ProRes 422 Proxy",
                Codec::Prores422Lt => "Apple ProRes 422 LT",
                Codec::Prores422 => "Apple ProRes 422",
                Codec::Prores422Hq => "Apple ProRes 422 HQ",
                Codec::Prores4444 => "Apple ProRes 4444",
            };
            let mut tracks = vec![Track {
                kind: TrackKind::Video {
                    width: format.width,
                    height: format.height,
                },
                timescale: self.timescale as u32,
                sample_entry: mp4::video_sample_entry(
                    format.fourcc,
                    format.width,
                    format.height,
                    format.depth,
                    name,
                    &format.atoms,
                ),
                skip: 0,
            }];
            for audio in &self.audio {
                tracks.push(Track {
                    kind: TrackKind::Audio {
                        channels: audio.channels as u16,
                        sample_rate: SAMPLE_RATE,
                    },
                    timescale: SAMPLE_RATE,
                    sample_entry: mp4::aac_sample_entry(
                        self.spec.container,
                        audio.channels as u16,
                        SAMPLE_RATE,
                    ),
                    skip: AAC_PRIMING,
                });
            }
            file.set_tracks(tracks);
        }
        let shift = if self.audio.is_empty() {
            0
        } else {
            mp4::video_shift(self.timescale as u32)
        };
        let mut tracks = Vec::with_capacity(1 + self.audio.len());
        tracks.push(FragmentTrack {
            samples: &self.fragment.video,
            data: &self.fragment.video_data[..self.fragment.video_len],
        });
        for audio in &self.audio {
            tracks.push(FragmentTrack {
                samples: &audio.pending_samples,
                data: &audio.pending_data,
            });
        }
        let written = file.write_fragment(&tracks, shift);
        if let Err(err) = written {
            self.failed = Some(format!("{err:#}"));
            return Err(err)
                .with_context(|| format!("could not write a fragment of {}", self.path.display()));
        }
        if let Some((_, time, duration, _)) = self.fragment.video.last() {
            self.committed_video = Some(time.saturating_add(u64::from(*duration)));
        }
        for audio in &mut self.audio {
            audio.clear_pending();
        }
        self.fragment.clear_written();
        self.fragments += 1;
        if periodic_sync {
            if let Some(every) = self.config.fsync_every
                && self.last_sync.elapsed() >= every
            {
                if let Err(err) = file.sync() {
                    self.failed = Some(format!("{err:#}"));
                    return Err(err);
                }
                let now = Instant::now();
                self.last_sync = now;
                self.last_barrier = now;
            } else if self.last_barrier.elapsed() >= BARRIER_INTERVAL {
                if let Err(err) = file.barrier_sync() {
                    self.failed = Some(format!("{err:#}"));
                    return Err(err);
                }
                self.last_barrier = Instant::now();
            }
        }
        Ok(())
    }

    /// How much of the file's timeline is on disk: the shortest track.
    fn committed_duration(&self) -> Option<Duration> {
        self.start?;
        let video = self
            .committed_video
            .map_or(0.0, |end| end as f64 / f64::from(self.timescale));
        let audio = self
            .audio
            .iter()
            .map(|a| {
                (a.written_packets * AAC_FRAME).saturating_sub(AAC_PRIMING) as f64
                    / f64::from(SAMPLE_RATE)
            })
            .fold(f64::INFINITY, f64::min);
        Some(Duration::from_secs_f64(video.min(audio).max(0.0)))
    }

    /// Abort the current encoder session, flush any already-collected valid
    /// media (including `held`) when the disk is healthy, and latch `failed`
    /// so later `pad_to`/`finish` calls repair from the intact fragments
    /// instead of appending incompatible or post-failure samples.
    fn abort_and_seal(&mut self, err: &anyhow::Error) {
        self.clear_pressure();
        if !self.encoding
            && let Some(ticket) = self.start_ticket.take()
        {
            cancel_encoder_start(ticket);
        }
        self.video.abort();
        self.pending_video.clear();
        if self.failed.is_none() && self.file.is_some() {
            self.release_held();
            let _ = self.flush(false);
        }
        if self.failed.is_none() {
            self.failed = Some(format!("{err:#}"));
        }
    }

    /// Replace a `VideoSession` after a transient VideoToolbox /
    /// `VTEncoderXPCService` error (`-12903`, `-12912`, `-12915`), bounded
    /// to [`MAX_VIDEO_REOPENS`] per [`VIDEO_REOPEN_WINDOW`] and consecutively
    /// without output. Forces a keyframe on H.264/HEVC and requires the new
    /// session's first picture to match the existing `stsd` in [`Self::collect`].
    fn reopen_video(
        &mut self,
        status: i32,
        err: anyhow::Error,
        retry: Option<(PixelBuffer, i64)>,
    ) -> Result<()> {
        if let Some(failed) = &self.failed {
            bail!("the file writer failed: {failed}");
        }
        let protected = self.priority.as_ref().is_some_and(|p| p.canvas.is_main());
        self.clear_pressure();
        if !self.encoding
            && let Some(ticket) = self.start_ticket.take()
        {
            cancel_encoder_start(ticket);
        }
        // Close and invalidate the dead session (bounded/detached) before
        // draining so no late callback can push after we count lost frames.
        self.video.abort();
        let (encoded, _) = self.video.drain();
        if let Err(collect_err) = self.collect(encoded) {
            self.abort_and_seal(&collect_err);
            return Err(collect_err);
        }
        let now = Instant::now();
        while self
            .reopens
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= VIDEO_REOPEN_WINDOW)
        {
            self.reopens.pop_front();
        }
        if self.reopens.len() >= MAX_VIDEO_REOPENS
            || self.reopens_without_output >= MAX_VIDEO_REOPENS
        {
            let err = err.context(format!(
                "the recording encoder reached its reopen limit ({MAX_VIDEO_REOPENS} per {} s) \
                 after VideoToolbox error {status}",
                VIDEO_REOPEN_WINDOW.as_secs()
            ));
            self.abort_and_seal(&err);
            return Err(err);
        }
        self.reopens.push_back(now);
        self.reopens_without_output += 1;
        let mut next = match VideoSession::new(&self.spec.video, self.timescale) {
            Ok(session) => session,
            Err(open_err) => {
                let err = open_err.context(format!(
                    "could not reopen the recording encoder after VideoToolbox error {status}"
                ));
                self.abort_and_seal(&err);
                return Err(err);
            }
        };
        let lost = self.submitted_frames.saturating_sub(self.encoded_frames);
        self.prior_drops = self
            .prior_drops
            .saturating_add(self.video.dropped())
            .max(lost);
        next.protect(protected);
        if self.is_h26x() {
            next.force_next_keyframe();
        }
        self.video = next;
        self.encoding = false;
        self.start_ticket = None;
        self.awaiting_sync = true;
        self.verify_format = self.format.is_some() && self.encoded_frames > 0;
        if let Some((frame, time)) = retry
            && self
                .newest_video
                .is_none_or(|newest| (time.max(0) as u64) > newest)
        {
            self.pending_video.push_front((frame, time));
        }
        isocast_diagnostics::diagnostic!(
            "warn";
            "{}: reopened recording encoder after VideoToolbox error {status} (attempt {}/{MAX_VIDEO_REOPENS})",
            self.path.display(),
            self.reopens.len()
        );
        Ok(())
    }

    fn clear_pressure(&mut self) {
        self.submission_stalled = false;
        let shares = self.shares_pressure();
        if let Some(priority) = &mut self.priority
            && (shares || priority.is_stalled())
        {
            priority.clear();
        }
    }

    fn wait_for_encoder(&self, remaining: Duration) {
        if self.encoding {
            self.video.wait_for_slot(MAX_IN_FLIGHT, remaining);
        } else {
            // Waiting for the process-wide encoder start gate, not a VT callback.
            thread::sleep(remaining.min(Duration::from_millis(2)));
        }
    }

    /// Put everything received so far on the disk: the queued pictures go
    /// to the encoder (waiting briefly for its slots), the encoder gives
    /// up everything in flight, the held picture is released, and the
    /// fragment is written and flushed through. The returned duration is
    /// what is on disk after all that: a fact, not the cut.
    fn commit_now(&mut self) -> Result<Option<Duration>> {
        let deadline = Instant::now() + COMMIT_DRAIN;
        while !self.pending_video.is_empty() {
            self.drain_ready(true, false)?;
            if self.pending_video.is_empty() {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            self.wait_for_encoder(remaining);
        }
        let (encoded, complete_err) = self.video.complete(COMMIT_COMPLETE_WAIT);
        // Every submitted picture has drained out of VideoToolbox (or the
        // session was invalidated on failure); clear submission_stalled so a
        // pause or split handoff does not pin pressure.
        self.clear_pressure();
        let collect_res = self.collect(encoded);
        if let Some(err) = complete_err {
            if let Some(status) = encoder::recoverable_status(&err) {
                collect_res?;
                self.reopen_video(status, err, None)?;
            } else {
                if self.failed.is_none() {
                    self.release_held();
                    let _ = self.flush(false);
                }
                return Err(err);
            }
        } else {
            collect_res?;
        }
        self.release_held();
        self.flush(false)?;
        if let Some(file) = &self.file {
            if let Err(err) = file.sync() {
                self.failed = Some(format!("{err:#}"));
                return Err(err);
            }
            let now = Instant::now();
            self.last_sync = now;
            self.last_barrier = now;
        }
        Ok(self.committed_duration())
    }

    /// Give the file up after an error, flushing any already-encoded media
    /// when the disk has not failed and finishing it from its fragments on
    /// the open descriptor (so a moved file is still repaired; the next
    /// launch retries if the disk refuses).
    fn fail(mut self, error: anyhow::Error) -> anyhow::Error {
        self.clear_pressure();
        if self.removed_empty {
            return error;
        }
        if self.failed.is_none() && self.file.is_some() {
            let (encoded, _) = self.video.drain();
            let _ = self.collect(encoded);
            self.release_held();
            let _ = self.flush(false);
        }
        let repaired = if let Some(mut file) = self.file.take() {
            if !file.has_tracks() {
                file.remove_if_same(&self.path);
                return error;
            }
            file.recover_in_place().map(|opt| opt.map(into_recovered))
        } else {
            let (Some(folder), Some(name)) = (self.path.parent(), self.path.file_name()) else {
                return error;
            };
            recover_file(folder, name)
        };
        match repaired {
            Ok(Some(recovered)) => error.context(RepairedFile {
                fragments: recovered.fragments,
                frames: recovered.frames,
                seconds: recovered.seconds,
                summary: recovered.summary,
            }),
            Ok(None) => error,
            Err(repair) => error.context(format!(
                "and it could not be finished from its fragments ({repair:#}); the next launch \
                 will try again"
            )),
        }
    }

    fn finish_at(mut self, end: Time) -> Result<Finished> {
        if let Some(failed) = self.failed.clone() {
            return Err(self.fail(anyhow::anyhow!("the file writer failed: {failed}")));
        }
        match self.finish_inner(end) {
            Ok(finished) => Ok(finished),
            Err(err) => Err(self.fail(err)),
        }
    }

    fn finish_inner(&mut self, end: Time) -> Result<Finished> {
        let end_ticks = self.ticks(end, self.timescale as u32).max(0) as u64;
        let last = end_ticks.saturating_sub(u64::from(self.frame_ticks));
        let mut repeated = 0;
        if let Some((frame, time)) = self.last_video.take()
            && (time.max(0) as u64) < last
        {
            // This one extra slot exists only at finalization. Preserve every
            // already accepted picture and all audio; don't run admission or
            // back-pressure dropping on the frame that closes the timeline.
            self.pending_video.push_back((frame, last as i64));
            repeated = 1;
        }
        let deadline = Instant::now() + FINISH_WAIT;
        while !self.pending_video.is_empty() {
            self.drain_ready(true, false)?;
            if self.pending_video.is_empty() {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.video.abort();
                bail!(
                    "the file encoder did not drain within 10 seconds: {}",
                    self.path.display()
                );
            }
            self.wait_for_encoder(remaining);
        }
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_secs(1));
        let (encoded, complete_err) = self.video.complete(remaining);
        self.clear_pressure();
        let collect_res = self.collect(encoded);
        if let Some(err) = complete_err {
            return Err(err);
        }
        collect_res?;
        self.release_held();
        // Pictures the encoder dropped while completing count too.
        let lost_frames = self.lost_frames();
        // Flush the AAC encoders: enough silence for the priming delay, so
        // the last real samples come out, rounded up to whole packets. An
        // encoder that delivers fewer packets than its input covers has
        // dropped sound; say so.
        let mut lost_audio_tracks = 0;
        for track in 0..self.audio.len() {
            let audio = &mut self.audio[track];
            let packets = (audio.fed + AAC_PRIMING).div_ceil(AAC_FRAME);
            let zeros = (packets * AAC_FRAME).saturating_sub(audio.fed) as usize * audio.channels;
            let tail = vec![0.0f32; zeros];
            let encoded = audio.encoder.encode(&tail)?;
            audio.fed += (zeros / audio.channels) as u64;
            for packet in encoded {
                self.fragment.bytes += packet.len();
                audio.push_packet(&packet);
            }
            if audio.written_packets + (audio.pending_samples.len() as u64) < packets {
                lost_audio_tracks += 1;
            }
        }
        self.flush(false)?;
        let has_tracks = self
            .file
            .as_ref()
            .context("the file is finished")?
            .has_tracks();
        if !has_tracks {
            if let Some(file) = self.file.take() {
                file.remove_if_same(&self.path);
                self.removed_empty = true;
            }
            bail!(
                "{}: the encoder produced no picture, so nothing was written",
                self.path.display()
            );
        }
        let duration = (u128::from(end_ticks) * u128::from(MOVIE_TIMESCALE)
            / u128::from(self.timescale as u32))
        .min(u128::from(u64::MAX)) as u64;
        let file = self.file.as_mut().context("the file is finished")?;
        if let Err(err) = file.finish(duration) {
            self.failed = Some(format!("{err:#}"));
            return Err(err).with_context(|| format!("could not finish {}", self.path.display()));
        }
        self.file.take();
        Ok(Finished {
            repeated,
            lost_frames,
            lost_audio_tracks,
        })
    }
}

impl FileWriter for CrashSafeWriter {
    type Frame = PixelBuffer;

    fn hardware_accelerated(&self) -> Option<bool> {
        self.video.hardware_accelerated()
    }

    fn intentional_video_drops(&self) -> u64 {
        self.priority
            .as_ref()
            .map_or(0, |priority| priority.refused())
    }

    fn prioritize_video(&mut self, canvas: isocast_protocol::CanvasId) {
        self.video.protect(canvas.is_main());
        self.priority
            .get_or_insert_with(|| EncoderPressure::new(canvas));
    }

    fn start(&mut self, at: Time) -> Result<()> {
        let now = Instant::now();
        self.start = Some(at);
        self.last_sync = now;
        self.last_barrier = now;
        Ok(())
    }

    fn poll_device(&mut self) -> Result<()> {
        let fps = self.spec.video.fps;
        let held = self.is_h26x() && self.priority.as_ref().is_some_and(EncoderPressure::held);
        // Always drain queued pictures when idle (including ISOs with
        // `priority == None`, unstarted/non-stale canvases, and hardware
        // ProRes) so hitting the 32-frame startup cap cannot self-deadlock
        // waiting for a new packet. `video_fed = false` leaves `last_feed`
        // untouched unless a frame is actually submitted, and held H.26x
        // secondary canvases stay skipped so stale pressure can still release.
        if self.failed.is_none()
            && self.start.is_some()
            && !self.pending_video.is_empty()
            && !held
            && let Err(err) = autoreleasepool(|_| self.drain_ready(false, false))
        {
            self.clear_pressure();
            return Err(err);
        }
        if !self.shares_pressure() {
            if self
                .priority
                .as_ref()
                .is_some_and(EncoderPressure::is_stalled)
            {
                self.clear_pressure();
            }
            return Ok(());
        }
        if self.pending_video.len() <= 2
            && self.video.in_flight() <= 2
            && let Some(priority) = &mut self.priority
            && priority.stale(fps)
        {
            self.submission_stalled = false;
            priority.release_if_stale(fps, true);
        }
        Ok(())
    }

    fn append_video(&mut self, frame: &PixelBuffer, pts: Time) -> Result<bool> {
        autoreleasepool(|_| self.append_frame(frame, pts)).inspect_err(|_| self.clear_pressure())
    }

    fn skip_video(&mut self, _pts: Time) -> Result<()> {
        autoreleasepool(|_| self.drain_ready(false, false)).inspect_err(|_| self.clear_pressure())
    }

    fn queue_depth(&self) -> usize {
        self.pending_video.len()
    }

    fn completed_video_frames(&self) -> Option<u64> {
        Some(self.encoded_frames)
    }

    fn append_audio(&mut self, track: usize, samples: &[f32], pts: Time) -> Result<bool> {
        autoreleasepool(|_| self.append_samples(track, samples, pts))
            .inspect_err(|_| self.clear_pressure())
    }

    fn finish(self, end: Time) -> Result<Finished> {
        autoreleasepool(|_| self.finish_at(end))
    }

    fn keep(&mut self, finishing: bool) -> Result<Option<Kept>> {
        let Some(file) = &mut self.file else {
            return Ok(None);
        };
        let kept = file.keep(&mut self.keeper, finishing)?;
        if let Some(back) = kept.as_ref().and_then(|kept| kept.back.as_ref()) {
            self.path.clone_from(back);
        }
        Ok(kept.map(|kept| Kept {
            message: kept.message,
            back: kept.back,
        }))
    }

    fn cancel(mut self) {
        self.clear_pressure();
        self.video.abort();
        if let Some(file) = self.file.take() {
            file.remove_if_same(&self.path);
        }
    }

    fn crash_safe(&self) -> bool {
        true
    }

    fn commit(&mut self) -> Result<Option<Duration>> {
        autoreleasepool(|_| self.commit_now()).inspect_err(|_| self.clear_pressure())
    }

    fn lost_frames(&mut self) -> u64 {
        let dropped = self.prior_drops.saturating_add(self.video.dropped());
        let new = dropped.saturating_sub(self.reported_drops);
        self.reported_drops = dropped;
        new
    }

    fn committed(&self) -> Option<Duration> {
        self.committed_duration()
    }
}

/// Finish the interrupted crash-safe file `name` in `folder` from its
/// fragments (see [`mp4::recover`]); `None` if the file isn't one or is
/// already finished. Only a regular file inside the folder is opened
/// ([`mp4::open_for_repair`]).
pub fn recover_file(
    folder: &std::path::Path,
    name: &std::ffi::OsStr,
) -> Result<Option<isocast_engine::RecoveredFile>> {
    isocast_diagnostics::contain("crash-safe file recovery", || {
        let mut file = mp4::open_for_repair(folder, name)?;
        Ok(mp4::recover(&mut file)?.map(into_recovered))
    })
    .map_err(anyhow::Error::msg)
    .and_then(|result| result)
}

fn into_recovered(r: mp4::Recovered) -> isocast_engine::RecoveredFile {
    isocast_engine::RecoveredFile {
        fragments: r.fragments,
        frames: r.pictures(),
        seconds: r.shortest(),
        summary: r.summary(),
    }
}
