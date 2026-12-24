//! Browser sources: a web page rendered by WebKit in an offscreen window,
//! snapshotted at the source's frame rate into IOSurface frames.
//!
//! WebKit lives on the main thread, so each page is kept there (see
//! [`crate::run_main_queue`]); the capture handle only holds its id.
//!
//! With audio, a script in the page (`audio.js`) routes its sound into a
//! capture context and posts it here, base64-encoded, instead of playing it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, TryLockError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use block2::{DynBlock, RcBlock};
use dispatch2::{DispatchQueue, DispatchRetained, DispatchTime};
use isocast_engine::{
    AudioSink, BrowserAudioStamper as Stamper, BrowserAudioTiming, BrowserControl, BrowserPage,
    CaptureFormat, FramePool as _, OwnPage, PageLocation, SAMPLE_RATE, Time, VideoSink,
};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{
    ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, class, define_class, exception,
    msg_send, sel,
};
use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSBackingStoreType, NSColor,
    NSImage, NSWindow, NSWindowStyleMask,
};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBlendMode, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo, kCGColorSpaceSRGB,
};
use objc2_foundation::{
    NSASCIIStringEncoding, NSActivityOptions, NSBundle, NSError, NSNumber, NSObject,
    NSObjectNSKeyValueCoding, NSObjectProtocol, NSPoint, NSProcessInfo, NSRect, NSSize, NSString,
    NSURL, NSURLRequest, NSUTF8StringEncoding,
};
use objc2_web_kit::{
    WKAudiovisualMediaTypes, WKScriptMessage, WKScriptMessageHandler, WKSnapshotConfiguration,
    WKUserContentController, WKUserScript, WKUserScriptInjectionTime, WKWebView,
    WKWebViewConfiguration,
};

use crate::frames::{FramePool, PixelBuffer};
use crate::{host_time, on_main_thread};

/// How long setting a page up on the main thread may take (within the
/// engine's 8 s `source_open_timeout` so a timed-out open cleans up here).
const SETUP_TIMEOUT: Duration = Duration::from_secs(7);
/// How long to wait on an unreturned `takeSnapshot` before allowing a new one.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum consecutive snapshot/draw error retries for an `OwnPage` paint.
const MAX_PAINT_RETRIES: u32 = 8;
/// `NSURLErrorCancelled` (normal on reload/unload).
const NS_URL_ERROR_CANCELLED: isize = -999;
/// `WKPermissionDecisionDeny`.
const WK_PERMISSION_DECISION_DENY: isize = 2;
/// `WKInactiveSchedulingPolicyNone` (macOS 14+).
const WK_INACTIVE_SCHEDULING_NONE: isize = 2;
/// `NSWindowSharingNone`.
const NS_WINDOW_SHARING_NONE: usize = 0;
/// `CanJoinAllSpaces | Stationary | IgnoresCycle`.
const NS_WINDOW_OFFSCREEN_BEHAVIOR: usize = (1 << 0) | (1 << 4) | (1 << 6);
/// Burst-tolerant per-page audio IPC caps (well above 192 kHz stereo base64
/// and late-timer bursts, while blocking runaway page floods).
const AUDIO_MSG_RATE: f64 = 500.0;
const AUDIO_BYTE_RATE: f64 = 8.0 * 1024.0 * 1024.0;

/// Parse WebKit's `CFBundleShortVersionString` major number (e.g. `"21624"` or
/// `"22625.1"`).
fn parse_webkit_short_version(raw: &str) -> Option<u32> {
    raw.trim()
        .split('.')
        .next()?
        .parse::<u32>()
        .ok()
        .filter(|&v| v > 0)
}

/// Read the loaded `WebKit.framework`'s `CFBundleShortVersionString` once per
/// process so `audio.js` can match `MTAudioProcessingTap`'s pre-roll (`~100 ms`
/// on WebKit < 22625 vs `~15 ms` on WebKit >= 22625). Logs once and returns
/// `None` (selecting 15 ms) if unreadable.
fn webkit_short_version() -> Option<u32> {
    static VERSION: OnceLock<Option<u32>> = OnceLock::new();
    *VERSION.get_or_init(|| {
        let key = NSString::from_str("CFBundleShortVersionString");
        let bundle = unsafe { NSBundle::bundleForClass(WKWebView::class()) };
        let raw = bundle
            .objectForInfoDictionaryKey(&key)
            .and_then(|v| v.downcast::<NSString>().ok())
            .map(|s| s.to_string());
        let parsed = raw.as_deref().and_then(parse_webkit_short_version);
        if parsed.is_none() {
            isocast_diagnostics::diagnostic!("warn";
                "isocastd: could not read WebKit CFBundleShortVersionString ({raw:?}); using 15 ms media delay"
            );
        }
        parsed
    })
}

/// The script that captures a page's sound, prefixed with Apple WebKit's
/// framework version for `createMediaElementSource` (`MTAudioProcessingTap`)
/// pre-roll compensation.
fn audio_script_source() -> &'static str {
    static SCRIPT: OnceLock<String> = OnceLock::new();
    SCRIPT.get_or_init(|| {
        let version_js = match webkit_short_version() {
            Some(v) => v.to_string(),
            None => "null".to_string(),
        };
        format!(
            "window.__isocastAppleWebKit = true;\n\
             window.__isocastAppleWebKitVersion = {version_js};\n\
             window.webkit.messageHandlers.isocastAudio.postMessage('48000:');\n\
             {}",
            include_str!("audio.js")
        )
    })
}

/// The message handler `audio.js` posts to.
const AUDIO_HANDLER: &str = "isocastAudio";
/// The message handler Isocast's own pages post to ([`OwnPage`]).
const PAGE_HANDLER: &str = "isocastPage";

const AUDIO_RATES: std::ops::RangeInclusive<u32> = 8_000..=192_000;
const FRAME_BYTES: usize = 2 * size_of::<f32>();

static NEXT_PAGE: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// The pages being rendered, on the main thread. Stored in `Rc` so callers
    /// never hold a `RefCell` borrow across WebKit calls.
    static PAGES: RefCell<HashMap<u64, Rc<Page>>> = RefCell::new(HashMap::new());
}

/// Parks the macOS browser snapshot pacer thread on a condvar while the page
/// is unloaded instead of waking at `fps` to dispatch no-op main-queue ticks.
/// Uses `std::sync` (not `parking_lot`) for macOS priority inheritance.
struct PacerGate {
    state: Mutex<PacerState>,
    changed: Condvar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PacerState {
    parked: bool,
    stopped: bool,
}

impl PacerGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(PacerState {
                parked: false,
                stopped: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn park(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).parked = true;
    }

    fn unpark(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.parked {
            state.parked = false;
            self.changed.notify_all();
        }
    }

    fn stop(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.stopped = true;
        self.changed.notify_all();
    }

    fn is_parked(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).parked
    }

    fn is_stopped(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).stopped
    }

    /// Block while parked; returns `false` once stopped, `true` when active.
    fn wait_active(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while state.parked && !state.stopped {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        !state.stopped
    }
}

/// A page on the main thread: its window, view and snapshot state.
struct Page {
    window: Retained<NSWindow>,
    web: Retained<WKWebView>,
    address: Retained<NSURL>,
    /// Isocast's own self-contained page (only needs read access to itself).
    own_page: bool,
    snapshotter: Rc<Snapshotter>,
    audio: Option<Retained<PageAudio>>,
    /// Retained because `WKWebView`'s `navigationDelegate` and `UIDelegate`
    /// properties are weak.
    _delegate: Retained<PageDelegate>,
    /// Prevents App Nap / timer throttling while the page is loaded, without
    /// blocking idle system sleep.
    activity: RefCell<Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>>,
    /// Whether the page is loaded, or unloaded while it isn't shown.
    loaded: Rc<Cell<bool>>,
    /// An empty frame has been sent since the page was unloaded.
    cleared: Rc<Cell<bool>>,
    /// Incremented on every load/unload transition so stale in-flight
    /// snapshots cannot overwrite the empty frame sent on unload.
    generation: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
    pacer: Arc<PacerGate>,
}

/// When one of Isocast's own pages needs pictures taken: it says when what it
/// draws changes, and a picture is taken after the last change.
struct Painting {
    /// Host time (nanoseconds) until which frames keep being taken.
    until: AtomicI64,
    /// Changed since a picture was last begun.
    changed: AtomicBool,
    /// Consecutive snapshot/draw errors since the last good frame or paint.
    errors: AtomicU32,
}

impl Painting {
    fn retry(&self, pacer: &PacerGate, is_error: bool) {
        if is_error && self.errors.fetch_add(1, Ordering::AcqRel) >= MAX_PAINT_RETRIES {
            return;
        }
        self.changed.store(true, Ordering::Release);
        pacer.unpark();
    }
}

fn begin_activity() -> Retained<ProtocolObject<dyn NSObjectProtocol>> {
    let options = NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
        | NSActivityOptions::LatencyCritical;
    NSProcessInfo::processInfo()
        .beginActivityWithOptions_reason(options, &NSString::from_str("Isocast browser source"))
}

impl Page {
    fn end_activity(&self) {
        if let Some(activity) = self.activity.borrow_mut().take() {
            // SAFETY: `activity` came from `beginActivityWithOptions_reason`.
            unsafe { NSProcessInfo::processInfo().endActivity(&activity) };
        }
    }

    fn load(&self) {
        if self.address.isFileURL() {
            // A user overlay may load sibling assets next to it; Isocast's own
            // pages are self-contained and only need access to the file itself.
            let scope = if self.own_page {
                self.address.clone()
            } else {
                self.address
                    .URLByDeletingLastPathComponent()
                    .unwrap_or_else(|| self.address.clone())
            };
            unsafe {
                self.web
                    .loadFileURL_allowingReadAccessToURL(&self.address, &scope)
            };
        } else {
            let request = NSURLRequest::requestWithURL(&self.address);
            unsafe { self.web.loadRequest(&request) };
        }
    }

    /// Load the page again, bypassing the cache, if it is loaded.
    fn refresh(&self) {
        if self.loaded.get() {
            unsafe { self.web.reloadFromOrigin() };
        }
    }

    /// Reload after WebKit's WebContent process terminated.
    fn reload_after_crash(&self) {
        if self.closed.load(Ordering::SeqCst) || !self.loaded.get() {
            return;
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.snapshotter.in_flight.set(None);
        self.load();
        if let Some(painting) = &self.snapshotter.painting {
            painting.errors.store(0, Ordering::Release);
            painting.changed.store(true, Ordering::Release);
        }
        self.pacer.unpark();
    }

    /// Unload the page, leaving an empty frame and parking the snapshot pacer,
    /// or load it again and unpark the pacer immediately.
    fn set_loaded(&self, loaded: bool) {
        if self.loaded.replace(loaded) == loaded {
            return;
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.snapshotter.in_flight.set(None);
        if loaded {
            self.activity
                .borrow_mut()
                .get_or_insert_with(begin_activity);
            self.cleared.set(false);
            self.load();
            self.pacer.unpark();
        } else {
            self.end_activity();
            self.cleared.set(false);
            unsafe { self.web.loadHTMLString_baseURL(&NSString::new(), None) };
            if self.snapshotter.clear_if_needed() {
                self.pacer.park();
            }
        }
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        self.pacer.stop();
        self.end_activity();
        if let Some(audio) = self.audio.take() {
            audio.flush(crate::host_time());
        }
        // Detach delegates, stop loading, and drop message handlers (which
        // hold the audio sink) before closing the window.
        unsafe {
            let none: *const AnyObject = ptr::null();
            let _: () = msg_send![&*self.web, setNavigationDelegate: none];
            let _: () = msg_send![&*self.web, setUIDelegate: none];
            let _: () = msg_send![&*self.web, stopLoading];
            self.web
                .configuration()
                .userContentController()
                .removeAllScriptMessageHandlers()
        };
        self.window.close();
    }
}

/// Control of a page from other threads.
struct PageControl {
    id: u64,
}

impl PageControl {
    fn with_page(&self, action: impl FnOnce(&Page) + Send + 'static) {
        let id = self.id;
        on_main_thread(SETUP_TIMEOUT, move || {
            let page = PAGES.with(|pages| pages.borrow().get(&id).cloned());
            if let Some(page) = page {
                action(&page);
            }
        });
    }
}

impl BrowserControl for PageControl {
    fn refresh(&self) {
        self.with_page(Page::refresh);
    }

    fn set_loaded(&self, loaded: bool) {
        self.with_page(move |page| page.set_loaded(loaded));
    }
}

/// A running browser source. Dropping it closes the page.
pub struct BrowserCapture {
    id: u64,
    closed: Arc<AtomicBool>,
    pacer: Arc<PacerGate>,
}

impl Drop for BrowserCapture {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        self.pacer.stop();
        let id = self.id;
        on_main_thread(SETUP_TIMEOUT, move || {
            let removed = PAGES.with(|pages| pages.borrow_mut().remove(&id));
            drop(removed);
        });
    }
}

/// Start rendering `page`.
pub fn capture_browser(
    page: &BrowserPage<'_>,
    sink: VideoSink<PixelBuffer>,
    audio: Option<AudioSink>,
) -> Result<(BrowserCapture, CaptureFormat, Arc<dyn BrowserControl>)> {
    let (width, height, fps) = (page.width, page.height, page.fps);
    let pool = FramePool::new(width, height)?;
    let id = NEXT_PAGE.fetch_add(1, Ordering::Relaxed);
    let location = match page.location {
        PageLocation::Url(url) => Location::Url(url.to_string()),
        PageLocation::File(path) => Location::File(path.to_string_lossy().into_owned()),
    };
    let css = page.css.to_string();
    let own = page.own.clone();
    let sink = Arc::new(sink);
    let closed = Arc::new(AtomicBool::new(false));
    let pacer = Arc::new(PacerGate::new());
    let page_closed = closed.clone();
    let page_pacer = pacer.clone();
    // The pool moves to the main thread, where frames are drawn.
    let pool = Mutex::new(Some(pool));
    let setup = on_main_thread(SETUP_TIMEOUT, move || -> Result<()> {
        if page_closed.load(Ordering::SeqCst) {
            bail!("browser source closed before setup");
        }
        let mtm = MainThreadMarker::new().context("not on the main thread")?;
        let pool = pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .context("set up twice")?;
        let page = open_page(
            mtm,
            id,
            &location,
            &css,
            width,
            height,
            fps,
            pool,
            sink,
            audio,
            own,
            page_closed.clone(),
            page_pacer,
        )?;
        if page_closed.load(Ordering::SeqCst) {
            drop(page);
            bail!("browser source closed during setup");
        }
        PAGES.with(|pages| pages.borrow_mut().insert(id, Rc::new(page)));
        Ok(())
    });
    let Some(setup) = setup else {
        closed.store(true, Ordering::SeqCst);
        pacer.stop();
        DispatchQueue::main().exec_async(move || {
            let removed = PAGES.with(|pages| pages.borrow_mut().remove(&id));
            drop(removed);
        });
        bail!("the main thread did not answer; browser sources need the daemon");
    };
    setup?;
    // Owned before spawning the pacer so a spawn error removes the page.
    let capture = BrowserCapture {
        id,
        closed: closed.clone(),
        pacer: pacer.clone(),
    };
    let pacer_closed = closed;
    let pacer_gate = pacer;
    let tick_fps = fps.max(1);
    let timeline_epoch = page.epoch.clone();
    std::thread::Builder::new()
        .name(format!("browser-pacer-{id}"))
        .spawn(move || {
            // SAFETY: sets only the calling thread's own QoS class so snapshot
            // ticks and their main-queue dispatches avoid default-QoS stalls.
            unsafe {
                libc::pthread_set_qos_class_self_np(
                    libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
                    0,
                );
            }
            let mut schedule = SnapshotSchedule::new(host_time(), tick_fps);
            loop {
                if !pacer_gate.wait_active() {
                    break;
                }
                let grid = timeline_epoch.as_ref().and_then(|cell| cell.get().copied());
                let deadline = schedule.next_deadline(host_time(), grid);
                crate::pacing::sleep_until(deadline);
                if pacer_closed.load(Ordering::SeqCst) || pacer_gate.is_stopped() {
                    break;
                }
                if pacer_gate.is_parked() {
                    continue;
                }
                let tick_closed = pacer_closed.clone();
                DispatchQueue::main().exec_async(move || {
                    if tick_closed.load(Ordering::SeqCst) {
                        return;
                    }
                    let snapshotter =
                        PAGES.with(|pages| pages.borrow().get(&id).map(|p| p.snapshotter.clone()));
                    if let Some(snapshotter) = snapshotter
                        && let Some(mtm) = MainThreadMarker::new()
                    {
                        snapshotter.tick(mtm);
                    }
                });
            }
        })
        .context("starting browser snapshot pacer")?;
    Ok((
        capture,
        CaptureFormat { width, height, fps },
        Arc::new(PageControl { id }),
    ))
}

/// [`PageLocation`] that can cross to the main thread.
enum Location {
    Url(String),
    File(String),
}

fn grid_deadline(grid: Time, slot: i64, fps: u32) -> Time {
    let half_ns = 500_000_000i128 / i128::from(fps);
    let offset_ns = slot as i128 * 1_000_000_000 / i128::from(fps) + half_ns;
    Time::from_nanos((grid.as_nanos() as i128 + offset_ns) as i64)
}

/// Paces browser snapshots at `fps`, phase-aligning to `grid + 1 / (2 * fps)`
/// once the session timeline's epoch is known so each snapshot's `captured`
/// timestamp (`request_time - 1 / (2 * fps)`) lands on the recorder slot
/// boundary (`grid.add_ticks(k, fps)`) plus main-queue dispatch latency.
struct SnapshotSchedule {
    fps: u32,
    fallback_origin: Time,
    fallback_step: u64,
    aligned: Option<(Time, i64)>,
}

impl SnapshotSchedule {
    fn new(origin: Time, fps: u32) -> Self {
        Self {
            fps: fps.max(1),
            fallback_origin: origin,
            fallback_step: 0,
            aligned: None,
        }
    }

    fn next_deadline(&mut self, now: Time, grid: Option<Time>) -> Time {
        if self.aligned.is_none()
            && let Some(g) = grid
        {
            let min_next = now + Duration::from_nanos(250_000_000 / u64::from(self.fps));
            let mut slot = min_next.ticks_since(g, self.fps) - 2;
            while grid_deadline(g, slot, self.fps) < min_next {
                slot += 1;
            }
            self.aligned = Some((g, slot));
        }
        if let Some((g, ref mut slot)) = self.aligned {
            let mut target = grid_deadline(g, *slot, self.fps);
            *slot += 1;
            if target <= now {
                let mut jump = now.ticks_since(g, self.fps) - 1;
                while grid_deadline(g, jump, self.fps) <= now {
                    jump += 1;
                }
                target = grid_deadline(g, jump, self.fps);
                *slot = jump + 1;
            }
            target
        } else {
            self.fallback_step += 1;
            let mut target = self.fallback_origin.add_ticks(self.fallback_step, self.fps);
            if target <= now {
                let mut jump = now.ticks_since(self.fallback_origin, self.fps).max(1) as u64;
                while self.fallback_origin.add_ticks(jump, self.fps) <= now {
                    jump += 1;
                }
                self.fallback_step = jump;
                target = self.fallback_origin.add_ticks(jump, self.fps);
            }
            target
        }
    }
}

fn set_kvc_bool(target: &NSObject, key: &str, value: bool) {
    let result = exception::catch(AssertUnwindSafe(|| unsafe {
        target.setValue_forKey(Some(&NSNumber::new_bool(value)), &NSString::from_str(key));
    }));
    if let Err(err) = result {
        isocast_diagnostics::diagnostic!("warn";
            "isocastd: WebKit rejected KVC key {key:?}: {err:?}"
        );
    }
}

/// Refuse granting WebKit sibling-file read access to `/` or the user's home
/// folder, and flag broad user folders (`Downloads`, `Desktop`, `Documents`)
/// for a warning without breaking sibling-asset overlays stored there.
fn check_file_folder(path: &Path, home: Option<&Path>) -> Result<Option<&'static str>> {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let Some(parent) = resolved.parent() else {
        bail!(
            "browser source file {} has no parent folder",
            path.display()
        );
    };
    let folder = parent
        .canonicalize()
        .unwrap_or_else(|_| parent.to_path_buf());
    if folder == Path::new("/") {
        bail!(
            "browser source cannot load {} directly from /; put the page in its own folder so sibling files stay unreadable",
            path.display()
        );
    }
    if let Some(home) = home {
        if folder == home {
            bail!(
                "browser source cannot load {} directly from your home folder; put the page in its own folder so sibling files stay unreadable",
                path.display()
            );
        }
        for sensitive in ["Downloads", "Desktop", "Documents"] {
            if folder == home.join(sensitive) {
                return Ok(Some(sensitive));
            }
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn open_page(
    mtm: MainThreadMarker,
    id: u64,
    location: &Location,
    css: &str,
    width: u32,
    height: u32,
    fps: u32,
    pool: FramePool,
    sink: Arc<VideoSink<PixelBuffer>>,
    audio: Option<AudioSink>,
    own: Option<OwnPage>,
    closed: Arc<AtomicBool>,
    pacer: Arc<PacerGate>,
) -> Result<Page> {
    let address = match location {
        Location::Url(url) => NSURL::URLWithString(&NSString::from_str(url))
            .with_context(|| format!("{url:?} is not a URL"))?,
        Location::File(path) => NSURL::fileURLWithPath(&NSString::from_str(path)),
    };
    let own_page = own.is_some();
    let is_file = address.isFileURL();
    if is_file && !own_page {
        let raw = address
            .path()
            .context("browser source file URL has no path")?
            .to_string();
        let home = crate::plugin::user_home();
        if let Some(folder) = check_file_folder(Path::new(&raw), home.as_deref())? {
            isocast_diagnostics::diagnostic!("warn";
                "isocastd: browser source loads from ~/{folder}; WebKit can read sibling files there (move the overlay into its own subfolder to isolate it)"
            );
        }
    }
    let config = unsafe { WKWebViewConfiguration::new(mtm) };
    // Media plays without a click, as in OBS.
    unsafe { config.setMediaTypesRequiringUserActionForPlayback(WKAudiovisualMediaTypes::None) };
    // Isolate Isocast's own pages (e.g. chat) from user overlays' cookies and
    // persistent storage.
    if own_page {
        let store: Option<Retained<AnyObject>> =
            unsafe { msg_send![class!(WKWebsiteDataStore), nonPersistentDataStore] };
        if let Some(store) = store {
            let _: () = unsafe { msg_send![&*config, setWebsiteDataStore: &*store] };
        }
    }
    let prefs = unsafe { config.preferences() };
    // Keep offscreen WebKit helpers out of background RunningBoard throttling
    // (macOS 14+ public API) and page-visibility process suppression.
    let scheduling = sel!(setInactiveSchedulingPolicy:);
    let has_scheduling: bool = unsafe { msg_send![&*prefs, respondsToSelector: scheduling] };
    if has_scheduling {
        let _: () =
            unsafe { msg_send![&*prefs, setInactiveSchedulingPolicy: WK_INACTIVE_SCHEDULING_NONE] };
    }
    let suppression = sel!(_setPageVisibilityBasedProcessSuppressionEnabled:);
    let has_suppression: bool = unsafe { msg_send![&*prefs, respondsToSelector: suppression] };
    if has_suppression {
        let _: () =
            unsafe { msg_send![&*prefs, _setPageVisibilityBasedProcessSuppressionEnabled: false] };
    }
    // A user's local page may fetch sibling files, as in OBS; keep it off for
    // remote URLs and Isocast's own self-contained pages.
    if is_file && !own_page {
        set_kvc_bool(&prefs, "allowFileAccessFromFileURLs", true);
    }
    let loaded = Rc::new(Cell::new(true));
    let page_audio = if let Some(sink) = audio {
        let controller = unsafe { config.userContentController() };
        let handler = PageAudio::new(mtm, sink, loaded.clone());
        unsafe {
            controller.addScriptMessageHandler_name(
                ProtocolObject::from_ref(&*handler),
                &NSString::from_str(AUDIO_HANDLER),
            );
            let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
                WKUserScript::alloc(mtm),
                &NSString::from_str(audio_script_source()),
                WKUserScriptInjectionTime::AtDocumentStart,
                true,
            );
            controller.addUserScript(&script);
        }
        Some(handler)
    } else {
        None
    };
    let painting = own.map(|own| {
        let painting = Arc::new(Painting {
            until: AtomicI64::new(host_time().as_nanos()),
            changed: AtomicBool::new(true),
            errors: AtomicU32::new(0),
        });
        let handler = PageMessages::new(mtm, own, painting.clone(), pacer.clone());
        unsafe {
            config.userContentController().addScriptMessageHandler_name(
                ProtocolObject::from_ref(&*handler),
                &NSString::from_str(PAGE_HANDLER),
            );
        }
        painting
    });
    // The custom CSS, added once the document is there.
    if !css.trim().is_empty() {
        let quoted = serde_json_string(css);
        let source = format!(
            "(function(){{var s=document.createElement('style');s.textContent={quoted};\
             (document.head||document.documentElement).appendChild(s);}})();"
        );
        let script = unsafe {
            WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
                WKUserScript::alloc(mtm),
                &NSString::from_str(&source),
                WKUserScriptInjectionTime::AtDocumentEnd,
                true,
            )
        };
        unsafe { config.userContentController().addUserScript(&script) };
    }
    let frame = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(width.into(), height.into()),
    );
    let web =
        unsafe { WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &config) };
    // Transparent where the page doesn't paint.
    set_kvc_bool(&web, "drawsBackground", false);
    let delegate = PageDelegate::new(mtm, id, closed.clone());
    unsafe {
        let del: *const AnyObject = Retained::as_ptr(&delegate).cast();
        let _: () = msg_send![&*web, setNavigationDelegate: del];
        let _: () = msg_send![&*web, setUIDelegate: del];
    }
    // Off screen, so nobody sees it; WebKit is told to keep painting.
    let window_frame = NSRect::new(
        NSPoint::new(-20_000.0, -20_000.0),
        NSSize::new(width.into(), height.into()),
    );
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            window_frame,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    unsafe {
        window.setReleasedWhenClosed(false);
        let _: () = msg_send![&*window, setSharingType: NS_WINDOW_SHARING_NONE];
        let _: () = msg_send![&*window, setIgnoresMouseEvents: true];
        let _: () = msg_send![&*window, setCollectionBehavior: NS_WINDOW_OFFSCREEN_BEHAVIOR];
    }
    window.setOpaque(false);
    window.setBackgroundColor(Some(&NSColor::clearColor()));
    // Pages look the same whether this Mac is in light or dark mode
    // (`prefers-color-scheme` is light, a page's default).
    window.setAppearance(NSAppearance::appearanceNamed(unsafe { NSAppearanceNameAqua }).as_deref());
    window.setContentView(Some(&web));
    window.orderFrontRegardless();
    let occlusion = sel!(_setWindowOcclusionDetectionEnabled:);
    let responds: bool = unsafe { msg_send![&*web, respondsToSelector: occlusion] };
    if responds {
        let _: () = unsafe { msg_send![&*web, _setWindowOcclusionDetectionEnabled: false] };
    }

    // Snapshot at the source's frame rate once the page has loaded, skipping a
    // tick while a snapshot is in flight (no back-to-back retry on slow hosts).
    // Video reference point: `host_time()` when `takeSnapshotWithConfiguration`
    // is requested minus half of the snapshot polling interval (`1 / (2 * fps)`).
    let cleared = Rc::new(Cell::new(false));
    let generation = Arc::new(AtomicU64::new(0));
    let snapshotter = Rc::new(Snapshotter {
        web: web.clone(),
        window: window.clone(),
        width,
        height,
        half_interval: Duration::from_nanos(500_000_000 / u64::from(fps.max(1))),
        loaded: loaded.clone(),
        cleared: cleared.clone(),
        generation: generation.clone(),
        closed: closed.clone(),
        pacer: pacer.clone(),
        in_flight: Cell::new(None),
        next_seq: Cell::new(0),
        pending_draws: Arc::new(AtomicUsize::new(0)),
        reported: Arc::new(AtomicBool::new(false)),
        last_frame: Cell::new(None),
        painting,
        pool: Arc::new(Mutex::new(pool)),
        emit: Arc::new(Mutex::new(())),
        draw_queue: crate::interactive_queue("dev.isocast.browser-draw"),
        sink,
    });
    let page = Page {
        window,
        web,
        address,
        own_page,
        snapshotter,
        audio: page_audio,
        _delegate: delegate,
        activity: RefCell::new(Some(begin_activity())),
        loaded,
        cleared,
        generation,
        closed,
        pacer,
    };
    page.load();
    Ok(page)
}

/// Immutable `CGImage` handed from the main thread to the serial draw queue.
struct SendImage(Retained<CGImage>);
// SAFETY: `CGImage` is immutable and safe to read across threads once retained.
unsafe impl Send for SendImage {}
impl SendImage {
    fn as_image(&self) -> &CGImage {
        &self.0
    }
}

/// Cached sRGB colour space shared by browser snapshot rasterisation.
struct SendColorSpace(CFRetained<CGColorSpace>);
// SAFETY: `CGColorSpace` is immutable and thread-safe once created.
unsafe impl Send for SendColorSpace {}
unsafe impl Sync for SendColorSpace {}

fn srgb_space() -> Option<&'static CGColorSpace> {
    static SRGB: OnceLock<Option<SendColorSpace>> = OnceLock::new();
    SRGB.get_or_init(|| {
        CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
            .or_else(CGColorSpace::new_device_rgb)
            .map(SendColorSpace)
    })
    .as_ref()
    .map(|space| &*space.0)
}

struct DrawGuard(Arc<AtomicUsize>);
impl Drop for DrawGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

struct Snapshotter {
    web: Retained<WKWebView>,
    window: Retained<NSWindow>,
    width: u32,
    height: u32,
    half_interval: Duration,
    loaded: Rc<Cell<bool>>,
    cleared: Rc<Cell<bool>>,
    generation: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
    pacer: Arc<PacerGate>,
    /// Sequence id and start time of the currently in-flight snapshot.
    in_flight: Cell<Option<(u64, Time)>>,
    next_seq: Cell<u64>,
    pending_draws: Arc<AtomicUsize>,
    reported: Arc<AtomicBool>,
    last_frame: Cell<Option<Time>>,
    /// For Isocast's own pages; others may change at any time.
    painting: Option<Arc<Painting>>,
    pool: Arc<Mutex<FramePool>>,
    /// Orders `generation` checks and `sink.frame` calls between `draw_queue`
    /// and `clear_if_needed` so a stale snapshot never follows an empty frame.
    emit: Arc<Mutex<()>>,
    draw_queue: DispatchRetained<DispatchQueue>,
    sink: Arc<VideoSink<PixelBuffer>>,
}

impl Snapshotter {
    fn next_stamp(&self, raw: Time) -> Time {
        let stamped = self
            .last_frame
            .get()
            .map_or(raw, |prev| raw.max(prev + Duration::from_nanos(1)));
        self.last_frame.set(Some(stamped));
        stamped
    }

    fn report_error(reported: &AtomicBool, err: &anyhow::Error) {
        if !reported.swap(true, Ordering::AcqRel) {
            isocast_diagnostics::diagnostic!("warn";
                "isocastd: browser source snapshot failed: {err:#}"
            );
        }
    }

    /// Emit one transparent empty frame after unload so the compositor clears
    /// the last picture. Returns `true` once cleared (or already cleared).
    fn clear_if_needed(&self) -> bool {
        if self.cleared.get() {
            return true;
        }
        let mut pool = match self.pool.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(err)) => err.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        let empty = pool.draw(&mut |pixels, _| pixels.fill(0));
        drop(pool);
        if let Ok(Some(frame)) = empty {
            let _guard = self.emit.lock().unwrap_or_else(|e| e.into_inner());
            if !self.closed.load(Ordering::SeqCst) && !self.loaded.get() {
                self.cleared.set(true);
                (self.sink.frame)(frame, self.next_stamp(host_time()));
            }
            return true;
        }
        false
    }

    fn tick(self: &Rc<Self>, mtm: MainThreadMarker) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        if !self.loaded.get() {
            if self.clear_if_needed() {
                self.pacer.park();
            }
            return;
        }
        let now = host_time();
        if let Some((_, started)) = self.in_flight.get() {
            if now.saturating_since(started) < SNAPSHOT_TIMEOUT {
                return;
            }
            self.in_flight.set(None);
            if let Some(painting) = &self.painting {
                painting.changed.store(true, Ordering::Release);
            }
            Self::report_error(&self.reported, &anyhow!("snapshot timed out"));
        }
        if self.pending_draws.load(Ordering::Acquire) >= 2 || unsafe { self.web.isLoading() } {
            return;
        }
        if let Some(painting) = &self.painting
            && !painting.changed.swap(false, Ordering::AcqRel)
            && now.as_nanos() > painting.until.load(Ordering::Acquire)
        {
            // Nothing to draw until the page says so; re-check after parking
            // in case the draw queue concurrently queued a retry.
            self.pacer.park();
            if painting.changed.load(Ordering::Acquire) {
                self.pacer.unpark();
            }
            return;
        }
        let seq = self.next_seq.get().wrapping_add(1);
        self.next_seq.set(seq);
        self.in_flight.set(Some((seq, now)));
        let config = unsafe { WKSnapshotConfiguration::new(mtm) };
        // One snapshot pixel per frame pixel, whatever the window's
        // backing scale (2 on Retina screens, which costs four times
        // as much to draw and then to scale down).
        let scale = self.window.backingScaleFactor();
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let points = f64::from(self.width) / scale;
        unsafe { config.setSnapshotWidth(Some(&NSNumber::new_f64(points))) };
        let captured = self.next_stamp(host_time() - self.half_interval);
        let generation = self.generation.load(Ordering::SeqCst);
        let weak = Rc::downgrade(self);
        let done = RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
            let Some(state) = weak.upgrade() else {
                return;
            };
            if state.in_flight.get().map(|(s, _)| s) != Some(seq) {
                return;
            }
            state.in_flight.set(None);
            if state.closed.load(Ordering::SeqCst)
                || !state.loaded.get()
                || state.generation.load(Ordering::SeqCst) != generation
            {
                return;
            }
            let cg_image = match unsafe { image.as_ref() } {
                Some(image) => unsafe {
                    image.CGImageForProposedRect_context_hints(ptr::null_mut(), None, None)
                }
                .ok_or_else(|| anyhow!("the snapshot has no bitmap")),
                None => Err(match unsafe { error.as_ref() } {
                    Some(error) => anyhow!("{}", error.localizedDescription()),
                    None => anyhow!("no picture"),
                }),
            };
            let cg_image = match cg_image {
                Ok(img) => SendImage(img),
                Err(err) => {
                    Self::report_error(&state.reported, &err);
                    if let Some(painting) = &state.painting {
                        painting.retry(&state.pacer, true);
                    }
                    return;
                }
            };
            state.pending_draws.fetch_add(1, Ordering::AcqRel);
            let guard = DrawGuard(state.pending_draws.clone());
            let pool = state.pool.clone();
            let emit = state.emit.clone();
            let sink = state.sink.clone();
            let closed = state.closed.clone();
            let gen_cell = state.generation.clone();
            let reported = state.reported.clone();
            let painting = state.painting.clone();
            let pacer = state.pacer.clone();
            let (width, height) = (state.width, state.height);
            state.draw_queue.exec_async(move || {
                let _guard = guard;
                autoreleasepool(|_| {
                    if closed.load(Ordering::SeqCst)
                        || gen_cell.load(Ordering::SeqCst) != generation
                    {
                        return;
                    }
                    let drawn = {
                        let mut pool = pool.lock().unwrap_or_else(|e| e.into_inner());
                        draw_cg(&mut pool, cg_image.as_image(), width, height)
                    };
                    match drawn {
                        Ok(Some(frame)) => {
                            let _emit = emit.lock().unwrap_or_else(|e| e.into_inner());
                            if !closed.load(Ordering::SeqCst)
                                && gen_cell.load(Ordering::SeqCst) == generation
                            {
                                (sink.frame)(frame, captured);
                                if let Some(painting) = &painting {
                                    painting.errors.store(0, Ordering::Release);
                                }
                            }
                        }
                        // The pool is out of frames: retry for `OwnPage`.
                        Ok(None) => {
                            if let Some(painting) = &painting {
                                painting.retry(&pacer, false);
                            }
                        }
                        Err(err) => {
                            Self::report_error(&reported, &err);
                            if let Some(painting) = &painting {
                                painting.retry(&pacer, true);
                            }
                        }
                    }
                });
            });
        });
        unsafe {
            self.web
                .takeSnapshotWithConfiguration_completionHandler(Some(&config), &done)
        };
    }
}

/// Draw a snapshot `CGImage` into a frame from `pool`, scaled to
/// `width`×`height`, with straight alpha.
fn draw_cg(
    pool: &mut FramePool,
    cg_image: &CGImage,
    width: u32,
    height: u32,
) -> Result<Option<PixelBuffer>> {
    let mut failed = None;
    let space = srgb_space();
    let frame = pool.draw(&mut |pixels, stride| {
        let info = CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
        let context = unsafe {
            CGBitmapContextCreate(
                pixels.as_mut_ptr().cast(),
                width as usize,
                height as usize,
                8,
                stride,
                space,
                info,
            )
        };
        let Some(context) = context else {
            failed = Some(anyhow!("could not draw the snapshot"));
            return;
        };
        let rect = objc2_core_foundation::CGRect::new(
            objc2_core_foundation::CGPoint::new(0.0, 0.0),
            objc2_core_foundation::CGSize::new(width.into(), height.into()),
        );
        // Copy overwrites every pixel (including transparent ones) in one pass.
        CGContext::set_blend_mode(Some(&context), CGBlendMode::Copy);
        CGContext::draw_image(Some(&context), rect, Some(cg_image));
        drop(context);
        // Frames carry straight alpha.
        for row in pixels.chunks_mut(stride).take(height as usize) {
            for pixel in row[..width as usize * 4].as_chunks_mut::<4>().0 {
                let a = u32::from(pixel[3]);
                if a != 0 && a != 255 {
                    for c in &mut pixel[..3] {
                        *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
                    }
                }
            }
        }
    })?;
    if let Some(err) = failed {
        bail!(err);
    }
    Ok(frame)
}

/// `text` as a JavaScript string literal.
fn serde_json_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '<' => out.push_str("\\u003c"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Whether `message` was posted by the page's main frame (not a subframe).
fn is_main_frame(message: &WKScriptMessage) -> bool {
    let frame: Option<Retained<AnyObject>> = unsafe { msg_send![message, frameInfo] };
    frame.is_some_and(|frame| -> bool { unsafe { msg_send![&*frame, isMainFrame] } })
}

/// Token-bucket limiter for `isocastAudio` IPC messages.
struct AudioRateLimiter {
    last: Option<Time>,
    msgs: f64,
    bytes: f64,
}

impl Default for AudioRateLimiter {
    fn default() -> Self {
        Self {
            last: None,
            msgs: AUDIO_MSG_RATE,
            bytes: AUDIO_BYTE_RATE,
        }
    }
}

impl AudioRateLimiter {
    fn allow(&mut self, now: Time, len: usize) -> bool {
        if let Some(prev) = self.last {
            let dt = now.saturating_since(prev).as_secs_f64().clamp(0.0, 10.0);
            self.msgs = (self.msgs + dt * AUDIO_MSG_RATE).min(AUDIO_MSG_RATE);
            self.bytes = (self.bytes + dt * AUDIO_BYTE_RATE).min(AUDIO_BYTE_RATE);
        }
        self.last = Some(self.last.map_or(now, |prev| prev.max(now)));
        let cost = len as f64;
        if self.msgs < 1.0 || self.bytes < cost {
            return false;
        }
        self.msgs -= 1.0;
        self.bytes -= cost;
        true
    }
}

struct PageDelegateIvars {
    id: u64,
    closed: Arc<AtomicBool>,
    crashes: Cell<u32>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and PageDelegate
    // doesn't implement Drop. Implements the optional `WKNavigationDelegate`
    // and `WKUIDelegate` selectors WebKit probes via `respondsToSelector:`
    // (those protocol features aren't enabled in `objc2-web-kit`).
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "IsocastPageDelegate"]
    #[ivars = PageDelegateIvars]
    struct PageDelegate;

    unsafe impl NSObjectProtocol for PageDelegate {}

    impl PageDelegate {
        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn did_fail_provisional(
            &self,
            _web: &WKWebView,
            _nav: *mut AnyObject,
            error: &NSError,
        ) {
            if error.code() != NS_URL_ERROR_CANCELLED {
                isocast_diagnostics::diagnostic!("warn";
                    "isocastd: browser source failed to load: {}",
                    error.localizedDescription()
                );
            }
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn did_fail(&self, _web: &WKWebView, _nav: *mut AnyObject, error: &NSError) {
            if error.code() != NS_URL_ERROR_CANCELLED {
                isocast_diagnostics::diagnostic!("warn";
                    "isocastd: browser source navigation failed: {}",
                    error.localizedDescription()
                );
            }
        }

        #[unsafe(method(webView:didFinishNavigation:))]
        fn did_finish(&self, _web: &WKWebView, _nav: *mut AnyObject) {
            self.ivars().crashes.set(0);
        }

        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn did_terminate(&self, _web: &WKWebView) {
            let id = self.ivars().id;
            let closed = self.ivars().closed.clone();
            if closed.load(Ordering::SeqCst) {
                return;
            }
            let attempt = self.ivars().crashes.get();
            self.ivars().crashes.set(attempt.saturating_add(1));
            let secs = 1u64.checked_shl(attempt.min(5)).unwrap_or(30).min(30);
            isocast_diagnostics::diagnostic!("warn";
                "isocastd: browser source WebContent process terminated; reloading in {secs} s"
            );
            let when = DispatchTime::try_from(Duration::from_secs(secs))
                .unwrap_or(DispatchTime::NOW);
            let _ = DispatchQueue::main().after(when, move || {
                if closed.load(Ordering::SeqCst) {
                    return;
                }
                let page = PAGES.with(|pages| pages.borrow().get(&id).cloned());
                if let Some(page) = page {
                    page.reload_after_crash();
                }
            });
        }

        #[unsafe(method(webView:requestMediaCapturePermissionForOrigin:initiatedByFrame:type:decisionHandler:))]
        fn request_media_capture(
            &self,
            _web: &WKWebView,
            _origin: &AnyObject,
            _frame: &AnyObject,
            _kind: isize,
            handler: &DynBlock<dyn Fn(isize)>,
        ) {
            // Browser overlays must never capture the user's camera or mic.
            handler.call((WK_PERMISSION_DECISION_DENY,));
        }
    }
);

impl PageDelegate {
    fn new(mtm: MainThreadMarker, id: u64, closed: Arc<AtomicBool>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(PageDelegateIvars {
            id,
            closed,
            crashes: Cell::new(0),
        });
        unsafe { msg_send![super(this), init] }
    }
}

/// Where a page's audio messages go: decoded, stamped and delivered.
struct PageAudioIvars {
    sink: AudioSink,
    loaded: Rc<Cell<bool>>,
    stamper: RefCell<Stamper>,
    resampler: RefCell<Resampler>,
    limiter: RefCell<AudioRateLimiter>,
    reported: Cell<bool>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and PageAudio
    // doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "IsocastPageAudio"]
    #[ivars = PageAudioIvars]
    struct PageAudio;

    unsafe impl NSObjectProtocol for PageAudio {}

    unsafe impl WKScriptMessageHandler for PageAudio {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn did_receive(&self, _controller: &WKUserContentController, message: &WKScriptMessage) {
            if !self.ivars().loaded.get() || !is_main_frame(message) {
                return;
            }
            let now = crate::host_time();
            let wall_us = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|d| u64::try_from(d.as_micros()).ok());
            let body = unsafe { message.body() };
            let decoded = match body.downcast::<NSString>() {
                Ok(text) => {
                    if !self.ivars().limiter.borrow_mut().allow(now, text.length()) {
                        return;
                    }
                    decode(&text)
                }
                Err(_) => Err(anyhow!("not a string")),
            };
            match decoded {
                Ok((rate, timing, samples)) => {
                    // The document-start script sends an empty first record.
                    // Ordered with its audio, even on page-initiated reload.
                    if samples.is_empty() {
                        self.flush(now);
                        self.ivars().stamper.replace(Default::default());
                        self.ivars().resampler.replace(Default::default());
                        return;
                    }
                    let samples = self.ivars().resampler.borrow_mut().run(rate, samples);
                    let frames = samples.len() / 2;
                    if frames > 0
                        && let Some((at, gap)) = self
                            .ivars()
                            .stamper
                            .borrow_mut()
                            .stamp_timed(frames, timing, wall_us, now)
                    {
                        if let Some(gap) = gap {
                            (self.ivars().sink.report_gap)(at, gap);
                        }
                        (self.ivars().sink.samples)(&samples, at);
                    }
                }
                Err(err) => {
                    if !self.ivars().reported.replace(true) {
                        isocast_diagnostics::diagnostic!("warn";
                            "isocastd: a browser source sent unreadable audio: {err:#}"
                        );
                    }
                }
            }
        }
    }
);

impl PageAudio {
    fn new(mtm: MainThreadMarker, sink: AudioSink, loaded: Rc<Cell<bool>>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(PageAudioIvars {
            sink,
            loaded,
            stamper: RefCell::new(Stamper::default()),
            resampler: RefCell::new(Resampler::default()),
            limiter: RefCell::new(AudioRateLimiter::default()),
            reported: Cell::new(false),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn flush(&self, now: Time) {
        let pending = self.ivars().stamper.borrow_mut().finish(now);
        if let Some((until, gap)) = pending {
            (self.ivars().sink.report_gap)(until, gap);
        }
    }
}

struct PageMessagesIvars {
    own: OwnPage,
    painting: Arc<Painting>,
    pacer: Arc<PacerGate>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and PageMessages
    // doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "IsocastPageMessages"]
    #[ivars = PageMessagesIvars]
    struct PageMessages;

    unsafe impl NSObjectProtocol for PageMessages {}

    unsafe impl WKScriptMessageHandler for PageMessages {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn did_receive(&self, _controller: &WKUserContentController, message: &WKScriptMessage) {
            if !is_main_frame(message) {
                return;
            }
            let Ok(text) = unsafe { message.body() }.downcast::<NSString>() else {
                return;
            };
            let Some(text) = bounded_utf8(&text, OwnPage::MESSAGE) else {
                return;
            };
            let ivars = self.ivars();
            if let Some(paint) = OwnPage::paint(&text) {
                let until = host_time() + paint;
                ivars
                    .painting
                    .until
                    .fetch_max(until.as_nanos(), Ordering::AcqRel);
                ivars.painting.errors.store(0, Ordering::Release);
                ivars.painting.changed.store(true, Ordering::Release);
                ivars.pacer.unpark();
            } else {
                (ivars.own.0)(&text);
            }
        }
    }
);

impl PageMessages {
    fn new(
        mtm: MainThreadMarker,
        own: OwnPage,
        painting: Arc<Painting>,
        pacer: Arc<PacerGate>,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(PageMessagesIvars {
            own,
            painting,
            pacer,
        });
        unsafe { msg_send![super(this), init] }
    }
}

/// Copy `text` only if its UTF-8 encoding fits within `max_bytes`.
fn bounded_utf8(text: &NSString, max_bytes: usize) -> Option<String> {
    let utf16_len = text.length();
    if utf16_len > max_bytes {
        return None;
    }
    let utf8_len = text.lengthOfBytesUsingEncoding(NSUTF8StringEncoding);
    if utf8_len > max_bytes || (utf16_len > 0 && utf8_len == 0) {
        return None;
    }
    let owned = text.to_string();
    (owned.len() <= max_bytes).then_some(owned)
}

/// A message from `audio.js`: `RATE[(@|+)END_US]:BASE64`, the base64 of
/// interleaved stereo 32-bit floats.
fn decode(message: &NSString) -> Result<(u32, BrowserAudioTiming, Vec<f32>)> {
    // Bound the native string before copying it. RATE (u32), optional
    // separator + u64 microseconds, colon and padded base64 are ASCII.
    let max_bytes = *AUDIO_RATES.end() as usize * FRAME_BYTES;
    let max_len = 32 + max_bytes.div_ceil(3) * 4;
    if message.length() > max_len {
        bail!("oversized browser audio message");
    }
    if !message.canBeConvertedToEncoding(NSASCIIStringEncoding) {
        bail!("browser audio message is not ASCII");
    }
    let message = message.to_string();
    if message.len() > max_len || !message.is_ascii() {
        bail!("oversized or non-ASCII browser audio message");
    }
    let (head, data) = message.split_once(':').context("no sample rate")?;
    let (rate, timing) = if let Some((rate, end_us)) = head.split_once('@') {
        (
            rate.parse().context("bad sample rate")?,
            BrowserAudioTiming::Continuous {
                end_us: end_us.parse().context("bad audio timestamp")?,
            },
        )
    } else if let Some((rate, end_us)) = head.split_once('+') {
        (
            rate.parse().context("bad sample rate")?,
            BrowserAudioTiming::Resumed {
                end_us: end_us.parse().context("bad audio timestamp")?,
            },
        )
    } else {
        (
            head.parse().context("bad sample rate")?,
            BrowserAudioTiming::Arrival,
        )
    };
    if !AUDIO_RATES.contains(&rate) {
        bail!("unsupported browser audio rate {rate} Hz (accepted: {AUDIO_RATES:?} Hz)");
    }
    let second = rate as usize * FRAME_BYTES;
    if data.len() > second.div_ceil(3) * 4 {
        bail!("browser audio exceeds one second at {rate} Hz");
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(data)?;
    if bytes.len() > second || !bytes.len().is_multiple_of(FRAME_BYTES) {
        bail!("expected whole stereo frames and at most one second of browser audio");
    }
    let samples = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    Ok((rate, timing, samples))
}

/// Linear resampling of interleaved stereo to [`SAMPLE_RATE`], for pages
/// whose capture context runs at another rate.
#[derive(Default)]
struct Resampler {
    /// Position of the next output frame, in input frames after `last`.
    position: f64,
    last: [f32; 2],
}

impl Resampler {
    fn run(&mut self, rate: u32, samples: Vec<f32>) -> Vec<f32> {
        let input = samples.as_chunks::<2>().0;
        if rate == SAMPLE_RATE || input.is_empty() {
            return samples;
        }
        let step = f64::from(rate) / f64::from(SAMPLE_RATE);
        let last = self.last;
        // Frame -1 is the previous chunk's last.
        let frame = |i: isize| if i < 0 { last } else { input[i as usize] };
        let mut out = Vec::with_capacity((input.len() as f64 / step) as usize * 2 + 2);
        while self.position < (input.len() - 1) as f64 {
            let i = self.position.floor();
            let t = (self.position - i) as f32;
            let (a, b) = (frame(i as isize), frame(i as isize + 1));
            out.extend([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]);
            self.position += step;
        }
        self.position -= input.len() as f64;
        self.last = input[input.len() - 1];
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_decode_to_samples() {
        let samples = [0.5f32, -0.25, 1.0, 0.0];
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let message = format!(
            "44100:{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        );
        let (rate, timing, decoded) = decode(&NSString::from_str(&message)).unwrap();
        assert_eq!(timing, BrowserAudioTiming::Arrival);
        assert_eq!(decoded, samples);
        let mut resampler = Resampler::default();
        let out = resampler.run(rate, decoded);
        assert_eq!(out.len(), 4);
        assert_eq!(&out[..2], &samples[..2]);
        assert!((out[2] - 0.959375).abs() < 1e-6);
        assert!((out[3] - -0.0203125).abs() < 1e-6);
        let timed = message.replacen("44100:", "48000+75000:", 1);
        let (rate, timing, decoded) = decode(&NSString::from_str(&timed)).unwrap();
        assert_eq!(timing, BrowserAudioTiming::Resumed { end_us: 75_000 });
        assert_eq!(resampler.run(rate, decoded), samples);
        assert!(decode(&NSString::from_str("48000@bad:")).is_err());
        assert!(decode(&NSString::from_str("no rate")).is_err());
    }

    #[test]
    fn browser_audio_bounds_apply_before_resampling() {
        let message = |rate, bytes| {
            let data = base64::engine::general_purpose::STANDARD.encode(vec![0; bytes]);
            NSString::from_str(&format!("{rate}:{data}"))
        };
        for rate in [0, 1, 7_999, 192_001, u32::MAX] {
            assert!(decode(&message(rate, FRAME_BYTES)).is_err(), "{rate} Hz");
        }
        for rate in [8_000, 192_000] {
            let second = rate as usize * FRAME_BYTES;
            assert_eq!(decode(&message(rate, second)).unwrap().2.len(), second / 4);
            assert!(decode(&message(rate, second + FRAME_BYTES)).is_err());
        }
        // One extra byte can fit within the same padded base64 length.
        assert!(decode(&message(8_000, 64_001)).is_err());
        assert!(decode(&message(48_000, FRAME_BYTES - 1)).is_err());
    }

    #[test]
    fn bursts_are_stamped_back_to_back_until_they_drift() {
        let ms = |n: i64| isocast_engine::Time::from_nanos(n * 1_000_000);
        let mut stamper = Stamper::default();
        // 480 frames (10 ms) arriving at 100 ms: made at 90 ms.
        assert_eq!(stamper.stamp(480, ms(100)), (ms(90), None));
        // The next arrives 30 ms late but follows on.
        assert_eq!(stamper.stamp(480, ms(140)), (ms(100), None));
        // One 500 ms later starts again from when it arrived.
        assert_eq!(stamper.stamp(480, ms(640)), (ms(630), None));
    }

    #[test]
    fn resampling_is_continuous_across_chunks() {
        let mut resampler = Resampler::default();
        // A ramp at 24 kHz comes out at 48 kHz with points in between.
        let ramp: Vec<f32> = (0..200).flat_map(|i| [i as f32, i as f32]).collect();
        let mut out = Vec::new();
        for chunk in ramp.chunks(50) {
            out.extend(resampler.run(24_000, chunk.to_vec()));
        }
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        assert!((396..=400).contains(&left.len()), "{} frames", left.len());
        for pair in left.windows(2) {
            assert!((pair[1] - pair[0] - 0.5).abs() < 1e-4, "{pair:?}");
        }
        // 48 kHz passes through untouched.
        assert_eq!(resampler.run(48_000, vec![1.0, 2.0]), vec![1.0, 2.0]);
    }

    #[test]
    fn suspend_race_keeps_resumed_tag_for_post_gap_chunk() {
        // Exercise the real audio.js + serialized worklet module when
        // suspend() sends 'pause' while pre-suspend quanta continue to arrive
        // (both a full chunk and a partial tail) before the >=30 ms gap.
        let harness = r#"
const chars = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
globalThis.btoa = bytes => {
  let out = '';
  for (let i = 0; i < bytes.length; i += 3) {
    const a = bytes.charCodeAt(i);
    const b = i + 1 < bytes.length ? bytes.charCodeAt(i + 1) : 0;
    const c = i + 2 < bytes.length ? bytes.charCodeAt(i + 2) : 0;
    const n = (a << 16) | (b << 8) | c;
    out += chars[(n >> 18) & 63] + chars[(n >> 12) & 63]
      + (i + 1 < bytes.length ? chars[(n >> 6) & 63] : '=')
      + (i + 2 < bytes.length ? chars[n & 63] : '=');
  }
  return out;
};
let clockMs = 1_000_000;
Date.now = () => clockMs;
globalThis.sampleRate = 48000;
const sent = [];
let WorkletClass, workletInstance;
globalThis.AudioWorkletProcessor = class {
  constructor() {
    this.port = { onmessage: null, postMessage: msg => this._toMain?.(msg) };
  }
};
globalThis.registerProcessor = (_name, cls) => { WorkletClass = cls; };
class AudioNode { connect(t) { return t; } disconnect() {} }
class AudioDestinationNode extends AudioNode { constructor(ctx) { super(); this.context = ctx; } }
class FakeAudioContext {
  constructor() {
    this.state = 'running';
    this.sampleRate = 48000;
    this.baseLatency = 0.01;
    this.outputLatency = 0.04;
    this.destination = new AudioDestinationNode(this);
    this._listeners = [];
    this.audioWorklet = {
      addModule: url => {
        eval(decodeURIComponent(url.slice('data:text/javascript,'.length)));
        return Promise.resolve();
      }
    };
  }
  createGain() { const n = new AudioNode(); n.gain = { value: 1 }; return n; }
  createDelay() { const n = new AudioNode(); n.delayTime = { value: 0 }; return n; }
  createOscillator() { const n = new AudioNode(); n.start = () => {}; n.stop = () => {}; return n; }
  createMediaElementSource() { return new AudioNode(); }
  addEventListener(_e, fn) { this._listeners.push(fn); }
  suspend() { this.state = 'suspended'; this._listeners.forEach(f => f()); }
  resume() { this.state = 'running'; this._listeners.forEach(f => f()); }
}
globalThis.AudioNode = AudioNode;
globalThis.AudioDestinationNode = AudioDestinationNode;
globalThis.HTMLMediaElement = class { play() {} };
globalThis.AudioWorkletNode = class extends AudioNode {
  constructor() {
    super();
    workletInstance = new WorkletClass();
    this.port = {
      onmessage: null,
      postMessage: data => workletInstance.port.onmessage?.({ data }),
    };
    workletInstance._toMain = data => this.port.onmessage?.({ data });
  }
};
globalThis.document = { addEventListener: () => {} };
globalThis.console = { info: () => {}, warn: () => {} };
globalThis.window = globalThis;
globalThis.AudioContext = FakeAudioContext;
globalThis.webkit = { messageHandlers: { isocastAudio: { postMessage: m => { sent.push(m); } } } };
"#;
        let driver = r#"
ObjC.import('Foundation');
(async () => {
  const ctx = new AudioContext();
  const osc = new AudioNode();
  osc.connect(ctx.destination);
  await Promise.resolve();
  await Promise.resolve();
  const q = new Float32Array(128).fill(0.25);
  function step(n, dt = 3) {
    for (let i = 0; i < n; i++) {
      clockMs += dt;
      workletInstance.process([[q, q]]);
    }
  }
  // WebKit can issue a silent quantum 43 ms before regular processing.
  // Keep all 128 samples, without making that quantum the clock origin.
  const quiet = new Float32Array(128);
  clockMs -= 40;
  workletInstance.process([[quiet, quiet]]);
  clockMs += 43;
  step(9); // 1280 frames: 1 full chunk + 256 partial frames before suspend.
  // suspend() sends 'pause', flushing the 256-frame partial, THEN 9 more
  // pre-suspend quanta (1 full 1024-frame chunk + 128 partial frames) still
  // run before the audio thread actually halts for 75 ms.
  ctx.suspend();
  step(9);
  // Now the audio thread halts for 75 ms, resumes, and renders 10 quanta.
  clockMs += 75;
  ctx.resume();
  workletInstance.process([[q, q]]);
  step(9);
  // Also exercise late 'pause' (posted at suspend before the 75 ms pause,
  // delivered to the worklet 1 quantum after the >=30 ms gap): still tags '+'.
  const pauseSentMs = clockMs;
  clockMs += 75;
  workletInstance.process([[q, q]]);
  workletInstance.port.onmessage({ data: { type: 'pause', at: pauseSentMs } });
  step(8);
  // Exercise an involuntary >=30 ms render hiccup 1 quantum BEFORE suspend(),
  // followed by a 75 ms suspend: pauseArmed must stay armed for the real suspend.
  clockMs += 35;
  workletInstance.process([[q, q]]);
  clockMs += 3;
  ctx.suspend();
  clockMs += 75;
  ctx.resume();
  step(8);
  const data = $(JSON.stringify(sent) + '\n').dataUsingEncoding($.NSUTF8StringEncoding);
  $.NSFileHandle.fileHandleWithStandardOutput.writeData(data);
})();
"#;
        let script = format!("{harness}\n{}\n{driver}", include_str!("audio.js"));
        let output = std::process::Command::new("/usr/bin/osascript")
            .args(["-l", "JavaScript", "-e", &script])
            .output()
            .expect("osascript runs JavaScriptCore");
        assert!(
            output.status.success(),
            "osascript failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let first_line = std::str::from_utf8(&output.stdout)
            .expect("UTF-8")
            .lines()
            .next()
            .expect("JSON line");
        let messages: Vec<String> =
            serde_json::from_str(first_line).expect("JSON array of messages");
        let mut stamper = Stamper::default();
        let mut decoded_runs = Vec::new();
        for (i, text) in messages.iter().enumerate() {
            let (_rate, timing, samples) = decode(&NSString::from_str(text)).unwrap();
            let frames = samples.len() / 2;
            let end_us = match timing {
                BrowserAudioTiming::Continuous { end_us }
                | BrowserAudioTiming::Resumed { end_us } => end_us,
                BrowserAudioTiming::Arrival => panic!("expected timed chunk: {text}"),
            };
            // Deliver in three ~130 ms late IPC bursts (within MAX_LAG = 195 ms).
            let arrival_us = if i <= 4 {
                1_000_160_000
            } else if i <= 6 {
                1_000_260_000
            } else {
                1_000_420_000
            };
            let now = isocast_engine::Time::from_nanos(arrival_us as i64 * 1_000);
            let (at, gap) = stamper
                .stamp_timed(frames, timing, Some(arrival_us), now)
                .expect("burst within MAX_LAG retained");
            assert_eq!(gap, None, "unexpected dropout on {timing:?}");
            decoded_runs.push((
                matches!(timing, BrowserAudioTiming::Resumed { .. }),
                frames,
                at,
                end_us,
            ));
        }
        // Chunks 0..4 are pre-suspend (1024, 256, 1024, 128 frames): all Continuous,
        // with chunk 0's end_us shifted +50 ms (baseLatency 10 ms + outputLatency 40 ms).
        // Chunk 4 is post-resume #1 (Resumed), chunk 5 is its 256-frame tail, chunk 6
        // is post-resume #2 (late 'pause', Resumed), chunks 7..9 are the 128-frame tail
        // flushed at the 35 ms hiccup and the 128-frame hiccup quantum flushed on suspend
        // (both Continuous), and chunk 9 is post-resume #3 (Resumed).
        assert_eq!(decoded_runs[0].1, 1024);
        assert_eq!(decoded_runs[0].3, 1_000_074_000);
        let flags: Vec<bool> = decoded_runs.iter().map(|r| r.0).collect();
        assert_eq!(
            flags,
            [
                false, false, false, false, true, false, true, false, false, true
            ],
            "{decoded_runs:?}"
        );
        for (pre, post, expected) in [(3, 4, 70..=80), (5, 6, 70..=80), (8, 9, 105..=120)] {
            let pre_end = decoded_runs[pre]
                .2
                .add_ticks(decoded_runs[pre].1 as u64, SAMPLE_RATE);
            let hole_ms = decoded_runs[post].2.saturating_since(pre_end).as_millis();
            assert!(
                expected.contains(&hole_ms),
                "expected {expected:?} ms hole at {pre}->{post}, got {hole_ms} ms ({decoded_runs:?})"
            );
        }
    }

    #[test]
    fn webkit_version_parses_and_selects_expected_media_delay() {
        assert_eq!(parse_webkit_short_version("21624"), Some(21_624));
        assert_eq!(parse_webkit_short_version("21624.5.1.11.3"), Some(21_624));
        assert_eq!(parse_webkit_short_version("22625"), Some(22_625));
        assert_eq!(parse_webkit_short_version(" 22625.1.29 "), Some(22_625));
        assert_eq!(parse_webkit_short_version(""), None);
        assert_eq!(parse_webkit_short_version("0"), None);
        assert_eq!(parse_webkit_short_version("unknown"), None);

        let live = webkit_short_version();
        assert!(
            live.is_some_and(|v| v >= 18_000),
            "expected readable WebKit CFBundleShortVersionString on macOS, got {live:?}"
        );

        let probe_delay = |apple_webkit: bool, version_js: &str| -> Vec<f64> {
            let preamble = format!(
                r#"
ObjC.import('Foundation');
const delays = [];
class AudioNode {{ connect(t) {{ return t; }} disconnect() {{}} }}
class AudioDestinationNode extends AudioNode {{ constructor(ctx) {{ super(); this.context = ctx; }} }}
class FakeAudioContext {{
  constructor() {{
    this.state = 'running';
    this.sampleRate = 48000;
    this.baseLatency = 0.00267;
    this.outputLatency = 0.01;
    this.destination = new AudioDestinationNode(this);
    this.audioWorklet = {{ addModule: () => new Promise(() => {{}}) }};
  }}
  createGain() {{ const n = new AudioNode(); n.gain = {{ value: 1 }}; return n; }}
  createDelay() {{
    const d = {{ value: 0 }};
    delays.push(d);
    const n = new AudioNode();
    n.delayTime = d;
    return n;
  }}
  createOscillator() {{ const n = new AudioNode(); n.start = () => {{}}; n.stop = () => {{}}; return n; }}
  createMediaElementSource() {{ return new AudioNode(); }}
  addEventListener() {{}}
  suspend() {{}}
  resume() {{}}
}}
globalThis.AudioNode = AudioNode;
globalThis.AudioDestinationNode = AudioDestinationNode;
globalThis.HTMLMediaElement = class {{ play() {{}} }};
globalThis.document = {{ addEventListener: () => {{}} }};
globalThis.console = {{ info: () => {{}}, warn: () => {{}} }};
globalThis.window = globalThis;
globalThis.AudioContext = FakeAudioContext;
globalThis.webkit = {{ messageHandlers: {{ isocastAudio: {{ postMessage: () => {{}} }} }} }};
globalThis.__isocastAppleWebKit = {apple_webkit};
globalThis.__isocastAppleWebKitVersion = {version_js};
"#
            );
            let tail = r#"
if ('__isocastAppleWebKitVersion' in window) {
  throw new Error('__isocastAppleWebKitVersion was not deleted');
}
const ctx = new AudioContext();
ctx.createMediaElementSource({});
const out = JSON.stringify(delays.map(d => d.value)) + '\n';
$.NSFileHandle.fileHandleWithStandardOutput.writeData($(out).dataUsingEncoding($.NSUTF8StringEncoding));
"#;
            let script = format!("{preamble}\n{}\n{tail}", include_str!("audio.js"));
            let output = std::process::Command::new("/usr/bin/osascript")
                .args(["-l", "JavaScript", "-e", &script])
                .output()
                .expect("osascript runs JavaScriptCore");
            assert!(
                output.status.success(),
                "osascript failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice(output.stdout.trim_ascii()).expect("JSON delays")
        };

        assert_eq!(probe_delay(true, "21624"), vec![0.1]);
        assert_eq!(probe_delay(true, "22624"), vec![0.1]);
        assert_eq!(probe_delay(true, "22625"), vec![0.015]);
        assert_eq!(probe_delay(true, "null"), vec![0.015]);
        assert_eq!(probe_delay(true, "undefined"), vec![0.015]);
        assert_eq!(probe_delay(false, "21624"), Vec::<f64>::new());
    }

    #[test]
    fn snapshot_schedule_aligns_to_timeline_half_slot_grid() {
        let ms = |n: i64| Time::from_nanos(n * 1_000_000);
        let mut sched = SnapshotSchedule::new(ms(100), 30);
        // Before `grid` is known, warmup ticks follow `fallback_origin` at 30 Hz.
        let d1 = sched.next_deadline(ms(100), None);
        assert_eq!(d1, ms(100).add_ticks(1, 30));
        // Once `grid` is set (including slightly in the future for START_DELAY),
        // deadlines lock to `grid.add_ticks(k, 30) + 1 / (2 * 30)` without double-ticking.
        let grid = ms(210);
        let d2 = sched.next_deadline(ms(167), Some(grid));
        assert!(d2 >= ms(175), "handoff fired too soon: {d2:?}");
        assert_eq!(d2, grid_deadline(grid, -1, 30));
        for k in 0..10i64 {
            let now = grid_deadline(grid, k - 1, 30) + Duration::from_micros(200);
            let dk = sched.next_deadline(now, Some(grid));
            let expected = grid.add_ticks(k as u64, 30) + Duration::from_nanos(500_000_000 / 30);
            assert!(
                (dk.as_nanos() - expected.as_nanos()).abs() <= 1,
                "slot {k}: got {dk:?}, expected {expected:?}"
            );
        }
        // A multi-hour stall jumps in O(1) to the next future half-slot without bursting.
        let stalled_now = grid + Duration::from_secs(8 * 3_600);
        let after_stall = sched.next_deadline(stalled_now, Some(grid));
        assert!(after_stall > stalled_now);
        assert!(after_stall <= stalled_now + Duration::from_secs(1) / 30);
    }

    #[test]
    fn pacer_gate_parks_without_spinning_and_wakes_on_unpark_or_stop() {
        let gate = Arc::new(PacerGate::new());
        let ticks = Arc::new(AtomicU64::new(0));
        let (tx, rx) = std::sync::mpsc::channel();

        // Park before starting the worker so it blocks inside wait_active().
        gate.park();
        let worker = {
            let (gate, ticks) = (gate.clone(), ticks.clone());
            std::thread::spawn(move || {
                let _ = tx.send(());
                while gate.wait_active() {
                    ticks.fetch_add(1, Ordering::SeqCst);
                    // Re-park after each wake so the test verifies one wake per unpark.
                    gate.park();
                }
            })
        };
        rx.recv_timeout(Duration::from_secs(1)).unwrap();

        // While parked, the thread must not spin or advance ticks.
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(
            ticks.load(Ordering::SeqCst),
            0,
            "parked pacer must not wake"
        );

        // Unpark wakes the thread immediately.
        let started = std::time::Instant::now();
        gate.unpark();
        while ticks.load(Ordering::SeqCst) < 1 {
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "pacer did not wake on unpark"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "unpark wake took {:?}",
            started.elapsed()
        );

        // After re-parking, ticks stay at 1 with zero spinning.
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(ticks.load(Ordering::SeqCst), 1);

        // Stop wakes a parked thread immediately so drop never hangs.
        let stopping = std::time::Instant::now();
        gate.stop();
        worker.join().unwrap();
        assert!(
            stopping.elapsed() < Duration::from_millis(200),
            "stop wake took {:?}",
            stopping.elapsed()
        );
        assert_eq!(ticks.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn browser_security_guards_and_rate_limiter() {
        // Non-ASCII audio messages are rejected before base64 decoding.
        assert!(decode(&NSString::from_str("48000:éééé")).is_err());
        // `bounded_utf8` enforces UTF-8 bytes, not UTF-16 code units.
        assert_eq!(
            bounded_utf8(&NSString::from_str("€€"), 6).as_deref(),
            Some("€€")
        );
        assert_eq!(bounded_utf8(&NSString::from_str("€€"), 5), None);
        assert_eq!(
            bounded_utf8(&NSString::from_str(""), 0).as_deref(),
            Some("")
        );
        // File-URL folder policy refuses `/` and `~`, warns on broad folders,
        // and permits dedicated subfolders.
        let home = Path::new("/Users/alex");
        assert!(check_file_folder(Path::new("/overlay.html"), Some(home)).is_err());
        assert!(check_file_folder(Path::new("/Users/alex/overlay.html"), Some(home)).is_err());
        assert_eq!(
            check_file_folder(Path::new("/Users/alex/Downloads/overlay.html"), Some(home)).unwrap(),
            Some("Downloads")
        );
        assert_eq!(
            check_file_folder(Path::new("/Users/alex/Downloads/ov/index.html"), Some(home))
                .unwrap(),
            None
        );
        assert_eq!(
            check_file_folder(Path::new("/private/tmp/run-1/gap.html"), Some(home)).unwrap(),
            None
        );
        // Rate limiter allows a 24-chunk burst (like `browser_audio_gap`),
        // caps floods, and refills over time.
        let mut limiter = AudioRateLimiter::default();
        let t0 = Time::from_nanos(1_000_000_000);
        for _ in 0..24 {
            assert!(limiter.allow(t0, 16_000));
        }
        assert!(!limiter.allow(t0, 9 * 1024 * 1024));
        let mut allowed = 0;
        for _ in 0..600 {
            if limiter.allow(t0, 10) {
                allowed += 1;
            }
        }
        assert_eq!(allowed, 500 - 24);
        assert!(limiter.allow(t0 + Duration::from_secs(1), 16_000));
    }
}
