//! Opening sources. Each kind's opener starts what produces it (a device
//! capture, or a generator thread) delivering video frames into a
//! [`FrameSlot`] and audio into an [`AudioFeed`], stamped on the host
//! clock. Recordings, the program and snapshots all read from there.
//!
//! To add a kind: give it settings in `isocast_protocol::source`, then an
//! arm in [`open`] (and a [`Platform`] method if it needs the OS).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TrySendError, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use isocast_protocol::platform_text as wording;
use isocast_protocol::{
    CameraSource, ChatSource, MediaSource, Setup, SlideshowSource, Source, SourceKind,
    TestPatternSource, TextSource, ToneSource,
};

use crate::data::DataStore;
use crate::device_match::{self, DeviceClaim, DeviceClaims};
use crate::picture::{self, Picture};
use crate::record::{StingerAudio, expand_home};
use crate::synthetic::{TestPattern, Tone};
use crate::zoom::{Pointer, PointerReading, PointerSample, SourceZoom};
use crate::{
    AudioSink, BrowserControl, BrowserPage, CameraMetadataReader, CameraRequest, CaptureFormat,
    FramePool, MediaInfo, MediaPart, MediaReader, OwnPage, PageLocation, Platform, SAMPLE_RATE,
    ScreenTarget, SourceOpenBudget, Time, VideoSink,
};
use crate::{chat, text};

/// A `std::sync::Mutex` (priority-inheriting `os_unfair_lock` on macOS) that
/// recovers from poisoning instead of propagating a contained panic.
#[derive(Default)]
pub(crate) struct Lock<T>(Mutex<T>);

impl<T> Lock<T> {
    fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, T> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A source cannot open because the OS has not granted its privacy permission
/// yet (e.g. macOS camera access is `NotDetermined`).
#[derive(Debug)]
pub(crate) struct PermissionNeeded {
    pub(crate) label: &'static str,
    pub(crate) detail: String,
}

impl std::fmt::Display for PermissionNeeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for PermissionNeeded {}

/// Audio is delivered in 10 ms chunks by generators, like a capture device.
pub(crate) const AUDIO_CHUNK: u64 = SAMPLE_RATE as u64 / 100;
/// Audio chunks a source may queue before its reader takes them.
const AUDIO_QUEUE: usize = 1000;

/// How long a browser source with `shutdown_when_hidden` stays loaded after
/// every consumer stops showing it, so quick scene flips don't stutter.
const BROWSER_IDLE_GRACE: Duration = Duration::from_secs(3);

/// How long a camera source with `shutdown_when_hidden` stays open after
/// every consumer stops showing it, so quick scene flips don't power-cycle
/// the device. Manual `enabled = false` closes it at once.
pub(crate) const CAMERA_IDLE_GRACE: Duration = Duration::from_secs(3);

/// How early a looping media playlist starts opening its next file (or the
/// next pass of one file) so the new decoder has its first sample ready
/// when the current file ends. Short files prefetch from halfway through.
const MEDIA_PREFETCH_LEAD: Duration = Duration::from_secs(2);

/// A non-program consumer that keeps sources active (for example, so a browser
/// source with `shutdown_when_hidden` stays loaded while shown there).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ActiveConsumer {
    /// Studio mode preview on a canvas (`Main`, `Vertical`, or an extra canvas).
    Preview(isocast_protocol::CanvasId),
    /// Multiview tiles and scene projectors (`scene:ID`, `vertical-scene:ID`, …)
    /// drawn by a canvas's [`crate::record::scene_feeds::SceneFeeds`].
    SceneFeeds(isocast_protocol::CanvasId),
    /// Virtual camera composing a scene directly (non-monitor backend).
    VirtualCameraScene,
    /// Active ISO recording targets (video, audio, and their masks).
    IsoRecording,
}

/// The session's timeline: when it starts (generators line their frames
/// and beeps up with it; frames before it don't count as captured), and
/// which sources the program and other active consumers show.
#[derive(Default)]
pub(crate) struct Timeline {
    pub(crate) clocks: Arc<crate::pacing::Clocks>,
    start: Arc<OnceLock<Time>>,
    /// The session's cover gate, recorded when its program slot is built so
    /// screen pointers can suppress click rings made under Cover.
    cover: OnceLock<Arc<crate::cover::Cover>>,
    /// Source ids on air in the program and when each came on air; `None`
    /// when there is no program, so every source counts as on air from the
    /// start.
    on_air: Lock<Option<HashMap<String, (Time, u64)>>>,
    /// Which bit of an on-air entry each canvas has (#84), main first.
    canvas_bits: Lock<Vec<isocast_protocol::CanvasId>>,
    /// The program has said what it shows at least once.
    published: AtomicBool,
    /// Sources currently needed by non-program consumers.
    consumers: Lock<HashMap<ActiveConsumer, HashSet<String>>>,
    /// Direct source monitors (source projectors, source previews, virtual
    /// camera `target = source`), kept active until each deadline.
    leased_sources: Lock<HashMap<String, Instant>>,
    /// Incremented whenever on-air, active-consumer membership, timeline start
    /// or a generator stop changes, to wake watchers without polling.
    air_seq: Lock<u64>,
    air_changed: Condvar,
}

impl Timeline {
    pub(crate) fn set_start(&self, at: Time) {
        if self.start.set(at).is_ok() {
            self.notify_air();
        }
    }

    pub(crate) fn start(&self) -> Option<Time> {
        self.start.get().copied()
    }

    pub(crate) fn epoch(&self) -> Arc<OnceLock<Time>> {
        self.start.clone()
    }

    /// The session's cover gate, once its program slot has been built.
    pub(crate) fn cover(&self) -> Option<&Arc<crate::cover::Cover>> {
        self.cover.get()
    }

    fn notify_air(&self) {
        let mut seq = self.air_seq.lock();
        *seq = seq.wrapping_add(1);
        drop(seq);
        self.air_changed.notify_all();
    }

    fn air_seq(&self) -> u64 {
        *self.air_seq.lock()
    }

    fn wait_air(&self, seq: u64, stop: &AtomicBool) {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let guard = self.air_seq.lock();
        let guard = self
            .air_changed
            .wait_while(guard, |cur| *cur == seq && !stop.load(Ordering::SeqCst))
            .unwrap_or_else(|e| e.into_inner());
        drop(guard);
    }

    fn wait_air_change(&self, seq: u64, timeout: Duration, stop: &AtomicBool) {
        if timeout.is_zero() || stop.load(Ordering::SeqCst) {
            return;
        }
        let guard = self.air_seq.lock();
        let (guard, _) = self
            .air_changed
            .wait_timeout_while(guard, timeout, |cur| {
                *cur == seq && !stop.load(Ordering::SeqCst)
            })
            .unwrap_or_else(|e| e.into_inner());
        drop(guard);
    }

    fn source_lease_until(&self, id: &str, now: Instant) -> Option<Instant> {
        self.leased_sources
            .lock()
            .get(id)
            .copied()
            .filter(|&until| until > now)
    }

    /// Wait for the timeline to start, unless `stop` is set first.
    fn wait(&self, stop: &AtomicBool) -> Option<Time> {
        loop {
            let seq = self.air_seq();
            if stop.load(Ordering::SeqCst) {
                return None;
            }
            if let Some(at) = self.start() {
                return Some(at);
            }
            self.wait_air_change(seq, Duration::from_millis(50), stop);
        }
    }

    /// Start tracking which sources the program has on air.
    pub(crate) fn track_on_air(&self) {
        self.on_air.lock().get_or_insert_with(HashMap::new);
    }

    /// A canvas shows `sources` from `at`. A source stays on air while
    /// either canvas shows it, so switching one cannot stop the other's media.
    pub(crate) fn set_on_air<'a>(
        &self,
        canvas: isocast_protocol::CanvasId,
        sources: impl IntoIterator<Item = &'a str>,
        at: Time,
    ) {
        {
            let mut on_air = self.on_air.lock();
            let Some(on_air) = on_air.as_mut() else {
                return;
            };
            let now: HashSet<&str> = sources.into_iter().collect();
            let bit = {
                let mut bits = self.canvas_bits.lock();
                if bits.is_empty() {
                    bits.extend([
                        isocast_protocol::CanvasId::Main,
                        isocast_protocol::CanvasId::Vertical,
                    ]);
                }
                let index = match bits.iter().position(|c| *c == canvas) {
                    Some(index) => index,
                    None => {
                        bits.push(canvas);
                        bits.len() - 1
                    }
                };
                // An engine has at most 17 canvases in its life; past 64 they
                // share the last bit, which only keeps a source on air longer.
                1u64 << index.min(63)
            };
            on_air.retain(|id, (_, shown)| {
                if !now.contains(id.as_str()) {
                    *shown &= !bit;
                }
                *shown != 0
            });
            for id in now {
                on_air.entry(id.to_string()).or_insert((at, 0)).1 |= bit;
            }
            self.published.store(true, Ordering::SeqCst);
        }
        self.notify_air();
    }

    /// Replace the sources kept active by non-program consumer `consumer`.
    pub(crate) fn set_consumer<'a>(
        &self,
        consumer: ActiveConsumer,
        sources: impl IntoIterator<Item = &'a str>,
    ) {
        let next: HashSet<String> = sources.into_iter().map(str::to_owned).collect();
        let changed = {
            let mut consumers = self.consumers.lock();
            if next.is_empty() {
                consumers.remove(&consumer).is_some()
            } else if consumers.get(&consumer) == Some(&next) {
                false
            } else {
                consumers.insert(consumer, next);
                true
            }
        };
        if changed {
            self.notify_air();
        }
    }

    /// Clear all sources kept active by `consumer`.
    pub(crate) fn clear_consumer(&self, consumer: ActiveConsumer) {
        let changed = self.consumers.lock().remove(&consumer).is_some();
        if changed {
            self.notify_air();
        }
    }

    /// Fast path for refreshing an already-live direct-source lease without
    /// heap allocation or condvar wakeups. Returns `true` when `id` already had
    /// an unexpired lease.
    pub(crate) fn refresh_source_lease(&self, id: &str, now: Instant, until: Instant) -> bool {
        let mut leases = self.leased_sources.lock();
        if let Some(existing) = leases.get_mut(id)
            && *existing > now
        {
            *existing = (*existing).max(until);
            return true;
        }
        false
    }

    /// Keep direct source `id` active until `until`.
    pub(crate) fn want_source_until(&self, id: &str, now: Instant, until: Instant) {
        let woke = {
            let mut leases = self.leased_sources.lock();
            leases.retain(|_, expiry| *expiry > now);
            let was_active = leases.get(id).is_some_and(|&expiry| expiry > now);
            leases
                .entry(id.to_owned())
                .and_modify(|expiry| *expiry = (*expiry).max(until))
                .or_insert(until);
            !was_active
        };
        if woke {
            self.notify_air();
        }
    }

    /// Whether `id` is currently needed by any active consumer: any program
    /// canvas (`on_air`), any non-program consumer (`Preview`, `SceneFeeds`,
    /// `VirtualCameraScene`, `IsoRecording`), or an unexpired direct-source
    /// lease. When program tracking is off, every source counts as active.
    pub(crate) fn is_source_active_at(&self, id: &str, now: Instant) -> bool {
        {
            let on_air = self.on_air.lock();
            match on_air.as_ref() {
                None => return true,
                Some(sources) if sources.contains_key(id) => return true,
                Some(_) => {}
            }
        }
        {
            let consumers = self.consumers.lock();
            if consumers.values().any(|sources| sources.contains(id)) {
                return true;
            }
        }
        self.leased_sources
            .lock()
            .get(id)
            .is_some_and(|&until| now < until)
    }

    /// Whether what's on air is known yet: with a program, once it has
    /// drawn its first frame.
    fn on_air_known(&self) -> bool {
        self.on_air.lock().is_none() || self.published.load(Ordering::SeqCst)
    }

    /// Whether a recorded program currently uses this source. Preview and
    /// unrecorded programs also keep captures open, but don't lose take slots.
    pub(crate) fn on_recorded_canvas(
        &self,
        id: &str,
        recorded: &[isocast_protocol::CanvasId],
    ) -> bool {
        let air = self.on_air.lock();
        let Some((_, shown)) = air.as_ref().and_then(|sources| sources.get(id)) else {
            return false;
        };
        self.canvas_bits
            .lock()
            .iter()
            .enumerate()
            .any(|(i, canvas)| shown & (1u64 << i.min(63)) != 0 && recorded.contains(canvas))
    }

    /// Since when source `id` has been on air, if it is; with no program,
    /// since the start.
    pub(crate) fn on_air_since(&self, id: &str) -> Option<Time> {
        match self.on_air.lock().as_ref() {
            Some(on_air) => on_air.get(id).map(|(since, _)| *since),
            None => self.start(),
        }
    }
}

/// The latest frames from a source, for frame clocks to choose from.
pub(crate) struct FrameSlot<F> {
    // Use `std::sync::Mutex` (os_unfair_lock on macOS) instead of `parking_lot`:
    // shared between real-time clocks and default-QoS preview/capture threads,
    // and `parking_lot` calls `sched_yield`/`swtch_pri(0)` on contention,
    // depressing priority-46 threads to 0 for ~10 ms under full CPU load.
    frames: std::sync::Mutex<VecDeque<(F, Time)>>,
    pub(crate) cover: Option<Arc<crate::cover::Cover>>,
    /// When true (scene-feed slots), frames are valid only while the
    /// timeline's cover gate still matches the `(times, until)` snapshot
    /// observed before drawing them. Keeps `cover` as `None` so local scene
    /// tiles are not treated as program-cover-blocking outputs.
    cover_scoped: bool,
    generation: AtomicU64,
    cover_until: AtomicI64,
    /// First delivered picture of this capture instance (not its open time).
    pub(crate) first_picture: OnceLock<Time>,
    /// Media's decoded next pictures. Timed readers can select them without
    /// waiting for the producer's delivery wake; untimed readers cannot.
    ahead: Option<Lock<VecDeque<(F, Time)>>>,
    /// The most frames kept.
    capacity: usize,
    /// Signalled when a frame arrives.
    arrived: Condvar,
    is_stopped: AtomicBool,
    stopped: Lock<Option<String>>,
    /// Some only for an actual screen/window/application capture, even
    /// while an ISO pins it across an edit. A compiled scene may outlive
    /// its capture. Running alone says nothing about the pixels' freshness.
    pub(crate) screen_running: Option<AtomicBool>,
    screen_time_confirmed: fn(&F) -> bool,
    pub(crate) screen_edge: OnceLock<Lock<ScreenEdge>>,
    /// The mouse pointer over a screen capture, where the platform can say,
    /// and its source's zoom to it.
    pub(crate) pointer: OnceLock<Arc<Pointer>>,
    pub(crate) zoom: OnceLock<Arc<SourceZoom>>,
    /// Frames received since the timeline started.
    pub(crate) captured: AtomicU64,
    /// Total frames ever delivered into this slot (before or after timeline start).
    delivered: AtomicU64,
    /// When the last second's frames arrived, to measure the rate.
    arrivals: Lock<VecDeque<Instant>>,
    timeline: Arc<Timeline>,
}

pub(crate) struct ScreenEdge {
    pub reason: String,
    pub detected: Time,
    pub first: Option<Time>,
    pub ended: bool,
    pub retry_at: Option<Time>,
}

impl<F: Clone> FrameSlot<F> {
    /// The compositor's newest frame and the ISO clock's half-frame older
    /// selection, plus one arriving frame. Capture (notably SCK's eight
    /// surfaces) needs the rest back rather than a six-frame history.
    const CAPACITY: usize = 3;

    pub(crate) fn new(timeline: Arc<Timeline>) -> Self {
        Self::with_capacity(timeline, Self::CAPACITY)
    }

    /// A slot keeping at most `capacity` frames: for frames only ever read
    /// newest first, like the program's canvases.
    pub(crate) fn with_capacity(timeline: Arc<Timeline>, capacity: usize) -> Self {
        Self {
            frames: std::sync::Mutex::new(VecDeque::with_capacity(capacity)),
            cover: None,
            cover_scoped: false,
            generation: AtomicU64::new(u64::MAX),
            cover_until: AtomicI64::new(i64::MAX),
            first_picture: OnceLock::new(),
            ahead: None,
            capacity: capacity.max(1),
            arrived: Condvar::new(),
            is_stopped: AtomicBool::new(false),
            stopped: Lock::new(None),
            screen_running: None,
            screen_time_confirmed: |_| true,
            screen_edge: OnceLock::new(),
            pointer: OnceLock::new(),
            zoom: OnceLock::new(),
            captured: AtomicU64::new(0),
            delivered: AtomicU64::new(0),
            arrivals: Lock::new(VecDeque::new()),
            timeline,
        }
    }

    /// Program slots contain exactly one picture. Its generation is
    /// published under the same frames lock as its pixels. Recording
    /// routes are independent: they still receive every completed tick.
    pub(crate) fn program(timeline: Arc<Timeline>, cover: &Arc<crate::cover::Cover>) -> Self {
        let _ = timeline.cover.set(cover.clone());
        let mut slot = Self::with_capacity(timeline, 1);
        slot.cover = Some(cover.clone());
        slot
    }

    /// A slot whose frames remain readable only while the timeline's cover
    /// gate stays at the exact `(times, until)` snapshot passed to
    /// [`Self::push_cover_scoped`], closing `Cover::off` TOCTOU windows
    /// (since `Cover::off` changes `until` without bumping `times`).
    pub(crate) fn cover_scoped(timeline: Arc<Timeline>, capacity: usize) -> Self {
        let mut slot = Self::with_capacity(timeline, capacity);
        slot.cover_scoped = true;
        slot
    }

    pub(crate) fn current(&self) -> bool {
        if let Some(gate) = &self.cover {
            return gate.times() == self.generation.load(Ordering::SeqCst);
        }
        if self.cover_scoped
            && let Some(gate) = self.timeline.cover.get()
        {
            return gate.until().as_nanos() == self.cover_until.load(Ordering::SeqCst)
                && gate.times() == self.generation.load(Ordering::SeqCst);
        }
        true
    }

    pub(crate) fn push(&self, frame: F, at: Time) {
        self.push_program(frame, at, 0);
    }

    fn record_arrival(&self, at: Time) {
        self.first_picture.get_or_init(|| at);
        self.delivered.fetch_add(1, Ordering::Relaxed);
        // `received_fps` is only read on source slots, never program slots.
        if self.cover.is_none() {
            let mut arrivals = self.arrivals.lock();
            let now = Instant::now();
            while arrivals
                .front()
                .is_some_and(|t| now.saturating_duration_since(*t) > Duration::from_secs(1))
                || arrivals.len() >= 1000
            {
                arrivals.pop_front();
            }
            arrivals.push_back(now);
        }
        if self.timeline.start().is_some_and(|start| at >= start) {
            self.captured.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn push_program(&self, frame: F, at: Time, generation: u64) {
        let mut evicted = None;
        let mut extra = Vec::new();
        {
            let mut frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(gate) = &self.cover {
                if generation != gate.times() {
                    drop(frames);
                    drop(frame);
                    return;
                }
                self.generation.store(generation, Ordering::SeqCst);
            }
            while frames.len() >= self.capacity {
                if let Some(old) = frames.pop_front() {
                    if evicted.is_none() {
                        evicted = Some(old);
                    } else {
                        extra.push(old);
                    }
                }
            }
            frames.push_back((frame, at));
        }
        self.record_arrival(at);
        self.arrived.notify_all();
        drop(evicted);
        drop(extra);
    }

    /// Publish a frame drawn under the cover snapshot `(generation, until)`.
    /// Rejects the frame under the slot lock if the cover gate has already
    /// moved, and tags it so readers reject it as soon as `Cover::on` or
    /// `Cover::off` runs later.
    pub(crate) fn push_cover_scoped(
        &self,
        frame: F,
        at: Time,
        generation: u64,
        until: Time,
    ) -> bool {
        let mut evicted = None;
        let mut extra = Vec::new();
        {
            let mut frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(gate) = self.timeline.cover.get()
                && (gate.until() != until || gate.times() != generation)
            {
                drop(frames);
                drop(frame);
                return false;
            }
            self.generation.store(generation, Ordering::SeqCst);
            self.cover_until.store(until.as_nanos(), Ordering::SeqCst);
            while frames.len() >= self.capacity {
                if let Some(old) = frames.pop_front() {
                    if evicted.is_none() {
                        evicted = Some(old);
                    } else {
                        extra.push(old);
                    }
                }
            }
            frames.push_back((frame, at));
        }
        self.record_arrival(at);
        self.arrived.notify_all();
        drop(evicted);
        drop(extra);
        true
    }

    /// Move the oldest decoded media frame from `ahead` into `frames`, holding
    /// `ahead -> frames` only across the pop/push so arrival tracking, wakeups
    /// and evicted-frame drops run outside both locks.
    fn promote_ahead(&self) -> bool {
        let Some(ahead) = &self.ahead else {
            return false;
        };
        let mut evicted = None;
        let mut extra = Vec::new();
        let at = {
            let mut pending = ahead.lock();
            let Some((frame, pts)) = pending.pop_front() else {
                return false;
            };
            let mut frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
            while frames.len() >= self.capacity {
                if let Some(old) = frames.pop_front() {
                    if evicted.is_none() {
                        evicted = Some(old);
                    } else {
                        extra.push(old);
                    }
                }
            }
            frames.push_back((frame, pts));
            pts
        };
        self.record_arrival(at);
        self.arrived.notify_all();
        drop(evicted);
        drop(extra);
        true
    }

    /// The newest decoded media frame whose timestamp is in the reader's
    /// presentation window. Readers share the buffers without copying pixels.
    fn ahead_until(&self, limit: Time) -> Option<(F, Time)> {
        self.ahead
            .as_ref()?
            .lock()
            .iter()
            .rev()
            .find(|(_, at)| *at <= limit)
            .cloned()
    }

    /// The newest frame captured at or after `from`, and when, waiting up
    /// to `timeout` for one to arrive; leaves it for the frame clock.
    pub(crate) fn wait_from(&self, from: Time, timeout: Duration) -> Option<(F, Time)> {
        let frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
        let (frames, _) = self
            .arrived
            .wait_timeout_while(frames, timeout, |frames| {
                !self.current() || frames.back().is_none_or(|(_, at)| *at < from)
            })
            .unwrap_or_else(|e| e.into_inner());
        frames
            .back()
            .filter(|(_, at)| *at >= from && self.current())
            .cloned()
    }

    /// The newest frame and when it was captured, waiting up to `timeout`
    /// for one if the slot is empty; leaves it for the frame clock.
    pub(crate) fn wait_any(&self, timeout: Duration) -> Option<(F, Time)> {
        self.wait_from(Time::from_nanos(i64::MIN), timeout)
    }

    /// The newest frame captured no later than `limit`. Other readers may
    /// still be drawing an earlier tick, so only the producer trims history.
    pub(crate) fn newest_until(&self, limit: Time) -> Option<F> {
        self.peek_until_timed(limit).map(|(frame, _)| frame)
    }

    /// The newest frame captured no later than `limit`, and when (which
    /// tells it from the frame before), leaving it (and older ones) for the
    /// frame clock.
    pub(crate) fn peek_until_timed(&self, limit: Time) -> Option<(F, Time)> {
        if let Some(frame) = self.ahead_until(limit) {
            return self.current().then_some(frame);
        }
        let frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
        if !self.current() {
            return None;
        }
        let (frame, at) = frames.iter().rev().find(|(_, at)| *at <= limit)?;
        Some((frame.clone(), *at))
    }

    /// The newest frame captured from `from` to `until`, and when, leaving
    /// it for the frame clock.
    pub(crate) fn peek_between(&self, from: Time, until: Time) -> Option<(F, Time)> {
        if let Some(frame) = self.ahead_until(until).filter(|(_, at)| *at >= from) {
            return self.current().then_some(frame);
        }
        let frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
        if !self.current() {
            return None;
        }
        let (frame, at) = frames
            .iter()
            .rev()
            .find(|(_, at)| *at >= from && *at <= until)?;
        Some((frame.clone(), *at))
    }

    /// Frames received per second over the last second; 0 if fewer than
    /// two came, or none for half a second.
    pub(crate) fn received_fps(&self) -> f64 {
        let arrivals = self.arrivals.lock();
        let now = Instant::now();
        let recent = arrivals
            .iter()
            .filter(|t| now.saturating_duration_since(**t) <= Duration::from_secs(1));
        let (first, last, count) = recent.fold((None, None, 0u32), |(first, _, n), t| {
            (first.or(Some(*t)), Some(*t), n + 1)
        });
        match (first, last) {
            (Some(first), Some(last))
                if count >= 2
                    && now.saturating_duration_since(last) <= Duration::from_millis(500) =>
            {
                let span = last.saturating_duration_since(first);
                if span < Duration::from_millis(1) {
                    0.0
                } else {
                    f64::from(count - 1) / span.as_secs_f64()
                }
            }
            _ => 0.0,
        }
    }

    fn take_all(&self) -> [VecDeque<(F, Time)>; 2] {
        // Same lock order as media delivery: invalidation and promotion
        // of a pending picture must not leave either store selectable.
        let mut ahead = self.ahead.as_ref().map(Lock::lock);
        let mut frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
        self.generation.store(u64::MAX, Ordering::SeqCst);
        self.cover_until.store(i64::MAX, Ordering::SeqCst);
        let old_frames = std::mem::take(&mut *frames);
        let old_ahead = match ahead.as_deref_mut() {
            Some(queue) => std::mem::take(queue),
            None => VecDeque::new(),
        };
        [old_frames, old_ahead]
    }

    /// Forget every frame, dropping them outside the slot locks.
    pub(crate) fn clear(&self) {
        let dropped = self.take_all();
        drop(dropped);
    }

    /// A stinger starts a new play only after every canvas let it go.
    /// Hold the on-air lock through invalidation so a concurrent canvas
    /// cannot activate the shared source between the check and the clear.
    pub(crate) fn clear_if_inactive(&self, id: &str) {
        let dropped = {
            let on_air = self.timeline.on_air.lock();
            on_air
                .as_ref()
                .is_none_or(|sources| !sources.contains_key(id))
                .then(|| self.take_all())
        };
        drop(dropped);
    }

    /// The newest frame and when it was captured, leaving it for the frame
    /// clock.
    pub(crate) fn newest_timed(&self) -> Option<(F, Time)> {
        self.frames
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .back()
            .filter(|_| self.current())
            .cloned()
    }

    /// A composited input (`limit`) or direct camera input (newest).
    /// MAX leaves staged and named previews available while covered.
    /// A screen may have changed just before Off. Require actual pixels
    /// captured since then, even if the next sample takes minutes.
    pub(crate) fn viewer_frame(&self, limit: Option<Time>, from: Time) -> Option<(F, Time)> {
        if self.screen_running.is_none() || from == Time::MAX || from.as_nanos() == i64::MIN {
            return match limit {
                Some(limit) => self.peek_until_timed(limit),
                None => self.newest_timed(),
            };
        }
        let frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
        if self.inactive_screen() {
            return None;
        }
        self.screen_picture(&frames, from, limit.unwrap_or(Time::MAX))
            .cloned()
    }

    fn screen_picture<'a>(
        &self,
        frames: &'a VecDeque<(F, Time)>,
        from: Time,
        limit: Time,
    ) -> Option<&'a (F, Time)> {
        frames
            .iter()
            .rev()
            .find(|(frame, at)| (from..=limit).contains(at) && (self.screen_time_confirmed)(frame))
    }

    pub(crate) fn inactive_screen(&self) -> bool {
        self.screen_running
            .as_ref()
            .is_some_and(|running| !running.load(Ordering::Acquire))
    }

    /// A frame already queued for a later tick cannot fill this draw.
    /// On contention keep drawing the cover, never wait on a producer.
    pub(crate) fn waiting_for_screen(&self, from: Time, limit: Time) -> bool {
        if self.screen_running.is_none() || from == Time::MAX || from.as_nanos() == i64::MIN {
            return false;
        }
        if self.inactive_screen() {
            return true;
        }
        let frames = match self.frames.try_lock() {
            Ok(frames) => frames,
            Err(TryLockError::Poisoned(err)) => err.into_inner(),
            Err(TryLockError::WouldBlock) => return true,
        };
        self.screen_picture(&frames, from, limit).is_none()
    }

    /// The newest frame, leaving it for the frame clock.
    pub(crate) fn newest(&self) -> Option<F> {
        self.newest_timed().map(|(frame, _)| frame)
    }

    pub(crate) fn has_frame(&self) -> bool {
        !self
            .frames
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    pub(crate) fn delivered(&self) -> u64 {
        self.delivered.load(Ordering::Relaxed)
    }

    pub(crate) fn stop(&self, reason: String) {
        let mut stopped = self.stopped.lock();
        if let Some(running) = &self.screen_running {
            running.store(false, Ordering::Release);
        }
        if let Some(pointer) = self.pointer.get() {
            pointer.close();
        }
        stopped.get_or_insert(reason);
        self.is_stopped.store(true, Ordering::Release);
    }

    /// Housekeeping already takes state before stopped. Serialize with
    /// stop so an unpause cannot revive a failed capture. Draws only load.
    pub(crate) fn set_screen_paused(&self, paused: bool) {
        if let Some(running) = &self.screen_running {
            let stopped = self.stopped.lock();
            running.store(!paused && stopped.is_none(), Ordering::Release);
        }
    }

    pub(crate) fn stopped(&self) -> Option<String> {
        if !self.is_stopped.load(Ordering::Acquire) {
            return None;
        }
        self.stopped.lock().clone()
    }

    /// Update a stopped output's reason without briefly making it healthy.
    pub(crate) fn replace_stop(&self, reason: String) {
        let mut stopped = self.stopped.lock();
        *stopped = Some(reason);
        self.is_stopped.store(true, Ordering::Release);
    }

    /// Forget why it stopped: something feeds it again (a new compositor
    /// for a canvas whose last one failed).
    pub(crate) fn resume(&self) {
        let mut stopped = self.stopped.lock();
        stopped.take();
        self.is_stopped.store(false, Ordering::Release);
    }
}

/// State shared between an audio source and its reader.
#[derive(Default)]
pub(crate) struct AudioFeed {
    /// The source has delivered audio (or is ready to).
    pub(crate) started: AtomicBool,
    /// Chunks dropped because [`AUDIO_QUEUE`] was full.
    pub(crate) dropped: AtomicU64,
    pub(crate) stopped: Lock<Option<String>>,
    pub(crate) gap: OnceLock<GapCallback>,
}

pub(crate) type GapCallback = Box<dyn Fn(Time, Duration) + Send + Sync>;

/// Interleaved audio chunks and when their first sample was captured.
pub(crate) type AudioChunks = Receiver<(Arc<[f32]>, Time)>;

pub(crate) struct Video<F> {
    pub(crate) slot: Arc<FrameSlot<F>>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// The rate files recording it run at.
    pub(crate) fps: u32,
}

impl<F> Drop for Video<F> {
    fn drop(&mut self) {
        // Reopening replaces the video before the compositor necessarily
        // adopts the new slots. Do not revive the retired slot.
        if let Some(running) = &self.slot.screen_running {
            running.store(false, Ordering::Release);
        }
    }
}

pub(crate) struct Audio {
    pub(crate) feed: Arc<AudioFeed>,
    pub(crate) chunks: AudioChunks,
    pub(crate) channels: u32,
}

/// An opened source: what it delivers. Dropping it stops it.
pub(crate) struct Opened<P: Platform> {
    pub(crate) video: Option<Video<P::Frame>>,
    pub(crate) audio: Option<Audio>,
    /// Non-fatal note about how the source opened (e.g. USB port fallback).
    pub(crate) warning: Option<String>,
    _running: Running<P>,
}

/// Keeps a source running until dropped.
enum Running<P: Platform> {
    Capture {
        _capture: P::Capture,
        /// Last uncover cutoff requested and when, so a dropped refresh is
        /// retried periodically while the screen is still waiting.
        requested_after: Option<(Time, Instant)>,
        /// A camera's metadata reader, from [`Platform::camera_metadata`].
        camera: Option<CameraMetadataReader>,
        /// Releases this source's claimed physical camera/microphone id when
        /// the capture closes.
        _claim: Option<DeviceClaim>,
        /// For a microphone set to `"default"`, the `(id, name)` it opened,
        /// so default-input changes warn without switching automatically.
        default_microphone: Option<(String, String)>,
    },
    Generator {
        _generator: Generator,
    },
    /// The stand-in for a display ([`TestScreen`]).
    Scripted {
        _generator: Generator,
        hidden: Arc<Lock<LeftOut>>,
    },
    /// A still picture: its frame stays in the slot.
    Still,
    /// Several generators, like a media file's video and audio.
    Generators {
        _generators: Vec<Generator>,
    },
    /// A web page, and what reloads it as it comes on and off air (which
    /// stops before the page closes).
    Browser {
        _watcher: Option<Generator>,
        control: Arc<dyn BrowserControl>,
        _capture: P::Capture,
    },
    /// A chat's page, its file, and what it has said.
    Chat {
        control: Arc<dyn BrowserControl>,
        _capture: P::Capture,
        _page: chat::Page,
        said: Arc<chat::Said>,
    },
}

impl<P: Platform> Opened<P> {
    pub(crate) fn refresh_screen(&mut self, platform: &P, slot: &FrameSlot<P::Frame>, from: Time) {
        if let Running::Scripted { hidden, .. } = &self._running
            && slot.waiting_for_screen(from, Time::MAX)
        {
            hidden.lock().sent = false;
        }
        const SCREEN_REFRESH_RETRY: Duration = Duration::from_millis(500);
        if let Running::Capture {
            _capture,
            requested_after,
            ..
        } = &mut self._running
            && slot.screen_running.is_some()
            && !slot.inactive_screen()
            && slot.waiting_for_screen(from, Time::MAX)
        {
            let now = Instant::now();
            let due = requested_after.is_none_or(|(prev, at)| {
                prev != from || now.saturating_duration_since(at) >= SCREEN_REFRESH_RETRY
            });
            if due {
                *requested_after = Some((from, now));
                platform.request_screen_frame(_capture);
            }
        }
    }

    /// See [`Platform::hide_apps`].
    pub(crate) fn hide_apps(&self, platform: &P, apps: &[isocast_protocol::HiddenApp]) {
        match &self._running {
            Running::Capture { _capture, .. } => platform.hide_apps(_capture, apps),
            Running::Scripted { hidden, .. } => {
                *hidden.lock() = LeftOut {
                    apps: apps.to_vec(),
                    from: platform.now() + SCRIPTED_HOLD,
                    sent: false,
                };
            }
            _ => {}
        }
    }

    /// The browser can be installed and retrying before Twitch has ever
    /// confirmed the channel. Keep that page alive while the source opens.
    pub(crate) fn waiting_for_chat(&self) -> bool {
        matches!(&self._running, Running::Chat { said, .. } if !said.joined())
    }

    pub(crate) fn paused(&self) -> bool {
        matches!(&self._running, Running::Capture { _capture, .. } if P::capture_paused(_capture))
    }
    pub(crate) fn failure(&self) -> Option<String> {
        let get = |g: &Generator| g.failure.lock().clone();
        match &self._running {
            Running::Generator { _generator } | Running::Scripted { _generator, .. } => {
                get(_generator)
            }
            Running::Generators { _generators } => _generators.iter().find_map(get),
            Running::Browser { _watcher, .. } => _watcher.as_ref().and_then(get),
            _ => None,
        }
    }
    /// What a camera source's capture has observed, if its platform says.
    pub(crate) fn camera_metadata(&self) -> Option<CameraMetadataReader> {
        match &self._running {
            Running::Capture { camera, .. } => camera.clone(),
            _ => None,
        }
    }
    /// The page of a browser source.
    pub(crate) fn browser(&self) -> Option<Arc<dyn BrowserControl>> {
        match &self._running {
            Running::Browser { control, .. } | Running::Chat { control, .. } => {
                Some(control.clone())
            }
            _ => None,
        }
    }
    /// What isn't right with a source that still runs.
    pub(crate) fn warning(&self, platform: &P) -> Option<String> {
        match &self._running {
            Running::Chat { said, .. } => said.warning(),
            Running::Capture {
                default_microphone: Some((opened_id, opened_name)),
                ..
            } => platform
                .default_microphone()
                .and_then(|(current_id, current_name)| {
                    (current_id != *opened_id).then(|| {
                        format!(
                            "still using {opened_name}; the default is now {current_name}; turn \
                             the source off and on to switch"
                        )
                    })
                }),
            Running::Capture { _capture, .. } => platform.capture_note(_capture),
            Running::Generator { _generator } => _generator.warning.lock().clone(),
            _ => None,
        }
    }
}

/// A thread producing a synthetic source, stopped when dropped.
struct Generator {
    failure: Arc<Lock<Option<String>>>,
    warning: Arc<Lock<Option<String>>>,
    stop: Arc<AtomicBool>,
    on_stop: Option<Box<dyn FnOnce() + Send + Sync>>,
    thread: Option<JoinHandle<()>>,
}

impl Generator {
    fn spawn(name: &str, run: impl FnOnce(&AtomicBool) + Send + 'static) -> Self {
        Self::spawn_with_warning(name, Arc::new(Lock::new(None)), run)
    }

    fn spawn_with_warning(
        name: &str,
        warning: Arc<Lock<Option<String>>>,
        run: impl FnOnce(&AtomicBool) + Send + 'static,
    ) -> Self {
        let failure = Arc::new(Lock::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let spawned = thread::Builder::new().name(name.into()).spawn({
            let stop = stop.clone();
            let failure = failure.clone();
            move || {
                if let Err(message) =
                    isocast_diagnostics::contain("source generator", || run(&stop))
                {
                    isocast_diagnostics::emit(
                        "error",
                        "source",
                        "source worker failed",
                        serde_json::json!({"error":message}),
                    );
                    *failure.lock() = Some(message);
                }
            }
        });
        let thread = match spawned {
            Ok(handle) => Some(handle),
            Err(err) => {
                *failure.lock() = Some(format!("could not spawn {name}: {err}"));
                None
            }
        };
        Self {
            failure,
            warning,
            stop,
            on_stop: None,
            thread,
        }
    }

    fn on_stop(mut self, wake: impl FnOnce() + Send + Sync + 'static) -> Self {
        self.on_stop = Some(Box::new(wake));
        self
    }

    fn wake_timeline(self, timeline: &Arc<Timeline>) -> Self {
        let timeline = timeline.clone();
        self.on_stop(move || timeline.notify_air())
    }
}

impl Drop for Generator {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(wake) = self.on_stop.take() {
            wake();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// How long opening a source may take before it is given up on.
const OPEN_TIMEOUT: Duration = Duration::from_secs(8);
/// Given-up opens of one source that may still be stuck in macOS at once.
/// A native call can't be cancelled, so each holds its thread until macOS
/// returns (a driver that stops answering made Core Audio wait 11 minutes,
/// #82); a retry still starts a fresh open, since the device may answer
/// again, but no more than this many pile up.
const STUCK_PER_SOURCE: usize = 2;
/// Opens, stuck or not, of all sources at once.
const OPENS_AT_MOST: usize = 32;

/// What the user can do about a source that doesn't answer.
pub(crate) struct OpenHelp {
    /// What is opened, for messages: `microphone "Studio Audio"`.
    what: String,
    /// Waiting for this permission's prompt, if one may be up.
    permission: Option<String>,
    /// A device with a driver of its own (a camera or microphone).
    device: bool,
}

impl OpenHelp {
    fn context(&self) -> String {
        match (&self.permission, self.device) {
            (Some(p), _) => format!(
                "waiting for permission: {p}; {}",
                wording::select_linux(
                    "check the macOS permission prompt or Privacy & Security",
                    "check Windows Settings › Privacy & security (Privacy on Windows 10); Camera and Microphone must allow desktop apps (isocastd.exe)",
                    "check that the device exists and isn't held by another app, and that PipeWire and the desktop's screen-sharing portal are running"
                )
            ),
            (None, true) => format!(
                "its driver, or the app that provides it, isn't answering {}: \
                 quit and reopen that app or unplug and replug the device (or choose another \
                 device), then start again",
                wording::OS
            ),
            (None, false) => "check its file/device, then start again".into(),
        }
    }
}

/// Run a native open on its own thread for the platform's bounded timeout,
/// including time spent behind macOS prompts. `slot` names what is opened
/// (a source and its device): a timed-out open is given up on and the next
/// one starts afresh, while at most [`STUCK_PER_SOURCE`] given-up opens of
/// one slot may still be running.
fn bounded_open<T: Send + 'static>(
    slot: String,
    help: OpenHelp,
    timeout: Duration,
    run: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    /// The opens still running, by slot: each one's token and when it
    /// began; notified as each returns.
    type Running = (Lock<HashMap<String, Vec<(u64, Instant)>>>, Condvar);
    static PENDING: OnceLock<Running> = OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let pending = PENDING.get_or_init(Default::default);
    let context = help.context();
    let what = &help.what;
    let token = NEXT.fetch_add(1, Ordering::Relaxed);
    let deadline = Instant::now() + timeout;
    {
        let mut slots = pending.0.lock();
        // With too many stuck, wait (within the same time) for one to
        // return: a device that answers again opens at once.
        loop {
            let running = slots.get(&slot).map_or(&[][..], Vec::as_slice);
            if running.len() < STUCK_PER_SOURCE {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                let oldest = running.iter().map(|(_, began)| began.elapsed()).max();
                bail!(
                    "{what} is not answering: {} earlier opens are still waiting on {os} \
                     (the oldest for {} s); {context}",
                    running.len(),
                    oldest.unwrap_or_default().as_secs(),
                    os = wording::OS
                );
            }
            slots = pending
                .1
                .wait_timeout(slots, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if slots.values().map(Vec::len).sum::<usize>() >= OPENS_AT_MOST {
            bail!(
                "too many sources are opening at once (at most {OPENS_AT_MOST}); check \
                 permissions and devices"
            );
        }
        slots
            .entry(slot.clone())
            .or_default()
            .push((token, Instant::now()));
    }
    // Frees the slot when the native call returns, however late, and says
    // how a given-up open ended (devices that wake up again, or fail).
    struct Pending {
        pending: &'static Running,
        slot: String,
        what: String,
        token: u64,
        abandoned: Arc<AtomicBool>,
        outcome: Option<String>,
    }
    impl Drop for Pending {
        fn drop(&mut self) {
            let mut slots = self.pending.0.lock();
            let mut began = None;
            if let Some(running) = slots.get_mut(&self.slot) {
                if let Some(at) = running.iter().position(|(t, _)| *t == self.token) {
                    began = Some(running.remove(at).1);
                }
                if running.is_empty() {
                    slots.remove(&self.slot);
                }
            }
            drop(slots);
            self.pending.1.notify_all();
            if self.abandoned.load(Ordering::SeqCst) {
                isocast_diagnostics::emit(
                    "warn",
                    "source",
                    "given-up source open returned",
                    serde_json::json!({
                        "source": self.what,
                        "seconds": began.map(|b| b.elapsed().as_secs_f64()),
                        "outcome": self.outcome.as_deref().unwrap_or("crashed"),
                    }),
                );
            }
        }
    }
    let abandoned = Arc::new(AtomicBool::new(false));
    let mut guard = Pending {
        pending,
        slot,
        what: what.clone(),
        token,
        abandoned: abandoned.clone(),
        outcome: None,
    };
    let (tx, rx) = sync_channel(1);
    thread::Builder::new()
        .name("src-open".into())
        .spawn(move || {
            let result = isocast_diagnostics::contain("native source open", run)
                .map_err(anyhow::Error::msg)
                .and_then(|r| r);
            guard.outcome = Some(match &result {
                Ok(_) => "opened, then closed".into(),
                Err(err) => format!("failed: {err:#}"),
            });
            // A given-up open's capture is dropped (closed) here, unused.
            let _ = tx.send(result);
            drop(guard);
        })
        .context("could not spawn source open thread")?;
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => {
            abandoned.store(true, Ordering::SeqCst);
            // It may have finished just now: then use it after all.
            if let Ok(result) = rx.try_recv() {
                abandoned.store(false, Ordering::SeqCst);
                return result;
            }
            isocast_diagnostics::emit(
                "warn",
                "source",
                "source open given up",
                serde_json::json!({"source": what, "seconds": timeout.as_secs()}),
            );
            bail!(
                "{what} did not open within {} s; {context}",
                timeout.as_secs()
            )
        }
        Err(RecvTimeoutError::Disconnected) => bail!("opening {what} crashed"),
    }
}

/// Reserve an actual open before publishing its pending status.
pub(crate) fn begin_open<P: Platform>(platform: &P, setup: &Setup, id: &str) -> SourceOpenBudget {
    setup.source(id).map_or(
        SourceOpenBudget {
            timeout: OPEN_TIMEOUT,
            wait_for_picture: None,
        },
        |s| platform.begin_source_open(&s.kind),
    )
}

/// Open the setup's source `id`, on the timeline that starts at `timeline`;
/// text showing a data key shows `data`'s value.
pub(crate) fn open<P: Platform>(
    platform: &P,
    setup: &Setup,
    id: &str,
    timeline: &Arc<Timeline>,
    data: &Arc<DataStore>,
    budget: SourceOpenBudget,
) -> Result<Opened<P>> {
    open_with_claims(platform, setup, id, timeline, data, budget, None)
}

pub(crate) fn open_with_claims<P: Platform>(
    platform: &P,
    setup: &Setup,
    id: &str,
    timeline: &Arc<Timeline>,
    data: &Arc<DataStore>,
    budget: SourceOpenBudget,
    claims: Option<Arc<crate::record::Lock<DeviceClaims>>>,
) -> Result<Opened<P>> {
    let kind = setup.source(id).map(|s| &s.kind);
    let permission = kind.and_then(|kind| platform.source_permission(kind));
    // Opens are told apart by source and device, so choosing another
    // device opens at once even while the old one is stuck.
    let slot = format!(
        "source {id:?} {}",
        kind.and_then(|k| serde_json::to_string(k).ok())
            .unwrap_or_default()
    );
    let help = match kind {
        Some(SourceKind::Microphone(m)) => OpenHelp {
            what: format!("microphone {:?}", m.device),
            permission,
            device: true,
        },
        Some(SourceKind::Camera(c)) => OpenHelp {
            what: format!("camera {:?}", c.device),
            permission,
            device: true,
        },
        _ => OpenHelp {
            what: "the source".into(),
            permission,
            device: false,
        },
    };
    let (platform, setup, id, timeline, data) = (
        platform.clone(),
        setup.clone(),
        id.to_string(),
        timeline.clone(),
        data.clone(),
    );
    let (key, began) = (format!("source {id:?}"), std::time::Instant::now());
    let timeout = budget.timeout;
    if let Some(notice) = budget.wait_for_picture {
        isocast_diagnostics::diagnostic!("info"; "{key}: {notice} (up to {} s)", timeout.as_secs());
    }
    let opened = bounded_open(slot, help, timeout, move || {
        open_native(&platform, &setup, &id, &timeline, &data, claims.as_ref())
    })
    .and_then(|opened| {
        if let Some(detail) = budget.wait_for_picture {
            let opened_at = Instant::now();
            let video = opened.video.as_ref().context("expected a video source")?;
            await_open_picture(&video.slot, began, timeout, detail)?;
            isocast_diagnostics::diagnostic!("info"; "{key}: first picture {} ms after native open", opened_at.elapsed().as_millis());
        }
        Ok(opened)
    });
    isocast_diagnostics::debug!(
        "capture: {key} {} after {:?}",
        if opened.is_ok() { "opened" } else { "failed" },
        began.elapsed()
    );
    opened
}

/// Use the rest of the original open budget, not another full timeout after
/// the helper says ready. The ISO preflight keeps its 3 s limit for running sources.
fn await_open_picture<F: Clone>(
    slot: &FrameSlot<F>,
    began: Instant,
    timeout: Duration,
    detail: &str,
) -> Result<()> {
    let deadline = began + timeout;
    loop {
        if let Some(reason) = slot.stopped() {
            bail!("stopped before its first picture: {reason}");
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if slot.wait_any(left.min(Duration::from_millis(50))).is_some() {
            return Ok(());
        }
        if left.is_zero() {
            bail!(
                "no first picture within {} s of {detail}",
                timeout.as_secs()
            );
        }
    }
}

#[test]
fn an_open_without_a_picture_does_not_restart_its_deadline() {
    let slot = FrameSlot::new(Arc::new(Timeline::default()));
    let budget = Duration::from_secs(35);
    let began = Instant::now() - budget;
    let detail = "starting the web engine";
    let err = await_open_picture(&slot, began, budget, detail).unwrap_err();
    assert_eq!(
        err.to_string(),
        "no first picture within 35 s of starting the web engine"
    );
    slot.push((), Time::from_nanos(1));
    assert!(await_open_picture(&slot, began, budget, detail).is_ok());
}

fn open_native<P: Platform>(
    platform: &P,
    setup: &Setup,
    id: &str,
    timeline: &Arc<Timeline>,
    data: &Arc<DataStore>,
    claims: Option<&Arc<crate::record::Lock<DeviceClaims>>>,
) -> Result<Opened<P>> {
    let Some(source) = setup.source(id) else {
        let ids: Vec<&str> = setup.sources.iter().map(|s| s.id.as_str()).collect();
        bail!("no source {id:?}; sources: {}", ids.join(", "));
    };
    match &source.kind {
        SourceKind::Display(_) if let Some(script) = test_screen() => {
            let hidden = match &source.kind {
                SourceKind::Display(display) => display.hidden_apps.clone(),
                _ => Vec::new(),
            };
            scripted_screen(platform, id, script?, hidden, setup.canvas.fps, timeline)
        }
        SourceKind::Display(display) => {
            let mut opened = screen(
                platform,
                setup,
                source,
                timeline,
                ScreenTarget::Display {
                    display: &display.display,
                    source: id,
                    hidden: &display.hidden_apps,
                },
                display.cursor,
            )?;
            // A setup from a Mac still opens here, but never quietly.
            if !display.hidden_apps.is_empty() && !platform.hides_apps() {
                opened.warning = Some(format!(
                    "{} would show here: {}",
                    isocast_protocol::app_names(&display.hidden_apps),
                    crate::HIDING_NEEDS_A_MAC
                ));
            }
            Ok(opened)
        }
        SourceKind::Window(window) => screen(
            platform,
            setup,
            source,
            timeline,
            ScreenTarget::Window {
                app: &window.app,
                title: window.title.as_deref(),
                source: &source.id,
            },
            window.cursor,
        ),
        SourceKind::Application(application) => screen(
            platform,
            setup,
            source,
            timeline,
            ScreenTarget::Application {
                app: &application.app,
                display: &application.display,
            },
            application.cursor,
        ),
        SourceKind::Camera(camera) => {
            if !camera.enabled {
                bail!("camera is turned off (set sources[id={id}].enabled = true to turn it on)");
            }
            if let Ok(report) = platform.permissions()
                && !matches!(
                    report.permissions.camera,
                    isocast_protocol::devices::Permission::Granted
                        | isocast_protocol::devices::Permission::Unknown
                )
            {
                let state = report.permissions.camera;
                let step = report
                    .details
                    .iter()
                    .find(|d| d.permission == isocast_protocol::devices::PermissionKind::Camera)
                    .and_then(|d| d.next_step.as_deref());
                let detail = match step {
                    Some(step) => format!("camera permission is {}: {step}", state.label()),
                    None => format!("camera permission is {}", state.label()),
                };
                return Err(anyhow::Error::new(PermissionNeeded {
                    label: "Camera",
                    detail,
                }));
            }
            // Hosted Windows has no capture hardware. Only substitute the
            // producer in this isolated debug fixture; admission still sees
            // an actual Camera source definition, not a restartable pattern.
            #[cfg(all(windows, debug_assertions))]
            if camera.device == "isocast-e2e-camera"
                && std::env::var("ISOCAST_TEST_TAKE_GPU").as_deref() == Ok("developer-off")
                && let Some(setup_path) = isocast_protocol::api::path_env("ISOCAST_SETUP")
                && setup_path.is_absolute()
                && isocast_protocol::api::path_env("ISOCAST_SOCKET")
                    == Some(setup_path.with_file_name("d.sock"))
            {
                return test_pattern(
                    platform,
                    id,
                    &TestPatternSource {
                        width: setup.canvas.width,
                        height: setup.canvas.height,
                        fps: setup.canvas.fps,
                    },
                    timeline,
                );
            }
            let CameraSource {
                width, height, fps, ..
            } = camera;
            let (resolved_device, warning, claim) = match platform.camera_identities() {
                Ok(candidates) => {
                    device_match::resolve_camera_and_claim(id, camera, &candidates, setup, claims)?
                }
                Err(err) => {
                    isocast_diagnostics::diagnostic!(
                        "warn";
                        "source {id:?}: could not list cameras for fallback matching: {err:#}"
                    );
                    (camera.device.clone(), None, None)
                }
            };
            let slot = Arc::new(FrameSlot::new(timeline.clone()));
            let request = CameraRequest {
                size: width.zip(*height),
                fps: *fps,
            };
            let sink = slot_sink(&slot);
            let (capture, format) =
                platform.capture_camera(&resolved_device, request, &setup.canvas, sink)?;
            let camera = platform.camera_metadata(&capture);
            let mut opened = captured_video(slot, capture, format, camera);
            opened.warning = warning;
            if let Running::Capture { _claim, .. } = &mut opened._running {
                *_claim = claim;
            }
            Ok(opened)
        }
        SourceKind::Microphone(microphone) => {
            // `"default"` always passes through without fallback matching, so
            // avoid enumerating devices (which probes cameras on platforms
            // that inherit `Platform::microphone_identities`).
            let (resolved_device, warning, claim) = if microphone.device == "default" {
                (microphone.device.clone(), None, None)
            } else {
                match platform.microphone_identities() {
                    Ok(candidates) => device_match::resolve_microphone_and_claim(
                        id,
                        microphone,
                        &candidates,
                        setup,
                        claims,
                    )?,
                    Err(err) => {
                        isocast_diagnostics::diagnostic!(
                            "warn";
                            "source {id:?}: could not list microphones for fallback matching: {err:#}"
                        );
                        (microphone.device.clone(), None, None)
                    }
                }
            };
            let (feed, sink, chunks) = audio_feed(id);
            let (capture, channels) = platform.capture_microphone(
                &resolved_device,
                microphone.channels.as_deref(),
                sink,
            )?;
            let default_microphone = (microphone.device == "default")
                .then(|| {
                    platform
                        .microphone_device(&capture)
                        .or_else(|| platform.default_microphone())
                })
                .flatten();
            let mut opened = captured_audio(feed, chunks, capture, channels);
            opened.warning = warning;
            if let Running::Capture {
                _claim,
                default_microphone: opened_default,
                ..
            } = &mut opened._running
            {
                *_claim = claim;
                *opened_default = default_microphone;
            }
            Ok(opened)
        }
        SourceKind::SystemAudio(system) => {
            let (feed, sink, chunks) = audio_feed(id);
            // What monitoring plays would otherwise be recorded again.
            let (capture, channels) =
                platform.capture_system_audio(&system.exclude, sink, setup.monitors())?;
            Ok(captured_audio(feed, chunks, capture, channels))
        }
        SourceKind::ApplicationAudio(application) => {
            let (feed, sink, chunks) = audio_feed(id);
            let (capture, channels) = platform.capture_application_audio(&application.app, sink)?;
            Ok(captured_audio(feed, chunks, capture, channels))
        }
        SourceKind::TestPattern(pattern) => test_pattern(platform, id, pattern, timeline),
        SourceKind::Color(color) => {
            let [r, g, b, a] = color.color.rgba().context("not a colour")?;
            let byte = |v: f32| (v * 255.0).round() as u8;
            let (width, height) = (
                color.width.unwrap_or(setup.canvas.width),
                color.height.unwrap_or(setup.canvas.height),
            );
            let picture = Picture {
                width,
                height,
                rgba: [byte(r), byte(g), byte(b), byte(a)].repeat((width * height) as usize),
            };
            still(platform, timeline, &picture, setup.canvas.fps)
        }
        SourceKind::Image(image) => {
            let path = expand_home(&image.path);
            let mut loaded = picture::load(&path, image.width.zip(image.height))?;
            let mut opened = if loaded.frames.len() == 1 {
                let (picture, _) = loaded.frames.remove(0);
                still(platform, timeline, &picture, setup.canvas.fps)?
            } else {
                animation(platform, id, timeline, loaded.frames, setup.canvas.fps)?
            };
            opened.warning = loaded.warning;
            Ok(opened)
        }
        SourceKind::Slideshow(slideshow) => {
            slideshow_generator(platform, id, slideshow, setup, timeline)
        }
        SourceKind::Text(settings) if settings.countdown_seconds.is_some() => {
            text_countdown(platform, id, settings, timeline, setup.canvas.fps)
        }
        SourceKind::Text(settings) => match (&settings.file, &settings.data) {
            (Some(file), _) => text_file(
                platform,
                settings,
                expand_home(file),
                timeline,
                setup.canvas.fps,
            ),
            (None, Some(key)) => {
                text_data(platform, settings, key, data, timeline, setup.canvas.fps)
            }
            (None, None) => {
                let rendered =
                    text::render_checked(settings, settings.text.as_deref().unwrap_or(""));
                let mut opened = still(platform, timeline, &rendered.picture, setup.canvas.fps)?;
                opened.warning = rendered.warning;
                Ok(opened)
            }
        },
        SourceKind::Tone(tone) => Ok(tone_generator(platform, id, tone, timeline)),
        SourceKind::Media(settings) => media(platform, id, settings, setup, timeline, None),
        SourceKind::Browser(browser) => {
            let file = browser.file.as_deref().map(expand_home);
            let location = match (&browser.url, &file) {
                (Some(url), _) => PageLocation::Url(url),
                (None, Some(file)) => PageLocation::File(file),
                (None, None) => bail!("give the page's url or file"),
            };
            let page = BrowserPage {
                location,
                width: browser.width,
                height: browser.height,
                fps: browser.fps,
                css: &browser.css,
                epoch: Some(timeline.epoch()),
                own: None,
            };
            let slot = Arc::new(FrameSlot::new(timeline.clone()));
            let (audio, audio_sink) = match browser.control_audio {
                true => {
                    let (feed, sink, chunks) = audio_feed(id);
                    // A page may stay silent; sessions needn't wait for it.
                    feed.started.store(true, Ordering::SeqCst);
                    let audio = Audio {
                        feed,
                        chunks,
                        channels: 2,
                    };
                    (Some(audio), Some(sink))
                }
                false => (None, None),
            };
            let (capture, format, control) =
                platform.capture_browser(&page, slot_sink(&slot), audio_sink)?;
            let watcher = (browser.shutdown_when_hidden || browser.refresh_when_shown).then(|| {
                let (id, timeline, control) = (id.to_string(), timeline.clone(), control.clone());
                let (shutdown, refresh) =
                    (browser.shutdown_when_hidden, browser.refresh_when_shown);
                let wake = timeline.clone();
                Generator::spawn("src-browser-air", move |stop| {
                    follow_air(&id, &timeline, &*control, shutdown, refresh, stop)
                })
                .wake_timeline(&wake)
            });
            Ok(Opened {
                video: Some(Video {
                    slot,
                    width: format.width,
                    height: format.height,
                    // Files recording it follow the canvas.
                    fps: setup.canvas.fps,
                }),
                audio,
                warning: None,
                _running: Running::Browser {
                    _watcher: watcher,
                    control,
                    _capture: capture,
                },
            })
        }
        SourceKind::Chat(settings) => chat_page(platform, settings, timeline, setup.canvas.fps),
    }
}

/// Start the page within the native open budget. The engine follows its
/// join and failure messages independently of browser startup.
fn chat_page<P: Platform>(
    platform: &P,
    settings: &ChatSource,
    timeline: &Arc<Timeline>,
    fps: u32,
) -> Result<Opened<P>> {
    let file = chat::Page::write(settings)?;
    let path = file.path();
    let slot = Arc::new(FrameSlot::new(timeline.clone()));
    let said = Arc::new(chat::Said::default());
    let page = BrowserPage {
        location: PageLocation::File(&path),
        width: settings.width,
        height: settings.height,
        fps: ChatSource::FPS,
        css: "",
        epoch: Some(timeline.epoch()),
        own: Some(OwnPage(Arc::new({
            let (slot, said) = (slot.clone(), said.clone());
            move |message| {
                if let Some(why) = said.hear(message) {
                    slot.stop(why);
                }
            }
        }))),
    };
    let (capture, format, control) = platform.capture_browser(&page, slot_sink(&slot), None)?;
    Ok(Opened {
        warning: None,
        video: Some(Video {
            slot,
            width: format.width,
            height: format.height,
            fps,
        }),
        audio: None,
        _running: Running::Chat {
            control,
            _capture: capture,
            _page: file,
            said,
        },
    })
}

/// A screen capture: the same pixels a recording of the setup gets.
fn screen<P: Platform>(
    platform: &P,
    setup: &Setup,
    source: &Source,
    timeline: &Arc<Timeline>,
    target: ScreenTarget<'_>,
    cursor: bool,
) -> Result<Opened<P>> {
    let slot = Arc::new(FrameSlot {
        screen_running: Some(AtomicBool::new(true)),
        screen_time_confirmed: P::screen_time_confirmed,
        ..FrameSlot::new(timeline.clone())
    });
    // Its depth follows its ISO file (`IsoRecording::captures_ten_bit`).
    let ten_bit = setup.recording.iso.captures_ten_bit(source);
    // Screens have no frame rate of their own; they follow the canvas.
    let sink = slot_sink(&slot);
    let video = VideoSink {
        frame: Box::new({
            let slot = slot.clone();
            move |frame, at| {
                if let Some(edge) = slot.screen_edge.get() {
                    let mut edge = edge.lock();
                    if edge.ended || at < edge.detected {
                        return;
                    }
                    (sink.frame)(frame, at);
                    edge.first.get_or_insert(at);
                    return;
                }
                (sink.frame)(frame, at);
            }
        }),
        stopped: sink.stopped,
    };
    let interruption = Box::new({
        let slot = slot.clone();
        let platform = platform.clone();
        move |reason: String, ended| {
            let detected = platform.now();
            let edge = slot.screen_edge.get_or_init(|| {
                Lock::new(ScreenEdge {
                    reason: reason.clone(),
                    detected,
                    first: None,
                    ended,
                    retry_at: None,
                })
            });
            let mut edge = edge.lock();
            if edge.first.is_some() {
                edge.detected = detected;
                edge.retry_at = None;
            }
            if !ended {
                edge.retry_at = Some(detected);
            }
            edge.first = None;
            edge.ended = ended;
            edge.reason.clone_from(&reason);
            slot.clear();
            if ended {
                slot.stop(reason);
            }
        }
    });
    let (capture, format) = platform.capture_pinned_screen(
        target,
        setup.canvas.fps,
        ten_bit,
        cursor,
        crate::ScreenSink {
            video,
            interruption,
        },
    )?;
    if let Some(read) = platform.screen_pointer(&capture) {
        let size = (format.width, format.height);
        let pointer = Pointer::new(size, read, platform.clone());
        if let Some(cover) = timeline.cover.get() {
            pointer.set_cover(cover.clone());
        }
        let _ = slot.pointer.set(Arc::new(pointer));
    }
    Ok(captured_video(slot, capture, format, None))
}

/// Unload a browser source's page while no active consumer shows or records it
/// (`shutdown`, after [`BROWSER_IDLE_GRACE`]) and reload it when a program
/// canvas shows it again (`refresh`), until `stop`.
fn follow_air(
    id: &str,
    timeline: &Timeline,
    control: &dyn BrowserControl,
    shutdown: bool,
    refresh: bool,
    stop: &AtomicBool,
) {
    follow_air_with_grace(
        id,
        timeline,
        control,
        shutdown,
        refresh,
        BROWSER_IDLE_GRACE,
        stop,
    );
}

fn follow_air_with_grace(
    id: &str,
    timeline: &Timeline,
    control: &dyn BrowserControl,
    shutdown: bool,
    refresh: bool,
    grace: Duration,
    stop: &AtomicBool,
) {
    if timeline.wait(stop).is_none() {
        return;
    }
    loop {
        let seq = timeline.air_seq();
        if stop.load(Ordering::SeqCst) {
            return;
        }
        if timeline.on_air_known() {
            break;
        }
        timeline.wait_air(seq, stop);
    }
    // The page loaded when the source opened.
    let mut loaded = true;
    let mut last_on_air = None;
    let mut first = true;
    let mut inactive_since: Option<Instant> = None;
    while !stop.load(Ordering::SeqCst) {
        let seq = timeline.air_seq();
        let now = Instant::now();
        let active = timeline.is_source_active_at(id, now);
        let since = timeline.on_air_since(id);
        let mut just_loaded = false;
        if active {
            inactive_since = None;
            if shutdown && !loaded {
                control.set_loaded(true);
                loaded = true;
                just_loaded = true;
            }
        } else if shutdown && loaded {
            let started = *inactive_since.get_or_insert(now);
            if now.saturating_duration_since(started) >= grace {
                control.set_loaded(false);
                loaded = false;
            }
        }
        if refresh && !first && !just_loaded && since.is_some() && since != last_on_air {
            control.refresh();
        }
        last_on_air = since;
        first = false;
        if shutdown
            && loaded
            && let Some(started) = inactive_since
        {
            let wait = grace.saturating_sub(now.saturating_duration_since(started));
            timeline.wait_air_change(seq, wait, stop);
        } else if shutdown
            && loaded
            && let Some(until) = timeline.source_lease_until(id, now)
        {
            timeline.wait_air_change(seq, until.saturating_duration_since(now), stop);
        } else {
            timeline.wait_air(seq, stop);
        }
    }
}

fn captured_video<P: Platform>(
    slot: Arc<FrameSlot<P::Frame>>,
    capture: P::Capture,
    format: CaptureFormat,
    camera: Option<CameraMetadataReader>,
) -> Opened<P> {
    Opened {
        video: Some(Video {
            slot,
            width: format.width,
            height: format.height,
            fps: format.fps,
        }),
        audio: None,
        warning: None,
        _running: Running::Capture {
            _capture: capture,
            requested_after: None,
            camera,
            _claim: None,
            default_microphone: None,
        },
    }
}

fn captured_audio<P: Platform>(
    feed: Arc<AudioFeed>,
    chunks: AudioChunks,
    capture: P::Capture,
    channels: u32,
) -> Opened<P> {
    Opened {
        video: None,
        audio: Some(Audio {
            feed,
            chunks,
            channels,
        }),
        warning: None,
        _running: Running::Capture {
            _capture: capture,
            requested_after: None,
            camera: None,
            _claim: None,
            default_microphone: None,
        },
    }
}

/// A sink that feeds a capture's frames into `slot`.
fn slot_sink<F: Clone + Send + 'static>(slot: &Arc<FrameSlot<F>>) -> VideoSink<F> {
    VideoSink {
        frame: Box::new({
            let slot = slot.clone();
            move |frame, at| slot.push(frame, at)
        }),
        stopped: Box::new({
            let slot = slot.clone();
            move |reason| slot.stop(reason)
        }),
    }
}

/// A feed for an audio capture, and the sink it delivers into.
fn audio_feed(id: &str) -> (Arc<AudioFeed>, AudioSink, AudioChunks) {
    let feed = Arc::new(AudioFeed::default());
    let (tx, rx) = sync_channel(AUDIO_QUEUE);
    let sink = AudioSink {
        report_gap: Box::new({
            let (id, feed) = (id.to_owned(), feed.clone());
            move |until, duration| {
                isocast_diagnostics::diagnostic!("warn";
                    "audio source {id:?} reported a {:.2} ms gap", duration.as_secs_f64() * 1000.0
                );
                if let Some(report) = feed.gap.get() {
                    report(until, duration);
                }
            }
        }),
        samples: Box::new({
            let feed = feed.clone();
            move |samples, at| {
                if !feed.started.load(Ordering::Relaxed) {
                    feed.started.store(true, Ordering::SeqCst);
                }
                if let Err(TrySendError::Full(_)) = tx.try_send((samples.into(), at)) {
                    feed.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }),
        stopped: Box::new({
            let feed = feed.clone();
            move |reason| {
                feed.stopped.lock().get_or_insert(reason);
            }
        }),
    };
    (feed, sink, rx)
}

fn validate_test_pattern(id: &str, settings: &TestPatternSource) -> Result<()> {
    for (field, value) in [("width", settings.width), ("height", settings.height)] {
        if !(2..=8192).contains(&value) || !value.is_multiple_of(2) {
            bail!("source {id:?} {field}: {value} must be an even number from 2 to 8192");
        }
    }
    if !(1..=240).contains(&settings.fps) {
        bail!(
            "source {id:?} fps: fps must be between 1 and 240, got {}",
            settings.fps
        );
    }
    Ok(())
}

/// First whole tick of `rate` at or before `now` since `start` (0 before `start`),
/// so generators opened mid-session jump to the present instead of replaying
/// past uptime.
fn current_tick(start: Time, now: Time, rate: u32) -> u64 {
    let mut tick = now.ticks_since(start, rate).max(0) as u64;
    if tick > 0 && start.add_ticks(tick, rate) > now {
        tick -= 1;
    }
    tick
}

/// The test pattern: a first frame at once, then one frame per tick of the
/// timeline, so its flashes fall exactly on whole seconds.
fn test_pattern<P: Platform>(
    platform: &P,
    id: &str,
    settings: &TestPatternSource,
    timeline: &Arc<Timeline>,
) -> Result<Opened<P>> {
    validate_test_pattern(id, settings)?;
    let &TestPatternSource { width, height, fps } = settings;
    let pattern = TestPattern::new(id, width, height, fps);
    // Opt-in fault exercise for an isolated developer-mode engine: e.g.
    // ISOCAST_TEST_PATTERN_FAIL_AFTER=bars=5 stops that synthetic capture
    // five seconds into the live clock. Real capture sources are unaffected.
    let fail_after = std::env::var("ISOCAST_TEST_PATTERN_FAIL_AFTER")
        .ok()
        .and_then(|value| {
            let (source, seconds) = value.split_once('=')?;
            let seconds: f64 = seconds.parse().ok()?;
            (source == id && seconds.is_finite() && seconds >= 0.0)
                .then(|| Duration::try_from_secs_f64(seconds).ok())
                .flatten()
        });
    let mut clock = timeline
        .clocks
        .start(format!("source:{id}:video"), Duration::from_secs(1) / fps);
    let mut pool = platform.frame_pool(width, height)?;
    let slot = Arc::new(FrameSlot::new(timeline.clone()));
    if let Some(frame) =
        pool.draw(&mut |pixels, stride| pattern.draw(0, Duration::ZERO, pixels, stride))?
    {
        slot.push(frame, platform.now());
    }
    let generator = Generator::spawn("src-pattern", {
        let (platform, slot, timeline) = (platform.clone(), slot.clone(), timeline.clone());
        move |stop| {
            // On time like a device's frames (#78): at the default QoS its
            // wakes ran up to 100 ms late, showing a pulse frames late.
            platform.real_time_thread();
            let Some(start) = timeline.wait(stop) else {
                return;
            };
            // A generator that falls behind drops frames, like a real device
            // would, instead of drifting late.
            let late = Duration::from_secs(2) / fps;
            let mut pool = Some(pool);
            for n in current_tick(start, platform.now(), fps).. {
                let pts = start.add_ticks(n, fps);
                if !sleep_until(&platform, &mut clock, pts, stop) {
                    return;
                }
                if platform.retiring_video() {
                    pool.take();
                    slot.clear();
                    continue;
                }
                if platform.now() > pts + late {
                    continue;
                }
                let since_start = pts.saturating_since(start);
                if fail_after.is_some_and(|after| since_start >= after) && crate::trace::on() {
                    slot.stop("test_pattern: injected capture failure (developer mode)".into());
                    return;
                }
                if pool.is_none() {
                    match platform.frame_pool(width, height) {
                        Ok(new) => pool = Some(new),
                        Err(err) => {
                            slot.stop(format!("{err:#}"));
                            return;
                        }
                    }
                }
                match pool
                    .as_mut()
                    .unwrap()
                    .draw(&mut |pixels, stride| pattern.draw(n, since_start, pixels, stride))
                {
                    Ok(Some(frame)) => slot.push(frame, pts),
                    Ok(None) => {}
                    Err(_) if platform.recording_device_failed() => {}
                    Err(err) => {
                        slot.stop(format!("{err:#}"));
                        return;
                    }
                }
            }
        }
    })
    .wake_timeline(timeline);
    Ok(Opened {
        video: Some(Video {
            slot,
            width,
            height,
            fps,
        }),
        audio: None,
        warning: None,
        _running: Running::Generator {
            _generator: generator,
        },
    })
}

/// A stand-in for every display, with the mouse on it, for an isolated
/// developer-mode engine: `ISOCAST_TEST_SCREEN=/path/to/script.json`. No
/// real screen or pointer is touched, so zooming to the mouse is tested
/// where neither can be used. Times are seconds since the engine's clock
/// started.
#[derive(serde::Deserialize)]
struct TestScreen {
    /// The picture it shows.
    picture: String,
    /// `[seconds, x, y]`, in fractions of the screen, moving evenly from
    /// one to the next; `[seconds]` puts it on another display from then.
    pointer: Vec<Vec<f64>>,
    #[serde(default)]
    clicks: Vec<f64>,
    /// Draw the pointer into the picture.
    #[serde(default)]
    cursor: bool,
    /// From when until when the display is unplugged.
    #[serde(default)]
    unplugged: Option<[f64; 2]>,
    /// An app's window on it, magenta: the app's bundle id, and the window's
    /// left, top, right and bottom in fractions of the screen. A source that
    /// hides the app leaves it out as [`Platform::hide_apps`] promises.
    #[serde(default)]
    windows: Vec<(String, [f64; 4])>,
}

/// What a stand-in screen leaves out.
struct LeftOut {
    apps: Vec<isocast_protocol::HiddenApp>,
    /// Until then it holds its last picture, as a capture does while one
    /// that leaves out other apps takes over.
    from: Time,
    /// Its last picture is as it looks now. Like a Mac's, a screen that
    /// stands still sends no more.
    sent: bool,
}

const SCRIPTED_HOLD: Duration = Duration::from_millis(250);

fn test_screen() -> Option<Result<TestScreen>> {
    let path = std::env::var_os("ISOCAST_TEST_SCREEN")?;
    let read = || {
        // Never the real screen instead, which may ask for a permission.
        anyhow::ensure!(crate::trace::on(), "needs developer mode");
        let script = std::fs::read(&path)?;
        anyhow::Ok(serde_json::from_slice(&script)?)
    };
    Some(read().with_context(|| format!("ISOCAST_TEST_SCREEN: {}", path.display())))
}

impl TestScreen {
    fn plugged(&self, seconds: f64) -> bool {
        !self
            .unplugged
            .is_some_and(|[from, to]| (from..to).contains(&seconds))
    }

    fn pointer(&self, seconds: f64) -> Option<[f64; 2]> {
        let next = self.pointer.partition_point(|point| point[0] <= seconds);
        let point = |i: usize| match self.pointer.get(i).map(Vec::as_slice) {
            Some(&[at, x, y]) => Some((at, [x, y])),
            _ => None,
        };
        let (from, [x, y]) = point(next.saturating_sub(1))?;
        let Some((to, [to_x, to_y])) = point(next).filter(|(to, _)| *to > from) else {
            return Some([x, y]);
        };
        let through = ((seconds - from) / (to - from)).clamp(0.0, 1.0);
        Some([x + (to_x - x) * through, y + (to_y - y) * through])
    }
}

fn scripted_screen<P: Platform>(
    platform: &P,
    id: &str,
    script: TestScreen,
    hidden: Vec<isocast_protocol::HiddenApp>,
    fps: u32,
    timeline: &Arc<Timeline>,
) -> Result<Opened<P>> {
    let loaded = picture::load(std::path::Path::new(&script.picture), None)?;
    let (picture, _) = loaded.frames.into_iter().next().context("no picture")?;
    let (width, height) = (picture.width, picture.height);
    let script = Arc::new(script);
    let since = |timeline: &Timeline, now: Time| {
        let start = timeline.start().unwrap_or(now);
        now.saturating_since(start).as_secs_f64()
    };
    anyhow::ensure!(
        script.plugged(since(timeline, platform.now())),
        "the scripted display is unplugged"
    );
    let read = {
        let (platform, script, timeline) = (platform.clone(), script.clone(), timeline.clone());
        move |clicks: bool| {
            let at = platform.now();
            let seconds = since(&timeline, at);
            let clicked = script.clicks.iter().rev().find(|click| **click <= seconds);
            PointerReading {
                sample: PointerSample {
                    at,
                    position: script.pointer(seconds).filter(|_| script.plugged(seconds)),
                },
                clicked: clicked
                    .filter(|_| clicks)
                    .map(|click| at - Duration::from_secs_f64(seconds - click)),
            }
        }
    };
    let slot = Arc::new(FrameSlot {
        screen_running: Some(AtomicBool::new(true)),
        ..FrameSlot::new(timeline.clone())
    });
    let pointer = Pointer::new((width, height), Box::new(read), platform.clone());
    if let Some(cover) = timeline.cover.get() {
        pointer.set_cover(cover.clone());
    }
    let _ = slot.pointer.set(Arc::new(pointer));
    let mut pool = platform.frame_pool(width, height)?;
    let hidden = Arc::new(Lock::new(LeftOut {
        apps: hidden,
        from: platform.now(),
        sent: false,
    }));
    let shown = script.clone();
    let draw = move |pixels: &mut [u8], stride: usize, seconds: f64, out: &LeftOut| {
        picture.write_bgra(pixels, stride);
        for (app, place) in &shown.windows {
            if !out.apps.iter().any(|hidden| hidden.is(app)) {
                let [left, top, right, bottom] =
                    [0, 1, 2, 3].map(|i| (place[i] * f64::from([width, height][i % 2])) as usize);
                let size = (right - left, bottom - top);
                let magenta = [255, 0, 255, 255];
                crate::synthetic::fill_rect(pixels, stride, (left, top), size, magenta);
            }
        }
        if shown.cursor
            && let Some([x, y]) = shown.pointer(seconds)
        {
            let at = [x * f64::from(width), y * f64::from(height)];
            crate::synthetic::draw_cursor(pixels, stride, (width, height), at);
        }
    };
    let first = hidden.lock();
    if let Some(frame) = pool.draw(&mut |pixels, stride| draw(pixels, stride, 0.0, &first))? {
        slot.push(frame, platform.now());
    }
    drop(first);
    let mut clock = timeline
        .clocks
        .start(format!("source:{id}:video"), Duration::from_secs(1) / fps);
    let generator = Generator::spawn("src-screen", {
        let (platform, slot, timeline) = (platform.clone(), slot.clone(), timeline.clone());
        let hidden = hidden.clone();
        move |stop| {
            platform.real_time_thread();
            let Some(start) = timeline.wait(stop) else {
                return;
            };
            for n in current_tick(start, platform.now(), fps).. {
                let pts = start.add_ticks(n, fps);
                if !sleep_until(&platform, &mut clock, pts, stop) {
                    return;
                }
                // Late, or opened again long after the clock started: skipped.
                if platform.now() > pts + Duration::from_secs(2) / fps {
                    continue;
                }
                let seconds = pts.saturating_since(start).as_secs_f64();
                if !script.plugged(seconds) {
                    slot.stop("the scripted display was unplugged".into());
                    return;
                }
                // Until the picture is out: a change can't return meanwhile.
                let mut out = hidden.lock();
                if pts < out.from || (out.sent && !script.cursor) {
                    continue;
                }
                match pool.draw(&mut |pixels, stride| draw(pixels, stride, seconds, &out)) {
                    Ok(Some(frame)) => {
                        slot.push(frame, pts);
                        out.sent = true;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        slot.stop(format!("{err:#}"));
                        return;
                    }
                }
            }
        }
    })
    .wake_timeline(timeline);
    Ok(Opened {
        video: Some(Video {
            slot,
            width,
            height,
            fps,
        }),
        audio: None,
        warning: None,
        _running: Running::Scripted {
            _generator: generator,
            hidden,
        },
    })
}

/// The tone: 10 ms chunks on the timeline, each delivered once all of it
/// has "happened", like a capture device.
fn tone_generator<P: Platform>(
    platform: &P,
    id: &str,
    settings: &ToneSource,
    timeline: &Arc<Timeline>,
) -> Opened<P> {
    let feed = Arc::new(AudioFeed::default());
    // Synthetic audio is ready at once.
    feed.started.store(true, Ordering::SeqCst);
    let (tx, chunks) = sync_channel::<(Arc<[f32]>, Time)>(AUDIO_QUEUE);
    let tone = Tone::new(settings.frequency);
    let mut clock = timeline
        .clocks
        .start(format!("source:{id}:audio"), Duration::from_millis(10));
    let generator = Generator::spawn("src-tone", {
        let (platform, timeline, feed) = (platform.clone(), timeline.clone(), feed.clone());
        move |stop| {
            platform.audio_thread();
            let Some(start) = timeline.wait(stop) else {
                return;
            };
            let channels = Tone::CHANNELS as usize;
            let rate = (u64::from(SAMPLE_RATE) / AUDIO_CHUNK) as u32;
            for n in current_tick(start, platform.now(), rate).. {
                let first = n * AUDIO_CHUNK;
                if !sleep_until(
                    &platform,
                    &mut clock,
                    start.add_ticks(first + AUDIO_CHUNK, SAMPLE_RATE),
                    stop,
                ) {
                    return;
                }
                let mut samples = vec![0.0; AUDIO_CHUNK as usize * channels];
                tone.fill(first, &mut samples);
                let pts = start.add_ticks(first, SAMPLE_RATE);
                if let Err(TrySendError::Full(_)) = tx.try_send((samples.into(), pts)) {
                    feed.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    })
    .wake_timeline(timeline);
    Opened {
        video: None,
        audio: Some(Audio {
            feed,
            chunks,
            channels: Tone::CHANNELS,
        }),
        warning: None,
        _running: Running::Generator {
            _generator: generator,
        },
    }
}

/// A picture that never changes: one frame, kept in the slot and repeated
/// by the frame clock.
fn still<P: Platform>(
    platform: &P,
    timeline: &Arc<Timeline>,
    picture: &Picture,
    fps: u32,
) -> Result<Opened<P>> {
    let mut pool = platform.frame_pool(picture.width, picture.height)?;
    let frame = pool
        .draw(&mut |pixels, stride| picture.write_bgra(pixels, stride))?
        .context("could not draw the picture")?;
    let slot = Arc::new(FrameSlot::new(timeline.clone()));
    slot.push(frame, platform.now());
    Ok(Opened {
        video: Some(Video {
            slot,
            width: picture.width,
            height: picture.height,
            fps,
        }),
        audio: None,
        warning: None,
        _running: Running::Still,
    })
}

/// An animated GIF, looping on the timeline.
fn animation<P: Platform>(
    platform: &P,
    id: &str,
    timeline: &Arc<Timeline>,
    frames: Vec<(Picture, Duration)>,
    fps: u32,
) -> Result<Opened<P>> {
    let (width, height) = (frames[0].0.width, frames[0].0.height);
    let mut clock = timeline
        .clocks
        .start(format!("source:{id}:video"), Duration::from_secs(1) / fps);
    let mut pool = platform.frame_pool(width, height)?;
    let slot = Arc::new(FrameSlot::new(timeline.clone()));
    let opened_at = platform.now();
    if let Some(frame) = pool.draw(&mut |pixels, stride| frames[0].0.write_bgra(pixels, stride))? {
        slot.push(frame, opened_at);
    }
    let generator = Generator::spawn("src-anim", {
        let (platform, slot, timeline) = (platform.clone(), slot.clone(), timeline.clone());
        move |stop| {
            let Some(start) = timeline.wait(stop) else {
                return;
            };
            let cycle: Duration = frames
                .iter()
                .map(|(_, d)| (*d).max(Duration::from_millis(1)))
                .sum();
            let mut at = start.max(opened_at);
            for (picture, delay) in frames.iter().cycle() {
                let delay = (*delay).max(Duration::from_millis(1));
                let now = platform.now();
                if !cycle.is_zero() && now.saturating_since(at) >= cycle {
                    let skips = now.saturating_since(at).as_nanos() / cycle.as_nanos();
                    at = at + Duration::from_nanos((skips * cycle.as_nanos()) as u64);
                }
                let next_at = at + delay;
                if now >= next_at {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    at = next_at;
                    continue;
                }
                if !sleep_until(&platform, &mut clock, at, stop) {
                    return;
                }
                if let Ok(Some(frame)) =
                    pool.draw(&mut |pixels, stride| picture.write_bgra(pixels, stride))
                {
                    slot.push(frame, at);
                }
                at = next_at;
            }
        }
    })
    .wake_timeline(timeline);
    Ok(Opened {
        video: Some(Video {
            slot,
            width,
            height,
            fps,
        }),
        audio: None,
        warning: None,
        _running: Running::Generator {
            _generator: generator,
        },
    })
}

/// Frames drawn per second while a slide show fades between images.
const FADE_FPS: u32 = 30;

/// A slide show: each image for `slide_ms`, fading into the next over the
/// end of it; images are decoded as they come up.
fn slideshow_generator<P: Platform>(
    platform: &P,
    id: &str,
    settings: &SlideshowSource,
    setup: &Setup,
    timeline: &Arc<Timeline>,
) -> Result<Opened<P>> {
    let mut files: Vec<std::path::PathBuf> =
        settings.files.iter().map(|f| expand_home(f)).collect();
    if settings.shuffle {
        // A cheap shuffle seeded by the clock; the order needn't be secure.
        let mut seed = platform.now().as_nanos() as u64 | 1;
        for i in (1..files.len()).rev() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            files.swap(i, (seed % (i as u64 + 1)) as usize);
        }
    }
    let (first, first_warning) = first_picture(&files[0])?;
    let (width, height) = settings
        .width
        .zip(settings.height)
        .map(|(w, h)| {
            (
                w.clamp(1, isocast_protocol::MAX_PICTURE_DIMENSION),
                h.clamp(1, isocast_protocol::MAX_PICTURE_DIMENSION),
            )
        })
        .unwrap_or((first.width, first.height));
    let first = first.fit(width, height);
    let warning = Arc::new(Lock::new(first_warning));
    let mut pool = platform.frame_pool(width, height)?;
    let slot = Arc::new(FrameSlot::new(timeline.clone()));
    let opened_at = platform.now();
    if let Some(frame) = pool.draw(&mut |pixels, stride| first.write_bgra(pixels, stride))? {
        slot.push(frame, opened_at);
    }
    let slide = Duration::from_millis(settings.slide_ms.into());
    let fade = if settings.transition.is_cut() {
        Duration::ZERO
    } else {
        Duration::from_millis(settings.transition.duration_ms.into())
    };
    let repeat = settings.repeat;
    let mut clock = timeline.clocks.start(
        format!("source:{id}:video"),
        Duration::from_secs(1) / FADE_FPS,
    );
    let generator = Generator::spawn_with_warning("src-slides", warning.clone(), {
        let (platform, slot, timeline) = (platform.clone(), slot.clone(), timeline.clone());
        move |stop| {
            let Some(start) = timeline.wait(stop) else {
                return;
            };
            let start = start.max(opened_at);
            // An image that can't be read shows as transparent.
            let load = |index: usize| match first_picture(&files[index % files.len()]) {
                Ok((p, warn)) => {
                    if warn.is_some() {
                        *warning.lock() = warn;
                    }
                    p.fit(width, height)
                }
                Err(_) => Picture {
                    width,
                    height,
                    rgba: vec![0; (width * height * 4) as usize],
                },
            };
            let mut show = |picture: &Picture, at: Time| {
                if let Ok(Some(frame)) =
                    pool.draw(&mut |pixels, stride| picture.write_bgra(pixels, stride))
                {
                    slot.push(frame, at);
                }
            };
            let mut current = first;
            let mut index: u32 = 0;
            while index < u32::MAX {
                let begins = start + slide * index;
                let now = platform.now();
                if !slide.is_zero() && now >= begins + slide {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let jump = (now.saturating_since(start).as_nanos() / slide.as_nanos())
                        .min(u128::from(u32::MAX - 1)) as u32;
                    let target = if repeat {
                        jump
                    } else {
                        jump.min((files.len() - 1) as u32)
                    };
                    if target > index {
                        index = target;
                        current = load(index as usize);
                        continue;
                    }
                }
                if !sleep_until(&platform, &mut clock, begins, stop) {
                    return;
                }
                show(&current, begins);
                if index as usize + 1 >= files.len() && !repeat {
                    return;
                }
                let next = load(index as usize + 1);
                let fade_from = begins + slide.saturating_sub(fade);
                let steps = (fade.as_secs_f64() * f64::from(FADE_FPS)).round() as u32;
                for step in 1..steps {
                    let at = fade_from + fade * step / steps;
                    let next_step = fade_from + fade * (step + 1) / steps;
                    if platform.now() >= next_step {
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        continue;
                    }
                    if !sleep_until(&platform, &mut clock, at, stop) {
                        return;
                    }
                    show(&current.blend(&next, step as f32 / steps as f32), at);
                }
                current = next;
                index += 1;
            }
        }
    })
    .wake_timeline(timeline);
    Ok(Opened {
        video: Some(Video {
            slot,
            width,
            height,
            fps: setup.canvas.fps,
        }),
        audio: None,
        warning: None,
        _running: Running::Generator {
            _generator: generator,
        },
    })
}

/// How often a text file is checked for changes.
const TEXT_FILE_POLL: Duration = Duration::from_millis(500);

/// Text read from a file, drawn again whenever the file changes, at one
/// size: the settings' or the first text's.
fn text_file<P: Platform>(
    platform: &P,
    settings: &TextSource,
    path: std::path::PathBuf,
    timeline: &Arc<Timeline>,
    fps: u32,
) -> Result<Opened<P>> {
    let file_stamp = |path: &std::path::Path| {
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.modified().ok()?, meta.len()))
    };
    let mut last_stamp = file_stamp(&path);
    let (mut shown, file_truncated) = text::read_file_bounded(&path)
        .with_context(|| format!("could not read {}", path.display()))?;
    let render_file = |settings: &TextSource, contents: &str, file_truncated: bool| {
        let mut rendered = text::render_checked(settings, contents.trim_end());
        if file_truncated
            && rendered
                .warning
                .as_deref()
                .is_none_or(|w| !w.contains("truncated"))
        {
            let note = format!(
                "text file exceeded the {} character limit; truncated for drawing",
                isocast_protocol::MAX_TEXT_CHARS
            );
            rendered.warning = Some(match rendered.warning {
                Some(other) => format!("{note}; {other}"),
                None => note,
            });
        }
        rendered
    };
    let first_rendered = render_file(settings, &shown, file_truncated);
    let first = first_rendered.picture;
    let warning = Arc::new(Lock::new(first_rendered.warning));
    let mut settings = settings.clone();
    settings.width = Some(first.width);
    settings.height = Some(first.height);
    let mut pool = platform.frame_pool(first.width, first.height)?;
    let slot = Arc::new(FrameSlot::new(timeline.clone()));
    if let Some(frame) = pool.draw(&mut |pixels, stride| first.write_bgra(pixels, stride))? {
        slot.push(frame, platform.now());
    }
    let wake = Arc::new((Lock::new(false), Condvar::new()));
    let generator = Generator::spawn_with_warning("src-text-file", warning.clone(), {
        let (platform, slot, wake) = (platform.clone(), slot.clone(), wake.clone());
        move |stop| {
            while !stop.load(Ordering::SeqCst) {
                {
                    let guard = wake.0.lock();
                    let (guard, _) = wake
                        .1
                        .wait_timeout_while(guard, TEXT_FILE_POLL, |stopped| !*stopped)
                        .unwrap_or_else(|e| e.into_inner());
                    if *guard || stop.load(Ordering::SeqCst) {
                        return;
                    }
                }
                let now_stamp = file_stamp(&path);
                if now_stamp.is_some() && now_stamp == last_stamp {
                    continue;
                }
                let Ok((contents, file_truncated)) = text::read_file_bounded(&path) else {
                    continue;
                };
                last_stamp = now_stamp;
                if contents == shown {
                    continue;
                }
                let rendered = render_file(&settings, &contents, file_truncated);
                *warning.lock() = rendered.warning;
                if let Ok(Some(frame)) =
                    pool.draw(&mut |pixels, stride| rendered.picture.write_bgra(pixels, stride))
                {
                    slot.push(frame, platform.now());
                    shown = contents;
                } else {
                    last_stamp = None;
                }
            }
        }
    })
    .on_stop(move || {
        *wake.0.lock() = true;
        wake.1.notify_all();
    });
    Ok(Opened {
        video: Some(Video {
            slot,
            width: first.width,
            height: first.height,
            fps,
        }),
        audio: None,
        warning: None,
        _running: Running::Generator {
            _generator: generator,
        },
    })
}

/// Text showing data key `key`'s value, drawn again whenever the value
/// changes (at most once a canvas frame however often it changes), at the
/// settings' fixed size or its own: set `width` and `height` for text
/// that changes, so it keeps one size (its ISO file has the first's, and
/// is scaled to fit).
fn text_data<P: Platform>(
    platform: &P,
    settings: &TextSource,
    key: &str,
    data: &Arc<DataStore>,
    timeline: &Arc<Timeline>,
    fps: u32,
) -> Result<Opened<P>> {
    // Subscribe before reading the initial value so a write racing with
    // initial rendering or pool creation cannot leave the source stale.
    let changed = Arc::new((Lock::new(false), Condvar::new()));
    let key: Arc<str> = key.into();
    let listening = data.listen({
        let (changed, key) = (changed.clone(), key.clone());
        Arc::new(move |keys: &[Arc<str>]| {
            if keys.contains(&key) {
                *changed.0.lock() = true;
                changed.1.notify_all();
            }
        })
    });
    let first_text = data.text(&key);
    let first_rendered = text::render_checked(settings, &first_text);
    let first = first_rendered.picture;
    let warning = Arc::new(Lock::new(first_rendered.warning));
    let (width, height) = (first.width, first.height);
    let mut pool = platform.frame_pool(width, height)?;
    let slot = Arc::new(FrameSlot::new(timeline.clone()));
    if let Some(frame) = pool.draw(&mut |pixels, stride| first.write_bgra(pixels, stride))? {
        slot.push(frame, platform.now());
    }
    let wake_stop = changed.clone();
    let generator = Generator::spawn_with_warning("src-text-data", warning.clone(), {
        let (platform, slot, data, settings) = (
            platform.clone(),
            slot.clone(),
            data.clone(),
            settings.clone(),
        );
        move |stop| {
            let _listening = listening;
            let interval = Duration::from_secs(1) / fps.max(1);
            let mut shown = first_text;
            let mut size = (width, height);
            let mut drawn: Option<Instant> = None;
            while !stop.load(Ordering::SeqCst) {
                {
                    let (flag, wake) = &*changed;
                    let flag = flag.lock();
                    let mut flag = wake
                        .wait_while(flag, |f| !*f && !stop.load(Ordering::SeqCst))
                        .unwrap_or_else(|e| e.into_inner());
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    *flag = false;
                }
                // At most once a canvas frame: later changes wait, and the
                // newest value is drawn.
                if let Some(since) = drawn.map(|at| at.elapsed())
                    && since < interval
                {
                    let (flag, wake) = &*changed;
                    let flag = flag.lock();
                    let (flag, _) = wake
                        .wait_timeout_while(flag, interval - since, |_| {
                            !stop.load(Ordering::SeqCst)
                        })
                        .unwrap_or_else(|e| e.into_inner());
                    drop(flag);
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                }
                let text = data.text(&key);
                if text == shown {
                    continue;
                }
                let rendered = text::render_checked(&settings, &text);
                *warning.lock() = rendered.warning;
                let picture = rendered.picture;
                if (picture.width, picture.height) != size {
                    match platform.frame_pool(picture.width, picture.height) {
                        Ok(new) => {
                            pool = new;
                            size = (picture.width, picture.height);
                        }
                        Err(_) => continue,
                    }
                }
                if let Ok(Some(frame)) =
                    pool.draw(&mut |pixels, stride| picture.write_bgra(pixels, stride))
                {
                    slot.push(frame, platform.now());
                    shown = text;
                } else {
                    // Retry after one frame interval instead of marking an
                    // undrawn value as shown.
                    *changed.0.lock() = true;
                }
                drawn = Some(Instant::now());
            }
        }
    })
    .on_stop(move || {
        *wake_stop.0.lock() = true;
        wake_stop.1.notify_all();
    });
    Ok(Opened {
        video: Some(Video {
            slot,
            width,
            height,
            fps,
        }),
        audio: None,
        warning: None,
        _running: Running::Generator {
            _generator: generator,
        },
    })
}

/// What a countdown with `left` to go shows: `M:SS`, or `H:MM:SS` from an
/// hour, and nothing once it has run out.
fn countdown_text(left: Duration) -> String {
    // Counted in whole seconds that have begun: 5:00 shows for one second.
    let seconds = left.as_nanos().div_ceil(1_000_000_000) as u64;
    match (seconds / 3600, seconds / 60 % 60, seconds % 60) {
        (0, 0, 0) => String::new(),
        (0, m, s) => format!("{m}:{s:02}"),
        (h, m, s) => format!("{h}:{m:02}:{s:02}"),
    }
}

#[test]
fn a_countdown_shows_whole_seconds_and_then_nothing() {
    let text = |ms| countdown_text(Duration::from_millis(ms));
    assert_eq!(text(300_000), "5:00");
    assert_eq!(text(299_999), "5:00");
    assert_eq!(text(299_000), "4:59");
    assert_eq!(text(1), "0:01");
    assert_eq!(text(0), "");
    assert_eq!(text(3_725_000), "1:02:05");
    // A visibility change can wake the generator out of phase. Polling
    // must not put the next numeral up to three 60 Hz frames late.
    let wait = |ms| countdown_wait(Duration::from_millis(ms));
    assert_eq!(wait(3012), Duration::from_millis(12));
    assert_eq!(wait(1), Duration::from_millis(1));
    assert_eq!(wait(3000), Duration::from_secs(1));
    assert_eq!(wait(0), Duration::ZERO);
}

/// How often a countdown looks whether the program shows it.
const COUNTDOWN_POLL: Duration = Duration::from_millis(50);

fn countdown_wait(left: Duration) -> Duration {
    // Time until the next numeral, including the full first second.
    match left.subsec_nanos() {
        0 if !left.is_zero() => Duration::from_secs(1),
        ns => Duration::from_nanos(ns.into()),
    }
}

/// A countdown that starts each time the program shows it (whole, while it
/// doesn't), drawn once a second at one size: the settings', or that of its
/// first text.
fn text_countdown<P: Platform>(
    platform: &P,
    id: &str,
    settings: &TextSource,
    timeline: &Arc<Timeline>,
    fps: u32,
) -> Result<Opened<P>> {
    let whole = Duration::from_secs(settings.countdown_seconds.unwrap_or_default().into());
    let mut shown = countdown_text(whole);
    let first_rendered = text::render_checked(settings, &shown);
    let first = first_rendered.picture;
    let warning = Arc::new(Lock::new(first_rendered.warning));
    let mut settings = settings.clone();
    settings.width = Some(first.width);
    settings.height = Some(first.height);
    let mut pool = platform.frame_pool(first.width, first.height)?;
    let slot = Arc::new(FrameSlot::new(timeline.clone()));
    if let Some(frame) = pool.draw(&mut |pixels, stride| first.write_bgra(pixels, stride))? {
        slot.push(frame, platform.now());
    }
    let generator = Generator::spawn_with_warning("src-countdown", warning.clone(), {
        let (platform, slot) = (platform.clone(), slot.clone());
        let (id, timeline) = (id.to_string(), timeline.clone());
        move |stop| {
            let period = Duration::from_secs(1) / fps;
            let mut clock = timeline.clocks.start(format!("source:{id}:video"), period);
            while !stop.load(Ordering::SeqCst) {
                let seq = timeline.air_seq();
                let since = timeline.on_air_since(&id);
                let now = platform.now();
                let left = match since {
                    Some(since) => whole.saturating_sub(now.saturating_since(since)),
                    None => whole,
                };
                // Shape the next numeral ahead of time. A slow font lookup
                // should not change when a second ends on screen.
                let mut text = countdown_text(left);
                let mut due = now;
                if text == shown && since.is_some() && !left.is_zero() {
                    let wait = countdown_wait(left);
                    text = countdown_text(left - wait);
                    due = now + wait;
                }
                if text != shown {
                    let rendered = text::render_checked(&settings, &text);
                    if rendered.warning.is_some() {
                        *warning.lock() = rendered.warning;
                    }
                    if let Ok(Some(frame)) =
                        pool.draw(&mut |pixels, stride| rendered.picture.write_bgra(pixels, stride))
                    {
                        // Background timer coalescing can stretch a condvar
                        // timeout by several frames. Use the video clock, but
                        // still notice a hidden or restarted timer in one tick.
                        while !stop.load(Ordering::SeqCst) && timeline.on_air_since(&id) == since {
                            let now = platform.now();
                            if now >= due {
                                slot.push(frame, due);
                                shown = text;
                                break;
                            }
                            clock.sleep_until(&platform, due.min(now + period.min(COUNTDOWN_POLL)));
                        }
                        continue;
                    }
                }
                if text != shown {
                    timeline.wait_air_change(seq, COUNTDOWN_POLL, stop);
                } else {
                    timeline.wait_air(seq, stop);
                }
            }
        }
    })
    .wake_timeline(timeline);
    Ok(Opened {
        warning: None,
        video: Some(Video {
            slot,
            width: first.width,
            height: first.height,
            fps,
        }),
        audio: None,
        _running: Running::Generator {
            _generator: generator,
        },
    })
}

/// Video and audio files played on the timeline: each file starts where
/// the one before ended (at the playback speed), the playlist repeating if
/// it loops. Video and audio are read by separate generators on the same
/// schedule, so they stay in step. A stinger sends sound straight to
/// the program's transition track, never to a source audio feed.
fn media<P: Platform>(
    platform: &P,
    id: &str,
    settings: &MediaSource,
    setup: &Setup,
    timeline: &Arc<Timeline>,
    stinger: Option<(MediaInfo, Arc<crate::record::Lock<StingerAudio>>)>,
) -> Result<Opened<P>> {
    let files: Vec<std::path::PathBuf> = settings.files.iter().map(|f| expand_home(f)).collect();
    // Every file is checked now, so a missing one fails before recording.
    // Reuse the stinger probe that supplies the switch duration and
    // decides whether the program writer needs an audio track.
    let (infos, stinger) = match stinger {
        Some((info, sound)) => (vec![info], Some(sound)),
        None => (
            files
                .iter()
                .map(|file| platform.media_info(file))
                .collect::<Result<_>>()?,
            None,
        ),
    };
    let speed = f64::from(settings.speed);
    let has_video = infos.iter().any(|info| info.video.is_some());
    // Sound alone is on air while a scene on air has an item for it, as in
    // OBS; with no item anywhere it can never come on air, so it plays all
    // along.
    let in_a_scene = setup
        .scenes
        .iter()
        .any(|scene| scene.any_sources().contains(&id));
    let mut playlist = Playlist {
        id: id.to_string(),
        files: files.into_iter().zip(infos.iter().copied()).collect(),
        speed,
        repeat: settings.repeat,
        restart: settings.restart_on_activate && (has_video || in_a_scene),
        stinger,
        opened_at: platform.now(),
        fps: setup.canvas.fps,
    };
    let mut generators = Vec::new();

    let video = match infos.iter().find_map(|info| info.video) {
        None => None,
        Some((width, height)) => {
            let mut clock = timeline.clocks.start(
                format!("source:{id}:video"),
                Duration::from_secs(1) / setup.canvas.fps,
            );
            // Canvases may draw up to three ticks late, independently of
            // the ISOs. Five delivered pictures cover that window at up to
            // 1.5 times the canvas cadence; with two decoded next pictures
            // this holds at most seven of macOS's base eight production
            // buffers. A decoder adds its own reorder depth to that budget.
            let mut slot = FrameSlot::with_capacity(timeline.clone(), 5);
            slot.ahead = Some(Lock::new(VecDeque::with_capacity(2)));
            let slot = Arc::new(slot);
            // The first frame now, so the source is ready at once.
            let first = playlist
                .files
                .iter()
                .find(|(_, info)| info.video.is_some())
                .map(|(file, _)| file)
                .expect("found");
            if let Some((frame, _)) = platform.open_media(first, MediaPart::Video)?.next_video()? {
                slot.push(frame, platform.now());
            }
            // Share one post-prime timestamp between video and audio so a
            // source opened or reopened while already on air starts now in
            // sync rather than bursting from an earlier activation time.
            playlist.opened_at = platform.now();
            generators.push(
                Generator::spawn("src-media-video", {
                    let (platform, slot, timeline, playlist) = (
                        platform.clone(),
                        slot.clone(),
                        timeline.clone(),
                        playlist.clone(),
                    );
                    move |stop| {
                        // Decode the following frame promptly too (#126).
                        platform.real_time_thread();
                        // Reported like a capture that stopped, so the engine
                        // says so and opens it again once the file is back.
                        let failed = |err: anyhow::Error| slot.stop(format!("{err:#}"));
                        playlist.run(
                            &platform,
                            &timeline,
                            MediaPart::Video,
                            stop,
                            &failed,
                            |reader, base, on| {
                                let ahead = slot.ahead.as_ref().expect("media slot");
                                let mut ended = false;
                                loop {
                                    if stop.load(Ordering::SeqCst) || !on() {
                                        clear_ahead(ahead);
                                        return Ok(false);
                                    }
                                    // Keep two pictures decoded before pacing
                                    // delivery. A transient decoder stall must
                                    // not hide the next presentation's picture.
                                    if !ended && ahead.lock().len() < 2 {
                                        let Some((frame, at)) = reader.next_video()? else {
                                            // On a looping playlist, open the
                                            // next file while this one's last
                                            // picture is still queued. Reorder
                                            // priming must not start at its first
                                            // presentation deadline.
                                            if playlist.can_repeat() {
                                                let keep = !stop.load(Ordering::SeqCst) && on();
                                                if !keep {
                                                    clear_ahead(ahead);
                                                }
                                                return Ok(keep);
                                            }
                                            ended = true;
                                            continue;
                                        };
                                        if stop.load(Ordering::SeqCst) || !on() {
                                            clear_ahead(ahead);
                                            return Ok(false);
                                        }
                                        let pts = base + at.div_f64(speed);
                                        ahead.lock().push_back((frame, pts));
                                        continue;
                                    }
                                    let Some(pts) = ahead.lock().front().map(|(_, at)| *at) else {
                                        if ended {
                                            return Ok(!stop.load(Ordering::SeqCst) && on());
                                        }
                                        continue;
                                    };
                                    // A restart cancels its pending frame even
                                    // in a low-frame-rate file without 5 ms polling.
                                    if !sleep_until_on(
                                        &platform, &mut clock, &timeline, pts, stop, on,
                                    ) {
                                        clear_ahead(ahead);
                                        return Ok(false);
                                    }
                                    // A second canvas can clear the shared slot
                                    // without ending this activation; on() above
                                    // decides whether the play has ended.
                                    slot.promote_ahead();
                                }
                            },
                        );
                    }
                })
                .wake_timeline(timeline),
            );
            Some(Video {
                slot,
                width,
                height,
                fps: setup.canvas.fps,
            })
        }
    };

    let audio = if !infos.iter().any(|info| info.audio) {
        None
    } else if let Some(sound) = playlist.stinger.clone() {
        let mut clock = timeline
            .clocks
            .start(format!("source:{id}:audio"), Duration::from_millis(10));
        let wake = timeline.clone();
        let platform = platform.clone();
        let timeline = timeline.clone();
        let generator = Generator::spawn("src-stinger-aud", move |stop| {
            platform.audio_thread();
            playlist.run(
                &platform,
                &timeline,
                MediaPart::Audio,
                stop,
                &|err| {
                    isocast_diagnostics::diagnostic!(
                        "warn";
                        "could not play {} audio: {err:#}",
                        playlist.id
                    );
                },
                |reader, began, on| {
                    while !stop.load(Ordering::SeqCst) && on() {
                        let Some((samples, at)) = reader.next_audio()? else {
                            break;
                        };
                        if at >= playlist.files[0].1.duration {
                            break;
                        }
                        // A reader can return a large PCM buffer. Queue it in
                        // short blocks, a little ahead of presentation, so a
                        // switch can cancel even a long silent lead-in.
                        for (i, chunk) in samples.chunks(2 * AUDIO_CHUNK as usize).enumerate() {
                            let pts = (began + at).add_ticks(i as u64 * AUDIO_CHUNK, SAMPLE_RATE);
                            loop {
                                if stop.load(Ordering::SeqCst) || !on() {
                                    return Ok(false);
                                }
                                let now = platform.now();
                                if pts <= now + Duration::from_millis(40) {
                                    break;
                                }
                                clock.sleep_until(&platform, now + Duration::from_millis(10));
                            }
                            if !sound.lock().push(&playlist.id, began, pts, chunk) {
                                return Ok(false);
                            }
                        }
                    }
                    Ok(!stop.load(Ordering::SeqCst) && on())
                },
            );
        })
        .wake_timeline(&wake);
        generators.push(generator);
        None
    } else {
        let mut clock = timeline
            .clocks
            .start(format!("source:{id}:audio"), Duration::from_millis(10));
        let feed = Arc::new(AudioFeed::default());
        // Files are ready at once.
        feed.started.store(true, Ordering::SeqCst);
        let (tx, chunks) = sync_channel::<(Arc<[f32]>, Time)>(AUDIO_QUEUE);
        generators.push(
            Generator::spawn("src-media-audio", {
                let (platform, timeline, playlist, feed) = (
                    platform.clone(),
                    timeline.clone(),
                    playlist.clone(),
                    feed.clone(),
                );
                move |stop| {
                    platform.audio_thread();
                    let failed = |err: anyhow::Error| {
                        feed.stopped.lock().get_or_insert(format!("{err:#}"));
                    };
                    playlist.run(
                        &platform,
                        &timeline,
                        MediaPart::Audio,
                        stop,
                        &failed,
                        |reader, base, on| {
                            let mut resampler = Resampler::new(2, speed);
                            while !stop.load(Ordering::SeqCst) && on() {
                                let Some((samples, at)) = reader.next_audio()? else {
                                    break;
                                };
                                if stop.load(Ordering::SeqCst) || !on() {
                                    return Ok(false);
                                }
                                let (samples, pts) = resampler.process(samples, base, at);
                                // A decoder buffer can span most of the mixer's 200 ms
                                // delay, or exceed it at slow speeds. Release the played
                                // samples every 10 ms, including the final partial block.
                                for (i, chunk) in
                                    samples.chunks(2 * AUDIO_CHUNK as usize).enumerate()
                                {
                                    let first = i as u64 * AUDIO_CHUNK;
                                    let end = first + (chunk.len() / 2) as u64;
                                    let until = pts.add_ticks(end, SAMPLE_RATE);
                                    if !sleep_until_on(
                                        &platform, &mut clock, &timeline, until, stop, on,
                                    ) {
                                        return Ok(false);
                                    }
                                    let at = pts.add_ticks(first, SAMPLE_RATE);
                                    if let Err(TrySendError::Full(_)) =
                                        tx.try_send((chunk.into(), at))
                                    {
                                        feed.dropped.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                            Ok(!stop.load(Ordering::SeqCst) && on())
                        },
                    );
                }
            })
            .wake_timeline(timeline),
        );
        Some(Audio {
            feed,
            chunks,
            channels: 2,
        })
    };

    Ok(Opened {
        video,
        audio,
        warning: None,
        _running: Running::Generators {
            _generators: generators,
        },
    })
}

pub(crate) struct Stinger<P: Platform> {
    pub(crate) opened: Opened<P>,
    pub(crate) duration: Duration,
    pub(crate) audio: bool,
}

/// Cue the picture and optional sound of a non-looping transition.
pub(crate) fn stinger<P: Platform>(
    platform: &P,
    setup: &Setup,
    id: &str,
    file: &str,
    timeline: &Arc<Timeline>,
    sound: &Arc<crate::record::Lock<StingerAudio>>,
) -> Result<Stinger<P>> {
    let kind = SourceKind::Media(MediaSource {
        files: vec![file.to_string()],
        repeat: false,
        speed: 1.0,
        restart_on_activate: true,
    });
    let permission = platform.source_permission(&kind);
    let timeout = platform.source_open_timeout(&kind);
    let (platform, setup, id, file, timeline) = (
        platform.clone(),
        setup.clone(),
        id.to_string(),
        file.to_string(),
        timeline.clone(),
    );
    let help = OpenHelp {
        what: format!("the stinger video {file:?}"),
        permission,
        device: false,
    };
    let sound = sound.clone();
    bounded_open(
        format!("stinger {id:?} {file:?}"),
        help,
        timeout,
        move || stinger_native(&platform, &setup, &id, &file, &timeline, sound),
    )
}

fn stinger_native<P: Platform>(
    platform: &P,
    setup: &Setup,
    id: &str,
    file: &str,
    timeline: &Arc<Timeline>,
    sound: Arc<crate::record::Lock<StingerAudio>>,
) -> Result<Stinger<P>> {
    let info = platform.media_info(&expand_home(file))?;
    if info.video.is_none() {
        bail!("{file} has no video");
    }
    let settings = MediaSource {
        files: vec![file.to_string()],
        repeat: false,
        speed: 1.0,
        restart_on_activate: true,
    };
    let opened = media(
        platform,
        id,
        &settings,
        setup,
        timeline,
        Some((info, sound)),
    )?;
    Ok(Stinger {
        opened,
        duration: info.duration,
        audio: info.audio,
    })
}

/// A media source's files and how they play.
#[derive(Clone)]
struct Playlist {
    /// The source's id, to know when it is on air.
    id: String,
    files: Vec<(std::path::PathBuf, MediaInfo)>,
    speed: f64,
    repeat: bool,
    /// Play from the start each time it comes on air, and only then.
    restart: bool,
    stinger: Option<Arc<crate::record::Lock<StingerAudio>>>,
    /// When this source instance opened, so reopening while already on air
    /// starts from now in A/V sync instead of replaying past time.
    opened_at: Time,
    /// The canvas's frame rate: playback starts on its frame grid.
    fps: u32,
}

impl Playlist {
    fn step_for(&self, duration: Duration) -> Duration {
        if self.speed == 1.0 {
            duration
        } else {
            Duration::try_from_secs_f64(duration.as_secs_f64() / self.speed)
                .unwrap_or(Duration::ZERO)
        }
    }

    fn min_pass(&self) -> Duration {
        Duration::from_secs(1) / self.fps.max(1)
    }

    /// Whether one full pass advances the timeline by at least one frame so a
    /// looping playlist cannot spin on zero-duration or sub-frame media.
    fn can_repeat(&self) -> bool {
        if !self.repeat {
            return false;
        }
        let total = self.files.iter().fold(Duration::ZERO, |acc, (_, info)| {
            acc.saturating_add(self.step_for(info.duration))
        });
        !total.is_zero() && total >= self.min_pass()
    }

    /// Where to play from for a start at `since`. A file that was only just
    /// opening then plays from it. One that opened later (a source that came
    /// back, or was added on air) plays from the next frame after it opened.
    fn starts(&self, since: Time) -> Time {
        if self.opened_at <= since + Duration::from_secs(1) {
            return since;
        }
        let ticks = self.opened_at.ticks_since(since, self.fps).max(0) as u64;
        since.add_ticks(ticks + 1, self.fps)
    }

    /// Play `part` on the timeline: from its start, or (restarting on
    /// activation) from each moment it comes on air until it goes off air.
    /// Restarting, the first file waits opened with its first sample read,
    /// so a play starts at once. A file that can't be read (it was deleted,
    /// say) ends that play and is passed to `failed`.
    fn run<P: Platform>(
        &self,
        platform: &P,
        timeline: &Timeline,
        part: MediaPart,
        stop: &AtomicBool,
        failed: &dyn Fn(anyhow::Error),
        mut read: impl FnMut(&mut Cued<P::Media>, Time, &dyn Fn() -> bool) -> Result<bool>,
    ) {
        let Some(start) = timeline.wait(stop) else {
            return;
        };
        if !self.restart {
            let start = self.starts(start);
            let played = self.play(platform, start, part, stop, None, |reader, base| {
                read(reader, base, &|| true)
            });
            if let Err(err) = played {
                failed(err);
            }
            return;
        }
        const CUE_RETRY_MIN: Duration = Duration::from_millis(250);
        const CUE_RETRY_MAX: Duration = Duration::from_secs(5);
        let can_cue = self.files.first().is_some_and(|(_, info)| match part {
            MediaPart::Video => info.video.is_some(),
            MediaPart::Audio => info.audio,
        });
        let mut played = None;
        let mut cued = None;
        let mut cue_retry_at: Option<Instant> = None;
        let mut cue_backoff = CUE_RETRY_MIN;
        let activation = || {
            // Stinger pictures are cued a frame early (and shared across
            // canvases). Sound starts at the switch itself, just as the
            // compositor maps the first picture to the switch time.
            if part == MediaPart::Audio
                && let Some(sound) = &self.stinger
            {
                return sound.lock().since(&self.id);
            }
            timeline.on_air_since(&self.id)
        };
        while !stop.load(Ordering::SeqCst) {
            if can_cue && cued.is_none() && cue_retry_at.is_none_or(|at| Instant::now() >= at) {
                cued = self.cue(platform, part);
                if cued.is_some() {
                    cue_retry_at = None;
                    cue_backoff = CUE_RETRY_MIN;
                } else {
                    cue_retry_at = Some(Instant::now() + cue_backoff);
                    cue_backoff = (cue_backoff * 2).min(CUE_RETRY_MAX);
                }
            }
            // Read `air_seq` before `activation()` so a concurrent change
            // cannot be missed before entering the condvar wait.
            let seq = timeline.air_seq();
            let since = activation();
            if since.is_none() || since == played {
                match cue_retry_at {
                    Some(at) => {
                        let wait = at.saturating_duration_since(Instant::now());
                        timeline.wait_air_change(seq, wait, stop);
                    }
                    None => timeline.wait_air(seq, stop),
                }
                continue;
            }
            played = since;
            let since = since.expect("checked");
            let on = || activation() == Some(since);
            let play_start = if self.stinger.is_some() {
                since
            } else {
                self.starts(since)
            };
            let outcome = self.play(
                platform,
                play_start,
                part,
                stop,
                cued.take(),
                |reader, base| read(reader, base, &on),
            );
            // The next time it comes on air it tries again.
            match outcome {
                Ok(()) => {
                    cue_retry_at = None;
                    cue_backoff = CUE_RETRY_MIN;
                }
                Err(err) => {
                    cue_retry_at = Some(Instant::now() + cue_backoff);
                    cue_backoff = (cue_backoff * 2).min(CUE_RETRY_MAX);
                    failed(err);
                }
            }
        }
    }

    fn has_part(&self, index: usize, part: MediaPart) -> bool {
        let Some((_, info)) = self.files.get(index) else {
            return false;
        };
        match part {
            MediaPart::Video => info.video.is_some(),
            MediaPart::Audio => info.audio,
        }
    }

    /// The next file with `part` in this playlist and how long after this
    /// file's start it begins, including any files skipped on the way and
    /// wrapping to the first when the playlist loops. `None` when this is
    /// the last file with `part` and the playlist does not loop.
    fn next_part_offset(&self, index: usize, part: MediaPart) -> Option<(usize, Duration)> {
        let mut at = index;
        let mut offset = Duration::ZERO;
        for _ in 0..self.files.len() {
            let (_, info) = self.files.get(at)?;
            offset = offset.saturating_add(self.step_for(info.duration));
            at += 1;
            if at == self.files.len() {
                if !self.can_repeat() {
                    return None;
                }
                at = 0;
            }
            if self.has_part(at, part) {
                return Some((at, offset));
            }
        }
        None
    }

    /// The first file's `part` opened and its first sample read, if it
    /// has that part.
    fn cue<P: Platform>(&self, platform: &P, part: MediaPart) -> Option<Cued<P::Media>> {
        let (file, info) = self.files.first()?;
        let has = match part {
            MediaPart::Video => info.video.is_some(),
            MediaPart::Audio => info.audio,
        };
        if !has {
            return None;
        }
        Self::open_at(platform, file, part).ok()
    }

    /// Open `file`'s `part` and read its first sample so it is ready to
    /// yield when playback reaches it.
    fn open_at<P: Platform>(
        platform: &P,
        file: &std::path::Path,
        part: MediaPart,
    ) -> Result<Cued<P::Media>> {
        let mut cued = Cued {
            reader: platform.open_media(file, part)?,
            video: None,
            audio: None,
            yielded: 0,
        };
        match part {
            MediaPart::Video => cued.video = cued.reader.next_video()?,
            MediaPart::Audio => cued.audio = cued.reader.next_audio()?,
        }
        Ok(cued)
    }

    /// Open each file's `part` in turn on the timeline from `start` (the
    /// first file `cued` if given), and let `read` play it from its start
    /// time; `read` returns false to stop. Files without that part only
    /// take up their time. A looping file opens its next pass while the
    /// current one is still playing, so decoder startup does not hold the
    /// last picture or skip the first frames at the wrap. An error if a
    /// file can't be opened or read.
    fn play<P: Platform>(
        &self,
        platform: &P,
        start: Time,
        part: MediaPart,
        stop: &AtomicBool,
        mut cued: Option<Cued<P::Media>>,
        mut read: impl FnMut(&mut Cued<P::Media>, Time) -> Result<bool>,
    ) -> Result<()> {
        let min_pass = self.min_pass();
        let mut base = start;
        let mut prefetcher: Option<Prefetcher<P::Media>> = None;
        let mut prefetch: Option<PendingPrefetch<P::Media>> = None;
        loop {
            let pass_start = base;
            let mut pass_yielded = 0u64;
            for (index, (file, info)) in self.files.iter().enumerate() {
                if stop.load(Ordering::SeqCst) {
                    return Ok(());
                }
                if self.has_part(index, part) {
                    let mut reader = match cued.take() {
                        Some(cued) => cued,
                        None => match prefetch.take() {
                            Some(ready) if ready.target == index => match ready.take()? {
                                Some(cued) => cued,
                                None => Self::open_at(platform, file, part)?,
                            },
                            Some(ready) => {
                                drop(ready);
                                Self::open_at(platform, file, part)?
                            }
                            None => Self::open_at(platform, file, part)?,
                        },
                    };
                    // Start the next file's reader while this one has time left
                    // to play, so its first sample is ready at the handoff.
                    if let Some((next_index, offset)) = self.next_part_offset(index, part) {
                        let target_ns = i128::from(base.as_nanos()) + offset.as_nanos() as i128;
                        // Playback stops before a file starting past Time::MAX, so
                        // there is nothing to prefetch, and this also bounds the
                        // delay below.
                        if target_ns <= i128::from(i64::MAX) {
                            let lead = MEDIA_PREFETCH_LEAD.min(offset / 2);
                            let now_ns = i128::from(platform.now().as_nanos());
                            let delay_ns = (target_ns - now_ns - lead.as_nanos() as i128)
                                .clamp(0, i128::from(u64::MAX));
                            let delay = Duration::from_nanos(delay_ns as u64);
                            let next_file = self.files[next_index].0.clone();
                            let platform = platform.clone();
                            if prefetcher.is_none() {
                                prefetcher = Prefetcher::spawn();
                            }
                            if let Some(worker) = prefetcher.as_ref() {
                                prefetch = Some(worker.start(next_index, delay, move || {
                                    Self::open_at(&platform, &next_file, part)
                                }));
                            }
                        }
                    }
                    let read_result = read(&mut reader, base);
                    if read_result.is_ok() {
                        pass_yielded = pass_yielded.saturating_add(reader.yielded);
                    }
                    retire_reader(prefetcher.as_ref().and_then(|w| w.retire.as_ref()), reader);
                    if !read_result? {
                        return Ok(());
                    }
                }
                let step = self.step_for(info.duration);
                if step.as_nanos() > i64::MAX as u128 {
                    return Ok(());
                }
                let next_ns = i128::from(base.as_nanos()) + step.as_nanos() as i128;
                if next_ns > i128::from(i64::MAX) {
                    return Ok(());
                }
                base = Time::from_nanos(next_ns as i64);
                if stop.load(Ordering::SeqCst) {
                    return Ok(());
                }
            }
            if !self.repeat
                || pass_yielded == 0
                || base <= pass_start
                || base.saturating_since(pass_start) < min_pass
            {
                return Ok(());
            }
        }
    }
}

enum PrefetchWake {
    Now,
    Cancel,
}

/// Opens one prefetched reader (normally on the prefetch worker thread) and
/// delivers its primed first sample to the playlist.
type PrefetchOpen<M> = Box<dyn FnOnce() -> Result<Cued<M>> + Send + 'static>;

struct PrefetchJob<M: MediaReader> {
    delay: Duration,
    wake: Receiver<PrefetchWake>,
    reply: mpsc::Sender<Result<Cued<M>>>,
    open: PrefetchOpen<M>,
}

/// One long-lived worker per playback, so decoder helpers it starts keep the
/// same parent thread while a prefetched reader is handed to the generator
/// and used (Linux helpers set a thread-scoped parent-death signal). One
/// queued job at a time bounds the worker's memory and work; if the thread
/// cannot be started or queued, playback opens files directly as before.
struct Prefetcher<M: MediaReader> {
    jobs: Option<mpsc::SyncSender<PrefetchJob<M>>>,
    /// Readers are killed and reaped off the playback thread: a helper's
    /// teardown can take longer than the gap between a file's last frame and
    /// the next pass's first presentation.
    retire: Option<mpsc::SyncSender<Cued<M>>>,
}

impl<M: MediaReader + 'static> Prefetcher<M>
where
    M::Frame: Send,
{
    fn spawn() -> Option<Self> {
        let (jobs, queue) = mpsc::sync_channel::<PrefetchJob<M>>(1);
        thread::Builder::new()
            .name("media-prefetch".into())
            .spawn(move || {
                while let Ok(job) = queue.recv() {
                    let ready = if job.delay.is_zero() {
                        !matches!(
                            job.wake.try_recv(),
                            Ok(PrefetchWake::Cancel) | Err(mpsc::TryRecvError::Disconnected)
                        )
                    } else {
                        match job.wake.recv_timeout(job.delay) {
                            Ok(PrefetchWake::Now) => true,
                            Ok(PrefetchWake::Cancel) | Err(RecvTimeoutError::Disconnected) => false,
                            Err(RecvTimeoutError::Timeout) => {
                                !matches!(job.wake.try_recv(), Ok(PrefetchWake::Cancel))
                            }
                        }
                    };
                    if !ready {
                        continue;
                    }
                    let result = (job.open)();
                    let _ = job.reply.send(result);
                }
            })
            .ok()?;
        let (retire, retired) = mpsc::sync_channel::<Cued<M>>(2);
        let retire = thread::Builder::new()
            .name("media-retire".into())
            .spawn(move || {
                while let Ok(reader) = retired.recv() {
                    drop(reader);
                }
            })
            .ok()
            .map(|_handle| retire);
        Some(Self {
            jobs: Some(jobs),
            retire,
        })
    }

    fn start<F>(&self, target: usize, delay: Duration, open: F) -> PendingPrefetch<M>
    where
        F: FnOnce() -> Result<Cued<M>> + Send + 'static,
    {
        let (wake, waking) = mpsc::channel();
        let (reply, result) = mpsc::channel();
        let job = PrefetchJob {
            delay,
            wake: waking,
            reply,
            open: Box::new(open),
        };
        if let Some(jobs) = &self.jobs {
            let _ = jobs.try_send(job);
        } else {
            drop(job);
        }
        PendingPrefetch {
            target,
            wake: Some(wake),
            reply: result,
            retire: self.retire.clone(),
        }
    }
}

/// Hand a used or prefetched reader to the retire thread. If that thread is
/// absent or its small queue is full, drop it here rather than leaking it.
fn retire_reader<M: MediaReader>(retire: Option<&mpsc::SyncSender<Cued<M>>>, reader: Cued<M>) {
    let Some(retire) = retire else {
        drop(reader);
        return;
    };
    match retire.try_send(reader) {
        Ok(()) => {}
        Err(TrySendError::Full(reader)) => drop(reader),
        Err(TrySendError::Disconnected(reader)) => drop(reader),
    }
}

impl<M: MediaReader> Drop for Prefetcher<M> {
    fn drop(&mut self) {
        // Close the queues so the workers exit once no job is being opened
        // or reader retired. Work already in progress is detached so stopping
        // the source does not wait for it.
        self.jobs.take();
        self.retire.take();
    }
}

/// A requested prefetch not yet taken by the playlist.
struct PendingPrefetch<M: MediaReader> {
    target: usize,
    wake: Option<mpsc::Sender<PrefetchWake>>,
    reply: Receiver<Result<Cued<M>>>,
    retire: Option<mpsc::SyncSender<Cued<M>>>,
}

impl<M: MediaReader> PendingPrefetch<M> {
    fn take(mut self) -> Result<Option<Cued<M>>> {
        if let Some(wake) = self.wake.take() {
            let _ = wake.send(PrefetchWake::Now);
        }
        match self.reply.recv() {
            Ok(result) => result.map(Some),
            Err(_) => Ok(None),
        }
    }
}

impl<M: MediaReader> Drop for PendingPrefetch<M> {
    fn drop(&mut self) {
        if let Some(wake) = self.wake.take() {
            let _ = wake.send(PrefetchWake::Cancel);
        }
        // A worker that already opened this reader sent it into the reply
        // channel; retire it off the playback thread too. If the worker is
        // still opening, its next send fails and drops the reader there.
        while let Ok(Ok(cued)) = self.reply.try_recv() {
            retire_reader(self.retire.as_ref(), cued);
        }
    }
}

/// A media reader whose first sample may have been read ahead.
struct Cued<M: MediaReader> {
    reader: M,
    video: Option<(M::Frame, Duration)>,
    audio: Option<(Vec<f32>, Duration)>,
    yielded: u64,
}

impl<M: MediaReader> Cued<M> {
    fn next_video(&mut self) -> Result<Option<(M::Frame, Duration)>> {
        let next = match self.video.take() {
            Some(frame) => Some(frame),
            None => self.reader.next_video()?,
        };
        if next.is_some() {
            self.yielded = self.yielded.saturating_add(1);
        }
        Ok(next)
    }

    fn next_audio(&mut self) -> Result<Option<(Vec<f32>, Duration)>> {
        let next = match self.audio.take() {
            Some(samples) => Some(samples),
            None => self.reader.next_audio()?,
        };
        if next
            .as_ref()
            .is_some_and(|(samples, _)| !samples.is_empty())
        {
            self.yielded = self.yielded.saturating_add(1);
        }
        Ok(next)
    }
}

/// Linear resampler carrying fractional phase and the previous chunk's last
/// frame across contiguous buffers so non-1x playback does not drop sub-frame
/// remainders. Resets on PTS discontinuities; passes `1.0x` through by value.
struct Resampler {
    channels: usize,
    speed: f64,
    tail: Vec<f32>,
    in_origin: Option<Duration>,
    in_frames: u64,
    out_origin: Duration,
    emitted: u64,
}

impl Resampler {
    fn new(channels: usize, speed: f64) -> Self {
        Self {
            channels,
            speed,
            tail: Vec::new(),
            in_origin: None,
            in_frames: 0,
            out_origin: Duration::ZERO,
            emitted: 0,
        }
    }

    fn process(&mut self, samples: Vec<f32>, base: Time, at: Duration) -> (Vec<f32>, Time) {
        const JUMP: Duration = Duration::from_millis(5);
        if self.speed == 1.0 || !self.speed.is_finite() || self.speed <= 0.0 {
            return (samples, base + at);
        }
        let ch = self.channels;
        let frames = samples.len() / ch;
        if frames == 0 {
            return (Vec::new(), base + at.div_f64(self.speed));
        }
        let expected = self.in_origin.map(|origin| {
            let ns = (u128::from(self.in_frames) * 1_000_000_000 / u128::from(SAMPLE_RATE))
                .min(u128::from(u64::MAX)) as u64;
            origin.saturating_add(Duration::from_nanos(ns))
        });
        if expected.is_none_or(|exp| exp.abs_diff(at) > JUMP) {
            self.tail.clear();
            self.in_origin = Some(at);
            self.in_frames = 0;
            self.out_origin = at.div_f64(self.speed);
            self.emitted = 0;
        }
        let pts = (base + self.out_origin).add_ticks(self.emitted, SAMPLE_RATE);
        let cap = ((frames as f64 / self.speed).ceil() as usize + 1) * ch;
        let mut out = Vec::with_capacity(cap);
        let last_index = (frames - 1) as f64;
        loop {
            let pos = self.emitted as f64 * self.speed - self.in_frames as f64;
            if pos > last_index {
                break;
            }
            if pos < 0.0 && self.tail.len() == ch {
                let t = (pos + 1.0).clamp(0.0, 1.0) as f32;
                for (&a, &b) in self.tail.iter().zip(&samples[..ch]) {
                    out.push(a + (b - a) * t);
                }
            } else {
                let clamped = pos.max(0.0);
                let index = clamped.floor() as usize;
                let t = (clamped - index as f64) as f32;
                let next = (index + 1).min(frames - 1);
                let cur = &samples[index * ch..index * ch + ch];
                let nxt = &samples[next * ch..next * ch + ch];
                for (&a, &b) in cur.iter().zip(nxt) {
                    out.push(a + (b - a) * t);
                }
            }
            self.emitted += 1;
        }
        self.tail.clear();
        self.tail
            .extend_from_slice(&samples[(frames - 1) * ch..frames * ch]);
        self.in_frames += frames as u64;
        (out, pts)
    }
}

fn clear_ahead<F>(ahead: &Lock<VecDeque<(F, Time)>>) {
    let dropped = std::mem::take(&mut *ahead.lock());
    drop(dropped);
}

/// The first frame of an image file, with any scaling warning.
fn first_picture(path: &std::path::Path) -> Result<(Picture, Option<String>)> {
    let mut loaded = picture::load(path, None)?;
    Ok((loaded.frames.remove(0).0, loaded.warning))
}

/// Sleep until `at` on the host clock, in steps so `stop` is noticed.
/// Returns false if stopped.
fn sleep_until<P: Platform>(
    platform: &P,
    clock: &mut crate::pacing::MediaClock,
    at: Time,
    stop: &AtomicBool,
) -> bool {
    loop {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        let now = platform.now();
        if now >= at {
            return true;
        }
        clock.sleep_until(platform, at.min(now + Duration::from_millis(20)));
    }
}

/// Like [`sleep_until`], also aborting when `on()` turns false. Long waits
/// sleep on `timeline`'s condvar so deactivation or stop wakes immediately,
/// leaving the final lead-in to the media clock against timer coalescing.
fn sleep_until_on<P: Platform>(
    platform: &P,
    clock: &mut crate::pacing::MediaClock,
    timeline: &Timeline,
    at: Time,
    stop: &AtomicBool,
    on: &dyn Fn() -> bool,
) -> bool {
    const STEP: Duration = Duration::from_millis(20);
    const LEAD: Duration = Duration::from_millis(80);
    loop {
        let seq = timeline.air_seq();
        if stop.load(Ordering::SeqCst) || !on() {
            return false;
        }
        let now = platform.now();
        if now >= at {
            return true;
        }
        let left = at.saturating_since(now);
        if left > LEAD + STEP {
            timeline.wait_air_change(seq, left - LEAD, stop);
        } else {
            clock.sleep_until(platform, at.min(now + STEP));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_protocol::CanvasId;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Action {
        Loaded(bool),
        Refresh,
    }

    #[derive(Default)]
    struct SpyBrowser {
        actions: Lock<Vec<Action>>,
        changed: Condvar,
    }

    impl SpyBrowser {
        fn actions(&self) -> Vec<Action> {
            self.actions.lock().clone()
        }

        fn wait_for_len(&self, want: usize, timeout: Duration) -> Vec<Action> {
            let deadline = Instant::now() + timeout;
            let mut guard = self.actions.lock();
            while guard.len() < want {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                guard = self
                    .changed
                    .wait_timeout(guard, left)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            guard.clone()
        }
    }

    impl BrowserControl for SpyBrowser {
        fn refresh(&self) {
            self.actions.lock().push(Action::Refresh);
            self.changed.notify_all();
        }

        fn set_loaded(&self, loaded: bool) {
            self.actions.lock().push(Action::Loaded(loaded));
            self.changed.notify_all();
        }
    }

    fn started_timeline() -> Arc<Timeline> {
        let timeline = Arc::new(Timeline::default());
        timeline.set_start(Time::from_nanos(0));
        timeline.track_on_air();
        timeline.set_on_air(CanvasId::Main, ["other"], Time::from_nanos(1));
        timeline
    }

    #[test]
    fn uncover_holds_the_whole_scene_until_the_screen_is_current() {
        let screen = FrameSlot {
            screen_running: Some(AtomicBool::new(true)),
            screen_time_confirmed: |frame| *frame != "undated",
            ..FrameSlot::new(started_timeline())
        };
        let card = FrameSlot::new(started_timeline());
        let at = |ms: i64| Time::from_nanos(ms * 1_000_000);
        let cover = crate::cover::Cover::default();
        card.push("still", at(1));
        cover.on(at(10), true);
        screen.push("private", at(20));
        cover.off(at(30));
        let from = cover.until();
        assert!(!card.waiting_for_screen(from, at(31)));
        assert_eq!(card.viewer_frame(Some(at(31)), from).unwrap().0, "still");
        // A window closed just before Off. At one capture per second the
        // slot is still running and still shows it 600 ms later.
        for elapsed in [0, 499, 500, 600, 900, 60_000] {
            let limit = at(30 + elapsed + 16);
            assert_eq!(screen.viewer_frame(Some(limit), from), None, "{elapsed} ms");
            assert_eq!(screen.viewer_frame(None, from), None, "direct camera");
            assert!(screen.waiting_for_screen(from, limit));
        }
        // A capture that really is still can deliver an identical picture.
        screen.push("private", at(60_032));
        assert!(!screen.waiting_for_screen(from, at(60_033)));
        assert_eq!(
            screen.viewer_frame(None, from),
            Some(("private", at(60_032)))
        );
        // A second uncover gets its own wait. Don't switch to a scene
        // with a hole just because a later tick's frame is in the queue.
        cover.on(at(61_000), true);
        screen.push("private", at(61_010));
        cover.off(at(61_100));
        let from = cover.until();
        assert_eq!(screen.newest(), Some("private"), "raw ISO");
        // A response to a previous refresh can arrive after another Off.
        screen.push("late", at(61_030));
        screen.push("undated", at(61_110));
        assert_eq!(
            screen.newest(),
            Some("undated"),
            "ISO keeps estimated times"
        );
        assert!(screen.waiting_for_screen(from, at(61_200)));
        assert_eq!(screen.viewer_frame(None, from), None);
        screen.push("fresh", at(61_120));
        assert!(screen.waiting_for_screen(from, at(61_116)));
        assert_eq!(screen.viewer_frame(Some(at(61_116)), from), None);
        let tick = at(61_120);
        assert!(!screen.waiting_for_screen(from, tick));
        assert_eq!(screen.viewer_frame(Some(tick), from).unwrap().0, "fresh");
        assert_eq!(screen.viewer_frame(None, from).unwrap().0, "fresh");
        // Even on a late draw, wait for the replacement's presentation
        // window. Never draw the private frame behind it.
        let from = at(62_000);
        screen.push("replacement", at(62_520));
        assert!(screen.waiting_for_screen(from, at(62_516)));
        assert_eq!(screen.viewer_frame(Some(at(62_516)), from), None);
        assert_eq!(screen.viewer_frame(None, from).unwrap().0, "replacement");
    }

    #[test]
    fn uncover_never_falls_back_to_a_failed_paused_or_retired_screen() {
        let from = Time::from_nanos(100);
        let tick = from + Duration::from_secs(2);
        for state in ["failed", "paused", "reopening"] {
            let slot = Arc::new(FrameSlot {
                screen_running: Some(AtomicBool::new(true)),
                ..FrameSlot::new(started_timeline())
            });
            let video = Video {
                slot: slot.clone(),
                width: 32,
                height: 32,
                fps: 30,
            };
            slot.push("last", Time::from_nanos(50));
            match state {
                "failed" => {
                    slot.stop("lost capture".into());
                    slot.set_screen_paused(false);
                }
                "paused" => slot.set_screen_paused(true),
                _ => drop(video),
            }
            assert!(slot.waiting_for_screen(from, tick));
            assert_eq!(slot.viewer_frame(Some(tick), from), None, "{state}");
            assert_eq!(slot.viewer_frame(None, from), None, "{state}");
            assert_eq!(slot.newest(), Some("last"), "raw ISO");
        }
    }

    #[test]
    fn browser_stays_active_when_shown_only_in_non_program_consumers() {
        let timeline = started_timeline();
        let spy = Arc::new(SpyBrowser::default());
        let stop = Arc::new(AtomicBool::new(false));
        let grace = Duration::from_millis(40);

        // Shown ONLY in preview (never on main program).
        timeline.set_consumer(ActiveConsumer::Preview(CanvasId::Main), ["web"]);
        let handle = {
            let (timeline, spy, stop) = (timeline.clone(), spy.clone(), stop.clone());
            thread::spawn(move || {
                follow_air_with_grace("web", &timeline, &*spy, true, false, grace, &stop);
            })
        };

        thread::sleep(Duration::from_millis(90));
        assert!(
            spy.actions().is_empty(),
            "preview must keep browser active: {:?}",
            spy.actions()
        );

        // Hand off from preview -> vertical canvas program.
        timeline.set_on_air(CanvasId::Vertical, ["web"], Time::from_nanos(2));
        timeline.clear_consumer(ActiveConsumer::Preview(CanvasId::Main));
        thread::sleep(Duration::from_millis(90));
        assert!(
            spy.actions().is_empty(),
            "vertical canvas must keep browser active: {:?}",
            spy.actions()
        );

        // Hand off from vertical -> multiview / scene projector (SceneFeeds).
        timeline.set_consumer(ActiveConsumer::SceneFeeds(CanvasId::Main), ["web"]);
        timeline.set_on_air(CanvasId::Vertical, std::iter::empty(), Time::from_nanos(3));
        thread::sleep(Duration::from_millis(90));
        assert!(
            spy.actions().is_empty(),
            "scene feeds must keep browser active: {:?}",
            spy.actions()
        );

        // Hand off from scene feeds -> direct source projector lease.
        let now = Instant::now();
        timeline.want_source_until("web", now, now + Duration::from_secs(2));
        timeline.clear_consumer(ActiveConsumer::SceneFeeds(CanvasId::Main));
        thread::sleep(Duration::from_millis(90));
        assert!(
            spy.actions().is_empty(),
            "direct source projector lease must keep browser active: {:?}",
            spy.actions()
        );

        // Hand off -> active ISO-only recording target (not in any scene).
        timeline.set_consumer(ActiveConsumer::IsoRecording, ["web"]);
        let expired = Instant::now();
        timeline.leased_sources.lock().clear();
        assert!(timeline.is_source_active_at("web", expired));
        thread::sleep(Duration::from_millis(90));
        assert!(
            spy.actions().is_empty(),
            "ISO recording must keep browser active: {:?}",
            spy.actions()
        );

        // Hand off -> virtual camera scene target.
        timeline.set_consumer(ActiveConsumer::VirtualCameraScene, ["web"]);
        timeline.clear_consumer(ActiveConsumer::IsoRecording);
        thread::sleep(Duration::from_millis(90));
        assert!(
            spy.actions().is_empty(),
            "virtual camera scene must keep browser active: {:?}",
            spy.actions()
        );

        stop.store(true, Ordering::SeqCst);
        timeline.notify_air();
        handle.join().unwrap();
    }

    #[test]
    fn browser_unloads_after_grace_and_wakes_immediately_when_shown_again() {
        let timeline = started_timeline();
        let spy = Arc::new(SpyBrowser::default());
        let stop = Arc::new(AtomicBool::new(false));
        // Keep a wide margin between the brief flip and grace so shared CI VM
        // scheduling stalls (easily >80 ms) cannot turn a short flip into an unload.
        let grace = Duration::from_millis(400);

        timeline.set_on_air(CanvasId::Main, ["web"], Time::from_nanos(10));
        let handle = {
            let (timeline, spy, stop) = (timeline.clone(), spy.clone(), stop.clone());
            thread::spawn(move || {
                follow_air_with_grace("web", &timeline, &*spy, true, false, grace, &stop);
            })
        };

        // Brief scene flip shorter than grace must not unload.
        timeline.set_on_air(CanvasId::Main, ["other"], Time::from_nanos(20));
        thread::sleep(Duration::from_millis(25));
        timeline.set_on_air(CanvasId::Main, ["web"], Time::from_nanos(30));
        thread::sleep(Duration::from_millis(450));
        assert!(
            spy.actions().is_empty(),
            "brief flip within grace must not unload: {:?}",
            spy.actions()
        );

        // Inactive across ALL consumers longer than grace -> transitions to hidden.
        timeline.set_on_air(CanvasId::Main, ["other"], Time::from_nanos(40));
        let actions = spy.wait_for_len(1, Duration::from_secs(2));
        assert_eq!(actions, vec![Action::Loaded(false)]);

        // Becoming active again (e.g. via preview) wakes immediately.
        let wake_started = Instant::now();
        timeline.set_consumer(ActiveConsumer::Preview(CanvasId::Main), ["web"]);
        let actions = spy.wait_for_len(2, Duration::from_secs(2));
        let wake_latency = wake_started.elapsed();
        assert_eq!(actions, vec![Action::Loaded(false), Action::Loaded(true)]);
        assert!(
            wake_latency < Duration::from_millis(500),
            "expected immediate wake, took {wake_latency:?}"
        );

        stop.store(true, Ordering::SeqCst);
        timeline.notify_air();
        handle.join().unwrap();
    }

    #[test]
    fn browser_without_shutdown_preserves_loaded_state_while_hidden() {
        let timeline = started_timeline();
        let spy = Arc::new(SpyBrowser::default());
        let stop = Arc::new(AtomicBool::new(false));
        let grace = Duration::from_millis(30);

        let handle = {
            let (timeline, spy, stop) = (timeline.clone(), spy.clone(), stop.clone());
            thread::spawn(move || {
                follow_air_with_grace("web", &timeline, &*spy, false, true, grace, &stop);
            })
        };

        // Hidden for well beyond grace: must never call set_loaded(false).
        thread::sleep(Duration::from_millis(100));
        assert!(spy.actions().is_empty());

        // Returning to program with refresh_when_shown triggers refresh only.
        timeline.set_on_air(CanvasId::Main, ["web"], Time::from_nanos(50));
        let actions = spy.wait_for_len(1, Duration::from_secs(1));
        assert_eq!(actions, vec![Action::Refresh]);

        stop.store(true, Ordering::SeqCst);
        timeline.notify_air();
        handle.join().unwrap();
    }

    #[test]
    fn slot_rejects_stale_before_counting_recovers_poison_and_drops_unlocked() {
        let timeline = started_timeline();
        let cover = Arc::new(crate::cover::Cover::default());
        let slot = Arc::new(FrameSlot::program(timeline.clone(), &cover));
        let t1 = Time::from_nanos(1_000_000);
        let t2 = Time::from_nanos(2_000_000);
        slot.push_program(1u32, t1, 0);
        assert_eq!(slot.captured.load(Ordering::Relaxed), 1);
        assert_eq!(slot.peek_until_timed(t1), Some((1, t1)));
        assert_eq!(slot.peek_between(t1, t2), Some((1, t1)));
        // Stale generation is rejected without bumping counters, and `peek_*` hides old frames.
        cover.on(t2, false);
        assert_eq!(slot.peek_until_timed(t2), None);
        assert_eq!(slot.peek_between(t1, t2), None);
        slot.push_program(2u32, t2, 0);
        assert_eq!(slot.captured.load(Ordering::Relaxed), 1);
        assert_eq!(slot.delivered(), 1);
        // Program slot records the session cover on the timeline.
        assert!(timeline.cover.get().is_some());

        // Evicted and cleared frames drop without holding `on_air`, `ahead` or `frames`.
        type WeakSlot = std::sync::Weak<FrameSlot<DropCheck>>;
        #[derive(Clone)]
        struct DropCheck(Arc<OnceLock<WeakSlot>>, Arc<AtomicBool>);
        impl Drop for DropCheck {
            fn drop(&mut self) {
                if let Some(slot) = self.0.get().and_then(std::sync::Weak::upgrade) {
                    let free = slot.frames.try_lock().is_ok()
                        && slot.ahead.as_ref().is_none_or(|a| a.0.try_lock().is_ok())
                        && slot.timeline.on_air.0.try_lock().is_ok();
                    if !free {
                        self.1.store(true, Ordering::SeqCst);
                    }
                }
            }
        }
        let locked_on_drop = Arc::new(AtomicBool::new(false));
        let holder = Arc::new(OnceLock::new());
        let mut raw = FrameSlot::with_capacity(started_timeline(), 1);
        raw.ahead = Some(Lock::new(VecDeque::new()));
        let check_slot = Arc::new(raw);
        let _ = holder.set(Arc::downgrade(&check_slot));
        let mk = || DropCheck(holder.clone(), locked_on_drop.clone());
        check_slot.push(mk(), t1);
        check_slot.push(mk(), t2);
        check_slot
            .ahead
            .as_ref()
            .unwrap()
            .lock()
            .push_back((mk(), t2));
        assert!(check_slot.promote_ahead());
        check_slot.clear_if_inactive("unused");
        assert!(!locked_on_drop.load(Ordering::SeqCst));

        // Poisoned `frames` does not keep `waiting_for_screen` stuck forever.
        let screen = FrameSlot {
            screen_running: Some(AtomicBool::new(true)),
            ..FrameSlot::new(started_timeline())
        };
        screen.push("fresh", t2);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = screen.frames.lock().unwrap();
            panic!("poison");
        }));
        assert!(!screen.waiting_for_screen(t1, t2));

        // Two arrivals within <1 ms report 0.0 instead of infinity.
        let now = Instant::now();
        {
            let mut arrivals = screen.arrivals.lock();
            arrivals.clear();
            arrivals.push_back(now);
            arrivals.push_back(now);
        }
        assert_eq!(screen.received_fps(), 0.0);
    }

    #[test]
    fn pattern_bounds_current_tick_audio_drops_and_resampler_continuity() {
        let ok = TestPatternSource {
            width: 320,
            height: 180,
            fps: 60,
        };
        assert!(validate_test_pattern("bars", &ok).is_ok());
        for (width, height, fps) in [
            (0, 180, 60),
            (321, 180, 60),
            (8194, 180, 60),
            (u32::MAX, 2, 60),
            (320, 180, 0),
            (320, 180, 241),
        ] {
            let bad = TestPatternSource { width, height, fps };
            assert!(validate_test_pattern("bars", &bad).is_err(), "{bad:?}");
        }

        let start = Time::from_nanos(1_000_000_000);
        assert_eq!(current_tick(start, Time::from_nanos(0), 60), 0);
        assert_eq!(
            current_tick(start, start + Duration::from_millis(6), 100),
            0
        );
        assert_eq!(
            current_tick(start, start + Duration::from_secs(7200), 100),
            720_000
        );

        let (feed, sink, _rx) = audio_feed("mic");
        for _ in 0..AUDIO_QUEUE + 3 {
            (sink.samples)(&[0.0, 0.0], start);
        }
        assert!(feed.started.load(Ordering::SeqCst));
        assert_eq!(feed.dropped.load(Ordering::Relaxed), 3);

        // 3 * 1024 stereo frames at 1.5x yield exactly 2048 frames with linear
        // interpolation across chunk boundaries, and reset on a PTS jump.
        let mut r = Resampler::new(2, 1.5);
        let mut total = 0usize;
        let mut out_all = Vec::new();
        for c in 0..3u64 {
            let mut chunk = Vec::with_capacity(1024 * 2);
            for i in 0..1024u64 {
                let v = (c * 1024 + i) as f32;
                chunk.extend([v, v]);
            }
            let at = Duration::from_nanos(c * 1024 * 1_000_000_000 / u64::from(SAMPLE_RATE));
            let (out, pts) = r.process(chunk, start, at);
            assert_eq!(pts, start.add_ticks(total as u64, SAMPLE_RATE));
            total += out.len() / 2;
            out_all.extend(out.iter().step_by(2).copied());
        }
        assert_eq!(total, 2048);
        assert!((out_all[1365] - 2047.5).abs() < 1e-3, "{}", out_all[1365]);
        let (jumped, pts) = r.process(vec![10.0, 10.0, 20.0, 20.0], start, Duration::from_secs(3));
        assert_eq!(pts, start + Duration::from_secs(2));
        assert_eq!(jumped, [10.0, 10.0]);

        // 1.0x returns the input buffer without cloning.
        let mut unity = Resampler::new(2, 1.0);
        let buf = vec![1.0, 2.0, 3.0, 4.0];
        let ptr = buf.as_ptr();
        let (same, pts) = unity.process(buf, start, Duration::from_millis(10));
        assert_eq!(same.as_ptr(), ptr);
        assert_eq!(pts, start + Duration::from_millis(10));

        // Dropping a Generator runs `on_stop` and wakes a blocked `wait_air`.
        let tl = started_timeline();
        let tl_run = tl.clone();
        let worker = Generator::spawn("src-test-wake", move |stop| {
            let seq = tl_run.air_seq();
            tl_run.wait_air(seq, stop);
        })
        .wake_timeline(&tl);
        let began = Instant::now();
        drop(worker);
        assert!(began.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn playlist_can_repeat_rejects_zero_and_subframe_durations() {
        let make = |duration: Duration, speed: f64, repeat: bool, fps: u32| Playlist {
            id: "clip".into(),
            files: vec![(
                "clip.webm".into(),
                MediaInfo {
                    video: Some((64, 64)),
                    audio: false,
                    duration,
                },
            )],
            speed,
            repeat,
            restart: false,
            stinger: None,
            opened_at: Time::from_nanos(0),
            fps,
        };
        assert!(!make(Duration::ZERO, 1.0, true, 60).can_repeat());
        assert!(!make(Duration::from_millis(5), 1.0, true, 60).can_repeat());
        assert!(!make(Duration::from_millis(20), 4.0, true, 60).can_repeat());
        assert!(!make(Duration::from_secs(1), 0.0, true, 60).can_repeat());
        assert!(!make(Duration::from_secs(1), 1.0, false, 60).can_repeat());
        assert!(make(Duration::from_millis(20), 1.0, true, 60).can_repeat());
        assert!(make(Duration::from_secs(1), 1.0, true, 60).can_repeat());
    }
    #[test]
    fn playlist_next_part_offset_counts_skipped_files_and_wrap() {
        let info = |video: bool, audio: bool, duration| MediaInfo {
            video: video.then_some((64, 64)),
            audio,
            duration,
        };
        let make = |repeat| Playlist {
            id: "mix".into(),
            files: vec![
                (
                    "picture.mp4".into(),
                    info(true, false, Duration::from_secs(1)),
                ),
                (
                    "music.wav".into(),
                    info(false, true, Duration::from_secs(10)),
                ),
                (
                    "other.mp4".into(),
                    info(true, false, Duration::from_secs(2)),
                ),
            ],
            speed: 1.0,
            repeat,
            restart: false,
            stinger: None,
            opened_at: Time::from_nanos(0),
            fps: 30,
        };
        let looping = make(true);
        assert_eq!(
            looping.next_part_offset(0, MediaPart::Video),
            Some((2, Duration::from_secs(11)))
        );
        assert_eq!(
            looping.next_part_offset(0, MediaPart::Audio),
            Some((1, Duration::from_secs(1)))
        );
        assert_eq!(
            looping.next_part_offset(1, MediaPart::Audio),
            Some((1, Duration::from_secs(13)))
        );
        assert_eq!(
            looping.next_part_offset(1, MediaPart::Video),
            Some((2, Duration::from_secs(10)))
        );
        assert_eq!(
            looping.next_part_offset(2, MediaPart::Video),
            Some((0, Duration::from_secs(2)))
        );
        assert_eq!(
            looping.next_part_offset(2, MediaPart::Audio),
            Some((1, Duration::from_secs(3)))
        );
        let once = make(false);
        assert_eq!(
            once.next_part_offset(0, MediaPart::Video),
            Some((2, Duration::from_secs(11)))
        );
        assert_eq!(
            once.next_part_offset(0, MediaPart::Audio),
            Some((1, Duration::from_secs(1)))
        );
        assert_eq!(once.next_part_offset(2, MediaPart::Video), None);
        assert_eq!(once.next_part_offset(2, MediaPart::Audio), None);
    }

    #[test]
    fn media_prefetch_opens_after_its_delay_and_cancels_when_dropped() {
        struct Fake(u32);
        impl MediaReader for Fake {
            type Frame = u32;
            fn next_video(&mut self) -> Result<Option<(u32, Duration)>> {
                Ok(Some((self.0, Duration::ZERO)))
            }
            fn next_audio(&mut self) -> Result<Option<(Vec<f32>, Duration)>> {
                Ok(Some((vec![0.0, 0.0], Duration::ZERO)))
            }
        }
        let worker = Prefetcher::<Fake>::spawn().expect("prefetch worker");
        let opens = Arc::new(AtomicU64::new(0));
        let count = opens.clone();
        let waiting = worker.start(3, Duration::from_secs(30), move || {
            let n = count.fetch_add(1, Ordering::SeqCst);
            Ok(Cued {
                reader: Fake(n as u32),
                video: None,
                audio: None,
                yielded: 0,
            })
        });
        assert_eq!(opens.load(Ordering::SeqCst), 0);
        let mut cued = waiting.take().unwrap().expect("prefetch woke and opened");
        assert_eq!(cued.next_video().unwrap().unwrap().0, 0);
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        let delayed = Arc::new(AtomicU64::new(0));
        let count = delayed.clone();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let began = Instant::now();
        let waiting = worker.start(2, Duration::from_millis(150), move || {
            count.fetch_add(1, Ordering::SeqCst);
            let _ = started_tx.send(());
            Ok(Cued {
                reader: Fake(2),
                video: None,
                audio: None,
                yielded: 0,
            })
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("delayed prefetch opens after its delay");
        assert!(began.elapsed() >= Duration::from_millis(100));
        assert_eq!(delayed.load(Ordering::SeqCst), 1);
        let _ = waiting.take().unwrap().unwrap();

        let cancelled = Arc::new(AtomicU64::new(0));
        let count = cancelled.clone();
        let (dropped_tx, dropped_rx) = mpsc::channel::<()>();
        let waiting = worker.start(0, Duration::from_secs(30), move || {
            count.fetch_add(1, Ordering::SeqCst);
            drop(dropped_tx);
            Ok(Cued {
                reader: Fake(0),
                video: None,
                audio: None,
                yielded: 0,
            })
        });
        drop(waiting);
        assert!(
            matches!(
                dropped_rx.recv_timeout(Duration::from_secs(1)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ),
            "cancelled prefetch releases its open promptly"
        );
        assert_eq!(cancelled.load(Ordering::SeqCst), 0);
        drop(worker);
    }

    #[test]
    fn media_retire_drops_readers_off_the_playback_thread() {
        struct SlowDrop(Option<mpsc::Sender<()>>);
        impl MediaReader for SlowDrop {
            type Frame = u32;
            fn next_video(&mut self) -> Result<Option<(u32, Duration)>> {
                Ok(None)
            }
            fn next_audio(&mut self) -> Result<Option<(Vec<f32>, Duration)>> {
                Ok(None)
            }
        }
        impl Drop for SlowDrop {
            fn drop(&mut self) {
                thread::sleep(Duration::from_millis(100));
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let worker = Prefetcher::<SlowDrop>::spawn().expect("prefetch workers");
        let (dropped_tx, dropped_rx) = mpsc::channel::<()>();
        let began = Instant::now();
        retire_reader(
            worker.retire.as_ref(),
            Cued {
                reader: SlowDrop(Some(dropped_tx)),
                video: None,
                audio: None,
                yielded: 0,
            },
        );
        assert!(
            began.elapsed() < Duration::from_millis(50),
            "retiring a reader blocked the playback thread"
        );
        dropped_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("retired reader dropped");

        // A reader already opened and waiting in a dropped pending prefetch
        // (stop or air change) is also retired off the playback thread.
        let (dropped_tx, dropped_rx) = mpsc::channel::<()>();
        let (wake, _waking) = mpsc::channel::<PrefetchWake>();
        let (reply_tx, reply) = mpsc::channel::<Result<Cued<SlowDrop>>>();
        reply_tx
            .send(Ok(Cued {
                reader: SlowDrop(Some(dropped_tx)),
                video: None,
                audio: None,
                yielded: 0,
            }))
            .expect("ready prefetch result");
        let pending = PendingPrefetch {
            target: 0,
            wake: Some(wake),
            reply,
            retire: worker.retire.clone(),
        };
        let began = Instant::now();
        drop(pending);
        assert!(
            began.elapsed() < Duration::from_millis(50),
            "dropping a ready pending prefetch blocked the playback thread"
        );
        dropped_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("pending reader dropped");
        drop(worker);
    }

    #[test]
    fn cover_scoped_slot_invalidates_covered_frame_across_cover_off() {
        let tl = started_timeline();
        let cover = Arc::new(crate::cover::Cover::default());
        let _program = FrameSlot::<&'static str>::program(tl.clone(), &cover);
        let slot = FrameSlot::<&'static str>::cover_scoped(tl, 1);
        assert!(slot.cover.is_none());

        cover.on(Time::from_nanos(50), false);
        let times = cover.times();
        assert_eq!(cover.until(), Time::MAX);
        // Simulate a frame stamped after `t_off = 100` (101) while
        // `Cover::off(100)` has not yet executed its CAS.
        assert!(slot.push_cover_scoped("secret", Time::from_nanos(101), times, Time::MAX));
        assert_eq!(slot.newest_timed(), Some(("secret", Time::from_nanos(101))));

        let t_off = Time::from_nanos(100);
        assert!(cover.off(t_off));
        assert!(!slot.current());
        assert_eq!(slot.wait_from(t_off, Duration::ZERO), None);
        assert_eq!(slot.newest_timed(), None);
        // A late in-flight covered-era frame is also rejected.
        assert!(!slot.push_cover_scoped("late-secret", Time::from_nanos(102), times, Time::MAX));
        // A frame drawn under the post-off boundary is accepted and readable.
        assert!(slot.push_cover_scoped("fresh", Time::from_nanos(105), times, t_off));
        assert_eq!(
            slot.wait_from(t_off, Duration::ZERO),
            Some(("fresh", Time::from_nanos(105)))
        );
    }
}
