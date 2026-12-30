//! WebAssembly audio filters (docs/scenes-as-code.md, "7.4 WebAssembly
//! tier"): plugins' components built for the `audio-filter` world of
//! `wit/plugin.wit`, run with wasmtime in a source's chain of audio
//! filters, exactly where built-in filters run.
//!
//! Containment: each filter has an instance (a store) of its own, with no
//! WASI (nothing but `isocast:plugin/host`), at most 64 MB of memory, and a
//! budget of work per call (fuel, about one wasm instruction each). A call
//! that traps, runs out of fuel or goes over its memory leaves the block as
//! it was, so the dry sound is mixed and there is never a gap; the
//! instance is dropped and a fresh one made off the audio thread, and the
//! third failure in a minute turns the filter off. Each failure is one
//! warning naming the filter's place in the setup.
//!
//! Fuel rather than wall-clock deadlines (the design's epoch ticker): a
//! budget of work is the same however loaded the Mac is, so an overloaded
//! machine (the base M2's 4K flagship) never bypasses a healthy filter
//! because the audio thread was descheduled mid-call, and no ticker thread
//! wakes 1,000 times a second. Each call's wall time is still measured and
//! reported (`engine.audio_filters`).
//!
//! Native effects share the kind registry and reports, but run through
//! [`vst2`]'s bounded workers and never enter the WebAssembly runtime.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use isocast_protocol::api::{Percentiles, PluginFilterInfo, PluginFilterState};
use isocast_protocol::plugin::{Param, ParamType, PluginKind};
use wasmtime::component::{
    Component, ComponentNamedList, ComponentType, Func, InstancePre, Lift, Linker, Lower, TypedFunc,
};
use wasmtime::{
    Config, Engine, ResourceLimiter, Store, StoreContextMut, StoreLimits, StoreLimitsBuilder, Trap,
};

use crate::SAMPLE_RATE;
use crate::audio_filter::clean_filtered_sample;

pub mod vst2;

/// The work one call may do, in fuel (about one wasm instruction each),
/// against the design's 3 ms deadline per 10 ms block: an endless loop
/// on a base M2 is stopped after about 2 ms (20,000,000 took 7-10 ms
/// there, 1.2-1.6 ms on an M5). The example gain uses 9,301 a block, its
/// ducker 165,877.
pub const FUEL_PER_CALL: u64 = 5_000_000;
/// The most memory a filter's instance may have across all linear memories.
pub const MEMORY_LIMIT: usize = 64 << 20;
/// Largest `.wasm` component file accepted (64 MiB).
const MAX_COMPONENT_BYTES: usize = 64 << 20;
/// Per-store caps on linear memories, core instances, tables and table size.
const MAX_MEMORIES: usize = 4;
const MAX_INSTANCES: usize = 16;
const MAX_TABLES: usize = 8;
const MAX_TABLE_ELEMENTS: usize = 4096;
/// Maximum Wasm execution stack per call (512 KiB).
const MAX_WASM_STACK: usize = 512 << 10;
/// Maximum bytes lifted from guest to host in a host call or non-audio
/// return (fits a 1,000-character UTF-8 log line).
const MAX_HOST_BYTES: usize = 4096;
/// Maximum frames passed to one `process` call; larger priming blocks are
/// chunked so each slice gets its own fuel budget and a tight lift cap.
const MAX_PROCESS_FRAMES: usize = 1024;
/// Maximum characters retained from a plugin log line or `configure` error.
const MAX_LOG_CHARS: usize = 1000;
const MAX_ERROR_CHARS: usize = 500;
/// Rotate a plugin log file to `.1` once it exceeds this size (10 MiB).
const MAX_LOG_BYTES: u64 = 10 << 20;
/// Wasm fuel deducted per `host` import call (plus 1 per transferred byte).
const HOSTCALL_FUEL_COST: u64 = 1000;
/// Bounded depth of the off-thread instance-builder queue.
const JOB_QUEUE_DEPTH: usize = 32;
/// Maximum compiled components kept in memory.
const MAX_CACHED_COMPONENTS: usize = 64;
/// Maximum recent warning strings kept for 10 s deduplication.
const MAX_RECENT_WARNINGS: usize = 64;
/// This many failures within [`FAILURE_WINDOW`] turn a filter off.
const MAX_FAILURES: usize = 3;
const FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// Lines a filter may log a second; more are counted and dropped.
const LOG_LINES_PER_SECOND: u32 = 20;
/// Calls the reported percentiles are taken over (10 s of 10 ms blocks).
const WINDOW: usize = 1000;
/// The one interface a component may import, and its types.
const HOST: &str = "isocast:plugin/host@1.0.0";
const TYPES: &str = "isocast:plugin/types@1.0.0";

/// An installed plugin's audio filter, as isocastd tells the engine.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioFilterPlugin {
    /// `<plugin id>/<kind id>`.
    pub kind: String,
    /// The component (`.wasm`) or approved effect in the plugin's folder.
    pub component: PathBuf,
    /// A separately approved, isolated VST2 effect, never a Wasm input.
    pub vst2_sha256: Option<String>,
    /// Legacy on-disk `.cwasm` path, kept for API compatibility. Compiled
    /// components are cached in memory only and never read from or written
    /// to disk, so another same-UID process cannot swap native code into
    /// the engine.
    pub cache: PathBuf,
    /// It hears another source's sound (`sidechain_source`).
    pub sidechain: bool,
    /// Its params, from the manifest.
    pub params: BTreeMap<String, Param>,
    /// The plugin's log.
    pub log: PathBuf,
    /// Why its filters are bypassed (the plugin is turned off or made for
    /// another plugin API), if they are.
    pub bypassed: Option<String>,
}

/// The installed plugins' audio filters, by kind.
#[derive(Default)]
struct Installed {
    kinds: RwLock<HashMap<String, Arc<Entry>>>,
    /// Bumped by every change, so chains look their filters up again.
    generation: AtomicU64,
}

/// An installed filter and the file it was installed as (size and
/// modification time), so a reinstall that changes it makes new instances.
#[derive(Debug, PartialEq)]
struct Entry {
    plugin: AudioFilterPlugin,
    stamp: u64,
}

fn installed() -> &'static Installed {
    static INSTALLED: OnceLock<Installed> = OnceLock::new();
    INSTALLED.get_or_init(Installed::default)
}

/// Take the installed plugins' audio filters (isocastd, whenever a plugin
/// is added, removed, turned on or off). Running filters whose plugin
/// changed are made again; those of a plugin that went are bypassed.
pub fn set_installed(plugins: Vec<AudioFilterPlugin>) {
    let installed = installed();
    // A filesystem lookup must never hold the registry lock while
    // a mixer is picking up new filter settings.
    let entries: Vec<_> = plugins
        .into_iter()
        .map(|plugin| Entry {
            stamp: stamp(&plugin.component),
            plugin,
        })
        .collect();
    let (keep, warm) = {
        let mut kinds = installed.kinds.write().unwrap_or_else(|e| e.into_inner());
        let mut next = HashMap::new();
        for entry in entries {
            let entry = match kinds.get(&entry.plugin.kind) {
                Some(old) if **old == entry => old.clone(),
                _ => Arc::new(entry),
            };
            next.insert(entry.plugin.kind.clone(), entry);
        }
        let same = next.len() == kinds.len()
            && next
                .iter()
                .all(|(kind, entry)| kinds.get(kind).is_some_and(|old| Arc::ptr_eq(old, entry)));
        if same {
            return;
        }
        let keep: HashSet<PathBuf> = next.values().map(|e| e.plugin.component.clone()).collect();
        let warm: Vec<Arc<Entry>> = next
            .values()
            .filter(|e| {
                e.plugin.vst2_sha256.is_none() && e.plugin.bypassed.is_none() && e.stamp != 0
            })
            .cloned()
            .collect();
        *kinds = next;
        installed.generation.fetch_add(1, Ordering::SeqCst);
        (keep, warm)
    };
    if let Some(rt) = existing_runtime() {
        rt.loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|path, _| keep.contains(path));
    }
    // Pre-warm enabled Wasm components off-thread so restarting the daemon
    // does not leave the first audio chain waiting on Cranelift.
    if !warm.is_empty()
        && let Ok(rt) = runtime()
    {
        for entry in warm {
            if rt.cached(&entry.plugin.component, entry.stamp).is_none() {
                let _ = rt.spawn(Box::new(move || {
                    let _ = rt.load(&entry.plugin, entry.stamp);
                }));
            }
        }
    }
}

/// Bumped whenever the installed audio filters change.
pub(crate) fn generation() -> u64 {
    installed().generation.load(Ordering::SeqCst)
}

fn lookup(kind: &str) -> Option<Arc<Entry>> {
    installed()
        .kinds
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(kind)
        .cloned()
}

/// A file's size and modification time, as one number (0 if it can't be
/// read or is a symlink).
fn stamp(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_file() {
        return 0;
    }
    stamp_of(&meta)
}

fn stamp_of(meta: &std::fs::Metadata) -> u64 {
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_nanos() as u64);
    modified ^ meta.len().rotate_left(48)
}

/// Compile a filter's component into the in-memory cache and check it
/// against the `audio-filter` world: what isocastd does at `plugin add`,
/// so a component that can't run is refused there without overwriting a
/// previously cached component.
pub fn prepare(plugin: &AudioFilterPlugin) -> Result<(), String> {
    if plugin.vst2_sha256.is_some() {
        return Err("a native effect must run in isocast-vst2".into());
    }
    runtime()?.load_fresh(plugin).map(|_| ())
}

/// A param's value as a component gets it (wit: `value`).
#[derive(Debug, Clone, PartialEq, ComponentType, Lower)]
#[component(variant)]
enum WitValue {
    #[component(name = "number")]
    Number(f64),
    #[component(name = "integer")]
    Integer(i64),
    #[component(name = "flag")]
    Flag(bool),
    #[component(name = "text")]
    Text(String),
    #[component(name = "color")]
    Color((f32, f32, f32, f32)),
}

/// wit: `param`.
#[derive(Debug, Clone, PartialEq, ComponentType, Lower)]
#[component(record)]
struct WitParam {
    #[component(name = "name")]
    name: String,
    #[component(name = "value")]
    value: WitValue,
}

/// Every param of the manifest with the setup's value, or its default. A
/// value of the wrong type (a setup isocastd didn't check) is left out, so
/// the component uses its own default.
fn wit_params(
    plugin: &AudioFilterPlugin,
    given: &serde_json::Map<String, serde_json::Value>,
) -> Vec<WitParam> {
    plugin
        .params
        .iter()
        .filter_map(|(name, param)| {
            let value = given.get(name).or(param.default.as_ref())?;
            let value = match param.ty {
                ParamType::F32 => WitValue::Number(value.as_f64()?),
                ParamType::I32 => WitValue::Integer(value.as_i64()?),
                ParamType::Bool => WitValue::Flag(value.as_bool()?),
                ParamType::String | ParamType::Enum | ParamType::File => {
                    WitValue::Text(value.as_str()?.to_string())
                }
                ParamType::Color => WitValue::Color(color(value.as_str()?)?),
                ParamType::Vec2 | ParamType::Vec4 => return None,
            };
            Some(WitParam {
                name: name.clone(),
                value,
            })
        })
        .collect()
}

/// `#rrggbb` or `#rrggbbaa` as straight RGBA from 0 to 1.
fn color(text: &str) -> Option<(f32, f32, f32, f32)> {
    let hex = text.strip_prefix('#')?;
    let byte = |i: usize| -> Option<f32> {
        let part = hex.get(i..i + 2)?;
        Some(f32::from(u8::from_str_radix(part, 16).ok()?) / 255.0)
    };
    let alpha = match hex.len() {
        6 => 1.0,
        8 => byte(6)?,
        _ => return None,
    };
    Some((byte(0)?, byte(2)?, byte(4)?, alpha))
}

/// The wasmtime engine and what every filter shares, made the first time
/// a setup uses a plugin's audio filter.
struct CachedComponent {
    stamp: u64,
    digest: (u64, u64, u64),
    loaded: Arc<Loaded>,
}

struct Runtime {
    engine: Engine,
    linker: Linker<Host>,
    /// Verified components compiled in this process, keyed by file path.
    /// Never loaded from or written to on-disk `.cwasm`.
    loaded: Mutex<HashMap<PathBuf, CachedComponent>>,
    /// Serializes cold compilations (lock order: `compiling` -> `loaded`).
    compiling: Mutex<()>,
    /// Makes and drops instances off the audio thread.
    jobs: Mutex<Option<SyncSender<Job>>>,
    /// Plugins' log lines `(file, kind, text)`, written on their own thread.
    logs: SyncSender<(PathBuf, String, String)>,
}

static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();

fn runtime() -> Result<&'static Runtime, String> {
    RUNTIME
        .get_or_init(|| Runtime::new().map_err(|err| format!("WebAssembly can't run here: {err}")))
        .as_ref()
        .map_err(Clone::clone)
}

fn existing_runtime() -> Option<&'static Runtime> {
    RUNTIME.get()?.as_ref().ok()
}

/// Per-store resource limiter: enforces [`StoreLimits`] caps plus an
/// aggregate [`MEMORY_LIMIT`] across all linear memories in the store.
struct Limits {
    inner: StoreLimits,
    memory_bytes: usize,
    last_delta: usize,
}

impl Limits {
    fn new() -> Self {
        Self {
            inner: StoreLimitsBuilder::new()
                .memory_size(MEMORY_LIMIT)
                .memories(MAX_MEMORIES)
                .instances(MAX_INSTANCES)
                .tables(MAX_TABLES)
                .table_elements(MAX_TABLE_ELEMENTS)
                .trap_on_grow_failure(true)
                .build(),
            memory_bytes: 0,
            last_delta: 0,
        }
    }
}

impl ResourceLimiter for Limits {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.last_delta = 0;
        if !self.inner.memory_growing(current, desired, maximum)? {
            return Ok(false);
        }
        let delta = desired.saturating_sub(current);
        let Some(total) = self.memory_bytes.checked_add(delta) else {
            return Err(wasmtime::format_err!(
                "forcing trap when growing memory to {desired} bytes"
            ));
        };
        if total > MEMORY_LIMIT {
            return Err(wasmtime::format_err!(
                "forcing trap when growing memory to {total} total bytes"
            ));
        }
        self.memory_bytes = total;
        self.last_delta = delta;
        Ok(true)
    }

    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.memory_bytes = self.memory_bytes.saturating_sub(self.last_delta);
        self.last_delta = 0;
        self.inner.memory_grow_failed(error)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.inner.table_growing(current, desired, maximum)
    }

    fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.inner.table_grow_failed(error)
    }

    fn instances(&self) -> usize {
        self.inner.instances()
    }

    fn tables(&self) -> usize {
        self.inner.tables()
    }

    fn memories(&self) -> usize {
        self.inner.memories()
    }
}

/// What a filter's store holds.
struct Host {
    limits: Limits,
    log: Log,
}

fn sanitize_text(text: &str, max_chars: usize) -> String {
    text.chars()
        .take(max_chars)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn charge_hostcall(store: &mut StoreContextMut<'_, Host>, bytes: usize) -> wasmtime::Result<()> {
    let cost = HOSTCALL_FUEL_COST.saturating_add(bytes as u64);
    let left = store.get_fuel()?;
    let Some(next) = left.checked_sub(cost) else {
        let _ = store.set_fuel(0);
        wasmtime::bail!(Trap::OutOfFuel);
    };
    store.set_fuel(next)
}

/// A filter's log lines, at most [`LOG_LINES_PER_SECOND`].
struct Log {
    file: PathBuf,
    kind: String,
    second: Instant,
    lines: u32,
    dropped: u32,
}

impl Log {
    fn line(&mut self, level: u8, message: &str) {
        if self.second.elapsed() >= Duration::from_secs(1) {
            if self.dropped > 0 {
                let dropped = std::mem::take(&mut self.dropped);
                self.send(format!(
                    "{dropped} more lines were dropped (at most {LOG_LINES_PER_SECOND} a second)"
                ));
            }
            self.second = Instant::now();
            self.lines = 0;
        }
        if self.lines >= LOG_LINES_PER_SECOND {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        self.lines += 1;
        let level = match level {
            0 => "error",
            1 => "warning",
            2 => "info",
            _ => "debug",
        };
        let message = sanitize_text(message, MAX_LOG_CHARS);
        self.send(format!("{level}: {message}"));
    }

    fn send(&self, text: String) {
        let Some(runtime) = existing_runtime() else {
            return;
        };
        // Never waits or locks: a full queue drops the line.
        let _ = runtime
            .logs
            .try_send((self.file.clone(), self.kind.clone(), text));
    }
}

fn write_log_line(path: &Path, kind: &str, text: &str) {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() > MAX_LOG_BYTES) {
        let mut rotated = path.as_os_str().to_os_string();
        rotated.push(".1");
        let _ = std::fs::rename(path, rotated);
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600);
    }
    let Ok(mut file) = options.open(path) else {
        return;
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return;
    }
    let line = format!(
        "{} {kind}: {text}\n",
        chrono::Local::now().format("%H:%M:%S%.3f")
    );
    let _ = file.write_all(line.as_bytes());
}

fn read_component(path: &Path) -> Result<(Vec<u8>, u64), String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|err| format!("can't read {}: {err}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("can't read {}: {err}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("can't read {}: not a regular file", path.display()));
    }
    if meta.len() > MAX_COMPONENT_BYTES as u64 {
        return Err(format!(
            "can't read {}: larger than {} MiB",
            path.display(),
            MAX_COMPONENT_BYTES >> 20
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_COMPONENT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("can't read {}: {err}", path.display()))?;
    if bytes.len() > MAX_COMPONENT_BYTES {
        return Err(format!(
            "can't read {}: larger than {} MiB",
            path.display(),
            MAX_COMPONENT_BYTES >> 20
        ));
    }
    Ok((bytes, stamp_of(&meta)))
}

fn hash_bytes(bytes: &[u8]) -> (u64, u64, u64) {
    let mut h1 = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h1);
    let mut h2 = std::collections::hash_map::DefaultHasher::new();
    1u8.hash(&mut h2);
    bytes.hash(&mut h2);
    (bytes.len() as u64, h1.finish(), h2.finish())
}

fn enqueue_job(
    slot: &Mutex<Option<SyncSender<Job>>>,
    job: Job,
    start_worker: impl Fn() -> Option<SyncSender<Job>>,
) -> bool {
    let rejected = {
        let mut jobs = slot.lock().unwrap_or_else(|e| e.into_inner());
        if jobs.is_none() {
            *jobs = start_worker();
        }
        match jobs.as_ref() {
            None => Some(job),
            Some(sender) => match sender.try_send(job) {
                Ok(()) => None,
                Err(TrySendError::Full(job)) => Some(job),
                Err(TrySendError::Disconnected(job)) => {
                    // Respawn once; never run `job` inline on the caller,
                    // which may be a real-time audio thread.
                    *jobs = start_worker();
                    match jobs.as_ref() {
                        Some(sender) => match sender.try_send(job) {
                            Ok(()) => None,
                            Err(TrySendError::Full(job) | TrySendError::Disconnected(job)) => {
                                Some(job)
                            }
                        },
                        None => Some(job),
                    }
                }
            },
        }
    };
    let queued = rejected.is_none();
    drop(rejected);
    queued
}

impl Runtime {
    fn new() -> wasmtime::Result<Self> {
        let mut config = Config::new();
        config.wasm_component_model(true);
        config.consume_fuel(true);
        config.max_wasm_stack(MAX_WASM_STACK);
        config.memory_reservation(MEMORY_LIMIT as u64);
        config.cranelift_opt_level(wasmtime::OptLevel::Speed);
        let engine = Engine::new(&config)?;
        let mut linker = Linker::new(&engine);
        let mut host = linker.instance(HOST)?;
        host.func_wrap(
            "log",
            |mut store: StoreContextMut<'_, Host>, (level, message): (u8, String)| {
                charge_hostcall(&mut store, message.len())?;
                store.data_mut().log.line(level, &message);
                Ok(())
            },
        )?;
        // No data store yet (5.5a): nothing to read.
        host.func_wrap(
            "data-get",
            |mut store: StoreContextMut<'_, Host>, (key,): (String,)| {
                charge_hostcall(&mut store, key.len())?;
                Ok((None::<String>,))
            },
        )?;
        let (logs, lines) = mpsc::sync_channel::<(PathBuf, String, String)>(256);
        isocast_diagnostics::spawn(
            "plugin logs",
            move || {
                for (file, kind, text) in lines {
                    write_log_line(&file, &kind, &text);
                }
            },
            |_| {},
        )
        .map_err(|err| wasmtime::format_err!("{err}"))?;
        Ok(Self {
            engine,
            linker,
            loaded: Mutex::default(),
            compiling: Mutex::default(),
            jobs: Mutex::default(),
            logs,
        })
    }

    fn store(&self, plugin: &AudioFilterPlugin) -> Store<Host> {
        let host = Host {
            limits: Limits::new(),
            log: Log {
                file: plugin.log.clone(),
                kind: plugin.kind.clone(),
                second: Instant::now(),
                lines: 0,
                dropped: 0,
            },
        };
        let mut store = Store::new(&self.engine, host);
        store.limiter(|host| &mut host.limits);
        store.set_hostcall_fuel(MAX_HOST_BYTES);
        store
    }

    fn cached(&self, path: &Path, stamp: u64) -> Option<Arc<Loaded>> {
        if stamp == 0 {
            return None;
        }
        let loaded = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        loaded
            .get(path)
            .filter(|entry| entry.stamp == stamp)
            .map(|entry| entry.loaded.clone())
    }

    /// The filter's component, ready to instantiate: from the in-memory
    /// cache if its file path and stamp match, else compiled from `.wasm`
    /// and cached only after its exports check out.
    fn load(&self, plugin: &AudioFilterPlugin, stamp: u64) -> Result<Arc<Loaded>, String> {
        if let Some(loaded) = self.cached(&plugin.component, stamp) {
            return Ok(loaded);
        }
        let _compiling = self.compiling.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(loaded) = self.cached(&plugin.component, stamp) {
            return Ok(loaded);
        }
        self.compile_and_cache(plugin)
    }

    /// Re-read `plugin.component` (catching same-timestamp edits during
    /// `plugin add`), verify its exports, and cache it in memory.
    fn load_fresh(&self, plugin: &AudioFilterPlugin) -> Result<Arc<Loaded>, String> {
        let _compiling = self.compiling.lock().unwrap_or_else(|e| e.into_inner());
        self.compile_and_cache(plugin)
    }

    fn compile_and_cache(&self, plugin: &AudioFilterPlugin) -> Result<Arc<Loaded>, String> {
        let (bytes, file_stamp) = read_component(&plugin.component)?;
        let digest = hash_bytes(&bytes);
        if file_stamp != 0
            && let Some(loaded) = self
                .loaded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&plugin.component)
                .filter(|entry| entry.stamp == file_stamp && entry.digest == digest)
                .map(|entry| entry.loaded.clone())
        {
            return Ok(loaded);
        }
        let component = Component::from_binary(&self.engine, &bytes).map_err(|err| {
            format!(
                "{} isn't a WebAssembly component Isocast can run: {err}",
                plugin.component.display()
            )
        })?;
        check_imports(&self.engine, &component, &plugin.component)?;
        let pre = self
            .linker
            .instantiate_pre(&component)
            .map_err(|err| format!("{}: {err}", plugin.component.display()))?;
        let loaded = Arc::new(Loaded {
            pre,
            file: plugin.component.clone(),
        });
        // Check exports and start function before caching so a broken
        // upgrade cannot overwrite a working cached component.
        let mut store = self.store(plugin);
        loaded.exports(&mut store)?;
        if file_stamp != 0 {
            let mut cache = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
            if cache.len() >= MAX_CACHED_COMPONENTS
                && !cache.contains_key(&plugin.component)
                && let Some(evict) = cache.keys().next().cloned()
            {
                cache.remove(&evict);
            }
            cache.insert(
                plugin.component.clone(),
                CachedComponent {
                    stamp: file_stamp,
                    digest,
                    loaded: loaded.clone(),
                },
            );
        }
        Ok(loaded)
    }

    /// Queue `job` on the thread that makes and drops instances. Never runs
    /// `job` inline on the caller.
    fn spawn(&self, job: Job) -> bool {
        enqueue_job(&self.jobs, job, || {
            let (tx, rx) = mpsc::sync_channel::<Job>(JOB_QUEUE_DEPTH);
            isocast_diagnostics::spawn(
                "plugin instances",
                move || {
                    for job in rx {
                        let _ = isocast_diagnostics::contain("plugin instance job", job);
                    }
                },
                |_| {},
            )
            .ok()?;
            Some(tx)
        })
    }
}

/// A component may import only `isocast:plugin/host` (and its types): no
/// WASI, so no files, network, clocks or randomness.
fn check_imports(engine: &Engine, component: &Component, file: &Path) -> Result<(), String> {
    let others: Vec<String> = component
        .component_type()
        .imports(engine)
        .map(|(name, _)| name.to_string())
        .filter(|name| name != HOST && name != TYPES)
        .collect();
    if others.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} imports {}, which Isocast doesn't give plugins: a component gets only {HOST} (no \
         WASI: no files, network or clocks); build it without the standard library, as \
         examples/plugins/gain does",
        file.display(),
        others.join(", ")
    ))
}

/// A filter's component, compiled and linked.
struct Loaded {
    pre: InstancePre<Host>,
    file: PathBuf,
}

/// The audio-filter world's exports, checked against their types.
struct Exports {
    configure: Func,
    latency: Func,
    process: Func,
    reset: Func,
}

/// Work for the thread that makes instances.
type Job = Box<dyn FnOnce() + Send>;

/// Where warnings go.
type Warn = Arc<dyn Fn(String) + Send + Sync>;

impl Loaded {
    /// Instantiate it in `store` (its start runs with a call's fuel) and
    /// find its exports.
    fn exports(&self, store: &mut Store<Host>) -> Result<Exports, String> {
        let _ = store.set_fuel(FUEL_PER_CALL);
        let instance = self
            .pre
            .instantiate(&mut *store)
            .map_err(|err| describe(&err))?;
        let mut export =
            |name: &str, signature: &str, check: &dyn Fn(&Func, &Store<Host>) -> bool| {
                let func = instance.get_func(&mut *store, name);
                match func {
                    Some(func) if check(&func, store) => Ok(func),
                    _ => Err(format!(
                        "{} doesn't export `{name}` as `{signature}`: it isn't built for the \
                     audio-filter world of isocast:plugin@1.0.0 (wit/plugin.wit)",
                        self.file.display()
                    )),
                }
            };
        Ok(Exports {
            configure: export(
                "configure",
                "func(sample-rate: u32, channels: u32, params: list<param>) -> result<_, string>",
                &|f, s| {
                    f.typed::<(u32, u32, &[WitParam]), (Result<(), String>,)>(s)
                        .is_ok()
                },
            )?,
            latency: export("latency", "func() -> u32", &|f, s| {
                f.typed::<(), (u32,)>(s).is_ok()
            })?,
            process: export(
                "process",
                "func(samples: list<f32>, sidechain: option<list<f32>>) -> list<f32>",
                &|f, s| f.typed::<(&[f32], Option<&[f32]>), (Vec<f32>,)>(s).is_ok(),
            )?,
            reset: export("reset", "func()", &|f, s| f.typed::<(), ()>(s).is_ok())?,
        })
    }
}

/// What went wrong in a call, for a warning (after the filter's place).
fn describe(err: &wasmtime::Error) -> String {
    match err.downcast_ref::<Trap>() {
        Some(Trap::OutOfFuel) => format!(
            "ran out of fuel: it did more than {FUEL_PER_CALL} units of work in one call (an \
             endless loop, or far too slow)"
        ),
        Some(Trap::UnreachableCodeReached) => {
            "crashed (a WebAssembly trap: unreachable code, as a panic ends)".into()
        }
        Some(Trap::StackOverflow) => "crashed (its stack overflowed)".into(),
        Some(trap) => format!("crashed (a WebAssembly trap: {trap})"),
        None if err
            .chain()
            .any(|cause| cause.to_string().contains("growing memory")) =>
        {
            format!("went over its {} MB of memory", MEMORY_LIMIT >> 20)
        }
        None if err
            .chain()
            .any(|cause| cause.to_string().contains("hostcalls has been exhausted")) =>
        {
            "returned or logged more data than allowed in one call".into()
        }
        None => format!("failed: {}", err.root_cause()),
    }
}

fn validate_output(out: &[f32], expected: usize) -> Result<(), String> {
    if out.len() != expected {
        return Err(format!(
            "returned {} samples for a block of {expected}",
            out.len()
        ));
    }
    if !out.iter().all(|s| s.is_finite()) {
        return Err("returned non-finite samples (NaN or infinity)".into());
    }
    Ok(())
}

/// A filter's instance.
struct Instance {
    store: Store<Host>,
    exports: Exports,
}

/// Why making or calling an instance didn't work.
#[derive(Debug)]
enum Failure {
    /// The component file couldn't be read, compiled or matched to the world.
    Unloadable(String),
    /// The component said no to its settings (`configure`'s error): not
    /// worth trying again until they change.
    Refused(String),
    /// It trapped, ran out of fuel or memory, or broke the rules.
    Failed(String),
}

impl Instance {
    /// A new instance of `loaded`, configured.
    fn new(
        loaded: &Loaded,
        plugin: &AudioFilterPlugin,
        channels: usize,
        params: &[WitParam],
    ) -> Result<(Self, u32), Failure> {
        let runtime = runtime().map_err(Failure::Failed)?;
        let mut store = runtime.store(plugin);
        let exports = loaded.exports(&mut store).map_err(Failure::Failed)?;
        let mut instance = Self { store, exports };
        instance.configure(channels, params)?;
        let latency = instance.latency()?;
        Ok((instance, latency))
    }

    /// Call `func` (whose type was checked when the instance was made)
    /// with a full budget of fuel and a cap on guest-to-host lifted bytes;
    /// also returns the fuel it used.
    fn call<P, R>(
        &mut self,
        func: Func,
        params: P,
        max_lift_bytes: usize,
    ) -> Result<(R, u64), String>
    where
        P: ComponentNamedList + Lower,
        R: ComponentNamedList + Lift,
    {
        let _ = self.store.set_fuel(FUEL_PER_CALL);
        self.store.set_hostcall_fuel(max_lift_bytes);
        // SAFETY: `Loaded::exports` checked each export against these
        // types.
        let typed = unsafe { TypedFunc::<P, R>::new_unchecked(func) };
        let result = typed
            .call(&mut self.store, params)
            .map_err(|err| describe(&err))?;
        let left = self.store.get_fuel().unwrap_or(0);
        Ok((result, FUEL_PER_CALL.saturating_sub(left)))
    }

    fn configure(&mut self, channels: usize, params: &[WitParam]) -> Result<(), Failure> {
        let func = self.exports.configure;
        let ((result,), _) = self
            .call::<(u32, u32, &[WitParam]), (Result<(), String>,)>(
                func,
                (SAMPLE_RATE, channels as u32, params),
                MAX_HOST_BYTES,
            )
            .map_err(Failure::Failed)?;
        result.map_err(|why| Failure::Refused(sanitize_text(&why, MAX_ERROR_CHARS)))
    }

    fn latency(&mut self) -> Result<u32, Failure> {
        let func = self.exports.latency;
        let ((latency,), _) = self
            .call::<(), (u32,)>(func, (), MAX_HOST_BYTES)
            .map_err(Failure::Failed)?;
        Ok(latency.min(SAMPLE_RATE))
    }

    fn process(
        &mut self,
        samples: &[f32],
        sidechain: Option<&[f32]>,
    ) -> Result<(Vec<f32>, u64), String> {
        let func = self.exports.process;
        // Cap the lifted `Vec<f32>` before Wasmtime allocates it (and
        // before `call` runs the guest's `post_return` destructor).
        let max_lift = samples
            .len()
            .saturating_mul(size_of::<f32>())
            .max(MAX_HOST_BYTES);
        let ((out,), fuel) = self.call::<(&[f32], Option<&[f32]>), (Vec<f32>,)>(
            func,
            (samples, sidechain),
            max_lift,
        )?;
        Ok((out, fuel))
    }

    fn reset(&mut self) -> Result<(), String> {
        let func = self.exports.reset;
        self.call::<(), ()>(func, (), MAX_HOST_BYTES).map(|_| ())
    }
}

/// Where a chain's plugin filters report: warnings (the engine's events)
/// and their counters (the engine's status).
#[derive(Default)]
pub(crate) struct Reports {
    warn: Mutex<Option<Warn>>,
    filters: Mutex<Vec<Weak<FilterStats>>>,
    /// Warnings given lately, so the program mix and filtered ISO files
    /// running the same filter don't say the same thing twice.
    recent: Mutex<VecDeque<(Instant, String)>>,
}

impl Reports {
    /// Send warnings to `warn` from now on (else they are printed).
    pub(crate) fn set_warn(&self, warn: Warn) {
        *self.warn.lock().unwrap_or_else(|e| e.into_inner()) = Some(warn);
    }

    pub(crate) fn warn(&self, message: String) {
        {
            let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            recent.retain(|(at, _)| now.duration_since(*at) < Duration::from_secs(10));
            if recent.iter().any(|(_, said)| *said == message) {
                return;
            }
            if recent.len() >= MAX_RECENT_WARNINGS {
                recent.pop_front();
            }
            recent.push_back((now, message.clone()));
        }
        let warn = self.warn.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match warn {
            Some(warn) => warn(message),
            None => isocast_diagnostics::diagnostic!("warn"; "isocast: {message}"),
        }
    }

    pub(crate) fn register(&self, stats: &Arc<FilterStats>) {
        let mut filters = self.filters.lock().unwrap_or_else(|e| e.into_inner());
        filters.retain(|filter| filter.strong_count() > 0);
        filters.push(Arc::downgrade(stats));
    }

    /// Every running plugin filter's state and counters.
    pub(crate) fn info(&self) -> Vec<PluginFilterInfo> {
        let live: Vec<Arc<FilterStats>> = self
            .filters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        let mut info: Vec<PluginFilterInfo> = live.into_iter().map(|stats| stats.info()).collect();
        info.sort_by(|a, b| (&a.path, &a.runs_in).cmp(&(&b.path, &b.runs_in)));
        info
    }
}

/// Where a chain is: its source's place in the setup, what it filters for
/// (`mix` or `iso`), and where its plugin filters report.
#[derive(Clone)]
pub(crate) struct Place {
    pub(crate) source: Option<usize>,
    pub(crate) source_id: String,
    pub(crate) runs_in: &'static str,
    /// `true` for the main program mixer (shares primary VST3 helpers).
    pub(crate) primary: bool,
    pub(crate) reports: Arc<Reports>,
}

impl Default for Place {
    fn default() -> Self {
        Self {
            source: None,
            source_id: String::new(),
            runs_in: "mix",
            primary: true,
            reports: Arc::default(),
        }
    }
}

impl Place {
    /// The setup path of the chain's filter `index`.
    pub(crate) fn path(&self, index: usize) -> String {
        match self.source {
            Some(source) => format!("sources[{source}].audio_filters[{index}]"),
            None => format!("audio_filters[{index}]"),
        }
    }
}

/// A plugin filter's counters.
pub(crate) struct FilterStats {
    pub(crate) path: String,
    kind: String,
    runs_in: &'static str,
    inner: Mutex<StatsInner>,
}

struct StatsInner {
    state: PluginFilterState,
    fuel_budget: u64,
    reason: Option<String>,
    calls: u64,
    /// Wall time and fuel of the last [`WINDOW`] calls (a ring).
    ns: Vec<u32>,
    fuel: Vec<u32>,
    next: usize,
    failures: u64,
    last_failure: Option<String>,
}

impl FilterStats {
    pub(crate) fn new(path: String, kind: String, runs_in: &'static str) -> Self {
        Self {
            path,
            kind,
            runs_in,
            inner: Mutex::new(StatsInner {
                state: PluginFilterState::Running,
                fuel_budget: FUEL_PER_CALL,
                reason: None,
                calls: 0,
                ns: Vec::new(),
                fuel: Vec::new(),
                next: 0,
                failures: 0,
                last_failure: None,
            }),
        }
    }

    pub(crate) fn call(&self, took: Duration, fuel: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ns = took.as_nanos().min(u128::from(u32::MAX)) as u32;
        let fuel = fuel.min(u64::from(u32::MAX)) as u32;
        if inner.ns.len() < WINDOW {
            inner.ns.push(ns);
            inner.fuel.push(fuel);
        } else {
            let next = inner.next;
            inner.ns[next] = ns;
            inner.fuel[next] = fuel;
        }
        inner.next = (inner.next + 1) % WINDOW;
        inner.calls += 1;
    }

    pub(crate) fn state(&self, state: PluginFilterState, reason: Option<String>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.state = state;
        inner.reason = reason;
    }

    pub(crate) fn failure(&self, what: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.failures += 1;
        inner.last_failure = Some(what.to_string());
    }

    fn info(&self) -> PluginFilterInfo {
        let (state, reason, calls, ns, fuel, fuel_budget, failures, last_failure) = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (
                inner.state,
                inner.reason.clone(),
                inner.calls,
                inner.ns.clone(),
                inner.fuel.clone(),
                inner.fuel_budget,
                inner.failures,
                inner.last_failure.clone(),
            )
        };
        let percentiles = |mut sorted: Vec<u32>, scale: f64| {
            sorted.sort_unstable();
            let at = |p: f64| {
                if sorted.is_empty() {
                    return 0.0;
                }
                let rank = (p * sorted.len() as f64).ceil() as usize;
                f64::from(sorted[rank.clamp(1, sorted.len()) - 1]) * scale
            };
            Percentiles {
                p50: (at(0.5) * 10.0).round() / 10.0,
                p99: (at(0.99) * 10.0).round() / 10.0,
            }
        };
        PluginFilterInfo {
            path: self.path.clone(),
            kind: self.kind.clone(),
            runs_in: self.runs_in.to_string(),
            state,
            reason,
            calls,
            call_us: percentiles(ns, 0.001),
            fuel: percentiles(fuel, 1.0),
            fuel_budget,
            failures,
            last_failure,
        }
    }
}

/// A plugin's audio filter in a chain: an instance of its component, or
/// the sound passed through while there is none.
pub(crate) struct PluginFilter {
    entry: Option<Arc<Entry>>,
    kind: String,
    given: serde_json::Map<String, serde_json::Value>,
    params: Vec<WitParam>,
    channels: usize,
    state: State,
    latency: usize,
    failures: VecDeque<Instant>,
    stats: Arc<FilterStats>,
    reports: Arc<Reports>,
    /// The sidechain's sound for the block, sized to it.
    key: Vec<f32>,
}

enum State {
    Ready(Box<Instance>),
    Vst2(Box<vst2::Filter>),
    /// A fresh instance is being made after a failure.
    Making(Receiver<Result<(Instance, u32), Failure>>),
    Off,
}

impl PluginFilter {
    pub(crate) fn new(kind: &PluginKind, channels: usize, place: &Place, index: usize) -> Self {
        let stats = Arc::new(FilterStats::new(
            place.path(index),
            kind.kind.clone(),
            place.runs_in,
        ));
        place.reports.register(&stats);
        let mut filter = Self {
            entry: None,
            kind: kind.kind.clone(),
            given: kind.params.clone(),
            params: Vec::new(),
            channels,
            state: State::Off,
            latency: 0,
            failures: VecDeque::new(),
            stats,
            reports: place.reports.clone(),
            key: Vec::new(),
        };
        filter.start(false);
        filter
    }

    fn replace_state(&mut self, next: State) {
        if let State::Ready(old) = std::mem::replace(&mut self.state, next)
            && let Some(runtime) = existing_runtime()
        {
            let _ = runtime.spawn(Box::new(move || drop(old)));
        }
    }

    /// Look the kind up and make an instance (off-thread when `background`
    /// is true, as on live reinstalls), or say why it is bypassed.
    fn start(&mut self, background: bool) {
        self.entry = lookup(&self.kind);
        self.replace_state(State::Off);
        self.latency = 0;
        let Some(entry) = self.entry.clone() else {
            self.off(format!(
                "the plugin {:?} isn't installed",
                self.kind.split('/').next().unwrap_or_default()
            ));
            return;
        };
        if let Some(reason) = &entry.plugin.bypassed {
            self.off(format!("its plugin {reason}"));
            return;
        }
        if entry.plugin.vst2_sha256.is_some() {
            self.stats
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .fuel_budget = 0;
            let filter = if self.stats.runs_in != "mix" || !(1..=2).contains(&self.channels) {
                Err("VST2 effects only run on mono or stereo sources in the program mix")
            } else if !self.given.is_empty() {
                Err("VST2 effects do not accept setup parameters")
            } else {
                vst2::Filter::open(entry, self.stats.clone(), self.reports.clone())
            };
            match filter {
                Ok(filter) => {
                    self.latency = vst2::LATENCY;
                    self.replace_state(State::Vst2(filter));
                }
                Err(why) => self.off(why.into()),
            }
            return;
        }
        self.stats
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fuel_budget = FUEL_PER_CALL;
        self.params = wit_params(&entry.plugin, &self.given);
        if background {
            self.stats.state(PluginFilterState::Restarting, None);
            self.remake();
            return;
        }
        let loaded = match runtime().and_then(|runtime| runtime.load(&entry.plugin, entry.stamp)) {
            Ok(loaded) => loaded,
            Err(err) => {
                self.off(format!("it can't be loaded: {err}"));
                return;
            }
        };
        match Instance::new(&loaded, &entry.plugin, self.channels, &self.params) {
            Ok((instance, latency)) => {
                self.latency = latency as usize;
                self.ready(instance);
            }
            Err(Failure::Unloadable(why)) => self.off(format!("it can't be loaded: {why}")),
            Err(Failure::Refused(why)) => self.off(format!("it refused its settings: {why}")),
            Err(Failure::Failed(what)) => self.fail(what),
        }
    }

    fn ready(&mut self, instance: Instance) {
        self.replace_state(State::Ready(Box::new(instance)));
        self.stats.state(PluginFilterState::Running, None);
    }

    /// Bypass it until its settings change, with one warning saying why.
    fn off(&mut self, why: String) {
        self.replace_state(State::Off);
        self.latency = 0;
        self.stats.state(PluginFilterState::Off, Some(why.clone()));
        self.reports.warn(format!(
            "{} ({}): {why}, so it is bypassed (the sound passes through)",
            self.stats.path, self.kind
        ));
    }

    /// A call failed: the block passes through; a fresh instance is made
    /// off this thread, unless this is the third failure in a minute.
    fn fail(&mut self, what: String) {
        let now = Instant::now();
        self.failures.push_back(now);
        while self
            .failures
            .front()
            .is_some_and(|at| now.duration_since(*at) > FAILURE_WINDOW)
        {
            self.failures.pop_front();
        }
        self.stats.failure(&what);
        // The copy filtering a filtered ISO file's sound fails on its own.
        let place = match self.stats.runs_in {
            "iso" => format!(
                "{} ({}, for the filtered ISO file)",
                self.stats.path, self.kind
            ),
            _ => format!("{} ({})", self.stats.path, self.kind),
        };
        if self.failures.len() >= MAX_FAILURES {
            self.replace_state(State::Off);
            self.latency = 0;
            let why = format!(
                "{MAX_FAILURES} failures in {} s (last: it {what})",
                FAILURE_WINDOW.as_secs()
            );
            self.stats.state(PluginFilterState::Off, Some(why));
            self.reports.warn(format!(
                "{place} {what}; that is {MAX_FAILURES} failures in a minute, so it is turned off \
                 and its sound passes through until its settings change or its plugin is added \
                 again"
            ));
            return;
        }
        self.reports.warn(format!(
            "{place} {what}; that block passed through unfiltered (no gap) and a fresh copy is \
             being started (failure {} in a minute; the {MAX_FAILURES}rd turns it off)",
            self.failures.len()
        ));
        self.stats.state(PluginFilterState::Restarting, Some(what));
        self.remake();
    }

    /// Load and make a fresh instance on the instance thread.
    fn remake(&mut self) {
        self.latency = 0;
        let (Some(entry), Ok(runtime)) = (self.entry.clone(), runtime()) else {
            self.off("its WebAssembly runtime isn't available".into());
            return;
        };
        let (tx, rx) = mpsc::sync_channel(1);
        let (channels, params) = (self.channels, self.params.clone());
        let queued = runtime.spawn(Box::new(move || {
            let result = runtime
                .load(&entry.plugin, entry.stamp)
                .map_err(Failure::Unloadable)
                .and_then(|loaded| Instance::new(&loaded, &entry.plugin, channels, &params));
            let _ = tx.send(result);
        }));
        if queued {
            self.replace_state(State::Making(rx));
        } else {
            self.off("the plugin instance worker is busy or unavailable".into());
        }
    }

    /// New settings (the same kind): a reinstalled plugin is started
    /// afresh; new params go to `configure`.
    pub(crate) fn set(&mut self, kind: &PluginKind) {
        let entry = lookup(&self.kind);
        let reinstalled = match (&entry, &self.entry) {
            (Some(new), Some(old)) => !Arc::ptr_eq(new, old),
            (None, None) => false,
            _ => true,
        };
        if reinstalled
            || (kind.params != self.given && matches!(self.state, State::Off | State::Vst2(_)))
        {
            self.given = kind.params.clone();
            self.failures.clear();
            self.start(true);
            return;
        }
        if kind.params == self.given {
            return;
        }
        self.given = kind.params.clone();
        let Some(entry) = self.entry.clone() else {
            return;
        };
        self.params = wit_params(&entry.plugin, &self.given);
        let State::Ready(instance) = &mut self.state else {
            // A fresh instance comes with the old params: make another.
            self.remake();
            return;
        };
        match instance
            .configure(self.channels, &self.params)
            .and_then(|()| instance.latency())
        {
            Ok(latency) => self.latency = latency as usize,
            Err(Failure::Unloadable(why)) => self.off(format!("it can't be loaded: {why}")),
            Err(Failure::Refused(why)) => self.off(format!("it refused its settings: {why}")),
            Err(Failure::Failed(what)) => self.fail(what),
        }
    }

    /// Frames of delay it adds.
    pub(crate) fn latency(&self) -> usize {
        self.latency
    }

    pub(crate) fn needs_lookahead(&self) -> bool {
        matches!(&self.state, State::Vst2(effect) if effect.is_new())
    }

    /// Whether it hears a sidechain source.
    fn takes_sidechain(&self) -> bool {
        self.entry
            .as_ref()
            .is_some_and(|entry| entry.plugin.sidechain)
    }

    /// The source whose sound it hears, if it takes one and has one.
    pub(crate) fn sidechain(&self) -> Option<&str> {
        if !self.takes_sidechain() {
            return None;
        }
        self.given
            .get(isocast_protocol::plugin::SIDECHAIN_PARAM)
            .and_then(serde_json::Value::as_str)
    }

    /// Adopt an instance that finished building off-thread (updating
    /// `latency`) or transition to `Off` if the worker stopped.
    pub(crate) fn poll(&mut self) {
        let State::Making(rx) = &self.state else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok((instance, latency))) => {
                self.latency = latency as usize;
                self.ready(instance);
            }
            Ok(Err(Failure::Unloadable(why))) => self.off(format!("it can't be loaded: {why}")),
            Ok(Err(Failure::Refused(why))) => self.off(format!("it refused its settings: {why}")),
            Ok(Err(Failure::Failed(what))) => self.fail(what),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.off("the plugin instance worker stopped before starting it".into());
            }
        }
    }

    /// Filter interleaved `samples` in place; `key` is the sidechain's
    /// sound for the same frames as stereo samples, if it has one. A block
    /// it fails on, or while it has no instance, passes through as it is.
    pub(crate) fn process(&mut self, samples: &mut [f32], key: Option<&[f32]>) {
        if let State::Vst2(filter) = &mut self.state {
            filter.process(samples, self.channels);
            return;
        }
        self.poll();
        let sidechain = self.takes_sidechain();
        let channels = self.channels.max(1);
        let max_samples = MAX_PROCESS_FRAMES * channels;
        let State::Ready(instance) = &mut self.state else {
            return;
        };
        let fill_key = |buf: &mut Vec<f32>, frame_offset: usize, frames: usize| -> bool {
            let (true, Some(key)) = (sidechain, key) else {
                return false;
            };
            // Exactly the slice's frames, as stereo.
            buf.clear();
            let start = frame_offset.saturating_mul(2).min(key.len());
            buf.extend(
                key[start..]
                    .iter()
                    .take(frames * 2)
                    .map(|&s| clean_filtered_sample(s)),
            );
            buf.resize(frames * 2, 0.0);
            true
        };
        let started = Instant::now();
        if samples.len() <= max_samples {
            let frames = samples.len() / channels;
            let has_key = fill_key(&mut self.key, 0, frames);
            let key_slice = has_key.then_some(self.key.as_slice());
            let outcome = instance.process(samples, key_slice);
            match outcome {
                Ok((out, fuel)) => match validate_output(&out, samples.len()) {
                    Ok(()) => {
                        for (dst, &src) in samples.iter_mut().zip(&out) {
                            *dst = clean_filtered_sample(src);
                        }
                        self.stats.call(started.elapsed(), fuel);
                    }
                    Err(what) => self.fail(what),
                },
                Err(what) => {
                    let took = started.elapsed().as_secs_f64() * 1000.0;
                    self.fail(format!("{what}, stopped {took:.1} ms into the call"));
                }
            }
            return;
        }
        // Stage chunked priming blocks so a failure in a later slice leaves
        // the whole caller buffer dry.
        let mut staged = Vec::with_capacity(samples.len());
        let mut total_fuel = 0u64;
        let mut frame_offset = 0usize;
        let mut failed = None;
        for chunk in samples.chunks(max_samples) {
            let frames = chunk.len() / channels;
            let has_key = fill_key(&mut self.key, frame_offset, frames);
            let key_slice = has_key.then_some(self.key.as_slice());
            match instance.process(chunk, key_slice) {
                Ok((out, fuel)) => match validate_output(&out, chunk.len()) {
                    Ok(()) => {
                        staged.extend(out.iter().map(|&s| clean_filtered_sample(s)));
                        total_fuel = total_fuel.saturating_add(fuel);
                        frame_offset += frames;
                    }
                    Err(what) => {
                        failed = Some(what);
                        break;
                    }
                },
                Err(what) => {
                    let took = started.elapsed().as_secs_f64() * 1000.0;
                    failed = Some(format!("{what}, stopped {took:.1} ms into the call"));
                    break;
                }
            }
        }
        if let Some(what) = failed {
            self.fail(what);
        } else {
            samples.copy_from_slice(&staged);
            self.stats.call(started.elapsed(), total_fuel);
        }
    }

    /// Forget the sound so far (the source starts afresh after a gap).
    pub(crate) fn reset(&mut self) {
        if let State::Vst2(filter) = &mut self.state {
            filter.reset();
        }
        if let State::Ready(instance) = &mut self.state
            && let Err(what) = instance.reset()
        {
            self.fail(what);
        }
    }
}

impl Drop for PluginFilter {
    fn drop(&mut self) {
        self.replace_state(State::Off);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_effect_uses_only_on_time_replies_and_preserves_dry_timing() {
        use vst2::FRAMES;
        let (mut effect, requests, replies) = vst2::Filter::connect(Arc::new(true.into()));
        let mut first = vec![0.25; FRAMES];
        effect.process(&mut first[..37], 1);
        effect.process(&mut first[37..], 1);
        let mut wet = requests.try_recv().unwrap();
        assert_eq!(wet.samples, [0.25; FRAMES * 2]);
        wet.samples.fill(0.5);
        replies.try_send(wet).unwrap();
        let mut second = vec![0.75; FRAMES];
        effect.process(&mut second, 1);
        let late = requests.try_recv().unwrap();
        let mut output = vec![0.125; FRAMES * 2];
        effect.process(&mut output, 1);
        assert_eq!(output[..FRAMES], [0.5; FRAMES]);
        assert_eq!(output[FRAMES..], [0.75; FRAMES]);
        replies.try_send(late).unwrap();
        drop(replies);
        drop(requests);
        let mut dry = vec![0.625; FRAMES * 2];
        effect.process(&mut dry, 1);
        assert_eq!(dry, vec![0.125; FRAMES * 2]);
        effect.reset();
        effect.process(&mut dry, 1);
        assert_eq!(dry, vec![0.0; FRAMES * 2]);
    }

    #[test]
    fn colors_and_params_become_component_values() {
        assert_eq!(color("#ff0000"), Some((1.0, 0.0, 0.0, 1.0)));
        assert_eq!(
            color("#00000080").map(|c| (c.3 * 255.0).round()),
            Some(128.0)
        );
        assert_eq!(color("red"), None);
        let param = |ty, default: serde_json::Value| Param {
            ty,
            default: Some(default),
            min: None,
            max: None,
            values: Vec::new(),
            doc: None,
        };
        let plugin = AudioFilterPlugin {
            kind: "p/k".into(),
            component: PathBuf::new(),
            vst2_sha256: None,
            cache: PathBuf::new(),
            sidechain: false,
            params: BTreeMap::from([
                (
                    "gain_db".into(),
                    param(ParamType::F32, serde_json::json!(0)),
                ),
                (
                    "mode".into(),
                    param(ParamType::Enum, serde_json::json!("a")),
                ),
                ("on".into(), param(ParamType::Bool, serde_json::json!(true))),
            ]),
            log: PathBuf::new(),
            bypassed: None,
        };
        let given = serde_json::json!({"gain_db": -6, "on": "yes"});
        let params = wit_params(&plugin, given.as_object().unwrap());
        // Given, default, and left out when of the wrong type.
        assert_eq!(
            params,
            [
                WitParam {
                    name: "gain_db".into(),
                    value: WitValue::Number(-6.0)
                },
                WitParam {
                    name: "mode".into(),
                    value: WitValue::Text("a".into())
                },
            ]
        );
    }

    use crate::audio_filter::AudioChain;
    use isocast_protocol::plugin::Manifest;
    use isocast_protocol::{AudioFilter, AudioFilterKind, Compressor, Gain};

    /// The example plugin (examples/plugins/gain, its built components),
    /// installed for these tests; its machine code goes to a temporary
    /// folder.
    fn install_example() {
        static ONCE: OnceLock<()> = OnceLock::new();
        ONCE.get_or_init(|| {
            let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/gain");
            let manifest = Manifest::read(&folder).expect("the example's manifest");
            let dir =
                std::env::temp_dir().join(format!("isocast-wasm-test-{}", std::process::id()));
            set_installed(
                manifest
                    .audio_filters
                    .iter()
                    .map(|spec| AudioFilterPlugin {
                        kind: format!("gain/{}", spec.id),
                        component: folder.join(&spec.component),
                        vst2_sha256: None,
                        cache: dir.join(format!("{}.cwasm", spec.id)),
                        sidechain: spec.sidechain,
                        params: spec.params.clone(),
                        log: dir.join("log"),
                        bypassed: None,
                    })
                    .collect(),
            );
        });
    }

    fn filter(kind: AudioFilterKind) -> AudioFilter {
        AudioFilter {
            id: None,
            enabled: true,
            kind,
            unknown: Default::default(),
        }
    }

    fn plugin(kind: &str, params: serde_json::Value) -> AudioFilter {
        let mut value = params;
        value["kind"] = kind.into();
        filter(AudioFilterKind::Plugin(
            PluginKind::from_value(&value).unwrap(),
        ))
    }

    /// A chain at `sources[0]` of the mix whose warnings are kept.
    fn chain(channels: usize, filters: &[AudioFilter]) -> (AudioChain, Arc<Mutex<Vec<String>>>) {
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let reports = Arc::new(Reports::default());
        let kept = warnings.clone();
        reports.set_warn(Arc::new(move |message| {
            kept.lock().unwrap_or_else(|e| e.into_inner()).push(message)
        }));
        let mut chain = AudioChain::new(channels);
        chain.set_place(Place {
            source: Some(0),
            source_id: "test".into(),
            runs_in: "mix",
            primary: true,
            reports,
        });
        chain.update(filters);
        (chain, warnings)
    }

    /// `seconds` of a stereo 1 kHz sine with peak `level`.
    fn tone(level: f32, seconds: f64) -> Vec<f32> {
        let frames = (seconds * f64::from(SAMPLE_RATE)) as usize;
        (0..frames)
            .flat_map(|i| {
                let t = i as f64 / f64::from(SAMPLE_RATE);
                let s = level * (std::f64::consts::TAU * 1000.0 * t).sin() as f32;
                [s, s]
            })
            .collect()
    }

    #[test]
    fn the_example_gain_is_exactly_the_built_in_gain() {
        install_example();
        let input = tone(0.5, 1.0);
        let run = |filters: &[AudioFilter]| {
            let (mut chain, warnings) = chain(2, filters);
            let mut out = input.clone();
            for block in out.chunks_mut(960) {
                chain.process(block, &|_| None);
            }
            assert!(
                warnings
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty(),
                "{warnings:?}"
            );
            out
        };
        let built_in = run(&[filter(AudioFilterKind::Gain(Gain { gain_db: -6.0 }))]);
        let wasm = run(&[plugin("gain/gain", serde_json::json!({"gain_db": -6}))]);
        assert!(built_in == wasm, "not bit for bit the same");
        // What it costs (`cargo test -- --nocapture` shows it): making the
        // instance (from cached machine code), and a 10 ms block.
        let started = Instant::now();
        let (mut timed, _) = chain(
            2,
            &[plugin("gain/gain", serde_json::json!({"gain_db": -6}))],
        );
        let made = started.elapsed();
        let mut out = input.clone();
        let started = Instant::now();
        for block in out.chunks_mut(960) {
            timed.process(block, &|_| None);
        }
        isocast_diagnostics::diagnostic!(
            "wasm gain: instance made in {:.0} µs, {:.1} µs a 10 ms block",
            made.as_secs_f64() * 1e6,
            started.elapsed().as_secs_f64() * 1e6 / 100.0
        );
        let peak = wasm.iter().fold(0f32, |peak, s| peak.max(s.abs()));
        assert!((peak - 0.2506).abs() < 0.0001, "{peak}");
    }

    #[test]
    fn the_example_ducker_follows_the_built_in_compressor() {
        install_example();
        // Music at 0.5 throughout; a voice in the second quarter only.
        let music = tone(0.5, 2.0);
        let voice: Vec<f32> = (0..music.len() / 2)
            .flat_map(|i| {
                let speaking = (24_000..48_000).contains(&i);
                let s = if speaking {
                    0.25 * ((i as f32) * 0.07).sin()
                } else {
                    0.0
                };
                [s, s]
            })
            .collect();
        let run = |filters: &[AudioFilter]| {
            let (mut chain, _) = chain(2, filters);
            let mut out = music.clone();
            for (n, block) in out.chunks_mut(960).enumerate() {
                let key = &voice[n * 960..(n * 960 + 960).min(voice.len())];
                chain.process(block, &|id| (id == "voice").then_some(key));
            }
            out
        };
        let settings = Compressor {
            ratio: 10.0,
            threshold_db: -30.0,
            attack_ms: 5.0,
            release_ms: 100.0,
            output_gain_db: 0.0,
            sidechain_source: Some("voice".into()),
        };
        let built_in = run(&[filter(AudioFilterKind::Compressor(settings))]);
        let wasm = run(&[plugin(
            "gain/ducker",
            serde_json::json!({"sidechain_source": "voice", "ratio": 10, "threshold_db": -30,
                               "attack_ms": 5, "release_ms": 100}),
        )]);
        // Compare 10 ms peaks in dB: within 0.5 dB everywhere (the formula
        // is the same; only the logarithms are worked out differently).
        let db = |s: &[f32]| 20.0 * s.iter().fold(1e-9f32, |p, x| p.max(x.abs())).log10();
        let mut worst = 0f32;
        for (a, b) in built_in.chunks(960).zip(wasm.chunks(960)) {
            worst = worst.max((db(a) - db(b)).abs());
        }
        isocast_diagnostics::diagnostic!(
            "wasm ducker vs built-in compressor: at most {worst} dB apart"
        );
        assert!(worst < 0.5, "{worst} dB apart");
        // And it did duck: 0.25 is 18 dB over -30, reduced by 18 × 0.9.
        let middle = db(&built_in[60_000..61_000]);
        assert!(middle < db(&music[..960]) - 10.0, "{middle}");
    }

    #[test]
    fn a_failing_filter_passes_the_sound_through_and_is_turned_off_after_three() {
        install_example();
        for fault in ["trap", "loop", "memory"] {
            let params = serde_json::json!({"gain_db": -6, "fault": fault, "fault_after_ms": 20});
            let (mut chain, warnings) = chain(2, &[plugin("gain/gain", params)]);
            let input = tone(0.5, 0.2);
            let mut blocks = 0;
            let mut passed = 0;
            // Until it is off: each fresh copy filters 20 ms, then fails.
            let deadline = Instant::now() + Duration::from_secs(30);
            while warnings.lock().unwrap_or_else(|e| e.into_inner()).len() < 3
                && Instant::now() < deadline
            {
                for block in input.chunks(960) {
                    let mut out = block.to_vec();
                    chain.process(&mut out, &|_| None);
                    blocks += 1;
                    // Every block is either filtered or the dry sound: never
                    // a gap or anything else.
                    let filtered = out
                        .iter()
                        .zip(block)
                        .all(|(o, i)| *o == i * amplitude_6db());
                    let dry = out == block;
                    assert!(filtered || dry, "{fault}: block {blocks} is neither");
                    passed += usize::from(dry && !filtered);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let warnings = warnings.lock().unwrap_or_else(|e| e.into_inner()).clone();
            assert_eq!(warnings.len(), 3, "{fault}: {warnings:#?}");
            assert!(warnings[0].starts_with("sources[0].audio_filters[0] (gain/gain) "));
            assert!(warnings[0].contains("fresh copy"), "{}", warnings[0]);
            assert!(warnings[2].contains("turned off"), "{}", warnings[2]);
            let what = match fault {
                "trap" => "unreachable",
                "loop" => "out of fuel",
                _ => "memory",
            };
            assert!(warnings[0].contains(what), "{fault}: {}", warnings[0]);
            assert!(passed > 0);
            // Off: the sound passes through from now on.
            let mut out = input[..960].to_vec();
            chain.process(&mut out, &|_| None);
            assert_eq!(out, input[..960]);
        }
    }

    fn amplitude_6db() -> f32 {
        10f32.powf(-6.0 / 20.0)
    }

    #[test]
    fn a_missing_plugin_is_bypassed_with_one_warning() {
        install_example();
        let (mut chain, warnings) = chain(1, &[plugin("nope/gain", serde_json::json!({}))]);
        let mut out = vec![0.5; 480];
        chain.process(&mut out, &|_| None);
        assert_eq!(out, vec![0.5; 480]);
        let warnings = warnings.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("isn't installed"), "{}", warnings[0]);
    }

    #[test]
    fn cwasm_cache_is_ignored_and_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let component =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/gain/gain.wasm");
        let tampered = dir.path().join("gain.cwasm");
        let tampered_key = dir.path().join("gain.key");
        std::fs::write(&tampered, b"not valid machine code").unwrap();
        std::fs::write(&tampered_key, b"bogus\n").unwrap();
        let mut spec = AudioFilterPlugin {
            kind: "test/gain".into(),
            component,
            vst2_sha256: None,
            cache: tampered.clone(),
            sidechain: false,
            params: BTreeMap::new(),
            log: dir.path().join("log"),
            bypassed: None,
        };
        assert_eq!(prepare(&spec), Ok(()));
        assert_eq!(std::fs::read(&tampered).unwrap(), b"not valid machine code");

        let fresh = dir.path().join("fresh.cwasm");
        spec.cache = fresh.clone();
        assert_eq!(prepare(&spec), Ok(()));
        assert!(!fresh.exists());
        assert!(!fresh.with_extension("key").exists());
    }

    #[test]
    fn read_component_rejects_non_regular_symlink_and_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let err = read_component(dir.path()).unwrap_err();
        assert!(err.contains("can't read"), "{err}");
        #[cfg(unix)]
        assert!(err.contains("not a regular file"), "{err}");

        let huge = dir.path().join("huge.wasm");
        std::fs::File::create(&huge)
            .unwrap()
            .set_len(MAX_COMPONENT_BYTES as u64 + 1)
            .unwrap();
        let err = read_component(&huge).unwrap_err();
        assert!(err.contains("larger than"), "{err}");

        #[cfg(unix)]
        {
            let target =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/gain/gain.wasm");
            let link = dir.path().join("link.wasm");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(read_component(&link).is_err());
        }
    }

    #[test]
    fn limits_cap_aggregate_memory_and_resource_counts() {
        let mut limits = Limits::new();
        assert_eq!(limits.memories(), MAX_MEMORIES);
        assert_eq!(limits.instances(), MAX_INSTANCES);
        assert_eq!(limits.tables(), MAX_TABLES);
        assert!(limits.memory_growing(0, 40 << 20, None).unwrap());
        let err = limits.memory_growing(0, 32 << 20, None).unwrap_err();
        assert!(describe(&err).contains("memory"), "{err}");
        assert!(limits.memory_growing(0, 24 << 20, None).unwrap());
        assert!(limits.table_growing(0, MAX_TABLE_ELEMENTS, None).unwrap());
        assert!(
            limits
                .table_growing(0, MAX_TABLE_ELEMENTS + 1, None)
                .is_err()
        );
    }

    #[test]
    fn worker_queue_never_runs_inline_and_poll_updates_latency_and_disconnect() {
        use std::sync::atomic::AtomicBool;
        let ran = Arc::new(AtomicBool::new(false));
        let (dead_tx, dead_rx) = mpsc::sync_channel::<Job>(1);
        drop(dead_rx);
        let slot = Mutex::new(Some(dead_tx));
        let flag = ran.clone();
        assert!(!enqueue_job(
            &slot,
            Box::new(move || flag.store(true, Ordering::SeqCst)),
            || None,
        ));
        assert!(!ran.load(Ordering::SeqCst));

        let (full_tx, _full_rx) = mpsc::sync_channel::<Job>(1);
        full_tx.try_send(Box::new(|| {})).unwrap();
        let slot = Mutex::new(Some(full_tx));
        let flag = ran.clone();
        assert!(!enqueue_job(
            &slot,
            Box::new(move || flag.store(true, Ordering::SeqCst)),
            || None,
        ));
        assert!(!ran.load(Ordering::SeqCst));

        install_example();
        let kind = PluginKind::from_value(&serde_json::json!({"kind": "gain/gain"})).unwrap();
        let mut filter = PluginFilter::new(&kind, 2, &Place::default(), 0);
        let entry = filter.entry.clone().unwrap();
        let loaded = runtime().unwrap().load(&entry.plugin, entry.stamp).unwrap();
        let (instance, _) = Instance::new(&loaded, &entry.plugin, 2, &filter.params).unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(Ok((instance, 123))).unwrap();
        filter.state = State::Making(rx);
        filter.poll();
        assert_eq!(filter.latency(), 123);
        assert_eq!(filter.stats.info().state, PluginFilterState::Running);

        let (tx, rx) = mpsc::sync_channel(1);
        drop(tx);
        filter.state = State::Making(rx);
        filter.poll();
        assert_eq!(filter.latency(), 0);
        assert_eq!(filter.stats.info().state, PluginFilterState::Off);
    }

    #[test]
    fn non_finite_wasm_output_fails_and_keeps_dry_audio() {
        assert!(validate_output(&[0.5, f32::NAN], 2).is_err());
        assert!(validate_output(&[f32::INFINITY, 0.0], 2).is_err());
        assert!(validate_output(&[0.5], 2).is_err());
        assert!(validate_output(&[0.5, -0.5], 2).is_ok());

        install_example();
        // +1000 dB overflows f32 to infinity inside the example gain filter.
        let (mut chain, warnings) = chain(
            2,
            &[plugin("gain/gain", serde_json::json!({"gain_db": 1000.0}))],
        );
        let input = vec![0.5_f32; 960];
        let mut out = input.clone();
        chain.process(&mut out, &|_| None);
        assert_eq!(out, input);
        let warnings = warnings.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("non-finite"), "{}", warnings[0]);
    }
}
