//! One subscription per visible target. The receiver owns the connection, rate
//! changes and decoding; the window latches just its newest picture and revision.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use image::{ImageFormat, RgbaImage};
use isocast_client::shared::SharedFrame;
use isocast_client::{Client, DaemonError};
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

#[derive(Default)]
struct Arrived {
    seq: Mutex<u64>,
    changed: Condvar,
    waiters: AtomicUsize,
}

impl Arrived {
    fn notify(&self) {
        if self.waiters.load(Ordering::Acquire) == 0 {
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
    arrived: Arc<Arrived>,
    away_since: Option<f64>,
    suspended: bool,
    generation: u64,
    next_mark: u32,
    changed: bool,
    /// Something is drawn over the picture where a zoomed item shows it.
    follow_zooms: bool,
    /// Linux copies a shared picture into Rune pixels. The window can
    /// stall after polling but before it actually redraws those pixels.
    #[cfg(target_os = "linux")]
    displayed: std::cell::RefCell<Vec<Arc<SharedFrame>>>,
}

impl Default for Feeds {
    fn default() -> Self {
        Self {
            feeds: HashMap::new(),
            wake: None,
            visible: Arc::new(AtomicBool::new(true)),
            arrived: Arc::new(Arrived::default()),
            away_since: None,
            suspended: false,
            generation: 0,
            next_mark: 0,
            changed: false,
            follow_zooms: false,
            #[cfg(target_os = "linux")]
            displayed: std::cell::RefCell::new(Vec::new()),
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Want {
    width: u32,
    height: u32,
    fps: u32,
}

impl Want {
    fn shared_size(self) -> (Option<u32>, Option<u32>) {
        if cfg!(target_os = "linux") {
            // Match the desktop client's width ladder: avoid a fresh shared
            // memory ring and a software scaling pass at every resize tick.
            let step = match self.width {
                ..=480 => 480,
                481..=640 => 640,
                _ => 960,
            };
            (Some(step), None)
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

    pub fn set_visible(&mut self, visible: bool) {
        self.visible.store(visible, Ordering::Relaxed);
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
        self.visible.store(visible, Ordering::Relaxed);
        if visible {
            self.away_since = None;
            tx.cancel_wake(AWAY);
            let resuming = std::mem::take(&mut self.suspended);
            self.sync(targets, now);
            if resuming && !self.feeds.is_empty() && crate::engine::is_local() {
                self.wait_for_first(RESUME_WAIT, now);
            }
            return;
        }
        let (up, generation) = crate::daemon::link();
        if generation != self.generation || !up {
            self.sync(&[], now);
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
            self.sync(&[], now);
            #[cfg(target_os = "linux")]
            self.displayed.borrow_mut().clear();
        }
    }

    fn wait_for_first(&mut self, timeout: Duration, now: f64) {
        struct Waiter<'a>(&'a AtomicUsize);
        impl Drop for Waiter<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Release);
            }
        }
        self.arrived.waiters.fetch_add(1, Ordering::AcqRel);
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

    pub fn sync(&mut self, targets: &[(String, u32, u32, u32)], now: f64) {
        // A watcher can disconnect and reconnect between UI polls. Never
        // carry images, pending writes or sequence numbers across that gap.
        let (up, generation) = crate::daemon::link();
        if generation != self.generation || !up {
            self.changed |= !self.feeds.is_empty();
            self.feeds.clear();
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
                self.wake.clone(),
                self.visible.clone(),
                self.arrived.clone(),
                true,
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
                    self.wake.clone(),
                    self.visible.clone(),
                    self.arrived.clone(),
                    false,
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
        for (key, at) in [(WAKE, due), (BEAT, beat)] {
            if at.is_finite() {
                tx.wake_at_key(key, at);
            } else {
                tx.cancel_wake(key);
            }
        }
        changed
    }

    /// Called only after Rune has drawn a replacement or a blank frame.
    #[cfg(target_os = "linux")]
    pub fn drawn(&self) {
        let mut displayed = self.displayed.borrow_mut();
        displayed.clear();
        displayed.extend(self.feeds.values().filter_map(|feed| feed.shared.clone()));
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

struct Inbox {
    screen: Screen,
    slot: Mutex<Slot>,
    stop: Condvar,
    visible: Arc<AtomicBool>,
    arrived: Arc<Arrived>,
}

impl Default for Inbox {
    fn default() -> Self {
        Self {
            screen: Screen::new(),
            slot: Mutex::default(),
            stop: Condvar::new(),
            visible: Arc::new(AtomicBool::new(true)),
            arrived: Arc::new(Arrived::default()),
        }
    }
}

#[derive(Default)]
struct Slot {
    want: Option<Want>,
    wake: Option<Waker>,
    latest: Option<Update>,
    #[cfg(target_os = "linux")]
    spare: Vec<u8>,
}

impl Feed {
    fn start(
        target: &str,
        mark: u32,
        want: Want,
        wake: Option<Waker>,
        visible: Arc<AtomicBool>,
        arrived: Arc<Arrived>,
        shared: bool,
    ) -> Self {
        let inbox = Arc::new(Inbox {
            screen: Screen::new(),
            slot: Mutex::new(Slot {
                want: Some(want),
                wake,
                ..Slot::default()
            }),
            stop: Condvar::new(),
            visible,
            arrived,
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

    /// Whether anything but the picture itself is new.
    fn poll(
        &mut self,
        now: f64,
        #[cfg_attr(target_os = "linux", allow(unused_variables))] follow_zooms: bool,
    ) -> bool {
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
                self.shared = None;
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
                self.shared = Some(frame);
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
                self.shared = lease;
                self.revision = revision;
                self.error = None;
            }
        }
        true
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.shared = None;
        #[cfg(target_os = "macos")]
        self.inbox.screen.clear();
        let mut slot = self.inbox.slot.lock().unwrap();
        slot.want = None;
        slot.wake = None;
        self.inbox.stop.notify_one();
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
        PixelBuffer::from_io_surface(frame.surface().io_surface(), ColorInfo::default())
            .map(|picture| picture.on_release(move || drop(lease)))
            .and_then(|picture| self.screen.push(picture, frame.time))
            .map_err(anyhow::Error::msg)
    }

    fn push(&self, update: Update) {
        #[cfg(target_os = "macos")]
        let gone = on_layers() && !matches!(update, Update::Gpu(_));
        let (old, wake) = {
            let mut slot = self.slot.lock().unwrap();
            if slot.want.is_none() {
                return;
            }
            let wake = if slot.latest.is_none() && self.visible.load(Ordering::Relaxed) {
                slot.wake.clone()
            } else {
                None
            };
            (slot.latest.replace(update), wake)
        };
        // Returning a shared slot can write to the daemon. Never do it
        // under the lock the window takes.
        drop(old);
        #[cfg(target_os = "macos")]
        if gone {
            self.screen.clear();
        }
        self.arrived.notify();
        if let Some(wake) = wake {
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
            let result = crate::daemon::connect().and_then(|client| {
                if prefer_shared && ready() {
                    attempted_shared = true;
                    self.shared(client, target, &mut received)
                } else {
                    self.stills(client, target, prefer_shared, &mut received)
                }
            });
            let Err(error) = result else { continue };
            if self.want().is_none() {
                return;
            }
            if received {
                delay = RETRY;
                misses = 0;
            }
            self.push(Update::Lost(format!("{error:#}")));
            if attempted_shared {
                // A resize can withdraw an offered ring. Retry transient
                // handoff errors, but skip straight to stills on an old engine.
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
        // The daemon bounds this by the slots in its current and retiring
        // rings. Keep the last reference here so ordinary release IPC and GPU
        // resource destruction run on the receiver, not the window thread.
        // It also keeps a slot until the picture after its replacement comes:
        // the replacement is on screen by then, and Cover counts a slot that
        // is back as one nobody sees. With layers Rune asks the window server
        // when that is, and the engine may be waiting for the slot.
        let mut leases = Vec::<Arc<SharedFrame>>::new();
        while let Some(next) = self.want() {
            leases.retain(|f| Arc::strong_count(f) > 1);
            if next.shared_size() != want.shared_size() {
                let (width, height) = next.shared_size();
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
            if !on_layers() {
                leases.push(frame.clone());
            }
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
        Feed {
            mark: 1,
            want: Want::default(),
            inbox: inbox.clone(),
            shared: None,
            pixels: None,
            revision: None,
            error: None,
            at: f64::NEG_INFINITY,
            late_at: 0.,
            late: false,
            rejected: Cell::new(None),
        },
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
    assert_eq!(ring.take()?, None, "poll is not presentation");
    feeds.drawn();
    assert_eq!(ring.take()?, Some(private));
    inbox.push(Update::Lost("stream ended".into()));
    assert!(feeds.poll(0., &mut Tx::default()));
    assert!(!feeds.has_picture("program"));
    assert_eq!(ring.take()?, None, "the blank has not drawn yet");
    feeds.drawn();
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
        Feed {
            mark: 1,
            want: Want::default(),
            inbox: inbox.clone(),
            shared: None,
            pixels: None,
            revision: None,
            error: None,
            at: f64::NEG_INFINITY,
            late_at: f64::INFINITY,
            late: false,
            rejected: Cell::new(None),
        },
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
        let inbox = Arc::new(Inbox {
            screen: Screen::new(),
            slot: Mutex::new(Slot {
                want: Some(Want {
                    width: 640,
                    height: 360,
                    fps: 60,
                }),
                wake: Some(wake),
                ..Slot::default()
            }),
            stop: Condvar::new(),
            visible: feeds.visible.clone(),
            arrived: feeds.arrived.clone(),
        });
        feeds.feeds.insert(
            "program".into(),
            Feed {
                mark: 1,
                want: Want {
                    width: 640,
                    height: 360,
                    fps: 60,
                },
                inbox: inbox.clone(),
                shared: None,
                pixels: None,
                revision: None,
                error: None,
                at: f64::NEG_INFINITY,
                late_at: f64::INFINITY,
                late: false,
                rejected: Cell::new(None),
            },
        );
        inbox
    };

    let main_wakes = Arc::new(AtomicUsize::new(0));
    let proj_wakes = Arc::new(AtomicUsize::new(0));
    let mut main = Feeds::default();
    let mut projector = Feeds::default();
    let main_inbox = make_feed(&mut main, main_wakes.clone());
    let proj_inbox = make_feed(&mut projector, proj_wakes.clone());
    let (_, link_gen) = crate::daemon::link();
    main.generation = link_gen;
    projector.generation = link_gen;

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

    // Main window goes hidden at t=1.0; projector stays visible.
    // During grace, main keeps its feed (no flapping) and suppresses wakes.
    main.away_since = Some(1.0);
    main.set_visible(false);
    main_inbox.push(Update::Pixels(RgbaImage::new(2, 2), Some(2), None));
    assert_eq!(main.feeds.len(), 1, "grace holds feed during brief cover");
    assert_eq!(
        main_wakes.load(Ordering::Relaxed),
        1,
        "hidden window must not wake during grace"
    );

    // Brief return before AWAY_GRACE expires keeps the feed and gets the latest picture at once.
    main.set_visible(true);
    main.away_since = None;
    assert!(!main.suspended);
    assert!(main.poll(1.4, &mut tx));
    assert_eq!(main.revision("program"), Some(2));

    // Hide again and let AWAY_GRACE expire via sync_visible.
    main.sync_visible(&[], false, 2.0, &mut tx);
    main.sync_visible(&[], false, 2.0 + AWAY_GRACE + 0.05, &mut tx);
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
}
