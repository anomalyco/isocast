//! Provider order is explicit and observable: NVENC, hardware MFT, software
//! MFT last. This does not select the Windows platform in the daemon yet.

use std::{
    borrow::Cow,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use crate::WindowsPlatform;
use anyhow::{Context, Result, bail};
use isocast_engine::record::ProgramScaler;
use isocast_engine::record::pressure::{EncoderPressure, PRIORITY_OUTPUTS, PRIORITY_PRESSURE};
use isocast_engine::{
    EncodedVideo, LiveVideoSpec, ParameterSets, Time, VideoEncoder, VideoTrackSpec,
};
use isocast_protocol::api::H264Profile;
use isocast_protocol::{CanvasId, Codec, EncoderQuality, QualityPreset};

use crate::nvenc::{
    EncoderResourcesClosing, NvencAccounted, NvencAdmission, NvencClosing, NvencReservation,
    is_transient_open_error,
};
use crate::{EncodeStats, Frame, GraphicsDevice, MfEncoder, MfMode, NvencEncoder, PixelFormat};
use crate::{h264, hevc};

/// SDR Rec.709 encoding. Main10 preserves a ten-bit input, or expands an
/// eight-bit input on GPU; it does not turn SDR/eight-bit capture into HDR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoEncoding {
    H264,
    Hevc,
    Hevc10,
}

impl VideoEncoding {
    pub fn bit_depth(self) -> u8 {
        if self == Self::Hevc10 { 10 } else { 8 }
    }

    pub(crate) fn validate(self, input: PixelFormat) -> Result<()> {
        if input == PixelFormat::Rgba10 && self != Self::Hevc10 {
            bail!("video.input: ten-bit RGB requires HEVC Main10; no silent bit-depth reduction");
        }
        Ok(())
    }
}

type CachedConfig<T> = Option<(T, Arc<[u8]>)>;

#[derive(Clone)]
pub(crate) enum Parameters {
    /// Every SPS is checked against the requested profile as it arrives.
    H264 {
        sets: ParameterSets,
        profile: H264Profile,
        cached: CachedConfig<ParameterSets>,
    },
    Hevc {
        depth: u8,
        sets: hevc::Parameters,
        cached: CachedConfig<hevc::Parameters>,
    },
}

fn hevc_config(depth: u8, sets: &hevc::Parameters) -> Result<Vec<u8>> {
    if sets.bit_depth()? != depth {
        bail!("encoder returned HEVC with a different bit depth than requested");
    }
    hevc::config(sets)
}

impl Parameters {
    pub(crate) fn probe_config(&self, frame: &Frame) -> Result<Vec<u8>> {
        let config = self.config()?; // Requires complete parameter sets and the negotiated depth.
        let expected = (frame.width(), frame.height());
        let check = |size| -> Result<()> {
            anyhow::ensure!(
                size == expected,
                "encoder preflight: SPS size {size:?}, expected {expected:?}"
            );
            Ok(())
        };
        match self {
            Self::H264 { sets, .. } => {
                for sps in &sets.sps {
                    check(h264::size(sps)?)?;
                }
            }
            Self::Hevc { sets, .. } => check(sets.size()?)?,
        }
        Ok(config)
    }
    pub(crate) fn new(encoding: VideoEncoding, profile: H264Profile) -> Self {
        match encoding {
            VideoEncoding::H264 => Self::H264 {
                sets: ParameterSets::default(),
                profile,
                cached: None,
            },
            _ => Self::Hevc {
                depth: encoding.bit_depth(),
                sets: hevc::Parameters::default(),
                cached: None,
            },
        }
    }

    pub(crate) fn headers(&mut self, bytes: &[u8]) -> Result<()> {
        let nals = h264::annex_b(bytes)?;
        match self {
            Self::H264 { sets, profile, .. } => {
                let next = h264::parameters(&nals);
                h264::check_profile(&next, *profile)?;
                *sets = next;
            }
            Self::Hevc { sets, .. } => {
                let next = hevc::parameters(&nals)?;
                if !sets.vps.is_empty()
                    && !sets.sps.is_empty()
                    && !sets.pps.is_empty()
                    && *sets != next
                {
                    bail!("HEVC parameter sets changed; open a new hvc1 track");
                }
                *sets = next;
            }
        }
        self.cached_config()?;
        Ok(())
    }

    pub(crate) fn config(&self) -> Result<Vec<u8>> {
        match self {
            Self::H264 { sets, cached, .. } => {
                if let Some((prev, bytes)) = cached
                    && prev == sets
                {
                    return Ok(bytes.to_vec());
                }
                h264::config(sets)
            }
            Self::Hevc {
                depth,
                sets,
                cached,
            } => {
                if let Some((prev, bytes)) = cached
                    && prev == sets
                {
                    return Ok(bytes.to_vec());
                }
                hevc_config(*depth, sets)
            }
        }
    }

    /// Serialized avcC/hvcC, reused until the parameter sets actually change.
    pub(crate) fn cached_config(&mut self) -> Result<Arc<[u8]>> {
        match self {
            Self::H264 { sets, cached, .. } => {
                if let Some((prev, bytes)) = cached
                    && prev == sets
                {
                    return Ok(bytes.clone());
                }
                *cached = None;
                let bytes: Arc<[u8]> = h264::config(sets)?.into();
                *cached = Some((sets.clone(), bytes.clone()));
                Ok(bytes)
            }
            Self::Hevc {
                depth,
                sets,
                cached,
            } => {
                if let Some((prev, bytes)) = cached
                    && prev == sets
                {
                    return Ok(bytes.clone());
                }
                *cached = None;
                let bytes: Arc<[u8]> = hevc_config(*depth, sets)?.into();
                *cached = Some((sets.clone(), bytes.clone()));
                Ok(bytes)
            }
        }
    }

    pub(crate) fn packet(&mut self, bytes: &[u8], pts: Time) -> Result<Option<EncodedVideo>> {
        match self {
            Self::H264 {
                sets,
                profile,
                cached,
            } => {
                let packet = h264::packet(bytes, pts, sets)?;
                if let Err(error) = h264::check_profile(sets, *profile) {
                    if let Some((prev, _)) = cached.as_ref() {
                        *sets = prev.clone();
                    }
                    return Err(error);
                }
                Ok(packet)
            }
            Self::Hevc { sets, .. } => hevc::packet(bytes, pts, sets),
        }
    }
}

type NvencCacheKey = ((u32, i32), u64);
type NvencCache = Option<(NvencCacheKey, Vec<String>)>;

/// NVENC's codecs as last found for one `(adapter_luid, generation)` (never
/// probed while admission is busy or a session is active, so a check can't
/// take a session outside the ledger).
static NVENC_FOUND: parking_lot::Mutex<NvencCache> = parking_lot::Mutex::new(None);

fn lookup_nvenc_cache(
    cache: &parking_lot::Mutex<NvencCache>,
    key: NvencCacheKey,
) -> Option<Vec<String>> {
    cache
        .lock()
        .as_ref()
        .filter(|(cached_key, _)| *cached_key == key)
        .map(|(_, found)| found.clone())
}

fn probe_nvenc<A>(
    cache: &parking_lot::Mutex<NvencCache>,
    key: NvencCacheKey,
    try_begin: impl FnOnce() -> Option<A>,
    is_idle: impl FnOnce(&A) -> bool,
    probe_all: impl FnOnce() -> (Vec<String>, bool),
) -> Vec<String> {
    if let Some(found) = lookup_nvenc_cache(cache, key) {
        return found;
    }
    let in_use = || vec!["NVENC (in use by this engine, not checked again)".into()];
    let Some(admission) = try_begin() else {
        return in_use();
    };
    if let Some(found) = lookup_nvenc_cache(cache, key) {
        return found;
    }
    if !is_idle(&admission) {
        return in_use();
    }
    let (found, cacheable) = probe_all();
    if cacheable {
        *cache.lock() = Some((key, found.clone()));
    }
    drop(admission);
    found
}

fn codec_label(encoding: VideoEncoding) -> &'static str {
    match encoding {
        VideoEncoding::H264 => "H.264",
        VideoEncoding::Hevc => "HEVC",
        VideoEncoding::Hevc10 => "HEVC Main10",
    }
}

/// The video encoders a recording here can use, as `WindowsVideoEncoder`
/// tries them: NVENC on the recording's GPU (each codec opened briefly,
/// with the recording's NV12 input and quality mode), then that GPU's
/// Media Foundation hardware encoders, then software ones (the CPU).
pub fn video_encoders(device: Option<&GraphicsDevice>) -> isocast_engine::VideoEncoders {
    let mut found = isocast_engine::VideoEncoders::default();
    let all = [
        VideoEncoding::H264,
        VideoEncoding::Hevc,
        VideoEncoding::Hevc10,
    ];
    if let Some(device) = device {
        let key = (device.adapter_luid(), device.generation().number());
        let nvenc = probe_nvenc(
            &NVENC_FOUND,
            key,
            NvencAdmission::try_begin,
            |admission| matches!(admission.settled(), Ok(active) if active.is_empty()),
            || {
                let spec = LiveVideoSpec {
                    profile: H264Profile::High,
                    width: 1280,
                    height: 720,
                    fps: 30,
                    bitrate_kbps: 0,
                    constant_bitrate: false,
                    keyframe_interval: 60,
                    low_latency: true,
                };
                let mut nvenc = Vec::new();
                let mut cacheable = true;
                for encoding in all {
                    match NvencEncoder::with_quantizer(
                        device,
                        &spec,
                        encoding,
                        PixelFormat::Nv12,
                        23,
                    ) {
                        Ok(encoder) => {
                            drop(encoder);
                            nvenc.push(format!(
                                "NVENC {} ({})",
                                codec_label(encoding),
                                device.name()
                            ));
                        }
                        Err(error) => {
                            if is_transient_open_error(&error)
                                || unsafe { device.raw().GetDeviceRemovedReason() }.is_err()
                            {
                                cacheable = false;
                            }
                        }
                    }
                    if NvencEncoder::active_sessions() != 0 {
                        cacheable = false;
                        break;
                    }
                }
                (nvenc, cacheable)
            },
        );
        found.hardware.extend(nvenc);
        if let Ok(names) = crate::mf::encoder_names(true, Some(device.adapter_luid()), &all[..2]) {
            found
                .hardware
                .extend(names.into_iter().map(|(encoding, name)| {
                    format!("Media Foundation {} ({name})", codec_label(encoding))
                }));
        }
    }
    if let Ok(names) = crate::mf::encoder_names(false, None, &all[..2]) {
        found
            .software
            .extend(names.into_iter().map(|(encoding, name)| {
                format!(
                    "Media Foundation {} ({name}, software)",
                    codec_label(encoding)
                )
            }));
    }
    found
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncoderBackend {
    Nvenc,
    MediaFoundationHardware(String),
    /// This provider downloads NV12/P010 for a CPU encoder. Never call it a
    /// zero-copy or hardware encoding path in diagnostics.
    MediaFoundationSoftware(String),
}

impl std::fmt::Display for EncoderBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Nvenc => f.write_str("NVENC"),
            Self::MediaFoundationHardware(name) => {
                write!(f, "Media Foundation hardware encoder ({name})")
            }
            Self::MediaFoundationSoftware(name) => {
                write!(f, "Media Foundation software encoder ({name})")
            }
        }
    }
}

/// Windows-native recording controls, not VideoToolbox quality or a bitrate
/// estimate. NVENC uses this base QP with spatial AQ; MF uses its own 0–100
/// quality property. Equal labels do not promise equal quality across codecs
/// or providers, and even `incredible` is not lossless.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordingQuality {
    pub nvenc_qp: u32,
    pub mf_quality: u32,
}

impl RecordingQuality {
    /// Requested native policy. An opened MF encoder can select a nearby
    /// supported value; use `WindowsVideoEncoder::recording_quality` for it.
    pub fn new(quality: EncoderQuality) -> Result<Self> {
        let value = match quality {
            EncoderQuality::Preset(preset) => match preset {
                QualityPreset::Low => 30,
                QualityPreset::Medium => 50,
                QualityPreset::High => 70,
                QualityPreset::VeryHigh => 85,
                QualityPreset::Incredible => 100,
            },
            EncoderQuality::Value(value) if (1..=100).contains(&value) => u32::from(value),
            EncoderQuality::Value(_) => bail!("encoder.quality: valid numeric range is 1..=100"),
        };
        // Interpolate the explicit native ladder so numeric qualities remain
        // monotonic and agree with named presets at their documented positions.
        let knots = [(1, 51), (30, 30), (50, 26), (70, 22), (85, 18), (100, 14)];
        let mut qp = 14;
        for pair in knots.windows(2) {
            let [(low, worst), (high, best)] = [pair[0], pair[1]];
            if value <= high {
                let span = high - low;
                qp = worst - ((value - low) * (worst - best) + span / 2) / span;
                break;
            }
        }
        Ok(Self {
            nvenc_qp: qp,
            mf_quality: value,
        })
    }
}

/// Who owns an accounted encoder session, and what it is fed.
#[derive(Clone)]
pub(crate) struct NvencOwner {
    pub recording: u64,
    pub take: u32,
    pub output: String,
    pub size: (u32, u32, u32),
    pub input: PixelFormat,
    pub planned: bool,
}

impl NvencOwner {
    /// The ledger entry for a native NVENC session of this configuration,
    /// also used to price an open before its native session exists.
    pub(crate) fn candidate(
        self,
        codec: Codec,
        bit_depth: u8,
        preset: Option<u32>,
        qp: Option<u32>,
    ) -> NvencAccounted {
        let (width, height, fps) = self.size;
        NvencAccounted {
            recording: self.recording,
            take: self.take,
            output: self.output,
            codec,
            bit_depth,
            width,
            height,
            fps,
            preset,
            native: true,
            qp,
            input: self.input,
            planned: self.planned,
        }
    }
}

enum Encoder {
    Nvenc(NvencEncoder),
    Mf(MfEncoder),
}

pub(crate) const PROBE_FRAMES: usize = 3;
pub(crate) const PROBE_BARS: [u8; 2] = [64, 192];

pub(crate) fn probe_pts(index: usize, fps: u32) -> Time {
    Time::from_nanos(index as i64 * 1_000_000_000 / i64::from(fps))
}

pub(crate) fn check_probe_packet(packet: &EncodedVideo, index: usize, fps: u32) -> Result<()> {
    anyhow::ensure!(
        packet.pts == probe_pts(index, fps) && packet.dts == packet.pts && !packet.data.is_empty(),
        "encoder preflight: missing, empty or reordered access unit {index}"
    );
    anyhow::ensure!(
        index != 0 || packet.keyframe,
        "encoder preflight: first picture is not an IDR"
    );
    Ok(())
}

/// A priced batch may not add an unpriced hardware session alongside another
/// GPU output. An isolated output can replan onto MF hardware; software never
/// consumes the reserved NVENC budget. Do not change the requested track spec.
fn select_recording<T>(
    allow_mf: bool,
    allow_mf_hardware: bool,
    mut open: impl FnMut(Option<MfMode>) -> Result<T>,
) -> Result<(T, Vec<String>)> {
    let mut reasons = Vec::new();
    for (mode, label) in [
        (None, "NVENC"),
        (Some(MfMode::Hardware), "Media Foundation hardware"),
        (Some(MfMode::Software), "Media Foundation software"),
    ] {
        if mode.is_some() && !allow_mf {
            break;
        }
        if mode == Some(MfMode::Hardware) && !allow_mf_hardware {
            reasons.push(format!("{label} not priced alongside reserved GPU outputs"));
            continue;
        }
        match open(mode) {
            Ok(encoder) => return Ok((encoder, reasons)),
            Err(error) => reasons.push(format!("{label} failed: {error:#}")),
        }
    }
    bail!("no usable recording encoder: {}", reasons.join("; "))
}

/// Protected outputs raise pressure once more than this many pictures are
/// unfinished in the encoder (leaving headroom below NVENC's 4-slot ceiling
/// and matching macOS's pending-video threshold).
pub(crate) const STALL_PENDING: usize = 2;

pub(crate) fn frame_period(fps: u32) -> Duration {
    Duration::from_secs(1) / fps.max(1)
}

pub(crate) fn set_priority(slot: &mut Option<EncoderPressure>, canvas: CanvasId) {
    if slot.as_ref().is_some_and(|p| p.canvas == canvas) {
        return;
    }
    *slot = Some(EncoderPressure::new(canvas));
}

pub(crate) fn clear_pressure(slot: &mut Option<EncoderPressure>) {
    if let Some(priority) = slot {
        priority.clear();
    }
}

pub(crate) fn admit_protected(slot: &mut Option<EncoderPressure>, shares_hardware: bool) -> bool {
    let Some(priority) = slot else {
        return true;
    };
    let admitted = if shares_hardware {
        priority.admit()
    } else {
        priority.admit_governor()
    };
    if !admitted {
        priority.clear();
    }
    admitted
}

pub(crate) fn release_if_stale(
    slot: &mut Option<EncoderPressure>,
    now: Instant,
    fps: u32,
    in_flight: usize,
) -> bool {
    slot.as_mut()
        .is_some_and(|priority| priority.release_if_stale_at(now, fps, in_flight <= STALL_PENDING))
}

pub(crate) fn is_stalled(
    first: bool,
    waited: bool,
    submit_elapsed: Duration,
    fps: u32,
    pending: usize,
) -> bool {
    // Never mark a cold-start frame stalled: a warm reservation parks after
    // its single picture and may never receive another `encode()` call.
    !first && (waited || submit_elapsed >= frame_period(fps) || pending > STALL_PENDING)
}

pub(crate) fn should_hold_iso(
    protected: bool,
    shares_hardware: bool,
    repeated: bool,
    started: bool,
) -> bool {
    !protected
        && shares_hardware
        && !repeated
        && started
        && PRIORITY_PRESSURE.load(Ordering::Relaxed) > 0
}

pub(crate) fn iso_pending_limit(
    protected: bool,
    backend_limit: usize,
    repeated: bool,
    completed: u64,
    max_pending: usize,
) -> usize {
    if !protected
        && !repeated
        && completed >= 2
        && backend_limit < max_pending
        && PRIORITY_OUTPUTS.load(Ordering::Relaxed) > 0
    {
        backend_limit
    } else {
        max_pending
    }
}

pub struct WindowsVideoEncoder {
    /// Process-wide NVENC accounting. Declared first: dropping marks the
    /// session closing before `encoder` closes it, so admission waits
    /// rather than reading a half-closed count.
    budget_closing: Option<NvencClosing>,
    /// Declared before `encoder` so dropping releases encoder pressure before
    /// a slow native session teardown. Used only by live `VideoEncoder` calls;
    /// `VideoWriter` owns its own guard across recovery and rollover.
    priority: Option<EncoderPressure>,
    route: Option<Arc<isocast_protocol::api::WindowsEncoderRoute>>,
    encoder: Encoder,
    backend: EncoderBackend,
    fallback_reasons: Vec<String>,
    encoding: VideoEncoding,
    fps: u32,
    seen_encode: bool,
    live_started: bool,
    priority_drops: u64,
    quality: Option<RecordingQuality>,
    delivered: u64,
    // NVENC is reused without EOS. Keep its native lifetime counters intact,
    // but don't expose consumed probe pictures to a new writer or barrier.
    probe_frames: u64,
    pub(crate) pixel_check_skipped: bool,
    held: Option<EncodedVideo>,
    scaler: Option<ProgramScaler<WindowsPlatform>>,
    scale_drops: u64,
    force_idr: bool,
    terminal: bool,
    /// The device a live session's rate increases are priced on.
    budget_device: Option<GraphicsDevice>,
    /// Admission refused a live rate increase: the caller may keep feeding
    /// the new rate, so every later input is refused until it reopens.
    rate_refused: Option<String>,
    /// Process-wide NVENC accounting. Declared last: it is released only
    /// after `encoder`, and so its native session, has been dropped.
    budget: Option<NvencReservation>,
}

impl WindowsVideoEncoder {
    pub(crate) fn retire_failed(mut self) {
        self.priority.take();
        if let Encoder::Mf(mf) = &self.encoder {
            mf.retire_failed();
        }
        // Preserve field drop order: budget_closing, native session, budget.
        drop(self);
    }

    pub(crate) fn shares_hardware(&self) -> bool {
        !matches!(self.backend, EncoderBackend::MediaFoundationSoftware(_))
    }

    pub(crate) fn in_flight(&self) -> usize {
        match &self.encoder {
            Encoder::Nvenc(encoder) => encoder.in_flight(),
            Encoder::Mf(encoder) => encoder.in_flight(),
        }
    }

    /// Cap ISO in-flight depth to half of the backend's slot pool when a
    /// protected output is active (matching macOS's 4-of-8 ratio).
    pub(crate) fn iso_pending_limit(&self) -> usize {
        match &self.encoder {
            Encoder::Nvenc(_) => 2,
            Encoder::Mf(_) if self.shares_hardware() => 4,
            Encoder::Mf(_) => usize::MAX,
        }
    }
    #[cfg(debug_assertions)]
    pub(crate) fn inject_failure(&self, output: bool) -> Result<()> {
        match &self.encoder {
            Encoder::Nvenc(e) => {
                e.inject_rejection();
                Ok(())
            }
            Encoder::Mf(e) => e.inject_failure(output),
        }
    }
    pub fn new(device: &GraphicsDevice, spec: &LiveVideoSpec) -> Result<Self> {
        Self::with_format(device, spec, VideoEncoding::H264, PixelFormat::Bgra8)
    }

    pub fn with_format(
        device: &GraphicsDevice,
        spec: &LiveVideoSpec,
        encoding: VideoEncoding,
        input: PixelFormat,
    ) -> Result<Self> {
        Self::live_policy(device, spec, encoding, input, true)
    }

    /// Live H.264 from BGRA8 on NVENC's fixed P5 only, for an open priced by
    /// encoder admission: no other provider's throughput was priced.
    pub fn new_nvenc_only(device: &GraphicsDevice, spec: &LiveVideoSpec) -> Result<Self> {
        Self::live_policy(device, spec, VideoEncoding::H264, PixelFormat::Bgra8, false)
    }

    fn live_policy(
        device: &GraphicsDevice,
        spec: &LiveVideoSpec,
        encoding: VideoEncoding,
        input: PixelFormat,
        fallback: bool,
    ) -> Result<Self> {
        encoding.validate(input)?;
        let mut reasons = Vec::new();
        match NvencEncoder::with_format(device, spec, encoding, input) {
            Ok(encoder) => {
                return Ok(Self {
                    budget_closing: None,
                    priority: None,
                    route: None,
                    encoder: Encoder::Nvenc(encoder),
                    backend: EncoderBackend::Nvenc,
                    fallback_reasons: reasons,
                    encoding,
                    fps: spec.fps,
                    seen_encode: false,
                    live_started: false,
                    priority_drops: 0,
                    quality: None,
                    scaler: None,
                    scale_drops: 0,
                    delivered: 0,
                    probe_frames: 0,
                    pixel_check_skipped: false,
                    held: None,
                    force_idr: false,
                    terminal: false,
                    budget: None,
                    budget_device: None,
                    rate_refused: None,
                });
            }
            Err(error) => reasons.push(format!("NVENC: {error:#}")),
        }
        if !fallback {
            bail!(
                "encoder.budget: admitted NVENC live encoder could not open; no other provider was priced: {}",
                reasons.join("; ")
            );
        }
        for mode in [MfMode::Hardware, MfMode::Software] {
            match MfEncoder::with_format(device, spec, mode, encoding, input) {
                Ok(encoder) => {
                    let name = encoder.info().name.clone();
                    let backend = match mode {
                        MfMode::Hardware => EncoderBackend::MediaFoundationHardware(name),
                        MfMode::Software => EncoderBackend::MediaFoundationSoftware(name),
                    };
                    return Ok(Self {
                        budget_closing: None,
                        priority: None,
                        route: None,
                        encoder: Encoder::Mf(encoder),
                        backend,
                        fallback_reasons: reasons,
                        encoding,
                        fps: spec.fps,
                        seen_encode: false,
                        live_started: false,
                        priority_drops: 0,
                        quality: None,
                        scaler: None,
                        scale_drops: 0,
                        delivered: 0,
                        probe_frames: 0,
                        pixel_check_skipped: false,
                        held: None,
                        force_idr: false,
                        terminal: false,
                        budget: None,
                        budget_device: None,
                        rate_refused: None,
                    });
                }
                Err(error) => reasons.push(format!("MF {mode:?}: {error:#}")),
            }
        }
        bail!(
            "encoder: no {encoding:?} provider could open: {}",
            reasons.join("; ")
        )
    }

    /// Open a recording encoder without a guessed average or maximum bitrate.
    /// Provider fallback must preserve quality mode, codec and bit depth.
    pub fn recording(
        device: &GraphicsDevice,
        spec: &VideoTrackSpec,
        input: PixelFormat,
    ) -> Result<Self> {
        Self::recording_policy(device, spec, input, None, None, H264Profile::High)
    }

    /// Open an output from an aggregate NVENC budget plan. Unlike the default
    /// constructor, this cannot silently fall back to another provider: that
    /// provider's throughput was not covered by the pre-open admission plan.
    pub fn recording_with_preset(
        device: &GraphicsDevice,
        spec: &VideoTrackSpec,
        input: PixelFormat,
        preset: u32,
    ) -> Result<Self> {
        Self::recording_policy(device, spec, input, Some(preset), None, H264Profile::High)
    }

    pub(crate) fn preflight(
        device: &GraphicsDevice,
        spec: &VideoTrackSpec,
        input: PixelFormat,
        preset: Option<u32>,
        allow_mf_hardware: bool,
        batch: &mut crate::mf::probe::Batch,
    ) -> Result<Self> {
        Self::preflight_profile(
            device,
            spec,
            input,
            preset,
            allow_mf_hardware,
            H264Profile::High,
            batch,
        )
    }

    pub(crate) fn preflight_profile(
        device: &GraphicsDevice,
        spec: &VideoTrackSpec,
        input: PixelFormat,
        preset: Option<u32>,
        allow_mf_hardware: bool,
        profile: H264Profile,
        batch: &mut crate::mf::probe::Batch,
    ) -> Result<Self> {
        let frame = batch.picture(device, spec.width, spec.height, input)?;
        Self::recording_policy(
            device,
            spec,
            input,
            preset,
            Some((&frame, allow_mf_hardware)),
            profile,
        )
    }

    fn recording_policy(
        device: &GraphicsDevice,
        spec: &VideoTrackSpec,
        input: PixelFormat,
        preset: Option<u32>,
        probe: Option<(&crate::mf::probe::Picture, bool)>,
        profile: H264Profile,
    ) -> Result<Self> {
        let depth = spec.encoder.effective_bit_depth();
        let encoding = match (spec.encoder.codec, depth) {
            (Codec::H264, 8) => VideoEncoding::H264,
            (Codec::Hevc, 8) => VideoEncoding::Hevc,
            (Codec::Hevc, 10) => VideoEncoding::Hevc10,
            _ => bail!(
                "encoder.codec/bit_depth: Windows recording supports h264/8, hevc/8 or hevc/10"
            ),
        };
        encoding.validate(input)?;
        let quality = RecordingQuality::new(spec.encoder.quality)?;
        let settings = LiveVideoSpec {
            profile,
            width: spec.width,
            height: spec.height,
            fps: spec.fps,
            bitrate_kbps: 0, // Deliberately unused by quality-mode constructors.
            constant_bitrate: false,
            keyframe_interval: spec
                .fps
                .checked_mul(2)
                .context("video.fps: GOP length overflow")?,
            low_latency: true,
        };
        let ((encoder, backend, actual_quality, pixel_note), mut reasons) = select_recording(
            preset.is_none() || probe.is_some(),
            probe.is_none_or(|(_, allow)| allow),
            |mode| {
                if let Some(mode) = mode {
                    let encoder = MfEncoder::recording_candidate(
                        device,
                        &settings,
                        mode,
                        encoding,
                        input,
                        quality.mf_quality,
                        probe.map(|(frame, _)| frame.clone()),
                    )?;
                    let actual_quality = encoder
                        .info()
                        .quality
                        .context("MF encoder did not report selected quality")?;
                    let name = encoder.info().name.clone();
                    let backend = match mode {
                        MfMode::Hardware => EncoderBackend::MediaFoundationHardware(name),
                        MfMode::Software => EncoderBackend::MediaFoundationSoftware(name),
                    };
                    let note = encoder.info().pixel_check_skipped.clone();
                    return Ok((Encoder::Mf(encoder), backend, actual_quality, note));
                }
                #[cfg(debug_assertions)]
                if probe.is_some() && std::env::var_os("ISOCAST_TEST_FAIL_NVENC_OPEN").is_some() {
                    bail!("injected NVENC open failure");
                }
                let mut encoder = NvencEncoder::with_quantizer_preset(
                    device,
                    &settings,
                    encoding,
                    input,
                    quality.nvenc_qp,
                    preset.unwrap_or(5),
                )?;
                let note = match probe {
                    Some((frame, _)) => encoder.probe(frame, settings.fps, quality.nvenc_qp)?,
                    None => None,
                };
                Ok((
                    Encoder::Nvenc(encoder),
                    EncoderBackend::Nvenc,
                    quality.mf_quality,
                    note,
                ))
            },
        )
        .with_context(|| format!("{encoding:?} recording encoder"))?;
        if let Encoder::Mf(mf) = &encoder {
            reasons.extend_from_slice(&mf.rejected);
            if actual_quality != quality.mf_quality {
                reasons.push(format!(
                    "requested MF quality {}, provider selected {actual_quality}",
                    quality.mf_quality
                ));
            }
        }
        let pixel_check_skipped = pixel_note.is_some();
        reasons.extend(pixel_note);
        let probe_frames = if probe.is_some() && backend == EncoderBackend::Nvenc {
            PROBE_FRAMES as u64
        } else {
            0
        };
        Ok(Self {
            budget_closing: None,
            priority: None,
            route: None,
            encoder,
            backend,
            fallback_reasons: reasons,
            encoding,
            fps: spec.fps,
            seen_encode: false,
            live_started: false,
            priority_drops: 0,
            quality: Some(RecordingQuality {
                mf_quality: actual_quality,
                ..quality
            }),
            scaler: None,
            scale_drops: 0,
            delivered: 0,
            probe_frames,
            pixel_check_skipped,
            held: None,
            force_idr: true,
            terminal: false,
            budget: None,
            budget_device: None,
            rate_refused: None,
        })
    }

    /// Native recording controls: `mf_quality` is the actual selected value
    /// for MF, not necessarily `RecordingQuality::new`'s requested value.
    /// NVENC uses `nvenc_qp`; the unused provider's field retains its policy
    /// value. Raw `MfEncoder::info()` exposes requested and actual MF quality.
    pub fn recording_quality(&self) -> Option<RecordingQuality> {
        self.quality
    }

    pub fn nvenc_preset(&self) -> Option<u32> {
        match &self.encoder {
            Encoder::Nvenc(encoder) => Some(encoder.preset()),
            Encoder::Mf(_) => None,
        }
    }

    /// Account this open session in the process-wide NVENC ledger with the
    /// configuration its native session was opened and validated with. MF
    /// hardware sessions are accounted without a preset (unpriceable, so
    /// planned work fails closed beside them); MF software sessions do not
    /// use NVENC and are not accounted.
    pub(crate) fn account(
        &mut self,
        admission: &NvencAdmission,
        device: &GraphicsDevice,
        owner: NvencOwner,
    ) {
        self.route = Some(crate::route::encoder(
            &owner,
            device,
            &self.backend,
            &self.fallback_reasons,
        ));
        let (native, preset) = match (&self.encoder, &self.backend) {
            (Encoder::Nvenc(encoder), _) => (true, Some(encoder.preset())),
            (Encoder::Mf(_), EncoderBackend::MediaFoundationHardware(_)) => (false, None),
            _ => return,
        };
        let qp = match (&self.encoder, self.quality) {
            (Encoder::Nvenc(_), Some(quality)) => Some(quality.nvenc_qp),
            _ => None,
        };
        let mut accounted = owner.candidate(
            match self.encoding {
                VideoEncoding::H264 => Codec::H264,
                VideoEncoding::Hevc | VideoEncoding::Hevc10 => Codec::Hevc,
            },
            self.encoding.bit_depth(),
            preset,
            qp,
        );
        accounted.native = native;
        let (closing, reservation) = admission.reserve(accounted);
        self.budget_closing = Some(closing);
        self.budget = Some(reservation);
        self.budget_device = Some(device.clone());
    }

    fn input_refused(&self) -> Result<()> {
        match &self.rate_refused {
            Some(refused) => bail!("{refused}"),
            None => Ok(()),
        }
    }

    pub(crate) fn scale_program(&mut self, platform: &WindowsPlatform, size: (u32, u32)) {
        self.scaler = Some(ProgramScaler::new(platform.clone(), size));
    }

    pub(crate) fn prepare<'a>(
        &mut self,
        frame: &'a Frame,
        pts: Time,
    ) -> Result<Option<Cow<'a, Frame>>> {
        // Only composed BGRA is resized. Raw NV12/RGB10 ISOs must never
        // round-trip through BGRA8; Main10 from a canvas still takes the
        // provider's original BGRA-to-ten-bit path after the draw.
        match &mut self.scaler {
            Some(scaler) if frame.is_output() && frame.pixel_format() == PixelFormat::Bgra8 => {
                scaler.prepare(frame, pts)
            }
            _ => Ok(Some(Cow::Borrowed(frame))),
        }
    }

    pub fn backend(&self) -> &EncoderBackend {
        &self.backend
    }
    pub fn encoding(&self) -> VideoEncoding {
        self.encoding
    }
    pub fn fallback_reasons(&self) -> &[String] {
        &self.fallback_reasons
    }
    pub fn decoder_config(&self) -> Result<Vec<u8>> {
        match &self.encoder {
            Encoder::Nvenc(encoder) => encoder.decoder_config(),
            Encoder::Mf(encoder) => encoder.decoder_config(),
        }
    }
    pub fn try_encode(&mut self, frame: &Frame, pts: Time, keyframe: bool) -> Result<bool> {
        self.input_refused()?;
        let keyframe = keyframe || self.force_idr;
        let accepted = match &mut self.encoder {
            Encoder::Nvenc(encoder) => encoder.try_encode(frame, pts, keyframe)?,
            Encoder::Mf(encoder) => encoder.try_encode(frame, pts, keyframe)?,
        };
        if accepted {
            self.force_idr = false;
        }
        Ok(accepted)
    }
    pub fn finish(&mut self) -> Result<Vec<EncodedVideo>> {
        self.terminal = true;
        clear_pressure(&mut self.priority);
        let mut packets = match &mut self.encoder {
            Encoder::Nvenc(encoder) => encoder.finish(),
            Encoder::Mf(encoder) => encoder.finish(),
        }?;
        if let Some(packet) = self.held.take() {
            packets.insert(0, packet);
        }
        self.delivered += packets.len() as u64;
        Ok(packets)
    }
    pub fn stats(&self) -> Result<EncodeStats> {
        let mut stats = match &self.encoder {
            Encoder::Nvenc(encoder) => Ok(encoder.stats()),
            Encoder::Mf(encoder) => encoder.stats(),
        }?;
        stats.ready_packets += usize::from(self.held.is_some());
        stats.accepted = stats.accepted.saturating_sub(self.probe_frames);
        stats.completed = stats.completed.saturating_sub(self.probe_frames);
        stats.dropped += self.scale_drops + self.priority_drops;
        Ok(stats)
    }

    /// Persist output for every input accepted before this call, without EOS,
    /// DRAIN, FLUSH or a session reset. Each packet is acknowledged separately;
    /// a callback error retains that packet for retry/receive. The callback must
    /// return Ok only after taking responsibility for its bytes. Native waits
    /// and the callback itself are not forcibly interrupted by this timeout.
    pub fn barrier(
        &mut self,
        timeout: Duration,
        mut persist: impl FnMut(&EncodedVideo) -> Result<()>,
    ) -> Result<()> {
        let target = self.stats()?.accepted;
        let deadline = Instant::now()
            .checked_add(timeout)
            .context("video.barrier.timeout: too large")?;
        while self.delivered < target {
            if self.held.is_none() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                self.held = match &mut self.encoder {
                    Encoder::Nvenc(encoder) => encoder.receive_timeout(remaining)?,
                    Encoder::Mf(encoder) => encoder.receive_timeout(remaining)?,
                };
            }
            if let Some(packet) = &self.held {
                persist(packet)?;
                self.held = None;
                self.delivered += 1;
            } else {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    bail!(
                        "video.barrier: timed out with {} of {target} accepted pictures delivered; session is not finished",
                        self.delivered
                    );
                }
                std::thread::sleep(remaining.min(Duration::from_millis(1)));
            }
        }
        Ok(())
    }

    /// Reuse a drained recording session for a new file. Input PTS must keep
    /// increasing across files; rebase only at the mux. Force an IDR on the
    /// next accepted picture without changing codec configuration or quality.
    pub fn begin_segment(&mut self) -> Result<()> {
        if self.terminal {
            bail!("video.segment: finish is terminal; open a new recording encoder");
        }
        if self.quality.is_none() {
            bail!("video.segment: requires a recording-quality encoder");
        }
        let stats = self.stats()?;
        if stats.accepted != self.delivered || self.held.is_some() {
            bail!(
                "video.segment: persist all accepted output with barrier before opening a new segment"
            );
        }
        self.force_idr = true;
        Ok(())
    }
}

impl VideoEncoder for WindowsVideoEncoder {
    fn retire_device(self) {
        self.retire_failed();
    }
    type Frame = Frame;
    fn intentional_video_drops(&self) -> u64 {
        self.priority.as_ref().map_or(0, EncoderPressure::refused)
    }
    fn prioritize_video(&mut self, canvas: isocast_protocol::CanvasId) {
        set_priority(&mut self.priority, canvas);
    }
    fn encode(&mut self, frame: &Frame, pts: Time, keyframe: bool) -> Result<()> {
        if let Err(error) = self.input_refused() {
            clear_pressure(&mut self.priority);
            return Err(error);
        }
        let shares_hardware = self.shares_hardware();
        if self.live_started && !admit_protected(&mut self.priority, shares_hardware) {
            self.priority_drops += 1;
            return Ok(());
        }
        let prepared =
            match isocast_diagnostics::contain("live GPU scaler", || self.prepare(frame, pts))
                .map_err(anyhow::Error::msg)
            {
                Ok(Ok(prepared)) => prepared,
                Ok(Err(error)) | Err(error) => {
                    clear_pressure(&mut self.priority);
                    return Err(error);
                }
            };
        let Some(frame) = prepared else {
            self.scale_drops += 1;
            return Ok(());
        };
        let keyframe = keyframe || self.force_idr;
        let first = !self.seen_encode;
        self.seen_encode = true;
        let submitted = Instant::now();
        let mut waited = false;
        let accepted = {
            let priority = &mut self.priority;
            let on_busy = || {
                waited = true;
                if !first
                    && shares_hardware
                    && let Some(priority) = priority.as_mut()
                {
                    priority.set(true);
                }
            };
            match &mut self.encoder {
                Encoder::Nvenc(encoder) => encoder.encode_live(&frame, pts, keyframe, on_busy),
                Encoder::Mf(encoder) => encoder.encode_live(&frame, pts, keyframe, on_busy),
            }
        };
        let accepted = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                clear_pressure(&mut self.priority);
                return Err(error);
            }
        };
        if accepted {
            self.live_started = true;
            self.force_idr = false;
        }
        if self.priority.is_some() {
            let in_flight = if shares_hardware && !first {
                self.in_flight()
            } else {
                0
            };
            let fps = self.fps;
            if let Some(priority) = &mut self.priority {
                let stalled = shares_hardware
                    && is_stalled(
                        first,
                        waited || !accepted,
                        submitted.elapsed(),
                        fps,
                        in_flight,
                    );
                priority.set(stalled);
            }
        }
        Ok(())
    }
    fn receive(&mut self) -> Result<Option<EncodedVideo>> {
        self.receive_timeout(Duration::ZERO)
    }
    fn receive_timeout(&mut self, timeout: Duration) -> Result<Option<EncodedVideo>> {
        let packet = if let Some(packet) = self.held.take() {
            Some(packet)
        } else {
            match &mut self.encoder {
                Encoder::Nvenc(encoder) => encoder.receive_timeout(timeout),
                Encoder::Mf(encoder) => encoder.receive_timeout(timeout),
            }
            .inspect_err(|_| clear_pressure(&mut self.priority))?
        };
        self.delivered += u64::from(packet.is_some());
        let fps = self.fps;
        if self.priority.as_ref().is_some_and(|p| p.stale(fps)) {
            let in_flight = self.in_flight();
            release_if_stale(&mut self.priority, Instant::now(), fps, in_flight);
        }
        Ok(packet)
    }
    fn dropped(&self) -> u64 {
        self.scale_drops
            + self.priority_drops
            + match &self.encoder {
                Encoder::Nvenc(encoder) => encoder.dropped(),
                Encoder::Mf(encoder) => encoder.dropped(),
            }
    }
    fn rate_uncertain(&self) -> bool {
        match &self.encoder {
            Encoder::Nvenc(encoder) => encoder.rate_uncertain(),
            Encoder::Mf(encoder) => encoder.rate_uncertain(),
        }
    }
    fn set_rate(&mut self, fps: u32, bitrate_kbps: u32) -> Result<()> {
        self.input_refused()?;
        // A live accounted session: reserve a higher ceiling before the native
        // change, holding admission through it. Bitrate-only updates and
        // decreases stay within the monotonic reserved ceiling without taking
        // ADMISSION. The ceiling is not rolled back if the setter fails.
        // Recording sessions keep the native fixed-rate error unchanged.
        let _admission = match (&self.budget, &self.budget_device, self.quality) {
            (Some(reservation), Some(device), None)
                if needs_rate_admission(reservation.reserved_fps(), fps) =>
            {
                let admission = NvencAdmission::begin()?;
                if let Err(error) = admission.raise_fps(device, reservation, fps) {
                    // A session still closing is transient: keep self.fps and
                    // do not permanently poison this stream.
                    if error.is::<EncoderResourcesClosing>() {
                        return Err(error);
                    }
                    let message = format!(
                        "encoder.budget: admission denied rate increase to {fps} fps; stream must reopen: {error:#}"
                    );
                    clear_pressure(&mut self.priority);
                    self.rate_refused = Some(message.clone());
                    bail!("{message}");
                }
                Some(admission)
            }
            _ => None,
        };
        match &mut self.encoder {
            Encoder::Nvenc(encoder) => encoder.set_rate(fps, bitrate_kbps),
            Encoder::Mf(encoder) => encoder.set_rate(fps, bitrate_kbps),
        }?;
        self.fps = fps;
        Ok(())
    }
}

fn needs_rate_admission(reserved_fps: Option<u32>, fps: u32) -> bool {
    reserved_fps.is_none_or(|reserved| fps > reserved)
}

#[cfg(test)]
mod preflight_tests {
    use super::*;

    #[test]
    fn successful_hardware_fallback_stops_iteration() {
        let (selected, why) = select_recording(true, true, |mode| match mode {
            None => bail!("session limit"),
            Some(MfMode::Hardware) => Ok(mode),
            Some(MfMode::Software) => panic!("unnecessary software open"),
        })
        .unwrap();
        assert_eq!(selected, Some(MfMode::Hardware));
        assert_eq!(why, ["NVENC failed: session limit"]);
    }

    #[test]
    fn unpriceable_gpu_work_does_not_displace_reservations() {
        let (_, why) = select_recording(true, false, |mode| match mode {
            None => bail!("no IDR"),
            Some(MfMode::Hardware) => panic!("unpriced GPU open"),
            Some(MfMode::Software) => Ok(()),
        })
        .unwrap();
        assert_eq!(why.len(), 2);
        assert!(why[1].contains("not priced"));
    }

    #[test]
    fn exhaustion_reports_each_failed_provider_in_order() {
        let mut attempts = Vec::new();
        let error = select_recording(true, true, |mode| -> Result<()> {
            attempts.push(mode);
            bail!("first input rejected")
        })
        .unwrap_err();
        assert_eq!(
            attempts,
            [None, Some(MfMode::Hardware), Some(MfMode::Software)]
        );
        assert_eq!(error.to_string().matches("first input rejected").count(), 3);
    }

    #[test]
    fn parameters_cache_reuses_arc_and_invalidates_on_change() {
        let mut params = Parameters::new(VideoEncoding::H264, H264Profile::ConstrainedBaseline);
        params
            .headers(&[
                0, 0, 0, 1, 0x67, 66, 0x40, 0x1f, 0, 0, 0, 1, 0x68, 0xc8, 0x40,
            ])
            .unwrap();
        let first = params.cached_config().unwrap();
        assert!(Arc::ptr_eq(&first, &params.cached_config().unwrap()));
        assert!(
            params
                .packet(&[0, 0, 0, 1, 0x41, 0x80], Time::from_nanos(1))
                .unwrap()
                .is_some()
        );
        assert!(Arc::ptr_eq(&first, &params.cached_config().unwrap()));
        // A rejected CABAC PPS must not poison the cached baseline sets.
        assert!(
            params
                .packet(
                    &[0, 0, 0, 1, 0x68, 0xe8, 0x40, 0, 0, 0, 1, 0x65, 0x80],
                    Time::from_nanos(2),
                )
                .is_err()
        );
        assert!(Arc::ptr_eq(&first, &params.cached_config().unwrap()));
        // A valid SPS change rebuilds the cached avcC.
        assert!(
            params
                .packet(
                    &[0, 0, 0, 1, 0x67, 66, 0x40, 0x28, 0, 0, 0, 1, 0x65, 0x80],
                    Time::from_nanos(3),
                )
                .unwrap()
                .is_some()
        );
        let updated = params.cached_config().unwrap();
        assert!(!Arc::ptr_eq(&first, &updated));
        assert_ne!(first.as_ref(), updated.as_ref());
        assert_eq!(params.config().unwrap().as_slice(), updated.as_ref());
    }

    #[test]
    fn nvenc_doctor_probe_respects_admission_cache_and_transient_errors() {
        let cache = parking_lot::Mutex::new(None);
        let k1 = ((1, 0), 1);
        let k2 = ((1, 0), 2);
        let busy = probe_nvenc(
            &cache,
            k1,
            || None::<()>,
            |_| unreachable!(),
            || unreachable!(),
        );
        assert!(busy[0].contains("in use"));
        assert!(cache.lock().is_none());

        let active = probe_nvenc(&cache, k1, || Some(()), |_| false, || unreachable!());
        assert!(active[0].contains("in use"));
        assert!(cache.lock().is_none());

        let transient = probe_nvenc(&cache, k1, || Some(()), |_| true, || (Vec::new(), false));
        assert!(transient.is_empty());
        assert!(cache.lock().is_none());

        // Re-check under admission picks up a concurrent caller's result.
        let raced = probe_nvenc(
            &cache,
            k1,
            || {
                *cache.lock() = Some((k1, vec!["NVENC H.264 (GPU)".into()]));
                Some(())
            },
            |_| unreachable!(),
            || unreachable!(),
        );
        assert_eq!(raced, ["NVENC H.264 (GPU)"]);

        // A new GPU generation is probed again instead of reusing the old entry.
        let fresh = probe_nvenc(
            &cache,
            k2,
            || Some(()),
            |_| true,
            || (vec!["NVENC HEVC (GPU)".into()], true),
        );
        assert_eq!(fresh, ["NVENC HEVC (GPU)"]);
        assert_eq!(lookup_nvenc_cache(&cache, k2), Some(fresh));
    }

    #[test]
    fn rate_admission_only_runs_above_reserved_ceiling() {
        assert!(!needs_rate_admission(Some(30), 15));
        assert!(!needs_rate_admission(Some(30), 30));
        assert!(needs_rate_admission(Some(30), 60));
        assert!(needs_rate_admission(None, 30));
    }
}

#[cfg(test)]
mod pressure_tests {
    use super::*;
    use isocast_engine::record::pressure::{self, IsoCredit, STALE_FRAMES};
    use parking_lot::Mutex;
    use std::thread;

    // EncoderPressure uses process-wide atomics; serialize these tests.
    static LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn stall_holds_started_hardware_iso_and_resets_when_released() {
        let _guard = LOCK.lock();
        assert_eq!(PRIORITY_OUTPUTS.load(Ordering::Relaxed), 0);
        assert_eq!(PRIORITY_PRESSURE.load(Ordering::Relaxed), 0);
        assert!(!should_hold_iso(false, true, false, true));

        let mut credit = IsoCredit::default();
        assert!(credit.admit(1000));

        // Cold start never marks stalled (a warm reservation parks after its first frame).
        let one_frame = frame_period(60);
        assert_eq!(frame_period(0), Duration::from_secs(1));
        assert!(!is_stalled(true, false, one_frame * 2, 60, 1));
        assert!(!is_stalled(
            true,
            true,
            one_frame * 2,
            60,
            STALL_PENDING + 1
        ));
        assert!(!is_stalled(
            false,
            false,
            Duration::from_millis(5),
            60,
            STALL_PENDING
        ));
        assert!(is_stalled(false, true, Duration::ZERO, 60, 1));
        assert!(is_stalled(false, false, one_frame, 60, 1));
        assert!(is_stalled(
            false,
            false,
            Duration::ZERO,
            60,
            STALL_PENDING + 1
        ));

        let mut main = None;
        set_priority(&mut main, CanvasId::Main);
        set_priority(&mut main, CanvasId::Main);
        assert_eq!(PRIORITY_OUTPUTS.load(Ordering::Relaxed), 1);

        main.as_mut().unwrap().set(true);
        assert_eq!(PRIORITY_PRESSURE.load(Ordering::Relaxed), 1);
        assert!(should_hold_iso(false, true, false, true));
        assert!(!should_hold_iso(false, true, false, false)); // unstarted ISO must get first frame
        assert!(!should_hold_iso(false, true, true, true)); // tail repeat on finish must pass
        assert!(!should_hold_iso(false, false, false, true)); // software ISO does not share HW encoder
        assert!(!should_hold_iso(true, true, false, true)); // protected output never held as ISO
        assert!(!credit.admit(1000));

        clear_pressure(&mut main);
        assert_eq!(PRIORITY_PRESSURE.load(Ordering::Relaxed), 0);
        assert!(!should_hold_iso(false, true, false, true));
        assert_eq!(pressure::snapshot().1, 75);

        drop(main);
        assert_eq!(PRIORITY_OUTPUTS.load(Ordering::Relaxed), 0);
        assert_eq!(pressure::snapshot().0, 0);
        assert_eq!(pressure::snapshot().1, 100);
    }

    #[test]
    fn switching_canvas_keeps_protected_count_nonzero() {
        let _guard = LOCK.lock();
        let mut slot = None;
        set_priority(&mut slot, CanvasId::Vertical);
        assert_eq!(PRIORITY_OUTPUTS.load(Ordering::Relaxed), 1);
        set_priority(&mut slot, CanvasId::Main);
        assert_eq!(PRIORITY_OUTPUTS.load(Ordering::Relaxed), 1);
        assert_eq!(slot.as_ref().unwrap().canvas, CanvasId::Main);
        drop(slot);
        assert_eq!(PRIORITY_OUTPUTS.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn iso_pending_limit_caps_only_started_shared_hardware_isos() {
        let _guard = LOCK.lock();
        assert_eq!(iso_pending_limit(false, 2, false, 4, 8), 8); // no protected output
        let _main = EncoderPressure::new(CanvasId::Main);
        assert_eq!(iso_pending_limit(false, 2, false, 2, 8), 2); // NVENC ISO
        assert_eq!(iso_pending_limit(false, 4, false, 2, 8), 4); // MF hardware ISO
        assert_eq!(iso_pending_limit(false, usize::MAX, false, 2, 8), 8); // MF software ISO
        assert_eq!(iso_pending_limit(false, 2, false, 1, 8), 8); // still priming
        assert_eq!(iso_pending_limit(false, 2, true, 10, 8), 8); // tail repeat
        assert_eq!(iso_pending_limit(true, 2, false, 10, 8), 8); // protected output
    }

    #[test]
    fn secondary_canvas_yields_after_iso_share_drops_and_clears_own_stall() {
        let _guard = LOCK.lock();
        let mut main = None;
        let mut vertical = None;
        set_priority(&mut main, CanvasId::Main);
        set_priority(&mut vertical, CanvasId::Vertical);

        // First stall drops ISO share to 75%; vertical stays admitted.
        main.as_mut().unwrap().set(true);
        assert!(admit_protected(&mut vertical, true));
        assert_eq!(vertical.as_ref().unwrap().refused(), 0);

        // Mark vertical stalled too, then drive main stall until ISO_SHARE <= 10%.
        vertical.as_mut().unwrap().set(true);
        assert_eq!(PRIORITY_PRESSURE.load(Ordering::Relaxed), 2);
        for _ in 0..12 {
            if pressure::vertical_held() {
                break;
            }
            thread::sleep(Duration::from_millis(105));
            main.as_mut().unwrap().set(true);
        }
        assert!(pressure::vertical_held());

        // Non-shared (software) secondary is not held by native hardware pressure.
        assert!(admit_protected(&mut vertical, false));
        // Hardware secondary is refused, counts intentional drop, and clears its own stall flag.
        assert!(!admit_protected(&mut vertical, true));
        assert_eq!(vertical.as_ref().unwrap().refused(), 1);
        assert_eq!(PRIORITY_PRESSURE.load(Ordering::Relaxed), 1);

        drop(main);
        assert!(admit_protected(&mut vertical, true));
        drop(vertical);
        assert_eq!(PRIORITY_OUTPUTS.load(Ordering::Relaxed), 0);
        assert_eq!(PRIORITY_PRESSURE.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn mf_in_flight_excludes_ready_outputs() {
        assert_eq!(crate::mf::in_flight_count(3, 0), 3);
        assert_eq!(crate::mf::in_flight_count(3, 2), 1);
        assert_eq!(crate::mf::in_flight_count(1, 4), 0);
    }

    #[test]
    fn stale_pressure_clears_after_idle_window_and_drain_and_recovers_iso_share() {
        let _guard = LOCK.lock();
        let mut main = None;
        set_priority(&mut main, CanvasId::Main);
        let t0 = Instant::now();
        main.as_mut().unwrap().set_at(true, t0);
        assert_eq!(PRIORITY_PRESSURE.load(Ordering::Relaxed), 1);
        assert_eq!(pressure::snapshot().1, 75);

        let stale_at = t0 + frame_period(60).saturating_mul(STALE_FRAMES);
        // Before the idle window expires, even an empty queue keeps pressure.
        assert!(!release_if_stale(&mut main, t0 + frame_period(60), 60, 0));
        assert_eq!(PRIORITY_PRESSURE.load(Ordering::Relaxed), 1);

        // After the idle window, still wait while in-flight exceeds STALL_PENDING.
        assert!(!release_if_stale(
            &mut main,
            stale_at,
            60,
            STALL_PENDING + 1
        ));
        assert_eq!(PRIORITY_PRESSURE.load(Ordering::Relaxed), 1);

        // Once drained, pressure clears immediately without bumping ISO share yet.
        assert!(release_if_stale(&mut main, stale_at, 60, STALL_PENDING));
        assert_eq!(PRIORITY_PRESSURE.load(Ordering::Relaxed), 0);
        assert!(!main.as_ref().unwrap().is_stalled());
        assert_eq!(pressure::snapshot().1, 75);

        // Continuing to poll while idle advances ISO share past 75% after 500 ms.
        thread::sleep(Duration::from_millis(520));
        assert!(!release_if_stale(&mut main, Instant::now(), 60, 0));
        assert!(pressure::snapshot().1 > 75);

        drop(main);
        assert_eq!(PRIORITY_OUTPUTS.load(Ordering::Relaxed), 0);
        assert_eq!(PRIORITY_PRESSURE.load(Ordering::Relaxed), 0);
    }
}
