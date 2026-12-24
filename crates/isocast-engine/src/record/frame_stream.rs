//! Monitors' video (`frames`): a target's picture (the program, studio
//! mode's preview or a source) as low-latency H.264 from the platform
//! encoder. Everyone watching the same target at the same size and profile shares one
//! encoder thread, which runs only while someone watches, at the highest
//! rate any of them asks for (a viewer can change its rate at any time, as
//! the app does while the user drags on the canvas). Each record is encoded
//! once (see `isocast_protocol::api::frames`) and the same bytes go to
//! every viewer.
//!
//! A monitor-only GPU stage resizes mismatched frames before encoding;
//! native encoders need not support implicit scaling. Both the stage and
//! encoder are shared by `frames` clients and WHEP viewers at this width.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use isocast_protocol::ScaleFilter;
use isocast_protocol::api::{H264Profile, frames};

use crate::gpu::Gpu;
use crate::source::FrameSlot;
use crate::stream::flv::{avc_decoder_configuration, closed_idr};
use crate::{EncodedVideo, EncoderFrameFormat, LiveVideoSpec, Platform, Time, VideoEncoder};

use super::iso_frames::IsoFrames;

/// Bits per pixel per frame: a sharp monitor picture of a screen.
const BITS_PER_PIXEL: f64 = 0.1;
/// Keyframes come at least this often. A viewer joining or falling behind
/// gets one at once, and nothing is lost on the way, so more would only
/// add bitrate spikes (and a slower frame, mid-drag).
const KEYFRAME_SECONDS: u32 = 60;
/// Records a viewer may fall behind before it skips ahead to the next
/// keyframe (a frame can come with a revision record).
const VIEWER_QUEUE: usize = 16;
/// How long to wait for a frame before checking on viewers, the target and
/// keyframe requests.
const WAIT: Duration = Duration::from_millis(50);
/// The longest an encoded frame may take to come out.
const ENCODE_TIMEOUT: Duration = Duration::from_millis(100);
/// Initial and maximum delay between recovery keyframes for a viewer whose
/// queue filled up, so one stalled viewer cannot force all-intra encoding.
const RECOVERY_FIRST: Duration = Duration::from_millis(500);
const RECOVERY_MAX: Duration = Duration::from_secs(16);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// One record's bytes, shared by every viewer.
pub type Record = Arc<[u8]>;

/// The most frames a second a stream sends.
pub const MAX_FPS: u32 = 60;

/// What a stream shows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub(crate) target: String,
    pub(crate) max_width: Option<u32>,
    pub(crate) profile: H264Profile,
}

/// The running streams.
#[derive(Default)]
pub(crate) struct Streams {
    running: Mutex<HashMap<Key, Arc<Shared>>>,
    workers: Mutex<Vec<thread::JoinHandle<()>>>,
    stopping: AtomicBool,
}

/// Native encoders must finish destruction before the daemon exits and runs
/// driver-library finalizers. Removing a stream from the map is not completion:
/// its worker still owns the encoder and GPU conversion stage at that point.
pub(crate) fn stop(streams: &Streams) {
    // Serialize shutdown with admission and other stop callers. Workers never
    // take this lock, including while removing themselves from the map.
    let mut workers = lock(&streams.workers);
    streams.stopping.store(true, Ordering::SeqCst);
    for worker in workers.drain(..) {
        let _ = worker.join();
    }
}

/// Where a target's frames arrive and, for pictures drawn on the canvas's
/// frame grid (the program and the preview), that grid (when it starts and
/// its rate) and the setup revision each frame was drawn from.
pub(crate) struct Source<F> {
    pub(crate) slot: Arc<FrameSlot<F>>,
    pub(crate) grid: Option<(Time, u32)>,
    pub(crate) drawn: Option<Arc<Drawn>>,
    pub(crate) zoomed: Option<Arc<Zoomed>>,
}

/// What a program (or preview) frame was drawn from: the setup revision,
/// and the layout generation (see [`crate::record::Engine::resolved`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub revision: u64,
    pub generation: u64,
}

/// What recent program frames were drawn from, as contiguous `[first, last]`
/// tick runs per `Stamp`. A still scene collapses into one run so a late or
/// resized monitor reading an earlier unchanged tick never loses its revision.
pub(crate) type Drawn = Runs<Stamp>;

/// What the items zoomed to the mouse show in recent frames, likewise.
pub(crate) type Zoomed = Runs<Vec<isocast_protocol::zoom::ZoomedItem>>;

type Runs<T> = Mutex<VecDeque<(Time, Time, T)>>;

/// Distinct stamp runs kept: more than any frame waits to be streamed.
const DRAWN_KEPT: usize = 32;

/// Note that the frame at `tick` was drawn from `stamp`.
pub(crate) fn drawn<T: PartialEq>(drawn: &Runs<T>, tick: Time, stamp: T) {
    let mut drawn = lock(drawn);
    if let Some((_, last, current)) = drawn.back_mut()
        && *current == stamp
        && tick >= *last
    {
        *last = tick;
        return;
    }
    if drawn.len() == DRAWN_KEPT {
        drawn.pop_front();
    }
    drawn.push_back((tick, tick, stamp));
}

/// What the frame at `tick` was drawn from, if known.
pub(crate) fn stamp_at<T: Clone>(drawn: &Runs<T>, tick: Time) -> Option<T> {
    let drawn = lock(drawn);
    drawn
        .iter()
        .rev()
        .find(|(first, last, _)| tick >= *first && tick <= *last)
        .map(|(_, _, stamp)| stamp.clone())
}

pub(crate) struct Shared {
    cover: Option<Arc<crate::cover::Cover>>,
    viewers: Mutex<Vec<Viewer>>,
    want_keyframe: AtomicBool,
    feedback_at: Mutex<Option<std::time::Instant>>,
    next_viewer: AtomicU64,
}

struct Viewer {
    id: u64,
    tx: SyncSender<(u64, Record)>,
    /// The most frames a second it wants.
    fps: Arc<AtomicU32>,
    /// Has the current config and a keyframe, so frames decode.
    synced: bool,
    /// Fell behind because its bounded queue was full; recovered with backed-off
    /// keyframes rather than urgent `want_keyframe` requests.
    stalled: bool,
    /// The setup revision and layout generation it was last told frames
    /// show.
    revision: Option<Stamp>,
}

/// One client watching a target: the stream's records, in order, until
/// dropped. The channel closes when the stream ends (after an end record
/// saying why, when there is room for it).
pub struct FrameFeed {
    /// Cover generation and bytes. The generation is local, never on the wire.
    pub records: Receiver<(u64, Record)>,
    fps: Arc<AtomicU32>,
    shared: Arc<Shared>,
    id: u64,
}

impl FrameFeed {
    pub fn is_program(&self) -> bool {
        self.shared.cover.is_some()
    }

    /// A new connection or a Cover cut needs a fresh IDR immediately,
    /// independent of the rate limit on viewer feedback.
    pub fn connected(&self) {
        self.shared.want_keyframe.store(true, Ordering::SeqCst);
    }

    /// PLI/FIR recovery is coalesced and rate-limited by the shared encoder.
    pub fn request_keyframe(&self) {
        let mut last = lock(&self.shared.feedback_at);
        if last.is_none_or(|last| last.elapsed() >= Duration::from_secs(1)) {
            *last = Some(std::time::Instant::now());
            self.shared.want_keyframe.store(true, Ordering::SeqCst);
        }
    }

    /// A handle that changes how many frames a second this viewer wants,
    /// from any thread; the stream follows from its next frame, without a
    /// new keyframe.
    pub fn rate(&self) -> FeedRate {
        FeedRate(self.fps.clone())
    }
}

/// Changes a viewer's rate (see [`FrameFeed::rate`]).
#[derive(Clone)]
pub struct FeedRate(Arc<AtomicU32>);

impl FeedRate {
    pub fn set(&self, fps: u32) {
        self.0.store(fps.clamp(1, MAX_FPS), Ordering::Relaxed);
    }
}

/// The highest rate any running stream's viewer asks for.
pub(crate) fn highest_rate(streams: &Streams) -> Option<u32> {
    let running = lock(&streams.running);
    running
        .values()
        .flat_map(|shared| {
            lock(&shared.viewers)
                .iter()
                .map(|viewer| viewer.fps.load(Ordering::Relaxed))
                .collect::<Vec<_>>()
        })
        .max()
}

impl Drop for FrameFeed {
    fn drop(&mut self) {
        lock(&self.shared.viewers).retain(|viewer| viewer.id != self.id);
    }
}

/// Watch `key`'s stream at up to `fps` frames a second, starting it if
/// nobody watches it yet. `source` finds where the target's frames arrive
/// (looked up again all the time, since a source can reopen, and given the
/// stream's rate then), or says why it can't.
pub(crate) fn watch<P: Platform>(
    streams: &Arc<Streams>,
    platform: &P,
    key: Key,
    fps: u32,
    cover: Option<Arc<crate::cover::Cover>>,
    source: impl Fn(u32) -> Result<Source<P::Frame>, String> + Send + 'static,
) -> Result<FrameFeed, String> {
    let mut workers = lock(&streams.workers);
    if streams.stopping.load(Ordering::SeqCst) {
        return Err("engine stopped".into());
    }
    // Finished threads have already dropped their encoders; do not retain one
    // handle for every monitor ever opened during a long-lived engine session.
    workers.retain(|worker| !worker.is_finished());
    let (tx, records) = sync_channel(VIEWER_QUEUE);
    // Held while the viewer is added, so a stream whose last viewer just
    // left can't remove itself in between.
    let mut running = lock(&streams.running);
    let shared = match running.get(&key) {
        Some(shared) => shared.clone(),
        None => {
            let shared = Arc::new(Shared {
                cover,
                viewers: Mutex::new(Vec::new()),
                want_keyframe: AtomicBool::new(true),
                feedback_at: Mutex::new(None),
                next_viewer: AtomicU64::new(0),
            });
            running.insert(key.clone(), shared.clone());
            let (streams, stream, platform) = (streams.clone(), shared.clone(), platform.clone());
            let (failed_streams, failed_stream, failed_key) =
                (streams.clone(), stream.clone(), key.clone());
            let worker = isocast_diagnostics::spawn(
                format!("frames {}", key.target),
                move || loop {
                    match isocast_diagnostics::contain("encoded preview GPU draw", || {
                        run(&streams, &stream, &key, &platform, &source)
                    }) {
                        Ok(()) => break,
                        Err(_)
                            if platform.reconnect_live_video()
                                && platform.recording_device_failed() =>
                        {
                            for viewer in lock(&stream.viewers).iter_mut() {
                                viewer.synced = false;
                                viewer.stalled = false;
                            }
                        }
                        Err(why) => {
                            end(&streams, &key, &stream, &why);
                            break;
                        }
                    }
                },
                move |why| end(&failed_streams, &failed_key, &failed_stream, &why),
            )
            .expect("could not start a frame stream thread");
            workers.push(worker);
            shared
        }
    };
    let id = shared.next_viewer.fetch_add(1, Ordering::Relaxed);
    let fps = Arc::new(AtomicU32::new(fps.clamp(1, MAX_FPS)));
    lock(&shared.viewers).push(Viewer {
        id,
        tx,
        fps: fps.clone(),
        synced: false,
        stalled: false,
        revision: None,
    });
    shared.want_keyframe.store(true, Ordering::SeqCst);
    Ok(FrameFeed {
        records,
        fps,
        shared,
        id,
    })
}

/// The encoder for one input size.
struct Encoding<E> {
    encoder: E,
    input: (u32, u32),
    output: (u32, u32),
    /// The rate it was told to expect: the last one it accepted.
    fps: u32,
    /// Don't retry an unchanged refused request on every picture.
    refused: Option<u32>,
    /// This encoder's rate status, for the governor.
    notice: crate::governor::PreviewRate,
    /// The current config record.
    config: Option<Record>,
    last_pts: Option<Time>,
    /// The setup revision of frames given to the encoder and not out yet,
    /// by time.
    revisions: VecDeque<(Time, Option<Stamp>, u64)>,
    cover: u64,
    /// Next time a recovery keyframe may be emitted for a stalled viewer,
    /// kept separate from `Shared::want_keyframe` so it cannot bypass
    /// governor pause during Cover.
    recovery_at: Option<Instant>,
    recovery_delay: Duration,
}

impl<E> Encoding<E> {
    fn take_recovery_keyframe(&mut self, now: Instant) -> bool {
        if self.recovery_at.is_some_and(|at| now >= at) {
            // Defer until `deliver_at` sees whether the recovery IDR fit, so
            // back-to-back frames do not queue duplicates while it encodes.
            self.recovery_at = Some(now + self.recovery_delay);
            true
        } else {
            false
        }
    }
}

/// Encode the target's frames, at most as many a second as any viewer
/// wants, until nobody watches or the target goes away.
fn run<P: Platform>(
    streams: &Streams,
    shared: &Arc<Shared>,
    key: &Key,
    platform: &P,
    source: impl Fn(u32) -> Result<Source<P::Frame>, String>,
) {
    let mut encoding: Option<Encoding<P::VideoEncoder>> = None;
    // Reuse the existing bounded GPU resize/conversion machinery, but with
    // an independent pool and no recording filters or routes. Matching-size
    // and matching-format monitors bypass it. No pixel readback.
    let mut scaling: Option<IsoFrames<P>> = None;
    let mut gpu_retries = 0;
    let (mut scaled_tx, mut scaled_rx) = sync_channel(1);
    let mut pace = Pace::default();
    let mut effective_key = key.clone();
    let mut rebinding = false;
    loop {
        if streams.stopping.load(Ordering::SeqCst) {
            return end(streams, key, shared, "engine stopped");
        }
        let fps = lock(&shared.viewers)
            .iter()
            .map(|viewer| viewer.fps.load(Ordering::Relaxed))
            .max();
        let Some(fps) = fps else {
            let mut running = lock(&streams.running);
            if lock(&shared.viewers).is_empty() {
                remove(&mut running, key, shared);
                return;
            }
            continue;
        };
        if platform.reconnect_live_video() && platform.retiring_video() {
            if encoding.is_some() || scaling.is_some() {
                if let Some(old) = encoding.take() {
                    old.encoder.retire_device();
                }
                rebinding = true;
                scaling = None;
                (scaled_tx, scaled_rx) = sync_channel(1);
                for viewer in lock(&shared.viewers).iter_mut() {
                    viewer.synced = false;
                    viewer.stalled = false;
                }
                pace = Pace::default();
            }
            thread::sleep(Duration::from_millis(20));
            continue;
        }
        // A suspended feed still owes its viewers one safe keyframe.
        // Start on the next tick even at very low requested rates.
        let cover = shared.cover.as_ref().map_or(0, |gate| gate.times());
        let cut = cover != 0 && encoding.as_ref().is_none_or(|e| e.cover != cover);
        let allowed = crate::governor::monitor_fps(fps);
        let refresh = (cut || shared.want_keyframe.load(Ordering::SeqCst))
            && shared.cover.as_ref().is_some_and(|gate| gate.is_on());
        if allowed == 0 && !refresh {
            thread::sleep(WAIT);
            continue;
        }
        let fps = if allowed == 0 { fps } else { allowed };
        let Source {
            slot,
            mut grid,
            drawn,
            ..
        } = match source(fps) {
            Ok(source) => source,
            Err(why) => return end(streams, key, shared, &why),
        };
        if cut {
            pace = Pace::default();
            grid = None;
            shared.want_keyframe.store(true, Ordering::SeqCst);
        }
        // Someone who just joined (or a stalled viewer whose recovery backoff
        // elapsed) gets the newest frame again. Recovery does not feed
        // `refresh` above, so it never bypasses a governor pause.
        let recovery_due = encoding
            .as_ref()
            .and_then(|e| e.recovery_at)
            .is_some_and(|at| Instant::now() >= at);
        let again = || shared.want_keyframe.load(Ordering::SeqCst) || recovery_due;
        let Some((frame, at)) = pace.next(platform, &slot, grid, fps, again) else {
            continue;
        };
        let size = platform.frame_size(&frame);
        effective_key.max_width = Some(
            super::shared_frames::fitted(
                size,
                crate::governor::monitor_size((key.max_width, None)),
            )
            .0,
        );
        let needs_stage = needs_conversion(
            size,
            scaled(size, effective_key.max_width),
            platform.frame_is_ycbcr(&frame),
            platform.encoder_frame_format(),
        );
        if encoding
            .as_ref()
            .is_none_or(|e| e.input != size || e.output != scaled(size, effective_key.max_width))
            || scaling.is_some() != needs_stage
        {
            let started = start_encoder(platform, size, &effective_key, fps).and_then(|started| {
                let scaling = if needs_stage {
                    Some(
                        IsoFrames::new(
                            platform,
                            Gpu::for_preview(platform)?,
                            &key.target,
                            started.output,
                            None,
                            Time::from_nanos(0),
                            ScaleFilter::Area,
                        )?
                        .with_cached_imports(),
                    )
                } else {
                    None
                };
                Ok((started, scaling))
            });
            match started {
                Ok((started, resized)) => {
                    rebinding = false;
                    encoding = Some(started);
                    scaling = resized;
                    shared.want_keyframe.store(true, Ordering::SeqCst);
                }
                Err(_) if platform.reconnect_live_video() && platform.recording_device_failed() => {
                    continue;
                }
                // The generation may retire for longer than five seconds.
                // After publication only a real sibling reopen lease is a
                // reason to wait further; don't retry an unrelated failure.
                Err(e)
                    if rebinding
                        && (platform.retiring_video()
                            || e.is::<crate::RecoveryAdmissionBusy>()) =>
                {
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
                Err(err) => return end(streams, key, shared, &format!("{err:#}")),
            }
        }
        let frame = match &mut scaling {
            Some(stage) => {
                let resized = stage.draw(&frame, at).and_then(|pending| {
                    let Some(pending) = pending else {
                        return Ok(None);
                    };
                    let tx = scaled_tx.clone();
                    pending.then(move |frame, _| {
                        let _ = tx.try_send(frame);
                    });
                    // Only this optional monitor worker waits. The GPU polling
                    // thread never blocks, and unfinished pooled pixels cannot
                    // reach the encoder (or return to their pool) early.
                    scaled_rx
                        .recv_timeout(Duration::from_secs(1))
                        .map(Some)
                        .context("monitor GPU resize did not complete")
                });
                match resized {
                    Ok(Some(resized)) => {
                        // GPU reads are complete; don't pin the source pool
                        // while waiting for the native encoder's output.
                        drop(frame);
                        gpu_retries = 0;
                        resized
                    }
                    Ok(None) => continue,
                    Err(_)
                        if platform.reconnect_live_video()
                            && platform.recording_device_failed() =>
                    {
                        continue;
                    }
                    Err(_) if stage.device_lost() && gpu_retries < 3 => {
                        // Like the ISO stage, recover on a fresh shared device.
                        // Retain subscribers, but never retry a persistently
                        // failing device forever or spin while it reopens.
                        gpu_retries += 1;
                        scaling = None;
                        encoding = None;
                        // An old completion racing device loss must never be
                        // mistaken for the new stage's frame/timestamp.
                        (scaled_tx, scaled_rx) = sync_channel(1);
                        thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                    Err(err) if stage.device_lost() => {
                        return end(
                            streams,
                            key,
                            shared,
                            &format!(
                                "monitor GPU device lost after three recovery attempts: {err:#}"
                            ),
                        );
                    }
                    Err(err) => return end(streams, key, shared, &format!("{err:#}")),
                }
            }
            None => frame,
        };
        let encoding = encoding.as_mut().expect("started above");
        // A new rate goes to the running encoder: no new session, no
        // keyframe. One it refuses isn't fatal: it keeps its last rate
        // while frames are still picked at the new one, and that rate
        // isn't asked again until the request changes.
        let uncertain = encoding.encoder.rate_uncertain();
        if encoding.fps == fps && !uncertain && encoding.refused.take().is_some() {
            encoding.notice.result(None);
        } else if (encoding.fps != fps || uncertain) && encoding.refused != Some(fps) {
            let bitrate = bitrate_kbps(encoding.output, fps);
            match encoding.encoder.set_rate(fps, bitrate) {
                Ok(()) => {
                    encoding.fps = fps;
                    encoding.refused = None;
                    encoding.notice.result(None);
                }
                Err(err) => {
                    let message = format!(
                        "the {} monitor's last acknowledged encoder rate is {} fps; could not set {fps} fps: {err:#}",
                        key.target, encoding.fps
                    );
                    isocast_diagnostics::diagnostic!("warn"; "{message}");
                    encoding.refused = Some(fps);
                    encoding.notice.result(Some(message));
                }
            }
        }
        // Frame times must increase, even for a frame sent again.
        let pts = match encoding.last_pts {
            Some(last) if at <= last => last + Duration::from_millis(1),
            _ => at,
        };
        let recover = encoding.take_recovery_keyframe(Instant::now());
        let keyframe = shared.want_keyframe.swap(false, Ordering::SeqCst) || recover;
        let revision = drawn.and_then(|drawn| stamp_at(&drawn, at));
        let result = encoding
            .encoder
            .encode(&frame, pts, keyframe)
            .and_then(|()| {
                drop(frame);
                encoding.last_pts = Some(pts);
                if encoding.revisions.len() == DRAWN_KEPT {
                    encoding.revisions.pop_front();
                }
                encoding.revisions.push_back((pts, revision, cover));
                let mut out = encoding.encoder.receive_timeout(ENCODE_TIMEOUT)?;
                while let Some(encoded) = out {
                    deliver(shared, encoding, encoded);
                    out = encoding.encoder.receive()?;
                }
                Ok(())
            });
        if let Err(err) = result {
            if platform.reconnect_live_video() && platform.recording_device_failed() {
                continue;
            }
            return end(streams, key, shared, &format!("{err:#}"));
        }
    }
}

/// Picks the frames a monitor shows at a rate from a target's slot.
#[derive(Default)]
pub(crate) struct Pace {
    last: Option<Time>,
    /// A frame passed over for being off the grid.
    skipped: Option<Time>,
}

impl Pace {
    /// The next frame to show at `fps`, waiting up to [`WAIT`] for it; or,
    /// when none comes and `again` says so, the newest one again (a still
    /// screen only sends frames when it changes). `None` if none is due:
    /// ask again.
    pub(crate) fn next<P: Platform>(
        &mut self,
        platform: &P,
        slot: &FrameSlot<P::Frame>,
        grid: Option<(Time, u32)>,
        fps: u32,
        again: impl Fn() -> bool,
    ) -> Option<(P::Frame, Time)> {
        self.pick(platform, slot, grid, fps, again, WAIT)
    }

    /// With a zero wait, try the same frame grid without sleeping on the
    /// source: a shared-memory viewer has a readback to wake for instead.
    pub(super) fn pick<P: Platform>(
        &mut self,
        platform: &P,
        slot: &FrameSlot<P::Frame>,
        grid: Option<(Time, u32)>,
        fps: u32,
        again: impl Fn() -> bool,
        wait_limit: Duration,
    ) -> Option<(P::Frame, Time)> {
        self.pick_with(
            || platform.now(),
            slot,
            grid,
            fps,
            again,
            wait_limit,
            |frame| P::retain_frame(frame, crate::FrameUse::Auxiliary),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn pick_with<F: Clone>(
        &mut self,
        now: impl Fn() -> Time,
        slot: &FrameSlot<F>,
        grid: Option<(Time, u32)>,
        fps: u32,
        again: impl Fn() -> bool,
        wait_limit: Duration,
        retain: impl FnOnce(&F) -> Option<F>,
    ) -> Option<(F, Time)> {
        let period = Duration::from_secs(1) / fps;
        // On the canvas's grid at a multiple of the stream's rate, only every
        // n-th tick from its start: then every program and preview stream at
        // a rate carries the same ticks, and a window showing several
        // monitors redraws them together (one composite a frame, not one
        // per monitor).
        let grid = grid.filter(|&(_, rate)| rate % fps == 0 && rate >= 2 * fps);
        // A frame at least about a period after the last one, so a 60 fps
        // program is shown at 30 without waking for the frames between.
        let from = self
            .last
            .map_or(Time::from_nanos(i64::MIN), |last| last + period * 3 / 4);
        let from = self.skipped.map_or(from, |at| {
            from.max(Time::from_nanos(at.as_nanos().saturating_add(1)))
        });
        if let Some(wait) = from.as_nanos().checked_sub(now().as_nanos())
            && wait > 0
        {
            if wait_limit.is_zero() {
                return None;
            }
            thread::sleep(Duration::from_nanos(wait as u64).min(wait_limit));
        }
        let (picked, allow_off_grid) = match slot.wait_from(from, wait_limit) {
            Some(frame) => (Some(frame), false),
            None if again() => (slot.newest_timed(), true),
            // Still-scene monitor slots omit reused ticks: a frame that fell
            // off-grid (or inside `last + 3/4 period`) would never be followed
            // by an on-grid tick, so deliver it once a full period passes.
            None => {
                let stale = (self.skipped.is_some() || self.last.is_some())
                    .then(|| slot.newest_timed())
                    .flatten()
                    .filter(|(_, at)| {
                        self.last.is_none_or(|last| *at > last)
                            && now().saturating_since(*at) >= period
                    });
                (stale, true)
            }
        };
        let (frame, at) = picked?;
        if let Some((start, rate)) = grid
            && !allow_off_grid
            && at
                .ticks_since(start, rate)
                .rem_euclid(i64::from(rate / fps))
                != 0
        {
            self.skipped = Some(at);
            return None;
        }
        // Advance `last` only after `retain` succeeds so a transient auxiliary
        // refusal does not permanently drop a still frame.
        let Some(frame) = retain(&frame) else {
            if !wait_limit.is_zero() {
                thread::sleep(wait_limit.min(Duration::from_millis(5)));
            }
            return None;
        };
        self.last = Some(at);
        self.skipped = None;
        Some((frame, at))
    }
}

/// An encoder for frames of `input` size at `fps`, scaled to the stream's
/// width.
fn start_encoder<P: Platform>(
    platform: &P,
    input: (u32, u32),
    key: &Key,
    fps: u32,
) -> Result<Encoding<P::VideoEncoder>> {
    let output = scaled(input, key.max_width);
    let encoder = platform.create_video_encoder(&LiveVideoSpec {
        profile: key.profile,
        width: output.0,
        height: output.1,
        fps,
        bitrate_kbps: bitrate_kbps(output, fps),
        keyframe_interval: fps * KEYFRAME_SECONDS,
        constant_bitrate: false,
        low_latency: true,
    })?;
    Ok(Encoding {
        encoder,
        input,
        output,
        fps,
        refused: None,
        notice: crate::governor::PreviewRate::new(),
        config: None,
        last_pts: None,
        revisions: VecDeque::with_capacity(DRAWN_KEPT),
        cover: 0,
        recovery_at: None,
        recovery_delay: RECOVERY_FIRST,
    })
}

/// Native encoders receive their own size and Y'CbCr/BGRA frame family.
fn needs_conversion(
    input: (u32, u32),
    output: (u32, u32),
    ycbcr: bool,
    format: EncoderFrameFormat,
) -> bool {
    input != output || ycbcr != (format == EncoderFrameFormat::Ycbcr)
}

/// The bitrate for `size` at `fps`.
fn bitrate_kbps((width, height): (u32, u32), fps: u32) -> u32 {
    let bits = f64::from(width) * f64::from(height) * f64::from(fps) * BITS_PER_PIXEL;
    ((bits / 1000.0) as u32).max(300)
}

/// `size` scaled down to at most `max_width` wide, keeping its shape, in
/// even numbers (4:2:0 H.264 needs them).
fn scaled((width, height): (u32, u32), max_width: Option<u32>) -> (u32, u32) {
    let (w, h) = match max_width {
        Some(max) if max > 0 && max < width => (
            max,
            ((u64::from(height) * u64::from(max) + u64::from(width) / 2) / u64::from(width)) as u32,
        ),
        _ => (width, height),
    };
    ((w & !1).max(2), (h & !1).max(2))
}

/// Send an encoded frame to every viewer: a viewer that isn't in sync yet
/// (just joined, or fell behind) gets the config and waits for a keyframe;
/// one that doesn't know the setup revision the frame shows is told first.
fn deliver<E>(shared: &Shared, encoding: &mut Encoding<E>, encoded: EncodedVideo) {
    deliver_at(shared, encoding, encoded, Instant::now());
}

fn deliver_at<E>(shared: &Shared, encoding: &mut Encoding<E>, encoded: EncodedVideo, now: Instant) {
    let (width, height) = encoding.output;
    let (revision, cover) = match encoding
        .revisions
        .iter()
        .position(|(pts, ..)| *pts == encoded.pts)
    {
        Some(index) => {
            let (_, revision, cover) = encoding.revisions[index];
            encoding.revisions.drain(..=index);
            (revision, cover)
        }
        None => (None, 0),
    };
    if shared
        .cover
        .as_ref()
        .is_some_and(|gate| gate.times() != cover)
    {
        return; // A late completion, including a pending resize.
    }
    let cut = encoding.cover != cover;
    if cut && (!encoded.keyframe || !closed_idr(&encoded.data)) {
        shared.want_keyframe.store(true, Ordering::SeqCst);
        return;
    }
    encoding.cover = cover;
    let mut config_changed = false;
    if let Some(record) = encoded
        .parameter_sets
        .as_ref()
        .filter(|_| encoded.keyframe)
        .and_then(avc_decoder_configuration)
    {
        let current = encoding.config.as_deref().map(|c| &c[frames::HEADER..]);
        if current != Some(&record[..]) {
            encoding.config =
                Some(frames::encode(frames::CONFIG, 0, width, height, &record).into());
            config_changed = true;
        }
    }
    let kind = match encoded.keyframe {
        true => frames::KEY_FRAME,
        false => frames::FRAME,
    };
    let seq = encoded.pts.as_nanos().max(0) as u64;
    let record: Record = frames::encode(kind, seq, width, height, &encoded.data).into();
    let revision_record: Option<Record> = revision.map(|stamp| {
        let mut payload = [0u8; 16];
        payload[..8].copy_from_slice(&stamp.revision.to_be_bytes());
        payload[8..].copy_from_slice(&stamp.generation.to_be_bytes());
        frames::encode(frames::REVISION, seq, 0, 0, &payload).into()
    });
    let mut unsynced_new = false;
    let mut stalled_behind = false;
    let mut keyframe_full = false;
    let has_config = encoding.config.is_some();
    lock(&shared.viewers).retain_mut(|viewer| {
        if cut {
            viewer.synced = false;
            viewer.revision = None;
        }
        if encoded.keyframe && (!viewer.synced || config_changed) {
            viewer.synced = false;
            if let Some(config) = &encoding.config {
                match viewer.tx.try_send((cover, config.clone())) {
                    Ok(()) => viewer.synced = true,
                    Err(TrySendError::Full(_)) => {
                        viewer.stalled = true;
                        keyframe_full = true;
                    }
                    Err(TrySendError::Disconnected(_)) => return false,
                }
            }
        }
        if viewer.synced
            && let Some(update) = &revision_record
            && viewer.revision != revision
        {
            match viewer.tx.try_send((cover, update.clone())) {
                Ok(()) => viewer.revision = revision,
                Err(TrySendError::Full(_)) => {
                    viewer.synced = false;
                    viewer.stalled = true;
                    keyframe_full |= encoded.keyframe;
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        if viewer.synced {
            match viewer.tx.try_send((cover, record.clone())) {
                Ok(()) => viewer.stalled = false,
                Err(TrySendError::Full(_)) => {
                    viewer.synced = false;
                    viewer.stalled = true;
                    keyframe_full |= encoded.keyframe;
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        if !viewer.synced {
            // Told again once back in sync.
            viewer.revision = None;
            if viewer.stalled {
                stalled_behind = true;
            } else if !encoded.keyframe || !has_config {
                unsynced_new = true;
            }
        }
        true
    });
    if unsynced_new {
        shared.want_keyframe.store(true, Ordering::SeqCst);
    }
    if !stalled_behind {
        encoding.recovery_at = None;
        encoding.recovery_delay = RECOVERY_FIRST;
    } else if keyframe_full {
        // A keyframe itself hit a full queue: back off instead of setting
        // `want_keyframe`, avoiding an all-IDR storm and governor-pause bypass.
        encoding.recovery_at = Some(now + encoding.recovery_delay);
        encoding.recovery_delay = encoding.recovery_delay.saturating_mul(2).min(RECOVERY_MAX);
    } else if encoding.recovery_at.is_none() {
        encoding.recovery_at = Some(now + encoding.recovery_delay);
    }
}

/// Stop the stream: tell every viewer why, then close their channels.
fn end(streams: &Streams, key: &Key, shared: &Arc<Shared>, why: &str) {
    remove(&mut lock(&streams.running), key, shared);
    let record: Record = frames::encode(frames::END, 0, 0, 0, why.as_bytes()).into();
    let cover = shared.cover.as_ref().map_or(0, |gate| gate.times());
    for viewer in lock(&shared.viewers).drain(..) {
        let _ = viewer.tx.try_send((cover, record.clone()));
    }
}

/// Forget `shared` as `key`'s stream (unless another has taken its place).
fn remove(running: &mut HashMap<Key, Arc<Shared>>, key: &Key, shared: &Arc<Shared>) {
    if running
        .get(key)
        .is_some_and(|current| Arc::ptr_eq(current, shared))
    {
        running.remove(key);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stop_waits_for_worker_resource_destruction() {
        use super::*;

        struct Resource(SyncSender<&'static str>);
        impl Drop for Resource {
            fn drop(&mut self) {
                self.0.send("destroyed").unwrap();
            }
        }

        let streams = Arc::new(Streams::default());
        let worker_streams = streams.clone();
        let (events, received) = sync_channel(2);
        let finished = events.clone();
        lock(&streams.workers).push(thread::spawn(move || {
            let _resource = Resource(events);
            while !worker_streams.stopping.load(Ordering::SeqCst) {
                thread::yield_now();
            }
        }));
        stop(&streams);
        finished.send("stopped").unwrap();
        assert_eq!(received.recv().unwrap(), "destroyed");
        assert_eq!(received.recv().unwrap(), "stopped");
        stop(&streams);
    }

    #[test]
    fn monitor_conversion_matches_encoder_size_and_format() {
        use super::{
            EncoderFrameFormat::{Bgra, Ycbcr},
            needs_conversion,
        };
        let size = (640, 480);
        assert!(!needs_conversion(size, size, false, Bgra));
        assert!(!needs_conversion(size, size, true, Ycbcr));
        assert!(
            needs_conversion(size, size, true, Bgra),
            "native-size NV12 must become BGRA"
        );
        assert!(needs_conversion(size, size, false, Ycbcr));
        assert!(needs_conversion(size, (480, 360), false, Bgra));
        assert!(needs_conversion(size, (480, 360), true, Ycbcr));
    }

    #[test]
    fn cover_discards_late_monitor_completions_until_a_fresh_keyframe() {
        use super::*;
        let cover = Arc::new(crate::cover::Cover::default());
        let (tx, records) = sync_channel(VIEWER_QUEUE);
        let shared = Shared {
            cover: Some(cover.clone()),
            viewers: Mutex::new(vec![Viewer {
                id: 0,
                tx,
                fps: Arc::new(AtomicU32::new(30)),
                synced: true,
                stalled: false,
                revision: None,
            }]),
            want_keyframe: AtomicBool::new(false),
            feedback_at: Mutex::default(),
            next_viewer: AtomicU64::new(1),
        };
        let mut encoder = Encoding {
            encoder: (),
            input: (32, 32),
            output: (32, 32),
            fps: 30,
            refused: None,
            notice: crate::governor::PreviewRate::new(),
            config: Some(frames::encode(frames::CONFIG, 0, 32, 32, &[1]).into()),
            last_pts: None,
            revisions: VecDeque::new(),
            cover: 0,
            recovery_at: None,
            recovery_delay: RECOVERY_FIRST,
        };
        let frame = |n, keyframe| EncodedVideo {
            data: vec![0, 0, 0, 1, if n == 3 { 0x65 } else { 0x41 }],
            keyframe,
            pts: Time::from_nanos(n),
            dts: Time::from_nanos(n),
            parameter_sets: None,
        };
        for (n, generation) in [(1, 0), (2, 1), (3, 1)] {
            encoder
                .revisions
                .push_back((Time::from_nanos(n), None, generation));
        }
        cover.on(Time::from_nanos(2), true);
        deliver(&shared, &mut encoder, frame(1, true));
        // The encoder falsely marked a non-IDR slice as a keyframe.
        deliver(&shared, &mut encoder, frame(2, true));
        assert!(records.try_recv().is_err());
        assert!(shared.want_keyframe.load(Ordering::SeqCst));
        deliver(&shared, &mut encoder, frame(3, true));
        let seen: Vec<_> = records
            .try_iter()
            .map(|(generation, bytes)| {
                let record = frames::Record::read(&mut &bytes[..]).unwrap().unwrap();
                (generation, record.kind, record.seq)
            })
            .collect();
        assert_eq!(seen, [(1, frames::CONFIG, 0), (1, frames::KEY_FRAME, 3)]);
    }
    #[test]
    fn connection_keyframe_is_not_lost_to_feedback_rate_limit() {
        use super::*;
        let shared = Arc::new(Shared {
            cover: None,
            viewers: Mutex::new(Vec::new()),
            want_keyframe: AtomicBool::new(false),
            feedback_at: Mutex::new(Some(std::time::Instant::now())),
            next_viewer: AtomicU64::new(1),
        });
        let (_, records) = sync_channel(1);
        let feed = FrameFeed {
            records,
            fps: Arc::new(AtomicU32::new(30)),
            shared: shared.clone(),
            id: 0,
        };
        feed.request_keyframe();
        assert!(!shared.want_keyframe.load(Ordering::SeqCst));
        feed.connected();
        assert!(shared.want_keyframe.load(Ordering::SeqCst));
    }

    use super::scaled;

    #[test]
    fn sizes_keep_their_shape_in_even_numbers() {
        assert_eq!(scaled((1920, 1080), Some(1664)), (1664, 936));
        assert_eq!(scaled((1920, 1080), None), (1920, 1080));
        assert_eq!(scaled((1280, 720), Some(1920)), (1280, 720));
        assert_eq!(scaled((1206, 2622), Some(500)), (500, 1086));
        assert_eq!(scaled((3, 3), None), (2, 2));
    }

    #[test]
    fn pace_delivers_off_grid_still_frames_and_retries_refused_retain() {
        use super::*;
        use crate::source::Timeline;

        let slot: FrameSlot<u32> = FrameSlot::with_capacity(Arc::new(Timeline::default()), 2);
        let epoch = Time::from_nanos(1_000_000_000);
        let grid = Some((epoch, 60));
        let period = Duration::from_secs(1) / 30;
        let mut pace = Pace::default();

        // Odd tick 1 alone: skipped at arrival, delivered once a full period passes.
        let t1 = epoch.add_ticks(1, 60);
        slot.push(1, t1);
        assert_eq!(
            pace.pick_with(
                || t1,
                &slot,
                grid,
                30,
                || false,
                Duration::ZERO,
                |f| Some(*f)
            ),
            None
        );
        // Transient retain refusal must not advance `last` or lose the still frame.
        assert_eq!(
            pace.pick_with(
                || t1 + period,
                &slot,
                grid,
                30,
                || false,
                Duration::ZERO,
                |_| None
            ),
            None
        );
        assert_eq!(
            pace.pick_with(
                || t1 + period,
                &slot,
                grid,
                30,
                || false,
                Duration::ZERO,
                |f| Some(*f)
            ),
            Some((1, t1))
        );
        // Already delivered: stays idle on the still scene.
        assert_eq!(
            pace.pick_with(
                || t1 + period * 2,
                &slot,
                grid,
                30,
                || false,
                Duration::ZERO,
                |f| Some(*f),
            ),
            None
        );

        // Even tick 10 delivered, then odd tick 11 (inside `last + 3/4 period`)
        // followed by stillness: still delivered after a full period.
        let t10 = epoch.add_ticks(10, 60);
        slot.push(10, t10);
        assert_eq!(
            pace.pick_with(
                || t10,
                &slot,
                grid,
                30,
                || false,
                Duration::ZERO,
                |f| Some(*f)
            ),
            Some((10, t10))
        );
        let t11 = epoch.add_ticks(11, 60);
        slot.push(11, t11);
        assert_eq!(
            pace.pick_with(
                || t11 + Duration::from_millis(10),
                &slot,
                grid,
                30,
                || false,
                Duration::ZERO,
                |f| Some(*f),
            ),
            None
        );
        assert_eq!(
            pace.pick_with(
                || t11 + period,
                &slot,
                grid,
                30,
                || false,
                Duration::ZERO,
                |f| Some(*f),
            ),
            Some((11, t11))
        );
    }

    #[test]
    fn stalled_viewer_backs_off_recovery_idrs_without_setting_want_keyframe() {
        use super::*;

        let cover = Arc::new(crate::cover::Cover::default());
        let (slow_tx, slow_rx) = sync_channel(VIEWER_QUEUE);
        let (fast_tx, fast_rx) = sync_channel(VIEWER_QUEUE);
        let shared = Shared {
            cover: Some(cover.clone()),
            viewers: Mutex::new(vec![
                Viewer {
                    id: 0,
                    tx: slow_tx,
                    fps: Arc::new(AtomicU32::new(60)),
                    synced: true,
                    stalled: false,
                    revision: None,
                },
                Viewer {
                    id: 1,
                    tx: fast_tx,
                    fps: Arc::new(AtomicU32::new(60)),
                    synced: true,
                    stalled: false,
                    revision: None,
                },
            ]),
            want_keyframe: AtomicBool::new(false),
            feedback_at: Mutex::default(),
            next_viewer: AtomicU64::new(2),
        };
        let mut encoding = Encoding {
            encoder: (),
            input: (32, 32),
            output: (32, 32),
            fps: 60,
            refused: None,
            notice: crate::governor::PreviewRate::new(),
            config: Some(frames::encode(frames::CONFIG, 0, 32, 32, &[1]).into()),
            last_pts: None,
            revisions: VecDeque::new(),
            cover: 0,
            recovery_at: None,
            recovery_delay: RECOVERY_FIRST,
        };
        let t0 = Instant::now();
        let mut idrs = 0;
        for i in 0..60u64 {
            let now = t0 + Duration::from_millis(i * 16);
            let recover = encoding.take_recovery_keyframe(now);
            let keyframe = shared.want_keyframe.swap(false, Ordering::SeqCst) || recover;
            if keyframe {
                idrs += 1;
            }
            let pts = Time::from_nanos(i as i64 + 1);
            encoding.revisions.push_back((pts, None, 0));
            deliver_at(
                &shared,
                &mut encoding,
                EncodedVideo {
                    data: vec![0, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }],
                    keyframe,
                    pts,
                    dts: pts,
                    parameter_sets: None,
                },
                now,
            );
            // A stalled viewer must never set urgent `want_keyframe`.
            assert!(!shared.want_keyframe.load(Ordering::SeqCst));
            while fast_rx.try_recv().is_ok() {}
        }
        assert!(idrs <= 2, "expected backed-off recovery IDRs, got {idrs}");
        assert!(encoding.recovery_delay > RECOVERY_FIRST);

        // Cover cut IDR hitting the still-full viewer must not set `want_keyframe`
        // (so `allowed == 0` stays paused after the single Cover refresh).
        cover.on(Time::from_nanos(100), true);
        let pts = Time::from_nanos(100);
        encoding.revisions.push_back((pts, None, 1));
        deliver_at(
            &shared,
            &mut encoding,
            EncodedVideo {
                data: vec![0, 0, 0, 1, 0x65],
                keyframe: true,
                pts,
                dts: pts,
                parameter_sets: None,
            },
            t0 + Duration::from_secs(1),
        );
        assert!(!shared.want_keyframe.load(Ordering::SeqCst));

        // Once the slow viewer drains, the next recovery IDR resyncs it and resets backoff.
        while slow_rx.try_recv().is_ok() {}
        while fast_rx.try_recv().is_ok() {}
        let pts = Time::from_nanos(101);
        encoding.revisions.push_back((pts, None, 1));
        deliver_at(
            &shared,
            &mut encoding,
            EncodedVideo {
                data: vec![0, 0, 0, 1, 0x65],
                keyframe: true,
                pts,
                dts: pts,
                parameter_sets: None,
            },
            t0 + Duration::from_secs(10),
        );
        assert!(encoding.recovery_at.is_none());
        assert_eq!(encoding.recovery_delay, RECOVERY_FIRST);
    }
}
