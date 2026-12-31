//! Who the request being answered on this thread came from
//! (docs/remote-engines.md, decisions 4, 13, 15 and 20): `handle` and the
//! obs-websocket bridge set it for each request, and the methods that
//! treat callers differently read it here — local-only refusals, stream
//! destination checks for restricted callers, and the `by`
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
        | Method::StreamKeySet(_)
        | Method::StreamKeyClear(_)
        | Method::PluginAdd(_)
        | Method::PluginRemove(_)
        | Method::PluginSetEnabled(_)
        | Method::VirtualCameraInstall
        | Method::VirtualCameraRemove
        | Method::DebugSet(_)
        | Method::Shutdown => ("", false),
        Method::StreamDestinationAdd(params) | Method::StreamDestinationSet(params)
            if params.server.is_some() =>
        {
            (" with a server override", false)
        }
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

/// A collection only selects layouts. Check each absent canvas against
/// the profile on disk. Direct edits must also keep every live stream.
pub(crate) fn check_streams(
    before: Option<&Setup>,
    after: &Setup,
    saved: Option<&isocast_protocol::library::Profile>,
    collection_only: bool,
) -> Result<(), RpcError> {
    check_main_stream(before, after.stream.as_ref())?;
    for id in after
        .extra_canvas_ids()
        .into_iter()
        .chain(before.into_iter().flat_map(Setup::extra_canvas_ids))
    {
        let parked = saved.and_then(|profile| {
            let output = if id.is_vertical() {
                profile.vertical.as_ref()
            } else {
                profile
                    .canvases
                    .iter()
                    .find(|row| row.id.as_deref() == Some(id.as_str()))
            };
            output.and_then(|row| row.stream.as_ref())
        });
        let prior = match before.and_then(|old| old.extra_canvas(id)) {
            Some(canvas) => canvas.stream.as_ref(),
            None => parked,
        };
        let next = if collection_only && !after.has_canvas(id) {
            parked
        } else {
            after.stream_of(id)
        };
        if prior != next {
            return Err(stream_refusal(&format!("canvas {id}.stream")));
        }
    }
    Ok(())
}

fn check_main_stream(
    before: Option<&Setup>,
    stream: Option<&StreamSettings>,
) -> Result<(), RpcError> {
    match (before.and_then(|setup| setup.stream.as_ref()), stream) {
        (None, None) => Ok(()),
        (Some(a), Some(b))
            if a.service == b.service
                && a.server == b.server
                && a.destinations == b.destinations =>
        {
            Ok(())
        }
        _ => Err(stream_refusal(
            "stream.service, stream.server or stream.destinations",
        )),
    }
}

/// A profile can also hold streams for canvases absent from the collection.
/// They disappear in `Setup::from_parts` but can become active on a later switch.
pub(crate) fn check_profile_streams(
    before: Option<&Setup>,
    profile: &isocast_protocol::library::Profile,
) -> Result<(), RpcError> {
    check_main_stream(before, profile.stream.as_ref())?;
    for output in profile.vertical.iter().chain(&profile.canvases) {
        let Some(stream) = &output.stream else {
            continue;
        };
        let id = output.id.as_deref().unwrap_or("vertical");
        let prior = CanvasId::parse(id)
            .ok()
            .and_then(|canvas| before?.stream_of(canvas));
        if prior != Some(stream) {
            return Err(stream_refusal(&format!("profile canvas {id}.stream")));
        }
    }
    Ok(())
}

fn stream_refusal(field: &str) -> RpcError {
    RpcError {
        code: RpcError::NOT_PERMITTED,
        message: format!(
            "{field}: a local person must configure stream destinations in Isocast or with the CLI"
        ),
    }
}
