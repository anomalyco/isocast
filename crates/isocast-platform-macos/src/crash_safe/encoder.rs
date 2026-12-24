//! The recording video encoder: a VTCompressionSession with the same
//! settings `writer.rs` gives AVAssetWriter (constant quality, a keyframe
//! every second, no reordering, hardware H.264/HEVC, Rec. 709 tags), whose
//! compressed samples the crash-safe writer puts into fragments itself.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use isocast_engine::VideoTrackSpec;
use isocast_protocol::Codec;
use objc2_core_foundation::{
    CFBoolean, CFData, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime, CMTimeFlags, CMVideoCodecType,
    CMVideoFormatDescriptionGetDimensions, kCMFormatDescriptionExtension_Depth,
    kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms,
    kCMVideoCodecType_AppleProRes422, kCMVideoCodecType_AppleProRes422HQ,
    kCMVideoCodecType_AppleProRes422LT, kCMVideoCodecType_AppleProRes422Proxy,
    kCMVideoCodecType_AppleProRes4444, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_ITU_R_709_2,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
};
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionCopyProperty, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_ColorPrimaries,
    kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
    kVTCompressionPropertyKey_PixelTransferProperties, kVTCompressionPropertyKey_ProfileLevel,
    kVTCompressionPropertyKey_Quality, kVTCompressionPropertyKey_RealTime,
    kVTCompressionPropertyKey_TransferFunction, kVTCompressionPropertyKey_YCbCrMatrix,
    kVTEncodeFrameOptionKey_ForceKeyFrame, kVTPixelTransferPropertyKey_ScalingMode,
    kVTProfileLevel_HEVC_Main10_AutoLevel, kVTScalingMode_Letterbox,
    kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
    kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
};

use crate::PixelBuffer;

/// Keyframe at least every second, as the AVAssetWriter path asks.
const KEYFRAME_INTERVAL_SECONDS: f64 = 1.0;
/// Bound `complete_frames` when dropping an unfinished session.
const DROP_COMPLETE_WAIT: Duration = Duration::from_secs(2);
/// Bound `VTCompressionSessionInvalidate` when tearing down a failed or
/// timed-out session so a wedged `VTEncoderXPCService` cannot hang Stop.
const INVALIDATE_WAIT: Duration = Duration::from_secs(1);
/// `kVTPropertyNotSupportedErr` and `kVTParameterErr` (from `VTErrors.h`).
const VT_PROPERTY_NOT_SUPPORTED_ERR: i32 = -12900;
const VT_PARAMETER_ERR: i32 = -12902;
/// Transient encoder session / `VTEncoderXPCService` errors (from `VTErrors.h`)
/// that can recover on a fresh `VTCompressionSession`.
const VT_INVALID_SESSION_ERR: i32 = -12903;
const VT_VIDEO_ENCODER_MALFUNCTION_ERR: i32 = -12912;
const VT_VIDEO_ENCODER_NOT_AVAILABLE_NOW_ERR: i32 = -12915;

/// A VideoToolbox `OSStatus` error, kept typed inside `anyhow::Error` so
/// `CrashSafeWriter` can identify transient session failures cleanly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct VtStatusError {
    status: i32,
    context: &'static str,
}

impl std::fmt::Display for VtStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (error {})", self.context, self.status)
    }
}

impl std::error::Error for VtStatusError {}

/// Return the VideoToolbox status code when `err` is a transient encoder
/// session failure (`-12903`, `-12912`, or `-12915`).
pub(super) fn recoverable_status(err: &anyhow::Error) -> Option<i32> {
    let status = err.downcast_ref::<VtStatusError>()?.status;
    matches!(
        status,
        VT_INVALID_SESSION_ERR
            | VT_VIDEO_ENCODER_MALFUNCTION_ERR
            | VT_VIDEO_ENCODER_NOT_AVAILABLE_NOW_ERR
    )
    .then_some(status)
}

/// A retained compressed `CMBlockBuffer` delivered by VideoToolbox. The writer
/// copies it once straight into its reusable fragment buffer and drops it
/// immediately, avoiding zero-fill, intermediate `Vec` copies, and holding
/// VideoToolbox output buffers across a fragment interval.
pub struct EncodedBytes {
    block: CFRetained<CMBlockBuffer>,
    len: usize,
}

// SAFETY: compressed `CMBlockBuffer`s delivered by VideoToolbox are immutable
// payloads with atomic CoreFoundation reference counts.
unsafe impl Send for EncodedBytes {}

impl EncodedBytes {
    pub fn byte_len(&self) -> usize {
        self.len
    }

    /// Append the sample bytes into `out`'s spare capacity without zero-fill.
    /// Leaves `out.len()` unchanged if CoreMedia reports an error.
    pub fn append_to(&self, out: &mut Vec<u8>) -> Result<()> {
        if self.len == 0 {
            return Ok(());
        }
        out.reserve(self.len);
        let start = out.len();
        let dst = out.spare_capacity_mut().as_mut_ptr().cast::<c_void>();
        let dst = NonNull::new(dst).context("missing destination buffer pointer")?;
        // SAFETY: `reserve(self.len)` guarantees at least `self.len` writable
        // bytes at `dst`; `copy_data_bytes` writes all `self.len` bytes on 0.
        let status = unsafe { self.block.copy_data_bytes(0, self.len, dst) };
        if status != 0 {
            bail!("could not read an encoded frame (CoreMedia error {status})");
        }
        // SAFETY: `copy_data_bytes` returned 0, initializing `start..start + self.len`.
        unsafe { out.set_len(start + self.len) };
        Ok(())
    }
}

/// One compressed picture, as the encoder delivered it.
pub struct Encoded {
    /// Length-prefixed NAL units (H.264/HEVC) or the ProRes frame: the
    /// sample's bytes exactly as a movie stores them.
    pub data: EncodedBytes,
    /// Presentation time in the session's timescale.
    pub time: i64,
    pub sync: bool,
    pub format: CFRetained<CMFormatDescription>,
}

// SAFETY: `EncodedBytes` and `CMFormatDescription` are immutable and
// atomically reference-counted across threads.
unsafe impl Send for Encoded {}

pub(super) struct Output {
    pub(super) health: Arc<crate::pressure::EncodeHealth>,
    pub(super) sources: crate::frames::NativeFrames,
    pub(super) frames: Mutex<VecDeque<Result<Encoded>>>,
    ready: Condvar,
    pub(super) in_flight: AtomicU64,
    pub(super) dropped: AtomicU64,
    /// Set once teardown begins or a drain times out; late callbacks drop
    /// output instead of keeping buffers alive on a detached session.
    closed: AtomicBool,
    /// Ensures `VTCompressionSessionInvalidate` runs at most once between a
    /// timed-out `complete_frames` worker and the caller's teardown worker.
    invalidate_started: AtomicBool,
    timescale: i32,
}

impl Output {
    pub(super) fn new(fps: u32, timescale: i32) -> Self {
        Self {
            health: crate::pressure::EncodeHealth::new(fps, false),
            sources: crate::frames::NativeFrames::default(),
            frames: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            in_flight: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            invalidate_started: AtomicBool::new(false),
            timescale,
        }
    }

    pub(super) fn lock_frames(&self) -> MutexGuard<'_, VecDeque<Result<Encoded>>> {
        self.frames
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record_drop(&self) {
        let _frames = self.lock_frames();
        self.dropped.fetch_add(1, Ordering::Relaxed);
        self.in_flight.fetch_sub(1, Ordering::Release);
        self.ready.notify_all();
    }

    fn drain_sources(&self) {
        let remaining = self.sources.drain();
        if remaining.is_empty() {
            return;
        }
        let count = remaining.len() as u64;
        for source in remaining {
            self.health.complete(source.submitted);
        }
        let _frames = self.lock_frames();
        self.in_flight.fetch_sub(count, Ordering::Release);
        self.ready.notify_all();
    }

    pub(super) fn wait_for_slot(&self, max_in_flight: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut frames = self.lock_frames();
        while self.in_flight.load(Ordering::Acquire) >= max_in_flight
            && !self.closed.load(Ordering::Acquire)
            && !frames.iter().any(Result::is_err)
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (guard, result) = self
                .ready
                .wait_timeout(frames, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            frames = guard;
            if result.timed_out() {
                break;
            }
        }
    }
}

struct SessionRef(CFRetained<VTCompressionSession>);

// SAFETY: `VTCompressionSession` is an atomically refcounted CFType; teardown
// helpers only run `complete_frames` once and `invalidate` once (guarded by
// `Output::invalidate_started`) while retaining `Arc<Output>`.
unsafe impl Send for SessionRef {}

/// Invalidates a newly created session if `VideoSession::new` returns early,
/// keeping `_output` (the callback refcon) alive until after `invalidate()`
/// and `CFRelease`.
struct SessionGuard {
    session: Option<CFRetained<VTCompressionSession>>,
    _output: Arc<Output>,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            unsafe { session.invalidate() };
        }
    }
}

pub struct VideoSession {
    // Field order matters: `session` must drop before `output` (its refcon).
    session: CFRetained<VTCompressionSession>,
    output: Arc<Output>,
    timescale: i32,
    frame_duration: CMTime,
    hardware_accelerated: Option<bool>,
    hw_reprobed: bool,
    completed: bool,
    invalidated: bool,
    need_sync: bool,
    force_keyframe: bool,
}

// SAFETY: VideoToolbox sessions may be used from any thread; this one is
// used by one thread at a time (with bounded teardown helpers retaining their
// own `CFRetained` and `Arc<Output>`).
unsafe impl Send for VideoSession {}

impl VideoSession {
    pub fn new(spec: &VideoTrackSpec, timescale: i32) -> Result<Self> {
        let output = Arc::new(Output::new(spec.fps, timescale));
        let hardware_only = matches!(spec.encoder.codec, Codec::H264 | Codec::Hevc);
        // Request hardware acceleration for all codecs (including ProRes on
        // Pro/Max/Ultra); require it only for H.264/HEVC so base chips can
        // still fall back to software ProRes.
        let mut keys =
            vec![unsafe { kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder }];
        if hardware_only {
            keys.push(unsafe {
                kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder
            });
        }
        let values = vec![CFBoolean::new(true); keys.len()];
        let specification = CFDictionary::<CFString, CFBoolean>::from_slices(&keys, &values);
        let create = |encoder_spec: Option<&CFDictionary>| {
            let mut raw = ptr::null_mut();
            isocast_diagnostics::fds::clear_os_error();
            let status = unsafe {
                VTCompressionSession::create(
                    None,
                    spec.width as i32,
                    spec.height as i32,
                    codec_type(spec.encoder.codec),
                    encoder_spec,
                    None,
                    None,
                    Some(encoded),
                    Arc::as_ptr(&output) as *mut c_void,
                    NonNull::from(&mut raw),
                )
            };
            let created = NonNull::new(raw).map(|ptr| unsafe { CFRetained::from_raw(ptr) });
            (status, created)
        };
        let (mut status, mut created) = create(Some(specification.as_opaque()));
        if !hardware_only && matches!(status, VT_PROPERTY_NOT_SUPPORTED_ERR | VT_PARAMETER_ERR) {
            if let Some(session) = created.take() {
                unsafe { session.invalidate() };
            }
            (status, created) = create(None);
        }
        let session = match created {
            Some(session) if status == 0 => session,
            other => {
                if let Some(session) = other {
                    unsafe { session.invalidate() };
                }
                // Out of descriptors, VideoToolbox also says -12908 (#92).
                if let Some(out) = isocast_diagnostics::fds::exhausted() {
                    bail!("{out} (VideoToolbox error {status})");
                }
                crate::pressure::session_failed(status);
                if status == -12908 {
                    bail!(
                        "no hardware {:?} encoder is free: this Mac's video encoders are busy with \
                         other recordings or streams; stop one, or record fewer ISO files",
                        spec.encoder.codec
                    );
                }
                bail!(
                    "VideoToolbox could not start a {:?} recording encoder for {}×{} (error {status})",
                    spec.encoder.codec,
                    spec.width,
                    spec.height
                );
            }
        };
        let mut guard = SessionGuard {
            session: Some(session),
            _output: Arc::clone(&output),
        };
        let session = guard.session.as_ref().expect("session");
        let set = |key: &CFString, value: &CFType| -> Result<()> {
            let status = unsafe { VTSessionSetProperty(session, key, Some(value)) };
            if status != 0 {
                bail!("the recording encoder refused {key} (error {status})");
            }
            Ok(())
        };
        unsafe {
            set(kVTCompressionPropertyKey_RealTime, CFBoolean::new(true))?;
            let rate = set(
                kVTCompressionPropertyKey_ExpectedFrameRate,
                &CFNumber::new_i32(spec.fps as i32),
            );
            // Software ProRes can refuse this advisory rate-control hint.
            // It is intra-frame: the submitted PTS/duration and movie track
            // still determine cadence, as on the AVAssetWriter path.
            if hardware_only {
                rate?;
            }
            // Frames of another size (the program drawn at the canvas size
            // for a smaller file) are scaled to fit, keeping their shape.
            let scaling = CFDictionary::<CFString, CFString>::from_slices(
                &[kVTPixelTransferPropertyKey_ScalingMode],
                &[kVTScalingMode_Letterbox],
            );
            let _ = set(
                kVTCompressionPropertyKey_PixelTransferProperties,
                scaling.as_opaque(),
            );
            set(
                kVTCompressionPropertyKey_ColorPrimaries,
                kCVImageBufferColorPrimaries_ITU_R_709_2,
            )?;
            set(
                kVTCompressionPropertyKey_TransferFunction,
                kCVImageBufferTransferFunction_ITU_R_709_2,
            )?;
            set(
                kVTCompressionPropertyKey_YCbCrMatrix,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            )?;
            if hardware_only {
                set(
                    kVTCompressionPropertyKey_Quality,
                    &CFNumber::new_f64(f64::from(spec.encoder.quality.value()) / 100.0),
                )?;
                set(
                    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                    &CFNumber::new_f64(KEYFRAME_INTERVAL_SECONDS),
                )?;
                // Presentation order is decode order: recoverable fragments
                // never hold pictures out of order (see writer.rs).
                set(
                    kVTCompressionPropertyKey_AllowFrameReordering,
                    CFBoolean::new(false),
                )?;
                if spec.encoder.codec == Codec::Hevc && crate::writer::disable_hevc_lookahead() {
                    let _ = set(
                        &CFString::from_str("LookAheadFrames"),
                        &CFNumber::new_i32(0),
                    );
                }
                if spec.encoder.codec == Codec::Hevc && spec.encoder.effective_bit_depth() == 10 {
                    set(
                        kVTCompressionPropertyKey_ProfileLevel,
                        kVTProfileLevel_HEVC_Main10_AutoLevel,
                    )?;
                }
            }
            let status = session.prepare_to_encode_frames();
            if status != 0 {
                bail!("the recording encoder could not prepare (error {status})");
            }
        }
        let hardware_accelerated = query_hardware_accelerated(session);
        let session = guard.session.take().expect("session");
        Ok(Self {
            session,
            output,
            timescale,
            hardware_accelerated,
            hw_reprobed: false,
            completed: true,
            invalidated: false,
            need_sync: false,
            force_keyframe: false,
            frame_duration: unsafe {
                CMTime::new(i64::from(timescale) / i64::from(spec.fps), timescale)
            },
        })
    }

    pub fn in_flight(&self) -> u64 {
        self.output.in_flight.load(Ordering::Acquire)
    }

    pub fn hardware_accelerated(&self) -> Option<bool> {
        self.hardware_accelerated
    }

    pub fn protect(&self, protected: bool) {
        self.output.health.protect(protected);
    }

    /// Frames the encoder itself discarded (a null or FrameDropped
    /// callback): accepted by `encode`, never delivered.
    pub fn dropped(&self) -> u64 {
        self.output.dropped.load(Ordering::Relaxed)
    }

    /// Wait until fewer than `max_in_flight` frames remain in VideoToolbox,
    /// an error arrives, the session closes, or `timeout` elapses.
    pub fn wait_for_slot(&self, max_in_flight: u64, timeout: Duration) {
        self.output.wait_for_slot(max_in_flight, timeout);
    }

    /// Ask VideoToolbox for a keyframe on the next accepted submission (used
    /// after reopening an H.264/HEVC session following a transient error).
    pub fn force_next_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    /// Submit a frame at `ticks` of the session timescale.
    pub fn encode(&mut self, frame: &PixelBuffer, ticks: i64) -> Result<()> {
        if self.invalidated {
            bail!("the recording encoder session was invalidated");
        }
        let time = unsafe { CMTime::new(ticks, self.timescale) };
        self.completed = false;
        self.output.in_flight.fetch_add(1, Ordering::AcqRel);
        let submitted = self.output.health.submit();
        let cookie = self.output.sources.insert(frame.clone(), submitted);
        let force_dict = self.force_keyframe.then(|| unsafe {
            CFDictionary::<CFString, CFBoolean>::from_slices(
                &[kVTEncodeFrameOptionKey_ForceKeyFrame],
                &[CFBoolean::new(true)],
            )
        });
        let options = force_dict.as_ref().map(|dict| dict.as_opaque());
        let mut flags = VTEncodeInfoFlags(0);
        let status = unsafe {
            self.session.encode_frame(
                &frame.0,
                time,
                self.frame_duration,
                options,
                cookie,
                &mut flags,
            )
        };
        if (status != 0 || flags.contains(VTEncodeInfoFlags::FrameDropped))
            && let Some(source) = self.output.sources.take(cookie)
        {
            self.output.health.complete(source.submitted);
            drop(source);
            let _frames = self.output.lock_frames();
            self.output.in_flight.fetch_sub(1, Ordering::Release);
            if status == 0 {
                self.output.dropped.fetch_add(1, Ordering::Relaxed);
            }
            self.output.ready.notify_all();
        }
        if status != 0 {
            return Err(VtStatusError {
                status,
                context: "the recording encoder refused a frame",
            }
            .into());
        }
        if !flags.contains(VTEncodeInfoFlags::FrameDropped) {
            self.force_keyframe = false;
        }
        Ok(())
    }

    /// Everything the encoder has delivered so far, without waiting. Keeps
    /// `Ok` frames delivered before the first error (and after an error,
    /// resumes only at the next sync frame) so callers can flush them before
    /// failing the file.
    pub fn drain(&mut self) -> (Vec<Encoded>, Option<anyhow::Error>) {
        let (ok, err) = {
            let mut frames = self.output.lock_frames();
            split_drained(&mut frames, &mut self.need_sync, |f| f.sync)
        };
        // Re-query once after the first output frame: some ProRes sessions
        // only expose their hardware-acceleration state once encoding begins.
        if !ok.is_empty()
            && self.hardware_accelerated.is_none()
            && !self.hw_reprobed
            && !self.invalidated
        {
            self.hw_reprobed = true;
            self.hardware_accelerated = query_hardware_accelerated(&self.session);
        }
        (ok, err)
    }

    /// Force every submitted frame out within `timeout`, returning any frames
    /// already delivered alongside the first error (if any).
    pub fn complete(&mut self, timeout: Duration) -> (Vec<Encoded>, Option<anyhow::Error>) {
        let complete_err = self.complete_frames_bounded(timeout).err();
        let (ok, drain_err) = self.drain();
        (ok, drain_err.or(complete_err))
    }

    /// Tear down the session without waiting for `complete_frames` (used on
    /// cancel or after a drain timeout). Already-delivered frames remain in
    /// the queue until `drain()` or `Drop`.
    pub fn abort(&mut self) {
        self.invalidate_bounded(INVALIDATE_WAIT);
    }

    fn complete_frames_bounded(&mut self, timeout: Duration) -> Result<()> {
        if self.invalidated {
            bail!("the recording encoder session was invalidated");
        }
        if self.completed || self.output.in_flight.load(Ordering::Acquire) == 0 {
            // Synchronize with any callback that just decremented `in_flight`
            // under the queue lock.
            drop(self.output.lock_frames());
            self.completed = true;
            return Ok(());
        }
        if timeout.is_zero() {
            self.invalidate_bounded(INVALIDATE_WAIT);
            bail!("the recording encoder did not complete its frames before the deadline");
        }
        let session = SessionRef(self.session.clone());
        let output = Arc::clone(&self.output);
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let spawned = thread::Builder::new()
            .name("vt-complete".into())
            .spawn(move || {
                let status = unsafe { session.0.complete_frames(invalid_time()) };
                if output.closed.load(Ordering::Acquire) {
                    invalidate_once(&session.0, &output);
                }
                let _ = done_tx.send(status);
                // Keep `output` (the callback refcon) alive past `CFRelease`.
                drop(session);
                drop(output);
            });
        let handle = match spawned {
            Ok(handle) => handle,
            Err(err) => {
                self.invalidate_bounded(INVALIDATE_WAIT);
                bail!("could not start encoder drain thread: {err}");
            }
        };
        match done_rx.recv_timeout(timeout) {
            Ok(0) => {
                let _ = handle.join();
                self.completed = true;
                Ok(())
            }
            Ok(status) => {
                let _ = handle.join();
                self.invalidate_bounded(INVALIDATE_WAIT);
                Err(VtStatusError {
                    status,
                    context: "the recording encoder could not complete its frames",
                }
                .into())
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Detach the stuck worker; it owns `session` and `Arc<Output>`
                // until `complete_frames` returns, so callbacks cannot dangle.
                drop(handle);
                self.invalidate_bounded(INVALIDATE_WAIT);
                bail!(
                    "the recording encoder did not complete its frames within {:.1} s",
                    timeout.as_secs_f64()
                );
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                self.invalidate_bounded(INVALIDATE_WAIT);
                bail!("the recording encoder drain thread exited unexpectedly");
            }
        }
    }

    fn invalidate_bounded(&mut self, timeout: Duration) {
        if self.invalidated {
            return;
        }
        self.invalidated = true;
        self.output.closed.store(true, Ordering::Release);
        self.output.health.protect(false);
        {
            let _frames = self.output.lock_frames();
            self.output.ready.notify_all();
        }
        if self.output.invalidate_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let session = SessionRef(self.session.clone());
        let output = Arc::clone(&self.output);
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        match thread::Builder::new()
            .name("vt-invalidate".into())
            .spawn(move || {
                unsafe { session.0.invalidate() };
                output.drain_sources();
                let _ = done_tx.send(());
                drop(session);
                drop(output);
            }) {
            Ok(handle) => {
                if done_rx.recv_timeout(timeout).is_ok() {
                    let _ = handle.join();
                } else {
                    isocast_diagnostics::diagnostic!("warn";
                        "the recording encoder did not finish invalidating within {:.1} s; detaching",
                        timeout.as_secs_f64()
                    );
                }
            }
            Err(_) => {
                unsafe { self.session.invalidate() };
                self.output.drain_sources();
            }
        }
    }
}

impl Drop for VideoSession {
    fn drop(&mut self) {
        if !self.invalidated
            && !self.completed
            && self.output.in_flight.load(Ordering::Acquire) > 0
            && let Err(err) = self.complete_frames_bounded(DROP_COMPLETE_WAIT)
        {
            isocast_diagnostics::diagnostic!("warn";
                "the recording encoder could not drain before invalidation: {err:#}"
            );
        }
        if !self.invalidated {
            self.invalidated = true;
            invalidate_once(&self.session, &self.output);
        }
        // Release any unclaimed encoded buffers and synchronize with any
        // callback that just released `frames` before `session` and `output`
        // drop in field order.
        self.output.lock_frames().clear();
    }
}

fn invalid_time() -> CMTime {
    CMTime {
        value: 0,
        timescale: 0,
        flags: CMTimeFlags::empty(),
        epoch: 0,
    }
}

fn invalidate_once(session: &VTCompressionSession, output: &Output) {
    output.closed.store(true, Ordering::Release);
    output.health.protect(false);
    if !output.invalidate_started.swap(true, Ordering::AcqRel) {
        unsafe { session.invalidate() };
        output.drain_sources();
    }
}

fn query_hardware_accelerated(session: &VTCompressionSession) -> Option<bool> {
    let property = |key: &str| unsafe {
        let mut value: *const CFType = ptr::null();
        let status = VTSessionCopyProperty(
            session,
            &CFString::from_str(key),
            None,
            (&raw mut value).cast(),
        );
        NonNull::new(value.cast_mut())
            .map(|value| CFRetained::<CFType>::from_raw(value))
            .filter(|_| status == 0)
    };
    property("UsingHardwareAcceleratedVideoEncoder")
        .and_then(|value| value.downcast::<CFBoolean>().ok())
        .map(|value| value.as_bool())
        .or_else(|| {
            property("EncoderID")
                .and_then(|value| value.downcast::<CFString>().ok())
                .and_then(|id| crate::system::encoder_hardware(&id.to_string()))
        })
}

/// Drain `queue`, keeping `Ok` items before an error and resuming after an
/// error only at the next sync item so dependent P-frames are not written
/// with a missing reference.
pub(super) fn split_drained<T>(
    queue: &mut VecDeque<Result<T>>,
    need_sync: &mut bool,
    is_sync: impl Fn(&T) -> bool,
) -> (Vec<T>, Option<anyhow::Error>) {
    let mut ok = Vec::with_capacity(queue.len());
    let mut first_err = None;
    for item in queue.drain(..) {
        match item {
            Ok(frame) => {
                if *need_sync {
                    if !is_sync(&frame) {
                        continue;
                    }
                    *need_sync = false;
                }
                ok.push(frame);
            }
            Err(err) => {
                *need_sync = true;
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }
    (ok, first_err)
}

fn codec_type(codec: Codec) -> CMVideoCodecType {
    match codec {
        Codec::H264 => kCMVideoCodecType_H264,
        Codec::Hevc => kCMVideoCodecType_HEVC,
        Codec::Prores422Proxy => kCMVideoCodecType_AppleProRes422Proxy,
        Codec::Prores422Lt => kCMVideoCodecType_AppleProRes422LT,
        Codec::Prores422 => kCMVideoCodecType_AppleProRes422,
        Codec::Prores422Hq => kCMVideoCodecType_AppleProRes422HQ,
        Codec::Prores4444 => kCMVideoCodecType_AppleProRes4444,
    }
}

/// The session's output callback, on a VideoToolbox thread.
///
/// # Safety
/// `refcon` must be null or point to a live `Output` for the duration of the
/// call, and `sample` must be null or a valid `CMSampleBuffer`.
pub(super) unsafe extern "C-unwind" fn encoded(
    refcon: *mut c_void,
    frame: *mut c_void,
    status: i32,
    flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    if refcon.is_null() {
        return;
    }
    // Never unwind across VideoToolbox C frames.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `refcon` points to the session's `Arc<Output>`, kept alive
        // by `VideoSession` (and any detached teardown thread) until after
        // `VTCompressionSessionInvalidate` and `complete_frames` return.
        let output = unsafe { &*(refcon as *const Output) };
        let Some(source) = output.sources.take(frame) else {
            // Surface session-level errors delivered with a null frame refcon
            // without decrementing `in_flight`. Non-null unknown cookies were
            // already handled synchronously in `encode()` or drained on close.
            if frame.is_null() && status != 0 && !output.closed.load(Ordering::Acquire) {
                let mut frames = output.lock_frames();
                if !output.closed.load(Ordering::Acquire) {
                    frames.push_back(Err(VtStatusError {
                        status,
                        context: "the recording encoder failed",
                    }
                    .into()));
                    output.ready.notify_all();
                }
            }
            return;
        };
        output.health.complete(source.submitted);
        // Release the source pixel-buffer permit before inspecting output.
        drop(source);
        if output.closed.load(Ordering::Acquire) {
            let _frames = output.lock_frames();
            output.in_flight.fetch_sub(1, Ordering::Release);
            output.ready.notify_all();
            return;
        }
        let result = if status != 0 {
            Err(VtStatusError {
                status,
                context: "the recording encoder failed",
            }
            .into())
        } else if let Some(sample) = unsafe { sample.as_ref() }
            && !flags.contains(VTEncodeInfoFlags::FrameDropped)
        {
            unsafe { encoded_frame(sample, output.timescale) }
        } else {
            output.record_drop();
            return;
        };
        let mut frames = output.lock_frames();
        if !output.closed.load(Ordering::Acquire) {
            frames.push_back(result);
        }
        output.in_flight.fetch_sub(1, Ordering::Release);
        output.ready.notify_all();
    }));
}

unsafe fn encoded_frame(sample: &CMSampleBuffer, expected_timescale: i32) -> Result<Encoded> {
    let block = unsafe { sample.data_buffer() }.context("an encoded frame without data")?;
    let len = unsafe { block.data_length() };
    let pts = unsafe { sample.presentation_time_stamp() };
    if !pts.flags.contains(CMTimeFlags::Valid)
        || pts.flags.intersects(CMTimeFlags::ImpliedValueFlagsMask)
        || pts.timescale <= 0
    {
        bail!("an encoded frame without a valid presentation time");
    }
    let time = if pts.timescale == expected_timescale {
        pts.value
    } else {
        let scaled =
            i128::from(pts.value) * i128::from(expected_timescale) / i128::from(pts.timescale);
        i64::try_from(scaled).context("encoded frame presentation time overflow")?
    };
    let format =
        unsafe { sample.format_description() }.context("an encoded frame without a format")?;
    Ok(Encoded {
        data: EncodedBytes { block, len },
        time,
        sync: unsafe { crate::stream::is_sync(sample) },
        format,
    })
}

/// An untyped CoreFoundation dictionary as one of CF objects (the same
/// pointer; only the element types differ).
fn typed(dictionary: &CFDictionary) -> &CFDictionary<CFType, CFType> {
    // SAFETY: CFDictionary<K, V> is the same opaque CFDictionaryRef for
    // any K and V; CFType is every CF object's base.
    unsafe { &*(dictionary as *const CFDictionary as *const CFDictionary<CFType, CFType>) }
}

/// What a movie's sample entry needs from the encoder's format description:
/// the codec four-character code, the encoded size, the depth and the
/// codec's own atoms (`avcC`, `hvcC`, ProRes tags).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SampleFormat {
    pub fourcc: [u8; 4],
    pub width: u16,
    pub height: u16,
    pub depth: u16,
    pub atoms: Vec<([u8; 4], Vec<u8>)>,
}

pub fn sample_format(format: &CMFormatDescription) -> Result<SampleFormat> {
    let fourcc = unsafe { format.media_sub_type() }.to_be_bytes();
    let dimensions = unsafe { CMVideoFormatDescriptionGetDimensions(format) };
    let mut atoms = Vec::new();
    let mut depth = 24;
    if let Some(extensions) = unsafe { format.extensions() } {
        let (keys, values) = typed(&extensions).to_vecs();
        for (key, value) in keys.iter().zip(&values) {
            let Some(name) = key.downcast_ref::<CFString>() else {
                continue;
            };
            let name = name.to_string();
            if name
                == unsafe { kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms }
                    .to_string()
                && let Some(dictionary) = value.downcast_ref::<CFDictionary>()
            {
                let (atom_keys, atom_values) = typed(dictionary).to_vecs();
                for (atom, data) in atom_keys.iter().zip(&atom_values) {
                    let (Some(atom), Some(data)) = (
                        atom.downcast_ref::<CFString>(),
                        data.downcast_ref::<CFData>(),
                    ) else {
                        continue;
                    };
                    let atom = atom.to_string();
                    if atom.len() == 4 {
                        atoms.push((atom.as_bytes().try_into().unwrap(), data.to_vec()));
                    }
                }
            } else if name == unsafe { kCMFormatDescriptionExtension_Depth }.to_string()
                && let Some(number) = value.downcast_ref::<CFNumber>()
                && let Some(value) = number.as_i64()
            {
                depth = value.clamp(1, 64) as u16;
            }
        }
    }
    // Keep the codec configuration first, as Apple writes it, and order the
    // remaining atoms deterministically so `SampleFormat` equality does not
    // depend on `CFDictionary` iteration order.
    atoms.sort_by(|(a_kind, a_data), (b_kind, b_data)| {
        (!matches!(a_kind, b"avcC" | b"hvcC"), a_kind, a_data).cmp(&(
            !matches!(b_kind, b"avcC" | b"hvcC"),
            b_kind,
            b_data,
        ))
    });
    if atoms.iter().all(|(k, _)| k != b"avcC" && k != b"hvcC")
        && matches!(&fourcc, b"avc1" | b"hvc1")
    {
        bail!("the encoder's format carries no parameter sets");
    }
    Ok(SampleFormat {
        fourcc,
        width: dimensions.width.clamp(0, i32::from(u16::MAX)) as u16,
        height: dimensions.height.clamp(0, i32::from(u16::MAX)) as u16,
        depth,
        atoms,
    })
}
