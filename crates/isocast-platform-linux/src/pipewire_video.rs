//! Portal-authorized PipeWire video, copied from SHM or LINEAR DMA-BUF into bounded BGRA
//! frames. All PipeWire objects and callbacks stay on one owned thread.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::io::Cursor;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use isocast_engine::{CaptureFormat, FramePool as _, Time, VideoSink};
use pipewire::{self as pw, properties::properties, proxy::ProxyT, spa};
use spa::buffer::meta::{MetaHeader, MetaHeaderFlags};
use spa::param::video::{VideoFlags, VideoFormat, VideoInfoRaw};
use spa::pod::{ChoiceValue, Object, Pod, Property, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags};

use crate::pw_loop::WorkerLoop;

use crate::frames::{Frame, FramePool};
use crate::tiled;

const START_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_FPS: u32 = 240;
/// Upper bound for the lower-priority fallback offer when a producer only
/// exposes a fixed or higher refresh rate (e.g. 144/360/480 Hz).
const FALLBACK_MAX_FPS: u32 = 1000;
const MAX_DRAIN: u64 = 64;
const DMA_SYNC_TIMEOUT: Duration = Duration::from_secs(2);
const DMA_SYNC_END_CANCEL_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_TIMESTAMP_AGE_NS: i64 = 10_000_000_000;
const MAX_TIMESTAMP_FUTURE_NS: i64 = 1_000_000;
const DROP_REPORT_INTERVAL: Duration = Duration::from_secs(5);
const MAX_DIMENSION: u32 = 8192;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const UNDATED_NOTE: &str = "using estimated frame timing because the desktop omitted a monotonic \
                            capture timestamp; Cover stays held after uncover until a confirmed \
                            frame arrives";

struct Stop {
    cancelled: AtomicBool,
    refresh: AtomicBool,
    undated: AtomicBool,
    wake: OwnedFd,
}

impl Stop {
    fn new() -> Result<Self> {
        // SAFETY: creates a close-on-exec, non-blocking eventfd with no pointers.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error())
                .context("creating PipeWire wakeup eventfd");
        }
        Ok(Self {
            cancelled: AtomicBool::new(false),
            refresh: AtomicBool::new(false),
            undated: AtomicBool::new(false),
            // SAFETY: eventfd succeeded and returned a fresh owned descriptor.
            wake: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    fn signal(&self) {
        let one = 1u64.to_ne_bytes();
        // SAFETY: wake is a live non-blocking eventfd; 8 bytes is its exact write size.
        unsafe { libc::write(self.wake.as_raw_fd(), one.as_ptr().cast(), one.len()) };
    }

    fn request(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.signal();
    }

    fn request_frame(&self) {
        if !self.refresh.swap(true, Ordering::AcqRel) {
            self.signal();
        }
    }

    fn take_refresh(&self) -> bool {
        self.refresh.swap(false, Ordering::AcqRel)
    }

    fn set_undated(&self, undated: bool) {
        self.undated.store(undated, Ordering::Release);
    }

    fn is_undated(&self) -> bool {
        self.undated.load(Ordering::Acquire)
    }

    fn is_set(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn drain(&self) {
        let mut buf = [0u8; 8];
        // SAFETY: wake is a live non-blocking eventfd; 8 bytes is its exact read size.
        unsafe { libc::read(self.wake.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    }
}

pub struct Capture {
    stop: Arc<Stop>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    /// Ask the PipeWire loop thread to flush queued buffers and cycle the
    /// stream active state so the producer emits a fresh frame.
    pub fn request_frame(&self) {
        self.stop.request_frame();
    }

    /// Why Cover may stay held after uncover on this capture, if applicable.
    pub fn note(&self) -> Option<String> {
        self.stop.is_undated().then(|| UNDATED_NOTE.to_string())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.request();
        if let Some(thread) = self.thread.take() {
            // The eventfd wakes the loop even when the producer is silent.
            // Joining also guarantees no sink callbacks survive this handle.
            let _ = thread.join();
        }
    }
}

pub fn start(
    remote: OwnedFd,
    node: u32,
    fps: u32,
    node_removed: impl FnOnce() -> String + Send + 'static,
    sink: VideoSink<Frame>,
) -> Result<(Capture, CaptureFormat)> {
    ensure!(
        node != u32::MAX,
        "PipeWire video node: an explicit portal node is required"
    );
    ensure!(
        (1..=MAX_FPS).contains(&fps),
        "PipeWire video fps: expected 1..={MAX_FPS}"
    );
    let stop = Arc::new(Stop::new()?);
    let (ready, receive) = mpsc::sync_channel(1);
    let worker_stop = stop.clone();
    let thread = thread::Builder::new()
        .name("pipewire-video".into())
        .spawn(move || {
            let sink = Arc::new(sink);
            let started = Arc::new(AtomicBool::new(false));
            let result = run(
                remote,
                node,
                fps,
                sink.clone(),
                worker_stop.clone(),
                started.clone(),
                ready.clone(),
            );
            let reason = match result {
                Ok(End::Cancelled) => return,
                _ if worker_stop.is_set() => return,
                Ok(End::NodeRemoved) => node_removed(),
                Err(error) => format!("PipeWire video: {error:#}"),
            };
            if started.load(Ordering::Acquire) {
                (sink.stopped)(reason);
            } else {
                let _ = ready.try_send(Err(anyhow::anyhow!(reason)));
            }
        })
        .context("starting PipeWire video thread")?;
    let capture = Capture {
        stop,
        thread: Some(thread),
    };
    // On either error the local handle drops, cancels, and joins. The portal
    // session itself belongs to the caller, not to this capture.
    let format = receive
        .recv_timeout(START_TIMEOUT)
        .context("PipeWire video: no valid mapped frame within 15 seconds")??;
    Ok((capture, format))
}

struct State {
    format: Option<CaptureFormat>,
    /// The stream's own size. `format` keeps the first one, rounded down to
    /// even; a stream of another size is scaled to fit it.
    stream: (u32, u32),
    pixels: VideoFormat,
    /// None while unconfigured, including between two Format events.
    transport: Option<Transport>,
    gpu: Option<(tiled::Importer, tiled::Identity)>,
    images: HashMap<*const spa::sys::spa_data, Arc<tiled::Imported>>,
    fallback: Vec<Vec<u8>>,
    shm_fallback: Vec<Vec<u8>>,
    allow_linear: bool,
    /// Whether any format negotiated on this stream attempt carried a DRM
    /// modifier. Stays true across `Format(None)` and in-place fallback
    /// renegotiation to SHM so a following buffer allocation error still
    /// triggers a clean SHM-only reconnect.
    saw_dma: Rc<Cell<bool>>,
    fallback_deadline: Rc<Cell<Option<Instant>>>,
    /// Keyed by the first spa_data's address, not its recyclable fd number.
    mappings: HashMap<*const spa::sys::spa_data, DmaMapping>,
    scale_columns: ScaleColumns,
    warned_mismatch: bool,
    warned_stride: bool,
    warned_undated: bool,
    drops: DropStats,
    wait_stats: Option<WaitStats>,
    pool: Option<FramePool>,
    sink: Arc<VideoSink<Frame>>,
    stop: Arc<Stop>,
    started: Arc<AtomicBool>,
    ready: mpsc::SyncSender<Result<CaptureFormat>>,
    failure: Rc<RefCell<Option<String>>>,
    startup: Rc<RefCell<String>>,
}

enum End {
    Cancelled,
    NodeRemoved,
}

#[derive(Clone, Copy, PartialEq)]
enum Transport {
    Shm,
    Linear,
    Tiled(u64),
}

/// Opt-in hardware qualification. Measure explicit producer/GPU waits only,
/// not memcpy, format conversion or an idle PipeWire graph. SHM has no fence.
#[derive(Default)]
struct WaitStats {
    frames: u32,
    total: Duration,
    max: Duration,
    transport: Option<Transport>,
}

impl WaitStats {
    fn record(&mut self, transport: Transport, elapsed: Duration) {
        if self.transport != Some(transport) {
            *self = Self {
                transport: Some(transport),
                ..Default::default()
            };
        }
        self.frames += 1;
        self.total += elapsed;
        self.max = self.max.max(elapsed);
        if self.frames == 60 {
            let name = match transport {
                Transport::Shm => "shm",
                Transport::Linear => "linear",
                Transport::Tiled(_) => "tiled",
            };
            isocast_diagnostics::diagnostic!("info"; "PipeWire frame waits: transport={name} frames={} total_ns={} max_ns={}",self.frames,self.total.as_nanos(),self.max.as_nanos());
            *self = Self::default();
        }
    }
}

pub(super) fn timed<T>(elapsed: &mut Option<Duration>, f: impl FnOnce() -> T) -> T {
    let Some(total) = elapsed else {
        return f();
    };
    let start = Instant::now();
    let result = f();
    *total += start.elapsed();
    result
}

struct DropStats {
    pool: u64,
    skipped: u64,
    reported: (u64, u64),
    report_at: Instant,
}

impl DropStats {
    fn new() -> Self {
        Self {
            pool: 0,
            skipped: 0,
            reported: (0, 0),
            report_at: Instant::now(),
        }
    }

    fn report(&mut self) {
        let current = (self.pool, self.skipped);
        if current != self.reported {
            isocast_diagnostics::diagnostic!(
                "warn";
                "PipeWire screen capture dropped frames: pool={}, skipped={}",
                self.pool,
                self.skipped
            );
            self.reported = current;
            self.report_at = Instant::now();
        }
    }

    fn maybe_report(&mut self) {
        if (self.pool, self.skipped) != self.reported
            && self.report_at.elapsed() >= DROP_REPORT_INTERVAL
        {
            self.report();
        }
    }
}

impl Drop for DropStats {
    fn drop(&mut self) {
        self.report();
    }
}

#[derive(Default)]
struct ScaleColumns {
    in_width: usize,
    out_width: usize,
    indices: Vec<usize>,
}

impl ScaleColumns {
    fn get(&mut self, in_width: usize, out_width: usize) -> &[usize] {
        if self.in_width != in_width || self.out_width != out_width {
            self.indices.clear();
            self.indices
                .extend((0..out_width).map(|x| x * in_width / out_width));
            self.in_width = in_width;
            self.out_width = out_width;
        }
        &self.indices
    }
}

fn iterate_until(mainloop: &WorkerLoop, deadline: Option<Instant>) -> Result<()> {
    match deadline {
        Some(at) => {
            let wait = at.saturating_duration_since(Instant::now());
            // Round sub-millisecond waits up to 1 ms so we never busy-poll
            // right before a deadline, and stay inside PipeWire's c_int ms.
            let ms = wait.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as u64;
            mainloop.iterate(Duration::from_millis(ms))
        }
        None => {
            // SAFETY: WorkerLoop enters its loop in `new` and leaves in `Drop`
            // on this thread; the attached eventfd wakes it on stop.
            let result = unsafe {
                mainloop
                    .main_loop()
                    .loop_()
                    .iterate_unguarded(pw::loop_::Timeout::Infinite)
            };
            ensure!(
                result >= 0 || result == -libc::EINTR,
                "PipeWire loop failed: {result}"
            );
            Ok(())
        }
    }
}

fn is_probe_error(id: u32, probe_proxies: &BTreeSet<u32>) -> bool {
    id != pw::core::PW_ID_CORE && probe_proxies.contains(&id)
}

fn record_device_id(seen: &RefCell<Result<Vec<u64>>>, pod: Option<&Pod>) {
    let Some(pod) = pod else { return };
    let mut result = seen.borrow_mut();
    if let Ok(ids) = &mut *result {
        match tiled::device_id(pod) {
            Ok(Some(id)) if !ids.contains(&id) => ids.push(id),
            Ok(_) => (),
            Err(error) => *result = Err(error),
        }
    }
}

fn sync_until(
    core: &pw::core::CoreRc,
    worker: &WorkerLoop,
    deadline: Instant,
    stop: &Stop,
    node_removed: &Cell<bool>,
) -> Result<()> {
    let done = Rc::new(Cell::new(false));
    let flag = done.clone();
    let seq = core.sync(0)?;
    let _barrier = core
        .add_listener_local()
        .done(move |id, s| {
            if id == pw::core::PW_ID_CORE && s == seq {
                flag.set(true);
            }
        })
        .register();
    while !done.get() {
        ensure!(
            !stop.is_set() && !node_removed.get(),
            "portal node format query interrupted"
        );
        ensure!(
            Instant::now() < deadline,
            "portal node format query timed out"
        );
        iterate_until(worker, Some(deadline))?;
    }
    Ok(())
}

/// Older portals do not report DRM device IDs. On hybrid systems this means
/// we cannot safely propose any tiled format before seeing a buffer.
fn advertised_devices(
    core: &pw::core::CoreRc,
    registry: &pw::registry::RegistryRc,
    worker: &WorkerLoop,
    target: u32,
    probe_proxies: &Rc<RefCell<BTreeSet<u32>>>,
    stop: &Stop,
    node_removed: &Cell<bool>,
) -> Result<Vec<u64>> {
    let ids = Rc::new(RefCell::new(Ok(Vec::new())));
    let found = ids.clone();
    let keep_node = Rc::new(RefCell::new(None));
    let bound_node = keep_node.clone();
    let keep_ports = Rc::new(RefCell::new(Vec::new()));
    let bound_ports = keep_ports.clone();
    let proxies = probe_proxies.clone();
    let weak = registry.downgrade();
    let _globals = registry
        .add_listener_local()
        .global(move |global| {
            if !global
                .permissions
                .contains(pw::permissions::PermissionFlags::X)
            {
                return;
            }
            let Some(registry) = weak.upgrade() else {
                return;
            };
            if global.id == target && global.type_ == pw::types::ObjectType::Node {
                let Ok(node) = registry.bind::<pw::node::Node, _>(global) else {
                    return;
                };
                proxies.borrow_mut().insert(node.upcast_ref().id());
                let seen = found.clone();
                let l = node
                    .add_listener_local()
                    .param(move |_, _, _, _, pod| record_device_id(&seen, pod))
                    .register();
                node.enum_params(0, Some(spa::param::ParamType::EnumFormat), 0, 256);
                *bound_node.borrow_mut() = Some((l, node));
            } else if global.type_ == pw::types::ObjectType::Port
                && global.props.is_some_and(|props| {
                    props.get("node.id").and_then(|v| v.parse::<u32>().ok()) == Some(target)
                        && props.get("port.direction") == Some("out")
                })
            {
                let Ok(port) = registry.bind::<pw::port::Port, _>(global) else {
                    return;
                };
                proxies.borrow_mut().insert(port.upcast_ref().id());
                let seen = found.clone();
                let l = port
                    .add_listener_local()
                    .param(move |_, _, _, _, pod| record_device_id(&seen, pod))
                    .register();
                bound_ports.borrow_mut().push((l, port));
            }
        })
        .register();
    // First discover the node and its output ports, then wait for the node's
    // EnumFormat replies. Some producers publish EnumFormat only on the output
    // port, so query bound output ports as a fallback when the node gives none.
    let deadline = Instant::now() + Duration::from_secs(1);
    sync_until(core, worker, deadline, stop, node_removed)?;
    if keep_node.borrow().is_some() {
        sync_until(core, worker, deadline, stop, node_removed)?;
    }
    if ids.borrow().as_ref().is_ok_and(Vec::is_empty) && !keep_ports.borrow().is_empty() {
        for (_, port) in keep_ports.borrow().iter() {
            port.enum_params(0, Some(spa::param::ParamType::EnumFormat), 0, 256);
        }
        sync_until(core, worker, deadline, stop, node_removed)?;
    }
    ensure!(
        keep_node.borrow().is_some() || !keep_ports.borrow().is_empty(),
        "portal node unavailable for format probe"
    );
    ids.replace(Ok(Vec::new()))
}

fn run(
    remote: OwnedFd,
    node: u32,
    fps: u32,
    sink: Arc<VideoSink<Frame>>,
    stop: Arc<Stop>,
    started: Arc<AtomicBool>,
    ready: mpsc::SyncSender<Result<CaptureFormat>>,
) -> Result<End> {
    pw::sys::require_supported().map_err(anyhow::Error::msg)?;
    pw::init();
    let mainloop = WorkerLoop::new()?;
    let wake_stop = stop.clone();
    let _wake = mainloop.main_loop().loop_().add_io(
        stop.wake.as_raw_fd(),
        spa::support::system::IoFlags::IN,
        move |_| wake_stop.drain(),
    );
    let context = pw::context::ContextRc::new(mainloop.main_loop(), None)?;
    // PipeWire takes ownership and closes the fd on both connect failure and
    // disconnect. No raw-fd duplicate or second owner is retained here.
    let core = context.connect_fd_rc(remote, None)?;
    let failure = Rc::new(RefCell::new(None));
    let startup = Rc::new(RefCell::new("no format or buffers received".into()));
    let deadline = Instant::now() + START_TIMEOUT - Duration::from_millis(100);
    let core_failure = failure.clone();
    // Retain probe proxy IDs until a post-destroy core.sync completes so a
    // late refused EnumFormat after a probe timeout cannot kill SHM capture.
    // stream.connect runs before the next iterate, while dropped probe proxies
    // are still zombies awaiting remove_id, so their IDs cannot collide.
    let probe_proxies = Rc::new(RefCell::new(BTreeSet::new()));
    let probe_error = Rc::new(Cell::new(false));
    let probe_drain = Rc::new(RefCell::new(None));
    let draining_retry = Rc::new(Cell::new(false));
    let (error_proxies, query_failed) = (probe_proxies.clone(), probe_error.clone());
    let draining_error = draining_retry.clone();
    let (drain_proxies, drain_seq) = (probe_proxies.clone(), probe_drain.clone());
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _, code, message| {
            // Discovering the optional GPU identity must not break SHM on a
            // portal that permits linking to a node but refuses EnumFormat.
            if is_probe_error(id, &error_proxies.borrow()) {
                query_failed.set(true);
                return;
            }
            // Ignore late errors from a torn-down DMA-BUF stream while draining
            // a core.sync before the SHM-only retry.
            if draining_error.get() && id != pw::core::PW_ID_CORE {
                return;
            }
            core_failure
                .borrow_mut()
                .get_or_insert_with(|| format!("remote error on object {id} ({code}): {message}"));
        })
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE {
                let mut pending = drain_seq.borrow_mut();
                if pending.as_ref() == Some(&seq) {
                    *pending = None;
                    drain_proxies.borrow_mut().clear();
                }
            }
        })
        .register();
    // A vanished portal node (the portal restarted, or dropped the stream
    // without closing the session) sends no portal `Closed`: report it here
    // rather than rely on the session manager destroying our node.
    let registry = core.get_registry_rc()?;
    let node_removed = Rc::new(Cell::new(false));
    let removed = node_removed.clone();
    let _registry_listener = registry
        .add_listener_local()
        .global_remove(move |id| {
            if id == node {
                removed.set(true);
            }
        })
        .register();
    let mut gpu = tiled::Importer::probe().and_then(|gpu| {
        let ids = advertised_devices(
            &core,
            &registry,
            &mainloop,
            node,
            &probe_proxies,
            &stop,
            &node_removed,
        );
        if !probe_proxies.borrow().is_empty()
            && let Ok(seq) = core.sync(0)
        {
            *probe_drain.borrow_mut() = Some(seq);
        }
        if probe_error.get() {
            return None;
        }
        let ids = ids.inspect_err(|error| isocast_diagnostics::diagnostic!("info"; "PipeWire tiled offer withheld: {error:#}")).ok()?;
        let Some(identity) = gpu.identity(&ids) else {
            isocast_diagnostics::diagnostic!("info"; "PipeWire tiled offer withheld: no verified exporter GPU (advertised DRM device ids: {ids:?})");
            return None;
        };
        Some((gpu, identity))
    });
    if stop.is_set() {
        return Ok(End::Cancelled);
    }
    if node_removed.get() {
        return Ok(End::NodeRemoved);
    }
    let shm_fallback = shm_offers(fps)?;
    let fallback = fallback_offers(fps)?;
    // No driver's tiled implementation has passed the hardware A/B gate.
    // SHM, then LINEAR, remain preferred even when Vulkan can import tiles.
    let mut offers = fallback.clone();
    if let Some((gpu, id)) = &gpu {
        for capped in [true, false] {
            for pixels in [
                VideoFormat::BGRA,
                VideoFormat::BGRx,
                VideoFormat::RGBA,
                VideoFormat::RGBx,
            ] {
                for offer in tiled_offers(fps, pixels, gpu.modifiers(pixels), *id, capped) {
                    offers.push(serialize(offer)?);
                }
            }
        }
    }
    let mut first_alloc_error: Option<String> = None;
    for shm_only in [false, true] {
        let stream = mainloop.stream(pw::stream::StreamBox::new(
            &core,
            "Isocast screen capture",
            properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
                "node.name" => "isocast-screen-capture",
                // With DONT_RECONNECT at connect: bind to the portal's node
                // only, never falling back, moving or relinking to another
                // source when it goes away.
                "node.dont-fallback" => "true",
                "node.dont-move" => "true",
            },
        )?);
        let fallback_deadline = Rc::new(Cell::new(None));
        let saw_dma = Rc::new(Cell::new(false));
        let state = State {
            format: None,
            stream: (0, 0),
            pixels: VideoFormat::BGRA,
            transport: None,
            gpu: if shm_only { None } else { gpu.take() },
            images: HashMap::new(),
            fallback: fallback.clone(),
            shm_fallback: shm_fallback.clone(),
            allow_linear: !shm_only,
            saw_dma: saw_dma.clone(),
            fallback_deadline: fallback_deadline.clone(),
            mappings: HashMap::new(),
            scale_columns: ScaleColumns::default(),
            warned_mismatch: false,
            warned_stride: false,
            warned_undated: false,
            drops: DropStats::new(),
            wait_stats: (std::env::var("ISOCAST_CAPTURE_WAIT_TIMINGS").as_deref() == Ok("1"))
                .then(WaitStats::default),
            pool: None,
            sink: sink.clone(),
            stop: stop.clone(),
            started: started.clone(),
            ready: ready.clone(),
            failure: failure.clone(),
            startup: startup.clone(),
        };
        let listener = stream
            .add_local_listener_with_user_data(state)
            .state_changed(|_, state, old, new| {
                let reason = match new {
                    pw::stream::StreamState::Error(reason) => Some(reason),
                    pw::stream::StreamState::Unconnected
                        if old != pw::stream::StreamState::Unconnected =>
                    {
                        Some("screen stream disconnected".into())
                    }
                    _ => None,
                };
                if let Some(reason) = reason {
                    state.failure.borrow_mut().get_or_insert(reason);
                }
            })
            .param_changed(move |stream, state, id, param| {
                if id != spa::param::ParamType::Format.as_raw() {
                    return;
                }
                state.transport = None;
                state.mappings.clear();
                state.images.clear();
                let Some(param) = param else { return };
                if let Err(error) = configure(stream, state, param, fps) {
                    state
                        .failure
                        .borrow_mut()
                        .get_or_insert_with(|| format!("negotiating screen format: {error:#}"));
                }
            })
            .remove_buffer(|_, state, raw| {
                // SAFETY: PipeWire supplies the live pw_buffer and spa_buffer in
                // this callback, before it can recycle the plane or close its fd.
                if let Some(buffer) = unsafe { raw.as_ref().and_then(|p| p.buffer.as_ref()) } {
                    state.mappings.remove(&buffer.datas.cast_const());
                    state.images.remove(&buffer.datas.cast_const());
                }
            })
            .process(|stream, state| {
                if state.stop.is_set() || state.failure.borrow().is_some() {
                    return;
                }
                if let Err(error) = catch_unwind(AssertUnwindSafe(|| process(stream, state)))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("screen frame callback panicked")))
                {
                    state
                        .failure
                        .borrow_mut()
                        .get_or_insert_with(|| format!("reading screen frame: {error:#}"));
                }
            })
            .register()?;
        let attempt_offers = if shm_only { &shm_fallback } else { &offers };
        stream.connect(
            spa::utils::Direction::Input,
            Some(node),
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::DONT_RECONNECT,
            &mut pods(attempt_offers)?,
        )?;
        let mut retry_reason = None;
        while !stop.is_set() {
            if node_removed.get() {
                return Ok(End::NodeRemoved);
            }
            let is_started = started.load(Ordering::Acquire);
            ensure!(
                is_started || Instant::now() < deadline,
                "no valid screen frame: {}",
                startup.borrow()
            );
            if let Some(reason) = failure.borrow_mut().take() {
                if should_retry_shm_only(is_started, shm_only, saw_dma.get(), &reason) {
                    retry_reason = Some(reason);
                    break;
                }
                if let Some(first) = first_alloc_error {
                    bail!(
                        "{reason} (SHM-only retry after DMA-BUF buffer allocation failed: {first})"
                    );
                }
                bail!(reason);
            }
            let fb_deadline = fallback_deadline.get();
            ensure!(
                !fb_deadline.is_some_and(|at| Instant::now() >= at),
                "producer did not renegotiate a fallback screen format within 5 seconds"
            );
            if is_started && stop.take_refresh() {
                refresh_stream(&stream);
                if failure.borrow().is_some() {
                    continue;
                }
            }
            let next_deadline = match ((!is_started).then_some(deadline), fb_deadline) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            iterate_until(&mainloop, next_deadline)?;
        }
        let Some(reason) = retry_reason else {
            // Locals drop in reverse order; the stream disconnects and flushes
            // its queued callbacks on this thread.
            return Ok(End::Cancelled);
        };
        // Drop the listener before the stream (see WorkerStream), then drain a
        // core round-trip so late errors from the failed DMA-BUF stream cannot
        // poison the SHM-only retry.
        drop(listener);
        drop(stream);
        isocast_diagnostics::diagnostic!(
            "info";
            "PipeWire DMA-BUF buffer allocation failed ({reason}); retrying with SHM only"
        );
        draining_retry.set(true);
        let drained = sync_until(&core, &mainloop, deadline, &stop, &node_removed);
        draining_retry.set(false);
        if stop.is_set() {
            return Ok(End::Cancelled);
        }
        if node_removed.get() {
            return Ok(End::NodeRemoved);
        }
        drained.context("draining failed PipeWire DMA-BUF stream before SHM retry")?;
        if let Some(err) = failure.borrow_mut().take()
            && !is_alloc_buffers_error(&err)
        {
            bail!(err);
        }
        first_alloc_error = Some(reason);
        *startup.borrow_mut() = "retrying with SHM only; no format or buffers received".into();
    }
    Ok(End::Cancelled)
}

fn refresh_stream(stream: &pw::stream::Stream) {
    if !matches!(
        stream.state(),
        pw::stream::StreamState::Streaming | pw::stream::StreamState::Paused
    ) {
        return;
    }
    // Pause, discard stale queued buffers without draining, and reactivate so
    // the producer sends a fresh frame. Never confirm undated frames by
    // draining N buffers: a compositor may reuse a cached picture.
    if let Err(error) = stream.set_active(false) {
        isocast_diagnostics::diagnostic!(
            "warn";
            "PipeWire screen refresh: set_active(false) failed: {error}"
        );
    }
    if let Err(error) = stream.flush(false) {
        isocast_diagnostics::diagnostic!(
            "warn";
            "PipeWire screen refresh: flush failed: {error}"
        );
    }
    if let Err(error) = stream.set_active(true) {
        isocast_diagnostics::diagnostic!(
            "warn";
            "PipeWire screen refresh: set_active(true) failed: {error}"
        );
    }
}

fn parse_screen_format(pod: &Pod, saw_dma: &Cell<bool>) -> Result<VideoInfoRaw> {
    let (kind, subtype) = spa::param::format_utils::parse_format(pod)?;
    ensure!(
        kind == spa::param::format::MediaType::Video
            && subtype == spa::param::format::MediaSubtype::Raw,
        "expected raw video"
    );
    let mut raw = VideoInfoRaw::new();
    // An optional SPA long of the wrong type is left untouched by parse.
    raw.set_modifier(u64::MAX);
    raw.parse(pod)?;
    if raw.flags().contains(VideoFlags::MODIFIER) {
        saw_dma.set(true);
    }
    Ok(raw)
}

fn configure(stream: &pw::stream::Stream, state: &mut State, pod: &Pod, fps: u32) -> Result<()> {
    let raw = parse_screen_format(pod, &state.saw_dma)?;
    let dma = raw.flags().contains(VideoFlags::MODIFIER);
    // The allocating peer may still be choosing a modifier. It publishes a
    // fixed Format before buffers arrive; never interpret an unfixed plane.
    if raw.flags().bits() & spa::sys::SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED != 0 {
        return Ok(());
    }
    ensure!(
        matches!(
            raw.format(),
            VideoFormat::BGRA
                | VideoFormat::BGRx
                | VideoFormat::RGBA
                | VideoFormat::RGBx
                | VideoFormat::RGB
                | VideoFormat::BGR
        ),
        "pixel format: expected BGRA, BGRx, RGBA, RGBx, RGB or BGR; got {:?}",
        raw.format()
    );
    let size = raw.size();
    ensure!(
        (1..=MAX_DIMENSION).contains(&size.width) && (1..=MAX_DIMENSION).contains(&size.height),
        "size: expected 1..=8192 on each axis; got {}x{}",
        size.width,
        size.height
    );
    if stale_fallback_format(
        dma,
        raw.modifier(),
        state.gpu.is_some(),
        state.allow_linear,
        state.fallback_deadline.get().is_some(),
    ) {
        return Ok(());
    }
    let transport = match (dma, raw.modifier()) {
        (false, _) => {
            isocast_diagnostics::diagnostic!("info"; "PipeWire negotiated {:?} {}x{} SHM", raw.format(), size.width, size.height);
            Transport::Shm
        }
        (true, DRM_FORMAT_MOD_LINEAR) => {
            ensure!(state.allow_linear, "unexpected LINEAR DMA-BUF format");
            isocast_diagnostics::diagnostic!("info"; "PipeWire negotiated {:?} {}x{} LINEAR DMA-BUF", raw.format(), size.width, size.height);
            Transport::Linear
        }
        (true, m) => {
            let (gpu, identity) = state.gpu.as_ref().context("unexpected tiled format")?;
            let selected = match tiled::device_id(pod) {
                Ok(selected) => selected,
                Err(error) => return fallback(stream, state, &error.to_string()),
            };
            if let tiled::Identity::Matched(id) = *identity
                && selected != Some(id)
            {
                return fallback(
                    stream,
                    state,
                    &format!(
                        "expected DRM device id {id}, negotiated {selected:?} for modifier {m:#018x}"
                    ),
                );
            }
            if let Some(id) = selected
                && !gpu.same_device(id)
            {
                return fallback(
                    stream,
                    state,
                    &format!(
                        "negotiated DRM device id {id} is not the engine GPU for modifier {m:#018x}"
                    ),
                );
            }
            if !gpu
                .modifiers(raw.format())
                .iter()
                .any(|p| p.value == m && size.width <= p.width && size.height <= p.height)
            {
                return fallback(
                    stream,
                    state,
                    &format!(
                        "Vulkan did not offer {:?} {}x{} with modifier {m:#018x}",
                        raw.format(),
                        size.width,
                        size.height
                    ),
                );
            }
            isocast_diagnostics::diagnostic!("info"; "PipeWire negotiated {:?} {}x{} DRM modifier {m:#018x}",raw.format(),size.width,size.height);
            Transport::Tiled(m)
        }
    };
    // Desktop streams may report 0/1 (variable rate). The engine records at
    // the requested rate; actual delivery timestamps remain independent.
    // The portal shares windows at any size, but H.264's 4:2:0 needs even
    // ones: drop the last column or row of an odd size. A stream that
    // changes size later (a resized window, a screen's new mode) keeps the
    // first size, and `process` scales its frames to fit.
    if state.format.is_none() {
        let format = CaptureFormat {
            width: even(size.width),
            height: even(size.height),
            fps,
        };
        state.pool = Some(FramePool::new(format.width, format.height)?);
        state.format = Some(format);
    }
    state.stream = (size.width, size.height);
    state.pixels = raw.format();
    *state.startup.borrow_mut() = format!(
        "negotiated {}x{} {:?}; no mapped buffer received",
        size.width,
        size.height,
        raw.format()
    );
    let types = if dma {
        1 << spa::sys::SPA_DATA_DmaBuf
    } else {
        (1 << spa::sys::SPA_DATA_MemPtr) | (1 << spa::sys::SPA_DATA_MemFd)
    };
    let buffers = serialize(Object {
        type_: spa::sys::SPA_TYPE_OBJECT_ParamBuffers,
        id: spa::sys::SPA_PARAM_Buffers,
        properties: vec![Property::new(
            spa::sys::SPA_PARAM_BUFFERS_dataType,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Flags {
                    default: types,
                    flags: vec![types],
                },
            ))),
        )],
    })?;
    let header = serialize(Object {
        type_: spa::sys::SPA_TYPE_OBJECT_ParamMeta,
        id: spa::sys::SPA_PARAM_Meta,
        properties: vec![
            Property::new(
                spa::sys::SPA_PARAM_META_type,
                Value::Id(spa::utils::Id(spa::sys::SPA_META_Header)),
            ),
            Property::new(
                spa::sys::SPA_PARAM_META_size,
                Value::Int(std::mem::size_of::<spa::sys::spa_meta_header>() as i32),
            ),
        ],
    })?;
    stream.update_params(&mut [
        Pod::from_bytes(&buffers).context("invalid buffer pod")?,
        Pod::from_bytes(&header).context("invalid metadata pod")?,
    ])?;
    state.transport = Some(transport);
    // Renegotiation succeeded; a static or minimized screen may not emit a
    // new frame right away, and startup still has START_TIMEOUT.
    state.fallback_deadline.set(None);
    Ok(())
}

/// `size` rounded down to an even number, at least 2, as H.264's 4:2:0
/// needs.
pub(crate) fn even(size: u32) -> u32 {
    (size & !1).max(2)
}

/// The bytes in one pixel of a negotiated packed format.
fn pixel_bytes(format: VideoFormat) -> Option<usize> {
    match format {
        VideoFormat::RGB | VideoFormat::BGR => Some(3),
        VideoFormat::BGRA | VideoFormat::BGRx | VideoFormat::RGBA | VideoFormat::RGBx => Some(4),
        _ => None,
    }
}

/// A chunk's row stride. A chunk that gives none (0) is read as tightly
/// packed rows of the stream's `size` only when its byte size is exactly
/// that; otherwise the stride stays 0 and `Layout::new` drops the chunk.
fn chunk_stride(stride: i32, bytes: u32, (width, height): (u32, u32), format: VideoFormat) -> i32 {
    if stride != 0 {
        return stride;
    }
    let row = pixel_bytes(format).and_then(|pixel| (width as usize).checked_mul(pixel));
    match row {
        Some(row) if row.checked_mul(height as usize) == Some(bytes as usize) => {
            i32::try_from(row).unwrap_or(0)
        }
        _ => 0,
    }
}

/// Whether a stream of `stream` size copies straight into `format`: the
/// same size, or one more column or row that is dropped.
fn fits((width, height): (u32, u32), format: CaptureFormat) -> bool {
    (format.width..=format.width + 1).contains(&width)
        && (format.height..=format.height + 1).contains(&height)
}

fn buffer_has_picture(buffer: &mut pw::buffer::Buffer<'_>) -> bool {
    if buffer.find_meta::<MetaHeader>().is_some_and(|header| {
        header
            .flags()
            .intersects(MetaHeaderFlags::CORRUPTED | MetaHeaderFlags::GAP)
    }) {
        return false;
    }
    let datas = buffer.datas_mut();
    if datas.len() != 1 {
        return false;
    }
    // SAFETY: PipeWire owns the dequeued buffer and its chunk until requeue.
    let Some(chunk) = (unsafe { datas[0].as_raw().chunk.as_ref() }) else {
        return false;
    };
    chunk.flags & 3 == 0
}

fn process(stream: &pw::stream::Stream, state: &mut State) -> Result<()> {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return Ok(());
    };
    let mut has_picture = buffer_has_picture(&mut buffer);
    let mut skipped = 0u64;
    for _ in 0..MAX_DRAIN {
        let Some(mut newer) = stream.dequeue_buffer() else {
            break;
        };
        let newer_ok = buffer_has_picture(&mut newer);
        if has_picture && !newer_ok {
            drop(newer);
            continue;
        }
        if has_picture {
            skipped += 1;
        }
        drop(buffer);
        buffer = newer;
        has_picture = newer_ok;
    }
    let (Some(format), Some(transport)) = (state.format, state.transport) else {
        return Ok(());
    };
    state.drops.skipped += skipped;
    // Keep the requeue-on-Drop guard *outside* the unwind boundary. A
    // panicking backend may have submitted the copy without returning a fence.
    let result = catch_unwind(AssertUnwindSafe(|| {
        read_frame(stream, state, &mut buffer, format, transport)
    }));
    if let Some((gpu, _)) = state.gpu.as_mut()
        && gpu.in_flight()
    {
        // Stream teardown reclaims this slot. Never hand it to the producer
        // as a completed frame, or free Vulkan's untracked image/staging now.
        std::mem::forget(buffer);
        tiled::disable_after_fault();
        gpu.retire();
        return match result {
            Ok(Err(error)) => {
                Err(error
                    .context("tiled fence unconfirmed; buffer withheld, disabling tiled capture"))
            }
            _ => Err(anyhow::anyhow!(
                "tiled submission did not complete; buffer withheld, disabling tiled capture"
            )),
        };
    }
    drop(buffer);
    if state.stop.is_set() {
        return Ok(());
    }
    let frame = match result {
        Ok(Ok(frame)) => frame,
        Ok(Err(error)) if matches!(transport, Transport::Tiled(_)) => {
            return fallback(stream, state, &format!("{error:#}"));
        }
        Ok(Err(error)) if matches!(transport, Transport::Linear) => {
            return fallback_to_shm(stream, state, &format!("{error:#}"));
        }
        Ok(Err(error)) => return Err(error),
        Err(_) if matches!(transport, Transport::Tiled(_)) => {
            tiled::disable_after_fault();
            return fallback(
                stream,
                state,
                "tiled frame callback panicked; disabling tiled capture",
            );
        }
        Err(_) => bail!("screen frame callback panicked"),
    };
    state.drops.maybe_report();
    if let Some((frame, timestamp)) = frame {
        state.fallback_deadline.set(None);
        if state.stop.is_set() {
            return Ok(());
        }
        if !state.started.load(Ordering::Acquire) {
            state.started.store(true, Ordering::Release);
            if state.ready.try_send(Ok(format)).is_err() {
                state.stop.request();
                return Ok(());
            }
        }
        (state.sink.frame)(frame, timestamp);
    }
    Ok(())
}

fn read_frame(
    stream: &pw::stream::Stream,
    state: &mut State,
    buffer: &mut pw::buffer::Buffer<'_>,
    format: CaptureFormat,
    transport: Transport,
) -> Result<Option<(Frame, Time)>> {
    let mut waited = state.wait_stats.as_ref().map(|_| Duration::ZERO);
    let header = buffer.find_meta::<MetaHeader>();
    if !state.started.load(Ordering::Acquire) {
        *state.startup.borrow_mut() = format!(
            "received buffer; header flags={:?}",
            header.map(MetaHeader::flags)
        );
    }
    if header.is_some_and(|header| {
        header
            .flags()
            .intersects(MetaHeaderFlags::CORRUPTED | MetaHeaderFlags::GAP)
    }) {
        return Ok(None);
    }
    let pts = header.map(MetaHeader::pts);
    let (timestamp, confirmed) = frame_time(pts, stream.time().ok().map(|time| time.now()));
    let data = buffer.datas_mut();
    // Only single-plane packed RGB was negotiated. Empty/corrupt frames are
    // not fatal (compositors can send them while a surface is hidden).
    if data.len() != 1 {
        if !std::mem::replace(&mut state.warned_mismatch, true) {
            isocast_diagnostics::diagnostic!("warn"; "screen capture: dropping mismatched buffer (expected one packed plane, got {})", data.len());
        }
        return Ok(None);
    }
    let data = data[0].as_raw();
    if !state.started.load(Ordering::Acquire) {
        *state.startup.borrow_mut() = format!(
            "buffer type={} flags={} mapped={} maxsize={}",
            data.type_,
            data.flags,
            !data.data.is_null(),
            data.maxsize
        );
    }
    // Input buffers mapped by PipeWire are readable. portal-wlr 0.7.1 leaves
    // spa_data.flags at NONE even for its valid mapped MemFd buffers; requiring
    // the optional READABLE flag would silently discard every screen frame.
    // SAFETY: PipeWire owns the dequeued buffer and its chunk until requeue.
    // Unlike Data::chunk(), as_ref handles a missing chunk without panicking.
    let Some(chunk) = (unsafe { data.chunk.as_ref() }) else {
        return Ok(None);
    };
    if !state.started.load(Ordering::Acquire) {
        *state.startup.borrow_mut() = format!(
            "buffer maxsize={} offset={} size={} stride={} flags={}",
            data.maxsize, chunk.offset, chunk.size, chunk.stride, chunk.flags
        );
    }
    if chunk.flags & 3 != 0 {
        // SPA_CHUNK_FLAG_CORRUPTED | SPA_CHUNK_FLAG_EMPTY
        return Ok(None);
    }
    let dma = !matches!(transport, Transport::Shm);
    let stride = if dma {
        chunk.stride
    } else {
        chunk_stride(chunk.stride, chunk.size, state.stream, state.pixels)
    };
    if stride == 0 {
        if !std::mem::replace(&mut state.warned_stride, true) {
            isocast_diagnostics::diagnostic!("warn"; "screen capture: dropping buffer with unspecified row stride and no provable packed layout");
        }
        return Ok(None);
    }
    let direct = fits(state.stream, format);
    let (width, height) = if direct {
        (format.width, format.height)
    } else {
        state.stream
    };
    let pixels = state.pixels;
    let stream_size = state.stream;
    let State {
        pool,
        gpu: gpu_slot,
        images,
        mappings,
        scale_columns,
        warned_mismatch,
        stop,
        ..
    } = state;
    let pool = pool.as_mut().context("missing negotiated frame pool")?;
    let cancel = &stop.cancelled;
    let mut blit = |source: &[u8], target: &mut [u8], layout: &Layout| {
        if direct {
            copy_bgra(source, target, layout, pixels);
        } else {
            scale_bgra(
                source,
                target,
                layout,
                pixels,
                (format.width, format.height),
                scale_columns,
            );
        }
    };
    // Acquire a pooled frame before waiting on fences, mapping, or running a
    // GPU readback so a full pool skips the readback completely.
    let frame = if dma && data.type_ == spa::sys::SPA_DATA_DmaBuf {
        let fd = i32::try_from(data.fd).context("invalid DMA-BUF fd")?;
        ensure!(fd >= 0, "missing DMA-BUF fd");
        // SAFETY: PipeWire owns this fd until the borrowed buffer is requeued.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let offset = usize::try_from(u64::from(data.mapoffset) + u64::from(chunk.offset))?;
        let key = std::ptr::from_ref(data);
        let dynamic = data.flags & spa::sys::SPA_DATA_FLAG_DYNAMIC != 0;
        if let Transport::Tiled(modifier) = transport {
            let plane = tiled::Plane {
                fd: fd.as_raw_fd(),
                modifier,
                offset: offset as u64,
                stride: u64::try_from(stride).context("negative tiled row stride")?,
            };
            let layout = Layout::packed(0, (stream_size.0 * 4) as i32, width, height, pixels)
                .context("invalid tiled readback size")?;
            let mut read_result = Ok(());
            let frame = pool.draw(&mut |target, _| {
                read_result = (|| -> Result<()> {
                    timed(&mut waited, || tiled::wait_writer(fd))
                        .context("DMA-BUF acquire fence unavailable")?;
                    let (gpu, identity) = gpu_slot.as_mut().context("no tiled importer")?;
                    if dynamic || images.get(&key).is_none_or(|image| image.plane != plane) {
                        gpu.check_fd(fd, *identity)?;
                        let image = gpu.import(fd, plane, pixels, stream_size)?;
                        images.insert(key, Arc::new(image));
                    }
                    gpu.read(&images[&key], stream_size, &mut waited, |bytes| {
                        blit(bytes, target, &layout);
                    })?;
                    if dynamic {
                        images.remove(&key);
                    }
                    Ok(())
                })();
            })?;
            read_result?;
            frame
        } else {
            let Some(layout) = Layout::packed(offset, stride, width, height, pixels) else {
                return Ok(None);
            };
            let mut read_result = Ok(());
            let frame = pool.draw(&mut |target, _| {
                read_result = (|| -> Result<()> {
                    // A dynamic plane may replace the allocation even with the same fd
                    // number. Never retain a mapping of that plane across dequeues.
                    let transient;
                    let mapping = if dynamic {
                        mappings.remove(&key);
                        transient = DmaMapping::map(fd, layout.end)?;
                        &transient
                    } else {
                        if mappings
                            .get(&key)
                            .is_none_or(|m| m.fd != fd.as_raw_fd() || m.len < layout.end)
                        {
                            mappings.insert(key, DmaMapping::map(fd, layout.end)?);
                        }
                        &mappings[&key]
                    };
                    let mut read = timed(&mut waited, || mapping.begin_read(fd, cancel))?;
                    blit(read.bytes(), target, &layout);
                    timed(&mut waited, || read.end())?;
                    Ok(())
                })();
            })?;
            read_result?;
            frame
        }
    } else if !dma
        && matches!(
            data.type_,
            spa::sys::SPA_DATA_MemPtr | spa::sys::SPA_DATA_MemFd
        )
        && !data.data.is_null()
    {
        // MAP_BUFFERS already adjusts the SHM pointer for data.mapoffset.
        let Some(layout) = Layout::new(
            data.maxsize,
            chunk.offset,
            chunk.size,
            stride,
            width,
            height,
            pixels,
        ) else {
            return Ok(None);
        };
        // SAFETY: The checked rows fit within the mapped SHM chunk.
        let source = unsafe { std::slice::from_raw_parts(data.data.cast::<u8>(), layout.end) };
        pool.draw(&mut |target, _| blit(source, target, &layout))?
    } else {
        if !std::mem::replace(warned_mismatch, true) {
            isocast_diagnostics::diagnostic!("warn"; "screen capture: dropping buffer of type {} (mapped={}) after negotiating {}", data.type_, !data.data.is_null(), if dma { "DMA-BUF" } else { "SHM" });
        }
        return Ok(None);
    };
    let Some(mut frame) = frame else {
        state.drops.pool += 1;
        return Ok(None);
    };
    if let (Some(stats), Some(waited)) = (&mut state.wait_stats, waited) {
        stats.record(transport, waited);
    }
    state.stop.set_undated(!confirmed);
    if !confirmed {
        if !std::mem::replace(&mut state.warned_undated, true) {
            isocast_diagnostics::diagnostic!(
                "warn";
                "screen capture: producer omitted a monotonic capture timestamp; using estimated timing (Cover stays held after uncover until a confirmed frame arrives)"
            );
        }
        frame.mark_estimated_time();
    }
    Ok(Some((frame, timestamp)))
}

// Offset is the start of the valid memory chunk, not the first logical scan
// line. A negative stride describes a bottom-up image in that same chunk.
struct Layout {
    offset: usize,
    stride: usize,
    row: usize,
    output_row: usize,
    pixel_bytes: usize,
    height: usize,
    bottom_up: bool,
    end: usize,
}

impl Layout {
    fn new(
        maxsize: u32,
        offset: u32,
        size: u32,
        stride: i32,
        width: u32,
        height: u32,
        format: VideoFormat,
    ) -> Option<Self> {
        if maxsize == 0 || size > maxsize {
            return None;
        }
        // SPA offsets in a SHM chunk are modulo maxsize; reject wrapped rows.
        let offset = (offset % maxsize) as usize;
        let layout = Self::packed(offset, stride, width, height, format)?;
        (layout.end - offset <= size as usize && layout.end <= maxsize as usize).then_some(layout)
    }

    fn packed(
        offset: usize,
        stride: i32,
        width: u32,
        height: u32,
        format: VideoFormat,
    ) -> Option<Self> {
        if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
            return None;
        }
        let pixel_bytes = pixel_bytes(format)?;
        let row = (width as usize).checked_mul(pixel_bytes)?;
        let output_row = (width as usize).checked_mul(4)?;
        let step = stride.unsigned_abs() as usize;
        if step < row {
            return None;
        }
        let span = step.checked_mul(height as usize - 1)?.checked_add(row)?;
        let end = offset.checked_add(span)?;
        if end > isize::MAX as usize {
            return None;
        }
        Some(Self {
            offset,
            stride: step,
            row,
            output_row,
            pixel_bytes,
            height: height as usize,
            bottom_up: stride < 0,
            end,
        })
    }
}

/// A mapping can outlive a dequeue, but CPU access must not.
struct DmaMapping {
    fd: i32, // identity check only; borrowed from PipeWire for each syscall
    ptr: *mut libc::c_void,
    len: usize,
}

impl DmaMapping {
    fn map(fd: BorrowedFd<'_>, len: usize) -> Result<Self> {
        // SPA permits DMA-BUF maxsize and chunk.size to be zero or one.
        // SAFETY: SEEK_END with offset zero is the DMA-BUF size query.
        let allocation = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
        if allocation < 0 {
            return Err(std::io::Error::last_os_error()).context("query DMA-BUF size");
        }
        ensure!(
            len as u64 <= allocation as u64,
            "DMA-BUF rows exceed allocation"
        );
        // SAFETY: len is nonzero and within the kernel-reported allocation.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()).context("mmap LINEAR DMA-BUF");
        }
        Ok(Self {
            fd: fd.as_raw_fd(),
            ptr,
            len,
        })
    }

    fn begin_read<'a>(&'a self, fd: BorrowedFd<'a>, cancel: &'a AtomicBool) -> Result<DmaRead<'a>> {
        let mut read = DmaRead {
            mapping: self,
            fd,
            cancel,
            active: false,
        };
        read.sync(1, DMA_SYNC_TIMEOUT, Some(cancel))
            .context("DMA_BUF_SYNC_START | READ")?;
        read.active = true;
        Ok(read)
    }
}

impl Drop for DmaMapping {
    fn drop(&mut self) {
        // SAFETY: this object owns the mapping; no read guard can outlive it.
        unsafe { libc::munmap(self.ptr, self.len) };
    }
}

struct DmaRead<'a> {
    mapping: &'a DmaMapping,
    fd: BorrowedFd<'a>,
    cancel: &'a AtomicBool,
    active: bool,
}

fn retry_dma_sync(
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    mut call: impl FnMut() -> std::io::Result<()>,
) -> std::io::Result<()> {
    let deadline = Instant::now() + timeout;
    let mut backoff = Duration::from_micros(50);
    loop {
        match call() {
            Ok(()) => return Ok(()),
            Err(err) if matches!(err.raw_os_error(), Some(libc::EINTR | libc::EAGAIN)) => {
                if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "DMA-BUF sync cancelled",
                    ));
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("DMA-BUF sync timed out after {timeout:?}: {err}"),
                    ));
                }
                if err.raw_os_error() == Some(libc::EAGAIN) {
                    thread::sleep(backoff.min(remaining));
                    backoff = (backoff * 2).min(Duration::from_millis(2));
                }
            }
            Err(err) => return Err(err),
        }
    }
}

impl DmaRead<'_> {
    fn sync(
        &self,
        flags: u64,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> std::io::Result<()> {
        // linux/dma-buf.h: _IOW('b', 0, struct dma_buf_sync { __u64 flags; })
        retry_dma_sync(timeout, cancel, || {
            // SAFETY: fd lives through the ioctl, whose only input is one u64.
            if unsafe {
                libc::ioctl(
                    self.fd.as_raw_fd(),
                    libc::_IOW::<u64>(b'b'.into(), 0),
                    &flags,
                )
            } == 0
            {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: map succeeds and START completes before exposing any bytes.
        unsafe { std::slice::from_raw_parts(self.mapping.ptr.cast(), self.mapping.len) }
    }

    fn end(&mut self) -> Result<()> {
        self.active = false;
        let timeout = if self.cancel.load(Ordering::Acquire) {
            DMA_SYNC_END_CANCEL_TIMEOUT
        } else {
            DMA_SYNC_TIMEOUT
        };
        self.sync(1 | 4, timeout, None)
            .context("DMA_BUF_SYNC_END | READ")
    }
}

impl Drop for DmaRead<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.end();
        }
    }
}

/// The start of source row `y` (counted from the top) in `layout`.
fn row_start(layout: &Layout, y: usize) -> usize {
    let y = if layout.bottom_up {
        layout.height - 1 - y
    } else {
        y
    };
    layout.offset + y * layout.stride
}

fn convert_bgra(input: &[u8], output: &mut [u8], format: VideoFormat) {
    match format {
        VideoFormat::BGRA => output.copy_from_slice(input),
        VideoFormat::BGRx => {
            for (src, dst) in input
                .as_chunks::<4>()
                .0
                .iter()
                .zip(output.as_chunks_mut::<4>().0)
            {
                *dst = [src[0], src[1], src[2], 255];
            }
        }
        VideoFormat::RGBA => {
            for (src, dst) in input
                .as_chunks::<4>()
                .0
                .iter()
                .zip(output.as_chunks_mut::<4>().0)
            {
                *dst = [src[2], src[1], src[0], src[3]];
            }
        }
        VideoFormat::RGBx => {
            for (src, dst) in input
                .as_chunks::<4>()
                .0
                .iter()
                .zip(output.as_chunks_mut::<4>().0)
            {
                *dst = [src[2], src[1], src[0], 255];
            }
        }
        VideoFormat::RGB => {
            for (src, dst) in input
                .as_chunks::<3>()
                .0
                .iter()
                .zip(output.as_chunks_mut::<4>().0)
            {
                *dst = [src[2], src[1], src[0], 255];
            }
        }
        VideoFormat::BGR => {
            for (src, dst) in input
                .as_chunks::<3>()
                .0
                .iter()
                .zip(output.as_chunks_mut::<4>().0)
            {
                *dst = [src[0], src[1], src[2], 255];
            }
        }
        _ => unreachable!("configure rejects unsupported pixel formats"),
    }
}

fn copy_bgra(source: &[u8], target: &mut [u8], layout: &Layout, format: VideoFormat) {
    if !layout.bottom_up && layout.stride == layout.row {
        let in_len = layout.row * layout.height;
        let out_len = layout.output_row * layout.height;
        convert_bgra(
            &source[layout.offset..layout.offset + in_len],
            &mut target[..out_len],
            format,
        );
        return;
    }
    for (y, output) in target
        .chunks_exact_mut(layout.output_row)
        .take(layout.height)
        .enumerate()
    {
        let start = row_start(layout, y);
        convert_bgra(&source[start..start + layout.row], output, format);
    }
}

fn scale_row(input: &[u8], output: &mut [[u8; 4]], columns: &[usize], format: VideoFormat) {
    match format {
        VideoFormat::BGRA => {
            let src = input.as_chunks::<4>().0;
            for (dst, &ix) in output.iter_mut().zip(columns) {
                *dst = src[ix];
            }
        }
        VideoFormat::BGRx => {
            let src = input.as_chunks::<4>().0;
            for (dst, &ix) in output.iter_mut().zip(columns) {
                let p = src[ix];
                *dst = [p[0], p[1], p[2], 255];
            }
        }
        VideoFormat::RGBA => {
            let src = input.as_chunks::<4>().0;
            for (dst, &ix) in output.iter_mut().zip(columns) {
                let p = src[ix];
                *dst = [p[2], p[1], p[0], p[3]];
            }
        }
        VideoFormat::RGBx => {
            let src = input.as_chunks::<4>().0;
            for (dst, &ix) in output.iter_mut().zip(columns) {
                let p = src[ix];
                *dst = [p[2], p[1], p[0], 255];
            }
        }
        VideoFormat::RGB => {
            let src = input.as_chunks::<3>().0;
            for (dst, &ix) in output.iter_mut().zip(columns) {
                let p = src[ix];
                *dst = [p[2], p[1], p[0], 255];
            }
        }
        VideoFormat::BGR => {
            let src = input.as_chunks::<3>().0;
            for (dst, &ix) in output.iter_mut().zip(columns) {
                let p = src[ix];
                *dst = [p[0], p[1], p[2], 255];
            }
        }
        _ => unreachable!("configure rejects unsupported pixel formats"),
    }
}

/// Copy a frame of another size into `target`, a `size` BGRA frame: scaled
/// to fit, keeping its shape, centred on black (nearest pixel).
fn scale_bgra(
    source: &[u8],
    target: &mut [u8],
    layout: &Layout,
    format: VideoFormat,
    size: (u32, u32),
    cache: &mut ScaleColumns,
) {
    const BLACK: [u8; 4] = [0, 0, 0, 255];
    let (in_width, in_height) = (layout.row / layout.pixel_bytes, layout.height);
    let (out_width, out_height) = (size.0 as usize, size.1 as usize);
    let (width, height) = if in_width * out_height >= in_height * out_width {
        (
            out_width,
            (in_height * out_width / in_width).clamp(1, out_height),
        )
    } else {
        (
            (in_width * out_height / in_height).clamp(1, out_width),
            out_height,
        )
    };
    let (left, top) = ((out_width - width) / 2, (out_height - height) / 2);
    let columns = cache.get(in_width, width);
    for (y, output) in target
        .chunks_exact_mut(out_width * 4)
        .take(out_height)
        .enumerate()
    {
        let output = output.as_chunks_mut::<4>().0;
        if !(top..top + height).contains(&y) {
            output.fill(BLACK);
            continue;
        }
        output[..left].fill(BLACK);
        output[left + width..].fill(BLACK);
        let start = row_start(layout, (y - top) * in_height / height);
        let input = &source[start..start + layout.row];
        scale_row(input, &mut output[left..left + width], columns, format);
    }
}

fn monotonic_ns() -> Option<i64> {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: clock_gettime initializes one timespec on success.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, time.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: the successful call initialized time.
    let time = unsafe { time.assume_init() };
    i64::try_from(i128::from(time.tv_sec) * 1_000_000_000 + i128::from(time.tv_nsec)).ok()
}

fn frame_time(pts: Option<i64>, stream_now: Option<i64>) -> (Time, bool) {
    // Read the engine clock first. If preempted between reads, subtract
    // the extra delay: never move an older picture past an uncover.
    let engine = crate::system::now();
    let Some(native) = monotonic_ns() else {
        return (engine, false);
    };
    map_time(engine, native, pts, stream_now)
}

fn map_time(engine: Time, native: i64, pts: Option<i64>, stream_now: Option<i64>) -> (Time, bool) {
    // Some producers use a stream-relative PTS or SPA_TIME_INVALID. In that
    // case use the graph cycle's documented CLOCK_MONOTONIC timestamp, not an
    // invented offset from the first received frame (which includes latency).
    let valid = |time: &i64| {
        *time > 0
            && *time <= native.saturating_add(MAX_TIMESTAMP_FUTURE_NS)
            && native.saturating_sub(*time) <= MAX_TIMESTAMP_AGE_NS
    };
    let pts = pts.filter(valid);
    let timestamp = pts.or_else(|| stream_now.filter(valid)).unwrap_or(native);
    // Clamp sub-millisecond future jitter to `engine` so future timestamps
    // cannot fill FrameSlot ahead of the render limit.
    let age = native.saturating_sub(timestamp).max(0);
    let at = Time::from_nanos(engine.as_nanos().saturating_sub(age));
    // Neither a graph/receipt time nor a future presentation time proves
    // this picture was captured after a privacy cut.
    (at, pts.is_some_and(|t| t <= native))
}

fn serialize(object: Object) -> Result<Vec<u8>> {
    Ok(spa::pod::serialize::PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &Value::Object(object),
    )
    .map_err(|error| anyhow::anyhow!("serializing PipeWire pod: {error:?}"))?
    .0
    .into_inner())
}

fn is_alloc_buffers_error(reason: &str) -> bool {
    reason.contains("alloc buffers") || reason.contains("Buffer allocation failed")
}

/// Some portals (such as xdg-desktop-portal-cosmic, #478) select a
/// modifier-carrying format even when SHM is listed first, then advertise only
/// `MemFd` buffers, so PipeWire fails allocation with
/// `error alloc buffers: Invalid argument`. Retry once before the first frame
/// with modifier-less SHM offers only (do not accept `MemFd` on a modifier
/// format: COSMIC delivers black frames there).
fn should_retry_shm_only(started: bool, shm_only: bool, saw_dma: bool, reason: &str) -> bool {
    !started && !shm_only && saw_dma && is_alloc_buffers_error(reason)
}

fn stale_fallback_format(
    dma: bool,
    modifier: u64,
    has_gpu: bool,
    allow_linear: bool,
    falling_back: bool,
) -> bool {
    falling_back
        && dma
        && if modifier == DRM_FORMAT_MOD_LINEAR {
            !allow_linear
        } else {
            !has_gpu
        }
}

fn fallback(stream: &pw::stream::Stream, state: &mut State, why: &str) -> Result<()> {
    state
        .fallback_deadline
        .set(Some(Instant::now() + Duration::from_secs(5)));
    state.transport = None;
    state.images.clear();
    state.mappings.clear();
    state.gpu = None;
    let (label, offers) = if state.allow_linear {
        ("SHM and LINEAR", &state.fallback)
    } else {
        ("SHM only", &state.shm_fallback)
    };
    isocast_diagnostics::diagnostic!("info"; "tiled screen capture unavailable: {why}; re-offering {label}");
    stream.update_params(&mut pods(offers)?)?;
    Ok(())
}

fn fallback_to_shm(stream: &pw::stream::Stream, state: &mut State, why: &str) -> Result<()> {
    state
        .fallback_deadline
        .set(Some(Instant::now() + Duration::from_secs(5)));
    state.transport = None;
    state.allow_linear = false;
    state.images.clear();
    state.mappings.clear();
    state.gpu = None;
    isocast_diagnostics::diagnostic!("info"; "LINEAR DMA-BUF screen capture unavailable: {why}; re-offering SHM only");
    stream.update_params(&mut pods(&state.shm_fallback)?)?;
    Ok(())
}

fn pods(offers: &[Vec<u8>]) -> Result<Vec<&Pod>> {
    offers
        .iter()
        .map(|o| Pod::from_bytes(o).context("invalid screen format pod"))
        .collect()
}
fn modifier_prop(m: u64) -> Property {
    Property {
        key: spa::sys::SPA_FORMAT_VIDEO_modifier,
        flags: spa::pod::PropertyFlags::MANDATORY,
        value: Value::Long(m as i64),
    }
}
fn shm_offers(fps: u32) -> Result<Vec<Vec<u8>>> {
    Ok(vec![
        serialize(format_offer(fps, true))?,
        serialize(format_offer(fps, false))?,
    ])
}

fn fallback_offers(fps: u32) -> Result<Vec<Vec<u8>>> {
    let mut offers = Vec::with_capacity(4);
    for capped in [true, false] {
        let shm = format_offer(fps, capped);
        let mut linear = shm.clone();
        linear.properties.push(modifier_prop(DRM_FORMAT_MOD_LINEAR));
        offers.push(serialize(shm)?);
        offers.push(serialize(linear)?);
    }
    Ok(offers)
}

/// Group modifiers by their clamped maximum extent (dropping zero extents) so
/// one small-extent modifier neither caps larger ones nor gets offered above
/// its own supported size.
fn tiled_offers(
    fps: u32,
    pixels: VideoFormat,
    modifiers: &[tiled::Modifier],
    identity: tiled::Identity,
    capped: bool,
) -> Vec<Object> {
    use spa::utils::Rectangle;
    let mut groups: Vec<((u32, u32), Vec<u64>)> = Vec::new();
    for m in modifiers {
        if m.width == 0 || m.height == 0 {
            continue;
        }
        let extent = (m.width.min(MAX_DIMENSION), m.height.min(MAX_DIMENSION));
        if let Some((_, values)) = groups.iter_mut().find(|(e, _)| *e == extent) {
            values.push(m.value);
        } else {
            groups.push((extent, vec![m.value]));
        }
    }
    groups.sort_by(|(a, _), (b, _)| {
        (u64::from(b.0) * u64::from(b.1), b).cmp(&(u64::from(a.0) * u64::from(a.1), a))
    });
    groups
        .into_iter()
        .map(|((max_w, max_h), values)| {
            let mut offer = format_offer(fps, capped);
            for p in &mut offer.properties {
                if p.key == spa::sys::SPA_FORMAT_VIDEO_format {
                    p.value = Value::Id(spa::utils::Id(pixels.as_raw()));
                }
                if p.key == spa::sys::SPA_FORMAT_VIDEO_size {
                    let max = Rectangle {
                        width: max_w,
                        height: max_h,
                    };
                    p.value = Value::Choice(ChoiceValue::Rectangle(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::Range {
                            default: Rectangle {
                                width: 1920.min(max.width),
                                height: 1080.min(max.height),
                            },
                            min: Rectangle {
                                width: 1,
                                height: 1,
                            },
                            max,
                        },
                    )));
                }
            }
            // Pass the allocator the actual intersection as a choice, not a series
            // of pre-fixated guesses. It will announce the modifier it allocated.
            offer.properties.push(Property {
                key: spa::sys::SPA_FORMAT_VIDEO_modifier,
                flags: spa::pod::PropertyFlags::MANDATORY | spa::pod::PropertyFlags::DONT_FIXATE,
                value: Value::Choice(ChoiceValue::Long(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: values[0] as i64,
                        alternatives: values.into_iter().map(|v| v as i64).collect(),
                    },
                ))),
            });
            if let tiled::Identity::Matched(id) = identity {
                offer.properties.push(Property {
                    key: tiled::DEVICE_ID,
                    flags: spa::pod::PropertyFlags::MANDATORY,
                    value: Value::Bytes(id.to_ne_bytes().to_vec()),
                });
            }
            offer
        })
        .collect()
}

fn format_offer(fps: u32, capped: bool) -> Object {
    use spa::param::format::{FormatProperties as F, MediaSubtype, MediaType};
    use spa::pod::{object, property};
    use spa::utils::{Fraction, Rectangle, SpaTypes};
    let max_fps = if capped { fps } else { FALLBACK_MAX_FPS };
    let mut offer = object!(
        SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        property!(F::MediaType, Id, MediaType::Video),
        property!(F::MediaSubtype, Id, MediaSubtype::Raw),
        property!(
            F::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRA,
            VideoFormat::BGRA,
            VideoFormat::BGRx,
            VideoFormat::RGBA,
            VideoFormat::RGBx,
            // NVIDIA's wlroots SHM readback can be packed RGB even when its
            // DMA-BUF offer is BGRx. Keep a mapped-memory path for that format.
            VideoFormat::RGB,
            VideoFormat::BGR
        ),
        property!(
            F::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 1920,
                height: 1080
            },
            Rectangle {
                width: 1,
                height: 1
            },
            Rectangle {
                width: MAX_DIMENSION,
                height: MAX_DIMENSION
            }
        ),
        property!(
            F::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: fps, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction {
                num: max_fps,
                denom: 1
            }
        ),
        property!(
            F::VideoMaxFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: fps, denom: 1 },
            Fraction { num: 1, denom: 1 },
            Fraction { num: fps, denom: 1 }
        ),
    );
    if !capped {
        // Let fixed high-refresh (144/360/480 Hz) or 0/1 maxFramerate
        // producers negotiate on the lower-priority fallback offer.
        offer
            .properties
            .retain(|p| p.key != spa::sys::SPA_FORMAT_VIDEO_maxFramerate);
    }
    offer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_pipewire_format_preserves_the_exporter_device_id() -> Result<()> {
        // xdpw's fixed T4 format: filter the producer and consumer PODs with
        // SPA itself. Reading the two *offers* alone misses the Choice wrapper.
        let id = libc::makedev(226, 128);
        let modifier = tiled::Modifier {
            value: 0x0300_0000_0060_6014,
            width: 1920,
            height: 1080,
        };
        let offer = tiled_offers(
            60,
            VideoFormat::BGRx,
            &[modifier],
            tiled::Identity::Matched(id),
            true,
        )
        .into_iter()
        .next()
        .unwrap();
        let mut producer = offer.clone();
        for p in &mut producer.properties {
            if p.key == spa::sys::SPA_FORMAT_VIDEO_modifier {
                *p = modifier_prop(modifier.value);
            }
            if p.key == spa::sys::SPA_FORMAT_VIDEO_size {
                p.value = Value::Rectangle(spa::utils::Rectangle {
                    width: 1920,
                    height: 1080,
                });
            }
        }
        let bytes = serialize(producer)?;
        let producer = Pod::from_bytes(&bytes).unwrap();
        assert_eq!(tiled::device_id(producer)?, Some(id));
        let bytes = serialize(offer.clone())?;
        let consumer = Pod::from_bytes(&bytes).unwrap();
        let mut storage = vec![0; 2048];
        let builder = spa::pod::builder::Builder::new(&mut storage);
        let mut filtered = std::ptr::null_mut();
        // SAFETY: the inputs live through filtering. The builder owns the
        // output backing store until after all reads of the fixated object.
        let pod = unsafe {
            assert_eq!(
                spa::sys::spa_pod_filter(
                    builder.as_raw_ptr(),
                    &mut filtered,
                    producer.as_raw_ptr(),
                    consumer.as_raw_ptr()
                ),
                0
            );
            assert!(!filtered.is_null());
            assert_eq!(spa::sys::spa_pod_fixate(filtered), 0);
            Pod::from_raw(filtered)
        };
        let mut raw = VideoInfoRaw::new();
        raw.parse(pod)?;
        assert_eq!(
            (
                raw.format(),
                raw.modifier(),
                raw.size().width,
                raw.size().height
            ),
            (VideoFormat::BGRx, modifier.value, 1920, 1080)
        );
        assert_eq!(tiled::device_id(pod)?, Some(id));
        for value in [
            Value::Long(id as i64),
            Value::Bytes(vec![0; 4]),
            Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: id as i64,
                    alternatives: vec![id as i64, 1],
                },
            ))),
        ] {
            let mut bad = offer.clone();
            bad.properties
                .iter_mut()
                .find(|p| p.key == tiled::DEVICE_ID)
                .unwrap()
                .value = value;
            let bytes = serialize(bad)?;
            assert!(tiled::device_id(Pod::from_bytes(&bytes).unwrap()).is_err());
        }
        Ok(())
    }

    #[test]
    fn tiled_pod_binds_the_exact_format_modifier_and_exporter() -> Result<()> {
        let modifier = tiled::Modifier {
            value: 0x0300000000000010,
            width: 1024,
            height: 512,
        };
        let other = tiled::Modifier {
            value: modifier.value + 1,
            ..modifier
        };
        assert!(tiled_offers(60, VideoFormat::BGRx, &[], tiled::Identity::Single, true).is_empty());
        let mut offers = tiled_offers(
            60,
            VideoFormat::BGRx,
            &[modifier, other],
            tiled::Identity::Matched(13),
            true,
        );
        assert_eq!(offers.len(), 1);
        let offer = offers.pop().unwrap();
        let prop = offer
            .properties
            .iter()
            .find(|p| p.key == spa::sys::SPA_FORMAT_VIDEO_modifier)
            .unwrap();
        assert!(
            matches!(&prop.value,Value::Choice(ChoiceValue::Long(Choice(_,ChoiceEnum::Enum{alternatives,..}))) if alternatives==&[modifier.value as i64,other.value as i64])
        );
        let bytes = serialize(offer)?;
        let pod = Pod::from_bytes(&bytes).unwrap();
        let mut raw = VideoInfoRaw::new();
        raw.parse(pod)?;
        assert_eq!(raw.format(), VideoFormat::BGRx);
        assert!(raw.flags().contains(VideoFlags::MODIFIER));
        assert_ne!(
            raw.flags().bits() & spa::sys::SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED,
            0
        );
        assert_eq!(tiled::device_id(pod)?, Some(13));
        let fallback = fallback_offers(60)?;
        let pods = pods(&fallback)?;
        raw.parse(pods[0])?;
        assert!(!raw.flags().contains(VideoFlags::MODIFIER));
        raw.parse(pods[1])?;
        assert!(raw.flags().contains(VideoFlags::MODIFIER));
        assert_eq!(raw.modifier(), 0);
        Ok(())
    }

    #[test]
    #[ignore = "requires the standalone LINEAR-only PipeWire producer"]
    fn linear_dmabuf_only_pixels() -> Result<()> {
        let node = std::env::var("ISOCAST_DMABUF_NODE")?.parse()?;
        let path = std::path::PathBuf::from(
            std::env::var_os("XDG_RUNTIME_DIR").context("no runtime dir")?,
        )
        .join("pipewire-0");
        let remote = std::os::unix::net::UnixStream::connect(path)?;
        let (send, receive) = mpsc::sync_channel(1);
        let (capture, format) = start(
            remote.into(),
            node,
            30,
            || "producer disappeared".into(),
            VideoSink {
                frame: Box::new(move |frame, _| {
                    let _ = send.try_send(frame);
                }),
                stopped: Box::new(|reason| eprintln!("{reason}")),
            },
        )?;
        assert_eq!((format.width, format.height), (64, 32));
        let expected: Vec<_> = (0..32u8)
            .flat_map(|y| (0..64u8).flat_map(move |x| [x, y, x ^ y, 255]))
            .collect();
        for _ in 0..3 {
            let frame = receive.recv_timeout(Duration::from_secs(2))?;
            assert_eq!(frame.read_bgra()?, expected);
        }
        let mut swapped = expected.clone();
        for pixel in swapped.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut new_frames = 0;
        while new_frames < 3 {
            let frame = receive.recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
            let bytes = frame.read_bgra()?;
            if bytes == swapped {
                new_frames += 1;
            } else {
                assert_eq!(new_frames, 0, "format reverted after renegotiation");
                assert_eq!(bytes, expected);
            }
        }
        drop(capture);
        eprintln!(
            "LINEAR DMA-BUF: matched all 8192 bytes per frame before and after BGRA → RGBA renegotiation"
        );
        Ok(())
    }

    #[test]
    fn handle_is_send() {
        fn send<T: Send>() {}
        send::<Capture>();
    }

    #[test]
    fn maps_native_timestamps_to_engine_origin_and_rejects_invalid_pts() {
        let engine = Time::from_nanos(3_000_000_000);
        let native = 900_000_000_000;
        let cycle = native - 10_000_000;
        assert_eq!(
            map_time(engine, native, Some(native - 20_000_000), Some(cycle)),
            (Time::from_nanos(2_980_000_000), true)
        );
        for pts in [
            None,
            Some(i64::MIN),
            Some(0),
            Some(1_000_000_000),
            Some(i64::MAX),
        ] {
            assert_eq!(
                map_time(engine, native, pts, Some(cycle)),
                (Time::from_nanos(2_990_000_000), false)
            );
        }
        assert_eq!(map_time(engine, native, None, None), (engine, false));
        // Future PTS beyond 1 ms is rejected and falls back to stream_now/engine.
        for ahead in [5_000_000, 100_000_000, 5_000_000_000] {
            assert_eq!(
                map_time(engine, native, Some(native + ahead), Some(cycle)),
                (Time::from_nanos(2_990_000_000), false)
            );
            assert_eq!(
                map_time(engine, native, Some(native + ahead), None),
                (engine, false)
            );
        }
        // Future stream_now is rejected too; sub-1 ms jitter clamps to engine.
        assert_eq!(
            map_time(engine, native, None, Some(native + 5_000_000_000)),
            (engine, false)
        );
        assert_eq!(
            map_time(engine, native, Some(native + 500_000), Some(cycle)),
            (engine, false)
        );
    }

    #[test]
    fn copies_offsets_padding_and_bottom_up_rows() {
        let source = [99, 99, 1, 2, 3, 4, 88, 88, 5, 6, 7, 8];
        for (stride, expected) in [
            (6, [1, 2, 3, 4, 5, 6, 7, 8]),
            (-6, [5, 6, 7, 8, 1, 2, 3, 4]),
        ] {
            let layout = Layout::new(12, 2, 10, stride, 1, 2, VideoFormat::BGRA).unwrap();
            let mut target = [0; 8];
            copy_bgra(&source, &mut target, &layout, VideoFormat::BGRA);
            assert_eq!(target, expected);
        }
    }

    #[test]
    fn odd_streams_copy_into_even_frames() {
        assert_eq!(
            (even(2118), even(1059), even(2), even(1)),
            (2118, 1058, 2, 2)
        );
        let format = |width, height| CaptureFormat {
            width,
            height,
            fps: 30,
        };
        assert!(fits((3, 3), format(2, 2)));
        assert!(fits((2, 2), format(2, 2)));
        assert!(!fits((1, 1), format(2, 2)));
        assert!(!fits((4, 2), format(2, 2)));
        // A 3x3 BGRA stream copies its top-left 2x2.
        let source: Vec<u8> = (0..36).collect();
        let layout = Layout::new(36, 0, 36, 12, even(3), even(3), VideoFormat::BGRA).unwrap();
        let mut target = [0; 16];
        copy_bgra(&source, &mut target, &layout, VideoFormat::BGRA);
        assert_eq!(
            target,
            [0, 1, 2, 3, 4, 5, 6, 7, 12, 13, 14, 15, 16, 17, 18, 19]
        );
    }

    #[test]
    fn a_missing_stride_is_trusted_only_for_tightly_packed_chunks() {
        assert_eq!(chunk_stride(-16, 0, (3, 3), VideoFormat::BGRA), -16);
        // 3x3: rows of 12 BGRA bytes or 9 RGB bytes, and nothing else.
        assert_eq!(chunk_stride(0, 36, (3, 3), VideoFormat::BGRA), 12);
        assert_eq!(chunk_stride(0, 27, (3, 3), VideoFormat::RGB), 9);
        // Padded rows, a short chunk, or no size: stays 0, and is dropped.
        for bytes in [48, 24, 0] {
            assert_eq!(chunk_stride(0, bytes, (3, 3), VideoFormat::BGRA), 0);
        }
        assert!(Layout::new(48, 0, 48, 0, 3, 3, VideoFormat::BGRA).is_none());
    }

    #[test]
    fn resized_streams_scale_into_the_first_size_on_black() {
        const B: [u8; 4] = [0, 0, 0, 255];
        // A 2x1 BGRx stream (pixels 1 and 2) into a 4x4 frame: 4x2 in the
        // middle rows, each pixel doubled, black above and below.
        let source = [1, 1, 1, 0, 2, 2, 2, 0];
        let layout = Layout::new(8, 0, 8, 8, 2, 1, VideoFormat::BGRx).unwrap();
        let mut target = [0; 64];
        let mut columns = ScaleColumns::default();
        scale_bgra(
            &source,
            &mut target,
            &layout,
            VideoFormat::BGRx,
            (4, 4),
            &mut columns,
        );
        let cached_ptr = columns.indices.as_ptr();
        scale_bgra(
            &source,
            &mut target,
            &layout,
            VideoFormat::BGRx,
            (4, 4),
            &mut columns,
        );
        assert_eq!(columns.indices.as_ptr(), cached_ptr);
        let one = [1, 1, 1, 255];
        let two = [2, 2, 2, 255];
        let row = [one, one, two, two];
        let rows: Vec<[[u8; 4]; 4]> = target
            .as_chunks::<16>()
            .0
            .iter()
            .map(|r| *r.as_chunks::<4>().0.first_chunk().unwrap())
            .collect();
        assert_eq!(rows, [[B; 4], row, row, [B; 4]]);
        // A 1x2 bottom-up stream into 4x2: one column each side is black.
        let source = [7, 7, 7, 0, 9, 9, 9, 0];
        let layout = Layout::new(8, 0, 8, -4, 1, 2, VideoFormat::BGRx).unwrap();
        let mut target = [0; 32];
        scale_bgra(
            &source,
            &mut target,
            &layout,
            VideoFormat::BGRx,
            (4, 2),
            &mut columns,
        );
        let nine = [9, 9, 9, 255];
        let seven = [7, 7, 7, 255];
        assert_eq!(target.as_chunks::<4>().0, [B, nine, B, B, B, seven, B, B]);
    }

    #[test]
    fn converts_all_four_formats_and_fills_x_alpha() {
        let layout = Layout::new(4, 0, 4, 4, 1, 1, VideoFormat::BGRA).unwrap();
        for (format, expected) in [
            (VideoFormat::BGRA, [1, 2, 3, 4]),
            (VideoFormat::BGRx, [1, 2, 3, 255]),
            (VideoFormat::RGBA, [3, 2, 1, 4]),
            (VideoFormat::RGBx, [3, 2, 1, 255]),
        ] {
            let mut target = [0; 4];
            copy_bgra(&[1, 2, 3, 4], &mut target, &layout, format);
            assert_eq!(target, expected);
        }
    }

    #[test]
    fn expands_packed_rgb_with_offsets_padding_and_bottom_up_rows() {
        let source = [99, 99, 1, 2, 3, 4, 5, 6, 88, 88, 7, 8, 9, 10, 11, 12];
        for format in [VideoFormat::RGB, VideoFormat::BGR] {
            for stride in [8, -8] {
                let layout = Layout::new(16, 2, 14, stride, 2, 2, format).unwrap();
                let mut target = [0; 16];
                copy_bgra(&source, &mut target, &layout, format);
                let mut expected = if format == VideoFormat::RGB {
                    [3, 2, 1, 255, 6, 5, 4, 255, 9, 8, 7, 255, 12, 11, 10, 255]
                } else {
                    [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
                };
                if stride < 0 {
                    expected.rotate_left(8);
                }
                assert_eq!(target, expected);
                assert!(Layout::new(16, 2, 13, stride, 2, 2, format).is_none());
                assert!(Layout::new(15, 2, 14, stride, 2, 2, format).is_none());
                assert!(Layout::new(16, 2, 14, 5, 2, 2, format).is_none());
            }
        }
    }

    #[test]
    fn rejects_truncated_wrapped_and_overflowing_layouts() {
        for args in [
            (0, 0, 0, 4, 1, 1),
            (8, 0, 8, 4, 0, 1),
            (8, 0, 8, 4, 1, 0),
            (8, 0, 8, 0, 1, 2),
            (8, 0, 8, 3, 1, 2),
            (8, 0, 7, 4, 1, 2),
            (8, 1, 8, 4, 1, 2),
            (8, 0, 9, 4, 1, 2),
            (8, 0, 8, i32::MIN, 1, 2),
            (8, 0, 8, i32::MAX, 1, 2),
            (u32::MAX, 0, u32::MAX, i32::MAX, 8192, 8192),
            (u32::MAX, 0, u32::MAX, 4, u32::MAX, u32::MAX),
        ] {
            assert!(
                Layout::new(
                    args.0,
                    args.1,
                    args.2,
                    args.3,
                    args.4,
                    args.5,
                    VideoFormat::BGRA
                )
                .is_none()
            );
        }
        assert!(Layout::new(8, 8, 8, 4, 1, 2, VideoFormat::BGRA).is_some());
        assert!(Layout::new(8, 0, 8, 4, 1, 2, VideoFormat::NV12).is_none());
    }

    fn matches_offer(producer: &Object, consumer_bytes: &[u8]) -> bool {
        let p_bytes = serialize(producer.clone()).unwrap();
        let p = Pod::from_bytes(&p_bytes).unwrap();
        let c = Pod::from_bytes(consumer_bytes).unwrap();
        let mut storage = vec![0u8; 2048];
        let builder = spa::pod::builder::Builder::new(&mut storage);
        let mut filtered = std::ptr::null_mut();
        // SAFETY: inputs and builder backing store live across filter and fixate.
        unsafe {
            spa::sys::spa_pod_filter(
                builder.as_raw_ptr(),
                &mut filtered,
                p.as_raw_ptr(),
                c.as_raw_ptr(),
            ) == 0
                && !filtered.is_null()
                && spa::sys::spa_pod_fixate(filtered) == 0
        }
    }

    #[test]
    fn framerate_offers_negotiate_fractional_slower_and_fixed_rates() -> Result<()> {
        use spa::param::format::{FormatProperties as F, MediaSubtype, MediaType};
        use spa::pod::{object, property};
        use spa::utils::{Fraction, Rectangle, SpaTypes};
        let frac = |num, denom| Fraction { num, denom };
        let producer_range = |max: Fraction| {
            object!(
                SpaTypes::ObjectParamFormat,
                spa::param::ParamType::EnumFormat,
                property!(F::MediaType, Id, MediaType::Video),
                property!(F::MediaSubtype, Id, MediaSubtype::Raw),
                property!(F::VideoFormat, Id, VideoFormat::BGRx),
                property!(
                    F::VideoSize,
                    Rectangle,
                    Rectangle {
                        width: 1920,
                        height: 1080
                    }
                ),
                property!(F::VideoFramerate, Fraction, frac(0, 1)),
                property!(
                    F::VideoMaxFramerate,
                    Choice,
                    Range,
                    Fraction,
                    max,
                    frac(1, 1),
                    max
                ),
            )
        };
        let producer_fixed = |rate: Fraction, max: Fraction| {
            object!(
                SpaTypes::ObjectParamFormat,
                spa::param::ParamType::EnumFormat,
                property!(F::MediaType, Id, MediaType::Video),
                property!(F::MediaSubtype, Id, MediaSubtype::Raw),
                property!(F::VideoFormat, Id, VideoFormat::BGRx),
                property!(
                    F::VideoSize,
                    Rectangle,
                    Rectangle {
                        width: 1920,
                        height: 1080
                    }
                ),
                property!(F::VideoFramerate, Fraction, rate),
                property!(F::VideoMaxFramerate, Fraction, max),
            )
        };
        let shm60 = shm_offers(60)?;
        assert_eq!(shm60.len(), 2);
        for bytes in &shm60 {
            let mut raw = VideoInfoRaw::new();
            raw.parse(Pod::from_bytes(bytes).unwrap())?;
            assert!(!raw.flags().contains(VideoFlags::MODIFIER));
        }
        assert!(matches_offer(&producer_range(frac(60000, 1001)), &shm60[0]));
        assert!(matches_offer(&producer_range(frac(30, 1)), &shm60[0]));
        for fixed in [
            producer_fixed(frac(0, 1), frac(144, 1)),
            producer_fixed(frac(360, 1), frac(360, 1)),
            producer_fixed(frac(0, 1), frac(0, 1)),
        ] {
            assert!(!matches_offer(&fixed, &shm60[0]));
            assert!(matches_offer(&fixed, &shm60[1]));
        }
        let shm30 = shm_offers(30)?;
        let fixed60 = producer_fixed(frac(60, 1), frac(60, 1));
        assert!(!matches_offer(&fixed60, &shm30[0]));
        assert!(matches_offer(&fixed60, &shm30[1]));
        assert_eq!(fallback_offers(60)?.len(), 4);
        Ok(())
    }

    #[test]
    fn tiled_offers_drop_zero_extents_and_group_by_size() {
        let m = |value, width, height| tiled::Modifier {
            value,
            width,
            height,
        };
        let mods = [
            m(1, 0, 1080),
            m(2, 1920, 0),
            m(3, 1024, 1024),
            m(4, 16384, 16384),
            m(5, 8192, 8192),
        ];
        let offers = tiled_offers(60, VideoFormat::BGRx, &mods, tiled::Identity::Single, true);
        assert_eq!(offers.len(), 2);
        let inspect = |offer: &Object| {
            let size = offer
                .properties
                .iter()
                .find(|p| p.key == spa::sys::SPA_FORMAT_VIDEO_size)
                .unwrap();
            let max = match &size.value {
                Value::Choice(ChoiceValue::Rectangle(Choice(_, ChoiceEnum::Range { max, .. }))) => {
                    (max.width, max.height)
                }
                _ => panic!("expected rectangle range"),
            };
            let modifier = offer
                .properties
                .iter()
                .find(|p| p.key == spa::sys::SPA_FORMAT_VIDEO_modifier)
                .unwrap();
            let alts = match &modifier.value {
                Value::Choice(ChoiceValue::Long(Choice(
                    _,
                    ChoiceEnum::Enum { alternatives, .. },
                ))) => alternatives.clone(),
                _ => panic!("expected modifier enum"),
            };
            (max, alts)
        };
        assert_eq!(inspect(&offers[0]), ((8192, 8192), vec![4, 5]));
        assert_eq!(inspect(&offers[1]), ((1024, 1024), vec![3]));
        assert!(
            tiled_offers(
                60,
                VideoFormat::BGRx,
                &mods[..2],
                tiled::Identity::Single,
                true
            )
            .is_empty()
        );
    }

    #[test]
    fn dma_sync_retry_bounds_eagain_and_honors_cancel() {
        let eagain = || Err(std::io::Error::from_raw_os_error(libc::EAGAIN));
        let start = Instant::now();
        let err = retry_dma_sync(Duration::from_millis(15), None, eagain).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(1));

        let cancel = AtomicBool::new(true);
        let mut calls = 0;
        let err = retry_dma_sync(Duration::from_secs(5), Some(&cancel), || {
            calls += 1;
            eagain()
        })
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
        assert_eq!(calls, 1);

        let mut attempts = 0;
        retry_dma_sync(Duration::from_secs(1), None, || {
            attempts += 1;
            if attempts < 3 { eagain() } else { Ok(()) }
        })
        .unwrap();
        assert_eq!(attempts, 3);
    }

    #[test]
    fn fallback_and_probe_error_guards() {
        assert!(stale_fallback_format(true, 9, false, true, true));
        assert!(!stale_fallback_format(true, 0, false, true, true));
        assert!(stale_fallback_format(true, 0, false, false, true));
        assert!(!stale_fallback_format(false, 0, false, false, true));
        assert!(!stale_fallback_format(true, 9, false, true, false));
        let proxies = BTreeSet::from([pw::core::PW_ID_CORE, 7]);
        assert!(!is_probe_error(pw::core::PW_ID_CORE, &proxies));
        assert!(is_probe_error(7, &proxies));
        assert!(!is_probe_error(8, &proxies));
    }

    #[test]
    fn capture_coalesces_refresh_and_tracks_undated_note() {
        let stop = Arc::new(Stop::new().unwrap());
        let capture = Capture {
            stop: stop.clone(),
            thread: None,
        };
        assert!(capture.note().is_none());
        stop.set_undated(true);
        assert_eq!(capture.note().as_deref(), Some(UNDATED_NOTE));
        stop.set_undated(false);
        assert!(capture.note().is_none());

        assert!(!stop.take_refresh());
        capture.request_frame();
        capture.request_frame();
        assert!(!stop.is_set());
        assert!(stop.take_refresh());
        assert!(!stop.take_refresh());
        stop.drain();
    }

    #[test]
    fn shm_renegotiation_preserves_dma_retry() -> Result<()> {
        let mut tiled = format_offer(30, true);
        tiled.properties.push(modifier_prop(0x0300_0000_0060_6014));
        let tiled = serialize(tiled)?;
        let shm = shm_offers(30)?;
        let shm = Pod::from_bytes(&shm[0]).unwrap();
        let saw_dma = Cell::new(false);
        parse_screen_format(Pod::from_bytes(&tiled).unwrap(), &saw_dma)?;
        let raw = parse_screen_format(shm, &saw_dma)?;
        assert!(!raw.flags().contains(VideoFlags::MODIFIER));

        let err = "error alloc buffers: Invalid argument";
        assert!(should_retry_shm_only(false, false, saw_dma.get(), err));
        let fresh = Cell::new(false);
        parse_screen_format(shm, &fresh)?;
        assert!(!fresh.get());
        assert!(!should_retry_shm_only(false, true, fresh.get(), err));
        Ok(())
    }

    #[test]
    fn dmabuf_alloc_buffers_error_retries_shm_once() {
        let err = "error alloc buffers: Invalid argument";
        let remote = "remote error on object 4 (-22): error alloc buffers: Invalid argument";
        assert!(should_retry_shm_only(false, false, true, err));
        assert!(should_retry_shm_only(false, false, true, remote));
        assert!(should_retry_shm_only(
            false,
            false,
            true,
            "Buffer allocation failed"
        ));
        assert!(!should_retry_shm_only(true, false, true, err));
        assert!(!should_retry_shm_only(false, true, true, err));
        assert!(!should_retry_shm_only(false, false, false, err));
        assert!(!should_retry_shm_only(
            false,
            false,
            true,
            "no more input formats"
        ));
        assert!(!should_retry_shm_only(
            false,
            false,
            true,
            "screen stream disconnected"
        ));
    }

    #[test]
    #[ignore = "requires a running PipeWire daemon"]
    fn dmabuf_offer_with_memfd_only_buffers_retries_shm() -> Result<()> {
        // Reproduces xdg-desktop-portal-cosmic (#478): advertise a LINEAR
        // DMA-BUF BGRA format before a modifier-less SHM RGBA format, always
        // offer MemFd-only buffers, and fill black if a modifier stayed active.
        use spa::param::format::{FormatProperties as F, MediaSubtype, MediaType};
        use spa::pod::{object, property};
        use spa::utils::{Fraction, Rectangle, SpaTypes};
        use std::sync::Mutex;

        const W: u32 = 64;
        const H: u32 = 32;
        const STRIDE: i32 = (W * 4) as i32;
        const SIZE: i32 = STRIDE * H as i32;

        let path = std::path::PathBuf::from(
            std::env::var_os("XDG_RUNTIME_DIR").context("no runtime dir")?,
        )
        .join("pipewire-0");
        let (node_tx, node_rx) = mpsc::sync_channel(1);
        let done = Arc::new(AtomicBool::new(false));
        let producer_done = done.clone();
        let seen = Arc::new(Mutex::new(Vec::<(VideoFormat, bool)>::new()));
        let producer_seen = seen.clone();

        let producer = thread::spawn(move || -> Result<()> {
            pw::init();
            let worker = WorkerLoop::new()?;
            let context = pw::context::ContextRc::new(worker.main_loop(), None)?;
            let core = context.connect_rc(None)?;
            let stream = worker.stream(pw::stream::StreamBox::new(
                &core,
                "memfd-only-test",
                properties! {
                    "media.class" => "Video/Source",
                    "node.name" => "isocast.memfd-only-test",
                },
            )?);
            let listener = stream
                .add_local_listener_with_user_data(false)
                .state_changed(move |stream, _, old, new| {
                    eprintln!("memfd-only producer state: {old:?} -> {new:?}");
                    if old == pw::stream::StreamState::Connecting
                        && new == pw::stream::StreamState::Paused
                    {
                        let _ = node_tx.try_send(stream.node_id());
                    }
                })
                .param_changed(move |stream, current_mod, id, param| {
                    if id != spa::param::ParamType::Format.as_raw() {
                        return;
                    }
                    let Some(param) = param else { return };
                    let mut raw = VideoInfoRaw::new();
                    if raw.parse(param).is_err() {
                        return;
                    }
                    let has_mod = raw.flags().contains(VideoFlags::MODIFIER);
                    eprintln!(
                        "memfd-only producer format: {:?} dma={has_mod}",
                        raw.format()
                    );
                    *current_mod = has_mod;
                    producer_seen.lock().unwrap().push((raw.format(), has_mod));
                    let memfd: i32 = 1 << spa::sys::SPA_DATA_MemFd;
                    let buffers = serialize(Object {
                        type_: spa::sys::SPA_TYPE_OBJECT_ParamBuffers,
                        id: spa::sys::SPA_PARAM_Buffers,
                        properties: vec![
                            Property::new(spa::sys::SPA_PARAM_BUFFERS_buffers, Value::Int(4)),
                            Property::new(spa::sys::SPA_PARAM_BUFFERS_blocks, Value::Int(1)),
                            Property::new(spa::sys::SPA_PARAM_BUFFERS_size, Value::Int(SIZE)),
                            Property::new(spa::sys::SPA_PARAM_BUFFERS_stride, Value::Int(STRIDE)),
                            Property::new(spa::sys::SPA_PARAM_BUFFERS_align, Value::Int(16)),
                            Property::new(
                                spa::sys::SPA_PARAM_BUFFERS_dataType,
                                Value::Choice(ChoiceValue::Int(Choice(
                                    ChoiceFlags::empty(),
                                    ChoiceEnum::Flags {
                                        default: memfd,
                                        flags: vec![memfd],
                                    },
                                ))),
                            ),
                        ],
                    })
                    .unwrap();
                    let _ = stream.update_params(&mut [Pod::from_bytes(&buffers).unwrap()]);
                })
                .process(|stream, current_mod| {
                    let Some(mut buffer) = stream.dequeue_buffer() else {
                        return;
                    };
                    let Some(first) = buffer.datas_mut().first_mut() else {
                        return;
                    };
                    let Some(bytes) = first.data() else {
                        return;
                    };
                    if bytes.len() < SIZE as usize {
                        return;
                    }
                    if *current_mod {
                        bytes[..SIZE as usize].fill(0);
                    } else {
                        for y in 0..H as usize {
                            for x in 0..W as usize {
                                let i = (y * W as usize + x) * 4;
                                bytes[i..i + 4].copy_from_slice(&[
                                    x as u8,
                                    y as u8,
                                    (x ^ y) as u8,
                                    255,
                                ]);
                            }
                        }
                    }
                    let chunk = first.chunk_mut();
                    *chunk.offset_mut() = 0;
                    *chunk.stride_mut() = STRIDE;
                    *chunk.size_mut() = SIZE as u32;
                    if size_of_val(chunk) == size_of::<spa::sys::spa_chunk>() {
                        // SAFETY: `chunk` exclusively borrows a
                        // `#[repr(transparent)]` `spa_chunk`; zeroing `flags`
                        // leaves every field valid.
                        unsafe {
                            (*std::ptr::from_mut(chunk).cast::<spa::sys::spa_chunk>()).flags = 0;
                        }
                    }
                })
                .register()?;
            let make_offer = |fmt: VideoFormat, rate: u32| {
                object!(
                    SpaTypes::ObjectParamFormat,
                    spa::param::ParamType::EnumFormat,
                    property!(F::MediaType, Id, MediaType::Video),
                    property!(F::MediaSubtype, Id, MediaSubtype::Raw),
                    property!(F::VideoFormat, Id, fmt),
                    property!(
                        F::VideoSize,
                        Rectangle,
                        Rectangle {
                            width: W,
                            height: H
                        }
                    ),
                    property!(
                        F::VideoFramerate,
                        Fraction,
                        Fraction {
                            num: rate,
                            denom: 1
                        }
                    ),
                    property!(
                        F::VideoMaxFramerate,
                        Fraction,
                        Fraction {
                            num: rate,
                            denom: 1
                        }
                    ),
                )
            };
            // Put SHM RGBA at 60 fps while starting capture at 30 fps: a
            // Video/Source driver node lets PipeWire rank the consumer's
            // offers first (unlike a non-driver portal node such as COSMIC),
            // so 30 fps LINEAR BGRA matches the capped LINEAR offer ahead of
            // the uncapped SHM offer and forces the real alloc-buffers retry
            // on every PipeWire version.
            let mut linear_bgra = make_offer(VideoFormat::BGRA, 30);
            linear_bgra
                .properties
                .push(modifier_prop(DRM_FORMAT_MOD_LINEAR));
            let linear_bytes = serialize(linear_bgra)?;
            let shm_bytes = serialize(make_offer(VideoFormat::RGBA, 60))?;
            stream.connect(
                spa::utils::Direction::Output,
                None,
                pw::stream::StreamFlags::MAP_BUFFERS,
                &mut [
                    Pod::from_bytes(&linear_bytes).unwrap(),
                    Pod::from_bytes(&shm_bytes).unwrap(),
                ],
            )?;
            let end = Instant::now() + Duration::from_secs(20);
            while !producer_done.load(Ordering::Acquire) && Instant::now() < end {
                worker.iterate(Duration::from_millis(10))?;
            }
            drop(listener);
            drop(stream);
            Ok(())
        });

        let result = (|| -> Result<()> {
            let node = node_rx
                .recv_timeout(Duration::from_secs(5))
                .context("memfd-only producer did not publish a node id")?;
            let remote = std::os::unix::net::UnixStream::connect(path)?;
            let (send, receive) = mpsc::sync_channel(4);
            let (capture, format) = start(
                remote.into(),
                node,
                30,
                || "producer disappeared".into(),
                VideoSink {
                    frame: Box::new(move |frame, _| {
                        let _ = send.try_send(frame);
                    }),
                    stopped: Box::new(|reason| eprintln!("{reason}")),
                },
            )?;
            assert_eq!((format.width, format.height), (W, H));
            let expected_bgra: Vec<u8> = (0..H as u8)
                .flat_map(|y| (0..W as u8).flat_map(move |x| [x ^ y, y, x, 255]))
                .collect();
            for _ in 0..3 {
                let frame = receive.recv_timeout(Duration::from_secs(5))?;
                assert_eq!(frame.read_bgra()?, expected_bgra);
            }
            drop(capture);
            Ok(())
        })();

        done.store(true, Ordering::Release);
        let producer_result = producer.join().expect("producer thread panicked");
        result?;
        producer_result?;
        let seen = seen.lock().unwrap().clone();
        assert!(
            seen.iter()
                .any(|&(fmt, dma)| fmt == VideoFormat::BGRA && dma),
            "expected first attempt to negotiate LINEAR BGRA: {seen:?}"
        );
        assert_eq!(
            seen.last().copied(),
            Some((VideoFormat::RGBA, false)),
            "expected SHM-only retry to negotiate modifier-less RGBA: {seen:?}"
        );
        eprintln!("SHM-only retry after MemFd-only DMA-BUF mismatch passed: {seen:?}");
        Ok(())
    }
}
