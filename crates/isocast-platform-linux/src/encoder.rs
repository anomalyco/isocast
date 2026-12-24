//! Synchronous, bounded software H.264. No external process or GPL codec.

use std::os::raw::{c_int, c_uint, c_ushort};
use std::sync::Once;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use isocast_engine::{EncodedVideo, LiveVideoSpec, ParameterSets, Time, VideoEncoder};
use isocast_openh264::openh264;
use isocast_protocol::api::H264Profile;
use openh264::encoder::{
    BitRate, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, Profile, QpRange,
    RateControlMode, VuiConfig,
};
use openh264::formats::YUVSource;

use crate::frames::{EncoderInput, Frame};

const MAX_KBPS: u32 = 100_000;
const HD_PIXELS: u64 = 1280 * 720;
const MAX_THREADS: usize = 4;

static ACTIVE_HD_ENCODERS: AtomicUsize = AtomicUsize::new(0);

struct ThreadSlot(bool);

impl ThreadSlot {
    fn acquire(width: u32, height: u32) -> (Self, u16) {
        let hd = u64::from(width) * u64::from(height) >= HD_PIXELS;
        let active = if hd {
            ACTIVE_HD_ENCODERS.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            1
        };
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        (Self(hd), choose_threads(width, height, cores, active))
    }
}

impl Drop for ThreadSlot {
    fn drop(&mut self) {
        if self.0 {
            ACTIVE_HD_ENCODERS.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn choose_threads(width: u32, height: u32, cores: usize, active_hd: usize) -> u16 {
    if u64::from(width) * u64::from(height) < HD_PIXELS || cores <= 2 {
        return 1;
    }
    // Share roughly half the host across active HD+ software encoders so
    // program + ISOs + compositing do not each spawn one thread per CPU.
    let budget = (cores / 2).max(2);
    (budget / active_hd.max(1)).clamp(1, MAX_THREADS) as u16
}

pub struct Encoder {
    native: openh264::encoder::Encoder,
    _thread_slot: ThreadSlot,
    spec: LiveVideoSpec,
    input: EncoderInput,
    pixels: I420,
    parameters: ParameterSets,
    ready: Option<EncodedVideo>,
    last: Option<Time>,
    dropped: u64,
    max_kbps: u32,
    recording: bool,
    rate_uncertain: bool,
    pending_keyframe: bool,
}

// OpenH264's SetOption/GetOption ids and arguments (codec_app_def.h, soname 8);
// the safe wrapper sets these only when it (re)initializes, and always forces
// SM_SINGLE_SLICE when max_slice_len is unset.
const OPTION_SVC_ENCODE_PARAM_EXT: c_int = 3;
const OPTION_FRAME_RATE: c_int = 4;
const OPTION_BITRATE: c_int = 5;
const OPTION_MAX_BITRATE: c_int = 6;
const OPTION_PADDING: c_int = 10;
const SPATIAL_LAYER_0: c_int = 0;
const SPATIAL_LAYER_ALL: c_int = 4;
const SM_SINGLE_SLICE: c_int = 0;
const SM_FIXEDSLCNUM_SLICE: c_int = 1;

#[repr(C)]
struct BitrateInfo {
    layer: c_int,
    bitrate: c_int,
}

// Exact ABI-8 (OpenH264 2.6.0 / openh264-sys2 0.9.9) layout of SEncParamExt,
// using `u8` for C++ `bool` fields so arbitrary padding/bytes stay valid.
#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct SliceArgument {
    slice_mode: c_int,
    slice_num: c_uint,
    slice_mb_num: [c_uint; 35],
    slice_size_constraint: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct SpatialLayerConfig {
    video_width: c_int,
    video_height: c_int,
    frame_rate: f32,
    spatial_bitrate: c_int,
    max_spatial_bitrate: c_int,
    profile_idc: c_int,
    level_idc: c_int,
    d_layer_qp: c_int,
    slice_argument: SliceArgument,
    video_signal_type_present: u8,
    video_format: u8,
    full_range: u8,
    color_description_present: u8,
    color_primaries: u8,
    transfer_characteristics: u8,
    color_matrix: u8,
    aspect_ratio_present: u8,
    aspect_ratio: c_int,
    aspect_ratio_ext_width: c_ushort,
    aspect_ratio_ext_height: c_ushort,
}

#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct EncParamExt {
    usage_type: c_int,
    pic_width: c_int,
    pic_height: c_int,
    target_bitrate: c_int,
    rc_mode: c_int,
    max_frame_rate: f32,
    temporal_layer_num: c_int,
    spatial_layer_num: c_int,
    spatial_layers: [SpatialLayerConfig; 4],
    complexity_mode: c_int,
    intra_period: c_uint,
    num_ref_frame: c_int,
    sps_pps_id_strategy: c_int,
    prefix_nal_adding_ctrl: u8,
    enable_ssei: u8,
    simulcast_avc: u8,
    padding_flag: c_int,
    entropy_coding_mode_flag: c_int,
    enable_frame_skip: u8,
    max_bitrate: c_int,
    max_qp: c_int,
    min_qp: c_int,
    max_nal_size: c_uint,
    enable_long_term_reference: u8,
    ltr_ref_num: c_int,
    ltr_mark_period: c_uint,
    multiple_thread_idc: c_ushort,
    use_load_balancing: u8,
    loop_filter_disable_idc: c_int,
    loop_filter_alpha_c0_offset: c_int,
    loop_filter_beta_offset: c_int,
    enable_denoise: u8,
    enable_background_detection: u8,
    enable_adaptive_quant: u8,
    enable_frame_cropping_flag: u8,
    enable_scene_change_detect: u8,
    is_lossless_link: u8,
    fix_rc_overshoot: u8,
    idr_bitrate_ratio: c_int,
    psnr_y: u8,
    psnr_u: u8,
    psnr_v: u8,
}

#[repr(C)]
struct EncParamExtBuf {
    params: EncParamExt,
    guard: [u8; 64],
}

enum SliceThreadOutcome {
    Enabled,
    Unchanged,
    NeedsReopen(c_int),
}

fn enable_slice_threads(
    native: &mut openh264::encoder::Encoder,
    width: u32,
    height: u32,
    threads: u16,
) -> SliceThreadOutcome {
    const CANARY: u8 = 0xA5;
    // SAFETY: EncParamExt contains only integer/float/byte fields and arrays.
    let mut buf = EncParamExtBuf {
        params: unsafe { std::mem::zeroed() },
        guard: [CANARY; 64],
    };
    // SAFETY: `native` was initialized by the probe picture; `buf` holds a
    // full ABI-8 SEncParamExt followed by a 64-byte canary.
    let rc = unsafe {
        native
            .raw_api()
            .get_option(OPTION_SVC_ENCODE_PARAM_EXT, (&raw mut buf).cast())
    };
    if rc != 0
        || buf.guard.iter().any(|&b| b != CANARY)
        || buf.params.pic_width != width as c_int
        || buf.params.pic_height != height as c_int
        || buf.params.spatial_layer_num != 1
        || buf.params.multiple_thread_idc != 1
        || buf.params.spatial_layers[0].video_width != width as c_int
        || buf.params.spatial_layers[0].video_height != height as c_int
        || buf.params.spatial_layers[0].slice_argument.slice_mode != SM_SINGLE_SLICE
    {
        return SliceThreadOutcome::Unchanged;
    }
    buf.params.multiple_thread_idc = threads;
    buf.params.use_load_balancing = 0;
    buf.params.spatial_layers[0].slice_argument.slice_mode = SM_FIXEDSLCNUM_SLICE;
    buf.params.spatial_layers[0].slice_argument.slice_num = c_uint::from(threads);
    buf.params.spatial_layers[0]
        .slice_argument
        .slice_size_constraint = 0;
    // SAFETY: `buf.params` is the validated ABI-8 SEncParamExt read above with
    // only thread count and fixed-slice fields changed.
    let rc = unsafe {
        native
            .raw_api()
            .set_option(OPTION_SVC_ENCODE_PARAM_EXT, (&raw mut buf.params).cast())
    };
    if rc == 0 {
        SliceThreadOutcome::Enabled
    } else {
        // WelsEncoderParamAdjust may uninitialize the context before failing.
        SliceThreadOutcome::NeedsReopen(rc)
    }
}

fn check_profile(profile: H264Profile, parameters: &ParameterSets) -> Result<()> {
    if profile == H264Profile::ConstrainedBaseline
        && !parameters
            .sps
            .iter()
            .all(|sps| sps.get(1) == Some(&66) && sps.get(2).is_some_and(|f| f & 0x40 != 0))
    {
        bail!(
            "video.profile: OpenH264 did not make Constrained Baseline (profile 66 with constraint_set1)"
        );
    }
    Ok(())
}

impl Encoder {
    pub fn new(spec: &LiveVideoSpec) -> Result<Self> {
        let mut encoder = Self::configured(spec, None)?;
        if spec.constant_bitrate {
            // OpenH264's rate control then pads with filler data up to the
            // target when pictures come out smaller: that holds the rate.
            encoder.option(OPTION_PADDING, &mut 1i32)?;
        }
        Ok(encoder)
    }

    /// Set one of OpenH264's options on the initialized encoder.
    fn option<T>(&mut self, id: std::os::raw::c_int, value: &mut T) -> Result<()> {
        // SAFETY: the encoder was initialized by the probe picture in
        // `configured`; each id is given the type codec_app_def.h names
        // for it (int, float or SBitrateInfo), alive for the call.
        let result = unsafe {
            self.native
                .raw_api()
                .set_option(id, std::ptr::from_mut(value).cast())
        };
        if result != 0 {
            bail!("video: OpenH264 refused option {id} (error {result})");
        }
        Ok(())
    }

    fn set_bitrate_option(&mut self, option: c_int, layer: c_int, kbps: u32) -> Result<()> {
        let bps = kbps
            .checked_mul(1000)
            .and_then(|v| i32::try_from(v).ok())
            .context("video.bitrate_kbps: too large")?;
        self.option(
            option,
            &mut BitrateInfo {
                layer,
                bitrate: bps,
            },
        )
    }

    fn set_max_bitrate(&mut self, kbps: u32) -> Result<()> {
        // OpenH264 updates sSpatialLayers[0].iMaxSpatialBitrate only for
        // SPATIAL_LAYER_0, and iMaxBitrate only for SPATIAL_LAYER_ALL.
        self.set_bitrate_option(OPTION_MAX_BITRATE, SPATIAL_LAYER_0, kbps)?;
        self.set_bitrate_option(OPTION_MAX_BITRATE, SPATIAL_LAYER_ALL, kbps)
    }

    pub(crate) fn recording(width: u32, height: u32, fps: u32, quality: u8) -> Result<Self> {
        if !(1..=100).contains(&quality) {
            bail!("video.encoder.quality: valid range is 1..=100");
        }
        // OpenH264 quality mode with a fixed quantizer range, not a guessed
        // recording bitrate. The generous rate ceiling cannot enable skips.
        // This is a software-specific ladder, not VideoToolbox quality parity.
        let qp = 38 - (u32::from(quality) * 22 / 100) as u8;
        Self::configured(
            &LiveVideoSpec {
                profile: H264Profile::High,
                width,
                height,
                fps,
                bitrate_kbps: 100_000,
                constant_bitrate: false,
                keyframe_interval: fps.saturating_mul(2),
                low_latency: true,
            },
            Some(qp),
        )
    }

    fn configured(spec: &LiveVideoSpec, qp: Option<u8>) -> Result<Self> {
        if spec.width < 16
            || spec.height < 16
            || !spec.width.is_multiple_of(2)
            || !spec.height.is_multiple_of(2)
            || spec.width.max(spec.height) > 3840
            || spec.width.min(spec.height) > 2160
        {
            bail!(
                "video.width/height: OpenH264 requires even dimensions from 16 up to 3840x2160 (or portrait)"
            );
        }
        if !(1..=60).contains(&spec.fps) {
            bail!("video.fps: Linux software H.264 supports 1..=60");
        }
        if !(1..=MAX_KBPS).contains(&spec.bitrate_kbps) || spec.keyframe_interval == 0 {
            bail!(
                "video: bitrate_kbps must be 1..={MAX_KBPS} and keyframe_interval must be positive"
            );
        }
        let make_config = || {
            let mut config = EncoderConfig::new()
                .bitrate(BitRate::from_bps(spec.bitrate_kbps * 1000))
                .max_frame_rate(FrameRate::from_hz(spec.fps as f32))
                .intra_frame_period(IntraFramePeriod::from_num_frames(spec.keyframe_interval))
                // OpenH264's Baseline is CAVLC with constraint_set0/1 set
                // (au_set.cpp): Constrained Baseline.
                .profile(match spec.profile {
                    H264Profile::High => Profile::High,
                    H264Profile::ConstrainedBaseline => Profile::Baseline,
                })
                .vui(VuiConfig::bt709())
                .skip_frames(false)
                // Initialize single-threaded because openh264 0.9.9 pins
                // SM_SINGLE_SLICE; HD+ encoders switch to SM_FIXEDSLCNUM_SLICE
                // below with a bounded thread share.
                .num_threads(1)
                .rate_control_mode(RateControlMode::Bitrate);
            if let Some(qp) = qp {
                config = config
                    .rate_control_mode(RateControlMode::Quality)
                    .qp(QpRange::new(qp, qp))
                    .adaptive_quantization(false);
            }
            config
        };
        let (thread_slot, threads) = ThreadSlot::acquire(spec.width, spec.height);
        // Cisco's library, as installed: the reason and the fix if not.
        let mut native =
            openh264::encoder::Encoder::with_api_config(isocast_openh264::api()?, make_config())?;
        let pixels = I420::new(spec.width as usize, spec.height as usize);
        // OpenH264 initializes lazily. Probe a black picture now, before the
        // output path is reserved, so invalid native settings fail at creation
        // and audio never waits for a video description. Discard this picture;
        // the first caller picture is forced to IDR and has its caller's PTS.
        let mut probe = packet(&native.encode(&pixels)?, Time::from_nanos(0))?;
        if threads > 1 {
            static WARN_ONCE: Once = Once::new();
            match enable_slice_threads(&mut native, spec.width, spec.height, threads) {
                SliceThreadOutcome::Enabled => {
                    native.force_intra_frame();
                    probe = packet(&native.encode(&pixels)?, Time::from_nanos(0))?;
                }
                SliceThreadOutcome::Unchanged => {
                    WARN_ONCE.call_once(|| {
                        isocast_diagnostics::output::deferred(
                            "info",
                            module_path!(),
                            "OpenH264 stayed single-threaded (SEncParamExt check did not match)"
                                .into(),
                        );
                    });
                }
                SliceThreadOutcome::NeedsReopen(rc) => {
                    WARN_ONCE.call_once(|| {
                        isocast_diagnostics::output::deferred(
                            "info",
                            module_path!(),
                            format!(
                                "OpenH264 refused {threads}-slice threading (error {rc}); staying single-threaded"
                            ),
                        );
                    });
                    native = openh264::encoder::Encoder::with_api_config(
                        isocast_openh264::api()?,
                        make_config(),
                    )?;
                    probe = packet(&native.encode(&pixels)?, Time::from_nanos(0))?;
                }
            }
        }
        let parameters = probe
            .parameter_sets
            .context("OpenH264 did not provide SPS/PPS at initialization")?;
        check_profile(spec.profile, &parameters)?;
        avcc(&parameters)?;
        Ok(Self {
            native,
            _thread_slot: thread_slot,
            spec: *spec,
            input: EncoderInput::new(spec.width, spec.height),
            pixels,
            parameters,
            ready: None,
            last: None,
            dropped: 0,
            max_kbps: spec.bitrate_kbps,
            recording: qp.is_some(),
            rate_uncertain: false,
            pending_keyframe: false,
        })
    }

    pub(crate) fn decoder_config(&self) -> Result<Vec<u8>> {
        avcc(&self.parameters)
    }
}

impl VideoEncoder for Encoder {
    type Frame = Frame;

    fn encode(&mut self, frame: &Frame, pts: Time, keyframe: bool) -> Result<()> {
        if pts.as_nanos() < 0 || self.last.is_some_and(|last| pts <= last) {
            bail!("video.pts: timestamps must be nonnegative and strictly increasing");
        }
        self.pending_keyframe |= keyframe;
        if self.ready.is_some()
            || !self.input.convert(frame, pts, |bgra, stride| {
                self.pixels.read_bgra(bgra, stride)
            })?
        {
            self.dropped += 1;
            return Ok(());
        }
        if self.pending_keyframe || self.last.is_none() {
            self.native.force_intra_frame();
        }
        let stream = self.native.encode_at(
            &self.pixels,
            openh264::Timestamp::from_millis(pts.as_nanos() as u64 / 1_000_000),
        )?;
        self.last = Some(pts);
        if stream.frame_type() == FrameType::Skip {
            self.dropped += 1;
            return Ok(());
        }
        let mut encoded = packet(&stream, pts)?;
        if let Some(parameters) = &encoded.parameter_sets {
            if *parameters != self.parameters {
                if self.recording {
                    bail!("video: OpenH264 changed SPS/PPS; a new encoder/file is required");
                }
                avcc(parameters)?;
                check_profile(self.spec.profile, parameters)?;
                self.parameters = parameters.clone();
            }
        } else if encoded.keyframe {
            encoded.parameter_sets = Some(self.parameters.clone());
        }
        if encoded.keyframe {
            self.pending_keyframe = false;
        }
        self.ready = Some(encoded);
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<EncodedVideo>> {
        Ok(self.ready.take())
    }

    fn receive_timeout(&mut self, _timeout: Duration) -> Result<Option<EncodedVideo>> {
        // Encoding completes synchronously; there is no worker to wait for.
        self.receive()
    }

    fn dropped(&self) -> u64 {
        self.dropped
    }

    fn rate_uncertain(&self) -> bool {
        self.rate_uncertain
    }

    fn set_rate(&mut self, fps: u32, bitrate_kbps: u32) -> Result<()> {
        if self.recording {
            bail!("video.rate: cannot change a fixed-quality recording encoder");
        }
        if !(1..=60).contains(&fps) || !(1..=MAX_KBPS).contains(&bitrate_kbps) {
            bail!("video.rate: fps must be 1..=60 and bitrate_kbps 1..={MAX_KBPS}");
        }
        let (old_fps, old_kbps, old_max) = (self.spec.fps, self.spec.bitrate_kbps, self.max_kbps);
        if fps == old_fps && bitrate_kbps == old_kbps && !self.rate_uncertain {
            return Ok(());
        }
        // In place, through OpenH264's options: no new session, no IDR.
        let mut fps_changed = false;
        if fps != old_fps || self.rate_uncertain {
            self.option(OPTION_FRAME_RATE, &mut (fps as f32))?;
            fps_changed = true;
        }
        let new_max = old_max.max(bitrate_kbps);
        let mut max_changed = false;
        if bitrate_kbps != old_kbps || self.rate_uncertain {
            let apply = (|| -> Result<()> {
                if bitrate_kbps > old_max || self.rate_uncertain {
                    max_changed = true;
                    self.set_max_bitrate(new_max)?;
                }
                self.set_bitrate_option(OPTION_BITRATE, SPATIAL_LAYER_ALL, bitrate_kbps)
            })();
            if let Err(error) = apply {
                let mut rolled_back = !self.rate_uncertain;
                if max_changed && self.set_max_bitrate(old_max).is_err() {
                    rolled_back = false;
                }
                if fps_changed
                    && self
                        .option(OPTION_FRAME_RATE, &mut (old_fps as f32))
                        .is_err()
                {
                    rolled_back = false;
                }
                if !rolled_back {
                    self.rate_uncertain = true;
                }
                return Err(error);
            }
        }
        self.spec.fps = fps;
        self.spec.bitrate_kbps = bitrate_kbps;
        self.max_kbps = new_max;
        self.rate_uncertain = false;
        Ok(())
    }
}

fn packet(stream: &openh264::encoder::EncodedBitStream<'_>, pts: Time) -> Result<EncodedVideo> {
    let mut capacity = 0usize;
    for index in 0..stream.num_layers() {
        if let Some(layer) = stream.layer(index) {
            for nal in 0..layer.nal_count() {
                if let Some(bytes) = layer.nal_unit(nal) {
                    // A 3-byte start code becomes a 4-byte AVCC length prefix.
                    capacity = capacity.saturating_add(bytes.len().saturating_add(1));
                }
            }
        }
    }
    let mut data = Vec::with_capacity(capacity);
    let mut parameters = ParameterSets::default();
    let mut picture = false;
    let mut keyframe = false;
    for index in 0..stream.num_layers() {
        let layer = stream
            .layer(index)
            .context("OpenH264 returned a missing layer")?;
        for index in 0..layer.nal_count() {
            let bytes = layer
                .nal_unit(index)
                .context("OpenH264 returned a missing NAL")?;
            let nal = bytes
                .strip_prefix(&[0, 0, 0, 1])
                .or_else(|| bytes.strip_prefix(&[0, 0, 1]))
                .context("OpenH264 returned a NAL without a start code")?;
            let kind = nal.first().context("OpenH264 returned an empty NAL")? & 31;
            match kind {
                7 => parameters.sps.push(nal.to_vec()),
                8 => parameters.pps.push(nal.to_vec()),
                _ => {
                    picture |= matches!(kind, 1..=5);
                    keyframe |= kind == 5;
                    data.extend_from_slice(&u32::try_from(nal.len())?.to_be_bytes());
                    data.extend_from_slice(nal);
                }
            }
        }
    }
    if !picture {
        bail!("OpenH264 returned no coded picture");
    }
    Ok(EncodedVideo {
        data,
        pts,
        dts: pts,
        keyframe,
        parameter_sets: (!parameters.sps.is_empty() || !parameters.pps.is_empty())
            .then_some(parameters),
    })
}

pub(crate) fn avcc(parameters: &ParameterSets) -> Result<Vec<u8>> {
    let sps = parameters.sps.first().context("video: missing SPS")?;
    if sps.len() < 4
        || parameters.sps.len() > 31
        || parameters.pps.is_empty()
        || parameters.pps.len() > 255
    {
        bail!("video: invalid SPS/PPS configuration");
    }
    let mut config = vec![
        1,
        sps[1],
        sps[2],
        sps[3],
        0xff,
        0xe0 | parameters.sps.len() as u8,
    ];
    for nal in &parameters.sps {
        config.extend_from_slice(&u16::try_from(nal.len())?.to_be_bytes());
        config.extend_from_slice(nal);
    }
    config.push(parameters.pps.len() as u8);
    for nal in &parameters.pps {
        config.extend_from_slice(&u16::try_from(nal.len())?.to_be_bytes());
        config.extend_from_slice(nal);
    }
    // High-profile extension: 4:2:0, 8-bit luma/chroma, no SPS extensions.
    if matches!(sps[1], 100 | 110 | 122 | 144) {
        config.extend_from_slice(&[0xfd, 0xf8, 0xf8, 0]);
    }
    Ok(config)
}

pub(crate) struct I420 {
    width: usize,
    height: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl I420 {
    pub(crate) fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            y: vec![16; width * height],
            u: vec![128; width * height / 4],
            v: vec![128; width * height / 4],
        }
    }

    pub(crate) fn read_bgra(&mut self, bgra: &[u8], stride: usize) -> Result<()> {
        let row_bytes = self.width * 4;
        if !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
            || stride < row_bytes
            || stride.checked_mul(self.height) != Some(bgra.len())
        {
            bail!("video.frame: invalid BGRA stride or length");
        }
        // Limited-range Rec.709 (Y in [16, 235], Cb/Cr in [16, 240]); sum each
        // 2x2 chroma footprint before rounding. Fixed-size row-pair chunks drop
        // per-pixel bounds checks so LLVM can auto-vectorize cleanly.
        if self.width == 0 || self.height == 0 {
            return Ok(());
        }
        let half_w = self.width / 2;
        for (((rows, ys), u_row), v_row) in bgra
            .chunks_exact(2 * stride)
            .zip(self.y.chunks_exact_mut(2 * self.width))
            .zip(self.u.chunks_exact_mut(half_w))
            .zip(self.v.chunks_exact_mut(half_w))
        {
            let (a, b) = rows.split_at(stride);
            let (ya, yb) = ys.split_at_mut(self.width);
            for (((((a, b), ya), yb), u), v) in a[..row_bytes]
                .as_chunks::<8>()
                .0
                .iter()
                .zip(b[..row_bytes].as_chunks::<8>().0)
                .zip(ya.as_chunks_mut::<2>().0)
                .zip(yb.as_chunks_mut::<2>().0)
                .zip(u_row.iter_mut())
                .zip(v_row.iter_mut())
            {
                let luma = |p: &[u8; 8], i: usize| {
                    let (pb, pg, pr) = (u16::from(p[i]), u16::from(p[i + 1]), u16::from(p[i + 2]));
                    (16 + ((47 * pr + 157 * pg + 16 * pb + 128) >> 8)).clamp(16, 235) as u8
                };
                *ya = [luma(a, 0), luma(a, 4)];
                *yb = [luma(b, 0), luma(b, 4)];
                let sum = |i: usize| {
                    i32::from(a[i]) + i32::from(a[i + 4]) + i32::from(b[i]) + i32::from(b[i + 4])
                };
                let (sb, sg, sr) = (sum(0), sum(1), sum(2));
                *u = (128 + ((112 * sb - 86 * sg - 26 * sr + 512) >> 10)).clamp(16, 240) as u8;
                *v = (128 + ((112 * sr - 102 * sg - 10 * sb + 512) >> 10)).clamp(16, 240) as u8;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn write_nv12(&self, output: &mut Vec<u8>) {
        output.resize(self.y.len() + self.u.len() * 2, 0);
        output[..self.y.len()].copy_from_slice(&self.y);
        for (uv, (&u, &v)) in output[self.y.len()..]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(self.u.iter().zip(&self.v))
        {
            uv.copy_from_slice(&[u, v]);
        }
    }
}

impl YUVSource for I420 {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }
    fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }
    fn y(&self) -> &[u8] {
        &self.y
    }
    fn u(&self) -> &[u8] {
        &self.u
    }
    fn v(&self) -> &[u8] {
        &self.v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_engine::FramePool as _;

    #[test]
    fn recording_scales_benchmark_frames_before_rec709_conversion() {
        // The same 3/4 scale as 1440p -> 1080p, with padded GPU readback.
        let mut pool = crate::frames::FramePool::new(128, 72).unwrap();
        let frame = pool
            .draw(&mut |pixels, stride| {
                for (y, row) in pixels.chunks_exact_mut(stride).enumerate() {
                    let row = row.as_chunks_mut::<4>().0;
                    row.fill([255, 0, 0, 255]);
                    if y < 24 {
                        row[..32].fill([0, 0, 255, 255]);
                    }
                }
            })
            .unwrap()
            .unwrap();
        let mut encoder = Encoder::recording(96, 54, 60, 80).unwrap();
        let pts = Time::from_nanos(0);
        encoder.encode(&frame, pts, false).unwrap();
        let packet = encoder.receive().unwrap().unwrap();
        assert!(packet.keyframe);
        assert_eq!(packet.pts, pts);
        let pixels = &encoder.pixels;
        let yuv = |x: usize, y: usize| {
            let uv = (y / 2) * 48 + x / 2;
            [pixels.y[y * 96 + x], pixels.u[uv], pixels.v[uv]]
        };
        // The red 32x24 corner must end at 24x18, with blue beyond it.
        assert_eq!(yuv(22, 16), [63, 102, 240]);
        for (x, y) in [(24, 16), (22, 18), (94, 52)] {
            assert_eq!(yuv(x, y), [32, 240, 118]);
        }
    }

    #[test]
    fn bounded_admission_keeps_pts_and_first_idr_decodes() {
        let mut pool = crate::frames::FramePool::new(32, 32).unwrap();
        let frame = pool
            .draw(&mut |pixels, _| pixels.fill(255))
            .unwrap()
            .unwrap();
        let spec = LiveVideoSpec {
            profile: H264Profile::High,
            width: 32,
            height: 32,
            fps: 30,
            bitrate_kbps: 1000,
            constant_bitrate: false,
            keyframe_interval: 60,
            low_latency: true,
        };
        let mut encoder = Encoder::new(&spec).unwrap();
        let first = Time::from_nanos(1_000_000_000);
        encoder.encode(&frame, first, false).unwrap();
        encoder
            .encode(&frame, first.add_ticks(1, 30), false)
            .unwrap();
        assert_eq!(encoder.dropped(), 1);
        let packet = encoder.receive().unwrap().unwrap();
        assert!(packet.keyframe);
        assert_eq!((packet.pts, packet.dts), (first, first));
        let mut annex_b = Vec::new();
        let parameters = packet.parameter_sets.unwrap();
        for nal in parameters.sps.iter().chain(&parameters.pps) {
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(nal);
        }
        let mut data = packet.data.as_slice();
        while !data.is_empty() {
            let size = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(&data[4..4 + size]);
            data = &data[4 + size..];
        }
        let mut decoder = openh264::decoder::Decoder::with_api_config(
            isocast_openh264::api().unwrap(),
            openh264::decoder::DecoderConfig::new(),
        )
        .unwrap();
        let decoded = decoder.decode(&annex_b).unwrap().unwrap();
        assert_eq!(decoded.dimensions(), (32, 32));
        assert!(decoded.y().iter().all(|value| (230..=240).contains(value)));
        assert!(encoder.receive().unwrap().is_none());
        // A new rate in place: no keyframe of its own.
        encoder.set_rate(15, 500).unwrap();
        assert!(encoder.set_rate(0, 500).is_err());
        // Back up to and above the initial rate (within MAX_KBPS).
        encoder.set_rate(15, 1000).unwrap();
        encoder.set_rate(15, 1500).unwrap();
        assert!(!encoder.rate_uncertain());
        assert!(encoder.set_rate(15, MAX_KBPS + 1).is_err());
        encoder.set_rate(15, 500).unwrap();
        encoder
            .encode(&frame, first.add_ticks(2, 30), false)
            .unwrap();
        // A keyframe request on a dropped frame latches to the next accepted one.
        encoder
            .encode(&frame, first.add_ticks(3, 30), true)
            .unwrap();
        assert_eq!(encoder.dropped(), 2);
        assert!(!encoder.receive().unwrap().unwrap().keyframe);
        encoder
            .encode(&frame, first.add_ticks(4, 30), false)
            .unwrap();
        assert!(encoder.receive().unwrap().unwrap().keyframe);
        encoder
            .encode(&frame, first.add_ticks(5, 30), false)
            .unwrap();
        assert!(!encoder.receive().unwrap().unwrap().keyframe);
        encoder
            .encode(&frame, first.add_ticks(6, 30), true)
            .unwrap();
        assert!(encoder.receive().unwrap().unwrap().keyframe);
    }

    #[test]
    fn thread_budget_and_hd_encode_decode() {
        assert_eq!(choose_threads(640, 360, 16, 1), 1);
        assert_eq!(choose_threads(1280, 720, 2, 1), 1);
        assert_eq!(choose_threads(1280, 720, 4, 1), 2);
        assert_eq!(choose_threads(1280, 720, 4, 2), 1);
        assert_eq!(choose_threads(1920, 1080, 8, 1), 4);
        assert_eq!(choose_threads(1920, 1080, 8, 2), 2);
        assert_eq!(choose_threads(1920, 1080, 32, 1), 4);
        assert_eq!(size_of::<SliceArgument>(), 152);
        assert_eq!(size_of::<SpatialLayerConfig>(), 200);
        assert_eq!(size_of::<EncParamExt>(), 924);

        let mut pool = crate::frames::FramePool::new(1280, 720).unwrap();
        let frame = pool
            .draw(&mut |pixels, _| pixels.fill(180))
            .unwrap()
            .unwrap();
        let mut encoder = Encoder::recording(1280, 720, 30, 80).unwrap();
        assert!(encoder.set_rate(30, 2000).is_err());
        encoder.encode(&frame, Time::from_nanos(0), false).unwrap();
        let pkt = encoder.receive().unwrap().unwrap();
        assert!(pkt.keyframe);
        let mut annex_b = Vec::new();
        let params = pkt.parameter_sets.unwrap();
        for nal in params.sps.iter().chain(&params.pps) {
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(nal);
        }
        let mut data = pkt.data.as_slice();
        while !data.is_empty() {
            let size = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(&data[4..4 + size]);
            data = &data[4 + size..];
        }
        let mut decoder = openh264::decoder::Decoder::with_api_config(
            isocast_openh264::api().unwrap(),
            openh264::decoder::DecoderConfig::new(),
        )
        .unwrap();
        let decoded = decoder.decode(&annex_b).unwrap().unwrap();
        assert_eq!(decoded.dimensions(), (1280, 720));
    }

    #[test]
    fn constrained_baseline_says_so_in_its_sps_and_decodes() {
        let mut pool = crate::frames::FramePool::new(64, 64).unwrap();
        let frame = pool
            .draw(&mut |pixels, _| pixels.fill(255))
            .unwrap()
            .unwrap();
        let spec = |profile| LiveVideoSpec {
            profile,
            width: 64,
            height: 64,
            fps: 30,
            bitrate_kbps: 1000,
            constant_bitrate: false,
            keyframe_interval: 60,
            low_latency: true,
        };
        let mut encoder = Encoder::new(&spec(H264Profile::ConstrainedBaseline)).unwrap();
        encoder
            .encode(&frame, Time::from_nanos(1_000_000_000), false)
            .unwrap();
        let packet = encoder.receive().unwrap().unwrap();
        let parameters = packet.parameter_sets.unwrap();
        // profile_idc 66 with constraint_set0 and constraint_set1: 42 c0.
        assert_eq!(parameters.sps[0][1], 66);
        assert_eq!(parameters.sps[0][2] & 0xc0, 0xc0);
        // CAVLC: pps_id 0 and sps_id 0 ("1", "1"), then entropy_coding_mode_flag 0.
        assert_eq!(parameters.pps[0][1] & 0b1110_0000, 0b1100_0000);
        let config = encoder.decoder_config().unwrap();
        assert_eq!(config[1], 66);
        assert_eq!(config[2] & 0x40, 0x40);
        let mut annex_b = Vec::new();
        for nal in parameters.sps.iter().chain(&parameters.pps) {
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(nal);
        }
        let mut data = packet.data.as_slice();
        while !data.is_empty() {
            let size = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(&data[4..4 + size]);
            data = &data[4 + size..];
        }
        let mut decoder = openh264::decoder::Decoder::with_api_config(
            isocast_openh264::api().unwrap(),
            openh264::decoder::DecoderConfig::new(),
        )
        .unwrap();
        let decoded = decoder.decode(&annex_b).unwrap().unwrap();
        assert_eq!(decoded.dimensions(), (64, 64));
        // The default is still High, as before.
        let high = Encoder::new(&spec(H264Profile::High)).unwrap();
        assert_eq!(high.parameters.sps[0][1], 100);
    }

    /// kb/s of a still picture over seconds 1 to 3 at 30 fps, with the rate
    /// changed to `then_kbps` after second 3 (measured over 4 to 6).
    fn still_kbps(constant_bitrate: bool, then_kbps: u32) -> (f64, f64) {
        let mut pool = crate::frames::FramePool::new(320, 240).unwrap();
        let frame = pool
            .draw(&mut |pixels, _| pixels.fill(128))
            .unwrap()
            .unwrap();
        let mut encoder = Encoder::new(&LiveVideoSpec {
            profile: H264Profile::High,
            width: 320,
            height: 240,
            fps: 30,
            bitrate_kbps: 1000,
            constant_bitrate,
            keyframe_interval: 60,
            low_latency: false,
        })
        .unwrap();
        let mut bytes = [0usize; 6];
        for n in 0..180u32 {
            if n == 90 {
                encoder.set_rate(30, then_kbps).unwrap();
            }
            let pts = Time::from_nanos(1_000_000_000).add_ticks(u64::from(n), 30);
            encoder.encode(&frame, pts, n % 60 == 0).unwrap();
            bytes[(n / 30) as usize] += encoder.receive().unwrap().unwrap().data.len();
        }
        let kbps = |range: std::ops::Range<usize>| {
            bytes[range.clone()].iter().sum::<usize>() as f64 * 8.0 / range.len() as f64 / 1000.0
        };
        (kbps(1..3), kbps(4..6))
    }

    #[test]
    fn constant_bitrate_pads_still_pictures_and_follows_a_new_rate() {
        let (cbr, lowered) = still_kbps(true, 500);
        assert!((800.0..=1100.0).contains(&cbr), "{cbr:.0} kb/s for 1000");
        assert!(
            (400.0..=560.0).contains(&lowered),
            "{lowered:.0} kb/s for 500"
        );
        // On average, a still picture costs almost nothing.
        let (average, _) = still_kbps(false, 1000);
        assert!(average < 300.0, "{average:.0} kb/s without padding");
    }

    #[test]
    fn rec709_black_white_and_neutral_chroma() {
        let mut pixels = I420::new(2, 2);
        pixels.read_bgra(&[0; 16], 8).unwrap();
        assert_eq!(pixels.y, [16; 4]);
        assert_eq!(pixels.u, [128]);
        assert_eq!(pixels.v, [128]);
        pixels.read_bgra(&[255; 16], 8).unwrap();
        assert_eq!(pixels.y, [235; 4]);
        assert_eq!(pixels.u, [128]);
        assert_eq!(pixels.v, [128]);
        // Blue and yellow hit the exact limited-range Cb bounds [16, 240].
        pixels.read_bgra(&[255, 0, 0, 255].repeat(4), 8).unwrap();
        assert_eq!((pixels.u[0], pixels.v[0]), (240, 118));
        pixels.read_bgra(&[0, 255, 255, 255].repeat(4), 8).unwrap();
        assert_eq!(pixels.u[0], 16);
        assert!(pixels.read_bgra(&[0; 15], 8).is_err());
        assert!(pixels.read_bgra(&[0; 14], 7).is_err());
    }
}
