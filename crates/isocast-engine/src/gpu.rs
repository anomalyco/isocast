//! The GPU: frames shown to it without copying, and drawn with it.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::task::{Context as TaskContext, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
pub use wgpu::Texture;

use crate::render::{TexelKind, Texels};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(windows)]
fn try_lock<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

type RendererCache = HashMap<wgpu::TextureFormat, Arc<OnceLock<crate::render::Renderer>>>;

/// Completion deadline for a single submitted GPU frame. Kept at one second
/// to match the `iso_gpu_stall` contract until ISO callers handle `GpuStalled`.
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the completion thread keeps retrying timed-out submissions after
/// every `Gpu` clone is dropped, so healthy slow work can still retire while
/// a hung device cannot keep the thread alive forever.
const DISCONNECT_DRAIN: Duration = Duration::from_secs(2);

#[derive(Default)]
struct PollState {
    pending: VecDeque<wgpu::SubmissionIndex>,
    nudge: bool,
    closed: bool,
}

#[derive(Default)]
struct PollQueue {
    state: Mutex<PollState>,
    changed: Condvar,
    /// Serializes `queue.submit` with `push` because `SubmissionIndex` is not `Ord`.
    submit: Mutex<()>,
}

impl PollQueue {
    fn push(&self, index: wgpu::SubmissionIndex) {
        let mut state = lock(&self.state);
        state.pending.push_back(index);
        self.changed.notify_one();
    }

    fn nudge(&self) {
        let mut state = lock(&self.state);
        state.nudge = true;
        self.changed.notify_one();
    }
}

struct PollHandle(Arc<PollQueue>);

impl Drop for PollHandle {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.closed = true;
        self.0.changed.notify_all();
    }
}

#[cfg(windows)]
fn needs_serial_builds(adapter: wgpu::DeviceType, compiler: &wgpu::Dx12Compiler) -> bool {
    adapter == wgpu::DeviceType::Cpu || !matches!(compiler, wgpu::Dx12Compiler::Fxc)
}

#[cfg(all(test, windows))]
#[test]
fn only_non_cpu_fxc_allows_concurrent_pipeline_builds() {
    use wgpu::{DeviceType, Dx12Compiler};
    assert!(!needs_serial_builds(
        DeviceType::DiscreteGpu,
        &Dx12Compiler::Fxc
    ));
    assert!(!needs_serial_builds(
        DeviceType::IntegratedGpu,
        &Dx12Compiler::Fxc
    ));
    assert!(needs_serial_builds(DeviceType::Cpu, &Dx12Compiler::Fxc));
    let dxc = Dx12Compiler::DynamicDxc {
        dxc_path: String::new(),
    };
    for adapter in [
        DeviceType::DiscreteGpu,
        DeviceType::IntegratedGpu,
        DeviceType::Cpu,
    ] {
        assert!(needs_serial_builds(adapter, &dxc));
    }
}

/// The GPU device frames are imported into and drawn with. Clones share
/// the device and its queue.
#[derive(Clone)]
pub struct Gpu {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    poll: Arc<PollHandle>,
    lost: Arc<AtomicBool>,
    fault: Option<Arc<Fault>>,
    // Immutable Renderer and ToYCbCr pipelines cached per device (including
    // after device loss). Each caller gets fresh per-renderer draw state.
    renderers: Arc<Mutex<RendererCache>>,
    pub(crate) to_ycbcr: Arc<OnceLock<crate::ycbcr::ToYCbCr>>,
    /// Whether `R16Unorm` and `Rg16Unorm` are usable as render attachments for
    /// native 10-bit 4:2:0 Y'CbCr conversion.
    ycbcr_10bit: bool,
    #[cfg(windows)]
    warmup_done: Arc<AtomicBool>,
    // Kept as `parking_lot::Mutex` for `record/program.rs`'s `.lock().take()`.
    #[cfg(windows)]
    pub(crate) first_canvas: Arc<parking_lot::Mutex<Option<crate::record::CanvasPasses>>>,
    // wgpu-hal 30 shares one IDxcCompiler3 within an instance. Serialize
    // actual builds across clones too (e.g. independent scene viewers).
    // On CPU adapters, competing compiler workers also starve WARP's queue.
    #[cfg(windows)]
    serial_builds: Option<Arc<Mutex<()>>>,
    // Only split the initial FXC library build on hardware with spare CPU
    // threads. WARP needs the same cores for rendering; never fan out there.
    #[cfg(windows)]
    hardware_build_threads: bool,
    #[cfg(windows)]
    pub(crate) generation: isocast_surfaces::generation::Owner,
}

static GPU: Mutex<Option<Gpu>> = Mutex::new(None);
#[cfg(not(windows))]
static PREVIEW_GPU: Mutex<Option<Gpu>> = Mutex::new(None);
type ImportDevice =
    fn(&wgpu::Adapter, &wgpu::DeviceDescriptor<'_>) -> Option<(wgpu::Device, wgpu::Queue)>;

#[cfg(all(test, windows))]
#[test]
fn idle_start_requires_native_evidence_not_contention_or_logical_loss() -> Result<()> {
    {
        let _opening = lock(&GPU);
        assert!(!Gpu::needs_idle_replacement(
            Gpu::cached_windows().as_ref(),
            false,
            false
        ));
    }
    // Isolated wgpu context, not the published renderer; no RemoveDevice or
    // shaders. Model the lost callback on an actually healthy native device.
    let (gpu, _) = Gpu::open_device(
        |_, _| None,
        isocast_surfaces::generation::registry().register("test renderer")?,
    )?;
    gpu.lost.store(true, Ordering::Release);
    assert!(gpu.windows_removed()); // unusable logical context for status
    assert!(!Gpu::needs_idle_replacement(Some(&gpu), false, false));
    assert!(Gpu::needs_idle_replacement(Some(&gpu), true, false));
    assert!(Gpu::needs_idle_replacement(Some(&gpu), false, true));
    Ok(())
}

impl Gpu {
    #[cfg(windows)]
    pub fn generation(&self) -> &isocast_surfaces::generation::Owner {
        &self.generation
    }
    #[cfg(windows)]
    pub fn cached_windows() -> Option<Self> {
        // An open/warm-up owns this lock. Contention is not evidence of loss.
        try_lock(&GPU)?.clone()
    }

    #[cfg(windows)]
    pub fn retire_windows_cache() {
        let old = lock(&GPU).take();
        if let Some(old) = old {
            old.lost.store(true, Ordering::Release);
        }
    }

    #[cfg(windows)]
    fn windows_removed(&self) -> bool {
        self.is_lost() || self.native_removed() != Some(false)
    }

    #[cfg(windows)]
    pub fn needs_idle_replacement(
        cached: Option<&Self>,
        d3d11_removed: bool,
        retiring: bool,
    ) -> bool {
        retiring || d3d11_removed || cached.and_then(Self::native_removed) == Some(true)
    }

    #[cfg(windows)]
    fn native_removed(&self) -> Option<bool> {
        let hal = unsafe { self.device.as_hal::<wgpu::hal::api::Dx12>() }?;
        Some(unsafe { hal.raw_device().GetDeviceRemovedReason() }.is_err())
    }

    #[cfg(windows)]
    pub fn windows_candidate(
        permit: &isocast_surfaces::generation::Replacement,
        start: impl FnOnce() + Send + 'static,
    ) -> Result<Self> {
        Self::open(start, false, |_, _| None, permit.owner("DX12 renderer"))
    }

    #[cfg(windows)]
    pub fn publish_windows_pair(
        self,
        permit: isocast_surfaces::generation::Replacement,
        publish_native: impl FnOnce(),
    ) -> isocast_surfaces::generation::Published {
        // Caller already has the D3D11 cache locked. No lazy opener can see
        // an empty cache with admission open, or a candidate that's closed.
        let mut cache = lock(&GPU);
        permit.publish(|| {
            *cache = Some(self);
            publish_native();
        })
    }
    /// Observe only the published renderer. Status must not race capture to
    /// pin an adapter, initialize DX12, or block while the renderer warms up.
    #[cfg(windows)]
    pub fn opened_adapter() -> Option<isocast_protocol::api::WindowsAdapter> {
        let shared = try_lock(&GPU)?;
        let gpu = shared
            .as_ref()
            .filter(|gpu| gpu.generation.check().is_ok() && !gpu.windows_removed())?;
        let hal = unsafe { gpu.device.as_hal::<wgpu::hal::api::Dx12>() }?;
        let luid = unsafe { hal.raw_device().GetAdapterLuid() };
        let info = gpu.device.adapter_info();
        Some(isocast_protocol::api::WindowsAdapter {
            luid: (luid.LowPart, luid.HighPart),
            name: info.name,
            warp: (info.vendor, info.device) == (0x1414, 0x008c),
        })
    }
    pub fn new() -> Result<Self> {
        Self::with_thread(|| {}, false, |_, _| None)
    }

    /// Calibration may open the singleton first. Keep its ordinary worker
    /// priority, but don't pin a device missing the platform's import support.
    pub(crate) fn for_measurement<P: crate::Platform>() -> Result<Self> {
        Self::with_thread(|| {}, false, P::open_import_device)
    }

    /// Completion now hands frames to protected outputs, just as their
    /// real-time drawing threads did before. Keep the same scheduling class
    /// instead of inheriting the control thread that happened to open the GPU.
    pub fn for_platform<P: crate::Platform>(platform: &P) -> Result<Self> {
        let platform = platform.clone();
        Self::with_thread(
            move || platform.real_time_thread(),
            false,
            P::open_import_device,
        )
    }

    /// Open a dedicated `Gpu` when the platform opts out of sharing one device
    /// across outputs (keeping the shared singleton when a developer GPU fault
    /// injection is active so fault tests observe the single injected device).
    #[cfg(not(windows))]
    pub(crate) fn dedicated<P: crate::Platform>(platform: &P) -> Result<Self> {
        if platform.shares_gpu() || Fault::configured().is_some() {
            return Self::for_platform(platform);
        }
        let platform = platform.clone();
        Self::open(
            move || platform.real_time_thread(),
            false,
            P::open_import_device,
        )
    }

    #[cfg(windows)]
    pub(crate) fn dedicated<P: crate::Platform>(platform: &P) -> Result<Self> {
        Self::for_platform(platform)
    }

    /// Share one preview-only `Gpu` across all preview feeds (separate from
    /// the program compositor and ISO stages) when the platform opts out of
    /// sharing one device across outputs, replacing it if lost.
    #[cfg(not(windows))]
    pub(crate) fn for_preview<P: crate::Platform>(platform: &P) -> Result<Self> {
        if platform.shares_gpu() || Fault::configured().is_some() {
            return Self::for_platform(platform);
        }
        // Preview submitters run at default QoS; keep the preview completion
        // thread at the same class to avoid cross-priority lock inversion.
        Self::cached_in(&PREVIEW_GPU, || {
            Self::open(|| {}, false, P::open_import_device)
        })
    }

    #[cfg(windows)]
    pub(crate) fn for_preview<P: crate::Platform>(platform: &P) -> Result<Self> {
        Self::for_platform(platform)
    }

    #[cfg(not(windows))]
    fn cached_in(slot: &Mutex<Option<Gpu>>, open: impl FnOnce() -> Result<Self>) -> Result<Self> {
        let mut shared = lock(slot);
        if let Some(gpu) = &*shared
            && !gpu.is_lost()
        {
            return Ok(gpu.clone());
        }
        let old = shared.take();
        let opened = open();
        if let Ok(gpu) = &opened {
            *shared = Some(gpu.clone());
        }
        drop(shared);
        drop(old);
        opened
    }

    #[cfg(windows)]
    pub(crate) fn for_compositor<P: crate::Platform>(platform: &P) -> Result<Self> {
        let platform = platform.clone();
        Self::with_thread(
            move || platform.real_time_thread(),
            true,
            P::open_import_device,
        )
    }

    fn with_thread(
        start: impl FnOnce() + Send + 'static,
        program: bool,
        import_device: ImportDevice,
    ) -> Result<Self> {
        // All canvases, ISO stages and viewers in this process import into
        // the same device. Keep it through stop/start cycles, not one driver
        // connection (and shader cache) per output. A lost device is not
        // reusable: its existing owners drain/fail independently, and new
        // outputs share a fresh device without restarting the process.
        let mut shared = lock(&GPU);
        #[cfg(windows)]
        let _keep_native = if let Some(gpu) = shared.as_ref()
            && isocast_surfaces::generation::registry().managed()
        {
            anyhow::ensure!(
                gpu.native_removed() == Some(false),
                "Windows device removed; replacement requires an idle recording boundary"
            );
            // Preserve the existing logical wgpu-context retry, but keep the
            // healthy D3D12 singleton alive so it cannot change generations.
            gpu.is_lost().then(|| gpu.device.clone())
        } else {
            None
        };
        if let Some(gpu) = &*shared
            && !gpu.is_lost()
        {
            #[cfg(windows)]
            gpu.generation.check()?;
            return Ok(gpu.clone());
        }
        #[cfg(windows)]
        {
            *shared = None;
        }
        #[cfg(not(windows))]
        let old = shared.take();
        let opened = Self::open(
            start,
            program,
            import_device,
            #[cfg(windows)]
            isocast_surfaces::generation::registry().register("DX12 renderer")?,
        );
        if let Ok(gpu) = &opened {
            *shared = Some(gpu.clone());
        }
        drop(shared);
        #[cfg(not(windows))]
        drop(old);
        opened
    }

    #[cfg(not(windows))]
    fn adapter() -> Result<wgpu::Adapter> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            flags: instance_flags(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))
        .context("no GPU found")?;
        Ok(adapter)
    }

    /// Report the rendering adapter without creating a device or starting a renderer.
    pub fn adapter_info() -> Result<wgpu::AdapterInfo> {
        #[cfg(windows)]
        let _probe = isocast_surfaces::generation::registry().register("DX12 adapter probe")?;
        #[cfg(windows)]
        let (adapter, _) = isocast_surfaces::engine_adapter()?;
        #[cfg(not(windows))]
        let adapter = Self::adapter()?;
        Ok(adapter.get_info())
    }

    fn open(
        start: impl FnOnce() + Send + 'static,
        _program: bool,
        import_device: ImportDevice,
        #[cfg(windows)] owner: isocast_surfaces::generation::Owner,
    ) -> Result<Self> {
        let candidate = Self::open_device(
            import_device,
            #[cfg(windows)]
            owner,
        )?;
        #[cfg(windows)]
        let candidate = Self::warm_windows(candidate, _program)?;
        let (gpu, submissions) = candidate;
        gpu.start_completion(submissions, start)?;
        Ok(gpu)
    }

    fn open_device(
        import_device: ImportDevice,
        #[cfg(windows)] generation: isocast_surfaces::generation::Owner,
    ) -> Result<(Self, Arc<PollQueue>)> {
        #[cfg(windows)]
        let _span = isocast_diagnostics::gpu_startup_span("renderer.device");
        #[cfg(windows)]
        let (adapter, compiler) = isocast_surfaces::engine_adapter()?;
        #[cfg(not(windows))]
        let adapter = Self::adapter()?;
        let info = adapter.get_info();
        crate::governor::software_renderer(info.device_type == wgpu::DeviceType::Cpu);
        isocast_diagnostics::diagnostic!("info"; "graphics adapter: {} ({:?})", info.name, info.device_type);
        // 10-bit frames arrive as 16-bit planes; native Windows cameras use
        // genuine NV12 allocations with two aspect views of one texture.
        // wgpu's guaranteed format features omit RENDER_ATTACHMENT on
        // R16Unorm/Rg16Unorm, so also request adapter-specific format features
        // on macOS where native 10-bit Y'CbCr render targets are used (leaving
        // Windows/Linux BGRA-encoder devices unchanged).
        let adapter_format_features = if cfg!(target_os = "macos") {
            wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES
        } else {
            wgpu::Features::empty()
        };
        let required_features = adapter.features()
            & (wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
                | wgpu::Features::TEXTURE_FORMAT_NV12
                | adapter_format_features);
        let desc = wgpu::DeviceDescriptor {
            label: Some("isocast"),
            required_features,
            ..Default::default()
        };
        let (device, queue) = match import_device(&adapter, &desc) {
            Some(opened) => opened,
            None => block_on(adapter.request_device(&desc)).context("could not open the GPU")?,
        };
        let ten_bit_features = wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
            | wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES;
        let ten_bit_usages =
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
        let ycbcr_10bit = device.features().contains(ten_bit_features)
            && [
                wgpu::TextureFormat::R16Unorm,
                wgpu::TextureFormat::Rg16Unorm,
            ]
            .into_iter()
            .all(|format| {
                adapter
                    .get_texture_format_features(format)
                    .allowed_usages
                    .contains(ten_bit_usages)
            });
        #[cfg(windows)]
        {
            let hal = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }.context("not DX12")?;
            unsafe {
                hal.raw_device().SetPrivateDataInterface(
                    &isocast_surfaces::generation::RECEIPT_ID,
                    &generation.child("DX12 native device").native_receipt(),
                )
            }?;
        }
        let lost = Arc::new(AtomicBool::new(false));
        let submissions = Arc::new(PollQueue::default());
        let failed = lost.clone();
        let wake_on_loss = submissions.clone();
        device.set_device_lost_callback(move |_, _| {
            failed.store(true, Ordering::Release);
            let _guard = lock(&wake_on_loss.state);
            wake_on_loss.changed.notify_all();
        });
        let fault = Fault::configured().map(Arc::new);
        let poll = Arc::new(PollHandle(submissions.clone()));
        Ok((
            Self {
                device,
                queue,
                poll,
                lost,
                #[cfg(windows)]
                generation,
                fault,
                renderers: Arc::default(),
                to_ycbcr: Arc::default(),
                ycbcr_10bit,
                #[cfg(windows)]
                warmup_done: Arc::default(),
                #[cfg(windows)]
                first_canvas: Arc::default(),
                #[cfg(windows)]
                serial_builds: needs_serial_builds(info.device_type, &compiler).then(Arc::default),
                #[cfg(windows)]
                hardware_build_threads: matches!(
                    info.device_type,
                    wgpu::DeviceType::DiscreteGpu | wgpu::DeviceType::IntegratedGpu
                ) && std::thread::available_parallelism()
                    .is_ok_and(|n| n.get() >= 8),
            },
            submissions,
        ))
    }

    #[cfg(windows)]
    pub(crate) fn concurrent_pipeline_builds(&self) -> bool {
        self.serial_builds.is_none()
    }

    pub(crate) fn renderer_slot(
        &self,
        format: wgpu::TextureFormat,
    ) -> Arc<OnceLock<crate::render::Renderer>> {
        lock(&self.renderers).entry(format).or_default().clone()
    }

    #[cfg(windows)]
    pub(crate) fn pipeline_build_guard(&self) -> Option<MutexGuard<'_, ()>> {
        self.serial_builds.as_ref().map(|mutex| lock(mutex))
    }

    #[cfg(windows)]
    pub(crate) fn parallel_warmup(&self) -> bool {
        self.concurrent_pipeline_builds()
            && self.hardware_build_threads
            && !self.warmup_done.load(Ordering::Acquire)
    }

    #[cfg(windows)]
    fn warm_windows(
        mut candidate: (Self, Arc<PollQueue>),
        program: bool,
    ) -> Result<(Self, Arc<PollQueue>)> {
        // with_thread holds the process-wide GPU lock. No compositor, completion
        // thread or importer may retain the failed DX12 singleton across retry.
        static QUALIFIED: AtomicBool = AtomicBool::new(false);
        if QUALIFIED.load(Ordering::Relaxed) {
            // An ordinary device recreation is not initial startup; keep the
            // original build width while `renderers` still caches each format
            // on first build.
            candidate.0.hardware_build_threads = false;
            return Ok(candidate);
        }
        let result = if let Some(loss) = candidate.0.picture_warmup(program)? {
            let generation = candidate.0.generation.clone();
            drop(candidate);
            isocast_surfaces::retry_with_dxc(&loss)?;
            let retry = (|| {
                let fresh = Self::open_device(|_, _| None, generation)
                    .context("reopening the original DX12 adapter")?;
                if let Some(loss) = fresh.0.picture_warmup(program)? {
                    anyhow::bail!("device lost again: {loss}");
                }
                Ok(fresh)
            })();
            if let Err(error) = &retry {
                isocast_surfaces::fail_dxc_retry(error);
            }
            retry?
        } else {
            candidate
        };
        QUALIFIED.store(true, Ordering::Relaxed);
        Ok(result)
    }

    #[cfg(windows)]
    fn picture_warmup(&self, program: bool) -> Result<Option<String>> {
        // Keep a native reference only for the reason query. An empty submission
        // or clear does not exercise WARP's failure executing fs_picture.
        let raw = unsafe { self.device.as_hal::<wgpu::hal::api::Dx12>() }
            .context("not a DX12 device")?
            .raw_device()
            .clone();
        let picture = || {
            let _span = isocast_diagnostics::gpu_startup_span("warmup.total");
            let format = wgpu::TextureFormat::Bgra8Unorm;
            let renderer = crate::render::Renderer::new(self, format);
            let size = (32, 32);
            let source = GpuFrame {
                width: 32,
                height: 32,
                pixels: GpuPixels::Rgb(
                    crate::scene::canvas_texture(self, format, size).expect("32x32 warmup texture"),
                ),
            };
            let target =
                crate::scene::canvas_texture(self, format, size).expect("32x32 warmup target");
            let submit = isocast_diagnostics::gpu_startup_span("warmup.submit");
            let submission = renderer.render(
                self,
                &target,
                &[crate::render::Layer::full(&source, 32, 32)],
                size,
            );
            drop(submit);
            let _wait = isocast_diagnostics::gpu_startup_span("warmup.wait");
            self.device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: Some(Duration::from_secs(3)),
                })
                .map(|_| renderer)
        };
        let draw = isocast_diagnostics::contain("DX12 picture warm-up", || {
            if program && self.concurrent_pipeline_builds() {
                let (draw, passes) = crate::record::CanvasPasses::alongside(self, picture);
                draw.map(|r| (r, Some(passes)))
            } else {
                // Qualify the picture first. In serial mode, don't start
                // other families until the canvas has a known-good device.
                picture().map(|r| (r, None))
            }
        });
        // A poll timeout or validation panic alone is NOT a device loss.
        let native = unsafe { raw.GetDeviceRemovedReason() }
            .err()
            .map(|e| e.code().0 as u32);
        // DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_RESET.
        if native.is_some_and(|hr| matches!(hr, 0x887a0005..=0x887a0007)) || self.is_lost() {
            return Ok(Some(native.map_or_else(
                || "wgpu device-lost callback".into(),
                |hr| format!("HRESULT 0x{hr:08X}"),
            )));
        }
        if let Some(hr) = native {
            anyhow::bail!("DX12 picture warm-up failed: HRESULT 0x{hr:08X}");
        }
        let (_renderer, passes) = draw
            .map_err(anyhow::Error::msg)?
            .context("waiting for the warm-up picture")?;
        self.warmup_done.store(true, Ordering::Release);
        *self.first_canvas.lock() = passes;
        Ok(None)
    }

    fn start_completion(
        &self,
        submissions: Arc<PollQueue>,
        start: impl FnOnce() + Send + 'static,
    ) -> Result<()> {
        #[cfg(windows)]
        let _span = isocast_diagnostics::gpu_startup_span("completion.spawn");
        let poll_fault = self.fault.clone();
        let polling = self.device.clone();
        #[cfg(windows)]
        let worker_owner = self.generation.child("DX12 completion worker");
        let poll_lost = self.lost.clone();
        std::thread::Builder::new()
            .name("GPU completion".into())
            .spawn(move || {
                #[cfg(windows)]
                let _owner = worker_owner;
                start();
                let polled = isocast_diagnostics::contain("GPU completion", || {
                    // One thread services callbacks; drawing threads never wait
                    // for the driver to finish. Wait on the oldest pending
                    // SubmissionIndex so a finished frame is not held behind a
                    // slower newer submission; nudges run a non-blocking poll
                    // for `map_async` and deferred resource destruction.
                    let mut closed_at: Option<Instant> = None;
                    loop {
                        let (kind, snapshot_len) = {
                            let mut state = lock(&submissions.state);
                            while state.pending.is_empty()
                                && !state.nudge
                                && !state.closed
                                && !poll_lost.load(Ordering::Acquire)
                            {
                                state = submissions
                                    .changed
                                    .wait(state)
                                    .unwrap_or_else(|e| e.into_inner());
                            }
                            if poll_lost.load(Ordering::Acquire) {
                                break;
                            }
                            if state.closed {
                                closed_at.get_or_insert_with(Instant::now);
                            }
                            if std::mem::take(&mut state.nudge) {
                                (wgpu::PollType::Poll, 0)
                            } else if let Some(index) = state.pending.front().cloned() {
                                (
                                    wgpu::PollType::Wait {
                                        submission_index: Some(index),
                                        timeout: Some(COMPLETION_TIMEOUT),
                                    },
                                    state.pending.len(),
                                )
                            } else {
                                break;
                            }
                        };
                        let result = match &poll_fault {
                            Some(fault) => fault.poll(&polling, kind),
                            None => polling.poll(kind),
                        };
                        if poll_lost.load(Ordering::Acquire) {
                            break;
                        }
                        let mut state = lock(&submissions.state);
                        if state.closed {
                            closed_at.get_or_insert_with(Instant::now);
                        }
                        match (snapshot_len > 0, result) {
                            (true, Ok(wgpu::PollStatus::QueueEmpty)) => {
                                // Every submission queued before `poll` began
                                // is done; concurrent newer pushes remain.
                                let done = snapshot_len.min(state.pending.len());
                                state.pending.drain(..done);
                            }
                            (true, Ok(_) | Err(wgpu::PollError::WrongSubmissionIndex(..))) => {
                                state.pending.pop_front();
                            }
                            (is_wait, Err(wgpu::PollError::Timeout)) => {
                                // Keep servicing the oldest fence (or re-arm a
                                // fault-stalled nudge) across transient stalls.
                                if !is_wait {
                                    state.nudge = true;
                                }
                                if closed_at.is_some_and(|since| since.elapsed() >= DISCONNECT_DRAIN)
                                {
                                    break;
                                }
                            }
                            (false, Ok(_) | Err(wgpu::PollError::WrongSubmissionIndex(..))) => {}
                        }
                    }
                });
                // The HAL can panic once its device is gone (or a callback
                // panicked mid-batch, so later fences never finish). Either
                // way this device is no longer trustworthy: its owners see
                // it lost and recreate, new outputs open a fresh device,
                // and this thread stops polling instead of taking the
                // process down.
                if let Err(message) = polled {
                    poll_lost.store(true, Ordering::Release);
                    isocast_diagnostics::diagnostic!("error"; "{message}; the shared GPU is marked lost");
                }
                // Windows keeps a lost singleton in `GPU` so `with_thread` and
                // `needs_idle_replacement` can inspect `native_removed()`.
                #[cfg(not(windows))]
                if poll_lost.load(Ordering::Acquire) {
                    clear_lost_singletons(&poll_lost);
                }
            })
            .context("could not start GPU completion thread")?;
        isocast_diagnostics::diagnostic!("debug"; "opened shared GPU");
        Ok(())
    }

    /// Wake the completion thread to run a non-blocking poll: a `map_async`
    /// asked for after its last poll began, or dropped textures waiting for
    /// deferred destruction, are serviced on the next one.
    pub(crate) fn nudge(&self) {
        self.poll.0.nudge();
    }

    /// Flush queued writes (such as idle scene-content uploads) with an empty
    /// submission and let the completion thread retire it without blocking or
    /// polling on the caller's thread.
    pub(crate) fn flush(&self) {
        if self.is_lost() {
            return;
        }
        let _serial = lock(&self.poll.0.submit);
        let index = self.queue.submit(std::iter::empty::<wgpu::CommandBuffer>());
        self.poll.0.push(index);
    }

    /// Poll the device while containing a panic from a lost HAL device, so
    /// callers get an error instead of unwinding a worker or API connection.
    pub(crate) fn poll_checked(&self, kind: wgpu::PollType) -> Result<wgpu::PollStatus> {
        if self.is_lost() {
            return Err(GpuLost.into());
        }
        match isocast_diagnostics::contain("GPU poll", || self.device.poll(kind)) {
            Ok(Ok(status)) => {
                if self.is_lost() {
                    return Err(GpuLost.into());
                }
                Ok(status)
            }
            Ok(Err(err)) => {
                if self.is_lost() {
                    return Err(GpuLost.into());
                }
                Err(err.into())
            }
            Err(message) => {
                self.lost.store(true, Ordering::Release);
                self.nudge();
                isocast_diagnostics::diagnostic!("error"; "{message}; the GPU is marked lost");
                Err(anyhow::Error::from(GpuLost).context(message))
            }
        }
    }

    pub(crate) fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    /// Whether this device can render into `R16Unorm` and `Rg16Unorm` planes
    /// for native 10-bit 4:2:0 Y'CbCr output.
    pub fn supports_ycbcr_10bit(&self) -> bool {
        self.ycbcr_10bit
    }

    /// Maximum 2D texture width or height supported by this GPU device.
    pub fn max_texture_dimension_2d(&self) -> u32 {
        self.device.limits().max_texture_dimension_2d
    }

    /// Maximum 3D texture dimension supported by this GPU device.
    pub fn max_texture_dimension_3d(&self) -> u32 {
        self.device.limits().max_texture_dimension_3d
    }

    /// Verify `width`×`height` is positive and within this GPU's real 2D limit.
    pub fn check_texture_size(&self, width: u32, height: u32) -> Result<()> {
        let max = self.max_texture_dimension_2d();
        if width == 0 || height == 0 {
            anyhow::bail!("texture size {width}×{height} must be at least 1×1");
        }
        if width > max || height > max {
            anyhow::bail!("texture size {width}×{height} exceeds the GPU's limit of {max}×{max}");
        }
        Ok(())
    }

    /// Verify `width`×`height`×`depth` is positive and within this GPU's real 3D limit.
    pub fn check_texture_3d_size(&self, width: u32, height: u32, depth: u32) -> Result<()> {
        let max = self.max_texture_dimension_3d();
        if width == 0 || height == 0 || depth == 0 {
            anyhow::bail!("3D texture size {width}×{height}×{depth} must be at least 1×1×1");
        }
        if width > max || height > max || depth > max {
            anyhow::bail!(
                "3D texture size {width}×{height}×{depth} exceeds the GPU's limit of {max}×{max}×{max}"
            );
        }
        Ok(())
    }

    /// Check the descriptor against the device's real limits and create the
    /// texture inside validation and out-of-memory error scopes so oversized
    /// or rejected allocations return an error instead of aborting.
    pub fn create_texture_checked(
        &self,
        desc: &wgpu::TextureDescriptor<'_>,
    ) -> Result<wgpu::Texture> {
        match desc.dimension {
            wgpu::TextureDimension::D1 => {
                let max = self.device.limits().max_texture_dimension_1d;
                if desc.size.width == 0 || desc.size.width > max {
                    anyhow::bail!(
                        "1D texture width {} exceeds the GPU's limit of {max}",
                        desc.size.width
                    );
                }
            }
            wgpu::TextureDimension::D2 => {
                self.check_texture_size(desc.size.width, desc.size.height)?;
            }
            wgpu::TextureDimension::D3 => {
                self.check_texture_3d_size(
                    desc.size.width,
                    desc.size.height,
                    desc.size.depth_or_array_layers,
                )?;
            }
        }
        let val_scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let oom_scope = self.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let texture = self.device.create_texture(desc);
        let oom = block_on(oom_scope.pop());
        let val = block_on(val_scope.pop());
        if let Some(err) = oom.or(val) {
            anyhow::bail!(
                "GPU could not create {}×{} texture: {err}",
                desc.size.width,
                desc.size.height
            );
        }
        Ok(texture)
    }

    /// Like [`Self::create_texture_checked`], also uploading initial texels.
    pub fn create_texture_with_data_checked(
        &self,
        desc: &wgpu::TextureDescriptor<'_>,
        order: wgpu::util::TextureDataOrder,
        data: &[u8],
    ) -> Result<wgpu::Texture> {
        use wgpu::util::DeviceExt;

        match desc.dimension {
            wgpu::TextureDimension::D1 => {
                let max = self.device.limits().max_texture_dimension_1d;
                if desc.size.width == 0 || desc.size.width > max {
                    anyhow::bail!(
                        "1D texture width {} exceeds the GPU's limit of {max}",
                        desc.size.width
                    );
                }
            }
            wgpu::TextureDimension::D2 => {
                self.check_texture_size(desc.size.width, desc.size.height)?;
            }
            wgpu::TextureDimension::D3 => {
                self.check_texture_3d_size(
                    desc.size.width,
                    desc.size.height,
                    desc.size.depth_or_array_layers,
                )?;
            }
        }
        let val_scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let oom_scope = self.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let texture = self
            .device
            .create_texture_with_data(&self.queue, desc, order, data);
        let oom = block_on(oom_scope.pop());
        let val = block_on(val_scope.pop());
        if let Some(err) = oom.or(val) {
            anyhow::bail!(
                "GPU could not upload {}×{} texture: {err}",
                desc.size.width,
                desc.size.height
            );
        }
        Ok(texture)
    }

    /// Submit with a callback attached to THIS command buffer, not whatever
    /// another canvas happened to submit last on the shared queue.
    fn submit(&self, commands: wgpu::CommandBuffer, previous: Option<Completion>) -> Completion {
        if let Some(fault) = &self.fault {
            fault.arm(&self.lost);
        }
        let done = Completion(Arc::new(Completed::new(self.lost.clone())));
        let callback = done.clone();
        #[cfg(windows)]
        let submission_owner = self.generation.child("DX12 pending submission");
        let fault = self.fault.clone();
        commands.on_submitted_work_done(move || {
            #[cfg(windows)]
            let _owner = submission_owner;
            let finish = move || match previous {
                Some(previous) => previous.after(move || callback.finish()),
                None => callback.finish(),
            };
            match fault {
                Some(fault) => fault.complete(Box::new(finish)),
                None => finish(),
            }
        });
        {
            let _serial = lock(&self.poll.0.submit);
            let index = self.queue.submit([commands]);
            let _ = done.0.submitted.set(Instant::now());
            self.poll.0.push(index);
        }
        done
    }
}

#[cfg(not(windows))]
fn instance_flags() -> wgpu::InstanceFlags {
    // No indirect draws or dispatches are issued here; dropping
    // VALIDATION_INDIRECT_CALL avoids compiling two unused compute pipelines
    // per device in release builds. Keep HAL labels in developer mode for
    // command-buffer failure diagnostics, and let WGPU_* env vars override.
    let base = if cfg!(debug_assertions) {
        wgpu::InstanceFlags::from_build_config()
    } else if isocast_diagnostics::developer() {
        wgpu::InstanceFlags::empty()
    } else {
        wgpu::InstanceFlags::DISCARD_HAL_LABELS
    };
    base.with_env()
}

#[cfg(not(windows))]
fn clear_lost_singletons(lost: &Arc<AtomicBool>) {
    for slot in [&GPU, &PREVIEW_GPU] {
        let old = {
            let mut shared = lock(slot);
            if shared
                .as_ref()
                .is_some_and(|gpu| Arc::ptr_eq(&gpu.lost, lost))
            {
                shared.take()
            } else {
                None
            }
        };
        drop(old);
    }
}

/// A submitted GPU frame exceeded the one-second completion deadline. Returned inside
/// `anyhow::Error` so callers can distinguish a stall from [`GpuLost`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuStalled {
    pub elapsed: Duration,
}

impl std::fmt::Display for GpuStalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the GPU did not finish drawing a frame within one second")
    }
}

impl std::error::Error for GpuStalled {}

/// The GPU device was lost and the output must be recreated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuLost;

impl std::fmt::Display for GpuLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the GPU device was lost; recreate this output")
    }
}

impl std::error::Error for GpuLost {}

/// Developer-only recovery exercise, without wedging/resetting the machine's
/// GPU: `ISOCAST_GPU_FAULT=stall:AFTER_SECONDS:DURATION_SECONDS` withholds
/// completion callbacks and returns real wait-time-sized timeouts until the
/// interval ends. Only a later poll releases them, just as wgpu requires.
/// `lost:AFTER_SECONDS` sets the same flag as the device-lost callback.
/// `lost:AFTER_SECONDS:COUNT` also loses the next COUNT-1 devices on their
/// first submission, to exercise recovery back-off without resetting hardware.
/// `panic:AFTER_SECONDS` panics in the completion thread's next poll, as a
/// HAL can after losing its device. Without COUNT these fire once per
/// process, so a replacement device is not immediately lost again.
struct Fault {
    after: Duration,
    kind: FaultKind,
    state: Mutex<FaultState>,
}

enum FaultKind {
    Stall(Duration),
    Lost(u32),
    PollPanic,
}

#[derive(Default)]
struct FaultState {
    began: Option<Instant>,
    until: Option<Instant>,
    held: Vec<Box<dyn FnOnce() + Send>>,
    panic: bool,
    fired: bool,
}

impl Fault {
    fn configured() -> Option<Self> {
        if !isocast_diagnostics::developer() {
            return None;
        }
        let value = std::env::var("ISOCAST_GPU_FAULT").ok()?;
        let parts: Vec<_> = value.split(':').collect();
        let seconds = |text: &str| Duration::try_from_secs_f64(text.parse().ok()?).ok();
        let (after, kind) = match &parts[..] {
            ["stall", after, duration] => (seconds(after)?, FaultKind::Stall(seconds(duration)?)),
            ["lost", after] => (seconds(after)?, FaultKind::Lost(1)),
            ["lost", after, count] => (
                seconds(after)?,
                FaultKind::Lost(count.parse::<u32>().ok()?.clamp(1, 100)),
            ),
            ["panic", after] => (seconds(after)?, FaultKind::PollPanic),
            _ => return None,
        };
        Some(Self {
            after,
            kind,
            state: Mutex::default(),
        })
    }

    fn arm(&self, lost: &AtomicBool) {
        static FIRED: AtomicU32 = AtomicU32::new(0);
        let limit = match self.kind {
            FaultKind::Lost(count) => count,
            _ => 1,
        };
        let fired = FIRED.load(Ordering::Relaxed);
        if fired >= limit {
            return;
        }
        let mut state = lock(&self.state);
        let began = *state.began.get_or_insert_with(Instant::now);
        if state.fired || (fired == 0 && began.elapsed() < self.after) {
            return;
        }
        state.fired = true;
        if FIRED.fetch_add(1, Ordering::SeqCst) >= limit {
            return;
        }
        match self.kind {
            FaultKind::Stall(duration) => {
                state.until = Some(Instant::now() + duration);
                isocast_diagnostics::diagnostic!("warn"; "injected GPU completion stall for {} ms", duration.as_millis());
            }
            FaultKind::Lost(_) => {
                lost.store(true, Ordering::Release);
                isocast_diagnostics::diagnostic!("warn"; "injected GPU device loss");
            }
            FaultKind::PollPanic => {
                state.panic = true;
                isocast_diagnostics::diagnostic!("warn"; "injected GPU completion poll panic");
            }
        }
    }

    fn complete(&self, complete: Box<dyn FnOnce() + Send>) {
        let mut state = lock(&self.state);
        if state.until.is_some() {
            state.held.push(complete);
        } else {
            drop(state);
            complete();
        }
    }

    fn poll(
        &self,
        device: &wgpu::Device,
        kind: wgpu::PollType,
    ) -> Result<wgpu::PollStatus, wgpu::PollError> {
        let (remaining, held) = {
            let mut state = lock(&self.state);
            if std::mem::take(&mut state.panic) {
                drop(state);
                panic!("injected GPU completion poll panic");
            }
            match state.until {
                Some(until) if Instant::now() < until => (
                    Some(until.saturating_duration_since(Instant::now())),
                    Vec::new(),
                ),
                Some(_) => {
                    state.until = None;
                    (None, std::mem::take(&mut state.held))
                }
                None => (None, Vec::new()),
            }
        };
        for complete in held {
            complete();
        }
        if let Some(remaining) = remaining {
            // Native completion may also be observed by queue.submit on a
            // different thread; complete() holds those callbacks too.
            device.poll(wgpu::PollType::Poll)?;
            std::thread::sleep(remaining.min(Duration::from_secs(1)));
            return Err(wgpu::PollError::Timeout);
        }
        device.poll(kind)
    }
}

type OnComplete = Box<dyn FnOnce(Duration) + Send>;

/// A fence for a submitted picture. Callbacks only hand frames to bounded
/// queues; encoding and IO must never run on the polling/submit thread.
#[derive(Clone, Default)]
pub(crate) struct Completion(Arc<Completed>);

#[derive(Default)]
struct CompletedState {
    finished: Option<Duration>,
    callbacks: Vec<OnComplete>,
    after: Vec<Box<dyn FnOnce() + Send>>,
}

struct Completed {
    state: Mutex<CompletedState>,
    changed: Condvar,
    /// Fallback timestamp if `on_submitted_work_done` fires before
    /// `queue.submit` returns and sets `submitted`.
    created: Instant,
    submitted: OnceLock<Instant>,
    done: AtomicBool,
    cancelled: AtomicBool,
    lost: Arc<AtomicBool>,
}

impl Completed {
    fn new(lost: Arc<AtomicBool>) -> Self {
        Self {
            state: Mutex::default(),
            changed: Condvar::new(),
            created: Instant::now(),
            submitted: OnceLock::new(),
            done: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            lost,
        }
    }
}

impl Default for Completed {
    fn default() -> Self {
        Self::new(Arc::new(AtomicBool::new(false)))
    }
}

impl Completion {
    fn submitted_at(&self) -> Instant {
        self.0.submitted.get().copied().unwrap_or(self.0.created)
    }

    fn finish(&self) {
        let elapsed = self.submitted_at().elapsed();
        let after = loop {
            let callbacks = {
                let mut state = lock(&self.0.state);
                if state.finished.is_some() {
                    return;
                }
                if state.callbacks.is_empty() {
                    state.finished = Some(elapsed);
                    self.0.done.store(true, Ordering::Release);
                    break std::mem::take(&mut state.after);
                }
                std::mem::take(&mut state.callbacks)
            };
            for callback in callbacks {
                if !self.0.cancelled.load(Ordering::Acquire) && !self.0.lost.load(Ordering::Acquire)
                {
                    callback(elapsed);
                }
            }
        };
        self.0.changed.notify_all();
        for callback in after {
            callback();
        }
    }

    pub(crate) fn then(&self, callback: impl FnOnce(Duration) + Send + 'static) {
        let mut state = lock(&self.0.state);
        if let Some(elapsed) = state.finished {
            drop(state);
            if !self.0.cancelled.load(Ordering::Acquire) && !self.0.lost.load(Ordering::Acquire) {
                callback(elapsed);
            }
        } else {
            state.callbacks.push(Box::new(callback));
        }
    }

    /// Run `callback` after this submission is marked finished and its
    /// [`Self::then`] callbacks have completed, even on cancel or device loss.
    /// Used for ordering chains and waking waiters, never publishing pixels.
    pub(crate) fn after(&self, callback: impl FnOnce() + Send + 'static) {
        if self.0.done.load(Ordering::Acquire) {
            callback();
            return;
        }
        let mut state = lock(&self.0.state);
        if state.finished.is_some() {
            drop(state);
            callback();
        } else {
            state.after.push(Box::new(callback));
        }
    }

    pub(crate) fn ready(&self) -> Result<bool> {
        if self.0.lost.load(Ordering::Acquire) {
            return Err(GpuLost.into());
        }
        if self.0.done.load(Ordering::Acquire) {
            return Ok(true);
        }
        let elapsed = self.submitted_at().elapsed();
        if elapsed >= COMPLETION_TIMEOUT {
            if self.0.lost.load(Ordering::Acquire) {
                return Err(GpuLost.into());
            }
            if self.0.done.load(Ordering::Acquire) {
                return Ok(true);
            }
            return Err(GpuStalled { elapsed }.into());
        }
        Ok(false)
    }

    /// Only for final draining or a private output worker, never the compositor.
    pub(crate) fn wait(&self) -> Result<()> {
        if self.ready()? {
            return Ok(());
        }
        let deadline = self.submitted_at() + COMPLETION_TIMEOUT;
        let mut state = lock(&self.0.state);
        while state.finished.is_none() {
            if self.0.lost.load(Ordering::Acquire) {
                return Err(GpuLost.into());
            }
            if self.0.cancelled.load(Ordering::Acquire) {
                anyhow::bail!("the GPU submission was cancelled");
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            // Bound each slice so a device-lost callback (which does not track
            // individual `Completion` condvars) is noticed without waiting 1 s.
            let (next, _) = self
                .0
                .changed
                .wait_timeout(state, remaining.min(Duration::from_millis(50)))
                .unwrap_or_else(|e| e.into_inner());
            state = next;
        }
        let finished = state.finished.is_some();
        drop(state);
        if self.0.lost.load(Ordering::Acquire) {
            return Err(GpuLost.into());
        }
        if !finished {
            return Err(GpuStalled {
                elapsed: self.submitted_at().elapsed(),
            }
            .into());
        }
        Ok(())
    }
}

/// A producer can be at most three pictures ahead of GPU completion.
/// Holding its input frames cannot grow without bound during a driver stall.
pub const MAX_FRAMES_IN_FLIGHT: usize = 3;

#[derive(Default)]
pub(crate) struct InFlight(Vec<Completion>);

impl InFlight {
    pub(crate) fn available(&mut self) -> Result<bool> {
        let mut error = None;
        self.0.retain(|done| match done.ready() {
            Ok(true) => false,
            Ok(false) => true,
            Err(err) => {
                if error.is_none() {
                    error = Some(err);
                }
                true
            }
        });
        if let Some(err) = error {
            return Err(err);
        }
        Ok(self.0.len() < MAX_FRAMES_IN_FLIGHT)
    }

    pub(crate) fn submit(&mut self, gpu: &Gpu, commands: wgpu::CommandBuffer) -> Completion {
        // wgpu can run completion callbacks on ANY submitting thread.
        // Preserve this producer's tick order even if a later callback
        // starts on another thread before an earlier one has published.
        let done = gpu.submit(commands, self.0.last().cloned());
        self.0.push(done.clone());
        done
    }

    pub(crate) fn drain(&mut self) -> Result<()> {
        for done in &self.0 {
            done.wait()?;
        }
        self.0.clear();
        Ok(())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        for done in &self.0 {
            done.0.cancelled.store(true, Ordering::Release);
            if !done.0.done.load(Ordering::Acquire) {
                let _state = lock(&done.0.state);
                done.0.changed.notify_all();
            }
        }
    }
}

/// A frame whose pixels must not be read until its submission completes.
#[derive(Clone)]
pub(crate) struct PendingFrame<F> {
    frame: F,
    pub(crate) done: Option<Completion>,
}

impl<F: Clone + Send + 'static> PendingFrame<F> {
    pub(crate) fn new(frame: F, done: Completion) -> Self {
        // A caller may abandon the pending result (stop, resize or error).
        // Its native output buffer must still not return to the pool early.
        let held = frame.clone();
        done.then(move |_| drop(held));
        Self {
            frame,
            done: Some(done),
        }
    }

    pub(crate) fn ready(frame: F) -> Self {
        Self { frame, done: None }
    }

    pub(crate) fn map<U: Clone + Send + 'static>(self, f: impl FnOnce(F) -> U) -> PendingFrame<U> {
        // `PendingFrame::new` already registered a completion hold on the
        // original `F`, so dropping part of `F` here never returns a buffer to
        // its pool before the GPU finishes writing it.
        PendingFrame {
            frame: f(self.frame),
            done: self.done,
        }
    }

    pub(crate) fn into_completed(self) -> Result<F> {
        if let Some(done) = self.done {
            done.wait()?;
            done.ready()?; // A device lost during the wait cannot publish pixels.
        }
        Ok(self.frame)
    }

    pub(crate) fn then(self, send: impl FnOnce(F, Duration) + Send + 'static) {
        match self.done {
            Some(done) => done.then(move |elapsed| send(self.frame, elapsed)),
            None => send(self.frame, Duration::ZERO),
        }
    }
}

struct ThreadWaker(std::thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Run a wgpu future to completion; on native back ends they are ready at
/// once, and otherwise the thread parks instead of calling `yield_now`.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut context = TaskContext::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        std::thread::park();
    }
}

/// A video frame shown to the GPU as textures, without copying it. The
/// textures keep the frame alive until the GPU is done with them (except
/// those from [`FrameImporter::import_cached`]).
#[derive(Clone)]
pub struct GpuFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: GpuPixels,
}

impl GpuFrame {
    /// What its draw records need to know about its texels.
    pub(crate) fn texels(&self) -> Texels {
        Texels {
            width: self.width,
            height: self.height,
            kind: match &self.pixels {
                GpuPixels::Rgb(_) => TexelKind::Rgb,
                GpuPixels::Premultiplied(_) => TexelKind::Premultiplied,
                GpuPixels::YCbCr { coding, .. } | GpuPixels::YCbCrBiPlanar { coding, .. } => {
                    TexelKind::YCbCr(*coding)
                }
            },
        }
    }

    /// Backing textures used as cache identities. A multi-planar allocation
    /// appears twice; the renderer selects its distinct plane aspects.
    pub(crate) fn planes(&self) -> (&wgpu::Texture, &wgpu::Texture) {
        match &self.pixels {
            GpuPixels::Rgb(texture) | GpuPixels::Premultiplied(texture) => (texture, texture),
            GpuPixels::YCbCr { luma, chroma, .. } => (luma, chroma),
            GpuPixels::YCbCrBiPlanar { texture, .. } => (texture, texture),
        }
    }
}

#[derive(Clone)]
pub enum GpuPixels {
    /// RGB in one plane (any channel order the texture format names).
    Rgb(wgpu::Texture),
    /// RGB with premultiplied alpha, like a canvas a scene was drawn on.
    Premultiplied(wgpu::Texture),
    /// 4:2:0 Y'CbCr: a full-size luma plane and a half-size plane of
    /// interleaved Cb and Cr.
    YCbCr {
        luma: wgpu::Texture,
        chroma: wgpu::Texture,
        coding: YCbCr,
    },
    /// One real NV12 allocation, sampled through Plane0/R8Unorm and
    /// Plane1/Rg8Unorm views. Never independently tracked alias textures.
    YCbCrBiPlanar {
        texture: wgpu::Texture,
        coding: YCbCr,
    },
}

/// How Y'CbCr samples encode colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YCbCr {
    pub matrix: Matrix,
    /// Full range (0–255 for 8 bits) rather than video range (16–235).
    pub full_range: bool,
    /// Bits per sample, kept in the high bits of 8- or 16-bit texels.
    pub bits: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matrix {
    Bt601,
    Bt709,
    Bt2020,
}

/// Shows a platform's frames to the GPU without copying them.
pub trait FrameImporter: Send {
    type Frame;

    fn import(&mut self, frame: &Self::Frame) -> Result<GpuFrame>;

    /// Show an 8-bit BGRA frame (from a frame pool) to the GPU as a
    /// `Bgra8Unorm` texture it can draw into.
    fn target(&mut self, frame: &Self::Frame) -> Result<wgpu::Texture>;

    /// A BGRA render target cached by surface, without retaining the pool
    /// buffer. The caller holds the frame through GPU completion.
    fn target_cached(&mut self, frame: &Self::Frame) -> Result<Option<wgpu::Texture>> {
        let _ = frame;
        Ok(None)
    }

    /// Show a 4:2:0 Y'CbCr frame (from a Y'CbCr frame pool) to the GPU as
    /// textures it can draw into: its luma plane (`R8Unorm`, or `R16Unorm` for
    /// 10-bit) and its half-size plane of interleaved Cb and Cr (`Rg8Unorm`,
    /// or `Rg16Unorm` for 10-bit).
    fn ycbcr_target(&mut self, frame: &Self::Frame) -> Result<(wgpu::Texture, wgpu::Texture)>;

    /// [`FrameImporter::import`], but with textures kept for the frame's
    /// surface and given again for every frame in it: capture and decoder
    /// pools recycle a few surfaces, so after the first second every frame
    /// finds its textures (and the compositor their bind groups). The
    /// textures don't keep the frame alive: the caller holds the frame until
    /// the GPU has drawn from it. `None` if the platform can't (then use
    /// `import`).
    fn import_cached(&mut self, frame: &Self::Frame) -> Result<Option<GpuFrame>> {
        let _ = frame;
        Ok(None)
    }

    /// [`FrameImporter::ycbcr_target`], with the textures kept for the
    /// frame's surface in the same way; `None` if the platform can't.
    fn ycbcr_target_cached(
        &mut self,
        frame: &Self::Frame,
    ) -> Result<Option<(wgpu::Texture, wgpu::Texture)>> {
        let _ = frame;
        Ok(None)
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    #[test]
    fn checked_texture_creation_refuses_oversized_and_zero_dimensions() {
        let gpu = Gpu::new().expect("test GPU");
        let max = gpu.max_texture_dimension_2d();
        assert!(gpu.check_texture_size(max, max).is_ok());
        for (w, h) in [
            (0, 100),
            (100, 0),
            (max + 1, 100),
            (100, max + 1),
            (40_000, 100),
        ] {
            let err = crate::scene::canvas_texture(&gpu, wgpu::TextureFormat::Bgra8Unorm, (w, h))
                .unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains(&format!("{w}×{h}")),
                "expected size {w}×{h} in error: {msg}"
            );
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn preview_gpu_cache_shares_and_replaces_when_lost() {
        let slot: Mutex<Option<Gpu>> = Mutex::new(None);
        let open_fresh = || Gpu::open(|| {}, false, |_, _| None);
        let first = Gpu::cached_in(&slot, open_fresh).expect("first GPU");
        let second = Gpu::cached_in(&slot, || unreachable!("must reuse live preview GPU"))
            .expect("second GPU");
        assert!(Arc::ptr_eq(&first.lost, &second.lost));
        first.lost.store(true, Ordering::Release);
        let third = Gpu::cached_in(&slot, open_fresh).expect("replacement GPU");
        assert!(!Arc::ptr_eq(&first.lost, &third.lost));
        assert!(!third.is_lost());
    }

    #[test]
    fn chained_completion_releases_holds_on_cancel_and_loss() {
        for lose in [false, true] {
            let lost = Arc::new(AtomicBool::new(false));
            let done1 = Completion(Arc::new(Completed::new(lost.clone())));
            let done2 = Completion(Arc::new(Completed::new(lost.clone())));
            let ran = Arc::new(AtomicBool::new(false));
            let held = Arc::new(());
            let weak = Arc::downgrade(&held);
            let ran_cb = ran.clone();
            done2.then(move |_| {
                drop(held);
                ran_cb.store(true, Ordering::SeqCst);
            });
            let chained = done2.clone();
            done1.after(move || chained.finish());
            if lose {
                lost.store(true, Ordering::Release);
            } else {
                done1.0.cancelled.store(true, Ordering::Release);
                done2.0.cancelled.store(true, Ordering::Release);
            }
            done1.finish();
            assert!(!ran.load(Ordering::SeqCst), "user callback must not run");
            assert!(weak.upgrade().is_none(), "held payload must be dropped");
            let started = Instant::now();
            let waited = done2.wait();
            assert!(started.elapsed() < Duration::from_millis(250));
            if lose {
                assert!(waited.unwrap_err().is::<GpuLost>());
            } else {
                assert!(waited.is_ok());
            }
        }
    }

    #[test]
    fn completion_reports_typed_stall_and_loss_and_prunes_in_flight() {
        let lost = Arc::new(AtomicBool::new(false));
        let past = Instant::now()
            .checked_sub(Duration::from_secs(2))
            .expect("monotonic clock past 2 s");
        let mut stale_inner = Completed::new(lost.clone());
        stale_inner.created = past;
        let stale = Completion(Arc::new(stale_inner));
        let err = stale.ready().unwrap_err();
        assert!(err.is::<GpuStalled>());
        assert!(err.to_string().contains("within one second"));
        // A post-submit stamp overrides the pre-submit creation time.
        let _ = stale.0.submitted.set(Instant::now());
        assert!(!stale.ready().unwrap());

        let finished = Completion(Arc::new(Completed::new(lost.clone())));
        finished.finish();
        let mut in_flight = InFlight(vec![finished, stale.clone()]);
        assert!(in_flight.available().unwrap());
        assert_eq!(in_flight.0.len(), 1);

        lost.store(true, Ordering::Release);
        assert!(in_flight.available().unwrap_err().is::<GpuLost>());
        assert!(stale.wait().unwrap_err().is::<GpuLost>());
    }

    #[test]
    fn block_on_wakes_and_poll_handle_marks_closed() {
        let ready = Arc::new(AtomicBool::new(false));
        let spawned = Arc::new(AtomicBool::new(false));
        let value = block_on(std::future::poll_fn(|cx| {
            if ready.load(Ordering::Acquire) {
                return Poll::Ready(42);
            }
            if !spawned.swap(true, Ordering::AcqRel) {
                let ready = ready.clone();
                let waker = cx.waker().clone();
                std::thread::spawn(move || {
                    ready.store(true, Ordering::Release);
                    waker.wake();
                });
            }
            Poll::Pending
        }));
        assert_eq!(value, 42);

        let queue = Arc::new(PollQueue::default());
        let handle = Arc::new(PollHandle(queue.clone()));
        let clone = handle.clone();
        queue.nudge();
        assert!(lock(&queue.state).nudge);
        drop(handle);
        assert!(!lock(&queue.state).closed);
        drop(clone);
        assert!(lock(&queue.state).closed);
    }

    #[test]
    fn to_ycbcr_10bit_matches_bt709_video_range_codes() {
        // Every 10-bit code round-trips cleanly through f32 and 16-bit UNORM.
        for code in 0u16..1024 {
            let unorm = (f32::from(code) * 64.0) / 65535.0;
            assert_eq!((unorm * 65535.0).round() as u16, code << 6, "code {code}");
        }

        let gpu = Gpu::new().expect("test GPU");
        #[cfg(target_os = "macos")]
        assert!(
            gpu.supports_ycbcr_10bit(),
            "Metal GPU must support R16Unorm/Rg16Unorm render targets"
        );
        if !gpu.supports_ycbcr_10bit() {
            return;
        }

        let make_tex = |width, height, format, usage| {
            gpu.create_texture_checked(&wgpu::TextureDescriptor {
                label: Some("ycbcr10 test"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
            .unwrap()
        };
        let src = make_tex(
            2,
            2,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        );
        let luma = make_tex(
            2,
            2,
            wgpu::TextureFormat::R16Unorm,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let chroma = make_tex(
            1,
            1,
            wgpu::TextureFormat::Rg16Unorm,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let src_view = src.create_view(&Default::default());
        let luma_view = luma.create_view(&Default::default());
        let chroma_view = chroma.create_view(&Default::default());
        let to_ycbcr = crate::ycbcr::ToYCbCr::new(&gpu);
        let bound = to_ycbcr.bind(&gpu, &src);

        let row = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let make_buf = |rows: u32| {
            gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("ycbcr10 readback"),
                size: u64::from(row) * u64::from(rows),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            })
        };
        let luma_buf = make_buf(2);
        let chroma_buf = make_buf(1);

        let cases = [
            ("black", wgpu::Color::BLACK, (64u16, 512u16, 512u16)),
            ("white", wgpu::Color::WHITE, (940, 512, 512)),
            ("red", wgpu::Color::RED, (250, 409, 960)),
            ("green", wgpu::Color::GREEN, (691, 167, 105)),
            ("blue", wgpu::Color::BLUE, (127, 960, 471)),
        ];
        for (name, color, (want_y, want_cb, want_cr)) in cases {
            let mut encoder = gpu.device.create_command_encoder(&Default::default());
            {
                let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &src_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(color),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
            }
            to_ycbcr.encode_10bit(&gpu, &mut encoder, &bound, &luma_view, &chroma_view);
            encoder.copy_texture_to_buffer(
                luma.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &luma_buf,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(row),
                        rows_per_image: Some(2),
                    },
                },
                luma.size(),
            );
            encoder.copy_texture_to_buffer(
                chroma.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &chroma_buf,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(row),
                        rows_per_image: Some(1),
                    },
                },
                chroma.size(),
            );
            let submission = gpu.queue.submit([encoder.finish()]);
            let (tx_y, rx_y) = std::sync::mpsc::channel();
            let (tx_c, rx_c) = std::sync::mpsc::channel();
            luma_buf.slice(..).map_async(wgpu::MapMode::Read, move |r| {
                let _ = tx_y.send(r);
            });
            chroma_buf
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |r| {
                    let _ = tx_c.send(r);
                });
            gpu.poll_checked(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(Duration::from_secs(5)),
            })
            .unwrap();
            rx_y.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
            rx_c.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();

            let y_slice = luma_buf.slice(..);
            let y_map = y_slice.get_mapped_range().unwrap();
            for py in 0..2usize {
                for px in 0..2usize {
                    let at = py * row as usize + px * 2;
                    let got = u16::from_le_bytes([y_map[at], y_map[at + 1]]);
                    assert_eq!(got, want_y << 6, "{name} luma ({px}, {py})");
                }
            }
            let c_slice = chroma_buf.slice(..);
            let c_map = c_slice.get_mapped_range().unwrap();
            let got_cb = u16::from_le_bytes([c_map[0], c_map[1]]);
            let got_cr = u16::from_le_bytes([c_map[2], c_map[3]]);
            assert_eq!(got_cb, want_cb << 6, "{name} Cb");
            assert_eq!(got_cr, want_cr << 6, "{name} Cr");
            drop((y_map, c_map));
            luma_buf.unmap();
            chroma_buf.unmap();
        }
    }
}
