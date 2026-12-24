//! H.264/AAC recording through the existing crash-safe packet mux.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use isocast_engine::record::pressure::PRIORITY_PRESSURE;
use isocast_engine::{FileWriter, Finished, Kept, RepairedFile, Time, VideoEncoder, WriterSpec};
use isocast_mux::file::kept::Keeper;
use isocast_mux::{Config, Framing, Progress, VideoCodec, VideoConfig, VideoPacket, mp4};
use isocast_protocol::{CanvasId, Codec, Container};

use crate::audio::{AudioTrack, BLOCK, MAX_BATCH, Packet, RATE};
use crate::frames::Frame;
use crate::video_encoder::Encoder;

const FRAME_DURATION: u64 = 2000;
const MAX_FINISH_SILENCE: u64 = RATE as u64 * 10;
const SYNC_EVERY: Duration = Duration::from_secs(1);
const MAX_RESERVATION_HEADER: u64 = 4096;
/// Leave 60 s of recording plus 10 s of `MAX_FINISH_SILENCE` before the
/// container's sample index budget runs out.
const SPLIT_HEADROOM_SECS: u64 = 70;

fn below_split_headroom(remaining: usize, fps: u32, audio_tracks: usize) -> bool {
    let video = u64::from(fps.max(1))
        .saturating_mul(SPLIT_HEADROOM_SECS)
        .saturating_add(1);
    let audio_per_track = (u64::from(RATE) * SPLIT_HEADROOM_SECS).div_ceil(BLOCK);
    let headroom = video.saturating_add(audio_per_track.saturating_mul(audio_tracks as u64));
    (remaining as u64) < headroom
}

/// Pinned parent directory and initial empty-file identity, recorded right
/// after exclusive creation so `cancel()` removes only our unmodified header.
struct Reservation {
    dir: File,
    name: CString,
    dev: u64,
    ino: u64,
    header: Vec<u8>,
}

fn open_dir_and_child(path: &Path) -> Option<(File, CString, File)> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = CString::new(path.file_name()?.as_bytes()).ok()?;
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(parent)
        .ok()?;
    let flags = libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: `dir` is an open directory fd and `name` is a single NUL-terminated component.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `openat` returned a freshly owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return None;
    }
    Some((dir, name, file))
}

impl Reservation {
    fn capture(path: &Path) -> (Option<Self>, Option<File>) {
        let Some((dir, name, file)) = open_dir_and_child(path) else {
            return (None, None);
        };
        let reservation = (|| {
            let meta = file.metadata().ok()?;
            if meta.len() > MAX_RESERVATION_HEADER {
                return None;
            }
            let mut header = vec![0u8; meta.len() as usize];
            file.read_exact_at(&mut header, 0).ok()?;
            Some(Self {
                dir,
                name,
                dev: meta.dev(),
                ino: meta.ino(),
                header,
            })
        })();
        (reservation, Some(file))
    }

    fn unlink_if_unchanged(&self) -> std::result::Result<bool, std::io::Error> {
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        // SAFETY: `self.dir` is live and `self.name` is NUL-terminated.
        let fd = unsafe { libc::openat(self.dir.as_raw_fd(), self.name.as_ptr(), flags) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::NotFound {
                return Ok(true);
            }
            return Err(err);
        }
        // SAFETY: `openat` returned a freshly owned descriptor.
        let file = unsafe { File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.dev() != self.dev
            || meta.ino() != self.ino
            || meta.len() != self.header.len() as u64
        {
            return Ok(false);
        }
        let mut current = vec![0u8; self.header.len()];
        file.read_exact_at(&mut current, 0)?;
        if current != self.header {
            return Ok(false);
        }
        drop(file);
        // SAFETY: `self.dir` is live and `self.name` is a single NUL-terminated filename.
        if unsafe { libc::unlinkat(self.dir.as_raw_fd(), self.name.as_ptr(), 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(true)
    }
}

struct SyncState {
    file: Option<Arc<File>>,
    pending: Option<Duration>,
    synced: Duration,
    error: Option<String>,
    stop: bool,
}

/// Coalesces periodic `fdatasync` calls onto one background thread so slow
/// storage does not stall GPU readback or encoding. Explicit `commit()` and
/// `finish()` still sync synchronously through `isocast_mux::Writer`.
struct SyncWorker {
    shared: Arc<(Mutex<SyncState>, Condvar)>,
    thread: Option<JoinHandle<()>>,
    spawn_failed: bool,
}

impl SyncWorker {
    fn new(file: Option<File>) -> Self {
        Self {
            shared: Arc::new((
                Mutex::new(SyncState {
                    file: file.map(Arc::new),
                    pending: None,
                    synced: Duration::ZERO,
                    error: None,
                    stop: false,
                }),
                Condvar::new(),
            )),
            thread: None,
            spawn_failed: false,
        }
    }

    /// Returns `false` if no background file/thread is available and the caller
    /// should fall back to a synchronous `mux.commit()`.
    fn request(&mut self, watermark: Duration) -> bool {
        {
            let mut state = self.shared.0.lock().unwrap_or_else(|p| p.into_inner());
            if state.file.is_none() || self.spawn_failed {
                return false;
            }
            state.pending = Some(state.pending.map_or(watermark, |cur| cur.max(watermark)));
        }
        if self.thread.is_none() {
            let shared = self.shared.clone();
            match thread::Builder::new()
                .name("isocast-fdatasync".into())
                .spawn(move || sync_loop(&shared))
            {
                Ok(handle) => self.thread = Some(handle),
                Err(_) => {
                    self.spawn_failed = true;
                    return false;
                }
            }
        }
        self.shared.1.notify_one();
        true
    }

    fn mark_synced(&self, watermark: Option<Duration>) {
        if let Some(watermark) = watermark {
            let mut state = self.shared.0.lock().unwrap_or_else(|p| p.into_inner());
            if watermark > state.synced {
                state.synced = watermark;
            }
        }
    }

    fn synced(&self) -> Duration {
        self.shared
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .synced
    }

    fn replace_file(&self, file: Option<File>) {
        self.shared.0.lock().unwrap_or_else(|p| p.into_inner()).file = file.map(Arc::new);
    }

    fn take_error(&self) -> Option<String> {
        self.shared
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .error
            .take()
    }

    fn stop(&mut self) -> Option<String> {
        {
            let mut state = self.shared.0.lock().unwrap_or_else(|p| p.into_inner());
            state.stop = true;
            state.pending = None;
        }
        self.shared.1.notify_all();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let mut state = self.shared.0.lock().unwrap_or_else(|p| p.into_inner());
        state.file = None;
        state.error.take()
    }
}

impl Drop for SyncWorker {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn sync_loop(shared: &(Mutex<SyncState>, Condvar)) {
    let (lock, ready) = shared;
    loop {
        let (file, watermark) = {
            let mut state = lock.lock().unwrap_or_else(|p| p.into_inner());
            while !state.stop && state.pending.is_none() {
                state = ready.wait(state).unwrap_or_else(|p| p.into_inner());
            }
            if state.stop {
                return;
            }
            let watermark = state.pending.take().unwrap_or(Duration::ZERO);
            let Some(file) = state.file.clone() else {
                continue;
            };
            (file, watermark)
        };
        let result = file.sync_data();
        let mut state = lock.lock().unwrap_or_else(|p| p.into_inner());
        match result {
            Ok(()) => {
                if watermark > state.synced {
                    state.synced = watermark;
                }
            }
            Err(err) => {
                state
                    .error
                    .get_or_insert_with(|| format!("syncing media: {err}"));
            }
        }
    }
}

pub struct Writer {
    spec: WriterSpec,
    encoder: Encoder,
    mux: Option<isocast_mux::Writer>,
    reservation: Option<Reservation>,
    syncer: SyncWorker,
    last_sync_request: Instant,
    last_synced_fragment: u64,
    keeper: Keeper,
    audio: Vec<AudioTrack>,
    start: Option<Time>,
    timescale: u32,
    last_video: Option<(Frame, u64)>,
    completed: u64,
    repeated: u64,
    intentional_drops: u64,
    prioritized: bool,
    end_at_last_picture: bool,
    first_video_packet: Option<Box<dyn FnOnce() + Send>>,
    failed: Option<String>,
}

impl Writer {
    pub fn new(spec: &WriterSpec) -> Result<Self> {
        if !matches!(spec.container, Container::Mov | Container::Mp4) {
            bail!("container: Linux recording supports mov, mp4");
        }
        if spec.video.encoder.codec != Codec::H264 || spec.video.encoder.effective_bit_depth() != 8
        {
            bail!("video.encoder: Linux recording supports h264 with bit_depth = 8 only");
        }
        if spec.audio.len() > 16 {
            bail!("audio: at most 16 mono/stereo AAC tracks are supported");
        }
        let encoder = Encoder::recording(
            spec.video.width,
            spec.video.height,
            spec.video.fps,
            spec.video.encoder.quality.value(),
        )?;
        let audio = spec
            .audio
            .iter()
            .enumerate()
            .map(|(index, track)| {
                AudioTrack::new(track.channels).with_context(|| format!("audio[{index}]"))
            })
            .collect::<Result<Vec<_>>>()?;
        let timescale = spec.video.fps * FRAME_DURATION as u32;
        // The native description is already known: no deferred video setup,
        // no unbounded queue of AAC waiting for the first picture. Creation is
        // exclusive; a collision never replaces an existing recording.
        let mux = isocast_mux::Writer::create(
            &spec.path,
            spec.container,
            spec.created,
            VideoConfig {
                codec: VideoCodec::H264,
                width: spec.video.width as u16,
                height: spec.video.height as u16,
                timescale,
                frame_duration: FRAME_DURATION as u32,
                decoder_config: encoder.decoder_config()?,
            },
            &audio
                .iter()
                .map(|track| track.config.clone())
                .collect::<Vec<_>>(),
            // Periodic fdatasync runs on `SyncWorker` below; explicit commit()
            // and finish() always flush synchronously inside isocast_mux.
            Config {
                sync_every: None,
                ..Config::default()
            },
        )
        .with_context(|| {
            format!(
                "could not create {} (any partial file is retained)",
                spec.path.display()
            )
        })?;
        let (reservation, sync_file) = Reservation::capture(&spec.path);
        Ok(Self {
            spec: spec.clone(),
            encoder,
            mux: Some(mux),
            reservation,
            syncer: SyncWorker::new(sync_file),
            last_sync_request: Instant::now(),
            last_synced_fragment: 0,
            keeper: Keeper::new(&spec.path),
            audio,
            start: None,
            timescale,
            last_video: None,
            completed: 0,
            repeated: 0,
            intentional_drops: 0,
            prioritized: false,
            end_at_last_picture: false,
            first_video_packet: None,
            failed: None,
        })
    }

    fn healthy(&self) -> Result<()> {
        if let Some(error) = &self.failed {
            bail!("file writer failed: {error}");
        }
        if let Some(error) = self.syncer.take_error() {
            bail!("file writer background sync failed: {error}");
        }
        if self.mux.is_none() {
            bail!("file writer is finished");
        }
        Ok(())
    }

    fn maybe_schedule_sync(&mut self) -> Result<()> {
        if self.failed.is_some() {
            return Ok(());
        }
        let Some(progress) = self.mux.as_ref().map(isocast_mux::Writer::progress) else {
            return Ok(());
        };
        let fragments = u64::from(progress.fragments);
        if fragments <= self.last_synced_fragment || self.last_sync_request.elapsed() < SYNC_EVERY {
            return Ok(());
        }
        self.last_synced_fragment = fragments;
        self.last_sync_request = Instant::now();
        let watermark = progress.committed.unwrap_or(Duration::ZERO);
        if !self.syncer.request(watermark)
            && let Some(mux) = &mut self.mux
        {
            let synced = mux.commit()?;
            self.last_synced_fragment = u64::from(synced.fragments);
            self.syncer.mark_synced(synced.committed);
        }
        Ok(())
    }

    fn keep_error<T>(&mut self, result: Result<T>) -> Result<T> {
        result.map_err(|error| {
            let error = error.context(format!("recording {}", self.spec.path.display()));
            if self.failed.is_none() {
                self.failed = Some(format!("{error:#}"));
            }
            error
        })
    }

    fn ticks(&self, pts: Time, rate: u32) -> Result<u64> {
        let start = self
            .start
            .context("timeline: start the file before appending")?;
        if pts < start {
            bail!("timeline.pts: must not precede the file start; clip upstream");
        }
        u64::try_from(pts.ticks_since(start, rate)).context("timeline.pts: invalid saved timestamp")
    }

    fn time_at(&self, ticks: u64) -> Result<Time> {
        let start = self.start.context("timeline: file has not started")?;
        let nanos = i128::from(start.as_nanos())
            + i128::from(ticks) * 1_000_000_000 / i128::from(self.timescale);
        Ok(Time::from_nanos(
            i64::try_from(nanos).context("timeline: endpoint exceeds master clock")?,
        ))
    }

    fn remaining_sample_budget(&self) -> usize {
        let mut used = self.completed;
        for track in &self.audio {
            used = used.saturating_add(track.packet_budget(track.input_frames));
        }
        let by_input =
            usize::try_from((mp4::MAX_SAMPLES as u64).saturating_sub(used)).unwrap_or(usize::MAX);
        match &self.mux {
            Some(mux) => by_input.min(mux.progress().remaining_samples),
            None => by_input,
        }
    }

    fn budget(&self, video: u64, changed_audio: Option<(usize, u64)>, tail: bool) -> Result<()> {
        let mut count = video + u64::from(tail);
        for (index, track) in self.audio.iter().enumerate() {
            let frames = changed_audio
                .filter(|(changed, _)| *changed == index)
                .map_or(track.input_frames, |(_, frames)| frames);
            if frames > 0 {
                count = count
                    .checked_add(track.packet_budget(frames))
                    .context("sample index budget overflow")?;
            }
        }
        if count > mp4::MAX_SAMPLES as u64 {
            bail!("sample index budget exhausted; finish and split before appending more input");
        }
        Ok(())
    }

    fn append_picture(&mut self, frame: &Frame, pts: Time, repeated: bool) -> Result<bool> {
        let ticks = self.ticks(pts, self.timescale)?;
        if self
            .last_video
            .as_ref()
            .is_some_and(|(_, last)| ticks <= *last)
        {
            bail!("video.pts: pictures must arrive in strictly increasing order");
        }
        if !self.prioritized
            && self.encoder.hardware_accelerated()
            && !repeated
            && self.completed > 0
            && PRIORITY_PRESSURE.load(Ordering::Relaxed) > 0
        {
            self.intentional_drops += 1;
            return Ok(false);
        }
        self.budget(self.completed + 1, None, !repeated)?;
        let dropped = self.encoder.dropped();
        self.encoder.encode(frame, pts, self.last_video.is_none())?;
        let Some(packet) = self.encoder.receive()? else {
            if self.encoder.dropped() > dropped {
                return Ok(false);
            }
            bail!("video.encoder: synchronous encode returned neither a picture nor a drop");
        };
        if packet.pts != pts || packet.dts != pts {
            bail!("video.encoder: reordered or mismatched packet timestamp");
        }
        self.mux
            .as_mut()
            .context("file is finished")?
            .video(VideoPacket {
                data: packet.data,
                pts: ticks,
                dts: ticks,
                sync: packet.keyframe,
                framing: Framing::LengthPrefixed,
            })?;
        self.last_video = Some((frame.clone(), ticks));
        self.completed += 1;
        self.repeated += u64::from(repeated);
        self.publish_first_packet();
        self.maybe_schedule_sync()?;
        Ok(true)
    }

    fn write_audio(&mut self, index: usize, packets: Vec<Packet>) -> Result<()> {
        let mux = self.mux.as_mut().context("file is finished")?;
        for packet in packets {
            mux.audio(index, packet.data, packet.time, packet.samples)?;
        }
        self.publish_first_packet();
        self.maybe_schedule_sync()?;
        Ok(())
    }

    fn append_samples(&mut self, index: usize, samples: &[f32], pts: Time) -> Result<bool> {
        let at = self.ticks(pts, RATE)?;
        let end = self
            .audio
            .get(index)
            .context("audio.track: no such track")?
            .validate(samples, at)?;
        if samples.is_empty() {
            return Ok(true);
        }
        let start = self.start.expect("validated start");
        if i128::from(start.as_nanos()) + i128::from(end) * 1_000_000_000 / i128::from(RATE)
            > i128::from(i64::MAX)
        {
            bail!("audio.samples: endpoint exceeds the master clock");
        }
        self.budget(self.completed, Some((index, end)), true)?;
        // Pad gaps up to MAX_FINISH_SILENCE in bounded MAX_BATCH steps without
        // allocating proportional to the gap. Callers (record/file.rs) treat
        // Ok(false) as a dropped batch rather than retrying, so only refuse
        // gaps exceeding MAX_FINISH_SILENCE (consuming none of `samples`).
        let mut padded = 0u64;
        while self.audio[index].input_frames < at && padded < MAX_FINISH_SILENCE {
            let gap = (at - self.audio[index].input_frames)
                .min(MAX_FINISH_SILENCE - padded)
                .min(MAX_BATCH as u64);
            let packets = self.audio[index].silence(gap as usize)?;
            self.write_audio(index, packets)?;
            padded += gap;
        }
        if self.audio[index].input_frames != at {
            return Ok(false);
        }
        let packets = self.audio[index].push(samples)?;
        self.write_audio(index, packets)?;
        Ok(true)
    }

    fn publish_first_packet(&mut self) {
        if self
            .mux
            .as_ref()
            .is_some_and(|mux| mux.progress().video_frames > 0)
            && let Some(notify) = self.first_video_packet.take()
        {
            notify();
        }
    }

    fn finish_tail(&mut self, end: Time) -> Result<()> {
        let start = self.start.context("timeline: file never started")?;
        let minimum = self
            .last_video
            .as_ref()
            .map_or(0, |(_, at)| *at + FRAME_DURATION);
        let audio_end = self
            .audio
            .iter()
            .map(|track| track.input_frames)
            .max()
            .unwrap_or(0);
        let ticks = if end == Time::MAX {
            minimum.max((audio_end * u64::from(self.timescale)).div_ceil(u64::from(RATE)))
        } else {
            if end < start {
                bail!("timeline.end: precedes the file start");
            }
            // Match record/file.rs file_end: round up once from the origin,
            // treating an end within 1 ns past a frame boundary as that
            // boundary so truncated tick arithmetic from another origin does
            // not add an extra frame.
            let frames = u64::try_from(end.ticks_since(start, self.spec.video.fps))
                .context("timeline.end: precedes the file start")?;
            let mut ticks = frames
                .checked_mul(FRAME_DURATION)
                .context("timeline.end: overflow")?;
            if self.time_at(ticks)?.as_nanos().saturating_add(1) < end.as_nanos() {
                ticks = ticks
                    .checked_add(FRAME_DURATION)
                    .context("timeline.end: overflow")?;
            }
            ticks
        };
        self.time_at(ticks)?;
        if ticks < minimum {
            bail!("video.end: would shorten the last accepted picture");
        }
        let target = (u128::from(ticks) * u128::from(RATE) / u128::from(self.timescale)) as u64;
        // Validate every track and the aggregate index budget before padding
        // or repeating anything. A bad end still finalizes the valid prefix.
        let mut count = self.completed;
        let repeat = !self.end_at_last_picture
            && self
                .last_video
                .as_ref()
                .is_some_and(|(_, at)| *at + FRAME_DURATION < ticks);
        count += u64::from(repeat);
        for track in &self.audio {
            // Capture can admit a chunk just before Stop fixes the cut.
            // Preserve its <=one-packet overhang, matching other writers.
            if track.input_frames.saturating_sub(target) > BLOCK {
                bail!(
                    "audio.end: precedes accepted PCM by more than one AAC packet; complete audio is retained"
                );
            }
            if target.saturating_sub(track.input_frames) > MAX_FINISH_SILENCE {
                bail!(
                    "audio.end: more than 10 seconds of missing tail; refusing unbounded finish work"
                );
            }
            count += track.packet_budget(target.max(track.input_frames));
        }
        if count > mp4::MAX_SAMPLES as u64 {
            bail!("timeline.end: padding would exhaust the sample index budget");
        }
        if repeat {
            let frame = self
                .last_video
                .as_ref()
                .expect("checked last picture")
                .0
                .clone();
            let pts = self.time_at(ticks - FRAME_DURATION)?;
            if !self.append_picture(&frame, pts, true)? {
                bail!("video.end: encoder dropped the final repeated picture");
            }
        }
        for index in 0..self.audio.len() {
            while self.audio[index].input_frames < target {
                let missing = (target - self.audio[index].input_frames).min(MAX_BATCH as u64);
                let packets = self.audio[index].silence(missing as usize)?;
                self.write_audio(index, packets)?;
            }
        }
        Ok(())
    }

    fn repaired(&self, progress: &Progress) -> RepairedFile {
        RepairedFile {
            fragments: progress.fragments,
            frames: Some(progress.video_frames),
            // The live watermark includes empty tracks. Do not misreport it
            // as the shortest track kept by terminal MP4 finalization.
            seconds: None,
            summary: format!(
                "video {} pictures; AAC packets {:?}; incomplete tail retained as a partial take",
                progress.video_frames, progress.audio_packets
            ),
        }
    }
}

impl FileWriter for Writer {
    type Frame = Frame;

    fn monitors_device(&self) -> bool {
        self.encoder.has_priority()
    }

    fn poll_device(&mut self) -> Result<()> {
        self.encoder.release_stale_pressure();
        Ok(())
    }

    fn end_at_last_picture(&mut self) {
        self.end_at_last_picture = true;
    }

    fn intentional_video_drops(&self) -> u64 {
        self.intentional_drops + self.encoder.intentional_video_drops()
    }

    fn prioritize_video(&mut self, canvas: CanvasId) {
        self.prioritized = true;
        self.encoder.prioritize_video(canvas);
    }

    fn skip_video(&mut self, _pts: Time) -> Result<()> {
        self.encoder.release_stale_pressure();
        Ok(())
    }

    fn start(&mut self, at: Time) -> Result<()> {
        let result = (|| {
            self.healthy()?;
            if self.start.is_some() || at.as_nanos() < 0 {
                bail!("timeline.start: start once with a nonnegative master-clock timestamp");
            }
            self.start = Some(at);
            Ok(())
        })();
        self.keep_error(result)
    }

    fn append_video(&mut self, frame: &Frame, pts: Time) -> Result<bool> {
        let result = self
            .healthy()
            .and_then(|()| self.append_picture(frame, pts, false));
        self.keep_error(result)
    }

    fn append_audio(&mut self, track: usize, samples: &[f32], pts: Time) -> Result<bool> {
        let result = self
            .healthy()
            .and_then(|()| self.append_samples(track, samples, pts));
        self.keep_error(result)
    }

    fn completed_video_frames(&self) -> Option<u64> {
        Some(self.completed)
    }
    fn hardware_accelerated(&self) -> Option<bool> {
        Some(self.encoder.hardware_accelerated())
    }

    fn on_first_video_packet(&mut self, notify: Box<dyn FnOnce() + Send>) -> bool {
        self.first_video_packet = Some(notify);
        self.publish_first_packet();
        true
    }

    fn finish(mut self, end: Time) -> Result<Finished> {
        // Release shared encoder pressure before finishing and never refuse
        // our own repeated tail picture on a secondary canvas.
        self.encoder.clear_priority();
        if self.failed.is_none() {
            let result = self.finish_tail(end);
            // Even a timestamp/encoder failure must finalize the packets
            // already saved, through the original handle and folder lease.
            let _ = self.keep_error(result);
        }
        // Even after a bad caller timestamp or video failure, flush every
        // accepted PCM prefix instead of stranding its final partial hop.
        for index in 0..self.audio.len() {
            let result = self.audio[index]
                .finish()
                .and_then(|packets| self.write_audio(index, packets));
            let _ = self.keep_error(result);
        }
        if let Some(error) = self.syncer.stop() {
            let _ = self.keep_error::<()>(Err(anyhow!("background sync failed: {error}")));
        }
        let progress = self
            .mux
            .take()
            .context("file is finished")?
            .finish()
            .with_context(|| {
                format!(
                    "{}: finalization failed; keep the file for fragment recovery",
                    self.spec.path.display()
                )
            })?;
        if let Some(error) = &self.failed {
            return Err(anyhow!(error.clone()).context(self.repaired(&progress)));
        }
        Ok(Finished {
            repeated: self.repeated,
            ..Finished::default()
        })
    }

    fn keep(&mut self, finishing: bool) -> Result<Option<Kept>> {
        let Some(mux) = &mut self.mux else {
            return Ok(None);
        };
        let kept = mux.keep(&mut self.keeper, finishing)?;
        if let Some(path) = kept.as_ref().and_then(|kept| kept.back.as_deref()) {
            self.reservation = None;
            let file = open_dir_and_child(path).map(|(_, _, file)| file);
            self.syncer.replace_file(file);
        }
        Ok(kept.map(|kept| Kept {
            message: kept.message,
            back: kept.back,
        }))
    }

    fn cancel(mut self) {
        if self.completed != 0 || self.audio.iter().any(|track| track.input_frames != 0) {
            // cancel is only for empty files. Preserve unexpectedly accepted
            // audio/video rather than deleting a take with real media.
            if let Err(error) = self.finish(Time::MAX) {
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "Linux writer: cancelled nonempty file retained: {error:#}"
                );
            }
            return;
        }
        let _ = self.syncer.stop();
        // Check (st_dev, st_ino) and the initial reservation header through the
        // pinned parent directory fd while `self.mux` still holds the folder
        // lease; retain the path if it was replaced or modified.
        match self.reservation.take().map(|r| r.unlink_if_unchanged()) {
            Some(Ok(true)) => {}
            Some(Ok(false)) | None => {
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "Linux writer: cancelled empty reservation retained (identity changed or unverified): {}",
                    self.spec.path.display()
                );
            }
            Some(Err(error)) => {
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "Linux writer: could not remove cancelled empty reservation {}: {error}",
                    self.spec.path.display()
                );
            }
        }
        drop(self.mux.take());
    }

    fn crash_safe(&self) -> bool {
        true
    }

    fn commit(&mut self) -> Result<Option<Duration>> {
        let result = (|| {
            self.healthy()?;
            // Partial PCM stays bounded to one hop; committed() never claims
            // that unencoded tail is recoverable.
            let progress = self.mux.as_mut().context("file is finished")?.commit()?;
            self.last_synced_fragment = u64::from(progress.fragments);
            self.last_sync_request = Instant::now();
            self.syncer.mark_synced(progress.committed);
            self.publish_first_packet();
            Ok(progress.committed)
        })();
        self.keep_error(result)
    }

    fn committed(&self) -> Option<Duration> {
        if self.failed.is_some() {
            return None;
        }
        let _ = self.mux.as_ref()?.progress().committed?;
        Some(self.syncer.synced())
    }

    fn needs_split(&self) -> bool {
        self.failed.is_none()
            && self.mux.is_some()
            && below_split_headroom(
                self.remaining_sample_budget(),
                self.spec.video.fps,
                self.audio.len(),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_engine::{AudioTrackSpec, FramePool as _, VideoTrackSpec};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::SystemTime;

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn spec() -> WriterSpec {
        let folder = std::env::temp_dir().join(format!(
            "isocast-linux-writer-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir(&folder).unwrap();
        WriterSpec {
            path: folder.join("take.mp4"),
            container: Container::Mp4,
            video: VideoTrackSpec {
                width: 32,
                height: 32,
                fps: 30,
                encoder: isocast_protocol::Encoder {
                    codec: Codec::H264,
                    ..Default::default()
                },
            },
            audio: vec![AudioTrackSpec { channels: 2 }],
            created: SystemTime::now(),
        }
    }

    #[test]
    fn gaps_tail_audio_and_empty_cancel_retain_owned_files() {
        let spec = spec();
        let mut writer = Writer::new(&spec).unwrap();
        assert!(
            Writer::new(&spec).is_err(),
            "must not overwrite a reservation"
        );
        let mut pool = crate::frames::FramePool::new(32, 32).unwrap();
        let frame = pool
            .draw(&mut |pixels, _| pixels.fill(255))
            .unwrap()
            .unwrap();
        let start = Time::from_nanos(1_000_000_000);
        writer.start(start).unwrap();
        assert!(writer.append_video(&frame, start).unwrap());
        assert!(writer.append_audio(0, &vec![0.0; 1600 * 2], start).unwrap());
        assert!(writer.append_video(&frame, start.add_ticks(2, 30)).unwrap());
        assert_eq!(writer.completed_video_frames(), Some(2));
        assert!(writer.commit().unwrap().is_some());
        let finished = writer.finish(start.add_ticks(4, 30)).unwrap();
        assert_eq!(
            finished,
            Finished {
                repeated: 1,
                ..Finished::default()
            }
        );
        let file =
            mp4::open_for_repair(spec.path.parent().unwrap(), spec.path.file_name().unwrap())
                .unwrap();
        let inspection = mp4::inspect(&file).unwrap().unwrap();
        assert!(inspection.complete);
        assert_eq!(inspection.media.pictures(), Some(3));
        assert!((inspection.media.shortest().unwrap() - 4.0 / 30.0).abs() < 0.0001);
        drop(file);
        let mut empty = spec.clone();
        empty.path = spec.path.with_file_name("empty.mp4");
        Writer::new(&empty).unwrap().cancel();
        assert!(
            !empty.path.exists(),
            "unmodified empty reservation should be removed"
        );
        // A replaced path at the same name is retained on cancel().
        let replaced = Writer::new(&empty).unwrap();
        std::fs::remove_file(&empty.path).unwrap();
        std::fs::write(&empty.path, b"someone else's file").unwrap();
        replaced.cancel();
        assert_eq!(std::fs::read(&empty.path).unwrap(), b"someone else's file");
        std::fs::remove_dir_all(spec.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn end_at_last_picture_one_ns_rounding_and_audio_gap() {
        let mut base = spec();
        base.video.fps = 60;
        let mut pool = crate::frames::FramePool::new(32, 32).unwrap();
        let frame = pool
            .draw(&mut |pixels, _| pixels.fill(64))
            .unwrap()
            .unwrap();
        let start = Time::from_nanos(1_000_000_000);

        // 1 ns past a frame boundary does not add a repeated frame.
        let mut writer = Writer::new(&base).unwrap();
        writer.start(start).unwrap();
        assert!(writer.append_video(&frame, start).unwrap());
        let done = writer
            .finish(start.add_ticks(1, 60) + Duration::from_nanos(1))
            .unwrap();
        assert_eq!(done.repeated, 0);

        // end_at_last_picture suppresses repeating the pre-outage frame, and a
        // 1-second audio gap (> 2 * MAX_BATCH) is padded without dropping PCM.
        let mut outage = base.clone();
        outage.path = base.path.with_file_name("outage.mp4");
        let mut writer = Writer::new(&outage).unwrap();
        writer.start(start).unwrap();
        assert!(writer.append_video(&frame, start).unwrap());
        assert!(
            writer
                .append_audio(0, &[f32::NAN, 0.0], start.add_ticks(RATE as u64, RATE))
                .unwrap()
        );
        writer.end_at_last_picture();
        let done = writer.finish(start.add_ticks(61, 60)).unwrap();
        assert_eq!(done.repeated, 0);
        std::fs::remove_dir_all(base.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn committed_fragments_survive_unfinished_drop() {
        let spec = spec();
        let mut writer = Writer::new(&spec).unwrap();
        let start = Time::from_nanos(0);
        writer.start(start).unwrap();
        // Accepted audio without a first video picture must still be safe.
        writer.append_audio(0, &vec![0.0; 4096 * 2], start).unwrap();
        writer.commit().unwrap();
        drop(writer);
        let mut file =
            mp4::open_for_repair(spec.path.parent().unwrap(), spec.path.file_name().unwrap())
                .unwrap();
        let recovered = mp4::recover(&mut file).unwrap().unwrap();
        assert!(
            recovered
                .tracks
                .iter()
                .any(|track| !track.video && track.samples == 4)
        );
        assert!(mp4::inspect(&file).unwrap().unwrap().complete);
        drop(file);
        std::fs::remove_dir_all(spec.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn aac_priming_matches_independent_decoded_impulse() {
        let spec = spec();
        let mut writer = Writer::new(&spec).unwrap();
        let mut pool = crate::frames::FramePool::new(32, 32).unwrap();
        let frame = pool.draw(&mut |pixels, _| pixels.fill(0)).unwrap().unwrap();
        let start = Time::from_nanos(0);
        writer.start(start).unwrap();
        for index in 0..30 {
            assert!(
                writer
                    .append_video(&frame, start.add_ticks(index, 30))
                    .unwrap()
            );
        }
        let impulse = 12_000usize;
        let mut samples = vec![0.0; RATE as usize * 2];
        samples[impulse * 2] = 0.8;
        samples[impulse * 2 + 1] = 0.8;
        for (index, chunk) in samples.chunks(1024 * 2).enumerate() {
            assert!(
                writer
                    .append_audio(0, chunk, start.add_ticks(index as u64 * 1024, RATE))
                    .unwrap()
            );
        }
        writer.finish(start.add_ticks(1, 1)).unwrap();
        // Independent decoder: this catches a wrong native delay even when
        // the mux's duration arithmetic is internally self-consistent.
        let decoded = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(&spec.path)
            .args([
                "-map", "0:a:0", "-ac", "1", "-ar", "48000", "-f", "f32le", "-",
            ])
            .output()
            .expect("ffmpeg is required for the Linux codec qualification tests");
        assert!(
            decoded.status.success(),
            "{}",
            String::from_utf8_lossy(&decoded.stderr)
        );
        assert_eq!(decoded.stdout.len() % 4, 0);
        let (peak, value) = decoded
            .stdout
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .map(|(index, bytes)| (index, f32::from_le_bytes(*bytes).abs()))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .expect("decoded PCM");
        assert!(value > 0.1, "impulse was lost: peak {value}");
        assert!(
            peak.abs_diff(impulse) <= 4,
            "AAC priming is wrong: impulse at {peak}, expected {impulse} ±4 samples"
        );
        std::fs::remove_dir_all(spec.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn split_headroom_covers_video_and_all_audio_tracks() {
        // 70 s at 60 fps (+1 tail repeat) = 4201; 70 s of 48 kHz AAC = 3282/track.
        assert!(!below_split_headroom(7_483, 60, 1));
        assert!(below_split_headroom(7_482, 60, 1));
        assert!(!below_split_headroom(56_713, 60, 16));
        assert!(below_split_headroom(56_712, 60, 16));
        assert!(below_split_headroom(0, 30, 0));
    }
}
