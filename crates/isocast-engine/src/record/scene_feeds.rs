//! Scenes drawn for monitors whether or not they are on air (`scene:ID`
//! targets): a scene projector and the multiview's scene tiles (G.4,
//! #19). One thread of its own, with a compositor of its own (as the
//! virtual camera's scene target has), draws each scene someone watches
//! into that scene's frame slot at the highest rate any viewer asks for,
//! and stops once nobody has asked for [`HOLD`]. It never runs on the
//! program's thread or touches its compositor, so the program and the
//! recordings don't wait for it; it only shares the GPU.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use isocast_protocol::CanvasId;

use super::OnAir;
use super::program::{self, Compositor, Feed};
use super::scenes::ProgramScenes;
use crate::gpu::Gpu;
use crate::source::{ActiveConsumer, FrameSlot, Timeline};
use crate::{Platform, Time};

/// How long a scene keeps being drawn after a viewer last asked for it.
const HOLD: Duration = Duration::from_secs(3);
/// The most frames a second a scene is drawn at.
const MAX_FPS: u32 = 60;
/// How long a scene keeps the highest rate asked for after its last such
/// ask: then a slower viewer's rate takes over.
const RATE_HOLD: Duration = Duration::from_secs(2);
/// A resizing viewer may ask every frame. Rebuild its raster at most once
/// a second; keep drawing the previous size in between.
const RESIZE_HOLD: Duration = Duration::from_secs(1);
/// After the drawing thread fails, how long viewers wait before it is
/// tried again: doubling from the first, up to the last.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// The prefix of a scene target.
pub(crate) const PREFIX: &str = "scene:";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The scenes being watched, and whether the thread drawing them runs.
pub(super) struct SceneFeeds<F> {
    canvas: CanvasId,
    state: Mutex<State<F>>,
    /// Fast path so `publish` and `clear_reuse` skip locking when no scene
    /// feed is watched. Updated only while holding `state`; whenever `feeds`
    /// is empty, `state.publishing` is `[None, None]`.
    has_watchers: AtomicBool,
    timeline: Arc<Timeline>,
}

struct State<F> {
    feeds: HashMap<Arc<str>, Watched<F>>,
    /// Last completed unmixed scene of each publisher. A cut replaces its
    /// previous scene immediately instead of leaving a 100 ms stale lease.
    publishing: [Option<(Arc<str>, Time)>; 2],
    /// The drawing thread runs (it ends, under this lock, once nothing is
    /// watched).
    running: bool,
    /// Why the drawing thread last failed, how many times in a row, and
    /// when it may be started again; cleared once it draws a frame.
    failure: Option<(String, u32, Instant)>,
}

/// A watched scene: its id, where its frames go, and the rate asked for.
pub(super) type MaxSize = (Option<u32>, Option<u32>);
pub(super) struct Watching {
    pub(super) id: Arc<str>,
    pub(super) fps: u32,
    pub(super) sizes: Vec<MaxSize>,
    /// Most recently requested size, kept only while `sizes` is empty during
    /// the `[RATE_HOLD, HOLD)` close grace so a scene without a compositor
    /// yet does not open at full canvas size.
    pub(super) latest_size: Option<MaxSize>,
}
struct Drawing<P: Platform> {
    compositor: Option<Compositor<P>>,
    version: u64,
    due: Instant,
    resize_after: Instant,
}

struct Watched<F> {
    slot: Arc<FrameSlot<F>>,
    /// Unchanged ticks are skipped here so still multiview/scene monitors rest at 0 fps,
    /// while `slot` keeps receiving every tick for virtual cameras on Windows/Linux.
    monitor_slot: Arc<FrameSlot<F>>,
    /// The highest rate asked for within [`RATE_HOLD`], when it was last
    /// asked for, and when the scene was last asked for at all.
    fps: u32,
    fps_asked: Instant,
    asked: Instant,
    sizes: Vec<(MaxSize, Instant)>,
    published: Option<(u64, Time)>,
}

impl<F: Clone> SceneFeeds<F> {
    pub(super) fn new(canvas: CanvasId, timeline: Arc<Timeline>) -> Self {
        Self {
            canvas,
            state: Mutex::new(State {
                feeds: HashMap::new(),
                publishing: [None, None],
                running: false,
                failure: None,
            }),
            has_watchers: AtomicBool::new(false),
            timeline,
        }
    }

    /// Someone shows scene `id` at `fps`: where its frames arrive, whether
    /// the drawing thread must be started (the caller starts it), and whether
    /// `id` is newly watched. While the thread is waiting to be retried after
    /// failing, the error.
    pub(super) fn want(
        &self,
        id: &str,
        fps: u32,
        size: (Option<u32>, Option<u32>),
        monitor_only: bool,
    ) -> Result<(Arc<FrameSlot<F>>, bool, bool), String> {
        let mut state = lock(&self.state);
        let now = Instant::now();
        if !state.running
            && let Some((error, _, retry)) = &state.failure
            && now < *retry
        {
            return Err(format!(
                "scenes can't be drawn: {error}; trying again in {} s",
                (*retry - now).as_secs_f64().ceil()
            ));
        }
        let mut added = false;
        let watched = state.feeds.entry(id.into()).or_insert_with(|| {
            added = true;
            Watched {
                slot: Arc::new(FrameSlot::cover_scoped(self.timeline.clone(), 1)),
                monitor_slot: Arc::new(FrameSlot::cover_scoped(self.timeline.clone(), 1)),
                fps: 0,
                fps_asked: now,
                asked: now,
                sizes: Vec::new(),
                published: None,
            }
        });
        // The fastest viewer's rate, until it stops asking (it closed).
        let fps = fps.clamp(1, MAX_FPS);
        if fps >= watched.fps || now.duration_since(watched.fps_asked) >= RATE_HOLD {
            watched.fps = fps;
            watched.fps_asked = now;
        }
        watched.asked = now;
        watched
            .sizes
            .retain(|(_, asked)| now.duration_since(*asked) < RATE_HOLD);
        match watched.sizes.iter_mut().find(|(asked, _)| *asked == size) {
            Some((_, asked)) => *asked = now,
            None => watched.sizes.push((size, now)),
        }
        let slot = if monitor_only {
            watched.monitor_slot.clone()
        } else {
            watched.slot.clone()
        };
        self.has_watchers.store(true, Ordering::Release);
        let start = !std::mem::replace(&mut state.running, true);
        Ok((slot, start, added))
    }

    /// Report every source used by currently watched scenes to the timeline so
    /// multiview tiles and scene projectors keep browser sources active.
    pub(super) fn sync_active(&self, scenes: Option<&ProgramScenes<F>>) {
        let ids: Vec<Arc<str>> = {
            let state = lock(&self.state);
            let now = Instant::now();
            state
                .feeds
                .iter()
                .filter(|(_, watched)| now.duration_since(watched.asked) < HOLD)
                .map(|(id, _)| id.clone())
                .collect()
        };
        if ids.is_empty() {
            self.clear_active();
            return;
        }
        if let Some(scenes) = scenes {
            let mut sources = Vec::new();
            program::scenes_sources(scenes, ids.iter().map(|id| &**id), &mut sources);
            self.timeline.set_consumer(
                ActiveConsumer::SceneFeeds(self.canvas),
                sources.iter().map(|id| &**id),
            );
        }
    }

    pub(super) fn clear_active(&self) {
        self.timeline
            .clear_consumer(ActiveConsumer::SceneFeeds(self.canvas));
    }

    /// The scenes still watched and their rates (those nobody asked for
    /// within [`HOLD`] are let go), or none: the thread is then marked
    /// stopped and must end.
    fn watched(&self) -> Option<Vec<Watching>> {
        self.watched_at(Instant::now())
    }

    pub(super) fn watched_at(&self, now: Instant) -> Option<Vec<Watching>> {
        let mut state = lock(&self.state);
        state
            .feeds
            .retain(|_, watched| now.saturating_duration_since(watched.asked) < HOLD);
        if state.feeds.is_empty() {
            state.publishing = [None, None];
            state.running = false;
            self.has_watchers.store(false, Ordering::Release);
            return None;
        }
        Some(
            state
                .feeds
                .iter()
                .map(|(id, watched)| {
                    let sizes: Vec<MaxSize> = watched
                        .sizes
                        .iter()
                        .filter(|(_, asked)| now.saturating_duration_since(*asked) < RATE_HOLD)
                        .map(|(size, _)| *size)
                        .collect();
                    let latest_size = sizes
                        .is_empty()
                        .then(|| {
                            watched
                                .sizes
                                .iter()
                                .max_by_key(|(_, asked)| *asked)
                                .map(|(size, _)| *size)
                        })
                        .flatten();
                    Watching {
                        id: id.clone(),
                        fps: watched.fps,
                        sizes,
                        latest_size,
                    }
                })
                .collect(),
        )
    }

    /// The thread is gone (the engine stops): start a new one at the
    /// next ask.
    pub(super) fn stopped(&self) {
        lock(&self.state).running = false;
        self.clear_active();
    }

    /// The thread failed with `error`: start a new one only after a wait
    /// that doubles with each failure in a row, which it returns.
    pub(super) fn failed(&self, error: String) -> Duration {
        let wait = {
            let mut state = lock(&self.state);
            state.running = false;
            let failures = state.failure.as_ref().map_or(0, |(_, n, _)| *n) + 1;
            let wait = RETRY_FIRST
                .saturating_mul(1 << (failures - 1).min(16))
                .min(RETRY_MAX);
            state.failure = Some((error, failures, Instant::now() + wait));
            wait
        };
        self.clear_active();
        wait
    }

    /// The thread draws again: a later failure waits the shortest time.
    fn recovered(&self) {
        lock(&self.state).failure = None;
    }

    /// Publish a completed, labelled scene picture. Program/preview hand
    /// theirs straight to the tile: no extra sampling clock of latency.
    /// A tile draw submitted earlier must not overwrite a newer hand-off.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn publish(
        &self,
        id: &str,
        version: u64,
        frame: F,
        at: Time,
        publisher: Option<Feed>,
        reused: bool,
        retain: fn(&F, crate::FrameUse) -> Option<F>,
    ) {
        if !self.has_watchers.load(Ordering::Acquire) {
            return;
        }
        let observed = self.timeline.cover().map(|gate| {
            let times = gate.times();
            let until = gate.until();
            (times, until)
        });
        self.publish_with_cover(id, version, frame, at, publisher, reused, observed, retain);
    }

    /// Publish a scene picture tagged with the `(cover.times(), cover.until())`
    /// snapshot observed before drawing it, so a frame drawn under `Time::MAX`
    /// (even with `at >= t_off`) is rejected or immediately invalidated when
    /// `Cover::off` runs.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn publish_with_cover(
        &self,
        id: &str,
        version: u64,
        frame: F,
        at: Time,
        publisher: Option<Feed>,
        reused: bool,
        observed: Option<(u64, Time)>,
        retain: fn(&F, crate::FrameUse) -> Option<F>,
    ) {
        if !self.has_watchers.load(Ordering::Acquire) {
            return;
        }
        if let Some((times, until)) = observed {
            match self.timeline.cover() {
                Some(gate) => {
                    if gate.until() != until || gate.times() != times {
                        return;
                    }
                }
                // Without a shared gate to invalidate the slot on `Cover::off`,
                // fail closed instead of publishing a covered-era frame.
                None if until == Time::MAX => return,
                None => {}
            }
            if until != Time::MAX && at < until {
                return;
            }
        }
        let mut state = lock(&self.state);
        if state.feeds.is_empty() {
            return;
        }
        if let Some(publisher) = publisher {
            match &mut state.publishing[publisher as usize] {
                Some((scene, time)) if &**scene == id => *time = at,
                publishing => *publishing = Some((id.into(), at)),
            }
        }
        let Some(watched) = state.feeds.get_mut(id) else {
            return;
        };
        let stale_cover = !watched.slot.current();
        if watched
            .published
            .is_some_and(|(drawn, last)| version < drawn || (!stale_cover && at < last))
        {
            return;
        }
        let version_changed =
            stale_cover || watched.published.is_none_or(|(drawn, _)| drawn != version);
        let next = retain(&frame, crate::FrameUse::Auxiliary).or_else(|| {
            // Readers/GPU submissions hold their own leases. Retiring this
            // stale publication must not require a seventeenth cache permit.
            watched.slot.clear();
            watched.monitor_slot.clear();
            retain(&frame, crate::FrameUse::Auxiliary)
        });
        let Some(frame) = next else {
            if let Some(publisher) = publisher {
                state.publishing[publisher as usize] = None;
            }
            return;
        };
        let push_monitor = !reused
            || version_changed
            || !watched.monitor_slot.has_frame()
            || !watched.monitor_slot.current();
        let accepted = match observed {
            Some((times, until)) => {
                if push_monitor {
                    watched
                        .monitor_slot
                        .push_cover_scoped(frame.clone(), at, times, until);
                }
                watched.slot.push_cover_scoped(frame, at, times, until)
            }
            None => {
                if push_monitor {
                    watched.monitor_slot.push(frame.clone(), at);
                }
                watched.slot.push(frame, at);
                true
            }
        };
        if accepted {
            watched.published = Some((version, at));
        } else if let Some(publisher) = publisher {
            state.publishing[publisher as usize] = None;
        }
    }

    fn reused(&self, id: &str, tick: Time) -> bool {
        lock(&self.state)
            .publishing
            .iter()
            .flatten()
            .any(|(scene, at)| {
                &**scene == id && tick.saturating_since(*at) < Duration::from_millis(100)
            })
    }

    pub(super) fn clear_reuse(&self, publisher: Feed) {
        if !self.has_watchers.load(Ordering::Acquire) {
            return;
        }
        lock(&self.state).publishing[publisher as usize] = None;
    }

    pub(super) fn clear_gpu_slots(&self) {
        let mut state = lock(&self.state);
        for w in state.feeds.values_mut() {
            w.slot.clear();
            w.monitor_slot.clear();
            w.published = None;
        }
        state.publishing = [None, None];
    }
}

/// Draw the watched scenes until none is watched or `stop` says so.
/// `scenes` gives the setup's scenes as the program last compiled them;
/// `epoch` is the engine clock's zero (animations count from it). Each
/// scene has a compositor of its own (so its animations and what it
/// shows start as when it comes on air), all on one GPU device.
struct ClearSceneFeedsActive<F: Clone>(Arc<SceneFeeds<F>>);

impl<F: Clone> Drop for ClearSceneFeedsActive<F> {
    fn drop(&mut self) {
        self.0.clear_active();
    }
}

/// Pick the raster size for a watched scene. When no viewer asked within
/// [`RATE_HOLD`] (the `[2s, 3s)` close grace before [`HOLD`]), keep the
/// existing compositor's size instead of rebuilding a closing tile at full
/// canvas size.
pub(super) fn target_size(
    canvas: (u32, u32),
    sizes: &[MaxSize],
    latest: Option<MaxSize>,
    current: Option<(u32, u32)>,
) -> (u32, u32) {
    let fit =
        |size: MaxSize| super::shared_frames::fitted(canvas, crate::governor::monitor_size(size));
    sizes
        .iter()
        .copied()
        .map(fit)
        .max_by_key(|(w, h)| u64::from(*w) * u64::from(*h))
        .or(current)
        .or_else(|| latest.map(fit))
        .unwrap_or(canvas)
}

pub(super) fn run<P: Platform>(
    platform: &P,
    feeds: &Arc<SceneFeeds<P::Frame>>,
    scenes: impl Fn() -> Option<Arc<ProgramScenes<P::Frame>>>,
    epoch: Time,
    cover: &crate::cover::Cover,
    stop: impl Fn() -> bool,
) -> anyhow::Result<()> {
    let _clear_active = ClearSceneFeedsActive(feeds.clone());
    let gpu = Gpu::for_preview(platform)?;
    // Each watched scene's compositor, the scenes version it adopted, and
    // when the scene is next due.
    let mut drawing: HashMap<Arc<str>, Drawing<P>> = HashMap::new();
    let mut drew = false;
    let mut active_key: Option<(u64, Vec<Arc<str>>)> = None;
    loop {
        if platform.reconnect_live_video() && platform.retiring_video() {
            feeds.clear_gpu_slots();
            feeds.stopped();
            return Ok(());
        }
        if stop() {
            feeds.stopped();
            return Ok(());
        }
        let Some(watched) = feeds.watched() else {
            return Ok(());
        };
        drawing.retain(|id, _| watched.iter().any(|item| &item.id == id));
        if let Some(latest) = scenes() {
            let mut ids: Vec<Arc<str>> = watched.iter().map(|item| item.id.clone()).collect();
            ids.sort();
            let key = (latest.version, ids);
            if active_key.as_ref() != Some(&key) {
                feeds.sync_active(Some(&latest));
                active_key = Some(key);
            }
        }
        let now = Instant::now();
        let next = watched
            .iter()
            .map(|item| drawing.get(&item.id).map_or(now, |drawing| drawing.due))
            .min()
            .unwrap_or(now);
        if next > now {
            std::thread::sleep((next - now).min(Duration::from_millis(50)));
            continue;
        }
        let Some(latest) = scenes() else {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        let tick = platform.now();
        let canvas = latest.compiled.canvas;
        for Watching {
            id,
            fps,
            sizes,
            latest_size,
        } in &watched
        {
            let Drawing {
                compositor,
                version,
                due,
                resize_after,
            } = drawing.entry(id.clone()).or_insert_with(|| Drawing {
                compositor: None,
                version: u64::MAX,
                due: now,
                resize_after: now,
            });
            if *due > now {
                continue;
            }
            // On its own grid, skipping what was missed rather than
            // catching up.
            let fps = crate::governor::monitor_fps(*fps);
            if fps == 0 {
                *due = now + Duration::from_millis(50);
                continue;
            }
            let period = Duration::from_secs(1) / fps;
            *due = (*due + period).max(now);
            if feeds.reused(id, tick) {
                // A scene during a transition is NOT the mixed program.
                // Only labelled, completed, unmixed frames reach here.
                // Keep pipelines/pools across cuts and live edits. The
                // program can be one version behind the scene worker;
                // its next completed frame will catch up without a rebuild.
                continue;
            }
            let size = target_size(
                canvas,
                sizes,
                *latest_size,
                compositor
                    .as_ref()
                    .filter(|c| c.canvas() == canvas)
                    .map(Compositor::size),
            );
            if compositor
                .as_ref()
                .is_none_or(|c| c.canvas() != canvas || (c.size() != size && now >= *resize_after))
            {
                let mut made = Compositor::with_size(platform, canvas, size, gpu.clone())?;
                made.set_epoch(epoch);
                *compositor = Some(made);
                *version = u64::MAX;
                *resize_after = Instant::now() + RESIZE_HOLD;
            }
            let compositor = compositor.as_mut().expect("made above");
            if *version != latest.version {
                *version = latest.version;
                compositor.adopt(latest.clone(), tick);
            }
            // A named scene can also be a virtual camera's input. Snapshot
            // `(times, until)` around `follow_cover` so the published frame
            // is bound to the exact cutoff `draw` used; `Cover::off` updates
            // `until` without bumping `times`, and `tick < until` makes
            // `follow_cover` select `Time::MAX` (allowing during-cover screen
            // pixels for local previews).
            let cover_times = cover.times();
            let cover_until = cover.until();
            let covered = compositor.follow_cover(cover, tick);
            if cover.until() != cover_until
                || cover.times() != cover_times
                || covered != (cover_until == Time::MAX)
            {
                *due = now + Duration::from_millis(1);
                continue;
            }
            let scene = OnAir {
                scene: id.clone(),
                from: None,
            };
            if let Some((frame, reused)) =
                compositor.draw(Feed::Preview, Some(&scene), tick, tick, true)?
            {
                if cover.until() != cover_until || cover.times() != cover_times {
                    frame.then(|_, _| {});
                    *due = now + Duration::from_millis(1);
                    continue;
                }
                let publish = feeds.clone();
                let id = id.clone();
                let version = *version;
                let observed = Some((cover_times, cover_until));
                frame.then(move |(rgb, _), _| {
                    publish.publish_with_cover(
                        &id,
                        version,
                        rgb,
                        tick,
                        None,
                        reused,
                        observed,
                        P::retain_frame,
                    );
                });
                if !std::mem::replace(&mut drew, true) {
                    feeds.recovered();
                }
            }
        }
    }
}
