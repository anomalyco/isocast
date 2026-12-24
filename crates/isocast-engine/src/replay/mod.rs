//! The replay buffer (G.2): the last seconds of the encoded program, kept
//! in memory as compressed samples and saved to a file on request, like
//! OBS's.
//!
//! The buffer is an output of the program's shared encoder (see
//! [`crate::stream::encoder`]): while the setup has a `[stream]`, it asks
//! for the stream's format, so a stream and the buffer share one hardware
//! session; otherwise it encodes on its own (H.264 at the program file's
//! size, 1 s keyframes). Recordings encode inside their file writers and
//! can't share yet.
//!
//! Each canvas can have a buffer: the vertical canvas's (#96) takes its
//! program from that canvas's own encoders, sharing a `[vertical.stream]`'s
//! the same way, else encoding at the vertical program file's size.
//!
//! It keeps whole groups of pictures: from the newest keyframe at least
//! `seconds` (plus a little slack for a save to wait) before the newest
//! frame, and the AAC frames alongside. A save waits for the moment it was
//! asked for to come out of the encoder, then writes from the keyframe
//! before `seconds` ago up to that moment, without re-encoding (see
//! [`mp4`]), under a temporary name, renamed when complete.

mod mp4;

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::{Local, SecondsFormat};
use isocast_protocol::replay::{ReplaySaved, ReplaySettings, ReplayState, ReplayStatus};
use isocast_protocol::stream::StreamSettings;
use isocast_protocol::{CanvasId, Container};

use crate::record::Engine;
use crate::stream::encoder::{EncoderSpec, Sink, Subscription};
use crate::stream::queue::{Kind, Media};
use crate::stream::{Ended, StreamSpec, flv};
use crate::{LiveAudioSpec, LiveVideoSpec, Platform, SAMPLE_RATE, Time};

/// Kept beyond `seconds`: a save waits for its moment to be encoded, and
/// still needs the keyframe before it.
const SLACK: Duration = Duration::from_secs(3);
/// The longest a save waits for its moment to come out of the encoder
/// (the interleaver holds pictures up to a second for their audio).
const SAVE_WAIT: Duration = Duration::from_secs(3);
/// Keyframes when the buffer encodes on its own: a save then starts at
/// most this long before `seconds` ago.
const KEYFRAME_SECONDS: u32 = 1;
/// AAC bitrate when the buffer encodes on its own.
const AUDIO_KBPS: u32 = 160;
const CHANNELS: u32 = 2;
/// Memory each sample costs beyond its data (bookkeeping).
const SAMPLE_OVERHEAD: u64 = 64;
/// Audio kept ahead of the oldest buffered picture for AAC priming.
const AUDIO_PREROLL: Duration = Duration::from_millis(100);
/// Attempts to pick a unique `.partial` name before giving up.
const PARTIAL_TRIES: usize = 64;
/// Process-wide counter keeping concurrent same-second `.partial` names apart.
static PARTIAL_SERIAL: AtomicU64 = AtomicU64::new(0);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Called whenever the buffer's state changes or a save completes.
pub type OnChange = Arc<dyn Fn(&ReplayStatus) + Send + Sync>;

/// The encoder the buffer asks for: the stream's when the setup has a
/// stream (so they share it), else its own.
pub fn encoder_spec<P: Platform>(
    engine: &Engine<P>,
    settings: &ReplaySettings,
    stream: Option<&StreamSettings>,
) -> EncoderSpec {
    if let Some(stream) = stream {
        return StreamSpec::of(engine, stream.clone()).encoder();
    }
    let setup = engine.setup();
    let (width, height) = setup.recording.program.size(&setup.canvas);
    own_spec(settings, width, height, setup.canvas.fps)
}

/// [`encoder_spec`] for `canvas`'s buffer: `stream` is that canvas's
/// stream settings (`[vertical.stream]` for the vertical one).
pub fn canvas_encoder_spec<P: Platform>(
    engine: &Engine<P>,
    canvas: CanvasId,
    settings: &ReplaySettings,
    stream: Option<&StreamSettings>,
) -> Result<EncoderSpec> {
    if canvas.is_main() {
        return Ok(encoder_spec(engine, settings, stream));
    }
    if let Some(stream) = stream {
        return Ok(StreamSpec::of_canvas(engine, canvas, stream.clone())?.encoder());
    }
    let setup = engine
        .setup()
        .for_canvas(canvas)
        .with_context(|| crate::record::canvas_off(canvas))?;
    let (width, height) = setup.recording.program.size(&setup.canvas);
    Ok(own_spec(settings, width, height, setup.canvas.fps))
}

/// The buffer's own encoder for a `width`×`height` picture at `fps`.
fn own_spec(settings: &ReplaySettings, width: u32, height: u32, fps: u32) -> EncoderSpec {
    EncoderSpec {
        video: LiveVideoSpec {
            profile: isocast_protocol::api::H264Profile::High,
            width,
            height,
            fps,
            bitrate_kbps: settings.bitrate_kbps(width, height, fps),
            constant_bitrate: false,
            keyframe_interval: 2 * fps * KEYFRAME_SECONDS,
            low_latency: false,
        },
        audio: LiveAudioSpec {
            channels: CHANNELS,
            bitrate_kbps: AUDIO_KBPS,
        },
        keyframe_seconds: KEYFRAME_SECONDS,
    }
}

/// A running replay buffer. Dropping it stops it.
pub struct ReplayBuffer {
    shared: Arc<Shared>,
    /// Its canvas's count of missed program ticks, and its value when the
    /// buffer started.
    program_misses: Option<(Arc<AtomicU64>, u64)>,
    now: Arc<dyn Fn() -> Time + Send + Sync>,
    /// One save at a time.
    saving: Mutex<()>,
}

struct Shared {
    spec: EncoderSpec,
    seconds: Duration,
    keep: Duration,
    max_bytes: u64,
    /// Mirror of `!ring.video.is_empty()` so pre-keyframe video is skipped
    /// before allocating `Arc<[u8]>` outside `ring`.
    has_video: AtomicBool,
    /// Mirror of `ring.ended` so pushes after stop/failure skip copying.
    ended: AtomicBool,
    ring: Mutex<Ring>,
    arrived: Condvar,
    subscription: Mutex<Option<Subscription>>,
    missed: AtomicU64,
    encoder_dropped: AtomicU64,
    status: Mutex<ReplayStatus>,
    on_change: OnChange,
}

#[derive(Clone)]
struct Sample {
    ts: Time,
    keyframe: bool,
    data: Arc<[u8]>,
    config: Option<Arc<Vec<u8>>>,
}

impl Sample {
    fn cost(&self) -> u64 {
        self.data.len() as u64 + SAMPLE_OVERHEAD
    }
}

#[derive(Default)]
struct Ring {
    /// From a keyframe on.
    video: VecDeque<Sample>,
    audio: VecDeque<Sample>,
    bytes: u64,
    /// The newest video frame's time, and the time the newest audio frame
    /// ends.
    newest_video: Option<Time>,
    audio_end: Option<Time>,
    /// The memory limit cut the buffer below what was asked.
    memory_limited: bool,
    /// The encoder ended or the buffer stopped; nothing more comes.
    ended: bool,
    /// Threads currently waiting on `Shared::arrived`.
    waiters: usize,
}

impl Ring {
    fn push_sample(&mut self, is_video: bool, sample: Sample) {
        if is_video {
            // The buffer starts at a keyframe with its configuration.
            if self.video.is_empty() && !(sample.keyframe && sample.config.is_some()) {
                return;
            }
            self.newest_video = Some(sample.ts);
            self.bytes += sample.cost();
            self.video.push_back(sample);
        } else {
            self.audio_end = Some(sample.ts + aac_duration());
            self.bytes += sample.cost();
            self.audio.push_back(sample);
        }
    }

    /// The index of the second keyframe, if there is one: everything
    /// before it can go as a whole.
    fn second_keyframe(&self) -> Option<usize> {
        self.video
            .iter()
            .skip(1)
            .position(|s| s.keyframe)
            .map(|i| i + 1)
    }

    fn trim_audio(&mut self, keep: Duration) {
        // Audio from just before the oldest picture (a frame needs the one
        // before it). Advance to `end - keep` only when video has stalled, so
        // a healthy GOP longer than `SLACK` keeps its leading audio. Without
        // pictures yet, keep the last `keep`.
        let from = match (self.video.front(), self.audio_end) {
            (Some(first), Some(end)) => {
                let start = first.ts - AUDIO_PREROLL;
                let stalled = self
                    .newest_video
                    .is_some_and(|newest| end.saturating_since(newest) > keep);
                Some(if stalled {
                    start.max(end - keep)
                } else {
                    start
                })
            }
            (Some(first), None) => Some(first.ts - AUDIO_PREROLL),
            (None, Some(end)) => Some(end - keep),
            (None, None) => None,
        };
        if let Some(from) = from {
            while self.audio.front().is_some_and(|a| a.ts < from) {
                let sample = self.audio.pop_front().expect("checked");
                self.bytes -= sample.cost();
            }
        }
    }

    fn trim(&mut self, seconds: Duration, keep: Duration, max_bytes: u64) {
        self.trim_audio(keep);
        if let Some(newest) = self.newest_video {
            while let Some(next) = self.second_keyframe() {
                let old = self.video[next].ts + keep <= newest;
                let over = self.bytes > max_bytes;
                if !old && !over {
                    break;
                }
                for sample in self.video.drain(..next) {
                    self.bytes -= sample.cost();
                }
                if over && !old && self.buffered() < seconds {
                    self.memory_limited = true;
                }
                self.trim_audio(keep);
            }
        }
        // A single oversized GOP (or keyframe-less run) cannot be kept under
        // `max_bytes`; drop it whole and wait for the next keyframe + config.
        if self.bytes > max_bytes && !self.video.is_empty() {
            for sample in self.video.drain(..) {
                self.bytes -= sample.cost();
            }
            if !seconds.is_zero() {
                self.memory_limited = true;
            }
            // With no video left, drop audio older than `keep` (for example
            // from an evicted GOP longer than `keep`) before capping by bytes.
            self.trim_audio(keep);
        }
        while self.bytes > max_bytes {
            let Some(sample) = self.audio.pop_front() else {
                break;
            };
            self.bytes -= sample.cost();
            let span = match (self.audio.front(), self.audio_end) {
                (Some(first), Some(end)) => end.saturating_since(first.ts),
                _ => Duration::ZERO,
            };
            if span < seconds {
                self.memory_limited = true;
            }
        }
    }

    fn buffered(&self) -> Duration {
        match (self.video.front(), self.newest_video) {
            (Some(first), Some(newest)) => newest.saturating_since(first.ts),
            _ => Duration::ZERO,
        }
    }
}

const AAC_FRAME: u32 = 1024;

fn aac_duration() -> Duration {
    Duration::from_nanos(1_000_000_000 * u64::from(AAC_FRAME) / u64::from(SAMPLE_RATE))
}

impl Shared {
    fn wait_arrived<'a>(
        &self,
        mut ring: MutexGuard<'a, Ring>,
        timeout: Duration,
    ) -> MutexGuard<'a, Ring> {
        ring.waiters += 1;
        let (mut ring, _) = self
            .arrived
            .wait_timeout(ring, timeout)
            .unwrap_or_else(|e| e.into_inner());
        ring.waiters -= 1;
        ring
    }

    fn end_ring(&self) {
        let wake = {
            let mut ring = lock(&self.ring);
            let waiters = ring.waiters;
            *ring = Ring {
                ended: true,
                waiters,
                ..Ring::default()
            };
            self.ended.store(true, Ordering::Release);
            self.has_video.store(false, Ordering::Release);
            waiters > 0
        };
        if wake {
            self.arrived.notify_all();
        }
    }
}

impl Sink for Shared {
    fn missed(&self, frames: u64) {
        self.missed.fetch_add(frames, Ordering::Relaxed);
    }

    fn encoder_dropped(&self, frames: u64) {
        self.encoder_dropped.fetch_add(frames, Ordering::Relaxed);
    }

    fn push(&self, ready: &[Media]) {
        if ready.is_empty() || self.ended.load(Ordering::Acquire) {
            return;
        }
        // Copy packet bytes outside `ring`, skipping pre-keyframe video
        // before allocating.
        let mut has_video = self.has_video.load(Ordering::Acquire);
        let mut prepared = Vec::new();
        for (i, media) in ready.iter().enumerate() {
            let is_video = match media.kind {
                Kind::Video { keyframe } => {
                    if !has_video {
                        if !(keyframe && media.config.is_some()) {
                            continue;
                        }
                        has_video = true;
                    }
                    true
                }
                Kind::Audio => false,
            };
            if prepared.is_empty() {
                prepared.reserve(ready.len() - i);
            }
            prepared.push((
                is_video,
                Sample {
                    ts: media.ts,
                    keyframe: media.kind == Kind::Video { keyframe: true },
                    data: Arc::from(media.data.as_slice()),
                    config: media.config.clone(),
                },
            ));
        }
        if prepared.is_empty() {
            return;
        }
        let wake = {
            let mut ring = lock(&self.ring);
            // Failed (`ReplayBuffer::fail`) or stopped while the encoder
            // still ran: keep nothing more.
            if ring.ended {
                return;
            }
            for (is_video, sample) in prepared {
                ring.push_sample(is_video, sample);
            }
            ring.trim(self.seconds, self.keep, self.max_bytes);
            self.has_video
                .store(!ring.video.is_empty(), Ordering::Release);
            ring.waiters > 0
        };
        if wake {
            self.arrived.notify_all();
        }
    }

    fn ended(&self, ended: &Ended) {
        // Nothing can be saved once it fails: let go of the memory now.
        self.end_ring();
        let message = match ended {
            Ended::Failed(message) => message.clone(),
            _ => "the live engine stopped, and the replay buffer with it".into(),
        };
        let status = {
            let mut status = lock(&self.status);
            status.state = ReplayState::Failed;
            status.last_error = Some(message);
            status.since = Some(now());
            status.clone()
        };
        (self.on_change)(&status);
    }
}

fn now() -> String {
    Local::now().to_rfc3339_opts(SecondsFormat::Millis, false)
}

/// Start keeping `engine`'s program with `settings`. With `stream` (the
/// setup's stream settings) it encodes as the stream does, sharing a
/// running stream's encoder.
pub fn start<P: Platform>(
    engine: &Engine<P>,
    settings: &ReplaySettings,
    stream: Option<&StreamSettings>,
    on_change: OnChange,
) -> Result<ReplayBuffer> {
    start_canvas(engine, CanvasId::Main, settings, stream, on_change)
}

/// [`start`] for `canvas`'s program; `stream` is that canvas's stream
/// settings (`[vertical.stream]` for the vertical one).
pub fn start_canvas<P: Platform>(
    engine: &Engine<P>,
    canvas: CanvasId,
    settings: &ReplaySettings,
    stream: Option<&StreamSettings>,
    on_change: OnChange,
) -> Result<ReplayBuffer> {
    let spec = canvas_encoder_spec(engine, canvas, settings, stream)?;
    let status = ReplayStatus {
        canvas,
        state: ReplayState::Running,
        seconds: settings.seconds,
        max_memory_bytes: u64::from(settings.max_memory_mb) << 20,
        width: spec.video.width,
        height: spec.video.height,
        fps: spec.video.fps,
        video_kbps: spec.video.bitrate_kbps,
        keyframe_interval_seconds: spec.keyframe_seconds,
        since: Some(now()),
        ..Default::default()
    };
    let seconds = Duration::from_secs(settings.seconds.into());
    let shared = Arc::new(Shared {
        spec,
        seconds,
        keep: seconds + SLACK,
        max_bytes: u64::from(settings.max_memory_mb) << 20,
        has_video: AtomicBool::new(false),
        ended: AtomicBool::new(false),
        ring: Mutex::default(),
        arrived: Condvar::new(),
        subscription: Mutex::new(None),
        missed: AtomicU64::new(0),
        encoder_dropped: AtomicU64::new(0),
        status: Mutex::new(status),
        on_change,
    });
    let subscription = if canvas.is_main() {
        engine
            .encoders()
            .subscribe(engine, &spec, "the replay buffer", shared.clone())?
    } else {
        engine.canvas_encoders(canvas)?.subscribe_canvas(
            engine,
            canvas,
            &spec,
            "the vertical replay buffer",
            shared.clone(),
        )?
    };
    *lock(&shared.subscription) = Some(subscription);
    let platform = engine.platform().clone();
    let program_misses = engine.program_misses(canvas).map(|misses| {
        let at_start = misses.load(Ordering::Relaxed);
        (misses, at_start)
    });
    let replay = ReplayBuffer {
        shared,
        program_misses,
        now: Arc::new(move || platform.now()),
        saving: Mutex::new(()),
    };
    (replay.shared.on_change)(&replay.status());
    Ok(replay)
}

impl ReplayBuffer {
    /// Its state, memory and counters now.
    pub fn status(&self) -> ReplayStatus {
        let shared = &self.shared;
        let mut status = lock(&shared.status).clone();
        {
            let ring = lock(&shared.ring);
            status.buffered_seconds = ring.buffered().as_secs_f64();
            status.memory_bytes = ring.bytes;
            status.memory_limited = ring.memory_limited;
        }
        status.dropped_frames =
            shared.missed.load(Ordering::Relaxed) + shared.encoder_dropped.load(Ordering::Relaxed);
        if let Some((misses, at_start)) = &self.program_misses {
            status.program_missed_frames = misses.load(Ordering::Relaxed).saturating_sub(*at_start);
        }
        if let Some(subscription) = lock(&shared.subscription).as_ref() {
            status.audio_dropouts = subscription.tap_audio_dropped();
            status.shared_encoder = subscription.shared();
        }
        status
    }

    /// Whether it still keeps the program (it hasn't failed or stopped).
    pub fn is_running(&self) -> bool {
        lock(&self.shared.status).state == ReplayState::Running
    }

    /// End it with a failure (`message` says why), as if its encoder had
    /// failed: for example when its canvas's picture stopped (#96). Does
    /// nothing unless it is running.
    pub fn fail(&self, message: String) {
        if !self.is_running() {
            return;
        }
        Sink::ended(self.shared.as_ref(), &Ended::Failed(message));
        // Leave the encoder (it stops unless another output uses it).
        let subscription = lock(&self.shared.subscription).take();
        drop(subscription);
    }

    /// Stop keeping the program and let go of what it holds. Returns the
    /// final status.
    pub fn stop(&self) -> ReplayStatus {
        let mut status = self.status();
        // Wake any waiting save before joining the encoder thread.
        let subscription = lock(&self.shared.subscription).take();
        self.shared.end_ring();
        // Waits for the encoder's thread when nothing else uses it.
        drop(subscription);
        {
            let mut current = lock(&self.shared.status);
            if current.state == ReplayState::Running {
                current.state = ReplayState::Off;
                current.since = Some(now());
            }
            status.state = current.state;
            status.since = current.since.clone();
            status.last_error = current.last_error.clone();
        }
        status.buffered_seconds = 0.0;
        status.memory_bytes = 0;
        status.shared_encoder = false;
        // The final counters stay in the status kept for it.
        *lock(&self.shared.status) = status.clone();
        status
    }

    /// Save what the buffer holds up to now into `folder`, as `name`
    /// (without extension) in `container`, numbered if taken. `room`
    /// checks the disk has room for the given number of bytes.
    pub fn save(
        &self,
        folder: &Path,
        name: &str,
        container: Container,
        room: &dyn Fn(u64) -> Result<()>,
    ) -> Result<ReplaySaved> {
        validate_name(name)?;
        let _one = lock(&self.saving);
        let at = (self.now)();
        let requested_at = now();
        let clip = self.clip(at)?;
        let short = clip.short;
        let clip = clip.clip;
        let (path, bytes) = write_clip(folder, name, container, &clip, room, &PARTIAL_SERIAL)?;
        let frame_ns = 1_000_000_000 / i64::from(clip.fps.max(1));
        let dropped = clip
            .video
            .windows(2)
            .map(|w| {
                let gap = w[1].0.as_nanos() - w[0].0.as_nanos();
                ((gap + frame_ns / 2) / frame_ns - 1).max(0) as u64
            })
            .sum();
        let start = clip.video[0].0;
        let saved = ReplaySaved {
            canvas: lock(&self.shared.status).canvas,
            path: path.display().to_string(),
            seconds: clip.end.saturating_since(start).as_secs_f64(),
            requested_at,
            frames: clip.video.len() as u64,
            dropped_frames: dropped,
            bytes,
            short,
        };
        {
            let mut status = lock(&self.shared.status);
            status.saves += 1;
            status.last_saved = Some(saved.clone());
        }
        (self.shared.on_change)(&self.status());
        Ok(saved)
    }

    /// What a save at `at` writes: waits (up to [`SAVE_WAIT`]) for the
    /// picture showing at `at` and the audio up to its end.
    fn clip(&self, at: Time) -> Result<Picked> {
        self.shared
            .clip(at, || lock(&self.shared.subscription).is_some())
    }
}

impl Shared {
    fn clip(&self, at: Time, subscribed: impl Fn() -> bool) -> Result<Picked> {
        let spec = &self.spec;
        let frame_ns = 1_000_000_000 / i64::from(spec.video.fps.max(1));
        let want = self.seconds;
        let canvas = lock(&self.status).canvas;
        let deadline = Instant::now() + SAVE_WAIT;
        let mut ring = lock(&self.ring);
        // The picture showing at `at` (the newest frame at or before it)
        // is known once a later one, or one within a frame, has come.
        loop {
            if !subscribed() {
                let flag = match canvas {
                    CanvasId::Main => String::new(),
                    other => format!(" --canvas {other}"),
                };
                bail!("the replay buffer is stopped; start it with `isocast replay start{flag}`");
            }
            let done = ring
                .newest_video
                .is_some_and(|t| t.as_nanos() + frame_ns > at.as_nanos());
            if done || ring.ended {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            ring = self.wait_arrived(ring, left);
        }
        let Some(last) = ring.video.iter().rposition(|s| s.ts <= at) else {
            bail!(
                "the replay buffer has nothing to save yet; it starts keeping the program \
                 within a second of starting"
            );
        };
        let end = ring.video[last].ts + Duration::from_nanos(frame_ns as u64);
        let target = end - want;
        // Snapshot the video before waiting for trailing audio: releasing
        // `ring` allows `trim`, `stop`, or `ended` to drain or clear it.
        let (start, short, config, video) = {
            let keyframes = || (0..=last).filter(|&i| ring.video[i].keyframe);
            let mut first = keyframes()
                .rev()
                .find(|&i| ring.video[i].ts <= target)
                .unwrap_or(0);
            let mut short = ring.video[first].ts > target;
            // One configuration per file: start after any change.
            let config = ring
                .video
                .range(..=last)
                .rev()
                .find_map(|s| s.config.clone())
                .context("the replay buffer has no decoder configuration")?;
            if let Some(changed) = keyframes()
                .rev()
                .find(|&i| ring.video[i].config.as_ref() != Some(&config))
                && changed >= first
            {
                first = keyframes()
                    .find(|&i| i > changed)
                    .context("the replay buffer has no keyframe to start at")?;
                short = true;
            }
            let start = ring.video[first].ts;
            let video: Vec<_> = ring
                .video
                .range(first..=last)
                .map(|s| (s.ts, s.keyframe, s.data.clone()))
                .collect();
            (start, short, config, video)
        };
        // Whole AAC frames from the one before the start (its priming) to
        // the end. Snapshot what is present before releasing `ring`, then
        // append trailing frames so a concurrent trim or stop keeps the head.
        let aac = aac_duration();
        let mut audio = Vec::new();
        append_audio(&ring, start, end, aac, &mut audio);
        loop {
            let done = ring.audio_end.is_some_and(|t| t >= end);
            let left = deadline.saturating_duration_since(Instant::now());
            if done || ring.ended || !subscribed() || left.is_zero() {
                break;
            }
            ring = self.wait_arrived(ring, left);
            append_audio(&ring, start, end, aac, &mut audio);
        }
        drop(ring);
        Ok(Picked {
            short,
            clip: mp4::Clip {
                width: spec.video.width,
                height: spec.video.height,
                fps: spec.video.fps,
                avc_config: config,
                video,
                end,
                audio,
                audio_config: flv::audio_specific_config(SAMPLE_RATE, CHANNELS),
                channels: CHANNELS,
                audio_kbps: spec.audio.bitrate_kbps,
            },
        })
    }
}

impl Drop for ReplayBuffer {
    fn drop(&mut self) {
        let subscription = lock(&self.shared.subscription).take();
        drop(subscription);
    }
}

struct Picked {
    clip: mp4::Clip,
    short: bool,
}

fn append_audio(
    ring: &Ring,
    start: Time,
    end: Time,
    aac: Duration,
    out: &mut Vec<(Time, Arc<[u8]>)>,
) {
    let after = out.last().map(|&(ts, _)| ts);
    out.extend(
        ring.audio
            .iter()
            .filter(|a| a.ts + aac + aac > start && a.ts < end && after.is_none_or(|t| a.ts > t))
            .map(|a| (a.ts, a.data.clone())),
    );
}

fn validate_name(name: &str) -> Result<()> {
    let mut parts = Path::new(name).components();
    let single = matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(part)), None) if part.to_str() == Some(name)
    );
    if !single || name.contains(['/', '\\', '\0']) || (cfg!(windows) && name.contains(':')) {
        bail!("replay name must be a single file name, got {name:?}");
    }
    Ok(())
}

fn create_partial(folder: &Path, name: &str, serial: &AtomicU64) -> io::Result<(PathBuf, File)> {
    let pid = std::process::id();
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    for _ in 0..PARTIAL_TRIES {
        let n = serial.fetch_add(1, Ordering::Relaxed);
        let path = folder.join(format!(".{name}.{pid}.{n}.partial"));
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not find a free temporary replay file name",
    ))
}

fn write_clip(
    folder: &Path,
    name: &str,
    container: Container,
    clip: &mp4::Clip,
    room: &dyn Fn(u64) -> Result<()>,
    serial: &AtomicU64,
) -> Result<(PathBuf, u64)> {
    validate_name(name)?;
    let size = mp4::size(clip);
    std::fs::create_dir_all(folder)
        .with_context(|| format!("could not make the folder {}", folder.display()))?;
    room(size)?;
    let extension = match container {
        Container::Mov => "mov",
        Container::Mp4 => "mp4",
    };
    // Only unlink `partial` after `create_new` succeeds so a collision never
    // deletes an existing or concurrent save's temporary file.
    let (partial, file) = create_partial(folder, name, serial)
        .with_context(|| format!("could not write the replay in {}", folder.display()))?;
    let bytes = match mp4::write(file, clip, container) {
        Ok(bytes) => bytes,
        Err(err) => {
            let _ = std::fs::remove_file(&partial);
            return Err(err)
                .with_context(|| format!("could not write the replay in {}", folder.display()));
        }
    };
    let path = match finish(&partial, folder, name, extension) {
        Ok(path) => path,
        Err(err) => {
            let _ = std::fs::remove_file(&partial);
            return Err(err);
        }
    };
    Ok((path, bytes))
}

fn hard_link_unsupported(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = err.raw_os_error() {
        return [libc::ENOTSUP, libc::EOPNOTSUPP, libc::EPERM, libc::EMLINK].contains(&code);
    }
    #[cfg(windows)]
    if let Some(code) = err.raw_os_error() {
        // ERROR_INVALID_FUNCTION (1) and ERROR_NOT_SUPPORTED (50) on FAT/exFAT.
        return matches!(code, 1 | 50);
    }
    false
}

fn sync_dir(folder: &Path) {
    #[cfg(unix)]
    if let Ok(dir) = File::open(folder) {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = folder;
}

/// Give the finished `partial` its name in `folder`: `name.extension`, or
/// `name 2.extension` and so on if taken. Never replaces a file or symlink.
fn finish(partial: &Path, folder: &Path, name: &str, extension: &str) -> Result<PathBuf> {
    finish_with(partial, folder, name, extension, |from, to| {
        std::fs::hard_link(from, to)
    })
}

fn finish_with(
    partial: &Path,
    folder: &Path,
    name: &str,
    extension: &str,
    mut hard_link: impl FnMut(&Path, &Path) -> io::Result<()>,
) -> Result<PathBuf> {
    let mut last_error = None;
    for n in 1..1000 {
        let path = match n {
            1 => folder.join(format!("{name}.{extension}")),
            n => folder.join(format!("{name} {n}.{extension}")),
        };
        // A hard link fails if the name is taken, so two saves (or
        // anything else) can't take the same name; a disk without hard
        // links (exFAT) gets a non-following check, then a rename.
        match hard_link(partial, &path) {
            Ok(()) => {
                let _ = std::fs::remove_file(partial);
                sync_dir(folder);
                return Ok(path);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) if hard_link_unsupported(&err) => match std::fs::symlink_metadata(&path) {
                // Taken (including a dangling symlink): try the next name.
                Ok(_) => last_error = Some(err),
                Err(meta_err) if meta_err.kind() == io::ErrorKind::NotFound => {
                    std::fs::rename(partial, &path)
                        .with_context(|| format!("could not name the replay {}", path.display()))?;
                    sync_dir(folder);
                    return Ok(path);
                }
                Err(meta_err) => {
                    return Err(meta_err)
                        .with_context(|| format!("could not check {}", path.display()));
                }
            },
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("could not name the replay {}", path.display()));
            }
        }
    }
    let message = format!(
        "could not find a free name for the replay in {}",
        folder.display()
    );
    match last_error {
        Some(err) => Err(err).context(message),
        None => bail!(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::thread;

    fn test_buffer(seconds: u32, max_bytes: u64) -> ReplayBuffer {
        let settings = ReplaySettings {
            seconds,
            ..Default::default()
        };
        let spec = own_spec(&settings, 640, 360, 30);
        let dur = Duration::from_secs(seconds.into());
        let status = ReplayStatus {
            state: ReplayState::Running,
            seconds,
            max_memory_bytes: max_bytes,
            width: spec.video.width,
            height: spec.video.height,
            fps: spec.video.fps,
            ..Default::default()
        };
        let shared = Arc::new(Shared {
            spec,
            seconds: dur,
            keep: dur + SLACK,
            max_bytes,
            has_video: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            ring: Mutex::default(),
            arrived: Condvar::new(),
            subscription: Mutex::new(None),
            missed: AtomicU64::new(0),
            encoder_dropped: AtomicU64::new(0),
            status: Mutex::new(status),
            on_change: Arc::new(|_| {}),
        });
        ReplayBuffer {
            shared,
            program_misses: None,
            now: Arc::new(|| Time::from_nanos(0)),
            saving: Mutex::new(()),
        }
    }

    fn ms(t: i64) -> Time {
        Time::from_nanos(t * 1_000_000)
    }

    fn avc() -> Arc<Vec<u8>> {
        Arc::new(vec![1, 0x64, 0, 0x1f, 0xff, 0xe0, 0])
    }

    fn video(ts_ms: i64, keyframe: bool, len: usize, config: Option<Arc<Vec<u8>>>) -> Media {
        Media {
            cover: 0,
            ts: ms(ts_ms),
            kind: Kind::Video { keyframe },
            data: vec![1; len],
            vod: Default::default(),
            config,
        }
    }

    fn audio(ts_ms: i64, len: usize) -> Media {
        Media {
            cover: 0,
            ts: ms(ts_ms),
            kind: Kind::Audio,
            data: vec![2; len],
            vod: Default::default(),
            config: None,
        }
    }

    fn sample_clip() -> mp4::Clip {
        mp4::Clip {
            width: 640,
            height: 360,
            fps: 30,
            avc_config: avc(),
            video: vec![(ms(0), true, Arc::from([0, 0, 0, 1, 0x65].as_slice()))],
            end: Time::from_nanos(33_333_333),
            audio: Vec::new(),
            audio_config: [0x11, 0x90],
            channels: 2,
            audio_kbps: 160,
        }
    }

    fn wait_for_waiter(shared: &Shared) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while lock(&shared.ring).waiters == 0 {
            assert!(Instant::now() < deadline, "clip never entered wait");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn clip_survives_gop_eviction_while_waiting_for_audio() {
        // 4 video samples (4 * 164 = 656 B) + 1 audio sample (80 B) = 736 B.
        let buffer = test_buffer(5, 800);
        let shared = buffer.shared.clone();
        shared.push(&[
            video(0, true, 100, Some(avc())),
            video(33, false, 100, None),
            video(66, false, 100, None),
            video(100, false, 100, None),
            audio(0, 16),
        ]);
        let at = ms(100);
        let worker = {
            let shared = shared.clone();
            thread::spawn(move || shared.clip(at, || true))
        };
        wait_for_waiter(&shared);
        // Evicts all 4 frames of the first GOP (leaving len 1 < old last 3)
        // and audio(0), while delivering trailing audio(120) past `end`.
        shared.push(&[audio(120, 16), video(150, true, 200, Some(avc()))]);
        let picked = worker.join().unwrap().unwrap();
        assert_eq!(picked.clip.video.len(), 4);
        assert_eq!(picked.clip.video.last().unwrap().0, at);
        let audio_ts: Vec<_> = picked.clip.audio.iter().map(|&(ts, _)| ts).collect();
        assert_eq!(audio_ts, vec![ms(0), ms(120)]);
        let ring = lock(&shared.ring);
        assert_eq!(ring.video.len(), 1);
        assert_eq!(ring.waiters, 0);
    }

    #[test]
    fn clip_wakes_promptly_on_stop_ended_and_unsubscribe() {
        for mode in ["stop", "ended", "unsubscribe"] {
            let buffer = test_buffer(5, 1 << 20);
            let shared = buffer.shared.clone();
            shared.push(&[
                video(0, true, 32, Some(avc())),
                video(33, false, 32, None),
                audio(0, 16),
            ]);
            let active = Arc::new(AtomicBool::new(true));
            let at = ms(33);
            let worker = {
                let shared = shared.clone();
                let active = active.clone();
                thread::spawn(move || shared.clip(at, || active.load(Ordering::Acquire)))
            };
            wait_for_waiter(&shared);
            let started = Instant::now();
            match mode {
                "stop" => {
                    buffer.stop();
                }
                "ended" => {
                    Sink::ended(shared.as_ref(), &Ended::Failed("boom".into()));
                }
                _ => {
                    let ring = lock(&shared.ring);
                    active.store(false, Ordering::Release);
                    drop(ring);
                    shared.arrived.notify_all();
                }
            }
            let picked = worker.join().unwrap().unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "{mode} stalled waiting for audio"
            );
            assert_eq!(picked.clip.video.last().unwrap().0, at);
            assert_eq!(picked.clip.audio.len(), 1);
            let ring = lock(&shared.ring);
            assert_eq!(ring.waiters, 0, "{mode} corrupted waiter count");
            if mode != "unsubscribe" {
                assert!(ring.ended, "{mode} did not mark ring ended");
            }
        }

        let stopped = test_buffer(5, 1 << 20);
        let Err(err) = stopped.clip(ms(0)) else {
            panic!("expected stopped error");
        };
        assert!(err.to_string().contains("stopped"), "{err}");
    }

    #[test]
    fn trim_enforces_max_bytes_and_slack_memory_limited() {
        // Single oversized GOP is dropped whole; later P-frames are ignored
        // until a new keyframe with config arrives.
        let buffer = test_buffer(5, 400);
        let shared = &buffer.shared;
        shared.push(&[
            video(0, true, 100, Some(avc())),
            video(33, false, 100, None),
        ]);
        assert_eq!(lock(&shared.ring).video.len(), 2);
        shared.push(&[video(66, false, 100, None)]);
        {
            let ring = lock(&shared.ring);
            assert!(ring.video.is_empty());
            assert_eq!(ring.bytes, 0);
            assert!(ring.memory_limited);
        }
        assert!(!shared.has_video.load(Ordering::Acquire));
        shared.push(&[video(100, false, 10, None), video(133, true, 10, None)]);
        assert!(lock(&shared.ring).video.is_empty());
        shared.push(&[
            video(166, false, 10, None),
            video(200, true, 10, Some(avc())),
            video(233, false, 10, None),
        ]);
        let ts: Vec<_> = lock(&shared.ring).video.iter().map(|s| s.ts).collect();
        assert_eq!(ts, vec![ms(200), ms(233)]);

        // Stalled video does not freeze audio retention past `keep` (8 s).
        let stalled = test_buffer(5, 1 << 20);
        stalled.shared.push(&[video(0, true, 32, Some(avc()))]);
        for sec in 0..=20 {
            stalled.shared.push(&[audio(sec * 1000, 16)]);
        }
        assert_eq!(
            lock(&stalled.shared.ring).audio.front().unwrap().ts,
            ms(13_000)
        );

        // Audio alone is also bounded by `max_bytes`.
        let audio_only = test_buffer(5, 200);
        for i in 0..10 {
            audio_only.shared.push(&[audio(i * 21, 16)]);
        }
        {
            let ring = lock(&audio_only.shared.ring);
            assert!(ring.bytes <= 200);
            assert!(ring.memory_limited);
        }

        // Evicting a GOP frees its audio before deciding to evict the next GOP.
        let tight = test_buffer(5, 400);
        tight.shared.push(&[
            video(0, true, 100, Some(avc())),
            audio(0, 300),
            video(1000, true, 100, Some(avc())),
            video(2000, true, 100, Some(avc())),
        ]);
        {
            let ring = lock(&tight.shared.ring);
            assert_eq!(ring.video.len(), 2);
            assert!(ring.audio.is_empty());
            assert!(ring.bytes <= 400);
        }

        // Trimming only within SLACK (leaving >= `seconds`) does not set
        // `memory_limited`; trimming below `seconds` does.
        let slack = test_buffer(5, 2 * (100 + SAMPLE_OVERHEAD));
        slack.shared.push(&[
            video(0, true, 100, Some(avc())),
            video(2000, true, 100, Some(avc())),
        ]);
        slack.shared.push(&[video(8000, true, 100, Some(avc()))]);
        assert!(!lock(&slack.shared.ring).memory_limited);
        slack.shared.push(&[video(9000, true, 100, Some(avc()))]);
        assert!(lock(&slack.shared.ring).memory_limited);
    }

    #[test]
    fn trim_audio_keeps_long_gop_lead_until_video_stalls() {
        // Healthy 5 s GOP (> 3 s SLACK) with `seconds = 5`, `keep = 8`: at
        // 10.9 s, `K(1000)` is still kept even though `audio_end - keep` is
        // ~2.9 s, so leading audio back to `first.ts - 100 ms` must stay.
        let buffer = test_buffer(5, 1 << 20);
        let shared = &buffer.shared;
        shared.push(&[
            audio(850, 16),
            audio(900, 16),
            video(1000, true, 32, Some(avc())),
            audio(1000, 16),
            video(6000, true, 32, Some(avc())),
            audio(6000, 16),
            video(10_900, false, 32, None),
            audio(10_900, 16),
        ]);
        {
            let ring = lock(&shared.ring);
            assert_eq!(ring.video.front().unwrap().ts, ms(1000));
            assert_eq!(ring.audio.front().unwrap().ts, ms(900));
        }

        // Still within `keep` (8 s) past `newest_video` (10.9 s): not stalled.
        shared.push(&[audio(11_000, 16), audio(12_000, 16), audio(18_000, 16)]);
        assert_eq!(lock(&shared.ring).audio.front().unwrap().ts, ms(900));

        // Once `audio_end > newest_video + keep` (19_021 ms > 18_900 ms),
        // audio trims down to `audio_end - keep` (~11_021 ms).
        shared.push(&[audio(19_000, 16)]);
        assert_eq!(lock(&shared.ring).audio.front().unwrap().ts, ms(12_000));

        // Dropping an oversized long GOP immediately trims audio to `end - keep`.
        let oversized = test_buffer(5, 400);
        oversized.shared.push(&[
            video(0, true, 200, Some(avc())),
            audio(0, 16),
            audio(5_000, 16),
            video(10_000, false, 200, None),
            audio(10_000, 16),
        ]);
        {
            let ring = lock(&oversized.shared.ring);
            assert!(ring.video.is_empty());
            assert_eq!(ring.audio.front().unwrap().ts, ms(5_000));
            assert_eq!(ring.bytes, 2 * (16 + SAMPLE_OVERHEAD));
            assert!(ring.memory_limited);
        }

        // Stalled video with audio far ahead and still over `max_bytes` drops
        // the stale GOP and pops oldest remaining audio down to `max_bytes`.
        let stalled_cap = test_buffer(5, 200);
        stalled_cap.shared.push(&[
            video(0, true, 32, Some(avc())),
            audio(0, 16),
            audio(18_000, 16),
            audio(19_000, 16),
            audio(20_000, 16),
        ]);
        {
            let ring = lock(&stalled_cap.shared.ring);
            assert!(ring.video.is_empty());
            assert_eq!(ring.audio.front().unwrap().ts, ms(19_000));
            assert_eq!(ring.bytes, 2 * (16 + SAMPLE_OVERHEAD));
            assert!(ring.memory_limited);
        }
    }

    #[test]
    fn save_validates_leaf_name_and_preserves_existing_partials() {
        for bad in ["", ".", "..", "a/b", "../a", "a\\b", "/a", "a/", "a\0b"] {
            assert!(validate_name(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(validate_name("Replay 2026-12-23 21-00-00").is_ok());

        let dir = tempfile::tempdir().unwrap();
        let buffer = test_buffer(5, 1 << 20);
        let err = buffer
            .save(dir.path(), "../escape", Container::Mp4, &|_| Ok(()))
            .unwrap_err();
        assert!(err.to_string().contains("single file name"), "{err}");

        let pid = std::process::id();
        let clip = sample_clip();
        let p0 = dir.path().join(format!(".clip.{pid}.0.partial"));
        let p1 = dir.path().join(format!(".clip.{pid}.1.partial"));
        std::fs::write(&p0, b"keep0").unwrap();
        std::fs::write(&p1, b"keep1").unwrap();
        let serial = AtomicU64::new(0);
        let (saved, _) = write_clip(
            dir.path(),
            "clip",
            Container::Mp4,
            &clip,
            &|_| Ok(()),
            &serial,
        )
        .unwrap();
        assert_eq!(saved, dir.path().join("clip.mp4"));
        assert_eq!(std::fs::read(&p0).unwrap(), b"keep0");
        assert_eq!(std::fs::read(&p1).unwrap(), b"keep1");
        assert!(!dir.path().join(format!(".clip.{pid}.2.partial")).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&saved).unwrap().mode() & 0o777, 0o600);
        }

        // Exhausting all partial names leaves every existing partial intact.
        for n in 0..PARTIAL_TRIES {
            let p = dir.path().join(format!(".full.{pid}.{n}.partial"));
            std::fs::write(p, b"keep").unwrap();
        }
        let full_serial = AtomicU64::new(0);
        assert!(
            write_clip(
                dir.path(),
                "full",
                Container::Mp4,
                &clip,
                &|_| Ok(()),
                &full_serial,
            )
            .is_err()
        );
        for n in 0..PARTIAL_TRIES {
            let p = dir.path().join(format!(".full.{pid}.{n}.partial"));
            assert_eq!(std::fs::read(p).unwrap(), b"keep");
        }

        // Two concurrent saves with the same name both succeed without
        // clobbering each other's `.partial` or output file.
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let folder = dir.path().to_path_buf();
            let barrier = barrier.clone();
            handles.push(thread::spawn(move || {
                let clip = sample_clip();
                barrier.wait();
                write_clip(
                    &folder,
                    "same",
                    Container::Mp4,
                    &clip,
                    &|_| Ok(()),
                    &PARTIAL_SERIAL,
                )
                .unwrap()
                .0
            }));
        }
        let mut got: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let mut want = vec![dir.path().join("same.mp4"), dir.path().join("same 2.mp4")];
        got.sort();
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn finish_stops_on_unrelated_error_and_keeps_dangling_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join(".p.partial");
        std::fs::write(&partial, b"data").unwrap();
        std::fs::write(dir.path().join("taken.mp4"), b"old").unwrap();
        let mut calls = 0;
        let err = finish_with(&partial, dir.path(), "taken", "mp4", |_, _| {
            calls += 1;
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .unwrap_err();
        assert_eq!(calls, 1, "unexpected retry on {err}");

        #[cfg(unix)]
        {
            let link = dir.path().join("clip.mp4");
            std::os::unix::fs::symlink("does-not-exist", &link).unwrap();
            let p1 = dir.path().join(".p1.partial");
            let p2 = dir.path().join(".p2.partial");
            std::fs::write(&p1, b"one").unwrap();
            std::fs::write(&p2, b"two").unwrap();

            let first = finish(&p1, dir.path(), "clip", "mp4").unwrap();
            assert_eq!(first, dir.path().join("clip 2.mp4"));
            let second = finish_with(&p2, dir.path(), "clip", "mp4", |_, _| {
                Err(io::Error::from(io::ErrorKind::Unsupported))
            })
            .unwrap();
            assert_eq!(second, dir.path().join("clip 3.mp4"));
            assert_eq!(
                std::fs::read_link(&link).unwrap(),
                PathBuf::from("does-not-exist")
            );
        }
    }
}
