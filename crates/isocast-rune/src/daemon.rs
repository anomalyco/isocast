//! The link to isocastd, through `isocast-client` as the CLI uses it: a
//! worker thread that makes calls in order (any method of the API, by
//! [`Method`]; the ones that can take long don't hold up the rest), and a
//! watcher thread that follows the daemon's events and
//! reconnects when it goes away. Nothing here knows what the calls mean;
//! replies and events go back to the window's thread as [`Update`]s, where
//! `App` hands each reply to the closure that asked for it.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use isocast_client::{Client, DaemonError, HangUp};
use isocast_protocol::api::{Event, EventKind, Live, Method, RpcError, WatchParams};
use serde_json::Value;

/// A call to make, numbered so its reply finds its way back.
#[derive(Debug)]
pub struct Request {
    pub id: u64,
    /// The [`link`] generation when the window queued this call.
    pub generation: u64,
    pub method: Method,
}

/// A local bug-report call targeting an in-process `app-` preview. It never
/// talks to isocastd, so its reply must survive a disconnect.
pub fn is_offline_report(method: &Method) -> bool {
    crate::engine::is_local()
        && matches!(
            method,
            Method::BugReport(params)
                if params.preview_id.as_deref().is_some_and(|id| id.starts_with("app-"))
        )
}

fn offline_preview_params(
    method: &Method,
) -> Option<&isocast_protocol::diagnostics::BugReportParams> {
    if !crate::engine::is_local() {
        return None;
    }
    match method {
        Method::BugReport(params) if !params.submit && params.preview_id.is_none() => Some(params),
        _ => None,
    }
}

/// Why a call failed: the daemon's refusal (with its JSON-RPC code), or no
/// daemon to ask (`code` is `None`).
#[derive(Debug, Clone)]
pub struct CallError {
    pub message: String,
    pub code: Option<i64>,
}

impl CallError {
    /// The setup changed since the revision the call was made against.
    pub fn is_stale(&self) -> bool {
        self.code == Some(RpcError::WRONG_STATE) && self.message.contains("revision")
    }

    /// This daemon doesn't have the method (an older isocastd).
    pub fn is_unknown_method(&self) -> bool {
        self.code == Some(RpcError::METHOD_NOT_FOUND)
    }
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// The state of the link, as the window shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Connecting,
    Connected,
    /// It was connected and went away; reconnecting.
    Disconnected,
    /// It couldn't be reached at all (not launched, or refused).
    Failed,
    /// A remote engine answered with another version (decision 7): it
    /// can't be controlled until the two match. The reason names both.
    Mismatch,
    /// A remote engine presented a key other than the one paired with: it
    /// was reinstalled (or something else answers at its address), so it
    /// must be paired again.
    IdentityChanged,
}

/// What comes back to the window's thread.
#[derive(Debug)]
pub enum Update {
    /// The reply to call `id`.
    Reply {
        id: u64,
        result: Result<Value, CallError>,
    },
    /// The [`link`] generation of a newly established watcher connection, sent
    /// just before `Link(Connected, ..)` so calls are stamped with the
    /// generation the window thread actually observed.
    Generation(u64),
    /// The link changed (with why, when it isn't connected).
    Link(Link, String),
    EngineNotice(&'static str, String),
    /// Watching (again): the live setup as it is now. A daemon that
    /// restarted numbers its revisions afresh.
    Watching(Box<Live>),
    /// An event from the daemon.
    Event(Box<Event>),
    /// A remote engine said who it is (`hello`): its name, operating system
    /// and version, on each connection of the window's watcher.
    Hello(Box<isocast_protocol::hello::Hello>),
}

/// Start the worker and the watcher. `deliver` runs on their threads and
/// must hand the update to the window's thread.
/// Set while an app update finishes (src/update.rs): isocastd was stopped
/// so the new app starts its own, so this one doesn't launch it again.
pub static NO_LAUNCH: AtomicBool = AtomicBool::new(false);

/// Counts the watcher's connections: when it has connected again, the
/// engine (or the link to it) went away meanwhile, so the worker's own
/// connection is dead too and is replaced before the next call, instead of
/// failing that call (a pulled cable to a remote engine, a restart).
static LINK_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The watcher is connected now (its `watch` is live).
static LINK_UP: AtomicBool = AtomicBool::new(false);

/// Whether the window's link to its engine is up now, and its generation
/// (it changes each time the watcher connects again): a stream opened on
/// another generation went with the link it began on.
pub fn link() -> (bool, u64) {
    (
        LINK_UP.load(Ordering::SeqCst),
        LINK_GENERATION.load(Ordering::SeqCst),
    )
}

/// A connection to the window's engine (src/engine.rs). Only this
/// machine's engine is ever launched; another computer's is connected to,
/// or not.
pub fn connect() -> anyhow::Result<Client> {
    if !crate::engine::is_local() {
        let engine = crate::engine::current();
        return engine
            .connect()?
            .ok_or_else(|| anyhow::anyhow!("the engine isn't reachable"));
    }
    if NO_LAUNCH.load(Ordering::SeqCst) {
        Client::connect()?.ok_or_else(|| anyhow::anyhow!("isocastd was stopped for an update"))
    } else {
        Client::connect_or_launch()
    }
}

/// Connect a secondary socket while the watcher already holds a live local
/// link, skipping a redundant `hello` and `shutdown_if_idle` handoff.
pub(crate) fn connect_secondary() -> anyhow::Result<Client> {
    if crate::engine::is_local() && LINK_UP.load(Ordering::SeqCst) {
        return Client::connect_local()?.ok_or_else(|| anyhow::anyhow!("isocastd isn't running"));
    }
    connect()
}

/// Start the preview's existing engine path while the window opens its GPU.
/// The short-lived subscription is deliberately not an `engine` hold: it
/// cannot leave capture pinned if the app exits or window creation fails.
#[cfg(windows)]
pub fn prewarm_preview() {
    // Shared surfaces only exist for this machine's engine.
    if !crate::engine::is_local() {
        return;
    }
    let _ = thread::Builder::new()
        .name("preview preparation".into())
        .spawn(|| {
            let result = connect().and_then(|client| {
                client.shared_frames(isocast_protocol::api::SharedFramesParams {
                    target: "program".into(),
                    max_width: Some(1),
                    max_height: Some(1),
                    fps: Some(1),
                    slots: Some(2),
                    filtered: false,
                })
            });
            // No pixels are fetched or read. Dropping the stream closes its
            // pipe; normal preview subscribers take over, or the engine idles.
            if let Err(error) = result {
                isocast_diagnostics::diagnostic!("debug";
                    "preview preparation: {error:#}"
                );
            }
        });
}

/// A local engine sends levels many times a second while it runs. This quiet,
/// it is asked whether it is still there, and has this long to answer.
const QUIET: Duration = Duration::from_secs(3);
const ANSWER: Duration = Duration::from_secs(8);
/// When the watcher last heard from the engine.
static HEARD: Mutex<Option<Instant>> = Mutex::new(None);
/// The connections to this computer's engine, by a number of their own.
static OPEN: Mutex<BTreeMap<u64, HangUp>> = Mutex::new(BTreeMap::new());

/// A connection in [`OPEN`], for as long as it is used.
pub(crate) struct Held(u64);

impl Drop for Held {
    fn drop(&mut self) {
        OPEN.lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.0);
    }
}

pub(crate) fn hold(client: &Client) -> Option<Held> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let hang_up = (!client.is_remote()).then(|| client.hang_up().ok())??;
    OPEN.lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(id, hang_up);
    Some(Held(id))
}

#[derive(Debug, PartialEq, Eq)]
enum Probe {
    Fresh(Duration),
    Alive,
    Gone,
}

fn check_heard(heard: Option<Instant>, now: Instant, answers: impl FnOnce() -> bool) -> Probe {
    if let Some(at) = heard {
        let elapsed = now.saturating_duration_since(at);
        if elapsed < QUIET {
            return Probe::Fresh(QUIET - elapsed);
        }
    }
    if answers() { Probe::Alive } else { Probe::Gone }
}

/// An engine that hangs, or that the system is slow to clear away after a
/// crash, leaves its connections open and silent. Everything would wait for
/// it, and the window say it is live, for as long as that takes. A remote
/// engine's connections time out by themselves.
fn guard() {
    let mut probe: Option<(Client, u64)> = None;
    let mut wait = QUIET;
    loop {
        thread::sleep(wait);
        wait = Duration::from_secs(1);
        if !crate::engine::is_local() || !LINK_UP.load(Ordering::SeqCst) {
            probe = None;
            wait = QUIET;
            continue;
        }
        let generation = LINK_GENERATION.load(Ordering::SeqCst);
        let heard = *HEARD.lock().unwrap();
        match check_heard(heard, Instant::now(), || answers(&mut probe, generation)) {
            Probe::Fresh(left) => wait = left.max(Duration::from_millis(250)),
            Probe::Alive => {
                let mut slot = HEARD.lock().unwrap();
                if *slot == heard {
                    *slot = Some(Instant::now());
                }
                wait = QUIET;
            }
            Probe::Gone => {
                probe = None;
                if *HEARD.lock().unwrap() == heard {
                    isocast_diagnostics::diagnostic!("warn"; "isocastd doesn't answer; reconnecting");
                    for connection in OPEN.lock().unwrap_or_else(|p| p.into_inner()).values() {
                        connection.now();
                    }
                }
            }
        }
    }
}

fn ping(client: &mut Client, deadline: Instant) -> bool {
    match client.call_value_until("hello", None, deadline) {
        Ok(_) => true,
        // An older engine doesn't know the question, but it is there.
        Err(error) => error.downcast_ref::<DaemonError>().is_some(),
    }
}

fn answers(probe: &mut Option<(Client, u64)>, generation: u64) -> bool {
    if let Some((mut client, at)) = probe.take()
        && at == generation
    {
        let deadline = Instant::now() + ANSWER;
        if ping(&mut client, deadline) {
            *probe = Some((client, generation));
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        // The idle probe socket closed before the deadline; check once with a
        // fresh connection before hanging up active calls.
    }
    // `connect_local` has its own `BUSY_TIMEOUT` (10 s); start the reply
    // deadline after it accepts so a slow accept does not leave zero time for
    // `call_value_until` and falsely tear down active calls.
    let Ok(Some(mut client)) = Client::connect_local() else {
        return false;
    };
    if ping(&mut client, Instant::now() + ANSWER) {
        *probe = Some((client, generation));
        true
    } else {
        false
    }
}

fn spawn_worker(name: &str, deliver: impl Fn(Update) + Send + Clone + 'static) -> Sender<Request> {
    let (tx, rx) = channel();
    let fail = deliver.clone();
    thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            worker(
                rx,
                move |request, line| answer(request, line, &deliver),
                move |id, error| {
                    fail(Update::Reply {
                        id,
                        result: Err(error),
                    });
                },
            )
        })
        .expect("spawn a thread");
    tx
}

pub fn start(
    except: Vec<EventKind>,
    deliver: impl Fn(Update) + Send + Clone + 'static,
) -> Sender<Request> {
    let tx = spawn_worker("isocastd calls", deliver.clone());
    thread::Builder::new()
        .name("isocastd events".into())
        .spawn(move || watcher(except, deliver))
        .expect("spawn a thread");
    if crate::engine::is_local() {
        thread::Builder::new()
            .name("isocastd guard".into())
            .spawn(guard)
            .expect("spawn a thread");
    }
    tx
}

/// A worker with a connection of its own, for a call that can't wait behind
/// anything asked before it (`cover`).
#[allow(dead_code)] // The Rune app's.
pub fn start_urgent(deliver: impl Fn(Update) + Send + Clone + 'static) -> Sender<Request> {
    spawn_worker("isocastd urgent calls", deliver)
}

/// A worker's connection, and the link's generation it was made in.
type Line = Option<(Client, u64, Option<Held>)>;

const MAX_SLOW_CALLS: usize = 16;
/// Extra slots reserved for stop calls so saturated slow RPCs cannot starve
/// stopping a recording, stream, replay buffer or virtual camera.
const STOP_RESERVE: usize = 4;
const MAX_QUEUED_SLOW_CALLS: usize = 64;

#[derive(Default)]
struct SlowPool {
    running: usize,
    waiting: VecDeque<Request>,
}

struct SlowSlot {
    pool: Arc<Mutex<SlowPool>>,
    active: bool,
}

impl Drop for SlowSlot {
    fn drop(&mut self) {
        if self.active {
            self.pool.lock().unwrap_or_else(|p| p.into_inner()).running -= 1;
        }
    }
}

fn is_stop_call(method: &Method) -> bool {
    matches!(
        method,
        Method::Stop(_) | Method::StreamStop(_) | Method::ReplayStop(_) | Method::VirtualCameraStop
    )
}

fn worker<L: Default>(
    rx: Receiver<Request>,
    answer: impl Fn(Request, &mut L) + Send + Clone + 'static,
    fail: impl Fn(u64, CallError) + Send + Clone + 'static,
) {
    worker_with_limit(rx, MAX_SLOW_CALLS, answer, fail);
}

fn worker_with_limit<L: Default>(
    rx: Receiver<Request>,
    limit: usize,
    answer: impl Fn(Request, &mut L) + Send + Clone + 'static,
    fail: impl Fn(u64, CallError) + Send + Clone + 'static,
) {
    let limit = limit.max(1);
    let pool = Arc::new(Mutex::new(SlowPool::default()));
    let mut line = L::default();
    while let Ok(request) = rx.recv() {
        if !takes_long(&request.method) {
            let id = request.id;
            if let Err(message) =
                isocast_diagnostics::contain("isocastd call", || answer(request, &mut line))
            {
                line = L::default();
                isocast_diagnostics::diagnostic!("error"; "{message}");
                fail(
                    id,
                    CallError {
                        message,
                        code: None,
                    },
                );
            }
            continue;
        }
        // What was asked before it is done; what comes next, a scene switch or
        // a mute, can't wait for it. Bound concurrent slow-call threads and
        // queue overflow instead of blocking this worker.
        let id = request.id;
        let spawn = {
            let mut guard = pool.lock().unwrap_or_else(|p| p.into_inner());
            let stop = is_stop_call(&request.method);
            let cap = if stop {
                limit.saturating_add(STOP_RESERVE)
            } else {
                limit
            };
            if guard.running < cap {
                guard.running += 1;
                Some(request)
            } else if guard.waiting.len() < MAX_QUEUED_SLOW_CALLS {
                if stop {
                    guard.waiting.push_front(request);
                } else {
                    guard.waiting.push_back(request);
                }
                None
            } else {
                drop(guard);
                fail(
                    id,
                    CallError {
                        message: "Too many slow calls are already waiting on isocastd".into(),
                        code: None,
                    },
                );
                None
            }
        };
        let Some(first) = spawn else { continue };
        let thread_pool = pool.clone();
        let thread_answer = answer.clone();
        let thread_fail = fail.clone();
        let spawned = thread::Builder::new()
            .name("isocastd slow call".into())
            .spawn(move || {
                let mut slot = SlowSlot {
                    pool: thread_pool,
                    active: true,
                };
                let mut current = first;
                loop {
                    let id = current.id;
                    if let Err(message) = isocast_diagnostics::contain("isocastd slow call", || {
                        thread_answer(current, &mut L::default());
                    }) {
                        isocast_diagnostics::diagnostic!("error"; "{message}");
                        thread_fail(
                            id,
                            CallError {
                                message,
                                code: None,
                            },
                        );
                    }
                    let next = {
                        let mut guard = slot.pool.lock().unwrap_or_else(|p| p.into_inner());
                        let take = guard.running <= limit
                            || guard
                                .waiting
                                .front()
                                .is_some_and(|req| is_stop_call(&req.method));
                        match take.then(|| guard.waiting.pop_front()).flatten() {
                            Some(next) => Some(next),
                            None => {
                                guard.running -= 1;
                                slot.active = false;
                                None
                            }
                        }
                    };
                    let Some(next) = next else { break };
                    current = next;
                }
            });
        if let Err(error) = spawned {
            pool.lock().unwrap_or_else(|p| p.into_inner()).running -= 1;
            fail(
                id,
                CallError {
                    message: format!("Couldn't start call thread: {error}"),
                    code: None,
                },
            );
        }
    }
}

/// Calls the engine answers once a network, a disk, a device, the Keychain or
/// a person has. Exhaustive so every new `Method` is classified explicitly;
/// `Apply`, `Get` and history/scene edits stay ordered on the worker's line.
#[allow(clippy::match_like_matches_macro)]
fn takes_long(method: &Method) -> bool {
    match method {
        Method::Start(_)
        | Method::Stop(_)
        | Method::Split
        | Method::Pause
        | Method::Resume
        | Method::Devices
        | Method::StreamStart(_)
        | Method::StreamStop(_)
        | Method::StreamKeySet(_)
        | Method::StreamKeyClear(_)
        | Method::ReplayStart(_)
        | Method::ReplayStop(_)
        | Method::ReplaySave(_)
        | Method::VirtualCameraStart
        | Method::VirtualCameraStop
        | Method::VirtualCameraInstall
        | Method::VirtualCameraRemove
        | Method::ScreenPick(_)
        | Method::RequestPermissions(_)
        | Method::OpenPermissionSettings { .. }
        | Method::ImportObs(_)
        | Method::LibraryImport(_)
        | Method::LibraryImportObs(_)
        | Method::LibrarySwitch(_)
        | Method::ObsDiscover(_)
        | Method::InitSetup(_)
        | Method::Shutdown
        | Method::ShutdownIfIdle
        | Method::HideApp(_)
        | Method::RemoteEnable(_)
        | Method::Doctor(_)
        | Method::Tune(_)
        | Method::Snapshot(_)
        | Method::Frame(_)
        | Method::Frames(_)
        | Method::SharedFrames(_)
        | Method::WhepOffer(_)
        | Method::SpeedTest(_)
        | Method::Optimize(_)
        | Method::MachineCalibrate
        | Method::BugReport(_)
        | Method::TakeExportNle(_)
        | Method::ChatRead(_)
        | Method::ApplyChecked(_)
        | Method::PluginAdd(_)
        // A plugin's own process answers, once it has started, and can hang.
        | Method::Vst3List(_)
        | Method::Vst3Params(_)
        | Method::Vst3SetParam(_)
        | Method::Vst3OpenEditor(_)
        | Method::Vst3CloseEditor(_) => true,
        Method::Status
        | Method::Get(_)
        | Method::Plan(_)
        | Method::Apply(_)
        | Method::HistoryList(_)
        | Method::HistoryDiff(_)
        | Method::HistoryRestore(_)
        | Method::HistoryCheckpoint(_)
        | Method::HistoryUndo(_)
        | Method::Watch(_)
        | Method::RequestStop(_)
        | Method::Marker { .. }
        | Method::RefreshBrowser { .. }
        | Method::SwitchScene { .. }
        | Method::Preview { .. }
        | Method::Take { .. }
        | Method::Engine { .. }
        | Method::Permissions
        | Method::StreamDestinationAdd(_)
        | Method::StreamDestinationRemove { .. }
        | Method::StreamDestinationSet(_)
        | Method::CanvasAdd(_)
        | Method::CanvasSet(_)
        | Method::CanvasRemove { .. }
        | Method::Library
        | Method::LibraryGet(_)
        | Method::LibraryCreate(_)
        | Method::LibraryRename(_)
        | Method::LibraryDelete(_)
        | Method::PluginList
        | Method::PluginRemove(_)
        | Method::PluginSetEnabled(_)
        | Method::DataGet(_)
        | Method::DataSet(_)
        | Method::DataDelete(_)
        | Method::Logs(_)
        | Method::ReportFile(_)
        | Method::HotkeysGet
        | Method::HotkeysSet(_)
        | Method::HotkeysActions
        | Method::HotkeysInput(_)
        | Method::VirtualCameraStatus
        | Method::EncoderOptions
        | Method::ClearPreview
        | Method::DebugStatus
        | Method::DebugSet(_)
        | Method::ListProjects(_)
        | Method::RenameProject(_)
        | Method::EstimateCapacity(_)
        | Method::ReplayStatus(_)
        | Method::WebsocketStatus
        | Method::WebsocketEnable(_)
        | Method::WebsocketDisable
        | Method::RemoteStatus
        | Method::RemoteDisable
        | Method::RemotePairBegin
        | Method::RemotePairFinish
        | Method::RemoteClients
        | Method::RemoteRevoke(_)
        | Method::ClearCanvasPreview { .. }
        | Method::ProjectorOpen(_)
        | Method::ProjectorClose(_)
        | Method::ProjectorList
        | Method::ProjectorPlace(_)
        | Method::MachineProfile
        | Method::MachineCancel
        | Method::GpuAdapter
        | Method::Hello
        | Method::FolderRoots
        | Method::FolderRootsSet(_)
        | Method::FilesRoots
        | Method::FilesList(_)
        | Method::WhepClose
        | Method::UnhideApp(_)
        | Method::TemplateList
        | Method::ShowList(_)
        | Method::ShowGet(_)
        | Method::ShowChapters(_)
        | Method::TemplateApply(_)
        | Method::Overview
        | Method::CueSet(_)
        | Method::CueList
        | Method::CueCancel(_)
        | Method::CueHold(_)
        | Method::Cover(_)
        | Method::MouseZoom(_) => false,
    }
}

fn answer(request: Request, client: &mut Line, deliver: &impl Fn(Update)) {
    // Offline previews live in this process. Never regenerate one for
    // Send (or retry a send whose reply may have been lost).
    if crate::engine::is_local()
        && let Method::BugReport(params) = &request.method
        && let Some(id) = params
            .preview_id
            .as_deref()
            .and_then(|id| id.strip_prefix("app-"))
    {
        let mut params = params.clone();
        params.preview_id = Some(id.into());
        deliver(Update::Reply {
            id: request.id,
            result: offline_report(&params),
        });
        return;
    }
    let state = link();
    if client
        .as_ref()
        .is_some_and(|(_, at, _)| !state.0 || *at != state.1)
    {
        *client = None;
    }
    if request_is_stale(request.generation, state) {
        deliver_stale(request, deliver);
        return;
    }
    let generation = state.1;
    let connection = match client.take() {
        Some((c, at, held)) if at == generation => Ok((c, held)),
        _ => connect_secondary().map(|c| {
            let held = hold(&c);
            (c, held)
        }),
    };
    let (mut c, held) = match connection {
        Ok(connection) => connection,
        Err(error) => {
            if let Some(params) = offline_preview_params(&request.method) {
                deliver(Update::Reply {
                    id: request.id,
                    result: offline_report(params),
                });
                return;
            }
            deliver(Update::Reply {
                id: request.id,
                result: Err(CallError {
                    message: format!("Can't reach isocastd: {error:#}"),
                    code: None,
                }),
            });
            return;
        }
    };
    if request_is_stale(request.generation, link()) {
        deliver_stale(request, deliver);
        return;
    }
    let result: anyhow::Result<Value> = c.call(request.method);
    let result = match result {
        Ok(value) => {
            *client = Some((c, generation, held));
            Ok(value)
        }
        Err(error) => match error.downcast_ref::<DaemonError>() {
            // The daemon refused: the connection is still good.
            Some(refusal) => {
                *client = Some((c, generation, held));
                Err(CallError {
                    message: refusal.0.message.clone(),
                    code: Some(refusal.code()),
                })
            }
            None => Err(CallError {
                message: format!("Lost isocastd: {error:#}"),
                code: None,
            }),
        },
    };
    deliver(Update::Reply {
        id: request.id,
        result,
    });
}

fn request_is_stale(request_generation: u64, (up, generation): (bool, u64)) -> bool {
    !up || request_generation != generation
}

fn deliver_stale(request: Request, deliver: &impl Fn(Update)) {
    let result = match offline_preview_params(&request.method) {
        Some(params) => offline_report(params),
        None => Err(CallError {
            message: "Lost the connection to isocastd".into(),
            code: None,
        }),
    };
    deliver(Update::Reply {
        id: request.id,
        result,
    });
}

fn offline_report(
    params: &isocast_protocol::diagnostics::BugReportParams,
) -> Result<Value, CallError> {
    let mut report =
        isocast_diagnostics::bundle::disconnected(params).map_err(|message| CallError {
            message,
            code: None,
        })?;
    report.preview_id = report.preview_id.map(|id| format!("app-{id}"));
    Ok(serde_json::json!(report))
}

const WATCH_RETRY: Duration = Duration::from_millis(250);
const WATCH_MAX_RETRY: Duration = Duration::from_secs(5);
const WATCH_HEALTHY: Duration = Duration::from_secs(5);

fn next_backoff(delay: Duration, connected_for: Option<Duration>) -> (Duration, Duration) {
    let wait = if connected_for.is_some_and(|elapsed| elapsed >= WATCH_HEALTHY) {
        WATCH_RETRY
    } else {
        delay
    };
    (wait, (wait * 2).min(WATCH_MAX_RETRY))
}

/// Next watcher sleep and following backoff delay, or `None` when `blocked`
/// (remote version mismatch, changed identity, or rejected client certificate):
/// retrying cannot succeed until a person updates or pairs again.
fn retry_after(
    blocked: Option<Link>,
    delay: Duration,
    connected_for: Option<Duration>,
) -> Option<(Duration, Duration)> {
    blocked
        .is_none()
        .then(|| next_backoff(delay, connected_for))
}

/// Convert one `Client::watch_some` item without echoing raw event lines on
/// decode errors. Valid JSON that does not match this build's `Event` enum
/// (such as a newer local engine's event kind) is skipped instead of
/// triggering a reconnect storm.
fn decode_event(item: anyhow::Result<Event>) -> anyhow::Result<Option<Event>> {
    match item {
        Ok(event) => Ok(Some(event)),
        Err(error) => {
            if let Some(json_err) = error.downcast_ref::<serde_json::Error>() {
                if json_err.is_data() {
                    isocast_diagnostics::diagnostic!(
                        "warn";
                        "ignoring unrecognized isocastd event (line {}, column {})",
                        json_err.line(),
                        json_err.column()
                    );
                    return Ok(None);
                }
                anyhow::bail!(
                    "isocastd sent an unreadable event (line {}, column {})",
                    json_err.line(),
                    json_err.column()
                );
            }
            Err(error)
        }
    }
}

/// Follow the daemon's events; reconnect with back-off when it goes away.
/// A remote engine's `hello` goes to the window first; an engine of another
/// version, or one whose identity changed, is shown as such and stops
/// retrying (nothing else may be called on it).
fn watcher(except: Vec<EventKind>, deliver: impl Fn(Update)) {
    let mut delay = WATCH_RETRY;
    let mut ever_connected = false;
    let mut active_except = except.clone();
    deliver(Update::Link(Link::Connecting, String::new()));
    loop {
        let mut blocked = None;
        let mut connected_at = None;
        let mut tried_filter = false;
        let result = connect().and_then(|client| {
            if let Some(hello) = client.hello() {
                deliver(Update::Hello(Box::new(hello.clone())));
            }
            if let Some(why) = client.compatibility_error() {
                blocked = Some(Link::Mismatch);
                anyhow::bail!("{why}");
            }
            let pending = client.pending_update().cloned();
            let warning = client.handoff_warning().map(str::to_owned);
            let _held = hold(&client);
            let params = (!active_except.is_empty()).then(|| {
                tried_filter = true;
                WatchParams::except(&active_except)
            });
            let (live, events) = client.watch_some(params)?;
            *HEARD.lock().unwrap() = Some(Instant::now());
            let notice = if let Some(update) = pending {
                let next = if update.automatic_in_app {
                    format!("Isocast updates it to {} {}.", update.target, update.when())
                } else {
                    let mut next = format!(
                        "To update it to {} {}, quit and reopen Isocast.",
                        update.target,
                        update.when(),
                    );
                    if live
                        .setup
                        .as_ref()
                        .is_some_and(|setup| setup.developer.enabled)
                    {
                        next.push_str(" You can also choose Developer › Restart Engine.");
                    }
                    next
                };
                Some((
                    "Engine update waiting",
                    format!(
                        "Isocast’s engine ({}) is still {}. {next}",
                        update.running, update.activity
                    ),
                ))
            } else {
                warning.map(|s| ("Engine version differs", s))
            };
            let generation = LINK_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
            LINK_UP.store(true, Ordering::SeqCst);
            connected_at = Some(Instant::now());
            ever_connected = true;
            deliver(Update::Generation(generation));
            deliver(Update::Link(
                Link::Connected,
                notice.as_ref().map(|(_, s)| s.clone()).unwrap_or_default(),
            ));
            if let Some((title, message)) = notice {
                deliver(Update::EngineNotice(title, message));
            }
            deliver(Update::Watching(Box::new(live)));
            for event in events {
                let event = decode_event(event)?;
                *HEARD.lock().unwrap() = Some(Instant::now());
                if let Some(event) = event {
                    deliver(Update::Event(Box::new(event)));
                }
            }
            Ok(())
        });
        if LINK_UP.swap(false, Ordering::SeqCst) {
            LINK_GENERATION.fetch_add(1, Ordering::SeqCst);
        }
        // A busy 0.0.16 engine kept running during a pending update does not
        // know `ChatChanged`; drop it first (keeping `Levels` excluded on
        // projectors), then fall back to an unfiltered watch if still refused.
        if connected_at.is_none()
            && tried_filter
            && result.as_ref().is_err_and(|error| {
                error
                    .downcast_ref::<DaemonError>()
                    .is_some_and(|e| e.code() == RpcError::INVALID_PARAMS)
            })
        {
            if let Some(at) = active_except
                .iter()
                .position(|kind| *kind == EventKind::ChatChanged)
            {
                active_except.remove(at);
            } else {
                active_except.clear();
            }
            continue;
        }
        if connected_at.is_some() {
            active_except.clone_from(&except);
        }
        let reason = match &result {
            Ok(()) => "isocastd closed the connection".to_string(),
            Err(error) => format!("{error:#}"),
        };
        if let Err(error) = &result
            && blocked.is_none()
            && isocast_client::remote::identity_changed(error)
        {
            blocked = Some(Link::IdentityChanged);
        }
        let link = match blocked {
            Some(link) => link,
            None if ever_connected => Link::Disconnected,
            None => Link::Failed,
        };
        deliver(Update::Link(link, reason));
        let Some((wait, next_delay)) =
            retry_after(blocked, delay, connected_at.map(|at| at.elapsed()))
        else {
            // Another version, changed key, or rejected client certificate
            // needs a person (an update, or pairing again in a new window).
            break;
        };
        delay = next_delay;
        thread::sleep(wait);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_quiet_engine_that_doesnt_answer_is_given_up() {
        let now = Instant::now();
        let Some(long_ago) = now.checked_sub(2 * QUIET) else {
            return;
        };
        assert_eq!(
            check_heard(Some(now), now, || panic!("it was just heard")),
            Probe::Fresh(QUIET)
        );
        assert_eq!(check_heard(Some(long_ago), now, || true), Probe::Alive);
        // After refreshing `heard` to `now`, a check 1 s later does not probe.
        assert_eq!(
            check_heard(Some(now), now + Duration::from_secs(1), || {
                panic!("probed again before QUIET")
            }),
            Probe::Fresh(QUIET - Duration::from_secs(1))
        );
        assert_eq!(check_heard(Some(long_ago), now, || false), Probe::Gone);
    }

    #[test]
    fn a_slow_call_holds_up_nothing_but_waits_for_what_came_before() {
        use isocast_protocol::api::{StreamKeyParams, StreamKeyTarget};

        for method in [
            Method::Split,
            Method::Pause,
            Method::Resume,
            Method::Devices,
            Method::ShutdownIfIdle,
            Method::ObsDiscover(None),
            Method::Vst3List(None),
            Method::RemoteEnable(None),
            Method::StreamKeySet(Box::new(StreamKeyParams {
                key: "k".into(),
                target: StreamKeyTarget::default(),
            })),
            Method::StreamKeyClear(Box::default()),
        ] {
            assert!(takes_long(&method), "{method:?} should run off-line");
        }
        assert!(!takes_long(&Method::Get(None)));
        assert!(!takes_long(&Method::Status));

        let (asks, rx) = channel();
        let (tell, told) = channel();
        let (fail_tx, failed) = channel();
        let (go, gate) = channel::<()>();
        let gate = Arc::new(Mutex::new(gate));
        thread::spawn(move || {
            worker_with_limit(
                rx,
                1,
                move |request: Request, _: &mut ()| {
                    match request.method {
                        Method::StreamStart(_) => gate.lock().unwrap().recv().unwrap(),
                        Method::Split => panic!("boom"),
                        Method::Library => thread::sleep(Duration::from_millis(50)),
                        _ => {}
                    }
                    tell.send(request.id).unwrap();
                },
                move |id, err| {
                    fail_tx.send((id, err.message)).unwrap();
                },
            )
        });
        for (id, method) in [
            Method::Library,
            Method::StreamStart(None),
            Method::Split,
            Method::StreamStop(None),
            Method::Status,
            Method::CueList,
        ]
        .into_iter()
        .enumerate()
        {
            asks.send(Request {
                id: id as u64,
                generation: 1,
                method,
            })
            .unwrap();
        }
        let next = || told.recv_timeout(Duration::from_secs(5)).ok();
        // Library finishes first; StreamStop uses the stop reserve and
        // Status/CueList stay unblocked while StreamStart is gated and Split
        // waits in the bounded pool.
        assert_eq!(next(), Some(0));
        let mut fast = [next(), next(), next()];
        fast.sort();
        assert_eq!(fast, [Some(3), Some(4), Some(5)]);
        go.send(()).unwrap();
        assert_eq!(next(), Some(1));
        // Queued Split runs next, panics, and delivers an error instead of leaking.
        let (id, message) = failed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(id, 2);
        assert!(message.contains("boom"), "{message}");
    }

    #[test]
    fn backoff_decode_and_stale_generation_guards() {
        use anyhow::Context as _;

        // Immediate EOF backs off instead of resetting to 250 ms.
        let (w1, d1) = next_backoff(WATCH_RETRY, Some(Duration::from_millis(10)));
        let (w2, d2) = next_backoff(d1, Some(Duration::from_secs(1)));
        assert_eq!((w1, d1), (WATCH_RETRY, Duration::from_millis(500)));
        assert_eq!(
            (w2, d2),
            (Duration::from_millis(500), Duration::from_secs(1))
        );
        // Healthy >= 5 s resets backoff to WATCH_RETRY.
        let (w3, d3) = next_backoff(Duration::from_secs(4), Some(WATCH_HEALTHY));
        assert_eq!((w3, d3), (WATCH_RETRY, Duration::from_millis(500)));

        // Blocked links (identity changed / cert rejected, or version mismatch)
        // stop retrying instead of looping every 10 s.
        assert_eq!(
            retry_after(Some(Link::IdentityChanged), WATCH_RETRY, None),
            None
        );
        assert_eq!(
            retry_after(
                Some(Link::IdentityChanged),
                Duration::from_secs(4),
                Some(WATCH_HEALTHY),
            ),
            None
        );
        assert_eq!(retry_after(Some(Link::Mismatch), WATCH_RETRY, None), None);
        assert_eq!(
            retry_after(None, WATCH_RETRY, None),
            Some((WATCH_RETRY, Duration::from_millis(500)))
        );

        // Unknown event variant (valid JSON) is skipped; syntax error omits raw line.
        let raw_unknown = r#"{"type":"future_event","secret":"do-not-echo"}"#;
        let err = serde_json::from_str::<Event>(raw_unknown)
            .with_context(|| format!("isocastd sent an unreadable event: {raw_unknown}"));
        assert!(decode_event(err).unwrap().is_none());

        let raw_bad = "{not json secret-token";
        let err = serde_json::from_str::<Event>(raw_bad)
            .with_context(|| format!("isocastd sent an unreadable event: {raw_bad}"));
        let msg = format!("{:#}", decode_event(err).unwrap_err());
        assert!(!msg.contains("secret-token"), "{msg}");

        // Stale or disconnected requests are never replayed.
        assert!(!request_is_stale(1, (true, 1)));
        assert!(request_is_stale(1, (false, 1)));
        assert!(request_is_stale(1, (false, 2)));
        assert!(request_is_stale(1, (true, 3)));
    }
}
