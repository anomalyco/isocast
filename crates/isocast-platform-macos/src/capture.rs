//! Display capture with ScreenCaptureKit.

use std::sync::{Arc, Mutex, Once, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained, DispatchTime};
use isocast_engine::{CaptureFormat, ScreenTarget, Time, VideoSink};
use isocast_protocol::HiddenApp;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::CFArray;
use objc2_core_graphics::{
    CGColorSpace, CGDirectDisplayID, CGDisplayCopyAllDisplayModes, CGDisplayMode,
    kCGColorSpaceITUR_709, kCGDisplayStreamYCbCrMatrix_ITU_R_709_2,
};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::{
    CVAttachmentMode, CVPixelBuffer, kCVImageBufferCGColorSpaceKey,
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferColorPrimariesKey,
    kCVImageBufferTransferFunction_ITU_R_709_2, kCVImageBufferTransferFunctionKey,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVImageBufferYCbCrMatrixKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
};
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString,
};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCFrameStatus, SCRunningApplication, SCScreenshotManager,
    SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamFrameInfoStatus,
    SCStreamOutput, SCStreamOutputType, SCWindow,
};

use crate::devices::{all_content, find_display, shareable_content};
use crate::hidden::{App, Gate, LONG_HOLD, Mac, Screen, World};
use crate::{PixelBuffer, from_cm_time};

/// Frames ScreenCaptureKit may have in flight. The maximum, because the
/// frame clock and the encoder each hold a few.
const QUEUE_DEPTH: isize = 8;
/// IOKit's flag for a display's native (panel) mode.
const NATIVE_MODE_FLAG: u32 = 0x0200_0000;
/// How long starting or stopping a stream may take.
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);
/// SCStreamErrorUserStopped: someone chose to stop sharing the screen.
const USER_STOPPED: isize = -3817;
/// How long a source may wait for its hidden apps before it opens. Within
/// the engine's own limit, so its reason is the one that shows.
const HIDE_TIMEOUT: Duration = Duration::from_secs(6);
/// How soon to ask for a black frame again when every frame is in use.
const BLACK_RETRY: Duration = Duration::from_millis(50);

/// A running display capture. Dropping it stops the stream.
pub struct DisplayCapture {
    /// The display it shows the whole of, all its apps or some: where the
    /// mouse is on it.
    pub(crate) display: Option<CGDirectDisplayID>,
    streams: Arc<Streams>,
    watched: Once,
}

/// The stream of a capture, or two while one that leaves out other apps
/// takes over.
struct Streams {
    // Keep the original target, output and sample queue for the entire capture.
    config: Retained<SCStreamConfiguration>,
    delivery: Arc<Delivery>,
    queue: DispatchRetained<DispatchQueue>,
    label: String,
    /// The display, unless a window or an app is captured.
    display: Option<CGDirectDisplayID>,
    running: Mutex<Vec<(u64, Running)>>,
}

struct Running {
    stream: Retained<SCStream>,
    snapshot: Snapshot,
}

// SAFETY: SCStream may be started and stopped from any thread. The
// configuration is immutable after setup.
unsafe impl Send for Running {}
unsafe impl Send for Streams {}
unsafe impl Sync for Streams {}

/// What every stream of a capture shares.
struct Delivery<W = Mac> {
    sink: VideoSink<PixelBuffer>,
    frames: Mutex<Pictures>,
    gate: Gate<W>,
}

impl<W: World> Delivery<W> {
    /// If the last picture shows an app that should be gone by now, send
    /// black. False if there was no frame to send.
    fn black(&self, now: Time) -> Result<bool> {
        if !self.gate.overdue() {
            return Ok(true);
        }
        let mut frames = self.frames.lock().unwrap();
        let Some(pool) = &mut frames.pool else {
            return Ok(true); // Nothing went out yet.
        };
        let Some(frame) = pool.black()? else {
            return Ok(false);
        };
        tag_screen_frame(&frame);
        let after = |latest: Time| Time::from_nanos(latest.as_nanos() + 1);
        let at = frames.latest.map_or(now, |latest| now.max(after(latest)));
        if self.gate.blank(|| (self.sink.frame)(frame, at)) {
            frames.latest = Some(at);
        }
        Ok(true)
    }
}

#[derive(Clone)]
struct Snapshot {
    filter: Retained<SCContentFilter>,
    config: Retained<SCStreamConfiguration>,
    output: Retained<StreamOutput>,
}

// SAFETY: The filter and configuration are immutable after setup. The
// output serializes delivery from the stream and the screenshot callback.
unsafe impl Send for Snapshot {}

impl DisplayCapture {
    pub(crate) fn refresh(&self) {
        let running = self.streams.running.lock().unwrap();
        // The newest leaves out what is hidden now.
        if let Some((_, newest)) = running.last() {
            let snapshot = newest.snapshot.clone();
            self.streams.queue.exec_async(move || snapshot.request());
        }
    }

    /// Change which apps it leaves out, while it runs. Returns at once; no
    /// picture that may show one of them goes out after that.
    pub(crate) fn hide(&self, apps: &[HiddenApp]) {
        if self.streams.display.is_none() {
            return;
        }
        self.streams.delivery.gate.set(apps.to_vec());
        if !apps.is_empty() {
            self.watch();
            self.streams.clone().black_after(LONG_HOLD);
        }
    }

    pub(crate) fn note(&self) -> Option<String> {
        self.streams.delivery.gate.note()
    }

    /// Look out for hidden apps. A capture that hides none never starts this.
    fn watch(&self) {
        self.watched.call_once(|| {
            let streams = self.streams.clone();
            let watch = move || {
                let gate = &streams.delivery.gate;
                loop {
                    let next = objc2::rc::autoreleasepool(|_| gate.step(&*streams));
                    if !gate.wait(next) {
                        // One that was starting while the capture closed.
                        return streams.stop();
                    }
                }
            };
            let thread = std::thread::Builder::new().name("hidden apps".into());
            if let Err(err) = thread.spawn(watch) {
                // Without it nothing could take over: hold for good, and say so.
                (self.streams.delivery.sink.stopped)(format!("hiding apps: {err}"));
            }
        });
    }
}

impl Streams {
    /// On the queue the pictures come on, not the watcher's thread: that one
    /// may be waiting for the very stream that doesn't start.
    fn black_after(self: Arc<Self>, wait: Duration) {
        let at = DispatchTime::try_from(wait).unwrap_or(DispatchTime::NOW);
        let queue = self.queue.clone();
        let work = move || {
            // An error is as good as no frame: the old picture must go.
            if !matches!(self.delivery.black(crate::host_time()), Ok(true)) {
                self.black_after(BLACK_RETRY);
            }
        };
        if queue.after(at, work).is_err() {
            isocast_diagnostics::diagnostic!("warn"; "hidden apps: no timer for a black picture");
        }
    }

    fn stop(&self) {
        let running = std::mem::take(&mut *self.running.lock().unwrap());
        let (tx, rx) = mpsc::channel();
        let count = running.len();
        for (_, running) in &running {
            let tx = tx.clone();
            let handler = RcBlock::new(move |_error: *mut NSError| {
                let _ = tx.send(());
            });
            unsafe {
                running
                    .stream
                    .stopCaptureWithCompletionHandler(Some(&handler))
            };
        }
        for _ in 0..count {
            let _ = rx.recv_timeout(STREAM_TIMEOUT);
        }
    }

    /// Start a stream that shows `filter`, as stream `id` of the capture.
    fn run(&self, id: u64, filter: Retained<SCContentFilter>) -> Result<()> {
        let output = StreamOutput::new(self.delivery.clone(), id);
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &self.config,
                Some(ProtocolObject::from_ref(&*output)),
            )
        };
        unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&self.queue),
            )
        }
        .map_err(|err| {
            anyhow!(
                "could not attach to the stream: {}",
                err.localizedDescription()
            )
        })?;

        let (tx, rx) = mpsc::channel();
        let handler = RcBlock::new(move |error: *mut NSError| {
            let error = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
            let _ = tx.send(error);
        });
        unsafe { stream.startCaptureWithCompletionHandler(Some(&handler)) };
        let label = &self.label;
        match rx.recv_timeout(STREAM_TIMEOUT) {
            Ok(None) => {}
            Ok(Some(error)) => bail!("could not start capturing {label:?}: {error}"),
            Err(_) => bail!("capturing {label:?} did not start in time"),
        }
        let snapshot = Snapshot {
            filter,
            config: self.config.clone(),
            output,
        };
        let running = Running { stream, snapshot };
        self.running.lock().unwrap().push((id, running));
        Ok(())
    }
}

impl Screen for Streams {
    type Content = Retained<SCShareableContent>;

    fn content(&self) -> Result<(Self::Content, Vec<App>)> {
        let content = all_content()?;
        let apps = unsafe { content.applications() }
            .iter()
            .map(|app| unsafe { (app.processID(), app.bundleIdentifier().to_string()) })
            .collect();
        Ok((content, apps))
    }

    fn start(&self, id: u64, content: &Self::Content, hide: &[i32]) -> Result<()> {
        let display = (self.display).context("only a whole display can leave apps out")?;
        self.run(id, display_filter(content, display, hide)?)
    }

    fn keep(&self, streams: &[u64]) {
        /// Holds a stream until it has stopped.
        struct Last(#[allow(dead_code)] Running);
        let mut running = self.running.lock().unwrap();
        for at in (0..running.len()).rev() {
            if !streams.contains(&running[at].0) {
                let (_, old) = running.remove(at);
                let stream = old.stream.clone();
                let last = Last(old);
                let handler = RcBlock::new(move |_error: *mut NSError| {
                    let _ = &last;
                });
                unsafe { stream.stopCaptureWithCompletionHandler(Some(&handler)) };
            }
        }
    }
}

/// A whole display, without the apps with the process ids `hide`.
fn display_filter(
    content: &SCShareableContent,
    id: CGDirectDisplayID,
    hide: &[i32],
) -> Result<Retained<SCContentFilter>> {
    let display = unsafe { content.displays() }
        .iter()
        .find(|d| unsafe { d.displayID() } == id)
        .context("ScreenCaptureKit can't see the display")?;
    let none = NSArray::new();
    if hide.is_empty() {
        return Ok(unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &display,
                &none,
            )
        });
    }
    let apps: Vec<Retained<SCRunningApplication>> = unsafe { content.applications() }
        .iter()
        .filter(|app| hide.contains(&unsafe { app.processID() }))
        .collect();
    Ok(unsafe {
        SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
            SCContentFilter::alloc(),
            &display,
            &NSArray::from_retained_slice(&apps),
            &none,
        )
    })
}

impl Snapshot {
    fn request(self) {
        // Use the very same filter: a new search by window title could
        // capture a different window. The one-shot API returns an image
        // without the SCStreamFrameInfoStatus attachment of a stream.
        let handler = RcBlock::new(move |sample: *mut CMSampleBuffer, error: *mut NSError| {
            if !error.is_null() {
                return; // Keep waiting for the stream; never redate the saved frame.
            }
            if let Some(sample) = unsafe { sample.as_ref() }
                && unsafe { sample.is_valid() }
                && let Some(buffer) = unsafe { sample.image_buffer() }
                && let Some(at) = capture_time(sample)
            {
                let _ = self.output.deliver(&buffer, at);
            }
        });
        unsafe {
            SCScreenshotManager::captureSampleBufferWithFilter_configuration_completionHandler(
                &self.filter,
                &self.config,
                Some(&handler),
            )
        };
    }
}

impl Drop for DisplayCapture {
    fn drop(&mut self) {
        self.streams.delivery.gate.close();
        self.streams.stop();
    }
}

/// Start capturing `target` at its native resolution and up to `fps`.
pub fn capture_screen(
    target: ScreenTarget<'_>,
    fps: u32,
    ten_bit: bool,
    cursor: bool,
    sink: VideoSink<PixelBuffer>,
) -> Result<(DisplayCapture, CaptureFormat)> {
    let content = shareable_content().context(
        "screen recording permission is needed: System Settings → Privacy & Security → \
         Screen & System Audio Recording",
    )?;
    let display = |name: &str| -> Result<(Retained<SCDisplay>, u32, u32, String)> {
        let (id, info) = find_display(name)?;
        let sc_display = unsafe { content.displays() }
            .iter()
            .find(|d| unsafe { d.displayID() } == id)
            .with_context(|| format!("ScreenCaptureKit can't see display {:?}", info.name))?;
        let (width, height) = native_size(id).unwrap_or((info.width, info.height));
        Ok((sc_display, width, height, info.name))
    };
    let window = matches!(target, ScreenTarget::Window { .. });
    let mut shown = None;
    // A whole display's filter also depends on what it hides (below).
    let (filter, id, width, height, label) = match target {
        ScreenTarget::Display { display: name, .. } => {
            let (sc_display, width, height, label) = display(name)?;
            let id = unsafe { sc_display.displayID() };
            shown = Some(id);
            (None, Some(id), width, height, label)
        }
        ScreenTarget::Window { app, title, .. } => {
            let window = find_window(&content, app, title)?;
            let filter = unsafe {
                SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window)
            };
            // The window's size in pixels, even for the encoder.
            let (rect, scale) = unsafe { (filter.contentRect(), filter.pointPixelScale()) };
            let even = |v: f64| ((v * f64::from(scale)).round() as u32).max(2) & !1;
            let label =
                unsafe { window.title() }.map_or_else(|| app.to_string(), |t| t.to_string());
            let (width, height) = (even(rect.size.width), even(rect.size.height));
            (Some(filter), None, width, height, label)
        }
        ScreenTarget::Application { app, display: name } => {
            let (sc_display, width, height, _) = display(name)?;
            let apps = find_applications(&content, app)?;
            let filter = unsafe {
                SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(
                    SCContentFilter::alloc(),
                    &sc_display,
                    &apps,
                    &NSArray::new(),
                )
            };
            shown = Some(unsafe { sc_display.displayID() });
            (Some(filter), None, width, height, app.to_string())
        }
    };
    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setWidth(width as usize);
        config.setHeight(height as usize);
        config.setMinimumFrameInterval(CMTime::new(1, fps as i32));
        // 4:2:0 video range is what the encoder wants, so frames go to it
        // without a conversion. Tagged and converted as Rec. 709.
        config.setPixelFormat(if ten_bit {
            kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
        } else {
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        });
        // Keep this SDR Rec.709 request in sync with tag_screen_frame's
        // missing-tag fallback; HDR or another space needs a different policy.
        config.setColorMatrix(kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
        config.setColorSpaceName(kCGColorSpaceITUR_709);
        config.setShowsCursor(cursor);
        config.setQueueDepth(QUEUE_DEPTH);
        if window {
            // A resized window is scaled to keep the file's size.
            config.setScalesToFit(true);
            config.setPreservesAspectRatio(true);
        }
    }

    let hidden = match target {
        ScreenTarget::Display { hidden, .. } => hidden.to_vec(),
        _ => Vec::new(),
    };
    let hides = !hidden.is_empty();
    let streams = Arc::new(Streams {
        config,
        delivery: Arc::new(Delivery {
            sink,
            frames: Mutex::default(),
            gate: Gate::new(Mac::new(), hidden),
        }),
        queue: DispatchQueue::new("isocast.display-capture", None),
        label,
        display: id,
        running: Mutex::default(),
    });
    // Dropped if it can't start: that closes it.
    let capture = DisplayCapture {
        display: shown,
        streams: streams.clone(),
        watched: Once::new(),
    };
    let gate = &streams.delivery.gate;
    if hides {
        // It opens once everything hidden is left out, or not at all.
        let deadline = Instant::now() + HIDE_TIMEOUT;
        loop {
            let next = gate.step(&*streams);
            if gate.ready() {
                break;
            }
            if Instant::now() >= deadline {
                let why = gate.trouble().map(|why| format!(": {why}"));
                bail!(
                    "its hidden apps can't be left out yet{}",
                    why.unwrap_or_default()
                );
            }
            gate.wait(next);
        }
        capture.watch();
    } else {
        let filter = match (filter, id) {
            (Some(filter), _) => filter,
            (None, Some(id)) => display_filter(&content, id, &[])?,
            (None, None) => unreachable!("a window or app has a filter of its own"),
        };
        streams.run(gate.open(), filter)?;
    }
    Ok((capture, CaptureFormat { width, height, fps }))
}

/// Whether an app's name or bundle id matches `query`: exactly, or the
/// name contains it, ignoring case.
pub(crate) fn app_matches(app: &SCRunningApplication, query: &str) -> bool {
    let query = query.to_lowercase();
    let name = unsafe { app.applicationName() }.to_string().to_lowercase();
    let bundle = unsafe { app.bundleIdentifier() }.to_string().to_lowercase();
    name == query || bundle == query || name.contains(&query)
}

/// The largest on-screen window of `app` whose title contains `title`.
pub(crate) fn find_window(
    content: &SCShareableContent,
    app: &str,
    title: Option<&str>,
) -> Result<Retained<SCWindow>> {
    let windows = unsafe { content.windows() };
    let title = title.map(str::to_lowercase);
    let best = windows
        .iter()
        .filter(|w| unsafe { w.windowLayer() } == 0 && !crate::devices::is_ours(w))
        .filter(|w| unsafe { w.owningApplication() }.is_some_and(|a| app_matches(&a, app)))
        .filter(|w| {
            title.as_ref().is_none_or(|t| {
                unsafe { w.title() }.is_some_and(|wt| wt.to_string().to_lowercase().contains(t))
            })
        })
        .max_by_key(|w| {
            let frame = unsafe { w.frame() };
            (frame.size.width * frame.size.height) as u64
        });
    best.with_context(|| {
        let mut choices: Vec<String> = windows
            .iter()
            .filter(|w| unsafe { w.windowLayer() } == 0 && !crate::devices::is_ours(w))
            .filter_map(|w| {
                let app = unsafe { w.owningApplication() }?;
                let name = unsafe { app.applicationName() }.to_string();
                Some(
                    match unsafe { w.title() }
                        .map(|t| t.to_string())
                        .filter(|t| !t.is_empty())
                    {
                        Some(title) => format!("{name} — {title}"),
                        None => name,
                    },
                )
            })
            .collect();
        choices.sort();
        choices.dedup();
        format!(
            "no window of {app:?}{} is on screen; windows: {}",
            title
                .as_ref()
                .map_or(String::new(), |t| format!(" titled {t:?}")),
            choices.join(", ")
        )
    })
}

/// The running apps matching `app`.
pub(crate) fn find_applications(
    content: &SCShareableContent,
    app: &str,
) -> Result<Retained<NSArray<SCRunningApplication>>> {
    let apps: Vec<Retained<SCRunningApplication>> = unsafe { content.applications() }
        .iter()
        .filter(|a| app_matches(a, app))
        .collect();
    if apps.is_empty() {
        let mut names: Vec<String> = unsafe { content.applications() }
            .iter()
            .map(|a| unsafe { a.applicationName() }.to_string())
            .filter(|n| !n.is_empty())
            .collect();
        names.sort();
        names.dedup();
        bail!("no running app matches {app:?}; apps: {}", names.join(", "));
    }
    Ok(NSArray::from_retained_slice(&apps))
}

/// The panel's own resolution, which differs from the current mode's
/// pixel size when macOS scales ("looks like 2560×1440" on a 4K panel).
pub(crate) fn native_size(display: CGDirectDisplayID) -> Option<(u32, u32)> {
    let modes = unsafe { CGDisplayCopyAllDisplayModes(display, None) }?;
    // SAFETY: the array holds CGDisplayModes.
    let modes: &CFArray<CGDisplayMode> = unsafe { modes.cast_unchecked() };
    modes
        .iter()
        .find(|mode| CGDisplayMode::io_flags(Some(mode)) & NATIVE_MODE_FLAG != 0)
        .map(|mode| {
            (
                CGDisplayMode::pixel_width(Some(&mode)) as u32,
                CGDisplayMode::pixel_height(Some(&mode)) as u32,
            )
        })
}

pub struct OutputIvars {
    delivery: Arc<Delivery>,
    /// Which stream of the capture it gets pictures from.
    stream: u64,
}

#[derive(Default)]
struct Pictures {
    pool: Option<crate::FramePool>,
    latest: Option<Time>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and StreamOutput
    // doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[name = "IsocastStreamOutput"]
    #[ivars = OutputIvars]
    pub struct StreamOutput;

    unsafe impl NSObjectProtocol for StreamOutput {}

    unsafe impl SCStreamOutput for StreamOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind == SCStreamOutputType::Screen
                && let Some((frame, at)) = complete_frame(sample)
                && let Err(error) = self.deliver(&frame, at)
            {
                (self.ivars().delivery.sink.stopped)(format!("capture frame isolation: {error:#}"))
            }
        }
    }

    unsafe impl SCStreamDelegate for StreamOutput {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            let OutputIvars { delivery, stream } = self.ivars();
            let by_user = error.code() == USER_STOPPED;
            if delivery.gate.stopped(*stream, by_user) {
                (delivery.sink.stopped)(error.localizedDescription().to_string());
            }
        }
    }
);

/// The stream requests SDR Rec.709. SCK can omit the explicit YCbCr tags
/// on x420 buffers. Make the encoder input's tags agree with that request,
/// filling only our owned copy, never the capture's buffer. The fallback
/// is coupled to the SDR Rec.709 configuration above, not a general default.
/// Call before handing the frame to the sink.
fn tag_screen_frame(frame: &PixelBuffer) {
    // One guard per process; unnamed ICC spaces cannot be compared by name.
    static CHECK_COLOR_SPACE: Once = Once::new();
    CHECK_COLOR_SPACE.call_once(|| {
        // SAFETY: the exported key is a valid CFString; no attachment-mode
        // output is requested. Inspect, but never replace, the owned attachment.
        let space = unsafe {
            frame
                .0
                .attachment(kCVImageBufferCGColorSpaceKey, std::ptr::null_mut())
        };
        if let Some(space) = space.and_then(|space| space.downcast::<CGColorSpace>().ok())
            && let Some(name) = CGColorSpace::name(Some(&space))
            // SAFETY: the exported name is a valid CFString.
            && name.to_string() != unsafe { kCGColorSpaceITUR_709 }.to_string()
        {
            isocast_diagnostics::diagnostic!("warn";
                "screen capture requested SDR Rec.709, but its attached CGColorSpace is {}; \
                 review the missing-colour-tag fallback", name.to_string());
        }
    });
    // SAFETY: these exported constants are valid CFStrings.
    let tags = unsafe {
        [
            (
                kCVImageBufferColorPrimariesKey,
                kCVImageBufferColorPrimaries_ITU_R_709_2,
            ),
            (
                kCVImageBufferTransferFunctionKey,
                kCVImageBufferTransferFunction_ITU_R_709_2,
            ),
            (
                kCVImageBufferYCbCrMatrixKey,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            ),
        ]
    };
    for (key, value) in tags {
        if !frame.0.has_attachment(key) {
            // SAFETY: each value is appropriate for its colour key. This
            // owned frame has not been handed to the sink or another reader.
            unsafe {
                frame
                    .0
                    .set_attachment(key, value, CVAttachmentMode::ShouldPropagate);
            }
        }
    }
}

impl StreamOutput {
    /// Never let a delayed one-shot completion replace a newer stream
    /// picture, or a pending stream callback undo the one-shot refresh.
    /// None goes out that may show a hidden app.
    fn deliver(&self, buffer: &CVPixelBuffer, mut at: Time) -> Result<()> {
        let OutputIvars { delivery, stream } = self.ivars();
        let gate = &delivery.gate;
        let mut frames = delivery.frames.lock().unwrap();
        if let Some(latest) = frames.latest.filter(|latest| at <= *latest) {
            if *stream <= gate.current() {
                return Ok(());
            }
            // The first of a stream that takes over. It was drawn after the
            // last one, even if nothing on the screen changed since.
            at = Time::from_nanos(latest.as_nanos() + 1);
        }
        if !gate.wants(*stream) {
            return Ok(());
        }
        if let Some(frame) = crate::FramePool::copy(&mut frames.pool, buffer)? {
            tag_screen_frame(&frame);
            if gate.admit(*stream, || (delivery.sink.frame)(frame, at)) {
                frames.latest = Some(at);
            }
        }
        Ok(())
    }

    fn new(delivery: Arc<Delivery>, stream: u64) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars { delivery, stream });
        unsafe { msg_send![super(this), init] }
    }
}

fn capture_time(sample: &CMSampleBuffer) -> Option<Time> {
    let pts = unsafe { sample.presentation_time_stamp() };
    (pts.timescale > 0
        && pts.flags.contains(CMTimeFlags::Valid)
        && !pts.flags.intersects(CMTimeFlags::ImpliedValueFlagsMask))
    .then(|| from_cm_time(pts))
}

/// The image and capture time of a sample buffer that holds a new frame.
/// ScreenCaptureKit also sends buffers that only say nothing changed.
fn complete_frame(
    sample: &CMSampleBuffer,
) -> Option<(
    objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
    Time,
)> {
    let attachments = unsafe { sample.sample_attachments_array(false) }?;
    // SAFETY: CFArray and CFDictionary are toll-free bridged with their
    // Foundation counterparts, and the attachments are dictionaries.
    let attachments: &NSArray<NSDictionary<NSString, AnyObject>> =
        unsafe { &*(&*attachments as *const CFArray).cast() };
    let info = attachments.firstObject()?;
    let status = info.objectForKey(unsafe { SCStreamFrameInfoStatus })?;
    let status = status.downcast::<NSNumber>().ok()?;
    if status.integerValue() != SCFrameStatus::Complete.0 {
        return None;
    }
    let image = unsafe { sample.image_buffer() }?;
    let at = capture_time(sample)?;
    Some((image, at))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap, HashSet};

    use super::*;
    use crate::hidden::{Bundle, Identity, Process, owners};
    use isocast_engine::FramePool as _;
    use objc2_core_foundation::CFString;
    use objc2_core_graphics::CGColorSpace;
    use objc2_core_video::{kCVImageBufferCGColorSpaceKey, kCVImageBufferYCbCrMatrix_ITU_R_601_4};

    #[test]
    fn screen_refresh_and_stream_cannot_overwrite_newer_pixels() {
        let mut pool = crate::FramePool::ycbcr(16, 16).unwrap();
        let sample = pool.take().unwrap().unwrap();
        let (tx, rx) = mpsc::channel();
        let delivery = Arc::new(Delivery {
            sink: VideoSink {
                frame: Box::new(move |_, at| tx.send(at.as_nanos()).unwrap()),
                stopped: Box::new(|reason| panic!("{reason}")),
            },
            frames: Mutex::default(),
            gate: Gate::new(Mac::new(), Vec::new()),
        });
        let output = StreamOutput::new(delivery.clone(), delivery.gate.open());
        // A pending stream sample arrives after a newer snapshot. On the
        // next cut the stream wins, followed by a late snapshot and a tie.
        for at in [10, 30, 20, 50, 40, 50, 60] {
            output.deliver(&sample.0, Time::from_nanos(at)).unwrap();
        }
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [10, 30, 50, 60]);
        // Another stream takes over: its first picture counts even if the
        // screen hasn't changed since, and the old one is done.
        let next = StreamOutput::new(delivery.clone(), delivery.gate.open());
        next.deliver(&sample.0, Time::from_nanos(40)).unwrap();
        output.deliver(&sample.0, Time::from_nanos(70)).unwrap();
        next.deliver(&sample.0, Time::from_nanos(80)).unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [61, 80]);
    }

    /// A Mac with apps to open and quit, and a clock to move by hand.
    #[derive(Default)]
    struct Fake {
        apps: BTreeMap<i32, Opened>,
        /// Pictures of the listed apps would be this many looks old.
        looks: u64,
        clock: Duration,
        last_pid: i32,
        list_fails: bool,
        content_fails: bool,
        start_fails: bool,
        /// The streams that run, and the processes each leaves out.
        streams: BTreeMap<u64, Vec<i32>>,
        /// How often it was asked what a process is.
        asked: u32,
    }

    #[derive(Clone)]
    struct Opened {
        process: Process,
        bundles: Vec<Bundle>,
        window: bool,
        /// The look it was started, or opened its window, after.
        since: u64,
    }

    #[derive(Clone, Default)]
    struct FakeMac(Arc<Mutex<Fake>>);

    impl FakeMac {
        fn lock(&self) -> std::sync::MutexGuard<'_, Fake> {
            self.0.lock().unwrap()
        }

        fn launch(&self, ids: &[&str]) -> i32 {
            let mut mac = self.lock();
            mac.last_pid += 1;
            let pid = mac.last_pid;
            let bundles = ids.iter().map(|id| Bundle {
                id: Some((*id).into()),
                name: String::new(),
                app: true,
            });
            let app = Opened {
                process: Process {
                    pid,
                    started: mac.clock.as_micros() as u64,
                    name: [0; 17],
                },
                bundles: bundles.collect(),
                window: false,
                since: mac.looks,
            };
            mac.apps.insert(pid, app);
            pid
        }

        fn window(&self, pid: i32, open: bool) {
            let mut mac = self.lock();
            let looks = mac.looks;
            let app = mac.apps.get_mut(&pid).unwrap();
            (app.window, app.since) = (open, looks);
        }

        fn quit(&self, pid: i32) {
            self.lock().apps.remove(&pid);
        }

        fn pass(&self, time: Duration) {
            self.lock().clock += time;
        }

        /// The apps a picture that `stream` draws now shows.
        fn draw(&self, stream: u64) -> Vec<i32> {
            let mac = self.lock();
            let hidden = &mac.streams[&stream];
            let shown = mac.apps.iter().filter(|(_, app)| app.window);
            shown
                .map(|(pid, _)| *pid)
                .filter(|pid| !hidden.contains(pid))
                .collect()
        }

        fn newest(&self) -> u64 {
            *self.lock().streams.last_key_value().unwrap().0
        }

        fn hides(&self, stream: u64) -> Vec<i32> {
            self.lock().streams[&stream].clone()
        }
    }

    impl World for FakeMac {
        fn processes(&self) -> Result<Vec<Process>> {
            let mut mac = self.lock();
            anyhow::ensure!(!mac.list_fails, "no list");
            mac.looks += 1;
            Ok(mac.apps.values().map(|app| app.process).collect())
        }

        fn identify(&self, process: &Process) -> Identity {
            let mut mac = self.lock();
            mac.asked += 1;
            let bundles = mac.apps[&process.pid].bundles.clone();
            Identity {
                responsible: process.pid,
                age: mac.clock - Duration::from_micros(process.started),
                settled: bundles[0].id.is_some(),
                bundles,
            }
        }

        fn window_owners(&self) -> Result<HashSet<i32>> {
            let mac = self.lock();
            let open = mac.apps.iter().filter(|(_, app)| app.window);
            Ok(open.map(|(pid, _)| *pid).collect())
        }

        fn now(&self) -> Duration {
            self.lock().clock
        }
    }

    impl Screen for FakeMac {
        type Content = ();

        /// Like ScreenCaptureKit, it lists an app once it has a window.
        fn content(&self) -> Result<((), Vec<App>)> {
            let mac = self.lock();
            anyhow::ensure!(!mac.content_fails, "no content");
            let open = mac.apps.iter().filter(|(_, app)| app.window);
            let id = |app: &Opened| app.bundles[0].id.clone().unwrap();
            Ok(((), open.map(|(pid, app)| (*pid, id(app))).collect()))
        }

        fn start(&self, id: u64, _content: &(), hide: &[i32]) -> Result<()> {
            let mut mac = self.lock();
            anyhow::ensure!(!mac.start_fails, "no stream");
            mac.streams.insert(id, hide.to_vec());
            Ok(())
        }

        fn keep(&self, streams: &[u64]) {
            self.lock().streams.retain(|id, _| streams.contains(id));
        }
    }

    const MESSAGES: &str = "com.apple.MobileSMS";
    const EDITOR: &str = "com.example.editor";

    fn hidden(ids: &[&str]) -> Vec<HiddenApp> {
        let app = |id: &&str| HiddenApp {
            id: (*id).into(),
            name: String::new(),
        };
        ids.iter().map(app).collect()
    }

    /// A capture that hides Messages, past its first picture.
    fn hiding_messages() -> (FakeMac, Gate<FakeMac>) {
        let mac = FakeMac::default();
        let editor = mac.launch(&[EDITOR]);
        mac.window(editor, true);
        mac.pass(Duration::from_secs(60));
        let gate = Gate::new(mac.clone(), hidden(&[MESSAGES]));
        gate.step(&mac);
        assert!(gate.ready() && gate.admit(1, || ()));
        (mac, gate)
    }

    #[test]
    fn a_relaunched_hidden_app_holds_the_picture_until_a_filter_names_it() {
        let (mac, gate) = hiding_messages();
        for _ in 0..3 {
            let before = mac.newest();
            let messages = mac.launch(&[MESSAGES]);
            // It has no window yet, but may by the time anyone looks again.
            assert!(!gate.admit(before, || panic!("may show Messages")));
            assert_eq!(
                gate.note().as_deref(),
                Some("holding the last picture until com.apple.MobileSMS is left out")
            );
            gate.step(&mac);
            assert!(mac.lock().streams.is_empty(), "nothing can name it yet");
            mac.window(messages, true);
            gate.step(&mac);
            let after = mac.newest();
            assert_eq!(mac.hides(after), [messages]);
            // The old stream is done, whenever its last pictures arrive.
            assert!(!gate.admit(before, || panic!("shows Messages")));
            assert!(gate.admit(after, || ()));
            assert_eq!(gate.note(), None);
            // More windows of it are left out by the same filter.
            assert!(gate.admit(after, || ()));
            mac.quit(messages);
            assert!(gate.admit(after, || ()));
        }
    }

    #[test]
    fn a_hidden_app_is_found_without_a_new_picture() {
        let (mac, gate) = hiding_messages();
        let messages = mac.launch(&[MESSAGES]);
        mac.window(messages, true);
        // Nothing on the screen moved: only the watcher looks.
        gate.step(&mac);
        assert_eq!(mac.hides(mac.newest()), [messages]);
        assert!(!gate.admit(1, || panic!("shows Messages")));
    }

    #[test]
    fn a_helper_matters_once_it_owns_a_window() {
        let (mac, gate) = hiding_messages();
        // Browsers and chat apps start and end these all the time.
        let helper = mac.launch(&["com.apple.MobileSMS.helper", MESSAGES]);
        gate.step(&mac);
        assert!(gate.admit(1, || ()), "a helper alone shows nothing");
        mac.window(helper, true);
        assert!(!gate.admit(1, || panic!("shows a helper's window")));
        gate.step(&mac);
        assert_eq!(mac.hides(mac.newest()), [helper]);
        assert!(gate.admit(mac.newest(), || ()));
    }

    #[test]
    fn a_hidden_app_in_the_background_stops_holding_the_picture() {
        let (mac, gate) = hiding_messages();
        let messages = mac.launch(&[MESSAGES]);
        assert!(!gate.admit(1, || panic!("it is opening")));
        gate.step(&mac);
        assert!(mac.lock().streams.is_empty());
        mac.pass(Duration::from_secs(4));
        gate.step(&mac);
        let stream = mac.newest();
        assert!(gate.admit(stream, || ()), "it runs without a window");
        // Its first window, long after: found with the picture showing it.
        mac.window(messages, true);
        assert!(!gate.admit(stream, || panic!("shows Messages")));
    }

    #[test]
    fn nothing_goes_out_while_a_hidden_app_cannot_be_left_out() {
        let (mac, gate) = hiding_messages();
        let messages = mac.launch(&[MESSAGES]);
        mac.window(messages, true);
        mac.lock().content_fails = true;
        for _ in 0..5 {
            assert!(!gate.admit(1, || panic!("shows Messages")));
            assert_eq!(gate.step(&mac), Some(Duration::from_millis(250)));
            mac.pass(Duration::from_secs(1));
        }
        assert!(
            mac.lock().streams.is_empty(),
            "no stream without the filter"
        );
        assert_eq!(
            gate.note().as_deref(),
            Some(
                "still holding the last picture, because com.apple.MobileSMS can't be left out \
                 yet: no content"
            )
        );
        (mac.lock().content_fails, mac.lock().start_fails) = (false, true);
        gate.step(&mac);
        assert!(gate.note().unwrap().ends_with("no stream"));
        assert!(!gate.ready());
        mac.lock().start_fails = false;
        gate.step(&mac);
        assert_eq!(mac.hides(mac.newest()), [messages]);
        assert!(gate.admit(mac.newest(), || ()));
        assert_eq!(gate.note(), None);
        // Not being able to see what runs is no reason to go on either.
        mac.lock().list_fails = true;
        let stream = mac.newest();
        assert!(!gate.admit(stream, || panic!("anything may run")));
        // Nor is a new stream that never sends a picture.
        mac.lock().list_fails = false;
        gate.step(&mac);
        let silent = mac.newest();
        mac.pass(Duration::from_secs(4));
        gate.step(&mac);
        assert!(mac.newest() > silent);
    }

    /// Its bundle can be on a disk macOS asks about, or still be copied.
    #[test]
    fn an_app_whose_bundle_says_nothing_yet_is_hidden_once_it_does() {
        let (mac, gate) = hiding_messages();
        let secret = mac.launch(&["com.example.unknown"]);
        let nameless = Bundle {
            id: None,
            name: "Secret".into(),
            app: true,
        };
        mac.lock().apps.get_mut(&secret).unwrap().bundles[0] = nameless;
        mac.window(secret, true);
        assert!(gate.admit(1, || ()));
        mac.pass(Duration::from_secs(600));
        assert!(gate.admit(1, || ()));
        let asked = mac.lock().asked;
        for _ in 0..100 {
            assert!(gate.admit(1, || ()));
        }
        assert_eq!(mac.lock().asked, asked, "asked again at every picture");
        mac.lock().apps.get_mut(&secret).unwrap().bundles[0].id = Some(MESSAGES.into());
        mac.pass(Duration::from_millis(250));
        assert!(!gate.admit(1, || panic!("shows Messages")));
    }

    #[test]
    fn a_window_macos_does_not_describe_is_asked_about_again() {
        let mut known = HashMap::new();
        let both = || Ok(HashSet::from([1, 2]));
        let first = |ids: &[u32]| {
            ids.iter()
                .filter(|id| **id == 1)
                .map(|id| (*id, 10))
                .collect()
        };
        assert_eq!(
            owners(&mut known, both, first).unwrap(),
            HashSet::from([10])
        );
        let second = |ids: &[u32]| {
            assert_eq!(ids, [2]);
            HashMap::from([(2, 20)])
        };
        let found = owners(&mut known, both, second).unwrap();
        assert_eq!(found, HashSet::from([10, 20]));
        // One that closed in between may have been in the picture.
        let lists = std::cell::RefCell::new(vec![HashSet::from([1]), HashSet::from([1, 3])]);
        let closing = || Ok(lists.borrow_mut().pop().unwrap());
        assert!(owners(&mut known, closing, |_| HashMap::new()).is_err());
    }

    /// Hidden while it is on the screen, it is in the picture on hold.
    #[test]
    fn a_picture_that_shows_a_hidden_app_turns_black_when_no_new_one_comes() {
        let (mac, gate) = hiding_messages();
        let (tx, rx) = mpsc::channel();
        let delivery = Delivery {
            sink: VideoSink {
                frame: Box::new(move |_, at| tx.send(at.as_nanos()).unwrap()),
                stopped: Box::new(|reason| panic!("{reason}")),
            },
            frames: Mutex::new(Pictures {
                pool: Some(crate::FramePool::ycbcr(16, 16).unwrap()),
                latest: Some(Time::from_nanos(50)),
            }),
            gate,
        };
        let gate = &delivery.gate;
        let black = |at| {
            assert!(delivery.black(Time::from_nanos(at)).unwrap());
            rx.try_recv().ok()
        };
        mac.lock().content_fails = true;
        // A relaunch holds a picture from before it: that one stays.
        let messages = mac.launch(&[MESSAGES]);
        mac.window(messages, true);
        gate.step(&mac);
        mac.pass(Duration::from_secs(10));
        assert!(black(60).is_none());
        mac.quit(messages);
        mac.lock().content_fails = false;
        gate.step(&mac);
        assert!(gate.admit(mac.newest(), || ()));

        mac.lock().content_fails = true;
        gate.set(hidden(&[MESSAGES, EDITOR]));
        assert!(black(60).is_none(), "it may still take over in time");
        mac.pass(LONG_HOLD);
        gate.step(&mac);
        assert!(
            gate.note()
                .unwrap()
                .starts_with("still holding the last picture")
        );
        // Later than the last picture, whatever the clock says.
        assert_eq!(black(40), Some(51), "the editor is still on show");
        assert_eq!(
            gate.note().as_deref(),
            Some("showing black, because com.example.editor can't be left out yet: no content")
        );
        assert!(black(70).is_none(), "once is enough");
        mac.lock().content_fails = false;
        gate.step(&mac);
        assert!(gate.admit(mac.newest(), || ()));
        assert_eq!(gate.note(), None);
        // Hidden in time, or not on the screen: no black.
        gate.set(hidden(&[MESSAGES, EDITOR, "com.example.later"]));
        mac.pass(LONG_HOLD);
        assert!(black(80).is_none());
    }

    #[test]
    fn a_changed_list_applies_to_the_next_picture_and_uncovers_without_a_gap() {
        let (mac, gate) = hiding_messages();
        // Hiding one that is on the screen: no picture after the call has it.
        gate.set(hidden(&[MESSAGES, EDITOR]));
        assert!(!gate.admit(1, || panic!("shows the editor")));
        gate.step(&mac);
        let both = mac.newest();
        assert_eq!(mac.hides(both), [1]);
        assert!(gate.admit(both, || ()));
        // Showing it again: the old stream goes on until the new one is there.
        gate.set(hidden(&[MESSAGES]));
        assert!(gate.admit(both, || ()));
        gate.step(&mac);
        let one = mac.newest();
        assert!(one > both && mac.hides(one).is_empty());
        assert!(gate.admit(both, || ()));
        assert!(gate.admit(one, || ()));
        assert!(!gate.admit(both, || panic!("a picture out of turn")));
        assert_eq!(gate.note(), None);
        // One that isn't running changes nothing until it opens.
        gate.set(hidden(&[MESSAGES, "com.example.later"]));
        gate.step(&mac);
        assert!(mac.newest() == one && gate.admit(one, || ()));
        // With nothing hidden nothing is watched.
        gate.set(Vec::new());
        assert_eq!(gate.step(&mac), None);
        gate.close();
        assert!(!gate.admit(one, || panic!("closed")));
    }

    #[test]
    fn a_stream_that_was_replaced_cannot_stop_the_source() {
        let (mac, gate) = hiding_messages();
        let messages = mac.launch(&[MESSAGES]);
        mac.window(messages, true);
        gate.step(&mac);
        assert!(!gate.stopped(1, false), "held, and another is starting");
        let next = mac.newest();
        assert!(!gate.stopped(next, false), "not shown yet: start another");
        gate.step(&mac);
        assert!(mac.newest() > next && gate.admit(mac.newest(), || ()));
        assert!(gate.stopped(mac.newest(), false));
        assert!(gate.stopped(1, true), "someone stopped sharing the screen");
    }

    /// Apps open, relaunch, show windows and quit, streams fail, the list
    /// changes and pictures arrive late, in any order.
    #[test]
    fn no_order_of_events_lets_a_hidden_app_out() {
        let mut out = 0;
        for seed in 1..=3000u64 {
            let mut random = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut pick = |n: u64| {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                random % n
            };
            let (mac, gate) = hiding_messages();
            let mut list = vec![MESSAGES];
            // Pictures on their way, with the hidden apps each shows.
            let mut arriving: Vec<(u64, Vec<&str>)> = Vec::new();
            let mut ids = BTreeMap::from([(1, EDITOR)]);
            for _ in 0..80 {
                let apps: Vec<(i32, Opened)> =
                    (mac.lock().apps.iter().map(|(pid, app)| (*pid, app.clone()))).collect();
                let looks = mac.lock().looks;
                match pick(12) {
                    0 => {
                        let id = [MESSAGES, EDITOR][pick(2) as usize];
                        ids.insert(mac.launch(&[id]), id);
                    }
                    // One is only gone again after someone looked for it: the
                    // gate looks ten times a second, at every picture and
                    // when the list changes.
                    1 | 2 if !apps.is_empty() => {
                        let (pid, app) = &apps[pick(apps.len() as u64) as usize];
                        if !app.window {
                            mac.window(*pid, true);
                        } else if app.since < looks {
                            match pick(2) {
                                0 => mac.window(*pid, false),
                                _ => mac.quit(*pid),
                            }
                        }
                    }
                    3 => mac.pass(Duration::from_millis(pick(2000))),
                    4 => {
                        list = [vec![MESSAGES], vec![EDITOR], vec![MESSAGES, EDITOR], vec![]]
                            [pick(4) as usize]
                            .clone();
                        gate.set(hidden(&list));
                        // What someone chose to show again is no secret.
                        for (_, secret) in &mut arriving {
                            secret.retain(|id| list.contains(id));
                        }
                        for app in mac.lock().apps.values_mut() {
                            app.since = looks;
                        }
                    }
                    5 => {
                        let mut mac = mac.lock();
                        mac.content_fails = pick(3) == 0;
                        mac.start_fails = pick(3) == 0;
                        mac.list_fails = pick(4) == 0;
                    }
                    6 | 7 => {
                        gate.step(&mac);
                    }
                    8 | 9 => {
                        let streams: Vec<u64> = mac.lock().streams.keys().copied().collect();
                        for stream in streams {
                            let shown = mac.draw(stream).into_iter().map(|pid| ids[&pid]);
                            let secret = shown.filter(|id| list.contains(id)).collect();
                            arriving.push((stream, secret));
                        }
                    }
                    _ if !arriving.is_empty() => {
                        let (stream, secret) = arriving.remove(0);
                        if gate.admit(stream, || out += 1) {
                            assert!(secret.is_empty(), "seed {seed}: {secret:?} of {list:?}");
                        }
                    }
                    _ => {}
                }
            }
            // Once things settle, pictures go out again.
            {
                let mut mac = mac.lock();
                (mac.content_fails, mac.start_fails, mac.list_fails) = (false, false, false);
                mac.clock += Duration::from_secs(5);
            }
            let settled = (0..4).any(|_| {
                gate.step(&mac);
                gate.admit(mac.newest(), || ())
            });
            assert!(settled, "seed {seed}: held for good");
        }
        assert!(out > 1000, "only {out} pictures went out");
    }

    #[test]
    fn the_running_processes_are_read_as_ps_reads_them() {
        let mac = Mac::new();
        let own = std::process::id() as i32;
        let processes = mac.processes().unwrap();
        let this = processes.iter().find(|p| p.pid == own).unwrap();
        let name = std::env::current_exe().unwrap();
        let name = name.file_name().unwrap().to_string_lossy().into_owned();
        let read = this.name.split(|byte| *byte == 0).next().unwrap();
        assert!(!read.is_empty() && name.as_bytes().starts_with(read));
        let identity = mac.identify(this);
        assert!(identity.age < Duration::from_secs(3600), "{identity:?}");
        assert!(identity.bundles.is_empty());
        assert!(processes.iter().any(|p| p.pid == 1));
    }

    #[test]
    fn missing_screen_tags_are_filled_on_the_copy_and_propagate() {
        let mut pool = crate::FramePool::ycbcr(16, 16).unwrap();
        let source = pool.take().unwrap().unwrap();
        source.0.remove_all_attachments();
        // SAFETY: the colour-space key takes a CGColorSpace, and source is private.
        unsafe {
            let space = CGColorSpace::with_name(Some(kCGColorSpaceITUR_709)).unwrap();
            source.0.set_attachment(
                kCVImageBufferCGColorSpaceKey,
                &space,
                CVAttachmentMode::ShouldPropagate,
            );
        }
        let mut copied_pool = None;
        let copied = crate::FramePool::copy(&mut copied_pool, &source.0)
            .unwrap()
            .unwrap();
        tag_screen_frame(&copied);
        let mut next_pool = None;
        let next = crate::FramePool::copy(&mut next_pool, &copied.0)
            .unwrap()
            .unwrap();
        // SAFETY: exported keys/values are CFStrings and mode is a valid output pointer.
        unsafe {
            assert!(copied.0.has_attachment(kCVImageBufferCGColorSpaceKey));
            for (key, expected) in [
                (
                    kCVImageBufferColorPrimariesKey,
                    kCVImageBufferColorPrimaries_ITU_R_709_2,
                ),
                (
                    kCVImageBufferTransferFunctionKey,
                    kCVImageBufferTransferFunction_ITU_R_709_2,
                ),
                (
                    kCVImageBufferYCbCrMatrixKey,
                    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                ),
            ] {
                assert!(!source.0.has_attachment(key));
                for frame in [&copied, &next] {
                    let mut mode = CVAttachmentMode::ShouldNotPropagate;
                    let value = frame
                        .0
                        .attachment(key, &mut mode)
                        .unwrap()
                        .downcast::<CFString>()
                        .unwrap();
                    assert_eq!(value.to_string(), expected.to_string());
                    assert_eq!(mode, CVAttachmentMode::ShouldPropagate);
                }
            }
        }
    }

    #[test]
    fn existing_screen_tags_are_preserved_and_filling_is_idempotent() {
        let mut pool = crate::FramePool::ycbcr(16, 16).unwrap();
        let frame = pool.take().unwrap().unwrap();
        let before = frame
            .0
            .attachments(CVAttachmentMode::ShouldPropagate)
            .unwrap()
            .count();
        tag_screen_frame(&frame);
        assert_eq!(
            frame
                .0
                .attachments(CVAttachmentMode::ShouldPropagate)
                .unwrap()
                .count(),
            before
        );
        // SAFETY: valid matrix key/value; the frame has not been shared.
        unsafe {
            frame.0.set_attachment(
                kCVImageBufferYCbCrMatrixKey,
                kCVImageBufferYCbCrMatrix_ITU_R_601_4,
                CVAttachmentMode::ShouldPropagate,
            );
            tag_screen_frame(&frame);
            let value = frame
                .0
                .attachment(kCVImageBufferYCbCrMatrixKey, std::ptr::null_mut())
                .unwrap()
                .downcast::<CFString>()
                .unwrap();
            assert_eq!(
                value.to_string(),
                kCVImageBufferYCbCrMatrix_ITU_R_601_4.to_string()
            );
        }
        assert_eq!(
            frame
                .0
                .attachments(CVAttachmentMode::ShouldPropagate)
                .unwrap()
                .count(),
            before
        );
    }
}
