//! Who the request being answered on this thread came from
//! (docs/remote-engines.md, decisions 4, 13, 15 and 20): `handle` and the
//! obs-websocket bridge set it for each request, and the methods that
//! treat callers differently read it here — local-only refusals, stream
//! keys cleared when a network caller moves a destination, and the `by`
//! that events carry.

use std::cell::RefCell;

use isocast_protocol::caller::Caller;
use isocast_protocol::hello::{BuildIdentity, EngineOs, Hello, PROTOCOL, Provenance};

use super::*;

thread_local! {
    static CALLER: RefCell<Caller> = RefCell::new(Caller::local());
    static REQUEST_BY: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Marks this thread as answering `caller`'s request until dropped (then
/// it's back to whoever it answered before: local, for threads that
/// answer nobody's).
pub(crate) struct Entered(Option<Caller>);

pub(crate) fn enter(caller: Caller) -> Entered {
    Entered(Some(CALLER.with(|current| current.replace(caller))))
}

impl Drop for Entered {
    fn drop(&mut self) {
        if let Some(before) = self.0.take() {
            CALLER.with(|current| *current.borrow_mut() = before);
        }
    }
}

/// Marks this thread as answering a request carrying top-level envelope `by`
/// until dropped (reset to the prior value on drop, like [`Entered`]).
pub(crate) struct RequestBy(Option<Option<String>>);

pub(crate) fn enter_request_by(by: Option<String>) -> RequestBy {
    let normalized = by.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    RequestBy(Some(REQUEST_BY.with(|current| current.replace(normalized))))
}

impl Drop for RequestBy {
    fn drop(&mut self) {
        if let Some(before) = self.0.take() {
            REQUEST_BY.with(|current| *current.borrow_mut() = before);
        }
    }
}

/// The caller this thread is answering.
pub(crate) fn current() -> Caller {
    CALLER.with(|current| current.borrow().clone())
}

/// Whether this thread is answering a local caller that is not a plugin.
/// Plugins connect over a local socket with `Caller::local()`, so machine,
/// path and credential boundaries check this instead of `Caller::is_local`.
pub(crate) fn is_local_owner() -> bool {
    current().is_local() && PluginCaller::current().is_none()
}

/// Whether the current request's advisory envelope `by` identifies an MCP
/// client (`"mcp"` or `"mcp:<client>"`, as `isocast mcp` stamps it).
/// Same-UID callers choose their own `by`, so this guards against MCP
/// mistakes and prompt injection, not a hostile local binary.
pub(crate) fn is_mcp() -> bool {
    REQUEST_BY.with(|current| {
        current
            .borrow()
            .as_deref()
            .is_some_and(|b| b == "mcp" || b.starts_with("mcp:"))
    })
}

/// Whether this thread is answering a local non-plugin, non-MCP caller (the
/// local app, CLI, startup, or an unsigned local RPC caller). Unlike
/// [`is_local_owner`], local `mcp` / `mcp:*` requests are held to the
/// folder-root, stream-key and credential guard rails.
pub(crate) fn is_local_unrestricted() -> bool {
    is_local_owner() && !is_mcp()
}

/// The client author label on the current request's JSON-RPC envelope (`by`),
/// if any. Kept separate from [`by`] so event `by` semantics stay network-only.
pub(crate) fn request_by() -> Option<String> {
    REQUEST_BY.with(|current| current.borrow().clone())
}

/// The name events give the caller (`by`): a network caller's, else none.
pub(crate) fn by() -> Option<String> {
    CALLER.with(|current| current.borrow().by())
}

/// Why the caller may not call `method` here, as `NOT_PERMITTED`.
pub(crate) fn refusal(caller: &Caller, method: &Method) -> Option<RpcError> {
    let message = caller.refusal(method, machine_name())?;
    Some(RpcError {
        code: RpcError::NOT_PERMITTED,
        message,
    })
}

/// Why the current caller may not call a method reserved for a person
/// (matching `isocast mcp`'s `PERSON_ONLY` policy), as `NOT_PERMITTED`.
///
/// Machine-control, credential-import, overwrite, live-test, and
/// unconditional-shutdown calls require [`is_local_unrestricted`].
/// `hotkeys_input`, `unhide_app`, and `cover` with `on: false` stay available
/// to paired remote operator windows (and granted plugins where their own
/// guards allow), so only MCP callers are refused here.
pub(crate) fn person_only_refusal(method: &Method) -> Option<RpcError> {
    let (suffix, mcp_only) = match method {
        Method::RemoteEnable(_)
        | Method::RemoteDisable
        | Method::RemotePairBegin
        | Method::RemotePairFinish
        | Method::RemoteRevoke(_)
        | Method::WebsocketEnable(_)
        | Method::WebsocketDisable
        | Method::FolderRootsSet(_)
        | Method::PluginAdd(_)
        | Method::PluginRemove(_)
        | Method::PluginSetEnabled(_)
        | Method::VirtualCameraInstall
        | Method::VirtualCameraRemove
        | Method::DebugSet(_)
        | Method::Shutdown => ("", false),
        Method::BugReport(params) if params.submit => (" with submit", false),
        Method::LibraryImportObs(params) if params.stream_key => (" with stream_key", false),
        Method::SpeedTest(params) if params.allow_live => (" with allow_live", false),
        Method::TakeExportNle(params) if params.replace => (" with replace", false),
        Method::Vst3List(Some(params)) if params.rescan => (" with rescan", false),
        Method::HotkeysInput(_) | Method::UnhideApp(_) => ("", true),
        Method::Cover(params) if !params.on => (" with on: false", true),
        _ => return None,
    };
    let blocked = if mcp_only {
        is_mcp()
    } else {
        !is_local_unrestricted()
    };
    if !blocked {
        return None;
    }
    let who = if mcp_only {
        "MCP clients"
    } else {
        "MCP clients, plugins and other computers"
    };
    Some(RpcError {
        code: RpcError::NOT_PERMITTED,
        message: format!(
            "{}{suffix}: {who} can't call this; run it in Isocast or with `isocast` on {}",
            method.name(),
            machine_name()
        ),
    })
}

/// `message` (a refusal after keys were cleared) with the keys already
/// cleared, so nobody is told nothing changed when keys are gone.
pub(crate) fn with_cleared(message: String, cleared: &[String]) -> String {
    if cleared.is_empty() {
        return message;
    }
    format!(
        "{message} (the change wasn't made, but these stream keys were already cleared and must \
         be set again: {})",
        cleared.join("; ")
    )
}

/// The method's name, as requests spell it.
pub(crate) fn method_name(method: &Method) -> String {
    method.name().to_string()
}

impl Daemon {
    /// Log and publish a network caller's refused request (decision 15):
    /// any `NOT_PERMITTED` answer to a caller that isn't local.
    pub(crate) fn note_refusal(&self, caller: &Caller, method: &str, error: &RpcError) {
        if caller.is_local() || error.code != RpcError::NOT_PERMITTED {
            return;
        }
        isocast_diagnostics::diagnostic!("warn";
            "isocastd: refused {method} from {}: {}",
            caller.by().unwrap_or_default(),
            error.message
        );
        self.publish(Event::Refused {
            method: method.to_string(),
            message: error.message.clone(),
            by: caller.by(),
        });
    }
}

/// This machine's name as people know it ("studio-pc", "Studio Mac"),
/// for "change this on …" and `hello`.
pub(crate) fn machine_name() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let name = computer_name()
            .or_else(host_name)
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty());
        name.unwrap_or_else(|| format!("this {}", isocast_protocol::platform_text::MACHINE))
    })
}

#[cfg(target_os = "macos")]
fn computer_name() -> Option<String> {
    // The name in System Settings › General › Sharing.
    let out = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(windows)]
fn computer_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

#[cfg(not(any(target_os = "macos", windows)))]
fn computer_name() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname").ok()
}

#[cfg(unix)]
fn host_name() -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is valid for its length, and gethostname writes at
    // most that many bytes.
    if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } != 0 {
        return None;
    }
    let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
    let name = String::from_utf8_lossy(&buffer[..end]).into_owned();
    Some(name.strip_suffix(".local").unwrap_or(&name).to_string())
}

#[cfg(not(unix))]
fn host_name() -> Option<String> {
    None
}

/// `hello`'s answer.
pub(crate) fn hello() -> Hello {
    Hello {
        os: EngineOs::current(),
        // The remote lane gives the engine its identity.
        engine_id: None,
        name: machine_name().to_string(),
        build: build_identity(),
        protocol: PROTOCOL,
        capabilities: isocast_protocol::api::method_names().to_vec(),
    }
}

/// This engine's build, as `hello` gives it: product version, commit and
/// provenance (build.rs: `ISOCAST_BUILD_PROVENANCE`), the same shape on
/// every operating system.
pub(crate) fn build_identity() -> BuildIdentity {
    let daemon = daemon_build();
    BuildIdentity {
        version: daemon.version,
        commit: daemon.commit,
        provenance: Provenance::from_build(option_env!("ISOCAST_BUILD_PROVENANCE")),
    }
}

/// A recording session's id: a random id for this run of the engine and
/// the session's number, so a stop retried after a restart (or against
/// another engine) never matches a new session.
pub(crate) fn session_token(number: u64) -> String {
    static RUN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let run = RUN.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        // Keys from the operating system's random source (std seeds
        // RandomState from it), mixed with the time and process id.
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos()),
        );
        hasher.write_u32(std::process::id());
        hasher.finish()
    });
    format!("{run:016x}-{number}")
}

/// A stream destination added or changed in `service` or `server`.
pub(super) struct MovedDestination {
    canvas: CanvasId,
    id: String,
    account: String,
    /// Previous account when an existing destination of the same id and
    /// service moved to a differently scoped `server`. Never deleted for
    /// remote callers; checked for MCP callers so they cannot redirect a
    /// configured, keyed destination to another server.
    previous_account: Option<String>,
}

fn collect_moved(
    before: Option<&Setup>,
    canvas: CanvasId,
    settings: &StreamSettings,
    moved: &mut Vec<MovedDestination>,
) {
    let old = before
        .and_then(|before| before.stream_of(canvas))
        .map(|settings| settings.resolve_canvas(canvas))
        .unwrap_or_default();
    for destination in settings.resolve_canvas(canvas) {
        let prior = old.iter().find(|old| old.id == destination.id);
        let same = prior.is_some_and(|old| {
            old.settings.service == destination.settings.service
                && old.settings.server == destination.settings.server
        });
        if !same {
            let previous_account = prior
                .filter(|old| {
                    old.settings.service == destination.settings.service
                        && old.key_account != destination.key_account
                })
                .map(|old| old.key_account.clone());
            moved.push(MovedDestination {
                canvas,
                id: destination.id,
                account: destination.key_account,
                previous_account,
            });
        }
    }
}

/// Every stream destination of `after` whose server or service isn't what
/// it was in `before` (or that is new), with its Keychain account then.
pub(super) fn moved_destinations(
    before: Option<&Setup>,
    after: Option<&Setup>,
) -> Vec<MovedDestination> {
    let Some(after) = after else {
        return Vec::new();
    };
    let mut moved = Vec::new();
    for canvas in after.canvas_ids() {
        if let Some(settings) = after.stream_of(canvas) {
            collect_moved(before, canvas, settings, &mut moved);
        }
    }
    moved
}

/// Like [`moved_destinations`], including parked `vertical` and `canvases`
/// stream settings on a `Profile` that `Setup::from_parts` would omit.
fn moved_profile_destinations(
    before: Option<&Setup>,
    profile: &isocast_protocol::library::Profile,
) -> Vec<MovedDestination> {
    let mut moved = Vec::new();
    if let Some(settings) = &profile.stream {
        collect_moved(before, CanvasId::Main, settings, &mut moved);
    }
    if let Some(settings) = profile.vertical.as_ref().and_then(|v| v.stream.as_ref()) {
        collect_moved(before, CanvasId::Vertical, settings, &mut moved);
    }
    for extra in &profile.canvases {
        if let Some(settings) = &extra.stream
            && let Some(id) = &extra.id
            && let Ok(canvas) = CanvasId::parse(id)
        {
            collect_moved(before, canvas, settings, &mut moved);
        }
    }
    moved
}

fn destination_label(canvas: CanvasId, id: &str) -> String {
    if canvas.is_main() {
        format!("stream destination {id:?}")
    } else {
        format!("stream destination {id:?} on canvas {canvas}")
    }
}

fn refuse_plugin_moved(moved: &[MovedDestination]) -> Result<(), RpcError> {
    let Some(plugin) = PluginCaller::current() else {
        return Ok(());
    };
    let Some(first) = moved.first() else {
        return Ok(());
    };
    let env_note = if std::env::var(KEY_ENV).is_ok_and(|key| !key.trim().is_empty()) {
        format!(" ({KEY_ENV} is set in the engine's environment and cannot be cleared)")
    } else {
        String::new()
    };
    Err(RpcError {
        code: RpcError::NOT_PERMITTED,
        message: format!(
            "{}: plugin {plugin} can't add or change a stream destination's server or \
             service{env_note}; change it on {} so stored stream keys stay protected",
            destination_label(first.canvas, &first.id),
            machine_name()
        ),
    })
}

/// Refuse a plugin's change if it adds or changes any stream destination's
/// `service` or `server` (instead of wiping the user's stored stream key).
pub(crate) fn plugin_stream_refusal(
    before: Option<&Setup>,
    after: Option<&Setup>,
) -> Result<(), RpcError> {
    if PluginCaller::current().is_none() {
        return Ok(());
    }
    refuse_plugin_moved(&moved_destinations(before, after))
}

impl Daemon {
    /// Decision 13, failing closed (decision 25): when a network caller
    /// changes a destination's server or service (or adds one), every
    /// credential it would publish with is removed before the change is
    /// made: the key stored for it, and one an older Isocast stored under
    /// the legacy service (it would be moved over and used). Plugins and MCP
    /// callers are refused when a key or `ISOCAST_STREAM_KEY` applies (plugins
    /// on any move) so they can neither redirect nor wipe stored keys.
    /// Refused instead, with nothing changed, when that can't be done or
    /// checked, or when `ISOCAST_STREAM_KEY` (which every destination uses)
    /// is set. Local non-plugin, non-MCP callers keep their keys. Returns the
    /// notes for the reply; the caller publishes them as warning events once
    /// the state lock is let go. Called holding the state lock, after
    /// everything else that can refuse the change, so no stream can start on
    /// the new server with the old key.
    pub(crate) fn clear_moved_keys(
        &self,
        before: Option<&Setup>,
        after: Option<&Setup>,
    ) -> Result<Vec<String>, RpcError> {
        if is_local_unrestricted() {
            return Ok(Vec::new());
        }
        let moved = moved_destinations(before, after);
        self.handle_moved_keys(&moved, true)
    }

    /// Like [`Self::clear_moved_keys`], checking all stream destinations in
    /// `profile` including parked `vertical` and extra `canvases`.
    pub(crate) fn clear_moved_profile_keys(
        &self,
        before: Option<&Setup>,
        profile: &isocast_protocol::library::Profile,
    ) -> Result<Vec<String>, RpcError> {
        if is_local_unrestricted() {
            return Ok(Vec::new());
        }
        let moved = moved_profile_destinations(before, profile);
        self.handle_moved_keys(&moved, true)
    }

    /// Refuse importing a `profile` from a plugin, MCP or network caller when
    /// it adds or moves a stream destination that would inherit a stored key
    /// or `ISOCAST_STREAM_KEY`, without clearing any live key.
    pub(crate) fn refuse_moved_profile_keys(
        &self,
        before: Option<&Setup>,
        profile: &isocast_protocol::library::Profile,
    ) -> Result<(), RpcError> {
        if is_local_unrestricted() {
            return Ok(());
        }
        let moved = moved_profile_destinations(before, profile);
        self.handle_moved_keys(&moved, false).map(drop)
    }

    fn handle_moved_keys(
        &self,
        moved: &[MovedDestination],
        clear: bool,
    ) -> Result<Vec<String>, RpcError> {
        let has_env_key = std::env::var(KEY_ENV).is_ok_and(|key| !key.trim().is_empty());
        handle_moved_keys_with(moved, clear, has_env_key, has_secret, delete_secret)
    }
}

pub(super) fn handle_moved_keys_with(
    moved: &[MovedDestination],
    clear: bool,
    has_env_key: bool,
    mut has_key: impl FnMut(&str, &str) -> Result<bool>,
    mut delete_key: impl FnMut(&str, &str) -> Result<bool>,
) -> Result<Vec<String>, RpcError> {
    let caller = current();
    let plugin = PluginCaller::current();
    let mcp = plugin.is_none() && is_mcp();
    if is_local_unrestricted() || moved.is_empty() {
        return Ok(Vec::new());
    }
    refuse_plugin_moved(moved)?;
    let machine = machine_name();
    let refuse = |message: String| RpcError {
        code: RpcError::NOT_PERMITTED,
        message,
    };
    if has_env_key {
        let from = if mcp {
            "from an MCP client"
        } else {
            "from another computer"
        };
        let id = &moved[0].id;
        return Err(refuse(format!(
            "stream destination {id:?}: its server or service can't change {from} while {KEY_ENV} \
             is set in the engine's environment (every destination streams with it, and it can't \
             be cleared); change it on {machine}"
        )));
    }
    // MCP callers are refused instead of wiping the user's stored stream keys.
    let clear = clear && !mcp;
    let who = plugin
        .map(|id| format!("plugin {id}"))
        .or_else(|| caller.by())
        .unwrap_or_default();
    let mut services = vec![key_service()];
    if key_service() != LEGACY_KEY_SERVICE {
        services.push(LEGACY_KEY_SERVICE);
    }
    // First every check, so a check that fails changes nothing.
    let mut doomed = Vec::new();
    for entry in moved {
        let accounts = std::iter::once(entry.account.as_str())
            .chain(entry.previous_account.as_deref().filter(|_| mcp));
        for account in accounts {
            for &service in &services {
                let stored = has_key(service, account).map_err(|err| {
                    refuse(format!(
                        "{}: its server or service changes, but whether a stream key is stored \
                         for it couldn't be checked ({err:#}); nothing changed. Change it on \
                         {machine}",
                        destination_label(entry.canvas, &entry.id)
                    ))
                })?;
                if stored {
                    doomed.push((entry.canvas, entry.id.clone(), account.to_string(), service));
                }
            }
        }
    }
    if !clear {
        if let Some((canvas, id, _, _)) = doomed.first() {
            let message = if mcp {
                format!(
                    "{}: an MCP client can't add or move a stream destination that has a stored \
                     stream key; change it in Isocast or with `isocast` on {machine}",
                    destination_label(*canvas, id)
                )
            } else {
                format!(
                    "{}: importing a profile from another computer can't add or move a \
                     destination that already has a stored stream key; clear the key first or \
                     import it on {machine}",
                    destination_label(*canvas, id)
                )
            };
            return Err(refuse(message));
        }
        return Ok(Vec::new());
    }
    // Then the deletions; one that fails says truthfully which keys
    // are already gone (the setup itself isn't changed).
    let mut cleared: Vec<(CanvasId, String)> = Vec::new();
    for (canvas, id, account, service) in doomed {
        if let Err(err) = delete_key(service, &account) {
            // Invalidate cached offline key status after any partial delete.
            forget_key_problem();
            let gone: Vec<String> = cleared
                .iter()
                .map(|(c, i)| destination_label(*c, i))
                .collect();
            return Err(refuse(format!(
                "{}: its server or service changes, but its stream key couldn't be cleared \
                 ({err:#}), so the change wasn't made{}. Clear it or change the destination \
                 on {machine}",
                destination_label(canvas, &id),
                if gone.is_empty() {
                    String::new()
                } else {
                    format!(
                        "; the stream keys of {} were already cleared and must be set again",
                        gone.join(", ")
                    )
                }
            )));
        }
        if !cleared.iter().any(|(c, i)| *c == canvas && *i == id) {
            cleared.push((canvas, id));
        }
    }
    if !cleared.is_empty() {
        forget_key_problem();
    }
    let mut notes = Vec::new();
    for (canvas, id) in cleared {
        let canvas_flag = if canvas.is_main() {
            String::new()
        } else {
            format!(" --canvas {canvas}")
        };
        let note = format!(
            "{}: its stream key was cleared because {who} changed its server or service \
             from another computer; set the key again (`isocast stream key set \
             --destination {id}{canvas_flag}`) before streaming there",
            destination_label(canvas, &id)
        );
        isocast_diagnostics::diagnostic!("warn"; "isocastd: {note}");
        notes.push(note);
    }
    Ok(notes)
}
