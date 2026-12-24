//! Display capture with ScreenCaptureKit.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained, DispatchTime};
use isocast_engine::{CaptureFormat, ScreenTarget, Time, VideoSink};
use isocast_protocol::HiddenApp;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, Message, define_class, msg_send};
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

use crate::PixelBuffer;
use crate::devices::{all_content, find_display, shareable_content};
use crate::hidden::{Admit, App, Check, Gate, LONG_HOLD, Mac, Screen, World, emit_held};

/// Frames ScreenCaptureKit may have in flight (SCK's default and maximum).
const QUEUE_DEPTH: isize = 8;
/// Maximum `SCStream` buffers borrowed zero-copy at once across all four
/// `FrameUse` domains before spilling to an owned `FramePool` copy.
/// `FrameSlot` retains 3 frames and pops the oldest inside `push()` (after
/// `adopt_or_copy`), so 4 keeps steady-state capture copy-free while leaving
/// at least 4 of 8 buffers in SCK between callbacks (3 during a spill copy).
const MAX_BORROWED: usize = 4;
/// IOKit's flag for a display's native (panel) mode.
const NATIVE_MODE_FLAG: u32 = 0x0200_0000;
/// How long starting or stopping a stream may take.
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);
/// Default cap for a bounded `SCShareableContent` query during open.
const CONTENT_TIMEOUT: Duration = Duration::from_secs(5);
/// SCStreamErrorUserDeclined: the user chose not to authorize capture.
const USER_DECLINED: isize = -3801;
/// SCStreamErrorUserStopped: someone chose to stop sharing the screen.
const USER_STOPPED: isize = -3817;
/// SCStreamErrorSystemStoppedStream: the system stopped the stream (macOS 15+).
const SYSTEM_STOPPED: isize = -3821;
/// How long a source may wait for its hidden apps before it opens. Within
/// the engine's own limit, so its reason is the one that shows.
const HIDE_TIMEOUT: Duration = Duration::from_secs(6);
/// How soon to ask for a black frame again when every frame is in use.
const BLACK_RETRY: Duration = Duration::from_millis(50);

#[link(name = "ScreenCaptureKit", kind = "framework")]
unsafe extern "C" {
    static SCStreamErrorDomain: *const std::ffi::c_void;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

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
    /// Bounds `content()` and `start()` while `capture_screen` waits within
    /// [`HIDE_TIMEOUT`]; cleared once opened.
    open_deadline: Mutex<Option<Instant>>,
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
        let mut frames = lock(&self.frames);
        let Some(pool) = &mut frames.pool else {
            return Ok(true); // Nothing went out yet.
        };
        let Some(frame) = pool.black()? else {
            return Ok(false);
        };
        tag_screen_frame(&frame);
        let after = |latest: Time| Time::from_nanos(latest.as_nanos().saturating_add(1));
        let at = frames.latest.map_or(now, |latest| now.max(after(latest)));
        if self.gate.blank(|| (self.sink.frame)(frame, at)) {
            frames.latest = Some(at);
        }
        Ok(true)
    }

    fn note_transient_hold(&self) {
        let cutoff = crate::host_time();
        let mut frames = lock(&self.frames);
        frames.drop_until = Some(frames.drop_until.map_or(cutoff, |prev| prev.max(cutoff)));
    }

    /// Deliver `buffer` from `stream` stamped `at`. Returns `Ok(true)` when a
    /// newer replacement stream's frame was skipped for being stale
    /// (`at <= latest`), so the caller may request a one-shot refresh.
    fn deliver(
        &self,
        stream: u64,
        buffer: &CVPixelBuffer,
        at: Time,
        borrowed: &Arc<AtomicUsize>,
    ) -> Result<bool> {
        let gate = &self.gate;
        // Never redate an older frame forward to `latest + 1`: `FrameSlot`
        // relies on confirmed capture timestamps to block pre-uncover pixels
        // after Cover lifts.
        if lock(&self.frames).is_stale(at) {
            return Ok(stream > gate.current() && gate.wants(stream));
        }
        // Run the post-arrival hidden-app check outside `self.frames` and
        // before reserving or copying any pixel buffer.
        let mut revision = match gate.check(stream) {
            Check::Ready(revision) => revision,
            Check::Drop => return Ok(false),
            Check::Hold => {
                self.note_transient_hold();
                return Ok(false);
            }
        };
        // CoreVideo mirrors `ShouldPropagate` attachments across every
        // `CVPixelBuffer` sharing an `IOSurface`, so buffers missing any
        // Rec.709 tag (such as untagged 10-bit `x420`) must spill to an owned
        // copy before `tag_screen_frame` writes to them.
        let tagged = has_screen_color_tags(buffer);
        let max_borrowed = if tagged { MAX_BORROWED } else { 0 };
        let prepared = {
            let mut frames = lock(&self.frames);
            if frames.is_stale(at) {
                return Ok(stream > gate.current() && gate.wants(stream));
            }
            let Some(prepared) =
                crate::FramePool::adopt_or_copy(&mut frames.pool, buffer, borrowed, max_borrowed)?
            else {
                return Ok(false);
            };
            prepared
        };
        // Perform any spill copy outside `self.frames` so a concurrent
        // one-shot screenshot or `black()` is not held behind a CPU copy.
        let frame = prepared.finish(buffer)?;
        if tagged {
            check_screen_color_space(&frame);
        } else {
            tag_screen_frame(&frame);
        }
        let mut pending = Some(frame);
        loop {
            let outcome = {
                let mut frames = lock(&self.frames);
                // Re-check after unlocking during the copy so a delayed frame
                // cannot overtake a newer frame or `Delivery::black`.
                if frames.is_stale(at) {
                    return Ok(stream > gate.current() && gate.wants(stream));
                }
                let outcome = gate.admit_checked(stream, revision, || {
                    if let Some(frame) = pending.take() {
                        (self.sink.frame)(frame, at);
                    }
                });
                if matches!(outcome, Admit::Delivered(_)) {
                    frames.latest = Some(at);
                }
                outcome
            };
            match outcome {
                Admit::Delivered(held) => {
                    emit_held(held);
                    return Ok(false);
                }
                Admit::Drop => return Ok(false),
                Admit::Retry => match gate.check(stream) {
                    Check::Ready(next) => revision = next,
                    Check::Drop => return Ok(false),
                    Check::Hold => {
                        self.note_transient_hold();
                        return Ok(false);
                    }
                },
            }
        }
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
        let snapshot = lock(&self.streams.running)
            .last()
            .map(|(_, newest)| newest.snapshot.clone());
        // The newest leaves out what is hidden now.
        if let Some(snapshot) = snapshot {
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
            self.streams.delivery.gate.set_watched(true);
            let streams = self.streams.clone();
            let watch = move || {
                let gate = &streams.delivery.gate;
                loop {
                    let next = autoreleasepool(|_| gate.step(&*streams));
                    if !gate.wait(next) {
                        // One that was starting while the capture closed.
                        autoreleasepool(|_| streams.stop());
                        return;
                    }
                }
            };
            let thread = std::thread::Builder::new().name("hidden apps".into());
            if let Err(err) = thread.spawn(watch) {
                self.streams.delivery.gate.set_watched(false);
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
            let done = autoreleasepool(|_| self.delivery.black(crate::host_time()));
            // An error is as good as no frame: the old picture must go.
            if !matches!(done, Ok(true)) {
                self.black_after(BLACK_RETRY);
            }
        };
        if queue.after(at, work).is_err() {
            isocast_diagnostics::diagnostic!("warn"; "hidden apps: no timer for a black picture");
        }
    }

    fn step_timeout(&self, default: Duration) -> Result<Duration> {
        let Some(deadline) = *lock(&self.open_deadline) else {
            return Ok(default);
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("timed out waiting for ScreenCaptureKit");
        }
        Ok(remaining.min(default))
    }

    fn stop(&self) {
        let running = std::mem::take(&mut *lock(&self.running));
        if running.is_empty() {
            return;
        }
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
        drop(tx);
        let deadline = Instant::now() + STREAM_TIMEOUT;
        for _ in 0..count {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || rx.recv_timeout(remaining).is_err() {
                break;
            }
        }
    }

    /// Start a stream that shows `filter`, as stream `id` of the capture.
    fn run(&self, id: u64, filter: Retained<SCContentFilter>, timeout: Duration) -> Result<()> {
        struct SendStream(Retained<SCStream>);
        // SAFETY: SCStream may be started and stopped from any thread.
        unsafe impl Send for SendStream {}

        let output = StreamOutput::new(
            self.delivery.clone(),
            id,
            Some((filter.clone(), self.config.clone())),
        );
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

        // 0 = pending, 1 = completed, 2 = timed out (stop if start lands late).
        let phase = Arc::new(AtomicU8::new(0));
        let callback_phase = phase.clone();
        let late_stream = SendStream(stream.clone());
        let (tx, rx) = mpsc::channel();
        let handler = RcBlock::new(move |error: *mut NSError| {
            let error = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
            if callback_phase
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                let late: &SendStream = &late_stream;
                if error.is_none() {
                    unsafe { late.0.stopCaptureWithCompletionHandler(None) };
                }
                return;
            }
            let _ = tx.send(error);
        });
        unsafe { stream.startCaptureWithCompletionHandler(Some(&handler)) };
        let label = &self.label;
        let started = match rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(_) => {
                if phase
                    .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    // Stop now in case the stream already transitioned, and
                    // `handler` will also stop it if it succeeds late.
                    unsafe { stream.stopCaptureWithCompletionHandler(None) };
                    bail!("capturing {label:?} did not start in time");
                }
                match rx.recv() {
                    Ok(result) => result,
                    Err(_) => bail!("capturing {label:?} did not start in time"),
                }
            }
        };
        if let Some(error) = started {
            bail!("could not start capturing {label:?}: {error}");
        }
        let snapshot = Snapshot {
            filter,
            config: self.config.clone(),
            output,
        };
        let running = Running { stream, snapshot };
        let mut active = lock(&self.running);
        if self.delivery.gate.is_closed() {
            drop(active);
            unsafe { running.stream.stopCaptureWithCompletionHandler(None) };
            bail!("capturing {label:?} closed while starting");
        }
        active.push((id, running));
        Ok(())
    }
}

fn all_content_within(timeout: Duration) -> Result<Retained<SCShareableContent>> {
    struct Content(Retained<SCShareableContent>);
    // SAFETY: SCShareableContent is immutable after creation.
    unsafe impl Send for Content {}

    let (tx, rx) = mpsc::channel();
    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let result = match unsafe { content.as_ref() } {
                Some(content) => Ok(Content(content.retain())),
                None => Err(unsafe { error.as_ref() }
                    .map(|e| e.localizedDescription().to_string())
                    .unwrap_or_else(|| "unknown error".into())),
            };
            let _ = tx.send(result);
        },
    );
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            false, false, &handler,
        )
    };
    let content = rx
        .recv_timeout(timeout)
        .context("ScreenCaptureKit did not answer in time")?
        .map_err(|e| anyhow!("ScreenCaptureKit: {e}"))?;
    Ok(content.0)
}

impl Screen for Streams {
    type Content = Retained<SCShareableContent>;

    fn content(&self) -> Result<(Self::Content, Vec<App>)> {
        let content = if lock(&self.open_deadline).is_some() {
            all_content_within(self.step_timeout(CONTENT_TIMEOUT)?)?
        } else {
            all_content()?
        };
        let apps = unsafe { content.applications() }
            .iter()
            .map(|app| unsafe { (app.processID(), app.bundleIdentifier().to_string()) })
            .collect();
        Ok((content, apps))
    }

    fn start(&self, id: u64, content: &Self::Content, hide: &[i32]) -> Result<()> {
        let display = (self.display).context("only a whole display can leave apps out")?;
        let timeout = self.step_timeout(STREAM_TIMEOUT)?;
        self.run(id, display_filter(content, display, hide)?, timeout)
    }

    fn keep(&self, streams: &[u64]) {
        let mut removed = Vec::new();
        {
            let mut running = lock(&self.running);
            for at in (0..running.len()).rev() {
                if !streams.contains(&running[at].0) {
                    removed.push(running.remove(at).1);
                }
            }
        }
        // Stop outside `self.running` and without capturing `Running` inside
        // the completion block (which would leak if ScreenCaptureKit never
        // invokes it).
        for old in removed {
            unsafe { old.stream.stopCaptureWithCompletionHandler(None) };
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
            autoreleasepool(|_| {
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
        autoreleasepool(|_| {
            self.streams.delivery.gate.close();
            self.streams.stop();
        });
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
    autoreleasepool(|_| capture_screen_in_pool(target, fps, ten_bit, cursor, sink))
}

fn capture_screen_in_pool(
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
        queue: crate::interactive_queue("isocast.display-capture"),
        label,
        display: id,
        open_deadline: Mutex::new(None),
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
        *lock(&streams.open_deadline) = Some(deadline);
        loop {
            let next = autoreleasepool(|_| gate.step(&*streams));
            if gate.ready() {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let why = gate.trouble().map(|why| format!(": {why}"));
                bail!(
                    "its hidden apps can't be left out yet{}",
                    why.unwrap_or_default()
                );
            }
            gate.wait(Some(next.map_or(remaining, |next| next.min(remaining))));
        }
        *lock(&streams.open_deadline) = None;
        capture.watch();
    } else {
        let filter = match (filter, id) {
            (Some(filter), _) => filter,
            (None, Some(id)) => display_filter(&content, id, &[])?,
            (None, None) => unreachable!("a window or app has a filter of its own"),
        };
        streams.run(gate.open(), filter, STREAM_TIMEOUT)?;
    }
    Ok((capture, CaptureFormat { width, height, fps }))
}

/// Whether an app's name or bundle id matches `query`: exactly, or the
/// name contains it, ignoring case. An empty/blank query matches nothing.
pub(crate) fn app_matches(app: &SCRunningApplication, query: &str) -> bool {
    if query.trim().is_empty() {
        return false;
    }
    let name = unsafe { app.applicationName() }.to_string();
    let bundle = unsafe { app.bundleIdentifier() }.to_string();
    app_text_matches(&name, &bundle, query)
}

fn app_text_matches(name: &str, bundle: &str, query: &str) -> bool {
    if query.trim().is_empty() {
        return false;
    }
    let query = query.to_lowercase();
    let name = name.to_lowercase();
    let bundle = bundle.to_lowercase();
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
    /// Live zero-copy `CVPixelBuffer`s borrowed from this `SCStream` across
    /// all `FrameUse` domains.
    borrowed: Arc<AtomicUsize>,
    /// Filter and config used to request one fresh snapshot if a replacement
    /// stream's first frame arrives with a stale PTS (`<= latest`).
    refresh: Option<(Retained<SCContentFilter>, Retained<SCStreamConfiguration>)>,
    refreshed: AtomicBool,
}

#[derive(Default)]
struct Pictures {
    pool: Option<crate::FramePool>,
    latest: Option<Time>,
    /// Drop in-flight frames captured at or before this host time after a
    /// transient window-list failure, without burning the live `SCStream`.
    drop_until: Option<Time>,
}

impl Pictures {
    fn is_stale(&self, at: Time) -> bool {
        self.latest.is_some_and(|latest| at <= latest)
            || self.drop_until.is_some_and(|cutoff| at <= cutoff)
    }
}

fn is_terminal_stream_error(error: &NSError) -> bool {
    // SAFETY: `SCStreamErrorDomain` is an exported global `NSString` constant
    // in ScreenCaptureKit; guard against null before borrowing.
    let Some(domain) = (unsafe { SCStreamErrorDomain.cast::<NSString>().as_ref() }) else {
        return false;
    };
    error.domain().isEqualToString(domain)
        && matches!(error.code(), USER_DECLINED | USER_STOPPED | SYSTEM_STOPPED)
}

fn has_screen_color_tags(buffer: &CVPixelBuffer) -> bool {
    // SAFETY: these exported constants are valid CFStrings.
    unsafe {
        buffer.has_attachment(kCVImageBufferColorPrimariesKey)
            && buffer.has_attachment(kCVImageBufferTransferFunctionKey)
            && buffer.has_attachment(kCVImageBufferYCbCrMatrixKey)
    }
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
            autoreleasepool(|_| {
                if kind == SCStreamOutputType::Screen
                    && let Some((frame, at)) = complete_frame(sample)
                    && let Err(error) = self.deliver(&frame, at)
                {
                    (self.ivars().delivery.sink.stopped)(format!(
                        "capture frame isolation: {error:#}"
                    ));
                }
            });
        }
    }

    unsafe impl SCStreamDelegate for StreamOutput {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            autoreleasepool(|_| {
                let ivars = self.ivars();
                let terminal = is_terminal_stream_error(error);
                if ivars.delivery.gate.stopped(ivars.stream, terminal) {
                    (ivars.delivery.sink.stopped)(error.localizedDescription().to_string());
                }
            });
        }
    }
);

fn check_screen_color_space(frame: &PixelBuffer) {
    // One guard per process; unnamed ICC spaces cannot be compared by name.
    static CHECK_COLOR_SPACE: Once = Once::new();
    CHECK_COLOR_SPACE.call_once(|| {
        // SAFETY: the exported key is a valid CFString; no attachment-mode
        // output is requested. Inspect, but never replace, the attachment.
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
}

/// The stream requests SDR Rec.709. SCK can omit the explicit YCbCr tags
/// on x420 buffers. Make the encoder input's tags agree with that request,
/// filling only our owned copy, never the capture's buffer (or a wrapper
/// sharing its `IOSurface`). The fallback is coupled to the SDR Rec.709
/// configuration above, not a general default. Call before handing the frame
/// to the sink.
fn tag_screen_frame(frame: &PixelBuffer) {
    check_screen_color_space(frame);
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
    fn deliver(&self, buffer: &CVPixelBuffer, at: Time) -> Result<()> {
        let ivars = self.ivars();
        let needs_refresh = ivars
            .delivery
            .deliver(ivars.stream, buffer, at, &ivars.borrowed)?;
        if needs_refresh
            && let Some((filter, config)) = &ivars.refresh
            && !ivars.refreshed.swap(true, Ordering::AcqRel)
        {
            Snapshot {
                filter: filter.clone(),
                config: config.clone(),
                output: self.retain(),
            }
            .request();
        }
        Ok(())
    }

    fn new(
        delivery: Arc<Delivery>,
        stream: u64,
        refresh: Option<(Retained<SCContentFilter>, Retained<SCStreamConfiguration>)>,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars {
            delivery,
            stream,
            borrowed: Arc::new(AtomicUsize::new(0)),
            refresh,
            refreshed: AtomicBool::new(false),
        });
        unsafe { msg_send![super(this), init] }
    }
}

fn capture_time(sample: &CMSampleBuffer) -> Option<Time> {
    cm_time_to_host(unsafe { sample.presentation_time_stamp() })
}

fn cm_time_to_host(pts: CMTime) -> Option<Time> {
    if pts.timescale <= 0
        || !pts.flags.contains(CMTimeFlags::Valid)
        || pts.flags.intersects(CMTimeFlags::ImpliedValueFlagsMask)
    {
        return None;
    }
    let nanos = (pts.value as i128) * 1_000_000_000 / (pts.timescale as i128);
    i64::try_from(nanos).ok().map(Time::from_nanos)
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
    use crate::hidden::{Bundle, Identity, Process, owners, read_processes};
    use isocast_engine::FramePool as _;
    use objc2_core_foundation::{CFRetained, CFString};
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
        let output = StreamOutput::new(delivery.clone(), delivery.gate.open(), None);
        // A pending stream sample arrives after a newer snapshot. On the
        // next cut the stream wins, followed by a late snapshot and a tie.
        for at in [10, 30, 20, 50, 40, 50, 60] {
            output.deliver(&sample.0, Time::from_nanos(at)).unwrap();
        }
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [10, 30, 50, 60]);
        // A replacement stream must never redate an older or tied PTS forward
        // (which would bypass Cover). Once it delivers a strictly newer PTS,
        // it takes over and the old stream is done.
        let next = StreamOutput::new(delivery.clone(), delivery.gate.open(), None);
        next.deliver(&sample.0, Time::from_nanos(40)).unwrap();
        next.deliver(&sample.0, Time::from_nanos(60)).unwrap();
        output.deliver(&sample.0, Time::from_nanos(70)).unwrap();
        next.deliver(&sample.0, Time::from_nanos(80)).unwrap();
        output.deliver(&sample.0, Time::from_nanos(90)).unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [70, 80]);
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
        windows_fail: bool,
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
        responsible: i32,
        unknown_path: bool,
        sck_id: Option<String>,
        omit_from_sck: bool,
        window: bool,
        offscreen_window: bool,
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
                    ppid: 1,
                    started: mac.clock.as_micros() as u64,
                    name: [0; 17],
                },
                bundles: bundles.collect(),
                responsible: pid,
                unknown_path: false,
                sck_id: None,
                omit_from_sck: false,
                window: false,
                offscreen_window: false,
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
            let app = &mac.apps[&process.pid];
            let bundles = app.bundles.clone();
            let unknown_path = app.unknown_path;
            let responsible = app.responsible;
            let settled = !unknown_path && bundles.first().is_none_or(|b| b.id.is_some());
            Identity {
                responsible,
                age: mac.clock - Duration::from_micros(process.started),
                settled,
                unknown_path,
                bundles,
            }
        }

        fn window_owners(&self) -> Result<HashSet<i32>> {
            let mac = self.lock();
            anyhow::ensure!(
                !mac.windows_fail,
                "a window closed before it could be checked"
            );
            let open = mac
                .apps
                .iter()
                .filter(|(_, app)| app.window || app.offscreen_window);
            Ok(open.map(|(pid, _)| *pid).collect())
        }

        fn onscreen_window_owners(&self) -> Result<HashSet<i32>> {
            let mac = self.lock();
            anyhow::ensure!(
                !mac.windows_fail,
                "a window closed before it could be checked"
            );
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
            let open = mac
                .apps
                .iter()
                .filter(|(_, app)| app.window && !app.omit_from_sck);
            let apps = open
                .filter_map(|(pid, app)| {
                    let id = app
                        .sck_id
                        .clone()
                        .or_else(|| app.bundles.first()?.id.clone())?;
                    Some((*pid, id))
                })
                .collect();
            Ok(((), apps))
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

    /// Its bundle can be on a disk macOS asks about, or still be copied:
    /// fail closed until `identify` or ScreenCaptureKit resolves its id.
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
        assert!(!gate.admit(1, || panic!("unidentified app may be hidden")));
        assert_eq!(gate.step(&mac), Some(Duration::from_millis(30)));
        mac.pass(Duration::from_secs(600));
        // Past OPENING, back off to 250 ms and report trouble.
        assert_eq!(gate.step(&mac), Some(Duration::from_millis(250)));
        assert!(gate.trouble().is_some());
        assert!(mac.lock().streams.is_empty());
        let asked = mac.lock().asked;
        for _ in 0..100 {
            gate.step(&mac);
        }
        assert_eq!(mac.lock().asked, asked, "asked again before retry interval");
        mac.lock().apps.get_mut(&secret).unwrap().bundles[0].id = Some(MESSAGES.into());
        mac.pass(Duration::from_millis(250));
        gate.step(&mac);
        let after = mac.newest();
        assert_eq!(mac.hides(after), [secret]);
        assert!(gate.admit(after, || ()));
    }

    #[test]
    fn sck_id_survives_reidentify_and_unknown_path_and_responsible_fail_closed() {
        let (mac, gate) = hiding_messages();
        // Guarded nameless .app resolved only by SCShareableContent stays
        // hidden as Role::App even after a later unsettled identify().
        let secret = mac.launch(&["com.example.unknown"]);
        {
            let mut m = mac.lock();
            let app = m.apps.get_mut(&secret).unwrap();
            app.bundles[0] = Bundle {
                id: None,
                name: "Renamed".into(),
                app: true,
            };
            app.sck_id = Some(MESSAGES.into());
        }
        mac.window(secret, true);
        gate.step(&mac);
        let s2 = mac.newest();
        assert_eq!(mac.hides(s2), [secret]);
        assert!(gate.admit(s2, || ()));
        // Re-identify while still unsettled: sck_id must not be wiped.
        mac.pass(Duration::from_secs(10));
        assert!(gate.admit(s2, || ()));
        // A helper whose responsible PID flips to `secret` holds once windowed.
        let helper = mac.launch(&["com.example.svc"]);
        {
            let mut m = mac.lock();
            let app = m.apps.get_mut(&helper).unwrap();
            app.bundles[0] = Bundle {
                id: None,
                name: "svc".into(),
                app: false,
            };
        }
        mac.window(helper, true);
        assert!(gate.admit(s2, || ()));
        mac.lock().apps.get_mut(&helper).unwrap().responsible = secret;
        mac.pass(Duration::from_millis(50));
        assert!(!gate.admit(s2, || panic!("helper of hidden app")));
        // Unnameable on-screen helper window (absent from SCK) backs off past OPENING.
        mac.lock().apps.get_mut(&helper).unwrap().omit_from_sck = true;
        mac.pass(Duration::from_secs(4));
        assert_eq!(gate.step(&mac), Some(Duration::from_millis(250)));
        assert!(gate.trouble().is_some());
        // Once only offscreen, an unnameable helper no longer freezes capture;
        // returning on screen holds again immediately.
        {
            let mut m = mac.lock();
            let app = m.apps.get_mut(&helper).unwrap();
            app.window = false;
            app.offscreen_window = true;
        }
        gate.step(&mac);
        let s_off = mac.newest();
        assert!(gate.admit(s_off, || ()));
        mac.window(helper, true);
        assert!(!gate.admit(s_off, || panic!("unnameable helper on screen")));
        mac.quit(helper);

        // An ordered-out popup (offscreen only) of a normal helper is still
        // caught by `OptionAll` before it is known to be absent from SCK.
        let popup = mac.launch(&["com.apple.MobileSMS.popup", MESSAGES]);
        gate.step(&mac);
        let s_pop = mac.newest();
        assert!(gate.admit(s_pop, || ()));
        mac.lock().apps.get_mut(&popup).unwrap().offscreen_window = true;
        assert!(!gate.admit(s_pop, || panic!("ordered-out popup leaked")));
        mac.quit(popup);

        // Transient proc_pidpath failure (ppid != 1) stays open without a
        // window, holds once it owns an on-screen window, and clears once read.
        let ghost = mac.launch(&[]);
        {
            let mut m = mac.lock();
            let app = m.apps.get_mut(&ghost).unwrap();
            app.process.ppid = 42;
            app.unknown_path = true;
        }
        gate.step(&mac);
        let s3 = mac.newest();
        assert!(gate.admit(s3, || ()));
        mac.window(ghost, true);
        assert!(!gate.admit(s3, || panic!("unidentified windowed process")));
        {
            let mut m = mac.lock();
            let app = m.apps.get_mut(&ghost).unwrap();
            app.unknown_path = false;
            app.bundles.push(Bundle {
                id: Some("com.example.harmless".into()),
                name: "Harmless".into(),
                app: true,
            });
        }
        mac.pass(Duration::from_millis(50));
        gate.step(&mac);
        let s4 = mac.newest();
        assert_eq!(mac.hides(s4), [secret]);
        assert!(gate.admit(s4, || ()));
    }

    #[test]
    fn a_window_macos_does_not_describe_is_asked_about_again() {
        let mut known = HashMap::new();
        let both = || Ok(HashSet::from([1, 2]));
        // `ask` error fails closed.
        assert!(owners(&mut known, both, |_| bail!("window server error")).is_err());
        // Omitting a still-present on-screen window fails closed, while keeping
        // the window that was described so only the omitted one is re-queried.
        let first = |ids: &[u32]| {
            Ok(ids
                .iter()
                .filter(|id| **id == 1)
                .map(|id| (*id, 10))
                .collect())
        };
        assert!(owners(&mut known, both, first).is_err());
        let second = |ids: &[u32]| {
            assert_eq!(ids, [2]);
            Ok(HashMap::from([(2, 20)]))
        };
        let found = owners(&mut known, both, second).unwrap();
        assert_eq!(found, HashSet::from([10, 20]));
        // One that closed in between may have been in the picture.
        let lists = std::cell::RefCell::new(vec![HashSet::from([1]), HashSet::from([1, 3])]);
        let closing = || Ok(lists.borrow_mut().pop().unwrap());
        assert!(owners(&mut known, closing, |_| Ok(HashMap::new())).is_err());

        // A transient window-list failure drops the frame without burning the stream.
        let (mac, gate) = hiding_messages();
        let _helper = mac.launch(&["com.apple.MobileSMS.helper", MESSAGES]);
        mac.lock().windows_fail = true;
        assert!(!gate.admit(1, || panic!("unchecked window")));
        gate.step(&mac);
        assert_eq!(mac.newest(), 1, "live stream must not be burned");
        mac.lock().windows_fail = false;
        assert!(gate.admit(1, || ()));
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
                drop_until: None,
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
        let mut sample_pool = crate::FramePool::ycbcr(16, 16).unwrap();
        let sample = sample_pool.take().unwrap().unwrap();
        let borrowed = Arc::new(AtomicUsize::new(0));
        // A replacement frame older than the black frame (51) must be dropped,
        // never redated forward to 52.
        assert!(
            delivery
                .deliver(mac.newest(), &sample.0, Time::from_nanos(50), &borrowed)
                .unwrap()
        );
        assert!(rx.try_recv().is_err());
        assert!(
            !delivery
                .deliver(mac.newest(), &sample.0, Time::from_nanos(100), &borrowed)
                .unwrap()
        );
        assert_eq!(rx.try_recv().ok(), Some(100));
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
        assert_eq!(this.ppid, std::os::unix::process::parent_id() as i32);
        let identity = mac.identify(this);
        assert!(identity.age < Duration::from_secs(3600), "{identity:?}");
        assert!(identity.bundles.is_empty());
        assert!(!identity.unknown_path);
        assert!(processes.iter().any(|p| p.pid == 1));
        let mut empty = Vec::new();
        let from_empty = read_processes(&mut empty).unwrap();
        assert!(from_empty.iter().any(|p| p.pid == own));
        // Missing proc_pidpath with ppid != 1 stays unsettled and flagged.
        let missing = mac.identify(&Process {
            pid: i32::MAX,
            ppid: 42,
            started: this.started,
            name: [0; 17],
        });
        assert!(!missing.settled && missing.unknown_path, "{missing:?}");
    }

    #[test]
    fn unwatched_stream_error_and_terminal_domains_stop_capture() {
        let gate = Gate::new(FakeMac::default(), Vec::new());
        let id = gate.open();
        assert!(gate.stopped(id, false), "unwatched pre-first-frame error");

        // SAFETY: `SCStreamErrorDomain` is a valid exported `NSString`.
        let sc_domain = unsafe { SCStreamErrorDomain.cast::<NSString>().as_ref() }.unwrap();
        let other_domain = NSString::from_str("com.example.other");
        let make = |domain: &NSString, code: isize| unsafe {
            NSError::errorWithDomain_code_userInfo(domain, code, None)
        };
        for code in [USER_DECLINED, USER_STOPPED, SYSTEM_STOPPED] {
            assert!(is_terminal_stream_error(&make(sc_domain, code)), "{code}");
            assert!(
                !is_terminal_stream_error(&make(&other_domain, code)),
                "foreign {code}"
            );
        }
        assert!(!is_terminal_stream_error(&make(sc_domain, -3802)));
    }

    #[test]
    fn cm_time_app_match_pointer_hotkey_and_untagged_borrow_guards() {
        assert_eq!(
            cm_time_to_host(unsafe { CMTime::new(1, 2) }),
            Some(Time::from_nanos(500_000_000))
        );
        assert_eq!(cm_time_to_host(unsafe { CMTime::new(i64::MAX, 1) }), None);
        assert_eq!(cm_time_to_host(unsafe { CMTime::new(i64::MIN, 1) }), None);
        let mut bad = unsafe { CMTime::new(1, 1) };
        bad.timescale = 0;
        assert_eq!(cm_time_to_host(bad), None);
        bad.timescale = -1;
        assert_eq!(cm_time_to_host(bad), None);
        bad.timescale = 1;
        bad.flags = CMTimeFlags::empty();
        assert_eq!(cm_time_to_host(bad), None);
        bad.flags = CMTimeFlags::Valid | CMTimeFlags::ImpliedValueFlagsMask;
        assert_eq!(cm_time_to_host(bad), None);

        assert!(!app_text_matches("Safari", "com.apple.Safari", ""));
        assert!(!app_text_matches("Safari", "com.apple.Safari", "   "));
        assert!(app_text_matches("Safari", "com.apple.Safari", "saf"));
        assert!(app_text_matches(
            "Safari",
            "com.apple.Safari",
            "com.apple.safari"
        ));

        let now = Time::from_nanos(1_000_000_000);
        assert_eq!(
            crate::pointer::click_time(now, 0.5),
            Some(Time::from_nanos(500_000_000))
        );
        for since in [
            1.0,
            2.0,
            1e10,
            1.844e10,
            f64::MAX,
            f64::NAN,
            f64::INFINITY,
            -1.0,
        ] {
            assert_eq!(crate::pointer::click_time(now, since), None, "{since}");
        }
        assert_eq!(
            crate::pointer::click_time(Time::from_nanos(i64::MIN), 1.0),
            None
        );

        // SAFETY: null is explicitly handled, and `cg` is a live `CGEventRef`.
        unsafe {
            assert_eq!(crate::hotkeys::media_key_data(std::ptr::null()), None);
            if let Some(cg) = objc2_core_graphics::CGEvent::new(None) {
                assert_eq!(
                    crate::hotkeys::media_key_data(CFRetained::as_ptr(&cg).as_ptr().cast()),
                    None
                );
            }
        }

        // A tagged frame is borrowed zero-copy while still initializing
        // `frames.pool` for `Delivery::black`. An untagged frame spills to an
        // owned copy so `ShouldPropagate` Rec.709 tags never mutate the
        // source buffer's shared `IOSurface`.
        let mut pool = crate::FramePool::ycbcr(16, 16).unwrap();
        let tagged = pool.take().unwrap().unwrap();
        assert!(has_screen_color_tags(&tagged.0));
        let untagged = pool.take().unwrap().unwrap();
        untagged.0.remove_all_attachments();
        assert!(!has_screen_color_tags(&untagged.0));
        let (tx, rx) = mpsc::channel();
        let delivery = Arc::new(Delivery {
            sink: VideoSink {
                frame: Box::new(move |frame, _| tx.send(frame).unwrap()),
                stopped: Box::new(|reason| panic!("{reason}")),
            },
            frames: Mutex::default(),
            gate: Gate::new(Mac::new(), Vec::new()),
        });
        let output = StreamOutput::new(delivery.clone(), delivery.gate.open(), None);
        output.deliver(&tagged.0, Time::from_nanos(10)).unwrap();
        let delivered_tagged = rx.try_recv().unwrap();
        assert_eq!(output.ivars().borrowed.load(Ordering::Acquire), 1);
        assert!(std::ptr::eq(&*delivered_tagged.0, &*tagged.0));
        assert!(
            lock(&delivery.frames)
                .pool
                .as_mut()
                .unwrap()
                .black()
                .unwrap()
                .is_some()
        );

        output.deliver(&untagged.0, Time::from_nanos(20)).unwrap();
        let delivered_untagged = rx.try_recv().unwrap();
        assert_eq!(output.ivars().borrowed.load(Ordering::Acquire), 1);
        assert!(!std::ptr::eq(&*delivered_untagged.0, &*untagged.0));
        assert!(!has_screen_color_tags(&untagged.0));
        assert!(has_screen_color_tags(&delivered_untagged.0));
        drop(delivered_tagged);
        assert_eq!(output.ivars().borrowed.load(Ordering::Acquire), 0);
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
