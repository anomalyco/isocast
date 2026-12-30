//! The live engine: a setup's sources, the program and the mix running all
//! the time, as in OBS, with recordings and other outputs (a stream, the
//! app's preview) attaching and detaching while it runs.
//!
//! Sources open in the background as the setup changes; layout, scene and
//! filter changes show at the next program frame. A recording keeps the
//! sources it records (and the canvas) as they were when it started, and
//! changes to them apply once it ends.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::Local;
use isocast_protocol::api::{
    AudioLevel, ChannelLevel, EngineInfo, ScenesInfo, SourceRun, SourceStatus,
};
use isocast_protocol::cover::{MICROPHONE_KINDS, SCREEN_KINDS};
use isocast_protocol::manifest::{SessionStatus, VideoFaultKind, VideoRecoveryScope};
use isocast_protocol::{
    Canvas, CanvasId, Codec, HiddenApp, Monitoring, PROGRAM, Setup, SourceKind, Transition,
    TransitionKind,
};

use super::disk::{DiskMeter, DiskProbe};
use super::file::{
    Done, IsoDemand, IsoFault, IsoStallTimer, Split, file_end, split_channel, write_files,
};
use super::frame_stream::{self, FrameFeed};
use super::iso_frames::IsoFrames;
use super::mix::{
    MIX_DELAY, MicFrame, MixEdit, MixWake, MixWakers, Mixer, ProgramAudio, SourceMeter, StereoMeter,
};
use super::monitor::{Closing, Monitor, MonitorSlot, Tap};
use super::pointer_log::PointerLog;
use super::program::{self, Compositor, DrawOutputs, Feed};
use super::scene_feeds::{self, SceneFeeds};
use super::scenes::{SceneInput, SceneThread};
use super::shared_frames::{self, SharedFeed};
use super::timings::CompositorTimings;
#[cfg(all(test, target_os = "macos"))]
use super::write_manifest;
use super::{
    AUDIO_TAIL, COMMIT_TIMEOUT, CaptureReport, DiskReport, FIRST_FRAME_TIMEOUT, FilePlan,
    FolderLock, Formats, Lock, MIN_FREE_BYTES, MIN_FREE_SECONDS, MIN_TAKE, MIX_QUEUE_DEPTH,
    MONITOR_FPS, NoPicture, OnAir, Output, PROGRAM_WARM_TIMEOUT, Packet, RecordOptions, Report,
    SPACE_CHECK_INTERVAL, SPEED_MARGIN, SPLIT_LEAD, STALL_AFTER, START_DELAY, STATUS_INTERVAL,
    SessionControl, Shared, Slots, SourceFilters, SplitRefused, SplitTake, Take, WriterInputs,
    check_recording_formats, create_writers, expand_home, interrupted_note, interrupted_sessions,
    is_program, live_status, next_recording, plan_take, sidechain_sources, take_manifest,
    wait_for_first_picture, wait_for_frame,
};
use super::{AudioStopped, audio_stop_errors, file_audio_stops};
use crate::audio_clock::AudioClock;
use crate::audio_filter::AudioStage;
use crate::cover::{CameraCover, Cover, CoverShown};
use crate::critical::Critical;
use crate::gpu::{Completion, Gpu, PendingFrame};
use crate::source::{self, ActiveConsumer, Audio, AudioFeed, FrameSlot, Timeline, Video};
use crate::transition::stinger_id;
use crate::{FileWriter, Platform, SAMPLE_RATE, Time, space};
use isocast_protocol::manifest::SessionManifest;

/// How often audio levels are measured and reported, and failed sources
/// noticed.
const HOUSEKEEPING_INTERVAL: Duration = Duration::from_millis(50);
/// How long the studio-mode preview (and the program, when nothing records
/// or streams it) keeps being drawn after a client last asked for it.
const PREVIEW_HOLD: Duration = Duration::from_secs(3);
/// How often a wait for a monitor's frame looks its target up again.
const SLOT_RECHECK: Duration = Duration::from_millis(250);
/// How often sources that failed (a device unplugged, a permission not
/// yet granted) are tried again.
const RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// How long a source's audio must keep missing the mix before clients are
/// told.
const LATE_AUDIO_AFTER: Duration = Duration::from_secs(2);
/// How long the bad-sample warning stays up after the last invalid or
/// above-+24 dBFS sample before clearing on its own.
const BAD_SAMPLES_HOLD: Duration = Duration::from_secs(60);
/// How long a running video source may go without delivering a frame before
/// carrying a warning.
const NO_VIDEO_FRAME_AFTER: Duration = Duration::from_secs(5);
/// How long a recording waits for sources it needs that are still opening.
const SOURCE_WAIT: Duration = Duration::from_secs(15);
/// How long a disk's measured write speed is trusted.
const SPEED_TTL: Duration = Duration::from_secs(600);
/// Audio this much before an output's start is still sent, so a file can
/// trim its first chunk to the start.
const AUDIO_LEAD: Duration = Duration::from_millis(100);

/// Something that happened in the engine, for clients.
#[derive(Debug, Clone)]
pub enum EngineEvent {
    /// Fresh measurements only, about 20 times a second. Snapshots also
    /// include the last reading of a reader between packets.
    Levels {
        levels: Vec<AudioLevel>,
        /// Fixed-size capture windows for Mic watch, never sent to clients.
        mic_frames: Vec<(String, MicFrame)>,
    },
    /// A source started opening, is running, or failed.
    Source(SourceStatus),
    /// Something needs attention.
    Warning(String),
    WorkerFailed {
        name: String,
        message: String,
        /// Shared control state may be half-updated: recordings must be
        /// finalized by the emergency path.
        broken: bool,
    },
}

/// Called with what happens in the engine, from its threads.
pub type OnEngineEvent = Arc<dyn Fn(EngineEvent) + Send + Sync>;

/// Where packets from one producer (a source's audio, the program's frames,
/// the mix) go: outputs that come and go while it runs.
/// Like [`Critical`], backed by `std::sync::Mutex` for hot packet-routing
/// lists that do not wait on a condvar.
struct RouteLock<T> {
    broken: AtomicBool,
    lock: std::sync::Mutex<T>,
}

struct RouteGuard<'a, T> {
    panicking: bool,
    guard: std::sync::MutexGuard<'a, T>,
    broken: &'a AtomicBool,
}

impl<T> std::ops::Deref for RouteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> std::ops::DerefMut for RouteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

impl<T> Drop for RouteGuard<'_, T> {
    fn drop(&mut self) {
        if !self.panicking && std::thread::panicking() {
            self.broken.store(true, Ordering::SeqCst);
        }
    }
}

impl<T> RouteLock<T> {
    fn new(value: T) -> Self {
        Self {
            broken: AtomicBool::new(false),
            lock: std::sync::Mutex::new(value),
        }
    }

    fn lock(&self) -> RouteGuard<'_, T> {
        RouteGuard {
            panicking: std::thread::panicking(),
            guard: self
                .lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            broken: &self.broken,
        }
    }

    fn read(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn is_broken(&self) -> bool {
        self.broken.load(Ordering::SeqCst)
    }
}

pub(crate) struct Routes<F> {
    list: RouteLock<Vec<Route<F>>>,
    next: AtomicU64,
    mix_wakers: MixWakers,
}

struct Route<F> {
    key: u64,
    output: super::tap::Output<F>,
    track: usize,
    /// Packets from before this are left out (audio from a little before,
    /// so the first chunk can be trimmed to the start).
    from: Time,
    /// Audio filters this output's copy goes through.
    filter: Option<AudioStage>,
    /// Counts packets the output missed because it had fallen behind, for
    /// outputs that report them.
    missed: Option<Arc<AtomicU64>>,
    gap: Option<source::GapCallback>,
    /// A file writer: raw ISO on a source, program recording on a mix.
    /// Neither a mixer input nor a live tap, even with a sync channel.
    recording_audio: bool,
}

impl<F> Default for Routes<F> {
    fn default() -> Self {
        Self {
            list: RouteLock::new(Vec::new()),
            next: AtomicU64::new(0),
            mix_wakers: MixWakers::default(),
        }
    }
}

impl<F> Routes<F> {
    pub(super) fn watch_add(&self, wake: &Arc<MixWake>) {
        self.mix_wakers.watch(wake);
    }

    pub(super) fn earliest_from(&self) -> Option<Time> {
        self.list.read().iter().map(|route| route.from).min()
    }
}

impl<F: Clone> Routes<F> {
    /// Send packets from `from` on to `output` (as `track`, for audio),
    /// through `filter` if given. Returns a key to remove it with.
    pub(super) fn add(
        &self,
        output: impl Into<super::tap::Output<F>>,
        track: usize,
        from: Time,
        filter: Option<AudioStage>,
    ) -> u64 {
        self.add_counted(output.into(), track, from, filter, None, false)
    }

    /// As [`Routes::add`], counting in `missed` the packets the output
    /// misses because its queue is full.
    fn add_counted(
        &self,
        output: super::tap::Output<F>,
        track: usize,
        from: Time,
        filter: Option<AudioStage>,
        missed: Option<Arc<AtomicU64>>,
        recording_audio: bool,
    ) -> u64 {
        self.add_audio_route(output, track, from, filter, (missed, None), recording_audio)
    }

    fn add_audio_route(
        &self,
        output: super::tap::Output<F>,
        track: usize,
        from: Time,
        filter: Option<AudioStage>,
        (missed, gap): (Option<Arc<AtomicU64>>, Option<source::GapCallback>),
        recording_audio: bool,
    ) -> u64 {
        let key = self.next.fetch_add(1, Ordering::Relaxed);
        self.list.lock().push(Route {
            key,
            output,
            track,
            from,
            filter,
            missed,
            gap,
            recording_audio,
        });
        self.mix_wakers.notify();
        key
    }

    pub(super) fn add_file_audio(
        &self,
        output: super::tap::Sender<F>,
        track: usize,
        from: Time,
        filter: Option<AudioStage>,
        missed: Arc<AtomicU64>,
        plan: &FilePlan,
    ) -> u64
    where
        F: Send + 'static,
    {
        let tx = output.clone();
        let overflow = missed.clone();
        let gap: source::GapCallback = Box::new(move |until, duration| {
            // If even this marker cannot fit, retain its loss via the
            // writer's existing queue-overflow counter.
            if matches!(
                tx.try_send(Packet::AudioGap {
                    track,
                    from: until - duration,
                    until
                }),
                Err(TrySendError::Full(_))
            ) {
                overflow.fetch_add(1, Ordering::Relaxed);
            }
        });
        // Regular queue loss is already detected by continuous tracks.
        // Sparse tracks count explicit losses, never silence itself.
        self.add_audio_route(
            output.into(),
            track,
            from,
            filter,
            (plan.audio_timing[track].sparse.then_some(missed), Some(gap)),
            true,
        )
    }

    /// Loss follows the same active audio routes as the samples, but does
    /// not depend on silence detection or space in the mixer's input queue.
    pub(super) fn source_gap(&self, until: Time, duration: Duration) {
        for route in self.list.read().iter() {
            if until > route.from
                && let Some(report) = &route.gap
            {
                report(until, duration.min(until.saturating_since(route.from)));
            }
        }
    }

    pub(crate) fn remove(&self, key: u64) {
        self.list.lock().retain(|route| route.key != key);
    }

    pub(super) fn add_mix_input(
        &self,
        output: Output<F>,
        track: usize,
        mixed: bool,
        id: &str,
        control: Arc<SessionControl>,
        program: Arc<ProgramAudio<F>>,
    ) -> u64
    where
        F: Send + 'static,
    {
        let gap = mixed.then(|| {
            let id = id.to_owned();
            Box::new(move |until, duration| {
                let settings = control.audio_settings(&id).unwrap_or_default();
                if !settings.muted && settings.in_program() {
                    program.source_gap(&id, until, duration);
                }
            }) as source::GapCallback
        });
        self.add_audio_route(
            output.into(),
            track,
            Time::from_nanos(0),
            None,
            (None, gap),
            false,
        )
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.list.read().is_empty()
    }

    /// Whether any active route feeds a recording file writer.
    fn has_recording_audio(&self) -> bool {
        self.list.read().iter().any(|route| route.recording_audio)
    }

    /// Drop every output, so their receivers see the producer is gone.
    fn clear(&self) {
        self.list.lock().clear();
    }

    /// Send a frame to every output. One that has fallen behind misses it
    /// rather than holding up the others.
    #[cfg(test)]
    pub(crate) fn video(&self, frame: &F, pts: Time, canvas: Option<CanvasId>) {
        self.video_retained(frame, pts, canvas, 0, |frame, _| Some(frame.clone()));
    }

    pub(crate) fn video_retained(
        &self,
        frame: &F,
        pts: Time,
        canvas: Option<CanvasId>,
        cover: u64,
        retain: fn(&F, crate::FrameUse) -> Option<F>,
    ) {
        for route in self.list.read().iter() {
            if pts >= route.from {
                let sent = route.output.video(frame, pts, cover, retain);
                if matches!(&sent, Err(TrySendError::Full(_)))
                    && route.output.is_recording()
                    && let Some(canvas) = canvas
                {
                    crate::governor::protected_loss(canvas, 1);
                }
                if let (Err(TrySendError::Full(_)), Some(missed)) = (sent, &route.missed) {
                    missed.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    /// Send a chunk of audio to every output, filtered for those that
    /// filter it (placed back by the filters' delay, so it stays in sync).
    pub(crate) fn audio(&self, samples: &Arc<[f32]>, pts: Time, mic_cut: Option<i64>) {
        self.audio_to(samples, None, pts, None, 0, mic_cut);
    }

    /// Deliver only to files. For a stopping mix's tail, report whether
    /// live taps need the same block at its original jitter-buffer deadline.
    pub(super) fn audio_recordings(&self, samples: &Arc<[f32]>, pts: Time) -> bool {
        self.audio_to(samples, None, pts, Some(true), 0, None)
    }

    pub(super) fn audio_to(
        &self,
        samples: &Arc<[f32]>,
        vod: Option<&Arc<[f32]>>,
        pts: Time,
        recording: Option<bool>,
        cover: u64,
        mic_cut: Option<i64>,
    ) -> bool {
        let mut live = false;
        for route in self.list.lock().iter_mut() {
            live |= !route.recording_audio;
            if recording.is_some_and(|recording| recording != route.recording_audio) {
                continue;
            }
            if pts + AUDIO_LEAD < route.from {
                continue;
            }
            let packet = match &mut route.filter {
                None => Packet::Audio {
                    cover,
                    mic_cut,
                    track: route.track,
                    samples: samples.clone(),
                    vod: if route.output.is_recording() {
                        None
                    } else {
                        vod.cloned()
                    },
                    pts,
                },
                Some(stage) => {
                    let (filtered, latency) = stage.process(samples);
                    let delay = latency as i64 * 1_000_000_000 / i64::from(SAMPLE_RATE);
                    Packet::Audio {
                        cover,
                        mic_cut: None, // Filtered ISO only.
                        track: route.track,
                        samples: filtered.into(),
                        vod: None,
                        pts: Time::from_nanos(pts.as_nanos() - delay),
                    }
                }
            };
            if let (Err(TrySendError::Full(_)), Some(missed)) =
                (route.output.try_send(packet), &route.missed)
            {
                missed.fetch_add(1, Ordering::Relaxed);
            }
        }
        live
    }
}

/// A live frame as a JPEG.
pub struct JpegFrame {
    /// Orders frames: the frame's time on the host clock, in nanoseconds.
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub jpeg: Vec<u8>,
    /// For the program and the preview: the setup revision it was drawn
    /// from.
    pub revision: Option<u64>,
    /// And the layout generation it was drawn at.
    pub layout_generation: Option<u64>,
}

/// The program's video and audio for an output like a stream: a frame
/// per canvas tick and the program mix (stereo, track 0), from the next
/// frame on, until dropped.
pub struct ProgramTap<F: Clone> {
    pub packets: super::tap::Packets<F>,
    /// Old program frames evicted because the reader fell behind.
    pub missed_frames: Arc<AtomicU64>,
    /// Mix chunks lost to a full tap, counted even while its encoder stalls.
    pub missed_audio_chunks: Arc<AtomicU64>,
    video: Arc<Routes<F>>,
    audio: Arc<Routes<F>>,
    keys: (Option<u64>, u64),
}

impl<F: Clone> Drop for ProgramTap<F> {
    fn drop(&mut self) {
        if let Some(key) = self.keys.0 {
            self.video.remove(key);
        }
        self.audio.remove(self.keys.1);
    }
}

/// A monitor-only mix. Its raw input routes and DSP state never belong to
/// the recording mixer, and its queues cannot backpressure those routes.
pub(crate) struct MonitorAudio<F: Clone> {
    pub packets: mpsc::Receiver<Packet<F>>,
    stop: Arc<AtomicBool>,
    routes: Arc<Lock<Vec<MonitorRoute<F>>>>,
    thread: Option<JoinHandle<()>>,
}

struct MonitorRoute<F> {
    id: String,
    source: Arc<Routes<F>>,
    key: u64,
}

impl<F: Clone> Drop for MonitorAudio<F> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for route in self.routes.lock().drain(..) {
            route.source.remove(route.key);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A way to re-tap the program without keeping a route (and the compositor)
/// active. This keeps the inner state, not the Engine: dropping the Engine
/// still stops it, which a parked encoder can observe without a receiver.
#[derive(Clone)]
pub(crate) struct ProgramTapSource<P: Platform>(Arc<Inner<P>>, CanvasId);

impl<P: Platform> ProgramTapSource<P> {
    pub(crate) fn platform(&self) -> &P {
        &self.0.platform
    }
    pub(crate) fn stopped(&self) -> bool {
        self.0.stopping.load(Ordering::SeqCst)
            || self
                .0
                .output(self.1)
                .is_none_or(|output| output.program.stopped().is_some())
    }
    pub(crate) fn cover(&self) -> &Cover {
        &self.0.control.cover
    }

    pub(crate) fn tap(
        &self,
        depth: usize,
        missed_audio_chunks: Arc<AtomicU64>,
    ) -> Result<ProgramTap<P::Frame>> {
        self.tap_inner(depth, missed_audio_chunks, true)
    }

    pub(crate) fn monitor_audio(&self, depth: usize) -> Result<MonitorAudio<P::Frame>> {
        let inner = &self.0;
        let state = inner.state.read();
        let program = state
            .mixers
            .get(&CanvasId::Main)
            .context("program audio mixer is not running")?;
        let epoch = program.shared.epoch;
        let from = inner.platform.now().ticks_since(epoch, SAMPLE_RATE).max(0);
        let setup = state.setup.clone();
        let mut revision = state.revision;
        let inputs = program.inputs.clone();
        let program_shared = program.shared.clone();
        drop(state);

        // Independent definitions/reports as well as independent filter instances:
        // a monitor plugin failure must not change the recording chain's state.
        let filters = Arc::new(crate::audio_filter::LiveAudioFilters::default());
        filters.set(&setup);
        let settings = |id: &str| {
            setup
                .source(id)
                .map(|source| source.audio)
                .unwrap_or_default()
        };
        let mixed = inputs
            .iter()
            .filter(|(_, _, mixed)| *mixed)
            .map(|(id, channels, _)| (id.clone(), *channels, settings(id)))
            .collect();
        // Same bounded capture-burst reserve as the program mixer; this
        // optional copy never waits on it and never changes the record queue.
        let (input, received) = sync_channel(MIX_QUEUE_DEPTH);
        let (output, packets) = sync_channel(depth);
        let mut mixer = Mixer::new(
            mixed,
            setup.audio.pan_law,
            received,
            Arc::default(),
            inner.main.program_audio.clone(),
        );
        for (id, channels, _) in inputs.iter().filter(|(_, _, mixed)| !*mixed) {
            mixer.add_key(id.clone(), *channels, settings(id));
        }
        mixer.set_primary(false);
        mixer.set_filters(filters.clone());
        let missed = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let mut tap = MonitorAudio {
            packets,
            stop: stop.clone(),
            routes: Arc::default(),
            thread: None,
        };
        // Filter creation happens outside engine state. Revalidate and bind
        // under the same read guard, so a source reopen cannot race the adds.
        let state = inner.state.read();
        if !state.mixers.get(&CanvasId::Main).is_some_and(|mixer| {
            Arc::ptr_eq(&mixer.shared, &program_shared) && mixer.inputs == inputs
        }) {
            bail!("program audio changed while opening monitor; reoffer");
        }
        for (track, (id, ..)) in inputs.iter().enumerate() {
            let source = state
                .sources
                .get(id)
                .and_then(|source| source.audio.as_ref())
                .context("program audio source is unavailable")?
                .routes
                .clone();
            let key = source.add_counted(
                // A bounded raw-audio channel, not a file writer. This
                // variant's is_recording() is true, but only program VIDEO
                // routes use that test; recording_audio stays false here.
                input.clone().into(),
                track,
                Time::from_nanos(0),
                None,
                Some(missed.clone()),
                false,
            );
            tap.routes.lock().push(MonitorRoute {
                id: id.clone(),
                source,
                key,
            });
        }
        drop(state);
        drop(input);
        let routes = tap.routes.clone();
        let inner = inner.clone();
        tap.thread = Some(thread::Builder::new().name("monitor-mix".into()).spawn(move || {
            // Deliberately not platform.audio_thread(): this optional copy must
            // not compete at the recording mix's audio scheduling priority.
            let mut refreshed = std::time::Instant::now();
            let mut warned = false;
            let alive = || {
                if stop.load(Ordering::SeqCst) || inner.stopping.load(Ordering::SeqCst)
                    || program_shared.end() != Time::MAX {
                    return false;
                }
                if !warned && missed.load(Ordering::Relaxed) != 0 {
                    warned = true;
                    isocast_diagnostics::diagnostic!("warn"; "WHEP monitor input queue overflow; monitor audio may contain gaps");
                }
                if refreshed.elapsed() >= Duration::from_millis(100) {
                    refreshed = std::time::Instant::now();
                    // Never wait for a setup change while holding the monitor.
                    let Some(state) = inner.state.try_read() else { return true };
                    // Re-tap the independent monitor when the live mixer
                    // changes inputs in place.
                    if state.mixers.get(&CanvasId::Main).is_none_or(|m| m.inputs != inputs) {
                        return false;
                    }
                    {
                        let routes = routes.lock();
                        if stop.load(Ordering::SeqCst) { return false; }
                        for route in routes.iter() {
                            let Some(audio) = state.sources.get(&route.id).and_then(|source| source.audio.as_ref()) else {
                                return false;
                            };
                            if !Arc::ptr_eq(&audio.routes, &route.source) { return false; }
                        }
                    }
                    let changed = (revision != state.revision).then(|| state.setup.clone());
                    revision = state.revision;
                    drop(state);
                    if let Some(setup) = changed { filters.set(&setup); }
                }
                true
            };
            if let Err(message) = isocast_diagnostics::contain("WHEP monitor mix", || {
                mixer.run_monitor(&inner.platform, epoch, from, &inner.control, output, alive);
            }) {
                isocast_diagnostics::diagnostic!("warn"; "WHEP monitor mix ended: {message}");
            }
        })?);
        Ok(tap)
    }

    fn tap_inner(
        &self,
        depth: usize,
        missed_audio_chunks: Arc<AtomicU64>,
        video: bool,
    ) -> Result<ProgramTap<P::Frame>> {
        let inner = &self.0;
        // Serialize acquiring the canvas with update's refusal check.
        let _state = inner.state.lock();
        if inner.stopping.load(Ordering::SeqCst) {
            bail!("engine stopped");
        }
        let output = inner
            .output(self.1)
            .ok_or_else(|| anyhow::anyhow!("{}", canvas_off(self.1)))?;
        if video && let Some(reason) = output.program.stopped() {
            bail!(
                "{} output has failed: {reason}",
                canvas_program_words(self.1)
            );
        }
        let from = inner.platform.now();
        let missed_frames = Arc::new(AtomicU64::new(0));
        let (tx, packets) = super::tap::channel(depth, missed_frames.clone());
        let keys = (
            video.then(|| {
                output.program_video.add_counted(
                    tx.clone().into(),
                    0,
                    from,
                    None,
                    Some(missed_frames.clone()),
                    false,
                )
            }),
            output.program_audio.routes.add_counted(
                tx.into(),
                0,
                from,
                None,
                Some(missed_audio_chunks.clone()),
                false,
            ),
        );
        Ok(ProgramTap {
            packets,
            missed_frames,
            missed_audio_chunks,
            video: output.program_video.clone(),
            audio: output.program_audio.routes.clone(),
            keys,
        })
    }
}

/// A running engine. Dropping it stops everything.
pub struct Engine<P: Platform> {
    inner: Arc<Inner<P>>,
    threads: Lock<Vec<JoinHandle<()>>>,
}

struct Inner<P: Platform> {
    emergency: AtomicBool,
    worker_errors: Lock<Vec<String>>,
    platform: P,
    control: Arc<SessionControl>,
    timeline: Arc<Timeline>,
    /// The engine clock's zero: program frames are on its canvas grid and
    /// the mix counts samples from it. `i64::MIN` until it starts.
    epoch: AtomicI64,
    on_event: Option<OnEngineEvent>,
    stopping: AtomicBool,
    state: Critical<State<P>>,
    /// Whether the reconciler still needs to inspect `state.setup`.
    wanted: Critical<bool>,
    /// Native opens cannot be cancelled while macOS presents a prompt.
    /// Keep one in flight per source (including removed/changed sources).
    opening: Lock<HashSet<String>>,
    /// Physical camera and microphone ids claimed by running/opening sources,
    /// so USB port-change fallback never steals a device another source uses.
    device_claims: Arc<Lock<crate::device_match::DeviceClaims>>,
    wake: std::sync::Condvar,
    /// Event-driven wait counters (leaf lock: never hold while locking another mutex).
    wait_state: std::sync::Mutex<WaitState>,
    wait_cv: std::sync::Condvar,
    main: CanvasOutput<P>,
    /// The extra canvases' outputs (`[vertical]`, `[[canvases]]`, #84),
    /// each created when a setup first enables it. They share captured
    /// sources and, when their routing is identical, the main mix.
    extras: ExtraOutputs<P>,
    /// Scenes drawn for monitors on air or not (`scene:ID` targets:
    /// projectors and the multiview), off the program's thread.
    scene_feeds: Arc<SceneFeeds<P::Frame>>,
    /// A camera-only source is needed only while that output is running.
    camera_source: Lock<Option<String>>,
    camera_cover: Arc<CameraCover>,
    program_meter: Arc<StereoMeter>,
    /// Monitors' H.264 streams, by what they show.
    frame_streams: Arc<frame_stream::Streams>,
    opus_stream: Lock<Option<std::sync::Weak<super::opus_stream::Shared>>>,
    monitor: Arc<MonitorSlot>,
    /// The loudest levels since a recording's status last read them.
    loudest: Critical<BTreeMap<String, (f64, f64)>>,
    recording: AtomicBool,
    /// Audio sources that stopped (and came back) while a recording runs,
    /// for its manifests and report; `None` while none runs.
    audio_stops: Lock<Option<Vec<AudioStopped>>>,
    /// Counts changes to `audio_stops`, so the recording rewrites its
    /// manifest when one comes.
    audio_stop_changes: AtomicU64,
    /// Measured write speeds by filesystem device (or folder path when the
    /// device cannot be identified), and when.
    speeds: Lock<HashMap<SpeedKey, (Time, f64)>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum SpeedKey {
    Device(u64),
    Path(PathBuf),
}

impl SpeedKey {
    fn of(folder: &Path) -> Self {
        match space::device(folder) {
            Some(dev) => Self::Device(dev),
            None => Self::Path(folder.to_path_buf()),
        }
    }
}

/// The most extra canvases an engine makes outputs for in its life (a
/// canvas turned off keeps its output, as ids stay put).
const MAX_ENGINE_CANVASES: usize = 2 * isocast_protocol::MAX_EXTRA_CANVASES;

/// The engine's extra canvases' outputs, by id. Insert-only, so a
/// reference to one lives as long as the engine: a canvas turned off keeps
/// its output, disabled, and gets it back when it is turned on again.
struct ExtraOutputs<P: Platform>([OnceLock<ExtraOutput<P>>; MAX_ENGINE_CANVASES]);

struct ExtraOutput<P: Platform> {
    id: CanvasId,
    output: CanvasOutput<P>,
    /// Its arrangements of the scenes drawn for monitors
    /// (`<id>-scene:ID`: scene projectors on this canvas, #96).
    scene_feeds: Arc<SceneFeeds<P::Frame>>,
}

impl<P: Platform> ExtraOutputs<P> {
    fn new() -> Self {
        Self(std::array::from_fn(|_| OnceLock::new()))
    }

    /// Canvas `id`'s output, enabled or not, if it was ever made.
    fn get(&self, id: CanvasId) -> Option<&ExtraOutput<P>> {
        self.0
            .iter()
            .map_while(OnceLock::get)
            .find(|extra| extra.id == id)
    }

    /// Canvas `id`'s output, made by `make` if it has none yet.
    fn get_or_init(
        &self,
        id: CanvasId,
        make: impl Fn() -> ExtraOutput<P>,
    ) -> Result<&ExtraOutput<P>, String> {
        for slot in &self.0 {
            let extra = slot.get_or_init(&make);
            if extra.id == id {
                return Ok(extra);
            }
        }
        Err(format!(
            "canvas {id:?}: this engine has made outputs for {MAX_ENGINE_CANVASES} canvases \
             already; restart the engine to use more"
        ))
    }

    /// Every extra canvas's output made so far.
    fn iter(&self) -> impl Iterator<Item = &ExtraOutput<P>> {
        self.0.iter().map_while(OnceLock::get)
    }
}

/// How messages name canvas `canvas`: "vertical canvas", "canvas \"x\"".
pub(crate) fn canvas_words(canvas: CanvasId) -> String {
    match canvas {
        CanvasId::Main => "main canvas".into(),
        CanvasId::Vertical => "vertical canvas".into(),
        other => format!("canvas {other:?}"),
    }
}

/// How messages name canvas `canvas`'s program: "program", "vertical
/// program", "canvas \"x\"'s program".
pub(crate) fn canvas_program_words(canvas: CanvasId) -> String {
    match canvas {
        CanvasId::Main => "program".into(),
        CanvasId::Vertical => "vertical program".into(),
        other => format!("canvas {other:?}'s program"),
    }
}

/// Why canvas `canvas` has no output: it isn't on.
pub(crate) fn canvas_off(canvas: CanvasId) -> String {
    match canvas {
        CanvasId::Vertical => "vertical: canvas is not enabled".to_string(),
        other => format!("canvas: canvas {other:?} is not enabled"),
    }
}

/// The worker name of canvas `canvas`'s compositor: `compositor`,
/// `vertical compositor`, `<id> compositor`.
pub fn compositor_worker(canvas: CanvasId) -> String {
    match canvas {
        CanvasId::Main => "compositor".into(),
        other => format!("{other} compositor"),
    }
}

/// The canvas whose compositor the worker `name` is (see
/// [`compositor_worker`]).
pub fn compositor_canvas(name: &str) -> Option<CanvasId> {
    if name == "compositor" {
        return Some(CanvasId::Main);
    }
    CanvasId::parse(name.strip_suffix(" compositor")?).ok()
}

/// The worker name of canvas `canvas`'s mixer: `mixer`, `vertical mixer`,
/// `<id> mixer`, so an extra canvas's mixer panic does not stop main streams.
fn mixer_worker(canvas: CanvasId) -> String {
    match canvas {
        CanvasId::Main => "mixer".into(),
        other => format!("{other} mixer"),
    }
}

/// One composition of the engine's captured sources. Each output size needs
/// its own bounded frame pool; captured source frames are shared, never copied
/// or captured twice. No vertical worker or pool exists in a main-only setup.
struct CanvasOutput<P: Platform> {
    control: Arc<SessionControl>,
    follow_main: AtomicBool,
    enabled: AtomicBool,
    /// The program's newest canvases.
    program: Arc<FrameSlot<P::Frame>>,
    /// The composited BGRA picture, before the encoder's YUV conversion.
    program_rgb: Arc<FrameSlot<P::Frame>>,
    /// Studio mode's preview scene, drawn while someone wants it.
    preview: Arc<FrameSlot<P::Frame>>,
    /// Monitor-only preview slot: unchanged ticks are skipped so a still preview settles at 0 fps.
    preview_rgb: Arc<FrameSlot<P::Frame>>,
    preview_scene: Lock<Option<Arc<str>>>,
    /// The highest rate the preview was asked for since the program last
    /// looked (0: nobody).
    preview_wanted: AtomicU32,
    /// The highest rate RGB-only program monitors (`shared_frames`) asked for
    /// since the program last looked (0: nobody). Kept separate from
    /// `control`'s `program_wanted` so idle previews can skip `ToYCbCr`.
    program_rgb_wanted: AtomicU32,
    /// Recording preparation and virtual-camera outputs are not disposable monitors.
    protected_program_wanted: AtomicU32,
    camera_preview_wanted: AtomicU32,
    /// Active 10-bit recording outputs (HEVC Main 10 or ProRes) on this canvas.
    /// While non-zero, Y'CbCr program draws prefer 10-bit `x420` / P010.
    ten_bit_recordings: Arc<AtomicU32>,
    /// Resolves the setup's scenes into what the program draws whenever
    /// they change.
    scenes: SceneThread<P::Frame>,
    program_video: Arc<Routes<P::Frame>>,
    program_audio: Arc<ProgramAudio<P::Frame>>,
    /// The setup revision each recent program (and preview) frame was
    /// drawn from, by tick, so monitors can tell clients which layout a
    /// frame shows.
    drawn: Arc<frame_stream::Drawn>,
    /// What the items zoomed to the mouse show in the program's recent
    /// frames, and in the preview's.
    zoomed: [Arc<frame_stream::Zoomed>; 2],
    frames_drawn: AtomicU64,
    /// The first tick its program was covered from (nanoseconds), while it
    /// is; `i64::MAX` while it isn't. Set before that tick's frame goes out.
    covered_from: AtomicI64,
    /// `Cover::times` when a covered frame last reached its outputs.
    cover_shown: AtomicU64,
    /// Shared with replay buffers, which count the program's misses while
    /// they run.
    frames_missed: Arc<AtomicU64>,
    /// Program frames drawn per second over the last second (`f64` bits).
    program_fps: AtomicU64,
    /// What the compositor's recent ticks cost.
    timings: std::sync::Mutex<CompositorTimings>,
    /// The program's shared H.264/AAC encoders (the stream's and the
    /// replay buffer's).
    encoders: crate::stream::encoder::Encoders,
}

#[derive(Default)]
struct WaitState {
    wanted_gen: u64,
    reconciled_gen: u64,
    source_events: u64,
    levels_gen: u64,
}

struct State<P: Platform> {
    setup: Arc<Setup>,
    sources: BTreeMap<String, Live<P>>,
    /// Cued transition media, shared by canvases, separate from ISO sources.
    stingers: HashMap<String, source::Stinger<P>>,
    mixers: BTreeMap<CanvasId, MixerRun<P::Frame>>,
    program_level: Option<AudioLevel>,
    compositor: Option<CompositorRun>,
    /// The extra canvases' compositors, by canvas.
    extra_compositors: BTreeMap<CanvasId, CompositorRun>,
    /// Sources a recording uses, which keep running as they are until it
    /// ends. A source whose capture fails is unpinned so it can reopen for
    /// the program and stream while its ended ISO file stays finished.
    pins: Vec<String>,
    /// Pinned-screen sources whose original window permanently ended while
    /// on a recorded canvas; kept from auto-substituting a same-title window
    /// until the recording stops.
    ended_screens: HashSet<String>,
    /// Pinned sources to reopen once the recording releases them.
    reopen_after: HashSet<String>,
    /// Bumped on `reopen` so an in-flight open cannot install a stale capture.
    reopen_gen: HashMap<String, u64>,
    /// Audio routes of a source whose capture is reopening, kept by id so
    /// the reopened reader delivers to the same outputs (program mix, ISO
    /// files, monitor) instead of leaving recording tracks silently dead.
    /// The old channel count guards fixed-layout recording tracks.
    retained_audio_routes: HashMap<String, RetainedAudioRoutes<P::Frame>>,
    /// When each open `shutdown_when_hidden` camera last lost all active
    /// consumers, for [`source::CAMERA_IDLE_GRACE`].
    hidden_since: HashMap<String, Time>,
    /// The revision of `setup` (the daemon's count of applied changes).
    revision: u64,
}

/// A source's retained route table and the channel count its recording
/// tracks were laid out for.
struct RetainedAudioRoutes<F> {
    routes: Arc<Routes<F>>,
    channels: u32,
}

impl<F> RetainedAudioRoutes<F> {
    /// Remember `audio`'s route table and its channel layout.
    fn keep(audio: &AudioRun<F>) -> Self {
        Self {
            routes: audio.routes.clone(),
            channels: audio.channels,
        }
    }

    /// Keep the routes only when the reopened capture has the same channel
    /// layout. Fixed-layout file tracks cannot take a different interleaving,
    /// and a capture with no audio has nothing to feed them.
    fn reuse_for(self, channels: Option<u32>) -> Option<Arc<Routes<F>>> {
        (channels == Some(self.channels)).then_some(self.routes)
    }
}

/// One of the engine's sources.
struct Live<P: Platform> {
    /// What it was opened as, to tell when the setup changes it.
    definition: serde_json::Value,
    desktop_mode: Option<crate::SystemAudioMode>,
    /// The camera or microphone was found at a new port: which one is used.
    moved: Option<String>,
    run: SourceRun,
    detail: Option<&'static str>,
    error: Option<String>,
    /// Waiting for `screen_pick`: nothing is chosen for it in the desktop's
    /// sharing dialog ([`crate::NotChosen`]).
    needs_pick: bool,
    /// Earliest time to automatically retry a source that failed while
    /// running (explicit setup edits still apply at once).
    retry_after: Option<Time>,
    /// What isn't right with it while it runs, as last announced.
    warning: Option<String>,
    video: Option<Video<P::Frame>>,
    audio: Option<AudioRun<P::Frame>>,
    /// Last observed `FrameSlot::delivered()` count for stall detection.
    video_frames_seen: u64,
    /// When the video source last had no new frame arrive (reset on frame or pause).
    video_idle_since: Option<Time>,
    /// True once a running video source has delivered no frame for `NO_VIDEO_FRAME_AFTER`.
    no_video_frames: bool,
    /// Keeps it running; dropped last.
    opened: Option<source::Opened<P>>,
}

/// An audio source's reader: meters it, plays it to the monitor, and
/// sends it to the outputs routed to it.
struct AudioRun<F> {
    routes: Arc<Routes<F>>,
    meter: Arc<Lock<SourceMeter>>,
    /// The last measured window belongs to this reader, never its successor.
    last_level: Option<AudioLevel>,
    /// Consecutive captured frames at digital zero, excluding empty windows.
    silent_frames: u64,
    channels: u32,
    /// The end of the newest audio sent to the outputs (on the session
    /// clock, sync offset included); `i64::MIN` before any.
    last_end: Arc<AtomicI64>,
    /// How many ms late its audio keeps arriving, if too late for the mix.
    late: Arc<AtomicU64>,
    /// `late` as last told to clients.
    late_shown: bool,
    /// Host time (ns) of the newest replaced non-finite or above-+24 dBFS
    /// sample, or `i64::MIN` when none / cleared.
    bad_samples_at: Arc<AtomicI64>,
    /// Whether the bad-sample warning was active as last told to clients.
    bad_samples_shown: bool,
    feed: Arc<AudioFeed>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl<F> Drop for AudioRun<F> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct MixerRun<F> {
    shared: Arc<Shared>,
    meter: Arc<StereoMeter>,
    /// First sample of this run, to align a newly independent mix with
    /// the shared mix's last 10 ms block.
    from: i64,
    thread: Option<JoinHandle<()>>,
    /// Its inputs: source, channels, and whether it is mixed (or only a
    /// sidechain), in summation order.
    inputs: Vec<(String, u32, bool)>,
    tx: SyncSender<Packet<F>>,
    edit: mpsc::Sender<MixEdit>,
    next_track: usize,
    routed: HashMap<String, MixRoute<F>>,
}

struct MixRoute<F> {
    source: Arc<Routes<F>>,
    key: u64,
    /// Never reuse a track: a removed reader can still have packets in flight.
    track: usize,
    mixed: bool,
}

struct CompositorRun {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    canvas: (u32, u32, u32),
}

impl<P: Platform> CanvasOutput<P> {
    fn new(
        canvas: CanvasId,
        platform: &P,
        timeline: &Arc<Timeline>,
        control: Arc<SessionControl>,
        on_event: &Option<OnEngineEvent>,
    ) -> Self {
        let scenes = SceneThread::start(
            {
                let platform = platform.clone();
                Arc::new(move |frame: &P::Frame| platform.frame_size(frame))
            },
            control.data().clone(),
            {
                let on_event = on_event.clone();
                Arc::new(move |message: String| {
                    if let Some(on_event) = &on_event {
                        on_event(EngineEvent::Warning(message));
                    }
                })
            },
            {
                let on_event = on_event.clone();
                Arc::new(move |message, broken| {
                    if let Some(on_event) = &on_event {
                        on_event(EngineEvent::WorkerFailed {
                            name: if canvas.is_main() {
                                "scenes".to_string()
                            } else {
                                format!("{canvas} scenes")
                            },
                            message,
                            // This scene thread belongs only to its canvas;
                            // the compositor observes poison and closes it.
                            broken: broken && canvas.is_main(),
                        });
                    }
                })
            },
        );
        let program = || Arc::new(FrameSlot::program(timeline.clone(), control.cover()));
        Self {
            program: program(),
            program_rgb: program(),
            control,
            follow_main: AtomicBool::new(false),
            enabled: AtomicBool::new(true),
            preview: Arc::new(FrameSlot::with_capacity(timeline.clone(), 1)),
            preview_rgb: Arc::new(FrameSlot::with_capacity(timeline.clone(), 1)),
            preview_scene: Lock::new(None),
            preview_wanted: AtomicU32::new(0),
            program_rgb_wanted: AtomicU32::new(0),
            protected_program_wanted: AtomicU32::new(0),
            camera_preview_wanted: AtomicU32::new(0),
            ten_bit_recordings: Arc::new(AtomicU32::new(0)),
            scenes,
            program_video: Arc::default(),
            program_audio: Arc::default(),
            drawn: Arc::default(),
            zoomed: Default::default(),
            frames_drawn: AtomicU64::new(0),
            covered_from: AtomicI64::new(i64::MAX),
            cover_shown: AtomicU64::new(0),
            frames_missed: Arc::default(),
            program_fps: AtomicU64::new(0),
            timings: std::sync::Mutex::default(),
            encoders: Default::default(),
        }
    }
}

impl<P: Platform> Inner<P> {
    /// Note for the running recording, if any, that audio source `id`
    /// stopped at `at` (the end of its last audio) because of `reason`.
    fn audio_stopped(&self, id: &str, at: Time, reason: &str) {
        if let Some(stops) = self.audio_stops.lock().as_mut() {
            stops.push(AudioStopped {
                source: id.to_string(),
                at,
                reason: reason.to_string(),
                resumed: None,
                resumed_routes: None,
            });
            self.audio_stop_changes.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Audio source `id` delivered its first audio, at `at`: if the running
    /// recording noted it as stopped, it is back from there. `routes_reused`
    /// says whether this reader feeds the retained route table whose file
    /// tracks still have the matching channel layout.
    fn audio_resumed(&self, id: &str, at: Time, routes_reused: bool) {
        if let Some(stops) = self.audio_stops.lock().as_mut()
            && let Some(stop) = stops
                .iter_mut()
                .rev()
                .find(|stop| stop.source == id && stop.resumed.is_none())
        {
            let at = at.max(stop.at);
            stop.resumed = Some(at);
            if routes_reused {
                stop.resumed_routes = Some(at);
            }
            self.audio_stop_changes.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The canvas a program or preview target shows (see
    /// [`CanvasId::from_target`]), if it is the main one or an extra
    /// canvas the engine has an output for: a source may be called
    /// `screen-preview`.
    fn canvas_target(&self, target: &str) -> Option<(CanvasId, bool)> {
        CanvasId::from_target(target)
            .filter(|(canvas, _)| canvas.is_main() || self.extras.get(*canvas).is_some())
    }

    /// The same for a scene target (see [`CanvasId::from_scene_target`]).
    fn scene_target<'a>(&self, target: &'a str) -> Option<(CanvasId, &'a str)> {
        CanvasId::from_scene_target(target)
            .filter(|(canvas, _)| canvas.is_main() || self.extras.get(*canvas).is_some())
    }

    /// Canvas `canvas`'s scene feeds (the main canvas's if it has none).
    fn feeds(&self, canvas: CanvasId) -> &Arc<SceneFeeds<P::Frame>> {
        match canvas {
            CanvasId::Main => &self.scene_feeds,
            other => self
                .extras
                .get(other)
                .map_or(&self.scene_feeds, |extra| &extra.scene_feeds),
        }
    }

    fn output(&self, canvas: CanvasId) -> Option<&CanvasOutput<P>> {
        match canvas {
            CanvasId::Main => Some(&self.main),
            other => self
                .extras
                .get(other)
                .map(|extra| &extra.output)
                .filter(|v| v.enabled.load(Ordering::SeqCst)),
        }
    }

    fn worker<T>(&self, name: &str, run: impl FnOnce() -> T) -> Result<T, String> {
        let result = isocast_diagnostics::contain(name, run);
        if let Err(message) = &result {
            // Only a panic that cut a change to shared control state short
            // (see `crate::critical`) needs the emergency stop; a panic
            // that merely looked at it leaves every recording running.
            let broken = self.state.is_broken()
                || self.wanted.is_broken()
                || self.loudest.is_broken()
                || self.main.program_video.list.is_broken()
                || self.main.program_audio.routes.list.is_broken()
                || self.extras.iter().any(|e| {
                    e.output.program_video.list.is_broken()
                        || e.output.program_audio.routes.list.is_broken()
                });
            if broken {
                self.emergency.store(true, Ordering::SeqCst);
            } else if compositor_canvas(name).is_some()
                && self.platform.reconnect_live_video()
                && self.platform.recording_device_failed()
            {
                // The take coordinator replaces this draw worker. Marking its
                // program slot stopped would make file workers finalize early.
                isocast_diagnostics::diagnostic!("warn"; "{message}; retiring removed recording GPU");
                return result;
            }
            self.worker_errors.lock().push(message.clone());
            if name == "compositor" {
                self.main.program.stop(message.clone());
                self.main
                    .program_fps
                    .store(0.0f64.to_bits(), Ordering::Relaxed);
                self.timeline
                    .set_on_air(CanvasId::Main, std::iter::empty(), self.platform.now());
                self.timeline
                    .clear_consumer(ActiveConsumer::Preview(CanvasId::Main));
                self.timeline
                    .clear_consumer(ActiveConsumer::SceneFeeds(CanvasId::Main));
            } else if let Some(canvas) = compositor_canvas(name)
                && let Some(extra) = self.extras.get(canvas)
            {
                let output = &extra.output;
                output.program.stop(message.clone());
                output
                    .program_fps
                    .store(0.0f64.to_bits(), Ordering::Relaxed);
                self.timeline
                    .set_on_air(canvas, std::iter::empty(), self.platform.now());
                self.timeline
                    .clear_consumer(ActiveConsumer::Preview(canvas));
                self.timeline
                    .clear_consumer(ActiveConsumer::SceneFeeds(canvas));
            }
            self.event(EngineEvent::WorkerFailed {
                name: name.into(),
                message: message.clone(),
                broken,
            });
        }
        result
    }
    /// Someone shows `target` (the program or studio mode's preview; others
    /// are captured anyway) at `fps`: it is drawn at least that often, on
    /// the canvas's frame grid, until [`PREVIEW_HOLD`] after the last ask.
    fn want(&self, target: &str, fps: u32, rgb_only: bool) {
        let rate = fps.max(1);
        match target {
            PROGRAM => {
                if rgb_only {
                    self.main
                        .program_rgb_wanted
                        .fetch_max(rate, Ordering::SeqCst);
                } else {
                    self.control.want_program(fps);
                }
            }
            "preview" => {
                self.main.preview_wanted.fetch_max(rate, Ordering::SeqCst);
            }
            other => {
                if let Some((canvas, preview)) = self.canvas_target(other)
                    && let Some(output) = self.output(canvas)
                {
                    if !preview {
                        if rgb_only {
                            output.program_rgb_wanted.fetch_max(rate, Ordering::SeqCst);
                        } else {
                            output.control.want_program(fps);
                        }
                    } else {
                        output.preview_wanted.fetch_max(rate, Ordering::SeqCst);
                    }
                }
            }
        }
    }

    /// Mark direct video source `id` (and any sources its masks read) as
    /// active for [`PREVIEW_HOLD`]: covers source projectors, source previews,
    /// direct frame requests, and virtual camera `target = source`.
    fn want_source(&self, id: &str) {
        let now = std::time::Instant::now();
        let until = now + PREVIEW_HOLD;
        if self.timeline.refresh_source_lease(id, now, until) {
            if let Some(scenes) = self.main.scenes.latest()
                && let Some(index) = scenes.compiled.source_index(id)
                && !scenes.masks[index as usize].is_empty()
            {
                let mut sources = Vec::new();
                program::source_with_masks(Some(&scenes), id, &mut sources);
                for source in sources {
                    self.timeline.want_source_until(&source, now, until);
                }
            }
            return;
        }
        let mut sources = Vec::new();
        program::source_with_masks(self.main.scenes.latest().as_deref(), id, &mut sources);
        for source in sources {
            self.timeline.want_source_until(&source, now, until);
        }
    }

    fn epoch(&self) -> Option<Time> {
        match self.epoch.load(Ordering::SeqCst) {
            i64::MIN => None,
            nanos => Some(Time::from_nanos(nanos)),
        }
    }

    fn event(&self, event: EngineEvent) {
        if let Some(on_event) = &self.on_event {
            on_event(event);
        }
    }
}

impl<P: Platform> Engine<P> {
    /// Start `setup`'s sources, program and mix. Returns once the program
    /// runs; sources that can't open are reported (see [`Engine::info`])
    /// and retried when the setup next changes.
    pub fn start(
        platform: &P,
        setup: &Setup,
        control: Option<Arc<SessionControl>>,
        on_event: Option<OnEngineEvent>,
    ) -> Result<Self> {
        let issues = setup.validate_loaded();
        if !issues.is_empty() {
            let lines: Vec<String> = issues
                .iter()
                .map(|i| format!("{}: {}", i.path, i.message))
                .collect();
            bail!("the setup is not valid:\n  {}", lines.join("\n  "));
        }
        let control = control.unwrap_or_default();
        let timeline = Arc::new(Timeline::default());
        // The program always runs, so it decides what is on air.
        timeline.track_on_air();
        let setup = Arc::new(setup.clone());
        // Plugins' audio filters warn (a failure, a missing plugin) as the
        // engine does.
        if let Some(on_event) = &on_event {
            let on_event = on_event.clone();
            control
                .audio_filters
                .reports
                .set_warn(Arc::new(move |message| {
                    on_event(EngineEvent::Warning(message))
                }));
        }
        control.set_audio(&setup);
        control.set_filters(&setup);
        control.zooms().follow(&setup);
        let monitor = Arc::new(Monitor::new(
            &setup.audio.monitoring_device,
            control.cover().clone(),
        ));
        let inner = Arc::new(Inner {
            emergency: AtomicBool::new(false),
            worker_errors: Lock::new(Vec::new()),
            platform: platform.clone(),
            main: CanvasOutput::new(
                CanvasId::Main,
                platform,
                &timeline,
                control.clone(),
                &on_event,
            ),
            extras: ExtraOutputs::new(),
            control,
            scene_feeds: Arc::new(SceneFeeds::new(CanvasId::Main, timeline.clone())),
            timeline,
            epoch: AtomicI64::new(i64::MIN),
            on_event,
            stopping: AtomicBool::new(false),
            state: Critical::new(State {
                setup: setup.clone(),
                sources: BTreeMap::new(),
                stingers: HashMap::new(),
                mixers: BTreeMap::new(),
                program_level: None,
                compositor: None,
                extra_compositors: BTreeMap::new(),
                pins: Vec::new(),
                ended_screens: HashSet::new(),
                reopen_after: HashSet::new(),
                reopen_gen: HashMap::new(),
                retained_audio_routes: HashMap::new(),
                hidden_since: HashMap::new(),
                revision: 0,
            }),
            wanted: Critical::new(false),
            opening: Lock::new(HashSet::new()),
            device_claims: Arc::default(),
            wake: std::sync::Condvar::new(),
            wait_state: std::sync::Mutex::new(WaitState::default()),
            wait_cv: std::sync::Condvar::new(),
            camera_source: Lock::new(None),
            camera_cover: Arc::default(),
            program_meter: Arc::default(),
            frame_streams: Arc::default(),
            opus_stream: Lock::default(),
            monitor: Arc::new(Lock::new(monitor)),
            loudest: Critical::new(BTreeMap::new()),
            recording: AtomicBool::new(false),
            audio_stops: Lock::new(None),
            audio_stop_changes: AtomicU64::new(0),
            speeds: Lock::new(HashMap::new()),
        });
        reconcile(&inner);

        // Wait for every source's first frame (cameras take a moment to
        // warm up), so the program starts with all of them.
        let waiting_since = platform.now();
        loop {
            let ready = {
                let state = inner.state.read();
                state.sources.values().all(|live| {
                    live.video
                        .as_ref()
                        .is_none_or(|v| v.slot.has_frame() || v.slot.stopped().is_some())
                        && live
                            .audio
                            .as_ref()
                            .is_none_or(|a| a.feed.started.load(Ordering::SeqCst))
                })
            };
            if ready || platform.now().saturating_since(waiting_since) >= FIRST_FRAME_TIMEOUT {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let epoch = platform.now() + START_DELAY;
        inner.timeline.set_start(epoch);
        inner.epoch.store(epoch.as_nanos(), Ordering::SeqCst);
        let closing = {
            let mut state = inner.state.lock();
            publish(&inner, &mut state)
        };
        drop(closing);
        // Measure the recording disk now, so the first recording starts at
        // once.
        let (folder, reserve) = {
            let state = inner.state.read();
            (
                expand_home(&state.setup.recording.folder),
                (state.setup.recording.keep_free_gb * 1e9) as u64,
            )
        };
        if folder.is_dir() {
            let inner = inner.clone();
            let _ = isocast_diagnostics::spawn(
                "initial disk probe",
                move || {
                    let needed = reserve.saturating_add(space::SPEED_TEST_BYTES as u64);
                    if inner
                        .platform
                        .volume(&folder)
                        .is_ok_and(|v| v.free_bytes >= needed)
                    {
                        let _ = write_speed(&inner, &folder, Some(&inner.stopping));
                    }
                },
                |_| {},
            );
        }
        let threads = vec![
            thread::spawn({
                let inner = inner.clone();
                move || {
                    let _ = inner.worker("source reconciler", || reconciler(&inner));
                }
            }),
            thread::spawn({
                let inner = inner.clone();
                move || {
                    let _ = inner.worker("source housekeeping", || housekeeping(&inner));
                }
            }),
        ];
        Ok(Self {
            inner,
            threads: Lock::new(threads),
        })
    }

    /// Run `setup` (the daemon's `revision` of it) from now on: the program
    /// shows its scenes from the next frame, and that frame is stamped with
    /// `revision`; new and changed sources open in the background. A
    /// recording or stream keeps the canvas it started with, so changing
    /// the canvas size or frame rate then is refused.
    pub fn update(&self, setup: &Setup, revision: u64) -> Result<(), String> {
        let inner = &self.inner;
        let setup = Arc::new(setup.clone());
        let closing = {
            let mut state = inner.state.lock();
            if let Some(issue) = setup_refusal(inner, &state, &setup) {
                return Err(format!("{}: {}", issue.path, issue.message));
            }
            // Stinger videos it adds load in the background; a switch to
            // one waits for it.
            let new: Vec<String> = stinger_files(&setup)
                .into_iter()
                .filter(|file| !state.stingers.contains_key(file))
                .collect();
            inner.control.loading_stingers(&new);
            // Before anything else sees the new setup: from here on no
            // picture comes that may show an app it hides. A recording
            // keeps its sources, but not what they show of these.
            for source in &setup.sources {
                if let SourceKind::Display(display) = &source.kind
                    && hidden_apps(&state.setup, &source.id) != Some(&display.hidden_apps)
                    && let Some(opened) =
                        (state.sources.get(&source.id)).and_then(|live| live.opened.as_ref())
                {
                    opened.hide_apps(&inner.platform, &display.hidden_apps);
                }
            }
            state.setup = setup;
            state.revision = revision;
            let closing = publish(inner, &mut state);
            {
                let mut wanted = inner.wanted.lock();
                *wanted = true;
                inner
                    .wait_state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .wanted_gen += 1;
            }
            closing
        };
        inner.wake.notify_all();
        drop(closing);
        Ok(())
    }

    /// Why the canvas can't change to `canvas` now (a recording of the
    /// program or a stream is using the current one), if it can't.
    pub fn canvas_refusal(&self, canvas: &Canvas) -> Option<String> {
        let state = self.inner.state.read();
        canvas_refusal(&self.inner, &state.setup.canvas, canvas)
    }

    /// A plan and its apply use the same output-ownership checks, including
    /// a vertical canvas whose frame rate inherits a change to the main one.
    pub fn setup_refusal(&self, setup: &Setup) -> Option<isocast_protocol::Issue> {
        let state = self.inner.state.read();
        setup_refusal(&self.inner, &state, setup)
    }

    /// Stop everything: the recording, if one runs, should be stopped
    /// first.
    pub fn stop(&self) {
        let inner = &self.inner;
        inner.stopping.store(true, Ordering::SeqCst);
        {
            // Under the lock, so the thread can't miss the wake-up.
            let _wanted = inner.wanted.read();
            inner.wake.notify_all();
        }
        {
            let mut wait = inner
                .wait_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            wait.source_events += 1;
            wait.levels_gen += 1;
        }
        inner.wait_cv.notify_all();
        frame_stream::stop(&inner.frame_streams);
        for thread in self.threads.lock().drain(..) {
            let _ = thread.join();
        }
        let (compositor, extra_compositors, mixers, sources, stingers) = {
            let mut state = inner.state.lock();
            (
                state.compositor.take(),
                std::mem::take(&mut state.extra_compositors),
                std::mem::take(&mut state.mixers),
                std::mem::take(&mut state.sources),
                std::mem::take(&mut state.stingers),
            )
        };
        if let Some(compositor) = compositor {
            stop_compositor(compositor);
        }
        for compositor in extra_compositors.into_values() {
            stop_compositor(compositor);
        }
        inner.main.scenes.stop();
        for extra in inner.extras.iter() {
            extra.output.scenes.stop();
            extra.output.program_video.clear();
            extra.output.program_audio.routes.clear();
        }
        for mixer in mixers.into_values() {
            stop_mixer(inner, mixer);
        }
        drop(sources);
        drop(stingers);
        let monitor = inner.monitor.lock().clone();
        drop(Closing(monitor));
        // A tap holds these routes itself, so they outlive the engine:
        // dropping the outputs is what tells a stream the program ended.
        inner.main.program_video.clear();
        inner.main.program_audio.routes.clear();
    }

    /// Since when the program (any canvas's) has shown source `id`, if it
    /// does: when a countdown on air started.
    pub fn on_air_since(&self, id: &str) -> Option<Time> {
        self.inner.timeline.on_air_since(id)
    }

    /// The control the engine follows: scene switches, markers, live audio
    /// and filter settings.
    pub fn control(&self) -> &Arc<SessionControl> {
        &self.inner.control
    }

    /// Why `canvas`'s program stopped (its compositor failed), while it
    /// stays stopped.
    pub fn canvas_stopped(&self, canvas: CanvasId) -> Option<String> {
        self.inner.output(canvas)?.program.stopped()
    }

    /// Start/resume must not announce working program output after its worker
    /// has failed. Stop remains available to finalize every recording.
    pub fn program_failure(&self) -> Option<String> {
        let main = self.inner.main.program.stopped().map(|reason| format!(
            "program output has failed: {reason}; stop the recording and restart the live engine"
        ));
        main.or_else(|| {
            let setup = self.inner.state.read().setup.clone();
            setup.extra_canvas_ids().into_iter().find_map(|canvas| {
                setup
                    .extra_canvas(canvas)?
                    .recording
                    .as_ref()
                    .filter(|recording| recording.enabled)?;
                self.inner.output(canvas)?.program.stopped().map(|reason| {
                    format!("{} output has failed: {reason}; stop the recording and restart the live engine", canvas_program_words(canvas))
                })
            })
        })
    }

    /// The platform it runs on.
    pub fn platform(&self) -> &P {
        &self.inner.platform
    }

    /// The setup the engine runs.
    pub fn setup(&self) -> Arc<Setup> {
        self.inner.state.read().setup.clone()
    }

    /// What the engine is doing: its sources, canvas and counters.
    pub fn info(&self) -> EngineInfo {
        let inner = &self.inner;
        let state = inner.state.read();
        let clocks = inner.timeline.clocks.info();
        let mut compositor = inner
            .main
            .timings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .info();
        if let Some(clock) = clocks.iter().find(|clock| clock.id == "program") {
            compositor.wake_lateness_us = clock.wake_lateness_us;
        }
        let mut held_by = Vec::new();
        if inner.recording.load(Ordering::SeqCst) {
            held_by.push("recording".to_string());
        }
        let canvases: Vec<isocast_protocol::api::CanvasEngineInfo> = state
            .setup
            .extra_canvas_ids()
            .into_iter()
            .filter_map(|id| {
                let vertical = state.setup.extra_canvas(id)?;
                let output = inner.output(id)?;
                let mut compositor = output
                    .timings
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .info();
                if let Some(clock) = clocks.iter().find(|clock| clock.id == id.program()) {
                    compositor.wake_lateness_us = clock.wake_lateness_us;
                }
                let (raster_us, content, content_mb) = output.scenes.content();
                Some(isocast_protocol::api::CanvasEngineInfo {
                    id,
                    canvas: vertical.canvas(&state.setup.canvas),
                    program_frames: output.frames_drawn.load(Ordering::Relaxed),
                    missed_frames: output.frames_missed.load(Ordering::Relaxed),
                    fps: f64::from_bits(output.program_fps.load(Ordering::Relaxed)),
                    stopped: output.program.stopped(),
                    compositor,
                    scenes: ScenesInfo {
                        resolve_us: output.scenes.resolve_us(),
                        raster_us,
                        content,
                        content_mb,
                    },
                })
            })
            .collect();
        EngineInfo {
            vertical: canvases
                .iter()
                .find(|c| c.id.is_vertical())
                .cloned()
                .map(|info| isocast_protocol::api::CanvasEngineInfo {
                    id: CanvasId::Main,
                    ..info
                }),
            canvases,
            clocks,
            worker_errors: self
                .inner
                .worker_errors
                .lock()
                .iter()
                .cloned()
                .chain(self.inner.main.scenes.failure())
                .chain(
                    self.inner
                        .extras
                        .iter()
                        .filter_map(|extra| extra.output.scenes.failure()),
                )
                .collect(),
            uptime_seconds: inner.epoch().map_or(0.0, |epoch| {
                inner.platform.now().saturating_since(epoch).as_secs_f64()
            }),
            canvas: state.setup.canvas.clone(),
            sources: statuses(&state, self.inner.platform.now()),
            program_frames: inner.main.frames_drawn.load(Ordering::Relaxed),
            missed_frames: inner.main.frames_missed.load(Ordering::Relaxed),
            fps: f64::from_bits(inner.main.program_fps.load(Ordering::Relaxed)),
            outputs: held_by,
            compositor,
            scenes: {
                let (raster_us, content, content_mb) = inner.main.scenes.content();
                ScenesInfo {
                    resolve_us: inner.main.scenes.resolve_us(),
                    raster_us,
                    content,
                    content_mb,
                }
            },
            audio_filters: inner.control.audio_filters.reports.info(),
        }
    }

    /// Where every item of the live setup's scenes is drawn, as laid out
    /// with the sources' picture sizes the engine has, and the layout's
    /// generation (program and preview frames carry the generation they
    /// were drawn at). `None` before the scenes are first resolved.
    pub fn resolved(&self) -> Option<isocast_protocol::api::Resolved> {
        self.resolved_canvas(CanvasId::Main)
    }

    pub fn resolved_canvas(&self, canvas: CanvasId) -> Option<isocast_protocol::api::Resolved> {
        let scenes = self.inner.output(canvas)?.scenes.latest()?;
        Some(isocast_protocol::api::Resolved {
            generation: scenes.generation,
            revision: scenes.revision,
            scenes: crate::compiled::resolved(&scenes.compiled),
        })
    }

    /// Each source's state, as [`Engine::info`] reports it.
    pub fn sources(&self) -> Vec<SourceStatus> {
        statuses(&self.inner.state.read(), self.inner.platform.now())
    }

    /// The first source that couldn't open, and why.
    pub fn first_failure(&self) -> Option<(String, String)> {
        let state = self.inner.state.read();
        state.sources.iter().find_map(|(id, live)| {
            (live.run == SourceRun::Failed)
                .then(|| (id.clone(), live.error.clone().unwrap_or_default()))
        })
    }

    /// Last real measurement per running reader. An input that has yet to
    /// deliver audio, even a replacement with the same id, has no reading.
    pub fn levels(&self) -> Vec<AudioLevel> {
        let state = self.inner.state.read();
        state
            .sources
            .values()
            .filter(|live| live.run == SourceRun::Running)
            .filter_map(|live| live.audio.as_ref()?.last_level.clone())
            .chain(state.program_level.clone())
            .collect()
    }

    /// Peaks since the last Levels callback for canvases with a separate
    /// mix. Other canvases hear the main program meter. Called only by Mic
    /// watch, off the audio thread; leaves the public levels feed unchanged.
    pub fn take_extra_program_peaks(&self) -> Vec<(CanvasId, Option<f64>)> {
        self.inner
            .state
            .read()
            .mixers
            .iter()
            .filter(|(canvas, _)| !canvas.is_main())
            .map(|(&canvas, mixer)| (canvas, mixer.meter.take_peak()))
            .collect()
    }

    /// Running audio sources that have delivered sustained exact digital
    /// silence (0.5 s of audio, 1.25 s for 1 Hz pulsed tone sources).
    pub fn silent_sources(&self) -> HashSet<String> {
        let state = self.inner.state.read();
        state
            .sources
            .iter()
            .filter_map(|(id, live)| {
                if live.run != SourceRun::Running {
                    return None;
                }
                let threshold = match state.setup.source(id).map(|s| &s.kind) {
                    Some(SourceKind::Tone(_)) => SAMPLE_RATE * 5 / 4,
                    _ => SAMPLE_RATE / 2,
                };
                (live.audio.as_ref()?.silent_frames >= u64::from(threshold)).then(|| id.clone())
            })
            .collect()
    }

    /// Current reconciliation generation (`wanted_gen`), captured right after
    /// [`Self::update`] so [`Self::wait_sources`] never observes stale source
    /// states from before the reconciler processed that update.
    pub fn reconcile_gen(&self) -> u64 {
        self.inner
            .wait_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .wanted_gen
    }

    /// Wait event-driven (without polling) until the reconciler has processed
    /// at least `min_gen` and every source in `ids` that the setup actually
    /// needs has settled (running, paused, failed, or waiting_for_permission
    /// with no open attempt still in flight). Returns `true` if settled before
    /// `timeout` elapsed.
    pub fn wait_sources(&self, ids: &[String], min_gen: u64, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if self.inner.stopping.load(Ordering::SeqCst) {
                return false;
            }
            let seq = self
                .inner
                .wait_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .source_events;
            let settled = {
                let state = self.inner.state.read();
                let opening = self.inner.opening.lock();
                let reconciled = self
                    .inner
                    .wait_state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .reconciled_gen;
                if reconciled < min_gen {
                    false
                } else {
                    let needed = needed_sources(&state.setup);
                    ids.iter().all(|id| {
                        if !needed.iter().any(|n| n == id) {
                            return true;
                        }
                        if opening.contains(id) {
                            return false;
                        }
                        match state.sources.get(id) {
                            Some(live) => {
                                let same_def = live.definition
                                    == definition_of(&self.inner.platform, &state.setup, id);
                                same_def && !matches!(live.run, SourceRun::Opening)
                            }
                            None => false,
                        }
                    })
                }
            };
            if settled {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            let wait = self
                .inner
                .wait_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if wait.source_events == seq && !self.inner.stopping.load(Ordering::SeqCst) {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if !remaining.is_zero() {
                    let (wait, _) = self
                        .inner
                        .wait_cv
                        .wait_timeout(wait, remaining)
                        .unwrap_or_else(PoisonError::into_inner);
                    drop(wait);
                }
            }
        }
    }

    /// Wait event-driven for one housekeeping audio-level measurement cycle
    /// (so newly running audio sources report real peak/RMS readings).
    pub fn wait_levels(&self, timeout: Duration) {
        let deadline = std::time::Instant::now() + timeout;
        let mut wait = self
            .inner
            .wait_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let start = wait.levels_gen;
        while wait.levels_gen == start && !self.inner.stopping.load(Ordering::SeqCst) {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next, result) = self
                .inner
                .wait_cv
                .wait_timeout(wait, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            wait = next;
            if result.timed_out() {
                break;
            }
        }
    }

    /// Close source `id` and open it again as the setup has it, after the
    /// sharing dialog changed what it opens. Returns false if a recording
    /// keeps it; it then reopens when the recording ends. Does nothing if
    /// the source isn't open.
    pub fn reopen(&self, id: &str) -> bool {
        let inner = &self.inner;
        let (old, closing) = {
            let mut state = inner.state.lock();
            if pinned(&state, id) && state.sources.contains_key(id) {
                state.reopen_after.insert(id.to_string());
                return false;
            }
            let old = state.sources.remove(id);
            if let Some(audio) = old
                .as_ref()
                .filter(|old| old.run == SourceRun::Failed)
                .and_then(|old| old.audio.as_ref())
            {
                state
                    .retained_audio_routes
                    .insert(id.to_string(), RetainedAudioRoutes::keep(audio));
            }
            if old.is_some() || inner.opening.lock().contains(id) {
                *state.reopen_gen.entry(id.to_string()).or_default() += 1;
            }
            let Some(old) = old else {
                return true;
            };
            let closing = publish(inner, &mut state);
            (old, closing)
        };
        drop(closing);
        drop(old);
        *inner.wanted.lock() = true;
        inner.wake.notify_all();
        true
    }

    /// Whether a recording uses source `id`, keeping it as it is.
    pub fn recording_uses(&self, id: &str) -> bool {
        pinned(&self.inner.state.lock(), id)
    }

    /// The recording ended: its sources follow the setup again, and those
    /// chosen again while it recorded them reopen.
    fn release_pins(&self) {
        let inner = &self.inner;
        let (closed, closing) = {
            let mut state = inner.state.lock();
            state.pins.clear();
            state.ended_screens.clear();
            let reopened = std::mem::take(&mut state.reopen_after);
            if inner.state.is_broken() {
                (Vec::new(), None)
            } else {
                let closed: Vec<_> = reopened
                    .iter()
                    .filter_map(|id| state.sources.remove(id))
                    .collect();
                let closing = (!closed.is_empty())
                    .then(|| publish(inner, &mut state))
                    .flatten();
                *inner.wanted.lock() = true;
                (closed, closing)
            }
        };
        drop(closing);
        drop(closed);
        inner.wake.notify_all();
    }

    /// Stage `scene` as studio mode's preview (or none).
    pub fn set_preview(&self, scene: Option<String>) {
        let _ = self.set_canvas_preview(CanvasId::Main, scene);
    }

    pub fn set_canvas_preview(
        &self,
        canvas: CanvasId,
        scene: Option<String>,
    ) -> Result<(), String> {
        let output = self
            .inner
            .output(canvas)
            .ok_or_else(|| canvas_off(canvas))?;
        if let Some(id) = &scene
            && !self
                .inner
                .state
                .read()
                .setup
                .scenes
                .iter()
                .any(|s| s.id == *id)
        {
            return Err(format!("scene: no scene {id:?}"));
        }
        let scene: Option<Arc<str>> = scene.map(Into::into);
        let mut staged = output.preview_scene.lock();
        // Frames of another scene must not show as this one's.
        if *staged != scene {
            output.preview.clear();
            output.preview_rgb.clear();
        }
        *staged = scene.clone();
        drop(staged);
        if canvas == CanvasId::Main {
            let followers: Vec<CanvasId> = self
                .inner
                .extras
                .iter()
                .filter(|extra| {
                    extra.output.enabled.load(Ordering::SeqCst)
                        && extra.output.follow_main.load(Ordering::SeqCst)
                })
                .map(|extra| extra.id)
                .collect();
            // Every follower gets it, even if one refuses.
            let mut first_error = None;
            for follower in followers {
                if let Err(error) =
                    self.set_canvas_preview(follower, scene.as_ref().map(|scene| scene.to_string()))
                {
                    first_error.get_or_insert(error);
                }
            }
            if let Some(error) = first_error {
                return Err(error);
            }
        }
        Ok(())
    }

    pub fn switch_canvas_scene(
        &self,
        canvas: CanvasId,
        at: Time,
        scene: String,
        mut transition: Transition,
    ) -> Result<Option<(u32, f64)>, String> {
        self.inner.control.prepare(&mut transition)?;
        let state = self.inner.state.read();
        if !state.setup.scenes.iter().any(|s| s.id == scene) {
            return Err(format!(
                "scene: no scene {scene:?}; scenes: {}",
                state
                    .setup
                    .scenes
                    .iter()
                    .map(|scene| scene.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let output = self
            .inner
            .output(canvas)
            .ok_or_else(|| canvas_off(canvas))?;
        if !canvas.is_main() && output.follow_main.load(Ordering::SeqCst) {
            return Err(format!(
                "{}.follow_main: set false to switch the {} independently",
                state.setup.canvas_field(canvas),
                canvas_words(canvas)
            ));
        }
        let placed = output
            .control
            .switch_scene(at, scene, transition)
            .ok()
            .flatten();
        if !canvas.is_main() {
            let mut main = self.inner.control.state.lock();
            main.changed = true;
            return Ok(main.check_end(at).ok().and_then(|()| main.place(at)));
        }
        Ok(placed)
    }

    /// The cover selected by the compositor for this canvas. A running
    /// capture can still be a screen after a setup edit, forcing black.
    pub fn cover_scene(&self, canvas: CanvasId) -> Option<Arc<str>> {
        let scenes = self.inner.output(canvas)?.scenes.latest()?;
        (!scenes.cover.is_empty()).then(|| scenes.cover.clone())
    }

    pub fn canvas_scene(&self, canvas: CanvasId) -> Option<String> {
        let output = self.inner.output(canvas)?;
        let control = if output.follow_main.load(Ordering::SeqCst) {
            &self.inner.control
        } else {
            &output.control
        };
        control
            .on_air(self.inner.platform.now())
            .map(|on_air| on_air.scene.to_string())
    }

    /// The newest frame of `target` — [`PROGRAM`], `"preview"` (studio
    /// mode's preview scene, drawn for a while after being asked for) or a
    /// source id — and its time. An error lists the valid targets.
    pub fn frame(&self, target: &str) -> Result<Option<(P::Frame, Time)>, String> {
        let slot = slot_of(&self.inner, target, MONITOR_FPS)?;
        // The program and the preview are drawn only while someone asks:
        // an idle one has no picture until its next frame.
        let frame = match target {
            target if self.inner.canvas_target(target).is_some() => wait_for_frame(&slot),
            scene if self.inner.scene_target(scene).is_some() => {
                let deadline = std::time::Instant::now() + super::FRESH_FRAME_WAIT;
                let mut from = Time::from_nanos(i64::MIN);
                loop {
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    let Some((frame, at)) = slot.wait_from(from, left) else {
                        break None;
                    };
                    if scene_frame_size(&self.inner, target, None).is_none_or(|wanted| {
                        let size = self.inner.platform.frame_size(&frame);
                        size.0 >= wanted.0 && size.1 >= wanted.1
                    }) {
                        break Some((frame, at));
                    }
                    // A tile may already be in the slot when full size is
                    // requested. Never return it as the one-off picture.
                    if std::time::Instant::now() >= deadline {
                        break None;
                    }
                    from = Time::from_nanos(at.as_nanos().saturating_add(1));
                }
            }
            _ => slot.newest_timed(),
        };
        Ok(frame.and_then(|(frame, at)| {
            P::retain_frame(&frame, crate::FrameUse::Auxiliary).map(|frame| (frame, at))
        }))
    }

    /// The newest frame of `target` (see [`Engine::frame`]) newer than
    /// `after` (an earlier frame's `seq`), as a JPEG of `quality` no wider
    /// than `max_width`, waiting up to `timeout` for one. `None` if none
    /// came in time.
    pub fn frame_jpeg(
        &self,
        target: &str,
        after: Option<u64>,
        timeout: Duration,
        max_width: Option<u32>,
        quality: f32,
        fps: Option<u32>,
    ) -> Result<Option<JpegFrame>, String> {
        let fps = fps.unwrap_or(MONITOR_FPS);
        let platform = &self.inner.platform;
        let mut from = after.map_or(Time::from_nanos(i64::MIN), |after| {
            Time::from_nanos(after.min(i64::MAX as u64 - 1) as i64 + 1)
        });
        let until = platform.now() + timeout;
        loop {
            // The slot is looked up again now and then: a source that
            // reopens gets a new one, and the preview must stay wanted.
            let slot = slot_of_sized(&self.inner, target, fps, (max_width, None))?;
            let generation = slot.cover.as_ref().map_or(0, |gate| gate.times());
            let left = until.saturating_since(platform.now());
            if let Some((frame, at)) = slot.wait_from(from, left.min(SLOT_RECHECK)) {
                if scene_frame_size(&self.inner, target, max_width).is_some_and(|wanted| {
                    let size = platform.frame_size(&frame);
                    size.0 < wanted.0 || size.1 < wanted.1
                }) {
                    if platform.now() >= until || self.inner.stopping.load(Ordering::SeqCst) {
                        return Ok(None);
                    }
                    from = Time::from_nanos(at.as_nanos().saturating_add(1));
                    continue;
                }
                // Drop the outer Production lease before JPEG encoding;
                // shadowing alone keeps it alive until the block ends.
                let retained = P::retain_frame(&frame, crate::FrameUse::Auxiliary);
                drop(frame);
                let Some(frame) = retained else {
                    return Ok(None);
                };
                let (jpeg, width, height) = platform
                    .encode_jpeg(&frame, max_width, quality)
                    .map_err(|err| format!("{err:#}"))?;
                if !slot.current()
                    || slot
                        .cover
                        .as_ref()
                        .is_some_and(|gate| gate.times() != generation)
                {
                    return Ok(None);
                }
                let stamp = target_canvas(&self.inner, target)
                    .and_then(|canvas| self.inner.output(canvas))
                    .and_then(|output| frame_stream::stamp_at(&output.drawn, at));
                return Ok(Some(JpegFrame {
                    seq: at.as_nanos().max(0) as u64,
                    width,
                    height,
                    jpeg,
                    revision: stamp.map(|stamp| stamp.revision),
                    layout_generation: stamp.map(|stamp| stamp.generation),
                }));
            }
            if platform.now() >= until || self.inner.stopping.load(Ordering::SeqCst) {
                return Ok(None);
            }
        }
    }

    /// `target`'s picture (see [`Engine::frame`]) as low-latency H.264 at
    /// most `max_width` wide and `fps` frames a second (changed later with
    /// [`FrameFeed::rate`]), for a monitor: the records of a stream shared
    /// with everyone watching the same at that width and profile, which runs while
    /// anyone does, at the highest rate any of them wants. An error lists
    /// the valid targets.
    pub fn frames(
        &self,
        target: &str,
        max_width: Option<u32>,
        fps: u32,
        profile: isocast_protocol::api::H264Profile,
    ) -> Result<FrameFeed, String> {
        let fps = fps.clamp(1, 60);
        let slot = slot_of_sized(&self.inner, target, fps, (max_width, None))?;
        let key = frame_stream::Key {
            target: target.to_string(),
            max_width,
            profile,
        };
        let inner = self.inner.clone();
        let target = target.to_string();
        frame_stream::watch(
            &self.inner.frame_streams,
            &self.inner.platform,
            key,
            fps,
            slot.cover.clone(),
            // Called with the stream's rate now (the highest any of its
            // viewers wants), which the program is drawn at least at.
            move |fps| stream_source(&inner, &target, fps, false, (max_width, None)),
        )
    }

    /// `target`'s picture (see [`Engine::frame`]) for a monitor in a
    /// native client on this machine: drawn by the GPU, fitted in
    /// `max_size`, into a ring of `slots` surfaces shared with the client,
    /// at most `fps` frames a second (changed later with
    /// [`SharedControl`](super::SharedControl)), while the feed lives;
    /// a source through its filters if `filtered`. An error lists the
    /// valid targets.
    pub fn shared_frames(
        &self,
        target: &str,
        max_size: (Option<u32>, Option<u32>),
        fps: u32,
        slots: u32,
        filtered: bool,
    ) -> Result<SharedFeed<P::SharedSurface>, String> {
        let fps = fps.clamp(1, 60);
        let slot = slot_of_sized_for(&self.inner, target, fps, max_size, true)?;
        let filters = (filtered && target_canvas(&self.inner, target).is_none()).then(|| {
            let (inner, id) = (self.inner.clone(), target.to_string());
            Box::new(move || {
                let setup = inner.state.read().setup.clone();
                let filters = setup
                    .source(&id)
                    .map_or_else(Vec::new, |s| s.filters.clone());
                (filters, inner.epoch())
            }) as shared_frames::LiveFilters
        });
        let inner = self.inner.clone();
        let request = shared_frames::Request {
            cover: slot.cover.clone(),
            target: target.to_string(),
            max_size,
            fps,
            slots,
        };
        let target = target.to_string();
        Ok(shared_frames::watch(
            &self.inner.platform,
            request,
            move |fps, size| stream_source(&inner, &target, fps, true, size),
            filters,
        ))
    }

    /// The highest frame rate any client's monitor stream asks for right
    /// now (see [`Engine::frames`]), if one runs: the program needn't be
    /// drawn faster than this for monitors alone.
    pub fn monitor_fps(&self) -> Option<u32> {
        frame_stream::highest_rate(&self.inner.frame_streams)
    }

    /// Whether a High profile monitor stream ([`Engine::frames`]) is
    /// guaranteed to be Constrained High on this platform (see
    /// [`Platform::monitor_h264_constrained_high`]).
    pub fn monitor_h264_constrained_high(&self) -> bool {
        self.inner.platform.monitor_h264_constrained_high()
    }

    /// An independent camera output; no change to recording routes or clocks.
    pub fn virtual_camera(&self, on_change: super::OnCameraChange) -> Result<super::VirtualCamera> {
        use isocast_protocol::virtual_camera::{Target, VirtualCameraStatus};
        let setup = self.setup();
        let settings = setup.virtual_camera.clone();
        settings
            .check_start(&setup, P::CAMERA_IS_MONITOR)
            .map_err(anyhow::Error::msg)?;
        let (width, height) = settings.output_size(&setup, P::CAMERA_IS_MONITOR);
        let fps = settings.fps(&setup);
        if settings.target == Target::Preview && self.inner.main.preview_scene.lock().is_none() {
            bail!(
                "virtual_camera.target: preview is empty; stage a scene with isocast preview ID, or choose program, scene or source"
            );
        }
        let extra = settings.target_canvas();
        if let Some(canvas) = extra {
            canvas_camera_slot(&self.inner, canvas, fps).map_err(anyhow::Error::msg)?;
        }
        let status = VirtualCameraStatus {
            settings: settings.clone(),
            width,
            height,
            fps,
            ..Default::default()
        };
        let inner = self.inner.clone();
        let source_guard = if settings.target == Target::Source {
            *inner.camera_source.lock() = settings.source.clone();
            let guard = CameraSourceGuard(inner.clone());
            *inner.wanted.lock() = true;
            inner.wake.notify_all();
            Some(guard)
        } else {
            None
        };
        let scene_guard = if settings.target == Target::Scene && !P::CAMERA_IS_MONITOR {
            let guard = CameraSceneGuard(inner.timeline.clone());
            if let Some(scene_id) = settings.scene.as_deref()
                && let Some(scenes) = inner.main.scenes.latest()
            {
                let mut sources = Vec::new();
                program::scenes_sources(&scenes, [scene_id], &mut sources);
                inner.timeline.set_consumer(
                    ActiveConsumer::VirtualCameraScene,
                    sources.iter().map(|id| &**id),
                );
            }
            Some(guard)
        } else {
            None
        };
        let vcam_scene_version = AtomicU64::new(0);
        let direct_screen = settings.target == Target::Source
            && settings
                .source
                .as_deref()
                .and_then(|id| setup.source(id))
                .is_some_and(|s| s.kind.is_screen());
        let began = std::time::Instant::now();
        super::virtual_camera::start(
            &self.inner.platform,
            self.inner.timeline.clocks.clone(),
            status,
            (
                self.inner.control.cover.clone(),
                self.inner.camera_cover.clone(),
            ),
            move |after, fps| {
                let _keep_source_open = &source_guard;
                let _keep_scene_active = &scene_guard;
                if inner.stopping.load(Ordering::SeqCst) {
                    bail!("virtual_camera: the engine stopped");
                }
                // Whatever it shows, covered it shows its canvas's covered
                // program, from the first covered frame on.
                let cover = &inner.control.cover;
                let cover_times = cover.times();
                let screen_from = cover.until();
                if screen_from == Time::MAX {
                    let slot = match extra {
                        Some(canvas) => canvas_camera_slot(&inner, canvas, fps),
                        None => slot_of(&inner, PROGRAM, fps),
                    }
                    .map_err(anyhow::Error::msg)?;
                    let Some(output) = inner.output(extra.unwrap_or(CanvasId::Main)) else {
                        return Ok(None);
                    };
                    output
                        .protected_program_wanted
                        .fetch_max(fps, Ordering::Relaxed);
                    let mut from = output.covered_from.load(Ordering::SeqCst);
                    if from == i64::MAX {
                        return Ok(None);
                    }
                    // `after` is a canvas's time unless it was the camera's own.
                    if !super::virtual_camera::own_clock::<P>(settings.target)
                        || inner.camera_cover.shown.load(Ordering::SeqCst) == cover_times
                    {
                        from = from.max(after.as_nanos() + 1);
                    }
                    let wait = if P::CAMERA_IS_MONITOR {
                        Duration::from_millis(250) / fps.max(1)
                    } else {
                        (Duration::from_millis(500) / fps.max(1)).min(Duration::from_millis(50))
                    };
                    return Ok(slot.wait_from(Time::from_nanos(from), wait).and_then(
                        |(frame, time)| {
                            let frame = P::retain_frame(&frame, crate::FrameUse::Auxiliary)?;
                            super::virtual_camera::Input::covered(
                                cover,
                                cover_times,
                                &output.covered_from,
                                frame,
                                time,
                            )
                        },
                    ));
                }
                if settings.target == Target::Scene && !P::CAMERA_IS_MONITOR {
                    let scene_id = settings.scene.as_deref().unwrap();
                    return Ok(inner.main.scenes.latest().map(|scenes| {
                        if vcam_scene_version.swap(scenes.version, Ordering::Relaxed)
                            != scenes.version
                        {
                            let mut sources = Vec::new();
                            program::scenes_sources(&scenes, [scene_id], &mut sources);
                            inner.timeline.set_consumer(
                                ActiveConsumer::VirtualCameraScene,
                                sources.iter().map(|id| &**id),
                            );
                        }
                        super::virtual_camera::Input::Scene(scenes, scene_id.to_owned())
                    }));
                }
                if !P::CAMERA_IS_MONITOR
                    && settings.target != Target::Source
                    && let Some(output) = inner.output(extra.unwrap_or(CanvasId::Main))
                {
                    let wanted = if settings.target == Target::Preview {
                        &output.camera_preview_wanted
                    } else {
                        &output.protected_program_wanted
                    };
                    wanted.fetch_max(fps, Ordering::Relaxed);
                }
                let slot = match (settings.target, extra) {
                    // A contained failure of the extra canvas fails the
                    // camera, saying why, rather than dropping every frame
                    // quietly.
                    (_, Some(canvas)) => canvas_camera_slot(&inner, canvas, fps),
                    (Target::Program, None) => slot_of(&inner, PROGRAM, fps),
                    (Target::Scene, None) if P::CAMERA_IS_MONITOR => scene_slot(
                        &inner,
                        CanvasId::Main,
                        settings.scene.as_deref().unwrap(),
                        fps,
                        (Some(width), Some(height)),
                        false,
                    ),
                    (Target::Preview, None) => slot_of(&inner, "preview", fps),
                    (Target::Source, None) => {
                        slot_of(&inner, settings.source.as_deref().unwrap(), fps)
                    }
                    (Target::Scene | Target::Vertical | Target::Canvas, None) => Err(
                        "virtual_camera.canvas: give an extra canvas's id for target = canvas"
                            .to_string(),
                    ),
                };
                let slot = match slot {
                    Ok(slot) => slot,
                    // A screen being reopened can temporarily have no slot;
                    // stop holding once it is removed, changed, or failed.
                    Err(_)
                        if direct_screen
                            && screen_from.as_nanos() != i64::MIN
                            && settings.source.as_deref().is_some_and(|id| {
                                let state = inner.state.read();
                                state.setup.source(id).is_some_and(|s| s.kind.is_screen())
                                    && state
                                        .sources
                                        .get(id)
                                        .is_none_or(|live| live.run != SourceRun::Failed)
                            }) =>
                    {
                        return Ok(Some(super::virtual_camera::Input::NoScreen));
                    }
                    Err(_)
                        if settings.target == Target::Source
                            && began.elapsed() < FIRST_FRAME_TIMEOUT
                            && !settings.source.as_deref().is_some_and(|id| {
                                inner
                                    .state
                                    .read()
                                    .setup
                                    .source(id)
                                    .is_some_and(|s| s.kind.is_disabled())
                            }) =>
                    {
                        return Ok(None);
                    }
                    Err(message) => return Err(anyhow::Error::msg(message)),
                };
                let frame = if settings.target == Target::Source {
                    // Read `now` before re-reading Cover after `slot_of` (which
                    // may wait on `inner.state`), so an on->off cycle during
                    // `slot_of` cannot stamp a covered-era frame as `now`.
                    let now = inner.platform.now();
                    let until = cover.until();
                    if cover.times() != cover_times || until == Time::MAX {
                        return Ok(None);
                    }
                    let newest = slot.viewer_frame(None, until);
                    if newest.is_none()
                        && slot.screen_running.is_some()
                        && until.as_nanos() != i64::MIN
                    {
                        return Ok(Some(super::virtual_camera::Input::NoScreen));
                    }
                    newest.map(|(frame, _)| (frame, now))
                } else {
                    slot.wait_from(
                        Time::from_nanos(after.as_nanos() + 1).max(screen_from),
                        if P::CAMERA_IS_MONITOR {
                            // Allow compositor jitter, but don't borrow the
                            // next camera tick waiting for a fresh picture.
                            Duration::from_millis(250) / fps.max(1)
                        } else {
                            (Duration::from_millis(500) / fps.max(1)).min(Duration::from_millis(50))
                        },
                    )
                };
                Ok(frame.and_then(|(frame, time)| {
                    P::retain_frame(&frame, crate::FrameUse::Auxiliary)
                        .map(|frame| super::virtual_camera::Input::Frame(frame, time))
                }))
            },
            on_change,
        )
    }

    /// Wait up to `limit` for covered frames from active compositors and
    /// the virtual camera. Network and device writers acknowledge separately
    /// through [`Cover::wait_outputs`] on the same deadline.
    pub fn wait_covered(&self, limit: Duration) -> CoverShown {
        let inner = &self.inner;
        let times = inner.control.cover.times();
        let deadline = std::time::Instant::now() + limit;
        let mut shown = CoverShown::default();
        loop {
            shown.late.clear();
            let canvases = std::iter::once(CanvasId::Main).chain(inner.extras.iter().map(|e| e.id));
            for canvas in canvases {
                let Some(output) = inner.output(canvas) else {
                    continue;
                };
                if output.program.stopped().is_some()
                    || (output.program_video.is_empty()
                        && !output.program.has_frame()
                        && !output.program_rgb.has_frame())
                {
                    continue;
                }
                shown.running = true;
                if output.cover_shown.load(Ordering::SeqCst) < times {
                    shown.late.push(format!("the {}", canvas_words(canvas)));
                }
            }
            let camera = &inner.camera_cover;
            if camera.running.load(Ordering::SeqCst) {
                shown.running = true;
                if camera.shown.load(Ordering::SeqCst) < times {
                    shown.late.push("the virtual camera".into());
                }
            }
            if shown.late.is_empty()
                || !inner.control.cover.is_on()
                || std::time::Instant::now() >= deadline
            {
                return shown;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// The program's frames and mix for an output like a stream, from the
    /// next frame on. Audio may queue `depth` chunks; video keeps only its
    /// latest eight pictures so a stalled stream cannot pin the whole pool.
    pub fn tap_program(&self, depth: usize) -> ProgramTap<P::Frame> {
        self.program_tap_source()
            .tap(depth, Arc::new(AtomicU64::new(0)))
            .expect("the main canvas always exists")
    }

    /// A separate early program monitor mix as shared 48 kHz stereo Opus.
    pub fn opus(&self) -> Result<super::OpusFeed> {
        super::opus_stream::watch(&self.inner.opus_stream, self.program_tap_source())
    }

    pub(crate) fn program_tap_source(&self) -> ProgramTapSource<P> {
        ProgramTapSource(self.inner.clone(), CanvasId::Main)
    }

    pub(crate) fn canvas_tap_source(&self, canvas: CanvasId) -> Result<ProgramTapSource<P>> {
        if self.inner.output(canvas).is_none() {
            bail!("{}", canvas_off(canvas));
        }
        Ok(ProgramTapSource(self.inner.clone(), canvas))
    }

    /// The program's shared encoders, for outputs that take it compressed.
    pub(crate) fn encoders(&self) -> &crate::stream::encoder::Encoders {
        &self.inner.main.encoders
    }

    /// The count of ticks `canvas`'s program missed, live (for replay
    /// buffers' status); None while that canvas is off.
    pub(crate) fn program_misses(&self, canvas: CanvasId) -> Option<Arc<AtomicU64>> {
        self.inner
            .output(canvas)
            .map(|output| output.frames_missed.clone())
    }

    pub(crate) fn canvas_encoders(
        &self,
        canvas: CanvasId,
    ) -> Result<&crate::stream::encoder::Encoders> {
        self.inner
            .output(canvas)
            .map(|output| &output.encoders)
            .ok_or_else(|| anyhow::anyhow!("{}", canvas_off(canvas)))
    }

    pub fn stream_canvas(
        &self,
        canvas: CanvasId,
        id: &str,
        settings: isocast_protocol::stream::StreamSettings,
        key: String,
        on_change: crate::stream::OnChange,
    ) -> Result<crate::stream::Stream> {
        crate::stream::start_canvas(self, canvas, id, settings, key, on_change)
    }

    pub fn stream_canvas_with_peers(
        &self,
        canvas: CanvasId,
        id: &str,
        settings: isocast_protocol::stream::StreamSettings,
        key: String,
        on_change: crate::stream::OnChange,
        peer_active: Option<crate::stream::PeerActive>,
    ) -> Result<crate::stream::Stream> {
        crate::stream::start_canvas_with_peers(
            self,
            canvas,
            id,
            settings,
            key,
            on_change,
            peer_active,
        )
    }

    /// Whether a recording is running.
    pub fn is_recording(&self) -> bool {
        self.inner.recording.load(Ordering::SeqCst)
    }

    /// Record the setup the engine runs, blocking until the recording ends
    /// (when `options.stop` is set, after `options.duration`, when the disk
    /// is nearly full, or when every file has failed).
    pub fn record(&self, options: &RecordOptions) -> Result<Report> {
        let inner = &self.inner;
        if inner.recording.swap(true, Ordering::SeqCst) {
            bail!("already recording; stop the current recording first");
        }
        let _active = ActiveRecording::enter();
        let _awake = inner.platform.keep_awake("Isocast is recording");
        let _preview_priority = crate::governor::Recording::new(&inner.state.read().setup.governor);
        *inner.audio_stops.lock() = Some(Vec::new());
        let result = isocast_diagnostics::contain("recording", || record(self, options))
            .map_err(anyhow::Error::msg)
            .and_then(|r| r);
        // No finalizer remains after return, including a contained panic.
        // Stale pending metadata must not leave the next session busy forever.
        inner.control.metadata_pending.lock().clear();
        self.release_pins();
        *inner.audio_stops.lock() = None;
        inner.recording.store(false, Ordering::SeqCst);
        result
    }
}

static ACTIVE_RECORDINGS: AtomicU32 = AtomicU32::new(0);

/// Whether any engine in this process is currently recording.
pub(crate) fn any_recording() -> bool {
    ACTIVE_RECORDINGS.load(Ordering::Acquire) > 0
}

struct ActiveRecording;

impl ActiveRecording {
    fn enter() -> Self {
        ACTIVE_RECORDINGS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for ActiveRecording {
    fn drop(&mut self) {
        ACTIVE_RECORDINGS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Clears `ActiveConsumer::VirtualCameraScene` when the virtual camera stops.
struct CameraSceneGuard(Arc<Timeline>);

impl Drop for CameraSceneGuard {
    fn drop(&mut self) {
        self.0.clear_consumer(ActiveConsumer::VirtualCameraScene);
    }
}

/// Clears `ActiveConsumer::IsoRecording` when a recording ends or aborts.
struct IsoActiveGuard(Arc<Timeline>);

impl IsoActiveGuard {
    fn new<'a>(timeline: Arc<Timeline>, sources: impl IntoIterator<Item = &'a str>) -> Self {
        timeline.set_consumer(ActiveConsumer::IsoRecording, sources);
        Self(timeline)
    }
}

impl Drop for IsoActiveGuard {
    fn drop(&mut self) {
        self.0.clear_consumer(ActiveConsumer::IsoRecording);
    }
}

/// Clears `ActiveConsumer::Preview(canvas)` when a program compositor stops.
struct ClearPreviewConsumer {
    timeline: Arc<Timeline>,
    canvas: CanvasId,
}

impl Drop for ClearPreviewConsumer {
    fn drop(&mut self) {
        self.timeline
            .clear_consumer(ActiveConsumer::Preview(self.canvas));
    }
}

/// Returning a camera-only source to the ordinary source lifecycle happens
/// on every exit, including failed native startup or a disconnected camera.
struct CameraSourceGuard<P: Platform>(Arc<Inner<P>>);

impl<P: Platform> Drop for CameraSourceGuard<P> {
    fn drop(&mut self) {
        *self.0.camera_source.lock() = None;
        if !self.0.stopping.load(Ordering::SeqCst) {
            *self.0.wanted.lock() = true;
            self.0.wake.notify_all();
        }
    }
}

impl<P: Platform> Drop for Engine<P> {
    fn drop(&mut self) {
        if !self.inner.stopping.load(Ordering::SeqCst) {
            self.stop();
        }
    }
}

fn pinned<P: Platform>(state: &State<P>, id: &str) -> bool {
    state.pins.iter().any(|pin| pin == id) || state.ended_screens.contains(id)
}

fn statuses<P: Platform>(state: &State<P>, now: Time) -> Vec<SourceStatus> {
    state
        .sources
        .iter()
        .map(|(id, live)| SourceStatus {
            received_fps: live.video.as_ref().map(|v| v.slot.received_fps()),
            ..live.source_status(id, now)
        })
        .collect()
}

/// The sources a setup runs: every scene's (so switching never waits for
/// one), the program mix's and its sidechains, the ISO sources, and those
/// being monitored.
/// The source ids the live engine opens for `setup`.
pub fn needed_source_ids(setup: &Setup) -> Vec<String> {
    needed_sources(setup)
}

fn needed_sources(setup: &Setup) -> Vec<String> {
    let mut ids: Vec<&str> = Vec::new();
    ids.extend(setup.scenes.iter().flat_map(|s| s.any_sources()));
    // Other canvases' layouts use the very same opened sources and frame
    // slots.
    let extras: Vec<Setup> = setup
        .extra_canvas_ids()
        .into_iter()
        .filter_map(|canvas| setup.for_canvas(canvas))
        .collect();
    for extra in &extras {
        ids.extend(extra.scenes.iter().flat_map(|s| s.all_sources()));
    }
    ids.extend(setup.recording.program.audio.iter().map(String::as_str));
    ids.extend(sidechain_sources(setup));
    let iso = &setup.recording.iso;
    if iso.enabled {
        ids.extend(
            iso.sources
                .iter()
                .chain(iso.listed_audio())
                .map(String::as_str),
        );
    }
    ids.extend(
        setup
            .sources
            .iter()
            .filter(|s| s.kind.has_audio() && s.audio.monitor != Monitoring::Off)
            .map(|s| s.id.as_str()),
    );
    // What sources' masks show runs while they do (#115).
    let mut masks = setup.mask_needs(&ids);
    for extra in &extras {
        masks.extend(extra.mask_needs(&ids));
    }
    ids.extend(masks);
    let mut unique: Vec<String> = Vec::new();
    for id in ids {
        if setup.source(id).is_some() && !unique.iter().any(|u| u == id) {
            unique.push(id.to_string());
        }
    }
    unique
}

/// Why the canvas can't change from `current` to `new`: the program's
/// frames are being recorded or streamed at the current size and rate.
fn canvas_refusal<P: Platform>(inner: &Inner<P>, current: &Canvas, new: &Canvas) -> Option<String> {
    let canvas = |c: &Canvas| (c.width, c.height, c.fps);
    (canvas(current) != canvas(new)
        && (!inner.main.program_video.is_empty() || inner.recording.load(Ordering::SeqCst)))
    .then(|| {
        format!(
            "the canvas stays {}×{} at {} fps while recording, streaming or keeping a replay \
             buffer; change it once they stop",
            current.width, current.height, current.fps
        )
    })
}

fn setup_refusal<P: Platform>(
    inner: &Inner<P>,
    state: &State<P>,
    new: &Setup,
) -> Option<isocast_protocol::Issue> {
    let current = &state.setup;
    if inner.platform.retiring_video() && !restartable_graph(new) {
        return Some(isocast_protocol::Issue {
            path: "sources".into(),
            message: "wait for GPU recovery before adding an unrestartable source or stinger"
                .into(),
        });
    }
    // An open endpoint would record playback before an asynchronous reopen;
    // a pinned take cannot reopen at all. Check the actual live source,
    // even if an edit has already removed its definition from the setup.
    if !current.monitors()
        && let Some(index) = new
            .sources
            .iter()
            .position(|s| s.audio.monitor != Monitoring::Off)
        && let Some((id, mode)) = state.sources.iter().find_map(|(id, s)| {
            s.desktop_mode
                .as_ref()
                .filter(|m| m.captures_monitor)
                .map(|m| (id, m.name))
        })
    {
        return Some(isocast_protocol::Issue {
            path: format!("sources[{index}].audio.monitor"),
            message: format!(
                "desktop source {id:?} is running in {mode} mode and would record monitor playback. Leave monitoring off, or stop the engine after recording and enable monitoring before reopening desktop audio"
            ),
        });
    }
    // Outputs are made once per canvas id for the engine's life: a setup
    // whose new canvases don't fit is refused here, not skipped later
    // (#84 review M6).
    let free = MAX_ENGINE_CANVASES - inner.extras.iter().count();
    let fresh: Vec<CanvasId> = new
        .extra_canvas_ids()
        .into_iter()
        .filter(|id| inner.extras.get(*id).is_none())
        .collect();
    if fresh.len() > free {
        return Some(isocast_protocol::Issue {
            path: new.canvas_field(fresh[free]),
            message: format!(
                "this live engine has made outputs for {} canvases already, the most it \
                 holds; restart the engine once nothing records or streams (`isocast \
                 restart`), then apply this again",
                MAX_ENGINE_CANVASES - free
            ),
        });
    }
    if let Some(message) = canvas_refusal(inner, &current.canvas, &new.canvas) {
        return Some(isocast_protocol::Issue {
            path: "canvas".into(),
            message,
        });
    }
    let mut ids = current.extra_canvas_ids();
    for id in new.extra_canvas_ids() {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    for id in ids {
        let size = |setup: &Setup| setup.extra_canvas(id).map(|v| v.canvas(&setup.canvas));
        let field = if current.has_canvas(id) {
            current.canvas_field(id)
        } else {
            new.canvas_field(id)
        };
        if size(current) != size(new)
            && (inner
                .extras
                .get(id)
                .is_some_and(|extra| !extra.output.program_video.is_empty())
                // Recording has snapshotted its formats before routes are
                // added (source opens, disk checks and encoder placement
                // may still run).
                || inner.recording.load(Ordering::SeqCst) && current.has_canvas(id))
        {
            return Some(isocast_protocol::Issue {
                path: field,
                message: "the canvas stays at its current size and fps while recording, streaming or keeping a replay buffer; change it once they stop".into(),
            });
        }
        if inner.recording.load(Ordering::SeqCst)
            && current.extra_canvas(id).map(|v| v.follow_main)
                != new.extra_canvas(id).map(|v| v.follow_main)
        {
            return Some(isocast_protocol::Issue {
                path: format!("{field}.follow_main"),
                message: "change scene linking once the recording stops".into(),
            });
        }
    }
    None
}

fn restartable_graph(setup: &Setup) -> bool {
    setup.sources.iter().all(|s| {
        !s.kind.has_video()
            || matches!(
                s.kind,
                SourceKind::Display(_)
                    | SourceKind::Window(_)
                    | SourceKind::Application(_)
                    | SourceKind::TestPattern(_)
            )
    }) && stinger_files(setup).is_empty()
}

/// The stinger videos `setup`'s transitions play.
fn stinger_files(setup: &Setup) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    for (_, transition) in setup.transitions() {
        if let TransitionKind::Stinger(stinger) = &transition.kind
            && !files.contains(&stinger.file)
        {
            files.push(stinger.file.clone());
        }
    }
    files
}

fn desktop_mode(
    platform: &impl Platform,
    setup: &Setup,
    id: &str,
) -> Option<crate::SystemAudioMode> {
    match &setup.source(id)?.kind {
        SourceKind::SystemAudio(s) => platform.system_audio_mode(&s.exclude, setup.monitors()),
        _ => None,
    }
}

/// The apps display source `id` leaves out.
fn hidden_apps<'a>(setup: &'a Setup, id: &str) -> Option<&'a Vec<HiddenApp>> {
    match &setup.source(id)?.kind {
        SourceKind::Display(display) => Some(&display.hidden_apps),
        _ => None,
    }
}

/// What source `id` is opened as: a change means opening it again.
fn definition_of(platform: &impl Platform, setup: &Setup, id: &str) -> serde_json::Value {
    setup
        .source(id)
        .and_then(|source| {
            let mut definition = serde_json::to_value(&source.kind).ok()?;
            // Identity hints are only used for USB port-change fallback when
            // opening a missing device; changing them must never close and
            // reopen an already running capture.
            if matches!(
                source.kind,
                SourceKind::Camera(_) | SourceKind::Microphone(_)
            ) && let Some(fields) = definition.as_object_mut()
            {
                fields.remove("device_name");
                fields.remove("device_model");
                // Handled directly by `camera_off_reason` so toggling
                // `shutdown_when_hidden` on an active camera never reopens it.
                if matches!(source.kind, SourceKind::Camera(_)) {
                    fields.remove("enabled");
                    fields.remove("shutdown_when_hidden");
                }
            }
            // It changes while the source runs (`Engine::update`).
            if platform.hides_apps()
                && let Some(fields) = definition.as_object_mut()
            {
                fields.remove("hidden_apps");
            }
            if let Some(mode) = desktop_mode(platform, setup, id) {
                definition["capture_mode"] = mode.name.into();
            }
            // A picture's rate follows the canvas (a test pattern has its
            // own): a new canvas rate opens it again, so its ISO file
            // records at that rate.
            if source.kind.has_video()
                && !matches!(source.kind, SourceKind::TestPattern(_))
                && let Some(fields) = definition.as_object_mut()
            {
                fields.insert("canvas_fps".into(), setup.canvas.fps.into());
            }
            // A screen's capture depth follows its ISO file: a new depth
            // opens it again (a recording keeps it as it is).
            if matches!(
                source.kind,
                SourceKind::Display(_) | SourceKind::Window(_) | SourceKind::Application(_)
            ) && setup.recording.iso.captures_ten_bit(source)
                && let Some(fields) = definition.as_object_mut()
            {
                fields.insert("capture_ten_bit".into(), true.into());
            }
            Some(definition)
        })
        .unwrap_or_default()
}

/// Open the sources the reconciler is asked for, one setup at a time.
fn reconciler<P: Platform>(inner: &Arc<Inner<P>>) {
    loop {
        let target_gen = {
            let mut wanted = inner.wanted.lock();
            loop {
                if inner.stopping.load(Ordering::SeqCst) {
                    return;
                }
                if std::mem::take(&mut *wanted) {
                    break inner
                        .wait_state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .wanted_gen;
                }
                wanted.wait(&inner.wake);
            }
        };
        reconcile(inner);
        {
            let mut wait = inner
                .wait_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            wait.reconciled_gen = wait.reconciled_gen.max(target_gen);
            wait.source_events += 1;
        }
        inner.wait_cv.notify_all();
    }
}

/// Why camera `id` should be kept closed right now, or `None` when it should
/// run. Leaves an expired `hidden_since` entry in place so `housekeeping` and
/// the `reconcile` it wakes agree; `reconcile` removes it once closed.
fn camera_off_reason<P: Platform>(
    inner: &Inner<P>,
    setup: &Setup,
    id: &str,
    has_capture: bool,
    hidden_since: &mut HashMap<String, Time>,
    now: Time,
    wall: std::time::Instant,
) -> Option<&'static str> {
    use isocast_protocol::api::{SOURCE_OFF_HIDDEN, SOURCE_OFF_MANUAL};
    let Some(SourceKind::Camera(camera)) = setup.source(id).map(|s| &s.kind) else {
        hidden_since.remove(id);
        return None;
    };
    if !camera.enabled {
        hidden_since.remove(id);
        return Some(SOURCE_OFF_MANUAL);
    }
    if !camera.shutdown_when_hidden {
        hidden_since.remove(id);
        return None;
    }
    let active = inner.timeline.is_source_active_at(id, wall)
        || inner.camera_source.lock().as_deref() == Some(id);
    if active {
        hidden_since.remove(id);
        return None;
    }
    // Never open a hidden camera just to close it after the grace period;
    // only hold an already-open capture across quick scene flips.
    if !has_capture {
        hidden_since.remove(id);
        return Some(SOURCE_OFF_HIDDEN);
    }
    let since = *hidden_since.entry(id.to_string()).or_insert(now);
    (now.saturating_since(since) >= source::CAMERA_IDLE_GRACE).then_some(SOURCE_OFF_HIDDEN)
}

/// Bring the engine's sources in line with `setup`: open new and changed
/// ones (all at once, outside the lock), close those no longer used or turned
/// off (unless a recording uses them), and retry those that failed.
fn reconcile<P: Platform>(inner: &Arc<Inner<P>>) {
    let mut opening = Vec::new();
    let mut closed = Vec::new();
    let mut warnings = Vec::new();
    let mut off_events = Vec::new();
    let (setup, closing) = {
        let mut state = inner.state.lock();
        let setup = state.setup.clone();
        let mut needed = needed_sources(&setup);
        if let Some(id) = inner.camera_source.lock().clone()
            && !needed.contains(&id)
        {
            needed.push(id);
        }
        let now = inner.platform.now();
        let wall = std::time::Instant::now();
        for id in &needed {
            if inner.opening.lock().contains(id) {
                continue;
            }
            let definition = definition_of(&inner.platform, &setup, id);
            let is_pinned = pinned(&state, id);
            let has_capture = state.sources.get(id).is_some_and(Live::has_capture);
            let off_reason = if is_pinned {
                state.hidden_since.remove(id);
                setup
                    .source(id)
                    .filter(|s| s.kind.is_disabled())
                    .map(|_| isocast_protocol::api::SOURCE_OFF_MANUAL)
            } else {
                camera_off_reason(
                    inner,
                    &setup,
                    id,
                    has_capture,
                    &mut state.hidden_since,
                    now,
                    wall,
                )
            };
            if let Some(live) = state.sources.get(id)
                && is_pinned
            {
                if live.definition != definition || off_reason.is_some() {
                    warnings.push(EngineEvent::Warning(format!(
                        "{id}: the recording keeps the source as it was; the change applies \
                         once it stops"
                    )));
                }
                continue;
            }
            if let Some(reason) = off_reason {
                let next = Live::off(definition, reason);
                let status = next.source_status(id, now);
                let prev = state.sources.get(id).map(|old| old.source_status(id, now));
                let def_changed = state
                    .sources
                    .get(id)
                    .is_some_and(|old| old.definition != next.definition);
                if prev.as_ref() != Some(&status) || def_changed {
                    if let Some(old) = state.sources.insert(id.clone(), next)
                        && (old.video.is_some() || old.audio.is_some() || old.opened.is_some())
                    {
                        closed.push(old);
                    }
                    state.hidden_since.remove(id);
                    if prev.as_ref() != Some(&status) {
                        off_events.push(EngineEvent::Source(status));
                    }
                }
                continue;
            }
            match state.sources.get(id) {
                Some(live) if live.definition == definition && live.has_capture() => {}
                // Only `screen_pick` (which reopens it) can open it now.
                Some(live) if live.definition == definition && live.needs_pick => {}
                // Wait out a fresh mid-run failure's retry interval before
                // trying again; setup edits take the arm below at once.
                Some(live)
                    if live.definition == definition
                        && live.retry_after.is_some_and(|at| now < at) => {}
                Some(live) if live.definition == definition => {
                    let retry = matches!(
                        live.run,
                        SourceRun::Failed | SourceRun::WaitingForPermission
                    );
                    let timed_retry = live.retry_after.is_some();
                    opening.push((id.clone(), definition, retry, timed_retry));
                }
                _ => opening.push((id.clone(), definition, false, false)),
            }
        }
        let gone: Vec<String> = state
            .sources
            .keys()
            .filter(|id| !needed.contains(id) && !pinned(&state, id))
            .cloned()
            .collect();
        for id in gone {
            closed.extend(state.sources.remove(&id));
            state.retained_audio_routes.remove(&id);
            state.hidden_since.remove(&id);
        }
        let closing = (!closed.is_empty())
            .then(|| publish(inner, &mut state))
            .flatten();
        (setup, closing)
    };
    drop(closing);
    // Daemon callbacks may need a fresh source snapshot. Never call them
    // under engine state: the daemon acquires its state before ours.
    for warning in warnings {
        inner.event(warning);
    }
    drop(closed);
    // Announce `off` only after dropping the capture so the device is
    // already closed when clients observe it.
    for event in off_events {
        inner.event(event);
    }
    for (id, definition, retry, timed_retry) in opening {
        inner.opening.lock().insert(id.clone());
        let permission = setup
            .source(&id)
            .and_then(|s| inner.platform.source_permission(&s.kind));
        let budget = source::begin_open(&inner.platform, &setup, &id);
        let open_gen = if retry {
            // Keep the last failure or permission error visible while
            // retrying instead of wiping it with `opening` / empty error.
            // Drop any dead handles from a stopped capture before reopening.
            let (dead, closing, open_gen) = {
                let mut state = inner.state.lock();
                if inner.stopping.load(Ordering::SeqCst) || pinned(&state, &id) {
                    (None, None, None)
                } else {
                    let open_gen = state.reopen_gen.get(&id).copied().unwrap_or(0);
                    let mut retained = None;
                    let dead = state.sources.get_mut(&id).and_then(|live| {
                        if timed_retry {
                            live.retry_after = Some(inner.platform.now() + RETRY_INTERVAL);
                        }
                        let video = live.video.take();
                        let audio = live.audio.take();
                        let opened = live.opened.take();
                        retained = audio.as_ref().map(RetainedAudioRoutes::keep);
                        (video.is_some() || audio.is_some() || opened.is_some())
                            .then_some((video, audio, opened))
                    });
                    if let Some(retained) = retained {
                        state.retained_audio_routes.insert(id.clone(), retained);
                    }
                    let closing = dead.is_some().then(|| publish(inner, &mut state)).flatten();
                    (dead, closing, Some(open_gen))
                }
            };
            drop(closing);
            drop(dead);
            let Some(open_gen) = open_gen else {
                inner.opening.lock().remove(&id);
                continue;
            };
            open_gen
        } else {
            let pending = Live::opening(
                definition.clone(),
                budget.wait_for_picture,
                permission.as_ref().map(|p| {
                    format!(
                        "waiting for permission: {p}; {}",
                        isocast_protocol::platform_text::select_linux(
                            "check macOS Privacy & Security or its permission prompt",
                            "check Windows Settings › Privacy & security (Privacy on Windows 10); Camera and Microphone must allow desktop apps (isocastd.exe)",
                            "check that the device exists and isn't held by another app, and that PipeWire and the desktop's screen-sharing portal are running"
                        )
                    )
                }),
            );
            let event = pending.status(&id, inner.platform.now());
            let (old, closing, open_gen) = {
                let mut state = inner.state.lock();
                if inner.stopping.load(Ordering::SeqCst) || pinned(&state, &id) {
                    (None, None, None)
                } else {
                    let open_gen = state.reopen_gen.get(&id).copied().unwrap_or(0);
                    let old = state.sources.insert(id.clone(), pending);
                    if let Some(audio) = old
                        .as_ref()
                        .filter(|old| old.run == SourceRun::Failed)
                        .and_then(|old| old.audio.as_ref())
                    {
                        state
                            .retained_audio_routes
                            .insert(id.clone(), RetainedAudioRoutes::keep(audio));
                    }
                    let closing = publish(inner, &mut state);
                    (old, closing, Some(open_gen))
                }
            };
            drop(closing);
            drop(old);
            let Some(open_gen) = open_gen else {
                inner.opening.lock().remove(&id);
                continue;
            };
            inner.event(event);
            open_gen
        };
        let inner = inner.clone();
        let setup = setup.clone();
        // Publish each result independently: one hidden permission prompt
        // must not withhold the other sources, edits, or engine shutdown.
        thread::spawn(move || {
            let result = inner
                .worker("source open", || {
                    source::open_with_claims(
                        &inner.platform,
                        &setup,
                        &id,
                        &inner.timeline,
                        inner.control.data(),
                        budget,
                        Some(inner.device_claims.clone()),
                    )
                })
                .map_err(anyhow::Error::msg)
                .and_then(|r| r);
            let mut state = inner.state.lock();
            let current = state.setup.clone();
            let still_needed = !inner.stopping.load(Ordering::SeqCst)
                && (needed_sources(&current).contains(&id)
                    || inner.camera_source.lock().as_ref() == Some(&id));
            let off = camera_off_reason(
                &inner,
                &current,
                &id,
                false,
                &mut state.hidden_since,
                inner.platform.now(),
                std::time::Instant::now(),
            );
            let wanted = still_needed
                && off.is_none()
                && state.reopen_gen.get(&id).copied().unwrap_or(0) == open_gen
                && definition_of(&inner.platform, &current, &id) == definition
                // It may hold a picture of an app hidden while it opened.
                && hidden_apps(&current, &id) == hidden_apps(&setup, &id);
            let mut replaced = None;
            let mut removed = None;
            let mut closing = None;
            let event = if wanted {
                let live = match result {
                    Ok(opened) => {
                        // Fixed-layout ISO/file tracks may only keep their
                        // routes when the reopened capture has the same
                        // interleaved channel count. Otherwise give the new
                        // reader fresh routes (the program mix reconnects to
                        // them) and leave the old file track honestly ended.
                        let routes = state
                            .retained_audio_routes
                            .remove(&id)
                            .and_then(|retained| {
                                retained
                                    .reuse_for(opened.audio.as_ref().map(|audio| audio.channels))
                            });
                        // Re-pin a recovered source that still feeds an ISO
                        // audio writer so a later mid-recording edit cannot
                        // silently drop the track without an audio_stops entry.
                        // `record()` drops `Unroute` before `release_pins()`
                        // takes `inner.state`, so the pin cannot outlive it.
                        if routes.as_deref().is_some_and(Routes::has_recording_audio)
                            && !state.pins.iter().any(|pin| pin == &id)
                        {
                            state.pins.push(id.clone());
                        }
                        Live::running(&inner, &current, &id, definition, opened, routes)
                    }
                    Err(err) if err.is::<crate::NotChosen>() => {
                        Live::waiting_for_pick(definition, &id, err)
                    }
                    Err(err) => {
                        let mut live = Live::failed(definition, format!("source {id:?}: {err:#}"));
                        if timed_retry {
                            live.retry_after = Some(inner.platform.now() + RETRY_INTERVAL);
                        }
                        let message = format!("{err:#}").to_lowercase();
                        let device_permission = setup.source(&id).is_some_and(|s| {
                            matches!(
                                s.kind,
                                SourceKind::Camera(_)
                                    | SourceKind::Microphone(_)
                                    | SourceKind::Display(_)
                                    | SourceKind::Window(_)
                                    | SourceKind::Application(_)
                                    | SourceKind::SystemAudio(_)
                                    | SourceKind::ApplicationAudio(_)
                            )
                        });
                        let missing_permission = permission.or_else(|| {
                            err.downcast_ref::<source::PermissionNeeded>()
                                .map(|p| p.label.to_string())
                        });
                        if let Some(permission) = missing_permission
                            && (device_permission
                                || err.is::<source::PermissionNeeded>()
                                || message.contains("permission")
                                || message.contains("not permitted")
                                || message.contains("not authorized")
                                || message.contains("access denied")
                                || err.chain().any(|e| {
                                    e.downcast_ref::<std::io::Error>().is_some_and(|e| {
                                        e.kind() == std::io::ErrorKind::PermissionDenied
                                    })
                                }))
                        {
                            live.run = SourceRun::WaitingForPermission;
                            live.error = Some(format!(
                                "waiting for permission: {permission}; source {id:?}: {err:#}"
                            ));
                        }
                        live
                    }
                };
                let now = inner.platform.now();
                let status = live.source_status(&id, now);
                let prev = state
                    .sources
                    .get(&id)
                    .map(|old| old.source_status(&id, now));
                let changed = prev.as_ref() != Some(&status);
                let had_media = state.sources.get(&id).is_some_and(|old| {
                    old.video.is_some() || old.audio.is_some() || old.opened.is_some()
                });
                let has_media =
                    live.video.is_some() || live.audio.is_some() || live.opened.is_some();
                replaced = state.sources.insert(id.clone(), live);
                if changed || had_media || has_media {
                    closing = publish(&inner, &mut state);
                }
                changed.then_some(EngineEvent::Source(status))
            } else {
                // Drop an obsolete native capture outside the state lock.
                if let Ok(opened) = result {
                    replaced = Some(Live::closed(opened));
                }
                if !pinned(&state, &id) {
                    removed = state.sources.remove(&id);
                    if !still_needed {
                        state.retained_audio_routes.remove(&id);
                    }
                }
                None
            };
            drop(state);
            drop(closing);
            drop(replaced);
            drop(removed);
            inner.opening.lock().remove(&id);
            if !wanted && !inner.stopping.load(Ordering::SeqCst) {
                let mut w = inner.wanted.lock();
                *w = true;
                inner
                    .wait_state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .wanted_gen += 1;
                inner.wake.notify_all();
            }
            {
                inner
                    .wait_state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .source_events += 1;
            }
            inner.wait_cv.notify_all();
            if let Some(event) = event {
                inner.event(event);
            }
        });
    }

    // Stinger videos the setup's transitions play.
    let files = stinger_files(&setup);
    let loaded: Vec<String> = inner.state.lock().stingers.keys().cloned().collect();
    let missing: Vec<&String> = files.iter().filter(|f| !loaded.contains(f)).collect();

    let platform = &inner.platform;
    let stingers = thread::scope(|scope| {
        let stingers: Vec<_> = missing
            .iter()
            .map(|file| {
                let setup = &setup;
                scope.spawn(move || {
                    let id = stinger_id(file);
                    source::stinger(
                        platform,
                        setup,
                        &id,
                        file,
                        &inner.timeline,
                        &inner.control.stinger_audio,
                    )
                })
            })
            .collect();
        stingers.into_iter().map(joined).collect::<Vec<_>>()
    });

    let mut replaced = Vec::new();
    let mut events = Vec::new();
    let closing = {
        let mut state = inner.state.lock();
        let current = stinger_files(&state.setup);
        let attempted: Vec<String> = missing.iter().map(|file| (*file).clone()).collect();
        let mut failed = HashMap::new();
        for (file, result) in missing.into_iter().zip(stingers) {
            match result {
                Ok(stinger) => {
                    state.stingers.insert(file.clone(), stinger);
                }
                Err(err) => {
                    events.push(EngineEvent::Warning(format!(
                        "a stinger transition's video {file:?} could not be loaded: {err:#}"
                    )));
                    failed.insert(file.clone(), format!("{err:#}"));
                }
            }
        }
        let unused: Vec<String> = state
            .stingers
            .keys()
            .filter(|file| !current.contains(file))
            .cloned()
            .collect();
        for file in unused {
            if let Some(stinger) = state.stingers.remove(&file) {
                replaced.push(stinger);
            }
        }
        let closing = publish(inner, &mut state);
        inner.control.loaded_stingers(&attempted, failed, &current);
        closing
    };
    drop(closing);
    drop(replaced);
    for event in events {
        inner.event(event);
    }
}

/// What a thread opening something returned, or why it crashed.
fn joined<T>(handle: thread::ScopedJoinHandle<'_, Result<T>>) -> Result<T> {
    handle
        .join()
        .unwrap_or_else(|_| Err(anyhow::anyhow!("opening it crashed")))
}

impl<P: Platform> Live<P> {
    /// A chat awaiting its first join already owns a browser. Its frames
    /// are usable for recording even while the channel is unconfirmed.
    fn has_capture(&self) -> bool {
        matches!(self.run, SourceRun::Running | SourceRun::Paused)
            || (self.run == SourceRun::Opening && self.opened.is_some())
    }

    /// A source that opened: its audio gets a reader of its own, sending
    /// through `routes` when they were kept from the previous capture so
    /// recording and live routes survive a reconnect.
    fn running(
        inner: &Arc<Inner<P>>,
        setup: &Setup,
        id: &str,
        definition: serde_json::Value,
        mut opened: source::Opened<P>,
        routes: Option<Arc<Routes<P::Frame>>>,
    ) -> Self {
        let moved = opened.warning.take();
        let video = opened.video.take();
        // A screen opened again is zoomed as it was.
        if let Some(slot) = video.as_ref().map(|video| &video.slot)
            && let Some(pointer) = slot.pointer.get()
        {
            let zoom = inner.control.zooms().source(id);
            zoom.attach(pointer.clone());
            let _ = slot.zoom.set(zoom);
        }
        let audio = opened.audio.take().map(|audio| {
            let settings = setup.source(id).map(|s| s.audio).unwrap_or_default();
            let tap = Tap::new(
                inner.monitor.clone(),
                id,
                audio.channels,
                settings,
                setup.audio.pan_law,
                setup
                    .source(id)
                    .is_some_and(|source| source.kind.is_microphone()),
            );
            let sparse = super::file::AudioTiming::new(setup.source(id)).sparse;
            let microphone = setup.source(id).is_some_and(|s| s.kind.is_microphone());
            AudioRun::spawn(inner, id, audio, tap, sparse, microphone, routes)
        });
        Self {
            definition,
            run: if opened.waiting_for_chat() {
                SourceRun::Opening
            } else {
                SourceRun::Running
            },
            detail: None,
            desktop_mode: desktop_mode(&inner.platform, setup, id),
            moved,
            error: None,
            needs_pick: false,
            retry_after: None,
            warning: opened.warning(&inner.platform),
            video_frames_seen: video.as_ref().map_or(0, |v| v.slot.delivered()),
            video_idle_since: video.as_ref().map(|_| inner.platform.now()),
            no_video_frames: false,
            video,
            audio,
            opened: Some(opened),
        }
    }

    fn opening(
        definition: serde_json::Value,
        detail: Option<&'static str>,
        permission_error: Option<String>,
    ) -> Self {
        Self {
            definition,
            run: if permission_error.is_some() {
                SourceRun::WaitingForPermission
            } else {
                SourceRun::Opening
            },
            desktop_mode: None,
            moved: None,
            detail,
            error: permission_error,
            needs_pick: false,
            retry_after: None,
            warning: None,
            video: None,
            audio: None,
            video_frames_seen: 0,
            video_idle_since: None,
            no_video_frames: false,
            opened: None,
        }
    }

    fn failed(definition: serde_json::Value, error: String) -> Self {
        Self {
            definition,
            run: SourceRun::Failed,
            desktop_mode: None,
            moved: None,
            detail: None,
            error: Some(error),
            needs_pick: false,
            retry_after: None,
            warning: None,
            video: None,
            audio: None,
            video_frames_seen: 0,
            video_idle_since: None,
            no_video_frames: false,
            opened: None,
        }
    }

    /// Nothing is chosen for this screen or window source yet: it waits for
    /// `screen_pick`.
    fn waiting_for_pick(
        definition: serde_json::Value,
        id: &str,
        why: impl std::fmt::Display,
    ) -> Self {
        Self {
            run: SourceRun::WaitingForPermission,
            needs_pick: true,
            ..Self::failed(
                definition,
                format!(
                    "source {id:?}: {why}; choose one with `isocast screen pick {id}` (method \
                     `screen_pick`)"
                ),
            )
        }
    }

    /// Closed on purpose (`enabled = false` or `shutdown_when_hidden`).
    fn off(definition: serde_json::Value, detail: &'static str) -> Self {
        Self {
            definition,
            run: SourceRun::Off,
            desktop_mode: None,
            moved: None,
            detail: Some(detail),
            error: None,
            needs_pick: false,
            retry_after: None,
            warning: None,
            video: None,
            audio: None,
            video_frames_seen: 0,
            video_idle_since: None,
            no_video_frames: false,
            opened: None,
        }
    }

    /// Something opened that isn't wanted after all, to close.
    fn closed(opened: source::Opened<P>) -> Self {
        Self {
            definition: serde_json::Value::Null,
            desktop_mode: None,
            moved: None,
            detail: None,
            run: SourceRun::Failed,
            error: None,
            needs_pick: false,
            retry_after: None,
            warning: None,
            video: None,
            audio: None,
            video_frames_seen: 0,
            video_idle_since: None,
            no_video_frames: false,
            opened: Some(opened),
        }
    }

    /// What isn't right with it while it runs.
    fn warning(&self, now: Time) -> Option<String> {
        // Active losses take precedence over sanitized-sample warnings.
        if let Some(audio) = &self.audio {
            let late = audio.late.load(Ordering::Relaxed);
            if late > 0 {
                return Some(format!(
                    "its sound arrives {late} ms late, so it is missing from the program mix; turn \
                     the source off and on again, or reconnect the device"
                ));
            }
        }
        if self.no_video_frames {
            return Some(isocast_protocol::api::NO_VIDEO_FRAMES.into());
        }
        if let Some(audio) = &self.audio
            && audio.bad_samples_active(now)
        {
            return Some(
                "invalid or clipped audio samples (above +24 dBFS) were replaced with silence"
                    .into(),
            );
        }
        self.desktop_mode
            .as_ref()
            .and_then(|mode| mode.warning.clone())
            .or_else(|| self.warning.clone())
            .or_else(|| self.moved.clone())
    }

    fn source_status(&self, id: &str, now: Time) -> SourceStatus {
        // Once a chat page opens, show what is holding up the join in
        // both status and source_changed. It clears on join or failure.
        let detail = match self.run {
            SourceRun::Opening if self.has_capture() => self
                .warning
                .as_deref()
                .or(Some("waiting for Twitch to confirm the channel")),
            _ => self.detail,
        };
        SourceStatus {
            source: id.to_string(),
            state: self.run,
            detail: detail.map(String::from),
            capture_mode: self.desktop_mode.as_ref().map(|m| m.name.into()),
            warning: self.warning(now),
            error: self.error.clone(),
            needs_pick: self.needs_pick,
            width: self.video.as_ref().map(|v| v.width),
            height: self.video.as_ref().map(|v| v.height),
            fps: self.video.as_ref().map(|v| v.fps),
            received_fps: None,
            channels: self.audio.as_ref().map(|a| a.channels),
        }
    }

    fn status(&self, id: &str, now: Time) -> EngineEvent {
        EngineEvent::Source(self.source_status(id, now))
    }
}

impl<F: Clone + Send + 'static> AudioRun<F> {
    fn bad_samples_active(&self, now: Time) -> bool {
        let at = self.bad_samples_at.load(Ordering::Relaxed);
        at != i64::MIN && now.saturating_since(Time::from_nanos(at)) < BAD_SAMPLES_HOLD
    }

    fn spawn<P: Platform<Frame = F>>(
        inner: &Arc<Inner<P>>,
        id: &str,
        audio: Audio,
        mut tap: Tap,
        sparse: bool,
        microphone: bool,
        routes: Option<Arc<Routes<F>>>,
    ) -> Self {
        let routes_reused = routes.is_some();
        let routes: Arc<Routes<F>> = routes.unwrap_or_default();
        let meter: Arc<Lock<SourceMeter>> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let channels = audio.channels;
        let feed = audio.feed.clone();
        let _ = feed.gap.set(Box::new({
            let (routes, id, control) = (
                Arc::downgrade(&routes),
                id.to_owned(),
                inner.control.clone(),
            );
            move |until, duration| {
                let Some(routes) = routes.upgrade() else {
                    return;
                };
                let offset = control
                    .audio_settings(&id)
                    .map_or(0, |s| i64::from(s.offset_ms) * 1_000_000);
                routes.source_gap(Time::from_nanos(until.as_nanos() + offset), duration);
            }
        }));
        let last_end = Arc::new(AtomicI64::new(i64::MIN));
        let late = Arc::new(AtomicU64::new(0));
        let bad_samples_at = Arc::new(AtomicI64::new(i64::MIN));
        let thread = thread::spawn({
            let fault_inner = inner.clone();
            let failure_feed = feed.clone();
            let platform = inner.platform.clone();
            let control = inner.control.clone();
            let routes = routes.clone();
            let meter = meter.clone();
            let stop = stop.clone();
            let last_end = last_end.clone();
            let late = late.clone();
            let bad_samples_at = bad_samples_at.clone();
            let id = id.to_string();
            move || {
                let failure = fault_inner.worker(&format!("audio source {id}"), || {
                    platform.audio_thread();
                    let frame_samples = channels.max(1) as usize;
                    let mut clock = AudioClock::default();
                    let mut late_since = None;
                    while !stop.load(Ordering::SeqCst) {
                        match audio.chunks.recv_timeout(Duration::from_millis(10)) {
                            Ok((mut samples, mut pts)) => {
                                let captured = pts;
                                // Devices drift from the engine's clock;
                                // files and pages are already on it.
                                if !sparse {
                                    let (at, resized) = clock.follow(&samples, frame_samples, pts);
                                    pts = at;
                                    if let Some(resized) = resized {
                                        samples = resized.into();
                                    }
                                    let end = pts.add_ticks(
                                        (samples.len() / frame_samples) as u64,
                                        SAMPLE_RATE,
                                    );
                                    let now = platform.now();
                                    let behind = now.saturating_since(end);
                                    if behind < MIX_DELAY {
                                        late_since = None;
                                        late.store(0, Ordering::Relaxed);
                                    } else if now.saturating_since(*late_since.get_or_insert(now))
                                        >= LATE_AUDIO_AFTER
                                    {
                                        late.store(behind.as_millis() as u64, Ordering::Relaxed);
                                    }
                                }
                                // The source's sync offset places it later (or
                                // earlier) on the session clock.
                                let heard = captured.min(pts);
                                let offset = control
                                    .audio_settings(&id)
                                    .map_or(0, |s| i64::from(s.offset_ms) * 1_000_000);
                                let pts = Time::from_nanos(pts.as_nanos() + offset);
                                if super::mix::sanitize_source_samples(&mut samples) {
                                    let now = platform.now();
                                    let prev =
                                        bad_samples_at.swap(now.as_nanos(), Ordering::Relaxed);
                                    if prev == i64::MIN
                                        || now.saturating_since(Time::from_nanos(prev))
                                            >= BAD_SAMPLES_HOLD
                                    {
                                        isocast_diagnostics::diagnostic!(
                                            "warn";
                                            "audio source {id:?}: replaced non-finite or above-+24 dBFS samples with silence"
                                        );
                                    }
                                }
                                meter.lock().add(&samples, microphone.then_some((captured, frame_samples)));
                                tap.play(&platform, Some(&control), &samples, captured, |gains| {
                                    fault_inner.main.program_audio.monitor_gains(&id, pts, gains)
                                });
                                // Decide on the capture clock, before the mix
                                // can buffer speech under an offset that may
                                // change. Only raw ISO writers get this block;
                                // a late capture after Off is still private.
                                // Stamp before checking the gate. A mute racing
                                // the enqueue invalidates even an in-flight chunk.
                                let mic_cut = microphone.then(|| control.cover.last_mute());
                                if microphone && control.cover.mutes(heard) {
                                    routes.audio_recordings(&samples, pts);
                                } else {
                                    routes.audio(&samples, pts, mic_cut);
                                }
                                // A source a recording noted as stopped is
                                // back (the engine opened it again).
                                if last_end.load(Ordering::Relaxed) == i64::MIN {
                                    fault_inner.audio_resumed(&id, pts, routes_reused);
                                }
                                let frames = (samples.len() / frame_samples) as u64;
                                last_end.store(
                                    pts.add_ticks(frames, SAMPLE_RATE).as_nanos(),
                                    Ordering::Relaxed,
                                );
                            }
                            Err(RecvTimeoutError::Timeout) => {
                                if audio.feed.stopped.lock().is_some() {
                                    break;
                                }
                            }
                            Err(RecvTimeoutError::Disconnected) => {
                                // Non-restarting sparse sources (such as media
                                // files) drop their sender cleanly at EOF.
                                if !sparse && !stop.load(Ordering::SeqCst) {
                                    audio.feed.stopped.lock().get_or_insert_with(|| {
                                        "audio capture disconnected unexpectedly".into()
                                    });
                                }
                                break;
                            }
                        }
                    }
                });
                if let Err(message) = failure {
                    *failure_feed.stopped.lock() = Some(message);
                }
            }
        });
        Self {
            routes,
            meter,
            last_level: None,
            silent_frames: 0,
            channels,
            last_end,
            late,
            late_shown: false,
            bad_samples_at,
            bad_samples_shown: false,
            feed,
            stop,
            thread: Some(thread),
        }
    }
}

/// Hand the setup's scenes and the running sources to the program, the
/// mix, the monitor and the control; start the program and mix once the
/// engine clock has started.
#[must_use]
fn publish<P: Platform>(inner: &Arc<Inner<P>>, state: &mut State<P>) -> Option<Closing> {
    let setup = state.setup.clone();
    let slots: Slots<P::Frame> = state
        .sources
        .iter()
        .filter_map(|(id, live)| Some((id.clone(), live.video.as_ref()?.slot.clone())))
        .collect();
    // What runs now, which is not always what the setup says (see
    // `SceneInput::screens`).
    let running = |kinds: &[&str]| -> Vec<String> {
        let of = |live: &Live<P>| live.definition["kind"].as_str().map(str::to_owned);
        state
            .sources
            .iter()
            .filter(|(_, live)| of(live).is_some_and(|kind| kinds.contains(&kind.as_str())))
            .map(|(id, _)| id.clone())
            .collect()
    };
    let screens: Arc<[String]> = running(&SCREEN_KINDS).into();
    let microphones = running(&MICROPHONE_KINDS);
    let mut program_slots = slots.clone();
    let mut loaded = HashMap::new();
    for file in stinger_files(&setup) {
        let Some(stinger) = state.stingers.get(&file) else {
            continue;
        };
        if let Some(video) = &stinger.opened.video {
            program_slots.push((stinger_id(&file), video.slot.clone()));
        }
        loaded.insert(file, (stinger.duration, stinger.audio));
    }
    inner.main.scenes.submit(SceneInput {
        setup: setup.clone(),
        revision: state.revision,
        slots: program_slots.clone(),
        screens: screens.clone(),
    });

    let at = inner.platform.now();
    let scoped = setup.sources.iter().any(|source| source.audio.follow_scene);
    let mut mixes = vec![CanvasId::Main];
    let mut shared = Vec::new();
    for canvas in setup.extra_canvas_ids() {
        let Some(canvas_setup) = setup.for_canvas(canvas) else {
            continue;
        };
        let made = inner.extras.get_or_init(canvas, || ExtraOutput {
            id: canvas,
            output: CanvasOutput::new(
                canvas,
                &inner.platform,
                &inner.timeline,
                Arc::new(
                    SessionControl::with_data(inner.control.data().clone())
                        .with_cover(inner.control.cover.clone()),
                ),
                &inner.on_event,
            ),
            scene_feeds: Arc::new(SceneFeeds::new(canvas, inner.timeline.clone())),
        });
        let output = match made {
            Ok(extra) => &extra.output,
            Err(message) => {
                inner.event(EngineEvent::Warning(message));
                continue;
            }
        };
        let follow = setup
            .extra_canvas(canvas)
            .expect("extra canvas setup")
            .follow_main;
        let was_following = output.follow_main.swap(follow, Ordering::SeqCst);
        if output
            .control
            .on_air(inner.platform.now())
            .is_none_or(|on_air| !setup.scenes.iter().any(|scene| scene.id == *on_air.scene))
            || (was_following && !follow)
        {
            let scene = inner
                .control
                .on_air(inner.platform.now())
                .map(|on_air| on_air.scene.to_string())
                .or_else(|| setup.scenes.first().map(|s| s.id.clone()));
            if let Some(scene) = scene {
                let _ =
                    output
                        .control
                        .switch_scene(inner.platform.now(), scene, Transition::default());
            }
        }
        output.enabled.store(true, Ordering::SeqCst);
        if follow {
            let preview = inner.main.preview_scene.lock().clone();
            let mut staged = output.preview_scene.lock();
            if *staged != preview {
                output.preview.clear();
                output.preview_rgb.clear();
                *staged = preview;
            }
        }
        // Keep one reader per source. Only canvases that can hear a
        // different set need their own mix (including independent DSP
        // for sidechains). Keep it until the canvas goes away so live
        // relinking never overlaps two producers on an output.
        if state.mixers.contains_key(&canvas)
            || (!follow && !state.stingers.is_empty())
            || (scoped
                && (!follow
                    || setup
                        .scenes
                        .iter()
                        .any(|scene| scene.arrangement(canvas).is_some())))
        {
            let clock = if follow {
                &inner.control
            } else {
                &output.control
            };
            output
                .program_audio
                .publish(&canvas_setup, clock.clone(), Vec::new(), at);
            mixes.push(canvas);
        } else {
            shared.push(output.program_audio.routes.clone());
        }
        output.scenes.submit(SceneInput {
            setup: Arc::new(canvas_setup),
            revision: state.revision,
            slots: program_slots.clone(),
            screens: screens.clone(),
        });
    }

    let control = &inner.control;
    inner
        .main
        .program_audio
        .publish(&setup, control.clone(), shared, at);
    let mut frames = slots;
    frames.push((PROGRAM.to_string(), inner.main.program.clone()));
    for canvas in setup.extra_canvas_ids() {
        if let Some(output) = inner.output(canvas) {
            frames.push((canvas.program().to_string(), output.program.clone()));
        }
    }
    control.set_frames(frames);
    *control.browsers.lock() = state
        .sources
        .iter()
        .filter_map(|(id, live)| Some((id.clone(), live.opened.as_ref()?.browser()?)))
        .collect();
    control.set_stingers(loaded, inner.platform.now());
    control.set_audio_from(&setup, &microphones);
    control.set_filters(&setup);
    control.zooms().follow(&setup);

    // Another monitoring device: sources heard switch to it. Return the old
    // monitor so the caller drops (and joins) it outside `inner.state`.
    let monitor = inner.monitor.lock().clone();
    let closing = if monitor.device() != setup.audio.monitoring_device {
        *inner.monitor.lock() = Arc::new(Monitor::new(
            &setup.audio.monitoring_device,
            inner.control.cover().clone(),
        ));
        Some(Closing(monitor))
    } else {
        None
    };

    if inner.epoch().is_some() && !inner.stopping.load(Ordering::SeqCst) {
        for extra in inner.extras.iter() {
            if !mixes.contains(&extra.id)
                && let Some(old) = state.mixers.remove(&extra.id)
            {
                stop_mixer(inner, old);
            }
        }
        for canvas in mixes {
            ensure_mixer(inner, state, canvas, at);
        }
        ensure_compositor(inner, state);
        ensure_extra_compositors(inner, state);
    }
    closing
}

/// Keep one mixer and sample cursor per canvas. Draining and restarting
/// it on edits would disconnect *every* reader for the whole jitter delay.
fn ensure_mixer<P: Platform>(
    inner: &Arc<Inner<P>>,
    state: &mut State<P>,
    canvas: CanvasId,
    at: Time,
) {
    let output = inner.output(canvas).expect("mix on an enabled canvas");
    let program = &output.program_audio;
    let setup = state.setup.clone();
    let channels = |id: &str| {
        state
            .sources
            .get(id)
            .and_then(|live| live.audio.as_ref())
            .map(|audio| audio.channels)
    };
    let mut wanted: Vec<(String, u32, bool)> = Vec::new();
    for id in &setup.recording.program.audio {
        if let Some(channels) = channels(id) {
            wanted.push((id.clone(), channels, true));
        }
    }
    for id in sidechain_sources(&setup) {
        if let Some(channels) = channels(id) {
            wanted.push((id.to_string(), channels, false));
        }
    }
    if state
        .mixers
        .get(&canvas)
        .is_some_and(|m| m.thread.as_ref().is_none_or(JoinHandle::is_finished))
        && let Some(mut old) = state.mixers.remove(&canvas)
    {
        for route in old.routed.values() {
            route.source.remove(route.key);
        }
        if let Some(thread) = old.thread.take() {
            let _ = thread.join();
        }
    }
    if !state.mixers.contains_key(&canvas) {
        let epoch = inner.epoch().expect("the engine clock has started");
        let mut from = at.ticks_since(epoch, SAMPLE_RATE).max(0);
        if let Some(main) = state.mixers.get(&CanvasId::Main) {
            // The main mixer still delivers every block starting before
            // the edit. Begin at its first block on or after the edit.
            if epoch.add_ticks(from as u64, SAMPLE_RATE) < at {
                from += 1;
            }
            from += (main.from - from).rem_euclid(source::AUDIO_CHUNK as i64);
        }
        let (tx, rx) = sync_channel(MIX_QUEUE_DEPTH);
        let meter = if canvas.is_main() {
            inner.program_meter.clone()
        } else {
            Arc::new(StereoMeter::peak_only())
        };
        let mut mixer = Mixer::new(
            Vec::new(),
            setup.audio.pan_law,
            rx,
            meter.clone(),
            program.clone(),
        );
        mixer.set_primary(canvas.is_main());
        mixer.set_filters(inner.control.audio_filters.clone());
        mixer.set_nudge(tx.clone());
        let (edit, edits) = mpsc::channel();
        let shared = Arc::new(Shared::new(epoch));
        let thread = thread::spawn({
            let fault_inner = inner.clone();
            let platform = inner.platform.clone();
            let control = inner.control.clone();
            let shared = shared.clone();
            move || {
                platform.audio_thread();
                let name = mixer_worker(canvas);
                let _ = fault_inner.worker(&name, || {
                    mixer.run(&platform, &shared, from, Some(&control), edits)
                });
            }
        });
        state.mixers.insert(
            canvas,
            MixerRun {
                shared,
                meter,
                from,
                thread: Some(thread),
                inputs: Vec::new(),
                tx,
                edit,
                next_track: 0,
                routed: HashMap::new(),
            },
        );
    }
    let Some(mixer) = state.mixers.get_mut(&canvas) else {
        return;
    };
    let reader = |id: &str| {
        &state.sources[id]
            .audio
            .as_ref()
            .expect("wanted audio")
            .routes
    };
    if mixer.inputs == wanted
        && mixer
            .routed
            .iter()
            .all(|(id, route)| Arc::ptr_eq(&route.source, reader(id)))
    {
        return;
    }
    mixer.routed.retain(|id, route| {
        let keep = wanted
            .iter()
            .any(|(name, _, mixed)| name == id && *mixed == route.mixed)
            && Arc::ptr_eq(&route.source, reader(id));
        if !keep {
            route.source.remove(route.key);
        }
        keep
    });
    // The worker checks the edit after receiving a packet, before looking
    // up its track. Publish before connecting any new readers.
    let mut connect = Vec::new();
    let mut inputs = Vec::with_capacity(wanted.len());
    for (id, channels, mixed) in &wanted {
        let track = if let Some(route) = mixer.routed.get(id) {
            route.track
        } else {
            let track = mixer.next_track;
            mixer.next_track += 1;
            connect.push((track, id.clone(), *mixed));
            track
        };
        inputs.push((track, id.clone(), *channels, *mixed));
    }
    let at = at.ticks_since(mixer.shared.epoch, SAMPLE_RATE);
    if mixer.edit.send(MixEdit { at, inputs }).is_err() {
        if let Some(mut old) = state.mixers.remove(&canvas) {
            for route in old.routed.values() {
                route.source.remove(route.key);
            }
            if let Some(thread) = old.thread.take()
                && thread.is_finished()
            {
                let _ = thread.join();
            }
        }
        *inner.wanted.lock() = true;
        inner.wake.notify_all();
        return;
    }
    program.wake();
    mixer.inputs = wanted;
    for (track, id, mixed) in connect {
        let source = reader(&id).clone();
        let key = source.add_mix_input(
            mixer.tx.clone(),
            track,
            mixed,
            &id,
            inner.control.clone(),
            program.clone(),
        );
        mixer.routed.insert(
            id,
            MixRoute {
                source,
                key,
                track,
                mixed,
            },
        );
    }
}

/// Unroute a mix from its inputs and wait for it to finish its last block.
fn stop_mixer<P: Platform>(inner: &Inner<P>, mut mixer: MixerRun<P::Frame>) {
    for route in mixer.routed.values() {
        route.source.remove(route.key);
    }
    mixer.shared.stop_at(inner.platform.now());
    let _ = mixer.tx.try_send(Packet::Skipped { pts: Time::MAX });
    if let Some(thread) = mixer.thread.take() {
        let _ = thread.join();
    }
}

/// Run the program at the setup's canvas size and rate, starting it again
/// only if they changed (and nothing is taking its frames).
fn ensure_compositor<P: Platform>(inner: &Arc<Inner<P>>, state: &mut State<P>) {
    let canvas = &state.setup.canvas;
    let wanted = (canvas.width, canvas.height, canvas.fps);
    if let Some(run) = &state.compositor
        && (run.canvas == wanted || !inner.main.program_video.is_empty())
    {
        return;
    }
    if let Some(old) = state.compositor.take() {
        stop_compositor(old);
    }
    let compositor = match Compositor::new(&inner.platform, (wanted.0, wanted.1)) {
        Ok(compositor) => compositor,
        Err(err) => {
            let message = format!("could not set up the GPU for the program: {err:#}");
            inner.main.program.stop(message.clone());
            inner.event(EngineEvent::Warning(message));
            return;
        }
    };
    inner.main.program.resume();
    let stop = Arc::new(AtomicBool::new(false));
    let thread = thread::spawn({
        let inner = inner.clone();
        let stop = stop.clone();
        move || {
            let _ = inner.worker("compositor", || {
                run_program(&inner, CanvasId::Main, compositor, wanted.2, &stop)
            });
        }
    });
    state.compositor = Some(CompositorRun {
        stop,
        thread: Some(thread),
        canvas: wanted,
    });
}

fn stop_compositor(mut run: CompositorRun) {
    run.stop.store(true, Ordering::SeqCst);
    if let Some(thread) = run.thread.take() {
        let _ = thread.join();
    }
}

/// Run (or stop) each extra canvas's compositor as the setup wants it.
fn ensure_extra_compositors<P: Platform>(inner: &Arc<Inner<P>>, state: &mut State<P>) {
    let mut canvases: Vec<CanvasId> = inner.extras.iter().map(|extra| extra.id).collect();
    for id in state.extra_compositors.keys() {
        if !canvases.contains(id) {
            canvases.push(*id);
        }
    }
    for canvas in canvases {
        ensure_extra_compositor(inner, state, canvas);
    }
}

fn ensure_extra_compositor<P: Platform>(inner: &Arc<Inner<P>>, state: &mut State<P>, id: CanvasId) {
    let wanted = state
        .setup
        .extra_canvas(id)
        .map(|v| v.canvas(&state.setup.canvas));
    if let (Some(run), Some(canvas)) = (state.extra_compositors.get(&id), &wanted)
        && run.canvas == (canvas.width, canvas.height, canvas.fps)
    {
        return;
    }
    if let Some(old) = state.extra_compositors.remove(&id) {
        stop_compositor(old);
    }
    let Some(extra) = inner.extras.get(id) else {
        return;
    };
    let output = &extra.output;
    let Some(canvas) = wanted else {
        output.enabled.store(false, Ordering::SeqCst);
        output.program.clear();
        output.program_rgb.clear();
        output.preview.clear();
        output.preview_rgb.clear();
        output
            .program_fps
            .store(0.0f64.to_bits(), Ordering::Relaxed);
        inner
            .timeline
            .set_on_air(id, std::iter::empty(), inner.platform.now());
        inner.timeline.clear_consumer(ActiveConsumer::Preview(id));
        inner
            .timeline
            .clear_consumer(ActiveConsumer::SceneFeeds(id));
        return;
    };
    // Broken canvas-local scene state would fail a new compositor at once:
    // only a new engine recovers from that, so it stays stopped.
    if output.scenes.broken() {
        let why = output.program.stopped();
        if !why
            .as_deref()
            .is_some_and(|w| w.contains("scene state is broken"))
        {
            let why = why.map(|w| format!(" ({w})")).unwrap_or_default();
            let whose = match id {
                CanvasId::Vertical => "the vertical canvas's".to_string(),
                other => format!("canvas {other:?}'s"),
            };
            output.program.replace_stop(format!(
                "{whose} scene state is broken{why}; only restarting the engine recovers it"
            ));
        }
        return;
    }
    let compositor = match Compositor::new(&inner.platform, (canvas.width, canvas.height)) {
        Ok(compositor) => compositor,
        Err(err) => {
            let message = format!(
                "could not set up the GPU for the {}: {err:#}",
                canvas_program_words(id)
            );
            output.program.stop(message.clone());
            inner.event(EngineEvent::Warning(message));
            return;
        }
    };
    // A new compositor feeds the program again (the canvas was turned off
    // and on, or resized, after a contained failure), so it no longer
    // reports the old one's failure (#96).
    output.program.resume();
    let stop = Arc::new(AtomicBool::new(false));
    let thread = thread::spawn({
        let inner = inner.clone();
        let stop = stop.clone();
        let fps = canvas.fps;
        move || {
            let _ = inner.worker(&compositor_worker(id), || {
                run_program(&inner, id, compositor, fps, &stop)
            });
        }
    });
    state.extra_compositors.insert(
        id,
        CompositorRun {
            stop,
            thread: Some(thread),
            canvas: (canvas.width, canvas.height, canvas.fps),
        },
    );
}

fn target_canvas<P: Platform>(inner: &Inner<P>, target: &str) -> Option<CanvasId> {
    inner.canvas_target(target).map(|(canvas, _)| canvas)
}

/// Minimum raster for a one-off scene picture. Live tiles may have left a
/// smaller frame in the shared slot before this request raised its demand.
fn scene_frame_size<P: Platform>(
    inner: &Inner<P>,
    target: &str,
    max_width: Option<u32>,
) -> Option<(u32, u32)> {
    let (canvas, _) = inner.scene_target(target)?;
    let scenes = inner.output(canvas)?.scenes.latest()?;
    Some(shared_frames::fitted(
        scenes.compiled.canvas,
        (max_width, None),
    ))
}

/// Where a monitor stream finds `target`'s frames, asked for at `fps` (the
/// program and the preview are drawn at least that often, on the canvas's
/// frame grid, and say which setup revision each frame shows).
fn stream_source<P: Platform>(
    inner: &Arc<Inner<P>>,
    target: &str,
    fps: u32,
    rgb: bool,
    max_size: (Option<u32>, Option<u32>),
) -> Result<frame_stream::Source<P::Frame>, String> {
    if inner.stopping.load(Ordering::SeqCst) {
        return Err("the live engine stopped".into());
    }
    let mut slot = slot_of_sized_for(inner, target, fps, max_size, rgb)?;
    let canvas = target_canvas(inner, target);
    // A paused projector may need one safe frame. Reuse the recording
    // picture without asking the compositor for an extra RGB surface.
    if rgb
        && let Some((_, is_preview)) = inner.canvas_target(target)
        && let Some(output) = canvas.and_then(|canvas| inner.output(canvas))
    {
        if is_preview {
            slot = output.preview_rgb.clone();
        } else if !(inner.control.cover.is_on() && crate::governor::monitor_fps(fps) == 0) {
            slot = output.program_rgb.clone();
        } else {
            output.control.want_program(fps);
        }
    }
    let grid = canvas.and_then(|canvas| {
        let state = inner.state.lock();
        let run = match canvas {
            CanvasId::Main => state.compositor.as_ref(),
            other => state.extra_compositors.get(&other),
        };
        inner.epoch().zip(run.map(|run| run.canvas.2))
    });
    let drawn = canvas.and_then(|canvas| inner.output(canvas).map(|output| output.drawn.clone()));
    let zoomed = inner.canvas_target(target).and_then(|(canvas, preview)| {
        Some(inner.output(canvas)?.zoomed[usize::from(preview)].clone())
    });
    Ok(frame_stream::Source {
        slot,
        grid,
        drawn,
        zoomed,
    })
}

/// The vertical program's frames for the virtual camera (target =
/// vertical), or why it has none: the canvas is off, or its program
/// stopped (a contained vertical failure: `engine.vertical.stopped` says
/// how it comes back).
/// The program slot of extra canvas `canvas` for the virtual camera
/// (target = vertical or canvas), or why it can't show it.
fn canvas_camera_slot<P: Platform>(
    inner: &Arc<Inner<P>>,
    canvas: CanvasId,
    fps: u32,
) -> Result<Arc<FrameSlot<P::Frame>>, String> {
    let slot = slot_of(inner, &canvas.program_target(), fps).map_err(|_| {
        if canvas.is_vertical() {
            "virtual_camera.target: vertical needs the vertical canvas; turn it on ([vertical]) \
             or give program, preview, scene or source"
                .to_string()
        } else {
            format!(
                "virtual_camera.canvas: the canvas {canvas:?} isn't on; add it ([[canvases]]) \
                 or give another target"
            )
        }
    })?;
    if let Some(why) = slot.stopped() {
        let recovery = if why.contains("scene state is broken")
            || why.contains("scene worker has broken state")
        {
            "restart the engine"
        } else {
            "after recording stops, turn the canvas off and on, or restart the engine"
        };
        return Err(format!(
            "virtual_camera: the {canvas} program stopped ({why}); {recovery}, then start \
             the camera again, or give program"
        ));
    }
    Ok(slot)
}

/// Where frames of `target` arrive: the program, `"preview"` (both kept
/// drawn at least `fps` times a second for a while after each ask) or a
/// video source. An error lists the valid targets.
fn slot_of<P: Platform>(
    inner: &Arc<Inner<P>>,
    target: &str,
    fps: u32,
) -> Result<Arc<FrameSlot<P::Frame>>, String> {
    slot_of_sized(inner, target, fps, (None, None))
}

fn slot_of_sized<P: Platform>(
    inner: &Arc<Inner<P>>,
    target: &str,
    fps: u32,
    max_size: (Option<u32>, Option<u32>),
) -> Result<Arc<FrameSlot<P::Frame>>, String> {
    slot_of_sized_for(inner, target, fps, max_size, false)
}

fn slot_of_sized_for<P: Platform>(
    inner: &Arc<Inner<P>>,
    target: &str,
    fps: u32,
    max_size: (Option<u32>, Option<u32>),
    monitor_only: bool,
) -> Result<Arc<FrameSlot<P::Frame>>, String> {
    if let Some(id) = target.strip_prefix(scene_feeds::PREFIX) {
        return scene_slot(inner, CanvasId::Main, id, fps, max_size, monitor_only);
    }
    if let Some((canvas, id)) = CanvasId::from_scene_target(target) {
        return scene_slot(inner, canvas, id, fps, max_size, monitor_only);
    }
    // The program and the preview are drawn while they are asked for.
    inner.want(target, fps, monitor_only);
    match target {
        PROGRAM => Ok(inner.main.program.clone()),
        "preview" => {
            if inner.main.preview_scene.lock().is_none() {
                return Err("nothing is staged in preview; stage a scene with `preview`".into());
            }
            Ok(inner.main.preview.clone())
        }
        target if inner.canvas_target(target).is_some() => {
            let (canvas, preview) = inner.canvas_target(target).expect("checked");
            let output = inner.output(canvas).ok_or_else(|| canvas_off(canvas))?;
            if preview {
                if output.preview_scene.lock().is_none() {
                    return Err(format!(
                        "nothing is staged in {canvas} preview; stage a scene with `preview --canvas {canvas}`"
                    ));
                }
                Ok(output.preview.clone())
            } else {
                Ok(output.program.clone())
            }
        }
        id => {
            let slot = {
                let state = inner.state.read();
                // An audio source has no frames to wait for.
                match state.sources.get(id).and_then(|live| live.video.as_ref()) {
                    Some(video) => Ok(video.slot.clone()),
                    None => {
                        // A canvas target (`vertical-program`) of a canvas
                        // that's off.
                        if !state.sources.contains_key(id)
                            && let Some((canvas, _)) = CanvasId::from_target(id)
                        {
                            return Err(canvas_off(canvas));
                        }
                        let ids: Vec<&str> = state
                            .sources
                            .iter()
                            .filter(|(_, live)| live.video.is_some())
                            .map(|(id, _)| id.as_str())
                            .collect();
                        let why = match state.sources.get(id) {
                            Some(Live {
                                run: SourceRun::Off,
                                detail,
                                ..
                            }) => format!(" (it is {})", detail.unwrap_or("off")),
                            Some(Live {
                                error: Some(error), ..
                            }) => format!(" (it failed: {error})"),
                            Some(_) => " (it has no picture)".into(),
                            None => String::new(),
                        };
                        Err(format!(
                            "target: {id:?} is not a running video source{why}; give \
                             \"program\", \"preview\", \"scene:ID\" or one of: {}",
                            if ids.is_empty() {
                                "(none)".to_string()
                            } else {
                                ids.join(", ")
                            }
                        ))
                    }
                }
            }?;
            inner.want_source(id);
            Ok(slot)
        }
    }
}

/// Where frames of scene `id` arrive, drawn at least `fps` times a second
/// for a while after each ask by the scene feeds' thread (started here if
/// it isn't running). An error lists the scenes.
fn scene_slot<P: Platform>(
    inner: &Arc<Inner<P>>,
    canvas: CanvasId,
    id: &str,
    fps: u32,
    max_size: (Option<u32>, Option<u32>),
    monitor_only: bool,
) -> Result<Arc<FrameSlot<P::Frame>>, String> {
    let prefix = canvas.scene_prefix();
    {
        let state = inner.state.lock();
        if !state.setup.scenes.iter().any(|scene| scene.id == id) {
            let ids: Vec<&str> = state.setup.scenes.iter().map(|s| s.id.as_str()).collect();
            return Err(format!(
                "target: {id:?} is not a scene; give \"{prefix}\" and one of: {}",
                if ids.is_empty() {
                    "(none)".to_string()
                } else {
                    ids.join(", ")
                }
            ));
        }
        if !state.setup.has_canvas(canvas) {
            return Err(canvas_off(canvas));
        }
    }
    let watched = match canvas {
        CanvasId::Main => &inner.scene_feeds,
        other => {
            &inner
                .extras
                .get(other)
                .ok_or_else(|| canvas_off(other))?
                .scene_feeds
        }
    };
    let (slot, start, added) = watched.want(id, fps, max_size, monitor_only)?;
    if added || start {
        let latest = match canvas {
            CanvasId::Main => inner.main.scenes.latest(),
            other => inner.output(other).and_then(|o| o.scenes.latest()),
        };
        watched.sync_active(latest.as_deref());
    }
    if start {
        let weak = Arc::downgrade(inner);
        let failed = watched.clone();
        let feeds = watched.clone();
        let platform = inner.platform.clone();
        let cover = inner.control.cover.clone();
        let epoch = inner.epoch().unwrap_or_else(|| platform.now());
        let spawned = isocast_diagnostics::spawn(
            &if canvas.is_main() {
                "scene feeds".to_string()
            } else {
                format!("{canvas} scene feeds")
            },
            move || {
                let scenes = || {
                    weak.upgrade().and_then(|inner| match canvas {
                        CanvasId::Main => inner.main.scenes.latest(),
                        other => inner.output(other)?.scenes.latest(),
                    })
                };
                let stop = || {
                    weak.upgrade()
                        .is_none_or(|inner| inner.stopping.load(Ordering::SeqCst))
                };
                let drawn = isocast_diagnostics::contain("scene feed GPU draw", || {
                    scene_feeds::run(&platform, &feeds, scenes, epoch, &cover, stop)
                })
                .map_err(anyhow::Error::msg)
                .and_then(|r| r);
                if let Err(error) = drawn {
                    if platform.reconnect_live_video() && platform.recording_device_failed() {
                        feeds.clear_gpu_slots();
                        feeds.stopped();
                        return;
                    }
                    let wait = feeds.failed(format!("{error:#}"));
                    isocast_diagnostics::diagnostic!("warn";
                        "scene feeds stopped: {error:#}; trying again in {} s", wait.as_secs()
                    );
                }
            },
            move |panic| {
                failed.failed(panic);
            },
        );
        if let Err(error) = spawned {
            watched.failed(format!("{error}"));
            return Err(format!("could not start drawing scenes: {error}"));
        }
    }
    Ok(slot)
}

/// Developer-mode `ISOCAST_COMPOSITOR_FAIL_AFTER` has failed the main
/// (`[0]`) or the vertical (`[1]`) canvas's compositor.
static FAULT_FIRED: [AtomicBool; 2] = [const { AtomicBool::new(false) }; 2];

/// The program's frame clock: at each tick, the scene on air drawn from the
/// frames nearest to it, for the program's outputs; and studio mode's
/// preview scene while someone wants it. With no outputs (no recording or
/// stream), the program is drawn only while clients' monitors ask for it,
/// at the rates they ask for (on the canvas's grid); what is on air is
/// still published at every tick.
/// First tick strictly after `n` that is not obsolete at `now`, in O(1)
/// even after a long stall or system sleep.
fn next_live_tick(epoch: Time, n: u64, fps: u32, frame: Duration, now: Time, tight: bool) -> u64 {
    let is_obsolete = |k: u64| {
        if tight {
            now >= epoch.add_ticks(k + 1, fps) + frame
        } else {
            now > epoch.add_ticks(k, fps) + 3 * frame
        }
    };
    let lead = if tight { frame } else { 3 * frame };
    let mut next = (now - lead).ticks_since(epoch, fps).max(0) as u64;
    next = next.saturating_sub(1).max(n + 1);
    while is_obsolete(next) {
        next += 1;
    }
    next
}

fn run_program<P: Platform>(
    inner: &Arc<Inner<P>>,
    canvas: CanvasId,
    mut compositor: Compositor<P>,
    fps: u32,
    stop: &AtomicBool,
) {
    let Some(epoch) = inner.epoch() else {
        return;
    };
    let Some(output) = inner.output(canvas) else {
        return;
    };
    let platform = &inner.platform;
    platform.real_time_thread();
    compositor.set_epoch(epoch);
    // Isolated developer-mode fault exercise, on the live clock. The poison
    // variant unwinds with the canvas-local scene lock held, not shared state.
    let fault = |name| {
        isocast_diagnostics::developer()
            .then(|| std::env::var(name).ok())
            .flatten()
            .and_then(|value| {
                let (target, seconds) = value.split_once('=')?;
                let matches = target == canvas.as_str();
                matches
                    .then(|| seconds.parse::<f64>().ok())
                    .flatten()
                    .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            })
    };
    let fail_after = fault("ISOCAST_COMPOSITOR_FAIL_AFTER");
    let poison_after = fault("ISOCAST_SCENES_POISON_AFTER");
    let frame = Duration::from_secs(1) / fps;
    // The version of the compiled scenes the compositor draws.
    let mut clock = inner.timeline.clocks.start(canvas.program(), frame);
    let mut version = 0;
    let mut warned = false;
    let mut retry_gpu = std::time::Instant::now();
    let _clear_preview = ClearPreviewConsumer {
        timeline: inner.timeline.clone(),
        canvas,
    };
    // The sources on air and staged in preview, kept between ticks.
    let mut on_air_sources: Vec<Arc<str>> = Vec::new();
    let mut preview_sources: Vec<Arc<str>> = Vec::new();
    let mut preview_key: Option<(u64, Arc<str>)> = None;
    let mut was_covered = false;
    output.covered_from.store(i64::MAX, Ordering::SeqCst);
    let ycbcr_platform = platform.encoder_frame_format() == crate::EncoderFrameFormat::Ycbcr;
    // The rates monitors show the program (Y'CbCr and RGB-only) and the preview at.
    let mut program_rates = Rates::default();
    let mut rgb_rates = Rates::default();
    let mut preview_rates = Rates::default();
    let mut protected_program_rates = Rates::default();
    let mut camera_preview_rates = Rates::default();
    let first = platform.now().ticks_since(epoch, fps).max(0) as u64 + 1;
    // Where the frame rate is measured from: a time and the frames drawn
    // by then.
    let mut window = (platform.now(), output.frames_drawn.load(Ordering::Relaxed));
    // What the compositor's inputs come from: the setup revision and the
    // layout generation.
    let mut stamp = frame_stream::Stamp {
        revision: 0,
        generation: 0,
    };
    let mut had_program = true;
    let mut cleared_program_drawn = output.frames_drawn.load(Ordering::Acquire);
    let mut had_ycbcr = true;
    let ycbcr_pushed = Arc::new(AtomicU64::new(0));
    let mut cleared_ycbcr_pushed = 0u64;
    let mut had_preview = true;
    let preview_pushed = Arc::new(AtomicU64::new(0));
    let mut cleared_preview_pushed = 0u64;
    let mut next_n = first;
    loop {
        let n = next_n;
        next_n += 1;
        let tick = epoch.add_ticks(n, fps);
        clock.sleep_until(platform, tick + frame);
        if stop.load(Ordering::SeqCst) || inner.stopping.load(Ordering::SeqCst) {
            break;
        }
        // The live compositor survives between recordings. Reopening only
        // the shared cache would leave this owner on its lost device forever,
        // even though a new scene viewer could already obtain a healthy one.
        if compositor.device_lost() {
            output.frames_missed.fetch_add(1, Ordering::Relaxed);
            if !output.program_video.is_empty() {
                crate::governor::program_missed(canvas, 1);
            }
            if std::time::Instant::now() < retry_gpu {
                continue;
            }
            retry_gpu = std::time::Instant::now() + Duration::from_secs(1);
            match Compositor::new(platform, compositor.canvas()) {
                Ok(mut replacement) => {
                    replacement.set_epoch(epoch);
                    compositor = replacement;
                    version = 0;
                    warned = false;
                    had_program = true;
                    had_ycbcr = true;
                    had_preview = true;
                    inner.event(EngineEvent::Warning(format!(
                        "the {canvas:?} GPU device was lost; its compositor was recreated"
                    )));
                }
                Err(error) => {
                    if !std::mem::replace(&mut warned, true) {
                        inner.event(EngineEvent::Warning(format!(
                            "could not reopen the {canvas:?} GPU: {error:#}"
                        )));
                    }
                    continue;
                }
            }
        }
        if poison_after.is_some_and(|after| tick.saturating_since(epoch) >= after) {
            output.scenes.poison();
        }
        // Once per canvas per process, so a compositor started again
        // afterwards (the canvas turned off and on) keeps running.
        assert!(
            !(fail_after.is_some_and(|after| tick.saturating_since(epoch) >= after)
                && !FAULT_FIRED[usize::from(!canvas.is_main())].swap(true, Ordering::SeqCst)),
            "injected compositor failure"
        );
        assert!(
            !output.scenes.broken(),
            "the canvas scene worker has broken state"
        );
        let mut gave = None;
        let now = platform.now();
        let elapsed = now.saturating_since(window.0);
        if elapsed >= Duration::from_secs(1) {
            let drawn = output.frames_drawn.load(Ordering::Relaxed);
            let rate = drawn.saturating_sub(window.1) as f64 / elapsed.as_secs_f64();
            output.program_fps.store(rate.to_bits(), Ordering::Relaxed);
            window = (now, drawn);
        }
        // One atomic load, unless the scenes changed.
        if output.scenes.version() != version
            && let Some(scenes) = output.scenes.latest()
            && scenes.version != version
        {
            let newest = scenes.version;
            let of = frame_stream::Stamp {
                revision: scenes.revision,
                generation: scenes.generation,
            };
            if compositor.adopt(scenes, tick) {
                version = newest;
                stamp = of;
            }
        }
        let control = if output.follow_main.load(Ordering::SeqCst) {
            &inner.control
        } else {
            &output.control
        };
        let now = platform.now();
        program_rates.ask(output.control.take_program_wanted(), fps, now);
        rgb_rates.ask(
            output.program_rgb_wanted.swap(0, Ordering::SeqCst),
            fps,
            now,
        );
        preview_rates.ask(output.preview_wanted.swap(0, Ordering::SeqCst), fps, now);
        protected_program_rates.ask(
            output.protected_program_wanted.swap(0, Ordering::Relaxed),
            fps,
            now,
        );
        camera_preview_rates.ask(
            output.camera_preview_wanted.swap(0, Ordering::Relaxed),
            fps,
            now,
        );
        let outputs = !output.program_video.is_empty();
        compositor.protect_inputs(outputs);
        let paused = crate::governor::previews_paused();
        let ycbcr_requested = program_rates.any(now);
        let rgb_requested = rgb_rates.any(now);
        let monitor_requested = ycbcr_requested || rgb_requested;
        let monitored = monitor_requested && !paused;
        let protected_wanted = protected_program_rates.any(now);
        let preview_wanted = (preview_rates.any(now) && !paused) || camera_preview_rates.any(now);
        let tight = platform.tight_obsolete_deadline();
        let obsolete = if tight {
            now >= epoch.add_ticks(n + 1, fps) + frame
        } else {
            now > tick + 3 * frame
        };
        if obsolete {
            let resume_n = next_live_tick(epoch, n, fps, frame, now, tight);
            let skipped = resume_n - n;
            if outputs || monitored {
                output.frames_missed.fetch_add(skipped, Ordering::Relaxed);
                if outputs {
                    crate::governor::program_missed(canvas, skipped);
                }
            }
            next_n = resume_n;
            continue;
        }
        // Read as the frame is drawn, not by its time: a tick from before
        // the cover that is only drawn now is covered too.
        let cover = &inner.control.cover;
        let cover_times = cover.times();
        let covered = compositor.follow_cover(cover, tick);
        if covered != was_covered {
            was_covered = covered;
            output.covered_from.store(
                if covered { tick.as_nanos() } else { i64::MAX },
                Ordering::SeqCst,
            );
            if canvas.is_main() {
                // The manifest says when the program was covered.
                inner.control.state.lock().changed = true;
            }
        }
        let (on_air, ahead) = if covered {
            (Some(compositor.covered()), None)
        } else {
            // A frame on, so a stinger's video can start a frame early.
            control.on_air_pair(tick, tick + frame)
        };
        if compositor.visible(on_air.as_ref(), ahead.as_ref(), tick, &mut on_air_sources) {
            inner
                .timeline
                .set_on_air(canvas, on_air_sources.iter().map(|id| &**id), tick);
        }
        let program_has_frame =
            (covered || ycbcr_requested || protected_wanted) && output.program.has_frame();
        let demand = program_demand(ProgramDemandInput {
            ycbcr_platform,
            outputs,
            paused,
            covered,
            ycbcr_requested,
            ycbcr_grid_due: program_rates.draws_preview(n, fps),
            rgb_requested,
            rgb_grid_due: rgb_rates.draws_preview(n, fps),
            protected_wanted,
            protected_due: protected_program_rates.draws(n, fps),
            program_has_frame,
            program_current: covered && program_has_frame && output.program.current(),
            program_rgb_current: covered
                && output.program_rgb.has_frame()
                && output.program_rgb.current(),
        });
        let draw_program = demand.draw;
        let need_ycbcr = demand.need_ycbcr;
        let need_rgb = demand.need_rgb;
        let cpu = draw_program.then(|| platform.thread_cpu_time()).flatten();
        if draw_program {
            had_program = true;
            if need_ycbcr {
                had_ycbcr = true;
            }
            let draw_started = std::time::Instant::now();
            match compositor.draw_program(
                on_air.as_ref(),
                tick,
                tick + frame / 2,
                DrawOutputs {
                    rgb: need_rgb,
                    ycbcr: need_ycbcr,
                    ten_bit: need_ycbcr && output.ten_bit_recordings.load(Ordering::Acquire) > 0,
                },
            ) {
                Ok(Some((image, reused))) => {
                    gave = Some((reused, compositor.draws(), compositor.animated()));
                    let zoomed = compositor.zoomed(on_air.as_ref());
                    let inner = inner.clone();
                    let ycbcr_pushed = ycbcr_pushed.clone();
                    let scene = on_air
                        .as_ref()
                        .filter(|on_air| on_air.from.is_none() && !on_air.scene.is_empty())
                        .map(|on_air| on_air.scene.clone());
                    image.then(move |(image, rgb), gpu_wait| {
                        let Some(output) = inner.output(canvas) else {
                            return;
                        };
                        // Publish the stamp and pixels together, only after
                        // the GPU has finished with this tick's inputs.
                        frame_stream::drawn(&output.drawn, tick, stamp);
                        frame_stream::drawn(&output.zoomed[0], tick, zoomed);
                        let feeds = inner.feeds(canvas);
                        if let Some(scene) = scene {
                            if let Some(published) = rgb.as_ref().or(image.as_ref()) {
                                feeds.publish(
                                    &scene,
                                    version,
                                    published.clone(),
                                    tick,
                                    Some(Feed::Program),
                                    reused,
                                    P::retain_frame,
                                );
                            }
                        } else {
                            feeds.clear_reuse(Feed::Program);
                        }
                        if need_rgb
                            && let Some(rgb) = rgb
                            && (!reused
                                || !output.program_rgb.has_frame()
                                || !output.program_rgb.current())
                        {
                            output.program_rgb.push_program(rgb, tick, cover_times);
                        }
                        if let Some(image) = image.filter(|_| need_ycbcr) {
                            output
                                .program
                                .push_program(image.clone(), tick, cover_times);
                            output.program_video.video_retained(
                                &image,
                                tick,
                                Some(canvas),
                                cover_times,
                                P::retain_frame,
                            );
                            ycbcr_pushed.fetch_add(1, Ordering::Release);
                        }
                        output.frames_drawn.fetch_add(1, Ordering::Release);
                        if covered {
                            output.cover_shown.fetch_max(cover_times, Ordering::SeqCst);
                        }
                        output
                            .timings
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .gpu(if reused { Duration::ZERO } else { gpu_wait });
                    });
                }
                Ok(None) => {
                    output.frames_missed.fetch_add(1, Ordering::Relaxed);
                    if outputs {
                        crate::governor::program_missed(canvas, 1);
                    }
                }
                Err(err) => {
                    output.frames_missed.fetch_add(1, Ordering::Relaxed);
                    if outputs {
                        crate::governor::program_missed(canvas, 1);
                    }
                    if !std::mem::replace(&mut warned, true) {
                        inner.event(EngineEvent::Warning(format!(
                            "the {canvas:?} program could not draw a frame: {err:#}"
                        )));
                    }
                }
            }
            output
                .timings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .draw_wall(draw_started.elapsed());
        } else if !monitored && !outputs && !protected_wanted && !(covered && monitor_requested) {
            let drawn = output.frames_drawn.load(Ordering::Acquire);
            let pushed = ycbcr_pushed.load(Ordering::Acquire);
            if had_program || drawn != cleared_program_drawn {
                // Nothing wants the program: let its canvas go back to the pool.
                output.program.clear();
                output.program_rgb.clear();
                let feeds = inner.feeds(canvas);
                feeds.clear_reuse(Feed::Program);
                compositor.forget(Feed::Program);
                cleared_program_drawn = drawn;
                cleared_ycbcr_pushed = pushed;
                had_program = false;
                had_ycbcr = false;
            }
        }
        if !demand.ycbcr_wanted {
            let pushed = ycbcr_pushed.load(Ordering::Acquire);
            if had_ycbcr || pushed != cleared_ycbcr_pushed {
                // Drop stale Y'CbCr frames so the next reader waits for a
                // fresh conversion instead of reading an old picture.
                output.program.clear();
                compositor.forget_ycbcr();
                cleared_ycbcr_pushed = pushed;
                had_ycbcr = false;
            }
        }
        let scene = preview_wanted
            .then(|| output.preview_scene.lock().clone())
            .flatten();
        let next_preview_key = scene.as_ref().map(|scene| (version, scene.clone()));
        if next_preview_key != preview_key {
            preview_key = next_preview_key;
            preview_sources.clear();
            if let Some(scene) = &scene {
                compositor.scene_sources(scene, &mut preview_sources);
            }
            inner.timeline.set_consumer(
                ActiveConsumer::Preview(canvas),
                preview_sources.iter().map(|id| &**id),
            );
        }
        match scene {
            Some(scene)
                if preview_rates.draws_preview(n, fps) || camera_preview_rates.draws(n, fps) =>
            {
                had_preview = true;
                compositor.protect_inputs(false);
                let staged = OnAir { scene, from: None };
                if let Ok(Some((image, reused))) =
                    compositor.draw(Feed::Preview, Some(&staged), tick, tick + frame / 2, true)
                {
                    let slot = output.preview.clone();
                    let slot_rgb = output.preview_rgb.clone();
                    let zoomed = (output.zoomed[1].clone(), compositor.zoomed(Some(&staged)));
                    let pushed = preview_pushed.clone();
                    let inner = inner.clone();
                    image.then(move |(rgb, _), _| {
                        frame_stream::drawn(&zoomed.0, tick, zoomed.1);
                        let feeds = inner.feeds(canvas);
                        feeds.publish(
                            &staged.scene,
                            version,
                            rgb.clone(),
                            tick,
                            Some(Feed::Preview),
                            reused,
                            P::retain_frame,
                        );
                        if !reused || !slot_rgb.has_frame() {
                            slot_rgb.push(rgb.clone(), tick);
                        }
                        slot.push(rgb, tick);
                        pushed.fetch_add(1, Ordering::Release);
                    });
                }
            }
            Some(_) => {}
            None => {
                let pushed = preview_pushed.load(Ordering::Acquire);
                if had_preview || pushed != cleared_preview_pushed {
                    output.preview.clear();
                    output.preview_rgb.clear();
                    let feeds = inner.feeds(canvas);
                    feeds.clear_reuse(Feed::Preview);
                    compositor.forget(Feed::Preview);
                    cleared_preview_pushed = pushed;
                    had_preview = false;
                }
            }
        }
        if let (Some((reused, draws, animated)), Some(from)) = (gave, cpu)
            && let Some(to) = platform.thread_cpu_time()
        {
            let spent = to.saturating_sub(from);
            output
                .timings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .tick(spent, reused, draws, animated);
        }
        // Pictures of another size than layout took them to be: the scenes
        // are laid out again, and adopted at a coming tick.
        let resized = compositor.resized();
        if resized.len() > 0 {
            output.scenes.resized(resized);
        }
    }
    if let Err(error) = compositor.drain() {
        inner.event(EngineEvent::Warning(format!(
            "the {canvas:?} program could not finish its GPU frames: {error:#}"
        )));
    }
}

fn program_errors<P: Platform>(
    inner: &Inner<P>,
    plans: &[Arc<FilePlan>],
    errors: &mut Vec<String>,
) {
    let canvases = std::iter::once(CanvasId::Main).chain(inner.extras.iter().map(|e| e.id));
    for canvas in canvases {
        if plans.iter().any(|plan| plan.source == canvas.program())
            && let Some(reason) = inner
                .output(canvas)
                .and_then(|output| output.program.stopped())
        {
            errors.push(format!(
                "{}: {reason}; program output failed",
                canvas.program()
            ));
        }
    }
}

/// Which outputs one `run_program` tick must draw and retain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProgramDemand {
    draw: bool,
    need_ycbcr: bool,
    need_rgb: bool,
    /// Whether any consumer still wants `output.program` kept populated,
    /// including on off-grid ticks of a lower-rate Y'CbCr monitor.
    ycbcr_wanted: bool,
}

/// Per-tick demand inputs for [`program_demand`].
#[derive(Debug, Clone, Copy, Default)]
struct ProgramDemandInput {
    ycbcr_platform: bool,
    outputs: bool,
    paused: bool,
    covered: bool,
    ycbcr_requested: bool,
    ycbcr_grid_due: bool,
    rgb_requested: bool,
    rgb_grid_due: bool,
    protected_wanted: bool,
    protected_due: bool,
    program_has_frame: bool,
    program_current: bool,
    program_rgb_current: bool,
}

fn program_demand(input: ProgramDemandInput) -> ProgramDemand {
    let rgb_monitored = input.rgb_requested && !input.paused;
    if !input.ycbcr_platform {
        let monitor_requested = input.ycbcr_requested || input.rgb_requested;
        let monitored = monitor_requested && !input.paused;
        let cover_due = input.covered
            && ((monitor_requested && !input.program_current)
                || (rgb_monitored && !input.program_rgb_current));
        let draw = input.outputs
            || input.ycbcr_grid_due
            || input.rgb_grid_due
            || cover_due
            || input.protected_due;
        let ycbcr_wanted =
            draw || monitored || input.protected_wanted || (input.covered && monitor_requested);
        return ProgramDemand {
            draw,
            need_ycbcr: draw,
            need_rgb: monitored || input.rgb_grid_due,
            ycbcr_wanted,
        };
    }
    let ycbcr_monitored = input.ycbcr_requested && !input.paused;
    let paused_cover = input.covered && input.paused && input.rgb_requested;
    let ycbcr_cover_due =
        input.covered && (input.ycbcr_requested || paused_cover) && !input.program_current;
    let rgb_cover_due = input.covered && rgb_monitored && !input.program_rgb_current;
    let ycbcr_due = input.ycbcr_grid_due || ycbcr_cover_due;
    let rgb_due = input.rgb_grid_due || rgb_cover_due;
    // When an RGB tick is already drawing and a newly attached Y'CbCr reader
    // has no frame yet, convert right away instead of waiting for its grid.
    let ycbcr_first =
        rgb_due && (ycbcr_monitored || input.protected_wanted) && !input.program_has_frame;
    let need_ycbcr = input.outputs || ycbcr_due || input.protected_due || ycbcr_first;
    let need_rgb = rgb_monitored || rgb_due;
    let draw = need_ycbcr || rgb_due;
    let ycbcr_wanted = need_ycbcr
        || ycbcr_monitored
        || (input.covered && input.ycbcr_requested)
        || input.protected_wanted
        || paused_cover;
    ProgramDemand {
        draw,
        need_ycbcr,
        need_rgb,
        ycbcr_wanted,
    }
}

/// The rates clients' monitors show a picture at, each until
/// [`PREVIEW_HOLD`] after it was last asked for.
#[derive(Default)]
struct Rates(Vec<(u32, Time)>);

impl Rates {
    /// Someone asked for `fps` (nobody if 0) at `now`, on a canvas running
    /// at `canvas_fps`; rates no longer asked for are forgotten.
    fn ask(&mut self, fps: u32, canvas_fps: u32, now: Time) {
        self.0.retain(|(_, until)| now < *until);
        if fps == 0 {
            return;
        }
        let fps = fps.min(canvas_fps);
        let until = now + PREVIEW_HOLD;
        match self.0.iter_mut().find(|(rate, _)| *rate == fps) {
            Some(entry) => entry.1 = until,
            None => self.0.push((fps, until)),
        }
    }

    /// Whether anyone still wants the picture.
    fn any(&self, now: Time) -> bool {
        self.0.iter().any(|(_, until)| now < *until)
    }

    /// Whether tick `n` of a canvas at `canvas_fps` is drawn for them: it
    /// lies on some rate's grid (every `canvas_fps / rate`th tick, so a rate
    /// that doesn't divide the canvas's gets a little more).
    fn draws(&self, n: u64, canvas_fps: u32) -> bool {
        self.0
            .iter()
            .any(|(fps, _)| n.is_multiple_of(u64::from((canvas_fps / fps).max(1))))
    }

    /// Reapply the live ceiling to cached monitor demand, not camera outputs.
    fn draws_preview(&self, n: u64, canvas_fps: u32) -> bool {
        self.0.iter().any(|(fps, _)| {
            let fps = crate::governor::monitor_fps(*fps);
            fps > 0 && n.is_multiple_of(u64::from((canvas_fps / fps).max(1)))
        })
    }
}

/// An ISO clock observes its exact first missing tick itself. For a source
/// used only in composition, an old desktop picture is NOT evidence of a
/// gap. Start at the explicit stop observation; end at the first picture of
/// the reopened slot, not at the housekeeping poll or at native-open success.
fn observe_layer<P: Platform>(
    clock: &super::pause::RecordingClock,
    timeline: &Timeline,
    id: &str,
    live: &Live<P>,
    stopped: Option<&str>,
    now: Time,
) {
    let Some(video) = &live.video else { return };
    if let Some(edge) = video.slot.screen_edge.get() {
        let edge = edge.lock();
        if let Some(first) = edge.first {
            // Close an observed on-air outage. Don't retroactively charge
            // an off-air source brought into a recorded canvas *after* repair.
            clock.recovery.observe_reopened_source(id, first);
            return;
        }
        if timeline.on_recorded_canvas(id, &clock.recorded_canvases)
            && let Some(incident) = clock.recovery.interrupted(
                (VideoRecoveryScope::Source, id),
                video.fps,
                now,
                now,
                VideoFaultKind::CaptureStopped,
                &edge.reason,
            )
        {
            clock
                .recovery
                .observe_source_retry(incident, edge.retry_at, now);
            if edge.ended {
                clock.recovery.end_source(incident, now, &edge.reason);
            }
        }
        return;
    }
    if let Some(reason) = stopped {
        if !timeline.on_recorded_canvas(id, &clock.recorded_canvases) {
            return;
        }
        clock.recovery.interrupted(
            (VideoRecoveryScope::Source, id),
            video.fps,
            now,
            now,
            VideoFaultKind::CaptureStopped,
            reason,
        );
    } else if clock.recovery.revision() != 0
        && let Some(&at) = video.slot.first_picture.get()
    {
        clock.recovery.observe_reopened_source(id, at);
    }
}

/// Measure levels for clients, notice sources that stopped, and try
/// failed ones again now and then.
fn housekeeping<P: Platform>(inner: &Arc<Inner<P>>) {
    let mut next_retry = inner.platform.now() + RETRY_INTERVAL;
    while !inner.stopping.load(Ordering::SeqCst) {
        thread::sleep(HOUSEKEEPING_INTERVAL);
        let mut levels = Vec::new();
        let mut mic_frames = Vec::new();
        let mut events = Vec::new();
        {
            let mut state = inner.state.lock();
            let now = inner.platform.now();
            // Catch even a complete On/Off between polls. A newly opened
            // screen can also have started just before the cut.
            let uncovered = inner.control.cover.until();
            let periodic = now >= next_retry;
            if periodic {
                next_retry = now + RETRY_INTERVAL;
            }
            let failed = state.sources.iter().any(|(id, live)| {
                matches!(
                    live.run,
                    SourceRun::Failed | SourceRun::WaitingForPermission
                ) && !live.needs_pick
                    && !pinned(&state, id)
                    && !inner.opening.lock().contains(id)
                    && match live.retry_after {
                        Some(at) => now >= at,
                        None => periodic,
                    }
            });
            let dead_mixer = periodic
                && !inner.emergency.load(Ordering::SeqCst)
                && state
                    .mixers
                    .values()
                    .any(|m| m.thread.as_ref().is_none_or(JoinHandle::is_finished));
            let camera_power = {
                let wall = std::time::Instant::now();
                let State {
                    setup,
                    sources,
                    pins,
                    ended_screens,
                    hidden_since,
                    ..
                } = &mut *state;
                sources.iter().any(|(id, live)| {
                    let Some(SourceKind::Camera(camera)) = setup.source(id).map(|s| &s.kind) else {
                        return false;
                    };
                    if !camera.enabled
                        || !camera.shutdown_when_hidden
                        || pins.iter().any(|pin| pin == id)
                        || ended_screens.contains(id)
                        || inner.opening.lock().contains(id)
                    {
                        return false;
                    }
                    let want_off = camera_off_reason(
                        inner,
                        setup,
                        id,
                        live.has_capture(),
                        hidden_since,
                        now,
                        wall,
                    )
                    .is_some();
                    want_off != (live.run == SourceRun::Off)
                })
            };
            if failed || dead_mixer || camera_power {
                let mut wanted = inner.wanted.lock();
                if !*wanted {
                    *wanted = true;
                    inner.wake.notify_all();
                }
            }
            let setup = state.setup.clone();
            let clock = if inner.recording.load(Ordering::Acquire) {
                let control = inner.control.state.lock();
                (!control.finished
                    && control.epoch.is_some_and(|epoch| now >= epoch)
                    && control.end.is_none_or(|end| now < end))
                .then(|| control.clock.clone())
                .flatten()
            } else {
                None
            };
            let mut wake_reconcile = false;
            let State {
                sources,
                pins,
                ended_screens,
                reopen_after,
                ..
            } = &mut *state;
            for (id, live) in sources.iter_mut() {
                if let Some(audio) = &mut live.audio {
                    // File packets can span several housekeeping intervals.
                    // Only new samples count toward silence and Mic watch.
                    let (measured, drained) = {
                        let mut meter = audio.meter.lock();
                        let measured = meter.level.take();
                        let drained: Vec<_> =
                            if live.run == SourceRun::Running && !meter.frames.is_empty() {
                                meter.frames.drain(..).collect()
                            } else {
                                meter.frames.clear();
                                Vec::new()
                            };
                        (measured, drained)
                    };
                    mic_frames.extend(drained.into_iter().map(|frame| (id.clone(), frame)));
                    if live.run != SourceRun::Running {
                        audio.last_level = None;
                        audio.silent_frames = 0;
                    } else if let Some((peak_db, rms_db, count)) = measured {
                        audio.silent_frames = if peak_db <= -119.5 {
                            audio
                                .silent_frames
                                .saturating_add(count / u64::from(audio.channels.max(1)))
                        } else {
                            0
                        };
                        let level = AudioLevel {
                            source: id.clone(),
                            peak_db,
                            rms_db,
                            channels: None,
                        };
                        audio.last_level = Some(level.clone());
                        levels.push(level);
                    }
                }
                if !live.has_capture() {
                    // An already stopped layer may be switched on air. Count
                    // from the observation that affects a recorded canvas, not
                    // retrospectively from when the off-air capture failed.
                    if live.run == SourceRun::Failed
                        && let Some(clock) = &clock
                        && !clock.iso_sources.contains(id)
                        && let Some(reason) = &live.error
                    {
                        observe_layer(clock, &inner.timeline, id, live, Some(reason), now);
                    }
                    continue;
                }
                let stopped = live
                    .video
                    .as_ref()
                    .and_then(|video| video.slot.stopped())
                    .or_else(|| {
                        live.audio
                            .as_ref()
                            .and_then(|audio| audio.feed.stopped.lock().clone())
                    })
                    .or_else(|| live.opened.as_ref().and_then(|o| o.failure()));
                if let Some(clock) = &clock
                    && !clock.iso_sources.contains(id)
                {
                    observe_layer(clock, &inner.timeline, id, live, stopped.as_deref(), now);
                }
                if let Some(reason) = stopped {
                    let screen_ended = live.video.as_ref().is_some_and(|video| {
                        video.slot.screen_edge.get().is_some_and(|e| e.lock().ended)
                    });
                    if let Some(video) = &live.video {
                        // Don't substitute a same-title layer in a recorded
                        // program or ISO take when the original pinned window
                        // ended. Stop releases these pins; neither failure
                        // needs a picker.
                        if let Some(clock) = &clock
                            && screen_ended
                            && (pins.iter().any(|pin| pin == id)
                                || inner
                                    .timeline
                                    .on_recorded_canvas(id, &clock.recorded_canvases))
                        {
                            ended_screens.insert(id.clone());
                        }
                        video.slot.stop(reason.clone());
                    }
                    if let Some(audio) = &live.audio {
                        audio
                            .feed
                            .stopped
                            .lock()
                            .get_or_insert_with(|| reason.clone());
                        let last = audio.last_end.load(Ordering::Relaxed);
                        // Media and browser audio may be silent for a while
                        // before it stops: its last sound isn't the stop.
                        let sparse = super::file::AudioTiming::new(setup.source(id)).sparse;
                        let at = if last == i64::MIN || sparse {
                            now
                        } else {
                            Time::from_nanos(last)
                        };
                        inner.audio_stopped(id, at, &reason);
                    }
                    if !screen_ended {
                        // Unpin so the 5 s retry and device changes can bring
                        // it back; a reopened capture with the same audio
                        // channel count reuses its ISO audio routes and re-pins.
                        let was_pinned = pins.iter().any(|pin| pin == id);
                        pins.retain(|pin| pin != id);
                        reopen_after.remove(id);
                        if was_pinned
                            && (live.definition != definition_of(&inner.platform, &setup, id)
                                || setup.source(id).is_some_and(|s| s.kind.is_disabled()))
                        {
                            wake_reconcile = true;
                        }
                    }
                    live.run = SourceRun::Failed;
                    live.desktop_mode = None;
                    live.retry_after = Some(now + RETRY_INTERVAL);
                    // A chat says itself what is wrong with its channel.
                    let chat = setup
                        .source(id)
                        .is_some_and(|s| matches!(s.kind, SourceKind::Chat(_)));
                    live.error = Some(match chat {
                        true => format!("source {id:?}: {reason}"),
                        false => format!("the capture stopped: {reason}"),
                    });
                    events.push(live.status(id, now));
                } else {
                    let run = if live.opened.as_ref().is_some_and(|o| o.waiting_for_chat()) {
                        SourceRun::Opening
                    } else if live.opened.as_ref().is_some_and(|o| o.paused()) {
                        SourceRun::Paused
                    } else {
                        SourceRun::Running
                    };
                    let mut changed = false;
                    if live.run != run {
                        if let Some(video) = &live.video {
                            video.slot.set_screen_paused(run == SourceRun::Paused);
                        }
                        live.run = run;
                        changed = true;
                    }
                    if uncovered != Time::MAX
                        && uncovered.as_nanos() != i64::MIN
                        && let (Some(opened), Some(video)) = (&mut live.opened, &live.video)
                    {
                        opened.refresh_screen(&inner.platform, &video.slot, uncovered);
                    }
                    if let Some(mode) = &mut live.desktop_mode
                        && !mode.captures_monitor
                        && let Some(SourceKind::SystemAudio(s)) = setup.source(id).map(|s| &s.kind)
                        && let Some(cur) = inner.platform.system_audio_mode(&s.exclude, true)
                        && cur.warning != mode.warning
                    {
                        mode.warning = cur.warning;
                        changed = true;
                    }
                    let warning = live
                        .opened
                        .as_ref()
                        .and_then(|o| o.warning(&inner.platform));
                    if live.warning != warning {
                        live.warning = warning;
                        changed = true;
                    }
                    if let Some(audio) = &mut live.audio {
                        let late = audio.late.load(Ordering::Relaxed) > 0;
                        if audio.late_shown != late {
                            audio.late_shown = late;
                            changed = true;
                        }
                        let at = audio.bad_samples_at.load(Ordering::Relaxed);
                        let bad = at != i64::MIN
                            && now.saturating_since(Time::from_nanos(at)) < BAD_SAMPLES_HOLD;
                        if !bad && at != i64::MIN {
                            let _ = audio.bad_samples_at.compare_exchange(
                                at,
                                i64::MIN,
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                            );
                        }
                        if audio.bad_samples_shown != bad {
                            audio.bad_samples_shown = bad;
                            changed = true;
                        }
                    }
                    if let Some(video) = &live.video {
                        let continuous = setup.source(id).is_some_and(|s| {
                            matches!(s.kind, SourceKind::Camera(_) | SourceKind::TestPattern(_))
                        });
                        let delivered = video.slot.delivered();
                        // Even a chat waiting to join should paint its empty page.
                        let stalled = if live.run == SourceRun::Paused {
                            live.video_idle_since = None;
                            false
                        } else if delivered != live.video_frames_seen {
                            live.video_frames_seen = delivered;
                            live.video_idle_since = Some(now);
                            false
                        } else if delivered == 0 || continuous {
                            let since = *live.video_idle_since.get_or_insert(now);
                            now.saturating_since(since) >= NO_VIDEO_FRAME_AFTER
                        } else {
                            live.video_idle_since = None;
                            false
                        };
                        if live.no_video_frames != stalled {
                            live.no_video_frames = stalled;
                            changed = true;
                        }
                    }
                    if changed {
                        events.push(live.status(id, now));
                    }
                }
            }
            if wake_reconcile {
                *inner.wanted.lock() = true;
                inner.wake.notify_all();
            }
            // Like the reader meters, the stereo meter is a leaf lock.
            if let Some(((peak_db, rms_db), channels)) = inner.program_meter.take() {
                let level = AudioLevel {
                    source: PROGRAM.to_string(),
                    peak_db,
                    rms_db,
                    channels: Some(
                        channels.map(|(peak_db, rms_db)| ChannelLevel { peak_db, rms_db }),
                    ),
                };
                state.program_level = Some(level.clone());
                levels.push(level);
            }
        }
        {
            let mut loudest = inner.loudest.lock();
            for level in &levels {
                let entry = loudest
                    .entry(level.source.clone())
                    .or_insert((f64::MIN, f64::MIN));
                entry.0 = entry.0.max(level.peak_db);
                entry.1 = entry.1.max(level.rms_db);
            }
        }
        {
            let mut wait = inner
                .wait_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            wait.levels_gen += 1;
            if !events.is_empty() {
                wait.source_events += 1;
            }
        }
        inner.wait_cv.notify_all();
        for event in events {
            inner.event(event);
        }
        inner.event(EngineEvent::Levels { levels, mic_frames });
    }
}

/// A recording's frame clock for one ISO source: one frame per tick of the
/// recording's clock, the one captured nearest to it (repeating the last
/// one while the picture is still), filtered if the files record it
/// filtered, and converted to Y'CbCr if their encoders would otherwise
/// convert it themselves.
struct IsoRunner<P: Platform> {
    clock: crate::pacing::MediaClock,
    id: String,
    slot: Arc<FrameSlot<P::Frame>>,
    /// The files' frame size.
    size: (u32, u32),
    fps: u32,
    /// Its files' encoders take only Y'CbCr (H.264, HEVC on a platform
    /// whose encoders want Y'CbCr).
    ycbcr_only: bool,
    /// Its file's encoder is 10-bit (HEVC Main 10 or ProRes), so a GPU stage
    /// emits 10-bit Y'CbCr (`x420` / P010) when supported.
    ten_bit: bool,
    /// Every source's filters, if the files record this one filtered.
    filters: Option<SourceFilters>,
    /// When the engine's clock started: mask animations on `clock` run
    /// from it, as in the program (#115).
    epoch: Time,
    /// Where frames are filtered or converted, made when the first frame
    /// needs it.
    stage: Option<Box<IsoFrames<P>>>,
    outputs: Vec<IsoOutput<P::Frame>>,
    test_timeout: bool,
}

/// Where an ISO file's frames go, and its share of the hardware encoders:
/// ticks it would refuse are left out before they are drawn (#29).
struct IsoOutput<F> {
    tx: super::tap::Sender<F>,
    fault: mpsc::Sender<(Time, IsoFault)>,
    /// From which frame time its file wants every picture (see
    /// `IsoDemand`): its file starts on a picture, and so does the next
    /// take's at a split.
    wanted: Arc<IsoDemand>,
    credit: super::pressure::IsoCredit,
    /// It takes the current tick's frame.
    admitted: bool,
}

/// The GPU the recording's ISO files filter and convert frames with, one
/// for all of them, opened when the first one needs it.
type IsoGpu = Lock<Option<Gpu>>;

impl<P: Platform> IsoRunner<P> {
    /// Whether `image` must go through the stage before the files take it.
    fn needs_stage(&self, platform: &P, image: &P::Frame) -> bool {
        self.filters.is_some()
            || (self.ycbcr_only && !platform.frame_is_ycbcr(image))
            || (platform.encoder_frame_format() == crate::EncoderFrameFormat::Bgra
                && platform.frame_size(image) != self.size)
    }

    /// The stage, made if it isn't yet. Setting one up takes a while (a
    /// few frames' time), so it is made before the recording starts when
    /// the source's frames show it is needed.
    fn stage(&mut self, platform: &P, gpu: &IsoGpu) -> Result<&mut IsoFrames<P>> {
        if self.stage.is_none() {
            let gpu = if !platform.shares_gpu() {
                Gpu::dedicated(platform)?
            } else {
                let mut gpu = gpu.lock();
                if gpu.as_ref().is_some_and(Gpu::is_lost) {
                    *gpu = None;
                }
                match &*gpu {
                    Some(gpu) => gpu.clone(),
                    None => gpu.insert(Gpu::for_platform(platform)?).clone(),
                }
            };
            let stage = if self.ten_bit {
                IsoFrames::new_ten_bit(
                    platform,
                    gpu,
                    &self.id,
                    self.size,
                    self.filters.clone(),
                    self.epoch,
                    isocast_protocol::ScaleFilter::Bilinear,
                )
            } else {
                IsoFrames::new(
                    platform,
                    gpu,
                    &self.id,
                    self.size,
                    self.filters.clone(),
                    self.epoch,
                    isocast_protocol::ScaleFilter::Bilinear,
                )
            }
            .with_context(|| format!("could not prepare {:?}'s frames for its file", self.id))?;
            self.stage = Some(Box::new(stage));
            isocast_diagnostics::diagnostic!("debug"; "{}: opened ISO GPU stage", self.id);
        }
        Ok(self.stage.as_mut().expect("made above"))
    }

    /// `image`, as the files take it.
    fn prepare(
        &mut self,
        platform: &P,
        gpu: &IsoGpu,
        image: P::Frame,
        tick: Time,
    ) -> Result<Option<PendingFrame<P::Frame>>> {
        // Exercise the same error exit as a timed-out GPU completion, without
        // stopping capture or audio. Only an isolated synthetic source can arm it.
        if self.test_timeout && isocast_diagnostics::developer() {
            if std::env::var_os("ISOCAST_TEST_ISO_NO_PICTURE").is_some() {
                return Ok(None);
            }
            bail!("injected GPU frame timeout");
        }
        if !self.needs_stage(platform, &image) {
            return Ok(Some(PendingFrame::ready(image)));
        }
        self.stage(platform, gpu)?.draw(&image, tick)
    }
}

/// Refuses splits once a recording has ended, however it ends (see
/// [`SessionControl::finish_recording`]).
struct FinishRecording<'a>(&'a SessionControl);

impl Drop for FinishRecording<'_> {
    fn drop(&mut self) {
        self.0.finish_recording();
    }
}

/// When a split asked for at `now` begins the next take: the next whole
/// second from the session's `epoch` (files start there, so it falls on
/// every file's frame grid) at least [`SPLIT_LEAD`] away, and at least a
/// second after the `current` take's start.
fn split_time(epoch: Time, current: Time, now: Time) -> Time {
    // The first whole second at or after `time`: whole ticks from `epoch`
    // are exactly where each file's frames fall (`Time::add_ticks`).
    let second_after = |time: Time| {
        let mut ticks = time.ticks_since(epoch, 1).max(0) as u64;
        if epoch.add_ticks(ticks, 1) < time {
            ticks += 1;
        }
        ticks
    };
    let ticks = second_after(now + SPLIT_LEAD).max(second_after(current + Duration::from_secs(1)));
    epoch.add_ticks(ticks, 1)
}

fn run_iso<P: Platform>(
    platform: &P,
    mut runner: IsoRunner<P>,
    gpu: &IsoGpu,
    shared: &Shared,
    clock: &super::pause::RecordingClock,
) -> Result<()> {
    platform.real_time_thread();
    let recovery = &clock.recovery;
    let epoch = shared.epoch;
    let fps = runner.fps;
    let mut failed_at = None;
    let mut empty_draws = IsoStallTimer::default();
    let frame = Duration::from_secs(1) / fps;
    let mut last_gpu: Option<Completion> = None;
    let governor_pin = crate::governor::iso_pin(&runner.id);
    let mut retry_gpu = std::time::Instant::now();
    let mut missing_screen = None;
    let mut next_n = 0u64;
    loop {
        let n = next_n;
        next_n += 1;
        let tick = epoch.add_ticks(n, fps);
        // Frames up to half a frame after the tick are nearest to it; wait
        // another half frame for them to arrive.
        runner.clock.sleep_until(platform, tick + frame);
        if tick >= shared.end() {
            break;
        }
        // Leave the live capture running. Rebuild this ISO stage at the
        // next take's boundary, even if the fault happened mid-handover.
        if let Some(at) = failed_at {
            if !runner
                .outputs
                .iter()
                .any(|o| o.wanted.restart_due(at, tick))
            {
                continue;
            }
            failed_at = None;
            retry_gpu = std::time::Instant::now();
        }
        if platform.retiring_video() {
            empty_draws.update(None);
            runner.stage = None;
            last_gpu = None;
            gpu.lock().take();
            runner.slot.clear();
            missing_screen = recovery.interrupted(
                (VideoRecoveryScope::Source, &runner.id),
                fps,
                tick,
                tick,
                VideoFaultKind::DeviceLost,
                "recording GPU removed",
            );
            continue;
        }
        if runner
            .stage
            .as_ref()
            .is_some_and(|stage| stage.device_lost())
        {
            // The old device suppresses its hand-offs. Start a new chain:
            // linking new pictures behind its fence would suppress those
            // too. Missing ticks remain visible in file drop accounting.
            empty_draws.update(None);
            runner.stage = None;
            last_gpu = None;
            isocast_diagnostics::diagnostic!("warn";
                "{}: GPU device lost; recreating its ISO stage", runner.id);
        }
        // Its file ends here, after the frames it captured before it
        // stopped (one newer than the last tick's pick is still due); the
        // rest of the recording goes on.
        if let Some(reason) = runner.slot.stopped()
            && runner
                .slot
                .peek_until_timed(Time::MAX)
                .is_none_or(|(_, at)| at + frame / 2 <= tick)
        {
            if let Some(incident) = recovery.interrupted(
                (VideoRecoveryScope::Source, &runner.id),
                fps,
                tick,
                tick,
                VideoFaultKind::CaptureStopped,
                &reason,
            ) {
                if let Some(edge) = runner.slot.screen_edge.get() {
                    recovery.observe_source_retry(incident, edge.lock().retry_at, platform.now());
                }
                recovery.end_source(incident, tick, &reason);
            }
            bail!(
                "{}: the capture stopped, so its file ends early: {reason}",
                runner.id
            );
        }
        let now = platform.now();
        let tight = platform.tight_obsolete_deadline();
        let obsolete = if tight {
            now >= epoch.add_ticks(n + 1, fps) + frame
        } else {
            now > tick + 3 * frame
        };
        let Some(image) = runner.slot.newest_until(tick + frame / 2) else {
            if missing_screen.is_none()
                && let Some(edge) = runner.slot.screen_edge.get()
            {
                let edge = edge.lock();
                if edge.first.is_none_or(|first| first > tick + frame / 2) {
                    missing_screen = recovery.interrupted(
                        (VideoRecoveryScope::Source, &runner.id),
                        fps,
                        tick,
                        tick,
                        VideoFaultKind::CaptureStopped,
                        &edge.reason,
                    );
                    if let Some(id) = missing_screen {
                        recovery.observe_source_retry(id, edge.retry_at, now);
                    }
                }
            }
            if obsolete {
                next_n = next_live_tick(epoch, n, fps, frame, now, tight);
                if epoch.add_ticks(next_n, fps) >= shared.end() {
                    break;
                }
            }
            continue;
        };
        if obsolete {
            next_n = next_live_tick(epoch, n, fps, frame, now, tight);
            if epoch.add_ticks(next_n, fps) >= shared.end() {
                break;
            }
            continue;
        }
        // Drop the outer Production lease right after retaining for recording
        // so it is not held across `prepare` or `Packet::Skipped` delivery.
        let retained = P::retain_frame(&image, crate::FrameUse::Recording);
        drop(image);
        let Some(image) = retained else {
            // Keep the writer's queue and pending-video drain moving when the
            // recording frame budget is temporarily full, ordered after any
            // earlier GPU conversion on this ISO clock.
            let outputs: Vec<_> = runner
                .outputs
                .iter()
                .map(|output| (output.tx.clone(), output.wanted.clone()))
                .collect();
            let send = move || {
                for (output, wanted) in outputs {
                    wanted.deliver(&output, Packet::Skipped { pts: tick }, tick);
                }
            };
            match &last_gpu {
                Some(done) => done.then(move |_| send()),
                None => send(),
            }
            continue;
        };
        if missing_screen.take().is_some() {
            recovery.observe_reopened_source(&runner.id, tick);
        }
        // Encoder admission first, so a refused tick is never drawn.
        let mut admitted = false;
        for output in &mut runner.outputs {
            output.admitted = tick.as_nanos() >= output.wanted.from()
                || output
                    .credit
                    .admit(crate::governor::iso_ceiling(&governor_pin));
            admitted |= output.admitted;
        }
        let prepared = if admitted {
            if runner.stage.is_none() && runner.needs_stage(platform, &image) {
                let now = std::time::Instant::now();
                if now < retry_gpu {
                    // Missing pictures still count as drops against the
                    // file's frame grid. A failing replacement must not
                    // rebuild shaders and pools at the ISO frame rate.
                    continue;
                }
                retry_gpu = now + Duration::from_secs(1);
            }
            runner.prepare(platform, gpu, image, tick)
        } else {
            // A skipped tick still depends on the preceding conversion.
            last_gpu
                .as_ref()
                .map_or(Ok(None), |done| done.ready().map(|_| None))
        };
        // Only consecutive empty draws count. A skipped tick or suspension
        // breaks the run, and a real conversion error still fails immediately.
        let empty =
            (admitted && matches!(prepared, Ok(None))).then(|| clock.state.read().map(tick));
        let stalled = empty_draws.update(empty);
        let prepared = match prepared {
            Ok(None) if admitted => {
                if !stalled {
                    continue;
                }
                empty_draws.update(None);
                Err(IsoFault::EmptyDraws)
            }
            Ok(image) => Ok(image),
            Err(_)
                if runner
                    .stage
                    .as_ref()
                    .is_some_and(|stage| stage.device_lost()) =>
            {
                continue;
            }
            Err(err) => Err(IsoFault::Conversion(format!("{err:#}"))),
        };
        let image = match prepared {
            Ok(image) => image,
            Err(reason) => {
                // Audio can keep every writer connected indefinitely. Hand
                // each the failed tick independently of the full media queue.
                for output in &runner.outputs {
                    let _ = output.fault.send((tick, reason.clone()));
                }
                failed_at = Some(tick);
                runner.stage = None;
                last_gpu = None;
                continue;
            }
        };
        let outputs: Vec<_> = runner
            .outputs
            .iter()
            .map(|output| (output.tx.clone(), output.admitted, output.wanted.clone()))
            .collect();
        let send = move |image: Option<P::Frame>| {
            for (output, admitted, wanted) in outputs {
                let packet = match &image {
                    Some(image) if admitted => {
                        match P::retain_frame(image, crate::FrameUse::Recording) {
                            Some(frame) => Packet::Video {
                                frame,
                                pts: tick,
                                cover: 0,
                            },
                            None => Packet::Skipped { pts: tick },
                        }
                    }
                    _ => Packet::Skipped { pts: tick },
                };
                wanted.deliver(&output, packet, tick);
            }
        };
        match image {
            Some(mut image) => {
                // Unconverted pictures and skipped ticks must not overtake
                // an earlier conversion still in flight on this ISO clock.
                if image.done.is_none() {
                    image.done = last_gpu.clone();
                }
                last_gpu = image.done.clone();
                image.then(move |image, _| send(Some(image)));
            }
            None => match &last_gpu {
                Some(done) => done.then(move |_| send(None)),
                None => send(None),
            },
        }
    }
    if let Some(stage) = &mut runner.stage {
        stage.drain()?;
    }
    if let Some(done) = last_gpu {
        done.wait()?;
    }
    Ok(())
}

/// Whether `encoder` writes 10-bit video (HEVC Main 10 or any ProRes variant),
/// so Y'CbCr GPU stages should emit 10-bit `x420` / P010 when supported.
fn encoder_is_ten_bit(encoder: &isocast_protocol::Encoder) -> bool {
    match encoder.codec {
        Codec::H264 => false,
        Codec::Hevc => encoder.effective_bit_depth() == 10,
        Codec::Prores422Proxy
        | Codec::Prores422Lt
        | Codec::Prores422
        | Codec::Prores422Hq
        | Codec::Prores4444 => true,
    }
}

/// Releases a recording's 10-bit program-output requests when it ends,
/// however it ends (declared before [`Unroute`] so routes detach first).
struct ClearTenBit(Vec<Arc<AtomicU32>>);

impl Drop for ClearTenBit {
    fn drop(&mut self) {
        for count in self.0.drain(..) {
            count.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Removes a recording's routes when it ends, however it ends.
struct Unroute<F: Clone>(Vec<(Arc<Routes<F>>, u64)>);

impl<F: Clone> Drop for Unroute<F> {
    fn drop(&mut self) {
        for (routes, key) in self.0.drain(..) {
            routes.remove(key);
        }
    }
}

/// Record the engine's setup until the recording ends.
/// 16601 -> "16,601", for the per-file drop warnings.
pub(super) fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// One decimal, but never "0.0%" for a real drop or "100.0%" while some
/// frames survived.
fn drop_percent(dropped: u64, expected: u64) -> String {
    let percent = 100.0 * dropped as f64 / expected.max(1) as f64;
    if percent < 0.1 {
        "<0.1%".into()
    } else if percent > 99.9 && dropped < expected {
        ">99.9%".into()
    } else {
        format!("{percent:.1}%")
    }
}

fn record<P: Platform>(engine: &Engine<P>, options: &RecordOptions) -> Result<Report> {
    let inner = &engine.inner;
    let platform = &inner.platform;
    let control = &inner.control;
    let setup = inner.state.read().setup.clone();
    let setup = &*setup;
    let mut warnings = Vec::new();
    let iso = &setup.recording.iso;
    let program = &setup.recording.program;
    // The extra canvases whose programs are recorded (`[vertical]`'s and
    // `[[canvases]]`'), each with its output and the control whose scene
    // timeline its files follow: main's while it follows main, else its
    // own.
    let mut extras_recorded: Vec<(CanvasId, &CanvasOutput<P>, &SessionControl)> = Vec::new();
    for canvas in setup.extra_canvas_ids() {
        let recorded = setup
            .for_canvas(canvas)
            .is_some_and(|s| s.recording.program.enabled);
        if !recorded {
            continue;
        }
        let output = inner
            .output(canvas)
            .ok_or_else(|| anyhow::anyhow!("{}", canvas_off(canvas)))?;
        let follows = setup
            .extra_canvas(canvas)
            .expect("extra canvas setup")
            .follow_main;
        extras_recorded.push((
            canvas,
            output,
            if follows {
                &**control
            } else {
                &*output.control
            },
        ));
    }
    let extras_recorded = extras_recorded;
    let vertical_enabled = !extras_recorded.is_empty();
    // Each control a recorded extra canvas follows once (main's aside):
    // they record their scene timelines.
    let mut extra_controls: Vec<&SessionControl> = Vec::new();
    for (_, _, extra) in &extras_recorded {
        if !std::ptr::eq(*extra, &**control)
            && !extra_controls.iter().any(|c| std::ptr::eq(*c, *extra))
        {
            extra_controls.push(extra);
        }
    }
    let extra_controls = extra_controls;
    // The manifest's scene timelines of the extra canvases.
    let canvas_controls: Vec<(CanvasId, &SessionControl)> = extras_recorded
        .iter()
        .map(|(canvas, _, control)| (*canvas, *control))
        .collect();
    let canvas_controls = &canvas_controls[..];
    let extra_output = |source: &str| {
        extras_recorded
            .iter()
            .find(|(canvas, _, _)| canvas.program() == source)
            .map(|(_, output, _)| *output)
    };
    if program.enabled
        && let Some(reason) = inner.main.program.stopped()
    {
        bail!(
            "program output has failed: {reason}; stop the recording and restart the live engine"
        );
    }
    for (canvas, output, _) in &extras_recorded {
        if let Some(reason) = output.program.stopped() {
            bail!(
                "{} output has failed: {reason}; restart the live engine",
                canvas_program_words(*canvas)
            );
        }
    }
    let iso_enabled = iso.enabled && !iso.sources.is_empty();
    if !iso_enabled && !program.enabled && !vertical_enabled {
        bail!(
            "nothing to record: set recording.program.enabled = true, or set \
             recording.iso.enabled = true and list video sources in recording.iso.sources"
        );
    }
    // Fail at once rather than silently omitting a requested ISO file or
    // opening a camera the user turned off.
    if iso_enabled {
        for id in &iso.sources {
            if setup.source(id).is_some_and(|s| s.kind.is_disabled()) {
                bail!(
                    "source {id:?} is turned off (sources[id={id}].enabled = false)\n\
                     The recording needs {id:?} (recording.iso.sources lists it): turn it on \
                     (set enabled = true) or take it out of recording.iso.sources"
                );
            }
        }
    }
    let folder = match &options.folder {
        Some(folder) => folder.clone(),
        None => expand_home(&setup.recording.folder),
    };
    std::fs::create_dir_all(&folder)
        .with_context(|| format!("could not create the folder {}", folder.display()))?;
    // Recordings here that never finished (killed or crashed) are marked
    // as such and reported; then this one holds the folder's lock until it
    // ends, so it isn't taken for one of them.
    if let Some(note) = interrupted_note(&interrupted_sessions(&folder, true), true) {
        warnings.push(note);
    }
    let project = isocast_protocol::project::read(&folder);
    #[cfg(not(windows))]
    let folder_lock = std::sync::Mutex::new(FolderLock::hold(&folder));
    #[cfg(windows)]
    let folder_lock = FolderLock::hold(&folder)?;
    // Every checkpoint uses the pinned folder object even if the path or a
    // parent directory is renamed meanwhile.
    #[cfg(not(windows))]
    let write_manifest_locked = |path: &Path, manifest: &SessionManifest, durable: bool| {
        let mut guard = folder_lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(FolderLock::is_unlinked)
            && let Some(reopened) = FolderLock::reopen(&folder)
        {
            *guard = Some(reopened);
        }
        match guard.as_ref() {
            Some(lock) => lock.write(path, manifest, durable),
            None if durable => super::write_manifest_durable(path, manifest),
            None => super::write_manifest(path, manifest),
        }
    };
    #[cfg(not(windows))]
    let write_manifest =
        |path: &Path, manifest: &SessionManifest| write_manifest_locked(path, manifest, false);
    #[cfg(not(windows))]
    let write_manifest_durable =
        |path: &Path, manifest: &SessionManifest| write_manifest_locked(path, manifest, true);
    #[cfg(windows)]
    let write_manifest =
        |path: &Path, manifest: &SessionManifest| folder_lock.write(path, manifest, false);
    #[cfg(windows)]
    let write_manifest_durable =
        |path: &Path, manifest: &SessionManifest| folder_lock.write(path, manifest, true);
    #[cfg(windows)]
    let finish_manifest =
        |path: &Path, manifest: &SessionManifest| folder_lock.finish(path, manifest, control);
    #[cfg(not(windows))]
    let finish_manifest = &write_manifest_durable;
    #[cfg(windows)]
    let publish_final = |path: &Path, manifest: &SessionManifest| {
        folder_lock.save_final(path, manifest)?;
        folder_lock.write(path, manifest, false)
    };
    #[cfg(not(windows))]
    let publish_final = &write_manifest_durable;

    // The files need the capture. A chat can supply its empty picture
    // before Twitch answers; a missing device or permission still fails.
    let mut required: Vec<&str> = Vec::new();
    if iso_enabled {
        required.extend(
            iso.sources
                .iter()
                .chain(iso.listed_audio())
                .map(String::as_str),
        );
    }
    if program.enabled || vertical_enabled {
        required.extend(program.audio.iter().map(String::as_str));
    }
    // Keep every ISO video and audio target (and masks of filtered ISO video
    // sources) active across the whole take, starting before the wait loop so
    // `shutdown_when_hidden` cameras and browser sources wake for ISO-only
    // recordings or off-air scenes.
    let _iso_active = iso_enabled.then(|| {
        let scenes = inner.main.scenes.latest();
        let mut iso_active: Vec<Arc<str>> = Vec::new();
        for id in &iso.sources {
            if iso.filtered {
                program::source_with_masks(scenes.as_deref(), id, &mut iso_active);
            } else if !iso_active.iter().any(|s| s.as_ref() == id.as_str()) {
                iso_active.push(Arc::from(id.as_str()));
            }
        }
        for id in iso.listed_audio() {
            if !iso_active.iter().any(|s| s.as_ref() == id.as_str()) {
                iso_active.push(Arc::from(id.as_str()));
            }
        }
        let guard = IsoActiveGuard::new(inner.timeline.clone(), iso_active.iter().map(|id| &**id));
        if iso_active.iter().any(|id| {
            matches!(
                setup.source(id).map(|s| &s.kind),
                Some(SourceKind::Camera(c)) if c.enabled && c.shutdown_when_hidden
            )
        }) {
            *inner.wanted.lock() = true;
            inner.wake.notify_all();
        }
        guard
    });
    let source_wait = required
        .iter()
        .filter_map(|id| setup.source(id))
        .map(|source| platform.source_open_timeout(&source.kind) + Duration::from_secs(5))
        .fold(SOURCE_WAIT, std::cmp::max);
    let waiting_since = platform.now();
    loop {
        if options.stop.load(Ordering::SeqCst) {
            bail!("the recording was stopped before it started, so nothing was recorded");
        }
        let state = inner.state.read();
        if !std::ptr::eq(&*state.setup, setup) {
            for id in &required {
                if state.setup.source(id).is_none_or(|s| s.kind.is_disabled())
                    || definition_of(&inner.platform, &state.setup, id)
                        != definition_of(&inner.platform, setup, id)
                {
                    bail!(
                        "source {id:?} changed or was removed while the recording was starting; \
                         start the recording again"
                    );
                }
            }
        }
        // A source the setup just changed (another device, say) is still
        // the old one until it reopens: wait for it, or the recording would
        // keep the old one to the end.
        let reopening =
            |id: &str, live: &Live<P>| live.definition != definition_of(&inner.platform, setup, id);
        // One waiting for `screen_pick` waits for a person: fail at once.
        let pending = required.iter().any(|id| {
            state.sources.get(*id).is_none_or(|live| {
                (live.run == SourceRun::Opening && !live.has_capture())
                    || (live.run == SourceRun::WaitingForPermission && !live.needs_pick)
                    || (live.run == SourceRun::Off
                        && !state.setup.source(id).is_some_and(|s| s.kind.is_disabled()))
                    || reopening(id, live)
            })
        });
        if !pending || platform.now().saturating_since(waiting_since) >= source_wait {
            for id in &required {
                // Which list makes the recording need it, for the way out.
                let has = |list: &[String]| list.iter().any(|s| s == id);
                let list = match iso.audio_field(id) {
                    _ if iso_enabled && has(&iso.sources) => "recording.iso.sources".into(),
                    Some(field) if iso_enabled => field,
                    _ => "recording.program.audio".to_string(),
                };
                let why = match state.sources.get(*id) {
                    Some(live) if reopening(id, live) => {
                        format!("could not start source {id:?}: its new settings are still opening")
                    }
                    Some(live) if live.has_capture() => continue,
                    Some(live) => live
                        .error
                        .clone()
                        .unwrap_or_else(|| format!("could not start source {id:?}")),
                    None => format!("could not start source {id:?}: it is still opening"),
                };
                bail!(
                    "{why}\nThe recording needs {id:?} ({list} lists it): connect it or fix its \
                     device, or take it out of {list}"
                );
            }
            break;
        }
        drop(state);
        thread::sleep(Duration::from_millis(20));
    }

    // Native owners and the coordinator must pass the SAME admission before
    // any of them can interrupt a source/file or suppress a compositor panic.
    let graph = Arc::downgrade(inner);
    let gate = options.check_recording_only.clone();
    let initially_restartable = restartable_graph(setup);
    let mut recording_activity = platform.recording_activity(Box::new(move |commit| {
        if !initially_restartable {
            return Some(false);
        }
        let graph = graph.upgrade()?;
        let state = graph.state.try_read()?;
        if !state.stingers.is_empty()
            || !restartable_graph(&state.setup)
            || state.sources.iter().any(|(id, live)| {
                live.video.is_some()
                    && state.setup.source(id).is_none_or(|s| {
                        live.definition.get("kind").and_then(|k| k.as_str()) != Some(s.kind.label())
                    })
            })
        {
            return Some(false);
        }
        gate.without_replay(commit)
    }))?;

    // Sources whose ISO files are filtered.
    let filtered: Vec<&str> = match iso.filtered {
        true => setup
            .sources
            .iter()
            .filter(|source| source.filters.iter().any(|f| f.enabled))
            .map(|source| source.id.as_str())
            .collect(),
        false => Vec::new(),
    };
    // What each recorded source delivers, and the readers to route from.
    let mut formats = Formats {
        video: BTreeMap::new(),
        audio: BTreeMap::new(),
        // A live edit may still be opening the file. Once opened, a
        // writer cannot acquire a track it didn't start with.
        stinger_audio: control.stingers.lock().values().any(|(_, audio)| *audio)
            || !control.loading_stingers.lock().is_empty(),
        cameras: BTreeMap::new(),
        recording: next_recording(),
    };
    let mut slots: BTreeMap<String, Arc<FrameSlot<P::Frame>>> = BTreeMap::new();
    let mut readers: BTreeMap<String, Arc<Routes<P::Frame>>> = BTreeMap::new();
    {
        let mut state = inner.state.lock();
        for (id, live) in &state.sources {
            if let Some(video) = &live.video {
                let mut size = (video.width, video.height);
                if filtered.contains(&id.as_str()) {
                    let filters = &setup.source(id).expect("validated").filters;
                    size = crate::filter::output_size(filters, size);
                }
                formats
                    .video
                    .insert(id.clone(), (size.0, size.1, video.fps));
                slots.insert(id.clone(), video.slot.clone());
            }
            if let Some(audio) = &live.audio {
                formats.audio.insert(id.clone(), audio.channels);
                readers.insert(id.clone(), audio.routes.clone());
            }
            if let Some(camera) = live.opened.as_ref().and_then(|o| o.camera_metadata()) {
                formats.cameras.insert(id.clone(), camera);
            }
            if matches!(
                live.run,
                SourceRun::Failed | SourceRun::WaitingForPermission
            ) {
                let in_scenes = setup
                    .scenes
                    .iter()
                    .any(|s| s.shown_sources(&setup.scenes).contains(&id.as_str()));
                let in_audio = setup.recording.program.audio.contains(id)
                    || (iso_enabled && iso.listed_audio().any(|a| a == id));
                if in_scenes || in_audio {
                    let detail = live.error.clone().unwrap_or_else(|| {
                        if live.run == SourceRun::WaitingForPermission {
                            "waiting for permission".into()
                        } else {
                            "failed to open".into()
                        }
                    });
                    let effect = if setup
                        .source(id)
                        .is_some_and(|s| s.kind.has_audio() && !s.kind.has_video())
                    {
                        "so the recording has no audio from it"
                    } else {
                        "so the program shows nothing for it"
                    };
                    warnings.push(format!("{id} isn't running, {effect}: {detail}"));
                }
            }
        }
        // A listed audio source that turned out to have no sound (a media
        // file without an audio track) is left out of the files, never
        // failing the take (#75).
        if iso_enabled {
            let mut warned = HashSet::new();
            for id in iso.listed_audio() {
                if !formats.audio.contains_key(id) && warned.insert(id) {
                    let field = iso
                        .audio_field(id)
                        .unwrap_or_else(|| "recording.iso.audio".into());
                    warnings.push(format!(
                        "{id} has no sound (its file has no audio track), so the ISO files \
                         record without it; take it out of {field}"
                    ));
                }
            }
        }
        // Keep the recorded sources as they are until the recording ends.
        if iso_enabled {
            for id in &iso.sources {
                match formats.video.get(id) {
                    Some(&(_, _, fps)) if fps > 0 => {}
                    Some(_) => bail!(
                        "recording.iso.sources: source {id:?} reported 0 fps; set a positive \
                         frame rate or remove it from recording.iso.sources"
                    ),
                    None => bail!(
                        "recording.iso.sources: source {id:?} has no video track (or stopped \
                         before recording began); remove it from recording.iso.sources"
                    ),
                }
            }
            state
                .pins
                .extend(iso.sources.iter().chain(iso.listed_audio()).cloned());
        }
    }
    let first = plan_take(setup, &formats, &folder, 1)?;
    let plans = &first.plans;
    // Check output formats and encoder limits before estimating disk space,
    // so an unsupported format is never reported as a disk-space problem.
    check_recording_formats(platform, setup, &formats)?;
    // Check the disk has room before creating anything.
    let rate: f64 = plans.iter().map(|p| space::bytes_per_second(&p.spec)).sum();
    let volume = platform
        .volume(&folder)
        .with_context(|| format!("could not check the disk holding {}", folder.display()))?;
    let initial_dev = space::device(&folder);
    let free = volume.free_bytes;
    let planned = options
        .duration
        .map_or(space::MIN_OPEN_ENDED_SECONDS, |d| d.as_secs_f64());
    let reserve = (setup.recording.keep_free_gb * 1e9) as u64;
    let stop_below = reserve.max((rate * MIN_FREE_SECONDS).max(MIN_FREE_BYTES) as u64);
    let probe_needed = reserve.saturating_add(space::SPEED_TEST_BYTES as u64);
    let record_needed = rate * planned + stop_below as f64;
    let needed = record_needed.max(probe_needed as f64);
    if (free as f64) < needed {
        let kept = if stop_below > reserve {
            format!(
                "{} kept free to finish cleanly (recording.keep_free_gb = {})",
                space::human(stop_below as f64),
                setup.recording.keep_free_gb
            )
        } else {
            format!(
                "{} kept free (recording.keep_free_gb = {})",
                space::human(reserve as f64),
                setup.recording.keep_free_gb
            )
        };
        if free <= stop_below {
            bail!(
                "not enough free space in {}: {} free, less than the {kept}; free some \
                 space, record somewhere else with --folder, or lower recording.keep_free_gb \
                 (in GB, 0 or more)",
                folder.display(),
                space::human(free as f64),
            );
        }
        if (free as f64) >= record_needed {
            bail!(
                "not enough free space in {}: {} free, but the disk speed test needs {} plus \
                 {} kept free (recording.keep_free_gb = {}); free some space, record somewhere \
                 else with --folder, or lower recording.keep_free_gb (in GB, 0 or more)",
                folder.display(),
                space::human(free as f64),
                space::human(space::SPEED_TEST_BYTES as f64),
                space::human(reserve as f64),
                setup.recording.keep_free_gb,
            );
        }
        let length = match planned < 120.0 {
            true => format!("{planned:.0} s"),
            false => format!("{:.0} minutes", planned / 60.0),
        };
        bail!(
            "not enough free space in {}: {} free, but {length} may need up to {} (at up to \
             {}/minute) plus the {kept}; free some space, record somewhere else with \
             --folder, or record for less time with --seconds",
            folder.display(),
            space::human(free as f64),
            space::human(rate * planned),
            space::human(rate * 60.0),
        );
    }
    if options.duration.is_none() {
        let minutes = (free.saturating_sub(reserve)) as f64 / rate / 60.0;
        if minutes < 60.0 {
            warnings.push(format!(
                "{} free in {} may only last about {minutes:.0} minutes at the highest \
                 likely data rate; the recording stops cleanly if the disk gets full",
                space::human(free as f64),
                folder.display()
            ));
        }
    }

    // Check the disk is fast enough for every file at once.
    if volume.network {
        warnings.push(format!(
            "{} is on a network share ({}); a slow or dropped connection can drop frames \
             or lose the end of the files, so record to a local disk if you can",
            folder.display(),
            volume.file_system
        ));
    }
    let speed_key = SpeedKey::of(&folder);
    let speed = match write_speed(inner, &folder, Some(&options.stop)) {
        Ok(speed) => speed,
        Err(_) if options.stop.load(Ordering::SeqCst) => {
            bail!("the recording was stopped before it started, so nothing was recorded");
        }
        Err(err) => return Err(err),
    };
    if speed < rate {
        // One slow test (the disk was busy) mustn't refuse the next start.
        inner.speeds.lock().remove(&speed_key);
        bail!(
            "{} is too slow for this recording: it took {}/s in a test, but the files may \
             need up to {}/s at their highest likely data rate; if the disk was busy, try \
             again, or record to a faster disk with --folder",
            folder.display(),
            space::human(speed),
            space::human(rate)
        );
    }
    if speed < rate * SPEED_MARGIN {
        warnings.push(format!(
            "{} took {}/s in a test, under {SPEED_MARGIN}× the {}/s these files may need; \
             watch for dropped frames",
            folder.display(),
            space::human(speed),
            space::human(rate)
        ));
    }

    // Stopped while getting ready (sources opening, the disk test): no
    // files yet, so nothing to finish.
    if options.stop.load(Ordering::SeqCst) {
        bail!("the recording was stopped before it started, so nothing was recorded");
    }
    // VideoToolbox places sessions on their first picture. Reserve the shared
    // stream/replay encoder before starting the recording writers, even when
    // the live output will only join later (#68). No output configured: no cost.
    let mut warm_encoders = if platform.prewarms_live_encoders() {
        let warm = if !options.stop.load(Ordering::SeqCst)
            && (setup.stream.is_some() || !setup.recording.replay.is_default())
        {
            let spec =
                crate::replay::encoder_spec(engine, &setup.recording.replay, setup.stream.as_ref());
            match inner.main.encoders.warm(engine, &spec, &options.stop) {
                Ok(subscription) => Some(subscription),
                Err(error) => {
                    // A missing optional H.264 encoder must not prevent an otherwise
                    // valid recording (for example ProRes on a hosted Mac).
                    warnings.push(format!(
                        "could not prepare the live encoder before recording: {error:#}"
                    ));
                    None
                }
            }
        } else {
            None
        };
        // Stream destinations with their own bitrate or size have encoders of
        // their own (#73): place those too, so one starting mid-recording
        // joins a placed session rather than stalling the writers.
        let warm_destinations = if options.stop.load(Ordering::SeqCst) {
            Vec::new()
        } else {
            crate::stream::warm_destinations(engine, setup, &options.stop, &mut warnings)
        };
        let warm_vertical = if options.stop.load(Ordering::SeqCst) {
            Vec::new()
        } else {
            crate::stream::warm_vertical(engine, setup, &options.stop, &mut warnings)
        };
        // Every other canvas's replay may join later too (#68, #84), including
        // with its default settings and no stream. Place each before the
        // writers; a stream of the same format shares that session, not a
        // second encoder.
        let mut warm_canvas_replays = Vec::new();
        for canvas in setup.extra_canvas_ids() {
            if options.stop.load(Ordering::SeqCst) {
                break;
            }
            let result = (|| {
                let spec = crate::replay::canvas_encoder_spec(
                    engine,
                    canvas,
                    &setup.recording.replay,
                    setup.stream_of(canvas),
                )?;
                engine
                    .canvas_encoders(canvas)?
                    .warm_canvas(engine, canvas, &spec, &options.stop)
            })();
            match result {
                Ok(subscription) => warm_canvas_replays.push(subscription),
                Err(error) => warnings.push(format!(
                    "could not prepare the {} replay encoder before recording: {error:#}",
                    canvas_words(canvas)
                )),
            }
        }
        Some((warm, warm_destinations, warm_vertical, warm_canvas_replays))
    } else {
        None
    };
    if options.stop.load(Ordering::SeqCst) {
        bail!("the recording was stopped before it started, so nothing was recorded");
    }
    // Each ISO source's frame clock, with the stage its frames go through
    // set up now if its frames need one: that takes a few frames' time.
    let iso_gpu = IsoGpu::default();
    let ycbcr_only = platform.encoder_frame_format() == crate::EncoderFrameFormat::Ycbcr
        && matches!(iso.encoder.codec, Codec::H264 | Codec::Hevc);
    // Encoders that take BGRA as drawn open for the pixel format a raw ISO
    // source's frames come in, so those sources' first frames decide their
    // stage before the writers open.
    let raw_inputs = platform.encoder_frame_format() == crate::EncoderFrameFormat::Bgra;
    let iso_wait_started = std::time::Instant::now();
    let mut runners: BTreeMap<String, IsoRunner<P>> = BTreeMap::new();
    for plan in plans.iter().filter(|plan| !is_program(plan)) {
        let id = plan.source.as_str();
        if runners.contains_key(id) {
            continue;
        }
        let (width, height, fps) = formats.video[id];
        let mut runner = IsoRunner {
            clock: inner
                .timeline
                .clocks
                .start(format!("iso:{id}"), Duration::from_secs(1) / fps),
            id: id.to_string(),
            slot: slots[id].clone(),
            size: (width, height),
            fps,
            ycbcr_only,
            ten_bit: encoder_is_ten_bit(&plan.spec.video.encoder),
            filters: filtered.contains(&id).then(|| control.filters.clone()),
            epoch: inner.epoch().expect("the engine clock has started"),
            stage: None,
            outputs: Vec::new(),
            test_timeout: isocast_protocol::api::path_env("ISOCAST_SOCKET").is_some()
                && std::env::var("ISOCAST_TEST_ISO_TIMEOUT").as_deref() == Ok(id)
                && setup
                    .source(id)
                    .is_some_and(|s| matches!(s.kind, SourceKind::TestPattern(_))),
        };
        let newest = match raw_inputs && runner.filters.is_none() {
            true => {
                let limit = if setup
                    .source(id)
                    .is_some_and(|s| matches!(s.kind, SourceKind::Browser(_) | SourceKind::Chat(_)))
                {
                    Duration::from_secs(10)
                } else {
                    FIRST_FRAME_TIMEOUT
                };
                let left =
                    (iso_wait_started + limit).saturating_duration_since(std::time::Instant::now());
                match wait_for_first_picture(&runner.slot, left, &options.stop) {
                    Ok((frame, _)) => Some(frame),
                    Err(NoPicture::Stopped) => {
                        bail!(
                            "the recording was stopped before it started, so nothing was recorded"
                        )
                    }
                    Err(NoPicture::SourceStopped(reason)) => {
                        bail!("recording.iso.sources: {id:?} stopped: {reason}")
                    }
                    Err(NoPicture::TimedOut) => bail!(
                        "recording.iso.sources: {id:?} has no input picture yet (waited {} s after \
                         it opened). Check that it shows a picture in a preview, or set its \
                         fps (for example 30) in its source settings.",
                        limit.as_secs()
                    ),
                }
            }
            false => runner.slot.newest(),
        };
        if runner.filters.is_some()
            || newest.is_some_and(|frame| runner.needs_stage(platform, &frame))
        {
            runner.stage(platform, &iso_gpu)?;
        }
        runners.insert(id.to_string(), runner);
    }
    // The sources whose files take their frames as captured (no stage):
    // their writers open for those frames' pixel format. Kept for splits.
    let writer_inputs: WriterInputs<P::Frame> = match raw_inputs {
        true => runners
            .iter()
            .filter(|(_, runner)| runner.stage.is_none())
            .map(|(id, runner)| (id.clone(), runner.slot.clone()))
            .collect(),
        false => WriterInputs::new(),
    };
    // Draw each recorded program before choosing the epoch, so its first
    // draws (a canvas let go while nothing watched it, cold GPU pipelines)
    // don't consume the take's first slots (#150). Software GPU drivers
    // must finish one; elsewhere warming is bounded and the recording
    // starts anyway, its program's skipped head counted as dropped.
    let required = platform.recording_needs_program_frame();
    let warm_started = std::time::Instant::now();
    let warm_until = warm_started + PROGRAM_WARM_TIMEOUT;
    let program_output = |plan: &FilePlan| {
        if plan.source == PROGRAM {
            &inner.main
        } else {
            extra_output(&plan.source).expect("recorded canvas output")
        }
    };
    // Request 10-bit Y'CbCr before warm-up so the 10-bit pool and lazy
    // `ToYCbCr` pipelines are ready before the recording epoch.
    let ycbcr_platform = platform.encoder_frame_format() == crate::EncoderFrameFormat::Ycbcr;
    let mut ten_bit_guard = ClearTenBit(Vec::new());
    let mut switched_ten_bit: Vec<String> = Vec::new();
    // Every program starts drawing at once, so several idle canvases warm
    // together within the one bound rather than one after another.
    for plan in plans.iter().filter(|plan| is_program(plan)) {
        let output = program_output(plan);
        if ycbcr_platform && encoder_is_ten_bit(&plan.spec.video.encoder) {
            if output.ten_bit_recordings.fetch_add(1, Ordering::AcqRel) == 0 {
                switched_ten_bit.push(plan.source.clone());
            }
            ten_bit_guard.0.push(output.ten_bit_recordings.clone());
        }
        output
            .protected_program_wanted
            .fetch_max(plan.spec.video.fps, Ordering::Relaxed);
    }
    for plan in plans.iter().filter(|plan| is_program(plan)) {
        // A picture from the last two ticks shows a program already drawing
        // (a preview or monitor watching): no wait. Ticks publish a frame
        // after they're due, so an idle canvas (or one switching to 10-bit)
        // still has to draw one.
        let since = if switched_ten_bit.contains(&plan.source) {
            platform.now()
        } else {
            platform.now() - Duration::from_secs(2) / plan.spec.video.fps
        };
        let deadline = if required {
            std::time::Instant::now() + FIRST_FRAME_TIMEOUT
        } else {
            warm_until
        };
        loop {
            if options.stop.load(Ordering::SeqCst) {
                bail!("the recording was stopped before it started, so nothing was recorded");
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                if !required {
                    isocast_diagnostics::diagnostic!("warn";
                        "recording: {} drew no picture within {} ms of warming; starting anyway",
                        plan.source,
                        PROGRAM_WARM_TIMEOUT.as_millis()
                    );
                    break;
                }
                bail!(
                    "{}: the program did not finish preparing a picture within {} seconds; no recording files were opened",
                    plan.source,
                    FIRST_FRAME_TIMEOUT.as_secs()
                );
            }
            // Required preparation must keep drawing even when disposable
            // previews are paused. The slot publishes after GPU completion.
            program_output(plan)
                .protected_program_wanted
                .fetch_max(plan.spec.video.fps, Ordering::Relaxed);
            let slot =
                slot_of(inner, &plan.source, plan.spec.video.fps).map_err(anyhow::Error::msg)?;
            if slot
                .wait_from(since, left.min(Duration::from_millis(100)))
                .is_some()
            {
                break;
            }
        }
    }
    if plans.iter().any(|plan| is_program(plan)) {
        isocast_diagnostics::diagnostic!("info";
            "recording: program warm-up took {} ms",
            warm_started.elapsed().as_millis()
        );
    }
    let (writers, admission_notes) = create_writers(platform, plans, &writer_inputs)?;
    if options.stop.load(Ordering::SeqCst) {
        writers.into_iter().for_each(FileWriter::cancel);
        bail!("the recording was stopped before it started, so nothing was recorded");
    }

    // Keep the short epoch -> manifest -> spawn handoff ahead of default-QoS
    // load so writer and ISO threads are running before `START_DELAY` elapses;
    // dropped immediately after spawning so the take loop and finalizing stay
    // at normal priority (and Windows/Linux are unchanged).
    let handoff = platform.recording_handoff();

    // The recording starts on a program frame, at least a moment from now
    // so every file is ready for it.
    let engine_epoch = inner.epoch().expect("the engine clock has started");
    let fps = setup.canvas.fps;
    let after = platform.now() + START_DELAY;
    let epoch = engine_epoch.add_ticks(
        (after.ticks_since(engine_epoch, fps).max(0) + 1) as u64,
        fps,
    );
    let shared = Arc::new(Shared::new(epoch));
    let mut clock =
        super::pause::RecordingClock::new(epoch, plans.iter().map(|plan| plan.spec.video.fps));
    clock.iso_sources.extend(
        plans
            .iter()
            .filter(|p| !is_program(p))
            .map(|p| p.source.clone()),
    );
    clock.recorded_canvases = plans
        .iter()
        .filter_map(|p| super::program_canvas(p))
        .collect();
    let clock = Arc::new(clock);
    if let Some(duration) = options.duration {
        shared.stop_at(shared.epoch + duration);
    }

    // Route the sources to the files.
    let mut receivers = Vec::new();
    let mut routes = Unroute(Vec::new());
    for plan in plans {
        let (tx, rx) = super::tap::recording(plan.audio.len());
        let missed_audio = Arc::new(AtomicU64::new(0));
        let wanted = Arc::new(IsoDemand::default());
        let (fault, faults) = mpsc::channel();
        if plan.source == PROGRAM {
            let key = inner.main.program_video.add(tx.clone(), 0, epoch, None);
            routes.0.push((inner.main.program_video.clone(), key));
        } else if let Some(output) = extra_output(&plan.source) {
            let video = &output.program_video;
            let key = video.add(tx.clone(), 0, epoch, None);
            routes.0.push((video.clone(), key));
        } else if let Some(runner) = runners.get_mut(plan.source.as_str()) {
            runner.outputs.push(IsoOutput {
                tx: tx.clone(),
                fault,
                wanted: wanted.clone(),
                credit: Default::default(),
                admitted: false,
            });
        }
        for (track, id) in plan.audio.iter().enumerate() {
            let reader = if id == PROGRAM {
                Some(&program_output(plan).program_audio.routes)
            } else {
                readers.get(id)
            };
            let Some(reader) = reader else {
                continue;
            };
            // ISO files that record sources' audio filtered get it through
            // a filter stage of their own, apart from the mix's.
            let filter = setup
                .source(id)
                .filter(|source| iso.filtered && source.audio_filters.iter().any(|f| f.enabled))
                .map(|_| {
                    AudioStage::new(
                        id,
                        formats.audio[id] as usize,
                        control.audio_filters.clone(),
                    )
                });
            // Sparse sources legitimately leave timestamp gaps, so count their
            // actual queue losses instead of treating every silent gap as loss.
            let key =
                reader.add_file_audio(tx.clone(), track, epoch, filter, missed_audio.clone(), plan);
            routes.0.push((reader.clone(), key));
        }
        receivers.push((rx, missed_audio, wanted, faults));
    }
    // Frames captured before the recording don't count in its report.
    let mut counted: Vec<(String, Arc<FrameSlot<P::Frame>>)> = plans
        .iter()
        .filter(|p| !is_program(p))
        .map(|p| (p.source.clone(), slots[&p.source].clone()))
        .collect();
    if program.enabled {
        counted.push((PROGRAM.to_string(), inner.main.program.clone()));
    }
    for (canvas, output, _) in &extras_recorded {
        counted.push((canvas.program().to_string(), output.program.clone()));
    }
    let snapshot_captured = || -> BTreeMap<String, u64> {
        let mut snap: BTreeMap<String, u64> = counted
            .iter()
            .map(|(source, slot)| (source.clone(), slot.captured.load(Ordering::Relaxed)))
            .collect();
        for source in &setup.sources {
            if matches!(source.kind, SourceKind::Camera(_))
                && !snap.contains_key(&source.id)
                && let Some(slot) = slots.get(&source.id)
            {
                snap.insert(source.id.clone(), slot.captured.load(Ordering::Relaxed));
            }
        }
        snap
    };
    let initial_captured = snapshot_captured();
    let captured_before: Vec<u64> = counted
        .iter()
        .map(|(source, _)| initial_captured[source])
        .collect();

    // Before the start is announced, so a split asked for as soon as it
    // is goes to this recording.
    control.begin_recording(epoch, clock.clone());
    for extra in &extra_controls {
        extra.begin_recording(epoch, clock.clone());
    }
    if let Some(duration) = options.duration {
        control.end_recording(epoch + duration);
        for extra in &extra_controls {
            extra.end_recording(epoch + duration);
        }
    }
    // However the recording ends, a split asked for meanwhile is answered.
    let _finish = FinishRecording(control);
    let _extra_finish: Vec<FinishRecording> = extra_controls
        .iter()
        .map(|extra| FinishRecording(extra))
        .collect();
    let started_at = Local::now() + epoch.saturating_since(platform.now());
    let mut first_take = Take::begin(first, epoch, started_at);
    first_take.captured_start = initial_captured;
    let mut takes = vec![first_take];
    // Audio sources that stopped so far (see `Inner::audio_stops`).
    let stops = || inner.audio_stops.lock().clone().unwrap_or_default();
    let write = |take: &Take, status, errors: &[String]| {
        write_manifest(
            &take.manifest_path,
            &take_manifest(
                platform,
                setup,
                take,
                status,
                errors,
                &stops(),
                Some(control),
                canvas_controls,
                &formats.cameras,
            ),
        )
    };
    if let Err(err) = write(&takes[0], SessionStatus::Recording, &[]) {
        writers.into_iter().for_each(FileWriter::cancel);
        return Err(err);
    }

    let (done_tx, done_rx) = mpsc::channel::<Done>();
    // Takes reported to `on_take` so far, and those before that cursor
    // passed over because their metadata failed (the end tries them again).
    let mut reported = 0;
    let mut withheld = Vec::new();
    let mut disk_full = None;
    let mut errors = thread::scope(|scope| {
        let shared = &shared;
        let warn = |message: String| {
            let mut errors = inner.worker_errors.lock();
            if !errors.contains(&message) {
                errors.push(message.clone());
            }
            drop(errors);
            inner.event(EngineEvent::Warning(message));
        };
        // Told, but nothing is wrong with what is recorded.
        let tell = |message: String| {
            isocast_diagnostics::diagnostic!("warn"; "recording: {message}");
            inner.event(EngineEvent::Warning(message));
        };
        let mut split_senders = Vec::new();
        // Each file's demand for every picture, which a split sets before
        // its writer thread can receive it (see `IsoDemand`).
        let mut demands = Vec::new();
        let writer_threads: Vec<_> = writers
            .into_iter()
            .zip(receivers)
            .zip(takes[0].plans.clone())
            .enumerate()
            .map(|(index, ((writer, inputs), plan))| {
                let (packets, missed, wanted, faults) = inputs;
                let (split_tx, split_rx) = split_channel();
                split_senders.push(split_tx);
                demands.push(wanted.clone());
                let done = done_tx.clone();
                let clock = clock.clone();
                // Program writers have producers too. If either compositor
                // stops, its audio must not keep a dead video writer taking
                // split handoffs whose first frame can never arrive.
                let source = match plan.source.as_str() {
                    PROGRAM => Some(inner.main.program.clone()),
                    id if extra_output(id).is_some() => {
                        extra_output(id).map(|output| output.program.clone())
                    }
                    id => slots.get(id).cloned(),
                };
                scope.spawn(move || {
                    platform.real_time_thread();
                    write_files(
                        writer,
                        plan,
                        index,
                        packets,
                        split_rx,
                        done,
                        shared,
                        clock,
                        missed,
                        source,
                        wanted,
                        || platform.now(),
                        faults,
                        warn,
                        tell,
                    )
                })
            })
            .collect();
        drop(done_tx);
        let iso_gpu = &iso_gpu;
        let recovery = &clock.recovery;
        let iso_clock = &*clock;
        let iso_threads: Vec<_> = runners
            .into_values()
            .map(|runner| {
                scope.spawn(move || run_iso(platform, runner, iso_gpu, shared, iso_clock))
            })
            .collect();
        drop(handoff);
        if let Some(on_start) = options.on_start {
            let paths: Vec<PathBuf> = takes[0].plans.iter().map(|p| p.spec.path.clone()).collect();
            on_start(&paths, &takes[0].manifest_path, &admission_notes);
        }

        let mut all_started = false;
        let mut handover = false;
        let mut audio_stops_seen = inner.audio_stop_changes.load(Ordering::SeqCst);
        let mut video_changes_seen = 0;
        // A pause's commit barrier under way: its take index, generation, cut and deadline.
        let mut pending_commit: Option<(usize, u64, Time, Time)> = None;
        // The last open-pause cut whose barrier started, so later non-pause
        // edits while paused do not re-arm it.
        let mut last_committed_pause: Option<Time> = None;
        let mut pause_drain_until: i64 = 0;
        // Set only when actively stopping (never by `options.duration`), so
        // timed recordings still wait for a pause's commit barrier.
        let stopping = AtomicBool::new(false);
        let mut pointer_log = PointerLog::default();
        // Files put back after someone deleted them, by take.
        let mut put_back = (0, 0);
        let note_pointer = |written: Result<bool>| match written {
            Ok(false) => {}
            Ok(true) => control.note_changed(),
            Err(error) => warn(format!("{error:#}; the recording goes on without it")),
        };
        let disk_probe = DiskProbe::start(platform, &folder);
        let mut disk_meter = DiskMeter::default();
        let mut losses = 0;
        let mut next_status = platform.now() + STATUS_INTERVAL;
        let mut output_activity = (1, 0);
        let mut next_space_check = platform.now();
        let mut gpu_error = None;
        type Replacement = JoinHandle<(Box<dyn crate::RecordingActivity>, Result<()>)>;
        let mut replacing: Option<Replacement> = None;
        let mut waiting_layers = Vec::<(String, Arc<FrameSlot<P::Frame>>)>::new();
        let coordinator = isocast_diagnostics::contain("recording coordinator", || {
            loop {
                let now = platform.now();
                if !options.stop.load(Ordering::Acquire)
                    && now < shared.end()
                    && (recording_activity.is_some() || replacing.is_some())
                {
                    let recover = (|| -> Result<()> {
                        if let Some(job) = &replacing {
                            if !job.is_finished() {
                                return Ok(());
                            }
                            let (activity, result) =
                                replacing.take().unwrap().join().map_err(|_| {
                                    anyhow::anyhow!("GPU replacement worker panicked")
                                })?;
                            recording_activity = Some(activity);
                            result?;
                            // The reconciler, not the take/disk clock, opens compositors.
                            *inner.wanted.lock() = true;
                            inner.wake.notify_all();
                        }
                        let activity = recording_activity.as_mut().expect("not replacing");
                        #[cfg(debug_assertions)]
                        activity.inject_test_loss()?;
                        if !activity.enabled() {
                            return Ok(());
                        }
                        let Some(generation) = activity.removed()? else {
                            waiting_layers.retain(|(id, slot)| {
                                if let Some((frame, at)) = slot.newest_timed()
                                    && P::retain_frame(&frame, crate::FrameUse::Recording).is_some()
                                {
                                    recovery.observe_reopened_source(id, at);
                                    return false;
                                }
                                true
                            });
                            return Ok(());
                        };
                        waiting_layers.clear();
                        let reason = format!("Windows GPU generation {generation} removed");
                        {
                            let state = inner.state.read();
                            for (id, live) in &state.sources {
                                if let Some(video) = &live.video {
                                    recovery.interrupted(
                                        (VideoRecoveryScope::Source, id),
                                        video.fps,
                                        now,
                                        now,
                                        VideoFaultKind::DeviceLost,
                                        &reason,
                                    );
                                    waiting_layers.push((id.clone(), video.slot.clone()));
                                }
                            }
                        }
                        anyhow::ensure!(
                            !handover,
                            "Windows GPU removed during a take split; finalizing"
                        );
                        let old = inner.clone();
                        let warm = warm_encoders.take();
                        let release = Box::new(move || {
                            drop(warm);
                            let (main, extras) = {
                                let mut state = old.state.lock();
                                (
                                    state.compositor.take(),
                                    std::mem::take(&mut state.extra_compositors),
                                )
                            };
                            for run in main.into_iter().chain(extras.into_values()) {
                                stop_compositor(run);
                            }
                            old.scene_feeds.clear_gpu_slots();
                            for e in old.extras.iter() {
                                e.scene_feeds.clear_gpu_slots();
                            }
                            for out in std::iter::once(&old.main)
                                .chain(old.extras.iter().map(|e| &e.output))
                            {
                                out.program.clear();
                                out.program_rgb.clear();
                                out.preview.clear();
                                out.preview_rgb.clear();
                            }
                            let state = old.state.read();
                            for video in state.sources.values().filter_map(|s| s.video.as_ref()) {
                                video.slot.clear();
                            }
                        });
                        let (gate, stop, end, platform) = (
                            options.check_recording_only.clone(),
                            options.stop.clone(),
                            shared.clone(),
                            platform.clone(),
                        );
                        let mut activity = recording_activity.take().unwrap();
                        replacing = Some(
                            thread::Builder::new()
                                .name("recording GPU replacement".into())
                                .spawn(move || {
                                    let stopped = || {
                                        stop.load(Ordering::Acquire) || platform.now() >= end.end()
                                    };
                                    let result = activity.replace(&*gate, &stopped, release);
                                    (activity, result)
                                })?,
                        );
                        Ok(())
                    })();
                    if let Err(err) = recover {
                        gpu_error = Some(format!("recording GPU loss: {err:#}"));
                        stopping.store(true, Ordering::Release);
                        shared.stop_at(platform.now().max(shared.epoch));
                        break;
                    }
                }
                if inner.emergency.load(Ordering::SeqCst)
                    || inner.state.is_broken()
                    || inner.main.scenes.broken()
                {
                    stopping.store(true, Ordering::Release);
                    shared.stop_at(platform.now().max(shared.epoch));
                    break;
                }
                // Stop cleanly, finishing every file, before the disk is full.
                if now >= next_space_check {
                    next_space_check = now + SPACE_CHECK_INTERVAL;
                    // A folder that was moved leaves its files on the disk;
                    // never cross a mount boundary onto a different volume.
                    let volume = folder.ancestors().find_map(|f| {
                        if !f.exists() {
                            return None;
                        }
                        let same_device = match initial_dev {
                            Some(dev) => space::device(f) == Some(dev),
                            None => f == folder,
                        };
                        same_device.then(|| platform.volume(f).ok()).flatten()
                    });
                    if let Some(free) = volume.map(|v| v.free_bytes)
                        && free < stop_below
                        && disk_full.is_none()
                    {
                        disk_full = Some(free);
                        stopping.store(true, Ordering::Release);
                        shared.stop_at(platform.now().max(shared.epoch));
                    }
                }
                note_pointer(pointer_log.poll(
                    now,
                    control.zooms(),
                    control.cover(),
                    &mut takes,
                    &clock,
                ));
                // The files' writers put them back; the rest of what the folder
                // held follows.
                let current = takes.last_mut().expect("a take");
                let back = current.plans.iter().map(|plan| plan.back.lock().0).sum();
                if put_back != (current.epoch.as_nanos(), back) && back > 0 {
                    #[cfg(not(windows))]
                    {
                        let mut guard = folder_lock.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.as_ref().is_none_or(FolderLock::is_unlinked)
                            && let Some(reopened) = FolderLock::reopen(&folder)
                        {
                            *guard = Some(reopened);
                        }
                    }
                    if let Some(file) = &project
                        && let Err(error) = isocast_protocol::project::restore(&folder, file)
                    {
                        tell(format!("{error:#}; the recording goes on without it"));
                    }
                    if let Err(error) = pointer_log.put_back(current) {
                        tell(format!("{error:#}; the recording goes on without it"));
                    }
                    if let Err(error) = write(current, SessionStatus::Recording, &[]) {
                        tell(format!("{error:#}; the recording goes on without it"));
                    }
                }
                put_back = (current.epoch.as_nanos(), back);
                let current_idx = takes.len() - 1;
                let current = &takes[current_idx];
                let activity = (
                    takes.len(),
                    current
                        .plans
                        .iter()
                        .filter(|plan| plan.output_active.load(Ordering::Acquire) == 1)
                        .count(),
                );
                if let Some(on_status) = options.on_status
                    && (now >= next_status || (activity.1 > 0 && activity != output_activity))
                {
                    next_status = now + STATUS_INTERVAL;
                    output_activity = activity;
                    // The loudest of each source since the last status.
                    let levels = std::mem::take(&mut *inner.loudest.lock())
                        .into_iter()
                        .map(|(source, (peak_db, rms_db))| AudioLevel {
                            source,
                            peak_db,
                            rms_db,
                            channels: None,
                        })
                        .collect();
                    let mut status = live_status(&current.plans, levels, shared, now, &clock);
                    let monitor = inner.monitor.lock().clone();
                    status.monitor = monitor.status();
                    status.handover = control.handover(now);
                    // While frames or audio are being lost, see whether the
                    // disk is why.
                    let lost = status
                        .files
                        .iter()
                        .map(|f| f.dropped_frames + f.audio_dropouts)
                        .sum();
                    if lost > losses {
                        disk_probe.want();
                    }
                    losses = lost;
                    status.disk = Some(disk_meter.sample(&current.plans, &disk_probe, now));
                    on_status(&status);
                }
                // Markers and scene switches go into the manifest right away.
                // A pause of crash-safe files first has every file commit what
                // it holds up to the cut, so its checkpoint states a fact:
                // the saved timeline up to which every file is on disk.
                let checkpoint = |take: &Take,
                                  save_generation: Option<u64>,
                                  errors: &[String],
                                  durable: bool| {
                    let result = if durable {
                        write_manifest_durable(
                            &take.manifest_path,
                            &take_manifest(
                                platform,
                                setup,
                                take,
                                SessionStatus::Recording,
                                errors,
                                &stops(),
                                Some(control),
                                canvas_controls,
                                &formats.cameras,
                            ),
                        )
                    } else {
                        write(take, SessionStatus::Recording, errors)
                    };
                    let mut state = control.state.lock();
                    state.manifest_error = result.err().map(|e| format!("{e:#}"));
                    if state.manifest_error.is_none()
                        && let Some(generation) = save_generation
                    {
                        // A durable pause can finish after a newer Resume
                        // checkpoint. Do not make that caller wait for a
                        // second save of a cut already in the manifest.
                        state.saved_pause_generation = state.saved_pause_generation.max(generation);
                    }
                };
                if let Some(generation) = control.take_changed() {
                    // A newer pause supersedes an earlier pause's unfinished commit
                    // barrier so its files still commit and clear pressure; non-pause
                    // metadata updates share the same generation and do not reset or
                    // re-arm it.
                    let barrier = clock.open_pause().filter(|&at| {
                        last_committed_pause != Some(at)
                            && pending_commit.is_none_or(|(_, pending, ..)| pending < generation)
                            && current
                                .plans
                                .iter()
                                .any(|p| p.crash_safe.load(Ordering::Acquire))
                    });
                    match barrier {
                        Some(at) => {
                            for plan in &current.plans {
                                if plan.crash_safe.load(Ordering::Acquire) {
                                    plan.commit_at.store(at.as_nanos(), Ordering::Relaxed);
                                    plan.commit_requested.store(generation, Ordering::Release);
                                }
                            }
                            let drain = at.as_nanos();
                            if drain > 0 {
                                control.mix_drain_until.fetch_max(drain, Ordering::Release);
                                control.wake_mixers();
                                pause_drain_until = drain;
                            }
                            last_committed_pause = Some(at);
                            pending_commit =
                                Some((current_idx, generation, at, now + COMMIT_TIMEOUT));
                        }
                        None => {
                            // Keep `saved_pause_generation` behind an active
                            // pause barrier for the same (or newer) generation;
                            // a newer Resume (`generation > pending`) advances.
                            let save = pending_commit
                                .is_none_or(|(_, pending, ..)| pending < generation)
                                .then_some(generation);
                            checkpoint(current, save, &[], false);
                        }
                    }
                }
                if let Some((take_idx, generation, at, deadline)) = pending_commit {
                    let target = &takes[take_idx];
                    let mut resolved = false;
                    if target.finalized {
                        let mut state = control.state.lock();
                        if state
                            .pause_outcome
                            .as_ref()
                            .is_none_or(|(g, ..)| *g <= generation)
                        {
                            state.pause_outcome = Some((generation, None, Vec::new()));
                        }
                        if state.manifest_error.is_none() {
                            state.saved_pause_generation =
                                state.saved_pause_generation.max(generation);
                        }
                        resolved = true;
                    } else {
                        let committed: Vec<(usize, &Arc<FilePlan>)> = target
                            .plans
                            .iter()
                            .enumerate()
                            .filter(|(_, p)| p.crash_safe.load(Ordering::Acquire))
                            .collect();
                        let answered = |i: usize, p: &FilePlan| {
                            p.commit_done.load(Ordering::Acquire) >= generation
                                || p.stopped.get().is_some()
                                || target.results[i].is_some()
                        };
                        // Wait on healthy files even if a sibling ISO stopped;
                        // a stopped file still withholds `recoverable` and
                        // reports its error.
                        let all_done = committed.iter().all(|(i, p)| answered(*i, p));
                        let mut errors: Vec<String> = committed
                            .iter()
                            .filter_map(|(_, p)| p.stopped.get().cloned())
                            .collect();
                        let ending = stopping.load(Ordering::Acquire)
                            || options.stop.load(Ordering::Acquire)
                            || now >= shared.end();
                        if all_done || now >= deadline || ending {
                            if !all_done {
                                for &(i, plan) in &committed {
                                    if answered(i, plan) {
                                        continue;
                                    }
                                    errors.push(if now < deadline {
                                        format!(
                                            "{}: the recording began stopping before it confirmed \
                                             its commit at the pause; nothing durable is promised \
                                             for it at this pause",
                                            plan.spec.path.display()
                                        )
                                    } else {
                                        format!(
                                            "{}: did not confirm its commit within {} s of the \
                                             pause; nothing durable is promised for it at this \
                                             pause",
                                            plan.spec.path.display(),
                                            COMMIT_TIMEOUT.as_secs()
                                        )
                                    });
                                }
                            }
                            let all_committed = committed.len() == target.plans.len()
                                && errors.is_empty()
                                && committed.iter().all(|(_, p)| {
                                    p.commit_done.load(Ordering::Acquire) >= generation
                                });
                            let recoverable = if all_committed {
                                let cuts = clock.state.read();
                                committed
                                    .iter()
                                    .map(|(_, p)| p.recoverable(target.epoch, &cuts))
                                    .try_fold(f64::INFINITY, |min, r| r.map(|r| min.min(r)))
                                    .filter(|r| r.is_finite())
                            } else {
                                None
                            };
                            clock.set_recoverable(at, recoverable);
                            {
                                let mut state = control.state.lock();
                                if state
                                    .pause_outcome
                                    .as_ref()
                                    .is_none_or(|(g, ..)| *g <= generation)
                                {
                                    state.pause_outcome =
                                        Some((generation, recoverable, errors.clone()));
                                }
                            }
                            checkpoint(target, Some(generation), &errors, true);
                            resolved = true;
                        }
                    }
                    if resolved {
                        let drain = std::mem::take(&mut pause_drain_until);
                        if drain != 0 {
                            let _ = control.mix_drain_until.compare_exchange(
                                drain,
                                0,
                                Ordering::AcqRel,
                                Ordering::Relaxed,
                            );
                        }
                        pending_commit = None;
                    }
                }
                if !all_started && current.files_ready(None) {
                    all_started = true;
                    // Best effort: the final manifest is written at the end.
                    let _ = write(current, SessionStatus::Recording, &[]);
                }
                // An audio source stopped (or came back), or a video owner
                // changed recovery state: say so in the
                // manifest at once, so a crash keeps it.
                let changes = inner.audio_stop_changes.load(Ordering::SeqCst);
                let video_changes = recovery.revision();
                if changes != audio_stops_seen || video_changes != video_changes_seen {
                    let commits = std::mem::take(&mut *recovery.part_commits.lock());
                    for (number, reply) in commits {
                        let result = takes
                            .get(number as usize - 1)
                            .filter(|take| !take.finalized)
                            .ok_or_else(|| anyhow::anyhow!("rollover take no longer exists"))
                            .and_then(|take| {
                                write_manifest_durable(
                                    &take.manifest_path,
                                    &take_manifest(
                                        platform,
                                        setup,
                                        take,
                                        SessionStatus::Recording,
                                        &[],
                                        &stops(),
                                        Some(control),
                                        canvas_controls,
                                        &formats.cameras,
                                    ),
                                )
                            });
                        let result = result.map_err(|error| {
                            format!("could not publish rollover intent: {error:#}")
                        });
                        #[cfg(all(windows, debug_assertions))]
                        if isocast_diagnostics::developer()
                            && std::env::var_os("ISOCAST_TEST_PART_ACK_DELAY").is_some()
                            && std::env::var_os("ISOCAST_TEST_RECOVERY_SUITE").is_some()
                        {
                            // Delay only delivery of the actual checkpoint result, never
                            // the coordinator (which clocks sibling outputs) or PCM worker.
                            std::thread::spawn(move || {
                                std::thread::sleep(Duration::from_secs(2));
                                let _ = reply.send(result);
                            });
                            continue;
                        }
                        let _ = reply.send(result);
                    }
                    audio_stops_seen = changes;
                    video_changes_seen = video_changes;
                    let _ = write(current, SessionStatus::Recording, &[]);
                }
                // A stop asked for comes before a split asked for at the same
                // time: the split is then refused, rather than announcing a take
                // the stop ends before it begins.
                if options.stop.load(Ordering::SeqCst) {
                    stopping.store(true, Ordering::Release);
                    shared.stop_at(platform.now().max(current.epoch + MIN_TAKE));
                }
                // A split: the next take's files start at a moment on every
                // file's frame grid (the next whole second on the recording's
                // clock), at least a second after the current take's start.
                if let Some(reply) = control.take_split() {
                    let number = takes.len() as u32 + 1;
                    let next = plan_take(setup, &formats, &folder, number)
                        .and_then(|plan| {
                            Ok((create_writers(platform, &plan.plans, &writer_inputs)?, plan))
                        })
                        .map_err(|err| SplitRefused {
                            ending: false,
                            busy: false,
                            message: format!("split refused; the current take continues: {err:#}"),
                        })
                        .and_then(|((writers, admission_notes), plan)| {
                            // Timed once the files exist, so none of them misses
                            // the start.
                            let now = platform.now();
                            let current = takes.last().expect("a take");
                            let at = split_time(shared.epoch, current.epoch, now);
                            if options.stop.load(Ordering::SeqCst) || at + MIN_TAKE > shared.end() {
                                writers.into_iter().for_each(FileWriter::cancel);
                                return Err(SplitRefused {
                                    ending: true,
                                    busy: false,
                                    message:
                                        "the recording ends before a new take could be recorded"
                                            .into(),
                                });
                            }
                            Ok((plan, writers, at, now, admission_notes))
                        });
                    match next {
                        Ok((plan, writers, at, now, admission_notes)) => {
                            let mut files = Vec::new();
                            let manifest = plan.manifest_path.clone();
                            let index = takes.len();
                            let mut gone = Vec::new();
                            let mut notes = admission_notes;
                            let current = takes.last().expect("a take");
                            for (i, (((split, demand), writer), file)) in split_senders
                                .iter()
                                .zip(&demands)
                                .zip(writers)
                                .zip(plan.plans.clone())
                                .enumerate()
                            {
                                let path = file.spec.path.clone();
                                // Before the writer thread can take the split:
                                // however far behind it is, admission hands
                                // over every picture from `at` on.
                                file.epoch.store(at.as_nanos(), Ordering::SeqCst);
                                demand.split_sent(at);
                                let sent = split.send(Split {
                                    at,
                                    take: index,
                                    writer,
                                    plan: file,
                                });
                                // That file's writer thread has stopped (its
                                // writer failed), so this take can't have it.
                                if let Err(mpsc::SendError(split)) = sent {
                                    demand.split_settled(at);
                                    split.writer.cancel();
                                    gone.push(i);
                                } else {
                                    // Its source has given this take no frame
                                    // a second in: its file is only written if
                                    // one arrives (otherwise the manifest lists
                                    // it as delivering none).
                                    if current.plans[i].start.load(Ordering::SeqCst) == i64::MIN
                                        && current.results[i].is_none()
                                        && now >= current.epoch + STALL_AFTER
                                    {
                                        notes.push(format!(
                                            "{}: source {:?} has delivered no frames since the \
                                             current take began; this file is written only if \
                                             it delivers one",
                                            path.display(),
                                            current.plans[i].source
                                        ));
                                    }
                                    files.push(path);
                                }
                            }
                            if files.is_empty() {
                                control.state.lock().splitting = false;
                                let _ = reply.send(Err(SplitRefused {
                                    ending: true,
                                    busy: false,
                                    message:
                                        "the recording's writers stopped before it could split"
                                            .into(),
                                }));
                                continue;
                            }
                            let started_at = Local::now() + at.saturating_since(now);
                            let snap = snapshot_captured();
                            let prev = takes.last_mut().expect("a take");
                            prev.end = Some(at);
                            prev.freeze_captures(&snap);
                            let mut take = Take::begin(plan, at, started_at);
                            take.captured_start = snap;
                            for i in gone {
                                let message = format!(
                                    "{}: not recorded, because this source's file stopped in the \
                                     previous take",
                                    take.plans[i].spec.path.display()
                                );
                                let _ = take.plans[i].stopped.set(message.clone());
                                take.results[i] = Some(Err(anyhow::anyhow!("{message}")));
                            }
                            takes.push(take);
                            control.begin_take(at);
                            if let Some(on_split) = options.on_split {
                                on_split(number, at, &manifest);
                            }
                            handover = true;
                            let _ =
                                write(takes.last().expect("a take"), SessionStatus::Recording, &[]);
                            all_started = false;
                            let _ = reply.send(Ok(SplitTake {
                                take: number,
                                files,
                                manifest,
                                begins_at: started_at,
                                begins_in: at.saturating_since(now),
                                notes,
                            }));
                        }
                        Err(refused) => {
                            control.state.lock().splitting = false;
                            let _ = reply.send(Err(refused));
                        }
                    }
                }
                // A failed ISO can finish while its take is still open.
                // Publish its real playable length without waiting for a cut.
                let earlier = takes.len() - 1;
                let mut update_current = false;
                for done in done_rx.try_iter() {
                    if let Err(err) = &done.result {
                        update_current |= done.take == earlier;
                        let _ = takes[done.take].plans[done.index]
                            .stopped
                            .set(format!("{err:#}"));
                    }
                    takes[done.take].results[done.index] = Some(done.result);
                }
                if update_current {
                    let _ = write(&takes[earlier], SessionStatus::Recording, &[]);
                }
                for take in &mut takes[..earlier] {
                    if !take.finalized
                        && take.metadata_error.is_none()
                        && take.results.iter().all(Option::is_some)
                    {
                        // A blocked publication costs this thread one attempt
                        // a second per take (rebuilding the manifest, then
                        // REPLACE_BACKOFF's ~310 ms of synchronous retries
                        // per inspection/rename), never a retry every tick.
                        #[cfg(windows)]
                        if take
                            .metadata_retry_at
                            .is_some_and(|at| std::time::Instant::now() < at)
                        {
                            continue;
                        }
                        let mut errors = take.errors();
                        program_errors(inner, &take.plans, &mut errors);
                        let stops = stops();
                        if take.captured.is_empty() && !take.captured_start.is_empty() {
                            take.freeze_captures(&snapshot_captured());
                        }
                        take.audio_errors = audio_stop_errors(setup, take, &stops, Some(control));
                        errors.extend(take.audio_errors.iter().cloned());
                        let manifest = take_manifest(
                            platform,
                            setup,
                            take,
                            take.status(&errors),
                            &errors,
                            &stops,
                            Some(control),
                            canvas_controls,
                            &formats.cameras,
                        );
                        match publish_final(&take.manifest_path, &manifest) {
                            Ok(()) => {
                                take.finalized = true;
                                #[cfg(windows)]
                                control.metadata_result(&take.manifest_path, None);
                            }
                            Err(error) => {
                                #[cfg(windows)]
                                if isocast_mux::file::metadata_blocked(&error) {
                                    control.metadata_result(&take.manifest_path, Some(&error));
                                    take.metadata_retry_at =
                                        Some(std::time::Instant::now() + Duration::from_secs(1));
                                } else {
                                    control.metadata_result(&take.manifest_path, None);
                                    take.metadata_error = Some(format!("{error:#}"));
                                }
                                #[cfg(not(windows))]
                                {
                                    take.metadata_error = Some(format!("{error:#}"));
                                }
                                if take.metadata_error.is_some() {
                                    isocast_diagnostics::diagnostic!("warn"; "could not finish take metadata: {error:#}");
                                }
                            }
                        }
                        take.manifest = Some(manifest);
                    }
                }
                // Keep at most one handover in flight. A scheduled take isn't
                // recording yet, and its predecessor still owns native encoder
                // sessions until finalization. Accepting more splits here used
                // to queue future takes faster than time could reach them.
                // A failed source or stalled finalizer must not disable
                // Split/Pause forever. After this take's minimum length its
                // start is in the past, so releasing cannot queue future
                // starts faster than the recording clock reaches them.
                let current = &takes[earlier];
                if handover
                    && now >= current.epoch
                    && (now >= current.epoch + MIN_TAKE
                        || ((all_started || current.files_ready(takes[..earlier].last()))
                            && takes[..earlier].iter().all(|take| take.finalized)))
                {
                    control.state.lock().splitting = false;
                    handover = false;
                }
                // Finished takes, in order. One whose split comes after the
                // recording's end isn't: the end rewrites it.
                let ended_by = shared.end();
                report_finished(
                    |i| {
                        let take = &takes[i];
                        take.end
                            .is_some_and(|end| end <= ended_by)
                            .then(|| Publication::of(take))
                    },
                    earlier,
                    &mut reported,
                    &mut withheld,
                    |i| {
                        let take = &takes[i];
                        if let (Some(on_take), Some(manifest)) = (options.on_take, &take.manifest) {
                            on_take(i as u32 + 1, &take.manifest_path, manifest);
                        }
                    },
                );
                // Stop when asked (even just after a split's reply, every
                // announced file gets a moment; checked again here for one
                // asked for since the split above), or when every file has
                // stopped (for example because the disk is full).
                let observed_stop = options.stop.load(Ordering::SeqCst);
                if observed_stop {
                    let current = takes.last().expect("a take");
                    stopping.store(true, Ordering::Release);
                    shared.stop_at(platform.now().max(current.epoch + MIN_TAKE));
                }
                if writer_threads
                    .iter()
                    .zip(&takes.last().expect("a take").plans)
                    .all(|(t, p)| {
                        t.is_finished()
                            || (p.stopped.get().is_some() && !p.stalled.load(Ordering::Relaxed))
                    })
                {
                    stopping.store(true, Ordering::Release);
                    shared.stop_at(platform.now().max(shared.epoch));
                }
                // Markers and switches after the end are refused from now on
                // (the files take a moment longer to finish).
                let end = shared.end();
                if end != Time::MAX {
                    control.end_recording(end);
                    for extra in &extra_controls {
                        extra.end_recording(end);
                    }
                }
                if platform.now() >= end {
                    break;
                }
                #[cfg(windows)]
                control.wait_recording(&options.stop, observed_stop);
                #[cfg(not(windows))]
                thread::sleep(Duration::from_millis(10));
            }
        });
        if coordinator.is_err() {
            shared.stop_at(platform.now().max(shared.epoch));
        }
        // Up to its last frame.
        note_pointer(pointer_log.write(
            shared.end(),
            control.zooms(),
            control.cover(),
            &mut takes,
            &clock,
        ));
        // No take begins from here on: a split asked for is refused at once.
        clock.recovery.stop_at(shared.end());
        control.finish_recording();

        // Only Stop drains the live mix early, and only through the last
        // frame boundary a file needs. Include the active take when a split
        // is pending (the newest take may never have received a frame).
        if let Some(until) = takes
            .iter()
            .flat_map(|take| &take.plans)
            .filter(|plan| plan.audio.iter().any(|source| source == PROGRAM))
            .filter_map(|plan| {
                let start = plan.start.load(Ordering::SeqCst);
                (start != i64::MIN)
                    .then(|| file_end(Time::from_nanos(start), shared.end(), plan.spec.video.fps))
            })
            .max()
        {
            control
                .mix_drain_until
                .store(until.as_nanos(), Ordering::Release);
            control.wake_mixers();
        }
        // Files finish themselves once their last frame and audio arrive.
        // Keep the full capture/mixer allowance for missing or late inputs,
        // but don't impose it on files that have already drained and closed.
        let deadline = shared.end() + MIX_DELAY.max(AUDIO_TAIL) + Duration::from_millis(100);
        while writer_threads.iter().any(|t| !t.is_finished()) && platform.now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        drop(std::mem::replace(&mut routes, Unroute(Vec::new())));
        drop(std::mem::replace(
            &mut ten_bit_guard,
            ClearTenBit(Vec::new()),
        ));
        let mut errors = coordinator.err().into_iter().collect::<Vec<_>>();
        errors.extend(gpu_error);
        if inner.emergency.load(Ordering::SeqCst)
            || inner.state.is_broken()
            || inner.main.scenes.broken()
        {
            errors.push(
                "recording interrupted: broken shared state; writers finalized by emergency stop"
                    .into(),
            );
        }
        for thread in iso_threads {
            match thread.join() {
                Ok(Ok(())) => {}
                Ok(Err(err)) => errors.push(format!("{err:#}")),
                Err(_) => errors.push("ISO clock panicked; remaining writers finalized".into()),
            }
        }
        for thread in writer_threads {
            if thread.join().is_err() {
                errors.push("writer panicked while finalizing; inspect recovered fragments".into());
            }
        }
        // Writers run a final `keep(true)` while finishing, after the
        // coordinator loop exits: restore the project file, pointer log and
        // folder lock if anything was deleted just before stop.
        let current = takes.last_mut().expect("a take");
        let back: u32 = current.plans.iter().map(|plan| plan.back.lock().0).sum();
        if put_back != (current.epoch.as_nanos(), back) && back > 0 {
            #[cfg(not(windows))]
            {
                let mut guard = folder_lock.lock().unwrap_or_else(|e| e.into_inner());
                if guard.as_ref().is_none_or(FolderLock::is_unlinked)
                    && let Some(reopened) = FolderLock::reopen(&folder)
                {
                    *guard = Some(reopened);
                }
            }
            if let Some(file) = &project
                && let Err(error) = isocast_protocol::project::restore(&folder, file)
            {
                tell(format!("{error:#}; the recording goes on without it"));
            }
            if let Err(error) = pointer_log.put_back(current) {
                tell(format!("{error:#}; the recording goes on without it"));
            }
        }
        control.mix_drain_until.store(0, Ordering::Release);
        errors
    });

    for done in done_rx.try_iter() {
        takes[done.take].results[done.index] = Some(done.result);
    }
    let end = shared.end();
    // A take the recording ended before it began left no files; the take
    // before it ran to the end.
    while takes.len() > 1 && takes.last().expect("a take").epoch >= end {
        let take = takes.pop().expect("a take");
        let _ = std::fs::remove_file(&take.manifest_path);
    }
    let final_captured = snapshot_captured();
    let tail = takes.last_mut().expect("a take");
    tail.end = Some(end);
    tail.captured.clear();
    tail.freeze_captures(&final_captured);
    let last = takes.len() - 1;
    let mut files = Vec::new();
    let mut manifests = Vec::new();
    let mut file_errors = Vec::new();
    let stops = stops();
    for (i, take) in takes.iter_mut().enumerate() {
        let mut take_errors = take.errors();
        if !take.finalized {
            program_errors(inner, &take.plans, &mut take_errors);
        }
        let audio_errors = audio_stop_errors(setup, take, &stops, Some(control));
        take_errors.extend(audio_errors.iter().cloned());
        file_errors.extend(take_errors.iter().cloned());
        if i == last {
            if let Some(free) = disk_full {
                let outcome = if file_errors.is_empty() && errors.is_empty() {
                    "the files were finished and are playable"
                } else {
                    "some files reported errors while finishing; check the errors listed here"
                };
                errors.push(format!(
                    "stopped early because only {} was left free in {}; {outcome}",
                    space::human(free as f64),
                    folder.display()
                ));
            }
            take_errors.extend(errors.iter().cloned());
        }
        // A take finalized before a stop in it was noticed is made again,
        // with its saved errors and the audio ones as they are now.
        let restated = take.finalized && audio_errors != take.audio_errors;
        if restated && let Some(saved) = &take.manifest {
            take_errors = saved
                .errors
                .iter()
                .filter(|e| !take.audio_errors.contains(e))
                .cloned()
                .chain(audio_errors.iter().cloned())
                .collect();
        }
        // A manifest that can't be written (the disk is full) doesn't lose
        // the report: the files it would list are finished all the same.
        // One that failed during the recording is tried once more here (the
        // coordinator never replays it): rewriting even after a failed
        // post-publication flush only replaces a complete file with one.
        let failed = take.metadata_error.take();
        if i == last || !take.finalized || restated {
            let published = take.finalized;
            let manifest = take_manifest(
                platform,
                setup,
                take,
                take.status(&take_errors),
                &take_errors,
                &stops,
                Some(control),
                canvas_controls,
                &formats.cameras,
            );
            match finish_manifest(&take.manifest_path, &manifest) {
                Ok(()) => {
                    take.finalized = true;
                    take.manifest = Some(manifest);
                }
                Err(err) => {
                    let err = format!("{err:#}");
                    file_errors.extend(failed.filter(|failed| *failed != err));
                    file_errors.push(err);
                    // A restatement that can't be written leaves the take's
                    // published manifest in place: it stays finished, and is
                    // reported with that manifest.
                    if !published {
                        take.manifest = Some(manifest);
                    }
                }
            }
        }
        manifests.push(take.manifest_path.clone());
        let reports: Vec<_> = take.results.iter_mut().map(|r| r.take()?.ok()).collect();
        let mapped = |at| control.recording_time(at);
        for (plan, report) in take.plans.iter().zip(reports) {
            if !plan.parts.lock().is_empty() {
                if let Some(m) = &take.manifest {
                    for f in m
                        .files
                        .iter()
                        .filter(|f| f.source == plan.source && f.part.is_some())
                    {
                        if let (
                            Some(offset),
                            Some(duration),
                            Some(frames),
                            Some(repeated),
                            Some(dropped),
                        ) = (
                            f.start_offset_seconds,
                            f.duration_seconds,
                            f.frames,
                            f.repeated_frames,
                            f.dropped_frames,
                        ) {
                            files.push(super::FileReport {
                                path: folder.join(&f.path),
                                take: plan.take,
                                source: f.source.clone(),
                                audio: plan.audio.clone(),
                                start_offset_seconds: offset,
                                duration_seconds: duration,
                                frames,
                                repeated_frames: repeated,
                                dropped_frames: dropped,
                                audio_dropouts: f.audio_dropouts.unwrap_or_default(),
                                audio_stops: f.audio_stops.clone(),
                            });
                        }
                    }
                }
                continue;
            }
            if let Some(mut report) = report {
                report.audio_stops = file_audio_stops(setup, take, plan, &stops, mapped);
                files.push(report);
            }
        }
    }
    errors.extend(file_errors);
    let recorded_secs = clock
        .state
        .read()
        .map(shared.end())
        .saturating_since(shared.epoch)
        .as_secs_f64();
    if recorded_secs >= 1.0 {
        let needed_frames = (recorded_secs * f64::from(SAMPLE_RATE)) as u64;
        let state = inner.state.read();
        for id in &setup.recording.program.audio {
            if let Some(src) = setup.source(id)
                && !src.audio.muted
                && let Some(live) = state.sources.get(id)
                && live.run == SourceRun::Running
                && live.audio.as_ref().is_some_and(|audio| audio.silent_frames >= needed_frames)
                // Media in a scene plays only while that scene is on air.
                && !(matches!(src.kind, SourceKind::Media(_))
                    && setup
                        .scenes
                        .iter()
                        .any(|s| s.shown_sources(&setup.scenes).contains(&id.as_str())))
            {
                let check = if matches!(src.kind, SourceKind::Media(_)) {
                    "check that the file has sound"
                } else {
                    "check hardware mute, input gain, or OS permission"
                };
                warnings.push(format!(
                    "audio source {id:?} delivered digital silence for the entire recording \
                     ({check})"
                ));
            }
        }
    }
    for file in &files {
        if file.dropped_frames > 0 {
            // Tail repeats are stored frames, but do not replace a missing
            // original picture in the expected-frame denominator.
            let expected = file
                .frames
                .saturating_sub(file.repeated_frames)
                .saturating_add(file.dropped_frames);
            warnings.push(format!(
                "{} take {}: {} {} dropped ({}); {}",
                file.source,
                file.take,
                thousands(file.dropped_frames),
                if file.dropped_frames == 1 {
                    "frame"
                } else {
                    "frames"
                },
                drop_percent(file.dropped_frames, expected),
                file.path.display()
            ));
        }
    }
    for (i, take) in takes.iter().enumerate() {
        let Some(manifest) = &take.manifest else {
            continue;
        };
        for warning in &manifest.warnings {
            if takes.len() > 1 {
                warnings.push(format!("take {}: {warning}", i + 1));
            } else {
                warnings.push(warning.clone());
            }
        }
    }
    if let Some(on_take) = options.on_take {
        for (i, take) in takes.iter().enumerate() {
            if (i >= reported || withheld.contains(&i))
                && take.finalized
                && let Some(manifest) = &take.manifest
            {
                on_take(i as u32 + 1, &take.manifest_path, manifest);
            }
        }
    }

    Ok(Report {
        video_recovery: Some(
            clock
                .recovery
                .snapshot(&clock.state.read(), takes[last].epoch, end),
        ),
        folder,
        disk: DiskReport {
            file_system: volume.file_system,
            network: volume.network,
            free_bytes: free,
            write_bytes_per_second: speed,
            estimated_bytes_per_second: rate,
        },
        manifest: manifests.last().cloned().unwrap_or_default(),
        takes: manifests,
        duration_seconds: clock
            .state
            .read()
            .map(shared.end())
            .saturating_since(shared.epoch)
            .as_secs_f64(),
        files,
        captures: counted
            .into_iter()
            .zip(captured_before)
            .map(|((source, slot), before)| CaptureReport {
                source,
                frames_captured: slot.captured.load(Ordering::Relaxed) - before,
            })
            .collect(),
        warnings,
        errors,
    })
}

/// Where an ended take's final manifest is, for reporting it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Publication {
    Published,
    /// Its write failed for good during the recording; the end tries again.
    Failed,
    /// Still being written (or waiting out a reader that holds it).
    Pending,
}

impl Publication {
    fn of(take: &Take) -> Self {
        if take.finalized {
            Self::Published
        } else if take.metadata_error.is_some() {
            Self::Failed
        } else {
            Self::Pending
        }
    }
}

/// Moves `reported` over the first `earlier` takes in order, calling
/// `report` for each published one. A failed one is passed over into
/// `withheld`, unreported, so later takes aren't held back by it; the cursor
/// waits at the first take still pending, or not yet ended (`None`).
fn report_finished(
    state: impl Fn(usize) -> Option<Publication>,
    earlier: usize,
    reported: &mut usize,
    withheld: &mut Vec<usize>,
    mut report: impl FnMut(usize),
) {
    while *reported < earlier {
        match state(*reported) {
            Some(Publication::Published) => report(*reported),
            Some(Publication::Failed) => withheld.push(*reported),
            Some(Publication::Pending) | None => return,
        }
        *reported += 1;
    }
}

/// The write speed of the disk holding `folder`, measured at most every
/// [`SPEED_TTL`].
fn write_speed<P: Platform>(
    inner: &Inner<P>,
    folder: &Path,
    stop: Option<&AtomicBool>,
) -> Result<f64> {
    let key = SpeedKey::of(folder);
    let now = inner.platform.now();
    if let Some((at, speed)) = inner.speeds.lock().get(&key)
        && now.saturating_since(*at) < SPEED_TTL
    {
        return Ok(*speed);
    }
    let speed = space::write_speed_until(folder, stop)
        .with_context(|| format!("could not write a test file in {}", folder.display()))?;
    let measured_at = inner.platform.now();
    let mut speeds = inner.speeds.lock();
    speeds.retain(|_, (at, _)| measured_at.saturating_since(*at) < SPEED_TTL);
    speeds.insert(key, (measured_at, speed));
    Ok(speed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_monitor_input_does_not_change_record_packets_and_drop_joins() {
        let source: Arc<Routes<u32>> = Arc::default();
        let (record, recorded) = sync_channel(4);
        source.add(record, 0, Time::from_nanos(0), None);
        let (input, received) = sync_channel(1);
        let missed = Arc::new(AtomicU64::new(0));
        let key = source.add_counted(
            input.into(),
            0,
            Time::from_nanos(0),
            None,
            Some(missed.clone()),
            false,
        );
        let samples: Arc<[f32]> = vec![0.125; 960].into();
        for tick in 0..2 {
            source.audio(&samples, Time::from_nanos(tick * 10_000_000), None);
        }
        assert_eq!(missed.load(Ordering::Relaxed), 1);
        for tick in 0..2 {
            let Packet::Audio {
                samples: actual,
                pts,
                ..
            } = recorded.recv().unwrap()
            else {
                panic!("expected audio")
            };
            assert_eq!(pts, Time::from_nanos(tick * 10_000_000));
            assert!(Arc::ptr_eq(&actual, &samples));
        }
        let (output, packets) = sync_channel(1);
        let joined = Arc::new(AtomicBool::new(false));
        let finished = joined.clone();
        let thread = thread::spawn(move || {
            while let Ok(packet) = received.recv() {
                let _ = output.try_send(packet);
            }
            finished.store(true, Ordering::Release);
        });
        let monitor = MonitorAudio {
            packets,
            stop: Arc::new(AtomicBool::new(false)),
            routes: Arc::new(Lock::new(vec![MonitorRoute {
                id: "tone".into(),
                source: source.clone(),
                key,
            }])),
            thread: Some(thread),
        };
        drop(monitor);
        assert!(joined.load(Ordering::Acquire));
        assert_eq!(
            source.list.read().len(),
            1,
            "only the record route survives"
        );
        source.audio(&samples, Time::from_nanos(20_000_000), None);
        assert!(recorded.recv().is_ok());
    }

    #[test]
    fn a_failed_take_manifest_does_not_hold_back_later_takes() {
        use Publication::*;
        let run = |states: &[Option<Publication>], reported: &mut usize, withheld: &mut Vec<_>| {
            let mut out = Vec::new();
            report_finished(
                |i| states[i],
                states.len(),
                reported,
                withheld,
                |i| out.push(i),
            );
            out
        };
        let (mut reported, mut withheld) = (0, Vec::new());
        // Take 1 failed for good: take 2 is still reported, take 3 waits.
        let states = [
            Some(Failed),
            Some(Published),
            Some(Pending),
            Some(Published),
        ];
        assert_eq!(run(&states, &mut reported, &mut withheld), [1]);
        assert_eq!((reported, withheld.as_slice()), (2, &[0][..]));
        // Ticks while take 3 stays pending report nothing more.
        assert!(run(&states, &mut reported, &mut withheld).is_empty());
        assert_eq!(withheld, [0]);
        // Once it's published, it and take 4 follow, each once.
        let states = [
            Some(Failed),
            Some(Published),
            Some(Published),
            Some(Published),
        ];
        assert_eq!(run(&states, &mut reported, &mut withheld), [2, 3]);
        assert_eq!((reported, withheld.as_slice()), (4, &[0][..]));
        // A take that hasn't ended stops the cursor whatever comes after it.
        let (mut reported, mut withheld) = (0, Vec::new());
        assert!(run(&[None, Some(Published)], &mut reported, &mut withheld).is_empty());
        assert_eq!((reported, withheld.len()), (0, 0));
    }

    #[test]
    fn splits_fall_on_whole_seconds_a_second_into_the_take() {
        // An epoch that isn't a whole number of frames from anything.
        let epoch = Time::from_nanos(123_456_789_017);
        let ms = |ms: u64| Duration::from_millis(ms);
        // A take that began on the epoch, 2.37 s ago: the next whole
        // second at least half a second away.
        let now = epoch + ms(2_370);
        let at = split_time(epoch, epoch, now);
        assert_eq!(at, epoch + Duration::from_secs(3));
        for fps in [60, 30, 24] {
            let frames = at.ticks_since(epoch, fps) as u64;
            assert_eq!(epoch.add_ticks(frames, fps), at, "{fps} fps");
        }
        // A take lasts at least a second: one that only just began.
        let current = epoch + Duration::from_secs(3);
        let again = split_time(epoch, current, epoch + ms(3_100));
        assert_eq!(again, current + Duration::from_secs(1));
    }

    #[test]
    fn monitors_get_every_frame_of_the_grids_they_ask_for() {
        let at = |ms: i64| Time::from_nanos(ms * 1_000_000);
        let drawn = |rates: &Rates| (0..12).filter(|&n| rates.draws(n, 60)).collect::<Vec<_>>();
        let mut rates = Rates::default();
        rates.ask(0, 60, at(0));
        assert!(!rates.any(at(0)));
        assert_eq!(drawn(&rates), Vec::<u64>::new());
        rates.ask(30, 60, at(0));
        assert_eq!(drawn(&rates), [0, 2, 4, 6, 8, 10]);
        // A 20 fps monitor beside it gets its own grid too.
        rates.ask(20, 60, at(10));
        assert_eq!(drawn(&rates), [0, 2, 3, 4, 6, 8, 9, 10]);
        // A rate that doesn't divide the canvas's gets a little more; one
        // above it gets every frame.
        let mut odd = Rates::default();
        odd.ask(24, 60, at(0));
        assert_eq!(drawn(&odd), [0, 2, 4, 6, 8, 10]);
        odd.ask(120, 60, at(0));
        assert_eq!(drawn(&odd).len(), 12);
        // Each rate lasts until PREVIEW_HOLD after it was last asked for.
        let hold = PREVIEW_HOLD.as_millis() as i64;
        rates.ask(30, 60, at(1000));
        rates.ask(0, 60, at(hold + 20));
        assert_eq!(drawn(&rates), [0, 2, 4, 6, 8, 10]);
        rates.ask(0, 60, at(hold + 1000));
        assert!(!rates.any(at(hold + 1000)));
    }

    #[test]
    fn idle_mixer_parks_without_polling_and_wakes_on_output_and_stop() {
        let platform = inert::Inert::default();
        let epoch = platform.now();
        let shared = Arc::new(Shared::new(epoch));
        let program = Arc::<ProgramAudio<()>>::default();
        let (tx, input) = sync_channel(MIX_QUEUE_DEPTH);
        let mut mixer = Mixer::new(
            Vec::new(),
            Default::default(),
            input,
            Arc::default(),
            program.clone(),
        );
        mixer.set_nudge(tx.clone());
        let (_edit_tx, edits) = mpsc::channel();
        let start_calls = platform.now_calls.load(Ordering::Relaxed);
        let worker = {
            let platform = platform.clone();
            let shared = shared.clone();
            thread::spawn(move || mixer.run(&platform, &shared, 0, None, edits))
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while platform.now_calls.load(Ordering::Relaxed) == start_calls {
            assert!(std::time::Instant::now() < deadline, "mixer never started");
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(20));
        let parked = platform.now_calls.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(250));
        assert_eq!(
            platform.now_calls.load(Ordering::Relaxed),
            parked,
            "idle mixer must not poll while parked"
        );
        // Jump 1 hour while parked, then attach a route from `epoch`: the mixer
        // must wake and skip the idle hour (clamped to the 4 s slack floor).
        platform
            .clock_offset_ns
            .store(3_600_000_000_000, Ordering::Relaxed);
        let attach_at = platform.now();
        let (out_tx, out_rx) = sync_channel(64);
        let key = program
            .routes
            .add_counted(out_tx.into(), 0, epoch, None, None, false);
        let first = out_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("attaching an output wakes the idle mixer");
        let Packet::Audio { pts, .. } = first else {
            panic!("expected mixed audio block");
        };
        assert!(
            pts >= attach_at - Duration::from_secs(5),
            "expected idle skip near {}, got {}",
            attach_at.as_nanos(),
            pts.as_nanos()
        );
        program.routes.remove(key);
        thread::sleep(Duration::from_millis(30));
        shared.stop_at(platform.now());
        let stop_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !worker.is_finished() {
            assert!(
                std::time::Instant::now() < stop_deadline,
                "idle mixer did not stop"
            );
            thread::sleep(Duration::from_millis(2));
        }
        worker.join().unwrap();
        drop(tx);
    }

    #[test]
    fn a_late_mixer_uses_all_the_audio_that_already_arrived() {
        let platform = inert::Inert::default();
        let epoch = Time::from_nanos(0);
        let shared = Shared::with_end(epoch, epoch.add_ticks(5, 100));
        let program = Arc::<ProgramAudio<()>>::default();
        let (tx, output) = sync_channel(5);
        program
            .routes
            .add_counted(tx.into(), 0, epoch, None, None, true);
        let source = Routes::default();
        let (tx, input) = sync_channel(5);
        source.add(tx, 0, epoch, None);
        let mut mixer = Mixer::new(
            vec![("music".into(), 2, Default::default())],
            Default::default(),
            input,
            Arc::default(),
            program,
        );
        // Five different 10 ms blocks were queued before the mixer ran.
        // Advance the clock beyond all five deadlines without sleeping.
        for i in 0..5 {
            let block = vec![(i + 1) as f32 / 10.0; 960];
            source.audio(&block.into(), epoch.add_ticks(i, 100), None);
        }
        platform
            .clock_offset_ns
            .store(250_000_000, Ordering::Relaxed);
        mixer.run(&platform, &shared, 0, None, mpsc::channel().1);
        for i in 0..5 {
            let Packet::Audio { pts, samples, .. } = output.try_recv().unwrap() else {
                panic!("expected music");
            };
            assert_eq!(pts, epoch.add_ticks(i, 100));
            assert!(
                samples
                    .iter()
                    .all(|&v| (v - (i + 1) as f32 / 10.0).abs() < 1e-6),
                "block {i}: {}",
                samples[0]
            );
        }
    }

    #[test]
    fn a_recording_drain_is_not_delivered_to_live_taps_or_duplicated() {
        let routes: Routes<u32> = Routes::default();
        let at = Time::from_nanos(0);
        let (recording, recorded) = sync_channel(2);
        let (stream, streamed) = sync_channel(2);
        routes.add_counted(recording.into(), 0, at, None, None, true);
        let live = routes.add(stream, 0, at, None);
        let samples: Arc<[f32]> = vec![0.25; 960].into();

        assert!(routes.audio_recordings(&samples, at));
        assert!(matches!(recorded.try_recv(), Ok(Packet::Audio { .. })));
        assert!(streamed.try_recv().is_err());
        routes.audio_to(&samples, None, at, Some(false), 0, None);
        assert!(matches!(streamed.try_recv(), Ok(Packet::Audio { .. })));
        assert!(recorded.try_recv().is_err());

        routes.audio(&samples, at, None);
        assert!(recorded.try_recv().is_ok());
        assert!(streamed.try_recv().is_ok());
        routes.remove(live);
        assert!(!routes.audio_recordings(&samples, at));
    }

    #[test]
    fn frames_an_output_misses_are_counted() {
        let routes: Routes<u32> = Routes::default();
        let (tx, rx) = sync_channel(2);
        let missed = Arc::new(AtomicU64::new(0));
        routes.add_counted(
            tx.into(),
            0,
            Time::from_nanos(0),
            None,
            Some(missed.clone()),
            false,
        );
        // Uncounted outputs miss frames quietly, as before.
        let (quiet, _quiet_rx) = sync_channel(1);
        routes.add(quiet, 0, Time::from_nanos(0), None);
        for n in 0..5 {
            routes.video(&n, Time::from_nanos(i64::from(n)), None);
        }
        assert_eq!(missed.load(Ordering::Relaxed), 3);
        assert_eq!(rx.try_iter().count(), 2);
        // Frames from before an output's start aren't missed.
        routes.video(&9, Time::from_nanos(-1), None);
        assert_eq!(missed.load(Ordering::Relaxed), 3);
        // Audio taps use the same non-blocking route and count each chunk.
        let samples: Arc<[f32]> = vec![0.0; 960].into();
        for _ in 0..3 {
            routes.audio(&samples, Time::from_nanos(0), None);
        }
        assert_eq!(missed.load(Ordering::Relaxed), 4);
        assert_eq!(rx.try_iter().count(), 2);
    }

    #[test]
    fn a_stalled_live_tap_releases_old_pictures_and_preserves_audio() {
        // A 32-frame pool with a healthy recording consumer and a stalled
        // stream. Keep weak references so this measures actual frame
        // lifetimes, not the queue's own accounting.
        let pool: Vec<_> = (0..32).map(|_| Arc::new(())).collect();
        let routes = Routes::default();
        let missed_video = Arc::new(AtomicU64::new(0));
        let missed_audio = Arc::new(AtomicU64::new(0));
        let (live, packets) = super::super::tap::channel(96, missed_video.clone());
        let video_key = routes.add_counted(
            live.clone().into(),
            0,
            Time::from_nanos(0),
            None,
            Some(missed_video.clone()),
            false,
        );
        let audio_routes = Routes::default();
        let audio_key = audio_routes.add_counted(
            live.into(),
            0,
            Time::from_nanos(0),
            None,
            Some(missed_audio.clone()),
            false,
        );
        let (recording, recorded) = sync_channel(64);
        routes.add(recording, 0, Time::from_nanos(0), None);
        let samples: Arc<[f32]> = vec![0.25; 960].into();
        for n in 0..60 {
            let frame = pool
                .iter()
                .find(|frame| Arc::strong_count(frame) == 1)
                .expect("a stalled stream must leave frames for recording");
            let pts = Time::from_nanos(n);
            routes.video(frame, pts, None);
            audio_routes.audio(&samples, pts, None);
            assert!(matches!(recorded.try_recv(), Ok(Packet::Video { pts: at, .. }) if at == pts));
        }
        assert_eq!(pool.iter().filter(|f| Arc::strong_count(f) > 1).count(), 8);
        assert_eq!(missed_video.load(Ordering::Relaxed), 52);
        assert_eq!(missed_audio.load(Ordering::Relaxed), 0);
        routes.remove(video_key);
        audio_routes.remove(audio_key);
        let mut video = Vec::new();
        let mut audio = 0;
        loop {
            match packets.recv_timeout(Duration::ZERO) {
                Ok(Packet::Video { pts, .. }) => video.push(pts.as_nanos()),
                Ok(Packet::Audio { .. }) => audio += 1,
                Ok(Packet::Skipped { .. }) => panic!("live taps never receive ISO skipped ticks"),
                Ok(Packet::AudioGap { .. }) => panic!("live taps never receive file loss markers"),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => panic!("every sender was removed"),
            }
        }
        assert_eq!(video, (52..60).collect::<Vec<_>>());
        assert_eq!(audio, 60);
        assert!(pool.iter().all(|f| Arc::strong_count(f) == 1));

        // Negative control: the old mixed 96-packet tap pins the whole
        // pool even though its recording consumer releases every frame.
        let (old, _receiver) = sync_channel(96);
        for frame in &pool {
            old.try_send(Packet::Video {
                cover: 0,
                frame: frame.clone(),
                pts: Time::from_nanos(0),
            })
            .unwrap();
        }
        assert!(!pool.iter().any(|f| Arc::strong_count(f) == 1));
    }

    #[test]
    fn only_screens_whose_capture_depth_changes_reopen() {
        let setup = |screen: &str, iso: &str| {
            Setup::from_toml(&format!(
                r##"
version = 1
name = "t"
canvas = {{ width = 1920, height = 1080, fps = 30 }}
sources = [
  {{ id = "screen", kind = "display", display = "main"{screen} }},
  {{ id = "other", kind = "display", display = "side" }},
  {{ id = "cam", kind = "camera", device = "Cam" }},
  {{ id = "beep", kind = "tone" }},
]
[[scenes]]
id = "main"
items = [{{ source = "screen", rect = {{ x = 0, y = 0, width = 1920, height = 1080 }} }}]
[recording]
folder = "."
program = {{ encoder = {{ codec = "hevc", quality = 70 }} }}
iso = {iso}
"##
            ))
            .unwrap()
        };
        let iso = |depth: &str| {
            format!(
                r#"{{ enabled = true, sources = ["screen", "cam"], encoder = {{ codec = "hevc"{depth} }} }}"#
            )
        };
        let ids = ["screen", "other", "cam", "beep"];
        let changed = |a: &Setup, b: &Setup| -> Vec<&'static str> {
            ids.into_iter()
                .filter(|id| {
                    definition_of(&inert::Inert::default(), a, id)
                        != definition_of(&inert::Inert::default(), b, id)
                })
                .collect()
        };
        let default = setup("", &iso(""));
        // The default (8) and a saved 8 open everything as before.
        let eight = setup("", &iso(", bit_depth = 8"));
        assert!(changed(&default, &eight).is_empty());
        // The screen's own 10 reopens only it; the other screen, the
        // camera (native as ever) and the tone stay open.
        let own_ten = setup(", encoder = { bit_depth = 10 }", &iso(""));
        assert_eq!(changed(&default, &own_ten), ["screen"]);
        // Its own 8 is as the default; so is its own 10 without its ISO
        // file, as the program draws 8 bits.
        let own_eight = setup(", encoder = { bit_depth = 8 }", &iso(""));
        assert!(changed(&default, &own_eight).is_empty());
        let off = r#"{ enabled = false, encoder = { codec = "hevc" } }"#;
        let program_only = setup(", encoder = { bit_depth = 10 }", off);
        assert!(changed(&setup("", off), &program_only).is_empty());
        // A set 10 reopens only screens listed in recording.iso.sources; the
        // screen's own 8 keeps it at 8 bits.
        let mut ten = setup("", &iso(", bit_depth = 10"));
        assert_eq!(changed(&default, &ten), ["screen"]);
        let mut disabled = ten.clone();
        disabled.recording.iso.enabled = false;
        assert!(changed(&default, &disabled).is_empty());
        assert_eq!(changed(&ten, &disabled), ["screen"]);
        let mut ten_own_eight = setup(", encoder = { bit_depth = 8 }", &iso(", bit_depth = 10"));
        assert!(changed(&default, &ten_own_eight).is_empty());
        // Once "other" is listed in recording.iso.sources, it reopens too.
        ten.recording.iso.sources.push("other".into());
        assert_eq!(changed(&default, &ten), ["screen", "other"]);
        ten_own_eight.recording.iso.sources.push("other".into());
        assert_eq!(changed(&default, &ten_own_eight), ["other"]);
    }

    /// A platform that can't capture, composite or encode anything: enough
    /// for an engine to start and run its program's monitor workers.
    mod inert {
        use std::path::Path;
        use std::sync::{Arc, OnceLock};
        use std::time::Instant;

        use anyhow::{Result, bail};
        use isocast_protocol::api::Machine;
        use isocast_protocol::devices::{Devices, PermissionKind, PermissionsReport};
        use isocast_protocol::{Canvas, HiddenApp, SourceKind};

        use crate::gpu::{FrameImporter, Gpu, GpuFrame};
        use crate::{
            AudioEncoder, AudioRender, AudioSink, BrowserControl, BrowserPage, CameraRequest,
            CaptureFormat, EncodedVideo, FileWriter, Finished, FramePool, LiveAudioSpec,
            LiveVideoSpec, MediaInfo, MediaPart, MediaReader, Platform, Probe, ScreenTarget,
            SourceFormatLookup, Time, VideoEncoder, VideoSink, Volume, WriterSpec,
        };

        type CameraHook = Arc<dyn Fn(&str, VideoSink<()>) -> Result<CaptureFormat> + Send + Sync>;
        type MicHook = Arc<dyn Fn(&str, AudioSink) -> Result<u32> + Send + Sync>;
        type AwakeHook = Arc<dyn Fn(&str) -> Option<Box<dyn crate::AwakeGuard>> + Send + Sync>;
        type DefaultMicSlot = Arc<crate::record::Lock<Option<(String, String)>>>;
        type PermHook = Arc<dyn Fn() -> PermissionsReport + Send + Sync>;
        /// Told what a display capture leaves out: as it opens (true) and
        /// while it runs.
        type HideHook = Arc<dyn Fn(bool, &[HiddenApp]) + Send + Sync>;
        type ProbeHook =
            Arc<dyn Fn(&str, &SourceKind, &Canvas) -> Result<Option<Probe>> + Send + Sync>;

        #[derive(Clone, Default)]
        pub(super) struct Inert {
            pub media: Option<MediaInfo>,
            pub camera: Option<CameraHook>,
            pub microphone: Option<MicHook>,
            pub cameras: Option<Vec<crate::DeviceIdentity>>,
            pub microphones: Option<Vec<crate::DeviceIdentity>>,
            pub default_mic: Option<DefaultMicSlot>,
            pub awake: Option<AwakeHook>,
            pub permissions: Option<PermHook>,
            pub probe: Option<ProbeHook>,
            /// It has a display to capture, and with `hides` can leave apps
            /// out of it.
            pub screen: Option<HideHook>,
            pub hides: bool,
            pub clock_offset_ns: Arc<std::sync::atomic::AtomicI64>,
            pub identity_calls: Arc<std::sync::atomic::AtomicU64>,
            pub now_calls: Arc<std::sync::atomic::AtomicU64>,
            pub recording_problem: Option<String>,
        }

        impl Inert {
            pub(super) fn with_media(info: Option<MediaInfo>) -> Self {
                Self {
                    media: info,
                    ..Self::default()
                }
            }

            pub(super) fn with_camera(
                camera: impl Fn(&str, VideoSink<()>) -> Result<CaptureFormat> + Send + Sync + 'static,
            ) -> Self {
                Self {
                    camera: Some(Arc::new(camera)),
                    ..Self::default()
                }
            }
        }

        /// A resource it never makes.
        pub(super) enum Never {}

        impl FramePool for Never {
            type Frame = ();
            fn draw(&mut self, _draw: &mut dyn FnMut(&mut [u8], usize)) -> Result<Option<()>> {
                match *self {}
            }
            fn take(&mut self) -> Result<Option<()>> {
                match *self {}
            }
        }

        impl FileWriter for Never {
            type Frame = ();
            fn start(&mut self, _at: Time) -> Result<()> {
                match *self {}
            }
            fn append_video(&mut self, _frame: &(), _pts: Time) -> Result<bool> {
                match *self {}
            }
            fn append_audio(
                &mut self,
                _track: usize,
                _samples: &[f32],
                _pts: Time,
            ) -> Result<bool> {
                match *self {}
            }
            fn finish(self, _end: Time) -> Result<Finished> {
                match self {}
            }
            fn cancel(self) {
                match self {}
            }
        }

        impl MediaReader for Never {
            type Frame = ();
            fn next_video(&mut self) -> Result<Option<((), std::time::Duration)>> {
                match *self {}
            }
            fn next_audio(&mut self) -> Result<Option<(Vec<f32>, std::time::Duration)>> {
                match *self {}
            }
        }

        impl VideoEncoder for Never {
            type Frame = ();
            fn encode(&mut self, _frame: &(), _pts: Time, _keyframe: bool) -> Result<()> {
                match *self {}
            }
            fn receive(&mut self) -> Result<Option<EncodedVideo>> {
                match *self {}
            }
            fn receive_timeout(
                &mut self,
                _timeout: std::time::Duration,
            ) -> Result<Option<EncodedVideo>> {
                match *self {}
            }
            fn dropped(&self) -> u64 {
                match *self {}
            }
            fn set_rate(&mut self, _fps: u32, _bitrate_kbps: u32) -> Result<()> {
                match *self {}
            }
        }

        impl AudioEncoder for Never {
            fn encode(&mut self, _samples: &[f32]) -> Result<Vec<Vec<u8>>> {
                match *self {}
            }
            fn delay(&self) -> u32 {
                match *self {}
            }
        }

        impl FrameImporter for Never {
            type Frame = ();
            fn import(&mut self, _frame: &()) -> Result<GpuFrame> {
                match *self {}
            }
            fn target(&mut self, _frame: &()) -> Result<wgpu::Texture> {
                match *self {}
            }
            fn ycbcr_target(&mut self, _frame: &()) -> Result<(wgpu::Texture, wgpu::Texture)> {
                match *self {}
            }
        }

        impl Platform for Inert {
            type Frame = ();
            type FramePool = Never;
            type Writer = Never;
            type Capture = ();
            type Importer = Never;
            type Media = Never;
            type Playback = Never;
            type VideoEncoder = Never;
            type AudioEncoder = Never;
            type SharedSurface = ();

            fn now(&self) -> Time {
                static ORIGIN: OnceLock<Instant> = OnceLock::new();
                self.now_calls
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let nanos = ORIGIN.get_or_init(Instant::now).elapsed().as_nanos();
                let base = i64::try_from(nanos).unwrap_or(i64::MAX);
                let extra = self
                    .clock_offset_ns
                    .load(std::sync::atomic::Ordering::Relaxed);
                Time::from_nanos(base.saturating_add(extra))
            }
            fn devices(&self) -> Result<Devices> {
                bail!("inert")
            }
            fn camera_identities(&self) -> Result<Vec<crate::DeviceIdentity>> {
                self.identity_calls
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.cameras.clone().ok_or_else(|| anyhow::anyhow!("inert"))
            }
            fn default_microphone(&self) -> Option<(String, String)> {
                self.default_mic.as_ref().and_then(|d| d.lock().clone())
            }
            fn microphone_identities(&self) -> Result<Vec<crate::DeviceIdentity>> {
                self.identity_calls
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.microphones
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("inert"))
            }
            fn keep_awake(&self, reason: &str) -> Option<Box<dyn crate::AwakeGuard>> {
                self.awake.as_ref().and_then(|hook| hook(reason))
            }
            fn permissions(&self) -> Result<PermissionsReport> {
                match &self.permissions {
                    Some(hook) => Ok(hook()),
                    None => bail!("inert"),
                }
            }
            fn source_permission(&self, source: &SourceKind) -> Option<String> {
                let hook = self.permissions.as_ref()?;
                if matches!(source, SourceKind::Camera(_))
                    && hook().permissions.camera != isocast_protocol::devices::Permission::Granted
                {
                    return Some("Camera".into());
                }
                None
            }
            fn request_permissions(
                &self,
                _only: Option<PermissionKind>,
            ) -> Result<PermissionsReport> {
                bail!("inert")
            }
            fn open_permission_settings(&self, _permission: PermissionKind) -> Result<String> {
                bail!("inert")
            }
            fn media_info(&self, _path: &Path) -> Result<MediaInfo> {
                self.media.ok_or_else(|| anyhow::anyhow!("inert"))
            }
            fn open_media(&self, _path: &Path, _part: MediaPart) -> Result<Never> {
                bail!("inert")
            }
            fn frame_importer(&self, _gpu: &Gpu) -> Result<Never> {
                bail!("inert")
            }
            fn machine(&self) -> Machine {
                Machine {
                    chip: "inert".into(),
                    memory_gb: 0.0,
                    cores: 1,
                    os: "inert".into(),
                    hardware_encoders: Vec::new(),
                }
            }
            fn probe(
                &self,
                id: &str,
                source: &SourceKind,
                canvas: &Canvas,
            ) -> Result<Option<Probe>> {
                match &self.probe {
                    Some(hook) => hook(id, source, canvas),
                    None => bail!("inert"),
                }
            }
            fn display_asleep(&self, display: &str) -> Option<String> {
                (display == "sleeping").then(|| "Desk".into())
            }
            fn volume(&self, _path: &Path) -> Result<Volume> {
                bail!("inert")
            }
            fn frame_pool(&self, _width: u32, _height: u32) -> Result<Never> {
                bail!("inert")
            }
            fn ycbcr_frame_pool(&self, _width: u32, _height: u32) -> Result<Never> {
                bail!("inert")
            }
            fn frame_size(&self, _frame: &()) -> (u32, u32) {
                (0, 0)
            }
            fn frame_is_ycbcr(&self, _frame: &()) -> bool {
                false
            }
            fn shared_surface(
                &self,
                _gpu: &Gpu,
                _width: u32,
                _height: u32,
            ) -> Result<((), wgpu::Texture)> {
                bail!("inert")
            }
            fn encode_jpeg(
                &self,
                _frame: &(),
                _max_width: Option<u32>,
                _quality: f32,
            ) -> Result<(Vec<u8>, u32, u32)> {
                bail!("inert")
            }
            fn recording_format_checks(
                &self,
                _setup: &isocast_protocol::Setup,
                _source_format: SourceFormatLookup<'_>,
            ) -> Option<Vec<isocast_protocol::api::Check>> {
                self.recording_problem.as_ref().map(|detail| {
                    vec![isocast_protocol::api::Check {
                        name: "recording format: program".into(),
                        status: isocast_protocol::api::CheckStatus::Problem,
                        detail: detail.clone(),
                        fix: None,
                    }]
                })
            }
            fn create_writer(&self, _spec: &WriterSpec) -> Result<Never> {
                bail!("inert")
            }
            /// As Linux answers before anything is chosen in its sharing
            /// dialog.
            fn capture_screen(
                &self,
                target: ScreenTarget<'_>,
                fps: u32,
                _ten_bit: bool,
                _cursor: bool,
                _sink: VideoSink<()>,
            ) -> Result<((), CaptureFormat)> {
                if let (Some(hook), ScreenTarget::Display { hidden, .. }) = (&self.screen, target) {
                    hook(true, hidden);
                    let (width, height) = (64, 64);
                    return Ok(((), CaptureFormat { width, height, fps }));
                }
                Err(crate::NotChosen { what: "window" }.into())
            }
            fn hides_apps(&self) -> bool {
                self.hides
            }
            fn hide_apps(&self, _capture: &(), apps: &[HiddenApp]) {
                if let Some(hook) = &self.screen {
                    hook(false, apps);
                }
            }
            fn capture_camera(
                &self,
                device: &str,
                _request: CameraRequest,
                _canvas: &Canvas,
                sink: VideoSink<()>,
            ) -> Result<((), CaptureFormat)> {
                if let Some(hook) = &self.camera {
                    return hook(device, sink).map(|fmt| ((), fmt));
                }
                bail!("inert")
            }
            fn capture_microphone(
                &self,
                device: &str,
                _channels: Option<&[u32]>,
                sink: AudioSink,
            ) -> Result<((), u32)> {
                if let Some(hook) = &self.microphone {
                    return hook(device, sink).map(|ch| ((), ch));
                }
                bail!("inert")
            }
            fn capture_system_audio(
                &self,
                _exclude: &[String],
                _sink: AudioSink,
                _exclude_own: bool,
            ) -> Result<((), u32)> {
                bail!("inert")
            }
            fn play_audio(&self, _device: &str, _render: AudioRender) -> Result<(Never, String)> {
                bail!("inert")
            }
            fn capture_browser(
                &self,
                _page: &BrowserPage<'_>,
                _video: VideoSink<()>,
                _audio: Option<AudioSink>,
            ) -> Result<((), CaptureFormat, Arc<dyn BrowserControl>)> {
                bail!("inert")
            }
            fn capture_application_audio(&self, _app: &str, _sink: AudioSink) -> Result<((), u32)> {
                bail!("inert")
            }
            fn create_video_encoder(&self, _spec: &LiveVideoSpec) -> Result<Never> {
                bail!("inert")
            }
            fn create_audio_encoder(&self, _spec: &LiveAudioSpec) -> Result<Never> {
                bail!("inert")
            }
            fn has_secret(&self, _service: &str, _account: &str) -> Result<bool> {
                bail!("inert")
            }
            fn secret(&self, _service: &str, _account: &str) -> Result<Option<String>> {
                bail!("inert")
            }
            fn set_secret(&self, _service: &str, _account: &str, _secret: &str) -> Result<()> {
                bail!("inert")
            }
            fn delete_secret(&self, _service: &str, _account: &str) -> Result<bool> {
                bail!("inert")
            }
        }
    }

    #[test]
    fn only_restartable_video_definitions_admit_a_gpu_incident() {
        use serde_json::json;
        let mut setup = one_window();
        assert!(restartable_graph(&setup));
        setup.scenes[0].transition = Some(
            serde_json::from_value(json!({"kind":"stinger","file":"transition.mov"})).unwrap(),
        );
        assert!(!restartable_graph(&setup));
        setup.scenes[0].transition = None;
        for kind in [
            json!({"kind":"camera","device":"cam"}),
            json!({"kind":"browser","url":"about:blank"}),
            json!({"kind":"media","files":["clip.mov"]}),
            json!({"kind":"image","path":"still.png"}),
            json!({"kind":"color","color":"#ff0000"}),
            json!({"kind":"slideshow","files":["still.png"]}),
            json!({"kind":"text","text":"caption"}),
        ] {
            setup.sources[0].kind = serde_json::from_value(kind.clone()).unwrap();
            assert!(!restartable_graph(&setup), "{kind}");
        }
    }

    fn empty_engine_setup() -> Setup {
        Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[scenes]]
id = "main"
items = []
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap()
    }

    #[test]
    fn stinger_only_sound_adds_one_track_to_each_program_and_none_to_the_iso() {
        let mut setup = one_window();
        setup.recording.iso.enabled = true;
        setup.recording.iso.sources = vec!["terminal".into()];
        setup.vertical = Some(isocast_protocol::VerticalCanvas {
            recording: Some(Default::default()),
            ..Default::default()
        });
        for stinger_audio in [false, true] {
            let formats = Formats {
                video: BTreeMap::from([("terminal".into(), (64, 64, 30))]),
                audio: Default::default(),
                stinger_audio,
                cameras: Default::default(),
                recording: 1,
            };
            let take = plan_take(&setup, &formats, Path::new("."), 1).unwrap();
            assert_eq!(take.plans.len(), 3);
            for plan in take.plans {
                if is_program(&plan) && stinger_audio {
                    assert_eq!(plan.audio, [PROGRAM]);
                    assert_eq!(plan.spec.audio.len(), 1);
                    assert_eq!(plan.spec.audio[0].channels, 2);
                } else {
                    assert!(plan.audio.is_empty() && plan.spec.audio.is_empty());
                }
            }
        }
    }

    #[test]
    fn failed_take_probes_recorded_duration_before_estimating_from_slots() {
        let folder =
            std::env::temp_dir().join(format!("isocast-duration-manifest-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        let setup = empty_engine_setup();
        let formats = Formats {
            video: Default::default(),
            audio: Default::default(),
            stinger_audio: false,
            cameras: Default::default(),
            recording: 1,
        };
        let epoch = Time::from_nanos(0);
        let mut take = Take::begin(
            plan_take(&setup, &formats, &folder, 1).unwrap(),
            epoch,
            Local::now(),
        );
        take.end = Some(Time::from_nanos(7_000_000_000));
        take.results[0] = Some(Err(anyhow::anyhow!("failed writer")));
        let plan = &take.plans[0];
        plan.start.store(0, Ordering::SeqCst);
        plan.newest
            .store(epoch.add_ticks(2, 30).as_nanos(), Ordering::SeqCst);
        let platform = inert::Inert::with_media(Some(crate::MediaInfo {
            video: Some((64, 64)),
            audio: false,
            duration: Duration::from_millis(500),
        }));
        let manifest = || {
            take_manifest(
                &platform,
                &setup,
                &take,
                SessionStatus::Failed,
                &[],
                &[],
                None,
                &[],
                &formats.cameras,
            )
        };
        // No readable movie: use the three handled slots, not the 7 s take.
        assert!((manifest().files[0].duration_seconds.unwrap() - 0.1).abs() < 1e-8);
        // A final movie header publishes 900/600 s, ahead of the platform probe.
        let mut movie = b"\0\0\0$moov\0\0\0\x1cmvhd".to_vec();
        movie.extend([0; 12]);
        movie.extend(600u32.to_be_bytes());
        movie.extend(900u32.to_be_bytes());
        std::fs::write(&plan.spec.path, &movie).unwrap();
        assert_eq!(manifest().files[0].duration_seconds, Some(1.5));
        #[cfg(target_os = "macos")]
        let recovered_duration = || {
            let mut interrupted = manifest();
            interrupted.status = SessionStatus::Recording;
            interrupted.files[0].duration_seconds = None;
            write_manifest(&take.manifest_path, &interrupted).unwrap();
            let sessions = crate::record::recover_interrupted(&platform, &folder);
            sessions[0].recording.files[0].duration_seconds
        };
        #[cfg(target_os = "macos")]
        assert_eq!(recovered_duration(), Some(1.5));

        // Like a Mac crash-safe movie before its final header patch:
        // a zero-duration mvhd followed by a moof/mdat. Model the native
        // probe reporting 0.5 s committed vs 4 s of accepted slots.
        movie[32..36].fill(0);
        movie.extend(b"\0\0\0\x18moof\0\0\0\x10mfhd\0\0\0\0\0\0\0\x01\0\0\0\x09mdat\0");
        std::fs::write(&plan.spec.path, movie).unwrap();
        plan.newest
            .store(epoch.add_ticks(119, 30).as_nanos(), Ordering::SeqCst);
        #[cfg(target_os = "macos")]
        {
            assert_eq!(manifest().files[0].duration_seconds, Some(0.5));
            assert_eq!(recovered_duration(), Some(0.5));
        }
        #[cfg(any(windows, target_os = "linux"))]
        assert!((manifest().files[0].duration_seconds.unwrap() - 4.0).abs() < 1e-8); // no decoder fallback
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn running_layer_only_reports_loss_on_a_recorded_canvas() {
        let timeline = Arc::new(Timeline::default());
        let epoch = Time::from_nanos(0);
        let now = epoch.add_ticks(1, 30);
        let mut clock = super::super::pause::RecordingClock::new(epoch, [30].into_iter());
        clock.recorded_canvases.push(CanvasId::Main);
        timeline.track_on_air();
        timeline.set_on_air(CanvasId::Main, ["screen"], epoch);
        timeline.set_on_air(CanvasId::Vertical, ["camera"], epoch);
        let live: Live<inert::Inert> = Live {
            run: SourceRun::Running,
            video: Some(Video {
                slot: Arc::new(FrameSlot::new(timeline.clone())),
                width: 64,
                height: 64,
                fps: 30,
            }),
            ..Live::failed(serde_json::Value::Null, String::new())
        };
        live.video.as_ref().unwrap().slot.push((), epoch);
        observe_layer(
            &clock,
            &timeline,
            "camera",
            &live,
            Some("capture stopped"),
            now,
        );
        let snapshot = || {
            clock
                .recovery
                .snapshot(&clock.state.read(), epoch, epoch.add_ticks(10, 30))
        };
        assert_eq!(snapshot().incident_count, 0);
        // The recorded canvas switches to the same layer. Only now does a
        // capture failure affect that take, independently of the other canvas.
        timeline.set_on_air(CanvasId::Main, ["camera"], now);
        observe_layer(
            &clock,
            &timeline,
            "camera",
            &live,
            Some("capture stopped"),
            now,
        );
        let snapshot = snapshot();
        assert_eq!(snapshot.incident_count, 1);
        assert_eq!(snapshot.incidents[0].owner_id, "camera");
    }

    #[test]
    fn live_and_manifest_share_recovery_slots_through_pause_split_and_stop() {
        use isocast_protocol::manifest::{
            VideoRecoveryScope as Scope, VideoRecoveryState as Phase,
        };
        let setup = empty_engine_setup();
        let epoch = Time::from_nanos(1_000_000_000);
        let tick = |i| epoch.add_ticks(i, 30);
        let clock = Arc::new(crate::record::pause::RecordingClock::new(
            epoch,
            [30].into_iter(),
        ));
        let control = SessionControl::default();
        control.begin_recording(epoch, clock.clone());
        let formats = Formats {
            video: Default::default(),
            audio: Default::default(),
            stinger_audio: false,
            cameras: Default::default(),
            recording: 1,
        };
        let mut take = Take::begin(
            plan_take(&setup, &formats, Path::new("."), 1).unwrap(),
            epoch,
            Local::now(),
        );
        let shared = Shared::new(epoch);
        let s = clock
            .recovery
            .interrupted(
                (Scope::Source, "bars"),
                30,
                tick(12),
                tick(13),
                VideoFaultKind::CaptureStopped,
                "capture ended",
            )
            .unwrap();
        assert_eq!(
            clock.recovery.interrupted(
                (Scope::Source, "bars"),
                30,
                tick(13),
                tick(14),
                VideoFaultKind::CaptureStopped,
                "duplicate"
            ),
            Some(s)
        );
        let attempt = clock.recovery.begin_attempt(s, tick(14), epoch).unwrap();
        let pause = clock.change(true, tick(20), None).unwrap();
        assert_eq!(pause, tick(21));
        let o = clock
            .recovery
            .interrupted(
                (Scope::Output, PROGRAM),
                30,
                tick(25),
                tick(25),
                VideoFaultKind::StorageFailed,
                "write failed",
            )
            .unwrap();
        clock.recovery.ended_early(o, tick(25));
        let status = |take: &Take, now| {
            live_status(&take.plans, vec![], &shared, now, &clock)
                .video_recovery
                .unwrap()
        };
        let paused = status(&take, tick(30));
        assert_eq!(
            (paused.incidents[0].state, paused.incidents[0].lost_slots),
            (Phase::Recovering, 9)
        );
        assert_eq!(paused.incidents[1].lost_slots, 0);
        assert_eq!(clock.change(false, tick(50), None).unwrap(), tick(51));
        clock.recovery.finish_attempt(attempt, tick(60), true);
        clock.recovery.finish_attempt(attempt, tick(61), true); // late old callback
        assert!(clock.recovery.begin_attempt(o, tick(61), epoch).is_err());
        let stop = tick(80) + Duration::from_millis(3);
        shared.stop_at(stop);
        control.end_recording(stop);
        take.end = Some(stop);
        let finalized = |take| {
            take_manifest(
                &inert::Inert::default(),
                &setup,
                take,
                SessionStatus::Failed,
                &[],
                &[],
                Some(&control),
                &[],
                &formats.cameras,
            )
            .video_recovery
            .unwrap()
        };
        let live = status(&take, tick(150)); // finalizers cannot extend the gap
        assert_eq!(finalized(&take), live);
        assert_eq!(live.incident_count, 2);
        let (source, output) = (&live.incidents[0], &live.incidents[1]);
        assert_eq!(
            (
                source.scope,
                source.owner_id.as_str(),
                source.state,
                source.first_lost_slot,
                source.end_slot_exclusive,
                source.lost_slots
            ),
            (Scope::Source, "bars", Phase::Resumed, 12, 30, 18)
        );
        assert_eq!(
            (
                output.scope,
                output.owner_id.as_str(),
                output.state,
                output.first_lost_slot,
                output.end_slot_exclusive,
                output.lost_slots
            ),
            (Scope::Output, PROGRAM, Phase::EndedEarly, 21, 51, 30)
        );
        let mut next = Take::begin(
            plan_take(&setup, &formats, Path::new("."), 2).unwrap(),
            tick(70),
            Local::now(),
        );
        next.end = Some(stop);
        let split = status(&next, tick(150));
        assert_eq!(split, finalized(&next));
        assert_eq!(split.incident_count, 1);
        assert_eq!(
            (
                split.incidents[0].incident_id,
                split.incidents[0].first_lost_slot,
                split.incidents[0].lost_slots
            ),
            (o, 0, 11)
        );
    }

    #[test]
    fn covered_microphone_audio_cannot_escape_by_reducing_its_offset() {
        let mut setup = Setup::from_json(
            r#"{
            "version": 1, "name": "t", "canvas": {"width": 64, "height": 64, "fps": 30},
            "sources": [{"id":"mic","kind":"microphone","device":"fake-mic","audio":{"offset_ms":1500}}],
            "scenes": [{"id":"live"}],
            "recording": {"folder": "/nonexistent/isocast-engine-test",
                "program": {"encoder": {"codec":"hevc"}, "audio":["mic"]}}
        }"#,
        )
        .unwrap();
        let (tx, rx) = sync_channel(1);
        let platform = inert::Inert {
            microphone: Some(Arc::new(move |_, sink| {
                tx.send(sink).unwrap();
                Ok(1)
            })),
            ..Default::default()
        };
        let engine = Engine::start(&platform, &setup, None, None).unwrap();
        let timeout = Duration::from_secs(3);
        let sink = rx.recv_timeout(timeout).unwrap();
        assert!(engine.wait_sources(&["mic".into()], engine.reconcile_gen(), timeout));
        let program = engine
            .program_tap_source()
            .tap_inner(256, Arc::new(AtomicU64::new(0)), false)
            .unwrap();
        let routes = engine.inner.state.read().sources["mic"]
            .audio
            .as_ref()
            .unwrap()
            .routes
            .clone();
        let (iso, raw) = sync_channel(2);
        routes.add_counted(iso.into(), 0, platform.now(), None, None, true);
        let control = &engine.inner.control;
        // A word already queued before On is still waiting to play after
        // Off. The raw track proves the reader accepted it before the cut.
        (sink.samples)(&[0.375; 480], platform.now());
        let Packet::Audio {
            samples,
            pts: before,
            ..
        } = raw.recv_timeout(timeout).unwrap()
        else {
            panic!("expected the earlier ISO audio");
        };
        assert_eq!(samples[0], 0.375);
        control.cover.on(platform.now(), true);
        (sink.samples)(&[0.5; 480], platform.now());
        let Packet::Audio { samples, pts, .. } = raw.recv_timeout(timeout).unwrap() else {
            panic!("expected ISO audio");
        };
        assert_eq!(samples[0], 0.5);
        setup.sources[0].audio.offset_ms = 0;
        control.set_audio(&setup);
        control.cover.off(platform.now());
        assert!(platform.now() < before, "the offset must still be pending");
        loop {
            if let Packet::Audio {
                samples, pts: at, ..
            } = program.packets.recv_timeout(timeout).unwrap()
            {
                assert!(
                    samples.iter().all(|s| *s == 0.0),
                    "buffered or covered speech escaped at {at:?}"
                );
                if at >= pts + Duration::from_millis(10) {
                    break;
                }
            }
        }
    }

    /// A capture that disconnects and reopens keeps its audio routes, so
    /// recording file tracks (not only the program mix) get audio again.
    #[test]
    fn audio_routes_survive_capture_reconnect() {
        let setup = Setup::from_json(
            r#"{
            "version": 1, "name": "t", "canvas": {"width": 64, "height": 64, "fps": 30},
            "sources": [{"id":"mic","kind":"microphone","device":"fake-mic"}],
            "scenes": [{"id":"live"}],
            "recording": {"folder": "/nonexistent/isocast-engine-test",
                "program": {"encoder": {"codec":"hevc"}, "audio":["mic"]}}
        }"#,
        )
        .unwrap();
        let (sinks_tx, sinks_rx) = mpsc::channel::<crate::AudioSink>();
        let opens = Arc::new(AtomicU64::new(0));
        let mut platform = inert::Inert::default();
        let hook_clock = platform.clone();
        let hook_opens = opens.clone();
        platform.microphone = Some(Arc::new(move |_, sink| {
            if hook_opens.fetch_add(1, Ordering::SeqCst) == 0 {
                // Let Engine::start finish without waiting for its frame timeout.
                (sink.samples)(&[0.25; 480], hook_clock.now());
            }
            sinks_tx.send(sink).unwrap();
            Ok(1)
        }));
        let engine = Engine::start(&platform, &setup, None, None).unwrap();
        let wait_for = |pred: &dyn Fn() -> bool, what: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for {what}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        wait_for(
            &|| {
                opens.load(Ordering::SeqCst) == 1
                    && engine
                        .sources()
                        .iter()
                        .any(|s| s.source == "mic" && s.state == SourceRun::Running)
            },
            "mic running",
        );
        let routes = engine.inner.state.read().sources["mic"]
            .audio
            .as_ref()
            .unwrap()
            .routes
            .clone();
        // A recording-style raw audio route, as an ISO file would add.
        let (tx, rx) = sync_channel(8);
        let missed = Arc::new(AtomicU64::new(0));
        let key = routes.add_counted(tx.into(), 0, platform.now(), None, Some(missed), true);
        *engine.inner.audio_stops.lock() = Some(Vec::new());

        let first = sinks_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        (first.samples)(&[0.25; 480], platform.now());
        let first_packet = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("the file route receives audio before the disconnect");
        let Packet::Audio { samples, .. } = first_packet else {
            panic!("expected audio on the file route");
        };
        assert_eq!(samples[0], 0.25);

        // The capture disconnects; housekeeping reports the loss and retries.
        (first.stopped)("PipeWire capture: audio stream disconnected".into());
        wait_for(
            &|| {
                engine
                    .sources()
                    .iter()
                    .any(|s| s.source == "mic" && s.state == SourceRun::Failed)
            },
            "mic failed",
        );
        {
            let stops = engine.inner.audio_stops.lock();
            let stops = stops.as_ref().unwrap();
            assert_eq!(stops.len(), 1, "{stops:?}");
            assert_eq!(stops[0].resumed, None);
        }
        // Jump past the retry interval instead of sleeping five seconds.
        platform
            .clock_offset_ns
            .fetch_add(6_000_000_000, Ordering::Relaxed);
        wait_for(
            &|| {
                opens.load(Ordering::SeqCst) == 2
                    && engine
                        .sources()
                        .iter()
                        .any(|s| s.source == "mic" && s.state == SourceRun::Running)
            },
            "mic reopened",
        );
        let reopened = engine.inner.state.read().sources["mic"]
            .audio
            .as_ref()
            .unwrap()
            .routes
            .clone();
        assert!(
            Arc::ptr_eq(&routes, &reopened),
            "a reopened capture must keep the routes ISO files and the mix use"
        );
        assert!(
            engine.recording_uses("mic"),
            "a reopened capture still feeding a recording route must be re-pinned"
        );

        let second = sinks_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        (second.samples)(&[0.5; 480], platform.now());
        // Drain an already-queued pre-disconnect block if one is left.
        loop {
            let packet = rx
                .recv_timeout(Duration::from_secs(3))
                .expect("the file route receives audio after the reconnect");
            if let Packet::Audio { samples, .. } = packet
                && samples.first() == Some(&0.5)
            {
                break;
            }
        }
        wait_for(
            &|| {
                engine
                    .inner
                    .audio_stops
                    .lock()
                    .as_ref()
                    .unwrap()
                    .first()
                    .is_some_and(|stop| stop.resumed.is_some())
            },
            "audio stop marked resumed",
        );
        assert!(
            engine
                .inner
                .audio_stops
                .lock()
                .as_ref()
                .unwrap()
                .first()
                .is_some_and(|stop| stop.resumed_routes.is_some()),
            "reused routes report the file tracks resumed too"
        );
        routes.remove(key);
        engine.release_pins();
        assert!(!engine.recording_uses("mic"));
        engine.stop();
    }

    #[test]
    fn retained_routes_reuse_only_matching_channel_counts() {
        let routes = Arc::new(Routes::<()>::default());
        let retained = |channels| RetainedAudioRoutes {
            routes: routes.clone(),
            channels,
        };
        assert!(retained(1).reuse_for(Some(1)).is_some());
        assert!(retained(1).reuse_for(Some(2)).is_none());
        assert!(retained(1).reuse_for(None).is_none());
    }

    /// A reopened capture whose channel count changed must not feed its new
    /// interleaved layout into the old ISO/file route; program audio still
    /// recovers through a fresh route and mix input.
    #[test]
    fn changed_channel_reconnect_uses_fresh_routes_and_recovers_program() {
        let setup = Setup::from_json(
            r#"{
            "version": 1, "name": "t", "canvas": {"width": 64, "height": 64, "fps": 30},
            "sources": [{"id":"mic","kind":"microphone","device":"fake-mic"}],
            "scenes": [{"id":"live"}],
            "recording": {"folder": "/nonexistent/isocast-engine-test",
                "program": {"encoder": {"codec":"hevc"}, "audio":["mic"]}}
        }"#,
        )
        .unwrap();
        let (sinks_tx, sinks_rx) = mpsc::channel::<(
            crate::SamplesCallback,
            Box<dyn Fn(String) + Send + Sync>,
            u32,
        )>();
        let opens = Arc::new(AtomicU64::new(0));
        let mut platform = inert::Inert::default();
        let hook_clock = platform.clone();
        let hook_opens = opens.clone();
        platform.microphone = Some(Arc::new(move |_, sink| {
            let crate::AudioSink {
                samples, stopped, ..
            } = sink;
            let n = hook_opens.fetch_add(1, Ordering::SeqCst);
            let channels = if n == 1 { 2 } else { 1 };
            if n == 0 {
                samples(&[0.25; 480], hook_clock.now());
            }
            sinks_tx.send((samples, stopped, channels)).unwrap();
            Ok(channels)
        }));
        let engine = Engine::start(&platform, &setup, None, None).unwrap();
        let wait_for = |pred: &dyn Fn() -> bool, what: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for {what}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        wait_for(
            &|| {
                opens.load(Ordering::SeqCst) == 1
                    && engine
                        .sources()
                        .iter()
                        .any(|s| s.source == "mic" && s.state == SourceRun::Running)
            },
            "mic running",
        );
        let old_routes = engine.inner.state.read().sources["mic"]
            .audio
            .as_ref()
            .unwrap()
            .routes
            .clone();
        let (tx, rx) = sync_channel(8);
        let missed = Arc::new(AtomicU64::new(0));
        let key = old_routes.add_counted(tx.into(), 0, platform.now(), None, Some(missed), true);
        let program = engine
            .program_tap_source()
            .tap_inner(256, Arc::new(AtomicU64::new(0)), false)
            .unwrap();
        *engine.inner.audio_stops.lock() = Some(Vec::new());

        let (first_samples, first_stopped, first_channels) =
            sinks_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(first_channels, 1);
        first_samples(&[0.25; 480], platform.now());
        let Packet::Audio { samples, .. } = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("old route receives audio before reconnect")
        else {
            panic!("expected audio on the old route");
        };
        assert_eq!(samples.len(), 480);

        first_stopped("PipeWire capture: audio stream disconnected".into());
        wait_for(
            &|| {
                engine
                    .sources()
                    .iter()
                    .any(|s| s.source == "mic" && s.state == SourceRun::Failed)
            },
            "mic failed",
        );
        // Expire the retry timer without jumping the engine clock.
        engine
            .inner
            .state
            .lock()
            .sources
            .get_mut("mic")
            .unwrap()
            .retry_after = Some(platform.now());
        wait_for(
            &|| {
                opens.load(Ordering::SeqCst) == 2
                    && engine
                        .sources()
                        .iter()
                        .any(|s| s.source == "mic" && s.state == SourceRun::Running)
            },
            "mic reopened with changed channels",
        );
        let status = engine
            .sources()
            .into_iter()
            .find(|s| s.source == "mic")
            .unwrap();
        assert_eq!(status.channels, Some(2));
        let new_routes = engine.inner.state.read().sources["mic"]
            .audio
            .as_ref()
            .unwrap()
            .routes
            .clone();
        assert!(
            !Arc::ptr_eq(&old_routes, &new_routes),
            "a changed channel count must not reuse the old routes"
        );

        let (second_samples, second_stopped, second_channels) =
            sinks_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(second_channels, 2);
        // Drain queued silence so the bounded 256-block tap cannot drop the
        // new audio, and repeat 20 ms blocks (past the 5 ms fade-in) every
        // 50 ms (past AudioClock's 2 ms jump threshold) so one scheduler
        // stall past MIX_DELAY cannot lose a lone block.
        while program.packets.recv_timeout(Duration::ZERO).is_ok() {}
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut next_send = std::time::Instant::now();
        let mut heard = false;
        while std::time::Instant::now() < deadline && !heard {
            if std::time::Instant::now() >= next_send {
                second_samples(&[0.75; 1920], platform.now());
                next_send = std::time::Instant::now() + Duration::from_millis(50);
            }
            let wait = next_send
                .min(deadline)
                .saturating_duration_since(std::time::Instant::now());
            if let Ok(Packet::Audio { samples, .. }) = program.packets.recv_timeout(wait)
                && samples.iter().any(|s| *s > 0.6)
            {
                heard = true;
            }
        }
        assert!(heard, "program mix must recover with the new stereo input");
        assert!(
            matches!(
                rx.recv_timeout(Duration::from_millis(100)),
                Err(RecvTimeoutError::Timeout)
            ),
            "the old ISO/file route must not receive the reopened stereo layout"
        );
        {
            let stops = engine.inner.audio_stops.lock();
            let stops = stops.as_ref().unwrap();
            assert_eq!(stops.len(), 1);
            assert!(
                stops[0].resumed.is_some(),
                "program audio must report resumed"
            );
            assert_eq!(
                stops[0].resumed_routes, None,
                "the old file routes did not resume with changed channels"
            );
        }

        // Returning to the original one-channel layout after another loss is
        // a fresh route table too, never the retired mono or stereo one.
        second_stopped("second disconnect".into());
        wait_for(
            &|| {
                engine
                    .sources()
                    .iter()
                    .any(|s| s.source == "mic" && s.state == SourceRun::Failed)
            },
            "mic failed again",
        );
        engine
            .inner
            .state
            .lock()
            .sources
            .get_mut("mic")
            .unwrap()
            .retry_after = Some(platform.now());
        wait_for(
            &|| {
                opens.load(Ordering::SeqCst) == 3
                    && engine
                        .sources()
                        .iter()
                        .any(|s| s.source == "mic" && s.state == SourceRun::Running)
            },
            "mic reopened back on one channel",
        );
        let status = engine
            .sources()
            .into_iter()
            .find(|s| s.source == "mic")
            .unwrap();
        assert_eq!(status.channels, Some(1));
        let restored_routes = engine.inner.state.read().sources["mic"]
            .audio
            .as_ref()
            .unwrap()
            .routes
            .clone();
        assert!(
            !Arc::ptr_eq(&old_routes, &restored_routes)
                && !Arc::ptr_eq(&new_routes, &restored_routes),
            "returning to one channel must not reuse either old route table"
        );
        let (third_samples, _, third_channels) =
            sinks_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(third_channels, 1);
        while program.packets.recv_timeout(Duration::ZERO).is_ok() {}
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut next_send = std::time::Instant::now();
        let mut heard = false;
        while std::time::Instant::now() < deadline && !heard {
            if std::time::Instant::now() >= next_send {
                third_samples(&[0.9; 960], platform.now());
                next_send = std::time::Instant::now() + Duration::from_millis(50);
            }
            let wait = next_send
                .min(deadline)
                .saturating_duration_since(std::time::Instant::now());
            if let Ok(Packet::Audio { samples, .. }) = program.packets.recv_timeout(wait)
                && samples.iter().any(|s| *s > 0.8)
            {
                heard = true;
            }
        }
        assert!(
            heard,
            "program mix must recover after returning to one channel"
        );
        assert!(
            matches!(
                rx.recv_timeout(Duration::from_millis(100)),
                Err(RecvTimeoutError::Timeout)
            ),
            "the ended ISO route must stay silent after returning to one channel"
        );
        {
            let stops = engine.inner.audio_stops.lock();
            let stops = stops.as_ref().unwrap();
            assert_eq!(stops.len(), 2);
            assert!(
                stops[1].resumed.is_some(),
                "program audio must report the second resume"
            );
            assert_eq!(
                stops[1].resumed_routes, None,
                "the ended ISO route stays ended across repeated layout changes"
            );
        }

        old_routes.remove(key);
        engine.stop();
    }

    /// While healthy, an ISO microphone is pinned against a device/channel
    /// edit; after the capture fails and unpins, changing it to stereo
    /// reopens with fresh routes and program recovery, not old ISO routes.
    #[test]
    fn failed_pinned_microphone_channel_edit_reopens_with_fresh_routes() {
        let setup = Setup::from_json(
            r#"{
            "version": 1, "name": "t", "canvas": {"width": 64, "height": 64, "fps": 30},
            "sources": [
                {"id":"bars","kind":"test_pattern","width":64,"height":64,"fps":30},
                {"id":"mic","kind":"microphone","device":"fake-mic","channels":[1]}
            ],
            "scenes": [{"id":"main","items":[{"source":"bars","rect":{"x":0,"y":0,"width":64,"height":64}}]}],
            "recording": {"folder": "/nonexistent/isocast-engine-test",
                "program": {"encoder": {"codec":"hevc"}, "audio":["mic"]},
                "iso": {"enabled":true,"sources":["bars"],"audio":["mic"],"encoder":{"codec":"hevc"}}}
        }"#,
        )
        .unwrap();
        type StopFn = Box<dyn Fn(String) + Send + Sync>;
        let stops: Arc<Lock<HashMap<String, StopFn>>> = Arc::default();
        let hook_stops = stops.clone();
        let (sinks_tx, sinks_rx) = mpsc::channel::<(crate::SamplesCallback, u32)>();
        let opens = Arc::new(AtomicU64::new(0));
        let warnings: Arc<Lock<Vec<String>>> = Arc::default();
        let mut platform = inert::Inert::default();
        let hook_clock = platform.clone();
        let hook_opens = opens.clone();
        platform.microphone = Some(Arc::new(move |device, sink| {
            let crate::AudioSink {
                samples, stopped, ..
            } = sink;
            let n = hook_opens.fetch_add(1, Ordering::SeqCst);
            let channels = match device {
                "fake-mic" => 1,
                "fake-mic-stereo" => 2,
                other => anyhow::bail!("no microphone matches {other:?}"),
            };
            if n == 0 {
                samples(&[0.25; 480], hook_clock.now());
            }
            hook_stops.lock().insert(device.to_string(), stopped);
            sinks_tx.send((samples, channels)).unwrap();
            Ok(channels)
        }));
        let on_event: OnEngineEvent = Arc::new({
            let warnings = warnings.clone();
            move |event| {
                if let EngineEvent::Warning(message) = event {
                    warnings.lock().push(message);
                }
            }
        });
        let engine = Engine::start(&platform, &setup, None, Some(on_event)).unwrap();
        let wait_for = |pred: &dyn Fn() -> bool, what: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for {what}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        let mic_status = || {
            engine
                .sources()
                .into_iter()
                .find(|s| s.source == "mic")
                .unwrap()
        };
        wait_for(
            &|| opens.load(Ordering::SeqCst) == 1 && mic_status().state == SourceRun::Running,
            "mic running",
        );
        assert_eq!(mic_status().channels, Some(1));
        engine.inner.state.lock().pins.push("mic".into());
        assert!(engine.recording_uses("mic"));

        let old_routes = engine.inner.state.read().sources["mic"]
            .audio
            .as_ref()
            .unwrap()
            .routes
            .clone();
        let (tx, rx) = sync_channel(8);
        let missed = Arc::new(AtomicU64::new(0));
        let key = old_routes.add_counted(tx.into(), 0, platform.now(), None, Some(missed), true);
        let program = engine
            .program_tap_source()
            .tap_inner(256, Arc::new(AtomicU64::new(0)), false)
            .unwrap();
        *engine.inner.audio_stops.lock() = Some(Vec::new());
        let (first_samples, first_channels) =
            sinks_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(first_channels, 1);
        first_samples(&[0.25; 480], platform.now());
        let Packet::Audio { samples, .. } = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("old route receives audio before edit")
        else {
            panic!("expected audio on the old route");
        };
        assert_eq!(samples.len(), 480);

        let mut edited = setup.clone();
        if let SourceKind::Microphone(mic) = &mut edited
            .sources
            .iter_mut()
            .find(|s| s.id == "mic")
            .unwrap()
            .kind
        {
            mic.device = "fake-mic-stereo".into();
            mic.channels = Some(vec![1, 2]);
        }
        engine.update(&edited, 1).unwrap();
        wait_for(
            &|| {
                warnings
                    .lock()
                    .iter()
                    .any(|w| w.contains("mic: the recording keeps the source as it was"))
            },
            "healthy pin warning",
        );
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert_eq!(mic_status().channels, Some(1));

        let stop = stops.lock().remove("fake-mic").unwrap();
        stop("device unplugged".into());
        // The deferred edit applies as soon as the failed source unpins.
        wait_for(
            &|| opens.load(Ordering::SeqCst) == 2 && mic_status().state == SourceRun::Running,
            "queued stereo edit opened after failure",
        );
        assert!(!engine.recording_uses("mic"));
        assert_eq!(mic_status().channels, Some(2));
        let new_routes = engine.inner.state.read().sources["mic"]
            .audio
            .as_ref()
            .unwrap()
            .routes
            .clone();
        assert!(
            !Arc::ptr_eq(&old_routes, &new_routes),
            "a stereo replacement must not reuse the old mono routes"
        );

        let (second_samples, second_channels) =
            sinks_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(second_channels, 2);
        // Drain queued silence and keep feeding 20 ms blocks every 50 ms so
        // the bounded 256-block tap or a stall past MIX_DELAY cannot drop a
        // lone block under parallel test load.
        while program.packets.recv_timeout(Duration::ZERO).is_ok() {}
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut next_send = std::time::Instant::now();
        let mut heard = false;
        while std::time::Instant::now() < deadline && !heard {
            if std::time::Instant::now() >= next_send {
                second_samples(&[0.75; 1920], platform.now());
                next_send = std::time::Instant::now() + Duration::from_millis(50);
            }
            let wait = next_send
                .min(deadline)
                .saturating_duration_since(std::time::Instant::now());
            if let Ok(Packet::Audio { samples, .. }) = program.packets.recv_timeout(wait)
                && samples.iter().any(|s| *s > 0.6)
            {
                heard = true;
            }
        }
        assert!(
            heard,
            "program mix must recover with the stereo replacement"
        );
        assert!(
            matches!(
                rx.recv_timeout(Duration::from_millis(100)),
                Err(RecvTimeoutError::Timeout)
            ),
            "the old mono ISO/file route must not receive the stereo replacement"
        );
        let stops = engine.inner.audio_stops.lock();
        let stops = stops.as_ref().unwrap();
        assert_eq!(stops.len(), 1);
        assert!(
            stops[0].resumed.is_some(),
            "program audio must report resumed"
        );
        assert_eq!(
            stops[0].resumed_routes, None,
            "the old mono file route did not resume with the stereo replacement"
        );

        old_routes.remove(key);
        engine.stop();
    }

    #[test]
    fn scene_audio_reaches_only_the_independent_canvas_showing_it() {
        let setup = Setup::from_json(
            r#"{
            "version": 1, "name": "t", "canvas": {"width": 64, "height": 64, "fps": 30},
            "vertical": {"width": 64, "height": 64, "follow_main": false},
            "sources": [{"id": "beat", "kind": "tone", "audio": {"follow_scene": true}}],
            "scenes": [
                {"id": "quiet"},
                {"id": "solo", "vertical": {"items": [{"source": "beat"}]}}
            ],
            "recording": {"folder": "/nonexistent/isocast-engine-test",
                "program": {"encoder": {"codec": "hevc"}, "audio": ["beat"]}}
        }"#,
        )
        .unwrap();
        let platform = inert::Inert::default();
        let engine = Engine::start(&platform, &setup, None, None).unwrap();
        let main = engine
            .program_tap_source()
            .tap_inner(256, Arc::default(), false)
            .unwrap();
        let vertical = engine
            .canvas_tap_source(CanvasId::Vertical)
            .unwrap()
            .tap_inner(256, Arc::default(), false)
            .unwrap();
        let at = platform.now();
        engine
            .switch_canvas_scene(CanvasId::Vertical, at, "solo".into(), Transition::default())
            .unwrap();
        // The synthetic source beeps for 100 ms every second. Allow two
        // pulses in case the first elapsed while the engine was starting.
        let timeout = Duration::from_secs(3);
        let heard = (0..200)
            .find_map(|_| {
                let Packet::Audio { pts, samples, .. } =
                    vertical.packets.recv_timeout(timeout).unwrap()
                else {
                    return None;
                };
                (pts >= at && samples.iter().any(|s| s.abs() > 0.25)).then_some(pts)
            })
            .expect("the vertical arrangement should play the tone");
        let peaks = engine.take_extra_program_peaks();
        assert_eq!(peaks.len(), 1);
        assert_eq!(peaks[0].0, CanvasId::Vertical);
        assert!(
            peaks[0].1.is_some_and(|peak| peak > -13.0),
            "the tone should reach Mic watch: {peaks:?}"
        );
        loop {
            if let Packet::Audio { pts, samples, .. } = main.packets.recv_timeout(timeout).unwrap()
            {
                assert!(
                    samples.iter().all(|s| *s == 0.0),
                    "tone leaked into the main program"
                );
                if pts >= heard {
                    break;
                }
            }
        }
        // ISO tracks attach directly to this reader, independently of
        // either canvas's program mix.
        let (tx, rx) = sync_channel(4);
        let source = engine.inner.state.read().sources["beat"]
            .audio
            .as_ref()
            .unwrap()
            .routes
            .clone();
        let key = source.add(tx, 0, platform.now(), None);
        engine
            .switch_canvas_scene(
                CanvasId::Vertical,
                platform.now(),
                "quiet".into(),
                Transition::default(),
            )
            .unwrap();
        let quiet = platform.now();
        assert!((0..200).any(|_| matches!(rx.recv_timeout(timeout).unwrap(),
            Packet::Audio { pts, samples, .. } if pts >= quiet && samples.iter().any(|s| s.abs() > 0.25)
        )), "an off-air ISO must still get the tone");
        source.remove(key);
    }

    #[test]
    fn immediate_stop_wakes_reconciler_waiters() {
        let setup = empty_engine_setup();
        let timeout = Duration::from_secs(5);
        for attempt in 1..=8 {
            let engine = Engine::start(&inert::Inert::default(), &setup, None, None).unwrap();
            let inner = engine.inner.clone();
            // Model a reconciler preempted after checking `stopping`, before parking.
            let mut wanted = inner.wanted.lock();
            assert!(!inner.stopping.load(Ordering::SeqCst));
            let (done, stopped) = mpsc::channel();
            let worker = thread::spawn(move || {
                engine.stop();
                done.send(()).unwrap();
            });
            let deadline = std::time::Instant::now() + timeout;
            while !inner.stopping.load(Ordering::SeqCst) {
                assert!(std::time::Instant::now() < deadline, "stop never started");
                thread::yield_now();
            }
            let wake = wanted.wait_for(&inner.wake, timeout);
            drop(wanted);
            assert!(!wake.timed_out(), "missed stop wakeup on attempt {attempt}");
            stopped.recv_timeout(timeout).expect("stop did not return");
            worker.join().unwrap();
        }
    }

    /// `stop` ends every monitor stream before it returns (its worker owns a
    /// native encoder that must be gone before the process exits), and a
    /// monitor asked for afterwards is refused rather than started on a
    /// stopped engine.
    #[test]
    fn stop_ends_monitor_streams_and_refuses_new_ones() {
        use isocast_protocol::api::{H264Profile, frames};

        let engine =
            Engine::start(&inert::Inert::default(), &empty_engine_setup(), None, None).unwrap();
        let feed = engine
            .frames(PROGRAM, None, 30, H264Profile::High)
            .expect("a running engine streams its program");

        engine.stop();
        // Already there: stop joined the worker that sent it.
        let end = feed
            .records
            .try_iter()
            .map(|(_, record)| frames::Record::read(&mut &record[..]).unwrap().unwrap())
            .find(|record| record.kind == frames::END)
            .expect("the monitor heard the stream end before stop returned");
        let why = String::from_utf8(end.payload).unwrap();
        assert!(why.contains("engine stopped"), "ended with {why:?}");

        match engine.frames(PROGRAM, None, 30, H264Profile::High) {
            Ok(_) => panic!("a monitor started on a stopped engine"),
            Err(why) => assert_eq!(why, "engine stopped"),
        }
    }

    /// A setup showing one window source, which the inert platform says
    /// has nothing chosen.
    fn one_window() -> Setup {
        Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "terminal"
kind = "window"
app = "foot"
[[scenes]]
id = "main"
[[scenes.items]]
id = "terminal"
source = "terminal"
rect = { x = 0, y = 0, width = 64, height = 64 }
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap()
    }

    /// A window source with nothing chosen for it waits for `screen_pick`,
    /// naming the command, instead of failing like a missing device.
    #[test]
    fn a_window_with_nothing_chosen_waits_for_a_pick() {
        let setup = one_window();
        let engine = Engine::start(&inert::Inert::default(), &setup, None, None).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let status = loop {
            let status = engine
                .sources()
                .into_iter()
                .find(|s| s.source == "terminal");
            match status {
                Some(status) if status.state != SourceRun::Opening => break status,
                _ if std::time::Instant::now() > deadline => panic!("terminal never left opening"),
                _ => thread::sleep(Duration::from_millis(10)),
            }
        };
        engine.stop();
        assert_eq!(status.state, SourceRun::WaitingForPermission);
        assert!(status.needs_pick);
        assert_eq!(
            status.error.as_deref(),
            Some(
                "source \"terminal\": no window is chosen for it yet; choose one with `isocast \
                 screen pick terminal` (method `screen_pick`)"
            )
        );
    }

    /// A screen chosen again while a recording keeps its source reopens
    /// the source when the recording ends, not before.
    #[test]
    fn a_source_a_recording_keeps_reopens_when_it_ends() {
        let engine = Engine::start(&inert::Inert::default(), &one_window(), None, None).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !engine.sources().iter().any(|s| s.needs_pick) {
            assert!(
                std::time::Instant::now() < deadline,
                "terminal never settled"
            );
            thread::sleep(Duration::from_millis(10));
        }
        {
            let mut state = engine.inner.state.lock();
            state.pins.push("terminal".into());
            // Tells the kept one from its successor.
            state.sources.get_mut("terminal").unwrap().detail = Some("kept");
        }
        assert!(!engine.reopen("terminal"), "reopened while recorded");
        assert!(
            engine.sources().iter().any(|s| s.needs_pick),
            "closed while recorded"
        );
        engine.release_pins();
        assert!(!engine.recording_uses("terminal"));
        {
            let state = engine.inner.state.lock();
            assert!(state.reopen_after.is_empty());
            // Closed to reopen, or opened again already.
            assert!(
                state
                    .sources
                    .get("terminal")
                    .is_none_or(|live| live.detail != Some("kept"))
            );
        }
        assert!(engine.reopen("terminal"), "deferred with no recording");
        engine.stop();
    }

    fn hiding(apps: &[&str]) -> Setup {
        let mut setup = one_window();
        let apps: Vec<_> = apps
            .iter()
            .map(|id| serde_json::json!({ "id": id }))
            .collect();
        let kind = serde_json::json!({ "kind": "display", "hidden_apps": apps });
        setup.sources[0].kind = serde_json::from_value(kind).unwrap();
        setup
    }

    /// The running source's status, once it runs.
    fn running_screen(engine: &Engine<inert::Inert>) -> SourceStatus {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let status = engine.sources().into_iter().next();
            if let Some(status) = status.filter(|s| s.state == SourceRun::Running) {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the screen never opened"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The capture hears of a hidden app before anything uses the new setup,
    /// and a recording keeps its source.
    #[test]
    fn a_recorded_screen_hides_an_app_without_opening_again() {
        let (tx, rx) = std::sync::mpsc::channel();
        let platform = inert::Inert {
            screen: Some(Arc::new(move |opening, apps| {
                let ids: Vec<String> = apps.iter().map(|app| app.id.clone()).collect();
                tx.send((opening, ids)).unwrap();
            })),
            hides: true,
            ..Default::default()
        };
        let engine = Engine::start(&platform, &hiding(&["com.a"]), None, None).unwrap();
        assert_eq!(running_screen(&engine).warning, None);
        assert_eq!(rx.recv().unwrap(), (true, vec!["com.a".into()]));
        engine.inner.state.lock().pins.push("terminal".into());
        engine.update(&hiding(&["com.a", "com.b"]), 2).unwrap();
        let both = vec!["com.a".into(), "com.b".into()];
        assert_eq!(rx.try_recv(), Ok((false, both)), "before update returned");
        // Another change says nothing about them, and nothing opens again.
        let mut renamed = hiding(&["com.a", "com.b"]);
        renamed.sources[0].name = Some("Desk".into());
        engine.update(&renamed, 3).unwrap();
        engine.release_pins();
        let settled = engine
            .inner
            .wait_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .wanted_gen;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while engine
            .inner
            .wait_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .reconciled_gen
            < settled
        {
            assert!(std::time::Instant::now() < deadline, "never settled");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(rx.try_recv().is_err());
        engine.stop();
    }

    /// One hidden while the screen opens may be in its first pictures.
    #[test]
    fn a_screen_that_opened_with_an_older_list_opens_again() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Lock::new(held);
        let platform = inert::Inert {
            screen: Some(Arc::new(move |_, apps| {
                tx.send(apps.len()).unwrap();
                let _ = held.lock().recv();
            })),
            hides: true,
            ..Default::default()
        };
        let engine = Engine::start(&platform, &hiding(&[]), None, None).unwrap();
        assert_eq!(rx.recv().unwrap(), 0);
        engine.update(&hiding(&["com.a"]), 2).unwrap();
        drop(release);
        assert_eq!(rx.recv().unwrap(), 1, "the first capture was used");
        running_screen(&engine);
        engine.stop();
    }

    #[test]
    fn a_list_from_a_mac_warns_where_apps_cannot_be_hidden() {
        let platform = inert::Inert {
            screen: Some(Arc::new(|_, _| {})),
            ..Default::default()
        };
        let engine = Engine::start(&platform, &hiding(&["com.a", "com.b"]), None, None).unwrap();
        let warning = running_screen(&engine).warning.unwrap();
        assert!(
            warning.starts_with("com.a and com.b would show here: "),
            "{warning}"
        );
        engine.update(&hiding(&[]), 2).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while running_screen(&engine).warning.is_some() {
            assert!(std::time::Instant::now() < deadline, "still warns");
            thread::sleep(Duration::from_millis(10));
        }
        engine.stop();
    }

    /// Scene feeds (`scene:ID` multiview / scene projectors), direct source
    /// leases (`slot_of`), and ISO recording guards all keep a browser source
    /// active even when it is absent from every program canvas.
    #[test]
    fn scene_feeds_and_iso_guard_keep_off_air_browser_active() {
        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "bars"
kind = "test_pattern"
[[sources]]
id = "web"
kind = "browser"
url = "https://example.test/"
shutdown_when_hidden = true
[[scenes]]
id = "on_air"
[[scenes.items]]
id = "bars"
source = "bars"
rect = { x = 0, y = 0, width = 64, height = 64 }
[[scenes]]
id = "off_air"
[[scenes.items]]
id = "web"
source = "web"
rect = { x = 0, y = 0, width = 64, height = 64 }
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();
        let timeline = Arc::new(Timeline::default());
        timeline.set_start(Time::from_nanos(0));
        timeline.track_on_air();
        timeline.set_on_air(CanvasId::Main, ["bars"], Time::from_nanos(1));

        let mut ids = crate::compiled::NodeIds::default();
        let compiled = Arc::new(crate::compiled::compile(
            setup.scenes.clone().into(),
            (64, 64),
            &mut ids,
            None,
            &setup.keyframes,
            &mut |_| None,
        ));
        let scenes = super::super::scenes::ProgramScenes::<()> {
            version: 1,
            revision: 1,
            generation: 1,
            scene_assets: Arc::default(),
            slots: vec![None; compiled.sources.len()],
            configured_screens: vec![false; compiled.sources.len()],
            filters: vec![Arc::from([]); compiled.sources.len()],
            history_frames: vec![0; compiled.sources.len()],
            moving: vec![false; compiled.sources.len()],
            masks: vec![Vec::new(); compiled.sources.len()],
            masking: vec![false; compiled.sources.len()],
            heard: Vec::new(),
            all: Vec::new(),
            shader_transitions: Vec::new(),
            compiled,
            cover: "".into(),
        };
        let now = std::time::Instant::now();
        assert!(!timeline.is_source_active_at("web", now));

        // Watching `scene:off_air` (multiview / scene projector) activates `web`.
        let feeds = SceneFeeds::<()>::new(CanvasId::Main, timeline.clone());
        let (_, start, added) = feeds.want("off_air", 30, (None, None), false).unwrap();
        assert!(start && added);
        feeds.sync_active(Some(&scenes));
        assert!(timeline.is_source_active_at("web", std::time::Instant::now()));

        // Closing the scene feed clears it again.
        feeds.stopped();
        assert!(!timeline.is_source_active_at("web", std::time::Instant::now()));

        // Active ISO recording keeps `web` active until the guard drops.
        let guard = IsoActiveGuard::new(timeline.clone(), ["web"]);
        assert!(timeline.is_source_active_at("web", std::time::Instant::now()));
        drop(guard);
        assert!(!timeline.is_source_active_at("web", std::time::Instant::now()));
    }

    /// Retrying a failed camera keeps the previous error visible in status
    /// while the retry is in flight, publishes no duplicate event for an
    /// identical failure, publishes when the error changes, and clears the
    /// error once the camera runs.
    #[test]
    fn retrying_a_failed_source_keeps_its_error_without_duplicate_events() {
        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "cam"
kind = "camera"
device = "0x1100deadbeef"
[[scenes]]
id = "main"
[[scenes.items]]
id = "cam"
source = "cam"
rect = { x = 0, y = 0, width = 64, height = 64 }
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();

        let err_a =
            r#"no camera matches "0x1100deadbeef"; cameras: "Elgato 4K S" (id 0x12000000fd900af)"#;
        let err_b = r#"no camera matches "0x1100deadbeef"; cameras: none"#;
        let attempt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (retry_entered_tx, retry_entered_rx) = mpsc::channel();
        let (retry_release_tx, retry_release_rx) = mpsc::channel();
        let retry_release_rx = Arc::new(Lock::new(retry_release_rx));

        let attempt_hook = attempt.clone();
        let platform = inert::Inert::with_camera(move |_device, _sink| {
            let n = attempt_hook.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => anyhow::bail!("{err_a}"),
                1 => {
                    // Hold the first retry open so the test can inspect
                    // status while the retry is actively running.
                    let _ = retry_entered_tx.send(());
                    let _ = retry_release_rx.lock().recv_timeout(Duration::from_secs(5));
                    anyhow::bail!("{err_a}")
                }
                2 => anyhow::bail!("{err_b}"),
                _ => Ok(crate::CaptureFormat {
                    width: 64,
                    height: 64,
                    fps: 30,
                }),
            }
        });

        let events = Arc::new(Lock::new(Vec::<SourceStatus>::new()));
        let on_event: OnEngineEvent = {
            let events = events.clone();
            Arc::new(move |event| {
                if let EngineEvent::Source(status) = event {
                    events.lock().push(status);
                }
            })
        };

        let engine = Engine::start(&platform, &setup, None, Some(on_event)).unwrap();
        let wait_for = |pred: &dyn Fn() -> bool, what: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(std::time::Instant::now() < deadline, "timed out: {what}");
                thread::sleep(Duration::from_millis(10));
            }
        };

        // 1. First open settles to Failed with err_a (events: Opening, Failed).
        wait_for(
            &|| {
                !engine.inner.opening.lock().contains("cam")
                    && events.lock().len() >= 2
                    && engine
                        .sources()
                        .iter()
                        .any(|s| s.source == "cam" && s.state == SourceRun::Failed)
            },
            "initial failure",
        );
        let initial = engine
            .sources()
            .into_iter()
            .find(|s| s.source == "cam")
            .unwrap();
        assert_eq!(initial.state, SourceRun::Failed);
        assert_eq!(
            initial.error.as_deref(),
            Some(format!(r#"source "cam": {err_a}"#).as_str())
        );
        assert_eq!(events.lock().len(), 2);
        assert_eq!(events.lock()[0].state, SourceRun::Opening);
        assert_eq!(events.lock()[1].state, SourceRun::Failed);

        // 2. Trigger retry #1 (returns identical err_a). While in flight,
        // status must stay Failed with err_a and no Opening event may fire.
        reconcile(&engine.inner);
        retry_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("retry 1 entered open");
        let during_retry = engine
            .sources()
            .into_iter()
            .find(|s| s.source == "cam")
            .unwrap();
        assert_eq!(during_retry.state, SourceRun::Failed);
        assert_eq!(
            during_retry.error.as_deref(),
            Some(format!(r#"source "cam": {err_a}"#).as_str())
        );
        assert_eq!(events.lock().len(), 2, "retry must not emit Opening event");

        // Let retry #1 finish with the same error: still no new event.
        retry_release_tx.send(()).unwrap();
        wait_for(
            &|| !engine.inner.opening.lock().contains("cam"),
            "retry 1 finished",
        );
        assert_eq!(
            events.lock().len(),
            2,
            "identical retry failure must not emit a duplicate event"
        );

        // 3. Trigger retry #2 (returns a different error err_b): emits one
        // event with the new error.
        reconcile(&engine.inner);
        wait_for(
            &|| {
                attempt.load(Ordering::SeqCst) >= 3
                    && !engine.inner.opening.lock().contains("cam")
                    && events.lock().len() >= 3
            },
            "retry 2 finished",
        );
        assert_eq!(events.lock().len(), 3);
        assert_eq!(events.lock()[2].state, SourceRun::Failed);
        assert_eq!(
            events.lock()[2].error.as_deref(),
            Some(format!(r#"source "cam": {err_b}"#).as_str())
        );

        // 4. Trigger retry #3 (succeeds): transitions to Running, clears error.
        reconcile(&engine.inner);
        wait_for(
            &|| {
                !engine.inner.opening.lock().contains("cam")
                    && events.lock().len() >= 4
                    && engine
                        .sources()
                        .iter()
                        .any(|s| s.source == "cam" && s.state == SourceRun::Running)
            },
            "retry 3 running",
        );
        let running = engine
            .sources()
            .into_iter()
            .find(|s| s.source == "cam")
            .unwrap();
        assert_eq!(running.state, SourceRun::Running);
        assert_eq!(running.error, None);
        assert_eq!(events.lock().len(), 4);
        assert_eq!(events.lock()[3].state, SourceRun::Running);
        assert_eq!(events.lock()[3].error, None);

        engine.stop();
    }

    /// When a saved camera or microphone moves to a different USB port, the
    /// engine falls back to the unique matching connected device by remembered
    /// name/model, reports a clear warning on SourceStatus, never rewrites the
    /// setup, and never lets a second broken source steal that device.
    #[test]
    fn usb_port_fallback_opens_moved_camera_and_mic_with_warning_and_no_stealing() {
        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "cam-a"
kind = "camera"
device = "0x11000000fd900af"
device_name = "Elgato 4K S"
device_model = "UVC Camera VendorID_4057 ProductID_175"
[[sources]]
id = "cam-b"
kind = "camera"
device = "0x10000000fd900af"
device_name = "Elgato 4K S"
device_model = "UVC Camera VendorID_4057 ProductID_175"
[[sources]]
id = "mic"
kind = "microphone"
device = "AppleUSBAudioEngine:CalDigit, Inc.:CalDigit TS5 Plus Audio - Rear:140000:2"
device_name = "Microphone In"
device_model = "CalDigit TS5 Plus Audio - Rear:2188:6647"
[[scenes]]
id = "main"
items = [
  { source = "cam-a", rect = { x = 0, y = 0, width = 32, height = 64 } },
  { source = "cam-b", rect = { x = 32, y = 0, width = 32, height = 64 } },
]
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
audio = ["mic"]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();

        let opened_cameras = Arc::new(Lock::new(Vec::<String>::new()));
        let opened_mics = Arc::new(Lock::new(Vec::<String>::new()));
        let cam_log = opened_cameras.clone();
        let mic_log = opened_mics.clone();
        let platform = inert::Inert {
            cameras: Some(vec![crate::DeviceIdentity {
                id: "0x12000000fd900af".into(),
                name: "Elgato 4K S".into(),
                model: "UVC Camera VendorID_4057 ProductID_175".into(),
            }]),
            microphones: Some(vec![crate::DeviceIdentity {
                id: "AppleUSBAudioEngine:CalDigit, Inc.:CalDigit TS5 Plus Audio - Rear:240000:2"
                    .into(),
                name: "Microphone In".into(),
                model: "CalDigit TS5 Plus Audio - Rear:2188:6647".into(),
            }]),
            camera: Some(Arc::new(move |device, _sink| {
                cam_log.lock().push(device.to_string());
                if device == "0x12000000fd900af" {
                    Ok(crate::CaptureFormat {
                        width: 64,
                        height: 64,
                        fps: 30,
                    })
                } else {
                    anyhow::bail!("no camera matches {device:?}")
                }
            })),
            microphone: Some(Arc::new({
                let sinks: Lock<Vec<crate::AudioSink>> = Lock::default();
                move |device, sink| {
                    mic_log.lock().push(device.to_string());
                    if device
                        == "AppleUSBAudioEngine:CalDigit, Inc.:CalDigit TS5 Plus Audio - Rear:240000:2"
                    {
                        sinks.lock().push(sink);
                        Ok(2)
                    } else {
                        anyhow::bail!("no microphone matches {device:?}")
                    }
                }
            })),
            ..inert::Inert::default()
        };

        let engine = Engine::start(&platform, &setup, None, None).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let sources = engine.sources();
            let settled = ["cam-a", "cam-b", "mic"].iter().all(|id| {
                sources
                    .iter()
                    .find(|s| s.source == *id)
                    .is_some_and(|s| s.state != SourceRun::Opening)
            });
            if settled {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "sources never settled"
            );
            thread::sleep(Duration::from_millis(10));
        }

        let sources = engine.sources();
        let cams: Vec<_> = sources
            .iter()
            .filter(|s| s.source == "cam-a" || s.source == "cam-b")
            .collect();
        let running_cams: Vec<_> = cams
            .iter()
            .filter(|s| s.state == SourceRun::Running)
            .collect();
        let failed_cams: Vec<_> = cams
            .iter()
            .filter(|s| s.state == SourceRun::Failed)
            .collect();
        assert_eq!(
            running_cams.len(),
            1,
            "exactly one camera claims the moved port: {cams:?}"
        );
        assert_eq!(
            running_cams[0].warning.as_deref(),
            Some("using Elgato 4K S, now at a new port")
        );
        assert_eq!(
            failed_cams.len(),
            1,
            "second camera must not steal it: {cams:?}"
        );
        assert!(
            failed_cams[0]
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("already used by another source"),
            "{:?}",
            failed_cams[0]
        );
        assert_eq!(opened_cameras.lock().as_slice(), ["0x12000000fd900af"]);

        let mic = sources.iter().find(|s| s.source == "mic").unwrap();
        assert_eq!(mic.state, SourceRun::Running);
        assert_eq!(
            mic.warning.as_deref(),
            Some("using Microphone In, now at a new port")
        );
        assert_eq!(
            opened_mics.lock().as_slice(),
            ["AppleUSBAudioEngine:CalDigit, Inc.:CalDigit TS5 Plus Audio - Rear:240000:2"]
        );

        // The setup itself must never be rewritten by the fallback.
        let live_setup = engine.inner.state.read().setup.clone();
        assert_eq!(*live_setup, setup);

        engine.stop();
    }

    /// A pinned ISO source that fails while recording is unpinned so the
    /// normal retry reopens it and device edits apply at once, while a
    /// healthy pinned source stays pinned until the recording ends.
    #[test]
    fn failed_pinned_source_reopens_and_accepts_device_change_while_healthy_pin_stays_pinned() {
        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "cam-a"
kind = "camera"
device = "dev-a"
[[sources]]
id = "cam-b"
kind = "camera"
device = "dev-b"
[[sources]]
id = "cam-c"
kind = "camera"
device = "dev-c"
[[scenes]]
id = "main"
items = [
  { source = "cam-a", rect = { x = 0, y = 0, width = 32, height = 32 } },
  { source = "cam-b", rect = { x = 32, y = 0, width = 32, height = 32 } },
  { source = "cam-c", rect = { x = 0, y = 32, width = 32, height = 32 } },
]
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();

        type StopFn = Box<dyn Fn(String) + Send + Sync>;
        let stops: Arc<Lock<HashMap<String, StopFn>>> = Arc::default();
        let opened: Arc<Lock<Vec<String>>> = Arc::default();
        let cam_a_ready = Arc::new(AtomicBool::new(true));
        let warnings: Arc<Lock<Vec<String>>> = Arc::default();

        let platform = inert::Inert::with_camera({
            let stops = stops.clone();
            let opened = opened.clone();
            let cam_a_ready = cam_a_ready.clone();
            move |device, sink| {
                opened.lock().push(device.to_string());
                if device == "dev-a" && !cam_a_ready.load(Ordering::SeqCst) {
                    anyhow::bail!("no camera matches {device:?}");
                }
                stops.lock().insert(device.to_string(), sink.stopped);
                Ok(crate::CaptureFormat {
                    width: 64,
                    height: 64,
                    fps: 30,
                })
            }
        });

        let graph = Arc::new(std::sync::OnceLock::<std::sync::Weak<Inner<inert::Inert>>>::new());
        let on_event: OnEngineEvent = Arc::new({
            let warnings = warnings.clone();
            let graph = graph.clone();
            move |event| {
                if let EngineEvent::Warning(message) = event {
                    if message.contains("the recording keeps") {
                        // A listener must be able to read the same state as
                        // engine.info(), even during reconciliation.
                        let inner = graph.get().unwrap().upgrade().unwrap();
                        let until = std::time::Instant::now() + Duration::from_secs(1);
                        while inner.state.try_read().is_none() {
                            assert!(
                                std::time::Instant::now() < until,
                                "warning under engine state"
                            );
                            thread::yield_now();
                        }
                    }
                    warnings.lock().push(message);
                }
            }
        });
        let engine = Engine::start(&platform, &setup, None, Some(on_event)).unwrap();
        graph.set(Arc::downgrade(&engine.inner)).unwrap();
        let wait_for = |pred: &dyn Fn() -> bool, what: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for {what}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        let state_of = |id: &str| {
            engine
                .sources()
                .into_iter()
                .find(|s| s.source == id)
                .map(|s| s.state)
        };

        wait_for(
            &|| {
                ["cam-a", "cam-b", "cam-c"]
                    .iter()
                    .all(|id| state_of(id) == Some(SourceRun::Running))
            },
            "initial cameras running",
        );

        // Pin all three as a recording with ISO video+audio does (including a
        // duplicate entry for cam-a, as iso.sources + iso.audio produces).
        {
            let mut state = engine.inner.state.lock();
            state.pins.extend([
                "cam-a".into(),
                "cam-a".into(),
                "cam-b".into(),
                "cam-c".into(),
            ]);
        }

        // Healthy pinned cam-b keeps its device across setup edits.
        let mut edited = setup.clone();
        if let SourceKind::Camera(cam) = &mut edited
            .sources
            .iter_mut()
            .find(|s| s.id == "cam-b")
            .unwrap()
            .kind
        {
            cam.device = "dev-b-new".into();
        }
        engine.update(&edited, 1).unwrap();
        wait_for(
            &|| {
                warnings
                    .lock()
                    .iter()
                    .any(|w| w.contains("cam-b: the recording keeps the source as it was"))
            },
            "healthy pin warning",
        );
        assert!(engine.recording_uses("cam-b"));
        assert!(!opened.lock().iter().any(|d| d == "dev-b-new"));

        // Disconnect cam-a: it unpins and stays failed for its retry delay,
        // then reopens automatically once the device returns and the delay
        // elapses.
        cam_a_ready.store(false, Ordering::SeqCst);
        let stop_a = stops.lock().remove("dev-a").unwrap();
        stop_a("device unplugged".into());
        wait_for(
            &|| state_of("cam-a") == Some(SourceRun::Failed),
            "cam-a failed",
        );
        assert!(!engine.recording_uses("cam-a"));
        assert!(engine.recording_uses("cam-b"));
        assert!(engine.recording_uses("cam-c"));
        assert!(
            engine
                .inner
                .state
                .lock()
                .sources
                .get("cam-a")
                .and_then(|l| l.retry_after)
                .is_some(),
            "mid-run failure should wait out its retry interval"
        );

        cam_a_ready.store(true, Ordering::SeqCst);
        // Expire the 5 s retry timer so the test doesn't sleep for 5 seconds.
        engine
            .inner
            .state
            .lock()
            .sources
            .get_mut("cam-a")
            .unwrap()
            .retry_after = Some(platform.now());
        wait_for(
            &|| state_of("cam-a") == Some(SourceRun::Running),
            "cam-a reopened by retry",
        );
        assert_eq!(
            opened
                .lock()
                .iter()
                .filter(|d| d.as_str() == "dev-a")
                .count(),
            2
        );

        // Disconnect cam-c and immediately pick a replacement device: accepted
        // at once without waiting for the 5 s retry or a pin warning.
        let stop_c = stops.lock().remove("dev-c").unwrap();
        stop_c("cable pulled".into());
        wait_for(
            &|| state_of("cam-c") == Some(SourceRun::Failed),
            "cam-c failed",
        );
        assert!(!engine.recording_uses("cam-c"));
        let mut switched = edited.clone();
        if let SourceKind::Camera(cam) = &mut switched
            .sources
            .iter_mut()
            .find(|s| s.id == "cam-c")
            .unwrap()
            .kind
        {
            cam.device = "dev-c-backup".into();
        }
        engine.update(&switched, 2).unwrap();
        wait_for(
            &|| state_of("cam-c") == Some(SourceRun::Running),
            "cam-c opened replacement device",
        );
        assert!(opened.lock().iter().any(|d| d == "dev-c-backup"));
        assert!(
            !warnings.lock().iter().any(|w| w.contains("cam-c:")),
            "failed source must not be blocked by pin warning: {:?}",
            *warnings.lock()
        );

        // Ending the recording releases healthy cam-b, which then takes its
        // queued device change.
        engine.release_pins();
        wait_for(
            &|| opened.lock().iter().any(|d| d == "dev-b-new"),
            "cam-b opened after release_pins",
        );

        engine.stop();
    }

    #[test]
    fn recording_format_problem_is_refused_before_writers() {
        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 320
height = 180
fps = 60
[[scenes]]
id = "main"
items = []
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
encoder = { codec = "h264", quality = 70 }
"##,
        )
        .unwrap();
        let formats = Formats {
            video: BTreeMap::new(),
            audio: Default::default(),
            stinger_audio: false,
            cameras: Default::default(),
            recording: 1,
        };
        let platform = inert::Inert {
            recording_problem: Some(
                "video.encoder: Linux recording supports h264 with bit_depth = 8 only".into(),
            ),
            ..Default::default()
        };
        let err = check_recording_formats(&platform, &setup, &formats).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("recording format: program"), "{message}");
        assert!(
            message.contains("video.encoder: Linux recording supports"),
            "{message}"
        );
        check_recording_formats(&inert::Inert::default(), &setup, &formats).unwrap();
    }

    /// Recording acquires `Platform::keep_awake("Isocast is recording")` and
    /// releases the guard even when startup fails.
    #[test]
    fn recording_acquires_and_releases_keep_awake_on_failure() {
        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "bars"
kind = "test_pattern"
[[scenes]]
id = "main"
items = [{ source = "bars", rect = { x = 0, y = 0, width = 64, height = 64 } }]
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
enabled = false
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();

        struct TrackedGuard {
            reason: String,
            log: Arc<Lock<Vec<(String, String)>>>,
        }
        impl Drop for TrackedGuard {
            fn drop(&mut self) {
                self.log
                    .lock()
                    .push(("released".into(), self.reason.clone()));
            }
        }

        let log: Arc<Lock<Vec<(String, String)>>> = Arc::default();
        let platform = inert::Inert {
            awake: Some(Arc::new({
                let log = log.clone();
                move |reason| {
                    log.lock().push(("acquired".into(), reason.to_string()));
                    Some(Box::new(TrackedGuard {
                        reason: reason.to_string(),
                        log: log.clone(),
                    }) as Box<dyn crate::AwakeGuard>)
                }
            })),
            ..inert::Inert::default()
        };

        struct AlwaysRecordingOnly;
        impl crate::RecordingOnly for AlwaysRecordingOnly {
            fn without_replay(&self, commit: &mut dyn FnMut()) -> Option<bool> {
                commit();
                Some(true)
            }
            fn guard(
                &self,
                _reconnect_live: bool,
            ) -> anyhow::Result<Box<dyn crate::RecordingGuard + '_>> {
                Ok(Box::new(()))
            }
        }

        let engine = Engine::start(&platform, &setup, None, None).unwrap();
        let options = RecordOptions {
            check_recording_only: Arc::new(AlwaysRecordingOnly),
            folder: None,
            duration: None,
            stop: Arc::new(AtomicBool::new(false)),
            on_start: None,
            on_split: None,
            on_status: None,
            on_take: None,
            control: None,
        };
        let err = engine.record(&options).unwrap_err();
        assert!(format!("{err:#}").contains("nothing to record"), "{err:#}");
        assert_eq!(
            *log.lock(),
            vec![
                ("acquired".into(), "Isocast is recording".into()),
                ("released".into(), "Isocast is recording".into()),
            ]
        );
        engine.stop();
    }

    /// When a microphone source is set to "default" and the system's default
    /// input changes while it runs, it keeps its current device, sets the
    /// running-source warning without disturbing other warning origins, and
    /// clears the warning when the default matches again.
    #[test]
    fn default_microphone_warns_when_system_default_changes_without_switching() {
        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "mic-default"
kind = "microphone"
device = "default"
[[sources]]
id = "mic-named"
kind = "microphone"
device = "mic-x"
[[sources]]
id = "mic-moved"
kind = "microphone"
device = "old-port-id"
device_name = "Studio Mic"
device_model = "USB-Mic-1"
[[scenes]]
id = "main"
items = []
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
audio = ["mic-default", "mic-named", "mic-moved"]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();

        let default_mic = Arc::new(Lock::new(Some((
            "mic-x".to_string(),
            "Built-in Mic".to_string(),
        ))));
        let opened: Arc<Lock<Vec<String>>> = Arc::default();
        let events: Arc<Lock<Vec<SourceStatus>>> = Arc::default();

        let platform = inert::Inert {
            microphones: Some(vec![
                crate::DeviceIdentity {
                    id: "mic-x".into(),
                    name: "Built-in Mic".into(),
                    model: "BuiltIn".into(),
                },
                crate::DeviceIdentity {
                    id: "mic-y".into(),
                    name: "AirPods Pro".into(),
                    model: "AirPods".into(),
                },
                crate::DeviceIdentity {
                    id: "new-port-id".into(),
                    name: "Studio Mic".into(),
                    model: "USB-Mic-1".into(),
                },
            ]),
            default_mic: Some(default_mic.clone()),
            microphone: Some(Arc::new({
                let opened = opened.clone();
                let sinks: Lock<Vec<crate::AudioSink>> = Lock::default();
                move |device, sink| {
                    opened.lock().push(device.to_string());
                    sinks.lock().push(sink);
                    Ok(2)
                }
            })),
            ..inert::Inert::default()
        };

        let on_event: OnEngineEvent = Arc::new({
            let events = events.clone();
            move |event| {
                if let EngineEvent::Source(status) = event {
                    events.lock().push(status);
                }
            }
        });
        let engine = Engine::start(&platform, &setup, None, Some(on_event)).unwrap();
        let wait_for = |pred: &dyn Fn() -> bool, what: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for {what}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        let status_of = |id: &str| {
            engine
                .sources()
                .into_iter()
                .find(|s| s.source == id)
                .unwrap()
        };

        wait_for(
            &|| {
                ["mic-default", "mic-named", "mic-moved"]
                    .iter()
                    .all(|id| status_of(id).state == SourceRun::Running)
            },
            "all mics running",
        );
        assert_eq!(status_of("mic-default").warning, None);
        assert_eq!(status_of("mic-named").warning, None);
        assert_eq!(
            status_of("mic-moved").warning.as_deref(),
            Some("using Studio Mic, now at a new port")
        );
        assert_eq!(
            opened
                .lock()
                .iter()
                .filter(|d| d.as_str() == "default")
                .count(),
            1
        );

        // System default changes to AirPods Pro: warn on "default" mic only,
        // never switch or reopen, and preserve moved-device warning on mic-moved.
        *default_mic.lock() = Some(("mic-y".into(), "AirPods Pro".into()));
        let want_airpods = "still using Built-in Mic; the default is now AirPods Pro; turn the source off and on to switch";
        wait_for(
            &|| status_of("mic-default").warning.as_deref() == Some(want_airpods),
            "default changed warning",
        );
        assert_eq!(status_of("mic-default").state, SourceRun::Running);
        assert_eq!(status_of("mic-named").warning, None);
        assert_eq!(
            status_of("mic-moved").warning.as_deref(),
            Some("using Studio Mic, now at a new port")
        );
        assert_eq!(
            opened
                .lock()
                .iter()
                .filter(|d| d.as_str() == "default")
                .count(),
            1,
            "default microphone must not switch automatically"
        );
        assert!(
            events
                .lock()
                .iter()
                .any(|e| e.source == "mic-default" && e.warning.as_deref() == Some(want_airpods)),
            "default change must emit a source status event"
        );

        // Late audio warning stays separate from the running-source warning:
        // it takes priority while late, and the default warning returns once
        // audio catches up.
        {
            let state = engine.inner.state.read();
            let audio = state.sources["mic-default"].audio.as_ref().unwrap();
            audio.late.store(250, Ordering::Relaxed);
        }
        assert!(
            status_of("mic-default")
                .warning
                .as_deref()
                .unwrap_or_default()
                .contains("250 ms late")
        );
        {
            let state = engine.inner.state.read();
            let audio = state.sources["mic-default"].audio.as_ref().unwrap();
            audio.late.store(0, Ordering::Relaxed);
        }
        assert_eq!(
            status_of("mic-default").warning.as_deref(),
            Some(want_airpods)
        );

        // System default changes to another device: warning updates.
        *default_mic.lock() = Some(("mic-z".into(), "Shure MV7".into()));
        let want_shure = "still using Built-in Mic; the default is now Shure MV7; turn the source off and on to switch";
        wait_for(
            &|| status_of("mic-default").warning.as_deref() == Some(want_shure),
            "default updated warning",
        );

        // System default matches again: warning clears, still same capture.
        *default_mic.lock() = Some(("mic-x".into(), "Built-in Mic".into()));
        wait_for(
            &|| status_of("mic-default").warning.is_none(),
            "default warning cleared",
        );
        assert_eq!(
            opened
                .lock()
                .iter()
                .filter(|d| d.as_str() == "default")
                .count(),
            1
        );

        engine.stop();
    }

    /// A source delivering non-finite or absurd (> +24 dBFS) samples has them
    /// replaced with silence before metering and mixing, and raises a source
    /// warning so bad audio can never reach viewers or a recording.
    #[test]
    fn absurd_and_non_finite_source_audio_is_silenced_with_warning() {
        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "mic"
kind = "microphone"
device = "fake-mic"
[[scenes]]
id = "main"
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
audio = ["mic"]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();

        let sink_slot: Arc<Lock<Option<crate::AudioSink>>> = Arc::default();
        let captured = sink_slot.clone();
        let platform = inert::Inert {
            microphone: Some(Arc::new(move |_device, sink| {
                *captured.lock() = Some(sink);
                Ok(2)
            })),
            ..inert::Inert::default()
        };

        let engine = Engine::start(&platform, &setup, None, None).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while sink_slot.lock().is_none()
            || !engine
                .sources()
                .iter()
                .any(|s| s.source == "mic" && s.state == SourceRun::Running)
        {
            assert!(std::time::Instant::now() < deadline, "mic never opened");
            thread::sleep(Duration::from_millis(10));
        }

        // Push garbage samples matching the Submarine.aiff +739 dB failure plus NaN/Inf.
        let now = platform.now();
        let bad = [f32::NAN, f32::INFINITY, 9.16e36_f32, -9.16e36_f32].repeat(120);
        (sink_slot.lock().as_ref().unwrap().samples)(&bad, now);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let warned = loop {
            let status = engine
                .sources()
                .into_iter()
                .find(|s| s.source == "mic")
                .unwrap();
            if status.warning.is_some() {
                break status;
            }
            assert!(std::time::Instant::now() < deadline, "warning never raised");
            thread::sleep(Duration::from_millis(15));
        };
        assert!(
            warned
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("+24 dBFS") && w.contains("silence")),
            "{:?}",
            warned.warning
        );

        for level in engine.levels() {
            assert!(
                level.peak_db.is_finite() && level.peak_db <= 0.0,
                "bad peak_db: {level:?}"
            );
            assert!(
                level.rms_db.is_finite() && level.rms_db <= 0.0,
                "bad rms_db: {level:?}"
            );
        }

        engine.stop();
    }

    fn camera_permissions_report(
        camera: isocast_protocol::devices::Permission,
    ) -> isocast_protocol::devices::PermissionsReport {
        use isocast_protocol::devices::{
            Permission, PermissionAction, PermissionDetail, PermissionKind, Permissions,
            PermissionsReport,
        };
        let permissions = Permissions {
            screen_recording: Permission::Granted,
            camera,
            microphone: Permission::Granted,
            system_audio: Permission::Granted,
        };
        let details = PermissionKind::ALL
            .into_iter()
            .map(|kind| {
                let state = permissions.get(kind);
                let (action, next_step) = match state {
                    Permission::Granted => (PermissionAction::None, None),
                    Permission::NotDetermined => (
                        PermissionAction::Request,
                        Some("run `isocast permissions --request camera`".into()),
                    ),
                    _ => (
                        PermissionAction::OpenSettings,
                        Some("allow Camera in System Settings".into()),
                    ),
                };
                PermissionDetail {
                    permission: kind,
                    state,
                    needed_for: String::new(),
                    action,
                    settings_url: String::new(),
                    next_step,
                    restart_after_granting: false,
                    app: "Isocast".into(),
                    app_path: None,
                    denied_without_prompt: false,
                }
            })
            .collect();
        PermissionsReport {
            permissions,
            app: "Isocast".into(),
            details,
        }
    }

    #[test]
    fn doctor_skips_device_enumeration_for_synthetic_recordings() {
        let setup = Setup::quick(&["test-pattern".into(), "tone".into()]).unwrap();
        let platform = inert::Inert::default();
        let report = crate::doctor::doctor_writing(&platform, Some(&setup), None, &|_| false);
        assert!(report.checks.iter().any(|c| c.detail == "synthetic"));
        assert_eq!(
            platform
                .identity_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
    }

    #[test]
    fn doctor_tells_a_sleeping_display_from_a_missing_one() {
        use isocast_protocol::api::{CheckStatus, DISPLAY_ASLEEP};

        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "asleep"
kind = "display"
display = "sleeping"
[[sources]]
id = "gone"
kind = "display"
display = "unplugged"
[[scenes]]
id = "main"
items = [
  { source = "asleep", rect = { x = 0, y = 0, width = 64, height = 64 } },
  { source = "gone", rect = { x = 0, y = 0, width = 64, height = 64 } },
]
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();
        let platform = inert::Inert {
            probe: Some(Arc::new(|id, _kind, _canvas| match id {
                "asleep" => bail!("display \"Desk\" {DISPLAY_ASLEEP}"),
                _ => bail!("no display matches \"unplugged\""),
            })),
            ..inert::Inert::default()
        };
        let report = crate::doctor::doctor(&platform, Some(&setup), None);
        let check = |name: &str| report.checks.iter().find(|c| c.name == name).unwrap();
        let asleep = check("source: asleep");
        assert_eq!(asleep.status, CheckStatus::Warning);
        assert!(
            asleep.detail.ends_with("comes back by itself"),
            "{asleep:?}"
        );
        assert!(asleep.fix.as_ref().unwrap().contains("wake"), "{asleep:?}");
        let gone = check("source: gone");
        assert!(gone.detail.contains("shows nothing"), "{gone:?}");
        assert!(gone.fix.as_ref().unwrap().contains("connect"), "{gone:?}");
    }

    #[test]
    fn doctor_flags_screen_sources_that_need_a_pick() {
        use isocast_protocol::api::CheckStatus;

        let setup = Setup::from_toml(
            r#"
version = 1
name = "screens"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "terminal"
kind = "window"
app = "foot"
[[sources]]
id = "desk"
kind = "display"
display = "main"
[[scenes]]
id = "main"
items = [
  { source = "terminal", rect = { x = 0, y = 0, width = 64, height = 64 } },
]
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
encoder = { codec = "h264" }
[recording.iso]
enabled = true
sources = ["desk"]
encoder = { codec = "h264" }
"#,
        )
        .unwrap();
        let platform = inert::Inert {
            probe: Some(Arc::new(|id, _kind, _canvas| {
                let what = match id {
                    "terminal" => "window",
                    _ => "screen",
                };
                Err(crate::NotChosen { what }.into())
            })),
            ..inert::Inert::default()
        };
        let report = crate::doctor::doctor(&platform, Some(&setup), None);
        let check = |name: &str| report.checks.iter().find(|c| c.name == name).unwrap();
        let window = check("source: terminal");
        assert_eq!(window.status, CheckStatus::Warning, "{window:?}");
        assert!(
            window
                .detail
                .contains("no window is chosen for it yet; the program shows nothing in its place"),
            "{window:?}"
        );
        assert!(
            window
                .fix
                .as_deref()
                .unwrap()
                .contains("isocast screen pick terminal"),
            "{window:?}"
        );
        let display = check("source: desk");
        assert_eq!(display.status, CheckStatus::Problem, "{display:?}");
        assert!(
            display
                .detail
                .contains("no screen is chosen for it yet; the recording needs it"),
            "{display:?}"
        );
        assert!(
            display
                .fix
                .as_deref()
                .unwrap()
                .contains("isocast screen pick desk"),
            "{display:?}"
        );
    }

    /// A camera whose OS permission is `NotDetermined` must stay in
    /// `waiting_for_permission` (never falsely reporting `running` with 0 fps)
    /// until permission is granted, and `doctor` must flag it instead of ok.
    #[test]
    fn camera_with_undetermined_permission_waits_and_doctor_flags_it() {
        use isocast_protocol::api::CheckStatus;
        use isocast_protocol::devices::Permission;

        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "cam"
kind = "camera"
device = "fake-cam"
[[scenes]]
id = "main"
[[scenes.items]]
id = "cam"
source = "cam"
rect = { x = 0, y = 0, width = 64, height = 64 }
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();

        let perm_state = Arc::new(Lock::new(Permission::NotDetermined));
        let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let platform = inert::Inert {
            permissions: Some(Arc::new({
                let perm_state = perm_state.clone();
                move || camera_permissions_report(*perm_state.lock())
            })),
            probe: Some(Arc::new(|_id, kind, _canvas| match kind {
                SourceKind::Camera(_) => Ok(Some(crate::Probe {
                    device: "Fake Camera".into(),
                    video: Some(crate::CaptureFormat {
                        width: 64,
                        height: 64,
                        fps: 30,
                    }),
                    channels: None,
                })),
                _ => Ok(None),
            })),
            camera: Some(Arc::new({
                let opened = opened.clone();
                move |_device, _sink| {
                    // Models macOS AVCaptureSession succeeding with 0 frames.
                    opened.fetch_add(1, Ordering::SeqCst);
                    Ok(crate::CaptureFormat {
                        width: 64,
                        height: 64,
                        fps: 30,
                    })
                }
            })),
            ..inert::Inert::default()
        };

        // 1. Doctor must not say ok while camera permission is NotDetermined.
        let report = crate::doctor::doctor(&platform, Some(&setup), None);
        let perm_check = report
            .checks
            .iter()
            .find(|c| c.name == "permission: camera")
            .expect("permission: camera check");
        assert_eq!(perm_check.status, CheckStatus::Problem, "{perm_check:?}");
        let src_check = report
            .checks
            .iter()
            .find(|c| c.name == "source: cam")
            .expect("source: cam check");
        assert_ne!(src_check.status, CheckStatus::Ok, "{src_check:?}");
        assert!(
            src_check.detail.contains("waiting for camera permission"),
            "{src_check:?}"
        );
        // When the setup doesn't use a camera, NotDetermined stays a warning.
        let no_cam = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "bg"
kind = "color"
color = "#000000"
[[scenes]]
id = "main"
[[scenes.items]]
id = "bg"
source = "bg"
rect = { x = 0, y = 0, width = 64, height = 64 }
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();
        let no_cam_report = crate::doctor::doctor(&platform, Some(&no_cam), None);
        assert_eq!(
            no_cam_report
                .checks
                .iter()
                .find(|c| c.name == "permission: camera")
                .unwrap()
                .status,
            CheckStatus::Warning
        );

        // 2. Engine must report WaitingForPermission, never Running with 0 fps.
        let engine = Engine::start(&platform, &setup, None, None).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let waiting = loop {
            let status = engine.sources().into_iter().find(|s| s.source == "cam");
            if let Some(status) = status
                && !engine.inner.opening.lock().contains("cam")
                && status.state != SourceRun::Opening
            {
                break status;
            }
            assert!(std::time::Instant::now() < deadline, "cam never settled");
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            waiting.state,
            SourceRun::WaitingForPermission,
            "{waiting:?}"
        );
        assert_eq!(
            opened.load(Ordering::SeqCst),
            0,
            "camera opened before grant"
        );

        // 3. Once permission is granted, doctor turns ok and retry opens the camera.
        *perm_state.lock() = Permission::Granted;
        let report_after = crate::doctor::doctor(&platform, Some(&setup), None);
        assert_eq!(
            report_after
                .checks
                .iter()
                .find(|c| c.name == "permission: camera")
                .unwrap()
                .status,
            CheckStatus::Ok
        );
        assert_eq!(
            report_after
                .checks
                .iter()
                .find(|c| c.name == "source: cam")
                .unwrap()
                .status,
            CheckStatus::Ok
        );

        reconcile(&engine.inner);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let running = loop {
            let status = engine
                .sources()
                .into_iter()
                .find(|s| s.source == "cam")
                .unwrap();
            if status.state == SourceRun::Running {
                break status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "cam never ran after grant"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(running.error, None);
        assert_eq!(opened.load(Ordering::SeqCst), 1);

        engine.stop();
    }

    /// A running video source that delivers no frame for 5 s carries a warning,
    /// clears it when a frame arrives, warns again if a continuous camera stalls
    /// for 5 s, and never falsely warns on a still color source.
    #[test]
    fn running_video_source_with_no_frames_for_five_seconds_warns() {
        use isocast_protocol::devices::Permission;

        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "cam"
kind = "camera"
device = "fake-cam"
[[sources]]
id = "bg"
kind = "color"
color = "#112233"
[[scenes]]
id = "main"
[[scenes.items]]
id = "bg"
source = "bg"
rect = { x = 0, y = 0, width = 64, height = 64 }
[[scenes.items]]
id = "cam"
source = "cam"
rect = { x = 0, y = 0, width = 64, height = 64 }
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();

        let sink_slot: Arc<Lock<Option<crate::VideoSink<()>>>> = Arc::default();
        let offset = Arc::new(AtomicI64::new(0));
        let platform = inert::Inert {
            permissions: Some(Arc::new(|| camera_permissions_report(Permission::Granted))),
            camera: Some(Arc::new({
                let sink_slot = sink_slot.clone();
                move |_device, sink| {
                    *sink_slot.lock() = Some(sink);
                    Ok(crate::CaptureFormat {
                        width: 64,
                        height: 64,
                        fps: 30,
                    })
                }
            })),
            clock_offset_ns: offset.clone(),
            ..inert::Inert::default()
        };

        let engine = Engine::start(&platform, &setup, None, None).unwrap();
        let wait_for = |pred: &dyn Fn() -> bool, what: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(std::time::Instant::now() < deadline, "timed out: {what}");
                thread::sleep(Duration::from_millis(15));
            }
        };

        wait_for(
            &|| {
                sink_slot.lock().is_some()
                    && engine
                        .sources()
                        .iter()
                        .any(|s| s.source == "cam" && s.state == SourceRun::Running)
            },
            "cam running",
        );

        // Before 5 s: running with no warning yet.
        offset.fetch_add(4_000_000_000, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(120));
        let cam = engine
            .sources()
            .into_iter()
            .find(|s| s.source == "cam")
            .unwrap();
        assert_eq!(cam.state, SourceRun::Running);
        assert_eq!(cam.warning, None, "warned before 5 s: {cam:?}");

        // Past 5 s with 0 frames: carries warning.
        offset.fetch_add(1_500_000_000, Ordering::SeqCst);
        wait_for(
            &|| {
                engine
                    .sources()
                    .into_iter()
                    .find(|s| s.source == "cam")
                    .and_then(|s| s.warning)
                    .is_some()
            },
            "no-frame warning after 5 s",
        );
        let warned = engine
            .sources()
            .into_iter()
            .find(|s| s.source == "cam")
            .unwrap();
        assert!(
            warned
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("no video frames") && w.contains("5 s")),
            "{warned:?}"
        );

        // Delivering a frame clears the warning.
        let now = platform.now();
        (sink_slot.lock().as_ref().unwrap().frame)((), now);
        wait_for(
            &|| {
                engine
                    .sources()
                    .into_iter()
                    .find(|s| s.source == "cam")
                    .is_some_and(|s| s.warning.is_none())
            },
            "warning cleared on frame",
        );

        // Stopping frames again for > 5 s re-raises the warning on the camera.
        offset.fetch_add(5_500_000_000, Ordering::SeqCst);
        wait_for(
            &|| {
                engine
                    .sources()
                    .into_iter()
                    .find(|s| s.source == "cam")
                    .is_some_and(|s| s.warning.is_some())
            },
            "warning re-raised on stalled camera",
        );

        // A still color source (which delivered its picture at open) never warns.
        if let Some(bg) = engine.sources().into_iter().find(|s| s.source == "bg") {
            assert_eq!(bg.warning, None, "still source warned falsely: {bg:?}");
        }

        engine.stop();
    }

    /// With two cameras or microphones sharing a name, the engine leaves the
    /// ambiguous selector untouched so the platform's own selection rules and
    /// ambiguity error apply instead of silently opening the first match.
    #[test]
    fn ambiguous_camera_and_mic_selectors_pass_through_to_platform_untouched() {
        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "cam"
kind = "camera"
device = "USB Camera"
[[sources]]
id = "mic"
kind = "microphone"
device = "USB Mic"
[[scenes]]
id = "main"
items = [{ source = "cam", rect = { x = 0, y = 0, width = 64, height = 64 } }]
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
audio = ["mic"]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();

        let seen_cam: Arc<Lock<Vec<String>>> = Arc::default();
        let seen_mic: Arc<Lock<Vec<String>>> = Arc::default();
        let platform = inert::Inert {
            cameras: Some(vec![
                crate::DeviceIdentity {
                    id: "usb-cam-1".into(),
                    name: "USB Camera".into(),
                    model: "UVC".into(),
                },
                crate::DeviceIdentity {
                    id: "usb-cam-2".into(),
                    name: "USB Camera".into(),
                    model: "UVC".into(),
                },
            ]),
            microphones: Some(vec![
                crate::DeviceIdentity {
                    id: "usb-mic-1".into(),
                    name: "USB Mic".into(),
                    model: "UAC".into(),
                },
                crate::DeviceIdentity {
                    id: "usb-mic-2".into(),
                    name: "USB Mic".into(),
                    model: "UAC".into(),
                },
            ]),
            camera: Some(Arc::new({
                let seen_cam = seen_cam.clone();
                move |device, _sink| {
                    seen_cam.lock().push(device.to_string());
                    anyhow::bail!("camera.device: {device:?} matched 2 cameras")
                }
            })),
            microphone: Some(Arc::new({
                let seen_mic = seen_mic.clone();
                move |device, _sink| {
                    seen_mic.lock().push(device.to_string());
                    anyhow::bail!("microphone.device: {device:?} matched 2 microphones")
                }
            })),
            ..inert::Inert::default()
        };

        let engine = Engine::start(&platform, &setup, None, None).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let sources = engine.sources();
            if ["cam", "mic"].iter().all(|id| {
                sources
                    .iter()
                    .find(|s| s.source == *id)
                    .is_some_and(|s| s.state == SourceRun::Failed)
            }) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "sources never settled"
            );
            thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(seen_cam.lock().as_slice(), ["USB Camera"]);
        assert_eq!(seen_mic.lock().as_slice(), ["USB Mic"]);
        let sources = engine.sources();
        assert!(
            sources
                .iter()
                .find(|s| s.source == "cam")
                .unwrap()
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("matched 2 cameras")
        );
        assert!(
            sources
                .iter()
                .find(|s| s.source == "mic")
                .unwrap()
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("matched 2 microphones")
        );

        engine.stop();
    }

    /// Unrelated fader/scene edits and identity-only (device_name/device_model)
    /// changes must never close and reopen a running camera or microphone.
    #[test]
    fn unrelated_and_identity_only_edits_do_not_reopen_running_camera_or_mic() {
        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "cam"
kind = "camera"
device = "cam-1"
[[sources]]
id = "mic"
kind = "microphone"
device = "mic-1"
[[scenes]]
id = "main"
items = [{ source = "cam", rect = { x = 0, y = 0, width = 64, height = 64 } }]
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
audio = ["mic"]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();

        let cam_opens = Arc::new(AtomicU64::new(0));
        let mic_opens = Arc::new(AtomicU64::new(0));
        let platform = inert::Inert {
            cameras: Some(vec![
                crate::DeviceIdentity {
                    id: "cam-1".into(),
                    name: "Elgato 4K S".into(),
                    model: "UVC-1".into(),
                },
                crate::DeviceIdentity {
                    id: "cam-2".into(),
                    name: "Brio 4K".into(),
                    model: "UVC-2".into(),
                },
            ]),
            microphones: Some(vec![crate::DeviceIdentity {
                id: "mic-1".into(),
                name: "Shure MV7".into(),
                model: "UAC-1".into(),
            }]),
            camera: Some(Arc::new({
                let cam_opens = cam_opens.clone();
                move |_device, _sink| {
                    cam_opens.fetch_add(1, Ordering::SeqCst);
                    Ok(crate::CaptureFormat {
                        width: 64,
                        height: 64,
                        fps: 30,
                    })
                }
            })),
            microphone: Some(Arc::new({
                let mic_opens = mic_opens.clone();
                let sinks: Lock<Vec<crate::AudioSink>> = Lock::default();
                move |_device, sink| {
                    mic_opens.fetch_add(1, Ordering::SeqCst);
                    sinks.lock().push(sink);
                    Ok(2)
                }
            })),
            ..inert::Inert::default()
        };

        let engine = Engine::start(&platform, &setup, None, None).unwrap();
        let wait_for = |pred: &dyn Fn() -> bool, what: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for {what}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        wait_for(
            &|| {
                ["cam", "mic"].iter().all(|id| {
                    engine
                        .sources()
                        .into_iter()
                        .any(|s| s.source == *id && s.state == SourceRun::Running)
                })
            },
            "initial camera and mic running",
        );
        assert_eq!(cam_opens.load(Ordering::SeqCst), 1);
        assert_eq!(mic_opens.load(Ordering::SeqCst), 1);

        // 1. Unrelated fader + scene edit: must not reopen either capture.
        let mut fader_edit = setup.clone();
        fader_edit
            .sources
            .iter_mut()
            .find(|s| s.id == "mic")
            .unwrap()
            .audio
            .gain_db = -6.0;
        fader_edit.scenes[0].items[0].rect.as_mut().unwrap().x = 4;
        let before_gen = engine.reconcile_gen();
        engine.update(&fader_edit, 1).unwrap();
        assert!(engine.wait_sources(
            &["cam".into(), "mic".into()],
            before_gen + 1,
            Duration::from_secs(5),
        ));
        assert_eq!(cam_opens.load(Ordering::SeqCst), 1);
        assert_eq!(mic_opens.load(Ordering::SeqCst), 1);

        // 2. Identity-only edit (populating device_name/device_model on both):
        // definition_of ignores identity hints, so neither capture reopens.
        let mut meta_edit = fader_edit.clone();
        if let SourceKind::Camera(cam) = &mut meta_edit
            .sources
            .iter_mut()
            .find(|s| s.id == "cam")
            .unwrap()
            .kind
        {
            cam.device_name = Some("Elgato 4K S".into());
            cam.device_model = Some("UVC-1".into());
        }
        if let SourceKind::Microphone(mic) = &mut meta_edit
            .sources
            .iter_mut()
            .find(|s| s.id == "mic")
            .unwrap()
            .kind
        {
            mic.device_name = Some("Shure MV7".into());
            mic.device_model = Some("UAC-1".into());
        }
        let before_gen = engine.reconcile_gen();
        engine.update(&meta_edit, 2).unwrap();
        assert!(engine.wait_sources(
            &["cam".into(), "mic".into()],
            before_gen + 1,
            Duration::from_secs(5),
        ));
        assert_eq!(cam_opens.load(Ordering::SeqCst), 1);
        assert_eq!(mic_opens.load(Ordering::SeqCst), 1);

        // 3. Actually changing cam's device selector DOES reopen cam (only).
        let mut device_edit = meta_edit.clone();
        if let SourceKind::Camera(cam) = &mut device_edit
            .sources
            .iter_mut()
            .find(|s| s.id == "cam")
            .unwrap()
            .kind
        {
            cam.device = "cam-2".into();
        }
        engine.update(&device_edit, 3).unwrap();
        wait_for(
            &|| cam_opens.load(Ordering::SeqCst) == 2,
            "camera reopened after device change",
        );
        assert_eq!(mic_opens.load(Ordering::SeqCst), 1);

        engine.stop();
    }

    /// An active late-audio loss must override the bad-samples warning, and
    /// bad_samples must clear automatically after BAD_SAMPLES_HOLD (60 s)
    /// without further bad samples.
    #[test]
    fn bad_samples_warning_yields_to_late_audio_and_clears_after_hold() {
        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "mic"
kind = "microphone"
device = "mic-1"
[[scenes]]
id = "main"
items = []
[recording]
folder = "/nonexistent/isocast-engine-test"
[recording.program]
audio = ["mic"]
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();

        let offset = Arc::new(AtomicI64::new(0));
        let sink_slot: Arc<Lock<Option<crate::AudioSink>>> = Arc::default();
        let events: Arc<Lock<Vec<SourceStatus>>> = Arc::default();

        let platform = inert::Inert {
            microphones: Some(vec![crate::DeviceIdentity {
                id: "mic-1".into(),
                name: "Mic".into(),
                model: "UAC".into(),
            }]),
            microphone: Some(Arc::new({
                let sink_slot = sink_slot.clone();
                move |_device, sink| {
                    *sink_slot.lock() = Some(sink);
                    Ok(2)
                }
            })),
            clock_offset_ns: offset.clone(),
            ..inert::Inert::default()
        };

        let on_event: OnEngineEvent = Arc::new({
            let events = events.clone();
            move |event| {
                if let EngineEvent::Source(status) = event {
                    events.lock().push(status);
                }
            }
        });

        let engine = Engine::start(&platform, &setup, None, Some(on_event)).unwrap();
        let wait_for = |pred: &dyn Fn() -> bool, what: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for {what}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        let warning_of = || {
            engine
                .sources()
                .into_iter()
                .find(|s| s.source == "mic")
                .and_then(|s| s.warning)
        };

        wait_for(&|| sink_slot.lock().is_some(), "mic opened");

        // 1. One invalid sample raises the bad-samples warning.
        {
            let guard = sink_slot.lock();
            let sink = guard.as_ref().unwrap();
            (sink.samples)(&[f32::NAN, 0.0], platform.now());
        }
        let bad_msg =
            "invalid or clipped audio samples (above +24 dBFS) were replaced with silence";
        wait_for(
            &|| warning_of().as_deref() == Some(bad_msg),
            "bad-samples warning raised",
        );

        // 2. A later active late-audio loss must win over bad_samples.
        {
            let state = engine.inner.state.read();
            let audio = state.sources["mic"].audio.as_ref().unwrap();
            audio.late.store(250, Ordering::Relaxed);
        }
        wait_for(
            &|| {
                events.lock().iter().any(|e| {
                    e.source == "mic"
                        && e.warning
                            .as_deref()
                            .is_some_and(|w| w.contains("250 ms late"))
                })
            },
            "late-audio warning overrides bad_samples",
        );
        assert!(
            warning_of()
                .as_deref()
                .unwrap_or_default()
                .contains("250 ms late")
        );

        // 3. Once late audio recovers while still within 60 s, bad_samples shows again.
        {
            let state = engine.inner.state.read();
            let audio = state.sources["mic"].audio.as_ref().unwrap();
            audio.late.store(0, Ordering::Relaxed);
        }
        wait_for(
            &|| warning_of().as_deref() == Some(bad_msg),
            "bad_samples resumes after late clears",
        );

        // 4. After 60 s without further bad samples, the warning clears on its own.
        offset.fetch_add(61_000_000_000, Ordering::SeqCst);
        wait_for(&|| warning_of().is_none(), "bad_samples cleared after 60 s");
        wait_for(
            &|| {
                events
                    .lock()
                    .last()
                    .is_some_and(|e| e.source == "mic" && e.warning.is_none())
            },
            "clear event emitted",
        );

        // 5. Clean audio keeps it clear; a fresh bad sample raises it again.
        {
            let guard = sink_slot.lock();
            let sink = guard.as_ref().unwrap();
            (sink.samples)(&[0.1, -0.1], platform.now());
        }
        thread::sleep(Duration::from_millis(80));
        assert_eq!(warning_of(), None);

        {
            let guard = sink_slot.lock();
            let sink = guard.as_ref().unwrap();
            (sink.samples)(&[32.0, 0.0], platform.now());
        }
        wait_for(
            &|| warning_of().as_deref() == Some(bad_msg),
            "bad_samples re-raised on fresh clipped sample",
        );

        engine.stop();
    }

    #[test]
    fn next_live_tick_jumps_directly_to_first_non_obsolete_tick() {
        let epoch = Time::from_nanos(1_000_000_000);
        for fps in [24u32, 30, 60] {
            let frame = Duration::from_secs(1) / fps;
            for tight in [false, true] {
                let is_obsolete = |k: u64, now: Time| {
                    if tight {
                        now >= epoch.add_ticks(k + 1, fps) + frame
                    } else {
                        now > epoch.add_ticks(k, fps) + 3 * frame
                    }
                };
                for secs in [1u64, 10, 3600] {
                    let now = epoch + Duration::from_secs(secs);
                    assert!(is_obsolete(0, now));
                    let next = next_live_tick(epoch, 0, fps, frame, now, tight);
                    assert!(next > 0);
                    assert!(
                        !is_obsolete(next, now),
                        "fps={fps} tight={tight} next={next}"
                    );
                    assert!(
                        is_obsolete(next - 1, now),
                        "fps={fps} tight={tight} next={next}"
                    );
                }
            }
        }
    }

    #[test]
    fn canvas_refusal_blocks_resize_while_recording_starts_and_mixers_are_named_per_canvas() {
        let setup = empty_engine_setup();
        let engine = Engine::start(&inert::Inert::default(), &setup, None, None).unwrap();
        let mut bigger = setup.canvas.clone();
        bigger.width = 128;
        assert!(canvas_refusal(&engine.inner, &setup.canvas, &bigger).is_none());
        engine.inner.recording.store(true, Ordering::SeqCst);
        assert!(canvas_refusal(&engine.inner, &setup.canvas, &bigger).is_some());
        engine.inner.recording.store(false, Ordering::SeqCst);
        assert_eq!(mixer_worker(CanvasId::Main), "mixer");
        assert_eq!(mixer_worker(CanvasId::Vertical), "vertical mixer");
        engine.stop();
    }

    #[test]
    fn program_demand_skips_ycbcr_for_rgb_only_preview_and_wakes_for_consumers() {
        let base = ProgramDemandInput {
            ycbcr_platform: true,
            ..Default::default()
        };
        // Nobody watching.
        assert_eq!(
            program_demand(base),
            ProgramDemand {
                draw: false,
                need_ycbcr: false,
                need_rgb: false,
                ycbcr_wanted: false,
            }
        );
        // RGB-only idle preview (`shared_frames`) skips ToYCbCr and drops Y'CbCr.
        assert_eq!(
            program_demand(ProgramDemandInput {
                rgb_requested: true,
                rgb_grid_due: true,
                ..base
            }),
            ProgramDemand {
                draw: true,
                need_ycbcr: false,
                need_rgb: true,
                ycbcr_wanted: false,
            }
        );
        // Recording/stream/replay output, or a newly attached Y'CbCr reader on
        // an RGB tick with an empty program slot, immediately requests Y'CbCr.
        let rec = program_demand(ProgramDemandInput {
            outputs: true,
            ..base
        });
        assert!(rec.draw && rec.need_ycbcr && !rec.need_rgb && rec.ycbcr_wanted);
        let first = program_demand(ProgramDemandInput {
            rgb_requested: true,
            rgb_grid_due: true,
            ycbcr_requested: true,
            ..base
        });
        assert!(first.draw && first.need_ycbcr && first.need_rgb && first.ycbcr_wanted);
        // Once populated, an off-grid tick of a slower Y'CbCr reader skips
        // ToYCbCr while keeping `output.program` retained.
        let off_grid = program_demand(ProgramDemandInput {
            rgb_requested: true,
            rgb_grid_due: true,
            ycbcr_requested: true,
            program_has_frame: true,
            program_current: true,
            ..base
        });
        assert!(
            off_grid.draw && !off_grid.need_ycbcr && off_grid.need_rgb && off_grid.ycbcr_wanted
        );
        // Paused projector under Cover needs one safe Y'CbCr frame, then holds it.
        let paused_cover = program_demand(ProgramDemandInput {
            paused: true,
            covered: true,
            rgb_requested: true,
            ..base
        });
        assert!(paused_cover.draw && paused_cover.need_ycbcr && paused_cover.ycbcr_wanted);
        let paused_held = program_demand(ProgramDemandInput {
            paused: true,
            covered: true,
            rgb_requested: true,
            program_has_frame: true,
            program_current: true,
            ..base
        });
        assert!(!paused_held.draw && !paused_held.need_ycbcr && paused_held.ycbcr_wanted);
        // Protected output (recording warm-up / virtual camera) ignores pause.
        let prot = program_demand(ProgramDemandInput {
            paused: true,
            protected_wanted: true,
            protected_due: true,
            ..base
        });
        assert!(prot.draw && prot.need_ycbcr && prot.ycbcr_wanted);
        // BGRA platforms keep the single drawn canvas feeding both slots.
        let bgra = program_demand(ProgramDemandInput {
            ycbcr_platform: false,
            rgb_requested: true,
            rgb_grid_due: true,
            ..base
        });
        assert!(bgra.draw && bgra.need_ycbcr && bgra.need_rgb && bgra.ycbcr_wanted);

        // `slot_of_sized_for` keeps RGB-only and Y'CbCr demand in separate counters.
        let setup = empty_engine_setup();
        let engine = Engine::start(&inert::Inert::default(), &setup, None, None).unwrap();
        let _ = slot_of_sized_for(&engine.inner, PROGRAM, 60, (None, None), true).unwrap();
        assert_eq!(
            engine
                .inner
                .main
                .program_rgb_wanted
                .swap(0, Ordering::SeqCst),
            60
        );
        assert_eq!(engine.inner.control.take_program_wanted(), 0);
        let _ = slot_of_sized_for(&engine.inner, PROGRAM, 30, (None, None), false).unwrap();
        assert_eq!(
            engine
                .inner
                .main
                .program_rgb_wanted
                .swap(0, Ordering::SeqCst),
            0
        );
        assert_eq!(engine.inner.control.take_program_wanted(), 30);
        engine.stop();

        // Still-scene reuse must redraw when a Y'CbCr or RGB consumer attaches
        // or when the requested Y'CbCr bit depth changes.
        let rgb_only = DrawOutputs {
            rgb: true,
            ycbcr: false,
            ten_bit: false,
        };
        let ycbcr_8 = DrawOutputs {
            rgb: false,
            ycbcr: true,
            ten_bit: false,
        };
        let ycbcr_10 = DrawOutputs {
            rgb: false,
            ycbcr: true,
            ten_bit: true,
        };
        let both_8 = DrawOutputs {
            rgb: true,
            ycbcr: true,
            ten_bit: false,
        };
        let both_10 = DrawOutputs {
            rgb: true,
            ycbcr: true,
            ten_bit: true,
        };
        assert!(program::outputs_reusable(rgb_only, rgb_only));
        assert!(!program::outputs_reusable(rgb_only, ycbcr_8));
        assert!(!program::outputs_reusable(rgb_only, ycbcr_10));
        assert!(!program::outputs_reusable(rgb_only, both_8));
        assert!(!program::outputs_reusable(ycbcr_8, rgb_only));
        assert!(program::outputs_reusable(both_8, rgb_only));
        assert!(program::outputs_reusable(both_8, ycbcr_8));
        assert!(!program::outputs_reusable(both_8, ycbcr_10));
        assert!(!program::outputs_reusable(both_10, ycbcr_8));
        assert!(program::outputs_reusable(both_10, ycbcr_10));
        assert!(program::outputs_reusable(both_10, rgb_only));
    }

    #[test]
    fn encoder_is_ten_bit_and_clear_guard_match_codecs() {
        use isocast_protocol::{Container, Encoder, EncoderQuality, QualityPreset};
        let enc = |codec, quality, bit_depth| Encoder {
            codec,
            quality,
            container: Container::Mov,
            bit_depth,
        };
        assert!(!encoder_is_ten_bit(&enc(
            Codec::H264,
            EncoderQuality::Value(80),
            8
        )));
        assert!(!encoder_is_ten_bit(&enc(
            Codec::Hevc,
            EncoderQuality::Value(80),
            8
        )));
        assert!(!encoder_is_ten_bit(&enc(
            Codec::Hevc,
            EncoderQuality::Value(100),
            8
        )));
        assert!(encoder_is_ten_bit(&enc(
            Codec::Hevc,
            EncoderQuality::Value(80),
            10
        )));
        assert!(encoder_is_ten_bit(&enc(
            Codec::Hevc,
            EncoderQuality::Preset(QualityPreset::Incredible),
            8,
        )));
        for codec in [
            Codec::Prores422Proxy,
            Codec::Prores422Lt,
            Codec::Prores422,
            Codec::Prores422Hq,
            Codec::Prores4444,
        ] {
            assert!(encoder_is_ten_bit(&enc(
                codec,
                EncoderQuality::Value(80),
                8
            )));
        }
        let count = Arc::new(AtomicU32::new(0));
        count.fetch_add(1, Ordering::AcqRel);
        let mut guard = ClearTenBit(Vec::new());
        guard.0.push(count.clone());
        assert_eq!(count.load(Ordering::Acquire), 1);
        drop(guard);
        assert_eq!(count.load(Ordering::Acquire), 0);
    }

    #[test]
    fn disabled_camera_stays_closed_and_releases_capture_when_turned_off() {
        use isocast_protocol::api::{CheckStatus, SOURCE_OFF_MANUAL};

        let setup = Setup::from_toml(
            r#"
version = 1
name = "cam-off"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "cam"
kind = "camera"
device = "fake-cam"
enabled = false
[[scenes]]
id = "main"
items = [{ id = "cam-item", source = "cam", rect = { x = 0, y = 0, width = 64, height = 64 } }]
[recording]
folder = "/nonexistent/isocast-engine-cam-off-test"
[recording.program]
encoder = { codec = "h264" }
"#,
        )
        .unwrap();
        let opens = Arc::new(AtomicU64::new(0));
        let hook_opens = opens.clone();
        let mut platform = inert::Inert::default();
        let hook_clock = platform.clone();
        platform.camera = Some(Arc::new(move |_, sink| {
            hook_opens.fetch_add(1, Ordering::SeqCst);
            (sink.frame)((), hook_clock.now());
            Ok(crate::CaptureFormat {
                width: 64,
                height: 64,
                fps: 30,
            })
        }));
        let warnings: Arc<Lock<Vec<String>>> = Arc::default();
        let states: Arc<Lock<Vec<SourceRun>>> = Arc::default();
        let on_event: OnEngineEvent = Arc::new({
            let warnings = warnings.clone();
            let states = states.clone();
            move |event| match event {
                EngineEvent::Warning(message) => warnings.lock().push(message),
                EngineEvent::Source(status) if status.source == "cam" => {
                    states.lock().push(status.state);
                }
                _ => {}
            }
        });

        // Snapshot and Doctor never open or enumerate a turned-off camera.
        let snap_err =
            crate::snapshot::take_frame(&platform, &setup, "cam", &Arc::default()).unwrap_err();
        assert!(snap_err.to_string().contains("turned off"), "{snap_err}");
        let report = crate::doctor::doctor_writing(&platform, Some(&setup), None, &|_| false);
        let cam_check = report
            .checks
            .iter()
            .find(|c| c.name == "source: cam")
            .unwrap();
        assert_eq!(cam_check.status, CheckStatus::Ok, "{cam_check:?}");
        assert_eq!(cam_check.detail, "turned off");
        assert_eq!(platform.identity_calls.load(Ordering::Relaxed), 0);

        let mut iso_setup = setup.clone();
        iso_setup.recording.program.enabled = false;
        iso_setup.recording.iso.enabled = true;
        iso_setup.recording.iso.sources = vec!["cam".into()];
        let iso_report =
            crate::doctor::doctor_writing(&platform, Some(&iso_setup), None, &|_| false);
        let iso_check = iso_report
            .checks
            .iter()
            .find(|c| c.name == "source: cam")
            .unwrap();
        assert_eq!(iso_check.status, CheckStatus::Problem, "{iso_check:?}");

        let engine = Engine::start(&platform, &setup, None, Some(on_event)).unwrap();
        let wait_for = |pred: &dyn Fn() -> bool, what: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for {what}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        let cam_status = || engine.sources().into_iter().find(|s| s.source == "cam");
        wait_for(
            &|| cam_status().is_some_and(|s| s.state == SourceRun::Off),
            "cam initially off",
        );
        assert_eq!(
            cam_status().unwrap().detail.as_deref(),
            Some(SOURCE_OFF_MANUAL)
        );
        assert_eq!(opens.load(Ordering::SeqCst), 0);

        // Even a virtual camera source target cannot open a disabled camera.
        *engine.inner.camera_source.lock() = Some("cam".into());
        engine.update(&iso_setup, 1).unwrap();
        assert!(engine.wait_sources(
            &["cam".into()],
            engine.reconcile_gen(),
            Duration::from_secs(3)
        ));
        assert_eq!(opens.load(Ordering::SeqCst), 0);
        *engine.inner.camera_source.lock() = None;

        // Recording refuses at once when a disabled camera is listed for ISO,
        // without opening the device or creating the folder.
        struct RecordingOnlyOk;
        impl crate::RecordingOnly for RecordingOnlyOk {
            fn without_replay(&self, commit: &mut dyn FnMut()) -> Option<bool> {
                commit();
                Some(true)
            }
            fn guard(
                &self,
                _reconnect_live: bool,
            ) -> anyhow::Result<Box<dyn crate::RecordingGuard + '_>> {
                Ok(Box::new(()))
            }
        }
        let rec_err = engine
            .record(&RecordOptions {
                check_recording_only: Arc::new(RecordingOnlyOk),
                folder: None,
                duration: None,
                stop: Arc::new(AtomicBool::new(false)),
                on_start: None,
                on_split: None,
                on_status: None,
                on_take: None,
                control: None,
            })
            .unwrap_err();
        assert!(rec_err.to_string().contains("turned off"), "{rec_err}");
        assert_eq!(opens.load(Ordering::SeqCst), 0);

        // Turning it on opens the camera; turning it off releases the capture
        // and removes its frame slot from the live engine.
        let mut on = setup.clone();
        if let SourceKind::Camera(cam) = &mut on.sources[0].kind {
            cam.enabled = true;
        }
        engine.update(&on, 2).unwrap();
        assert!(engine.wait_sources(
            &["cam".into()],
            engine.reconcile_gen(),
            Duration::from_secs(5)
        ));
        assert_eq!(cam_status().unwrap().state, SourceRun::Running);
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        states.lock().clear();
        engine.update(&setup, 3).unwrap();
        assert!(engine.wait_sources(
            &["cam".into()],
            engine.reconcile_gen(),
            Duration::from_secs(5)
        ));
        assert_eq!(cam_status().unwrap().state, SourceRun::Off);
        {
            let state = engine.inner.state.read();
            let live = &state.sources["cam"];
            assert!(live.opened.is_none() && live.video.is_none());
        }
        assert!(!engine.inner.control.captured().iter().any(|id| id == "cam"));
        assert!(states.lock().contains(&SourceRun::Off));

        // While pinned by an ISO recording, turning the camera off waits until
        // the recording releases its pin and keeps reporting Running meanwhile.
        engine.update(&on, 4).unwrap();
        assert!(engine.wait_sources(
            &["cam".into()],
            engine.reconcile_gen(),
            Duration::from_secs(5)
        ));
        assert_eq!(opens.load(Ordering::SeqCst), 2);
        engine.inner.state.lock().pins.push("cam".into());
        engine.update(&setup, 5).unwrap();
        assert!(engine.wait_sources(
            &["cam".into()],
            engine.reconcile_gen(),
            Duration::from_secs(5)
        ));
        assert_eq!(cam_status().unwrap().state, SourceRun::Running);
        assert!(
            warnings
                .lock()
                .iter()
                .any(|w| w.contains("cam: the recording keeps the source as it was"))
        );
        engine.release_pins();
        wait_for(
            &|| cam_status().is_some_and(|s| s.state == SourceRun::Off),
            "cam closes once unpinned",
        );
        assert!(engine.inner.state.read().sources["cam"].opened.is_none());
        engine.stop();
    }

    #[test]
    fn camera_shutdown_when_hidden_follows_consumers_and_iso_recording() {
        use isocast_protocol::api::SOURCE_OFF_HIDDEN;

        let setup = Setup::from_toml(
            r#"
version = 1
name = "cam-auto-off"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "bars"
kind = "test_pattern"
width = 64
height = 64
fps = 30
[[sources]]
id = "cam"
kind = "camera"
device = "fake-cam"
shutdown_when_hidden = true
[[scenes]]
id = "screen-only"
items = [
  { id = "bars", source = "bars", rect = { x = 0, y = 0, width = 64, height = 64 } },
  { id = "cam-hidden", source = "cam", visible = false, rect = { x = 0, y = 0, width = 64, height = 64 } },
]
[[scenes]]
id = "with-cam"
items = [{ id = "cam", source = "cam", rect = { x = 0, y = 0, width = 64, height = 64 } }]
[recording]
folder = "/nonexistent/isocast-engine-cam-auto-test"
[recording.program]
enabled = false
encoder = { codec = "h264" }
[recording.iso]
enabled = true
sources = ["cam"]
encoder = { codec = "h264" }
"#,
        )
        .unwrap();
        let opens = Arc::new(AtomicU64::new(0));
        let hook_opens = opens.clone();
        let mut platform = inert::Inert::default();
        let hook_clock = platform.clone();
        platform.camera = Some(Arc::new(move |_, sink| {
            hook_opens.fetch_add(1, Ordering::SeqCst);
            (sink.frame)((), hook_clock.now());
            Ok(crate::CaptureFormat {
                width: 64,
                height: 64,
                fps: 30,
            })
        }));
        let engine = Engine::start(&platform, &setup, None, None).unwrap();
        let wait_for = |pred: &dyn Fn() -> bool, what: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for {what}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        let cam_status = || engine.sources().into_iter().find(|s| s.source == "cam");

        // Hidden on the starting scene and not actively recording: stays off
        // without ever opening the camera, even though ISO lists it.
        wait_for(
            &|| cam_status().is_some_and(|s| s.state == SourceRun::Off),
            "cam starts off while hidden",
        );
        thread::sleep(Duration::from_millis(150));
        assert_eq!(cam_status().unwrap().state, SourceRun::Off);
        assert_eq!(
            cam_status().unwrap().detail.as_deref(),
            Some(SOURCE_OFF_HIDDEN)
        );
        assert_eq!(opens.load(Ordering::SeqCst), 0);

        // An active consumer (such as studio mode preview) opens it.
        engine
            .inner
            .timeline
            .set_consumer(ActiveConsumer::Preview(CanvasId::Main), ["cam"]);
        wait_for(
            &|| cam_status().is_some_and(|s| s.state == SourceRun::Running),
            "cam opens for preview consumer",
        );
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        // Toggling shutdown_when_hidden while active does not reopen the device.
        let mut always_on = setup.clone();
        if let SourceKind::Camera(cam) = &mut always_on.sources[1].kind {
            cam.shutdown_when_hidden = false;
        }
        engine.update(&always_on, 1).unwrap();
        assert!(engine.wait_sources(
            &["cam".into()],
            engine.reconcile_gen(),
            Duration::from_secs(3)
        ));
        engine.update(&setup, 2).unwrap();
        assert!(engine.wait_sources(
            &["cam".into()],
            engine.reconcile_gen(),
            Duration::from_secs(3)
        ));
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        // Clearing the consumer keeps it open across the brief grace period,
        // then closes it once CAMERA_IDLE_GRACE elapses.
        engine
            .inner
            .timeline
            .clear_consumer(ActiveConsumer::Preview(CanvasId::Main));
        wait_for(
            &|| engine.inner.state.read().hidden_since.contains_key("cam"),
            "grace timer started",
        );
        assert_eq!(cam_status().unwrap().state, SourceRun::Running);
        platform
            .clock_offset_ns
            .fetch_add(4_000_000_000, Ordering::Relaxed);
        wait_for(
            &|| cam_status().is_some_and(|s| s.state == SourceRun::Off),
            "cam closes after grace",
        );
        assert!(engine.inner.state.read().sources["cam"].opened.is_none());

        // Starting a recording whose ISO list includes the camera wakes it
        // before the required-source wait (Inert stops later at volume/writer).
        let dir = std::env::temp_dir().join(format!(
            "isocast-cam-auto-iso-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct RecordingOnlyOk;
        impl crate::RecordingOnly for RecordingOnlyOk {
            fn without_replay(&self, commit: &mut dyn FnMut()) -> Option<bool> {
                commit();
                Some(true)
            }
            fn guard(
                &self,
                _reconnect_live: bool,
            ) -> anyhow::Result<Box<dyn crate::RecordingGuard + '_>> {
                Ok(Box::new(()))
            }
        }
        let err = engine
            .record(&RecordOptions {
                check_recording_only: Arc::new(RecordingOnlyOk),
                folder: Some(dir.clone()),
                duration: None,
                stop: Arc::new(AtomicBool::new(false)),
                on_start: None,
                on_split: None,
                on_status: None,
                on_take: None,
                control: None,
            })
            .unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(opens.load(Ordering::SeqCst), 2, "record error: {err:#}");
        assert!(
            !err.to_string().contains("could not start source"),
            "record should have opened cam before failing on Inert: {err:#}"
        );
        engine.stop();
    }
}
