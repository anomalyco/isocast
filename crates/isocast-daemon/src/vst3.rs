//! Native VST3 audio effect discovery, security gating, and isolated
//! `isocast-vst3` helper lifecycle for `isocastd`.
//!
//! Each VST3 filter runs in its own `isocast-vst3` child process. Primary
//! helpers (one per `(source_id, filter_key)` in the live setup) are shared
//! between the main program mixer's audio worker, `vst3_params` /
//! `vst3_set_param`, and the plugin's native editor window so live meters move
//! and knob tweaks take effect immediately without restarting the plugin.
//! Extra canvases, WHEP monitors, and filtered ISO stages receive separate
//! headless secondary helpers so audio blocks never interleave.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, OnceLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};

use isocast_engine::vst3::{self as engine, Host, Provider, Reply, Samples, Spec};
use isocast_protocol::api::{ApplyParams, RpcError};
use isocast_protocol::change::Change;
use isocast_protocol::vst3::{
    Vst3EditorStatus, Vst3ListParams, Vst3ParamInfo, Vst3ParamsInfo, Vst3PluginInfo, Vst3Plugins,
    Vst3ProbeFailure, Vst3SetParamParams, Vst3Target,
};
use isocast_protocol::{AudioFilterKind, Setup, Vst3Filter};
use isocast_vst3_protocol::transport::{Channel, Server};
use isocast_vst3_protocol::{
    CtrlCommand, CtrlEvent, CtrlMessage, CtrlRequest, CtrlResult, FRAMES, HostConfig, InitMessage,
    InitMode, MAX_PLUGIN_LATENCY, PROTOCOL_VERSION, ParamInfo, ProbeResult, ProbedClass,
    SAMPLE_RATE, StateSnapshot, read_audio_reply, read_json_frame, write_audio_request,
    write_json_frame,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::{Daemon, callers};

const CACHE_VERSION: u32 = 1;
const MAX_SCAN_DEPTH: usize = 8;
const MAX_SCAN_BUNDLES: usize = 1024;
const MAX_HELPERS: usize = 16;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const INIT_TIMEOUT: Duration = Duration::from_secs(15);
const CTRL_TIMEOUT: Duration = Duration::from_secs(10);
const AUDIO_TIMEOUT: Duration = Duration::from_millis(200);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const EXIT_WAIT: Duration = Duration::from_millis(500);
const STATE_SAVE_RETRIES: usize = 4;

/// Environment variables forwarded to `isocast-vst3` after `env_clear()`.
/// Keeps desktop/GUI/licensing working without leaking `DYLD_*`, `LD_*`,
/// `ISOCAST_*`, or daemon credentials to third-party native plugins.
#[cfg(unix)]
const SAFE_ENV: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "PATH",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "TERM",
    "__CF_USER_TEXT_ENCODING",
    "DISPLAY",
    "XAUTHORITY",
    "XMODIFIERS",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_SESSION_TYPE",
    "XDG_CURRENT_DESKTOP",
    "DBUS_SESSION_BUS_ADDRESS",
    "FONTCONFIG_FILE",
    "FONTCONFIG_PATH",
    "GTK_THEME",
    "QT_QPA_PLATFORM",
];

#[cfg(windows)]
const SAFE_ENV: &[&str] = &[
    "SystemRoot",
    "WINDIR",
    "SystemDrive",
    "PATH",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "USERNAME",
    "USERDOMAIN",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "CommonProgramW6432",
    "PUBLIC",
    "COMPUTERNAME",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "ComSpec",
    "LANG",
];

#[derive(Clone, PartialEq, Eq)]
struct AllowedSave {
    source: String,
    filter: String,
    state: Option<String>,
    controller_state: Option<String>,
}

thread_local! {
    static SAVING_STATE: RefCell<Option<AllowedSave>> = const { RefCell::new(None) };
}

/// Scoped guard permitting `roots::check_setup` to save the exact state
/// snapshot just returned by an `isocast-vst3` helper during `vst3_set_param`
/// (even when the caller is MCP or a paired remote computer).
pub(crate) struct SavingState(Option<AllowedSave>);

impl SavingState {
    fn enter(source: &str, filter: &str, snapshot: &StateSnapshot) -> Self {
        let next = Some(AllowedSave {
            source: source.to_string(),
            filter: filter.to_string(),
            state: snapshot.state.clone(),
            controller_state: snapshot.controller_state.clone(),
        });
        Self(SAVING_STATE.with(|slot| slot.replace(next)))
    }

    fn allows(
        source: &str,
        filter: &str,
        state: Option<&str>,
        controller_state: Option<&str>,
    ) -> bool {
        SAVING_STATE.with(|slot| {
            slot.borrow().as_ref().is_some_and(|allowed| {
                allowed.source == source
                    && allowed.filter == filter
                    && allowed.state.as_deref() == state
                    && allowed.controller_state.as_deref() == controller_state
            })
        })
    }
}

impl Drop for SavingState {
    fn drop(&mut self) {
        SAVING_STATE.with(|slot| *slot.borrow_mut() = self.0.take());
    }
}

/// Enforce VST3 boundaries for restricted callers (remote, MCP, plugins):
/// they may not add or change a VST3 filter's `plugin`/`class_id` (native code)
/// or inject raw `state`/`controller_state` bytes (use `vst3_set_param`).
/// Toggling `enabled`, changing `sidechain_source`, clearing `plugin`, and
/// removing a filter remain allowed.
pub(crate) fn check_restricted_setup(new: &Setup, old: Option<&Setup>) -> Result<(), RpcError> {
    let machine = callers::machine_name();
    for source in &new.sources {
        let old_source = old.and_then(|old| old.sources.iter().find(|s| s.id == source.id));
        for (idx, filter) in source.audio_filters.iter().enumerate() {
            let AudioFilterKind::Vst3(v) = &filter.kind else {
                continue;
            };
            let prev = old_source.and_then(|s| {
                s.audio_filters
                    .iter()
                    .find(|f| f.key() == filter.key())
                    .and_then(|f| match &f.kind {
                        AudioFilterKind::Vst3(prev) => Some(prev),
                        _ => None,
                    })
            });
            let new_cid = v.class_id.as_deref().map(str::to_ascii_uppercase);
            let old_cid = prev
                .and_then(|p| p.class_id.as_deref())
                .map(str::to_ascii_uppercase);
            let new_id = (v.plugin.as_deref(), new_cid.as_deref());
            let old_id = (prev.and_then(|p| p.plugin.as_deref()), old_cid.as_deref());
            if new_id != old_id && (new_id.0.is_some() || new_id.1.is_some()) {
                return Err(RpcError {
                    code: RpcError::NOT_PERMITTED,
                    message: format!(
                        "sources.{}.audio_filters[{idx}].plugin: VST3 plugins run native code on \
                         {machine}; choose the plugin in Isocast or with `isocast apply` on \
                         {machine}",
                        source.id
                    ),
                });
            }
            let new_state = (v.state.as_deref(), v.controller_state.as_deref());
            let old_state = (
                prev.and_then(|p| p.state.as_deref()),
                prev.and_then(|p| p.controller_state.as_deref()),
            );
            if new_state != old_state
                && (new_state.0.is_some() || new_state.1.is_some())
                && !SavingState::allows(&source.id, filter.key(), new_state.0, new_state.1)
            {
                return Err(RpcError {
                    code: RpcError::NOT_PERMITTED,
                    message: format!(
                        "sources.{}.audio_filters[{idx}].state: raw VST3 state can only be set on \
                         {machine}; use `vst3_set_param` to change parameters",
                        source.id
                    ),
                });
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct InstanceKey {
    pub(crate) source: String,
    pub(crate) filter: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Identity {
    /// Raw `plugin` string from the setup (used to match against `Setup`).
    plugin_raw: String,
    /// Canonicalized bundle path (with Windows `\\?\` drive prefix stripped).
    bundle_path: String,
    /// Requested uppercase `class_id`, if any.
    class_id: Option<String>,
}

impl Identity {
    fn matches_filter(&self, v: &Vst3Filter) -> bool {
        let cid = v.class_id.as_deref().map(str::to_ascii_uppercase);
        v.plugin.as_deref() == Some(self.plugin_raw.as_str()) && cid == self.class_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    mtime_ns: u128,
    bin_mtime_ns: u128,
    bin_len: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum CacheOutcome {
    Ok { classes: Vec<ProbedClass> },
    Err { error: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    stamp: Stamp,
    outcome: CacheOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Cache {
    version: u32,
    entries: BTreeMap<String, CacheEntry>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            version: CACHE_VERSION,
            entries: BTreeMap::new(),
        }
    }
}

struct StateSaveMsg {
    key: InstanceKey,
    identity: Identity,
    snapshot: StateSnapshot,
}

/// Manages VST3 discovery, caching, and isolated helper processes.
pub struct Manager(Arc<Shared>);

struct Shared {
    folders: Vec<PathBuf>,
    cache_path: OnceLock<PathBuf>,
    cache: Mutex<Cache>,
    scan_lock: Mutex<()>,
    /// Serializes spawning/replacing primary instances so concurrent RPCs and
    /// the audio worker never double-spawn the same filter.
    spawn_lock: Mutex<()>,
    instances: Mutex<HashMap<InstanceKey, Arc<Instance>>>,
    /// Enabled `(plugin_raw, uppercase class_id)` per filter from the latest
    /// `sync_setup`, so a primary audio lease retired during a rapid `A -> B -> A`
    /// swap knows whether to reattach or simply bypass until dropped.
    desired: Mutex<HashMap<InstanceKey, (String, Option<String>)>>,
    crashed: Mutex<HashMap<InstanceKey, (Identity, String)>>,
    secondaries: Mutex<Vec<Weak<Instance>>>,
    active_helpers: AtomicUsize,
    state_tx: Mutex<Option<mpsc::Sender<StateSaveMsg>>>,
    state_thread: Mutex<Option<JoinHandle<()>>>,
    stopping: AtomicBool,
    #[cfg(windows)]
    job: OnceLock<Option<WinJob>>,
}

impl Default for Manager {
    fn default() -> Self {
        Self::new(configured_folders())
    }
}

impl Manager {
    fn new(folders: Vec<PathBuf>) -> Self {
        Self(Arc::new(Shared {
            folders,
            cache_path: OnceLock::new(),
            cache: Mutex::new(Cache::default()),
            scan_lock: Mutex::new(()),
            spawn_lock: Mutex::new(()),
            instances: Mutex::new(HashMap::new()),
            desired: Mutex::new(HashMap::new()),
            crashed: Mutex::new(HashMap::new()),
            secondaries: Mutex::new(Vec::new()),
            active_helpers: AtomicUsize::new(0),
            state_tx: Mutex::new(None),
            state_thread: Mutex::new(None),
            stopping: AtomicBool::new(false),
            #[cfg(windows)]
            job: OnceLock::new(),
        }))
    }

    #[cfg(test)]
    pub(crate) fn with_folders(folders: Vec<PathBuf>) -> Self {
        Self::new(folders)
    }

    /// Load the probe cache, start the async state-save worker, and register
    /// this manager as the engine's VST3 [`Provider`].
    pub(crate) fn start(&self, daemon: &Arc<Daemon>, cache_path: PathBuf) {
        if let Some(loaded) = load_cache(&cache_path) {
            *self.0.cache.lock() = loaded;
        }
        let _ = self.0.cache_path.set(cache_path);
        let (tx, rx) = mpsc::channel::<StateSaveMsg>();
        let start_saver = {
            let mut slot = self.0.state_tx.lock();
            if slot.is_none() {
                *slot = Some(tx);
                true
            } else {
                false
            }
        };
        if start_saver {
            let weak = Arc::downgrade(daemon);
            if let Ok(handle) = thread::Builder::new()
                .name("VST3 state saver".into())
                .spawn(move || {
                    while let Ok(first) = rx.recv() {
                        // Coalesce queued snapshots for the same filter.
                        let mut latest: Vec<StateSaveMsg> = vec![first];
                        while let Ok(next) = rx.try_recv() {
                            if let Some(slot) = latest.iter_mut().find(|m| m.key == next.key) {
                                *slot = next;
                            } else {
                                latest.push(next);
                            }
                        }
                        let Some(daemon) = weak.upgrade() else {
                            break;
                        };
                        for msg in latest {
                            if let Err(err) = daemon.persist_vst3_state(
                                &msg.key,
                                &msg.identity,
                                &msg.snapshot,
                                true,
                            ) {
                                isocast_diagnostics::diagnostic!(
                                    "warn";
                                    "isocastd: could not save VST3 state for {}/{}: {}",
                                    msg.key.source,
                                    msg.key.filter,
                                    err.message
                                );
                            }
                        }
                    }
                })
            {
                *self.0.state_thread.lock() = Some(handle);
            }
        }
        engine::install_provider(Arc::new(EngineProvider(self.0.clone())));
    }

    /// Validate every newly added or changed `Vst3Filter.plugin` path in `new`
    /// against the allowed VST3 folders (for all callers, including local).
    pub(crate) fn check_new_setup_paths(
        &self,
        new: &Setup,
        old: Option<&Setup>,
        allow_missing: bool,
    ) -> Result<(), RpcError> {
        let mut had: HashSet<&str> = HashSet::new();
        if let Some(old) = old {
            for source in &old.sources {
                for filter in &source.audio_filters {
                    if let AudioFilterKind::Vst3(v) = &filter.kind
                        && let Some(p) = v.plugin.as_deref()
                    {
                        had.insert(p);
                    }
                }
            }
        }
        for source in &new.sources {
            for (idx, filter) in source.audio_filters.iter().enumerate() {
                let AudioFilterKind::Vst3(v) = &filter.kind else {
                    continue;
                };
                let Some(raw) = v.plugin.as_deref() else {
                    continue;
                };
                if had.contains(raw) {
                    continue;
                }
                if let Err(why) = self.0.resolve_bundle(raw) {
                    let missing = matches!(
                        fs::symlink_metadata(raw),
                        Err(err) if err.kind() == io::ErrorKind::NotFound
                    );
                    if allow_missing && missing && self.0.lexically_inside_folders(raw) {
                        continue;
                    }
                    return Err(RpcError {
                        code: RpcError::INVALID_PARAMS,
                        message: format!(
                            "sources.{}.audio_filters[{idx}].plugin: {why}",
                            source.id
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    /// List installed VST3 audio effects. When `may_probe` is `false` (remote,
    /// MCP, or plugin callers), only already-cached entries are returned so no
    /// unprobed native bundle is executed on their behalf.
    pub(crate) fn list(&self, params: Vst3ListParams, may_probe: bool) -> Vst3Plugins {
        let _scan = self.0.scan_lock.lock();
        let helper = helper_exe().ok();
        let available = helper.is_some();
        let roots = self.0.canonical_roots();
        let bundles = discover_bundles(&roots);
        let mut plugins = Vec::new();
        let mut failed = Vec::new();
        let mut dirty = false;

        let mut cache = self.0.cache.lock().clone();
        if params.rescan && may_probe {
            cache.entries.clear();
            dirty = true;
        }
        let mut seen = HashSet::new();

        for bundle in bundles {
            let display_path = strip_verbatim(bundle.clone());
            let key = display_path.to_string_lossy().into_owned();
            if !seen.insert(key.clone()) {
                continue;
            }
            let stamp = bundle_stamp(&bundle);
            let cached = cache
                .entries
                .get(&key)
                .filter(|entry| entry.stamp == stamp)
                .map(|entry| entry.outcome.clone());
            let outcome = match cached {
                Some(outcome) => Some(outcome),
                None if may_probe && !self.0.stopping.load(Ordering::Acquire) => {
                    helper.as_deref().map(|exe| {
                        let outcome = match self.0.probe_bundle(exe, &display_path) {
                            Ok(classes) => CacheOutcome::Ok { classes },
                            Err(error) => CacheOutcome::Err { error },
                        };
                        cache.entries.insert(
                            key.clone(),
                            CacheEntry {
                                stamp,
                                outcome: outcome.clone(),
                            },
                        );
                        dirty = true;
                        outcome
                    })
                }
                None => None,
            };
            match outcome {
                Some(CacheOutcome::Ok { classes }) => {
                    for class in classes {
                        plugins.push(to_plugin_info(&key, class));
                    }
                }
                Some(CacheOutcome::Err { error }) => {
                    failed.push(Vst3ProbeFailure { path: key, error });
                }
                None => {}
            }
        }

        if may_probe {
            let before = cache.entries.len();
            cache.entries.retain(|k, _| seen.contains(k));
            if cache.entries.len() != before {
                dirty = true;
            }
        }

        if dirty {
            *self.0.cache.lock() = cache.clone();
            if let Some(path) = self.0.cache_path.get() {
                save_cache(path, &cache);
            }
        }

        plugins.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| {
                    a.vendor
                        .to_ascii_lowercase()
                        .cmp(&b.vendor.to_ascii_lowercase())
                })
                .then_with(|| a.class_id.cmp(&b.class_id))
                .then_with(|| a.path.cmp(&b.path))
        });
        failed.sort_by(|a, b| a.path.cmp(&b.path));

        Vst3Plugins {
            folders: self.0.folders.clone(),
            available,
            plugins,
            failed,
        }
    }

    /// Reconcile live primary helpers with `setup` after `SetupChanged`.
    /// Never blocks the caller on a slow plugin shutdown or `SetState`.
    pub(crate) fn sync_setup(&self, setup: Option<&Setup>) {
        if self.0.stopping.load(Ordering::Acquire) {
            return;
        }
        let mut desired: HashMap<InstanceKey, (bool, Vst3Filter)> = HashMap::new();
        if let Some(setup) = setup {
            for source in &setup.sources {
                for filter in &source.audio_filters {
                    if let AudioFilterKind::Vst3(v) = &filter.kind
                        && v.plugin.as_deref().is_some_and(|p| !p.trim().is_empty())
                    {
                        desired.insert(
                            InstanceKey {
                                source: source.id.clone(),
                                filter: filter.key().to_string(),
                            },
                            (filter.enabled, v.clone()),
                        );
                    }
                }
            }
        }

        {
            let mut want = self.0.desired.lock();
            want.clear();
            for (key, (enabled, v)) in &desired {
                if *enabled && let Some(plugin) = &v.plugin {
                    want.insert(
                        key.clone(),
                        (
                            plugin.clone(),
                            v.class_id.as_deref().map(str::to_ascii_uppercase),
                        ),
                    );
                }
            }
        }

        // Clear crash records when a filter is removed, disabled (so toggling
        // off -> on retries cleanly), or switched to another plugin/class.
        self.0.crashed.lock().retain(|key, (id, _)| {
            desired
                .get(key)
                .is_some_and(|(enabled, v)| *enabled && id.matches_filter(v))
        });

        let mut to_stop = Vec::new();
        let mut to_update = Vec::new();
        {
            let mut map = self.0.instances.lock();
            let keys: Vec<InstanceKey> = map.keys().cloned().collect();
            for key in keys {
                let Some(inst) = map.get(&key).cloned() else {
                    continue;
                };
                if inst.dead.load(Ordering::Acquire) {
                    map.remove(&key);
                    to_stop.push(inst);
                    continue;
                }
                match desired.get(&key) {
                    Some((enabled, v)) if inst.identity.matches_filter(v) => {
                        inst.stop_when_unclaimed.store(!*enabled, Ordering::Release);
                        if !*enabled
                            && !inst.editor_open.load(Ordering::Acquire)
                            && !inst.audio_claimed.load(Ordering::Acquire)
                        {
                            map.remove(&key);
                            to_stop.push(inst);
                        } else {
                            let snap = StateSnapshot {
                                state: v.state.clone(),
                                controller_state: v.controller_state.clone(),
                            };
                            let sc = v.sidechain_source.is_some();
                            match inst.plan_sync(&snap, sc) {
                                SyncAction::None => {}
                                SyncAction::ResetToDefault => {
                                    // Clearing state back to None (Defaults or
                                    // Undo) starts a fresh helper with factory
                                    // defaults. Detach it from `map` now so
                                    // `vst3_params` sees the fresh instance
                                    // even while muted; an active audio lease
                                    // notices `reset_pending` and switches over.
                                    let reopen = inst.editor_open.load(Ordering::Acquire);
                                    map.remove(&key);
                                    if inst.audio_claimed.load(Ordering::Acquire) {
                                        inst.reset_pending.store(true, Ordering::Release);
                                        if reopen {
                                            let old = inst.clone();
                                            let shared = self.0.clone();
                                            let key = key.clone();
                                            let v = v.clone();
                                            let _ = thread::Builder::new()
                                                .name("VST3 reopen".into())
                                                .spawn(move || {
                                                    let _ = old.request(
                                                        CtrlCommand::CloseEditor,
                                                        SHUTDOWN_GRACE,
                                                    );
                                                    if let Ok(fresh) = shared
                                                        .ensure_primary_from_filter(&key, &v, true)
                                                    {
                                                        let _ = fresh.open_editor(None);
                                                    }
                                                });
                                        }
                                    } else {
                                        to_stop.push(inst);
                                        if reopen {
                                            let shared = self.0.clone();
                                            let key = key.clone();
                                            let v = v.clone();
                                            let _ = thread::Builder::new()
                                                .name("VST3 reopen".into())
                                                .spawn(move || {
                                                    if let Ok(fresh) = shared
                                                        .ensure_primary_from_filter(&key, &v, true)
                                                    {
                                                        let _ = fresh.open_editor(None);
                                                    }
                                                });
                                        }
                                    }
                                }
                                SyncAction::Apply { state, sidechain } => {
                                    to_update.push((inst, state, sidechain));
                                }
                            }
                        }
                    }
                    _ => {
                        map.remove(&key);
                        to_stop.push(inst);
                    }
                }
            }
        }

        for inst in to_stop {
            let _ = thread::Builder::new()
                .name("VST3 stop".into())
                .spawn(move || inst.shutdown());
        }
        for (inst, state, sidechain) in to_update {
            let _ = thread::Builder::new()
                .name("VST3 sync".into())
                .spawn(move || {
                    if let Some(enabled) = sidechain {
                        let _ = inst.request(CtrlCommand::SetSidechain { enabled }, CTRL_TIMEOUT);
                    }
                    if let Some(snap) = state {
                        let _ = inst.request(CtrlCommand::SetState(snap), CTRL_TIMEOUT);
                    }
                });
        }
    }

    /// Shut down every running primary and secondary `isocast-vst3` helper
    /// (flushing pending `StateChanged` snapshots) before `isocastd` exits.
    pub(crate) fn stop_all(&self) {
        self.0.stopping.store(true, Ordering::Release);
        let mut all: Vec<Arc<Instance>> = self.0.instances.lock().drain().map(|(_, v)| v).collect();
        for weak in self.0.secondaries.lock().drain(..) {
            if let Some(inst) = weak.upgrade() {
                all.push(inst);
            }
        }
        let handles: Vec<_> = all
            .into_iter()
            .filter_map(|inst| {
                thread::Builder::new()
                    .name("VST3 stop".into())
                    .spawn(move || inst.shutdown())
                    .ok()
            })
            .collect();
        for handle in handles {
            let _ = handle.join();
        }
        // Close the state-save channel and join the saver so every final
        // `StateChanged` emitted during `Shutdown` lands before
        // `flush_live_save` runs.
        self.0.state_tx.lock().take();
        let handle = self.0.state_thread.lock().take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    fn params(
        &self,
        key: &InstanceKey,
        filter: &Vst3Filter,
        enabled: bool,
        unrestricted: bool,
    ) -> Result<Vst3ParamsInfo, RpcError> {
        if !unrestricted && !enabled && !self.0.has_live_primary(key) {
            return Err(RpcError {
                code: RpcError::WRONG_STATE,
                message: format!(
                    "VST3 filter {}/{} is disabled; enable it first to read its parameters",
                    key.source, key.filter
                ),
            });
        }
        let inst = self
            .0
            .ensure_primary_from_filter(key, filter, false)
            .map_err(rpc_failed)?;
        match inst
            .request(CtrlCommand::GetParams, CTRL_TIMEOUT)
            .map_err(rpc_failed)?
        {
            CtrlResult::Params {
                editor_open,
                latency_samples,
                params,
            } => {
                inst.editor_open.store(editor_open, Ordering::Release);
                inst.latency.store(latency_samples, Ordering::Release);
                Ok(Vst3ParamsInfo {
                    source: key.source.clone(),
                    filter: key.filter.clone(),
                    plugin_name: inst.class.name.clone(),
                    class_id: inst.class.class_id.clone(),
                    running: !inst.dead.load(Ordering::Acquire),
                    editor_open,
                    has_sidechain: inst.class.has_sidechain,
                    latency_samples,
                    params: params.into_iter().map(to_param_info).collect(),
                })
            }
            CtrlResult::Err { message } => Err(rpc_failed(message)),
            other => Err(rpc_failed(format!("unexpected VST3 reply: {other:?}"))),
        }
    }

    fn set_param(
        &self,
        key: &InstanceKey,
        filter: &Vst3Filter,
        enabled: bool,
        unrestricted: bool,
        param_id: u32,
        value: f64,
    ) -> Result<(Vst3ParamInfo, Identity, StateSnapshot), RpcError> {
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return Err(RpcError {
                code: RpcError::INVALID_PARAMS,
                message: format!("params.value: {value} must be a finite number from 0.0 to 1.0"),
            });
        }
        if !unrestricted && !enabled && !self.0.has_live_primary(key) {
            return Err(RpcError {
                code: RpcError::WRONG_STATE,
                message: format!(
                    "VST3 filter {}/{} is disabled; enable it first to change its parameters",
                    key.source, key.filter
                ),
            });
        }
        let inst = self
            .0
            .ensure_primary_from_filter(key, filter, true)
            .map_err(rpc_failed)?;
        match inst
            .request(CtrlCommand::SetParam { param_id, value }, CTRL_TIMEOUT)
            .map_err(rpc_failed)?
        {
            CtrlResult::ParamSet { param, snapshot } => {
                inst.note_helper_state(&snapshot);
                Ok((to_param_info(param), inst.identity.clone(), snapshot))
            }
            CtrlResult::Err { message } => Err(RpcError {
                code: RpcError::INVALID_PARAMS,
                message,
            }),
            other => Err(rpc_failed(format!("unexpected VST3 reply: {other:?}"))),
        }
    }

    fn open_editor(
        &self,
        key: &InstanceKey,
        filter: &Vst3Filter,
        title: String,
    ) -> Result<Vst3EditorStatus, RpcError> {
        let inst = self
            .0
            .ensure_primary_from_filter(key, filter, true)
            .map_err(rpc_failed)?;
        let (open, width, height) = inst.open_editor(Some(title)).map_err(rpc_failed)?;
        Ok(Vst3EditorStatus {
            source: key.source.clone(),
            filter: key.filter.clone(),
            open,
            width,
            height,
        })
    }

    fn close_editor(&self, key: &InstanceKey) -> Result<Vst3EditorStatus, RpcError> {
        let inst = self.0.instances.lock().get(key).cloned();
        let Some(inst) = inst.filter(|i| !i.dead.load(Ordering::Acquire)) else {
            return Ok(Vst3EditorStatus {
                source: key.source.clone(),
                filter: key.filter.clone(),
                open: false,
                width: None,
                height: None,
            });
        };
        match inst
            .request(CtrlCommand::CloseEditor, CTRL_TIMEOUT)
            .map_err(rpc_failed)?
        {
            CtrlResult::Editor { open, .. } => {
                inst.editor_open.store(open, Ordering::Release);
                Ok(Vst3EditorStatus {
                    source: key.source.clone(),
                    filter: key.filter.clone(),
                    open,
                    width: None,
                    height: None,
                })
            }
            CtrlResult::Ok => {
                inst.editor_open.store(false, Ordering::Release);
                Ok(Vst3EditorStatus {
                    source: key.source.clone(),
                    filter: key.filter.clone(),
                    open: false,
                    width: None,
                    height: None,
                })
            }
            CtrlResult::Err { message } => Err(rpc_failed(message)),
            other => Err(rpc_failed(format!("unexpected VST3 reply: {other:?}"))),
        }
    }
}

impl Shared {
    fn canonical_roots(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for folder in &self.folders {
            if let Ok(canon) = fs::canonicalize(folder)
                && canon.is_dir()
                && !out.contains(&canon)
            {
                out.push(canon);
            }
        }
        out
    }

    fn lexically_inside_folders(&self, raw: &str) -> bool {
        let path = Path::new(raw);
        if !path.is_absolute()
            || path.components().any(|c| matches!(c, Component::ParentDir))
            || !raw.to_ascii_lowercase().ends_with(".vst3")
        {
            return false;
        }
        self.folders
            .iter()
            .any(|root| path.starts_with(root) && path != root)
    }

    fn resolve_bundle(&self, raw: &str) -> Result<PathBuf, String> {
        if raw.trim().is_empty() || raw.contains('\0') {
            return Err("give a .vst3 bundle path from `isocast vst3 list`".into());
        }
        let path = Path::new(raw);
        if !path.is_absolute() {
            return Err(format!(
                "{raw:?} must be an absolute path from `isocast vst3 list`"
            ));
        }
        if !raw.to_ascii_lowercase().ends_with(".vst3") {
            return Err(format!("{raw:?} must end with `.vst3`"));
        }
        let canon = fs::canonicalize(path)
            .map_err(|err| format!("{raw:?} does not exist or cannot be read: {err}"))?;
        let roots = self.canonical_roots();
        if !roots
            .iter()
            .any(|root| canon.starts_with(root) && canon != *root)
        {
            let allowed = if self.folders.is_empty() {
                "none (ISOCAST_VST3_PATH is empty)".to_string()
            } else {
                self.folders
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            return Err(format!(
                "{raw:?} is outside the allowed VST3 folders ({allowed}); install it there or set \
                 ISOCAST_VST3_PATH before starting isocastd"
            ));
        }
        let meta =
            fs::metadata(&canon).map_err(|err| format!("{raw:?} cannot be inspected: {err}"))?;
        if cfg!(target_os = "macos") {
            if !meta.is_dir() {
                return Err(format!("{raw:?} is not a .vst3 bundle directory"));
            }
        } else if !meta.is_dir() && !meta.is_file() {
            return Err(format!("{raw:?} is not a .vst3 bundle or module file"));
        }
        Ok(strip_verbatim(canon))
    }

    fn has_live_primary(&self, key: &InstanceKey) -> bool {
        self.instances
            .lock()
            .get(key)
            .is_some_and(|i| !i.dead.load(Ordering::Acquire))
    }

    fn is_desired(&self, spec: &Spec) -> bool {
        let key = InstanceKey {
            source: spec.source_id.clone(),
            filter: spec.filter_key.clone(),
        };
        let cid = spec.class_id.as_deref().map(str::to_ascii_uppercase);
        self.desired
            .lock()
            .get(&key)
            .is_some_and(|(p, c)| p == &spec.plugin && *c == cid)
    }

    fn ensure_primary_from_filter(
        self: &Arc<Self>,
        key: &InstanceKey,
        filter: &Vst3Filter,
        retry_crashed: bool,
    ) -> io::Result<Arc<Instance>> {
        let plugin = filter
            .plugin
            .as_deref()
            .filter(|p| !p.trim().is_empty())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "VST3 filter {}/{} has no plugin chosen",
                        key.source, key.filter
                    ),
                )
            })?;
        let spec = Spec {
            source_id: key.source.clone(),
            filter_key: key.filter.clone(),
            plugin: plugin.to_string(),
            class_id: filter.class_id.as_deref().map(str::to_ascii_uppercase),
            plugin_name: filter.plugin_name.clone(),
            sidechain_enabled: filter.sidechain_source.is_some(),
            state: filter.state.clone(),
            controller_state: filter.controller_state.clone(),
            primary: true,
        };
        self.ensure_primary(&spec, retry_crashed)
    }

    fn ensure_primary(
        self: &Arc<Self>,
        spec: &Spec,
        retry_crashed: bool,
    ) -> io::Result<Arc<Instance>> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(io::Error::other("isocastd is shutting down"));
        }
        let bundle = self
            .resolve_bundle(&spec.plugin)
            .map_err(|why| io::Error::new(io::ErrorKind::PermissionDenied, why))?;
        let key = InstanceKey {
            source: spec.source_id.clone(),
            filter: spec.filter_key.clone(),
        };
        let identity = Identity {
            plugin_raw: spec.plugin.clone(),
            bundle_path: bundle.to_string_lossy().into_owned(),
            class_id: spec.class_id.as_deref().map(str::to_ascii_uppercase),
        };

        let _guard = self.spawn_lock.lock();
        let existing = self.instances.lock().get(&key).cloned();
        if let Some(existing) = existing {
            if !existing.dead.load(Ordering::Acquire) && existing.identity == identity {
                return Ok(existing);
            }
            {
                let mut map = self.instances.lock();
                if map.get(&key).is_some_and(|cur| Arc::ptr_eq(cur, &existing)) {
                    map.remove(&key);
                }
            }
            let _ = thread::Builder::new()
                .name("VST3 stop".into())
                .spawn(move || existing.shutdown());
        }
        if !retry_crashed {
            let crashed = self.crashed.lock().get(&key).cloned();
            if let Some((crashed_id, reason)) = crashed
                && crashed_id == identity
            {
                return Err(io::Error::other(format!(
                    "VST3 plugin stopped ({reason}); toggle the filter off and on or open its \
                     interface to restart it"
                )));
            }
        }
        self.crashed.lock().remove(&key);
        let inst = self.spawn_instance(Some(key.clone()), identity.clone(), spec)?;
        self.instances.lock().insert(key, inst.clone());
        Ok(inst)
    }

    fn spawn_secondary(self: &Arc<Self>, spec: &Spec) -> io::Result<Arc<Instance>> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(io::Error::other("isocastd is shutting down"));
        }
        let bundle = self
            .resolve_bundle(&spec.plugin)
            .map_err(|why| io::Error::new(io::ErrorKind::PermissionDenied, why))?;
        let identity = Identity {
            plugin_raw: spec.plugin.clone(),
            bundle_path: bundle.to_string_lossy().into_owned(),
            class_id: spec.class_id.as_deref().map(str::to_ascii_uppercase),
        };
        let inst = self.spawn_instance(None, identity, spec)?;
        let mut list = self.secondaries.lock();
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(&inst));
        Ok(inst)
    }

    fn acquire_permit(self: &Arc<Self>) -> io::Result<HelperPermit> {
        let mut cur = self.active_helpers.load(Ordering::Acquire);
        loop {
            if cur >= MAX_HELPERS {
                return Err(io::Error::other(format!(
                    "at most {MAX_HELPERS} VST3 plugin helpers may run at once"
                )));
            }
            match self.active_helpers.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(HelperPermit(self.clone())),
                Err(next) => cur = next,
            }
        }
    }

    fn spawn_child(&self, exe: &Path) -> io::Result<Child> {
        let mut cmd = Command::new(exe);
        cmd.env_clear();
        for (k, v) in std::env::vars_os() {
            let Some(name) = k.to_str() else { continue };
            #[cfg(unix)]
            let keep = SAFE_ENV.contains(&name);
            #[cfg(windows)]
            let keep = SAFE_ENV.iter().any(|s| s.eq_ignore_ascii_case(name));
            #[cfg(not(any(unix, windows)))]
            let keep = false;
            if keep {
                cmd.env(k, v);
            }
        }
        cmd.current_dir(std::env::temp_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = cmd.spawn()?;
        #[cfg(windows)]
        self.attach_job(&child);
        Ok(child)
    }

    #[cfg(windows)]
    fn attach_job(&self, child: &Child) {
        let job = self.job.get_or_init(|| match WinJob::new() {
            Ok(j) => Some(j),
            Err(err) => {
                isocast_diagnostics::diagnostic!(
                    "warn"; "isocastd: could not create VST3 job object: {err}"
                );
                None
            }
        });
        if let Some(job) = job {
            job.assign(child);
        }
    }

    fn probe_bundle(&self, exe: &Path, bundle: &Path) -> Result<Vec<ProbedClass>, String> {
        let server = Server::bind(false).map_err(|e| format!("IPC bind failed: {e}"))?;
        let init = InitMessage {
            version: PROTOCOL_VERSION,
            token: server.token().to_string(),
            ctrl_endpoint: server.ctrl_endpoint().to_string(),
            audio_endpoint: None,
            mode: InitMode::Probe {
                bundle_path: bundle.to_string_lossy().into_owned(),
            },
        };
        let mut child = self
            .spawn_child(exe)
            .map_err(|e| format!("could not start isocast-vst3: {e}"))?;
        let pid = child.id();
        let Some(stdin) = child.stdin.take() else {
            kill_and_wait(&mut child);
            return Err("missing helper stdin".into());
        };
        let writer = match write_init_async(stdin, &init) {
            Ok(h) => h,
            Err(e) => {
                kill_and_wait(&mut child);
                return Err(format!("could not encode probe init: {e}"));
            }
        };
        let deadline = Instant::now() + PROBE_TIMEOUT;
        let accepted =
            server.accept_while(pid, PROBE_TIMEOUT, || matches!(child.try_wait(), Ok(None)));
        let (mut ctrl, _) = match accepted {
            Ok(pair) => pair,
            Err(e) => {
                let status = child.try_wait().ok().flatten();
                kill_and_wait(&mut child);
                let _ = writer.join();
                return Err(match status {
                    Some(s) => format!("probe exited early ({s})"),
                    None => format!("probe failed to connect: {e}"),
                });
            }
        };
        let _stdin_keep = writer.join().ok().and_then(Result::ok);
        let left = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        let _ = ctrl.set_read_timeout(Some(left));
        let res: io::Result<ProbeResult> = read_json_frame(&mut ctrl);
        drop(_stdin_keep);
        drop(ctrl);
        let status = wait_or_kill(&mut child, EXIT_WAIT);
        match res {
            Ok(ProbeResult::Ok { classes }) => Ok(classes),
            Ok(ProbeResult::Err { message }) => Err(message),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                Err(format!(
                    "probe timed out after {} s",
                    PROBE_TIMEOUT.as_secs()
                ))
            }
            Err(e) => Err(match status {
                Some(s) if !s.success() => format!("probe crashed or exited ({s})"),
                _ => format!("probe failed: {e}"),
            }),
        }
    }

    fn spawn_instance(
        self: &Arc<Self>,
        key: Option<InstanceKey>,
        identity: Identity,
        spec: &Spec,
    ) -> io::Result<Arc<Instance>> {
        let exe = helper_exe()?;
        let permit = self.acquire_permit()?;
        let server = Server::bind(true)?;
        let audio_endpoint = server
            .audio_endpoint()
            .ok_or_else(|| io::Error::other("missing VST3 audio endpoint"))?
            .to_string();
        let title = match &spec.plugin_name {
            Some(name) if !name.is_empty() => format!("{name} — {}", spec.source_id),
            _ => format!("VST3 — {}", spec.source_id),
        };
        let init = InitMessage {
            version: PROTOCOL_VERSION,
            token: server.token().to_string(),
            ctrl_endpoint: server.ctrl_endpoint().to_string(),
            audio_endpoint: Some(audio_endpoint),
            mode: InitMode::Host(HostConfig {
                bundle_path: identity.bundle_path.clone(),
                class_id: identity.class_id.clone(),
                sample_rate: SAMPLE_RATE,
                max_block_size: FRAMES as u32,
                sidechain_enabled: spec.sidechain_enabled,
                state: spec.state.clone(),
                controller_state: spec.controller_state.clone(),
                title,
            }),
        };
        let mut child = self.spawn_child(&exe)?;
        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing VST3 helper stdin"))?;
        let writer = match write_init_async(stdin, &init) {
            Ok(h) => h,
            Err(e) => {
                kill_and_wait(&mut child);
                return Err(e);
            }
        };
        let deadline = Instant::now() + INIT_TIMEOUT;
        let accepted =
            server.accept_while(pid, INIT_TIMEOUT, || matches!(child.try_wait(), Ok(None)));
        let (mut ctrl, audio) = match accepted {
            Ok((c, Some(a))) => (c, a),
            Ok((_, None)) => {
                kill_and_wait(&mut child);
                let _ = writer.join();
                return Err(io::Error::other("missing VST3 audio channel"));
            }
            Err(e) => {
                kill_and_wait(&mut child);
                let _ = writer.join();
                return Err(e);
            }
        };
        let stdin_keep = match writer.join() {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                kill_and_wait(&mut child);
                return Err(e);
            }
            Err(_) => {
                kill_and_wait(&mut child);
                return Err(io::Error::other("VST3 init writer panicked"));
            }
        };
        let left = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        ctrl.set_read_timeout(Some(left))?;
        let first: CtrlMessage = match read_json_frame(&mut ctrl) {
            Ok(msg) => msg,
            Err(e) => {
                drop(stdin_keep);
                let status = child.try_wait().ok().flatten();
                kill_and_wait(&mut child);
                let detail = if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) {
                    format!("timed out after {} s", INIT_TIMEOUT.as_secs())
                } else if let Some(s) = status {
                    format!("exited ({s})")
                } else {
                    e.to_string()
                };
                return Err(io::Error::other(format!(
                    "VST3 helper failed while loading {}: {detail}",
                    identity.bundle_path
                )));
            }
        };
        let (class, latency_samples) = match first {
            CtrlMessage::Ready {
                class,
                latency_samples,
            } => (class, latency_samples.min(MAX_PLUGIN_LATENCY)),
            CtrlMessage::InitFailed { message } => {
                drop(stdin_keep);
                kill_and_wait(&mut child);
                return Err(io::Error::other(message));
            }
            other => {
                drop(stdin_keep);
                kill_and_wait(&mut child);
                return Err(io::Error::other(format!(
                    "unexpected VST3 startup message: {other:?}"
                )));
            }
        };
        ctrl.set_read_timeout(None)?;
        ctrl.set_write_timeout(Some(CTRL_TIMEOUT))?;
        let ctrl_reader = ctrl.try_clone()?;
        let ctrl_shutdown = ctrl.try_clone()?;
        audio.set_read_timeout(Some(AUDIO_TIMEOUT))?;
        audio.set_write_timeout(Some(AUDIO_TIMEOUT))?;
        let audio_shutdown = audio.try_clone()?;

        let initial_state = StateSnapshot {
            state: spec.state.clone(),
            controller_state: spec.controller_state.clone(),
        };
        let inst = Arc::new(Instance {
            shared: Arc::downgrade(self),
            key,
            identity,
            class,
            _permit: permit,
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(Some(stdin_keep)),
            ctrl_writer: Mutex::new(ctrl),
            ctrl_shutdown,
            audio: Mutex::new(audio),
            audio_shutdown,
            audio_claimed: AtomicBool::new(false),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            sync: Mutex::new(SyncState {
                last_setup_state: initial_state.clone(),
                last_helper_state: initial_state,
                sidechain_enabled: spec.sidechain_enabled,
            }),
            latency: AtomicU32::new(latency_samples),
            editor_open: AtomicBool::new(false),
            reset_pending: AtomicBool::new(false),
            stop_when_unclaimed: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            exit_reason: Mutex::new(None),
        });
        let reader_inst = inst.clone();
        if let Err(e) = thread::Builder::new()
            .name("VST3 ctrl".into())
            .spawn(move || reader_inst.read_loop(ctrl_reader))
        {
            inst.kill_now("could not start VST3 control reader".into());
            return Err(e);
        }
        Ok(inst)
    }

    fn record_crash(&self, inst: &Arc<Instance>, reason: &str) {
        let Some(key) = &inst.key else { return };
        {
            let mut map = self.instances.lock();
            if map.get(key).is_some_and(|cur| Arc::ptr_eq(cur, inst)) {
                map.remove(key);
            }
        }
        if !self.stopping.load(Ordering::Acquire) {
            self.crashed
                .lock()
                .insert(key.clone(), (inst.identity.clone(), reason.to_string()));
        }
    }
}

struct HelperPermit(Arc<Shared>);

impl Drop for HelperPermit {
    fn drop(&mut self) {
        self.0.active_helpers.fetch_sub(1, Ordering::AcqRel);
    }
}

struct SyncState {
    last_setup_state: StateSnapshot,
    last_helper_state: StateSnapshot,
    sidechain_enabled: bool,
}

enum SyncAction {
    None,
    ResetToDefault,
    Apply {
        state: Option<StateSnapshot>,
        sidechain: Option<bool>,
    },
}

struct Instance {
    shared: Weak<Shared>,
    key: Option<InstanceKey>,
    identity: Identity,
    class: ProbedClass,
    _permit: HelperPermit,
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    ctrl_writer: Mutex<Channel>,
    ctrl_shutdown: Channel,
    audio: Mutex<Channel>,
    audio_shutdown: Channel,
    audio_claimed: AtomicBool,
    pending: Mutex<HashMap<u64, SyncSender<CtrlResult>>>,
    next_id: AtomicU64,
    sync: Mutex<SyncState>,
    latency: AtomicU32,
    editor_open: AtomicBool,
    reset_pending: AtomicBool,
    stop_when_unclaimed: AtomicBool,
    dead: AtomicBool,
    stopping: AtomicBool,
    exit_reason: Mutex<Option<String>>,
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        self.ctrl_shutdown.shutdown();
        self.audio_shutdown.shutdown();
        self.stdin.lock().take();
        let child = self.child.lock().take();
        if let Some(mut child) = child {
            kill_and_wait(&mut child);
        }
    }
}

impl Instance {
    fn note_helper_state(&self, snap: &StateSnapshot) {
        self.sync.lock().last_helper_state = snap.clone();
    }

    fn plan_sync(&self, setup_state: &StateSnapshot, sidechain_enabled: bool) -> SyncAction {
        let mut s = self.sync.lock();
        let sidechain = (sidechain_enabled != s.sidechain_enabled).then(|| {
            s.sidechain_enabled = sidechain_enabled;
            sidechain_enabled
        });
        let mut state = None;
        if *setup_state != s.last_setup_state {
            s.last_setup_state = setup_state.clone();
            if *setup_state != s.last_helper_state {
                let is_empty =
                    setup_state.state.is_none() && setup_state.controller_state.is_none();
                let had_state = s.last_helper_state.state.is_some()
                    || s.last_helper_state.controller_state.is_some();
                if is_empty && had_state {
                    return SyncAction::ResetToDefault;
                }
                s.last_helper_state = setup_state.clone();
                state = Some(setup_state.clone());
            }
        }
        if state.is_none() && sidechain.is_none() {
            SyncAction::None
        } else {
            SyncAction::Apply { state, sidechain }
        }
    }

    fn read_loop(self: Arc<Self>, mut reader: Channel) {
        let reason = loop {
            match read_json_frame::<_, CtrlMessage>(&mut reader) {
                Ok(CtrlMessage::Reply { id, result }) => {
                    let tx = self.pending.lock().remove(&id);
                    if let Some(tx) = tx {
                        let _ = tx.try_send(result);
                    }
                }
                Ok(CtrlMessage::Event(CtrlEvent::StateChanged(snapshot))) => {
                    self.note_helper_state(&snapshot);
                    if !self.reset_pending.load(Ordering::Acquire)
                        && let (Some(key), Some(shared)) = (&self.key, self.shared.upgrade())
                    {
                        let tx = shared.state_tx.lock().clone();
                        if let Some(tx) = tx {
                            let _ = tx.send(StateSaveMsg {
                                key: key.clone(),
                                identity: self.identity.clone(),
                                snapshot,
                            });
                        }
                    }
                }
                Ok(CtrlMessage::Event(CtrlEvent::EditorClosed)) => {
                    self.editor_open.store(false, Ordering::Release);
                }
                Ok(CtrlMessage::Event(CtrlEvent::LatencyChanged { latency_samples })) => {
                    self.latency
                        .store(latency_samples.min(MAX_PLUGIN_LATENCY), Ordering::Release);
                }
                Ok(CtrlMessage::Ready { .. } | CtrlMessage::InitFailed { .. }) => {}
                Err(err) => break format!("control channel closed: {err}"),
            }
        };
        let was_stopping = self.stopping.load(Ordering::Acquire);
        self.dead.store(true, Ordering::Release);
        self.editor_open.store(false, Ordering::Release);
        self.pending.lock().clear();
        let detail = if let Some(child) = self.child.lock().as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => format!("helper exited ({status})"),
                _ => reason,
            }
        } else {
            reason
        };
        {
            let mut slot = self.exit_reason.lock();
            if slot.is_none() {
                *slot = Some(detail.clone());
            }
        }
        if !was_stopping && let Some(shared) = self.shared.upgrade() {
            shared.record_crash(&self, &detail);
        }
    }

    fn request(&self, cmd: CtrlCommand, timeout: Duration) -> io::Result<CtrlResult> {
        if self.dead.load(Ordering::Acquire) {
            let why = self
                .exit_reason
                .lock()
                .clone()
                .unwrap_or_else(|| "VST3 helper is not running".into());
            return Err(io::Error::other(why));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut pending = self.pending.lock();
            if self.dead.load(Ordering::Acquire) {
                drop(pending);
                let why = self
                    .exit_reason
                    .lock()
                    .clone()
                    .unwrap_or_else(|| "VST3 helper is not running".into());
                return Err(io::Error::other(why));
            }
            pending.insert(id, tx);
        }
        let req = CtrlRequest { id, cmd };
        let sent = {
            let mut w = self.ctrl_writer.lock();
            write_json_frame(&mut *w, &req)
        };
        if let Err(err) = sent {
            self.pending.lock().remove(&id);
            return Err(err);
        }
        match rx.recv_timeout(timeout) {
            Ok(result) => Ok(result),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending.lock().remove(&id);
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "VST3 helper did not answer in time",
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let why = self
                    .exit_reason
                    .lock()
                    .clone()
                    .unwrap_or_else(|| "VST3 helper exited".into());
                Err(io::Error::other(why))
            }
        }
    }

    fn open_editor(&self, title: Option<String>) -> io::Result<(bool, Option<u32>, Option<u32>)> {
        match self.request(CtrlCommand::OpenEditor { title }, CTRL_TIMEOUT)? {
            CtrlResult::Editor {
                open,
                width,
                height,
            } => {
                self.editor_open.store(open, Ordering::Release);
                Ok((open, width, height))
            }
            CtrlResult::Err { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!(
                "unexpected VST3 reply: {other:?}"
            ))),
        }
    }

    fn kill_now(self: &Arc<Self>, reason: String) {
        self.dead.store(true, Ordering::Release);
        self.editor_open.store(false, Ordering::Release);
        {
            let mut slot = self.exit_reason.lock();
            if slot.is_none() {
                *slot = Some(reason.clone());
            }
        }
        self.ctrl_shutdown.shutdown();
        self.audio_shutdown.shutdown();
        self.stdin.lock().take();
        let child = self.child.lock().take();
        if let Some(mut child) = child {
            kill_and_wait(&mut child);
        }
        self.pending.lock().clear();
        if !self.stopping.load(Ordering::Acquire)
            && let Some(shared) = self.shared.upgrade()
        {
            shared.record_crash(self, &reason);
        }
    }

    fn shutdown(&self) {
        if self.stopping.swap(true, Ordering::AcqRel) {
            return;
        }
        if !self.dead.load(Ordering::Acquire) {
            let _ = self.request(CtrlCommand::Shutdown, SHUTDOWN_GRACE);
        }
        self.dead.store(true, Ordering::Release);
        self.editor_open.store(false, Ordering::Release);
        self.ctrl_shutdown.shutdown();
        self.audio_shutdown.shutdown();
        self.stdin.lock().take();
        let child = self.child.lock().take();
        if let Some(mut child) = child {
            let _ = wait_or_kill(&mut child, EXIT_WAIT);
        }
        self.pending.lock().clear();
    }
}

struct EngineProvider(Arc<Shared>);

impl Provider for EngineProvider {
    fn open(&self, spec: &Spec) -> io::Result<Box<dyn Host>> {
        if spec.primary {
            let inst = self.0.ensure_primary(spec, true)?;
            // Wait briefly in case a previous worker thread for this filter is
            // finishing its drop during a quick toggle or engine restart.
            let deadline = Instant::now() + Duration::from_millis(80);
            loop {
                if inst
                    .audio_claimed
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return Ok(Box::new(AudioLease {
                        shared: self.0.clone(),
                        inst,
                        spec: spec.clone(),
                        primary: true,
                    }));
                }
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        let inst = self.0.spawn_secondary(spec)?;
        Ok(Box::new(AudioLease {
            shared: self.0.clone(),
            inst,
            spec: spec.clone(),
            primary: false,
        }))
    }
}

struct AudioLease {
    shared: Arc<Shared>,
    inst: Arc<Instance>,
    spec: Spec,
    primary: bool,
}

impl AudioLease {
    /// Handle an instance cleanly retired by `sync_setup` or `stop_all`:
    /// reattach if the setup still wants this exact `(plugin, class_id)` (for
    /// example after a rapid `A -> B -> A` swap inside one mixer tick), or
    /// return `Ok(false)` to emit a bypassed block without a false crash
    /// warning while the mixer drops this lease.
    fn recover_retired(&mut self) -> io::Result<bool> {
        if !self.primary || self.shared.stopping.load(Ordering::Acquire) {
            return Ok(false);
        }
        if !self.shared.is_desired(&self.spec) {
            return Ok(false);
        }
        let fresh = self.shared.ensure_primary(&self.spec, false)?;
        if Arc::ptr_eq(&fresh, &self.inst) || fresh.stopping.load(Ordering::Acquire) {
            return Ok(false);
        }
        if fresh
            .audio_claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.inst.audio_claimed.store(false, Ordering::Release);
            self.inst = fresh;
            return Ok(true);
        }
        Ok(false)
    }
}

impl Drop for AudioLease {
    fn drop(&mut self) {
        if self.primary {
            self.inst.audio_claimed.store(false, Ordering::Release);
            let retire = self.inst.reset_pending.load(Ordering::Acquire)
                || (self.inst.stop_when_unclaimed.load(Ordering::Acquire)
                    && !self.inst.editor_open.load(Ordering::Acquire));
            if retire {
                if let Some(key) = &self.inst.key {
                    let mut map = self.shared.instances.lock();
                    if map.get(key).is_some_and(|cur| Arc::ptr_eq(cur, &self.inst)) {
                        map.remove(key);
                    }
                }
                self.inst.shutdown();
            }
        } else {
            self.inst.shutdown();
        }
    }
}

impl Host for AudioLease {
    fn initial_latency(&self) -> u32 {
        self.inst.latency.load(Ordering::Acquire)
    }

    fn process(
        &mut self,
        number: u64,
        mut reset: bool,
        samples: &mut Samples,
        sidechain: Option<&Samples>,
    ) -> io::Result<Reply> {
        if self.inst.stopping.load(Ordering::Acquire) {
            if !self.recover_retired()? {
                return Ok(Reply {
                    latency_samples: self.inst.latency.load(Ordering::Acquire),
                    bypassed: true,
                });
            }
            reset = true;
        }
        let res = {
            let mut audio = self.inst.audio.lock();
            write_audio_request(&mut *audio, number, reset, samples, sidechain)
                .and_then(|()| read_audio_reply(&mut *audio, samples))
        };
        match res {
            Ok(meta) if meta.number == number => {
                self.inst
                    .latency
                    .store(meta.latency_samples, Ordering::Release);
                Ok(Reply {
                    latency_samples: meta.latency_samples,
                    bypassed: meta.bypassed,
                })
            }
            Ok(meta) => {
                let why = format!(
                    "mismatched VST3 audio reply block (got {}, expected {number})",
                    meta.number
                );
                self.inst.kill_now(why.clone());
                Err(io::Error::other(why))
            }
            Err(_) if self.inst.stopping.load(Ordering::Acquire) => {
                let _ = self.recover_retired()?;
                Ok(Reply {
                    latency_samples: self.inst.latency.load(Ordering::Acquire),
                    bypassed: true,
                })
            }
            Err(err) => {
                let why = match err.kind() {
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => format!(
                        "timed out processing audio ({} ms)",
                        AUDIO_TIMEOUT.as_millis()
                    ),
                    io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset => {
                        let status = self
                            .inst
                            .child
                            .lock()
                            .as_mut()
                            .and_then(|c| c.try_wait().ok().flatten());
                        match status {
                            Some(s) => format!("helper exited ({s})"),
                            None => "helper exited unexpectedly".to_string(),
                        }
                    }
                    _ => format!("audio I/O failed: {err}"),
                };
                self.inst.kill_now(why.clone());
                Err(io::Error::new(err.kind(), why))
            }
        }
    }

    fn update(&mut self, spec: &Spec) -> io::Result<()> {
        self.spec = spec.clone();
        let snap = StateSnapshot {
            state: spec.state.clone(),
            controller_state: spec.controller_state.clone(),
        };
        let action = if self.inst.reset_pending.swap(false, Ordering::AcqRel) {
            SyncAction::ResetToDefault
        } else {
            self.inst.plan_sync(&snap, spec.sidechain_enabled)
        };
        match action {
            SyncAction::None => Ok(()),
            SyncAction::ResetToDefault => {
                let reopen = self.primary && self.inst.editor_open.load(Ordering::Acquire);
                let old = self.inst.clone();
                if self.primary
                    && let Some(key) = &old.key
                {
                    let mut map = self.shared.instances.lock();
                    if map.get(key).is_some_and(|cur| Arc::ptr_eq(cur, &old)) {
                        map.remove(key);
                    }
                }
                old.shutdown();
                if self.primary {
                    let fresh = self.shared.ensure_primary(spec, true)?;
                    let claimed = fresh
                        .audio_claimed
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok();
                    if reopen {
                        let _ = fresh.open_editor(None);
                    }
                    if claimed {
                        self.inst = fresh;
                    } else {
                        self.inst = self.shared.spawn_secondary(spec)?;
                        self.primary = false;
                    }
                } else {
                    self.inst = self.shared.spawn_secondary(spec)?;
                }
                Ok(())
            }
            SyncAction::Apply { state, sidechain } => {
                if let Some(enabled) = sidechain
                    && let CtrlResult::Err { message } = self
                        .inst
                        .request(CtrlCommand::SetSidechain { enabled }, CTRL_TIMEOUT)?
                {
                    return Err(io::Error::other(message));
                }
                if let Some(snap) = state
                    && let CtrlResult::Err { message } = self
                        .inst
                        .request(CtrlCommand::SetState(snap), CTRL_TIMEOUT)?
                {
                    return Err(io::Error::other(message));
                }
                Ok(())
            }
        }
    }
}

impl Daemon {
    pub(crate) fn vst3_list(&self, params: Vst3ListParams) -> Vst3Plugins {
        self.vst3.list(params, callers::is_local_unrestricted())
    }

    pub(crate) fn vst3_params(&self, target: Vst3Target) -> Result<Vst3ParamsInfo, RpcError> {
        let (key, enabled, filter, _) = self.lookup_vst3_filter(&target.source, &target.filter)?;
        self.vst3
            .params(&key, &filter, enabled, callers::is_local_unrestricted())
    }

    pub(crate) fn vst3_set_param(
        &self,
        params: Vst3SetParamParams,
    ) -> Result<Vst3ParamInfo, RpcError> {
        let (key, enabled, filter, _) = self.lookup_vst3_filter(&params.source, &params.filter)?;
        let (param, identity, snapshot) = self.vst3.set_param(
            &key,
            &filter,
            enabled,
            callers::is_local_unrestricted(),
            params.param_id,
            params.value,
        )?;
        self.persist_vst3_state(&key, &identity, &snapshot, true)?;
        Ok(param)
    }

    pub(crate) fn vst3_open_editor(
        &self,
        target: Vst3Target,
    ) -> Result<Vst3EditorStatus, RpcError> {
        if !callers::is_local_owner() {
            return Err(RpcError {
                code: RpcError::NOT_PERMITTED,
                message: "opening a VST3 plugin window is only allowed on the engine's computer"
                    .into(),
            });
        }
        let (key, _, filter, source_label) =
            self.lookup_vst3_filter(&target.source, &target.filter)?;
        let plugin_label = filter
            .plugin_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                filter
                    .plugin
                    .as_deref()
                    .and_then(|p| Path::new(p).file_stem())
                    .and_then(|s| s.to_str())
            })
            .unwrap_or("VST3");
        let title = format!("{plugin_label} — {source_label}");
        self.vst3.open_editor(&key, &filter, title)
    }

    pub(crate) fn vst3_close_editor(
        &self,
        target: Vst3Target,
    ) -> Result<Vst3EditorStatus, RpcError> {
        if !callers::is_local_owner() {
            return Err(RpcError {
                code: RpcError::NOT_PERMITTED,
                message: "closing a VST3 plugin window is only allowed on the engine's computer"
                    .into(),
            });
        }
        let (key, _, _, _) = self.lookup_vst3_filter(&target.source, &target.filter)?;
        self.vst3.close_editor(&key)
    }

    pub(crate) fn sync_vst3(&self) {
        let setup = self.state.read().setup.clone();
        self.vst3.sync_setup(setup.as_ref());
    }

    fn lookup_vst3_filter(
        &self,
        source_id: &str,
        filter_key: &str,
    ) -> Result<(InstanceKey, bool, Vst3Filter, String), RpcError> {
        let state = self.state.read();
        let Some(setup) = &state.setup else {
            return Err(RpcError {
                code: RpcError::WRONG_STATE,
                message: "no setup is loaded".into(),
            });
        };
        let Some(source) = setup.sources.iter().find(|s| s.id == source_id) else {
            let valid: Vec<&str> = setup
                .sources
                .iter()
                .filter(|s| {
                    s.audio_filters
                        .iter()
                        .any(|f| matches!(f.kind, AudioFilterKind::Vst3(_)))
                })
                .map(|s| s.id.as_str())
                .collect();
            let hint = if valid.is_empty() {
                "no sources have a vst3 audio filter".to_string()
            } else {
                format!("sources with vst3 filters: {}", valid.join(", "))
            };
            return Err(RpcError {
                code: RpcError::INVALID_PARAMS,
                message: format!("params.source: unknown source {source_id:?} ({hint})"),
            });
        };
        let Some(filter) = source.audio_filters.iter().find(|f| f.key() == filter_key) else {
            let valid: Vec<&str> = source
                .audio_filters
                .iter()
                .filter(|f| matches!(f.kind, AudioFilterKind::Vst3(_)))
                .map(|f| f.key())
                .collect();
            let hint = if valid.is_empty() {
                "this source has no vst3 audio filters".to_string()
            } else {
                format!("valid: {}", valid.join(", "))
            };
            return Err(RpcError {
                code: RpcError::INVALID_PARAMS,
                message: format!(
                    "params.filter: {filter_key:?} is not on source {source_id:?} ({hint})"
                ),
            });
        };
        let AudioFilterKind::Vst3(vst3) = &filter.kind else {
            return Err(RpcError {
                code: RpcError::INVALID_PARAMS,
                message: format!(
                    "params.filter: {filter_key:?} on source {source_id:?} is kind {:?}, not \
                     \"vst3\"",
                    filter.kind.label()
                ),
            });
        };
        let label = source
            .name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&source.id)
            .to_string();
        Ok((
            InstanceKey {
                source: source.id.clone(),
                filter: filter.key().to_string(),
            },
            filter.enabled,
            vst3.clone(),
            label,
        ))
    }

    fn persist_vst3_state(
        &self,
        key: &InstanceKey,
        identity: &Identity,
        snapshot: &StateSnapshot,
        live: bool,
    ) -> Result<(), RpcError> {
        for attempt in 0..STATE_SAVE_RETRIES {
            let (revision, mut setup) = {
                let state = self.state.read();
                let Some(setup) = state.setup.clone() else {
                    return Ok(());
                };
                (state.revision, setup)
            };
            let Some(vst3) = setup
                .sources
                .iter_mut()
                .find(|s| s.id == key.source)
                .and_then(|s| s.audio_filters.iter_mut().find(|f| f.key() == key.filter))
                .and_then(|f| match &mut f.kind {
                    AudioFilterKind::Vst3(v) => Some(v),
                    _ => None,
                })
            else {
                return Ok(());
            };
            if !identity.matches_filter(vst3) {
                return Ok(());
            }
            if vst3.state == snapshot.state && vst3.controller_state == snapshot.controller_state {
                return Ok(());
            }
            vst3.state = snapshot.state.clone();
            vst3.controller_state = snapshot.controller_state.clone();
            let _allow = SavingState::enter(&key.source, &key.filter, snapshot);
            match self.apply(ApplyParams {
                message: None,
                by: None,
                revision,
                change: Change::Setup(Box::new(setup)),
                live,
            }) {
                Ok(_) => return Ok(()),
                Err(err)
                    if err.code == RpcError::WRONG_STATE && attempt + 1 < STATE_SAVE_RETRIES =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}

fn rpc_failed(err: impl std::fmt::Display) -> RpcError {
    RpcError {
        code: RpcError::FAILED,
        message: err.to_string(),
    }
}

fn write_init_async(
    mut stdin: ChildStdin,
    init: &InitMessage,
) -> io::Result<JoinHandle<io::Result<ChildStdin>>> {
    let mut line =
        serde_json::to_vec(init).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push(b'\n');
    thread::Builder::new()
        .name("VST3 init".into())
        .spawn(move || {
            stdin.write_all(&line)?;
            stdin.flush()?;
            Ok(stdin)
        })
}

fn kill_and_wait(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn wait_or_kill(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                return child.wait().ok();
            }
        }
    }
}

/// Locate the trusted `isocast-vst3` helper binary: first beside `isocastd`,
/// and on macOS also in the outer `Isocast.app/Contents/MacOS/` when `isocastd`
/// runs from `Contents/Helpers/Isocast Engine.app/Contents/MacOS/isocastd`.
fn helper_exe() -> io::Result<PathBuf> {
    let self_exe = std::env::current_exe()?;
    let name = if cfg!(windows) {
        "isocast-vst3.exe"
    } else {
        "isocast-vst3"
    };
    #[cfg(target_os = "macos")]
    let candidates = {
        let mut list = vec![self_exe.with_file_name(name)];
        if let Some(outer) = outer_macos_bundle_helper(&self_exe, name) {
            list.push(outer);
        }
        list
    };
    #[cfg(not(target_os = "macos"))]
    let candidates = vec![self_exe.with_file_name(name)];
    let Some(exe) = candidates
        .into_iter()
        .find(|p| fs::symlink_metadata(p).is_ok())
    else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "install isocast-vst3 beside isocastd",
        ));
    };
    let meta = fs::symlink_metadata(&exe)?;
    if !meta.is_file() {
        return Err(io::Error::other("untrusted isocast-vst3 installation"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let self_meta = fs::metadata(&self_exe)?;
        if (meta.uid() != self_meta.uid() && meta.uid() != 0) || meta.mode() & 0o6022 != 0 {
            return Err(io::Error::other("untrusted isocast-vst3 installation"));
        }
    }
    Ok(exe)
}

#[cfg(target_os = "macos")]
fn outer_macos_bundle_helper(self_exe: &Path, name: &str) -> Option<PathBuf> {
    // <App>.app/Contents/Helpers/<Engine>.app/Contents/MacOS/isocastd
    let macos = self_exe.parent()?;
    let inner_contents = macos.parent()?;
    let inner_app = inner_contents.parent()?;
    let helpers = inner_app.parent()?;
    let outer_contents = helpers.parent()?;
    if macos.file_name()? == "MacOS"
        && inner_contents.file_name()? == "Contents"
        && inner_app.extension()? == "app"
        && helpers.file_name()? == "Helpers"
        && outer_contents.file_name()? == "Contents"
    {
        Some(outer_contents.join("MacOS").join(name))
    } else {
        None
    }
}

fn configured_folders() -> Vec<PathBuf> {
    if let Some(raw) = std::env::var_os("ISOCAST_VST3_PATH") {
        let mut out = Vec::new();
        for path in std::env::split_paths(&raw) {
            if !path.as_os_str().is_empty() && !out.contains(&path) {
                out.push(path);
            }
        }
        return out;
    }
    default_folders()
}

fn default_folders() -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(target_os = "macos")]
    {
        out.push(PathBuf::from("/Library/Audio/Plug-Ins/VST3"));
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            out.push(PathBuf::from(home).join("Library/Audio/Plug-Ins/VST3"));
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            out.push(PathBuf::from(home).join(".vst3"));
        }
        out.push(PathBuf::from("/usr/lib/vst3"));
        out.push(PathBuf::from("/usr/local/lib/vst3"));
    }
    #[cfg(windows)]
    {
        if let Some(common) = std::env::var_os("CommonProgramFiles").filter(|v| !v.is_empty()) {
            out.push(PathBuf::from(common).join("VST3"));
        } else if let Some(pf) = std::env::var_os("ProgramFiles").filter(|v| !v.is_empty()) {
            out.push(PathBuf::from(pf).join("Common Files").join("VST3"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            out.push(
                PathBuf::from(local)
                    .join("Programs")
                    .join("Common")
                    .join("VST3"),
            );
        }
    }
    out
}

fn discover_bundles(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut visited_dirs = HashSet::new();
    let mut seen_bundles = HashSet::new();
    for root in roots {
        walk_dir(
            root,
            roots,
            0,
            &mut visited_dirs,
            &mut seen_bundles,
            &mut found,
        );
    }
    found.sort();
    found
}

fn walk_dir(
    dir: &Path,
    roots: &[PathBuf],
    depth: usize,
    visited_dirs: &mut HashSet<PathBuf>,
    seen_bundles: &mut HashSet<PathBuf>,
    found: &mut Vec<PathBuf>,
) {
    if depth > MAX_SCAN_DEPTH || found.len() >= MAX_SCAN_BUNDLES {
        return;
    }
    if !visited_dirs.insert(dir.to_path_buf()) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for path in paths {
        if found.len() >= MAX_SCAN_BUNDLES {
            break;
        }
        let is_vst3 = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("vst3"));
        let Ok(canon) = fs::canonicalize(&path) else {
            continue;
        };
        if !roots.iter().any(|r| canon.starts_with(r) && canon != *r) {
            // Skip symlinks pointing outside the allowed VST3 folders.
            continue;
        }
        let Ok(meta) = fs::metadata(&canon) else {
            continue;
        };
        if is_vst3 {
            let valid = if cfg!(target_os = "macos") {
                meta.is_dir()
            } else {
                meta.is_dir() || meta.is_file()
            };
            if valid && seen_bundles.insert(canon.clone()) {
                found.push(canon);
            }
            // Do not recurse inside a `.vst3` bundle directory.
        } else if meta.is_dir() {
            walk_dir(&canon, roots, depth + 1, visited_dirs, seen_bundles, found);
        }
    }
}

fn mtime_ns(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

fn bundle_stamp(bundle: &Path) -> Stamp {
    let top = fs::metadata(bundle).ok();
    let top_mtime = top.as_ref().map_or(0, mtime_ns);
    if let Some(meta) = &top
        && meta.is_file()
    {
        return Stamp {
            mtime_ns: top_mtime,
            bin_mtime_ns: top_mtime,
            bin_len: meta.len(),
        };
    }
    let stem = bundle.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let bin_dir = if cfg!(target_os = "macos") {
        bundle.join("Contents/MacOS")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        bundle.join("Contents/x86_64-linux")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        bundle.join("Contents/aarch64-linux")
    } else if cfg!(all(windows, target_arch = "x86_64")) {
        bundle.join("Contents/x86_64-win")
    } else if cfg!(all(windows, target_arch = "aarch64")) {
        bundle.join("Contents/arm64-win")
    } else {
        bundle.join("Contents")
    };
    let mut best_mtime = 0u128;
    let mut total_len = 0u64;
    if let Ok(entries) = fs::read_dir(&bin_dir) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata()
                && meta.is_file()
            {
                best_mtime = best_mtime.max(mtime_ns(&meta));
                total_len = total_len.saturating_add(meta.len());
            }
        }
    } else if !stem.is_empty()
        && let Ok(meta) = fs::metadata(bin_dir.join(stem))
    {
        best_mtime = mtime_ns(&meta);
        total_len = meta.len();
    }
    Stamp {
        mtime_ns: top_mtime,
        bin_mtime_ns: best_mtime,
        bin_len: total_len,
    }
}

fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(s) = path.to_str()
        && let Some(rest) = s.strip_prefix(r"\\?\")
        && rest.len() >= 3
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && &rest.as_bytes()[1..3] == b":\\"
    {
        return PathBuf::from(rest);
    }
    path
}

fn load_cache(path: &Path) -> Option<Cache> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() > 8 * 1024 * 1024 {
        return None;
    }
    let cache: Cache = serde_json::from_slice(&bytes).ok()?;
    (cache.version == CACHE_VERSION).then_some(cache)
}

fn save_cache(path: &Path, cache: &Cache) {
    let Ok(bytes) = serde_json::to_vec(cache) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("vst3-cache.tmp.{}", std::process::id()));
    if fs::write(&tmp, bytes).is_ok() {
        if fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

fn to_plugin_info(path: &str, class: ProbedClass) -> Vst3PluginInfo {
    Vst3PluginInfo {
        path: path.to_string(),
        class_id: class.class_id,
        name: class.name,
        vendor: class.vendor,
        version: class.version,
        subcategories: class.subcategories,
        main_inputs: class.main_inputs,
        main_outputs: class.main_outputs,
        sidechain_inputs: class.sidechain_inputs,
        has_sidechain: class.has_sidechain,
    }
}

fn to_param_info(p: ParamInfo) -> Vst3ParamInfo {
    Vst3ParamInfo {
        id: p.id,
        title: p.title,
        short_title: p.short_title,
        units: p.units,
        value: p.value,
        default_value: p.default_value,
        display: p.display,
        step_count: p.step_count,
        automatable: p.automatable,
        read_only: p.read_only,
        is_bypass: p.is_bypass,
        is_list: p.is_list,
        hidden: p.hidden,
    }
}

#[cfg(windows)]
struct WinJob(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl WinJob {
    fn new() -> io::Result<Self> {
        use std::os::windows::io::FromRawHandle;
        use std::ptr::null;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        // SAFETY: create an unnamed, non-inheritable job object.
        let handle = unsafe { CreateJobObjectW(null(), null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `handle` is a newly created valid job object handle.
        let owned = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) };
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `info` is initialized with the exact size expected by `JobObjectExtendedLimitInformation`.
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(owned))
    }

    fn assign(&self, child: &Child) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        // SAFETY: both handles are live for the duration of this call.
        let _ = unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), child.as_raw_handle()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_protocol::AudioFilter;

    fn setup_with_vst3(filter: Vst3Filter) -> Setup {
        let mut setup = Setup::quick(&["test-pattern".into()]).unwrap();
        setup.sources[0].audio_filters.push(AudioFilter {
            id: Some("comp".into()),
            enabled: true,
            kind: AudioFilterKind::Vst3(filter),
            unknown: Default::default(),
        });
        setup
    }

    #[test]
    fn resolve_bundle_and_discovery_reject_escapes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("vst3");
        let outside = tmp.path().join("outside");
        let good = root.join("Vendor/Good.vst3");
        let evil = outside.join("Evil.vst3");
        fs::create_dir_all(&good).unwrap();
        fs::create_dir_all(&evil).unwrap();
        #[cfg(unix)]
        {
            let link = root.join("Link.vst3");
            std::os::unix::fs::symlink(&evil, &link).unwrap();
            let mgr = Manager::with_folders(vec![root.clone()]);
            assert!(mgr.0.resolve_bundle(link.to_str().unwrap()).is_err());
        }
        let mgr = Manager::with_folders(vec![root.clone()]);
        assert!(mgr.0.resolve_bundle(good.to_str().unwrap()).is_ok());
        assert!(mgr.0.resolve_bundle(evil.to_str().unwrap()).is_err());
        assert!(mgr.0.resolve_bundle("relative.vst3").is_err());
        let found = discover_bundles(&mgr.0.canonical_roots());
        assert_eq!(found, vec![fs::canonicalize(&good).unwrap()]);
    }

    #[test]
    fn restricted_caller_cannot_pick_plugin_or_inject_raw_state() {
        let base = setup_with_vst3(Vst3Filter {
            plugin: Some("/Library/Audio/Plug-Ins/VST3/Comp.vst3".into()),
            class_id: Some("0123456789ABCDEF0123456789ABCDEF".into()),
            state: Some("AQID".into()),
            ..Default::default()
        });
        // Changing sidechain or disabling is allowed.
        let mut sc = setup_with_vst3(Vst3Filter {
            plugin: Some("/Library/Audio/Plug-Ins/VST3/Comp.vst3".into()),
            class_id: Some("0123456789abcdef0123456789abcdef".into()),
            sidechain_source: Some("mic".into()),
            state: Some("AQID".into()),
            ..Default::default()
        });
        sc.sources[0].audio_filters[0].enabled = false;
        assert!(check_restricted_setup(&sc, Some(&base)).is_ok());

        // Switching plugin or class_id is refused.
        let swapped = setup_with_vst3(Vst3Filter {
            plugin: Some("/Library/Audio/Plug-Ins/VST3/Other.vst3".into()),
            ..Default::default()
        });
        assert_eq!(
            check_restricted_setup(&swapped, Some(&base))
                .unwrap_err()
                .code,
            RpcError::NOT_PERMITTED
        );

        // Injecting raw state is refused unless guarded by SavingState.
        let raw_state = setup_with_vst3(Vst3Filter {
            plugin: Some("/Library/Audio/Plug-Ins/VST3/Comp.vst3".into()),
            class_id: Some("0123456789ABCDEF0123456789ABCDEF".into()),
            state: Some("BAUG".into()),
            ..Default::default()
        });
        assert_eq!(
            check_restricted_setup(&raw_state, Some(&base))
                .unwrap_err()
                .code,
            RpcError::NOT_PERMITTED
        );
        let snap = StateSnapshot {
            state: Some("BAUG".into()),
            controller_state: None,
        };
        let _guard = SavingState::enter(&base.sources[0].id, "comp", &snap);
        assert!(check_restricted_setup(&raw_state, Some(&base)).is_ok());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resolves_outer_macos_bundle_helper() {
        let p = Path::new(
            "/Applications/Isocast.app/Contents/Helpers/Isocast Engine.app/Contents/MacOS/Isocast Engine",
        );
        assert_eq!(
            outer_macos_bundle_helper(p, "isocast-vst3"),
            Some(PathBuf::from(
                "/Applications/Isocast.app/Contents/MacOS/isocast-vst3"
            ))
        );
        assert_eq!(
            outer_macos_bundle_helper(Path::new("/usr/local/bin/isocastd"), "isocast-vst3"),
            None
        );
    }
}
