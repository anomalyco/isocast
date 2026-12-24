//! Media Foundation hardware encoders and the last-resort system encoder.

pub(crate) mod probe;

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use isocast_engine::{EncodedVideo, LiveVideoSpec, Time, VideoEncoder};
use isocast_protocol::api::H264Profile;
use parking_lot::{Condvar, Mutex};
use windows::Win32::Foundation::{
    E_INVALIDARG, E_NOTIMPL, E_POINTER, S_OK, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::Win32::System::Variant::{VARIANT, VT_UI4};
use windows::core::{GUID, HRESULT, Interface, PWSTR, Ref, implement};

use crate::convert::Converter;
use crate::encoder::Parameters;
use crate::h264;
use crate::native::{Apartment, Event};
use crate::{EncodeStats, Frame, GraphicsDevice, PixelFormat, VideoEncoding};

const IN_FLIGHT: usize = 8;

/// Unfinished pictures inside the MFT (excluding output already ready for
/// `ProcessOutput`, which is waiting on the caller rather than the encoder).
pub(crate) fn in_flight_count(pending: usize, have_output: u32) -> usize {
    pending.saturating_sub(usize::try_from(have_output).unwrap_or(usize::MAX))
}
const FINISH_WAIT: Duration = Duration::from_secs(5);
// Strictly exceeds inner waits: 5 s finish() drain and up to 6 s software
// convert (2 s) + readback copy (2 s) + staging map (2 s) in convert.rs.
const CALL_WAIT: Duration = Duration::from_secs(10);
// Covers multiple candidates' shared 5 s open_one + probe deadlines.
const OPEN_WAIT: Duration = Duration::from_secs(15);
// Strictly exceeds Session::drop's 5 s finish() drain on a healthy encoder.
const JOIN_WAIT: Duration = Duration::from_secs(7);
// Retired sessions skip finish() and only flush/shut down the transform.
const RETIRE_JOIN_WAIT: Duration = Duration::from_secs(2);
const MAX_DETACHED_WORKERS: usize = 8;
const MAX_OUTPUT_RETRIES: usize = 256;

static DETACHED_WORKERS: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
struct WorkerState {
    exited: bool,
    detached: bool,
}

#[derive(Default)]
struct WorkerLifecycle {
    retired: AtomicBool,
    state: Mutex<WorkerState>,
    changed: Condvar,
}

struct ExitGuard(Arc<WorkerLifecycle>);

impl Drop for ExitGuard {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.exited = true;
        if state.detached {
            DETACHED_WORKERS.fetch_sub(1, Ordering::AcqRel);
        }
        self.0.changed.notify_all();
    }
}

fn check_detached_cap(detached: usize) -> Result<()> {
    if detached >= MAX_DETACHED_WORKERS {
        bail!(
            "encoder.mf: {detached} Media Foundation encoder workers are still stuck in teardown (limit {MAX_DETACHED_WORKERS}); restart the engine"
        );
    }
    Ok(())
}

fn join_or_detach(worker: JoinHandle<()>, lifecycle: &WorkerLifecycle, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut state = lifecycle.state.lock();
    while !state.exited {
        if (timeout.is_zero()
            || lifecycle
                .changed
                .wait_until(&mut state, deadline)
                .timed_out())
            && !state.exited
        {
            lifecycle.retired.store(true, Ordering::Release);
            state.detached = true;
            let count = DETACHED_WORKERS.fetch_add(1, Ordering::AcqRel) + 1;
            drop(state);
            isocast_diagnostics::diagnostic!(
                "warn";
                "MF encoder worker did not exit in time; detached ({count}/{MAX_DETACHED_WORKERS})"
            );
            drop(worker);
            return;
        }
    }
    drop(state);
    let _ = worker.join();
}

enum Output {
    Packet(EncodedVideo),
    /// Non-picture output (stream change, empty sample, or config/SEI).
    Again,
    /// No output is currently available.
    Empty,
}

#[derive(Clone, Copy)]
struct ReceiveState {
    asynchronous: bool,
    have_output: u32,
    pending_empty: bool,
    finishing: bool,
    drain_complete: bool,
    stop_for_input: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReceiveStep {
    Continue,
    Wait(Duration),
    Done,
}

fn next_receive_step(state: ReceiveState, again: bool, remaining: Duration) -> ReceiveStep {
    // Drain already-queued async output credits (and retry sync non-picture
    // outputs such as STREAM_CHANGE or SEI) before checking the timeout or
    // sleeping for a new event.
    if (state.asynchronous && state.have_output > 0) || (!state.asynchronous && again) {
        return ReceiveStep::Continue;
    }
    if remaining.is_zero()
        || !state.asynchronous
        || state.drain_complete
        || (state.pending_empty && !state.finishing)
        || state.stop_for_input
    {
        return ReceiveStep::Done;
    }
    ReceiveStep::Wait(remaining)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MfMode {
    Hardware,
    Software,
}

type Job = Box<dyn FnOnce(&mut Session) + Send>;

/// All COM/MFT operations stay on one private MTA worker, even if the
/// engine moves this handle between its own threads. Software is explicit:
/// it downloads NV12/P010, while hardware receives a DXGI texture sample.
pub struct MfEncoder {
    jobs: Option<mpsc::SyncSender<Job>>,
    worker: Option<JoinHandle<()>>,
    lifecycle: Arc<WorkerLifecycle>,
    call_gate: Mutex<()>,
    timed_out: AtomicBool,
    info: MfEncoderInfo,
    pub(crate) rejected: Vec<String>,
    low_latency: bool,
    recording: bool,
    ready: VecDeque<EncodedVideo>,
    dropped: u64,
    native_dropped: Arc<AtomicU64>,
    in_flight: Arc<AtomicUsize>,
    rate_uncertain: Arc<AtomicBool>,
    decoder_config: Arc<Mutex<Option<Arc<[u8]>>>>,
}

impl MfEncoder {
    /// The file has already sealed the valid prefix and abandoned its input
    /// FIFO. Release the transform via its normal flush/shutdown on its own
    /// apartment; do not try a second EOS/drain for abandoned samples or
    /// queue behind a hung worker call.
    pub(crate) fn retire_failed(&self) {
        self.lifecycle.retired.store(true, Ordering::Release);
    }
    #[cfg(debug_assertions)]
    pub(crate) fn inject_failure(&self, output: bool) -> Result<()> {
        self.call(move |s| {
            s.inject_output = Some(output);
            Ok(())
        })
    }
    pub fn new(device: &GraphicsDevice, spec: &LiveVideoSpec, mode: MfMode) -> Result<Self> {
        Self::with_format(device, spec, mode, VideoEncoding::H264, PixelFormat::Bgra8)
    }

    pub fn with_format(
        device: &GraphicsDevice,
        spec: &LiveVideoSpec,
        mode: MfMode,
        encoding: VideoEncoding,
        input: PixelFormat,
    ) -> Result<Self> {
        Self::open(device, spec, mode, encoding, input, None, None)
    }

    /// Recording at the nearest accepted native MF quality (0..=100), not
    /// macOS quality. `info()` reports both requested and actual quality.
    /// Ignores `spec.bitrate_kbps` and `spec.constant_bitrate`. Providers that
    /// cannot honor quality mode without a bitrate are rejected. Changes to
    /// recording settings, including fps, require opening a new encoder.
    pub fn with_quality(
        device: &GraphicsDevice,
        spec: &LiveVideoSpec,
        mode: MfMode,
        encoding: VideoEncoding,
        input: PixelFormat,
        quality: u32,
    ) -> Result<Self> {
        Self::recording_candidate(device, spec, mode, encoding, input, quality, None)
    }

    pub(crate) fn recording_candidate(
        device: &GraphicsDevice,
        spec: &LiveVideoSpec,
        mode: MfMode,
        encoding: VideoEncoding,
        input: PixelFormat,
        quality: u32,
        probe: Option<probe::Picture>,
    ) -> Result<Self> {
        Self::open(device, spec, mode, encoding, input, Some(quality), probe)
    }

    fn open(
        device: &GraphicsDevice,
        spec: &LiveVideoSpec,
        mode: MfMode,
        encoding: VideoEncoding,
        input: PixelFormat,
        quality: Option<u32>,
        probe: Option<probe::Picture>,
    ) -> Result<Self> {
        encoding.validate(input)?;
        if spec.profile != H264Profile::High && encoding != VideoEncoding::H264 {
            bail!(
                "video.profile: constrained_baseline is an H.264 profile; valid for {encoding:?}: high"
            );
        }
        if let Some(quality) = quality {
            if quality > 100 {
                bail!("video.quality: Media Foundation valid range is 0..=100");
            }
            validate_fps(spec.fps)?;
        } else {
            validate(spec.fps, spec.bitrate_kbps)?;
        }
        if spec.width == 0
            || spec.height == 0
            || !spec.width.is_multiple_of(2)
            || !spec.height.is_multiple_of(2)
            || spec.keyframe_interval == 0
        {
            bail!("video: MF requires positive even dimensions and keyframe_interval >= 1");
        }
        check_detached_cap(DETACHED_WORKERS.load(Ordering::Acquire))?;
        let (tx, rx) = mpsc::sync_channel::<Job>(1);
        device.generation().check()?;
        let owner = device.generation().child("MF encoder worker");
        let (started, startup) = mpsc::sync_channel(1);
        let lifecycle = Arc::new(WorkerLifecycle::default());
        let decoder_config = Arc::new(Mutex::new(None));
        let worker_lifecycle = lifecycle.clone();
        let worker_config = decoder_config.clone();
        let device = device.clone();
        let settings = *spec;
        let worker = std::thread::Builder::new()
            .name("Media Foundation encoder".into())
            .spawn(move || {
                // Declared first so it drops last, after the session, COM
                // apartment, device and generation owner have been released.
                let _exit = ExitGuard(worker_lifecycle.clone());
                let _owner = owner;
                let run =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                        if let Err(error) = crate::native::video_thread() {
                            eprintln!("MF encoder thread priority: {error:#}");
                        }
                        let _apartment = Apartment::new()?;
                        let _runtime = Runtime::new()?;
                        let req = OpenSpec {
                            device: &device,
                            spec: &settings,
                            mode,
                            encoding,
                            input,
                            quality,
                            lifecycle: &worker_lifecycle,
                        };
                        let (mut session, rejected) = Session::open(&req, probe.as_ref())?;
                        drop(probe);
                        session.sync_decoder_config(&worker_config);
                        if started.send(Ok((session.info.clone(), rejected))).is_err() {
                            return Ok(());
                        }
                        while let Ok(job) = rx.recv() {
                            if worker_lifecycle.retired.load(Ordering::Acquire) {
                                break;
                            }
                            job(&mut session);
                        }
                        Ok(())
                    }));
                drop(device);
                drop(rx);
                match run {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        let _ = started.try_send(Err(format!("{error:#}")));
                    }
                    Err(_) => {
                        let _ = started.try_send(Err("MF encoder worker panicked".into()));
                    }
                }
                drop(started);
            })?;
        // Callers such as create_writers and stream/monitor opens run directly
        // on coordinator threads holding ADMISSION; bound startup and cap any
        // detached stuck COM worker via DETACHED_WORKERS.
        let (info, rejected) = match startup.recv_timeout(OPEN_WAIT) {
            Ok(Ok(info)) => info,
            result => {
                let timed_out = matches!(result, Err(mpsc::RecvTimeoutError::Timeout));
                lifecycle.retired.store(true, Ordering::Release);
                drop(tx);
                let wait = if timed_out { Duration::ZERO } else { JOIN_WAIT };
                join_or_detach(worker, &lifecycle, wait);
                bail!(
                    "encoder.mf: {}",
                    match result {
                        Ok(Err(error)) => error,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            format!("worker timed out during startup after {OPEN_WAIT:?}")
                        }
                        _ => "worker stopped during startup".into(),
                    }
                );
            }
        };
        Ok(Self {
            jobs: Some(tx),
            worker: Some(worker),
            lifecycle,
            call_gate: Mutex::new(()),
            timed_out: AtomicBool::new(false),
            info,
            rejected,
            low_latency: spec.low_latency,
            recording: quality.is_some(),
            ready: VecDeque::new(),
            dropped: 0,
            native_dropped: Arc::new(AtomicU64::new(0)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            rate_uncertain: Arc::new(AtomicBool::new(false)),
            decoder_config,
        })
    }

    fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Session) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.call_timeout(CALL_WAIT, f)
    }

    fn call_timeout<T: Send + 'static>(
        &self,
        timeout: Duration,
        f: impl FnOnce(&mut Session) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let _gate = self.call_gate.lock();
        if self.timed_out.load(Ordering::Acquire) {
            bail!("MF encoder worker previously timed out");
        }
        if self.lifecycle.retired.load(Ordering::Acquire) {
            bail!("MF encoder is retired");
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let losses = self.native_dropped.clone();
        let in_flight = self.in_flight.clone();
        let rate_uncertain = self.rate_uncertain.clone();
        let config = self.decoder_config.clone();
        let job: Job = Box::new(move |session| {
            let result = f(session);
            losses.store(session.counts.dropped, Ordering::Release);
            in_flight.store(
                in_flight_count(session.pending.len(), session.have_output),
                Ordering::Release,
            );
            rate_uncertain.store(session.rate_uncertain, Ordering::Release);
            session.sync_decoder_config(&config);
            let _ = tx.send(result);
        });
        match self
            .jobs
            .as_ref()
            .context("MF encoder is closed")?
            .try_send(job)
        {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                self.timed_out.store(true, Ordering::Release);
                self.lifecycle.retired.store(true, Ordering::Release);
                bail!("MF encoder worker is busy with an unresponsive request");
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                bail!("MF encoder worker stopped");
            }
        }
        match rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.timed_out.store(true, Ordering::Release);
                self.lifecycle.retired.store(true, Ordering::Release);
                bail!("MF encoder worker timed out after {timeout:?}");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!("MF encoder worker stopped during a request");
            }
        }
    }

    pub fn info(&self) -> &MfEncoderInfo {
        &self.info
    }
    pub fn try_encode(&mut self, frame: &Frame, pts: Time, keyframe: bool) -> Result<bool> {
        let frame = frame.clone();
        self.call(move |session| {
            session.healthy()?;
            session.validate_frame(&frame, pts)?;
            let result = session.encode(&frame, pts, keyframe);
            if let Err(error) = &result {
                session.failed = Some(format!("{error:#}"));
            }
            result
        })
    }
    pub fn decoder_config(&self) -> Result<Vec<u8>> {
        let cached = self.decoder_config.lock().clone();
        if let Some(config) = cached {
            return Ok(config.to_vec());
        }
        self.call(|session| session.parameters.cached_config())
            .map(|config| config.to_vec())
    }
    pub fn stats(&self) -> Result<EncodeStats> {
        let mut stats = self.call(|session| Ok(session.stats()))?;
        stats.dropped += self.dropped;
        stats.ready_packets = self.ready.len();
        Ok(stats)
    }

    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    pub(crate) fn encode_live(
        &mut self,
        frame: &Frame,
        pts: Time,
        keyframe: bool,
        on_busy: impl FnOnce(),
    ) -> Result<bool> {
        if self.try_encode(frame, pts, keyframe)? {
            return Ok(true);
        }
        on_busy();
        if self.ready.len() < IN_FLIGHT {
            let timeout = if self.low_latency {
                Duration::ZERO
            } else {
                Duration::from_millis(400)
            };
            if let Some(packet) = self.media_call(move |session| {
                let packet = session.receive_until(timeout, true)?;
                // Consuming output can make the MFT request another input,
                // but BeginGetEvent delivers that credit on a work-queue hop.
                // Do not count this brief delivery lag as a dropped frame.
                session.wait_input_credit(Duration::from_millis(2))?;
                Ok(packet)
            })? {
                self.ready.push_back(packet);
            }
            if self.try_encode(frame, pts, keyframe)? {
                return Ok(true);
            }
        }
        self.dropped += 1;
        Ok(false)
    }
    /// Finish encoding and return the remaining packets. On native failure,
    /// completed packets remain available through `receive`, followed by the
    /// sticky encoder error. A worker/RPC failure preserves packets already
    /// queued on this handle, but cannot recover an unsent worker-side prefix.
    pub fn finish(&mut self) -> Result<Vec<EncodedVideo>> {
        let (packets, error) = self.call(|session| {
            let mut packets = Vec::new();
            let error = session.finish(&mut packets).err().map(|error| {
                // Return the completed prefix even when finalization fails;
                // only the error text, never a COM error, crosses the worker.
                let error = format!("{error:#}");
                session.failed.get_or_insert_with(|| error.clone());
                error
            });
            Ok((packets, error))
        })?;
        self.ready.extend(packets);
        if let Some(error) = error {
            bail!("{error}");
        }
        Ok(self.ready.drain(..).collect())
    }

    fn media_call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Session) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.media_call_timeout(CALL_WAIT, f)
    }

    fn media_call_timeout<T: Send + 'static>(
        &self,
        timeout: Duration,
        f: impl FnOnce(&mut Session) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.call_timeout(timeout, move |session| {
            session.healthy()?;
            let result = f(session);
            if let Err(error) = &result {
                session.failed = Some(format!("{error:#}"));
            }
            result
        })
    }
}

impl VideoEncoder for MfEncoder {
    type Frame = Frame;
    fn encode(&mut self, frame: &Frame, pts: Time, keyframe: bool) -> Result<()> {
        self.encode_live(frame, pts, keyframe, || {})?;
        Ok(())
    }
    fn receive(&mut self) -> Result<Option<EncodedVideo>> {
        self.receive_timeout(Duration::ZERO)
    }
    fn receive_timeout(&mut self, timeout: Duration) -> Result<Option<EncodedVideo>> {
        if let Some(packet) = self.ready.pop_front() {
            return Ok(Some(packet));
        }
        let rpc_timeout = timeout
            .checked_add(CALL_WAIT)
            .filter(|wait| Instant::now().checked_add(*wait).is_some())
            .context("MF receive timeout too large")?;
        self.media_call_timeout(rpc_timeout, move |session| session.receive(timeout))
    }
    fn dropped(&self) -> u64 {
        self.dropped + self.native_dropped.load(Ordering::Acquire)
    }
    fn rate_uncertain(&self) -> bool {
        self.rate_uncertain.load(Ordering::Acquire)
    }
    fn set_rate(&mut self, fps: u32, bitrate_kbps: u32) -> Result<()> {
        if self.recording {
            bail!("encoder.mf: recording settings cannot change; open a new encoder");
        }
        let bits = validate(fps, bitrate_kbps)?;
        self.call(move |session| session.set_rate(fps, bits))
    }
}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        self.jobs.take();
        if let Some(worker) = self.worker.take() {
            let timeout = if self.timed_out.load(Ordering::Acquire) {
                Duration::ZERO
            } else if self.lifecycle.retired.load(Ordering::Acquire) {
                RETIRE_JOIN_WAIT
            } else {
                JOIN_WAIT
            };
            join_or_detach(worker, &self.lifecycle, timeout);
        }
    }
}

struct Activation(IMFActivate, Option<isocast_surfaces::generation::Owner>);
impl Drop for Activation {
    fn drop(&mut self) {
        if unsafe { self.0.ShutdownObject() }.is_err_and(|e| e.code() != MF_E_SHUTDOWN)
            && let Some(owner) = self.1.take()
        {
            // An activated encoder whose shutdown failed has not retired.
            owner.quarantine();
        }
    }
}

struct EventState {
    wake: Arc<Event>,
    result: Mutex<Option<EventResult>>,
    stopping: AtomicBool,
}

struct EventResult(IMFAsyncResult);

// SAFETY: the MF event callback and our encoder worker run in the process
// MTA. Moving the result within that apartment needs no COM marshaling. It
// is transferred under the mutex and consumed only by EndGetEvent on the
// worker, never exposed to a caller's potentially different apartment.
unsafe impl Send for EventResult {}

#[implement(IMFAsyncCallback)]
struct EventCallback {
    state: Arc<EventState>,
}
impl IMFAsyncCallback_Impl for EventCallback_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Invoke(&self, result: Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        let mut pending = self.state.result.lock();
        if !self.state.stopping.load(Ordering::Acquire) {
            *pending = Some(EventResult(
                result
                    .as_ref()
                    .ok_or_else(|| windows::core::Error::from_hresult(E_POINTER))?
                    .clone(),
            ));
            self.state.wake.signal();
        }
        Ok(())
    }
}

struct Events {
    generator: IMFMediaEventGenerator,
    callback: IMFAsyncCallback,
    state: Arc<EventState>,
}
impl Events {
    fn new(transform: &IMFTransform, wake: Arc<Event>) -> Result<Self> {
        let generator: IMFMediaEventGenerator = transform.cast()?;
        let state = Arc::new(EventState {
            wake,
            result: Mutex::new(None),
            stopping: AtomicBool::new(false),
        });
        let callback = EventCallback {
            state: state.clone(),
        }
        .into();
        unsafe { generator.BeginGetEvent(&callback, None) }?;
        Ok(Self {
            generator,
            callback,
            state,
        })
    }
    fn next(&self, timeout: Duration) -> Result<Option<IMFMediaEvent>> {
        if self.state.result.lock().is_none() && !timeout.is_zero() {
            wait(&self.state.wake, timeout)?;
        }
        let Some(result) = self.state.result.lock().take() else {
            return Ok(None);
        };
        let event = unsafe { self.generator.EndGetEvent(&result.0) }?;
        unsafe { self.generator.BeginGetEvent(&self.callback, None) }?;
        Ok(Some(event))
    }
    fn stop(&self) {
        let mut result = self.state.result.lock();
        self.state.stopping.store(true, Ordering::Release);
        result.take();
    }
}
impl Drop for Events {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Slot {
    texture: ID3D11Texture2D,
    free: AtomicBool,
    _device: GraphicsDevice,
}
#[implement(IMFAsyncCallback)]
struct Released {
    slot: Arc<Slot>,
    wake: Arc<Event>,
    _owner: isocast_surfaces::generation::Owner,
}
impl IMFAsyncCallback_Impl for Released_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Invoke(&self, _: Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        self.slot.free.store(true, Ordering::Release);
        self.wake.signal();
        Ok(())
    }
}

struct Pending {
    pts: Time,
    sample_time: i64,
    submitted: Instant,
    _sample: IMFSample,
    _owner: isocast_surfaces::generation::Owner,
}

struct Session {
    #[cfg(debug_assertions)]
    inject_output: Option<bool>,
    activation: Activation,
    transform: IMFTransform,
    codec: ICodecAPI,
    _manager: Option<IMFDXGIDeviceManager>,
    events: Option<Events>,
    wake: Arc<Event>,
    converter: Converter,
    device: GraphicsDevice,
    slots: Vec<Arc<Slot>>,
    info: MfEncoderInfo,
    output_info: MFT_OUTPUT_STREAM_INFO,
    output_buffer: Option<(u32, u32, IMFMediaBuffer)>,
    parameters: Parameters,
    input: PixelFormat,
    size: (u32, u32),
    fps: u32,
    bits: u32,
    constant_bitrate: bool,
    rate_uncertain: bool,
    recording: bool,
    lifecycle: Arc<WorkerLifecycle>,
    need_input: u32,
    have_output: u32,
    drain_complete: bool,
    finishing: bool,
    finished: bool,
    opened: bool,
    deadline: Option<Instant>,
    pending: VecDeque<Pending>,
    last_pts: Option<Time>,
    counts: EncodeStats,
    failed: Option<String>,
}

struct OpenSpec<'a> {
    device: &'a GraphicsDevice,
    spec: &'a LiveVideoSpec,
    mode: MfMode,
    encoding: VideoEncoding,
    input: PixelFormat,
    quality: Option<u32>,
    lifecycle: &'a Arc<WorkerLifecycle>,
}

impl Session {
    fn open(req: &OpenSpec<'_>, probe: Option<&probe::Picture>) -> Result<(Self, Vec<String>)> {
        let (device, mode, encoding) = (req.device, req.mode, req.encoding);
        #[cfg(debug_assertions)]
        let (spec, input) = (req.spec, req.input);
        let mut failures = Vec::new();
        let hardware = mode == MfMode::Hardware;
        let activations = candidates(hardware, hardware.then(|| device.adapter_luid()), encoding)?;
        let choices = activations.iter().map(|a| (a.clone(), probe));
        // Hosted WARP has only one working encoder. Prepend a separate real
        // activation of that MFT with bad input, then try the untouched list.
        #[cfg(debug_assertions)]
        let bad = if mode == MfMode::Software
            && let Some(probe) = probe
            && !activations.is_empty()
            && std::env::var_os("ISOCAST_TEST_BAD_PROBE_PICTURE").is_some()
        {
            Some(
                probe.with_frame(crate::TexturePool::new(device.clone()).probe_frame(
                    spec.width,
                    spec.height,
                    input,
                    [0, 0],
                )?),
            )
        } else {
            None
        };
        #[cfg(debug_assertions)]
        let choices = bad
            .as_ref()
            .map(|black| (activations[0].clone(), Some(black)))
            .into_iter()
            .chain(choices);
        for (activation, probe) in choices {
            if req.lifecycle.retired.load(Ordering::Acquire) {
                bail!("MF encoder startup was cancelled");
            }
            let label = name(&activation).unwrap_or_else(|_| "unnamed MFT".into());
            let deadline = Instant::now() + FINISH_WAIT;
            match Self::open_one(req, (Activation(activation, None), label.clone()), deadline)
                .and_then(|mut session| {
                    if let Some(frame) = probe {
                        match session.probe(frame, deadline) {
                            Ok(note) => session.info.pixel_check_skipped = note,
                            Err(error) => {
                                // Skip a second drain in Session::drop for a rejected candidate.
                                session.opened = false;
                                return Err(error);
                            }
                        }
                    }
                    Ok(session)
                }) {
                Ok(session) => return Ok((session, failures)),
                Err(error) => failures.push(format!("{label}: {error:#}")),
            }
        }
        bail!(
            "no usable {mode:?} Media Foundation {encoding:?} encoder{}",
            if failures.is_empty() {
                " is installed".into()
            } else {
                format!(": {}", failures.join("; "))
            }
        )
    }

    fn open_one(
        req: &OpenSpec<'_>,
        candidate: (Activation, String),
        deadline: Instant,
    ) -> Result<Self> {
        let OpenSpec {
            device,
            spec,
            mode,
            encoding,
            input: pixel_format,
            quality,
            lifecycle,
        } = *req;
        let (mut activation, label) = candidate;
        unsafe {
            let transform: IMFTransform = activation
                .0
                .ActivateObject()
                .context("activate video encoder IMFTransform")?;
            activation.1 = Some(device.generation().child("MF encoder activation"));
            let attrs = transform
                .GetAttributes()
                .context("get video encoder attributes")?;
            let asynchronous = attribute(&attrs, &MF_TRANSFORM_ASYNC)? != 0;
            let d3d11 = attribute(&attrs, &MF_SA_D3D11_AWARE)? != 0;
            if asynchronous {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            }
            let (mut inputs, mut outputs) = (0, 0);
            transform.GetStreamCount(&mut inputs, &mut outputs)?;
            if inputs != 1 || outputs != 1 {
                bail!("video encoder must expose one input and one output stream");
            }
            let (mut input, mut output) = ([0], [0]);
            if let Err(error) = transform.GetStreamIDs(&mut input, &mut output)
                && error.code() != E_NOTIMPL
            {
                return Err(error.into());
            }
            if input[0] != 0 || output[0] != 0 {
                bail!("video encoder has unsupported nonzero stream ids");
            }
            let manager = if mode == MfMode::Hardware {
                if !asynchronous || !d3d11 {
                    bail!(
                        "hardware transform must support async D3D11 texture input; no hidden CPU fallback"
                    );
                }
                let mut token = 0;
                let mut manager = None;
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                let manager = manager.context("MF returned no DXGI device manager")?;
                manager.ResetDevice(device.raw(), token)?;
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
                Some(manager)
            } else {
                None
            };
            let codec: ICodecAPI = transform.cast().context("query video encoder ICodecAPI")?;
            let b_picture_control =
                is_supported(&codec, &CODECAPI_AVEncMPVDefaultBPictureCount) == S_OK;
            if b_picture_control {
                set(
                    &codec,
                    &CODECAPI_AVEncMPVDefaultBPictureCount,
                    VARIANT::from(0u32),
                )
                .context("disable B-frame reordering")?;
            }
            set(&codec, &CODECAPI_AVLowLatencyMode, VARIANT::from(true))
                .context("enable low-latency encoding")?;
            let baseline = spec.profile == H264Profile::ConstrainedBaseline;
            if encoding == VideoEncoding::H264
                && is_supported(&codec, &CODECAPI_AVEncH264CABACEnable) == S_OK
            {
                set(
                    &codec,
                    &CODECAPI_AVEncH264CABACEnable,
                    VARIANT::from(!baseline),
                )
                .context(if baseline {
                    "disable CABAC for Constrained Baseline"
                } else {
                    "enable CABAC"
                })?;
            }
            if let Some(quality) = quality {
                set_required(
                    &codec,
                    &CODECAPI_AVEncCommonRateControlMode,
                    eAVEncCommonRateControlMode_Quality.0 as u32,
                    "rate control mode",
                )?;
                set_required(&codec, &CODECAPI_AVEncCommonQuality, quality, "quality")?;
            } else {
                set(
                    &codec,
                    &CODECAPI_AVEncCommonRateControlMode,
                    VARIANT::from(if spec.constant_bitrate { 0u32 } else { 1u32 }),
                )?;
            }
            set(
                &codec,
                &CODECAPI_AVEncMPVGOPSize,
                VARIANT::from(spec.keyframe_interval),
            )?;
            let bits = if quality.is_none() {
                let bits = validate(spec.fps, spec.bitrate_kbps)?;
                set(
                    &codec,
                    &CODECAPI_AVEncCommonMeanBitRate,
                    VARIANT::from(bits),
                )?;
                if !spec.constant_bitrate {
                    set(&codec, &CODECAPI_AVEncCommonMaxBitRate, VARIANT::from(bits))?;
                }
                Some(bits)
            } else {
                None
            };
            // Constrained Baseline: the explicit value where the provider
            // takes it, else plain Baseline. Either way the SPS and PPS it
            // makes are checked (66 + constraint_set1, CAVLC); never High.
            let profiles: &[u32] = match encoding {
                VideoEncoding::H264 if baseline => &[
                    eAVEncH264VProfile_ConstrainedBase.0 as u32,
                    eAVEncH264VProfile_Base.0 as u32,
                ],
                VideoEncoding::H264 => &[eAVEncH264VProfile_High.0 as u32],
                VideoEncoding::Hevc => &[eAVEncH265VProfile_Main_420_8.0 as u32],
                VideoEncoding::Hevc10 => &[eAVEncH265VProfile_Main_420_10.0 as u32],
            };
            let mut output = None;
            let mut refused = Vec::new();
            for &profile in profiles {
                let candidate = media_type(spec, subtype(encoding))?;
                if let Some(bits) = bits {
                    candidate.SetUINT32(&MF_MT_AVG_BITRATE, bits)?;
                }
                candidate.SetUINT32(&MF_MT_VIDEO_PROFILE, profile)?;
                match transform.SetOutputType(0, &candidate, 0) {
                    Ok(()) => {
                        output = Some(candidate);
                        break;
                    }
                    Err(error) => refused.push(format!("profile {profile}: {error}")),
                }
            }
            let Some(output) = output else {
                let what = if quality.is_some() {
                    "MF recording provider rejected quality output without MF_MT_AVG_BITRATE"
                } else if baseline {
                    "video.profile: this MF provider refused Constrained Baseline output"
                } else {
                    "set MF output type"
                };
                bail!("{what} ({})", refused.join("; "));
            };
            let bytes_per_pixel = if encoding.bit_depth() == 10 { 2 } else { 1 };
            let input = media_type(
                spec,
                if bytes_per_pixel == 2 {
                    MFVideoFormat_P010
                } else {
                    MFVideoFormat_NV12
                },
            )?;
            input.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
            input.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
            input.SetUINT32(
                &MF_MT_DEFAULT_STRIDE,
                spec.width
                    .checked_mul(bytes_per_pixel)
                    .context("video stride overflow")?,
            )?;
            input.SetUINT32(
                &MF_MT_SAMPLE_SIZE,
                spec.width
                    .checked_mul(spec.height)
                    .and_then(|n| n.checked_mul(3))
                    .and_then(|n| n.checked_mul(bytes_per_pixel))
                    .map(|n| n / 2)
                    .context("video dimensions overflow")?,
            )?;
            transform.SetInputType(0, &input, 0)?;
            let actual_quality = quality
                .map(|quality| negotiate_quality(&transform, &codec, &output, &input, quality))
                .transpose()?;
            let wake = Arc::new(Event::new()?);
            let events = if asynchronous {
                Some(Events::new(&transform, wake.clone())?)
            } else {
                None
            };
            let convert = if mode == MfMode::Hardware {
                Converter::with_format
            } else {
                Converter::for_software
            };
            let converter = convert(
                device,
                spec.width,
                spec.height,
                spec.fps,
                pixel_format,
                encoding.bit_depth(),
            )
            .context("create video encoder input converter")?;
            let output_info = transform.GetOutputStreamInfo(0)?;
            let mut session = Self {
                activation,
                transform,
                codec,
                _manager: manager,
                events,
                wake,
                converter,
                device: device.clone(),
                slots: Vec::new(),
                info: MfEncoderInfo {
                    pixel_check_skipped: None,
                    name: label,
                    hardware: mode == MfMode::Hardware,
                    asynchronous,
                    d3d11,
                    b_picture_control,
                    encoding,
                    requested_quality: quality,
                    quality: actual_quality,
                },
                output_info,
                output_buffer: None,
                parameters: Parameters::new(encoding, spec.profile),
                input: pixel_format,
                size: (spec.width, spec.height),
                fps: spec.fps,
                bits: bits.unwrap_or(0),
                constant_bitrate: spec.constant_bitrate,
                rate_uncertain: false,
                recording: quality.is_some(),
                lifecycle: lifecycle.clone(),
                need_input: 0,
                have_output: 0,
                drain_complete: false,
                finishing: false,
                finished: false,
                opened: false,
                deadline: None,
                pending: VecDeque::new(),
                last_pts: None,
                counts: EncodeStats::default(),
                failed: None,
                #[cfg(debug_assertions)]
                inject_output: None,
            };
            session.sequence_header()?;
            session
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            session
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            if session.info.asynchronous {
                while session.need_input == 0 {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        bail!("MF encoder did not request its first input within 5 seconds");
                    }
                    session.events(left)?;
                }
            }
            if let Some(quality) = session.info.quality {
                let actual = read_quality(&session.codec)?;
                if actual != quality {
                    bail!(
                        "MF recording quality: selected {quality}, provider returned {actual} after streaming began"
                    );
                }
            }
            session.opened = true;
            Ok(session)
        }
    }

    fn sequence_header(&mut self) -> Result<()> {
        let ty = unsafe { self.transform.GetOutputCurrentType(0) }?;
        let size = match unsafe { ty.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) } {
            Ok(size) => size,
            Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if size == 0 {
            return Ok(());
        }
        if size > 65536 {
            bail!("MF video configuration is too large");
        }
        let mut bytes = vec![0; size as usize];
        unsafe { ty.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut bytes, None) }?;
        if self.info.encoding == VideoEncoding::H264 {
            // Preserve the H.264 path's tolerance for incomplete open-time
            // headers; in-band SPS/PPS can complete them before output.
            let sets = h264::parameters(&h264::annex_b(&bytes)?);
            if sets.sps.is_empty() || sets.pps.is_empty() {
                return Ok(());
            }
        }
        self.parameters.headers(&bytes)?;
        Ok(())
    }

    fn probe(&mut self, picture: &probe::Picture, deadline: Instant) -> Result<Option<String>> {
        use crate::encoder::{PROBE_FRAMES, check_probe_packet, probe_pts};
        let frame = &picture.frame;
        let mut received = 0;
        let mut idr = Vec::new();
        for index in 0..PROBE_FRAMES {
            let pts = probe_pts(index, self.fps);
            self.validate_frame(frame, pts)?;
            while !self.encode(frame, pts, index == 0)? {
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "MF preflight: timed out submitting picture {index}"
                );
                if let Some(packet) = self.receive(Duration::from_millis(1))? {
                    check_probe_packet(&packet, received, self.fps)?;
                    if received == 0 {
                        idr = packet.data;
                    }
                    received += 1;
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        // Even a low-latency MFT may buffer its last picture. Drain the test
        // stream and start a new one on the same activated transform. No
        // pending sample, PTS or counter is carried into the take.
        let mut tail = Vec::new();
        self.deadline = Some(deadline);
        self.finish(&mut tail)?;
        for packet in tail {
            check_probe_packet(&packet, received, self.fps)?;
            if received == 0 {
                idr = packet.data;
            }
            received += 1;
        }
        anyhow::ensure!(
            received == PROBE_FRAMES,
            "MF preflight: received {received}/{PROBE_FRAMES} access units"
        );
        let provider = unsafe { self.activation.0.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) }
            .ok()
            .map(|class| probe::Provider::Mf {
                class,
                hardware: self.info.hardware,
                quality: self.info.quality,
            });
        let pixel_note = picture.check(&self.parameters, &idr, self.fps, provider)?;
        // Drain any already-queued pre-drain NeedInput while finishing is still
        // true, then zero credits before starting the take's stream.
        self.events(Duration::ZERO)?;
        self.finished = false;
        self.finishing = false;
        self.drain_complete = false;
        self.need_input = 0;
        self.last_pts = None;
        self.counts = EncodeStats::default();
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        self.wait_input_credit(deadline.saturating_duration_since(Instant::now()))?;
        anyhow::ensure!(
            !self.info.asynchronous || self.need_input > 0,
            "MF preflight: no input credit for take after drain"
        );
        self.deadline = None;
        Ok(pixel_note)
    }

    fn events(&mut self, timeout: Duration) -> Result<()> {
        let Some(events) = &self.events else {
            return Ok(());
        };
        let mut timeout = timeout;
        for _ in 0..256 {
            let Some(event) = events.next(timeout)? else {
                return Ok(());
            };
            timeout = Duration::ZERO;
            unsafe {
                event.GetStatus()?.ok()?;
            }
            match unsafe { event.GetType() }? as i32 {
                n if n == METransformNeedInput.0 => {
                    if !self.finishing {
                        self.need_input = self
                            .need_input
                            .checked_add(1)
                            .context("MF input-credit overflow")?;
                    }
                }
                n if n == METransformHaveOutput.0 => {
                    self.have_output = self
                        .have_output
                        .checked_add(1)
                        .context("MF output-credit overflow")?
                }
                n if n == METransformDrainComplete.0 => self.drain_complete = true,
                _ => {}
            }
        }
        bail!("MF encoder emitted an unbounded event burst")
    }

    fn wait_input_credit(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        while self.info.asynchronous && self.need_input == 0 && self.pending.len() < IN_FLIGHT {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            self.events(left)?;
        }
        Ok(())
    }

    fn validate_frame(&self, frame: &Frame, pts: Time) -> Result<()> {
        if self.finishing {
            bail!("MF encoder has begun finishing");
        }
        if pts.as_nanos() < 0 || self.last_pts.is_some_and(|last| pts <= last) {
            bail!("video.pts: must be nonnegative and increase between accepted frames");
        }
        if self.size != (frame.width(), frame.height()) || !self.device.owns(frame) {
            bail!("video.frame: must match the MF encoder size and D3D11 device");
        }
        if frame.pixel_format() != self.input {
            bail!(
                "video.input: MF requires {:?}, got {:?}",
                self.input,
                frame.pixel_format()
            );
        }
        Ok(())
    }

    fn encode(&mut self, frame: &Frame, pts: Time, keyframe: bool) -> Result<bool> {
        self.events(Duration::ZERO)?;
        if self.pending.len() >= IN_FLIGHT || (self.info.asynchronous && self.need_input == 0) {
            return Ok(false);
        }
        let slot = match self
            .slots
            .iter()
            .find(|slot| slot.free.load(Ordering::Acquire))
        {
            Some(slot) => slot.clone(),
            None if self.slots.len() == IN_FLIGHT => return Ok(false),
            None => {
                let slot = Arc::new(Slot {
                    texture: self.converter.create_texture()?,
                    free: AtomicBool::new(true),
                    _device: self.device.clone(),
                });
                self.slots.push(slot.clone());
                slot
            }
        };
        let submitted = Instant::now();
        self.converter.convert(frame, &slot.texture)?;
        let buffer = if self.info.hardware {
            unsafe {
                let buffer =
                    MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &slot.texture, 0, false)?;
                let surface: IMF2DBuffer =
                    buffer.cast().context("query MF DXGI surface IMF2DBuffer")?;
                let length = surface
                    .GetContiguousLength()
                    .context("query MF DXGI surface contiguous length")?;
                buffer.SetCurrentLength(length)?;
                buffer
            }
        } else {
            // The sole CPU pixel download path is explicitly labelled software.
            let bytes = self.converter.readback(&slot.texture)?;
            let buffer = unsafe { MFCreateMemoryBuffer(bytes.len() as u32) }?;
            let mut data = std::ptr::null_mut();
            unsafe {
                buffer.Lock(&mut data, None, None)?;
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
                buffer.Unlock()?;
                buffer.SetCurrentLength(bytes.len() as u32)?;
            }
            buffer
        };
        let tracked = unsafe { MFCreateTrackedSample() }?;
        let sample: IMFSample = tracked.cast()?;
        let sample_owner = self.device.generation().child("MF in-flight sample");
        let sample_time = pts.as_nanos() / 100;
        unsafe {
            sample.SetUnknown(
                &isocast_surfaces::generation::RECEIPT_ID,
                &sample_owner.native_receipt(),
            )?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(sample_time)?;
            sample.SetSampleDuration(10_000_000 / i64::from(self.fps))?;
            // Gate on IsSupported only for implicit frame 0; never silently
            // drop an explicit keyframe request (Cover/segment boundary).
            if keyframe
                || (self.last_pts.is_none()
                    && is_supported(&self.codec, &CODECAPI_AVEncVideoForceKeyFrame) == S_OK)
            {
                set(
                    &self.codec,
                    &CODECAPI_AVEncVideoForceKeyFrame,
                    VARIANT::from(1u32),
                )?;
            }
            if self.info.hardware {
                let callback: IMFAsyncCallback = Released {
                    slot: slot.clone(),
                    wake: self.wake.clone(),
                    _owner: self.device.generation().child("MF tracked GPU sample"),
                }
                .into();
                // Only the sample's final native release makes a GPU slot free,
                // not merely a matching output packet arriving.
                slot.free.store(false, Ordering::Release);
                if let Err(error) = tracked.SetAllocator(&callback, None) {
                    slot.free.store(true, Ordering::Release);
                    return Err(error.into());
                }
            }
            #[cfg(debug_assertions)]
            if self.inject_output == Some(false) {
                self.inject_output = None;
                bail!("injected MF ProcessInput failure before native submission");
            }
            match self.transform.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(error) if error.code() == MF_E_NOTACCEPTING => return Ok(false),
                Err(error) => return Err(error).context("MF ProcessInput"),
            }
        }
        if self.info.asynchronous {
            self.need_input -= 1;
        }
        self.pending.push_back(Pending {
            _owner: sample_owner,
            pts,
            sample_time,
            submitted,
            _sample: sample,
        });
        self.counts.accepted += 1;
        self.counts.last_submit_latency = submitted.elapsed();
        self.last_pts = Some(pts);
        Ok(true)
    }

    fn output(&mut self) -> Result<Output> {
        if self.info.asynchronous && self.have_output == 0 {
            return Ok(Output::Empty);
        }
        #[cfg(debug_assertions)]
        if self.inject_output == Some(true) && !self.pending.is_empty() {
            self.inject_output = None;
            bail!("injected MF ProcessOutput failure with accepted input pending");
        }
        let supplied = self.output_info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)
            != 0;
        let sample = if supplied {
            None
        } else {
            let size = self.output_info.cbSize;
            if size == 0 || size as usize > h264::MAX_PACKET {
                bail!("MF output buffer size {size} is invalid");
            }
            // Reuse the caller-allocated media buffer across calls (including
            // NEED_MORE_INPUT), pairing it with a fresh IMFSample so no stale
            // timestamp or sample extension leaks from an earlier picture.
            let alignment = self.output_info.cbAlignment;
            let buffer = match &self.output_buffer {
                Some((cap, align, buffer)) if *cap == size && *align == alignment => {
                    unsafe { buffer.SetCurrentLength(0) }?;
                    buffer.clone()
                }
                _ => {
                    let buffer = unsafe {
                        if alignment > 1 && alignment.is_power_of_two() {
                            MFCreateAlignedMemoryBuffer(size, alignment - 1)?
                        } else {
                            MFCreateMemoryBuffer(size)?
                        }
                    };
                    self.output_buffer = Some((size, alignment, buffer.clone()));
                    buffer
                }
            };
            let sample = unsafe { MFCreateSample() }?;
            unsafe { sample.AddBuffer(&buffer) }?;
            Some(sample)
        };
        let mut output = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        let mut status = 0;
        let result = unsafe {
            self.transform
                .ProcessOutput(0, std::slice::from_mut(&mut output), &mut status)
        };
        let sample = unsafe { ManuallyDrop::take(&mut output.pSample) };
        drop(unsafe { ManuallyDrop::take(&mut output.pEvents) });
        if self.info.asynchronous {
            self.have_output -= 1;
        }
        match result {
            Err(error)
                if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT && !self.info.asynchronous =>
            {
                if self.finishing {
                    self.drain_complete = true;
                }
                return Ok(Output::Empty);
            }
            Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                let ty = unsafe { self.transform.GetOutputAvailableType(0, 0) }?;
                unsafe { self.transform.SetOutputType(0, &ty, 0) }?;
                self.output_info = unsafe { self.transform.GetOutputStreamInfo(0) }?;
                self.output_buffer = None;
                self.sequence_header()?;
                return Ok(Output::Again);
            }
            Err(error) => return Err(error).context("MF ProcessOutput"),
            Ok(()) => {}
        }
        let Some(sample) = sample else {
            return Ok(Output::Again);
        };
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }?;
        let mut data = std::ptr::null_mut();
        let mut length = 0;
        unsafe { buffer.Lock(&mut data, None, Some(&mut length)) }?;
        let packet = if data.is_null() || length == 0 || length as usize > h264::MAX_PACKET {
            Err(anyhow!("MF returned invalid encoded packet size {length}"))
        } else {
            self.parameters.packet(
                unsafe { std::slice::from_raw_parts(data, length as usize) },
                self.pending
                    .front()
                    .map_or(Time::from_nanos(0), |pending| pending.pts),
            )
        };
        unsafe { buffer.Unlock() }?;
        // Hardware MFTs may emit configuration/SEI separately from a picture.
        // Such a sample need not have a timestamp and consumes no input.
        let Some(packet) = packet? else {
            return Ok(Output::Again);
        };
        let at = unsafe { sample.GetSampleTime() }?;
        let pending = self
            .pending
            .front()
            .context("MF returned a picture without an input")?;
        if at != pending.sample_time {
            bail!(
                "MF reordered or changed a picture timestamp: expected {}, got {at}",
                pending.sample_time
            );
        }
        if let Ok(dts) = unsafe { sample.GetUINT64(&MFSampleExtension_DecodeTimestamp) }
            && dts as i64 != at
        {
            bail!("MF encoder returned reordered pictures");
        }
        let pending = self.pending.pop_front().expect("checked above");
        self.counts.last_receive_latency = pending.submitted.elapsed();
        self.counts.completed += 1;
        Ok(Output::Packet(packet))
    }

    fn can_accept_input(&self) -> bool {
        self.pending.len() < IN_FLIGHT
            && (!self.info.asynchronous || self.need_input > 0)
            && (self.slots.len() < IN_FLIGHT
                || self
                    .slots
                    .iter()
                    .any(|slot| slot.free.load(Ordering::Acquire)))
    }

    fn sync_decoder_config(&mut self, shared: &Mutex<Option<Arc<[u8]>>>) {
        let next = self.parameters.cached_config().ok();
        let mut slot = shared.lock();
        let same = match (&*slot, &next) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same {
            *slot = next;
        }
    }

    fn receive(&mut self, timeout: Duration) -> Result<Option<EncodedVideo>> {
        self.receive_until(timeout, false)
    }

    fn receive_until(
        &mut self,
        timeout: Duration,
        stop_on_input_ready: bool,
    ) -> Result<Option<EncodedVideo>> {
        let began = Instant::now();
        let mut non_picture = 0usize;
        loop {
            self.events(Duration::ZERO)?;
            let again = match self.output()? {
                Output::Packet(packet) => return Ok(Some(packet)),
                Output::Again => {
                    non_picture += 1;
                    if non_picture >= MAX_OUTPUT_RETRIES {
                        bail!(
                            "MF encoder emitted {MAX_OUTPUT_RETRIES} consecutive non-picture outputs"
                        );
                    }
                    true
                }
                Output::Empty => false,
            };
            let state = ReceiveState {
                asynchronous: self.info.asynchronous,
                have_output: self.have_output,
                pending_empty: self.pending.is_empty(),
                finishing: self.finishing,
                drain_complete: self.drain_complete,
                stop_for_input: stop_on_input_ready && self.can_accept_input(),
            };
            match next_receive_step(state, again, timeout.saturating_sub(began.elapsed())) {
                ReceiveStep::Continue => {}
                ReceiveStep::Wait(remaining) => self.events(remaining)?,
                ReceiveStep::Done => return Ok(None),
            }
        }
    }

    fn set_bitrate(&mut self, current: u32, target: u32) -> Result<()> {
        if self.constant_bitrate {
            set(
                &self.codec,
                &CODECAPI_AVEncCommonMeanBitRate,
                VARIANT::from(target),
            )?;
            self.bits = target;
            return Ok(());
        }
        let (first, second) = vbr_bitrate_order(current, target);
        set(&self.codec, first, VARIANT::from(target))?;
        if let Err(error) = set(&self.codec, second, VARIANT::from(target)) {
            if set(&self.codec, first, VARIANT::from(current)).is_err() {
                self.rate_uncertain = true;
            }
            return Err(error);
        }
        self.bits = target;
        Ok(())
    }

    fn set_rate(&mut self, fps: u32, bits: u32) -> Result<()> {
        if self.recording {
            bail!("encoder.mf: recording settings cannot change; open a new encoder");
        }
        self.healthy()?;
        if self.finishing {
            bail!("MF encoder has begun finishing");
        }
        let old_bits = self.bits;
        if bits != old_bits || self.rate_uncertain {
            self.set_bitrate(old_bits, bits)?;
            self.rate_uncertain = false;
        }
        if fps != self.fps {
            if let Err(error) = set(
                &self.codec,
                &CODECAPI_AVEncVideoOutputFrameRate,
                VARIANT::from((u64::from(fps) << 32) | 1),
            )
            .context("MF encoder does not support a live frame-rate change")
            {
                if bits != old_bits && self.set_bitrate(bits, old_bits).is_err() {
                    self.rate_uncertain = true;
                }
                return Err(error);
            }
            self.fps = fps;
        }
        Ok(())
    }

    fn stats(&self) -> EncodeStats {
        EncodeStats {
            in_flight: self.pending.len(),
            ..self.counts
        }
    }

    fn healthy(&self) -> Result<()> {
        if let Some(error) = &self.failed {
            bail!("MF encoder failed: {error}");
        }
        Ok(())
    }

    fn finish(&mut self, packets: &mut Vec<EncodedVideo>) -> Result<()> {
        if self.finished {
            return self.healthy();
        }
        let deadline = *self
            .deadline
            .get_or_insert_with(|| Instant::now() + FINISH_WAIT);
        if !self.finishing {
            unsafe {
                self.transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
                self.transform
                    .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
            }
            self.finishing = true;
            self.need_input = 0;
        }
        while !self.drain_complete || self.have_output > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("MF encoder did not drain within 5 seconds");
            }
            if let Some(packet) = self.receive(left)? {
                packets.push(packet);
            }
        }
        if !self.pending.is_empty() {
            let count = self.pending.len();
            self.counts.dropped += count as u64;
            self.pending.clear();
            self.failed = Some(format!("MF drain lost {count} submitted pictures"));
        }
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0)
        }?;
        self.finished = true;
        self.healthy()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Skip draining rejected startup candidates, failed sessions, and
        // retired or timed-out workers so teardown shuts down directly.
        if self.opened
            && self.failed.is_none()
            && !self.lifecycle.retired.load(Ordering::Acquire)
            && let Err(error) = self.finish(&mut Vec::new())
        {
            eprintln!("MF encoder teardown: {error:#}");
        }
        if let Some(events) = &self.events {
            events.stop();
        }
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        // Activation shutdown cancels the event subscription. Tracked samples
        // retain their private texture/device until all native users release.
        let _ = &self.activation;
    }
}

fn validate_fps(fps: u32) -> Result<()> {
    if !(1..=240).contains(&fps) {
        bail!("video.fps: valid range is 1..=240");
    }
    Ok(())
}
fn validate(fps: u32, kbps: u32) -> Result<u32> {
    validate_fps(fps)?;
    kbps.checked_mul(1000)
        .filter(|bits| *bits > 0)
        .context("video.bitrate_kbps: must be positive and fit in 32-bit bits/second")
}
fn set(codec: &ICodecAPI, property: &GUID, value: VARIANT) -> Result<()> {
    unsafe { codec.SetValue(property, &value) }
        .with_context(|| format!("MF codec property {property:?}"))
}
fn is_supported(codec: &ICodecAPI, property: &GUID) -> HRESULT {
    // The generated IsSupported wrapper folds S_FALSE into Ok(()), but the
    // codec contract requires exactly S_OK to mean the property is supported.
    unsafe { (codec.vtable().IsSupported)(codec.as_raw(), property) }
}
fn vbr_bitrate_order(current: u32, target: u32) -> (&'static GUID, &'static GUID) {
    // PeakConstrainedVBR requires MeanBitRate <= MaxBitRate at every step:
    // raise Max before Mean, and lower Mean before Max.
    if target > current {
        (
            &CODECAPI_AVEncCommonMaxBitRate,
            &CODECAPI_AVEncCommonMeanBitRate,
        )
    } else {
        (
            &CODECAPI_AVEncCommonMeanBitRate,
            &CODECAPI_AVEncCommonMaxBitRate,
        )
    }
}
fn set_required(codec: &ICodecAPI, property: &GUID, value: u32, name: &str) -> Result<()> {
    let supported = is_supported(codec, property);
    if supported != S_OK {
        bail!("MF recording {name}: property is not supported ({supported:?})");
    }
    set(codec, property, VARIANT::from(value))
        .with_context(|| format!("MF recording {name}: provider rejected {value}"))
}
fn verify_value(codec: &ICodecAPI, property: &GUID, expected: u32, name: &str) -> Result<()> {
    let value = read_value(codec, property, name)?;
    if value != expected {
        bail!("MF recording {name}: requested {expected}, provider returned {value}");
    }
    Ok(())
}
fn read_value(codec: &ICodecAPI, property: &GUID, name: &str) -> Result<u32> {
    let value = unsafe { codec.GetValue(property) }
        .with_context(|| format!("MF recording {name}: cannot read back the value"))?;
    if value.vt() != VT_UI4 {
        bail!("MF recording {name}: readback is not a UINT32");
    }
    u32::try_from(&value).with_context(|| format!("MF recording {name}: readback is not a UINT32"))
}
fn read_quality(codec: &ICodecAPI) -> Result<u32> {
    verify_value(
        codec,
        &CODECAPI_AVEncCommonRateControlMode,
        eAVEncCommonRateControlMode_Quality.0 as u32,
        "rate control mode",
    )?;
    let quality = read_value(codec, &CODECAPI_AVEncCommonQuality, "quality")?;
    if quality > 100 {
        bail!("MF recording quality: provider returned {quality}, outside 0..=100");
    }
    Ok(quality)
}
fn negotiate_quality(
    transform: &IMFTransform,
    codec: &ICodecAPI,
    output: &IMFMediaType,
    input: &IMFMediaType,
    requested: u32,
) -> Result<u32> {
    // Read only after media-type negotiation: some MFTs echo SetValue until
    // the types are applied, then quantize. Exact providers need no retyping.
    let mut best = read_quality(codec)?;
    if best == requested {
        return Ok(best);
    }
    let mut command = requested;
    let apply = |quality| -> windows::core::Result<()> {
        unsafe {
            codec.SetValue(&CODECAPI_AVEncCommonQuality, &VARIANT::from(quality))?;
            transform.SetOutputType(0, output, 0)?;
            transform.SetInputType(0, input, 0)
        }
    };
    // Range/value enumeration is not implemented by every MFT. The entire
    // native domain is only 101 commands; search once, before streaming, and
    // keep the initial native selection on ties. Never cache across sessions.
    for candidate in 0..=100u32 {
        match apply(candidate) {
            Ok(()) => {}
            Err(error) if error.code() == E_INVALIDARG => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("MF recording quality: negotiate {candidate}"));
            }
        }
        let actual = read_quality(codec)?;
        if actual.abs_diff(requested) < best.abs_diff(requested) {
            best = actual;
            command = candidate;
            if best == requested {
                break;
            }
        }
    }
    apply(command)
        .with_context(|| format!("MF recording quality: pin selected command {command}"))?;
    let actual = read_quality(codec)?;
    if actual != best {
        bail!(
            "MF recording quality: unstable selection for requested {requested}; command {command} produced {best}, then {actual}"
        );
    }
    Ok(actual)
}
fn attribute(attrs: &IMFAttributes, key: &GUID) -> Result<u32> {
    match unsafe { attrs.GetUINT32(key) } {
        Ok(value) => Ok(value),
        Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => Ok(0),
        Err(error) => Err(error.into()),
    }
}
fn media_type(spec: &LiveVideoSpec, subtype: GUID) -> Result<IMFMediaType> {
    unsafe {
        let ty = MFCreateMediaType()?;
        ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        ty.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        ty.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(spec.width) << 32) | u64::from(spec.height),
        )?;
        ty.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(spec.fps) << 32) | 1)?;
        ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        ty.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        ty.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        ty.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        ty.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        ty.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(ty)
    }
}
fn wait(event: &Event, timeout: Duration) -> Result<()> {
    match unsafe {
        WaitForSingleObject(
            event.handle(),
            timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32,
        )
    } {
        WAIT_OBJECT_0 | WAIT_TIMEOUT => Ok(()),
        _ => Err(windows::core::Error::from_thread().into()),
    }
}

#[derive(Debug, Clone)]
pub struct MfEncoderInfo {
    /// Why only the bitstream could be checked for this recording session.
    pub pixel_check_skipped: Option<String>,
    pub name: String,
    pub hardware: bool,
    pub asynchronous: bool,
    pub d3d11: bool,
    /// Some hardware MFTs expose low-latency control but not B-picture count.
    /// Output timestamps are checked for reordering in either case.
    pub b_picture_control: bool,
    pub encoding: VideoEncoding,
    /// Requested native quality; None for live encoding or enumeration.
    pub requested_quality: Option<u32>,
    /// Actual selected native quality; None for live encoding or enumeration.
    pub quality: Option<u32>,
}

pub(crate) struct Runtime;

impl Runtime {
    pub(crate) fn new() -> Result<Self> {
        // Windows 10 retains a thread-pool factory and 13 associated handles
        // each time an activated MF runtime is shut down and started again.
        // Keep ONE runtime for the process, as we already do for the WinRT
        // factory MTA. Transforms, samples and worker threads still close for
        // each encoder; runtime resources are reclaimed when the process exits.
        static STARTED: OnceLock<windows::core::Result<()>> = OnceLock::new();
        STARTED
            .get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) })
            .as_ref()
            .map_err(|error| anyhow!("could not start Media Foundation: {error}"))?;
        Ok(Self)
    }
}

fn subtype(encoding: VideoEncoding) -> GUID {
    if encoding == VideoEncoding::H264 {
        MFVideoFormat_H264
    } else {
        MFVideoFormat_HEVC
    }
}

fn candidates(
    hardware: bool,
    adapter: Option<(u32, i32)>,
    encoding: VideoEncoding,
) -> Result<Vec<IMFActivate>> {
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype(encoding),
    };
    let flags = if hardware {
        MFT_ENUM_FLAG_HARDWARE
    } else {
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_LOCALMFT
    };
    let mut list = std::ptr::null_mut();
    let mut count = 0;
    let attributes = if let Some((low, high)) = adapter {
        let mut attributes = None;
        unsafe { MFCreateAttributes(&mut attributes, 1) }?;
        let attributes = attributes.context("MF returned no adapter attributes")?;
        let mut luid = [0; 8];
        luid[..4].copy_from_slice(&low.to_le_bytes());
        luid[4..].copy_from_slice(&high.to_le_bytes());
        unsafe { attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid) }?;
        Some(attributes)
    } else {
        None
    };
    unsafe {
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output),
            attributes.as_ref(),
            &mut list,
            &mut count,
        )
    }?;
    Ok(unsafe { take_activations(list, count) })
}

/// SAFETY: list/count are the owned array from a successful MFTEnumEx/2.
unsafe fn take_activations(list: *mut Option<IMFActivate>, count: u32) -> Vec<IMFActivate> {
    let mut result = Vec::new();
    if !list.is_null() {
        // Move each owned COM reference out before freeing the COM array.
        for item in unsafe { std::slice::from_raw_parts_mut(list, count as usize) } {
            if let Some(item) = item.take() {
                result.push(item);
            }
        }
        unsafe { CoTaskMemFree(Some(list.cast())) };
    }
    result
}

fn name(activation: &IMFActivate) -> Result<String> {
    let mut value = PWSTR::null();
    let mut len = 0;
    unsafe { activation.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut value, &mut len) }?;
    let result = if value.is_null() {
        String::new()
    } else {
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(value.0, len as usize) })
    };
    unsafe { CoTaskMemFree(Some(value.0.cast())) };
    Ok(result)
}

/// The installed encoder transforms' names for each encoding, hardware
/// (only those for `adapter`, as recording asks) or software, without
/// activating any: the order recording tries them.
pub(crate) fn encoder_names(
    hardware: bool,
    adapter: Option<(u32, i32)>,
    encodings: &[VideoEncoding],
) -> Result<Vec<(VideoEncoding, String)>> {
    let encodings = encodings.to_vec();
    std::thread::Builder::new()
        .name("MF encoder names".into())
        .spawn(move || -> Result<_> {
            let _apartment = Apartment::new()?;
            let _runtime = Runtime::new()?;
            let mut result = Vec::new();
            for encoding in encodings {
                for activation in candidates(hardware, adapter, encoding)? {
                    result.push((encoding, name(&activation)?));
                }
            }
            Ok(result)
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("MF encoder listing panicked"))?
        .context("list Media Foundation video encoders")
}

/// Enumerate and inspect H.264 transforms on a private COM thread. This
/// never opens a capture device, reads a user file or prompts for permission.
pub fn mf_encoders() -> Result<Vec<MfEncoderInfo>> {
    mf_encoders_for(VideoEncoding::H264)
}

/// The result describes installed transforms, not successful bit-depth
/// negotiation or available sessions; opening still checks those properties.
pub fn mf_encoders_for(encoding: VideoEncoding) -> Result<Vec<MfEncoderInfo>> {
    std::thread::Builder::new()
        .name("MF encoder discovery".into())
        .spawn(move || -> Result<_> {
            let _apartment = Apartment::new()?;
            let _runtime = Runtime::new()?;
            let mut result = Vec::new();
            for hardware in [true, false] {
                for activation in candidates(hardware, None, encoding)? {
                    let name = name(&activation)?;
                    let transform: IMFTransform = unsafe { activation.ActivateObject() }?;
                    let attributes = unsafe { transform.GetAttributes() }?;
                    let info = MfEncoderInfo {
                        pixel_check_skipped: None,
                        name,
                        hardware,
                        asynchronous: unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) }
                            .unwrap_or(0)
                            != 0,
                        d3d11: unsafe { attributes.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0)
                            != 0,
                        b_picture_control: transform.cast::<ICodecAPI>().is_ok_and(|codec| {
                            is_supported(&codec, &CODECAPI_AVEncMPVDefaultBPictureCount) == S_OK
                        }),
                        encoding,
                        requested_quality: None,
                        quality: None,
                    };
                    unsafe { activation.ShutdownObject() }?;
                    result.push(info);
                }
            }
            Ok(result)
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("MF discovery worker panicked"))?
        .context("enumerate Media Foundation video encoders")
}
