//! Native PipeWire capture. All PipeWire objects stay on their owning worker.
//!
//! Requires PipeWire headers/runtime >= 1.0.5 (per-buffer graph timestamps),
//! and pipewire-rs's `v0_3_77` feature (resampler-delay queries). Linux
//! Desktop audio normally captures the sink monitor. To exclude our playback,
//! tap external playback ports routed to the default sink before its mixer.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail, ensure};
use isocast_engine::{AudioSink, Time};
use isocast_protocol as protocol;
use pipewire as pw;
use protocol::devices::{AudioApp, AudioOutput, Microphone};
use pw::properties::properties;
use pw::proxy::ProxyT;
use pw::spa::param::audio::{AudioFormat, AudioInfoRaw};
use pw::spa::pod::Pod;
use pw::{spa, stream::StreamState};

use crate::pw_loop::WorkerLoop;
use crate::usb_setup;

const RATE: u32 = 48_000;
const TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(20);
const IDLE_POLL: Duration = Duration::from_secs(1);
const JOIN_TIMEOUT: Duration = Duration::from_millis(500);
const INVALID_CLOCK_LIMIT: Duration = Duration::from_secs(1);
const LINK_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const LINK_SKIP_BACKOFF: Duration = Duration::from_secs(30);
const MAX_CHANNELS: u32 = 64;
// A malformed server buffer must not trigger an unbounded allocation.
const MAX_BUFFER_BYTES: usize = 16 * 1024 * 1024;
const NORMAL_BUFFERS: i32 = 16;
const NON_RT_BUFFERS: i32 = 32;
const NON_RT_WARNING: &str =
    "Audio isn't running with real-time priority; enable RTKit or rtprio for fewer dropouts.";

/// Unique per-process tag stamped on `isocast.monitor` so `exclude_own`
/// identifies our own playback even when PIDs are absent or namespaced.
pub(crate) fn instance_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let wall = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let mono = crate::system::monotonic_nanos();
        format!("{}-{wall:x}-{mono:x}", std::process::id())
    })
}

pub(crate) struct WakeFd(Arc<OwnedFd>);

impl AsRawFd for WakeFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// Non-blocking `eventfd` wakeup for a `WorkerLoop`, eliminating 50 Hz idle
/// polling while waking `Drop` immediately. Falls back to `POLL` if unavailable.
pub(crate) struct LoopWaker(Option<Arc<OwnedFd>>);

impl LoopWaker {
    pub(crate) fn new() -> Self {
        // SAFETY: valid Linux eventfd flags; negative return indicates failure.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        let owned = (fd >= 0).then(|| {
            // SAFETY: `eventfd` returned a freshly owned descriptor.
            Arc::new(unsafe { OwnedFd::from_raw_fd(fd) })
        });
        Self(owned)
    }

    pub(crate) fn attach<'a>(
        &self,
        mainloop: &'a WorkerLoop,
    ) -> Option<pw::loop_::IoSource<'a, WakeFd>> {
        let fd = self.0.as_ref()?.clone();
        Some(mainloop.main_loop().loop_().add_io(
            WakeFd(fd),
            spa::support::system::IoFlags::IN,
            |fd| {
                let mut buf = 0u64;
                // SAFETY: non-blocking eventfd read into an 8-byte buffer.
                unsafe {
                    let _ = libc::read(fd.as_raw_fd(), (&raw mut buf).cast(), size_of::<u64>());
                }
            },
        ))
    }

    pub(crate) fn wake(&self) {
        if let Some(fd) = &self.0 {
            let one = 1u64;
            // SAFETY: non-blocking eventfd write of 8 bytes; EAGAIN is harmless.
            unsafe {
                let _ = libc::write(fd.as_raw_fd(), (&raw const one).cast(), size_of::<u64>());
            }
        }
    }

    pub(crate) fn idle_timeout(&self) -> Duration {
        if self.0.is_some() { IDLE_POLL } else { POLL }
    }
}

#[derive(Default)]
pub(crate) struct WorkerDone {
    finished: Mutex<bool>,
    ready: Condvar,
}

pub(crate) struct WorkerDoneGuard<'a>(&'a WorkerDone);

impl Drop for WorkerDoneGuard<'_> {
    fn drop(&mut self) {
        *self.0.finished.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.0.ready.notify_all();
    }
}

impl WorkerDone {
    pub(crate) fn guard(&self) -> WorkerDoneGuard<'_> {
        WorkerDoneGuard(self)
    }

    pub(crate) fn join_bounded(&self, worker: JoinHandle<()>, timeout: Duration, label: &str) {
        // A sink may remove its own source from its stopped callback.
        if worker.thread().id() == thread::current().id() {
            return;
        }
        let guard = self.finished.lock().unwrap_or_else(|p| p.into_inner());
        let (guard, _) = self
            .ready
            .wait_timeout_while(guard, timeout, |done| !*done)
            .unwrap_or_else(|p| p.into_inner());
        if *guard {
            drop(guard);
            let _ = worker.join();
        } else {
            isocast_diagnostics::diagnostic!(
                "warn";
                "{label} worker did not exit within {} ms after cancel; detaching",
                timeout.as_millis()
            );
        }
    }
}

pub struct Capture {
    cancel: Arc<AtomicBool>,
    waker: Arc<LoopWaker>,
    done: Arc<WorkerDone>,
    microphone: Option<(String, String)>,
    worker: Option<JoinHandle<()>>,
}

impl Capture {
    pub(crate) fn microphone_device(&self) -> Option<(String, String)> {
        self.microphone.clone()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.waker.wake();
        if let Some(worker) = self.worker.take() {
            self.done
                .join_bounded(worker, JOIN_TIMEOUT, "PipeWire audio capture");
        }
    }
}

pub fn microphone(
    device: &str,
    channels: Option<&[u32]>,
    sink: AudioSink,
) -> Result<(Capture, u32)> {
    ensure!(!device.contains('\0'), "microphone.device contains NUL");
    if let Some(channels) = channels {
        selection(MAX_CHANNELS, Some(channels))?;
    }
    start(
        Target::Microphone(device.to_owned()),
        channels.map(<[u32]>::to_vec),
        sink,
    )
}

pub(crate) fn validate_desktop_exclude(exclude: &[String]) -> Result<()> {
    ensure!(
        exclude.is_empty(),
        "system_audio.exclude: per-application exclusions are not supported by Linux desktop audio capture; use an empty list"
    );
    Ok(())
}

pub fn desktop(exclude: &[String], sink: AudioSink, exclude_own: bool) -> Result<(Capture, u32)> {
    validate_desktop_exclude(exclude)?;
    start(Target::Desktop { exclude_own }, None, sink)
}

pub fn application(app: &str, sink: AudioSink) -> Result<(Capture, u32)> {
    validate_application(app)?;
    start(Target::Application(app.to_owned()), None, sink)
}

pub fn probe_application(app: &str) -> Result<String> {
    validate_application(app)?;
    let app = app.to_owned();
    thread::Builder::new()
        .name("pipewire-application-probe".into())
        .spawn(move || enumerate(&AtomicBool::new(false), true)?.apps.resolve(&app))?
        .join()
        .map_err(|_| anyhow!("PipeWire application probe panicked"))?
}

fn validate_application(app: &str) -> Result<()> {
    ensure!(
        !app.is_empty() && !app.contains('\0'),
        "application_audio.app: expected a nonempty application ID or unambiguous name/binary without NUL"
    );
    Ok(())
}

enum Target {
    Microphone(String),
    Desktop { exclude_own: bool },
    Application(String),
}

struct StartedCapture {
    channels: u32,
    microphone: Option<(String, String)>,
}

fn start(target: Target, channels: Option<Vec<u32>>, sink: AudioSink) -> Result<(Capture, u32)> {
    let sink = Arc::new(sink);
    let cancel = Arc::new(AtomicBool::new(false));
    let waker = Arc::new(LoopWaker::new());
    let done = Arc::new(WorkerDone::default());
    let (worker_cancel, worker_waker, worker_done) = (cancel.clone(), waker.clone(), done.clone());
    let (tx, rx) = mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("pipewire-audio".into())
        .spawn(move || {
            let _finish = worker_done.guard();
            crate::system::audio_thread();
            let mut started = false;
            let result = capture_worker(
                &target,
                channels.as_deref(),
                &sink,
                &worker_cancel,
                &worker_waker,
                &tx,
                &mut started,
            );
            if let Err(error) = result {
                if started {
                    if !worker_cancel.load(Ordering::Acquire) {
                        (sink.stopped)(format!("PipeWire capture: {error:#}"));
                    }
                } else {
                    let _ = tx.send(Err(error));
                }
            }
        })
        .context("starting PipeWire capture worker")?;
    let mut capture = Capture {
        cancel,
        waker,
        done,
        microphone: None,
        worker: Some(worker),
    };
    // Enumeration (5s), USB/RT setup (<=3s) and stream startup (5s) each have
    // an internal deadline. Dropping on timeout cancels and joins boundedly.
    let info = rx
        .recv_timeout(TIMEOUT * 2 + Duration::from_secs(4))
        .context("PipeWire capture startup timed out or worker stopped")??;
    capture.microphone = info.microphone;
    Ok((capture, info.channels))
}

#[derive(Default)]
struct Inventory {
    nodes: BTreeMap<u32, Device>,
    apps: Applications,
    input: Option<String>,
    output: Option<String>,
}

#[derive(Default)]
struct Device {
    id: String,
    name: String,
    model: String,
    manufacturer: String,
    input: bool,
    channels: u32,
    ports: u32,
    rate: u32,
    position: Option<[u32; spa::param::audio::MAX_CHANNELS]>,
    /// ALSA card number of a hardware node, for usb_setup.
    alsa_card: Option<u32>,
}

impl Device {
    fn update(&mut self, props: &spa::utils::dict::DictRef) {
        for (key, dest) in [
            ("node.name", &mut self.id),
            ("node.description", &mut self.name),
            ("device.product.name", &mut self.model),
            ("device.vendor.name", &mut self.manufacturer),
        ] {
            if let Some(value) = props.get(key) {
                *dest = value.to_owned();
            }
        }
        if self.name.is_empty() {
            self.name = props.get("node.nick").unwrap_or(&self.id).to_owned();
        }
        if let Some(count) = props.get("audio.channels").and_then(|v| v.parse().ok()) {
            self.channels = count;
        }
        if let Some(rate) = props.get("audio.rate").and_then(|v| v.parse().ok()) {
            self.rate = rate;
        }
        if let Some(card) = props.get("api.alsa.pcm.card").and_then(|v| v.parse().ok()) {
            self.alsa_card = Some(card);
        }
    }
}

fn split_inventory(inventory: Inventory) -> (Vec<Microphone>, Vec<AudioOutput>, Vec<AudioApp>) {
    let mut microphones = Vec::new();
    let mut outputs = Vec::new();
    for device in inventory.nodes.into_values() {
        if device.id.is_empty() {
            continue;
        }
        if device.input {
            microphones.push(Microphone {
                default: inventory.input.as_deref() == Some(&device.id),
                id: device.id,
                name: device.name,
                model: device.model,
                manufacturer: device.manufacturer,
                // PipeWire converts the graph to our fixed stream rate.
                sample_rates: vec![f64::from(RATE)],
                channels: device.channels,
                channel_names: Vec::new(),
            });
        } else {
            outputs.push(AudioOutput {
                default: inventory.output.as_deref() == Some(&device.id),
                id: device.id,
                name: device.name,
                sample_rate: f64::from(device.rate),
                channels: device.channels,
            });
        }
    }
    (microphones, outputs, inventory.apps.list())
}

fn list_devices(include_apps: bool) -> Result<(Vec<Microphone>, Vec<AudioOutput>, Vec<AudioApp>)> {
    // Registry proxies/listeners are !Send, and are created and destroyed here.
    thread::Builder::new()
        .name("pipewire-devices".into())
        .spawn(move || {
            Ok(split_inventory(enumerate(
                &AtomicBool::new(false),
                include_apps,
            )?))
        })
        .context("starting PipeWire device enumeration")?
        .join()
        .map_err(|_| anyhow!("PipeWire device worker panicked"))?
}

pub fn devices() -> Result<(Vec<Microphone>, Vec<AudioOutput>, Vec<AudioApp>)> {
    list_devices(true)
}

pub(crate) fn microphones() -> Result<Vec<Microphone>> {
    list_devices(false).map(|(microphones, _, _)| microphones)
}

pub(crate) fn default_microphone() -> Option<(String, String)> {
    microphones()
        .ok()?
        .into_iter()
        .find(|mic| mic.default)
        .map(|mic| (mic.id, mic.name))
}

pub(crate) fn audio_outputs(cancel: &AtomicBool) -> Result<Vec<AudioOutput>> {
    Ok(split_inventory(enumerate(cancel, false)?).1)
}

fn enumerate(cancel: &AtomicBool, include_apps: bool) -> Result<Inventory> {
    pw::sys::require_supported().map_err(anyhow::Error::msg)?;
    pw::init();
    let deadline = Instant::now() + TIMEOUT;
    let mainloop = WorkerLoop::new()?;
    let context = pw::context::ContextRc::new(mainloop.main_loop(), None)?;
    let core = context.connect_rc(None).context("connecting to PipeWire")?;
    let apps = include_apps
        .then(|| ApplicationWatch::new(&core, false, false, Rc::default()))
        .transpose()?;
    let registry = core.get_registry_rc()?;
    let inventory = Rc::new(RefCell::new(Inventory::default()));
    let failure = Rc::new(RefCell::new(None));
    let error = failure.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _, _, message| {
            if id == pw::core::PW_ID_CORE {
                *error.borrow_mut() = Some(message.to_owned());
            }
        })
        .register();
    let nodes = Rc::new(RefCell::new(Vec::new()));
    let metadata = Rc::new(RefCell::new(Vec::new()));
    let state = inventory.clone();
    let weak_registry = registry.downgrade();
    let keep_nodes = nodes.clone();
    let keep_metadata = metadata.clone();
    let error = failure.clone();
    let removed = inventory.clone();
    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| {
            let Some(props) = global.props else { return };
            let Some(registry) = weak_registry.upgrade() else {
                return;
            };
            if global.type_ == pw::types::ObjectType::Node {
                let input = match props.get("media.class") {
                    Some("Audio/Source" | "Audio/Source/Virtual") => true,
                    Some("Audio/Sink") => false,
                    _ => return,
                };
                let mut device = Device {
                    input,
                    ..Device::default()
                };
                device.update(props);
                let id = global.id;
                state.borrow_mut().nodes.insert(id, device);
                let node: pw::node::Node = match registry.bind(global) {
                    Ok(node) => node,
                    Err(err) => {
                        *error.borrow_mut() = Some(err.to_string());
                        return;
                    }
                };
                let info_state = state.clone();
                let param_state = state.clone();
                let listener = node
                    .add_listener_local()
                    .info(move |info| {
                        if let Some(device) = info_state.borrow_mut().nodes.get_mut(&id) {
                            if let Some(props) = info.props() {
                                device.update(props);
                            }
                            device.ports = if device.input {
                                info.n_output_ports()
                            } else {
                                info.n_input_ports()
                            };
                        }
                    })
                    .param(move |_, param_id, _, _, param| {
                        let Some(param) = param else { return };
                        let mut format = AudioInfoRaw::new();
                        if format.parse(param).is_ok()
                            && let Some(device) = param_state.borrow_mut().nodes.get_mut(&id)
                        {
                            let active = param_id == spa::param::ParamType::Format;
                            if format.channels() > 0
                                && (active || device.channels == 0 || device.position.is_none())
                            {
                                device.channels = format.channels();
                                device.position = Some(format.position());
                            }
                            if format.rate() > 0 && (active || device.rate == 0) {
                                device.rate = format.rate();
                            }
                        }
                    })
                    .register();
                node.enum_params(0, Some(spa::param::ParamType::EnumFormat), 0, 8);
                node.enum_params(0, Some(spa::param::ParamType::Format), 0, 1);
                keep_nodes.borrow_mut().push((listener, node));
            } else if global.type_ == pw::types::ObjectType::Metadata
                && props.get("metadata.name") == Some("default")
            {
                let object: pw::metadata::Metadata = match registry.bind(global) {
                    Ok(object) => object,
                    Err(err) => {
                        *error.borrow_mut() = Some(err.to_string());
                        return;
                    }
                };
                let state = state.clone();
                let listener = object
                    .add_listener_local()
                    .property(move |subject, key, _, value| {
                        if subject == 0 {
                            let mut state = state.borrow_mut();
                            match key {
                                Some("default.audio.source") => {
                                    state.input = value.and_then(default_name)
                                }
                                Some("default.audio.sink") => {
                                    state.output = value.and_then(default_name)
                                }
                                None => {
                                    state.input = None;
                                    state.output = None;
                                }
                                _ => {}
                            }
                        }
                        0
                    })
                    .register();
                keep_metadata.borrow_mut().push((listener, object));
            }
        })
        .global_remove(move |id| {
            removed.borrow_mut().nodes.remove(&id);
        })
        .register();
    // The first barrier discovers globals. The second covers the bindings,
    // node format queries and default metadata subscribed from those callbacks.
    for _ in 0..2 {
        let done = Rc::new(Cell::new(false));
        let completed = done.clone();
        let pending = core.sync(0)?;
        let _sync = core
            .add_listener_local()
            .done(move |id, seq| {
                if id == pw::core::PW_ID_CORE && seq == pending {
                    completed.set(true);
                }
            })
            .register();
        while !done.get() {
            ensure!(
                !cancel.load(Ordering::Acquire),
                "PipeWire enumeration cancelled"
            );
            ensure!(
                Instant::now() < deadline,
                "PipeWire device enumeration timed out"
            );
            if let Some(error) = failure.borrow_mut().take() {
                bail!("PipeWire enumeration: {error}");
            }
            iterate(&mainloop)?;
        }
    }
    if let Some(error) = failure.borrow_mut().take() {
        bail!("PipeWire enumeration: {error}");
    }
    let mut result = std::mem::take(&mut *inventory.borrow_mut());
    for device in result.nodes.values_mut() {
        // Suspended nodes whose EnumFormat is a Choice pod may report 0
        // channels via AudioInfoRaw::parse; fall back to their live port count.
        if device.channels == 0 && device.ports > 0 {
            device.channels = device.ports;
        }
    }
    if let Some(apps) = apps {
        result.apps = std::mem::take(&mut *apps.state.borrow_mut());
    }
    Ok(result)
}

#[derive(Default)]
struct AppProperties {
    name: Option<String>,
    id: Option<String>,
    binary: Option<String>,
    pid: Option<String>,
    instance: Option<String>,
}

impl AppProperties {
    fn update(&mut self, props: &spa::utils::dict::DictRef) {
        for (key, dest) in [
            ("application.name", &mut self.name),
            ("application.id", &mut self.id),
            ("application.process.binary", &mut self.binary),
            ("application.process.id", &mut self.pid),
            ("isocast.instance", &mut self.instance),
        ] {
            if let Some(value) = props.get(key) {
                *dest = (!value.is_empty()).then(|| value.to_owned());
            }
        }
    }

    fn application(&self, client: Option<&Self>, playing: bool) -> Option<AudioApp> {
        let id = self
            .id
            .as_ref()
            .or_else(|| client.and_then(|p| p.id.as_ref()));
        let binary = self
            .binary
            .as_ref()
            .or_else(|| client.and_then(|p| p.binary.as_ref()));
        let name = self
            .name
            .as_ref()
            .or_else(|| client.and_then(|p| p.name.as_ref()));
        let canonical = if let Some(id) = id {
            format!("pipewire:application:{id}")
        } else if let Some(binary) = binary {
            format!("pipewire:binary:{binary}")
        } else {
            format!("pipewire:name:{}", name?)
        };
        Some(AudioApp {
            id: canonical,
            name: name.or(binary).or(id)?.clone(),
            bundle_id: id.cloned(),
            binary: binary.cloned(),
            pid: self
                .pid
                .as_ref()
                .or_else(|| client.and_then(|p| p.pid.as_ref()))
                .and_then(|pid| pid.parse().ok())
                .unwrap_or(0),
            playing,
        })
    }
}

#[derive(Default)]
struct AppNode {
    generation: u64,
    props: AppProperties,
    client: Option<u32>,
    informed: bool,
    playing: bool,
    output_count: u32,
    /// Non-`Stream/Output/Audio` producer (e.g. `Audio/Source`, `Audio/Duplex`,
    /// virtual/filter node) tracked only for filtered desktop capture.
    non_stream: bool,
}

#[derive(Default)]
struct AppClient {
    props: AppProperties,
    informed: bool,
}

#[derive(Default)]
struct AudioPort {
    node: u32,
    input: bool,
    channel: String,
    monitor: bool,
}

impl AudioPort {
    fn update(&mut self, props: &spa::utils::dict::DictRef) {
        if let Some(node) = props.get("node.id").and_then(|v| v.parse().ok()) {
            self.node = node;
        }
        if let Some(direction) = props.get("port.direction") {
            self.input = direction == "in";
        }
        if let Some(channel) = props.get("audio.channel") {
            self.channel = channel.to_owned();
        }
        if let Some(monitor) = props.get("port.monitor") {
            self.monitor = monitor == "true";
        }
    }
}

#[derive(Default)]
struct Applications {
    nodes: BTreeMap<u32, AppNode>,
    clients: BTreeMap<u32, AppClient>,
    ports: BTreeMap<u32, AudioPort>,
    // Only watched for filtered desktop capture. Routes are the real links,
    // not target.object hints (a session manager can move a running stream).
    sinks: BTreeMap<u32, String>,
    /// Expected `n_input_ports` for bound sinks (`None` while awaiting `Node.info`).
    sink_inputs: BTreeMap<u32, Option<u32>>,
    default_sink: Option<String>,
    routes: BTreeMap<u32, AppLink>,
    revision: u64,
}

impl Applications {
    fn ready(&self, identity: &str, capture: u32) -> bool {
        if self
            .ports
            .values()
            .filter(|port| port.node == capture && port.input)
            .count()
            != 2
        {
            return false;
        }
        self.nodes.iter().all(|(&id, node)| {
            node.informed
                && node.client.is_none_or(|client| {
                    self.clients
                        .get(&client)
                        .is_some_and(|client| client.informed)
                })
                && (self.app(node).is_none_or(|app| app.id != identity)
                    || self
                        .ports
                        .values()
                        .filter(|port| port.node == id && !port.input)
                        .count()
                        == node.output_count as usize)
        })
    }

    fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    fn is_own_node(node: &AppNode, client: Option<&AppClient>) -> bool {
        if let Some(instance) = node
            .props
            .instance
            .as_deref()
            .or_else(|| client.and_then(|c| c.props.instance.as_deref()))
        {
            return instance == instance_id();
        }
        let pid = node
            .props
            .pid
            .as_ref()
            .or_else(|| client.and_then(|c| c.props.pid.as_ref()));
        pid.and_then(|p| p.parse::<u32>().ok()) == Some(std::process::id())
    }

    /// Walk `routes` upstream from `start` to detect our own monitor feeding
    /// the sink directly or through an intermediate filter/loopback node.
    /// Returns `(carries_own, awaiting_info)`.
    fn upstream_ownership(&self, start: u32) -> (bool, bool) {
        let mut visited = BTreeSet::new();
        let mut stack = vec![start];
        let mut pending = false;
        while let Some(id) = stack.pop() {
            if visited.len() >= 64 || !visited.insert(id) {
                continue;
            }
            if let Some(node) = self.nodes.get(&id) {
                let client = node.client.and_then(|cid| self.clients.get(&cid));
                if !node.informed || (node.client.is_some() && !client.is_some_and(|c| c.informed))
                {
                    pending = true;
                } else if Self::is_own_node(node, client) {
                    return (true, false);
                }
            }
            for route in self.routes.values() {
                if route.input_node == id && !visited.contains(&route.output_node) {
                    stack.push(route.output_node);
                }
            }
        }
        (false, pending)
    }

    fn app(&self, node: &AppNode) -> Option<AudioApp> {
        if node.non_stream || !node.informed {
            return None;
        }
        // Do not briefly link under a weaker identity before Client.info arrives.
        let client = if let Some(id) = node.client {
            let client = self.clients.get(&id)?;
            if !client.informed {
                return None;
            }
            Some(client)
        } else {
            None
        };
        // Monitoring is a playback stream too: never list or capture ourselves.
        if Self::is_own_node(node, client) {
            return None;
        }
        node.props
            .application(client.map(|c| &c.props), node.playing)
    }

    fn list(&self) -> Vec<AudioApp> {
        let mut apps: BTreeMap<String, AudioApp> = BTreeMap::new();
        for app in self.nodes.values().filter_map(|node| self.app(node)) {
            apps.entry(app.id.clone())
                .and_modify(|other| other.playing |= app.playing)
                .or_insert(app);
        }
        let mut apps: Vec<_> = apps.into_values().collect();
        apps.sort_by(|a, b| b.playing.cmp(&a.playing).then_with(|| a.id.cmp(&b.id)));
        apps
    }

    fn resolve(&self, selector: &str) -> Result<String> {
        let mut matches = BTreeSet::new();
        for app in self.nodes.values().filter_map(|node| self.app(node)) {
            let selected = if selector.starts_with("pipewire:") {
                app.id == selector
            } else {
                app.name.eq_ignore_ascii_case(selector)
                    || app
                        .binary
                        .as_deref()
                        .is_some_and(|binary| binary.eq_ignore_ascii_case(selector))
                    || app.bundle_id.as_deref() == Some(selector)
            };
            if selected {
                matches.insert(app.id);
            }
        }
        ensure!(
            !matches.is_empty(),
            "application_audio.app: {selector:?} not found; valid application IDs (up to 10): {} (the app must expose a playback stream)",
            self.list()
                .into_iter()
                .take(10)
                .map(|app| app.id)
                .collect::<Vec<_>>()
                .join(", ")
        );
        ensure!(
            matches.len() == 1,
            "application_audio.app: {selector:?} is ambiguous; use one of: {}",
            matches.iter().cloned().collect::<Vec<_>>().join(", ")
        );
        matches
            .into_iter()
            .next()
            .context("application_audio.app: no selected identity")
    }

    fn desired_links(
        &self,
        identity: &str,
        capture: u32,
        policy: &mut AppLinkPolicy,
        started: bool,
    ) -> Result<BTreeSet<AppLink>> {
        policy.track_nodes(&self.nodes);
        let mut desired = BTreeSet::new();
        if capture == u32::MAX {
            return Ok(desired);
        }
        let inputs: Vec<_> = self
            .ports
            .iter()
            .filter(|(_, p)| p.node == capture && p.input)
            .collect();
        for (&node_id, node) in &self.nodes {
            if policy.skipped.contains(&node_id)
                || self.app(node).is_none_or(|app| app.id != identity)
            {
                continue;
            }
            let outputs: Vec<_> = self
                .ports
                .iter()
                .filter(|(_, p)| p.node == node_id && !p.input)
                .collect();
            // Node.info and Port globals arrive separately. Never mistake the
            // first stereo port for mono, including when monitor ports follow.
            if outputs.len() != node.output_count as usize {
                continue;
            }
            let outputs: Vec<_> = outputs.into_iter().filter(|(_, p)| !p.monitor).collect();
            if outputs.len() > 2 {
                policy.reject(node_id, started, format!(
                    "application_audio.app: {identity:?} has a {}-channel playback stream; Linux supports mono/stereo application streams only",
                    outputs.len()
                ))?;
                continue;
            }
            let mut stream_links = BTreeSet::new();
            for (index, &(input_id, input)) in inputs.iter().enumerate() {
                // Mono feeds both stereo inputs. Otherwise match channel labels;
                // only unlabeled stereo may fall back to stable port order.
                let output = if outputs.len() == 1 {
                    outputs.first().copied()
                } else {
                    outputs
                        .iter()
                        .copied()
                        .find(|(_, p)| !p.channel.is_empty() && p.channel == input.channel)
                        .or_else(|| {
                            if outputs.len() == 2
                                && outputs.iter().all(|(_, p)| p.channel.is_empty())
                            {
                                outputs.get(index).copied()
                            } else {
                                None
                            }
                        })
                };
                if outputs.len() == 2 && output.is_none() {
                    policy.reject(node_id, started, format!(
                        "application_audio.app: {identity:?} playback channels {:?} cannot be mapped to stereo FL/FR; Linux supports mono, FL/FR stereo or unlabeled stereo",
                        outputs.iter().map(|(_, port)| port.channel.as_str()).collect::<Vec<_>>()
                    ))?;
                    stream_links.clear();
                    break;
                }
                if let Some((&output_id, _)) = output {
                    stream_links.insert(AppLink {
                        output_node: node_id,
                        output_port: output_id,
                        input_node: capture,
                        input_port: *input_id,
                    });
                }
            }
            desired.extend(stream_links);
        }
        Ok(desired)
    }

    fn desktop_links(
        &self,
        capture: u32,
        policy: &mut AppLinkPolicy,
        started: bool,
    ) -> Result<(BTreeSet<AppLink>, bool)> {
        policy.track_nodes(&self.nodes);
        let mut desired = BTreeSet::new();
        let Some((&sink, name)) = self
            .sinks
            .iter()
            .find(|(_, name)| Some(*name) == self.default_sink.as_ref())
        else {
            policy.unsupported_sink = None;
            return Ok((desired, false));
        };
        // Check the sink's ports, not just today's routes: an idle 5.1 sink
        // (or a stereo player on its front channels) isn't a stereo sink.
        // Wait for Node.info and all expected input ports before declaring ready.
        let sink_ports: Vec<_> = self
            .ports
            .values()
            .filter(|p| p.node == sink && p.input)
            .collect();
        if sink_ports.is_empty() {
            return Ok((desired, false));
        }
        match self.sink_inputs.get(&sink) {
            Some(None) => return Ok((desired, false)),
            Some(Some(expected)) if sink_ports.len() < *expected as usize => {
                return Ok((desired, false));
            }
            _ => {}
        }
        let standard = sink_ports
            .iter()
            .all(|p| matches!(p.channel.as_str(), "MONO" | "FL" | "FR"));
        let pro_audio = sink_ports.len() <= 2
            && sink_ports
                .iter()
                .all(|p| matches!(p.channel.as_str(), "AUX0" | "AUX1"));
        if !standard && !pro_audio {
            let bad = sink_ports
                .iter()
                .find(|p| !matches!(p.channel.as_str(), "MONO" | "FL" | "FR" | "AUX0" | "AUX1"))
                .or_else(|| {
                    sink_ports
                        .iter()
                        .find(|p| !matches!(p.channel.as_str(), "MONO" | "FL" | "FR"))
                })
                .map_or("", |p| p.channel.as_str());
            if !started || policy.unsupported_sink != Some(sink) {
                let message = format!(
                    "system_audio: default output {name:?} has channel {bad:?}; monitor exclusion supports mono or FL/FR stereo (or AUX0/AUX1 Pro Audio stereo) only. Select a mono/stereo default output"
                );
                ensure!(started, "{message}");
                isocast_diagnostics::output::deferred(
                    "warn",
                    module_path!(),
                    format!("{message}; desktop capture will be silent until then"),
                );
                policy.unsupported_sink = Some(sink);
            }
            // Drop old taps, keep the graph-clocked stream running and watch
            // for a supported default (including a layout change on this id).
            return Ok((desired, false));
        }
        policy.unsupported_sink = None;
        let inputs: Vec<_> = self
            .ports
            .iter()
            .filter(|(_, p)| p.node == capture && p.input)
            .collect();
        let mut all_informed = true;
        for route in self.routes.values().filter(|r| r.input_node == sink) {
            if route.output_node == capture || !self.nodes.contains_key(&route.output_node) {
                continue;
            }
            // Wait for node/client properties (including upstream filter chains)
            // before deciding ownership, and exclude chains carrying our monitor.
            let (own, pending) = self.upstream_ownership(route.output_node);
            if own {
                if let Some(node) = self.nodes.get(&route.output_node) {
                    let client = node.client.and_then(|cid| self.clients.get(&cid));
                    if !Self::is_own_node(node, client)
                        && policy.warned_own_filters.insert(route.output_node)
                    {
                        isocast_diagnostics::output::deferred(
                            "warn",
                            module_path!(),
                            format!(
                                "system_audio: skipping node {} feeding default output {name:?} because Isocast's monitor routes through it; route monitoring around that filter to capture other apps sharing it",
                                route.output_node
                            ),
                        );
                    }
                }
                continue;
            }
            if pending {
                all_informed = false;
                continue;
            }
            let Some(port) = self.ports.get(&route.input_port) else {
                continue;
            };
            // Mirror the sink's actual channel wiring, including mono and
            // 1/2-channel Pro Audio (AUX0/AUX1).
            for &(id, input) in &inputs {
                let matched = match port.channel.as_str() {
                    "MONO" => true,
                    "AUX0" => sink_ports.len() == 1 || input.channel == "FL",
                    "AUX1" => input.channel == "FR",
                    other => other == input.channel,
                };
                if matched {
                    desired.insert(AppLink {
                        input_node: capture,
                        input_port: *id,
                        ..*route
                    });
                }
            }
        }
        Ok((desired, inputs.len() == 2 && all_informed))
    }
}

// Separate from hardware/default metadata: the same watcher serves enumeration
// and the live capture graph, including Node/Client info absent from globals.
struct ApplicationWatch {
    _listener: pw::registry::Listener,
    _registry: pw::registry::RegistryRc,
    state: Rc<RefCell<Applications>>,
}

impl ApplicationWatch {
    fn new(
        core: &pw::core::CoreRc,
        include_ports: bool,
        desktop: bool,
        proxy_ids: Rc<RefCell<BTreeSet<u32>>>,
    ) -> Result<Self> {
        // Do not classify this registry as an owned application proxy: its
        // errors still indicate a broken capture connection, not one bad app.
        let registry = core.get_registry_rc()?;
        let state = Rc::new(RefCell::new(Applications::default()));
        let nodes = Rc::new(RefCell::new(BTreeMap::new()));
        let clients = Rc::new(RefCell::new(BTreeMap::new()));
        let weak_registry = registry.downgrade();
        let added = state.clone();
        let removed = state.clone();
        let keep_nodes = nodes.clone();
        let keep_clients = clients.clone();
        let metadata = Rc::new(RefCell::new(BTreeMap::new()));
        let keep_metadata = metadata.clone();
        // A local incarnation counter also works when object.serial is absent.
        // Removal and ID reuse can arrive during the same loop iteration.
        let generation = Cell::new(0_u64);
        let listener = registry
            .add_listener_local()
            .global(move |global| {
                let Some(registry) = weak_registry.upgrade() else {
                    return;
                };
                let id = global.id;
                let class = global.props.and_then(|p| p.get("media.class"));
                let is_stream = class == Some("Stream/Output/Audio");
                let is_other_producer = desktop
                    && matches!(
                        class,
                        Some(
                            "Audio/Source"
                                | "Audio/Source/Virtual"
                                | "Audio/Duplex"
                                | "Stream/Output/Audio/Internal"
                        )
                    );
                if global.type_ == pw::types::ObjectType::Node && (is_stream || is_other_producer) {
                    let Ok(node) = registry.bind::<pw::node::Node, _>(global) else {
                        return;
                    };
                    proxy_ids.borrow_mut().insert(node.upcast_ref().id());
                    generation.set(generation.get().wrapping_add(1));
                    let mut entry = AppNode {
                        generation: generation.get(),
                        non_stream: !is_stream,
                        ..AppNode::default()
                    };
                    if let Some(props) = global.props {
                        entry.props.update(props);
                        entry.client = props.get("client.id").and_then(|v| v.parse().ok());
                    }
                    {
                        let mut s = added.borrow_mut();
                        s.nodes.insert(id, entry);
                        s.touch();
                    }
                    let state = added.clone();
                    let listener = node
                        .add_listener_local()
                        .info(move |info| {
                            let mut s = state.borrow_mut();
                            if let Some(node) = s.nodes.get_mut(&id) {
                                if let Some(props) = info.props() {
                                    node.props.update(props);
                                    if let Some(client) = props.get("client.id") {
                                        node.client = client.parse().ok();
                                    }
                                }
                                node.informed = true;
                                node.output_count = info.n_output_ports();
                                node.playing = matches!(info.state(), pw::node::NodeState::Running);
                                s.touch();
                            }
                        })
                        .register();
                    keep_nodes.borrow_mut().insert(id, (listener, node));
                } else if global.type_ == pw::types::ObjectType::Client {
                    let Ok(client) = registry.bind::<pw::client::Client, _>(global) else {
                        return;
                    };
                    proxy_ids.borrow_mut().insert(client.upcast_ref().id());
                    let mut entry = AppClient::default();
                    if let Some(props) = global.props {
                        entry.props.update(props);
                    }
                    {
                        let mut s = added.borrow_mut();
                        s.clients.insert(id, entry);
                        s.touch();
                    }
                    let state = added.clone();
                    let listener = client
                        .add_listener_local()
                        .info(move |info| {
                            let mut s = state.borrow_mut();
                            if let Some(client) = s.clients.get_mut(&id) {
                                if let Some(props) = info.props() {
                                    client.props.update(props);
                                }
                                client.informed = true;
                                s.touch();
                            }
                        })
                        .register();
                    keep_clients.borrow_mut().insert(id, (listener, client));
                } else if include_ports && global.type_ == pw::types::ObjectType::Port {
                    let mut entry = AudioPort::default();
                    if let Some(props) = global.props {
                        entry.update(props);
                    }
                    let mut s = added.borrow_mut();
                    s.ports.insert(id, entry);
                    s.touch();
                } else if desktop && let Some(p) = global.props {
                    match global.type_ {
                        pw::types::ObjectType::Node if class == Some("Audio/Sink") => {
                            if let Some(name) = p.get("node.name") {
                                let mut s = added.borrow_mut();
                                s.sinks.insert(id, name.to_owned());
                                if let Ok(node) = registry.bind::<pw::node::Node, _>(global) {
                                    proxy_ids.borrow_mut().insert(node.upcast_ref().id());
                                    s.sink_inputs.insert(id, None);
                                    let state = added.clone();
                                    let listener = node
                                        .add_listener_local()
                                        .info(move |info| {
                                            let mut s = state.borrow_mut();
                                            if let Some(slot) = s.sink_inputs.get_mut(&id) {
                                                *slot = Some(info.n_input_ports());
                                                s.touch();
                                            }
                                        })
                                        .register();
                                    keep_nodes.borrow_mut().insert(id, (listener, node));
                                }
                                s.touch();
                            }
                        }
                        pw::types::ObjectType::Link => {
                            let field = |key| p.get(key).and_then(|v| v.parse().ok());
                            if let (
                                Some(output_node),
                                Some(output_port),
                                Some(input_node),
                                Some(input_port),
                            ) = (
                                field("link.output.node"),
                                field("link.output.port"),
                                field("link.input.node"),
                                field("link.input.port"),
                            ) {
                                let mut s = added.borrow_mut();
                                s.routes.insert(
                                    id,
                                    AppLink {
                                        output_node,
                                        output_port,
                                        input_node,
                                        input_port,
                                    },
                                );
                                s.touch();
                            }
                        }
                        pw::types::ObjectType::Metadata
                            if p.get("metadata.name") == Some("default") =>
                        {
                            let Ok(object) = registry.bind::<pw::metadata::Metadata, _>(global)
                            else {
                                return;
                            };
                            proxy_ids.borrow_mut().insert(object.upcast_ref().id());
                            let state = added.clone();
                            let listener = object
                                .add_listener_local()
                                .property(move |subject, key, _, value| {
                                    if subject == 0
                                        && (key.is_none() || key == Some("default.audio.sink"))
                                    {
                                        let mut s = state.borrow_mut();
                                        s.default_sink = value.and_then(default_name);
                                        s.touch();
                                    }
                                    0
                                })
                                .register();
                            keep_metadata.borrow_mut().insert(id, (listener, object));
                        }
                        _ => {}
                    }
                }
            })
            .global_remove(move |id| {
                let mut state = removed.borrow_mut();
                let mut changed = state.nodes.remove(&id).is_some();
                changed |= state.clients.remove(&id).is_some();
                changed |= state.ports.remove(&id).is_some();
                changed |= state.sinks.remove(&id).is_some();
                changed |= state.sink_inputs.remove(&id).is_some();
                changed |= state.routes.remove(&id).is_some();
                if metadata.borrow_mut().remove(&id).is_some() {
                    state.default_sink = None;
                    changed = true;
                }
                if changed {
                    state.touch();
                }
                nodes.borrow_mut().remove(&id);
                clients.borrow_mut().remove(&id);
            })
            .register();
        Ok(Self {
            _listener: listener,
            _registry: registry,
            state,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct AppLink {
    output_node: u32,
    output_port: u32,
    input_node: u32,
    input_port: u32,
}

struct OwnedAppLink {
    _proxy_listener: pw::proxy::ProxyListener,
    _listener: pw::link::LinkListener,
    _link: pw::link::Link,
    failure: Rc<RefCell<Option<String>>>,
    negotiated: Rc<Cell<bool>>,
    created: Instant,
}

impl OwnedAppLink {
    fn new(
        core: &pw::core::CoreRc,
        pair: AppLink,
        proxy_ids: Rc<RefCell<BTreeSet<u32>>>,
        dirty: Rc<Cell<bool>>,
    ) -> Result<Self> {
        let link = core.create_object::<pw::link::Link>(
            "link-factory",
            &properties! {
                "link.output.node" => pair.output_node.to_string(),
                "link.output.port" => pair.output_port.to_string(),
                "link.input.node" => pair.input_node.to_string(),
                "link.input.port" => pair.input_port.to_string(),
                // Dropping this proxy destroys only our extra link, not playback's.
                "object.linger" => "false",
                "link.passive" => "true",
            },
        )?;
        let failure = Rc::new(RefCell::new(None));
        let failed = failure.clone();
        let removed = failure.clone();
        let (dirty_err, dirty_rm) = (dirty.clone(), dirty.clone());
        let proxy_listener = link
            .upcast_ref()
            .add_listener_local()
            .error(move |_, _, message| {
                *failed.borrow_mut() = Some(message.to_owned());
                dirty_err.set(true);
            })
            .removed(move || {
                *removed.borrow_mut() = Some("application link removed".into());
                dirty_rm.set(true);
            })
            .register();
        let failed = failure.clone();
        let negotiated = Rc::new(Cell::new(false));
        let linked = negotiated.clone();
        let listener = link
            .add_listener_local()
            .info(move |info| {
                if let pw::link::LinkState::Error(error) = info.state() {
                    *failed.borrow_mut() = Some(error.to_owned());
                }
                linked.set(matches!(
                    info.state(),
                    pw::link::LinkState::Paused | pw::link::LinkState::Active
                ));
                dirty.set(true);
            })
            .register();
        proxy_ids.borrow_mut().insert(link.upcast_ref().id());
        Ok(Self {
            _proxy_listener: proxy_listener,
            _listener: listener,
            _link: link,
            failure,
            negotiated,
            created: Instant::now(),
        })
    }
}

#[derive(Default)]
struct AppLinkPolicy {
    unsupported_sink: Option<u32>,
    // At most one entry per live playback node; pruned by desired_links.
    generations: BTreeMap<u32, u64>,
    was_playing: BTreeMap<u32, bool>,
    skipped: BTreeSet<u32>,
    /// Nodes skipped due to link failure/timeout (not unsupported channel
    /// layout); cleared on a transition to `Running` or after backoff.
    link_skipped: BTreeMap<u32, Instant>,
    warned_own_filters: BTreeSet<u32>,
    failures: BTreeMap<u32, Instant>,
    // Historical local IDs of owned Node/Client/Link proxies, including zombies
    // awaiting remove_id. PipeWire recycles IDs, so this is bounded by the proxy
    // allocator's high-water mark, not stream churn or capture duration.
    // Invariant: create/connect all non-owned proxies before starting this
    // watcher, and retain them through capture. Only owned proxies may later
    // reuse IDs; never add the core, capture stream or either registry here.
    proxy_ids: Rc<RefCell<BTreeSet<u32>>>,
}

impl AppLinkPolicy {
    fn track_nodes(&mut self, nodes: &BTreeMap<u32, AppNode>) {
        self.track_nodes_at(nodes, Instant::now());
    }

    fn track_nodes_at(&mut self, nodes: &BTreeMap<u32, AppNode>, now: Instant) {
        self.generations.retain(|id, generation| {
            nodes
                .get(id)
                .is_some_and(|node| node.generation == *generation)
        });
        self.was_playing
            .retain(|id, _| self.generations.contains_key(id));
        self.skipped.retain(|id| self.generations.contains_key(id));
        self.link_skipped
            .retain(|id, _| self.generations.contains_key(id));
        self.warned_own_filters
            .retain(|id| self.generations.contains_key(id));
        self.failures
            .retain(|id, _| self.generations.contains_key(id));
        for (&id, node) in nodes {
            let resumed = self.was_playing.get(&id) == Some(&false) && node.playing;
            let expired = self
                .link_skipped
                .get(&id)
                .is_some_and(|at| now.saturating_duration_since(*at) >= LINK_SKIP_BACKOFF);
            if (resumed || expired) && self.link_skipped.remove(&id).is_some() {
                self.skipped.remove(&id);
            }
            self.generations.insert(id, node.generation);
            self.was_playing.insert(id, node.playing);
        }
    }

    fn reject(&mut self, node: u32, started: bool, message: String) -> Result<()> {
        ensure!(started, "{message}");
        if self.skipped.insert(node) {
            isocast_diagnostics::output::deferred(
                "warn",
                module_path!(),
                format!("skipping application playback node {node}: {message}"),
            );
        }
        self.failures.remove(&node);
        Ok(())
    }

    fn failed(&mut self, node: u32, started: bool, now: Instant, message: &str) -> Result<()> {
        let since = *self.failures.entry(node).or_insert(now);
        if now.saturating_duration_since(since) >= TIMEOUT {
            self.reject(node, started, format!("application_audio.link: {message}"))?;
            self.link_skipped.insert(node, now);
        }
        Ok(())
    }
}

fn reconcile_links(
    core: &pw::core::CoreRc,
    desired: &BTreeSet<AppLink>,
    links: &mut BTreeMap<AppLink, OwnedAppLink>,
    policy: &mut AppLinkPolicy,
    dirty: &Rc<Cell<bool>>,
    started: bool,
) -> Result<Option<Instant>> {
    links.retain(|pair, _| desired.contains(pair) && !policy.skipped.contains(&pair.output_node));
    // Only a fully negotiated stream resets its retry window. One good
    // channel must not hide a persistently refused sibling channel.
    policy.failures.retain(|node, _| {
        desired.iter().any(|pair| {
            pair.output_node == *node
                && links
                    .get(pair)
                    .is_none_or(|link| !link.negotiated.get() || link.failure.borrow().is_some())
        })
    });
    for &pair in desired {
        if policy.skipped.contains(&pair.output_node) {
            continue;
        }
        if let Some(link) = links.get(&pair) {
            let failure = link.failure.borrow();
            let Some(message) = failure.as_ref() else {
                if !link.negotiated.get() {
                    policy.failed(
                        pair.output_node,
                        started,
                        Instant::now(),
                        "link negotiation timed out",
                    )?;
                }
                continue;
            };
            policy.failed(pair.output_node, started, Instant::now(), message)?;
            // Node/port removal can race creation. Let registry removals arrive
            // before retrying; a persistent linking failure still surfaces.
            if policy.skipped.contains(&pair.output_node)
                || link.created.elapsed() < LINK_RETRY_INTERVAL
            {
                continue;
            }
        }
        links.remove(&pair);
        match OwnedAppLink::new(core, pair, policy.proxy_ids.clone(), dirty.clone()) {
            Ok(link) => {
                links.insert(pair, link);
            }
            Err(error) => {
                // A local factory/create failure has no proxy that can later
                // negotiate. Surface it before the generic startup deadline.
                ensure!(started, "application_audio.link: {error}");
                policy.failed(
                    pair.output_node,
                    started,
                    Instant::now(),
                    &error.to_string(),
                )?;
            }
        }
    }
    links.retain(|pair, _| !policy.skipped.contains(&pair.output_node));
    let pending = desired.iter().any(|pair| {
        !policy.skipped.contains(&pair.output_node)
            && links
                .get(pair)
                .is_none_or(|link| !link.negotiated.get() || link.failure.borrow().is_some())
    });
    let mut next = pending.then(|| Instant::now() + LINK_RETRY_INTERVAL);
    if let Some(&earliest) = policy.link_skipped.values().min() {
        let retry = earliest + LINK_SKIP_BACKOFF;
        next = Some(next.map_or(retry, |cur| cur.min(retry)));
    }
    Ok(next)
}

fn fatal_capture_error(
    application: bool,
    id: u32,
    result: i32,
    owned_proxies: &BTreeSet<u32>,
) -> bool {
    // A vanished global can reject a pending bind on its new proxy ID; destroy
    // of an already-removed proxy reports core ENOENT. Both are benign races.
    // Node errors also fan out to all bound Node resources (impl-node), not
    // just our links. Restrict other non-core exemptions to owned app proxies,
    // retaining their IDs through the zombie interval until server remove_id.
    !application
        || (result != -libc::ENOENT && (id == pw::core::PW_ID_CORE || !owned_proxies.contains(&id)))
}

fn default_name(value: &str) -> Option<String> {
    // PipeWire's own SPA JSON parser handles escaped node names; avoid a
    // hand-written JSON subset or another dependency just for default metadata.
    let value = CString::new(value).ok()?;
    // SAFETY: the string is terminated and lives through this copying call.
    let raw = unsafe { pw::sys::pw_properties_new_string(value.as_ptr()) };
    let raw = std::ptr::NonNull::new(raw)?;
    // SAFETY: new_string returned a uniquely owned pw_properties allocation.
    let props = unsafe { pw::properties::PropertiesBox::from_raw(raw) };
    props.get("name").map(str::to_owned)
}

fn iterate(mainloop: &WorkerLoop) -> Result<()> {
    mainloop.iterate(POLL)
}

#[derive(Default)]
struct Status {
    ready: Option<u32>,
    error: Option<String>,
}

struct StreamData {
    application_clock: Option<ApplicationClock>,
    sink: Arc<AudioSink>,
    status: Rc<RefCell<Status>>,
    channels: u32,
    pick: Vec<usize>,
    samples: Vec<f32>,
    concealed_samples: u64,
    corrupted_chunks: u64,
    invalid_clock_buffers: u64,
    invalid_clock_since: Option<Instant>,
    bridged_frames: u64,
    clock_offset: i64,
    sink_monitor: bool,
    links_synced: Rc<Cell<bool>>,
    awaiting_peer_since: Option<Instant>,
    last_monitor_delay: Option<(u32, u64)>,
    links: Rc<RefCell<BTreeMap<u32, (u32, u32)>>>,
    position: *const spa::sys::spa_io_position,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GraphClock {
    id: u32,
    nsec: u64,
    duration: u64,
    num: u32,
    denom: u32,
}

fn resolve_monitor_delay(
    peer: Option<u32>,
    clock: Option<GraphClock>,
    graph: u64,
    last: &mut Option<(u32, u64)>,
) -> u64 {
    let Some(peer) = peer else {
        *last = None;
        return 0;
    };
    let Some(clock) = clock else {
        // Hold the last valid delay for this peer on a torn clock read rather
        // than jumping timestamps by a full quantum (21-43 ms).
        return last
            .filter(|(prev, _)| *prev == peer)
            .map_or(0, |(_, delay)| delay);
    };
    let delay = monitor_delay(false, Some(peer), clock, graph);
    *last = Some((peer, delay));
    delay
}

/// Returns `true` once invalid graph-clock buffers have persisted for
/// `INVALID_CLOCK_LIMIT` and capture should fail.
fn note_invalid_clock(since: &mut Option<Instant>, now: Instant) -> bool {
    let start = *since.get_or_insert(now);
    now.saturating_duration_since(start) >= INVALID_CLOCK_LIMIT
}

impl StreamData {
    fn monitor_delay(&mut self, node: u32, graph: u64) -> u64 {
        if !self.sink_monitor || self.position.is_null() {
            return 0;
        }
        let peer = linked_peer(&self.links.borrow(), node);
        let clock = peer.and_then(|_| self.graph_clock());
        resolve_monitor_delay(peer, clock, graph, &mut self.last_monitor_delay)
    }

    fn graph_clock(&self) -> Option<GraphClock> {
        if self.position.is_null() {
            return None;
        }
        // The IO mapping belongs to PipeWire until io_changed replaces/removes
        // it on this main loop. Its clock is written by the external driver;
        // access only aligned scalar fields through atomic Acquire loads.
        let read = || {
            // SAFETY: io_changed validated this native mapping's size/alignment.
            // Read only aligned atomic scalars, not a reference to the whole clock.
            unsafe {
                let clock = std::ptr::addr_of!((*self.position).clock);
                GraphClock {
                    id: AtomicU32::from_ptr(std::ptr::addr_of!((*clock).id).cast_mut())
                        .load(Ordering::Acquire),
                    nsec: AtomicU64::from_ptr(std::ptr::addr_of!((*clock).nsec).cast_mut())
                        .load(Ordering::Acquire),
                    duration: AtomicU64::from_ptr(std::ptr::addr_of!((*clock).duration).cast_mut())
                        .load(Ordering::Acquire),
                    num: AtomicU32::from_ptr(std::ptr::addr_of!((*clock).rate.num).cast_mut())
                        .load(Ordering::Acquire),
                    denom: AtomicU32::from_ptr(std::ptr::addr_of!((*clock).rate.denom).cast_mut())
                        .load(Ordering::Acquire),
                }
            }
        };
        for _ in 0..4 {
            let clock = read();
            fence(Ordering::Acquire);
            let next = read();
            if clock == next {
                return Some(next);
            }
        }
        None
    }
}

#[derive(Default)]
struct ApplicationClock {
    previous: Option<(Option<u32>, Time, bool)>,
}

impl ApplicationClock {
    fn silence(
        &mut self,
        driver: Option<u32>,
        at: Time,
        frames: u64,
        silent: bool,
    ) -> Option<(Time, usize)> {
        let previous = self
            .previous
            .replace((driver, at.add_ticks(frames, RATE), silent));
        let (previous_driver, end, was_silent) = previous?;
        let (previous_driver, driver) = (previous_driver?, driver?);
        let gap = at.ticks_since(end, RATE);
        // An unlinked application runs silence on the fallback driver. Its
        // phase can differ from the playback driver's by one quantum. Bridge
        // only that silent clock handover, never missing active graph cycles,
        // and never shift the timestamp of actual application samples.
        (previous_driver != driver && (silent || was_silent) && gap > 0 && gap as u64 <= frames)
            .then_some((end, gap as usize))
    }
}

fn linked_peer(links: &BTreeMap<u32, (u32, u32)>, node: u32) -> Option<u32> {
    let mut peers = links.values().filter(|&&(input, _)| input == node);
    let &(_, peer) = peers.next()?;
    if peers.any(|&(_, output)| output != peer) {
        return None;
    }
    Some(peer)
}

fn monitor_delay(microphone: bool, peer: Option<u32>, clock: GraphClock, graph: u64) -> u64 {
    // Only a sink that drives this cycle supplies last cycle's monitor samples.
    // Do not infer the peer from default metadata: desktop capture can relink.
    // Like pw_time.delay, this uses the current graph configuration for queued
    // buffers. Callback lag must not toggle the correction on a stable graph.
    // Buffers spanning a driver/quantum change can still use the newer state.
    if microphone
        || peer != Some(clock.id)
        || clock.id == u32::MAX
        || graph == 0
        || clock.nsec < graph
        || clock.num == 0
        || clock.denom == 0
    {
        return 0;
    }
    let nanos = u128::from(clock.duration) * u128::from(clock.num) * 1_000_000_000
        / u128::from(clock.denom);
    // Reject implausible/uninitialized graph quanta without overflowing or
    // applying an unbounded timestamp adjustment to a recording.
    if nanos == 0 || nanos > 1_000_000_000 {
        return 0;
    }
    nanos as u64
}

impl Drop for StreamData {
    fn drop(&mut self) {
        // One summary per capture, never a per-buffer log on the callback.
        if self.concealed_samples > 0
            || self.corrupted_chunks > 0
            || self.invalid_clock_buffers > 0
            || self.bridged_frames > 0
        {
            isocast_diagnostics::output::deferred(
                "warn",
                module_path!(),
                format!(
                    "replaced {} non-finite samples with silence; skipped {} corrupted chunks and {} invalid-clock buffers; bridged {} silent application frames",
                    self.concealed_samples,
                    self.corrupted_chunks,
                    self.invalid_clock_buffers,
                    self.bridged_frames
                ),
            );
        }
    }
}

fn capture_worker(
    requested: &Target,
    channels: Option<&[u32]>,
    sink: &Arc<AudioSink>,
    cancel: &AtomicBool,
    waker: &LoopWaker,
    ready: &mpsc::SyncSender<Result<StartedCapture>>,
    started: &mut bool,
) -> Result<()> {
    let version = pw::sys::require_supported().map_err(anyhow::Error::msg)?;
    let inventory = if matches!(requested, Target::Desktop { .. }) {
        pw::init();
        Inventory::default()
    } else {
        enumerate(cancel, matches!(requested, Target::Application(_)))?
    };
    let microphone = matches!(requested, Target::Microphone(_));
    let application = match requested {
        Target::Application(app) => Some(inventory.apps.resolve(app)?),
        _ => None,
    };
    let filtered_desktop = matches!(requested, Target::Desktop { exclude_own: true });
    let passive = application.is_some() || filtered_desktop;
    let target = if let Target::Microphone(device) = requested {
        let device = device.as_str();
        let id = if matches!(device, "default" | "main") {
            inventory
                .input
                .as_deref()
                .context("microphone.device: no default PipeWire source")?
        } else {
            device
        };
        Some(
            inventory
                .nodes
                .values()
                .find(|node| node.input && (node.id == id || node.name == id))
                .with_context(|| {
                    format!("microphone.device: {id:?} not found; use a node.name from devices")
                })?,
        )
    } else {
        None
    };
    let count = target.map_or(2, |node| node.channels);
    let pick = selection(count, channels)?;
    let mut props = properties! {
        "media.type" => "Audio",
        "media.category" => "Capture",
        "media.role" => "Production",
        "node.name" => "isocast.capture",
        "node.description" => "Isocast capture",
    };
    if let Some(target) = target {
        props.insert("target.object", target.id.as_str());
        // Never switch a recording to another input when this device vanishes.
        props.insert("node.dont-reconnect", "true");
        // Capture native channels in their original order, not a stereo remix.
        props.insert("stream.dont-remix", "true");
    } else if passive {
        // Let the session manager configure DSP ports, but never choose a
        // hardware/default source. Competing adapter.auto-port-config races
        // WirePlumber's PortConfig activation. We own only the extra links;
        // PipeWire mixes them and keeps processing silence when none remain.
        props.insert("node.autoconnect", "false");
        props.insert("node.passive", "true");
        props.insert("node.always-process", "true");
        props.insert("stream.dont-remix", "true");
    } else {
        // With no target.object the session manager selects the default sink.
        props.insert("stream.capture.sink", "true");
    }
    let opened_mic = target.map(|node| (node.id.clone(), node.name.clone()));
    let mainloop = WorkerLoop::new()?;
    let _wake = waker.attach(&mainloop);
    let context = capture_context(&mainloop, version)?;
    let core = context
        .connect_rc(None)
        .context("connecting audio stream to PipeWire")?;
    let status = Rc::new(RefCell::new(Status::default()));
    let errors = status.clone();
    let mut link_policy = AppLinkPolicy::default();
    let proxy_ids = link_policy.proxy_ids.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _, result, message| {
            // App-link errors/removals are handled by their owned proxies;
            // racing removal of a playback node must not end the recording.
            if fatal_capture_error(passive, id, result, &proxy_ids.borrow()) {
                errors.borrow_mut().error = Some(message.to_owned());
            }
        })
        .register();
    let stream = mainloop.stream(pw::stream::StreamBox::new(
        &core,
        "Isocast audio capture",
        props,
    )?);
    let sink_monitor = matches!(requested, Target::Desktop { exclude_own: false });
    let links = Rc::new(RefCell::new(BTreeMap::new()));
    let links_synced = Rc::new(Cell::new(!sink_monitor));
    // Only sink-monitor capture inspects peer links for one-quantum monitor
    // delay; keep the listener before the registry in the tuple so it drops first.
    let _link_watch = if sink_monitor {
        let registry = core.get_registry_rc()?;
        let added = links.clone();
        let removed = links.clone();
        let listener = registry
            .add_listener_local()
            .global(move |global| {
                if global.type_ != pw::types::ObjectType::Link {
                    return;
                }
                let Some(props) = global.props else {
                    return;
                };
                let Some(input) = props
                    .get("link.input.node")
                    .and_then(|v| v.parse::<u32>().ok())
                else {
                    return;
                };
                let Some(output) = props
                    .get("link.output.node")
                    .and_then(|v| v.parse::<u32>().ok())
                else {
                    return;
                };
                added.borrow_mut().insert(global.id, (input, output));
            })
            .global_remove(move |id| {
                removed.borrow_mut().remove(&id);
            })
            .register();
        let pending = core.sync(0)?;
        let synced = links_synced.clone();
        let sync_listener = core
            .add_listener_local()
            .done(move |id, seq| {
                if id == pw::core::PW_ID_CORE && seq == pending {
                    synced.set(true);
                }
            })
            .register();
        Some((sync_listener, listener, registry))
    } else {
        None
    };
    let clock_offset = crate::system::monotonic_offset_nanos()?;
    // Share only the Send sink, never a PipeWire object.
    let data = StreamData {
        application_clock: passive.then(ApplicationClock::default),
        sink: sink.clone(),
        status: status.clone(),
        channels: 0,
        pick,
        samples: Vec::new(),
        concealed_samples: 0,
        corrupted_chunks: 0,
        invalid_clock_buffers: 0,
        invalid_clock_since: None,
        bridged_frames: 0,
        clock_offset,
        sink_monitor,
        links_synced,
        awaiting_peer_since: None,
        last_monitor_delay: None,
        links,
        position: std::ptr::null(),
    };
    let _listener = stream.add_local_listener_with_user_data(data)
        .io_changed(|_, data, id, area, size| {
            if id != spa::sys::SPA_IO_Position { return; }
            data.position = if size as usize >= std::mem::size_of::<spa::sys::spa_io_position>()
                && !area.is_null() && area.cast::<spa::sys::spa_io_position>().is_aligned()
            {
                area.cast()
            } else {
                std::ptr::null()
            };
        })
        .state_changed(move |_, data, _, state| match state {
            StreamState::Error(error) => data.status.borrow_mut().error = Some(error),
            StreamState::Unconnected => data.status.borrow_mut().error = Some("audio stream disconnected".into()),
            StreamState::Paused | StreamState::Streaming if passive => {
                // A known app may be paused or have lost its last stream while
                // we connected. Start bounded; stay armed for future streams.
                data.status.borrow_mut().ready = Some(count);
            }
            _ => {}
        })
        .param_changed(move |_, data, id, param| {
            if id != spa::param::ParamType::Format.as_raw() { return; }
            let Some(param) = param else { data.channels = 0; return; };
            let mut format = AudioInfoRaw::new();
            if format.parse(param).is_err() || format.format() != AudioFormat::F32LE
                || format.rate() != RATE || format.channels() != count
            {
                data.status.borrow_mut().error = Some(format!(
                    "audio.format: expected interleaved F32LE/{RATE} Hz/{count} channels, got {format:?}"
                ));
                return;
            }
            data.channels = count;
        })
        .process(|stream, data| {
            if data.channels == 0 || data.status.borrow().error.is_some() { return; }
            if let Err(error) = process(stream, data) {
                data.status.borrow_mut().error = Some(format!("{error:#}"));
            }
        }).register()?;
    let mut format = AudioInfoRaw::new();
    format.set_format(AudioFormat::F32LE);
    format.set_rate(RATE);
    format.set_channels(count);
    // Preserve the device's native positions/order, without stereo remixing.
    if let Some(position) = target.and_then(|node| node.position) {
        format.set_position(position);
    } else if !microphone {
        let mut position = [0; spa::param::audio::MAX_CHANNELS];
        position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
        position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
        format.set_position(position);
    }
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: format.into(),
    };
    let bytes = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .map_err(|error| anyhow!("serializing PipeWire audio format: {error:?}"))?
    .0
    .into_inner();
    let pod = Pod::from_bytes(&bytes).context("invalid serialized PipeWire audio format")?;
    let buffers = capture_buffers(NORMAL_BUFFERS)?;
    let buffers = Pod::from_bytes(&buffers).context("invalid serialized PipeWire audio buffers")?;
    // Until the first buffer, not while the webcam's own camera sets up (usb_setup).
    let mut setup = Some(usb_setup::begin(
        target
            .and_then(|node| node.alsa_card)
            .and_then(usb_setup::sound_card_device),
    ));
    // No RT_PROCESS: callbacks and the engine sink run on this owned main-loop
    // worker, not PipeWire's realtime thread. This also keeps Rc state confined.
    stream.connect(
        spa::utils::Direction::Input,
        None,
        if passive {
            pw::stream::StreamFlags::MAP_BUFFERS
        } else {
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS
        },
        &mut [pod, buffers],
    )?;
    let capture_loop = CaptureLoop::register();
    // connect selects the actual data loop. Choose the queue before the first
    // server format negotiation, not midway through a take (an active link can
    // keep its allocated buffers after update_params). RTKit grants on a
    // separate helper loop; don't reconfigure a stream with a grant in flight.
    let configured = capture_loop.configure(&context, &stream, cancel, true)?;
    // Declared after the stream: own link proxies/listeners drop before it and
    // before the core, including on early errors/cancellation.
    // Create the stream and registry before the watch can allocate owned proxy
    // ids. Keep these non-owned proxies alive until capture has ended.
    let app_watch = if passive {
        Some(ApplicationWatch::new(
            &core,
            true,
            filtered_desktop,
            link_policy.proxy_ids.clone(),
        )?)
    } else {
        None
    };
    let watch_synced = Rc::new(Cell::new(app_watch.is_none()));
    let _watch_sync = if app_watch.is_some() {
        let pending = core.sync(0)?;
        let synced = watch_synced.clone();
        Some(
            core.add_listener_local()
                .done(move |id, seq| {
                    if id == pw::core::PW_ID_CORE && seq == pending {
                        synced.set(true);
                    }
                })
                .register(),
        )
    } else {
        None
    };
    // Start the stream-ready deadline after usb_setup and RT configuration so
    // USB webcam mics without RTKit still get the full 5 seconds.
    let deadline = Instant::now() + TIMEOUT;
    let mut app_links = BTreeMap::new();
    let link_dirty = Rc::new(Cell::new(true));
    let mut last_revision = None;
    let mut last_node_id = u32::MAX;
    let mut next_reconcile: Option<Instant> = None;
    let mut graph_ready = app_watch.is_none();
    let mut check_realtime: Option<Instant> = None;
    while !cancel.load(Ordering::Acquire) {
        let now = Instant::now();
        let mut wait = waker.idle_timeout();
        if !*started {
            wait = wait.min(deadline.saturating_duration_since(now));
        }
        if let Some(at) = check_realtime {
            wait = wait.min((at + Duration::from_secs(1)).saturating_duration_since(now));
        }
        if let Some(at) = next_reconcile {
            wait = wait.min(at.saturating_duration_since(now));
        }
        mainloop.iterate(wait)?;
        let now = Instant::now();
        if check_realtime
            .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(1))
        {
            // RTKit grants asynchronously and can silently deny a request.
            // Observe the actual data thread, never mistake a request for a grant.
            check_realtime = None;
            capture_loop.configure(&context, &stream, cancel, false)?;
        }
        if let Some(watch) = &app_watch {
            let revision = watch.state.borrow().revision;
            let id = stream.node_id();
            let dirty = link_dirty.replace(false);
            let due = next_reconcile.is_some_and(|at| now >= at);
            if last_revision != Some(revision) || id != last_node_id || dirty || due {
                last_revision = Some(revision);
                last_node_id = id;
                let apps = watch.state.borrow();
                let (desired, links_ready) = if let Some(identity) = &application {
                    (
                        apps.desired_links(identity, id, &mut link_policy, *started)?,
                        apps.ready(identity, id),
                    )
                } else {
                    apps.desktop_links(id, &mut link_policy, *started)?
                };
                drop(apps);
                next_reconcile = reconcile_links(
                    &core,
                    &desired,
                    &mut app_links,
                    &mut link_policy,
                    &link_dirty,
                    *started,
                )?;
                graph_ready = links_ready
                    && desired.iter().all(|pair| {
                        app_links.get(pair).is_some_and(|link| {
                            link.negotiated.get() && link.failure.borrow().is_none()
                        })
                    });
            }
        }
        let mut state = status.borrow_mut();
        if let Some(error) = state.error.take() {
            bail!("{error}");
        }
        if !*started {
            if let Some(count) = state.ready.filter(|_| graph_ready && watch_synced.get()) {
                ready
                    .send(Ok(StartedCapture {
                        channels: count,
                        microphone: opened_mic.clone(),
                    }))
                    .context("PipeWire startup caller disconnected")?;
                *started = true;
                drop(setup.take());
                if !configured {
                    check_realtime = Some(Instant::now());
                }
            } else {
                ensure!(
                    now < deadline,
                    "PipeWire audio stream or initial application links were not ready within 5 seconds; check the session manager and selected device"
                );
            }
        }
    }
    Ok(())
}

// A raw buffer is needed for pw_buffer.time (not exposed by Buffer in 0.10.1).
// The guard returns it on every path, including conversion/timestamp errors.
struct Buffer<'a> {
    stream: &'a pw::stream::Stream,
    raw: std::ptr::NonNull<pw::sys::pw_buffer>,
}

impl Drop for Buffer<'_> {
    fn drop(&mut self) {
        // SAFETY: exactly one buffer dequeued from this still-live stream;
        // neither the guard nor its buffer is shared or returned twice.
        unsafe { self.stream.queue_raw_buffer(self.raw.as_ptr()) };
    }
}

fn process(stream: &pw::stream::Stream, state: &mut StreamData) -> Result<()> {
    // Bound each dispatch even if the graph keeps filling while we drain it,
    // so cancellation and error handling cannot be starved by capture traffic.
    for _ in 0..64 {
        // SAFETY: called on the stream's process/main-loop thread, with no
        // concurrent dequeuer. The guard below immediately takes ownership.
        let Some(raw) = std::ptr::NonNull::new(unsafe { stream.dequeue_raw_buffer() }) else {
            break;
        };
        let buffer = Buffer { stream, raw };
        // SAFETY: PipeWire owns the live buffer until this guard queues it.
        let raw = unsafe { buffer.raw.as_ref() };
        // SAFETY: buffer is a PipeWire-provided spa_buffer or null; no pointer
        // comes from media bytes. as_ref rejects null before dereferencing.
        let spa_buffer =
            unsafe { raw.buffer.as_ref() }.context("audio.buffer: missing SPA buffer")?;
        ensure!(
            spa_buffer.n_datas == 1,
            "audio.buffer: expected one interleaved data plane"
        );
        // SAFETY: n_datas is one and this allocation belongs to the dequeued
        // buffer; null is checked before accessing it.
        let data =
            unsafe { spa_buffer.datas.as_ref() }.context("audio.buffer: missing data plane")?;
        // SAFETY: chunk is owned by this live data plane; reject a null chunk.
        let chunk = unsafe { data.chunk.as_ref() }.context("audio.buffer: missing chunk")?;
        if chunk.flags & spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32 != 0 {
            state.corrupted_chunks = state.corrupted_chunks.saturating_add(1);
            continue;
        }
        if chunk.size == 0 {
            continue;
        }
        if state.sink_monitor && state.status.borrow().ready.is_none() {
            // Wait briefly for the initial Link registry sync and WirePlumber's
            // new link global before emitting so monitor_delay does not jump
            // backward by a quantum on startup.
            let has_peer = linked_peer(&state.links.borrow(), stream.node_id()).is_some();
            if !state.links_synced.get() || !has_peer {
                let since = *state.awaiting_peer_since.get_or_insert_with(Instant::now);
                if since.elapsed() < Duration::from_millis(150) {
                    continue;
                }
            }
        }
        if chunk.flags & spa::sys::SPA_CHUNK_FLAG_EMPTY as i32 != 0 {
            fill_empty_chunk(
                chunk.size as usize,
                chunk.stride,
                state.channels,
                &state.pick,
                &mut state.samples,
            )?;
        } else {
            ensure!(
                data.maxsize as usize <= MAX_BUFFER_BYTES,
                "audio.buffer: exceeds 16 MiB limit"
            );
            ensure!(!data.data.is_null(), "audio.buffer: samples are not mapped");
            ensure!(
                data.type_ == spa::sys::SPA_DATA_MemPtr || data.type_ == spa::sys::SPA_DATA_MemFd,
                "audio.buffer: unsupported data memory type {}",
                data.type_
            );
            // SAFETY: MAP_BUFFERS supplies a mapping of maxsize bytes, bounded
            // above; we only read it while the buffer is dequeued.
            let bytes = unsafe {
                std::slice::from_raw_parts(data.data.cast::<u8>(), data.maxsize as usize)
            };
            let concealed = convert(
                bytes,
                chunk.offset as usize,
                chunk.size as usize,
                chunk.stride,
                state.channels,
                &state.pick,
                &mut state.samples,
            )?;
            state.concealed_samples = state.concealed_samples.saturating_add(concealed);
        }
        if state.samples.is_empty() {
            continue;
        }
        let timing = match stream.time() {
            Ok(timing) if raw.time > 0 && timing.rate().num > 0 && timing.rate().denom > 0 => {
                state.invalid_clock_since = None;
                timing
            }
            other => {
                state.invalid_clock_buffers = state.invalid_clock_buffers.saturating_add(1);
                if note_invalid_clock(&mut state.invalid_clock_since, Instant::now()) {
                    if let Err(err) = other {
                        return Err(err).context("reading PipeWire audio clock");
                    }
                    bail!(
                        "audio.timestamp: PipeWire supplied an invalid graph clock for over 1 second"
                    );
                }
                continue;
            }
        };
        let rate = timing.rate();
        // pw_buffer.time is this buffer's graph-cycle time, even when several
        // cycles queued before this non-RT callback. Subtract the capture path
        // and resampler delay; do not subtract callback latency a second time.
        // A driving sink's monitor is one cycle old in PipeWire's scheduler;
        // that cycle is not included in pw_time.delay.
        let timestamp = timestamp(
            raw.time,
            state.clock_offset,
            timing.delay(),
            rate.num,
            rate.denom,
            timing.buffered(),
            state.monitor_delay(stream.node_id(), raw.time),
        )?;
        // Never attribute a queued buffer to a newer driver's shared clock.
        // Every delivered buffer advances the timeline, even if its driver is
        // unknown. Never bridge across that uncertainty using an older buffer.
        if state.application_clock.is_some() {
            let driver = state
                .graph_clock()
                .filter(|clock| clock.nsec == raw.time)
                .map(|clock| clock.id);
            if let Some(timeline) = &mut state.application_clock
                && let Some((at, frames)) = timeline.silence(
                    driver,
                    timestamp,
                    (state.samples.len() / state.pick.len()) as u64,
                    state.samples.iter().all(|&sample| sample == 0.0),
                )
            {
                let silence = vec![0.0; frames * state.pick.len()];
                (state.sink.samples)(&silence, at);
                state.bridged_frames = state.bridged_frames.saturating_add(frames as u64);
            }
        }
        (state.sink.samples)(&state.samples, timestamp);
        state.status.borrow_mut().ready = Some(state.pick.len() as u32);
    }
    Ok(())
}

pub(crate) fn capture_context(
    mainloop: &WorkerLoop,
    version: (u32, u32, u32),
) -> Result<pw::context::ContextRc> {
    // Before 1.4 the ordinary client config omits module-rt. Newer PipeWire
    // folds it into client.conf. Only capture needs a realtime data loop;
    // device enumeration must not load another RTKit helper thread.
    let props = (version < (1, 4, 0)).then(|| properties! { "config.name" => "client-rt.conf" });
    Ok(pw::context::ContextRc::new(mainloop.main_loop(), props)?)
}

fn capture_buffers(count: i32) -> Result<Vec<u8>> {
    // Non-RT callbacks need a queue while their worker is descheduled. The
    // converter otherwise fixates to two buffers (one plus the async reserve).
    // Fix the count: a range's default is ignored when intersecting the
    // converter's range. This queues delivery, not timestamps or extra silence.
    let object = spa::pod::Object {
        type_: spa::sys::SPA_TYPE_OBJECT_ParamBuffers,
        id: spa::sys::SPA_PARAM_Buffers,
        properties: vec![spa::pod::Property::new(
            spa::sys::SPA_PARAM_BUFFERS_buffers,
            spa::pod::Value::Int(count),
        )],
    };
    Ok(spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .map_err(|error| anyhow!("serializing PipeWire audio buffers: {error:?}"))?
    .0
    .into_inner())
}

fn realtime_policy(policy: i32) -> bool {
    crate::system::is_realtime_policy(policy)
}

fn server_policies() -> Option<Vec<Option<i32>>> {
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    // The server exclusively flocks <socket>.lock even with socket activation
    // (where SO_PEERCRED on the listener can identify systemd instead).
    let mut socket =
        PathBuf::from(std::env::var_os("PIPEWIRE_REMOTE").unwrap_or_else(|| "pipewire-0".into()));
    if !socket.is_absolute() {
        let dir = std::env::var_os("PIPEWIRE_RUNTIME_DIR")
            .or_else(|| std::env::var_os("XDG_RUNTIME_DIR"))?;
        socket = PathBuf::from(dir).join(socket);
    }
    let mut lock = socket.into_os_string();
    lock.push(".lock");
    let stat = std::fs::metadata(lock).ok()?;
    let key = format!(
        "{:02x}:{:02x}:{}",
        libc::major(stat.dev()),
        libc::minor(stat.dev()),
        stat.ino()
    );
    let pid = std::fs::read_to_string("/proc/locks")
        .ok()?
        .lines()
        .find_map(|line| {
            let mut f = line.split_whitespace().skip(1);
            if f.next()? != "FLOCK" || f.next()? != "ADVISORY" || f.next()? != "WRITE" {
                return None;
            }
            let pid = f.next()?.parse::<u32>().ok()?;
            (f.next()? == key).then_some(pid)
        })?;
    let mut policies = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{pid}/task")).ok()? {
        let Ok(task) = task else { continue };
        let path = task.path();
        let Ok(name) = std::fs::read_to_string(path.join("comm")) else {
            continue;
        };
        if is_data_loop(name.trim_end()) {
            let tid = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.parse::<i32>().ok());
            // Prefer sched_getscheduler (works without CONFIG_SCHED_DEBUG);
            // fall back to /proc/<pid>/task/<tid>/sched if unavailable.
            let policy = tid.and_then(thread_policy).or_else(|| {
                std::fs::read_to_string(path.join("sched"))
                    .ok()
                    .and_then(|s| sched_policy(&s))
            });
            policies.push(policy);
        }
    }
    Some(policies)
}

fn is_data_loop(name: &str) -> bool {
    matches!(name, "pw-data-loop" | "data-loop")
        || name
            .strip_prefix("data-loop.")
            .is_some_and(|n| n.parse::<u32>().is_ok())
}

fn sched_policy(sched: &str) -> Option<i32> {
    sched.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "policy")
            .then(|| value.trim().parse().ok())
            .flatten()
    })
}

pub(crate) fn scheduling_checks() -> [protocol::api::Check; 2] {
    fn check(
        name: &str,
        policies: &[Option<i32>],
        absent: &str,
        retry: &str,
        non_rt_fix: &str,
    ) -> protocol::api::Check {
        use protocol::api::{Check, CheckStatus};
        let rt = policies
            .iter()
            .filter(|p| p.is_some_and(realtime_policy))
            .count();
        let ordinary = policies.iter().flatten().count() - rt;
        let ok = !policies.is_empty() && rt == policies.len();
        let (detail, fix) = if policies.is_empty() {
            (absent.into(), Some(retry.into()))
        } else if ordinary > 0 {
            (
                format!("{rt} of {} data loops run realtime.", policies.len()),
                Some(non_rt_fix.into()),
            )
        } else {
            (
                format!("{rt} of {} data loops confirmed realtime", policies.len()),
                (!ok).then(|| retry.into()),
            )
        };
        Check {
            name: name.into(),
            status: if ok {
                CheckStatus::Ok
            } else {
                CheckStatus::Warning
            },
            detail,
            fix,
        }
    }

    let server = server_policies().unwrap_or_default();
    let capture: Vec<_> = CAPTURE_TIDS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .map(|(_, tid)| tid.and_then(thread_policy))
        .collect();
    [
        check(
            "PipeWire server realtime",
            &server,
            "Could not identify the PipeWire server data loop.",
            "Check that PipeWire is running and its threads are visible to Isocast.",
            "Log in at the computer itself. On a headless or remote machine, an administrator can allow RTKit realtime scheduling for your user.",
        ),
        check(
            "Isocast audio capture realtime",
            &capture,
            "No active audio capture data loop measured.",
            "Start desktop or microphone capture and run doctor again after one second.",
            "Log in locally so RTKit can grant real-time priority. On a headless or remote machine, ask an administrator to allow RTKit for your user or configure rtprio for isocastd to reduce dropouts.",
        ),
    ]
}

// Only audio capture workers register here; screen, enumeration and playback
// threads can have identical names. Unregister before tearing down the stream.
static CAPTURE_TIDS: Mutex<Vec<(thread::ThreadId, Option<i32>)>> = Mutex::new(Vec::new());

pub fn audio_scheduling_warning() -> Option<&'static str> {
    CAPTURE_TIDS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .any(|(_, tid)| {
            tid.and_then(thread_policy)
                .is_some_and(|p| !realtime_policy(p))
        })
        .then_some(NON_RT_WARNING)
}

struct CaptureLoop(thread::ThreadId);

impl Drop for CaptureLoop {
    fn drop(&mut self) {
        CAPTURE_TIDS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|(id, _)| *id != self.0);
    }
}

fn thread_policy(tid: i32) -> Option<i32> {
    // module-rt sets RESET_ON_FORK before asking RTKit: a denied thread
    // commonly reports 0x40000000, not plain zero, for SCHED_OTHER.
    crate::system::thread_policy(tid)
}

fn is_non_realtime(tid: i32) -> bool {
    thread_policy(tid).is_some_and(|p| !realtime_policy(p))
}

impl CaptureLoop {
    fn register() -> Self {
        let id = thread::current().id();
        CAPTURE_TIDS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((id, None));
        Self(id)
    }

    fn configure(
        &self,
        context: &pw::context::Context,
        stream: &pw::stream::Stream,
        cancel: &AtomicBool,
        allow_grace: bool,
    ) -> Result<bool> {
        let Some(tid) = capture_loop_tid(context, stream) else {
            return Ok(false);
        };
        // Try an existing RLIMIT_RTPRIO grant before waiting on RTKit so
        // authorized hosts skip the 1-second grace sleep.
        if is_non_realtime(tid) {
            try_direct_realtime(tid);
        }
        if allow_grace {
            let until = Instant::now() + Duration::from_secs(1);
            while is_non_realtime(tid) && Instant::now() < until && !cancel.load(Ordering::Acquire)
            {
                thread::sleep(POLL);
            }
        }
        if is_non_realtime(tid) {
            try_direct_realtime(tid);
        }
        if is_non_realtime(tid) {
            request_non_rt_buffers(stream)?;
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| {
                isocast_diagnostics::output::deferred("warn", module_path!(), NON_RT_WARNING.into())
            });
        }
        if let Some(entry) = CAPTURE_TIDS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter_mut()
            .find(|(id, _)| *id == self.0)
        {
            entry.1 = Some(tid);
        }
        Ok(true)
    }
}

fn try_direct_realtime(tid: i32) {
    // Only our connected stream's data thread; respects RLIMIT_RTPRIO and
    // requires RLIMIT_RTTIME >= MIN_RTTIME_US to avoid SIGXCPU/SIGKILL.
    let _ = crate::system::try_sched_rr(tid, 20);
}

pub(crate) fn boost_data_loop(context: &pw::context::Context, stream: &pw::stream::Stream) {
    if let Some(tid) = capture_loop_tid(context, stream)
        && is_non_realtime(tid)
    {
        try_direct_realtime(tid);
    }
}

fn request_non_rt_buffers(stream: &pw::stream::Stream) -> Result<()> {
    // Widen only our queue. Asking for a longer graph quantum can push a
    // WHEP monitor block past its mix deadline before capture delivers it.
    let buffers = capture_buffers(NON_RT_BUFFERS)?;
    stream.update_params(&mut [
        Pod::from_bytes(&buffers).context("invalid non-RT buffer request")?
    ])?;
    Ok(())
}

fn capture_loop_tid(context: &pw::context::Context, stream: &pw::stream::Stream) -> Option<i32> {
    unsafe extern "C" fn tid(
        _loop: *mut spa::sys::spa_loop,
        _async: bool,
        _seq: u32,
        _data: *const std::ffi::c_void,
        _size: usize,
        user_data: *mut std::ffi::c_void,
    ) -> i32 {
        // SAFETY: `user_data` is an owned `Arc<AtomicI32>` transferred via
        // `Arc::into_raw` for this single non-blocking invoke.
        unsafe {
            let slot = Arc::from_raw(user_data.cast::<AtomicI32>());
            slot.store(libc::gettid(), Ordering::Release);
        }
        0
    }

    let slot = Arc::new(AtomicI32::new(0));
    let raw_slot = Arc::into_raw(slot.clone())
        .cast_mut()
        .cast::<std::ffi::c_void>();
    // SAFETY: the context owns this live data loop. Non-blocking invoke avoids
    // hanging forever on a wedged data loop; `tid` always returns 0, so a
    // negative return means the callback was neither run nor queued.
    let self_tid = unsafe {
        // PipeWire 1.1 added per-stream loop selection. Keep compatibility
        // with 1.0.5 (one data loop per capture context).
        let loop_ptr = if let Some(get_loop) = pw::sys::stream_data_loop_fn() {
            get_loop(stream.as_raw_ptr())
        } else {
            let data = pw::sys::pw_context_get_data_loop(context.as_raw_ptr());
            if data.is_null() {
                drop(Arc::from_raw(raw_slot.cast::<AtomicI32>()));
                return None;
            }
            pw::sys::pw_data_loop_get_loop(data)
        };
        let Some(loop_) = loop_ptr.as_ref() else {
            drop(Arc::from_raw(raw_slot.cast::<AtomicI32>()));
            return None;
        };
        let rc = pw::spa::spa_interface_call_method!(
            loop_.loop_,
            spa::sys::spa_loop_methods,
            invoke,
            Some(tid),
            0,
            std::ptr::null(),
            0,
            false,
            raw_slot
        );
        if rc < 0 {
            drop(Arc::from_raw(raw_slot.cast::<AtomicI32>()));
            return None;
        }
        libc::gettid()
    };
    let deadline = Instant::now() + Duration::from_millis(200);
    loop {
        let id = slot.load(Ordering::Acquire);
        if id != 0 {
            return (id > 0 && id != self_tid).then_some(id);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn selection(count: u32, channels: Option<&[u32]>) -> Result<Vec<usize>> {
    ensure!(
        (1..=MAX_CHANNELS).contains(&count),
        "microphone.channels: device reports {count} channels; supported range is 1..={MAX_CHANNELS}"
    );
    let chosen = channels.map_or_else(|| (1..=count.min(2)).collect::<Vec<_>>(), <[u32]>::to_vec);
    ensure!(
        !chosen.is_empty()
            && chosen.len() <= 2
            && chosen.iter().all(|channel| (1..=count).contains(channel))
            && (chosen.len() != 2 || chosen[0] != chosen[1]),
        "microphone.channels: select one or two distinct 1-based channels in 1..={count}"
    );
    Ok(chosen
        .into_iter()
        .map(|channel| (channel - 1) as usize)
        .collect())
}

fn fill_empty_chunk(
    size: usize,
    stride: i32,
    channels: u32,
    pick: &[usize],
    output: &mut Vec<f32>,
) -> Result<()> {
    ensure!(
        (1..=MAX_CHANNELS).contains(&channels),
        "audio.buffer: invalid channel count"
    );
    let frame_bytes = channels as usize * std::mem::size_of::<f32>();
    ensure!(
        stride == 0 || stride == frame_bytes as i32,
        "audio.buffer: invalid interleaved stride {stride}"
    );
    ensure!(
        size <= MAX_BUFFER_BYTES && size.is_multiple_of(frame_bytes),
        "audio.buffer: partial frame or oversized chunk"
    );
    ensure!(
        !pick.is_empty() && pick.len() <= 2 && pick.iter().all(|&c| c < channels as usize),
        "audio.buffer: invalid selected channels"
    );
    output.clear();
    output.resize(size / frame_bytes * pick.len(), 0.0);
    Ok(())
}

fn convert(
    bytes: &[u8],
    offset: usize,
    size: usize,
    stride: i32,
    channels: u32,
    pick: &[usize],
    output: &mut Vec<f32>,
) -> Result<u64> {
    ensure!(
        (1..=MAX_CHANNELS).contains(&channels),
        "audio.buffer: invalid channel count"
    );
    let frame_bytes = channels as usize * std::mem::size_of::<f32>();
    ensure!(
        stride == 0 || stride == frame_bytes as i32,
        "audio.buffer: invalid interleaved stride {stride}"
    );
    ensure!(
        size <= MAX_BUFFER_BYTES && size.is_multiple_of(frame_bytes),
        "audio.buffer: partial frame or oversized chunk"
    );
    ensure!(!bytes.is_empty(), "audio.buffer: empty mapped data");
    // SPA chunk offsets are relative to maxsize; a wrapped chunk still must
    // fit contiguously in the mapping after normalizing its starting offset.
    let offset = offset % bytes.len();
    let end = offset
        .checked_add(size)
        .context("audio.buffer: chunk offset overflow")?;
    let bytes = bytes
        .get(offset..end)
        .context("audio.buffer: chunk exceeds mapped data")?;
    ensure!(
        !pick.is_empty() && pick.len() <= 2 && pick.iter().all(|&c| c < channels as usize),
        "audio.buffer: invalid selected channels"
    );
    output.clear();
    output.reserve(size / frame_bytes * pick.len());
    let mut concealed = 0;
    for frame in bytes.chunks_exact(frame_bytes) {
        for &channel in pick {
            let start = channel * 4;
            let value = f32::from_le_bytes([
                frame[start],
                frame[start + 1],
                frame[start + 2],
                frame[start + 3],
            ]);
            if value.is_finite() {
                output.push(value);
            } else {
                output.push(0.0);
                concealed += 1;
            }
        }
    }
    Ok(concealed)
}

fn timestamp(
    graph: u64,
    offset: i64,
    delay: i64,
    num: u32,
    denom: u32,
    buffered: u64,
    monitor: u64,
) -> Result<Time> {
    ensure!(
        denom != 0 && num != 0,
        "audio.timestamp: invalid graph rate"
    );
    // Recompute from each absolute graph timestamp; no rounded packet duration
    // is ever accumulated, and missed graph cycles remain visible as gaps.
    let nanos = i128::from(graph) + i128::from(offset)
        - i128::from(delay) * i128::from(num) * 1_000_000_000 / i128::from(denom)
        - i128::from(buffered) * 1_000_000_000 / i128::from(RATE)
        - i128::from(monitor);
    Ok(Time::from_nanos(
        i64::try_from(nanos).context("audio.timestamp: overflow")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_buffer_pod_requests_a_fixed_queue() {
        let bytes = capture_buffers(NORMAL_BUFFERS).unwrap();
        let (remaining, value) =
            spa::pod::deserialize::PodDeserializer::deserialize_any_from(&bytes).unwrap();
        assert!(remaining.is_empty());
        let spa::pod::Value::Object(object) = value else {
            panic!("capture buffers must be an object");
        };
        assert_eq!(object.type_, spa::sys::SPA_TYPE_OBJECT_ParamBuffers);
        assert_eq!(object.id, spa::sys::SPA_PARAM_Buffers);
        assert_eq!(object.properties.len(), 1);
        assert_eq!(
            object.properties[0].key,
            spa::sys::SPA_PARAM_BUFFERS_buffers
        );
        assert_eq!(object.properties[0].value, spa::pod::Value::Int(16));
    }

    #[test]
    fn realtime_policies_exclude_ordinary_scheduling() {
        assert!(!realtime_policy(libc::SCHED_OTHER));
        assert!(!realtime_policy(libc::SCHED_BATCH));
        assert!(!realtime_policy(libc::SCHED_IDLE));
        for policy in [libc::SCHED_FIFO, libc::SCHED_RR] {
            assert!(realtime_policy(policy));
            assert!(realtime_policy(policy | libc::SCHED_RESET_ON_FORK));
        }
    }

    #[test]
    fn reads_data_loop_policy_not_main_thread_or_priority() {
        assert!(!is_data_loop("pipewire"));
        assert!(!is_data_loop("pipewire-audio"));
        for name in ["pw-data-loop", "data-loop", "data-loop.12"] {
            assert!(is_data_loop(name));
        }
        for (text, expected) in [
            (
                "pw-data-loop (896, #threads: 3)\npolicy   : 0\nprio : 120",
                Some(false),
            ),
            (
                "data-loop.1 (900, #threads: 3)\npolicy   : 2\nprio : 79",
                Some(true),
            ),
            ("policy : unknown\nprio : 1", None),
        ] {
            assert_eq!(sched_policy(text).map(realtime_policy), expected);
        }
    }

    // Run with ISOCAST_EXPECT_RT=1 for an authorized RTKit/direct-RT session,
    // or =0 to require the denied path. No implicit skip of a failed grant.
    #[test]
    #[ignore = "needs a running PipeWire session with a default sink"]
    fn capture_queue_and_data_loop_scheduling() {
        let worker = WorkerLoop::new().unwrap();
        let context = capture_context(&worker, pw::sys::require_supported().unwrap()).unwrap();
        let core = context.connect_rc(None).unwrap();
        let stream = worker.stream(
            pw::stream::StreamBox::new(
                &core,
                "isocast capture queue test",
                properties! {
                    "media.type" => "Audio",
                    "media.category" => "Capture",
                    "stream.capture.sink" => "true",
                    "node.name" => "isocast.capture-test",
                },
            )
            .unwrap(),
        );
        let buffers = Rc::new(Cell::new(0));
        let added = buffers.clone();
        let processed = Rc::new(Cell::new(0));
        let seen = processed.clone();
        let owner = thread::current().id();
        let _listener = stream
            .add_local_listener_with_user_data(())
            .add_buffer(move |_, _, _| added.set(added.get() + 1))
            .process(move |stream, _| {
                assert_eq!(thread::current().id(), owner);
                while let Some(_buffer) = stream.dequeue_buffer() {
                    seen.set(seen.get() + 1);
                }
            })
            .register()
            .unwrap();
        let mut format = AudioInfoRaw::new();
        format.set_format(AudioFormat::F32LE);
        format.set_rate(RATE);
        format.set_channels(2);
        let format = spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &spa::pod::Value::Object(spa::pod::Object {
                type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
                id: spa::param::ParamType::EnumFormat.as_raw(),
                properties: format.into(),
            }),
        )
        .unwrap()
        .0
        .into_inner();
        let buffer_bytes = capture_buffers(NORMAL_BUFFERS).unwrap();
        stream
            .connect(
                spa::utils::Direction::Input,
                None,
                pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
                &mut [
                    Pod::from_bytes(&format).unwrap(),
                    Pod::from_bytes(&buffer_bytes).unwrap(),
                ],
            )
            .unwrap();
        let capture_loop = CaptureLoop::register();
        assert!(
            capture_loop
                .configure(&context, &stream, &AtomicBool::new(false), true)
                .unwrap()
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            iterate(&worker).unwrap();
        }
        let realtime = capture_loop_tid(&context, &stream)
            .and_then(thread_policy)
            .is_some_and(realtime_policy);
        assert_eq!(
            buffers.get(),
            if realtime {
                NORMAL_BUFFERS
            } else {
                NON_RT_BUFFERS
            }
        );
        assert!(processed.get() > 10, "capture did not process audio");
        eprintln!(
            "capture buffers: {}, data loop realtime: {realtime}",
            buffers.get()
        );
        if let Ok(expected) = std::env::var("ISOCAST_EXPECT_RT") {
            assert!(matches!(expected.as_str(), "0" | "1"));
            assert_eq!(realtime, expected == "1");
        }
    }

    fn app_node(id: Option<&str>, name: &str, binary: Option<&str>, pid: u32) -> AppNode {
        AppNode {
            props: AppProperties {
                id: id.map(str::to_owned),
                name: Some(name.to_owned()),
                binary: binary.map(str::to_owned),
                pid: Some(pid.to_string()),
                instance: None,
            },
            informed: true,
            playing: true,
            output_count: 1,
            ..AppNode::default()
        }
    }

    fn audio_port(node: u32, input: bool, channel: &str) -> AudioPort {
        AudioPort {
            node,
            input,
            channel: channel.into(),
            monitor: false,
        }
    }

    #[test]
    fn desktop_taps_only_external_routes_to_a_supported_default() {
        let mut apps = Applications::default();
        let mut policy = AppLinkPolicy::default();
        apps.sinks.extend([(10, "A".into()), (20, "B".into())]);
        apps.ports.extend([
            (11, audio_port(10, true, "MONO")),
            (21, audio_port(20, true, "FL")),
            (91, audio_port(90, true, "FL")),
            (92, audio_port(90, true, "FR")),
        ]);
        for (node, pid, target, port) in [
            (30, 0, 10, 11),
            (40, std::process::id(), 10, 11),
            (50, 0, 20, 21),
        ] {
            apps.nodes.insert(node, app_node(None, "Player", None, pid));
            apps.routes.insert(
                node,
                AppLink {
                    output_node: node,
                    output_port: node + 1,
                    input_node: target,
                    input_port: port,
                },
            );
        }
        let active = |apps: &Applications, policy: &mut AppLinkPolicy| {
            apps.desktop_links(90, policy, true).unwrap().0
        };
        assert!(active(&apps, &mut policy).is_empty());
        apps.default_sink = Some("A".into());
        let stereo = active(&apps, &mut policy);
        assert_eq!(
            stereo
                .iter()
                .map(|p| (p.output_port, p.input_port))
                .collect::<Vec<_>>(),
            [(31, 91), (31, 92)]
        );
        apps.ports.insert(12, audio_port(10, true, "FC")); // No playback route on this channel.
        assert!(
            apps.desktop_links(90, &mut policy, false)
                .unwrap_err()
                .to_string()
                .contains("mono or FL/FR stereo")
        );
        assert!(active(&apps, &mut policy).is_empty());
        apps.ports.remove(&12);
        assert_eq!(active(&apps, &mut policy), stereo);

        // Delayed sink input port and uninformed routed node hold back ready.
        apps.sink_inputs.insert(10, Some(2));
        assert_eq!(
            apps.desktop_links(90, &mut policy, false).unwrap(),
            (BTreeSet::new(), false)
        );
        apps.sink_inputs.insert(10, Some(1));
        apps.nodes.get_mut(&30).unwrap().informed = false;
        assert_eq!(
            apps.desktop_links(90, &mut policy, false).unwrap(),
            (BTreeSet::new(), false)
        );
        apps.nodes.get_mut(&30).unwrap().informed = true;
        assert!(apps.desktop_links(90, &mut policy, false).unwrap().1);

        // Instance tag excludes our own monitor even with a foreign PID, and
        // an upstream filter carrying our monitor is excluded too.
        let mut tagged = app_node(None, "Monitor", None, 999_999);
        tagged.props.instance = Some(instance_id().to_owned());
        apps.nodes.insert(60, tagged);
        let mut filter = app_node(None, "Filter", None, 777_777);
        filter.non_stream = true;
        apps.nodes.insert(61, filter);
        apps.routes.insert(
            60,
            AppLink {
                output_node: 60,
                output_port: 601,
                input_node: 61,
                input_port: 610,
            },
        );
        apps.routes.insert(
            61,
            AppLink {
                output_node: 61,
                output_port: 611,
                input_node: 10,
                input_port: 11,
            },
        );
        assert_eq!(active(&apps, &mut policy), stereo);
        // Non-stream producer without our monitor upstream IS tapped, yet not listed as an app.
        apps.routes.remove(&60);
        assert!(apps.list().iter().all(|a| a.name != "Filter"));
        assert!(
            active(&apps, &mut policy)
                .iter()
                .any(|l| l.output_node == 61)
        );
        apps.routes.remove(&61);

        // Pro Audio 2-channel AUX0/AUX1 maps to FL/FR.
        apps.ports.insert(11, audio_port(10, true, "AUX0"));
        apps.ports.insert(13, audio_port(10, true, "AUX1"));
        apps.sink_inputs.insert(10, Some(2));
        apps.routes.insert(
            31,
            AppLink {
                output_node: 30,
                output_port: 32,
                input_node: 10,
                input_port: 13,
            },
        );
        let (aux, ready) = apps.desktop_links(90, &mut policy, false).unwrap();
        assert!(ready);
        assert_eq!(
            aux.iter()
                .map(|p| (p.output_port, p.input_port))
                .collect::<Vec<_>>(),
            [(31, 91), (32, 92)]
        );
    }

    #[test]
    fn link_skip_recovers_on_resume_and_backoff_and_clocks_stay_steady() {
        let now = Instant::now();
        let mut policy = AppLinkPolicy::default();
        let mut nodes = BTreeMap::new();
        let mut paused = app_node(Some("A"), "Player", None, 100);
        paused.playing = false;
        nodes.insert(20, paused);
        policy.track_nodes_at(&nodes, now);
        policy.failed(20, true, now, "timeout").unwrap();
        policy.failed(20, true, now + TIMEOUT, "timeout").unwrap();
        assert!(policy.skipped.contains(&20));
        // Transition false -> true clears a link-failure skip.
        nodes.get_mut(&20).unwrap().playing = true;
        policy.track_nodes_at(&nodes, now + TIMEOUT + Duration::from_secs(1));
        assert!(!policy.skipped.contains(&20));
        // Backoff also clears a link-failure skip without a state transition.
        let t2 = now + Duration::from_secs(10);
        policy.failed(20, true, t2, "timeout").unwrap();
        policy.failed(20, true, t2 + TIMEOUT, "timeout").unwrap();
        assert!(policy.skipped.contains(&20));
        policy.track_nodes_at(&nodes, t2 + TIMEOUT + LINK_SKIP_BACKOFF);
        assert!(!policy.skipped.contains(&20));

        // Torn graph-clock read retains the last valid delay for the same peer.
        let clock = GraphClock {
            id: 7,
            nsec: 1_000_000_000,
            duration: 1024,
            num: 1,
            denom: 48_000,
        };
        let mut last = None;
        let expected = resolve_monitor_delay(Some(7), Some(clock), 1_000_000_000, &mut last);
        assert!(expected > 20_000_000);
        assert_eq!(
            resolve_monitor_delay(Some(7), None, 1_000_000_000, &mut last),
            expected
        );
        assert_eq!(
            resolve_monitor_delay(Some(8), None, 1_000_000_000, &mut last),
            0
        );

        // Transient invalid clocks are tolerated for < 1 s.
        let mut since = None;
        assert!(!note_invalid_clock(&mut since, now));
        assert!(!note_invalid_clock(
            &mut since,
            now + Duration::from_millis(999)
        ));
        assert!(note_invalid_clock(&mut since, now + INVALID_CLOCK_LIMIT));

        // SPA_CHUNK_FLAG_EMPTY fills silence without reading mapped bytes.
        let mut out = vec![1.0f32; 3];
        fill_empty_chunk(4 * 2 * 4, 8, 2, &[0, 1], &mut out).unwrap();
        assert_eq!(out, vec![0.0; 8]);
        assert!(fill_empty_chunk(5, 8, 2, &[0, 1], &mut out).is_err());

        let err = validate_desktop_exclude(&["firefox".into()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("system_audio.exclude"), "{err}");
    }

    #[test]
    fn application_identity_prefers_real_id_then_binary_then_name_not_pid() {
        let node = app_node(Some("org.example.Player"), "Player", Some("player"), 123);
        let app = node.props.application(None, true).unwrap();
        assert_eq!(app.id, "pipewire:application:org.example.Player");
        assert_eq!(app.bundle_id.as_deref(), Some("org.example.Player"));
        assert_eq!(app.binary.as_deref(), Some("player"));
        assert_eq!(app.pid, 123);
        let node = app_node(None, "Player", Some("player"), 987);
        let app = node.props.application(None, false).unwrap();
        assert_eq!(app.id, "pipewire:binary:player");
        assert_eq!(app.bundle_id, None);
        assert!(!app.playing);
        let node = app_node(None, "Player", None, 999);
        assert_eq!(
            node.props.application(None, false).unwrap().id,
            "pipewire:name:Player"
        );
        assert!(AppProperties::default().application(None, false).is_none());
    }

    #[test]
    fn application_client_info_fallback_waits_for_complete_identity() {
        let mut apps = Applications::default();
        let mut node = app_node(None, "Stream title", None, 0);
        node.props.pid = None;
        node.client = Some(40);
        apps.nodes.insert(20, node);
        apps.clients.insert(40, AppClient::default());
        assert!(apps.list().is_empty());
        apps.clients.insert(
            40,
            AppClient {
                props: AppProperties {
                    id: Some("org.example.Player".into()),
                    binary: Some("player".into()),
                    pid: Some("4321".into()),
                    ..AppProperties::default()
                },
                informed: true,
            },
        );
        let list = apps.list();
        assert_eq!(list[0].id, "pipewire:application:org.example.Player");
        assert_eq!(list[0].name, "Stream title");
        assert_eq!(list[0].pid, 4321);
        assert_eq!(list[0].binary.as_deref(), Some("player"));
    }

    #[test]
    fn selectors_are_exact_for_canonical_ids_and_aliases_must_be_unambiguous() {
        let mut apps = Applications::default();
        apps.nodes
            .insert(1, app_node(Some("A"), "Player", Some("player"), 10));
        apps.nodes
            .insert(2, app_node(Some("A"), "Player tab", Some("player"), 20));
        assert_eq!(apps.list().len(), 1);
        assert_eq!(apps.resolve("PLAYER").unwrap(), "pipewire:application:A");
        assert!(apps.resolve("pipewire:application:a").is_err());
        apps.nodes
            .insert(3, app_node(Some("B"), "Player", Some("player"), 30));
        assert!(
            apps.resolve("Player")
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        assert!(apps.resolve("player").is_err());
        assert_eq!(
            apps.resolve("pipewire:application:A").unwrap(),
            "pipewire:application:A"
        );
        assert!(apps.resolve("missing").is_err());
        assert!(validate_application("").is_err());
        assert!(validate_application("player\0other").is_err());
    }

    #[test]
    fn desired_links_follow_all_streams_and_restarts_without_other_apps() {
        let mut apps = Applications::default();
        let mut policy = AppLinkPolicy::default();
        apps.nodes
            .insert(10, app_node(Some("A"), "Player", Some("player"), 100));
        apps.nodes
            .insert(20, app_node(Some("A"), "Player", Some("player"), 200));
        apps.nodes
            .insert(30, app_node(Some("B"), "Player", Some("player"), 300));
        apps.nodes.get_mut(&10).unwrap().output_count = 2;
        for (id, node, input, channel) in [
            (11, 10, false, "FL"),
            (12, 10, false, "FR"),
            (21, 20, false, "MONO"),
            (31, 30, false, "MONO"),
            (91, 90, true, "FR"),
            (92, 90, true, "FL"),
        ] {
            apps.ports.insert(id, audio_port(node, input, channel));
        }
        let links = apps
            .desired_links("pipewire:application:A", 90, &mut policy, false)
            .unwrap();
        let pairs: BTreeSet<_> = links
            .iter()
            .map(|l| (l.output_port, l.input_port))
            .collect();
        assert_eq!(
            pairs,
            BTreeSet::from([(11, 92), (12, 91), (21, 91), (21, 92)])
        );
        // Pausing and losing every stream is not a source failure. The resolved
        // identity is retained outside this changing graph, never a PID/node ID.
        apps.nodes.get_mut(&10).unwrap().playing = false;
        assert_eq!(
            apps.desired_links("pipewire:application:A", 90, &mut policy, true)
                .unwrap(),
            links
        );
        apps.nodes.clear();
        assert!(
            apps.desired_links("pipewire:application:A", 90, &mut policy, true)
                .unwrap()
                .is_empty()
        );
        apps.nodes.insert(
            50,
            app_node(Some("A"), "Renamed player", Some("new-binary"), 999),
        );
        apps.ports.insert(51, audio_port(50, false, "MONO"));
        let links = apps
            .desired_links("pipewire:application:A", 90, &mut policy, true)
            .unwrap();
        assert_eq!(links.len(), 2);
        assert!(
            links
                .iter()
                .all(|link| link.output_node == 50 && link.output_port == 51)
        );
        assert!(
            apps.desired_links("pipewire:application:A", u32::MAX, &mut policy, true)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn desired_links_skip_monitor_ports_and_map_unlabeled_stereo() {
        let mut apps = Applications::default();
        let mut policy = AppLinkPolicy::default();
        apps.nodes
            .insert(10, app_node(None, "Player", Some("player"), 100));
        apps.nodes.get_mut(&10).unwrap().output_count = 3;
        apps.ports.insert(11, audio_port(10, false, ""));
        apps.ports.insert(12, audio_port(10, false, ""));
        apps.ports.insert(
            13,
            AudioPort {
                monitor: true,
                ..audio_port(10, false, "MONO")
            },
        );
        apps.ports.insert(91, audio_port(90, true, "FL"));
        apps.ports.insert(92, audio_port(90, true, "FR"));
        let links = apps
            .desired_links("pipewire:binary:player", 90, &mut policy, false)
            .unwrap();
        let pairs: BTreeSet<_> = links
            .iter()
            .map(|l| (l.output_port, l.input_port))
            .collect();
        assert_eq!(pairs, BTreeSet::from([(11, 91), (12, 92)]));
        // Removing a port cannot retain links to that stale global ID.
        apps.ports.remove(&12);
        let links = apps
            .desired_links("pipewire:binary:player", 90, &mut policy, true)
            .unwrap();
        assert!(links.is_empty());
    }

    #[test]
    fn capture_handle_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<Capture>();
    }

    #[test]
    fn app_metadata_updates_preserve_absent_fields_and_clear_empty_values() {
        let mut props = AppProperties::default();
        props
            .update(properties! { "application.id" => "A", "application.name" => "Player" }.dict());
        props.update(properties! { "application.name" => "New title" }.dict());
        assert_eq!(
            props.application(None, true).unwrap().id,
            "pipewire:application:A"
        );
        assert_eq!(props.name.as_deref(), Some("New title"));
        props.update(properties! { "application.id" => "" }.dict());
        assert_eq!(
            props.application(None, true).unwrap().id,
            "pipewire:name:New title"
        );
    }

    #[test]
    fn application_streams_reject_surround_and_unmappable_stereo() {
        let mut apps = Applications::default();
        let mut policy = AppLinkPolicy::default();
        apps.nodes
            .insert(10, app_node(Some("A"), "Player", None, 100));
        apps.nodes.get_mut(&10).unwrap().output_count = 3;
        apps.ports.insert(91, audio_port(90, true, "FL"));
        apps.ports.insert(92, audio_port(90, true, "FR"));
        for (id, channel) in [(11, "FL"), (12, "FR"), (13, "FC")] {
            apps.ports.insert(id, audio_port(10, false, channel));
        }
        assert!(
            apps.desired_links("pipewire:application:A", 90, &mut policy, false)
                .unwrap_err()
                .to_string()
                .contains("mono/stereo")
        );
        apps.ports.remove(&13);
        apps.nodes.get_mut(&10).unwrap().output_count = 2;
        apps.ports.get_mut(&12).unwrap().channel = "FC".into();
        assert!(
            apps.desired_links("pipewire:application:A", 90, &mut policy, false)
                .unwrap_err()
                .to_string()
                .contains("cannot be mapped")
        );
    }

    #[test]
    fn incomplete_output_set_never_links_first_stereo_port_as_mono() {
        let mut apps = Applications::default();
        let mut policy = AppLinkPolicy::default();
        let mut node = app_node(Some("A"), "Player", None, 100);
        node.output_count = 3;
        apps.nodes.insert(10, node);
        apps.ports.insert(91, audio_port(90, true, "FL"));
        apps.ports.insert(92, audio_port(90, true, "FR"));
        apps.ports.insert(11, audio_port(10, false, "FL"));
        assert!(
            apps.desired_links("pipewire:application:A", 90, &mut policy, false)
                .unwrap()
                .is_empty()
        );
        apps.ports.insert(12, audio_port(10, false, "FR"));
        // Count all output globals before excluding monitor ports.
        assert!(
            apps.desired_links("pipewire:application:A", 90, &mut policy, false)
                .unwrap()
                .is_empty()
        );
        apps.ports.insert(
            13,
            AudioPort {
                monitor: true,
                ..audio_port(10, false, "MONO")
            },
        );
        let links = apps
            .desired_links("pipewire:application:A", 90, &mut policy, false)
            .unwrap();
        assert_eq!(
            links
                .iter()
                .map(|l| (l.output_port, l.input_port))
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([(11, 91), (12, 92)])
        );
    }

    #[test]
    fn later_invalid_stream_is_skipped_without_removing_good_stream_links() {
        for channels in [vec!["FL", "FR", "FC"], vec!["FL", "FC"]] {
            let mut apps = Applications::default();
            let mut policy = AppLinkPolicy::default();
            apps.nodes
                .insert(10, app_node(Some("A"), "Player", None, 100));
            apps.ports.insert(11, audio_port(10, false, "MONO"));
            apps.ports.insert(91, audio_port(90, true, "FL"));
            apps.ports.insert(92, audio_port(90, true, "FR"));
            let good = apps
                .desired_links("pipewire:application:A", 90, &mut policy, false)
                .unwrap();
            let mut bad = app_node(Some("A"), "Player", None, 200);
            bad.output_count = channels.len() as u32;
            apps.nodes.insert(20, bad);
            for (index, channel) in channels.iter().enumerate() {
                apps.ports
                    .insert(21 + index as u32, audio_port(20, false, channel));
            }
            assert!(
                apps.desired_links("pipewire:application:A", 90, &mut policy, false)
                    .is_err()
            );
            assert_eq!(
                apps.desired_links("pipewire:application:A", 90, &mut policy, true)
                    .unwrap(),
                good
            );
            assert_eq!(policy.skipped, BTreeSet::from([20]));
            assert_eq!(
                apps.desired_links("pipewire:application:A", 90, &mut policy, true)
                    .unwrap(),
                good
            );
            apps.nodes.remove(&20);
            apps.ports.retain(|_, port| port.node != 20);
            apps.desired_links("pipewire:application:A", 90, &mut policy, true)
                .unwrap();
            assert!(policy.skipped.is_empty());
            // A fresh stream using the old global ID is eligible again.
            apps.nodes
                .insert(20, app_node(Some("A"), "Player", None, 200));
            apps.ports.insert(21, audio_port(20, false, "MONO"));
            assert_eq!(
                apps.desired_links("pipewire:application:A", 90, &mut policy, true)
                    .unwrap()
                    .len(),
                4
            );
        }
    }

    #[test]
    fn persistent_link_refusal_fails_startup_but_skips_only_later_stream() {
        let now = Instant::now();
        let mut policy = AppLinkPolicy::default();
        policy.generations.insert(20, 0);
        policy.failed(20, false, now, "permission denied").unwrap();
        policy
            .failed(20, false, now + TIMEOUT - POLL, "permission denied")
            .unwrap();
        assert!(policy.skipped.is_empty());
        assert!(
            policy
                .failed(20, false, now + TIMEOUT, "permission denied")
                .is_err()
        );
        assert!(policy.skipped.is_empty());
        policy
            .failed(20, true, now + TIMEOUT, "permission denied")
            .unwrap();
        assert_eq!(policy.skipped, BTreeSet::from([20]));
        assert!(policy.failures.is_empty());
        let mut apps = Applications::default();
        apps.nodes
            .insert(10, app_node(Some("A"), "Player", None, 100));
        apps.nodes
            .insert(20, app_node(Some("A"), "Player", None, 200));
        apps.ports.insert(11, audio_port(10, false, "MONO"));
        apps.ports.insert(21, audio_port(20, false, "MONO"));
        apps.ports.insert(91, audio_port(90, true, "FL"));
        apps.ports.insert(92, audio_port(90, true, "FR"));
        let links = apps
            .desired_links("pipewire:application:A", 90, &mut policy, true)
            .unwrap();
        assert_eq!(links.len(), 2);
        assert!(links.iter().all(|link| link.output_node == 10));
        policy.failed(10, true, now, "temporary removal").unwrap();
        apps.nodes.clear();
        apps.desired_links("pipewire:application:A", 90, &mut policy, true)
            .unwrap();
        assert!(policy.failures.is_empty());
        assert!(policy.skipped.is_empty());
    }

    #[test]
    fn reused_node_id_clears_old_skip_and_failure_without_an_intermediate_poll() {
        for skip in [false, true] {
            let mut apps = Applications::default();
            let mut policy = AppLinkPolicy::default();
            let mut node = app_node(Some("A"), "Player", None, 100);
            node.generation = 1;
            apps.nodes.insert(20, node);
            apps.ports.insert(21, audio_port(20, false, "MONO"));
            apps.ports.insert(91, audio_port(90, true, "FL"));
            apps.ports.insert(92, audio_port(90, true, "FR"));
            let good = apps
                .desired_links("pipewire:application:A", 90, &mut policy, true)
                .unwrap();
            assert_eq!(good.len(), 2);
            if skip {
                policy.reject(20, true, "refused".into()).unwrap();
            } else {
                policy.failed(20, true, Instant::now(), "refused").unwrap();
            }

            // Simulate global_remove and global(new incarnation) in one iterate:
            // desired_links never observes a snapshot with node 20 missing.
            apps.nodes.remove(&20);
            let mut replacement = app_node(Some("A"), "Player", None, 200);
            replacement.generation = 2;
            apps.nodes.insert(20, replacement);
            assert_eq!(
                apps.desired_links("pipewire:application:A", 90, &mut policy, true)
                    .unwrap(),
                good
            );
            assert!(policy.skipped.is_empty());
            assert!(policy.failures.is_empty());
            assert_eq!(policy.generations, BTreeMap::from([(20, 2)]));
            apps.nodes.clear();
            apps.desired_links("pipewire:application:A", 90, &mut policy, true)
                .unwrap();
            assert!(policy.generations.is_empty());
        }
    }

    #[test]
    fn missing_application_lists_at_most_ten_valid_ids_and_excludes_own_process() {
        let mut apps = Applications::default();
        for index in 0..12 {
            apps.nodes.insert(
                index,
                app_node(Some(&format!("App{index:02}")), "Player", None, 100),
            );
        }
        apps.nodes.insert(
            20,
            app_node(Some("Own"), "Isocast", None, std::process::id()),
        );
        assert!(
            apps.list()
                .iter()
                .all(|app| app.id != "pipewire:application:Own")
        );
        let message = apps.resolve("missing").unwrap_err().to_string();
        assert!(message.contains("pipewire:application:App00"));
        assert!(message.contains("pipewire:application:App09"));
        assert!(!message.contains("pipewire:application:App10"));
        assert_eq!(message.matches("pipewire:application:").count(), 10);
    }

    #[test]
    fn application_clock_bridges_only_silent_driver_handover() {
        let clock = GraphClock {
            id: 10,
            nsec: 1,
            duration: 1024,
            num: 1,
            denom: RATE,
        };
        let start = Time::from_nanos(1_000_000_000);
        let end = start.add_ticks(1024, RATE);
        for (driver, before_silent, after_silent, gap, fill) in [
            (20, true, false, 696, true),
            (20, false, true, 328, true),
            (10, true, true, 696, false),
            (20, false, false, 696, false),
            (20, true, true, 1720, false),
            (20, true, true, -1024, false),
            (20, true, true, 0, false),
        ] {
            let mut timeline = ApplicationClock::default();
            assert_eq!(
                timeline.silence(Some(clock.id), start, 1024, before_silent),
                None
            );
            let at = Time::from_nanos(end.as_nanos() + gap * 1_000_000_000 / i64::from(RATE));
            assert_eq!(
                timeline.silence(Some(driver), at, 1024, after_silent),
                fill.then_some((end, gap as usize))
            );
        }
    }

    #[test]
    fn application_clock_records_buffers_with_unknown_driver() {
        let mut timeline = ApplicationClock::default();
        let start = Time::from_nanos(1_000_000_000);
        assert_eq!(timeline.silence(Some(10), start, 1024, true), None);
        let next = start.add_ticks(1024, RATE);
        assert_eq!(timeline.silence(None, next, 1024, true), None);
        assert_eq!(
            timeline.previous,
            Some((None, next.add_ticks(1024, RATE), true))
        );
        assert_eq!(
            timeline.silence(Some(20), next.add_ticks(1200, RATE), 1024, false),
            None
        );
        let end = next.add_ticks(2224, RATE);
        assert_eq!(
            timeline.silence(Some(30), end.add_ticks(128, RATE), 1024, true),
            Some((end, 128))
        );
    }

    #[test]
    fn application_proxy_removal_is_not_a_core_disconnect() {
        // Historical watcher Node/Client and Link IDs, including dropped proxies.
        let owned = BTreeSet::from([38, 40, 41]);
        assert!(!fatal_capture_error(
            true,
            pw::core::PW_ID_CORE,
            -libc::ENOENT,
            &owned
        ));
        assert!(!fatal_capture_error(true, 38, -libc::ENOENT, &owned));
        assert!(!fatal_capture_error(true, 39, -libc::ENOENT, &owned));
        assert!(!fatal_capture_error(true, 38, -libc::EIO, &owned));
        assert!(!fatal_capture_error(true, 40, -libc::EACCES, &owned));
        assert!(!fatal_capture_error(true, 41, -libc::EIO, &owned));
        assert!(fatal_capture_error(true, 39, -libc::EACCES, &owned));
        assert!(fatal_capture_error(true, 39, -libc::EIO, &owned));
        assert!(fatal_capture_error(
            true,
            pw::core::PW_ID_CORE,
            -libc::EPIPE,
            &owned
        ));
        assert!(fatal_capture_error(
            true,
            pw::core::PW_ID_CORE,
            -libc::EPROTO,
            &owned
        ));
        assert!(fatal_capture_error(
            false,
            pw::core::PW_ID_CORE,
            -libc::ENOENT,
            &owned
        ));
        assert!(fatal_capture_error(false, 38, -libc::ENOENT, &owned));
        assert!(fatal_capture_error(false, 38, -libc::EIO, &owned));
    }

    #[test]
    fn channels_are_one_based_distinct_and_preserve_mono() {
        assert_eq!(selection(1, None).unwrap(), [0]);
        assert_eq!(selection(8, None).unwrap(), [0, 1]);
        assert_eq!(selection(8, Some(&[8, 2])).unwrap(), [7, 1]);
        for channels in [&[][..], &[0], &[9], &[1, 1], &[1, 2, 3]] {
            assert!(selection(8, Some(channels)).is_err());
        }
        assert!(selection(0, None).is_err());
        assert!(selection(65, None).is_err());
    }

    #[test]
    fn conversion_honors_chunk_offset_and_channel_order() {
        let mut bytes = vec![0xff; 3]; // deliberately unaligned
        for sample in [1.0_f32, 2.0, 3.0, 4.0, 5.0, 6.0] {
            bytes.extend(sample.to_le_bytes());
        }
        let mut output = Vec::new();
        convert(&bytes, 3, 24, 12, 3, &[2, 0], &mut output).unwrap();
        assert_eq!(output, [3.0, 1.0, 6.0, 4.0]);
        convert(&bytes, 3, 24, 0, 3, &[1], &mut output).unwrap();
        assert_eq!(output, [2.0, 5.0]);
    }

    #[test]
    fn malformed_chunks_are_rejected_without_indexing_out_of_bounds() {
        let bytes = [0; 16];
        let mut output = Vec::new();
        for (offset, size, stride) in [
            (8, 16, 8),
            (0, 15, 8),
            (0, 16, -8),
            (0, 16, 4),
            (usize::MAX, 8, 8),
        ] {
            assert!(convert(&bytes, offset, size, stride, 2, &[0], &mut output).is_err());
        }
        assert!(convert(&bytes, 0, 16, 8, 2, &[2], &mut output).is_err());
        assert!(convert(&[], 0, 4, 4, 1, &[0], &mut output).is_err());
    }

    #[test]
    fn conversion_conceals_non_finite_samples_and_normalizes_offset() {
        let bytes: Vec<_> = [0.25_f32, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.5]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let mut output = Vec::new();
        assert_eq!(
            convert(
                &bytes,
                bytes.len() * 3,
                bytes.len(),
                4,
                1,
                &[0],
                &mut output
            )
            .unwrap(),
            3
        );
        assert_eq!(output, [0.25, 0.0, 0.0, 0.0, -0.5]);
        assert_eq!(
            convert(&bytes, bytes.len() + 16, 4, 4, 1, &[0], &mut output).unwrap(),
            0
        );
        assert_eq!(output, [-0.5]);
        assert_eq!(convert(&bytes, 0, 8, 8, 2, &[0], &mut output).unwrap(), 0);
        assert_eq!(output, [0.25]);
        assert_eq!(
            convert(&bytes, 0, 8, 8, 2, &[0, 1], &mut output).unwrap(),
            1
        );
        assert_eq!(output, [0.25, 0.0]);
    }

    #[test]
    fn timestamp_maps_engine_origin_and_does_not_accumulate_rounding() {
        let graph = 9_000_000_000_000;
        let offset = -8_999_000_000_000;
        assert_eq!(
            timestamp(graph, offset, 480, 1, RATE, 48, 0)
                .unwrap()
                .as_nanos(),
            989_000_000
        );
        let first = timestamp(graph, offset, 0, 1, RATE, 0, 0).unwrap();
        let hour = timestamp(graph + 3_600_000_000_000, offset, 0, 1, RATE, 0, 0).unwrap();
        assert_eq!(hour.ticks_since(first, RATE), 3_600 * i64::from(RATE));
        assert!(timestamp(graph, offset, 0, 1, 0, 0, 0).is_err());
    }

    #[test]
    fn linked_peer_requires_one_distinct_output_node() {
        let mut links = BTreeMap::new();
        assert_eq!(linked_peer(&links, 10), None);
        links.insert(1, (20, 30));
        assert_eq!(linked_peer(&links, 10), None);
        links.insert(2, (10, 40));
        assert_eq!(linked_peer(&links, 10), Some(40));
        links.insert(3, (10, 40));
        assert_eq!(linked_peer(&links, 10), Some(40));
        links.insert(4, (10, 50));
        assert_eq!(linked_peer(&links, 10), None);
    }

    #[test]
    fn monitor_correction_requires_the_linked_sink_to_drive_this_buffer() {
        let clock = GraphClock {
            id: 46,
            nsec: 9_000_000_000,
            duration: 2048,
            num: 1,
            denom: 48_000,
        };
        assert_eq!(
            monitor_delay(false, Some(46), clock, clock.nsec),
            42_666_666
        );
        assert_eq!(monitor_delay(false, Some(59), clock, clock.nsec), 0);
        assert_eq!(monitor_delay(true, Some(46), clock, clock.nsec), 0);
        assert_eq!(monitor_delay(false, None, clock, clock.nsec), 0);
        assert_eq!(
            monitor_delay(false, Some(46), clock, clock.nsec - 1),
            42_666_666
        );
        for cycles in 1..=64 {
            assert_eq!(
                monitor_delay(false, Some(46), clock, clock.nsec - cycles * 42_666_666),
                42_666_666
            );
        }
        assert_eq!(monitor_delay(false, Some(46), clock, clock.nsec + 1), 0);
        let clock = GraphClock {
            duration: 1024,
            denom: 44_100,
            ..clock
        };
        assert_eq!(
            monitor_delay(false, Some(46), clock, clock.nsec),
            23_219_954
        );
        let clock = GraphClock {
            duration: 512,
            num: 2,
            ..clock
        };
        assert_eq!(
            monitor_delay(false, Some(46), clock, clock.nsec),
            23_219_954
        );
    }

    #[test]
    fn monitor_correction_rejects_invalid_clocks_and_timestamp_overflow() {
        let clock = GraphClock {
            id: 46,
            nsec: 9_000_000_000,
            duration: 2048,
            num: 1,
            denom: RATE,
        };
        for invalid in [
            GraphClock { num: 0, ..clock },
            GraphClock { denom: 0, ..clock },
            GraphClock { nsec: 0, ..clock },
            GraphClock {
                duration: 0,
                ..clock
            },
            GraphClock {
                duration: u64::MAX,
                num: u32::MAX,
                ..clock
            },
            GraphClock {
                duration: u64::from(RATE) + 1,
                ..clock
            },
            GraphClock {
                id: u32::MAX,
                ..clock
            },
        ] {
            assert_eq!(
                monitor_delay(false, Some(invalid.id), invalid, invalid.nsec),
                0
            );
        }
        let correction = monitor_delay(false, Some(46), clock, clock.nsec);
        assert_eq!(
            timestamp(clock.nsec, -8_000_000_000, 480, 1, RATE, 48, correction)
                .unwrap()
                .as_nanos(),
            946_333_334
        );
        assert!(timestamp(u64::MAX, 0, 0, 1, RATE, 0, correction).is_err());
        assert!(timestamp(1, i64::MIN, 0, 1, RATE, 0, correction).is_err());
    }
}
