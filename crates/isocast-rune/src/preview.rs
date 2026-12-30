//! One subscription per visible target. The receiver owns the connection, rate
//! changes and decoding; the window latches just its newest picture and revision.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use image::{ImageFormat, RgbaImage};
use isocast_client::shared::SharedFrame;
use isocast_client::{Client, DaemonError, HangUp};
use isocast_protocol::CanvasId;
use isocast_protocol::api::{
    Frame, FrameParams, Method, RpcError, SharedFramesParams, Snapshot, SnapshotParams,
};
use isocast_protocol::hello::EngineOs;
use isocast_protocol::zoom::ZoomedItem;
use rune::{El, Pixels, Tx, WakeKey, Waker, el};

use crate::app::NEXT_REFRESH;
#[cfg(not(target_os = "macos"))]
pub use crate::compositor::VideoCompositor;
use crate::desktop::PreviewResolution;

/// Width rungs for Linux's shared-memory (`memfd`) preview rings.
const LINUX_WIDTH_STEPS: [u32; 7] = [480, 640, 960, 1280, 1920, 2560, 3840];

/// Whether this window offers the local preview width limit in Settings.
/// Only Linux reads shared previews back through CPU memory; macOS and
/// Windows share GPU surfaces at the view's own size, and remote engines
/// always use stills.
pub fn has_resolution_setting() -> bool {
    cfg!(target_os = "linux") && crate::engine::is_local()
}

fn linux_shared_width(width: u32, resolution: PreviewResolution) -> u32 {
    LINUX_WIDTH_STEPS
        .into_iter()
        .find(|&step| width <= step)
        .unwrap_or(LINUX_WIDTH_STEPS[LINUX_WIDTH_STEPS.len() - 1])
        .min(resolution.max_width())
}

/// Shows the newest GPU picture: Rune itself on macOS, elsewhere the slot our
/// compositor draws in. A new one redraws its place, not the window.
#[cfg(target_os = "macos")]
type Screen = rune::NativeSurface;
#[cfg(not(target_os = "macos"))]
type Screen = rune::LiveRev;

/// A first picture takes a frame or two. Only a longer wait is said.
const PATIENCE: f64 = 0.4;
const WAKE: WakeKey = WakeKey::new(u64::from_be_bytes(*b"isofeeds"));
/// Rune stops the display's clock after a frame that leaves nothing to do, and a picture that
/// comes just before the next refresh then waits for the one after: 60 pictures a second show
/// as 30. A timer that is always due soon keeps the clock running while pictures come this often
/// and the window can be seen.
const PLAYING: f64 = 0.1;
const BEAT: WakeKey = WakeKey::new(u64::from_be_bytes(*b"isobeats"));

/// Core Animation shows the GPU pictures, on layers of their own (`main`). They
/// need no frame of the window's, and no clock.
fn on_layers() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        cfg!(target_os = "macos") && std::env::var_os("RUNE_VIDEO_LAYER").is_some_and(|v| v == "1")
    });
    *ON
}

/// Grace period after a window goes hidden, minimised or fully covered before
/// unsubscribing its preview feeds: avoids tearing down and rebuilding Mach
/// rings on a brief Cmd-Tab or drag-over, while resuming immediately on return.
const AWAY_GRACE: f64 = 1.0;
const AWAY: WakeKey = WakeKey::new(u64::from_be_bytes(*b"isoaway1"));
/// Bounded wait on local uncover so the first uncovered frame already paints a
/// current live picture instead of a black flash or a stale frame.
const RESUME_WAIT: Duration = Duration::from_millis(120);
/// Wait for a live window resize to settle before asking the daemon to
/// reallocate a full IOSurface/DX12 ring.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(120);
/// Hold a replaced macOS frame for roughly one 60 Hz refresh after its
/// replacement is submitted (or pushed in layer mode) so Cover does not report
/// done before the replacement scans out.
#[cfg(target_os = "macos")]
const PRESENT_HOLD: Duration = Duration::from_millis(16);

enum ReleaseMsg {
    Frame(SharedFrame),
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    Sync(mpsc::Sender<()>),
}

type ReleaseTx = Mutex<mpsc::Sender<ReleaseMsg>>;

fn release_sender() -> Option<&'static ReleaseTx> {
    static TX: OnceLock<Option<ReleaseTx>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ReleaseMsg>();
        std::thread::Builder::new()
            .name("preview release".into())
            .spawn(move || {
                for msg in rx {
                    match msg {
                        ReleaseMsg::Frame(frame) => drop(frame),
                        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
                        ReleaseMsg::Sync(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })
            .ok()
            .map(|_| Mutex::new(tx))
    })
    .as_ref()
}

/// Drop the final reference to a [`SharedFrame`] off the UI thread so release
/// IPC (and Windows DX12 retirement) never runs on the window thread and never
/// waits on the receiver's `newest` timeout when all ring slots are busy.
pub(crate) fn release_later(frame: Arc<SharedFrame>) {
    let Some(frame) = Arc::into_inner(frame) else {
        return;
    };
    if let Some(tx) = release_sender() {
        let _ = tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .send(ReleaseMsg::Frame(frame));
    }
}

fn release_update(update: Update) {
    match update {
        #[cfg(not(target_os = "linux"))]
        Update::Gpu(frame) => release_later(frame),
        Update::Pixels(_, _, Some(frame)) => release_later(frame),
        Update::Pixels(_, _, None) | Update::Lost(_) => {}
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn flush_releases() {
    if let Some(tx) = release_sender() {
        let (done_tx, done_rx) = mpsc::channel();
        if tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .send(ReleaseMsg::Sync(done_tx))
            .is_ok()
        {
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        }
    }
}

type SharedSize = (Option<u32>, Option<u32>);

struct SizeDebounce {
    sent: SharedSize,
    pending: Option<(SharedSize, Instant)>,
}

impl SizeDebounce {
    fn new(sent: SharedSize) -> Self {
        Self {
            sent,
            pending: None,
        }
    }

    fn update(&mut self, wanted: SharedSize, now: Instant, delay: Duration) -> Option<SharedSize> {
        if wanted == self.sent {
            self.pending = None;
            return None;
        }
        if delay.is_zero() {
            self.pending = None;
            self.sent = wanted;
            return Some(wanted);
        }
        match self.pending {
            Some((size, since)) if size == wanted => {
                if now.saturating_duration_since(since) >= delay {
                    self.pending = None;
                    self.sent = wanted;
                    Some(wanted)
                } else {
                    None
                }
            }
            _ => {
                self.pending = Some((wanted, now));
                None
            }
        }
    }
}

fn is_withdrawn_ring(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let text = cause.to_string();
        text.contains("the ring was replaced") || text.contains("had no ring for that token")
    })
}

#[derive(Default)]
struct Arrived {
    seq: Mutex<u64>,
    changed: Condvar,
    waiters: AtomicUsize,
}

impl Arrived {
    fn notify(&self) {
        // Pair with `wait_for_first`'s `SeqCst` increment so unlocking `slot`
        // cannot reorder past loading `waiters` on ARM64.
        fence(Ordering::SeqCst);
        if self.waiters.load(Ordering::SeqCst) == 0 {
            return;
        }
        let mut seq = self.seq.lock().unwrap();
        *seq = seq.wrapping_add(1);
        self.changed.notify_all();
    }
}

pub struct Feeds {
    feeds: HashMap<String, Feed>,
    wake: Option<Waker>,
    visible: Arc<AtomicBool>,
    /// True while `BEAT` keeps the display clock polling this window (and
    /// `!on_layers()` and `!headless`), so GPU frames and `Levels` can skip
    /// redundant `wake()` calls.
    paced: Arc<AtomicBool>,
    headless: bool,
    arrived: Arc<Arrived>,
    away_since: Option<f64>,
    suspended: bool,
    generation: u64,
    next_mark: u32,
    changed: bool,
    /// Something is drawn over the picture where a zoomed item shows it.
    follow_zooms: bool,
    /// Upper width limit for Linux's shared-memory preview ladder.
    resolution: PreviewResolution,
    /// Shared frames shown by the most recently drawn window frame, kept alive
    /// until a replacement (or blank) frame has actually been drawn.
    displayed: RefCell<Vec<(u32, Arc<SharedFrame>)>>,
    /// Replaced macOS frames held briefly after their replacement is submitted
    /// so Cover waits past scanout (at most one per feed mark).
    #[cfg(target_os = "macos")]
    retiring: RefCell<Vec<(u32, Arc<SharedFrame>, Instant)>>,
}

impl Default for Feeds {
    fn default() -> Self {
        Self {
            feeds: HashMap::new(),
            wake: None,
            visible: Arc::new(AtomicBool::new(true)),
            paced: Arc::new(AtomicBool::new(false)),
            headless: false,
            arrived: Arc::new(Arrived::default()),
            away_since: None,
            suspended: false,
            generation: 0,
            next_mark: 0,
            changed: false,
            follow_zooms: false,
            resolution: PreviewResolution::default(),
            displayed: RefCell::new(Vec::new()),
            #[cfg(target_os = "macos")]
            retiring: RefCell::new(Vec::new()),
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Want {
    width: u32,
    height: u32,
    fps: u32,
    resolution: PreviewResolution,
}

impl Want {
    fn shared_size(self) -> (Option<u32>, Option<u32>) {
        if cfg!(target_os = "linux") {
            // Snap to a short width ladder: avoid a fresh shared-memory ring
            // and a scaling pass at every resize tick.
            (Some(linux_shared_width(self.width, self.resolution)), None)
        } else {
            (Some(self.width), Some(self.height))
        }
    }
}

struct Feed {
    mark: u32,
    want: Want,
    inbox: Arc<Inbox>,
    shared: Option<Arc<SharedFrame>>,
    /// In `on_layers()` mode, holds the single just-replaced frame briefly so
    /// Rune's Metal fallback does not release `F1` before `F2` scans out.
    #[cfg(target_os = "macos")]
    previous: Option<(Arc<SharedFrame>, Instant)>,
    pixels: Option<Pixels>,
    revision: Option<u64>,
    error: Option<String>,
    /// When the newest picture came.
    at: f64,
    /// When the wait for the first picture has been long.
    late_at: f64,
    late: bool,
    // The compositor draws with &App. Change transport on the next poll,
    // never during the pass that still refers to the old picture.
    rejected: Cell<Option<String>>,
}

impl Feeds {
    pub fn set_waker(&mut self, wake: Waker) {
        self.wake = Some(wake.clone());
        let mut pending = false;
        for feed in self.feeds.values() {
            let mut slot = feed.inbox.slot.lock().unwrap();
            slot.wake = Some(wake.clone());
            pending |= slot.latest.is_some();
        }
        if pending && self.visible.load(Ordering::Relaxed) {
            wake();
        }
    }

    pub fn set_headless(&mut self, headless: bool) {
        self.headless = headless;
        if headless {
            self.paced.store(false, Ordering::SeqCst);
        }
    }

    pub fn set_resolution(&mut self, resolution: PreviewResolution) {
        self.resolution = resolution;
    }

    pub fn paced(&self) -> Arc<AtomicBool> {
        self.paced.clone()
    }

    pub fn is_paced(&self) -> bool {
        self.paced.load(Ordering::SeqCst)
    }

    pub fn set_visible(&mut self, visible: bool) {
        let was = self.visible.swap(visible, Ordering::SeqCst);
        if !visible {
            self.paced.store(false, Ordering::SeqCst);
        } else if !was {
            fence(Ordering::SeqCst);
            if self
                .feeds
                .values()
                .any(|feed| feed.inbox.slot.lock().unwrap().latest.is_some())
                && let Some(wake) = &self.wake
            {
                wake();
            }
        }
    }

    /// Drop preview subscriptions at once while the window is hidden instead of
    /// waiting out `AWAY_GRACE`, so Cover is not stalled on a hidden window's
    /// retained frame slot.
    pub fn drop_if_hidden(&mut self) {
        if self.visible.load(Ordering::SeqCst) {
            return;
        }
        self.suspended = true;
        if !self.feeds.is_empty() {
            self.feeds.clear();
            self.changed = true;
        }
        self.release_held();
    }

    /// Drop all feeds after a Windows GPU replacement so the next poll opens
    /// fresh shared streams against the new device instead of falling back to
    /// stills permanently.
    #[cfg(windows)]
    pub fn restart_shared(&mut self) {
        if !self.feeds.is_empty() {
            self.feeds.clear();
            self.changed = true;
        }
        self.release_held();
        if let Some(wake) = &self.wake {
            wake();
        }
    }

    fn release_held(&self) {
        for (_, frame) in self.displayed.borrow_mut().drain(..) {
            release_later(frame);
        }
        #[cfg(target_os = "macos")]
        for (_, frame, _) in self.retiring.borrow_mut().drain(..) {
            release_later(frame);
        }
    }

    /// Sync preview subscriptions to window visibility: hold subscriptions for
    /// `AWAY_GRACE` after hiding/covering to avoid flapping, then drop them so
    /// the engine stops preview work; resume immediately on return and wait
    /// briefly for the first local picture so uncover shows a current frame
    /// with no black flash and no stale frame.
    pub fn sync_visible(
        &mut self,
        targets: &[(String, u32, u32, u32)],
        visible: bool,
        now: f64,
        tx: &mut Tx,
    ) {
        self.sync_visible_with_link(targets, visible, now, tx, crate::daemon::link());
    }

    fn sync_visible_with_link(
        &mut self,
        targets: &[(String, u32, u32, u32)],
        visible: bool,
        now: f64,
        tx: &mut Tx,
        link: (bool, u64),
    ) {
        self.set_visible(visible);
        if visible {
            self.away_since = None;
            tx.cancel_wake(AWAY);
            let resuming = std::mem::take(&mut self.suspended);
            self.sync_with_link(targets, now, link);
            if resuming && !self.feeds.is_empty() && crate::engine::is_local() {
                self.wait_for_first(RESUME_WAIT, now);
            }
            return;
        }
        let (up, generation) = link;
        if generation != self.generation || !up {
            self.sync_with_link(&[], now, link);
        }
        let since = *self.away_since.get_or_insert(now);
        if now < since + AWAY_GRACE {
            if !self.feeds.is_empty() {
                tx.wake_at_key(AWAY, since + AWAY_GRACE);
            } else {
                tx.cancel_wake(AWAY);
            }
            return;
        }
        tx.cancel_wake(AWAY);
        self.suspended = true;
        if !self.feeds.is_empty() {
            self.sync_with_link(&[], now, link);
        }
        self.release_held();
    }

    fn wait_for_first(&mut self, timeout: Duration, now: f64) {
        struct Waiter<'a>(&'a AtomicUsize);
        impl Drop for Waiter<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.arrived.waiters.fetch_add(1, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        let _guard = Waiter(&self.arrived.waiters);
        let deadline = Instant::now() + timeout;
        loop {
            let seq = *self.arrived.seq.lock().unwrap();
            for feed in self.feeds.values_mut() {
                if feed.poll(now, self.follow_zooms) {
                    self.changed = true;
                }
            }
            if self
                .feeds
                .values()
                .all(|feed| feed.has_picture() || feed.error.is_some())
            {
                break;
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let guard = self.arrived.seq.lock().unwrap();
            if *guard == seq {
                let _ = self.arrived.changed.wait_timeout(guard, left);
            }
        }
    }

    fn sync_with_link(
        &mut self,
        targets: &[(String, u32, u32, u32)],
        now: f64,
        (up, generation): (bool, u64),
    ) {
        // A watcher can disconnect and reconnect between UI polls. Never
        // carry images, pending writes or sequence numbers across that gap.
        if generation != self.generation || !up {
            self.changed |= !self.feeds.is_empty();
            self.feeds.clear();
            self.release_held();
            self.generation = generation;
            if !up {
                return;
            }
        }

        // A multiview can show the same target in more than one place.
        let mut wants = HashMap::<&str, Want>::with_capacity(targets.len());
        for (target, width, height, fps) in targets {
            if target.is_empty() || *width == 0 || *height == 0 || *fps == 0 {
                continue;
            }
            let want = wants.entry(target).or_default();
            want.width = want.width.max((*width).clamp(16, 8192));
            want.height = want.height.max((*height).clamp(16, 8192));
            want.fps = want.fps.max((*fps).min(60));
            want.resolution = self.resolution;
        }

        let before = self.feeds.len();
        self.feeds.retain(|target, feed| {
            let Some(want) = wants.remove(target.as_str()) else {
                return false;
            };
            if feed.want != want {
                feed.want = want;
                feed.inbox.slot.lock().unwrap().want = Some(want);
            }
            true
        });
        self.changed |= before != self.feeds.len() || !wants.is_empty();
        for (target, want) in wants {
            loop {
                self.next_mark = self.next_mark.wrapping_add(1).max(1);
                if !self.feeds.values().any(|f| f.mark == self.next_mark) {
                    break;
                }
            }
            let mut feed = Feed::start(
                target,
                self.next_mark,
                want,
                true,
                FeedEnv {
                    wake: self.wake.clone(),
                    visible: self.visible.clone(),
                    paced: self.paced.clone(),
                    arrived: self.arrived.clone(),
                },
            );
            feed.late_at = now + PATIENCE;
            self.feeds.insert(target.into(), feed);
        }
    }

    /// Whether the window around the pictures has something new to show.
    pub fn poll(&mut self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = std::mem::take(&mut self.changed);
        let mut due = f64::INFINITY;
        let mut playing = false;
        #[cfg(target_os = "macos")]
        let wall = Instant::now();
        #[cfg(target_os = "macos")]
        {
            let keep_hold = tx.window_visible() && !self.headless;
            let mut retiring = self.retiring.borrow_mut();
            let mut kept = Vec::with_capacity(retiring.len());
            for (mark, frame, until) in retiring.drain(..) {
                if !keep_hold || wall >= until {
                    release_later(frame);
                } else {
                    kept.push((mark, frame, until));
                }
            }
            *retiring = kept;
        }
        for (target, feed) in &mut self.feeds {
            changed |= feed.poll(now, self.follow_zooms);
            #[cfg(target_os = "macos")]
            if let Some(error) = feed.inbox.screen.last_error() {
                feed.rejected.set(Some(error));
            }
            if let Some(message) = feed.rejected.take() {
                // A fresh inbox also discards any shared frames that arrived
                // between the failed import and this poll.
                *feed = Feed::start(
                    target,
                    feed.mark,
                    feed.want,
                    false,
                    FeedEnv {
                        wake: self.wake.clone(),
                        visible: self.visible.clone(),
                        paced: self.paced.clone(),
                        arrived: self.arrived.clone(),
                    },
                );
                feed.error.get_or_insert(message);
                changed = true;
            }
            playing |= now < feed.at + PLAYING && (feed.pixels.is_some() || !on_layers());
            if !feed.has_picture() && !feed.late {
                feed.late = now >= feed.late_at;
                changed |= feed.late;
                due = due.min(if feed.late { due } else { feed.late_at });
            }
        }
        let beat = if playing && tx.window_visible() {
            now + NEXT_REFRESH
        } else {
            f64::INFINITY
        };
        #[cfg(target_os = "macos")]
        if !beat.is_finite() {
            let next_retire = self
                .retiring
                .borrow()
                .iter()
                .map(|(_, _, until)| *until)
                .chain(
                    self.feeds
                        .values()
                        .filter_map(|feed| feed.previous.as_ref().map(|(_, until)| *until)),
                )
                .min();
            if let Some(until) = next_retire {
                let left = until
                    .saturating_duration_since(wall)
                    .as_secs_f64()
                    .max(0.001);
                due = due.min(now + left);
            }
        }
        for (key, at) in [(WAKE, due), (BEAT, beat)] {
            if at.is_finite() {
                tx.wake_at_key(key, at);
            } else {
                tx.cancel_wake(key);
            }
        }
        let want_paced = !self.headless && !on_layers() && beat.is_finite();
        if want_paced {
            self.paced.store(true, Ordering::SeqCst);
        } else if self.paced.swap(false, Ordering::SeqCst) {
            // Re-check after disarming so a frame pushed concurrently while
            // `paced` was still true cannot be stranded without a wake.
            fence(Ordering::SeqCst);
            let stranded = self
                .feeds
                .values()
                .any(|feed| feed.inbox.slot.lock().unwrap().latest.is_some());
            if stranded
                && self.visible.load(Ordering::SeqCst)
                && let Some(wake) = &self.wake
            {
                wake();
            }
        }
        changed
    }

    /// Called only after Rune has drawn a replacement or a blank frame.
    pub fn drawn(&self) {
        #[cfg(target_os = "macos")]
        if on_layers() {
            // Layer-only swaps do not trigger `on_frame_drawn`; `Feed::previous`
            // holds at most one replaced frame per feed in layer mode instead.
            self.release_held();
            return;
        }
        let current: Vec<(u32, Arc<SharedFrame>)> = self
            .feeds
            .values()
            .filter_map(|feed| Some((feed.mark, feed.shared.clone()?)))
            .collect();
        let old = std::mem::replace(&mut *self.displayed.borrow_mut(), current);
        #[cfg(target_os = "macos")]
        let now = Instant::now();
        #[cfg(target_os = "macos")]
        let mut retiring = self.retiring.borrow_mut();
        #[cfg(target_os = "macos")]
        {
            let mut kept = Vec::with_capacity(retiring.len());
            for (mark, frame, until) in retiring.drain(..) {
                if now >= until {
                    release_later(frame);
                } else {
                    kept.push((mark, frame, until));
                }
            }
            *retiring = kept;
        }
        let displayed = self.displayed.borrow();
        for (mark, frame) in old {
            if displayed
                .iter()
                .any(|(m, cur)| *m == mark && Arc::ptr_eq(cur, &frame))
            {
                continue;
            }
            #[cfg(target_os = "macos")]
            {
                if let Some(at) = retiring.iter().position(|(m, _, _)| *m == mark) {
                    let (_, prev, _) = retiring.swap_remove(at);
                    release_later(prev);
                }
                retiring.push((mark, frame, now + PRESENT_HOLD));
            }
            #[cfg(not(target_os = "macos"))]
            release_later(frame);
        }
    }

    pub fn picture(&self, target: &str) -> El {
        let blank = el().w_full().h_full();
        let Some(feed) = self.feeds.get(target) else {
            return blank;
        };
        match &feed.pixels {
            Some(pixels) => blank.pixels(pixels),
            #[cfg(target_os = "macos")]
            None if feed.shared.is_some() => {
                blank.native_surface(&feed.inbox.screen, rune::SurfaceFit::Stretch)
            }
            #[cfg(not(target_os = "macos"))]
            None if feed.shared.is_some() => {
                crate::compositor::picture(feed.mark, &feed.inbox.screen)
            }
            None => blank,
        }
    }

    /// Sources, scene tiles and PNG snapshots have no setup stamp.
    pub fn has_picture(&self, target: &str) -> bool {
        self.feeds.get(target).is_some_and(Feed::has_picture)
    }

    /// Without a picture for long enough to say so.
    pub fn is_late(&self, target: &str) -> bool {
        self.feeds
            .get(target)
            .is_some_and(|feed| feed.late && !feed.has_picture())
    }

    /// Offscreen capture waits for all requested monitors, including scene
    /// tiles and formats without a setup revision. A reported error is a
    /// renderable outcome too (otherwise an unavailable camera holds every snap).
    pub fn ready_for_snapshot(&self) -> bool {
        self.feeds
            .keys()
            .all(|id| self.has_picture(id) || self.error(id).is_some())
    }

    pub fn revision(&self, target: &str) -> Option<u64> {
        self.feeds.get(target)?.revision
    }

    /// What the items zoomed to the mouse show in the picture of `target`,
    /// if it is one that says.
    pub fn zoomed(&self, target: &str) -> Option<&[ZoomedItem]> {
        Some(&self.feeds.get(target)?.shared.as_ref()?.zoomed)
    }

    /// Whether a zoom that moves changes more than the picture.
    pub fn follow_zooms(&mut self, on: bool) {
        self.follow_zooms = on;
    }

    pub fn error(&self, target: &str) -> Option<&str> {
        self.feeds.get(target)?.error.as_deref()
    }

    /// The compositor retains this lease through completion of the GPU pass.
    #[cfg(not(target_os = "macos"))]
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn gpu_frame(&self, mark: u32) -> Option<Arc<SharedFrame>> {
        self.feeds.values().find(|f| f.mark == mark)?.shared.clone()
    }

    #[cfg(not(target_os = "macos"))]
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn gpu_error(&self, mark: u32, message: String) {
        if let Some(feed) = self
            .feeds
            .values()
            .find(|f| f.mark == mark && f.shared.is_some())
            && feed.rejected.replace(Some(message)).is_none()
            && let Some(wake) = &self.wake
        {
            wake();
        }
    }
}

enum Update {
    #[cfg(not(target_os = "linux"))]
    Gpu(Arc<SharedFrame>),
    Pixels(RgbaImage, Option<u64>, Option<Arc<SharedFrame>>),
    Lost(String),
}

impl Update {
    fn is_gpu(&self) -> bool {
        #[cfg(not(target_os = "linux"))]
        {
            matches!(self, Self::Gpu(_))
        }
        #[cfg(target_os = "linux")]
        {
            let _ = self;
            false
        }
    }
}

struct FeedEnv {
    wake: Option<Waker>,
    visible: Arc<AtomicBool>,
    paced: Arc<AtomicBool>,
    arrived: Arc<Arrived>,
}

struct Inbox {
    screen: Screen,
    slot: Mutex<Slot>,
    stop: Condvar,
    visible: Arc<AtomicBool>,
    paced: Arc<AtomicBool>,
    arrived: Arc<Arrived>,
}

impl Default for Inbox {
    fn default() -> Self {
        Self {
            screen: Screen::new(),
            slot: Mutex::default(),
            stop: Condvar::new(),
            visible: Arc::new(AtomicBool::new(true)),
            paced: Arc::new(AtomicBool::new(false)),
            arrived: Arc::new(Arrived::default()),
        }
    }
}

#[derive(Default)]
struct Slot {
    want: Option<Want>,
    wake: Option<Waker>,
    latest: Option<Update>,
    hang_up: Option<HangUp>,
    seen_gpu: bool,
    #[cfg(target_os = "linux")]
    spare: Vec<u8>,
}

impl Feed {
    fn start(target: &str, mark: u32, want: Want, shared: bool, env: FeedEnv) -> Self {
        let inbox = Arc::new(Inbox {
            screen: Screen::new(),
            slot: Mutex::new(Slot {
                want: Some(want),
                wake: env.wake,
                ..Slot::default()
            }),
            stop: Condvar::new(),
            visible: env.visible,
            paced: env.paced,
            arrived: env.arrived,
        });
        let target = target.to_string();
        let receiver = inbox.clone();
        let failed = inbox.clone();
        let thread = isocast_diagnostics::spawn(
            "preview",
            move || receiver.receive(&target, shared),
            move |why| failed.push(Update::Lost(why)),
        );
        Self {
            mark,
            want,
            inbox,
            shared: None,
            #[cfg(target_os = "macos")]
            previous: None,
            pixels: None,
            revision: None,
            error: thread
                .err()
                .map(|e| format!("Could not start preview: {e}")),
            at: f64::NEG_INFINITY,
            late_at: f64::NEG_INFINITY,
            late: false,
            rejected: Cell::new(None),
        }
    }

    fn has_picture(&self) -> bool {
        self.shared.is_some() || self.pixels.is_some()
    }

    fn replace_shared(&mut self, next: Option<Arc<SharedFrame>>) {
        let Some(old) = std::mem::replace(&mut self.shared, next) else {
            return;
        };
        #[cfg(target_os = "macos")]
        if on_layers() && self.shared.is_some() {
            if let Some((older, _)) = self.previous.replace((old, Instant::now() + PRESENT_HOLD)) {
                release_later(older);
            }
            return;
        }
        release_later(old);
    }

    /// Whether anything but the picture itself is new.
    fn poll(
        &mut self,
        now: f64,
        #[cfg_attr(target_os = "linux", allow(unused_variables))] follow_zooms: bool,
    ) -> bool {
        #[cfg(target_os = "macos")]
        if self
            .previous
            .as_ref()
            .is_some_and(|(_, until)| Instant::now() >= *until)
            && let Some((old, _)) = self.previous.take()
        {
            release_later(old);
        }
        let update = self.inbox.slot.lock().unwrap().latest.take();
        #[cfg(target_os = "macos")]
        if !on_layers() {
            match &update {
                Some(Update::Gpu(frame)) => {
                    if let Err(error) = self.inbox.show(frame) {
                        self.rejected.set(Some(error.to_string()));
                    }
                }
                Some(_) => self.inbox.screen.clear(),
                None => {}
            }
        }
        if matches!(&update, Some(update) if !matches!(update, Update::Lost(_))) {
            self.at = now;
        }
        match update {
            None => return false,
            Some(Update::Lost(why)) => {
                if self.error.as_ref() == Some(&why) {
                    return false;
                }
                self.replace_shared(None);
                #[cfg(target_os = "macos")]
                if let Some((old, _)) = self.previous.take() {
                    release_later(old);
                }
                self.pixels = None;
                self.revision = None;
                self.error = Some(why);
            }
            #[cfg(not(target_os = "linux"))]
            Some(Update::Gpu(frame)) => {
                let still = |old: &Arc<SharedFrame>| !follow_zooms || old.zoomed == frame.zoomed;
                let same =
                    self.shared.as_ref().is_some_and(still) && self.revision == frame.revision;
                self.revision = frame.revision;
                #[cfg(not(target_os = "macos"))]
                self.inbox.screen.bump();
                self.replace_shared(Some(frame));
                if same {
                    return false;
                }
                self.pixels = None;
                self.error = None;
            }
            Some(Update::Pixels(image, revision, lease)) => {
                let pixels = self.pixels.get_or_insert_with(Pixels::new);
                let spare = pixels.replace(image.width(), image.height(), image.into_raw());
                #[cfg(target_os = "linux")]
                {
                    self.inbox.slot.lock().unwrap().spare = spare;
                }
                #[cfg(not(target_os = "linux"))]
                drop(spare);
                self.replace_shared(lease);
                self.revision = revision;
                self.error = None;
            }
        }
        true
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        // Stop the receiver and take any queued update under the lock before
        // clearing `screen`, so `Inbox::show` cannot push after `clear()`.
        let (latest, hang_up) = {
            let mut slot = self.inbox.slot.lock().unwrap();
            slot.want = None;
            slot.wake = None;
            (slot.latest.take(), slot.hang_up.take())
        };
        self.inbox.stop.notify_one();
        if let Some(hang_up) = hang_up {
            hang_up.now();
        }
        #[cfg(target_os = "macos")]
        self.inbox.screen.clear();
        if let Some(frame) = self.shared.take() {
            release_later(frame);
        }
        #[cfg(target_os = "macos")]
        if let Some((frame, _)) = self.previous.take() {
            release_later(frame);
        }
        if let Some(update) = latest {
            release_update(update);
        }
    }
}

impl Inbox {
    fn want(&self) -> Option<Want> {
        self.slot.lock().unwrap().want
    }

    fn wait(&self, duration: Duration) {
        drop(
            self.stop
                .wait_timeout_while(self.slot.lock().unwrap(), duration, |s| s.want.is_some()),
        );
    }

    /// Gives Rune the engine's own surface to show. Its slot goes back to the
    /// engine once nothing reads it any more.
    #[cfg(target_os = "macos")]
    fn show(&self, frame: &Arc<SharedFrame>) -> Result<()> {
        use rune::native_surface::{ColorInfo, macos::PixelBuffer};

        let lease = frame.clone();
        let picture =
            PixelBuffer::from_io_surface(frame.surface().io_surface(), ColorInfo::default())
                .map(|picture| picture.on_release(move || release_later(lease)))
                .map_err(anyhow::Error::msg)?;
        // Hold `slot` across `push` so `Feed::drop` cannot clear `screen`
        // before a racing `show()` publishes a stale frame. `on_release` only
        // enqueues onto the release thread and never re-enters `slot` or IPC.
        let slot = self.slot.lock().unwrap();
        if slot.want.is_none() {
            drop(slot);
            drop(picture);
            return Ok(());
        }
        self.screen
            .push(picture, frame.time)
            .map_err(anyhow::Error::msg)
    }

    fn push(&self, update: Update) {
        let is_gpu = update.is_gpu();
        let is_lost = matches!(update, Update::Lost(_));
        #[cfg(target_os = "macos")]
        let gone = on_layers() && !is_gpu;
        let (old, first_gpu, wake) = {
            let mut slot = self.slot.lock().unwrap();
            if slot.want.is_none() {
                drop(slot);
                release_update(update);
                return;
            }
            let first_gpu = is_gpu && !std::mem::replace(&mut slot.seen_gpu, true);
            let wake = slot.wake.clone();
            (slot.latest.replace(update), first_gpu, wake)
        };
        let was_empty = old.is_none();
        let old_was_gpu = old.as_ref().is_some_and(Update::is_gpu);
        // Returning a shared slot can write to the daemon. Never do it
        // under the lock the window takes.
        if let Some(old) = old {
            release_update(old);
        }
        #[cfg(target_os = "macos")]
        if gone {
            self.screen.clear();
        }
        self.arrived.notify();
        // `arrived.notify()` issues a `SeqCst` fence after unlocking `slot`,
        // pairing with `Feeds::poll`'s `paced.swap(false, SeqCst)` re-check.
        let skip_for_pace =
            is_gpu && !first_gpu && !on_layers() && self.paced.load(Ordering::SeqCst);
        let need_wake = (was_empty || is_lost || (!is_gpu && old_was_gpu))
            && self.visible.load(Ordering::SeqCst)
            && !skip_for_pace;
        if need_wake && let Some(wake) = wake {
            wake();
        }
    }

    fn receive(&self, target: &str, shared: bool) {
        const RETRY: Duration = Duration::from_millis(250);
        let mut delay = RETRY;
        let mut prefer_shared = shared && crate::engine::is_local();
        let mut misses = 0;
        while self.want().is_some() {
            let mut received = false;
            let mut attempted_shared = false;
            let result = crate::daemon::connect_secondary().and_then(|client| {
                let _held = crate::daemon::hold(&client);
                if let Ok(hang_up) = client.hang_up() {
                    let mut slot = self.slot.lock().unwrap();
                    if slot.want.is_none() {
                        return Ok(());
                    }
                    slot.hang_up = Some(hang_up);
                }
                if prefer_shared && ready() {
                    attempted_shared = true;
                    self.shared(client, target, &mut received)
                } else {
                    self.stills(client, target, prefer_shared, &mut received)
                }
            });
            self.slot.lock().unwrap().hang_up = None;
            let Err(error) = result else { continue };
            if self.want().is_none() {
                return;
            }
            if received {
                delay = RETRY;
                misses = 0;
            }
            self.push(Update::Lost(format!("{error:#}")));
            if attempted_shared && !is_withdrawn_ring(&error) {
                // A resize can withdraw an offered ring; those errors never
                // count toward permanently dropping to stills. Skip straight
                // to stills on an old engine.
                misses += 1;
                if misses >= 3
                    || error.downcast_ref::<DaemonError>().is_some_and(|e| {
                        matches!(e.code(), RpcError::METHOD_NOT_FOUND | RpcError::UNSUPPORTED)
                    })
                {
                    prefer_shared = false;
                    continue;
                }
            }
            self.wait(delay);
            delay = (delay * 2).min(Duration::from_secs(5));
        }
    }

    fn shared(&self, client: Client, target: &str, received: &mut bool) -> Result<()> {
        let Some(mut want) = self.want() else {
            return Ok(());
        };
        let (max_width, max_height) = want.shared_size();
        let mut stream = client.shared_frames(SharedFramesParams {
            target: target.into(),
            max_width,
            max_height,
            fps: Some(want.fps),
            // From a layer, the window server can still be reading the last two
            // pictures while the newest shows and the engine draws the next.
            // With its usual four slots it ran out, and pictures were missed.
            slots: on_layers().then_some(5),
            filtered: true,
        })?;
        let control = stream.controller();
        let mut resize = SizeDebounce::new((max_width, max_height));
        let resize_delay = if cfg!(target_os = "linux") {
            Duration::ZERO
        } else {
            RESIZE_DEBOUNCE
        };
        // Final `SharedFrame` drops go straight to the `preview release`
        // thread via `release_later` (with `Feeds::displayed`/`retiring` and
        // `Feed::previous` keeping a replaced frame across presentation), so
        // a full 4-slot ring never stalls waiting for `newest`'s 50 ms timeout.
        while let Some(next) = self.want() {
            if let Some((width, height)) =
                resize.update(next.shared_size(), Instant::now(), resize_delay)
            {
                control.set_size(width, height)?;
            }
            if next.fps != want.fps {
                control.set_fps(next.fps)?;
            }
            want = next;
            let Some(frame) = stream.newest(Some(Duration::from_millis(50)))? else {
                continue;
            };
            let frame = Arc::new(frame);
            // At once, or a window that is busy drawing its meters would show it a
            // refresh later than one at rest.
            #[cfg(target_os = "macos")]
            if on_layers() {
                self.show(&frame)?;
            }
            *received = true;
            #[cfg(target_os = "linux")]
            self.shared_pixels(frame)?;
            #[cfg(not(target_os = "linux"))]
            self.push(Update::Gpu(frame));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn shared_pixels(&self, frame: Arc<SharedFrame>) -> Result<()> {
        let mut bytes = std::mem::take(&mut self.slot.lock().unwrap().spare);
        bytes.clear();
        bytes.extend_from_slice(frame.surface().pixels());
        let image = RgbaImage::from_raw(frame.width(), frame.height(), bytes)
            .context("Invalid shared preview dimensions")?;
        self.push(Update::Pixels(image, frame.revision, Some(frame)));
        Ok(())
    }

    fn stills(
        &self,
        mut client: Client,
        target: &str,
        waiting_for_gpu: bool,
        received: &mut bool,
    ) -> Result<()> {
        // The Windows engine has no JPEG encoder. Its snapshot RPC sends
        // real PNG pictures, including the live program, with no revision.
        let png = client
            .hello()
            .map_or_else(EngineOs::current, |hello| hello.os)
            == EngineOs::Windows;
        let mut previous_size = None;
        let mut after = None;
        while let Some(want) = self.want() {
            if waiting_for_gpu && ready() {
                break;
            }
            let start = Instant::now();
            let size = (want.width, want.height);
            if previous_size.replace(size) != Some(size) {
                after = None;
            }
            let width = want.width.min(1280);
            if png {
                let snapshot: Snapshot =
                    client.call(Method::Snapshot(snapshot_params(target, width)?))?;
                let image = decode(
                    &snapshot.png_base64,
                    ImageFormat::Png,
                    snapshot.width,
                    snapshot.height,
                )?;
                self.push(Update::Pixels(image, None, None));
                *received = true;
            } else {
                let reply = client.call::<Frame>(Method::Frame(FrameParams {
                    target: target.into(),
                    max_width: Some(width),
                    after,
                    timeout_ms: Some(1000),
                    quality: Some(0.7),
                    fps: Some(want.fps),
                }));
                match reply {
                    Ok(frame) => {
                        ensure!(
                            frame.target == target,
                            "The engine sent a different preview target"
                        );
                        let image = decode(
                            &frame.jpeg_base64,
                            ImageFormat::Jpeg,
                            frame.width,
                            frame.height,
                        )?;
                        after = Some(frame.seq);
                        self.push(Update::Pixels(image, frame.revision, None));
                        *received = true;
                    }
                    // A still source need not send another frame.
                    Err(error)
                        if error.downcast_ref::<DaemonError>().is_some_and(|e| {
                            e.code() == RpcError::FAILED && e.0.message.contains("ask again")
                        }) => {}
                    Err(error) => return Err(error),
                }
            }
            let period = Duration::from_secs(1) / want.fps.min(5);
            self.wait(period.saturating_sub(start.elapsed()));
        }
        Ok(())
    }
}

// Windows captures the retirement queue when a frame is received. If Rune
// is still opening its GPU, use stills until the compositor registers it.
fn ready() -> bool {
    #[cfg(windows)]
    return isocast_client::shared::rendering_gpu().is_some();
    #[cfg(not(windows))]
    true
}

fn snapshot_params(target: &str, width: u32) -> Result<SnapshotParams> {
    let mut params = SnapshotParams {
        source: None,
        scene: None,
        preview: false,
        width: Some(width),
    };
    if let Some((canvas, preview)) = CanvasId::from_target(target) {
        ensure!(
            canvas.is_main(),
            "Windows snapshots cannot show the {canvas} canvas"
        );
        params.preview = preview;
    } else if let Some((canvas, scene)) = CanvasId::from_scene_target(target) {
        ensure!(
            canvas.is_main(),
            "Windows snapshots cannot show the {canvas} canvas"
        );
        params.scene = Some(scene.into());
    } else {
        params.source = Some(target.into());
    }
    Ok(params)
}

fn decode(data: &str, format: ImageFormat, width: u32, height: u32) -> Result<RgbaImage> {
    ensure!(
        (1..=1280).contains(&width)
            && (1..=8192).contains(&height)
            && data.len() <= 64 * 1024 * 1024,
        "Invalid preview size"
    );
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .context("Invalid preview data")?;
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    reader.limits(limits);
    let image = reader
        .decode()
        .context("Could not decode preview")?
        .into_rgba8();
    ensure!(
        image.dimensions() == (width, height),
        "Incorrect preview dimensions"
    );
    Ok(image)
}

#[cfg(test)]
fn test_feed(inbox: Arc<Inbox>, want: Want, late_at: f64) -> Feed {
    Feed {
        mark: 1,
        want,
        inbox,
        shared: None,
        #[cfg(target_os = "macos")]
        previous: None,
        pixels: None,
        revision: None,
        error: None,
        at: f64::NEG_INFINITY,
        late_at,
        late: false,
        rejected: Cell::new(None),
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn cover_waits_for_the_linux_projector_to_replace_or_blank_the_copy() -> Result<()> {
    use isocast_client::shared::{LocalRing, Surface};

    let ring = LocalRing::new(vec![Surface::rgba(2, 2)?, Surface::rgba(2, 2)?])?;
    let inbox = Arc::new(Inbox::default());
    inbox.slot.lock().unwrap().want = Some(Want::default());
    let mut feeds = Feeds::default();
    feeds.feeds.insert(
        "program".into(),
        test_feed(inbox.clone(), Want::default(), 0.),
    );
    let receive = |color: [u8; 4], revision| -> Result<u32> {
        let slot = ring.take()?.expect("one free slot");
        ring.surfaces()[slot as usize].write(&color.repeat(4), 8, false)?;
        inbox.shared_pixels(Arc::new(ring.frame(slot, revision, Some(revision))))?;
        Ok(slot)
    };
    let private = receive([255, 0, 0, 255], 1)?;
    assert!(feeds.poll(0., &mut Tx::default()));
    assert!(feeds.has_picture("program"));
    feeds.drawn();
    assert_eq!(feeds.revision("program"), Some(1));
    // The receiver is running; the window has stopped drawing.
    let covered = receive([0, 0, 255, 255], 2)?;
    assert_ne!(private, covered, "reused the displayed private slot");
    assert_eq!(ring.take()?, None);
    assert_eq!(feeds.revision("program"), Some(1));
    assert!(feeds.poll(0., &mut Tx::default()));
    assert_eq!(feeds.revision("program"), Some(2));
    flush_releases();
    assert_eq!(ring.take()?, None, "poll is not presentation");
    feeds.drawn();
    flush_releases();
    assert_eq!(ring.take()?, Some(private));
    inbox.push(Update::Lost("stream ended".into()));
    assert!(feeds.poll(0., &mut Tx::default()));
    assert!(!feeds.has_picture("program"));
    flush_releases();
    assert_eq!(ring.take()?, None, "the blank has not drawn yet");
    feeds.drawn();
    flush_releases();
    assert_eq!(ring.take()?, Some(covered));
    Ok(())
}

#[cfg(test)]
#[test]
fn the_displays_clock_runs_only_while_pictures_come() {
    let inbox = Arc::new(Inbox::default());
    inbox.slot.lock().unwrap().want = Some(Want::default());
    let mut feeds = Feeds::default();
    feeds.feeds.insert(
        "program".into(),
        test_feed(inbox.clone(), Want::default(), f64::INFINITY),
    );
    let mut rt = rune::Runtime::new(feeds, |_, _| el(), (100., 100.), rune::Env::new(true, 1.));
    let mut due = |picture: bool, seen: bool| {
        rt.set_live_visible(seen);
        if picture {
            inbox.push(Update::Pixels(RgbaImage::new(2, 2), None, None));
        }
        let now = rt.clock();
        rt.update(|feeds, tx| {
            feeds.poll(now, tx);
        });
        rt.frame(0.);
        let next = Duration::from_secs_f64(NEXT_REFRESH);
        let due = rt.next_wake();
        assert!(due.is_none_or(|wait| !wait.is_zero()), "turns the loop");
        let due = due.is_some_and(|wait| wait <= next);
        rt.frame(1. / 60.);
        due
    };
    assert!(!due(false, true), "nothing has come yet");
    // 30 pictures a second on 60 refreshes: also between two of them.
    for i in 0..12 {
        assert!(due(i % 2 == 0, true), "stopped at refresh {i}");
    }
    let running = (0..30).take_while(|_| due(false, true)).count();
    assert!((3..=7).contains(&running), "ran on for {running} refreshes");
    assert!(!due(false, true));
    assert!(due(true, true), "runs again with the next picture");
    // Pictures still come to a window nobody sees. They ask for nothing.
    for _ in 0..12 {
        assert!(!due(true, false), "ran on behind a closed window");
    }
    assert!(due(true, true), "runs again once it is seen");
}

#[cfg(test)]
#[test]
fn hidden_window_unsubscribes_after_grace_while_visible_projector_keeps_pictures() {
    let make_feed = |feeds: &mut Feeds, wakes: Arc<AtomicUsize>| -> Arc<Inbox> {
        let wake: Waker = Arc::new(move || {
            wakes.fetch_add(1, Ordering::Relaxed);
        });
        feeds.set_waker(wake.clone());
        let want = Want {
            width: 640,
            height: 360,
            fps: 60,
            ..Want::default()
        };
        let inbox = Arc::new(Inbox {
            screen: Screen::new(),
            slot: Mutex::new(Slot {
                want: Some(want),
                wake: Some(wake),
                ..Slot::default()
            }),
            stop: Condvar::new(),
            visible: feeds.visible.clone(),
            paced: feeds.paced.clone(),
            arrived: feeds.arrived.clone(),
        });
        feeds.feeds.insert(
            "program".into(),
            test_feed(inbox.clone(), want, f64::INFINITY),
        );
        inbox
    };

    let main_wakes = Arc::new(AtomicUsize::new(0));
    let proj_wakes = Arc::new(AtomicUsize::new(0));
    let mut main = Feeds::default();
    let mut projector = Feeds::default();
    let main_inbox = make_feed(&mut main, main_wakes.clone());
    let proj_inbox = make_feed(&mut projector, proj_wakes.clone());
    let link = (true, 7);
    main.generation = link.1;
    projector.generation = link.1;

    // Both receive an initial frame while visible.
    main_inbox.push(Update::Pixels(RgbaImage::new(2, 2), Some(1), None));
    proj_inbox.push(Update::Pixels(RgbaImage::new(2, 2), Some(1), None));
    assert_eq!(main_wakes.load(Ordering::Relaxed), 1);
    assert_eq!(proj_wakes.load(Ordering::Relaxed), 1);
    let mut tx = Tx::default();
    assert!(main.poll(0.0, &mut tx));
    assert!(projector.poll(0.0, &mut tx));
    assert!(main.has_picture("program"));
    assert!(projector.has_picture("program"));

    // Main window goes hidden at t=1.0 with an active link; projector stays visible.
    // During grace, main keeps its feed (no flapping) and suppresses wakes.
    main.sync_visible_with_link(&[], false, 1.0, &mut tx, link);
    assert!(!main.is_paced());
    main_inbox.push(Update::Pixels(RgbaImage::new(2, 2), Some(2), None));
    assert_eq!(main.feeds.len(), 1, "grace holds feed during brief cover");
    assert_eq!(
        main_wakes.load(Ordering::Relaxed),
        1,
        "hidden window must not wake during grace"
    );

    // Brief return before AWAY_GRACE expires keeps the feed and gets the latest picture at once.
    let targets = [("program".to_string(), 640, 360, 60)];
    main.sync_visible_with_link(&targets, true, 1.4, &mut tx, link);
    assert!(!main.suspended);
    assert_eq!(main.feeds.len(), 1);
    assert!(main.poll(1.4, &mut tx));
    assert_eq!(main.revision("program"), Some(2));

    // Hide again and verify AWAY_GRACE actually retains the feed until expiry.
    main.sync_visible_with_link(&[], false, 2.0, &mut tx, link);
    assert_eq!(main.feeds.len(), 1, "grace holds feed at t=2.0");
    assert!(!main.suspended);
    main.sync_visible_with_link(&[], false, 2.0 + AWAY_GRACE - 0.05, &mut tx, link);
    assert_eq!(main.feeds.len(), 1, "grace holds feed just before expiry");
    main.sync_visible_with_link(&[], false, 2.0 + AWAY_GRACE + 0.05, &mut tx, link);
    assert!(
        main.feeds.is_empty(),
        "hidden window unsubscribed after grace"
    );
    assert!(main.suspended);
    assert!(
        !main.has_picture("program"),
        "no stale picture retained while hidden"
    );
    assert!(main_inbox.want().is_none(), "receiver thread told to stop");

    // Meanwhile the visible projector kept its feed and still receives frames and wakes.
    assert_eq!(projector.feeds.len(), 1);
    proj_inbox.push(Update::Pixels(RgbaImage::new(2, 2), Some(3), None));
    assert_eq!(proj_wakes.load(Ordering::Relaxed), 2);
    assert!(projector.poll(2.0 + AWAY_GRACE + 0.05, &mut tx));
    assert_eq!(projector.revision("program"), Some(3));

    // Cover drops a hidden feed immediately during AWAY_GRACE, never a visible one.
    projector.drop_if_hidden();
    assert_eq!(projector.feeds.len(), 1);
    projector.sync_visible_with_link(&[], false, 4.0, &mut tx, link);
    assert_eq!(projector.feeds.len(), 1);
    projector.drop_if_hidden();
    assert!(projector.feeds.is_empty());
    assert!(projector.suspended);
    assert!(proj_inbox.want().is_none());
}

#[cfg(test)]
#[test]
fn resize_debounce_and_withdrawn_ring_detection() {
    let t0 = Instant::now();
    let mut debounce = SizeDebounce::new((Some(1280), Some(720)));
    assert_eq!(
        debounce.update((Some(1200), Some(675)), t0, RESIZE_DEBOUNCE),
        None
    );
    assert_eq!(
        debounce.update(
            (Some(1100), Some(618)),
            t0 + Duration::from_millis(80),
            RESIZE_DEBOUNCE
        ),
        None
    );
    assert_eq!(
        debounce.update(
            (Some(1100), Some(618)),
            t0 + Duration::from_millis(180),
            RESIZE_DEBOUNCE
        ),
        None
    );
    assert_eq!(
        debounce.update(
            (Some(1100), Some(618)),
            t0 + Duration::from_millis(200),
            RESIZE_DEBOUNCE
        ),
        Some((Some(1100), Some(618)))
    );
    // Returning to the sent size cancels a pending resize.
    assert_eq!(
        debounce.update(
            (Some(900), Some(506)),
            t0 + Duration::from_millis(210),
            RESIZE_DEBOUNCE
        ),
        None
    );
    assert_eq!(
        debounce.update(
            (Some(1100), Some(618)),
            t0 + Duration::from_millis(220),
            RESIZE_DEBOUNCE
        ),
        None
    );
    // Zero delay (Linux ladder) applies at once.
    assert_eq!(
        debounce.update(
            (Some(640), None),
            t0 + Duration::from_millis(230),
            Duration::ZERO
        ),
        Some((Some(640), None))
    );

    let mac_err =
        anyhow::anyhow!("isocastd refused the token: it was used already or the ring was replaced")
            .context("could not fetch the shared surfaces");
    let lin_err = anyhow::anyhow!("the shared surface service had no ring for that token")
        .context("could not fetch the shared surfaces");
    assert!(is_withdrawn_ring(&mac_err));
    assert!(is_withdrawn_ring(&lin_err));
    assert!(!is_withdrawn_ring(&anyhow::anyhow!("connection reset")));
}

#[cfg(test)]
#[test]
fn linux_width_ladder_respects_resolution_and_updates_live_feed() {
    use PreviewResolution::{View, W960, W1280, W1920};

    for (width, expected) in [
        (16, 480),
        (480, 480),
        (481, 640),
        (640, 640),
        (641, 960),
        (1620, 960),
        (2560, 960),
        (5120, 960),
    ] {
        assert_eq!(linux_shared_width(width, W960), expected, "W960 @ {width}");
    }
    for (width, expected) in [(480, 480), (960, 960), (961, 1280), (2560, 1280)] {
        assert_eq!(
            linux_shared_width(width, W1280),
            expected,
            "W1280 @ {width}"
        );
    }
    for (width, expected) in [(1280, 1280), (1281, 1920), (1620, 1920), (2560, 1920)] {
        assert_eq!(
            linux_shared_width(width, W1920),
            expected,
            "W1920 @ {width}"
        );
    }
    for (width, expected) in [
        (480, 480),
        (640, 640),
        (960, 960),
        (1280, 1280),
        (1620, 1920),
        (1920, 1920),
        (1921, 2560),
        (2560, 2560),
        (3440, 3840),
        (3840, 3840),
        (5120, 3840),
    ] {
        assert_eq!(linux_shared_width(width, View), expected, "View @ {width}");
    }

    let want = Want {
        width: 2560,
        height: 1440,
        fps: 60,
        resolution: W960,
    };
    if cfg!(target_os = "linux") {
        assert_eq!(want.shared_size(), (Some(960), None));
        assert_eq!(
            Want {
                resolution: View,
                ..want
            }
            .shared_size(),
            (Some(2560), None)
        );
    } else {
        assert_eq!(want.shared_size(), (Some(2560), Some(1440)));
    }

    // Changing the resolution updates an existing feed in place so its
    // receiver calls set_size instead of tearing down the subscription.
    let mut feeds = Feeds::default();
    let inbox = Arc::new(Inbox {
        screen: Screen::new(),
        slot: Mutex::new(Slot {
            want: Some(want),
            ..Slot::default()
        }),
        stop: Condvar::new(),
        visible: feeds.visible.clone(),
        paced: feeds.paced.clone(),
        arrived: feeds.arrived.clone(),
    });
    feeds
        .feeds
        .insert("program".into(), test_feed(inbox.clone(), want, PATIENCE));
    let mark = feeds.feeds["program"].mark;
    let targets = [("program".to_string(), 2560, 1440, 60)];
    let mut tx = Tx::default();
    feeds.set_resolution(View);
    feeds.sync_visible_with_link(&targets, true, 1.0, &mut tx, (true, 0));
    assert_eq!(feeds.feeds["program"].mark, mark);
    assert_eq!(inbox.want().unwrap().resolution, View);

    feeds.set_resolution(W1280);
    feeds.sync_visible_with_link(&targets, true, 2.0, &mut tx, (true, 0));
    assert_eq!(inbox.want().unwrap().resolution, W1280);
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn paced_gpu_frames_skip_wakes_and_release_off_thread_after_draw() -> Result<()> {
    use isocast_client::shared::{LocalRing, Surface};

    if on_layers() {
        return Ok(());
    }
    let ring = LocalRing::new(vec![Surface::rgba(16, 16)?, Surface::rgba(16, 16)?])?;
    let wakes = Arc::new(AtomicUsize::new(0));
    let w = wakes.clone();
    let wake: Waker = Arc::new(move || {
        w.fetch_add(1, Ordering::Relaxed);
    });
    let mut feeds = Feeds::default();
    feeds.set_waker(wake.clone());
    let want = Want {
        width: 16,
        height: 16,
        fps: 60,
        ..Want::default()
    };
    let inbox = Arc::new(Inbox {
        screen: Screen::new(),
        slot: Mutex::new(Slot {
            want: Some(want),
            wake: Some(wake),
            ..Slot::default()
        }),
        stop: Condvar::new(),
        visible: feeds.visible.clone(),
        paced: feeds.paced.clone(),
        arrived: feeds.arrived.clone(),
    });
    feeds.feeds.insert(
        "program".into(),
        test_feed(inbox.clone(), want, f64::INFINITY),
    );

    let mut tx = Tx::default();
    let s0 = ring.take()?.expect("slot 0");
    inbox.push(Update::Gpu(Arc::new(ring.frame(s0, 1, Some(1)))));
    assert_eq!(wakes.load(Ordering::Relaxed), 1, "first GPU frame wakes");
    assert!(feeds.poll(0.0, &mut tx));
    assert!(feeds.is_paced());
    feeds.drawn();

    // Subsequent GPU frame while paced skips wake() and holds s0 across poll
    // and into PRESENT_HOLD after drawn().
    let s1 = ring.take()?.expect("slot 1");
    inbox.push(Update::Gpu(Arc::new(ring.frame(s1, 2, Some(1)))));
    assert_eq!(
        wakes.load(Ordering::Relaxed),
        1,
        "paced GPU frame skips wake"
    );
    assert!(!feeds.poll(0.016, &mut tx));
    flush_releases();
    assert_eq!(ring.take()?, None, "s0 held until replacement is drawn");
    feeds.drawn();
    flush_releases();
    assert_eq!(ring.take()?, None, "s0 held across PRESENT_HOLD");
    std::thread::sleep(PRESENT_HOLD + Duration::from_millis(10));
    feeds.poll(0.033, &mut tx);
    flush_releases();
    assert_eq!(ring.take()?, Some(s0), "s0 released without 50 ms stall");

    // Lost always wakes even while paced.
    inbox.push(Update::Lost("ended".into()));
    assert_eq!(wakes.load(Ordering::Relaxed), 2);
    // Dropping the feed clears `want` and `latest` and releases queued frames.
    inbox.push(Update::Gpu(Arc::new(ring.frame(s0, 3, Some(1)))));
    feeds.feeds.clear();
    feeds.release_held();
    assert!(inbox.want().is_none());
    assert!(inbox.slot.lock().unwrap().latest.is_none());
    flush_releases();
    let mut freed = [ring.take()?, ring.take()?];
    freed.sort();
    assert_eq!(freed, [Some(0), Some(1)]);
    Ok(())
}
