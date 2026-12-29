use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, bail};
use isocast_engine::gpu::Gpu;
use isocast_engine::{
    AudioRender, AudioSink, AwakeGuard, BrowserControl, BrowserPage, CameraRequest, CaptureFormat,
    DeviceIdentity, EncoderFrameFormat, LiveAudioSpec, LiveVideoSpec, MediaInfo, MediaPart,
    Platform, Probe, ScreenTarget, SourceFormatLookup, Time, VideoSink, Volume, WriterSpec,
};
use isocast_protocol::api::{Check, CheckStatus, Machine};
use isocast_protocol::devices::{
    Devices, Permission, PermissionAction, PermissionDetail, PermissionKind, Permissions,
    PermissionsReport,
};
use isocast_protocol::{Canvas, Encoder as EncoderSettings, Setup, SourceKind};

use crate::frames::{Frame, FramePool, Importer};
use crate::system;
use crate::video_encoder::Encoder;
use crate::writer::Writer;
use crate::{browser, camera, pipewire_audio, portal};

#[derive(Clone, Copy, Default)]
pub struct LinuxPlatform;

// Each native backend owns its shutdown; no capture thread is detached.
pub enum Capture {
    Screen(portal::Capture),
    X11(crate::x11::Capture),
    Browser(browser::Capture),
    Audio(pipewire_audio::Capture),
    Camera(camera::Capture),
}

fn unsupported(what: &str) -> anyhow::Error {
    anyhow::anyhow!("{what}: not supported by the Linux backend")
}

/// A screen or window as `probe` reports it: the size of a live share or
/// remembered grant; without either, it still needs `screen_pick`.
fn screen_probe(
    device: String,
    target: ScreenTarget<'_>,
    cursor: bool,
    canvas: &Canvas,
) -> Result<Probe> {
    screen_probe_choice(device, portal::selection(&target, cursor)?, canvas)
}

fn screen_probe_choice(
    device: String,
    choice: portal::ScreenChoice,
    canvas: &Canvas,
) -> Result<Probe> {
    let (width, height) = match choice {
        portal::ScreenChoice::Live { width, height }
        | portal::ScreenChoice::Remembered { width, height } => (width, height),
        portal::ScreenChoice::NeedsPick(what) => {
            return Err(isocast_engine::NotChosen { what }.into());
        }
    };
    Ok(Probe {
        device,
        video: (width > 0 && height > 0).then(|| CaptureFormat {
            width: crate::pipewire_video::even(width),
            height: crate::pipewire_video::even(height),
            fps: canvas.fps,
        }),
        channels: None,
    })
}

impl Platform for LinuxPlatform {
    type Frame = Frame;
    type FramePool = FramePool;
    type Writer = Writer;
    type Capture = Capture;
    type Importer = Importer;
    type Media = crate::media::Reader;
    type Playback = crate::playback::Playback;
    type VideoEncoder = Encoder;
    type AudioEncoder = crate::audio::StreamEncoder;
    type SharedSurface = isocast_surfaces::Surface;

    const CAMERA_IS_MONITOR: bool = true;

    fn virtual_camera_sink(
        &self,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Box<dyn isocast_engine::record::CameraSink<Frame>>> {
        camera::output::start(width, height, fps)
    }

    fn now(&self) -> Time {
        system::now()
    }
    fn sleep_until(&self, at: Time) {
        system::sleep_until(at);
    }
    fn machine(&self) -> Machine {
        system::machine()
    }
    fn browser_warning(&self) -> Option<isocast_engine::DoctorWarning> {
        browser::doctor_warning()
    }
    fn video_encoders(&self) -> isocast_engine::VideoEncoders {
        let availability = crate::nvenc::availability();
        isocast_engine::VideoEncoders {
            hardware: if availability.is_ok() {
                vec!["NVIDIA NVENC (H.264)".into()]
            } else {
                Vec::new()
            },
            // Report OpenH264 only when usable; doctor_checks() surfaces the
            // missing/broken codec error separately (unavailable is HW-only).
            software: if isocast_openh264::check().is_ok() {
                vec!["OpenH264 (software)".into()]
            } else {
                Vec::new()
            },
            unavailable: availability
                .as_ref()
                .err()
                .map(|reason| format!("NVIDIA NVENC (H.264): {reason}"))
                .into_iter()
                .collect(),
        }
    }
    fn volume(&self, path: &Path) -> Result<Volume> {
        system::volume(path)
    }
    fn process_cpu_seconds(&self) -> Option<f64> {
        system::process_cpu_seconds()
    }
    fn system_cpu_seconds(&self) -> Option<f64> {
        system::system_cpu_seconds()
    }
    fn thread_cpu_time(&self) -> Option<std::time::Duration> {
        system::thread_cpu_time()
    }
    fn governor_headroom(&self) -> Option<isocast_engine::governor::Headroom> {
        system::governor_headroom()
    }
    fn real_time_thread(&self) {
        system::real_time_thread();
    }
    fn audio_thread(&self) {
        system::audio_thread();
    }
    fn keep_awake(&self, reason: &str) -> Option<Box<dyn AwakeGuard>> {
        system::keep_awake(reason)
    }

    fn devices(&self) -> Result<Devices> {
        let mut devices = Devices {
            permissions: self.permissions()?.permissions,
            ..Default::default()
        };
        match portal::displays() {
            Ok(displays) => devices.displays = displays,
            Err(error) => devices.notes.push(format!("Displays: {error:#}")),
        }
        match camera::devices() {
            Ok(cameras) => devices.cameras = cameras,
            Err(error) => devices.notes.push(format!("Cameras: {error:#}")),
        }
        match pipewire_audio::devices() {
            Ok((microphones, outputs, apps)) => {
                devices.microphones = microphones;
                devices.audio_outputs = outputs;
                devices.audio_apps = apps;
            }
            Err(error) => devices
                .notes
                .push(format!("PipeWire audio devices: {error:#}")),
        }
        devices.notes.push("Screens and windows are chosen in the desktop's sharing dialog: a display or window source with nothing chosen waits until `isocast screen pick SOURCE` (method `screen_pick`) shows the dialog for it, which also chooses again. Sizes are unknown until chosen; saved sizes describe the last choice. Restore tokens avoid repeated prompts only on portals that support persistent grants. Desktop audio uses the default output's monitor through a system_audio source.".into());
        Ok(devices)
    }
    fn camera_identities(&self) -> Result<Vec<DeviceIdentity>> {
        Ok(camera::devices()?
            .into_iter()
            .map(|c| DeviceIdentity {
                id: c.id,
                name: c.name,
                model: c.model,
            })
            .collect())
    }
    fn default_microphone(&self) -> Option<(String, String)> {
        pipewire_audio::default_microphone()
    }
    fn microphone_identities(&self) -> Result<Vec<DeviceIdentity>> {
        Ok(pipewire_audio::microphones()?
            .into_iter()
            .map(|m| DeviceIdentity {
                id: m.id,
                name: m.name,
                model: m.model,
            })
            .collect())
    }
    fn permissions(&self) -> Result<PermissionsReport> {
        let camera = match camera::access() {
            Some(true) => Permission::Granted,
            Some(false) => Permission::Denied,
            None => Permission::Unknown,
        };
        let details = (camera == Permission::Denied)
            .then(|| PermissionDetail {
                permission: PermissionKind::Camera,
                state: camera,
                needed_for: "cameras and capture cards".into(),
                action: PermissionAction::AskAdministrator,
                settings_url: String::new(),
                next_step: Some(
                    "your user can't open any /dev/video* device: log in at this computer's \
                     own screen (the desktop session is given its cameras), or add your user \
                     to the `video` group (`sudo usermod -aG video $USER`) and log in again"
                        .into(),
                ),
                restart_after_granting: true,
                app: String::new(),
                app_path: None,
                denied_without_prompt: false,
            })
            .into_iter()
            .collect();
        Ok(PermissionsReport {
            permissions: Permissions {
                screen_recording: Permission::Unknown,
                camera,
                microphone: Permission::Unknown,
                system_audio: Permission::Unknown,
            },
            app: "Isocast".into(),
            details,
        })
    }
    fn source_open_timeout(&self, source: &SourceKind) -> std::time::Duration {
        if matches!(source, SourceKind::Media(_)) {
            return crate::media::REGISTRY_INIT + std::time::Duration::from_secs(8);
        }
        std::time::Duration::from_secs(match source {
            SourceKind::Display(_) | SourceKind::Window(_) => 120,
            // PipeWire allows 5s enumeration, USB/RT setup, then 5s for the first samples.
            SourceKind::Microphone(_)
            | SourceKind::SystemAudio(_)
            | SourceKind::ApplicationAudio(_) => 15,
            _ => 8,
        })
    }
    fn pick_screen(
        &self,
        target: ScreenTarget<'_>,
        cursor: bool,
    ) -> Result<isocast_engine::PickedScreen> {
        portal::pick(&target, cursor)
    }
    fn keep_windows(&self, sources: &std::collections::BTreeSet<String>) {
        if let Err(error) = portal::keep_windows(sources) {
            isocast_diagnostics::diagnostic!("warn";
                "could not forget the windows chosen for removed window sources: {error:#}");
        }
    }
    fn request_permissions(&self, _only: Option<PermissionKind>) -> Result<PermissionsReport> {
        // Consent belongs to a selection, not a global permission bit:
        // `screen_pick` asks for a source's screen or window.
        self.permissions()
    }
    fn open_permission_settings(&self, _permission: PermissionKind) -> Result<String> {
        Err(unsupported("opening capture permission settings"))
    }
    fn media_info(&self, path: &Path) -> Result<MediaInfo> {
        crate::media::media_info(path)
    }
    fn open_media(&self, path: &Path, part: MediaPart) -> Result<crate::media::Reader> {
        crate::media::open_media(path, part)
    }
    fn doctor_checks(&self) -> Vec<isocast_protocol::api::Check> {
        let codec = match isocast_openh264::check() {
            Ok(detail) => Check {
                name: "codec: OpenH264".into(),
                status: CheckStatus::Ok,
                detail,
                fix: None,
            },
            Err(error) => Check {
                name: "codec: OpenH264".into(),
                status: CheckStatus::Problem,
                detail: format!(
                    "{}: software H.264 encoding and live H.264 previews are unavailable",
                    error.reason
                ),
                fix: Some(error.fix),
            },
        };
        let (status, detail, fix) = match camera::output::device() {
            Ok(node) => (
                CheckStatus::Ok,
                format!("v4l2loopback: {}", node.display()),
                None,
            ),
            Err(e) => (
                CheckStatus::Warning,
                "Optional camera output unavailable; recording is unaffected".into(),
                Some(e.to_string()),
            ),
        };
        let mut checks = vec![
            codec,
            crate::media::decoders_check(),
            portal::doctor_check(),
        ];
        match pipewire::sys::require_supported() {
            Ok(_) => checks.extend(pipewire_audio::scheduling_checks()),
            Err(detail) => checks.push(Check {
                name: "PipeWire capture and playback".into(),
                status: CheckStatus::Warning,
                detail: detail.into(),
                fix: Some("Install the PipeWire client library, then restart Isocast after your take. Synthetic sources do not need PipeWire.".into()),
            }),
        }
        checks.push(Check {
            name: "virtual camera".into(),
            status,
            detail,
            fix,
        });
        checks
    }
    fn recording_format_checks(
        &self,
        setup: &Setup,
        source_format: SourceFormatLookup<'_>,
    ) -> Option<Vec<Check>> {
        let mut checks = Vec::new();
        let mut check =
            |output: String, encoder: &EncoderSettings, size: Option<(u32, u32, u32)>| {
                if let Err(error) = crate::format::check_output(encoder.container, encoder, size) {
                    checks.push(Check {
                        name: format!("recording format: {output}"),
                        status: CheckStatus::Problem,
                        detail: format!("{error:#}"),
                        fix: Some(
                            "Use 8-bit H.264 in MOV or MP4 within 3840×2160 (or portrait) at \
                         1–60 fps for this recording."
                                .into(),
                        ),
                    });
                }
            };
        let program = &setup.recording.program;
        if program.enabled {
            let (width, height) = program.size(&setup.canvas);
            check(
                "program".to_string(),
                &program.encoder,
                Some((width, height, setup.canvas.fps)),
            );
        }
        let iso = &setup.recording.iso;
        if iso.enabled {
            for id in &iso.sources {
                if let Some(source) = setup.source(id) {
                    let encoder = iso.encoder_for(source);
                    check(format!("ISO {id}"), &encoder, source_format(id));
                }
            }
        }
        for canvas in setup.extra_canvas_ids() {
            if let Some(extra) = setup.extra_canvas(canvas)
                && let Some(recording) = extra.recording.as_ref()
                && recording.enabled
            {
                let own = extra.canvas(&setup.canvas);
                let (width, height) = match (recording.width, recording.height) {
                    (Some(width), Some(height)) => (width, height),
                    _ => (own.width, own.height),
                };
                check(
                    format!("canvas {canvas}"),
                    &recording.encoder,
                    Some((width, height, own.fps)),
                );
            }
        }
        Some(checks)
    }

    fn probe(&self, id: &str, source: &SourceKind, canvas: &Canvas) -> Result<Option<Probe>> {
        // These probes can describe a saved or default source without opening
        // it. Don't report it as available if the backend couldn't be loaded.
        if matches!(source, SourceKind::SystemAudio(_))
            || matches!(source, SourceKind::Display(_) | SourceKind::Window(_))
                && !crate::x11_session::x11_session()
        {
            pipewire::sys::require_supported().map_err(anyhow::Error::msg)?;
        }
        match source {
            SourceKind::Camera(source) => camera::probe_capture(
                &source.device,
                CameraRequest {
                    size: source.width.zip(source.height),
                    fps: source.fps,
                },
                canvas,
            )
            .map(Some),
            SourceKind::Display(display) => screen_probe(
                display.display.clone(),
                ScreenTarget::Display {
                    display: &display.display,
                    source: id,
                    hidden: &[],
                },
                display.cursor,
                canvas,
            )
            .map(Some),
            SourceKind::Window(window) => screen_probe(
                window.app.clone(),
                ScreenTarget::Window {
                    app: &window.app,
                    title: window.title.as_deref(),
                    source: id,
                },
                window.cursor,
                canvas,
            )
            .map(Some),
            SourceKind::Microphone(mic) => {
                let devices = pipewire_audio::microphones()?;
                let device = if matches!(mic.device.as_str(), "default" | "main") {
                    devices
                        .iter()
                        .find(|device| device.default)
                        .ok_or_else(|| {
                            anyhow::anyhow!("microphone.device: no default PipeWire source")
                        })?
                } else {
                    devices
                        .iter()
                        .find(|d| d.id == mic.device || d.name == mic.device)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "microphone.device {:?}: not found; run devices for available PipeWire inputs",
                                mic.device
                            )
                        })?
                };
                Ok(Some(Probe {
                    device: device.id.clone(),
                    video: None,
                    channels: Some(
                        mic.channels
                            .as_ref()
                            .map_or(device.channels.min(2), |c| c.len() as u32),
                    ),
                }))
            }
            SourceKind::SystemAudio(system) => {
                pipewire_audio::validate_desktop_exclude(&system.exclude)?;
                Ok(Some(Probe {
                    device: "default output monitor".into(),
                    video: None,
                    channels: Some(2),
                }))
            }
            SourceKind::ApplicationAudio(app) => Ok(Some(Probe {
                device: pipewire_audio::probe_application(&app.app)?,
                video: None,
                channels: Some(2),
            })),
            SourceKind::TestPattern(_)
            | SourceKind::Tone(_)
            | SourceKind::Color(_)
            | SourceKind::Image(_)
            | SourceKind::Slideshow(_)
            | SourceKind::Text(_)
            | SourceKind::Media(_)
            | SourceKind::Browser(_)
            | SourceKind::Chat(_) => Ok(None),
            other => Err(unsupported(other.label())),
        }
    }

    fn frame_pool(&self, width: u32, height: u32) -> Result<FramePool> {
        FramePool::new(width, height)
    }
    fn frame_importer(&self, gpu: &Gpu) -> Result<Importer> {
        Ok(Importer(gpu.clone()))
    }

    fn open_import_device(
        adapter: &wgpu::Adapter,
        desc: &wgpu::DeviceDescriptor<'_>,
    ) -> Option<(wgpu::Device, wgpu::Queue)> {
        crate::tiled::open_device(adapter, desc)
    }
    fn encoder_frame_format(&self) -> EncoderFrameFormat {
        EncoderFrameFormat::Bgra
    }
    fn recording_needs_program_frame(&self) -> bool {
        true
    }
    fn ycbcr_frame_pool(&self, _width: u32, _height: u32) -> Result<FramePool> {
        Err(unsupported("YCbCr frame pools"))
    }
    fn frame_size(&self, frame: &Frame) -> (u32, u32) {
        (frame.width(), frame.height())
    }
    fn frame_is_ycbcr(&self, _frame: &Frame) -> bool {
        false
    }
    /// A memfd surface for a local client, and a GPU texture the frame is
    /// drawn into first; the engine reads it back into the surface.
    fn shared_surface(
        &self,
        gpu: &Gpu,
        width: u32,
        height: u32,
    ) -> Result<(Self::SharedSurface, wgpu::Texture)> {
        let surface = isocast_surfaces::Surface::rgba(width, height)?;
        let texture = gpu.create_texture_checked(&wgpu::TextureDescriptor {
            label: Some("shared frame"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        })?;
        Ok((surface, texture))
    }
    fn shared_surface_in_memory(&self) -> bool {
        true
    }
    fn write_shared_surface(
        &self,
        surface: &Self::SharedSurface,
        rows: &[u8],
        stride: usize,
        bgra: bool,
    ) -> Result<()> {
        surface.write(rows, stride, bgra)
    }
    fn encode_jpeg(
        &self,
        frame: &Frame,
        max_width: Option<u32>,
        quality: f32,
    ) -> Result<(Vec<u8>, u32, u32)> {
        let mut bgra = frame.read_bgra()?;
        for pixel in bgra.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        let image = image::RgbaImage::from_raw(frame.width(), frame.height(), bgra)
            .ok_or_else(|| anyhow::anyhow!("invalid Linux BGRA frame dimensions"))?;
        let mut image = image::DynamicImage::ImageRgba8(image);
        if let Some(width) = max_width.filter(|width| *width > 0 && *width < frame.width()) {
            image = image.resize(width, u32::MAX, image::imageops::FilterType::Triangle);
        }
        let image = image.to_rgb8();
        let mut bytes = Vec::new();
        let jpeg_quality = if quality.is_finite() {
            (quality.clamp(0.0, 1.0) * 100.0).round() as u8
        } else {
            80
        };
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, jpeg_quality).encode(
            image.as_raw(),
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgb8,
        )?;
        Ok((bytes, image.width(), image.height()))
    }
    fn create_writer(&self, spec: &WriterSpec) -> Result<Writer> {
        Writer::new(spec)
    }
    fn recover_file(
        &self,
        folder: &Path,
        name: &std::ffi::OsStr,
    ) -> Result<Option<isocast_engine::RecoveredFile>> {
        let _ = (folder, name);
        // Startup recovery holds one pinned directory lease through media
        // repair and manifest publication. This path-only legacy hook must
        // not acquire a second, conflicting lease or reopen a changed path.
        bail!("recover_file: use handle-anchored engine recovery")
    }
    fn create_video_encoder(&self, spec: &LiveVideoSpec) -> Result<Encoder> {
        Encoder::new(spec)
    }
    fn create_audio_encoder(&self, spec: &LiveAudioSpec) -> Result<Self::AudioEncoder> {
        crate::audio::StreamEncoder::new(spec)
    }

    fn capture_screen(
        &self,
        target: ScreenTarget<'_>,
        fps: u32,
        ten_bit: bool,
        cursor: bool,
        sink: VideoSink<Frame>,
    ) -> Result<(Capture, CaptureFormat)> {
        portal::capture(target, fps, ten_bit, cursor, sink)
    }
    fn request_screen_frame(&self, capture: &Capture) {
        match capture {
            Capture::Screen(capture) => capture.request_frame(),
            Capture::X11(capture) => capture.refresh(),
            _ => {}
        }
    }
    fn capture_note(&self, capture: &Capture) -> Option<String> {
        match capture {
            Capture::Screen(capture) => capture.note(),
            _ => None,
        }
    }
    fn screen_time_confirmed(frame: &Frame) -> bool {
        !frame.has_estimated_time()
    }
    fn capture_paused(capture: &Capture) -> bool {
        matches!(capture, Capture::X11(c) if c.paused())
    }
    fn capture_camera(
        &self,
        device: &str,
        request: CameraRequest,
        canvas: &Canvas,
        sink: VideoSink<Frame>,
    ) -> Result<(Capture, CaptureFormat)> {
        let (capture, format) = camera::capture(device, request, canvas, sink)?;
        Ok((Capture::Camera(capture), format))
    }
    fn capture_microphone(
        &self,
        device: &str,
        channels: Option<&[u32]>,
        sink: AudioSink,
    ) -> Result<(Capture, u32)> {
        let (capture, channels) = pipewire_audio::microphone(device, channels, sink)?;
        Ok((Capture::Audio(capture), channels))
    }
    fn microphone_device(&self, capture: &Capture) -> Option<(String, String)> {
        match capture {
            Capture::Audio(capture) => capture.microphone_device(),
            _ => None,
        }
    }
    fn system_audio_mode(
        &self,
        exclude: &[String],
        monitoring: bool,
    ) -> Option<isocast_engine::SystemAudioMode> {
        Some(isocast_engine::SystemAudioMode {
            name: if monitoring {
                "playback-links-exclude-own"
            } else {
                "sink-monitor"
            },
            captures_monitor: !monitoring,
            warning: (!exclude.is_empty()).then(|| {
                "system_audio.exclude is not supported by Linux desktop audio capture; use an empty list".into()
            }),
        })
    }
    fn capture_system_audio(
        &self,
        exclude: &[String],
        sink: AudioSink,
        exclude_own: bool,
    ) -> Result<(Capture, u32)> {
        let (capture, channels) = pipewire_audio::desktop(exclude, sink, exclude_own)?;
        Ok((Capture::Audio(capture), channels))
    }
    fn capture_application_audio(&self, app: &str, sink: AudioSink) -> Result<(Capture, u32)> {
        let (capture, channels) = pipewire_audio::application(app, sink)?;
        Ok((Capture::Audio(capture), channels))
    }
    fn play_audio(
        &self,
        device: &str,
        render: AudioRender,
    ) -> Result<(crate::playback::Playback, String)> {
        crate::playback::play(device, render)
    }
    fn capture_browser(
        &self,
        page: &BrowserPage<'_>,
        video: VideoSink<Frame>,
        audio: Option<AudioSink>,
    ) -> Result<(Capture, CaptureFormat, Arc<dyn BrowserControl>)> {
        let (capture, format, control) = browser::capture_browser(page, video, audio)?;
        Ok((Capture::Browser(capture), format, control))
    }

    fn has_secret(&self, service: &str, account: &str) -> Result<bool> {
        isocast_platform_credentials::has_secret(service, account)
    }
    fn secret(&self, service: &str, account: &str) -> Result<Option<String>> {
        isocast_platform_credentials::secret(service, account)
    }
    fn set_secret(&self, service: &str, account: &str, secret: &str) -> Result<()> {
        isocast_platform_credentials::set_secret(service, account, secret)
    }
    fn delete_secret(&self, service: &str, account: &str) -> Result<bool> {
        isocast_platform_credentials::delete_secret(service, account)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_protocol::{Codec, VerticalCanvas, VerticalRecording};

    #[test]
    fn screen_probes_require_a_live_or_remembered_selection() {
        let canvas = Canvas {
            width: 1280,
            height: 720,
            fps: 30,
        };
        for (what, choice) in [
            ("screen", portal::ScreenChoice::NeedsPick("screen")),
            ("window", portal::ScreenChoice::NeedsPick("window")),
        ] {
            let err = screen_probe_choice("main".into(), choice, &canvas).unwrap_err();
            assert_eq!(
                err.downcast_ref::<isocast_engine::NotChosen>()
                    .unwrap()
                    .what,
                what
            );
        }
        let remembered = screen_probe_choice(
            "main".into(),
            portal::ScreenChoice::Remembered {
                width: 1920,
                height: 1080,
            },
            &canvas,
        )
        .unwrap();
        assert_eq!(remembered.device, "main");
        assert_eq!(
            remembered.video,
            Some(CaptureFormat {
                width: 1920,
                height: 1080,
                fps: 30,
            })
        );
        let live = screen_probe_choice(
            "terminal".into(),
            portal::ScreenChoice::Live {
                width: 801,
                height: 601,
            },
            &canvas,
        )
        .unwrap();
        assert_eq!(
            live.video,
            Some(CaptureFormat {
                width: 800,
                height: 600,
                fps: 30,
            })
        );
        let unknown_size = screen_probe_choice(
            "main".into(),
            portal::ScreenChoice::Live {
                width: 0,
                height: 0,
            },
            &canvas,
        )
        .unwrap();
        assert_eq!(unknown_size.video, None);
        assert_eq!(unknown_size.channels, None);
        let remembered_unknown = screen_probe_choice(
            "main".into(),
            portal::ScreenChoice::Remembered {
                width: 0,
                height: 0,
            },
            &canvas,
        )
        .unwrap();
        assert_eq!(remembered_unknown.video, None);
    }

    #[test]
    fn recording_format_checks_cover_enabled_program_iso_and_extra_canvases() {
        let mut setup = Setup::from_toml(
            r#"
version = 1
name = "formats"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "bars"
kind = "test_pattern"
width = 64
height = 64
fps = 30
encoder.bit_depth = 10
[[scenes]]
id = "main"
items = []
[recording]
folder = "/unused"
[recording.program]
encoder = { codec = "hevc" }
[recording.iso]
enabled = true
sources = ["bars"]
encoder = { codec = "h264" }
[vertical.recording]
encoder = { codec = "hevc" }
[[canvases]]
id = "extra"
recording = { encoder = { codec = "hevc" } }
"#,
        )
        .unwrap();
        let problems = |setup: &Setup, source_format: SourceFormatLookup<'_>| {
            let checks = LinuxPlatform
                .recording_format_checks(setup, source_format)
                .unwrap();
            assert!(
                checks
                    .iter()
                    .all(|check| check.status == CheckStatus::Problem)
            );
            checks
                .into_iter()
                .map(|check| check.name)
                .collect::<Vec<_>>()
        };
        let known = |id: &str| (id == "bars").then_some((64, 64, 30));
        assert_eq!(
            problems(&setup, &known),
            [
                "recording format: program",
                "recording format: ISO bars",
                "recording format: canvas vertical",
                "recording format: canvas extra"
            ]
        );

        setup.recording.program.encoder.codec = Codec::H264;
        setup.sources[0].encoder.bit_depth = Some(8);
        setup
            .vertical
            .as_mut()
            .unwrap()
            .recording
            .as_mut()
            .unwrap()
            .enabled = false;
        setup.canvases[0].recording.as_mut().unwrap().encoder.codec = Codec::H264;
        assert!(problems(&setup, &known).is_empty());

        setup.recording.iso.enabled = false;
        setup.recording.iso.encoder.codec = Codec::Hevc;
        assert!(problems(&setup, &known).is_empty());
    }

    #[test]
    fn recording_format_checks_cover_video_limits_and_known_iso_formats() {
        let mut setup = Setup::from_toml(
            r#"
version = 1
name = "limits"
[canvas]
width = 1920
height = 1080
fps = 60
[[scenes]]
id = "main"
items = []
[recording]
folder = "/unused"
[recording.program]
encoder = { codec = "h264" }
[recording.iso]
enabled = false
encoder = { codec = "h264" }
"#,
        )
        .unwrap();
        let checks = |setup: &Setup, source_format: SourceFormatLookup<'_>| {
            let checks = LinuxPlatform
                .recording_format_checks(setup, source_format)
                .unwrap();
            assert!(
                checks
                    .iter()
                    .all(|check| check.status == CheckStatus::Problem)
            );
            checks
                .into_iter()
                .map(|check| (check.name, check.detail))
                .collect::<Vec<_>>()
        };
        // Supported 1080p60 and maximum 4K60/portrait outputs pass.
        assert!(checks(&setup, &|_| None).is_empty());
        for (width, height, fps) in [(3840, 2160, 60), (2160, 3840, 60), (1920, 1080, 60)] {
            setup.canvas.width = width;
            setup.canvas.height = height;
            setup.canvas.fps = fps;
            assert!(
                checks(&setup, &|_| None).is_empty(),
                "{width}x{height}@{fps}"
            );
        }
        // The program output size, not a larger canvas, decides its limits.
        setup.canvas.width = 4096;
        setup.canvas.height = 2160;
        assert_eq!(checks(&setup, &|_| None)[0].0, "recording format: program");
        setup.recording.program.width = Some(1920);
        setup.recording.program.height = Some(1080);
        assert!(checks(&setup, &|_| None).is_empty());
        setup.recording.program.width = None;
        setup.recording.program.height = None;

        // fps over 60 and width over 3840 are Problems with the rule's text.
        setup.canvas.width = 1920;
        setup.canvas.height = 1080;
        setup.canvas.fps = 120;
        let found = checks(&setup, &|_| None);
        assert_eq!(found[0].0, "recording format: program");
        assert!(found[0].1.contains("video.fps"), "{found:?}");
        setup.canvas.width = 4096;
        setup.canvas.height = 2160;
        setup.canvas.fps = 30;
        let found = checks(&setup, &|_| None);
        assert_eq!(found[0].0, "recording format: program");
        assert!(found[0].1.contains("video.width/height"), "{found:?}");

        // Known ISO dimensions are checked; unknown ones still check format.
        setup.canvas.width = 1920;
        setup.canvas.height = 1080;
        setup.sources.push(
            serde_json::from_value(serde_json::json!({
                "id": "bars",
                "kind": "test_pattern",
                "width": 1920,
                "height": 1080,
                "fps": 60
            }))
            .unwrap(),
        );
        setup.recording.iso.enabled = true;
        setup.recording.iso.sources = vec!["bars".into()];
        assert!(checks(&setup, &|id| (id == "bars").then_some((3840, 2160, 60))).is_empty());
        assert!(checks(&setup, &|_| None).is_empty());
        let found = checks(&setup, &|id| (id == "bars").then_some((4096, 2160, 30)));
        assert_eq!(found[0].0, "recording format: ISO bars");
        assert!(found[0].1.contains("video.width/height"), "{found:?}");
        let found = checks(&setup, &|id| (id == "bars").then_some((1920, 1080, 120)));
        assert_eq!(found[0].0, "recording format: ISO bars");
        assert!(found[0].1.contains("video.fps"), "{found:?}");

        // Format problems need no source size.
        setup.recording.iso.encoder.codec = Codec::Hevc;
        let found = checks(&setup, &|_| None);
        assert_eq!(found[0].0, "recording format: ISO bars");
        assert!(
            found[0].1.contains("h264 with bit_depth = 8 only"),
            "{found:?}"
        );

        // Extra canvases use their own frame rate and scaled/portrait output size.
        setup.recording.iso.enabled = false;
        setup.vertical = Some(VerticalCanvas {
            width: 4096,
            height: 2160,
            recording: Some(VerticalRecording {
                encoder: isocast_protocol::Encoder {
                    codec: Codec::H264,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        });
        let found = checks(&setup, &|_| None);
        assert_eq!(found[0].0, "recording format: canvas vertical");
        assert!(found[0].1.contains("video.width/height"), "{found:?}");
        let recording = setup.vertical.as_mut().unwrap().recording.as_mut().unwrap();
        recording.width = Some(1920);
        recording.height = Some(1080);
        assert!(checks(&setup, &|_| None).is_empty());
        {
            let vertical = setup.vertical.as_mut().unwrap();
            vertical.width = 2160;
            vertical.height = 3840;
            vertical.fps = Some(60);
            let recording = vertical.recording.as_mut().unwrap();
            recording.width = None;
            recording.height = None;
        }
        assert!(checks(&setup, &|_| None).is_empty());
        setup.vertical.as_mut().unwrap().fps = Some(120);
        let found = checks(&setup, &|_| None);
        assert_eq!(found[0].0, "recording format: canvas vertical");
        assert!(found[0].1.contains("video.fps"), "{found:?}");
    }
}
