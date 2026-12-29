//! Profile registration and action dispatch. Nothing runs on the media tick;
//! native callbacks only send edges to one worker. Holds overlay the setup in
//! memory, so a crash/restart never saves a momentary unmute into the profile.

use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use base64::Engine;
#[cfg(any(target_os = "macos", windows))]
use isocast_engine::hotkeys::GlobalHotkeys;
use isocast_engine::hotkeys::{Edge, Key};
use isocast_protocol::Setup;
use isocast_protocol::api::{
    ApplyParams, Event, Method, Request, RpcError, SnapshotParams, StreamStartParams,
};
use isocast_protocol::caller::Caller;
use isocast_protocol::change::Change;
use isocast_protocol::cover::CoverParams;
use isocast_protocol::hotkeys::{
    self, Arguments, Binding, Bindings, Chord, Hotkeys, InputParams, InputSource, Phase,
    Registration, SetParams,
};
use isocast_protocol::library::LibrarySwitchParams;
use isocast_protocol::zoom::MouseZoomParams;
use serde_json::{Value, json};

use crate::{Daemon, State, failed};

#[derive(Default)]
struct Registered {
    identity: (Option<String>, Option<String>),
    bindings: Bindings,
    registrations: Vec<Registration>,
    generation: u64,
    config: hotkeys::Config,
    warnings: Vec<String>,
    pending: bool,
    /// The last attempt failed transiently, so an explicit identical
    /// resubmission may retry it. Denials and completed/partial bindings stay
    /// false, and routine refreshes never retry on their own.
    retryable: bool,
}

/// Only a settled transient failure is retried, and only when a caller
/// explicitly resubmits the same configuration. Pending work is never
/// duplicated; denials and successful/partial bindings are not retryable.
fn identical_retry_due(registered: &Registered) -> bool {
    registered.retryable && !registered.pending
}

#[derive(Default)]
pub(crate) struct HotkeyRuntime {
    refresh: Mutex<()>,
    registered: Mutex<Registered>,
    sender: OnceLock<mpsc::SyncSender<Input>>,
    /// The cover's keys have a queue and worker of their own: hiding what
    /// viewers see can't wait for a stream to start or a library to switch.
    urgent: OnceLock<mpsc::SyncSender<Input>>,
    // A lost edge invalidates only the queue it was destined for.
    overflow: Arc<AtomicBool>,
    urgent_overflow: Arc<AtomicBool>,
    /// Set when a `cover.on` press could not be queued (or raced overflow),
    /// so the urgent worker never drops it and commits Cover on.
    pending_cover_on: Arc<AtomicBool>,
    /// Mirrors `registered.generation` so native callbacks can ignore stale
    /// `cover.on` edges without taking `registered`.
    current_generation: Arc<AtomicU64>,
    #[cfg(windows)]
    native: isocast_platform_windows::hotkeys::WindowsHotkeys,
    #[cfg(target_os = "linux")]
    daemon: OnceLock<std::sync::Weak<Daemon>>,
}

enum Input {
    /// A key edge, its source, owner, time, the plugin whose request sent
    /// it (`hotkeys_input`), if one did: its action is then checked as that
    /// plugin's request (#103), the caller who sent it: its action runs
    /// as that caller (a network caller's is held to its policy, and its
    /// changes carry its name; decision 25), and any envelope `by` author
    /// label from the request. Native keys are local.
    Key(
        Edge,
        InputSource,
        u64,
        Instant,
        Option<Arc<crate::plugins::Scope>>,
        Caller,
        Option<String>,
    ),
    Disconnect(u64),
}

/// Match the two delivery paths, not two intentional presses on one path.
/// Times are stamped when enqueued, before a slow action can delay the worker.
const DEDUPE_WINDOW: Duration = Duration::from_millis(100);
type PressToken = (u64, String, InputSource, u64);

struct RecentPress {
    token: PressToken,
    at: Instant,
    id: u64,
    paired: bool,
}

#[derive(Default)]
struct Presses {
    down: HashMap<PressToken, u64>,
    active: HashSet<u64>,
    recent: VecDeque<RecentPress>,
    next: u64,
    generation: u64,
}

impl Presses {
    fn press(&mut self, token: PressToken, at: Instant) -> Option<u64> {
        if self.generation != token.0 {
            self.down.clear();
            self.active.clear();
            self.recent.clear();
            self.generation = token.0;
        }
        if self.down.contains_key(&token) {
            return None;
        }
        self.recent
            .retain(|p| at.saturating_duration_since(p.at) <= DEDUPE_WINDOW);
        if let Some(previous) = self.recent.iter_mut().find(|p| {
            !p.paired && p.token.0 == token.0 && p.token.1 == token.1 && p.token.2 != token.2
        }) {
            previous.paired = true;
            self.down.insert(token, previous.id);
            return None;
        }
        self.next += 1;
        let id = self.next;
        self.down.insert(token.clone(), id);
        self.active.insert(id);
        self.recent.push_back(RecentPress {
            token,
            at,
            id,
            paired: false,
        });
        // A bounded history even under input bursts; holds live separately.
        if self.recent.len() > 256 {
            self.recent.pop_front();
        }
        Some(id)
    }

    fn release(&mut self, token: &PressToken) -> Option<u64> {
        let id = self.down.remove(token)?;
        self.down.retain(|_, stroke| *stroke != id);
        self.active.remove(&id).then_some(id)
    }

    fn disconnect(&mut self, owner: u64) -> Vec<u64> {
        let ids: HashSet<_> = self
            .down
            .iter()
            .filter(|(token, _)| token.3 == owner)
            .map(|(_, id)| *id)
            .collect();
        self.down.retain(|_, id| !ids.contains(id));
        ids.into_iter()
            .filter(|id| self.active.remove(id))
            .collect()
    }
}

/// Focused push keys belong to the socket delivering them. Losing a client
/// releases them, even when its window never got to send key-up/blur.
pub(crate) struct FocusedConnection<'a> {
    daemon: &'a Daemon,
    pub(crate) id: u64,
}

impl Drop for FocusedConnection<'_> {
    fn drop(&mut self) {
        if let Some(sender) = self.daemon.hotkeys.sender.get() {
            match sender.try_send(Input::Disconnect(self.id)) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    self.daemon.hotkeys.overflow.store(true, Ordering::Release);
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    self.daemon.clear_hotkey_holds();
                }
            }
        }
    }
}

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError {
        code: RpcError::INVALID_PARAMS,
        message: message.into(),
    }
}

impl State {
    /// Push-to-mute wins over simultaneous push-to-talk on the same source.
    pub(crate) fn held_sources(&self) -> BTreeMap<String, bool> {
        let mut result = BTreeMap::new();
        for (source, mute) in self.hotkey_holds.values() {
            if !self
                .setup
                .as_ref()
                .is_some_and(|setup| setup.source(source).is_some_and(|s| s.kind.has_audio()))
            {
                continue;
            }
            result
                .entry(source.clone())
                .and_modify(|v| *v |= *mute)
                .or_insert(*mute);
        }
        result
    }

    pub(crate) fn prune_hotkey_holds(&mut self) {
        let setup = &self.setup;
        self.hotkey_holds.retain(|_, (id, _)| {
            setup
                .as_ref()
                .is_some_and(|s| s.source(id).is_some_and(|source| source.kind.has_audio()))
        });
    }

    pub(crate) fn with_hotkey_holds<'a>(&self, setup: &'a Setup) -> std::borrow::Cow<'a, Setup> {
        if self.hotkey_holds.is_empty() {
            return std::borrow::Cow::Borrowed(setup);
        }
        let mut setup = setup.clone();
        for (id, mute) in self.held_sources() {
            if let Some(source) = setup.sources.iter_mut().find(|s| s.id == id) {
                source.audio.muted = mute;
            }
        }
        std::borrow::Cow::Owned(setup)
    }
}

impl Daemon {
    pub(crate) fn focused_connection(&self) -> FocusedConnection<'_> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        FocusedConnection {
            daemon: self,
            id: NEXT.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub(crate) fn start_hotkeys(self: &Arc<Self>) {
        // Before `sender`: refresh_hotkeys starts once `sender` is set.
        #[cfg(target_os = "linux")]
        let _ = self.hotkeys.daemon.set(Arc::downgrade(self));
        let _ = self.hotkeys.urgent.get_or_init(|| self.hotkey_worker(true));
        let _ = self
            .hotkeys
            .sender
            .get_or_init(|| self.hotkey_worker(false));
    }

    /// A thread firing the bindings whose edges it is sent, in order.
    fn hotkey_worker(self: &Arc<Self>, urgent: bool) -> mpsc::SyncSender<Input> {
        let overflow = if urgent {
            self.hotkeys.urgent_overflow.clone()
        } else {
            self.hotkeys.overflow.clone()
        };
        let pending_cover_on = self.hotkeys.pending_cover_on.clone();
        let name = if urgent { "cover hotkeys" } else { "hotkeys" };
        let (tx, rx) = mpsc::sync_channel(256);
        let weak = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let mut pressed = Presses::default();
                while let Ok(input) = rx.recv() {
                    let Some(daemon) = weak.upgrade() else {
                        break;
                    };
                    let step = isocast_diagnostics::contain(name, || {
                        daemon.handle_hotkey_input(
                            urgent,
                            &overflow,
                            &pending_cover_on,
                            &rx,
                            &mut pressed,
                            input,
                        );
                    });
                    if let Err(message) = step {
                        pressed = Presses::default();
                        if !urgent {
                            let _ = isocast_diagnostics::contain("hotkey hold cleanup", || {
                                daemon.clear_hotkey_holds();
                            });
                        }
                        daemon.worker_failed(message);
                    }
                    if urgent && pending_cover_on.swap(false, Ordering::AcqRel) {
                        daemon.contain("cover hotkey commit", || {
                            daemon.set_cover(crate::cover::Ask::On, None);
                        });
                    }
                }
            });
        if let Err(err) = spawned {
            isocast_diagnostics::diagnostic!(
                "error";
                "isocastd: could not start {name} worker: {err}"
            );
        }
        tx
    }

    fn handle_hotkey_input(
        self: &Arc<Self>,
        urgent: bool,
        overflow: &AtomicBool,
        pending_cover_on: &AtomicBool,
        rx: &mpsc::Receiver<Input>,
        pressed: &mut Presses,
        input: Input,
    ) {
        if overflow.swap(false, Ordering::AcqRel) {
            let mut need_cover_on = urgent && pending_cover_on.swap(false, Ordering::AcqRel);
            if urgent {
                let (cur_gen, cover_ons): (u64, HashSet<String>) = {
                    let registered = self.hotkeys.registered.lock();
                    (
                        registered.generation,
                        registered
                            .bindings
                            .iter()
                            .filter(|(_, b)| is_cover_on(b))
                            .map(|(id, _)| id.clone())
                            .collect(),
                    )
                };
                for item in std::iter::once(input).chain(rx.try_iter()) {
                    if let Input::Key(edge, _, _, _, plugin, _, _) = item
                        && edge.phase == Phase::Press
                        && edge.generation == cur_gen
                        && cover_ons.contains(&edge.binding)
                        && plugin.as_ref().is_none_or(|s| {
                            s.method_refusal("hotkeys_input").is_none()
                                && s.method_refusal("cover").is_none()
                        })
                    {
                        need_cover_on = true;
                    }
                }
                need_cover_on |= pending_cover_on.swap(false, Ordering::AcqRel);
            } else {
                for _ in rx.try_iter() {}
            }
            *pressed = Presses::default();
            let message = if urgent {
                if need_cover_on {
                    self.set_cover(crate::cover::Ask::On, None);
                    "cover hotkey input queue overflowed; pending cover actions cancelled, Cover kept on"
                } else {
                    "cover hotkey input queue overflowed; pending cover actions cancelled"
                }
            } else {
                self.clear_hotkey_holds();
                "hotkey input queue overflowed; pending actions cancelled and push keys released"
            };
            self.publish(Event::Warning {
                message: message.into(),
            });
            return;
        }
        let (edge, source, owner, at, plugin, caller, request_by) = match input {
            Input::Key(edge, source, owner, at, plugin, caller, request_by) => {
                (edge, source, owner, at, plugin, caller, request_by)
            }
            Input::Disconnect(owner) => {
                let released = pressed.disconnect(owner);
                let mut state = self.state.lock();
                let count = state.hotkey_holds.len();
                for id in released {
                    state.hotkey_holds.remove(&format!("press:{id}"));
                }
                let changed = count != state.hotkey_holds.len();
                if changed
                    && let (Some(engine), Some(setup)) = (&state.engine, &state.setup)
                    && let Err(message) =
                        engine.update(&state.with_hotkey_holds(setup), state.revision)
                {
                    eprintln!("isocastd: releasing disconnected push keys: {message}");
                }
                drop(state);
                if changed {
                    self.mic_watch_sync();
                }
                return;
            }
        };
        let binding = {
            let registered = self.hotkeys.registered.lock();
            if registered.generation != edge.generation {
                return;
            }
            registered.bindings.get(&edge.binding).cloned()
        };
        let Some(binding) = binding else {
            return;
        };
        if urgent
            && pending_cover_on.load(Ordering::Acquire)
            && edge.phase == Phase::Press
            && is_cover(&binding)
            && !is_cover_on(&binding)
        {
            // A newer `cover.on` is already waiting; do not uncover ahead of it.
            return;
        }
        // Always let a held push-key release even after a plugin is revoked,
        // so a revoked plugin can never strand a hot microphone.
        let release_hold = edge.phase == Phase::Release && binding.hold();
        let result = if !release_hold
            && let Some(scope) = &plugin
            && let Some(message) = scope
                .method_refusal("hotkeys_input")
                .or_else(|| plugin_action_refusal(scope, &binding.action))
        {
            // Refused before `pressed.press` so a denied plugin press cannot
            // suppress a real global press in the dedup window.
            Err(RpcError {
                code: RpcError::NOT_PERMITTED,
                message,
            })
        } else {
            let token = (edge.generation, edge.binding.clone(), source, owner);
            let stroke = match edge.phase {
                Phase::Press => pressed.press(token, at),
                Phase::Release => pressed.release(&token).filter(|_| binding.hold()),
            };
            let Some(stroke) = stroke else {
                return;
            };
            let hold_id = format!("press:{stroke}");
            let _caller = plugin.as_ref().map(crate::PluginCaller::set);
            // Every path an action takes (methods, setup patches,
            // library switches) sees who pressed it.
            let _entered = crate::callers::enter(caller.clone());
            let _request_by = crate::callers::enter_request_by(request_by);
            self.fire_hotkey(&hold_id, &binding, edge.phase, None)
        };
        if let Err(error) = &result {
            self.note_refusal(&caller, &format!("hotkey {}", binding.action), error);
        }
        let error = result.err().map(|e| {
            let field = if e.message.starts_with("args") || e.message.starts_with("action:") {
                ""
            } else {
                "action: "
            };
            hotkeys::bounded(
                &format!("hotkeys.{}.{field}{}", edge.binding, e.message),
                8192,
            )
        });
        if let Some(message) = &error {
            self.publish(Event::Warning {
                message: format!("hotkeys.{} ({}): {message}", edge.binding, binding.action),
            });
        }
        self.publish(Event::HotkeyFired {
            binding: edge.binding,
            action: binding.action,
            source,
            phase: edge.phase,
            error,
        });
    }

    pub(crate) fn refresh_hotkeys(&self) {
        self.refresh_hotkeys_inner(false);
    }

    /// Retry a settled transient registration failure when the person
    /// explicitly submits the same configuration again. A pending attempt, a
    /// denial, and a successful or partial binding are left alone, so an
    /// identical submit never stacks prompts or replaces a live session.
    pub(crate) fn retry_failed_hotkeys(&self) {
        self.refresh_hotkeys_inner(true);
    }

    fn refresh_hotkeys_inner(&self, explicit_retry: bool) {
        if self.hotkeys.sender.get().is_none() {
            return;
        }
        let _refresh = self.hotkeys.refresh.lock();
        let mut registered = self.hotkeys.registered.lock();
        let (identity, config) = {
            let state = self.state.read();
            let current = state.file.current();
            (
                (
                    current.map(|c| c.collection.clone()),
                    current.map(|c| c.profile.clone()),
                ),
                state
                    .setup
                    .as_ref()
                    .map(|s| s.hotkeys.clone())
                    .unwrap_or_default(),
            )
        };
        if registered.identity == identity
            && registered.config == config
            && !(explicit_retry && identical_retry_due(&registered))
        {
            return;
        }
        let (bindings, issues) = config.usable();
        let warnings = if issues.is_empty() {
            Vec::new()
        } else {
            vec![hotkeys::describe(&issues)]
        };
        let generation = registered.generation + 1;
        *registered = Registered {
            identity,
            config,
            bindings: bindings.clone(),
            generation,
            pending: true,
            warnings: warnings.clone(),
            ..Default::default()
        };
        self.hotkeys
            .current_generation
            .store(generation, Ordering::Release);
        drop(registered);
        self.clear_hotkey_holds();
        let keys: Vec<_> = bindings
            .iter()
            .filter_map(|(id, b)| {
                Chord::parse(&b.keys).ok().map(|chord| Key {
                    binding: id.clone(),
                    chord,
                    hold: b.hold(),
                })
            })
            .collect();
        let sender = self.hotkeys.sender.get().unwrap().clone();
        let urgent = self.hotkeys.urgent.get().unwrap().clone();
        let covers: HashSet<String> = bindings
            .iter()
            .filter(|(_, binding)| is_cover(binding))
            .map(|(id, _)| id.clone())
            .collect();
        let cover_ons: HashSet<String> = bindings
            .iter()
            .filter(|(_, binding)| is_cover_on(binding))
            .map(|(id, _)| id.clone())
            .collect();
        let shutter = self.cover.shutter();
        let current_generation = self.hotkeys.current_generation.clone();
        let pending_cover_on = self.hotkeys.pending_cover_on.clone();
        let overflow = self.hotkeys.overflow.clone();
        let urgent_overflow = self.hotkeys.urgent_overflow.clone();
        // Overflow is signalled by a separate flag; callbacks never block the
        // main thread, including while an output start/stop takes a long time.
        let on_key = Arc::new(move |edge: Edge| {
            let cover_on = edge.phase == Phase::Press
                && cover_ons.contains(&edge.binding)
                && edge.generation == current_generation.load(Ordering::Acquire);
            if cover_on {
                // Close the Cover gate at once without waiting on the worker.
                shutter.shut();
            }
            let (sender, overflow) = if covers.contains(&edge.binding) {
                (&urgent, &urgent_overflow)
            } else {
                (&sender, &overflow)
            };
            // The queue fits a whole profile's edges. A full queue is handled
            // below by the same enqueue path for focused input.
            match sender.try_send(Input::Key(
                edge,
                InputSource::Global,
                0,
                Instant::now(),
                None,
                Caller::local(),
                None,
            )) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    if cover_on {
                        pending_cover_on.store(true, Ordering::Release);
                    }
                    overflow.store(true, Ordering::Release);
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    isocast_diagnostics::diagnostic!(
                        "error";
                        "isocastd: hotkey worker disconnected; dropped global hotkey edge"
                    );
                }
            }
        });
        #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
        if crate::PARENT_OWNED.load(Ordering::SeqCst) {
            // Foreground record previously opened no global shortcuts. A
            // private engine must not steal the app's chords or fire actions
            // from an otherwise inactive profile. Focused API input still works.
            let registrations = keys
                .into_iter()
                .map(|key| Registration {
                    binding: key.binding,
                    global: false,
                    warning: None,
                })
                .collect();
            let _ = on_key;
            self.settle_hotkeys(generation, registrations, warnings, 0, false);
            return;
        }
        #[cfg(any(target_os = "macos", windows))]
        let registrations = {
            #[cfg(target_os = "macos")]
            let native = &isocast_platform_macos::hotkeys::MacHotkeys;
            #[cfg(windows)]
            let native = &self.hotkeys.native;
            native.replace(keys, generation, on_key)
        };
        #[cfg(target_os = "linux")]
        {
            let waiting = isocast_platform_linux::hotkeys::waiting(&keys);
            let daemon = self.hotkeys.daemon.get().cloned().unwrap_or_default();
            let announced = warnings.len();
            let settle = warnings.clone();
            isocast_platform_linux::hotkeys::LinuxHotkeys::shared().replace(
                keys,
                generation,
                on_key,
                Box::new(move |result| {
                    if let Some(daemon) = daemon.upgrade() {
                        daemon.settle_hotkeys(
                            generation,
                            result.registrations,
                            settle,
                            announced,
                            result.retryable,
                        );
                    }
                }),
            );
            // Without a runtime, `done` has run already.
            let mut registered = self.hotkeys.registered.lock();
            let current = registered.generation == generation;
            if current && registered.pending {
                registered.registrations = waiting;
                registered.pending = false;
            }
            drop(registered);
            if current {
                for message in warnings {
                    eprintln!("isocastd: {message}");
                    self.publish(Event::Warning { message });
                }
            }
        }
        #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
        let registrations: Vec<Registration> = {
            let _ = on_key;
            keys.into_iter().map(|key| Registration { binding: key.binding, global: false,
                warning: Some("global registration is not implemented on this platform; use focused input".into()) }).collect()
        };
        #[cfg(not(target_os = "linux"))]
        self.settle_hotkeys(generation, registrations, warnings, 0, false);
    }

    fn settle_hotkeys(
        &self,
        generation: u64,
        registrations: Vec<Registration>,
        mut warnings: Vec<String>,
        announced: usize,
        retryable: bool,
    ) {
        // A global binding's warning is a note kept on its registration
        // (Linux: the desktop doesn't say which keys it uses); it isn't
        // published on every start and edit.
        warnings.extend(registrations.iter().filter(|r| !r.global).filter_map(|r| {
            r.warning
                .as_ref()
                .map(|w| format!("hotkeys.{}.keys: {w}", r.binding))
        }));
        let mut registered = self.hotkeys.registered.lock();
        if registered.generation != generation {
            return;
        }
        registered.registrations = registrations;
        registered.warnings = warnings.clone();
        registered.pending = false;
        registered.retryable = retryable;
        drop(registered);
        for message in warnings.into_iter().skip(announced) {
            eprintln!("isocastd: {message}");
            self.publish(Event::Warning { message });
        }
    }

    pub(crate) fn hotkeys_get(&self) -> Hotkeys {
        let registered = self.hotkeys.registered.lock();
        let state = self.state.read();
        Hotkeys {
            profile: state.file.current().map(|c| c.profile.clone()),
            revision: state.revision,
            bindings: registered.bindings.clone(),
            configured: state
                .setup
                .as_ref()
                .map(|s| s.hotkeys.clone())
                .unwrap_or_default(),
            warnings: registered.warnings.clone(),
            pending: registered.pending
                || state
                    .setup
                    .as_ref()
                    .is_some_and(|s| s.hotkeys != registered.config),
            registrations: registered.registrations.clone(),
            held_sources: state.held_sources(),
            studio_mode: state.preview.is_some(),
        }
    }

    pub(crate) fn hotkeys_set(&self, params: SetParams) -> Result<Hotkeys, RpcError> {
        let (revision, mut setup) = {
            let state = self.state.read();
            let setup = state
                .setup
                .as_ref()
                .ok_or_else(|| state.no_setup("hotkeys need a profile"))?;
            (state.revision, setup.clone())
        };
        let mut value = setup.hotkeys.value.clone().unwrap_or(json!({}));
        // Bindings of the retired editor's actions (`timeline.*`, removed
        // 2026-10-22) would make every edit fail validation, and the app
        // can't show them to delete: the first edit drops them.
        let stale = drop_retired(&mut value);
        match (params.bindings, params.patch) {
            (Some(all), None) => value = serde_json::to_value(all).unwrap(),
            (None, Some(patch)) => {
                let bindings = value.as_object_mut().ok_or_else(|| {
                    invalid(
                        "hotkeys: stored configuration is not an object; replace it with bindings",
                    )
                })?;
                for (id, binding) in patch {
                    if let Some(binding) = binding {
                        bindings.insert(id, serde_json::to_value(binding).unwrap());
                    } else {
                        if bindings.remove(&id).is_none() && !stale.contains(&id) {
                            return Err(invalid(format!(
                                "patch.{}: no such binding; valid ids: {}",
                                hotkeys::bounded(&id, 64),
                                bindings
                                    .keys()
                                    .take(16)
                                    .map(|s| hotkeys::bounded(s, 64))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )));
                        }
                    }
                }
            }
            _ => {
                return Err(invalid(
                    "bindings, patch: give exactly one (a whole bindings map, or a patch with null to unset)",
                ));
            }
        }
        let (mut bindings, issues) = hotkeys::Config {
            value: Some(value),
            load_warning: None,
        }
        .usable();
        if !issues.is_empty() {
            return Err(invalid(hotkeys::describe(&issues)));
        }
        for binding in bindings.values_mut() {
            binding.keys = Chord::parse(&binding.keys).unwrap().canonical();
        }
        // A whole setup replacement avoids merge-patch retaining bindings that
        // a whole-map replacement explicitly removed.
        setup.hotkeys = bindings.into();
        self.apply(ApplyParams {
            message: None,
            by: None,
            revision: params.revision.unwrap_or(revision),
            change: Change::Setup(Box::new(setup)),
            live: false,
        })?;
        // An identical hotkeys_set is a normal no-op for the setup, but it is
        // also the explicit retry for a previous transient portal failure.
        self.retry_failed_hotkeys();
        if !stale.is_empty() {
            self.publish(Event::Warning {
                message: format!(
                    "hotkeys {} were removed from the profile: their actions belonged to the \
                     editor, which Isocast no longer has",
                    stale.join(", ")
                ),
            });
        }
        Ok(self.hotkeys_get())
    }

    pub(crate) fn hotkeys_input(&self, params: InputParams, owner: u64) -> Result<Value, RpcError> {
        if crate::callers::is_mcp()
            && let Some(error) =
                crate::callers::person_only_refusal(&Method::HotkeysInput(params.clone()))
        {
            return Err(error);
        }
        let chord = Chord::parse(&params.keys).map_err(|e| invalid(format!("keys: {e}")))?;
        let registered = self.hotkeys.registered.lock();
        let binding = registered
            .bindings
            .iter()
            .find(|(_, b)| Chord::parse(&b.keys).ok().as_ref() == Some(&chord));
        let cover_on_press =
            params.phase == Phase::Press && binding.is_some_and(|(_, b)| is_cover_on(b));
        let release_hold = params.phase == Phase::Release && binding.is_some_and(|(_, b)| b.hold());
        if !release_hold {
            plugin_method_check("hotkeys_input")?;
        }
        if registered.pending && !cover_on_press {
            return Err(invalid(
                "hotkeys: registration update in progress; retry after it completes",
            ));
        }
        let Some((id, binding)) = binding else {
            return Ok(json!({"queued":false}));
        };
        if !release_hold
            && let Some(scope) = crate::PluginCaller::scope()
            && let Some(message) = plugin_action_refusal(&scope, &binding.action)
        {
            return Err(RpcError {
                code: RpcError::NOT_PERMITTED,
                message,
            });
        }
        if cover_on_press {
            if let Some(error) = crate::callers::refusal(
                &crate::callers::current(),
                &Method::Cover(CoverParams {
                    on: true,
                    reason: None,
                }),
            ) {
                return Err(error);
            }
            // Shut the gate immediately; never wait behind a stalled cover.off
            // save or lose panic cover.on to urgent queue overflow.
            self.cover.shut();
        }
        let queue = if is_cover(binding) {
            &self.hotkeys.urgent
        } else {
            &self.hotkeys.sender
        };
        let sender = queue
            .get()
            .ok_or_else(|| invalid("hotkeys are not running"))?;
        match sender.try_send(Input::Key(
            Edge {
                binding: id.clone(),
                generation: registered.generation,
                phase: params.phase,
            },
            InputSource::Focused,
            owner,
            Instant::now(),
            crate::PluginCaller::scope(),
            crate::callers::current(),
            crate::callers::request_by(),
        )) {
            Ok(()) => Ok(json!({"queued":true})),
            Err(mpsc::TrySendError::Full(_)) => {
                if is_cover(binding) {
                    if cover_on_press {
                        self.hotkeys.pending_cover_on.store(true, Ordering::Release);
                        self.hotkeys.urgent_overflow.store(true, Ordering::Release);
                        return Ok(json!({"queued":true}));
                    }
                    self.hotkeys.urgent_overflow.store(true, Ordering::Release);
                    return Err(invalid(
                        "cover hotkey input queue full; pending cover actions will be cancelled",
                    ));
                }
                self.hotkeys.overflow.store(true, Ordering::Release);
                Err(invalid(
                    "hotkeys input queue full; held keys will be released",
                ))
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                let is_cover_key = is_cover(binding);
                drop(registered);
                if cover_on_press {
                    self.set_cover(crate::cover::Ask::On, None);
                }
                Err(RpcError {
                    code: RpcError::FAILED,
                    message: if is_cover_key {
                        "cover hotkey worker is not running".into()
                    } else {
                        "hotkey worker is not running".into()
                    },
                })
            }
        }
    }

    fn clear_hotkey_holds(&self) {
        let mut state = self.state.lock();
        if state.hotkey_holds.is_empty() {
            return;
        }
        state.hotkey_holds.clear();
        if let (Some(engine), Some(setup)) = (&state.engine, &state.setup)
            && let Err(message) = engine.update(setup, state.revision)
        {
            eprintln!("isocastd: releasing push keys: {message}");
        }
        drop(state);
        self.mic_watch_sync();
    }

    fn hotkey_hold(
        &self,
        id: &str,
        source: &str,
        mute: bool,
        phase: Phase,
    ) -> Result<(), RpcError> {
        if phase == Phase::Press {
            self.refuse_hotkey_if_stopping()?;
            plugin_method_check("apply")?;
        }
        let mut state = self.state.lock();
        let setup = state
            .setup
            .as_ref()
            .ok_or_else(|| state.no_setup("push keys need a setup"))?;
        if phase == Phase::Press {
            check_audio(setup, source)?;
        }
        let previous = state.hotkey_holds.get(id).cloned();
        match phase {
            Phase::Press => {
                state.hotkey_holds.insert(id.into(), (source.into(), mute));
            }
            Phase::Release => {
                state.hotkey_holds.remove(id);
            }
        }
        if let (Some(engine), Some(setup)) = (&state.engine, &state.setup)
            && let Err(error) = engine.update(&state.with_hotkey_holds(setup), state.revision)
        {
            if let Some(previous) = previous {
                state.hotkey_holds.insert(id.into(), previous);
            } else {
                state.hotkey_holds.remove(id);
            }
            return Err(invalid(format!("args.source: {error}")));
        }
        Ok(())
    }

    fn refuse_hotkey_if_stopping(&self) -> Result<(), RpcError> {
        if self.emergency.load(Ordering::SeqCst) || self.shutting_down.load(Ordering::SeqCst) {
            return Err(RpcError {
                code: RpcError::WRONG_STATE,
                message: "the daemon is shutting down; wait for it to finish".into(),
            });
        }
        Ok(())
    }

    fn hotkey_patch(
        &self,
        revision: u64,
        patch: Value,
        message: Option<String>,
    ) -> Result<(), RpcError> {
        self.refuse_hotkey_if_stopping()?;
        plugin_method_check("apply")?;
        self.apply(ApplyParams {
            message,
            by: None,
            revision,
            change: Change::Patch(patch),
            live: false,
        })
        .map(|_| ())
    }

    /// Run a binding's action. `message` says why in the setup's history,
    /// for actions that edit it (a cue's name).
    pub(crate) fn fire_hotkey(
        self: &Arc<Self>,
        id: &str,
        binding: &Binding,
        phase: Phase,
        message: Option<String>,
    ) -> Result<(), RpcError> {
        let args = binding.arguments().map_err(invalid)?;
        let action = binding.action.as_str();
        let release_hold = phase == Phase::Release && binding.hold();
        if !release_hold
            && let Some(scope) = crate::PluginCaller::scope()
            && scope.revoked()
        {
            return Err(RpcError {
                code: RpcError::NOT_PERMITTED,
                message: format!(
                    "the plugin {} was removed or turned off, so it can't call isocastd",
                    scope.id
                ),
            });
        }
        let method = match args {
            Arguments::Empty => match action {
                "recording.start" => Method::Start(Box::default()),
                "recording.stop" => Method::RequestStop(None),
                "recording.pause" => Method::Pause,
                "recording.resume" => Method::Resume,
                "recording.pause_toggle" => {
                    let control = self.state.lock().control();
                    if control
                        .and_then(|control| control.pause_status(crate::now()))
                        .is_some_and(|recording| recording.paused)
                    {
                        Method::Resume
                    } else {
                        Method::Pause
                    }
                }
                "recording.toggle" => {
                    if self.state.lock().session.is_some() {
                        Method::RequestStop(None)
                    } else {
                        Method::Start(Box::default())
                    }
                }
                "recording.split" => Method::Split,
                "cover.on" | "cover.off" => Method::Cover(CoverParams {
                    on: action == "cover.on",
                    reason: None,
                }),
                "cover.toggle" => {
                    plugin_method_check("cover")?;
                    if let Some(error) = crate::callers::refusal(
                        &crate::callers::current(),
                        &Method::Cover(CoverParams {
                            on: true,
                            reason: None,
                        }),
                    ) {
                        return Err(error);
                    }
                    if let Some(error) =
                        crate::callers::person_only_refusal(&Method::Cover(CoverParams {
                            on: false,
                            reason: None,
                        }))
                    {
                        if self.cover.on() || self.cover.status().on {
                            return Err(error);
                        }
                        self.set_cover(crate::cover::Ask::On, None);
                        return Ok(());
                    }
                    if self.emergency.load(Ordering::SeqCst)
                        || self.shutting_down.load(Ordering::SeqCst)
                    {
                        // During shutdown or emergency stop, Cover may turn
                        // on, never off.
                        if self.cover.on() || self.cover.status().on {
                            return Err(RpcError {
                                code: RpcError::WRONG_STATE,
                                message: "the daemon is shutting down; Cover stays on".into(),
                            });
                        }
                        self.set_cover(crate::cover::Ask::On, None);
                        return Ok(());
                    }
                    // Decided where changes to it are serialized, not here:
                    // two presses must not both see it off.
                    self.set_cover(crate::cover::Ask::Toggle, None);
                    return Ok(());
                }
                "studio.toggle" => {
                    self.refuse_hotkey_if_stopping()?;
                    let mut state = self.state.lock();
                    if state.preview.is_some() {
                        plugin_method_check("clear_preview")?;
                        if let Some(error) = crate::callers::refusal(
                            &crate::callers::current(),
                            &Method::ClearPreview,
                        ) {
                            return Err(error);
                        }
                        state.preview = None;
                        if let Some(engine) = &state.engine {
                            engine.set_preview(None);
                        }
                        drop(state);
                        // get/hotkeys_get expose studio state to thin clients.
                        self.publish(Event::PreviewCleared);
                    } else {
                        plugin_method_check("preview")?;
                        let scene = state
                            .scene
                            .clone()
                            .ok_or_else(|| invalid("studio.toggle: no program scene"))?;
                        if let Some(error) = crate::callers::refusal(
                            &crate::callers::current(),
                            &Method::Preview {
                                scene: scene.clone(),
                                canvas: isocast_protocol::CanvasId::Main,
                            },
                        ) {
                            return Err(error);
                        }
                        drop(state);
                        self.preview(scene, isocast_protocol::CanvasId::Main)?;
                    }
                    return Ok(());
                }
                _ => return Err(invalid(format!("action: {action} is not available"))),
            },
            // A canvas's streams; the main one's unless args say vertical
            // (as before canvases, with no args).
            Arguments::Stream(args) => {
                let canvas = args.canvas;
                let params = |canvas: isocast_protocol::CanvasId| {
                    (!canvas.is_main()).then(|| StreamStartParams {
                        canvas,
                        ..Default::default()
                    })
                };
                let stop = match action {
                    "streaming.start" => false,
                    "streaming.stop" => true,
                    "streaming.toggle" => self.state.read().streaming_on(canvas),
                    _ => return Err(invalid(format!("action: {action} is not available"))),
                };
                if stop {
                    Method::StreamStop(params(canvas))
                } else {
                    Method::StreamStart(params(canvas))
                }
            }
            // A canvas's replay buffer; the main one's unless args say
            // vertical.
            Arguments::Replay(args) => {
                let canvas = args.canvas;
                let params = isocast_protocol::replay::ReplayParams::of(canvas);
                match action {
                    "replay.start" => Method::ReplayStart(params),
                    "replay.stop" => Method::ReplayStop(params),
                    "replay.save" => Method::ReplaySave(params),
                    "replay.toggle" => {
                        if self.state.read().replay.active_on(canvas) {
                            Method::ReplayStop(params)
                        } else {
                            Method::ReplayStart(params)
                        }
                    }
                    _ => return Err(invalid(format!("action: {action} is not available"))),
                }
            }
            Arguments::Marker(args) => Method::Marker {
                label: args.label,
                back_seconds: args.back_seconds,
            },
            Arguments::Scene(args) => self.hotkey_scene(action, args.scene, args.canvas),
            Arguments::Index(args) => {
                let state = self.state.read();
                let ids = state.scene_ids();
                let scene = ids
                    .get(args.index as usize - 1)
                    .ok_or_else(|| {
                        invalid(format!(
                            "args.index: {} is out of range; valid positions 1..={} ({})",
                            args.index,
                            ids.len(),
                            ids.join(", ")
                        ))
                    })?
                    .clone();
                drop(state);
                self.hotkey_scene(action, scene, isocast_protocol::CanvasId::Main)
            }
            Arguments::Source(args) if action == "source.zoom_to_mouse" => {
                Method::MouseZoom(MouseZoomParams {
                    source: args.source,
                    on: None,
                })
            }
            Arguments::Source(args) => {
                if binding.hold() {
                    return self.hotkey_hold(
                        id,
                        &args.source,
                        action == "audio.push_to_mute",
                        phase,
                    );
                }
                self.refuse_hotkey_if_stopping()?;
                plugin_method_check("apply")?;
                let state = self.state.read();
                let setup = state
                    .setup
                    .as_ref()
                    .ok_or_else(|| state.no_setup("audio hotkeys need a setup"))?;
                check_audio(setup, &args.source)?;
                let source = setup.source(&args.source).unwrap();
                let mute = match action {
                    "audio.mute" => true,
                    "audio.unmute" => false,
                    _ => !source.audio.muted,
                };
                let revision = state.revision;
                drop(state);
                return self.hotkey_patch(
                    revision,
                    json!({"sources":[{"id":args.source,"audio":{"muted":mute}}]}),
                    message,
                );
            }
            Arguments::Item(args) => {
                self.refuse_hotkey_if_stopping()?;
                plugin_method_check("apply")?;
                let state = self.state.read();
                let setup = state
                    .setup
                    .as_ref()
                    .ok_or_else(|| state.no_setup("item hotkeys need a setup"))?;
                let scene = setup
                    .scenes
                    .iter()
                    .find(|s| s.id == args.scene)
                    .ok_or_else(|| {
                        invalid(format!(
                            "args.scene: unknown {:?}; valid scenes: {}",
                            args.scene,
                            state.scene_ids().join(", ")
                        ))
                    })?;
                let mut items = serde_json::to_value(&scene.items).unwrap();
                if !set_visibility(&mut items, &args.item, action) {
                    let mut ids = Vec::new();
                    item_ids(&items, &mut ids);
                    return Err(invalid(format!(
                        "args.item: unknown {:?}; valid item ids: {}",
                        args.item,
                        ids.join(", ")
                    )));
                }
                // Keep the revision that supplied these items. A concurrent
                // edit must cause a retry, never be overwritten by this snapshot.
                let revision = state.revision;
                drop(state);
                return self.hotkey_patch(
                    revision,
                    json!({"scenes":[{"id":args.scene,"items":items}]}),
                    message,
                );
            }
            Arguments::Transition(args) => {
                let revision = self.state.read().revision;
                return self.hotkey_patch(revision, json!({"transition":args.transition}), message);
            }
            // A canvas's preview on air; the main one's unless args say
            // vertical (as before canvases, with no canvas).
            Arguments::Take(args) => Method::Take {
                transition: None,
                canvas: args.canvas,
            },
            Arguments::TakeWith(args) => Method::Take {
                transition: Some(args.transition),
                canvas: args.canvas,
            },
            Arguments::Id(args) => Method::LibrarySwitch(LibrarySwitchParams {
                profile: (action == "profile.switch").then_some(args.id.clone()),
                collection: (action == "collection.switch").then_some(args.id),
            }),
            Arguments::Screenshot(args) => {
                self.refuse_hotkey_if_stopping()?;
                if let Some(scope) = crate::PluginCaller::scope()
                    && let Some(message) = plugin_action_refusal(&scope, "program.screenshot")
                {
                    return Err(RpcError {
                        code: RpcError::NOT_PERMITTED,
                        message,
                    });
                }
                let snap_params = SnapshotParams {
                    source: None,
                    scene: None,
                    preview: false,
                    width: None,
                };
                if let Some(error) = crate::callers::refusal(
                    &crate::callers::current(),
                    &Method::Snapshot(snap_params.clone()),
                ) {
                    return Err(error);
                }
                if crate::PluginCaller::current().is_some() {
                    let folder = args.path.parent().unwrap_or(&args.path);
                    let root = crate::plugin_root_of("args.path", folder)?;
                    crate::plugin_folder_refusal("args.path", &root, &self.recording_roots())?;
                }
                // Fired by a network caller or plugin: the file goes inside
                // the allowed roots, written where checked.
                let path = self.checked_path(
                    "args.path",
                    &args.path.to_string_lossy(),
                    crate::roots::Access::Write,
                )?;
                let cover_before = (self.cover.gate.times(), self.cover.on());
                let shot = self.snapshot(snap_params)?;
                let cover_changed = || {
                    failed(anyhow::anyhow!(
                        "Cover changed during capture; try the screenshot again"
                    ))
                };
                if (self.cover.gate.times(), self.cover.on()) != cover_before {
                    return Err(cover_changed());
                }
                let png = base64::engine::general_purpose::STANDARD
                    .decode(shot.png_base64)
                    .map_err(|e| failed(e.into()))?;
                // Gate file creation with CoverOutput (like RPC Snapshot's wire
                // gate) so a Cover toggle during decode or write discards the
                // stale frame; when Cover stays on throughout, `snapshot` draws
                // the cover scene.
                let output = self.cover.gate.output("a program screenshot", None);
                let Some(_write) = output
                    .begin(cover_before.0)
                    .filter(|_| self.cover.on() == cover_before.1)
                else {
                    return Err(cover_changed());
                };
                // Never replace an existing screenshot or recording.
                use std::io::Write;
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(|e| invalid(format!("args.path: {}: {e}", args.path.display())))?;
                let written = file.write_all(&png).and_then(|()| file.sync_all());
                if (self.cover.gate.times(), self.cover.on()) != cover_before {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(cover_changed());
                }
                written.map_err(|e| failed(e.into()))?;
                return Ok(());
            }
        };
        // A key sent by a client on another computer (`hotkeys_input`) is
        // held to the same local-only policy as its own requests.
        if let Some(error) = crate::callers::refusal(&crate::callers::current(), &method) {
            return Err(error);
        }
        if let Some(scope) = crate::PluginCaller::scope()
            && let Some(message) = scope.refusal(&method)
        {
            return Err(RpcError {
                code: RpcError::NOT_PERMITTED,
                message,
            });
        }
        let response = self.call(Request::new(0, method).with_by(crate::callers::request_by()));
        response.error.map_or(Ok(()), |mut error| {
            // A canvas that can't do it (none, or following the main one).
            if error.message.starts_with("canvas: ") {
                error.message = format!("args.{}", hotkeys::bounded(&error.message, 2048));
                return Err(error);
            }
            let field = match action {
                "scene.switch" | "scene.preview" => "args.scene",
                "scene.switch_index" | "scene.preview_index" => "args.index",
                "profile.switch" | "collection.switch" => "args.id",
                "transition.take_with" => "args.transition",
                _ => "action",
            };
            error.message = format!("{field}: {}", hotkeys::bounded(&error.message, 2048));
            Err(error)
        })
    }

    /// Select `scene` on `canvas`: into its preview for `scene.preview`, or
    /// while it has one staged (Studio Mode), else on air.
    fn hotkey_scene(
        &self,
        action: &str,
        scene: String,
        canvas: isocast_protocol::CanvasId,
    ) -> Method {
        let staged = {
            let state = self.state.read();
            if canvas.is_main() {
                state.preview.is_some()
            } else {
                state.canvas_previews.contains_key(&canvas)
            }
        };
        if action.starts_with("scene.preview") || staged {
            Method::Preview { scene, canvas }
        } else {
            Method::SwitchScene {
                scene,
                transition: None,
                canvas,
            }
        }
    }
}

/// Whether `binding` is one of the cover's keys.
fn is_cover(binding: &Binding) -> bool {
    binding.action.starts_with("cover.")
}

fn is_cover_on(binding: &Binding) -> bool {
    binding.action == "cover.on"
}

/// The engine method grant(s) a plugin needs to bind or press `action`.
pub(crate) fn action_methods(action: &str) -> Option<&'static [&'static str]> {
    Some(match action {
        "recording.start" => &["start"],
        "recording.stop" => &["request_stop"],
        "recording.toggle" => &["start", "request_stop"],
        "recording.pause" => &["pause"],
        "recording.resume" => &["resume"],
        "recording.pause_toggle" => &["pause", "resume"],
        "recording.split" => &["split"],
        "recording.marker" => &["marker"],
        "studio.toggle" => &["preview", "clear_preview"],
        "cover.on" | "cover.off" | "cover.toggle" => &["cover"],
        "streaming.start" => &["stream_start"],
        "streaming.stop" => &["stream_stop"],
        "streaming.toggle" => &["stream_start", "stream_stop"],
        "replay.start" => &["replay_start"],
        "replay.stop" => &["replay_stop"],
        "replay.toggle" => &["replay_start", "replay_stop"],
        "replay.save" => &["replay_save"],
        "transition.take" | "transition.take_with" => &["take"],
        "scene.switch" | "scene.switch_index" => &["switch_scene"],
        "scene.preview" | "scene.preview_index" => &["preview"],
        "item.show" | "item.hide" | "item.toggle" | "audio.mute" | "audio.unmute"
        | "audio.toggle" | "audio.push_to_talk" | "audio.push_to_mute" | "transition.set" => {
            &["apply"]
        }
        "source.zoom_to_mouse" => &["mouse_zoom"],
        "program.screenshot" => &["snapshot"],
        "profile.switch" | "collection.switch" => &["library_switch"],
        _ => return None,
    })
}

/// Why `scope` may not write a `program.screenshot` file, if it lacks
/// `permissions.recordings = "write"`.
pub(crate) fn plugin_screenshot_write_refusal(scope: &crate::plugins::Scope) -> Option<String> {
    if scope.recordings() == Some(isocast_protocol::plugin::RecordingsAccess::Write) {
        return None;
    }
    Some(format!(
        "permissions.recordings: plugin {} needs `recordings = \"write\"` for program.screenshot",
        scope.id
    ))
}

/// Why `scope` may not bind or fire hotkey `action`, if it may not.
pub(crate) fn plugin_action_refusal(scope: &crate::plugins::Scope, action: &str) -> Option<String> {
    let Some(methods) = action_methods(action) else {
        return Some(format!("action {action:?} is unavailable to plugins"));
    };
    methods
        .iter()
        .find_map(|method| scope.method_refusal(method))
        .or_else(|| {
            if action == "program.screenshot" {
                plugin_screenshot_write_refusal(scope)
            } else {
                None
            }
        })
}

fn plugin_method_check(name: &str) -> Result<(), RpcError> {
    let Some(scope) = crate::PluginCaller::scope() else {
        return Ok(());
    };
    match scope.method_refusal(name) {
        Some(message) => Err(RpcError {
            code: RpcError::NOT_PERMITTED,
            message,
        }),
        None => Ok(()),
    }
}

pub(crate) fn check_audio(setup: &Setup, source: &str) -> Result<(), RpcError> {
    let valid: Vec<_> = setup
        .sources
        .iter()
        .filter(|s| s.kind.has_audio())
        .map(|s| s.id.as_str())
        .collect();
    if valid.contains(&source) {
        Ok(())
    } else {
        Err(invalid(format!(
            "args.source: unknown/non-audio {source:?}; valid audio sources: {}",
            valid.join(", ")
        )))
    }
}

fn set_visibility(items: &mut Value, id: &str, action: &str) -> bool {
    for item in items.as_array_mut().into_iter().flatten() {
        if item
            .get("id")
            .or_else(|| item.get("source"))
            .and_then(Value::as_str)
            == Some(id)
        {
            let visible = item["visible"].as_bool().unwrap_or(true);
            item["visible"] = json!(match action {
                "item.show" => true,
                "item.hide" => false,
                _ => !visible,
            });
            return true;
        }
        if let Some(children) = item.get_mut("children")
            && set_visibility(children, id, action)
        {
            return true;
        }
    }
    false
}

pub(crate) fn item_ids(items: &Value, ids: &mut Vec<String>) {
    for item in items.as_array().into_iter().flatten() {
        if let Some(id) = item
            .get("id")
            .or_else(|| item.get("source"))
            .and_then(Value::as_str)
        {
            ids.push(id.into());
        }
        item_ids(&item["children"], ids);
    }
}

/// Take the bindings of the retired editor's actions (`timeline.*`) out of
/// a stored hotkeys value; their ids, in order.
fn drop_retired(value: &mut Value) -> Vec<String> {
    let Some(bindings) = value.as_object_mut() else {
        return Vec::new();
    };
    let stale: Vec<String> = bindings
        .iter()
        .filter(|(_, b)| {
            b.get("action")
                .and_then(Value::as_str)
                .is_some_and(|a| a.starts_with("timeline."))
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in &stale {
        bindings.remove(id);
    }
    stale
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registration(binding: &str, warning: Option<&str>) -> Registration {
        Registration {
            binding: binding.into(),
            global: warning.is_none(),
            warning: warning.map(Into::into),
        }
    }

    #[test]
    fn a_late_answer_for_a_replaced_generation_is_dropped() {
        let daemon = crate::Daemon::default();
        daemon.hotkeys.registered.lock().generation = 2;
        daemon.settle_hotkeys(1, vec![registration("old", None)], Vec::new(), 0, false);
        assert!(daemon.hotkeys.registered.lock().registrations.is_empty());
    }

    #[test]
    fn identical_resubmission_retries_only_settled_transient_failures() {
        let mut registered = Registered {
            retryable: true,
            ..Default::default()
        };
        assert!(identical_retry_due(&registered));

        // An attempt still in flight must not be duplicated.
        registered.pending = true;
        assert!(!identical_retry_due(&registered));

        // Denials, completed bindings and partial bindings are not retryable.
        registered.pending = false;
        registered.retryable = false;
        assert!(!identical_retry_due(&registered));
    }

    #[test]
    fn settle_records_transient_failures_until_the_next_attempt_settles() {
        let daemon = crate::Daemon::default();
        {
            let mut registered = daemon.hotkeys.registered.lock();
            registered.generation = 5;
            registered.pending = true;
        }
        daemon.settle_hotkeys(
            5,
            vec![registration("studio", Some("portal unavailable"))],
            Vec::new(),
            0,
            true,
        );
        {
            let registered = daemon.hotkeys.registered.lock();
            assert!(registered.retryable);
            assert!(!registered.pending);
        }

        {
            let mut registered = daemon.hotkeys.registered.lock();
            registered.generation = 6;
            registered.pending = true;
        }
        daemon.settle_hotkeys(6, vec![registration("studio", None)], Vec::new(), 0, false);
        let registered = daemon.hotkeys.registered.lock();
        assert!(!registered.retryable);
        assert!(registered.registrations[0].global);
    }

    #[test]
    fn an_answer_settles_its_generation_after_the_configuration_warnings() {
        let daemon = crate::Daemon::default();
        {
            let mut registered = daemon.hotkeys.registered.lock();
            registered.generation = 3;
            registered.pending = true;
        }
        daemon.settle_hotkeys(
            3,
            vec![
                registration("a", None),
                registration("b", Some("not bound")),
            ],
            vec!["configuration issue".into()],
            1,
            false,
        );
        let registered = daemon.hotkeys.registered.lock();
        assert!(!registered.pending);
        assert_eq!(
            registered.registrations,
            vec![
                registration("a", None),
                registration("b", Some("not bound"))
            ]
        );
        assert_eq!(
            registered.warnings,
            vec!["configuration issue", "hotkeys.b.keys: not bound"]
        );
    }

    #[test]
    fn a_global_bindings_note_stays_on_its_registration() {
        let daemon = crate::Daemon::default();
        daemon.hotkeys.registered.lock().generation = 4;
        let noted = Registration {
            binding: "studio".into(),
            global: true,
            warning: Some("the desktop doesn't say which keys it uses".into()),
        };
        daemon.settle_hotkeys(
            4,
            vec![noted.clone(), registration("b", Some("not bound"))],
            Vec::new(),
            0,
            false,
        );
        let registered = daemon.hotkeys.registered.lock();
        assert_eq!(registered.registrations[0], noted);
        assert_eq!(registered.warnings, vec!["hotkeys.b.keys: not bound"]);
    }

    fn token(source: InputSource, owner: u64) -> PressToken {
        (1, "marker".into(), source, owner)
    }

    #[test]
    fn an_ordinary_overflow_cannot_discard_the_cover_key() {
        let daemon = Arc::new(Daemon::default());
        // No consumer: model an ordinary worker stuck starting an output.
        let (sender, _blocked) = mpsc::sync_channel(0);
        assert!(daemon.hotkeys.sender.set(sender).is_ok());
        daemon.start_hotkeys();
        daemon.hotkeys.registered.lock().bindings = serde_json::from_value(json!({
            "slow": {"keys":"f13", "action":"recording.start"},
            "hide": {"keys":"f14", "action":"cover.on"}
        }))
        .unwrap();
        let (tx, changed) = mpsc::sync_channel(1);
        daemon.watchers.lock().push(crate::Watcher {
            key: 1,
            wanted: crate::EventKinds::NONE.with(crate::EventKind::CoverChanged),
            tx,
        });
        let press = |keys: &str| {
            daemon.hotkeys_input(
                InputParams {
                    keys: keys.into(),
                    phase: Phase::Press,
                },
                1,
            )
        };
        assert!(press("f13").is_err());
        assert_eq!(press("f14").unwrap()["queued"], true);
        changed.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(daemon.cover.on());
    }

    #[test]
    fn both_delivery_orders_fire_and_release_once() {
        let at = Instant::now();
        let global = token(InputSource::Global, 0);
        let focused = token(InputSource::Focused, 7);
        for (first, second) in [(&global, &focused), (&focused, &global)] {
            for release_first in [true, false] {
                let mut presses = Presses::default();
                let id = presses.press(first.clone(), at).unwrap();
                assert_eq!(
                    presses.press(second.clone(), at + Duration::from_millis(20)),
                    None
                );
                let (release, other) = if release_first {
                    (first, second)
                } else {
                    (second, first)
                };
                assert_eq!(presses.release(release), Some(id));
                assert_eq!(presses.release(other), None);
            }
        }
    }

    #[test]
    fn delayed_other_path_after_release_does_not_reactivate_a_hold() {
        let at = Instant::now();
        let global = token(InputSource::Global, 0);
        let focused = token(InputSource::Focused, 1);
        let mut presses = Presses::default();
        let id = presses.press(global.clone(), at).unwrap();
        assert_eq!(presses.release(&global), Some(id));
        assert_eq!(
            presses.press(focused.clone(), at + Duration::from_millis(50)),
            None
        );
        assert_eq!(presses.release(&focused), None);
    }

    #[test]
    fn repeats_are_ignored_but_rapid_distinct_presses_are_kept() {
        let at = Instant::now();
        let focused = token(InputSource::Focused, 1);
        let global = token(InputSource::Global, 0);
        let mut presses = Presses::default();
        for n in 0..3 {
            let time = at + Duration::from_millis(n * 15);
            let id = presses.press(focused.clone(), time).unwrap();
            assert_eq!(presses.press(focused.clone(), time), None);
            assert_eq!(presses.release(&focused), Some(id));
        }
        // The second delivery path gets one counterpart per original press.
        for n in 0..3 {
            assert_eq!(
                presses.press(global.clone(), at + Duration::from_millis(50 + n)),
                None
            );
            assert_eq!(presses.release(&global), None);
        }
    }

    #[test]
    fn cross_path_after_window_and_other_clients_remain_independent() {
        let at = Instant::now();
        let global = token(InputSource::Global, 0);
        let focused = token(InputSource::Focused, 1);
        let mut presses = Presses::default();
        let first = presses.press(global.clone(), at).unwrap();
        assert_eq!(presses.release(&global), Some(first));
        assert!(
            presses
                .press(focused.clone(), at + Duration::from_millis(101))
                .is_some()
        );
        assert!(
            presses
                .press(
                    token(InputSource::Focused, 2),
                    at + Duration::from_millis(110)
                )
                .is_some()
        );
    }

    #[test]
    fn disconnect_releases_paired_hold_and_old_generation_cannot_release_new_one() {
        let at = Instant::now();
        let global = token(InputSource::Global, 0);
        let focused = token(InputSource::Focused, 9);
        let mut presses = Presses::default();
        let first = presses.press(global.clone(), at).unwrap();
        assert_eq!(presses.press(focused, at), None);
        assert_eq!(presses.disconnect(9), vec![first]);
        assert_eq!(presses.release(&global), None);
        let new = (2, "marker".into(), InputSource::Global, 0);
        let next = presses.press(new.clone(), at).unwrap();
        assert_ne!(next, first);
        assert_eq!(presses.release(&global), None);
        assert_eq!(presses.release(&new), Some(next));
    }

    #[test]
    fn plugin_hotkeys_enforce_target_grants_and_allow_release_after_revoke() {
        use isocast_protocol::plugin::Permissions;
        let daemon = Arc::new(Daemon::default());
        let setup = Setup::quick(&["tone".into()]).unwrap();
        daemon.state.lock().setup = Some(setup);
        let mk = |methods: &[&str]| {
            Arc::new(crate::plugins::Scope::new(
                "deck",
                &Permissions {
                    methods: methods.iter().map(|m| (*m).to_string()).collect(),
                    ..Default::default()
                },
            ))
        };
        let bind = |action: &str, args: Value| Binding {
            keys: "f13".into(),
            action: action.into(),
            args,
        };
        {
            let _p = crate::PluginCaller::set(&mk(&["hotkeys_input"]));
            for (action, args) in [
                ("cover.off", json!({})),
                ("cover.toggle", json!({})),
                ("studio.toggle", json!({})),
                ("streaming.start", json!({})),
                ("audio.mute", json!({"source": "tone"})),
                ("audio.push_to_talk", json!({"source": "tone"})),
                (
                    "program.screenshot",
                    json!({"path": std::env::temp_dir().join("shot.png")}),
                ),
            ] {
                let err = daemon
                    .fire_hotkey("press:1", &bind(action, args), Phase::Press, None)
                    .unwrap_err();
                assert_eq!(err.code, RpcError::NOT_PERMITTED, "{action}: {err:?}");
            }
        }
        // D05-03: program.screenshot also requires permissions.recordings = "write".
        {
            use isocast_protocol::plugin::RecordingsAccess;
            let shot =
                std::env::temp_dir().join(format!("isocast-hk-shot-{}.png", std::process::id()));
            for access in [None, Some(RecordingsAccess::Read)] {
                let scope = Arc::new(crate::plugins::Scope::new(
                    "deck",
                    &Permissions {
                        methods: vec!["snapshot".into()],
                        recordings: access,
                        ..Default::default()
                    },
                ));
                let _p = crate::PluginCaller::set(&scope);
                let err = daemon
                    .fire_hotkey(
                        "press:shot",
                        &bind("program.screenshot", json!({"path": &shot})),
                        Phase::Press,
                        None,
                    )
                    .unwrap_err();
                assert_eq!(err.code, RpcError::NOT_PERMITTED, "{err:?}");
                assert!(err.message.contains("permissions.recordings"), "{err:?}");
            }
            let write_scope = crate::plugins::Scope::new(
                "deck",
                &Permissions {
                    methods: vec!["snapshot".into()],
                    recordings: Some(RecordingsAccess::Write),
                    ..Default::default()
                },
            );
            assert!(plugin_action_refusal(&write_scope, "program.screenshot").is_none());
            assert!(!shot.exists());
        }
        // Cues invoke fire_hotkey with only the target grant (no hotkeys_input).
        {
            let _p = crate::PluginCaller::set(&mk(&["cue_set", "cover"]));
            daemon
                .fire_hotkey("cue:1", &bind("cover.on", json!({})), Phase::Press, None)
                .unwrap();
            assert!(daemon.cover.on());
            let err = daemon
                .hotkeys_input(
                    InputParams {
                        keys: "f13".into(),
                        phase: Phase::Press,
                    },
                    1,
                )
                .unwrap_err();
            assert_eq!(err.code, RpcError::NOT_PERMITTED);
        }
        // A held push-key must still release after the plugin scope is revoked.
        let ptt_scope = mk(&["hotkeys_input", "apply"]);
        let ptt = bind("audio.push_to_talk", json!({"source": "tone"}));
        {
            let _p = crate::PluginCaller::set(&ptt_scope);
            daemon
                .fire_hotkey("press:9", &ptt, Phase::Press, None)
                .unwrap();
            assert!(daemon.state.read().hotkey_holds.contains_key("press:9"));
            ptt_scope.revoke();
            assert_eq!(
                daemon
                    .fire_hotkey("press:10", &ptt, Phase::Press, None)
                    .unwrap_err()
                    .code,
                RpcError::NOT_PERMITTED
            );
            daemon
                .fire_hotkey("press:9", &ptt, Phase::Release, None)
                .unwrap();
            assert!(!daemon.state.read().hotkey_holds.contains_key("press:9"));
        }
    }

    #[test]
    fn cover_on_shuts_gate_on_full_or_pending_and_shutdown_blocks_toggle_off() {
        let daemon = Arc::new(Daemon::default());
        let (urgent, _blocked) = mpsc::sync_channel(0);
        assert!(daemon.hotkeys.urgent.set(urgent).is_ok());
        {
            let mut reg = daemon.hotkeys.registered.lock();
            reg.pending = true;
            reg.bindings = serde_json::from_value(json!({
                "hide": {"keys": "f14", "action": "cover.on"}
            }))
            .unwrap();
        }
        let reply = daemon
            .hotkeys_input(
                InputParams {
                    keys: "f14".into(),
                    phase: Phase::Press,
                },
                1,
            )
            .unwrap();
        assert_eq!(reply["queued"], true);
        assert!(daemon.cover.on());
        assert!(daemon.hotkeys.pending_cover_on.load(Ordering::Acquire));

        daemon.set_cover(crate::cover::Ask::On, None);
        daemon.shutting_down.store(true, Ordering::SeqCst);
        let toggle = Binding {
            keys: "f15".into(),
            action: "cover.toggle".into(),
            args: json!({}),
        };
        let err = daemon
            .fire_hotkey("press:1", &toggle, Phase::Press, None)
            .unwrap_err();
        assert_eq!(err.code, RpcError::WRONG_STATE);
        assert!(daemon.cover.on());
    }
}
