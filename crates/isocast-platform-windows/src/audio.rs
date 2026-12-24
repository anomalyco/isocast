//! Event-driven shared WASAPI capture. COM objects and packet leases stay on
//! one worker; only copied samples and endpoint metadata leave its apartment.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, anyhow, bail};
use isocast_engine::{AudioSink, SAMPLE_RATE, Time};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{
    E_INVALIDARG, ERROR_NOT_FOUND, HANDLE, PROPERTYKEY, WAIT_FAILED, WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AudioSessionDisconnectReason, AudioSessionState, DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow,
    ERole, IAudioCaptureClient, IAudioClient, IAudioSessionControl, IAudioSessionEvents,
    IAudioSessionEvents_Impl, IMMDevice, IMMDeviceEnumerator, IMMEndpoint, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    WAVEFORMATEXTENSIBLE_0, eCapture, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::Win32::System::Threading::{INFINITE, WaitForMultipleObjects, WaitForSingleObject};
use windows::core::{BOOL, BSTR, GUID, HRESULT, Interface, PCWSTR, PWSTR, implement};

use crate::native::{Apartment, Event};

mod application;
mod process_clock;
mod rate;
pub(crate) use application::probe_system_audio;
pub use application::{
    capture_application_audio, probe_application_audio, process_audio_helper_main,
};

const MAX_FRAMES: u32 = 48_000;
const MAX_CHANNELS: u32 = 32;
// One millisecond of timestamp phase uncertainty is not lost PCM.
const MAX_PHASE_ERROR: u32 = SAMPLE_RATE / 1000;
// Some USB microphone clocks advance in ~1 ms phase steps even with
// contiguous positions. Slew through that quantization, not across PCM loss.
const MIC_PHASE_ERROR: u32 = 2 * MAX_PHASE_ERROR;
// Extrapolate transient invalid/non-advancing QPC timestamps up to 1 s before
// failing closed so a single glitch does not permanently end an ISO track.
const MAX_BAD_TIMESTAMP_FRAMES: u64 = SAMPLE_RATE as u64;
const QPC_TICKS_PER_SEC: i128 = 10_000_000;
const NON_FINITE_WARN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Active endpoint metadata. Channels and rate describe the native mix, not
/// the selected channels delivered by a capture (always 48 kHz).
#[derive(Clone, Debug)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub input: bool,
    pub default: bool,
    pub channels: u32,
    pub sample_rate: u32,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct AudioCaptureStats {
    /// Acquired packets, including any rejected before delivery.
    pub packets: u64,
    /// Rate-corrected output frames passed to callbacks that returned normally.
    pub delivered_frames: u64,
    /// Acquired silent frames, including any rejected before delivery.
    pub silent_frames: u64,
    /// Includes a first-packet flag; not itself a missing-frame estimate.
    pub discontinuities: u64,
    /// Missing 48 kHz frames (exact at native 48 kHz; QPC-estimated on
    /// resampled discontinuities and process loopback); never synthesized as
    /// silence.
    pub gap_frames: u64,
    /// Invalid or uncertain packet timestamps, including recovered transients,
    /// resampled discontinuities, and any fatal >1 s outage. Zero gap_frames
    /// does NOT imply no loss when this counter is nonzero.
    pub timestamp_errors: u64,
    /// Selected float32 samples that were NaN or infinite and replaced with
    /// silence before rate conversion.
    pub non_finite_samples: u64,
    /// Native 48 kHz microphone packets whose QPC phase spike exceeded 2 ms and was
    /// filtered using continuous device positions. Not missing PCM frames.
    pub qpc_corrections: u64,
    /// Frames of tolerated process-loopback QPC overlap, not discarded PCM.
    pub qpc_overlap_frames: u64,
    /// Endpoint rate-follower re-anchors after its initial packet.
    pub rate_resets: u64,
    /// Packets reaching the endpoint rate correction's +/-1000 ppm bound.
    pub rate_clamped: u64,
    /// Maximum endpoint clock phase error observed on contiguous packets,
    /// excluding explicit discontinuities and single-packet timestamp jumps.
    pub rate_error_nanos: u64,
    /// Seamless process-loopback session handoffs before the OS 200 ms ring wraps.
    pub splices: u64,
    /// Process-loopback session handoffs or clock degradations where exact single-clock
    /// sample alignment was unavailable and a fallback was counted instead of guessing.
    pub splice_fallbacks: u64,
    /// Standby process-loopback open, pipe or buffer-overflow failures retried before wrap.
    pub standby_failures: u64,
    /// Passive render-endpoint clock resolution, open or poll failures.
    pub clock_failures: u64,
}

/// Manual-reset kernel event backed by [`Event::manual_reset`] so one
/// `signal()` wakes every concurrent and subsequent waiter without losing a
/// stop notification. Kept as a distinct wrapper so `is_signaled` cannot be
/// called on an auto-reset [`Event`] (where a zero-timeout wait consumes the
/// signal) and `audio` submodules keep their existing type.
pub(super) struct ManualResetEvent(Event);

impl ManualResetEvent {
    pub(super) fn new() -> Result<Self> {
        Event::manual_reset().map(Self)
    }

    pub(super) fn handle(&self) -> HANDLE {
        self.0.handle()
    }

    pub(super) fn signal(&self) {
        self.0.signal();
    }

    pub(super) fn is_signaled(&self) -> bool {
        unsafe { WaitForSingleObject(self.0.handle(), 0) == WAIT_OBJECT_0 }
    }
}

pub(super) struct State {
    pub(super) stop: ManualResetEvent,
    pub(super) data: Event,
    pub(super) stopping: AtomicBool,
    invalidated: AtomicU32,
    packets: AtomicU64,
    delivered_frames: AtomicU64,
    silent_frames: AtomicU64,
    discontinuities: AtomicU64,
    gap_frames: AtomicU64,
    timestamp_errors: AtomicU64,
    non_finite_samples: AtomicU64,
    non_finite_warned_at: AtomicI64,
    qpc_corrections: AtomicU64,
    qpc_overlap_frames: AtomicU64,
    rate_resets: AtomicU64,
    rate_clamped: AtomicU64,
    rate_error_nanos: AtomicU64,
    splices: AtomicU64,
    pub(super) splice_fallbacks: AtomicU64,
    pub(super) standby_failures: AtomicU64,
    pub(super) clock_failures: AtomicU64,
    pub(super) dual_output_warned: AtomicBool,
}

impl State {
    fn new() -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            stop: ManualResetEvent::new()?,
            data: Event::new()?,
            stopping: AtomicBool::new(false),
            invalidated: AtomicU32::new(0),
            packets: AtomicU64::new(0),
            delivered_frames: AtomicU64::new(0),
            silent_frames: AtomicU64::new(0),
            discontinuities: AtomicU64::new(0),
            gap_frames: AtomicU64::new(0),
            timestamp_errors: AtomicU64::new(0),
            non_finite_samples: AtomicU64::new(0),
            non_finite_warned_at: AtomicI64::new(i64::MIN),
            qpc_corrections: AtomicU64::new(0),
            qpc_overlap_frames: AtomicU64::new(0),
            rate_resets: AtomicU64::new(0),
            rate_clamped: AtomicU64::new(0),
            rate_error_nanos: AtomicU64::new(0),
            splices: AtomicU64::new(0),
            splice_fallbacks: AtomicU64::new(0),
            standby_failures: AtomicU64::new(0),
            clock_failures: AtomicU64::new(0),
            dual_output_warned: AtomicBool::new(false),
        }))
    }

    fn check_device(&self) -> Result<()> {
        match self.invalidated.load(Ordering::Acquire) {
            0 => Ok(()),
            1 => bail!("selected audio endpoint was removed or became inactive"),
            2 => bail!("default eConsole audio endpoint changed; reopen capture explicitly"),
            _ => bail!("audio capture session disconnected; reopen capture explicitly"),
        }
    }

    fn invalidate(&self, reason: u32) {
        let _ = self
            .invalidated
            .compare_exchange(0, reason, Ordering::AcqRel, Ordering::Acquire);
        self.data.signal();
    }

    fn record_non_finite(&self, count: u64) {
        if count == 0 {
            return;
        }
        let total = self
            .non_finite_samples
            .fetch_add(count, Ordering::Relaxed)
            .saturating_add(count);
        let now = crate::now();
        let prev = self.non_finite_warned_at.load(Ordering::Relaxed);
        if (prev == i64::MIN
            || now.saturating_since(Time::from_nanos(prev)) >= NON_FINITE_WARN_INTERVAL)
            && self
                .non_finite_warned_at
                .compare_exchange(prev, now.as_nanos(), Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            isocast_diagnostics::diagnostic!(
                "warn";
                "Windows audio capture: replaced {count} non-finite float32 sample(s) with silence ({total} total)"
            );
        }
    }
}

/// Drop signals and joins the worker, including native Stop. Drivers and user
/// callbacks can block; there is no hard wall-clock startup or stop deadline.
/// Dropping from its own callback requests stop instead of attempting a
/// self-join; the worker cleans up when that callback returns.
pub struct AudioCapture {
    state: Arc<State>,
    worker: Option<JoinHandle<()>>,
    device: AudioDevice,
}

impl AudioCapture {
    pub fn device(&self) -> &AudioDevice {
        &self.device
    }

    pub fn stats(&self) -> AudioCaptureStats {
        AudioCaptureStats {
            packets: self.state.packets.load(Ordering::Relaxed),
            delivered_frames: self.state.delivered_frames.load(Ordering::Relaxed),
            silent_frames: self.state.silent_frames.load(Ordering::Relaxed),
            discontinuities: self.state.discontinuities.load(Ordering::Relaxed),
            gap_frames: self.state.gap_frames.load(Ordering::Relaxed),
            timestamp_errors: self.state.timestamp_errors.load(Ordering::Relaxed),
            non_finite_samples: self.state.non_finite_samples.load(Ordering::Relaxed),
            qpc_corrections: self.state.qpc_corrections.load(Ordering::Relaxed),
            qpc_overlap_frames: self.state.qpc_overlap_frames.load(Ordering::Relaxed),
            rate_resets: self.state.rate_resets.load(Ordering::Relaxed),
            rate_clamped: self.state.rate_clamped.load(Ordering::Relaxed),
            rate_error_nanos: self.state.rate_error_nanos.load(Ordering::Relaxed),
            splices: self.state.splices.load(Ordering::Relaxed),
            splice_fallbacks: self.state.splice_fallbacks.load(Ordering::Relaxed),
            standby_failures: self.state.standby_failures.load(Ordering::Relaxed),
            clock_failures: self.state.clock_failures.load(Ordering::Relaxed),
        }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.state.stopping.store(true, Ordering::Release);
        self.state.stop.signal();
        if let Some(worker) = self.worker.take()
            && worker.thread().id() != thread::current().id()
        {
            let _ = worker.join();
            let stats = self.stats();
            isocast_diagnostics::diagnostic!("info";
                "Windows audio capture ended: device={}, native_rate={}, packets={}, delivered_frames={}, gap_frames={}, timestamp_errors={}, non_finite_samples={}, qpc_corrections={}, qpc_overlap_frames={}, rate_resets={}, rate_clamped={}, rate_error_nanos={}, splices={}, splice_fallbacks={}, standby_failures={}, clock_failures={}",
                self.device.name, self.device.sample_rate, stats.packets,
                stats.delivered_frames, stats.gap_frames, stats.timestamp_errors, stats.non_finite_samples, stats.qpc_corrections, stats.qpc_overlap_frames,
                stats.rate_resets, stats.rate_clamped, stats.rate_error_nanos, stats.splices, stats.splice_fallbacks, stats.standby_failures, stats.clock_failures
            );
        }
        // A callback may itself drop the handle. It cannot join itself; the
        // worker observes stopping before any further callback and returns.
    }
}

/// Enumerates active inputs and outputs on a private, joined COM thread. No
/// streams are initialized or started, and no Windows settings are changed.
/// Unreadable/unusable endpoints (or failed flows) are omitted with stderr
/// diagnostics. If the default marker cannot be read, it is left false with
/// a diagnostic; capture of a requested default still resolves it strictly.
pub fn audio_devices() -> Result<Vec<AudioDevice>> {
    thread::Builder::new()
        .name("Windows audio devices".into())
        .spawn(|| {
            let _apartment = Apartment::new().map_err(|error| format!("{error:#}"))?;
            let result = (|| -> Result<_> {
                let enumerator = enumerator()?;
                let mut devices = Vec::new();
                for flow in [eCapture, eRender] {
                    let identities = match endpoint_identities(&enumerator, flow, true) {
                        Ok(identities) => identities,
                        Err(error) => {
                            eprintln!("Windows audio devices: omitting flow {}: {error:#}", flow.0);
                            continue;
                        }
                    };
                    let default_seen = (flow == eCapture).then(default_mic_generation);
                    let default_result = default_id(&enumerator, flow);
                    if let (Some(seen), Ok(default_opt)) = (default_seen, &default_result) {
                        let current = default_opt.as_deref().and_then(|id| {
                            identities
                                .iter()
                                .find(|identity| identity.id == id)
                                .map(|identity| (identity.id.clone(), identity.name.clone()))
                        });
                        if default_opt.is_none() || current.is_some() {
                            set_default_microphone_if_unchanged(seen, current);
                        }
                    }
                    let default = match default_result {
                        Ok(id) => id,
                        Err(error) => {
                            eprintln!(
                                "Windows audio devices: cannot mark default for flow {}: {error:#}",
                                flow.0
                            );
                            None
                        }
                    };
                    for identity in identities {
                        let is_default = default.as_deref() == Some(identity.id.as_str());
                        match open_endpoint(identity, flow, is_default) {
                            Ok(endpoint) => devices.push(endpoint.device),
                            Err(error) => {
                                eprintln!("Windows audio devices: omitting endpoint: {error:#}")
                            }
                        }
                    }
                }
                Ok(devices)
            })();
            // Even native error-info interfaces are formatted/dropped here.
            result.map_err(|error| format!("Windows audio devices: {error:#}"))
        })?
        .join()
        .map_err(|_| anyhow!("Windows audio device enumeration panicked"))?
        .map_err(anyhow::Error::msg)
}

/// Resolve only the selected microphone and validate its channel selection.
/// Returns native mix metadata and the channel count capture would deliver.
/// No stream is initialized/started and no permission request is made. This
/// is not a permission grant or a guarantee that a later capture will start.
pub fn probe_microphone(device: &str, channels: Option<&[u32]>) -> Result<(AudioDevice, u32)> {
    validate_channel_count(channels)?;
    probe_audio(device, channels.map(<[u32]>::to_vec), eCapture)
}

/// Query the default eConsole render endpoint and its stereo loopback delivery.
/// Like `probe_microphone`, this reads metadata only, without starting audio.
pub fn probe_loopback() -> Result<(AudioDevice, u32)> {
    probe_audio("default", None, eRender)
}

fn probe_audio(
    query: &str,
    channels: Option<Vec<u32>>,
    flow: EDataFlow,
) -> Result<(AudioDevice, u32)> {
    let query = query.to_owned();
    thread::Builder::new()
        .name("Windows audio probe".into())
        .spawn(move || {
            let _apartment = Apartment::new().map_err(|error| format!("{error:#}"))?;
            let result = (|| -> Result<_> {
                let enumerator = enumerator()?;
                let endpoint = selected_endpoint(&enumerator, flow, &query)?;
                let (_, pick) = channel_selection(&endpoint.device, channels.as_deref())?;
                Ok((endpoint.device, pick.len() as u32))
            })();
            // Format/drop even native error-info interfaces before leaving
            // this apartment; only owned metadata or text crosses the thread.
            result.map_err(|error| format!("Windows audio probe: {error:#}"))
        })?
        .join()
        .map_err(|_| anyhow!("Windows audio probe panicked"))?
        .map_err(anyhow::Error::msg)
}

fn validate_channel_count(channels: Option<&[u32]>) -> Result<()> {
    if channels.is_some_and(|channels| channels.is_empty() || channels.len() > 2) {
        bail!("microphone.channels: select one or two distinct 1-based input channels");
    }
    Ok(())
}

/// Select one or two 1-based microphone channels, defaulting to the first two
/// (or its single mono channel). The returned count is the delivered count.
pub fn capture_microphone(
    device: &str,
    channels: Option<&[u32]>,
    sink: AudioSink,
    thread_start: fn(),
) -> Result<(AudioCapture, u32)> {
    validate_channel_count(channels)?;
    capture(
        device,
        channels.map(<[u32]>::to_vec),
        eCapture,
        sink,
        thread_start,
    )
}

/// Capture a render endpoint's mix as stereo, using WASAPI's channel matrix.
pub fn capture_loopback(
    device: &str,
    sink: AudioSink,
    thread_start: fn(),
) -> Result<(AudioCapture, u32)> {
    capture(device, None, eRender, sink, thread_start)
}

pub(crate) fn desktop_mode(
    exclude: &[String],
    monitoring: bool,
) -> isocast_engine::SystemAudioMode {
    if exclude.is_empty() && !monitoring {
        isocast_engine::SystemAudioMode {
            name: "endpoint-loopback",
            captures_monitor: true,
            warning: None,
        }
    } else {
        // Cache-only: callers such as engine housekeeping and source-definition
        // checks hold the engine state lock, so never spawn COM threads or scan
        // processes on a cache miss.
        let warning = process_clock::live_exclude_warning(exclude).flatten();
        isocast_engine::SystemAudioMode {
            name: "process-loopback-exclude",
            captures_monitor: false,
            warning,
        }
    }
}

pub fn capture_system_audio(
    exclude: &[String],
    sink: AudioSink,
    exclude_own: bool,
    thread_start: fn(),
) -> Result<(AudioCapture, u32)> {
    if exclude.is_empty() && !exclude_own {
        capture_loopback("default", sink, thread_start)
    } else {
        application::capture_desktop(exclude, sink, thread_start)
    }
}

fn capture(
    query: &str,
    channels: Option<Vec<u32>>,
    flow: EDataFlow,
    sink: AudioSink,
    thread_start: fn(),
) -> Result<(AudioCapture, u32)> {
    let state = State::new()?;
    let (started, ready) = mpsc::sync_channel(1);
    let query = query.to_owned();
    let worker = {
        let state = state.clone();
        thread::Builder::new()
            .name("Windows audio capture".into())
            .spawn(move || {
                let mut running = false;
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                        let _apartment = Apartment::new()?;
                        thread_start();
                        let enumerator = enumerator()?;
                        let endpoint = selected_endpoint(&enumerator, flow, &query)?;
                        let _notifications = Notifications::new(
                            enumerator,
                            &endpoint,
                            flow,
                            query.eq_ignore_ascii_case("default"),
                            state.clone(),
                        )?;
                        let capture = Session::new(&endpoint, channels.as_deref(), &state)?;
                        state.check_device()?;
                        unsafe { capture.client.Start() }.context("WASAPI Start")?;
                        if flow == eRender {
                            isocast_diagnostics::diagnostic!("info"; "Windows system audio opened: mode=endpoint-loopback");
                        }
                        if started
                            .send(Ok((endpoint.device.clone(), capture.pick.len() as u32)))
                            .is_err()
                        {
                            return Ok(());
                        }
                        running = true;
                        capture.run(&state, &sink, None)
                    }));
                let error = match result {
                    Ok(Ok(())) => return,
                    Ok(Err(error)) => format!("Windows audio capture: {error:#}"),
                    Err(_) => "Windows audio capture worker panicked".into(),
                };
                if !running {
                    let _ = started.send(Err(error));
                } else if !state.stopping.load(Ordering::Acquire) {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        (sink.stopped)(error)
                    }));
                }
            })?
    };
    match ready.recv() {
        Ok(Ok((device, channels))) => Ok((
            AudioCapture {
                state,
                worker: Some(worker),
                device,
            },
            channels,
        )),
        result => {
            state.stopping.store(true, Ordering::Release);
            state.stop.signal();
            let _ = worker.join();
            match result {
                Ok(Err(error)) => bail!("{error}"),
                _ => bail!("Windows audio capture worker exited before startup"),
            }
        }
    }
}

pub(super) struct ComAllocation<T>(pub(super) *mut T);

impl<T> Drop for ComAllocation<T> {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

pub(crate) fn enumerator() -> Result<IMMDeviceEnumerator> {
    Ok(unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }?)
}

pub(crate) fn device_id(device: &IMMDevice) -> Result<String> {
    let id = ComAllocation(unsafe { device.GetId() }?.0);
    if id.0.is_null() {
        bail!("audio endpoint returned a null id");
    }
    Ok(unsafe { PWSTR(id.0).to_string() }?)
}

pub(crate) fn default_id(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
) -> Result<Option<String>> {
    match unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) } {
        Ok(device) => Ok(Some(device_id(&device)?)),
        Err(error) if error.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => Ok(None),
        Err(error) => Err(error).context("get default eConsole audio endpoint"),
    }
}

// Default markers are informational for explicit device selection/listing.
// Failure here must not prevent capture of a different, healthy endpoint.
fn reported_default_id(enumerator: &IMMDeviceEnumerator, flow: EDataFlow) -> Option<String> {
    match default_id(enumerator, flow) {
        Ok(id) => id,
        Err(error) => {
            eprintln!(
                "Windows audio devices: cannot mark default for flow {}: {error:#}",
                flow.0
            );
            None
        }
    }
}

struct DefaultMicCache {
    current: Option<(String, String)>,
    generation: u64,
    refreshing: bool,
}

impl DefaultMicCache {
    const fn new() -> Self {
        Self {
            current: None,
            generation: 0,
            refreshing: false,
        }
    }

    fn set_if_unchanged(&mut self, seen: u64, value: Option<(String, String)>) {
        if self.generation == seen {
            self.current = value;
        }
    }

    /// Record an `OnDefaultDeviceChanged(eCapture, eConsole, id)` event.
    /// Returns `true` when the caller should spawn the single refresh worker.
    fn note_changed(&mut self, new_id: Option<&str>) -> bool {
        let Some(new_id) = new_id.filter(|id| !id.is_empty()) else {
            self.generation = self.generation.wrapping_add(1);
            self.current = None;
            return false;
        };
        if !self.refreshing
            && self
                .current
                .as_ref()
                .is_some_and(|(current_id, _)| current_id == new_id)
        {
            return false;
        }
        self.generation = self.generation.wrapping_add(1);
        if self.refreshing {
            return false;
        }
        self.refreshing = true;
        true
    }

    /// Apply a completed refresh for `target`. Returns `true` when no newer
    /// change arrived and the worker may exit.
    fn finish_refresh(&mut self, target: u64, resolved: Result<Option<(String, String)>>) -> bool {
        if self.generation != target {
            return false;
        }
        if let Ok(value) = resolved {
            self.current = value;
        }
        self.refreshing = false;
        true
    }
}

static DEFAULT_MIC: std::sync::Mutex<DefaultMicCache> =
    std::sync::Mutex::new(DefaultMicCache::new());

/// Return the cached default `eConsole` capture endpoint `(id, name)` without
/// touching COM or spawning a thread (engine housekeeping polls this under its
/// state lock). Populated by `audio_devices`, default-microphone opens, and
/// `IMMNotificationClient::OnDefaultDeviceChanged`.
pub(crate) fn default_microphone() -> Option<(String, String)> {
    DEFAULT_MIC
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .current
        .clone()
}

fn default_mic_generation() -> u64 {
    DEFAULT_MIC
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .generation
}

fn set_default_microphone_if_unchanged(seen: u64, value: Option<(String, String)>) {
    DEFAULT_MIC
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .set_if_unchanged(seen, value);
}

fn query_default_microphone(enumerator: &IMMDeviceEnumerator) -> Result<Option<(String, String)>> {
    match unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) } {
        Ok(raw) => {
            let identity = EndpointIdentity::new(raw, eCapture)?;
            Ok(Some((identity.id, identity.name)))
        }
        Err(error) if error.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => Ok(None),
        Err(error) => Err(error).context("get default eConsole capture endpoint"),
    }
}

fn refresh_default_microphone() {
    struct ClearOnExit(bool);
    impl Drop for ClearOnExit {
        fn drop(&mut self) {
            if self.0 {
                DEFAULT_MIC
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .refreshing = false;
            }
        }
    }
    let mut guard = ClearOnExit(true);
    let Ok(_apartment) = Apartment::new() else {
        return;
    };
    let Ok(enumerator) = enumerator() else {
        return;
    };
    loop {
        let target = default_mic_generation();
        let resolved = query_default_microphone(&enumerator);
        let done = DEFAULT_MIC
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish_refresh(target, resolved);
        if done {
            guard.0 = false;
            return;
        }
    }
}

fn note_default_microphone_changed(id: &PCWSTR) {
    // SAFETY: MMDevAPI passes either null or a NUL-terminated UTF-16 endpoint
    // id valid for the duration of `OnDefaultDeviceChanged`.
    let decoded = (!id.is_null()).then(|| String::from_utf16_lossy(unsafe { id.as_wide() }));
    let spawn = DEFAULT_MIC
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .note_changed(decoded.as_deref());
    if !spawn {
        return;
    }
    if thread::Builder::new()
        .name("Windows default mic".into())
        .spawn(refresh_default_microphone)
        .is_err()
    {
        DEFAULT_MIC
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .refreshing = false;
    }
}

pub(crate) struct EndpointIdentity {
    pub(crate) raw: IMMDevice,
    pub(crate) id: String,
    pub(crate) name: String,
}

impl EndpointIdentity {
    pub(crate) fn new(raw: IMMDevice, flow: EDataFlow) -> Result<Self> {
        let id = device_id(&raw)?;
        let endpoint: IMMEndpoint = raw.cast()?;
        if unsafe { endpoint.GetDataFlow() }? != flow {
            bail!(
                "audio.device: {id:?} is not a {} endpoint",
                if flow == eCapture {
                    "capture"
                } else {
                    "render"
                }
            );
        }
        if unsafe { raw.GetState() }? != DEVICE_STATE_ACTIVE {
            bail!("audio.device: {id:?} is not active");
        }
        let properties = unsafe { raw.OpenPropertyStore(STGM_READ) }
            .with_context(|| format!("audio endpoint {id:?}: open identity properties"))?;
        // windows-rs PROPVARIANT and BSTR both clear themselves on drop.
        let name = unsafe { properties.GetValue(&PKEY_Device_FriendlyName) }
            .with_context(|| format!("audio endpoint {id:?}: read friendly name"))?;
        let name = BSTR::try_from(&name)
            .with_context(|| format!("audio endpoint {id:?}: decode friendly name"))?
            .to_string();
        Ok(Self { raw, id, name })
    }
}

/// Identity discovery never activates an audio client. An unrelated endpoint
/// that disappears or has unreadable properties is diagnosed and skipped.
pub(crate) fn endpoint_identities(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    report_errors: bool,
) -> Result<Vec<EndpointIdentity>> {
    let collection = unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) }?;
    let mut endpoints = Vec::new();
    for index in 0..unsafe { collection.GetCount() }? {
        let identity =
            (|| -> Result<_> { EndpointIdentity::new(unsafe { collection.Item(index) }?, flow) })();
        match identity {
            Ok(identity) => endpoints.push(identity),
            Err(error) if report_errors => eprintln!(
                "Windows audio devices: skipping flow {} endpoint {index}: {error:#}",
                flow.0
            ),
            Err(_) => {}
        }
    }
    Ok(endpoints)
}

pub(super) fn resolve(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    query: &str,
) -> Result<EndpointIdentity> {
    if query.eq_ignore_ascii_case("default") {
        let raw = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
            .context("audio.device: cannot resolve default eConsole endpoint")?;
        return EndpointIdentity::new(raw, flow);
    }
    if query.contains('\0') {
        bail!("audio.device: endpoint id/name must not contain NUL");
    }
    let id: Vec<u16> = query.encode_utf16().chain(Some(0)).collect();
    match unsafe { enumerator.GetDevice(PCWSTR(id.as_ptr())) } {
        Ok(raw) => {
            let identity = EndpointIdentity::new(raw, flow)?;
            if identity.id != query {
                bail!(
                    "audio.device: {query:?} is not an exact endpoint id; valid id: {:?}",
                    identity.id
                );
            }
            return Ok(identity);
        }
        // GetDevice rejects human-readable names as malformed IDs. They are
        // still valid queries for identity-only matching below.
        Err(error)
            if error.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0)
                || error.code() == E_INVALIDARG => {}
        Err(error) => {
            return Err(error).with_context(|| format!("audio.device: resolve {query:?}"));
        }
    }
    // Only a name query needs enumeration. Resolve it before any mix query;
    // once selected, failures propagate without trying a different endpoint.
    let mut endpoints = endpoint_identities(enumerator, flow, true)?;
    let lower = query.to_lowercase();
    let exact_name = endpoints
        .iter()
        .any(|endpoint| endpoint.name.to_lowercase() == lower);
    let matches: Vec<usize> = endpoints
        .iter()
        .enumerate()
        .filter(|(_, endpoint)| {
            if exact_name {
                endpoint.name.to_lowercase() == lower
            } else {
                !query.is_empty() && endpoint.name.to_lowercase().contains(&lower)
            }
        })
        .map(|(index, _)| index)
        .collect();
    if matches.len() == 1 {
        return Ok(endpoints.remove(matches[0]));
    }
    let choices = endpoints
        .iter()
        .map(|endpoint| format!("{} ({})", endpoint.name, endpoint.id))
        .collect::<Vec<_>>()
        .join(", ");
    bail!(
        "audio.device: {query:?} matched {} active endpoints; valid choices: {}",
        matches.len(),
        if choices.is_empty() {
            "(none)"
        } else {
            &choices
        }
    );
}

pub(crate) struct Endpoint {
    raw: IMMDevice,
    pub(crate) client: IAudioClient,
    pub(crate) device: AudioDevice,
    pub(crate) mask: u32,
}

pub(crate) fn selected_endpoint(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    query: &str,
) -> Result<Endpoint> {
    let identity = resolve(enumerator, flow, query)?;
    let is_default = query.eq_ignore_ascii_case("default")
        || reported_default_id(enumerator, flow).as_deref() == Some(identity.id.as_str());
    open_endpoint(identity, flow, is_default)
}

fn open_endpoint(identity: EndpointIdentity, flow: EDataFlow, default: bool) -> Result<Endpoint> {
    let EndpointIdentity { raw, id, name } = identity;
    let client: IAudioClient = unsafe { raw.Activate(CLSCTX_ALL, None) }.with_context(|| {
        format!("audio endpoint {name:?} ({id}): activate for mix-format metadata")
    })?;
    let mix = ComAllocation(
        unsafe { client.GetMixFormat() }
            .with_context(|| format!("audio endpoint {name:?} ({id}): query mix format"))?,
    );
    if mix.0.is_null() {
        bail!("audio endpoint {name:?}: null mix format");
    }
    // WAVEFORMAT* is packed. Copy fields before formatting or borrowing.
    let format = unsafe { mix.0.read_unaligned() };
    let channels = u32::from(format.nChannels);
    let sample_rate = format.nSamplesPerSec;
    if channels == 0 || sample_rate == 0 {
        bail!("audio endpoint {name:?}: invalid mix {channels} channels/{sample_rate} Hz");
    }
    let mask = if u32::from(format.wFormatTag) == WAVE_FORMAT_EXTENSIBLE {
        if format.cbSize < 22 {
            bail!("audio endpoint {name:?}: truncated extensible mix format");
        }
        unsafe { mix.0.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned() }.dwChannelMask
    } else {
        match channels {
            1 => 4,
            2 => 3,
            _ => 0,
        }
    };
    Ok(Endpoint {
        raw,
        client,
        mask,
        device: AudioDevice {
            id,
            name,
            input: flow == eCapture,
            default,
            channels,
            sample_rate,
        },
    })
}

fn channel_selection(device: &AudioDevice, channels: Option<&[u32]>) -> Result<(u32, Vec<usize>)> {
    validate_channel_count(channels)?;
    let count = if device.input { device.channels } else { 2 };
    if !(1..=MAX_CHANNELS).contains(&count) {
        bail!(
            "audio endpoint {:?}: {count} capture channels; supported range: 1..={MAX_CHANNELS}",
            device.name
        );
    }
    if channels.is_some_and(|channels| {
        channels
            .iter()
            .any(|channel| !(1..=count).contains(channel))
            || (channels.len() == 2 && channels[0] == channels[1])
    }) {
        bail!(
            "microphone.channels: {channels:?}; choose one or two distinct channels in 1..={count} for {:?}",
            device.name
        );
    }
    let pick = channels.map_or_else(
        || (0..count.min(2) as usize).collect(),
        |channels| {
            channels
                .iter()
                .map(|&channel| (channel - 1) as usize)
                .collect()
        },
    );
    Ok((count, pick))
}

#[implement(IAudioSessionEvents)]
struct SessionEvents {
    state: Arc<State>,
}

impl IAudioSessionEvents_Impl for SessionEvents_Impl {
    fn OnDisplayNameChanged(&self, _: &PCWSTR, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnIconPathChanged(&self, _: &PCWSTR, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnSimpleVolumeChanged(&self, _: f32, _: BOOL, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnChannelVolumeChanged(
        &self,
        _: u32,
        _: *const f32,
        _: u32,
        _: *const GUID,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnGroupingParamChanged(&self, _: *const GUID, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnStateChanged(&self, _: AudioSessionState) -> windows::core::Result<()> {
        // Inactive is legitimate for idle loopback, not a lost session.
        Ok(())
    }
    fn OnSessionDisconnected(&self, _: AudioSessionDisconnectReason) -> windows::core::Result<()> {
        // Format changes/service shutdown need not change endpoint identity
        // or produce another buffer event. Wake an otherwise infinite wait.
        self.state.invalidate(3);
        Ok(())
    }
}

pub(in crate::audio) struct SessionNotifications {
    control: IAudioSessionControl,
    events: IAudioSessionEvents,
}

impl Drop for SessionNotifications {
    fn drop(&mut self) {
        let _ = unsafe {
            self.control
                .UnregisterAudioSessionNotification(&self.events)
        };
    }
}

pub(in crate::audio) enum SessionClient {
    Wasapi {
        // Unregister before releasing the client; callbacks retain only State.
        _notifications: Option<SessionNotifications>,
        client: IAudioClient,
        capture: IAudioCaptureClient,
    },
    Helper(application::HelperClient),
}

impl SessionClient {
    #[allow(non_snake_case)]
    pub(in crate::audio) unsafe fn Start(&self) -> windows::core::Result<()> {
        match self {
            Self::Wasapi { client, .. } => unsafe { client.Start() },
            Self::Helper(_) => Ok(()),
        }
    }
}

struct ReadPacket {
    time: Time,
    gap: u64,
    flags: u32,
    reanchored: bool,
}

pub(in crate::audio) struct Session {
    pub(in crate::audio) client: SessionClient,
    event: Arc<Event>,
    channels: usize,
    pick: Vec<usize>,
    frames: u32,
    native_rate: u32,
    microphone: bool,
    process_loopback: bool,
}

impl Session {
    fn new(endpoint: &Endpoint, channels: Option<&[u32]>, state: &Arc<State>) -> Result<Self> {
        let input = endpoint.device.input;
        let (count, pick) = channel_selection(&endpoint.device, channels)?;
        let format = capture_format(count, if input { endpoint.mask } else { 3 });
        // Reuse the selected client's fresh mix-format query, not a listing
        // snapshot or a second activation that could observe a different mix.
        let client = endpoint.client.clone();
        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | if input {
                0
            } else {
                AUDCLNT_STREAMFLAGS_LOOPBACK
            };
        // Initialize with conversion is authoritative. Do not mistake an
        // IsFormatSupported S_FALSE/closest native format for our PCM format.
        unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &format.Format, None) }
            .with_context(|| format!("WASAPI Initialize {:?}: shared {count}-channel 48000 Hz float32 with OS conversion{}", endpoint.device.name, if input { "" } else { " and loopback" }))?;
        let mut session =
            Self::initialized(client, count, pick, endpoint.device.sample_rate, input)?;
        let session_client = match &session.client {
            SessionClient::Wasapi { client, .. } => client.clone(),
            SessionClient::Helper(_) => unreachable!(),
        };
        let notifications = SessionNotifications {
            control: unsafe { session_client.GetService() }.context("WASAPI session control")?,
            events: SessionEvents {
                state: state.clone(),
            }
            .into(),
        };
        unsafe {
            notifications
                .control
                .RegisterAudioSessionNotification(&notifications.events)
        }
        .context("WASAPI session-disconnection notifications")?;
        if let SessionClient::Wasapi { _notifications, .. } = &mut session.client {
            *_notifications = Some(notifications);
        }
        Ok(session)
    }

    fn initialized(
        client: IAudioClient,
        count: u32,
        pick: Vec<usize>,
        native_rate: u32,
        microphone: bool,
    ) -> Result<Self> {
        let frames = unsafe { client.GetBufferSize() }?;
        let event = Event::new()?;
        Self::with_buffer(client, event, count, pick, native_rate, microphone, frames)
    }

    fn with_buffer(
        client: IAudioClient,
        event: Event,
        count: u32,
        pick: Vec<usize>,
        native_rate: u32,
        microphone: bool,
        frames: u32,
    ) -> Result<Self> {
        if !(1..=MAX_FRAMES).contains(&frames) {
            bail!("WASAPI buffer size {frames}; supported frames: 1..={MAX_FRAMES}");
        }
        unsafe { client.SetEventHandle(event.handle()) }.context("WASAPI SetEventHandle")?;
        let capture = unsafe { client.GetService() }.context("WASAPI capture service")?;
        Ok(Self {
            client: SessionClient::Wasapi {
                _notifications: None,
                client,
                capture,
            },
            event: Arc::new(event),
            channels: count as usize,
            pick,
            frames,
            native_rate,
            microphone,
            process_loopback: false,
        })
    }

    fn from_helper(helper: application::HelperClient, event: Arc<Event>) -> Self {
        Self {
            client: SessionClient::Helper(helper),
            event,
            channels: 2,
            pick: vec![0, 1],
            frames: MAX_FRAMES,
            native_rate: SAMPLE_RATE,
            microphone: false,
            process_loopback: true,
        }
    }

    fn start_client(&self) -> Result<()> {
        unsafe { self.client.Start() }.context("process-loopback Start")
    }

    fn next_packet(
        &self,
        state: &State,
        clock: &mut PacketClock,
        samples: &mut Vec<f32>,
        count_stats: bool,
    ) -> Result<Option<ReadPacket>> {
        loop {
            let (frames, flags, position, qpc) = match &self.client {
                SessionClient::Helper(helper) => {
                    let Some(pkt) = helper.next_packet(samples)? else {
                        return Ok(None);
                    };
                    if count_stats {
                        state.packets.fetch_add(1, Ordering::Relaxed);
                        if pkt.flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 {
                            state.discontinuities.fetch_add(1, Ordering::Relaxed);
                        }
                        if pkt.flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                            state
                                .silent_frames
                                .fetch_add(u64::from(pkt.frames), Ordering::Relaxed);
                        }
                        state.record_non_finite(pkt.non_finite);
                    }
                    (pkt.frames, pkt.flags, 0, pkt.qpc)
                }
                SessionClient::Wasapi { capture, .. } => {
                    let next = unsafe { capture.GetNextPacketSize() }
                        .context("WASAPI GetNextPacketSize")?;
                    if next == 0 {
                        return Ok(None);
                    }
                    if next > self.frames {
                        bail!("WASAPI packet {next} exceeds buffer {}", self.frames);
                    }
                    let mut data = std::ptr::null_mut();
                    let (mut frames, mut flags, mut position, mut qpc) = (0, 0, 0, 0);
                    unsafe {
                        capture.GetBuffer(
                            &mut data,
                            &mut frames,
                            &mut flags,
                            Some(&mut position),
                            Some(&mut qpc),
                        )
                    }
                    .context("WASAPI GetBuffer")?;
                    if frames == 0 {
                        // `AUDCLNT_S_BUFFER_EMPTY` folds into `Ok(())`; do not
                        // build `Packet` or call `ReleaseBuffer(0)`.
                        return Ok(None);
                    }
                    let lease = Packet {
                        capture,
                        frames,
                        held: true,
                    };
                    if count_stats {
                        state.packets.fetch_add(1, Ordering::Relaxed);
                        if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 {
                            state.discontinuities.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    if frames > self.frames {
                        bail!(
                            "WASAPI returned {frames} frames for a {}-frame buffer",
                            self.frames
                        );
                    }
                    let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                    if silent && count_stats {
                        state
                            .silent_frames
                            .fetch_add(u64::from(frames), Ordering::Relaxed);
                    }
                    samples.clear();
                    let non_finite = if silent {
                        samples.resize(frames as usize * self.pick.len(), 0.0);
                        0
                    } else {
                        let length = (frames as usize)
                            .checked_mul(self.channels)
                            .context("WASAPI sample length overflow")?;
                        let bytes = length
                            .checked_mul(size_of::<f32>())
                            .context("WASAPI byte length overflow")?;
                        if data.is_null()
                            || !(data as usize).is_multiple_of(align_of::<f32>())
                            || bytes > isize::MAX as usize
                            || (data as usize).checked_add(bytes).is_none()
                        {
                            bail!("WASAPI returned an invalid float32 packet pointer/length");
                        }
                        let source =
                            unsafe { std::slice::from_raw_parts(data.cast::<f32>(), length) };
                        copy_float_samples(source, self.channels, &self.pick, samples)
                    };
                    lease.release()?;
                    if count_stats {
                        state.record_non_finite(non_finite);
                    }
                    (frames, flags, position, qpc)
                }
            };
            let previous_overlaps = clock.qpc_overlap_frames;
            let previous_ts_errors = clock.timestamp_errors;
            let previous_reanchors = clock.reanchors;
            let timestamp = if self.process_loopback {
                clock.process_timestamp(frames, qpc, flags)
            } else {
                clock.timestamp(frames, position, qpc, flags)
            };
            let stamped = match timestamp {
                Ok(stamped) => {
                    if count_stats {
                        let ts_delta = clock.timestamp_errors - previous_ts_errors;
                        if ts_delta > 0 {
                            state
                                .timestamp_errors
                                .fetch_add(ts_delta, Ordering::Relaxed);
                        }
                    }
                    stamped
                }
                Err(error) => {
                    if count_stats {
                        let ts_delta = (clock.timestamp_errors - previous_ts_errors).max(1);
                        state
                            .timestamp_errors
                            .fetch_add(ts_delta, Ordering::Relaxed);
                    }
                    return Err(error.context(format!(
                        "WASAPI invalid/uncertain timing: flags={flags:#x}, native position={position}, native rate={}, QPC100ns={qpc}",
                        self.native_rate
                    )));
                }
            };
            let Some((raw_time, gap)) = stamped else {
                if state.stopping.load(Ordering::Acquire) {
                    return Ok(None);
                }
                continue;
            };
            let reanchored = clock.reanchors != previous_reanchors;
            if count_stats {
                if reanchored && flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 == 0 {
                    state.discontinuities.fetch_add(1, Ordering::Relaxed);
                }
                state.gap_frames.fetch_add(gap, Ordering::Relaxed);
                state.qpc_overlap_frames.fetch_add(
                    clock.qpc_overlap_frames - previous_overlaps,
                    Ordering::Relaxed,
                );
                state
                    .qpc_corrections
                    .store(clock.qpc_corrections, Ordering::Relaxed);
            }
            return Ok(Some(ReadPacket {
                time: raw_time,
                gap,
                flags,
                reanchored,
            }));
        }
    }

    fn run(
        self,
        state: &State,
        sink: &AudioSink,
        process: Option<windows::Win32::Foundation::HANDLE>,
    ) -> Result<()> {
        self.run_with_clock(state, sink, process, None)
    }

    fn run_with_clock(
        mut self,
        state: &State,
        sink: &AudioSink,
        process: Option<windows::Win32::Foundation::HANDLE>,
        process_clock: Option<&process_clock::SharedProcessClock>,
    ) -> Result<()> {
        let packet_capacity = if self.process_loopback {
            480
        } else {
            self.frames as usize
        };
        let mut samples = Vec::with_capacity(packet_capacity * self.pick.len());
        let mut standby_samples = Vec::with_capacity(if self.process_loopback {
            packet_capacity * self.pick.len()
        } else {
            0
        });
        let mut splice_extra = Vec::with_capacity(if self.process_loopback {
            process_clock::NEW_BUF_CAP_FRAMES * self.pick.len()
        } else {
            0
        });
        let mut splice_buf = process_clock.map(|_| process_clock::SpliceBuffer::new());
        let mut standby: Option<(Self, PacketClock)> = None;
        let mut last_time: Option<Time> = None;
        let mut active_end_qpc: Option<Time> = None;
        let mut standby_end_qpc: Option<Time> = None;
        let mut force_discontinuity = false;

        let mut clock = PacketClock::new(self.native_rate, self.frames, self.microphone);
        let mut process_timeline = process_clock::ProcessTimeline::new();
        let phase_limit = if self.microphone {
            MIC_PHASE_ERROR
        } else {
            MAX_PHASE_ERROR
        };
        let mut rate = rate::RateFollower::new(self.pick.len(), packet_capacity, phase_limit);
        let pick_len = self.pick.len();
        let mut emit = |samples: &[f32], time| {
            // A callback may itself drop capture. A gap can flush the old tail
            // and deliver new PCM, so observe stop before each callback.
            if state.stopping.load(Ordering::Acquire) {
                return;
            }
            (sink.samples)(samples, time);
            state
                .delivered_frames
                .fetch_add((samples.len() / pick_len) as u64, Ordering::Relaxed);
        };
        'capture: loop {
            if state.stopping.load(Ordering::Acquire) {
                break;
            }
            state.check_device()?;
            if let Some(pc) = process_clock
                && standby.is_none()
                && let Some(Some(opened)) = pc.poll_standby()
            {
                if let Some(buf) = &mut splice_buf {
                    buf.reset_standby();
                }
                standby_end_qpc = None;
                standby = Some((opened.0, PacketClock::new(SAMPLE_RATE, MAX_FRAMES, false)));
            }
            let mut handles = [windows::Win32::Foundation::HANDLE::default(); 5];
            handles[0] = state.stop.handle();
            handles[1] = state.data.handle();
            handles[2] = self.event.handle();
            let mut count = 3;
            if let Some((sb, _)) = &standby {
                handles[count] = sb.event.handle();
                count += 1;
            }
            let process_idx = process.map(|handle| {
                let idx = count as u32;
                handles[count] = handle;
                count += 1;
                idx
            });
            let wait = unsafe { WaitForMultipleObjects(&handles[..count], false, INFINITE) };
            if wait == WAIT_OBJECT_0 {
                break;
            }
            if wait == WAIT_FAILED {
                return Err(windows::core::Error::from_thread()).context("WASAPI wait");
            }
            let idx = wait.0.wrapping_sub(WAIT_OBJECT_0.0);
            if idx >= count as u32 {
                bail!("unexpected WASAPI wait result: {}", wait.0);
            }
            let exited = process_idx == Some(idx);

            loop {
                if state.stopping.load(Ordering::Acquire) {
                    break 'capture;
                }
                state.check_device()?;
                let Some(pkt) = self.next_packet(state, &mut clock, &mut samples, true)? else {
                    if exited {
                        break 'capture;
                    }
                    break;
                };
                if state.stopping.load(Ordering::Acquire) {
                    break 'capture;
                }
                state.check_device()?;
                if let (Some(pc), Some(buf)) = (process_clock, &mut splice_buf) {
                    let pkt_frames = (samples.len() / pick_len) as u64;
                    let net_gap = buf.absorb_gap(pkt.gap);
                    if net_gap > 0 || pkt.reanchored {
                        buf.clear_rings_on_gap();
                        standby_end_qpc = None;
                    }
                    let survived = buf.accept_active(&samples);
                    if !survived.is_empty() {
                        active_end_qpc = Some(pkt.time.add_ticks(pkt_frames, SAMPLE_RATE));
                        let out_frames = (survived.len() / pick_len) as u32;
                        let time = process_timeline.packet_time(
                            pkt.time,
                            out_frames,
                            net_gap,
                            pc.frame_units(),
                        );
                        last_time = Some(time);
                        if net_gap > 0 && !state.stopping.load(Ordering::Acquire) {
                            (sink.report_gap)(time, frames_duration(net_gap));
                        }
                        if process_timeline.check_unspliced_drift_limit() {
                            state.discontinuities.fetch_add(1, Ordering::Relaxed);
                            state.splice_fallbacks.fetch_add(1, Ordering::Relaxed);
                            if !state.stopping.load(Ordering::Acquire) {
                                (sink.report_gap)(time, std::time::Duration::from_millis(30));
                            }
                            pc.warn_unspliced_drift(process_timeline.drift_frames(), pc.ppm());
                        }
                        if state.stopping.load(Ordering::Acquire) {
                            break 'capture;
                        }
                        let disc = net_gap > 0
                            || pkt.reanchored
                            || std::mem::take(&mut force_discontinuity);
                        rate.push(survived, time, disc, &mut emit);
                        state.rate_resets.store(rate.resets, Ordering::Relaxed);
                        state.rate_clamped.store(rate.clamped, Ordering::Relaxed);
                        state
                            .rate_error_nanos
                            .store(rate.max_error_nanos, Ordering::Relaxed);
                    }
                    if standby.is_none()
                        && process_timeline.should_request_splice()
                        && pc.request_standby()
                    {
                        process_timeline.mark_attempt();
                    }
                } else {
                    debug_assert!(!self.process_loopback);
                    if pkt.gap > 0 && !state.stopping.load(Ordering::Acquire) {
                        (sink.report_gap)(pkt.time, frames_duration(pkt.gap));
                    }
                    if state.stopping.load(Ordering::Acquire) {
                        break 'capture;
                    }
                    let discontinuity = pkt.gap > 0
                        || pkt.reanchored
                        || pkt.flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
                    rate.push(&samples, pkt.time, discontinuity, &mut emit);
                    state.rate_resets.store(rate.resets, Ordering::Relaxed);
                    state.rate_clamped.store(rate.clamped, Ordering::Relaxed);
                    state
                        .rate_error_nanos
                        .store(rate.max_error_nanos, Ordering::Relaxed);
                }
            }

            if state.stopping.load(Ordering::Acquire) {
                break 'capture;
            }
            if let (Some(pc), Some(buf)) = (process_clock, &mut splice_buf)
                && standby.is_some()
            {
                let mut standby_failure = None;
                let mut standby_advanced = false;
                while let Some((sb_session, sb_clock)) = &mut standby {
                    match sb_session.next_packet(state, sb_clock, &mut standby_samples, false) {
                        Ok(Some(sb_pkt)) => {
                            if sb_pkt.gap > 0 || sb_pkt.reanchored {
                                buf.clear_standby_ring();
                            }
                            if !buf.push_standby(&standby_samples) {
                                standby_failure =
                                    Some(process_clock::StandbyFailure::BufferOverflow);
                                break;
                            }
                            let sb_frames = (standby_samples.len() / pick_len) as u64;
                            standby_end_qpc = Some(sb_pkt.time.add_ticks(sb_frames, SAMPLE_RATE));
                            standby_advanced = true;
                        }
                        Ok(None) => break,
                        Err(err) => {
                            standby_failure =
                                Some(process_clock::StandbyFailure::SessionEnded(err.to_string()));
                            break;
                        }
                    }
                }
                if let Some(reason) = standby_failure {
                    buf.reset_standby();
                    standby_end_qpc = None;
                    state.standby_failures.fetch_add(1, Ordering::Relaxed);
                    if let Some((failed_session, _)) = standby.take() {
                        pc.drop_session(failed_session, reason);
                    }
                } else if standby_advanced {
                    let qpc_diff =
                        process_clock::qpc_tail_diff_frames(active_end_qpc, standby_end_qpc);
                    let expected_drift = process_timeline.drift_frames().round() as i64;
                    match buf.try_align(expected_drift, qpc_diff) {
                        process_clock::SpliceDecision::NeedMoreFrames => {}
                        process_clock::SpliceDecision::Matched {
                            next_new_frame,
                            lag_frames,
                            silent,
                        } => {
                            let (new_session, new_clock) = standby.take().expect("checked");
                            let drift_before = process_timeline.drift_frames();
                            let old_session = std::mem::replace(&mut self, new_session);
                            clock = new_clock;
                            process_timeline.reset_drift();
                            let number = state.splices.fetch_add(1, Ordering::Relaxed) + 1;
                            pc.retire_session(
                                old_session,
                                process_clock::SpliceTelemetry::Matched {
                                    number,
                                    silent,
                                    lag_frames,
                                    drift_before,
                                    ppm: pc.ppm(),
                                },
                            );
                            buf.commit_matched(next_new_frame, &mut splice_extra);
                            if !splice_extra.is_empty() {
                                active_end_qpc = standby_end_qpc;
                            }
                            standby_end_qpc = None;
                            // Push in <=480-frame chunks so `RateFollower` does
                            // not reallocate on MMCSS and `Monitor` does not
                            // latch a large chunk size.
                            for chunk in splice_extra.chunks(480 * pick_len) {
                                if state.stopping.load(Ordering::Acquire) {
                                    break 'capture;
                                }
                                let chunk_frames = (chunk.len() / pick_len) as u32;
                                let raw_now = last_time.unwrap_or_else(crate::now);
                                let time = process_timeline.packet_time(
                                    raw_now,
                                    chunk_frames,
                                    0,
                                    pc.frame_units(),
                                );
                                last_time = Some(time);
                                rate.push(chunk, time, false, &mut emit);
                                state.rate_resets.store(rate.resets, Ordering::Relaxed);
                                state.rate_clamped.store(rate.clamped, Ordering::Relaxed);
                                state
                                    .rate_error_nanos
                                    .store(rate.max_error_nanos, Ordering::Relaxed);
                            }
                        }
                        process_clock::SpliceDecision::Failed { best_norm_sad } => {
                            let (new_session, new_clock) = standby.take().expect("checked");
                            let drift_before = process_timeline.drift_frames();
                            let est_lag = (drift_before.round() as i64).saturating_sub(qpc_diff);
                            let old_session = std::mem::replace(&mut self, new_session);
                            clock = new_clock;
                            process_timeline.reset_drift();
                            active_end_qpc = None;
                            standby_end_qpc = None;
                            state.discontinuities.fetch_add(1, Ordering::Relaxed);
                            let number = state.splice_fallbacks.fetch_add(1, Ordering::Relaxed) + 1;
                            pc.retire_session(
                                old_session,
                                process_clock::SpliceTelemetry::Fallback {
                                    number,
                                    best_norm_sad,
                                    drift_before,
                                },
                            );
                            if est_lag > 0 {
                                buf.commit_failed(usize::try_from(est_lag).unwrap_or(usize::MAX));
                            } else {
                                buf.commit_failed(0);
                                let gap_frames = est_lag.unsigned_abs();
                                if gap_frames > 0
                                    && let Some(new_time) =
                                        process_timeline.advance_gap(gap_frames, pc.frame_units())
                                {
                                    last_time = Some(new_time);
                                    state.gap_frames.fetch_add(gap_frames, Ordering::Relaxed);
                                    if !state.stopping.load(Ordering::Acquire) {
                                        (sink.report_gap)(new_time, frames_duration(gap_frames));
                                    }
                                }
                            }
                            force_discontinuity = true;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn frames_duration(frames: u64) -> std::time::Duration {
    let nanos = (u128::from(frames) * 1_000_000_000 / u128::from(SAMPLE_RATE)).max(1);
    std::time::Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

fn copy_float_samples(
    source: &[f32],
    channels: usize,
    pick: &[usize],
    samples: &mut Vec<f32>,
) -> u64 {
    let mut non_finite = 0_u64;
    for frame in source.chunks_exact(channels) {
        for &channel in pick {
            let sample = frame[channel];
            if sample.is_finite() {
                samples.push(sample);
            } else {
                samples.push(0.0);
                non_finite += 1;
            }
        }
    }
    non_finite
}

fn capture_format(count: u32, mask: u32) -> WAVEFORMATEXTENSIBLE {
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: count as u16,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * count * 4,
            nBlockAlign: (count * 4) as u16,
            wBitsPerSample: 32,
            cbSize: 22,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: mask,
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let SessionClient::Wasapi { client, .. } = &self.client {
            let _ = unsafe { client.Stop() };
        }
    }
}

#[derive(Clone, Copy)]
struct ClockPacket {
    position: u64,
    qpc: u64,
    nanos: i64,
    frames: u32,
}

fn frames_to_100ns(frames: u64) -> u64 {
    let ticks =
        (u128::from(frames) * 10_000_000 + u128::from(SAMPLE_RATE) / 2) / u128::from(SAMPLE_RATE);
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

fn frames_to_nanos(frames: u64) -> i128 {
    i128::from(frames) * 1_000_000_000 / i128::from(SAMPLE_RATE)
}

fn nanos_gap_frames(prev_nanos: i64, prev_frames: u32, nanos: i64) -> u64 {
    let prev_end = i128::from(prev_nanos) + frames_to_nanos(u64::from(prev_frames));
    let diff = i128::from(nanos) - prev_end;
    if diff <= 0 {
        return 0;
    }
    let frames = (diff * i128::from(SAMPLE_RATE) + 500_000_000) / 1_000_000_000;
    u64::try_from(frames).unwrap_or(u64::MAX)
}

fn round_scaled_frames(scaled: i128) -> i128 {
    if scaled >= 0 {
        (scaled + QPC_TICKS_PER_SEC / 2) / QPC_TICKS_PER_SEC
    } else {
        (scaled - QPC_TICKS_PER_SEC / 2) / QPC_TICKS_PER_SEC
    }
}

/// AUTOCONVERTPCM can leave device positions in the endpoint's native rate.
/// Keep that domain separate from produced 48 kHz frames. Native 48 kHz
/// microphone positions let us reject short QPC phase spikes without dropping PCM.
/// A rolling phase estimate follows clock drift; it is not a fixed epoch plus
/// an indefinitely free-running sample counter. Resampled and loopback timing
/// stay raw, while transient timestamp errors (<= 1 s) and resampled
/// discontinuities extrapolate or re-anchor instead of aborting ISO capture.
struct PacketClock {
    native_rate: u32,
    buffer_frames: u32,
    filter_phase: bool,
    anchor: Option<u64>,
    output_frames: u64,
    /// Initial SRC lookahead (in 48 kHz frames), kept separate from the
    /// current segment's `expected_debt` so re-anchoring after a discontinuity
    /// never shifts timestamps backward by the lost-frame count.
    src_lookahead: Option<i128>,
    expected_debt: Option<i128>,
    previous: Option<ClockPacket>,
    first_qpc_nanos: Option<i64>,
    qpc_corrections: u64,
    qpc_overlap_frames: u64,
    timestamp_errors: u64,
    reanchors: u64,
    bad_timestamp_frames: u64,
    phase_spike_streak: u8,
    /// Cumulative `ticks * SAMPLE_RATE - frames * QPC_TICKS_PER_SEC` residual
    /// for process-loopback jitter cancellation without rounding drift.
    process_residual: i128,
    phases: [i64; 5],
    phase_count: usize,
    phase_next: usize,
}

impl PacketClock {
    fn new(native_rate: u32, buffer_frames: u32, filter_phase: bool) -> Self {
        Self {
            native_rate,
            buffer_frames,
            filter_phase,
            anchor: None,
            output_frames: 0,
            src_lookahead: None,
            expected_debt: None,
            previous: None,
            first_qpc_nanos: None,
            qpc_corrections: 0,
            qpc_overlap_frames: 0,
            timestamp_errors: 0,
            reanchors: 0,
            bad_timestamp_frames: 0,
            phase_spike_streak: 0,
            process_residual: 0,
            phases: [0; 5],
            phase_count: 0,
            phase_next: 0,
        }
    }

    fn note_bad_timestamp(
        &mut self,
        frames: u32,
        counted_bad: &mut bool,
        counted_err: &mut bool,
        reason: &str,
    ) -> Result<()> {
        if !*counted_err {
            *counted_err = true;
            self.timestamp_errors += 1;
        }
        if !*counted_bad {
            *counted_bad = true;
            self.bad_timestamp_frames = self.bad_timestamp_frames.saturating_add(u64::from(frames));
        }
        if self.bad_timestamp_frames > MAX_BAD_TIMESTAMP_FRAMES {
            bail!("{reason} for over 1 second");
        }
        Ok(())
    }

    fn timestamp(
        &mut self,
        frames: u32,
        position: u64,
        qpc: u64,
        flags: u32,
    ) -> Result<Option<(Time, u64)>> {
        let flagged_disc = flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
        let invalid_qpc = flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 || qpc == 0;
        let mut counted_bad = false;
        let mut counted_err = false;
        let mut qpc_extrapolated = false;
        let mut stored_qpc = qpc;
        if invalid_qpc {
            self.note_bad_timestamp(
                frames,
                &mut counted_bad,
                &mut counted_err,
                "WASAPI reported invalid packet timestamps",
            )?;
            let Some(previous) = self.previous else {
                return Ok(None);
            };
            stored_qpc = previous
                .qpc
                .saturating_add(frames_to_100ns(u64::from(previous.frames)).max(1));
            qpc_extrapolated = true;
        } else if let Some(previous) = self.previous
            && qpc <= previous.qpc
            && (self.native_rate != SAMPLE_RATE
                || !self.filter_phase
                || self.phase_count < self.phases.len())
        {
            self.note_bad_timestamp(
                frames,
                &mut counted_bad,
                &mut counted_err,
                "WASAPI QPC did not advance",
            )?;
            stored_qpc = previous
                .qpc
                .saturating_add(frames_to_100ns(u64::from(previous.frames)).max(1));
            qpc_extrapolated = true;
        }
        let raw_nanos = stored_qpc
            .checked_mul(100)
            .and_then(|value| i64::try_from(value).ok())
            .context("WASAPI QPC timestamp overflow")?;
        let mut anchor = self.anchor.unwrap_or(position);
        let mut output_frames_before = self.output_frames;
        let mut src_lookahead = self.src_lookahead;
        let mut expected_debt = self.expected_debt;
        let mut first_qpc_nanos = self.first_qpc_nanos;
        let mut reanchored = false;
        let (mut nanos, gap) = if self.native_rate == SAMPLE_RATE {
            // Only here do native positions and output counts have equal units.
            position
                .checked_add(u64::from(frames))
                .context("WASAPI native-frame position overflow")?;
            let gap = if let Some(previous) = self.previous {
                let end = previous
                    .position
                    .checked_add(u64::from(previous.frames))
                    .context("WASAPI native-frame position overflow")?;
                if let Some(gap) = position.checked_sub(end) {
                    gap
                } else {
                    reanchored = true;
                    if !counted_err {
                        counted_err = true;
                        self.timestamp_errors += 1;
                    }
                    anchor = position;
                    output_frames_before = 0;
                    first_qpc_nanos = Some(raw_nanos);
                    self.phase_count = 0;
                    self.phase_next = 0;
                    self.phase_spike_streak = 0;
                    if qpc_extrapolated {
                        0
                    } else {
                        nanos_gap_frames(previous.nanos, previous.frames, raw_nanos)
                    }
                }
            } else {
                0
            };
            let nanos = if qpc_extrapolated {
                let previous = self.previous.expect("checked above");
                let advance = u64::from(previous.frames).saturating_add(gap);
                if gap > 0 {
                    stored_qpc = previous.qpc.saturating_add(frames_to_100ns(advance).max(1));
                }
                if gap > 0 || flagged_disc || reanchored {
                    self.phase_count = 0;
                    self.phase_next = 0;
                    self.phase_spike_streak = 0;
                }
                let nanos =
                    i64::try_from(i128::from(previous.nanos) + frames_to_nanos(advance).max(1))
                        .context("WASAPI extrapolated timestamp overflow")?;
                if reanchored {
                    first_qpc_nanos = Some(nanos);
                }
                nanos
            } else if self.filter_phase {
                let first = first_qpc_nanos.unwrap_or(raw_nanos);
                let elapsed = frames_to_nanos(position - anchor);
                let phase = i64::try_from(i128::from(raw_nanos) - i128::from(first) - elapsed)
                    .context("WASAPI QPC phase overflow")?;
                let mut filtered_override = None;
                if self.previous.is_none() || gap > 0 || flagged_disc || reanchored {
                    // Real loss/discontinuity must remain visible, not be smoothed
                    // over. Re-anchor the estimate to this packet's actual QPC.
                    self.phase_count = 0;
                    self.phase_next = 0;
                    self.phase_spike_streak = 0;
                } else if self.phase_count == self.phases.len() {
                    let mut ordered = self.phases;
                    ordered.sort_unstable();
                    let previous_phase = ordered[self.phases.len() / 2];
                    let bound = frames_to_nanos(u64::from(self.buffer_frames));
                    if (i128::from(phase) - i128::from(previous_phase)).abs() > bound {
                        let non_advancing = self.previous.is_some_and(|prev| qpc <= prev.qpc);
                        if non_advancing {
                            self.note_bad_timestamp(
                                frames,
                                &mut counted_bad,
                                &mut counted_err,
                                "WASAPI QPC did not advance",
                            )?;
                            filtered_override = Some(i128::from(previous_phase));
                        } else if self.phase_spike_streak < 2 {
                            self.phase_spike_streak += 1;
                            if !counted_err {
                                counted_err = true;
                                self.timestamp_errors += 1;
                            }
                            filtered_override = Some(i128::from(previous_phase));
                        } else {
                            // Persistent phase step past buffer duration:
                            // re-anchor instead of ending the capture.
                            self.phase_spike_streak = 0;
                            self.phase_count = 0;
                            self.phase_next = 0;
                            if !counted_err {
                                counted_err = true;
                                self.timestamp_errors += 1;
                            }
                            reanchored = true;
                        }
                    } else {
                        self.phase_spike_streak = 0;
                    }
                }
                let spike_rejected = filtered_override.is_some();
                let filtered = if let Some(override_phase) = filtered_override {
                    override_phase
                } else {
                    self.phases[self.phase_next] = phase;
                    self.phase_next = (self.phase_next + 1) % self.phases.len();
                    self.phase_count = (self.phase_count + 1).min(self.phases.len());
                    let mut ordered = self.phases;
                    ordered[..self.phase_count].sort_unstable();
                    // Five observations reject a one/two-packet timestamp spike.
                    // No samples are delayed, removed, inserted or resampled here.
                    // Preserve the original startup/discontinuity behavior until the
                    // full window exists; an even-sized partial median is biased.
                    i128::from(if self.phase_count == self.phases.len() {
                        ordered[self.phase_count / 2]
                    } else {
                        phase
                    })
                };
                let nanos = i64::try_from(i128::from(first) + elapsed + filtered)
                    .context("WASAPI filtered timestamp overflow")?;
                if spike_rejected && let Ok(q) = u64::try_from(nanos / 100) {
                    stored_qpc = q;
                }
                nanos
            } else {
                // Loopback may legitimately stop producing packets while its
                // render endpoint is idle; its existing timing stays raw.
                raw_nanos
            };
            (nanos, gap)
        } else {
            if self.native_rate == 0 {
                bail!("WASAPI native sample rate is zero");
            }
            let mut segment_debt = 0_i128;
            if let Some(previous) = self.previous {
                if flagged_disc || position <= previous.position || position < anchor {
                    reanchored = true;
                } else {
                    let native_elapsed = position - anchor;
                    // u64 native frames × 48000 fits u128. Floor once, cumulatively,
                    // rather than rounding each packet and accumulating rate error.
                    let elapsed_output = u128::from(native_elapsed) * u128::from(SAMPLE_RATE)
                        / u128::from(self.native_rate);
                    let debt = i128::try_from(elapsed_output)
                        .context("WASAPI converted-frame position overflow")?
                        - i128::from(output_frames_before);
                    if let Some(expected) = expected_debt {
                        if (debt - expected).abs() > 2 {
                            reanchored = true;
                        } else {
                            segment_debt = debt - expected;
                        }
                    } else if debt.abs() > i128::from(self.buffer_frames) {
                        reanchored = true;
                    } else {
                        // The second packet exposes startup lookahead (e.g. 63
                        // frames for 24 kHz -> 48 kHz). Keep it separate from
                        // per-segment debt so later re-anchors do not shift time.
                        src_lookahead = Some(debt);
                        expected_debt = Some(debt);
                    }
                }
            }
            if reanchored {
                if !counted_err {
                    counted_err = true;
                    self.timestamp_errors += 1;
                }
                anchor = position;
                output_frames_before = 0;
                expected_debt = src_lookahead.map(|_| 0);
                segment_debt = 0;
            }
            let nanos = if qpc_extrapolated {
                let previous = self.previous.expect("checked above");
                i64::try_from(
                    i128::from(previous.nanos) + frames_to_nanos(u64::from(previous.frames)).max(1),
                )
                .context("WASAPI extrapolated timestamp overflow")?
            } else {
                // Use THIS packet's QPC, not the first QPC plus a sample counter:
                // subtracting bounded SRC lookahead + segment debt retains drift.
                let total_offset = src_lookahead.unwrap_or(0) + segment_debt;
                let corrected =
                    i128::from(raw_nanos) - total_offset * 1_000_000_000 / i128::from(SAMPLE_RATE);
                let corrected =
                    i64::try_from(corrected).context("WASAPI corrected timestamp overflow")?;
                if corrected < 0 {
                    self.note_bad_timestamp(
                        frames,
                        &mut counted_bad,
                        &mut counted_err,
                        "WASAPI corrected timestamp precedes the QPC origin",
                    )?;
                    self.previous.map_or(0, |prev| {
                        prev.nanos.saturating_add(
                            i64::try_from(frames_to_nanos(u64::from(prev.frames)).max(1))
                                .unwrap_or(i64::MAX),
                        )
                    })
                } else {
                    corrected
                }
            };
            let gap = if reanchored
                && !qpc_extrapolated
                && let Some(previous) = self.previous
            {
                nanos_gap_frames(previous.nanos, previous.frames, nanos)
            } else {
                0
            };
            (nanos, gap)
        };
        if let Some(previous) = self.previous
            && nanos <= previous.nanos
        {
            self.note_bad_timestamp(
                frames,
                &mut counted_bad,
                &mut counted_err,
                "WASAPI corrected packet timestamp did not advance",
            )?;
            let advance = u64::from(previous.frames).saturating_add(gap);
            nanos = i64::try_from(i128::from(previous.nanos) + frames_to_nanos(advance).max(1))
                .context("WASAPI corrected timestamp overflow")?;
            stored_qpc =
                stored_qpc.max(previous.qpc.saturating_add(frames_to_100ns(advance).max(1)));
        }
        if !counted_bad {
            self.bad_timestamp_frames = 0;
        }
        if reanchored {
            self.reanchors += 1;
        }
        let output_frames = output_frames_before
            .checked_add(u64::from(frames))
            .context("WASAPI cumulative output-frame overflow")?;
        if self.native_rate == SAMPLE_RATE && self.filter_phase {
            if !qpc_extrapolated && (i128::from(nanos) - i128::from(raw_nanos)).abs() > 2_000_000 {
                self.qpc_corrections += 1;
            }
            self.first_qpc_nanos = Some(first_qpc_nanos.unwrap_or(raw_nanos));
        }
        self.anchor = Some(anchor);
        self.output_frames = output_frames;
        self.src_lookahead = src_lookahead;
        self.expected_debt = expected_debt;
        self.previous = Some(ClockPacket {
            position,
            qpc: stored_qpc,
            nanos,
            frames,
        });
        Ok(Some((Time::from_nanos(nanos), gap)))
    }

    /// The process-loopback virtual device on Windows 10 19045 reports zero
    /// device positions even as its packet QPC advances. Track a cumulative
    /// QPC-minus-frames residual with a symmetric `+/-MAX_PHASE_ERROR` deadband
    /// so bounded jitter cancels instead of ratcheting `ProcessTimeline`
    /// forward, and extrapolate/re-anchor transient glitches (up to 1 s of
    /// invalid/non-advancing QPC) instead of ending capture.
    fn process_timestamp(
        &mut self,
        frames: u32,
        qpc: u64,
        flags: u32,
    ) -> Result<Option<(Time, u64)>> {
        let flagged = flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
        let invalid = qpc == 0 || flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0;
        let non_advancing = !invalid && self.previous.is_some_and(|prev| qpc <= prev.qpc);
        if invalid || non_advancing {
            let (mut counted_bad, mut counted_err) = (false, false);
            let reason = if invalid {
                "WASAPI reported invalid process-loopback timestamps"
            } else {
                "WASAPI process-loopback QPC did not advance"
            };
            self.note_bad_timestamp(frames, &mut counted_bad, &mut counted_err, reason)?;
            let Some(previous) = self.previous else {
                return Ok(None);
            };
            let eff_qpc = previous
                .qpc
                .saturating_add(frames_to_100ns(u64::from(previous.frames)).max(1));
            let nanos = eff_qpc
                .checked_mul(100)
                .and_then(|v| i64::try_from(v).ok())
                .context("WASAPI QPC timestamp overflow")?;
            if flagged {
                self.reanchors += 1;
                self.process_residual = 0;
            }
            self.previous = Some(ClockPacket {
                position: 0,
                qpc: eff_qpc,
                nanos,
                frames,
            });
            return Ok(Some((Time::from_nanos(nanos), 0)));
        }
        self.bad_timestamp_frames = 0;
        let nanos = qpc
            .checked_mul(100)
            .and_then(|v| i64::try_from(v).ok())
            .context("WASAPI QPC timestamp overflow")?;
        let gap = if let Some(previous) = self.previous {
            let ticks = qpc - previous.qpc;
            let step = i128::from(ticks) * i128::from(SAMPLE_RATE)
                - i128::from(previous.frames) * QPC_TICKS_PER_SEC;
            let step_delta = round_scaled_frames(step);
            if step_delta < 0 {
                self.qpc_overlap_frames = self
                    .qpc_overlap_frames
                    .saturating_add(u64::try_from(-step_delta)?);
            }
            let residual = self.process_residual + step;
            let delta = round_scaled_frames(residual);
            let limit = i128::from(MAX_PHASE_ERROR);
            if delta < -limit {
                self.timestamp_errors += 1;
                self.reanchors += 1;
                self.process_residual = 0;
                0
            } else if delta > limit || (flagged && delta > 2) {
                self.process_residual = residual - delta * QPC_TICKS_PER_SEC;
                u64::try_from(delta)?
            } else {
                if flagged && (0..=2).contains(&delta) {
                    self.timestamp_errors += 1;
                    self.reanchors += 1;
                    self.process_residual = 0;
                } else {
                    self.process_residual = residual;
                }
                0
            }
        } else {
            self.process_residual = 0;
            0
        };
        self.previous = Some(ClockPacket {
            position: 0,
            qpc,
            nanos,
            frames,
        });
        Ok(Some((Time::from_nanos(nanos), gap)))
    }
}

struct Packet<'a> {
    capture: &'a IAudioCaptureClient,
    frames: u32,
    held: bool,
}

impl Packet<'_> {
    fn release(mut self) -> Result<()> {
        self.held = false;
        unsafe { self.capture.ReleaseBuffer(self.frames) }.context("WASAPI ReleaseBuffer")
    }
}

impl Drop for Packet<'_> {
    fn drop(&mut self) {
        if self.held {
            let _ = unsafe { self.capture.ReleaseBuffer(self.frames) };
        }
    }
}

#[implement(IMMNotificationClient)]
struct Notification {
    state: Arc<State>,
    id: Vec<u16>,
    flow: EDataFlow,
    default: bool,
}

impl Notification {
    fn selected(&self, id: &PCWSTR) -> bool {
        !id.is_null() && unsafe { id.as_wide() } == self.id
    }
}

impl IMMNotificationClient_Impl for Notification_Impl {
    fn OnDeviceStateChanged(&self, id: &PCWSTR, state: DEVICE_STATE) -> windows::core::Result<()> {
        if self.selected(id) && state != DEVICE_STATE_ACTIVE {
            self.state.invalidate(1);
        }
        Ok(())
    }
    fn OnDeviceRemoved(&self, id: &PCWSTR) -> windows::core::Result<()> {
        if self.selected(id) {
            self.state.invalidate(1);
        }
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        id: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eCapture && role == eConsole {
            note_default_microphone_changed(id);
        }
        if self.default && flow == self.flow && role == eConsole && !self.selected(id) {
            if self.flow == eCapture {
                // Keep an active "default" microphone open when Windows picks a
                // new default input so its ISO track is not permanently ended;
                // removal, deactivation, and session disconnect still stop it.
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "Windows default capture endpoint changed; keeping the active microphone open"
                );
            } else {
                self.state.invalidate(2);
            }
        }
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

struct Notifications {
    enumerator: IMMDeviceEnumerator,
    callback: IMMNotificationClient,
}

impl Notifications {
    fn new(
        enumerator: IMMDeviceEnumerator,
        endpoint: &Endpoint,
        flow: EDataFlow,
        default: bool,
        state: Arc<State>,
    ) -> Result<Self> {
        // No COM pointers in callbacks, and no cycle back to this registration.
        let callback = Notification {
            state,
            id: endpoint.device.id.encode_utf16().collect(),
            flow,
            default,
        }
        .into();
        unsafe { enumerator.RegisterEndpointNotificationCallback(&callback) }
            .context("register audio endpoint notifications")?;
        let registration = Self {
            enumerator,
            callback,
        };
        // Close the selection-to-registration race before starting a stream.
        if unsafe { endpoint.raw.GetState() }? != DEVICE_STATE_ACTIVE {
            bail!("selected audio endpoint became inactive during startup");
        }
        let default_seen = (flow == eCapture && default).then(default_mic_generation);
        if default
            && default_id(&registration.enumerator, flow)?.as_deref()
                != Some(endpoint.device.id.as_str())
        {
            bail!(
                "default eConsole audio endpoint changed during startup; reopen capture explicitly"
            );
        }
        if let Some(seen) = default_seen {
            set_default_microphone_if_unchanged(
                seen,
                Some((endpoint.device.id.clone(), endpoint.device.name.clone())),
            );
        }
        Ok(registration)
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        let _ = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.callback)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_clock_tolerates_bounded_qpc_overlap_and_recovers_from_glitches() {
        let base = 1_000_000;
        let disc = AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32;
        for flags in [0, disc] {
            for overlap in [1, 2, 3, 48] {
                let mut clock = PacketClock::new(SAMPLE_RATE, MAX_FRAMES, false);
                clock.process_timestamp(480, base, 0).unwrap().unwrap();
                let qpc = base + 100_000 - overlap * 10_000_000 / u64::from(SAMPLE_RATE);
                let (time, gap) = clock.process_timestamp(480, qpc, flags).unwrap().unwrap();
                assert_eq!(time.as_nanos(), qpc as i64 * 100);
                assert_eq!(gap, 0);
                assert_eq!(clock.qpc_overlap_frames, overlap);
                assert_eq!(clock.timestamp_errors, 0);
            }
        }
        // Overlap beyond MAX_PHASE_ERROR re-anchors and counts instead of bailing.
        let mut clock = PacketClock::new(SAMPLE_RATE, MAX_FRAMES, false);
        clock.process_timestamp(480, base, 0).unwrap().unwrap();
        let excessive = base + 100_000 - 49 * 10_000_000 / u64::from(SAMPLE_RATE);
        let (_, gap) = clock.process_timestamp(480, excessive, 0).unwrap().unwrap();
        assert_eq!(gap, 0);
        assert_eq!(clock.qpc_overlap_frames, 49);
        assert_eq!(clock.timestamp_errors, 1);
        assert_eq!(clock.reanchors, 1);

        // Flagged discontinuity at delta in 0..=2 re-anchors and counts.
        let mut clock = PacketClock::new(SAMPLE_RATE, MAX_FRAMES, false);
        clock.process_timestamp(480, base, 0).unwrap().unwrap();
        let (_, gap) = clock
            .process_timestamp(480, base + 100_000, disc)
            .unwrap()
            .unwrap();
        assert_eq!(gap, 0);
        assert_eq!(clock.timestamp_errors, 1);
        assert_eq!(clock.reanchors, 1);

        // Symmetric +/-MAX_PHASE_ERROR (48-frame = 10,000-tick) deadband unless
        // DATA_DISCONTINUITY is flagged (residual > 2) or residual exceeds 48.
        let mut clock = PacketClock::new(SAMPLE_RATE, MAX_FRAMES, false);
        clock.process_timestamp(480, base, 0).unwrap().unwrap();
        assert_eq!(
            clock
                .process_timestamp(480, base + 110_000, 0)
                .unwrap()
                .unwrap()
                .1,
            0
        );
        // One more frame (+49 total) crosses the deadband and reports the gap.
        assert_eq!(
            clock
                .process_timestamp(480, base + 210_209, 0)
                .unwrap()
                .unwrap()
                .1,
            49
        );
        let mut flagged_clock = PacketClock::new(SAMPLE_RATE, MAX_FRAMES, false);
        flagged_clock
            .process_timestamp(480, base, 0)
            .unwrap()
            .unwrap();
        assert_eq!(
            flagged_clock
                .process_timestamp(480, base + 110_000, disc)
                .unwrap()
                .unwrap()
                .1,
            48
        );
    }

    #[test]
    fn process_clock_cancels_symmetric_jitter_without_ratcheting() {
        let base = 10_000_000_i64;
        for jitter_ticks in [300_i64, 2_000] {
            let mut clock = PacketClock::new(SAMPLE_RATE, MAX_FRAMES, false);
            for pkt in 0..6_000_i64 {
                let offset = if pkt == 0 {
                    0
                } else if pkt % 2 == 0 {
                    jitter_ticks
                } else {
                    -jitter_ticks
                };
                let qpc = (base + pkt * 100_000 + offset) as u64;
                let (_, gap) = clock.process_timestamp(480, qpc, 0).unwrap().unwrap();
                assert_eq!(gap, 0, "jitter {jitter_ticks} at pkt {pkt}");
            }
            assert_eq!(clock.timestamp_errors, 0);
        }
        // Single -100 us (-1,000-tick) spike followed by rebound emits no gap.
        let mut clock = PacketClock::new(SAMPLE_RATE, MAX_FRAMES, false);
        for (pkt, offset) in [(0_i64, 0_i64), (1, -1_000), (2, 0), (3, 0)] {
            let qpc = (base + pkt * 100_000 + offset) as u64;
            assert_eq!(clock.process_timestamp(480, qpc, 0).unwrap().unwrap().1, 0);
        }
    }

    #[test]
    fn converted_float_packets_preserve_selection_and_zero_only_picked_nonfinite() {
        let source = [-1.0, 0.25, 0.5, 1.0];
        let mut samples = Vec::with_capacity(source.len());
        assert_eq!(copy_float_samples(&source, 2, &[0, 1], &mut samples), 0);
        assert_eq!(samples, source);
        samples.clear();
        assert_eq!(copy_float_samples(&source, 2, &[1], &mut samples), 0);
        assert_eq!(samples, [0.25, 1.0]);
        // Unselected non-finite channels are ignored without counting.
        samples.clear();
        assert_eq!(
            copy_float_samples(&[f32::NAN, 0.5, f32::INFINITY, -0.5], 2, &[1], &mut samples),
            0
        );
        assert_eq!(samples, [0.5, -0.5]);
        // Selected non-finite samples are zeroed and counted.
        samples.clear();
        assert_eq!(
            copy_float_samples(
                &[f32::NAN, 0.25, -0.25, f32::INFINITY, f32::NEG_INFINITY, 1.0],
                2,
                &[0, 1],
                &mut samples,
            ),
            3
        );
        assert_eq!(samples, [0.0, 0.25, -0.25, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn native_clock_rejects_short_phase_spikes_without_losing_samples() {
        let mut clock = PacketClock::new(48_000, 480, true);
        let base = 1_000_000_000;
        for n in 0..12 {
            let phase = if n == 6 || n == 7 { 30_000 } else { 0 };
            let (at, gap) = clock
                .timestamp(480, n * 480, base + n * 100_000 + phase, 0)
                .unwrap()
                .unwrap();
            assert_eq!(at.as_nanos(), (base + n * 100_000) as i64 * 100);
            assert_eq!(gap, 0);
        }
        assert_eq!(clock.output_frames, 12 * 480);
        assert_eq!(clock.qpc_corrections, 2);
    }

    #[test]
    fn native_clock_keeps_raw_startup_and_real_gaps() {
        let mut clock = PacketClock::new(48_000, 1440, true);
        let base = 1_000_000_000;
        for n in 0..4 {
            let qpc = base + n * 100_000 + if n == 1 { 30_000 } else { 0 };
            assert_eq!(
                clock
                    .timestamp(480, n * 480, qpc, 0)
                    .unwrap()
                    .unwrap()
                    .0
                    .as_nanos(),
                qpc as i64 * 100
            );
        }
        let (at, gap) = clock
            .timestamp(480, 5 * 480, base + 500_000, 0)
            .unwrap()
            .unwrap();
        assert_eq!(gap, 480);
        assert_eq!(at.as_nanos(), (base + 500_000) as i64 * 100);
        assert_eq!(clock.phase_count, 1);
    }

    #[test]
    fn native_clock_tracks_drift_instead_of_free_running() {
        let mut clock = PacketClock::new(48_000, 480, true);
        let base = 1_000_000_000;
        for n in 0..1000 {
            let qpc = base + n * 100_000 + n * 10;
            let (at, gap) = clock.timestamp(480, n * 480, qpc, 0).unwrap().unwrap();
            assert_eq!(gap, 0);
            assert!((qpc as i64 * 100 - at.as_nanos()).abs() <= 2000);
        }
    }

    #[test]
    fn native_clock_recovers_from_transient_timing_glitches_and_bails_past_one_second() {
        let mut clock = PacketClock::new(48_000, 480, true);
        let base = 1_000_000_000;
        for n in 0..5 {
            clock
                .timestamp(480, n * 480, base + n * 100_000, 0)
                .unwrap()
                .unwrap();
        }
        let (at, gap) = clock
            .timestamp(480, 5 * 480, base + 400_000, 0)
            .unwrap()
            .unwrap();
        assert_eq!(at.as_nanos(), (base + 500_000) as i64 * 100);
        assert_eq!(gap, 0);
        assert_eq!(clock.timestamp_errors, 0);

        // One-packet phase spike past buffer_frames is rejected without
        // poisoning previous.qpc or ending capture.
        let (at, gap) = clock
            .timestamp(480, 6 * 480, base + 10_000_000, 0)
            .unwrap()
            .unwrap();
        assert_eq!(at.as_nanos(), (base + 600_000) as i64 * 100);
        assert_eq!(gap, 0);
        assert_eq!(clock.timestamp_errors, 1);
        let (at, gap) = clock
            .timestamp(480, 7 * 480, base + 700_000, 0)
            .unwrap()
            .unwrap();
        assert_eq!(at.as_nanos(), (base + 700_000) as i64 * 100);
        assert_eq!(gap, 0);

        // Backward native position re-anchors instead of bailing.
        let (at, gap) = clock.timestamp(480, 0, base + 800_000, 0).unwrap().unwrap();
        assert_eq!(at.as_nanos(), (base + 800_000) as i64 * 100);
        assert_eq!(gap, 0);
        assert_eq!(clock.reanchors, 1);

        // Invalid packet 0 is skipped (never storing qpc = 0), then anchors on
        // the next valid packet; >1 s of invalid timestamps bails.
        let mut startup = PacketClock::new(48_000, 480, true);
        assert_eq!(startup.timestamp(480, 0, 0, 0).unwrap(), None);
        assert_eq!(
            startup
                .timestamp(480, 480, base, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32)
                .unwrap(),
            None
        );
        assert!(startup.previous.is_none());
        let (at, gap) = startup
            .timestamp(480, 960, base + 200_000, 0)
            .unwrap()
            .unwrap();
        assert_eq!(at.as_nanos(), (base + 200_000) as i64 * 100);
        assert_eq!(gap, 0);
        for n in 1..=100_u64 {
            let (at, _) = startup
                .timestamp(
                    480,
                    960 + n * 480,
                    0,
                    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32,
                )
                .unwrap()
                .unwrap();
            assert_eq!(at.as_nanos(), (base + (2 + n) * 100_000) as i64 * 100);
            assert_ne!(startup.previous.unwrap().qpc, 0);
        }
        assert!(startup.timestamp(480, 960 + 101 * 480, 0, 0).is_err());
    }

    #[test]
    fn resampled_clock_reanchors_on_discontinuity_and_preserves_src_lookahead() {
        let base = 1_000_000_000_u64;
        let disc = AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32;
        for (native_rate, native_step, lookahead, flags) in [
            (24_000_u32, 240_u64, 63_u32, disc),
            (44_100_u32, 441_u64, 31_u32, 0),
        ] {
            let mut clock = PacketClock::new(native_rate, 1440, true);
            let lookahead_ns = i64::from(lookahead) * 1_000_000_000 / i64::from(SAMPLE_RATE);
            clock
                .timestamp(480 - lookahead, 0, base, 0)
                .unwrap()
                .unwrap();
            let (t1, g1) = clock
                .timestamp(480, native_step, base + 100_000, 0)
                .unwrap()
                .unwrap();
            assert_eq!(g1, 0);
            assert_eq!(t1.as_nanos(), (base + 100_000) as i64 * 100 - lookahead_ns);
            // Transient non-advancing QPC extrapolates from previous packet.
            let (t2, g2) = clock
                .timestamp(480, 2 * native_step, base + 100_000, 0)
                .unwrap()
                .unwrap();
            assert_eq!(g2, 0);
            assert_eq!(t2.as_nanos(), t1.as_nanos() + 10_000_000);
            // Drop packet 3 (480 output frames): packet 4 re-anchors without
            // subtracting the lost 480 frames as SRC debt.
            let (t4, g4) = clock
                .timestamp(480, 4 * native_step, base + 400_000, flags)
                .unwrap()
                .unwrap();
            assert_eq!(g4, 480, "rate {native_rate}");
            assert_eq!(t4.as_nanos(), (base + 400_000) as i64 * 100 - lookahead_ns);
            assert_eq!(clock.reanchors, 1);
            assert_eq!(clock.output_frames, 480);
            // Packet 5 continues cleanly with the original lookahead preserved.
            let (t5, g5) = clock
                .timestamp(480, 5 * native_step, base + 500_000, 0)
                .unwrap()
                .unwrap();
            assert_eq!(g5, 0);
            assert_eq!(t5.as_nanos(), (base + 500_000) as i64 * 100 - lookahead_ns);
            assert_eq!(clock.reanchors, 1);
        }
    }

    #[test]
    fn manual_reset_event_wakes_multiple_and_subsequent_waiters() {
        let event = Arc::new(ManualResetEvent::new().unwrap());
        assert!(!event.is_signaled());
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let waiters: Vec<_> = (0..2)
            .map(|_| {
                let event = event.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    barrier.wait();
                    unsafe { WaitForSingleObject(event.handle(), 2_000) }
                })
            })
            .collect();
        barrier.wait();
        event.signal();
        for waiter in waiters {
            assert_eq!(waiter.join().unwrap(), WAIT_OBJECT_0);
        }
        assert!(event.is_signaled());
    }

    #[test]
    fn microphone_and_resampled_clocks_follow_drift_without_iso_steps() {
        for native_rate in [24_000, SAMPLE_RATE] {
            for ppm in [-90_i64, 90] {
                let mut clock = PacketClock::new(native_rate, 1440, true);
                let mut rate = rate::RateFollower::new(1, 480, MIC_PHASE_ERROR);
                let base = Time::from_nanos(1_000_000_000);
                let debt = if native_rate == SAMPLE_RATE { 0 } else { 63 };
                let mut received = 0_u64;
                let mut emit = |samples: &[f32], time: Time| {
                    assert_eq!(time.ticks_since(base, SAMPLE_RATE), received as i64);
                    received += samples.len() as u64;
                };
                for packet in 0..60_000_i64 {
                    let frames = if packet == 0 { 480 - debt } else { 480 };
                    let noise = if packet == 0 {
                        0
                    } else {
                        (packet * 17 % 13 - 6) * 1000
                    };
                    let nanos = base.as_nanos() + packet * (10_000_000 + ppm * 10) + noise;
                    let position = packet as u64 * u64::from(native_rate / 100);
                    let (time, gap) = clock
                        .timestamp(frames, position, (nanos / 100) as u64, 0)
                        .unwrap()
                        .unwrap();
                    assert_eq!(gap, 0);
                    rate.push(&[0.0; 480][..frames as usize], time, false, &mut emit);
                }
                rate.finish(&mut emit);
                let input = 28_800_000 - i64::from(debt);
                let expected = input + input * ppm / 1_000_000;
                assert!((received as i64 - expected).abs() <= 2);
                assert_eq!(rate.resets, 0);
                assert_eq!(rate.clamped, 0);
                assert!(rate.max_error_nanos < 400_000);
            }
        }
    }

    #[test]
    fn loopback_preserves_sparse_raw_timing() {
        let mut clock = PacketClock::new(48_000, 480, false);
        let base = 1_000_000_000;
        for n in 0..6 {
            clock
                .timestamp(480, n * 480, base + n * 100_000, 0)
                .unwrap()
                .unwrap();
        }
        let qpc = base + 10_000_000;
        let (at, gap) = clock.timestamp(480, 6 * 480, qpc, 0).unwrap().unwrap();
        assert_eq!(at.as_nanos(), qpc as i64 * 100);
        assert_eq!(gap, 0);
        assert_eq!(clock.qpc_corrections, 0);
    }

    #[test]
    fn microphone_clock_quantization_does_not_step_the_iso_timeline() {
        let mut clock = PacketClock::new(SAMPLE_RATE, 1056, true);
        let mut rate = rate::RateFollower::new(1, 480, MIC_PHASE_ERROR);
        let base = Time::from_nanos(1_000_000_000);
        let mut received = 0_u64;
        let mut emit = |samples: &[f32], time: Time| {
            assert_eq!(time.ticks_since(base, SAMPLE_RATE), received as i64);
            received += samples.len() as u64;
        };
        for packet in 0..60_000_u64 {
            // Wave XLR's measured contiguous native packets have persistent
            // ~1 ms clock steps every ~20.48 s, not isolated QPC spikes.
            let qpc = base.as_nanos() as u64 / 100 + packet * 100_004 + packet / 2048 * 10_000;
            let (time, gap) = clock.timestamp(480, packet * 480, qpc, 0).unwrap().unwrap();
            assert_eq!(gap, 0);
            rate.push(&[0.0; 480], time, false, &mut emit);
        }
        rate.finish(&mut emit);
        assert_eq!(rate.resets, 0);
        assert!(rate.max_error_nanos < 2_000_000);
    }

    #[test]
    fn process_loopback_qpc_gaps_report_exact_duration_and_absorb_splice_skip() {
        let mut clock = PacketClock::new(SAMPLE_RATE, MAX_FRAMES, false);
        let mut timeline = process_clock::ProcessTimeline::new();
        let mut buf = process_clock::SpliceBuffer::new();
        let mut rate = rate::RateFollower::new(2, 480, MAX_PHASE_ERROR);
        let mut gaps = Vec::new();
        let mut emitted = Vec::new();
        let pkt = vec![0.05_f32; 960];

        let mut step = |qpc: u64,
                        buf: &mut process_clock::SpliceBuffer,
                        rate: &mut rate::RateFollower,
                        gaps: &mut Vec<(Time, std::time::Duration)>| {
            let (raw_time, gap) = clock.process_timestamp(480, qpc, 0).unwrap().unwrap();
            let net_gap = buf.absorb_gap(gap);
            let survived = buf.accept_active(&pkt);
            if !survived.is_empty() {
                let out_frames = (survived.len() / 2) as u32;
                let time = timeline.packet_time(
                    raw_time,
                    out_frames,
                    net_gap,
                    process_clock::NOMINAL_FRAME_UNITS,
                );
                if net_gap > 0 {
                    gaps.push((time, frames_duration(net_gap)));
                }
                rate.push(survived, time, net_gap > 0, &mut |s, at| {
                    emitted.push((s.len() / 2, at));
                });
            }
        };

        let mut qpc = 10_000_000_u64;
        for _ in 0..5 {
            step(qpc, &mut buf, &mut rate, &mut gaps);
            qpc += 100_000;
        }
        assert!(gaps.is_empty());
        assert_eq!(rate.resets, 0);

        // ~35.15 ms QPC jump (1,687 missing frames, as observed during dual-output graph changes).
        qpc += 351_458;
        step(qpc, &mut buf, &mut rate, &mut gaps);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].1, frames_duration(1_687));
        assert_eq!(
            gaps[0].0.as_nanos(),
            1_000_000_000 + (5 * 480 + 1_687) * 1_000_000_000 / i64::from(SAMPLE_RATE)
        );
        assert_eq!(rate.resets, 1);

        // Post-splice duplicate skip absorbs overlapping part of a subsequent packet gap.
        let mut extra = Vec::new();
        buf.commit_matched(200, &mut extra);
        qpc += 100_000 + 125_000; // 600-frame QPC gap minus 200-frame skip = 400-frame net gap
        step(qpc, &mut buf, &mut rate, &mut gaps);
        assert_eq!(gaps.len(), 2);
        assert_eq!(gaps[1].1, frames_duration(400));
    }

    #[test]
    fn default_device_change_keeps_active_microphone_and_invalidates_render() {
        let same: Vec<u16> = "dev-a".encode_utf16().chain(Some(0)).collect();
        let other: Vec<u16> = "dev-b".encode_utf16().chain(Some(0)).collect();
        let mic_state = State::new().unwrap();
        let mic_cb: IMMNotificationClient = Notification {
            state: mic_state.clone(),
            id: "dev-a".encode_utf16().collect(),
            flow: eCapture,
            default: true,
        }
        .into();
        unsafe { mic_cb.OnDefaultDeviceChanged(eCapture, eConsole, PCWSTR(other.as_ptr())) }
            .unwrap();
        assert!(mic_state.check_device().is_ok());
        unsafe { mic_cb.OnDeviceStateChanged(PCWSTR(same.as_ptr()), DEVICE_STATE(0)) }.unwrap();
        assert!(mic_state.check_device().is_err());

        let mic_removed = State::new().unwrap();
        let mic_removed_cb: IMMNotificationClient = Notification {
            state: mic_removed.clone(),
            id: "dev-a".encode_utf16().collect(),
            flow: eCapture,
            default: true,
        }
        .into();
        unsafe { mic_removed_cb.OnDeviceRemoved(PCWSTR(same.as_ptr())) }.unwrap();
        assert!(mic_removed.check_device().is_err());

        let render_state = State::new().unwrap();
        let render_cb: IMMNotificationClient = Notification {
            state: render_state.clone(),
            id: "dev-a".encode_utf16().collect(),
            flow: eRender,
            default: true,
        }
        .into();
        unsafe { render_cb.OnDefaultDeviceChanged(eRender, eConsole, PCWSTR(other.as_ptr())) }
            .unwrap();
        assert!(render_state.check_device().is_err());
    }

    #[test]
    fn default_mic_cache_coalesces_changes_and_rejects_stale_refreshes() {
        let mut cache = DefaultMicCache::new();
        let mic_a = ("dev-a".to_string(), "Mic A".to_string());
        let mic_b = ("dev-b".to_string(), "Mic B".to_string());
        cache.set_if_unchanged(0, Some(mic_a.clone()));
        assert_eq!(cache.current.as_ref(), Some(&mic_a));
        // Duplicate notification for the current default spawns no worker.
        assert!(!cache.note_changed(Some("dev-a")));
        // Switch A -> B starts one worker; switching back to A while refreshing
        // must bump generation instead of short-circuiting on stale `current`.
        assert!(cache.note_changed(Some("dev-b")));
        let gen_b = cache.generation;
        assert!(!cache.note_changed(Some("dev-a")));
        let gen_a = cache.generation;
        assert_ne!(gen_b, gen_a);
        assert!(!cache.finish_refresh(gen_b, Ok(Some(mic_b))));
        assert!(cache.refreshing);
        assert!(cache.finish_refresh(gen_a, Err(anyhow!("transient"))));
        assert!(!cache.refreshing);
        assert_eq!(cache.current.as_ref(), Some(&mic_a));
        // Stale snapshot from before the change is ignored.
        cache.set_if_unchanged(0, None);
        assert_eq!(cache.current.as_ref(), Some(&mic_a));
        // Null/empty id clears immediately without spawning a worker.
        assert!(!cache.note_changed(None));
        assert!(cache.current.is_none());
        assert!(!cache.note_changed(Some("")));
        assert!(cache.current.is_none());
    }
}
