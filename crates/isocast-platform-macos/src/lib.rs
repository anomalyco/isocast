//! macOS back end for Isocast.
//!
//! The master clock is the host clock, which CoreMedia, ScreenCaptureKit and
//! AVFoundation already stamp their samples with. Frames are IOSurface-backed
//! `CVPixelBuffer`s, so later stages can use them on the GPU without copying.
//! Files are written by AVAssetWriter, which encodes with VideoToolbox on the
//! media engines.
#![cfg(target_os = "macos")]

// Isocast is built for Apple silicon only: its media engines (hardware
// HEVC, ProRes) and unified memory are what the design relies on.
#[cfg(not(target_arch = "aarch64"))]
compile_error!("Isocast supports Apple silicon Macs only (aarch64-apple-darwin), not Intel Macs");

use std::ffi::{CStr, CString};
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::{OnceLock, mpsc};

mod audio;
mod browser;
mod camera;
mod capture;
mod crash_safe;
mod devices;
pub mod diagnostics;
mod frames;
mod gpu;
mod hidden;
pub mod hotkeys;
mod jpeg;
mod keychain;
mod matroska;
mod media;
pub mod network;
mod output;
mod pacing;
mod permissions;
pub mod plugin;
mod pointer;
mod power;
pub mod pressure;
mod stream;
mod system;
mod tap;
mod termination;
pub mod virtual_camera;
mod vp8;
mod webm;
mod writer;

use isocast_engine::{
    AudioSink, CameraRequest, CaptureFormat, Platform, Probe, Time, VideoSink, Volume, WriterSpec,
};
use isocast_protocol::api::Machine;
use isocast_protocol::devices::{Devices, PermissionKind, PermissionsReport};
use isocast_protocol::{Canvas, SourceKind};
use objc2_core_media::{CMClock, CMTime, CMTimeFlags};
use objc2_core_video::{
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
};

pub use audio::{MicrophoneCapture, SystemAudioCapture};
pub use camera::CameraCapture;
pub use capture::DisplayCapture;
pub use frames::{FramePool, PixelBuffer};
pub use gpu::MetalImporter;
pub use keychain::app_identifier;
pub use stream::{AacEncoder, H264Encoder};
pub use writer::AssetWriter;

/// A recording file: AVAssetWriter's, or the crash-safe prototype's
/// (`ISOCAST_CRASH_SAFE=1`; see `crash_safe`).
// One writer per file, made once per take: its size doesn't matter, and
// the AVAssetWriter path must stay exactly as it is (no box to go through).
#[allow(clippy::large_enum_variant)]
pub enum MacWriter {
    Asset(AssetWriter),
    CrashSafe(crash_safe::CrashSafeWriter),
}

impl isocast_engine::FileWriter for MacWriter {
    type Frame = PixelBuffer;

    fn poll_device(&mut self) -> anyhow::Result<()> {
        match self {
            Self::Asset(w) => w.poll_device(),
            Self::CrashSafe(w) => w.poll_device(),
        }
    }

    fn hardware_accelerated(&self) -> Option<bool> {
        match self {
            Self::Asset(w) => w.hardware_accelerated(),
            Self::CrashSafe(w) => w.hardware_accelerated(),
        }
    }

    fn intentional_video_drops(&self) -> u64 {
        match self {
            Self::Asset(w) => w.intentional_video_drops(),
            Self::CrashSafe(w) => w.intentional_video_drops(),
        }
    }

    fn prioritize_video(&mut self, canvas: isocast_protocol::CanvasId) {
        match self {
            Self::Asset(w) => w.prioritize_video(canvas),
            Self::CrashSafe(w) => w.prioritize_video(canvas),
        }
    }

    fn start(&mut self, at: Time) -> anyhow::Result<()> {
        match self {
            Self::Asset(w) => w.start(at),
            Self::CrashSafe(w) => w.start(at),
        }
    }

    fn append_video(&mut self, frame: &PixelBuffer, pts: Time) -> anyhow::Result<bool> {
        match self {
            Self::Asset(w) => w.append_video(frame, pts),
            Self::CrashSafe(w) => w.append_video(frame, pts),
        }
    }

    fn keep(&mut self, finishing: bool) -> anyhow::Result<Option<isocast_engine::Kept>> {
        match self {
            Self::Asset(w) => w.keep(finishing),
            Self::CrashSafe(w) => w.keep(finishing),
        }
    }

    fn skip_video(&mut self, pts: Time) -> anyhow::Result<()> {
        match self {
            Self::Asset(w) => w.skip_video(pts),
            Self::CrashSafe(w) => w.skip_video(pts),
        }
    }

    fn append_audio(&mut self, track: usize, samples: &[f32], pts: Time) -> anyhow::Result<bool> {
        match self {
            Self::Asset(w) => w.append_audio(track, samples, pts),
            Self::CrashSafe(w) => w.append_audio(track, samples, pts),
        }
    }

    fn queue_depth(&self) -> usize {
        match self {
            Self::Asset(w) => w.queue_depth(),
            Self::CrashSafe(w) => w.queue_depth(),
        }
    }

    fn finish(self, end: Time) -> anyhow::Result<isocast_engine::Finished> {
        match self {
            Self::Asset(w) => w.finish(end),
            Self::CrashSafe(w) => w.finish(end),
        }
    }

    fn cancel(self) {
        match self {
            Self::Asset(w) => w.cancel(),
            Self::CrashSafe(w) => w.cancel(),
        }
    }

    fn crash_safe(&self) -> bool {
        match self {
            Self::Asset(w) => w.crash_safe(),
            Self::CrashSafe(w) => w.crash_safe(),
        }
    }

    fn completed_video_frames(&self) -> Option<u64> {
        match self {
            Self::CrashSafe(writer) => writer.completed_video_frames(),
            Self::Asset(writer) => writer.completed_video_frames(),
        }
    }

    fn commit(&mut self) -> anyhow::Result<Option<std::time::Duration>> {
        match self {
            Self::Asset(w) => w.commit(),
            Self::CrashSafe(w) => w.commit(),
        }
    }

    fn committed(&self) -> Option<std::time::Duration> {
        match self {
            Self::Asset(w) => w.committed(),
            Self::CrashSafe(w) => w.committed(),
        }
    }

    fn lost_frames(&mut self) -> u64 {
        match self {
            Self::Asset(w) => w.lost_frames(),
            Self::CrashSafe(w) => w.lost_frames(),
        }
    }
}

const NANOS_PER_SEC: i128 = 1_000_000_000;

#[derive(Clone, Copy)]
pub struct MacPlatform;

/// A running capture of any kind. Dropping it stops the capture.
pub enum Capture {
    Display(DisplayCapture),
    Camera(CameraCapture),
    Microphone(MicrophoneCapture),
    SystemAudio(SystemAudioCapture),
    Browser(browser::BrowserCapture),
}

impl Platform for MacPlatform {
    type Frame = PixelBuffer;
    type FramePool = FramePool;
    type Writer = MacWriter;
    type Capture = Capture;
    type Importer = MetalImporter;
    type Media = media::MediaReader;
    type Playback = output::Playback;
    type VideoEncoder = H264Encoder;
    type AudioEncoder = AacEncoder;
    type SharedSurface = isocast_surfaces::Surface;

    fn virtual_camera_sink(
        &self,
        width: u32,
        height: u32,
        fps: u32,
    ) -> anyhow::Result<Box<dyn isocast_engine::record::CameraSink<PixelBuffer>>> {
        virtual_camera::open(width, height, fps)
    }

    fn now(&self) -> Time {
        host_time()
    }

    fn app_identifier(&self) -> Option<String> {
        keychain::app_identifier()
    }

    fn sleep_until(&self, at: Time) {
        pacing::sleep_until(at);
    }

    fn prefers_deadline_timer(&self) -> bool {
        true
    }

    fn devices(&self) -> anyhow::Result<Devices> {
        devices::devices()
    }

    fn camera_identities(&self) -> anyhow::Result<Vec<isocast_engine::DeviceIdentity>> {
        Ok(devices::camera_identities())
    }

    fn default_microphone(&self) -> Option<(String, String)> {
        audio::default_input()
    }

    fn microphone_identities(&self) -> anyhow::Result<Vec<isocast_engine::DeviceIdentity>> {
        Ok(devices::microphone_identities())
    }

    fn overview_devices(&self) -> anyhow::Result<Devices> {
        devices::overview_devices()
    }

    fn display_asleep(&self, display: &str) -> Option<String> {
        devices::asleep(display)
    }

    fn volume(&self, path: &Path) -> anyhow::Result<Volume> {
        volume(path)
    }

    fn process_cpu_seconds(&self) -> Option<f64> {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: getrusage fills only the correctly sized output structure.
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
            return None;
        }
        let usage = unsafe { usage.assume_init() };
        let seconds = |t: libc::timeval| t.tv_sec as f64 + f64::from(t.tv_usec) / 1e6;
        Some(seconds(usage.ru_utime) + seconds(usage.ru_stime))
    }

    fn system_cpu_seconds(&self) -> Option<f64> {
        crate::pressure::system_cpu_seconds()
    }

    fn write_latency(&self, probe: &Path) -> Option<std::time::Duration> {
        write_latency(probe).ok()
    }

    fn source_permission(&self, source: &SourceKind) -> Option<String> {
        permissions::source_permission(source, || self.permissions().ok())
    }

    fn permissions(&self) -> anyhow::Result<PermissionsReport> {
        Ok(permissions::live_report(devices::permissions()?))
    }

    fn request_permissions(
        &self,
        only: Option<PermissionKind>,
    ) -> anyhow::Result<PermissionsReport> {
        let permissions = devices::request_permissions(std::time::Duration::from_secs(60), only)?;
        Ok(permissions::live_report(permissions))
    }

    fn open_permission_settings(&self, permission: PermissionKind) -> anyhow::Result<String> {
        permissions::open_settings(permission)
    }

    fn media_info(&self, path: &Path) -> anyhow::Result<isocast_engine::MediaInfo> {
        media::media_info(path)
    }

    fn open_media(
        &self,
        path: &Path,
        part: isocast_engine::MediaPart,
    ) -> anyhow::Result<media::MediaReader> {
        media::open_media(path, part)
    }

    fn frame_importer(&self, gpu: &isocast_engine::gpu::Gpu) -> anyhow::Result<MetalImporter> {
        MetalImporter::new(gpu)
    }

    fn machine(&self) -> Machine {
        system::machine()
    }

    fn probe(
        &self,
        _id: &str,
        source: &SourceKind,
        canvas: &Canvas,
    ) -> anyhow::Result<Option<Probe>> {
        system::probe(source, canvas)
    }

    fn frame_pool(&self, width: u32, height: u32) -> anyhow::Result<FramePool> {
        FramePool::new(width, height)
    }

    fn ycbcr_frame_pool(&self, width: u32, height: u32) -> anyhow::Result<FramePool> {
        FramePool::ycbcr(width, height)
    }

    fn ycbcr_frame_pool_10bit(&self, width: u32, height: u32) -> anyhow::Result<Option<FramePool>> {
        // Keep odd-sized 4:2:0 targets on the 8-bit fallback so plane 1 is an
        // exact half-size 16-bit surface.
        if width < 2 || height < 2 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Ok(None);
        }
        FramePool::ycbcr_10bit(width, height).map(Some)
    }

    fn retain_frame(frame: &PixelBuffer, usage: isocast_engine::FrameUse) -> Option<PixelBuffer> {
        frame.retain(usage)
    }

    fn frame_budget(&self) -> Option<serde_json::Value> {
        Some(frames::diagnostics())
    }

    fn shares_gpu(&self) -> bool {
        false
    }

    fn prewarms_live_encoders(&self) -> bool {
        true
    }

    fn keep_awake(&self, reason: &str) -> Option<Box<dyn isocast_engine::AwakeGuard>> {
        // Re-apply when recording or streaming starts in case an output begins
        // before `run_main_queue` sets the activation policy, or macOS later
        // restores `TASK_NONUI_APPLICATION`.
        lift_nonui_task_role();
        power::SleepAssertion::hold(reason)
            .map(|guard| Box::new(guard) as Box<dyn isocast_engine::AwakeGuard>)
    }

    fn real_time_thread(&self) {
        // SAFETY: sets the calling thread's own quality of service.
        unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
        }
    }

    fn recording_handoff(&self) -> Option<Box<dyn std::any::Any>> {
        raise_qos_scoped()
    }

    fn calibration_priority(&self) -> Option<&'static str> {
        // Calibration runs only in a disposable helper. Lower the whole
        // process too: a writer creates its own threads after this call.
        // SAFETY: changes only this process and the calling thread.
        let process = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 15) };
        let status =
            unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0) };
        (process == 0 && status == 0).then_some("nice 15, utility quality of service")
    }

    fn governor_headroom(&self) -> Option<isocast_engine::governor::Headroom> {
        pressure::headroom()
    }

    fn thread_cpu_time(&self) -> Option<std::time::Duration> {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: writes the calling thread's CPU time into `time`.
        let status = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
        (status == 0).then(|| {
            std::time::Duration::new(time.tv_sec.max(0) as u64, time.tv_nsec.max(0) as u32)
        })
    }

    fn frame_size(&self, frame: &PixelBuffer) -> (u32, u32) {
        (
            CVPixelBufferGetWidth(&frame.0) as u32,
            CVPixelBufferGetHeight(&frame.0) as u32,
        )
    }

    fn frame_is_ycbcr(&self, frame: &PixelBuffer) -> bool {
        [
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
            kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
            kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
        ]
        .contains(&CVPixelBufferGetPixelFormatType(&frame.0))
    }

    fn shared_surface(
        &self,
        gpu: &isocast_engine::gpu::Gpu,
        width: u32,
        height: u32,
    ) -> anyhow::Result<(isocast_surfaces::Surface, wgpu::Texture)> {
        let surface = isocast_surfaces::Surface::rgba(width, height)?;
        let texture = surface.texture(&gpu.device, wgpu::TextureUsages::RENDER_ATTACHMENT)?;
        Ok((surface, texture))
    }

    fn encode_jpeg(
        &self,
        frame: &PixelBuffer,
        max_width: Option<u32>,
        quality: f32,
    ) -> anyhow::Result<(Vec<u8>, u32, u32)> {
        jpeg::encode(frame, max_width, quality)
    }

    fn create_writer(&self, spec: &WriterSpec) -> anyhow::Result<MacWriter> {
        if crash_safe::enabled() {
            return crash_safe::CrashSafeWriter::create(spec).map(MacWriter::CrashSafe);
        }
        AssetWriter::create(spec).map(MacWriter::Asset)
    }

    fn recover_file(
        &self,
        folder: &Path,
        name: &std::ffi::OsStr,
    ) -> anyhow::Result<Option<isocast_engine::RecoveredFile>> {
        crash_safe::recover_file(folder, name)
    }

    fn capture_screen(
        &self,
        target: isocast_engine::ScreenTarget<'_>,
        fps: u32,
        ten_bit: bool,
        cursor: bool,
        sink: VideoSink<PixelBuffer>,
    ) -> anyhow::Result<(Capture, CaptureFormat)> {
        let (capture, format) = capture::capture_screen(target, fps, ten_bit, cursor, sink)?;
        Ok((Capture::Display(capture), format))
    }

    fn screen_pointer(&self, capture: &Capture) -> Option<isocast_engine::zoom::PointerReader> {
        match capture {
            Capture::Display(capture) => capture.display.map(pointer::reader),
            _ => None,
        }
    }

    fn request_screen_frame(&self, capture: &Capture) {
        if let Capture::Display(display) = capture {
            display.refresh();
        }
    }

    fn hides_apps(&self) -> bool {
        true
    }

    fn hide_apps(&self, capture: &Capture, apps: &[isocast_protocol::HiddenApp]) {
        if let Capture::Display(display) = capture {
            display.hide(apps);
        }
    }

    fn capture_note(&self, capture: &Capture) -> Option<String> {
        match capture {
            Capture::Display(display) => display.note(),
            _ => None,
        }
    }

    fn find_app(&self, query: &str) -> anyhow::Result<isocast_protocol::HiddenApp> {
        hidden::find_app(query)
    }

    fn capture_camera(
        &self,
        device: &str,
        request: CameraRequest,
        canvas: &Canvas,
        sink: VideoSink<PixelBuffer>,
    ) -> anyhow::Result<(Capture, CaptureFormat)> {
        let (capture, format) = camera::capture_camera(device, request, canvas, sink)?;
        Ok((Capture::Camera(capture), format))
    }

    fn capture_microphone(
        &self,
        device: &str,
        channels: Option<&[u32]>,
        sink: AudioSink,
    ) -> anyhow::Result<(Capture, u32)> {
        let (capture, channels) = audio::capture_microphone(device, channels, sink)?;
        Ok((Capture::Microphone(capture), channels))
    }

    fn microphone_device(&self, capture: &Capture) -> Option<(String, String)> {
        match capture {
            Capture::Microphone(mic) => Some((mic.device_id.clone(), mic.device_name.clone())),
            _ => None,
        }
    }

    fn capture_system_audio(
        &self,
        exclude: &[String],
        sink: AudioSink,
        exclude_own: bool,
    ) -> anyhow::Result<(Capture, u32)> {
        let (capture, channels) = audio::capture_system_audio(exclude, sink, exclude_own)?;
        Ok((Capture::SystemAudio(capture), channels))
    }

    fn play_audio(
        &self,
        device: &str,
        render: isocast_engine::AudioRender,
    ) -> anyhow::Result<(output::Playback, String)> {
        output::play_audio(device, render)
    }

    fn capture_browser(
        &self,
        page: &isocast_engine::BrowserPage<'_>,
        video: VideoSink<PixelBuffer>,
        audio: Option<AudioSink>,
    ) -> anyhow::Result<(
        Capture,
        CaptureFormat,
        std::sync::Arc<dyn isocast_engine::BrowserControl>,
    )> {
        let (capture, format, control) = browser::capture_browser(page, video, audio)?;
        Ok((Capture::Browser(capture), format, control))
    }

    fn capture_application_audio(
        &self,
        app: &str,
        sink: AudioSink,
    ) -> anyhow::Result<(Capture, u32)> {
        let (capture, channels) = audio::capture_application_audio(app, sink)?;
        Ok((Capture::SystemAudio(capture), channels))
    }

    fn create_video_encoder(
        &self,
        spec: &isocast_engine::LiveVideoSpec,
    ) -> anyhow::Result<H264Encoder> {
        H264Encoder::new(spec)
    }

    fn create_audio_encoder(
        &self,
        spec: &isocast_engine::LiveAudioSpec,
    ) -> anyhow::Result<AacEncoder> {
        AacEncoder::new(spec)
    }

    fn has_secret(&self, service: &str, account: &str) -> anyhow::Result<bool> {
        keychain::has_secret(service, account)
    }

    fn secret(&self, service: &str, account: &str) -> anyhow::Result<Option<String>> {
        keychain::secret(service, account)
    }

    fn set_secret(&self, service: &str, account: &str, secret: &str) -> anyhow::Result<()> {
        keychain::set_secret(service, account, secret)
    }

    fn delete_secret(&self, service: &str, account: &str) -> anyhow::Result<bool> {
        keychain::delete_secret(service, account)
    }
}

/// The volume holding `path`: space available to an unprivileged process,
/// its file system, and whether it is a network share.
pub fn volume(path: &Path) -> anyhow::Result<Volume> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut stats = MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let stats = unsafe { stats.assume_init() };
    let name = unsafe { CStr::from_ptr(stats.f_fstypename.as_ptr()) };
    Ok(Volume {
        free_bytes: stats.f_bavail * stats.f_bsize as u64,
        file_system: name.to_string_lossy().into_owned(),
        network: stats.f_flags & libc::MNT_LOCAL as u32 == 0,
    })
}

/// Whether the file system holding `path` can give a file a second name
/// (`_PC_LINK_MAX` above 1). One that can't (exFAT and FAT say 1) may
/// report any link count, and there a count above one isn't a hard link.
/// An unanswered call counts as able, so a link check stays strict.
pub(crate) fn hard_links_possible(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return true;
    };
    // -1 is "no limit" (or an error): able, either way.
    !matches!(
        unsafe { libc::pathconf(path.as_ptr(), libc::_PC_LINK_MAX) },
        0 | 1
    )
}

/// [`hard_links_possible`] for the file system of an open file.
pub(crate) fn hard_links_possible_fd(file: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    !matches!(
        unsafe { libc::fpathconf(file.as_raw_fd(), libc::_PC_LINK_MAX) },
        0 | 1
    )
}

/// Order a private journal write before its index entry without flushing
/// the entire drive's cache on every edit. The journal also uses full
/// syncs at checkpoints, after a burst and on shutdown.
pub fn journal_barrier(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: the borrowed File keeps this descriptor open for the call.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } == -1 {
        let err = std::io::Error::last_os_error();
        // Other filesystems may not implement barrier fsync; propagate
        // real I/O or descriptor errors instead of masking them.
        if matches!(
            err.raw_os_error(),
            Some(libc::ENOTSUP | libc::EINVAL | libc::ENOTTY)
        ) {
            return file.sync_all();
        }
        return Err(err);
    }
    Ok(())
}

/// Write 4 KB at the start of `probe` and fsync it, timed. Plain fsync,
/// not F_FULLFSYNC (what Rust's `sync_data` does here), which would flush
/// the drive's whole cache and slow the recording it measures.
fn write_latency(probe: &Path) -> std::io::Result<std::time::Duration> {
    use std::os::unix::fs::{FileExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;
    let started = std::time::Instant::now();
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(probe)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "disk probe path is not a regular file",
        ));
    }
    file.write_all_at(&[0; 4096], 0)?;
    if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(started.elapsed())
}

/// The main thread runs (or is about to run) its run loop (see
/// [`run_main_queue`]).
static MAIN_LOOP: OnceLock<()> = OnceLock::new();

/// Declare that this process's main thread is about to run
/// [`run_main_queue`], so main-thread work asked for before it starts waits
/// for it instead of being skipped.
/// `isocastd --preflight-permissions`: the permissions this new process
/// has, as an exit status with a bit for each one not granted (0: all), for
/// a running engine to learn that a grant made in System Settings waits for
/// its restart. Never prompts.
pub fn preflight_permissions() -> Option<u8> {
    (std::env::args().nth(1).as_deref() == Some(permissions::PREFLIGHT_ARG)).then(|| {
        devices::permissions()
            .map(|p| permissions::preflight_status(&p))
            // Unreadable: "unknown" to the parent (not a bit pattern).
            .unwrap_or(u8::MAX)
    })
}

pub fn will_run_main_queue() {
    let _ = MAIN_LOOP.set(());
}

/// Run this (the main) thread's run loop forever, so that work that must
/// run on the main thread can: AppKit's display names, and WebKit for
/// browser sources, which needs a live run loop. Jobs from other threads
/// arrive on the main dispatch queue, which the run loop drains.
/// (`dispatch_main` won't do: main-queue blocks then run on other threads,
/// and there is no run loop.)
pub fn run_main_queue(on_quit: impl Fn() + Send + Sync + 'static) -> ! {
    will_run_main_queue();
    let mtm = objc2::MainThreadMarker::new().expect("run_main_queue runs on the main thread");
    // A background app: no Dock icon or menu bar, but AppKit is set up.
    let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(objc2_app_kit::NSApplicationActivationPolicy::Prohibited);
    lift_nonui_task_role();
    // NSApplication's delegate is weak; retain it for the entire event loop.
    let _termination = termination::install(&app, on_quit);
    // AppKit's event pump dispatches Carbon hotkey edges too. NSRunLoop::run
    // alone drains dispatch work but does not dispatch application events.
    app.run();
    unreachable!("the background application's event loop does not stop")
}

/// Lift `TASK_NONUI_APPLICATION` to `TASK_BACKGROUND_APPLICATION` so macOS
/// lets `QOS_CLASS_USER_INTERACTIVE` threads reach priority 46 instead of
/// capping them at 31 (the same as `QOS_CLASS_DEFAULT` and below
/// `QOS_CLASS_USER_INITIATED` 37). `LSBackgroundOnly` together with
/// `NSApplicationActivationPolicy::Prohibited` puts an app-spawned engine
/// helper in `TASK_NONUI_APPLICATION`; `TASK_BACKGROUND_APPLICATION` adds no
/// Dock icon or menu bar, leaves default/utility/background QoS unchanged, and
/// stays below a foreground app's priority 47.
pub(crate) fn lift_nonui_task_role() {
    use mach2::boolean::boolean_t;
    use mach2::kern_return::KERN_SUCCESS;
    use mach2::message::mach_msg_type_number_t;
    use mach2::task::{task_policy_flavor_t, task_policy_get, task_policy_set};
    use mach2::traps::mach_task_self;
    use mach2::vm_types::integer_t;

    // From <mach/task_policy.h>; `mach2` does not re-export these constants.
    const TASK_CATEGORY_POLICY: task_policy_flavor_t = 1;
    const TASK_BACKGROUND_APPLICATION: integer_t = 2;
    const TASK_NONUI_APPLICATION: integer_t = 6;
    const COUNT: mach_msg_type_number_t = 1;

    // SAFETY: `role` matches `struct task_category_policy` (a single
    // `integer_t` `task_role_t`) and targets only this process's own task port.
    unsafe {
        let task = mach_task_self();
        let mut role: integer_t = 0;
        let mut count = COUNT;
        let mut get_default: boolean_t = 0;
        let got = task_policy_get(
            task,
            TASK_CATEGORY_POLICY,
            &raw mut role,
            &raw mut count,
            &raw mut get_default,
        );
        if got != KERN_SUCCESS || role != TASK_NONUI_APPLICATION {
            return;
        }
        let mut background = TASK_BACKGROUND_APPLICATION;
        let set = task_policy_set(task, TASK_CATEGORY_POLICY, &raw mut background, COUNT);
        if set != KERN_SUCCESS {
            isocast_diagnostics::diagnostic!(
                "warn";
                "macos: could not lift task role from non-UI to background application: kern_return {set}"
            );
        }
    }
}

struct RestoreQos {
    class: libc::qos_class_t,
    relative: libc::c_int,
}

/// `pthread_set_qos_class_self_np` rejects `QOS_CLASS_UNSPECIFIED` with
/// `EINVAL`, which would leave a boosted thread stuck at
/// `QOS_CLASS_USER_INTERACTIVE`. Map it to `QOS_CLASS_DEFAULT` at offset 0.
fn restorable_qos(
    class: libc::qos_class_t,
    relative: libc::c_int,
) -> (libc::qos_class_t, libc::c_int) {
    if class as u32 == libc::qos_class_t::QOS_CLASS_UNSPECIFIED as u32 {
        (libc::qos_class_t::QOS_CLASS_DEFAULT, 0)
    } else {
        (class, relative)
    }
}

impl Drop for RestoreQos {
    fn drop(&mut self) {
        let (class, relative) = restorable_qos(self.class, self.relative);
        // SAFETY: restores the calling thread's own previously saved QoS class.
        let rc = unsafe { libc::pthread_set_qos_class_self_np(class, relative) };
        if rc != 0 {
            isocast_diagnostics::diagnostic!(
                "warn";
                "macos: could not restore thread QoS class {:#x} (relative {relative}): errno {rc}",
                class as u32
            );
        }
    }
}

fn raise_qos_scoped() -> Option<Box<dyn std::any::Any>> {
    let mut class = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
    let mut relative = 0;
    // SAFETY: reads and sets only the calling thread's own QoS class.
    unsafe {
        if libc::pthread_get_qos_class_np(libc::pthread_self(), &raw mut class, &raw mut relative)
            != 0
            || (class as u32 == libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE as u32
                && relative >= 0)
            || libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0)
                != 0
        {
            return None;
        }
    }
    Some(Box::new(RestoreQos { class, relative }))
}

/// A serial dispatch queue at `QOS_CLASS_USER_INTERACTIVE` so live capture
/// callbacks match [`MacPlatform::real_time_thread`] instead of acquiring
/// `FrameSlot`'s `parking_lot` mutex (which has no priority inheritance on
/// macOS) at default QoS.
pub(crate) fn interactive_queue(
    label: &str,
) -> dispatch2::DispatchRetained<dispatch2::DispatchQueue> {
    let attr = dispatch2::DispatchQueueAttr::with_qos_class(
        dispatch2::DispatchQueueAttr::SERIAL,
        dispatch2::DispatchQoS::UserInteractive,
        0,
    );
    dispatch2::DispatchQueue::new(label, Some(&attr))
}

/// Run `job` on the main thread and wait for its result, if this process
/// serves the main thread (see [`run_main_queue`]) or this is the main
/// thread. `None` if nobody answers within `timeout`.
pub(crate) fn on_main_thread<T: Send + 'static>(
    timeout: std::time::Duration,
    job: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    if objc2::MainThreadMarker::new().is_some() {
        return Some(job());
    }
    MAIN_LOOP.get()?;
    let (tx, rx) = mpsc::channel();
    dispatch2::DispatchQueue::main().exec_async(move || {
        let _ = tx.send(job());
    });
    rx.recv_timeout(timeout).ok()
}

/// The current host time.
pub fn host_time() -> Time {
    from_cm_time(unsafe { CMClock::host_time_clock().time() })
}

/// Convert a finite, valid host-clock `CMTime` to `Time`.
///
/// Returns `None` for invalid, indefinite or infinite timestamps, non-positive
/// timescales, or values outside `i64` nanoseconds.
pub fn try_from_cm_time(time: CMTime) -> Option<Time> {
    if time.timescale <= 0
        || !time.flags.contains(CMTimeFlags::Valid)
        || time.flags.intersects(CMTimeFlags::ImpliedValueFlagsMask)
    {
        return None;
    }
    let nanos = i128::from(time.value) * NANOS_PER_SEC / i128::from(time.timescale);
    i64::try_from(nanos).ok().map(Time::from_nanos)
}

/// Convert a host-clock `CMTime` (as stamped on captured samples) to `Time`.
///
/// Prefer [`try_from_cm_time`] for timestamps from external devices or
/// callbacks that may be invalid, indefinite, or out of range.
pub fn from_cm_time(time: CMTime) -> Time {
    try_from_cm_time(time).expect("valid finite CMTime within i64 nanoseconds")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_from_cm_time_rejects_invalid_non_finite_and_overflow() {
        // SAFETY: reading CoreMedia's constant invalid timestamp.
        assert_eq!(
            try_from_cm_time(unsafe { objc2_core_media::kCMTimeInvalid }),
            None
        );
        assert_eq!(
            try_from_cm_time(CMTime {
                value: 10,
                timescale: 1_000_000_000,
                flags: CMTimeFlags::empty(),
                epoch: 0,
            }),
            None
        );
        for timescale in [0, -1, i32::MIN] {
            assert_eq!(
                try_from_cm_time(CMTime {
                    value: 1,
                    timescale,
                    flags: CMTimeFlags::Valid,
                    epoch: 0,
                }),
                None
            );
        }
        // PositiveInfinity (1<<2), NegativeInfinity (1<<3), Indefinite (1<<4),
        // and the full ImpliedValueFlagsMask, even with a positive timescale.
        for implied in [
            CMTimeFlags::from_bits_retain(1 << 2),
            CMTimeFlags::from_bits_retain(1 << 3),
            CMTimeFlags::from_bits_retain(1 << 4),
            CMTimeFlags::ImpliedValueFlagsMask,
        ] {
            for timescale in [0, 1_000_000_000] {
                assert_eq!(
                    try_from_cm_time(CMTime {
                        value: 0,
                        timescale,
                        flags: CMTimeFlags::Valid | implied,
                        epoch: 0,
                    }),
                    None
                );
            }
        }
        for value in [i64::MAX, i64::MIN] {
            assert_eq!(
                try_from_cm_time(CMTime {
                    value,
                    timescale: 1,
                    flags: CMTimeFlags::Valid,
                    epoch: 0,
                }),
                None
            );
        }
        // SAFETY: constructs a finite rational CMTime.
        assert_eq!(
            try_from_cm_time(unsafe { CMTime::new(1, 2) }),
            Some(Time::from_nanos(500_000_000))
        );
        // HasBeenRounded (1<<1) remains a valid finite timestamp.
        assert_eq!(
            try_from_cm_time(CMTime {
                value: -1,
                timescale: 2,
                flags: CMTimeFlags::Valid | CMTimeFlags::from_bits_retain(1 << 1),
                epoch: 0,
            }),
            Some(Time::from_nanos(-500_000_000))
        );
        assert_eq!(
            try_from_cm_time(CMTime {
                value: i64::MAX,
                timescale: 1_000_000_000,
                flags: CMTimeFlags::Valid,
                epoch: 0,
            }),
            Some(Time::from_nanos(i64::MAX))
        );
    }

    #[test]
    fn write_latency_refuses_symlinks_and_non_regular_files() {
        let dir = std::env::temp_dir().join(format!("isocast-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let sentinel = vec![0xAB_u8; 4096];
        let target = dir.join("sentinel");
        std::fs::write(&target, &sentinel).unwrap();

        let link = dir.join("probe-link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(write_latency(&link).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), sentinel);

        let missing = dir.join("missing");
        let dangling = dir.join("probe-dangling");
        std::os::unix::fs::symlink(&missing, &dangling).unwrap();
        assert!(write_latency(&dangling).is_err());
        assert!(!missing.exists());

        let fifo = dir.join("probe-fifo");
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo_c` is a valid NUL-terminated path in our scratch dir.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        assert!(write_latency(&fifo).is_err());

        let regular = dir.join("probe-file");
        assert!(write_latency(&regular).is_ok());
        assert!(write_latency(&regular).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
