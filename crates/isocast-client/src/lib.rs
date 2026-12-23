//! Talking to the daemon, `isocastd`: connecting (launching it if needed),
//! calling methods and watching events. The CLI, MCP and the app all use
//! this one client.

mod isolated;
pub mod library;
pub mod remote;
pub use remote::Engine;
#[cfg(feature = "shared")]
pub mod shared;
#[cfg(windows)]
mod windows;

pub use isolated::IsolatedDaemon;

use isocast_ipc::Stream as UnixStream;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use isocast_protocol::api::{
    Event, FrameStream, FramesParams, Live, Method, Notification, Request, Response, RpcError,
    WatchParams, lock_path, socket_path,
};
use isocast_protocol::hello::{BuildIdentity, Hello};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// The source commit this client was built from, as `hello` compares it
/// with a remote engine's (decision 7).
pub const COMMIT: &str = env!("ISOCAST_CLIENT_COMMIT");

/// How long a freshly launched daemon may take to start listening.
const SPAWN_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a running daemon may refuse connections before giving up.
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

enum Handoff {
    Keep,
    Busy(String),
    Replace,
}

fn same_local_build(build: &BuildIdentity) -> bool {
    build.version == env!("CARGO_PKG_VERSION") && build.commit == COMMIT
}

/// No launch or shutdown of a live endpoint. A legacy executable may ignore
/// the flag, so give it an impossible socket path *inside a regular file*.
/// Bound the probe and reap only our private child, never the running engine.
pub fn verify_installed_engine() -> Result<PathBuf> {
    use std::io::{Read, Seek};
    use std::process::{Command, Stdio};
    let path = daemon_path().map_err(|_| anyhow::anyhow!("The installed engine binary is missing or unavailable. Reinstall Isocast or use the app or CLI from the engine's installation."))?;
    let mut output = tempfile::NamedTempFile::new()?;
    let mut command = Command::new(&path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    let mut child = command
        .arg("--build-identity")
        .env("ISOCAST_SOCKET", output.path().join("probe.sock"))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(output.as_file().try_clone()?)
        .spawn()
        .with_context(|| format!("could not identify {}", path.display()))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            bail!("installed engine did not report its build");
        }
        thread::sleep(Duration::from_millis(10));
    };
    if !status.success() {
        bail!("installed engine does not report its build");
    }
    output.rewind()?;
    let build: BuildIdentity = serde_json::from_reader(output.take(4096))
        .context("installed engine did not report a valid build")?;
    if !same_local_build(&build) {
        bail!(
            "This client ({}) is out of date for the installed engine ({}). Reopen the updated app or CLI.",
            describe_build(env!("CARGO_PKG_VERSION"), COMMIT),
            describe_build(&build.version, &build.commit)
        );
    }
    Ok(path)
}

fn describe_build(version: &str, commit: &str) -> String {
    format!("{version} ({})", short_commit(commit))
}

fn short_commit(commit: &str) -> &str {
    if commit.len() == 40 && commit.bytes().all(|c| c.is_ascii_hexdigit()) {
        &commit[..12]
    } else {
        commit
    }
}

/// A verified update waiting for the running engine's work to finish. The
/// app supplies its own restart instructions instead of displaying CLI prose.
#[derive(Clone)]
pub struct PendingEngineUpdate {
    pub running: String,
    pub target: String,
    pub activity: String,
    pub automatic_in_app: bool,
}

impl PendingEngineUpdate {
    pub fn when(&self) -> &'static str {
        if self.activity == "recording" {
            "after this take"
        } else {
            "after this work finishes"
        }
    }
}

/// The RPC itself decides whether anything is running, under the same gate
/// as starting a take. A busy status snapshot is never permission to stop.
fn local_handoff(
    build: &BuildIdentity,
    stop_if_idle: impl FnOnce() -> Result<()>,
) -> Result<Handoff> {
    if same_local_build(build) {
        return Ok(Handoff::Keep);
    }
    match stop_if_idle() {
        Ok(()) => Ok(Handoff::Replace),
        Err(error) => {
            let Some(refusal) = error
                .downcast_ref::<DaemonError>()
                .filter(|e| e.code() == RpcError::WRONG_STATE)
            else {
                return Err(error);
            };
            if matches!(
                refusal.0.message.as_str(),
                "the daemon is already shutting down"
                    | "the daemon is shutting down; wait for it to finish"
            ) {
                // Another client won the race. Wait for this same connection to close.
                return Ok(Handoff::Replace);
            }
            let activity = refusal
                .0
                .message
                .strip_prefix("isocastd keeps running while ")
                .and_then(|reason| reason.split(';').next())
                .unwrap_or("busy");
            Ok(Handoff::Busy(activity.into()))
        }
    }
}

#[cfg(test)]
mod handoff_tests {
    use super::*;
    use isocast_protocol::hello::Provenance;

    #[cfg(unix)]
    #[test]
    fn a_call_to_an_engine_that_hangs_can_be_ended() {
        let (ours, hanging) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut client = Client::new(UnixStream::Local(ours)).unwrap();
        let hang_up = client.hang_up().unwrap();
        let (done, answer) = std::sync::mpsc::channel();
        thread::spawn(move || done.send(client.call::<Value>(Method::Status).is_err()));
        assert!(answer.recv_timeout(Duration::from_millis(200)).is_err());
        hang_up.now();
        assert_eq!(answer.recv_timeout(Duration::from_secs(5)), Ok(true));
        drop(hanging);
    }

    #[test]
    fn same_build_does_not_ask_to_stop() {
        let same = BuildIdentity {
            version: env!("CARGO_PKG_VERSION").into(),
            commit: COMMIT.into(),
            provenance: Provenance::Dev,
        };
        assert!(matches!(
            local_handoff(&same, || panic!("must not stop")),
            Ok(Handoff::Keep)
        ));
    }

    #[test]
    fn idle_version_or_commit_mismatch_replaces() {
        for (version, commit) in [
            ("older-version", COMMIT),
            (env!("CARGO_PKG_VERSION"), "older-commit"),
        ] {
            let old = BuildIdentity {
                version: version.into(),
                commit: commit.into(),
                provenance: Provenance::Dev,
            };
            assert!(matches!(
                local_handoff(&old, || Ok(())),
                Ok(Handoff::Replace)
            ));
        }
    }

    #[test]
    fn refusal_keeps_busy_engine_with_reason_and_next_action() {
        let old = BuildIdentity {
            version: "older-version".into(),
            commit: "older-commit".into(),
            provenance: Provenance::Dev,
        };
        for activity in [
            "recording",
            "streaming",
            "keeping a replay buffer",
            "feeding the virtual camera",
        ] {
            let refusal = || {
                Err(DaemonError(RpcError {
                    code: RpcError::WRONG_STATE,
                    message: format!("isocastd keeps running while {activity}; stop it first"),
                })
                .into())
            };
            let Handoff::Busy(reason) = local_handoff(&old, refusal).unwrap() else {
                panic!("must not replace busy engine")
            };
            assert_eq!(reason, activity);
        }
        assert!(local_handoff(&old, || bail!("lost connection")).is_err());
        for message in [
            "the daemon is already shutting down",
            "the daemon is shutting down; wait for it to finish",
        ] {
            let shutting_down = || {
                Err(DaemonError(RpcError {
                    code: RpcError::WRONG_STATE,
                    message: message.into(),
                })
                .into())
            };
            assert!(matches!(
                local_handoff(&old, shutting_down),
                Ok(Handoff::Replace)
            ));
        }
    }
}

#[cfg(test)]
mod remote_tests {
    use super::*;
    use std::sync::Arc;

    /// A real loopback TLS control exchange in the existing cargo-test gate.
    /// Ephemeral test keys stay in memory; no user credential store or daemon
    /// profile is touched. Native persistence/recording are qualified separately.
    #[test]
    fn tls_loopback_control_and_revocation() -> Result<()> {
        use isocast_remote::{Hooks, Identity, PairedClient, Pins, Server, pairing::Pairing};
        let engine = Arc::new(Identity::from_pkcs8(&Identity::generate()?)?);
        let identity = Identity::from_pkcs8(&Identity::generate()?)?;
        let server = Server::bind(
            engine.clone(),
            vec![PairedClient {
                spki: identity.spki().to_vec(),
                name: "loopback gate".into(),
            }],
            Arc::new(Pairing::default()),
            "127.0.0.1".parse()?,
            Some(0),
            Hooks {
                on_link: Box::new(|_| false),
                paired: Box::new(|_, _| Err(std::io::Error::other("this gate is pre-paired"))),
                connected: Box::new(|stream| {
                    let mut writer = stream.try_clone().unwrap();
                    for line in BufReader::new(stream).lines() {
                        let Ok(line) = line else { break };
                        let Ok(request) = serde_json::from_str::<Request>(&line) else {
                            break;
                        };
                        let reply =
                            Response::ok(request.id, serde_json::json!({"request_id":request.id}));
                        if writeln!(writer, "{}", serde_json::to_string(&reply).unwrap()).is_err() {
                            break;
                        }
                    }
                }),
            },
        )?;
        let pins = Arc::new(Pins::default());
        pins.insert(engine.spki().to_vec())?;
        let config = isocast_remote::client_config(&identity, pins)?;
        let stream = isocast_remote::connect(server.local_addr(), config)?;
        let mut client = Client::new(UnixStream::Tls(stream))?;
        assert!(client.is_remote());
        assert_eq!(client.call_value("status", None)?["request_id"], 1);
        assert_eq!(client.call_value("status", None)?["request_id"], 2);
        server.revoke(&identity.id());
        assert!(client.call_value("status", None).is_err());
        server.disable();
        Ok(())
    }

    #[test]
    fn client_set_by_stamps_envelope_on_call_and_call_value() -> Result<()> {
        use isocast_remote::{Hooks, Identity, PairedClient, Pins, Server, pairing::Pairing};

        let engine = Arc::new(Identity::from_pkcs8(&Identity::generate()?)?);
        let identity = Identity::from_pkcs8(&Identity::generate()?)?;
        let server = Server::bind(
            engine.clone(),
            vec![PairedClient {
                spki: identity.spki().to_vec(),
                name: "by-test".into(),
            }],
            Arc::new(Pairing::default()),
            "127.0.0.1".parse()?,
            Some(0),
            Hooks {
                on_link: Box::new(|_| false),
                paired: Box::new(|_, _| Err(std::io::Error::other("pre-paired"))),
                connected: Box::new(|stream| {
                    let mut writer = stream.try_clone().unwrap();
                    for line in BufReader::new(stream).lines() {
                        let Ok(line) = line else { break };
                        let Ok(raw) = serde_json::from_str::<Value>(&line) else {
                            break;
                        };
                        let id = raw["id"].as_u64().unwrap();
                        let reply = Response::ok(
                            id,
                            serde_json::json!({
                                "seen_by": raw.get("by").cloned().unwrap_or(Value::Null),
                                "method": raw["method"]
                            }),
                        );
                        if writeln!(writer, "{}", serde_json::to_string(&reply).unwrap()).is_err() {
                            break;
                        }
                    }
                }),
            },
        )?;
        let pins = Arc::new(Pins::default());
        pins.insert(engine.spki().to_vec())?;
        let config = isocast_remote::client_config(&identity, pins)?;
        let stream = isocast_remote::connect(server.local_addr(), config)?;
        let mut client = Client::new(UnixStream::Tls(stream))?;
        client.set_by("mcp:opencode");

        let typed: Value = client.call(Method::HistoryUndo(None))?;
        assert_eq!(typed["seen_by"], "mcp:opencode");
        assert_eq!(typed["method"], "history_undo");

        let raw = client.call_value("history_undo", None)?;
        assert_eq!(raw["seen_by"], "mcp:opencode");
        assert_eq!(raw["method"], "history_undo");

        server.disable();
        Ok(())
    }

    #[test]
    fn remote_apply_checked_timeout_covers_wait_plus_pictures() {
        assert_eq!(
            remote_read_timeout(&serde_json::json!({"method": "status"})),
            Duration::from_secs(30)
        );
        assert_eq!(
            remote_read_timeout(&serde_json::json!({"method": "start"})),
            Duration::from_secs(180)
        );
        assert!(
            remote_read_timeout(&serde_json::json!({"method": "apply_checked", "params": {}}))
                >= Duration::from_secs(60)
        );
        assert_eq!(
            remote_read_timeout(&serde_json::json!({
                "method": "apply_checked",
                "params": { "wait_seconds": 45.0 }
            })),
            Duration::from_secs(90)
        );
        assert_eq!(
            remote_read_timeout(&serde_json::json!({
                "method": "apply_checked",
                "params": { "wait_seconds": 60.0 }
            })),
            Duration::from_secs(105)
        );
    }
}

static DEFAULT_BY: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Read timeout for a remote (TLS) JSON-RPC request: `apply_checked` gets its
/// `wait_seconds` plus headroom for contact-sheet pictures so a remote client
/// does not give up after 30 s while the change is already saved.
fn remote_read_timeout(audit: &Value) -> Duration {
    let method = audit["method"].as_str().unwrap_or_default();
    let seconds = if matches!(method, "start" | "stop" | "request_stop") {
        180
    } else if method == "chat_read" {
        40 // Up to 30 s waiting for a message.
    } else if method == "apply_checked" {
        let wait = audit
            .pointer("/params/wait_seconds")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(isocast_protocol::agent::DEFAULT_WAIT_SECONDS)
            .min(isocast_protocol::agent::MAX_WAIT_SECONDS);
        (wait.ceil() as u64).saturating_add(45).max(60)
    } else {
        30
    };
    Duration::from_secs(seconds)
}

fn normalize_by(by: &str) -> Option<String> {
    let trimmed = by.trim();
    (!trimmed.is_empty()).then(|| trimmed.chars().take(80).collect())
}

/// Set the default envelope `by` author label stamped on every new [`Client`]
/// created in this process (e.g. `"cli"`, `"app"`, or `"mcp:<client>"`).
pub fn set_default_by(by: impl AsRef<str>) {
    *DEFAULT_BY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = normalize_by(by.as_ref());
}

fn default_by() -> Option<String> {
    DEFAULT_BY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
    by: Option<String>,
    hello: Option<isocast_protocol::hello::Hello>,
    compatibility_error: Option<String>,
    handoff_warning: Option<String>,
    pending_update: Option<PendingEngineUpdate>,
}

fn is_unknown_param_error(err: &anyhow::Error, fields: &[&str]) -> bool {
    err.downcast_ref::<DaemonError>().is_some_and(|e| {
        e.code() == RpcError::INVALID_PARAMS
            && fields.iter().any(|field| {
                e.0.message
                    .starts_with(&format!("params.{field}: unknown field "))
            })
    })
}

/// An error the daemon returned, with its JSON-RPC code.
#[derive(Debug)]
pub struct DaemonError(pub RpcError);

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for DaemonError {}

impl DaemonError {
    /// The JSON-RPC error code, like [`RpcError::WRONG_STATE`].
    pub fn code(&self) -> i64 {
        self.0.code
    }
}

impl Client {
    /// Stop an existing daemon only when its atomic idle check permits it.
    /// Installers use this instead of terminating a process or starting a new
    /// daemon. Bound both the RPC and the wait for the old endpoint to go away.
    pub fn shutdown_if_idle() -> Result<()> {
        if !Engine::selected()?.is_local() {
            bail!("shutdown_if_idle is local-only; change this on the engine machine");
        }
        if let Some(mut client) = Self::connect()? {
            client
                .writer
                .set_write_timeout(Some(Duration::from_secs(5)))?;
            client
                .reader
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(5)))?;
            let _: Value = client.call(Method::ShutdownIfIdle)?;
        } else {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if Self::connect()?.is_none() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("isocastd did not stop after its idle shutdown was accepted");
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn clear_preview(&mut self) -> Result<isocast_protocol::api::Switched> {
        self.call(Method::ClearPreview)
    }

    pub fn encoder_options(&mut self) -> Result<Vec<isocast_protocol::EncoderOption>> {
        self.call(Method::EncoderOptions)
    }

    pub fn machine_profile(&mut self) -> Result<isocast_protocol::machine::MachineStatus> {
        self.call(Method::MachineProfile)
    }

    pub fn machine_calibrate(&mut self) -> Result<isocast_protocol::machine::MachineStatus> {
        self.call(Method::MachineCalibrate)
    }

    pub fn machine_cancel(&mut self) -> Result<isocast_protocol::machine::MachineStatus> {
        self.call(Method::MachineCancel)
    }

    /// Forward a focused fallback key edge. Reuse this connection for both
    /// edges; disconnecting releases its push keys. The daemon accepts even
    /// globally registered chords and deduplicates matching native press edges.
    pub fn hotkey_input(
        &mut self,
        keys: String,
        phase: isocast_protocol::hotkeys::Phase,
    ) -> Result<Value> {
        self.call(Method::HotkeysInput(
            isocast_protocol::hotkeys::InputParams { keys, phase },
        ))
    }

    /// Connect to a running daemon, or `None` if none is running. A daemon
    /// that runs (holds its lock) but refuses connections, because it is
    /// starting, exiting or too busy to accept (its queue is full), is
    /// retried for up to [`BUSY_TIMEOUT`]: launching another would take
    /// over its socket and orphan whatever it records.
    pub fn connect() -> Result<Option<Self>> {
        Engine::selected()?.connect()
    }

    pub fn connect_local() -> Result<Option<Self>> {
        let deadline = Instant::now() + BUSY_TIMEOUT;
        loop {
            let error = match UnixStream::connect(socket_path()) {
                Ok(stream) => return Ok(Some(Self::new(stream)?)),
                Err(error) => error,
            };
            let Some(pid) = running_daemon() else {
                return Ok(None);
            };
            if Instant::now() > deadline {
                let next = if cfg!(windows) {
                    format!(
                        "Try again. For an unresponsive isocastd.exe (PID {pid}), Task Manager is a last resort: forced termination can interrupt work and leave files unfinished."
                    )
                } else {
                    format!("Try again, or end it with `kill {pid}` (it finishes its files first)")
                };
                bail!(
                    "isocastd (pid {pid}) is running but has not accepted a connection on {} \
                     for {} s ({error}); it may be stopped or overloaded. {next}",
                    socket_path().display(),
                    BUSY_TIMEOUT.as_secs()
                );
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Connect, launching the daemon in the background if it isn't running.
    pub fn connect_or_launch() -> Result<Self> {
        Engine::selected()?.connect_or_launch()
    }

    pub fn connect_local_or_launch() -> Result<Self> {
        if let Some(client) = Self::connect_local()? {
            return client.use_installed_engine();
        }
        Self::launch_local()
    }

    /// Reconcile an existing connection with the local installation. `status`
    /// uses this without waking an absent engine. Explicit test sockets and
    /// helpers, remote connections and connect-only lifecycle probes stay put.
    pub fn use_installed_engine(mut self) -> Result<Self> {
        if self.is_remote()
            || std::env::var_os("ISOCAST_SOCKET").is_some()
            || std::env::var_os("ISOCAST_DAEMON").is_some()
        {
            return Ok(self);
        }
        self.local_timeout(Some(BUSY_TIMEOUT))?;
        let build = match self.call::<Hello>(Method::Hello) {
            Ok(hello) => hello.build,
            // Older bundles predate hello; the Mac updater still knows how
            // to compare their numeric build from status.
            Err(error)
                if error
                    .downcast_ref::<DaemonError>()
                    .is_some_and(|e| e.code() == RpcError::METHOD_NOT_FOUND) =>
            {
                self.local_timeout(None)?;
                return Ok(self);
            }
            // A concurrent handoff can close our endpoint before hello answers.
            Err(error)
                if error.downcast_ref::<DaemonError>().is_none() && self.writer.hung_up() =>
            {
                return Self::connect_replacement();
            }
            Err(error) => return Err(error),
        };
        let mut automatic_in_app = false;
        if !same_local_build(&build) {
            let installed = match verify_installed_engine() {
                Ok(path) => path,
                Err(reason) => {
                    return self.keep_engine(format!(
                        "Keeping engine {}. {reason}",
                        describe_build(&build.version, &build.commit)
                    ));
                }
            };
            let status = match self.call::<Value>(Method::Status) {
                Ok(status) => status,
                Err(_) if self.writer.hung_up() => return Self::connect_replacement(),
                Err(error) => return Err(error),
            };
            let daemon = &status["daemon"];
            let mac_order = bundled_build()
                .and_then(|n| n.parse::<u64>().ok())
                .zip(daemon["build"].as_str().and_then(|n| n.parse::<u64>().ok()))
                .map(|(own, running)| own.cmp(&running));
            automatic_in_app = mac_order == Some(std::cmp::Ordering::Greater);
            let product = |v: &str| -> Option<[u64; 3]> {
                let mut parts = v.split('.');
                let nums = [
                    parts.next()?.parse().ok()?,
                    parts.next()?.parse().ok()?,
                    parts.next()?.parse().ok()?,
                ];
                parts.next().is_none().then_some(nums)
            };
            let version_order = product(env!("CARGO_PKG_VERSION"))
                .zip(product(&build.version))
                .map(|(own, running)| own.cmp(&running));
            if [version_order, mac_order].contains(&Some(std::cmp::Ordering::Less)) {
                return self.keep_engine(format!("This client is out of date. Keeping the newer engine {}. Open the updated app or CLI.", describe_build(&build.version, &build.commit)));
            }
            // Two installations at the same version can have unrelated git
            // hashes. Don't evict another installed copy on a guess. After
            // a package upgrade the running executable is at the same path
            // (or no longer exists); a numbered Mac bundle also has an order.
            if ![version_order, mac_order].contains(&Some(std::cmp::Ordering::Greater))
                && let Some(other) = daemon["executable"]
                    .as_str()
                    .and_then(|s| Path::new(s).canonicalize().ok())
                && installed.canonicalize().ok().as_ref() != Some(&other)
            {
                return self.keep_engine(format!("Keeping engine {} from a different installation. Open its matching app or CLI.", describe_build(&build.version, &build.commit)));
            }
        }
        let decision = local_handoff(&build, || {
            let request = Request::new(self.next_id(), Method::ShutdownIfIdle);
            // Older engines answer only *after* graceful teardown. Wait for
            // that same reply; never resend the stop on a transport timeout.
            self.request_until(&request, Some(Instant::now() + Duration::from_secs(45)))
                .map(|_| ())
        });
        // The winning request can also exit the process before this request
        // receives a refusal. Reconnect and verify, never repeat a stop.
        if decision
            .as_ref()
            .is_err_and(|error| error.downcast_ref::<DaemonError>().is_none())
            && self.writer.hung_up()
        {
            return Self::connect_replacement();
        }
        match decision? {
            Handoff::Keep => (),
            Handoff::Busy(activity) => {
                // Versions, as people know them; the commits only tell
                // builds of the same version apart (development builds).
                let label = |version: &str, commit: &str| {
                    if build.version == env!("CARGO_PKG_VERSION") {
                        format!("build {}", short_commit(commit))
                    } else {
                        version.to_owned()
                    }
                };
                let pending = PendingEngineUpdate {
                    running: label(&build.version, &build.commit),
                    target: label(env!("CARGO_PKG_VERSION"), COMMIT),
                    activity,
                    automatic_in_app,
                };
                let message = format!(
                    "Engine {} is still {}. Run isocast restart {} to use {}.",
                    describe_build(&build.version, &build.commit),
                    pending.activity,
                    pending.when(),
                    describe_build(env!("CARGO_PKG_VERSION"), COMMIT)
                );
                self.pending_update = Some(pending);
                return self.keep_engine(message);
            }
            Handoff::Replace => {
                // Observe the *old* endpoint. A different client can already
                // have opened a matching daemon at the same socket/pipe name.
                let deadline = Instant::now() + BUSY_TIMEOUT;
                while !self.writer.hung_up() {
                    if Instant::now() >= deadline {
                        bail!(
                            "isocastd did not exit after accepting idle shutdown; no replacement was launched"
                        );
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                drop(self);
                return Self::connect_replacement();
            }
        }
        self.local_timeout(None)?;
        Ok(self)
    }

    fn local_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        self.writer.set_write_timeout(timeout)?;
        Ok(self.reader.get_ref().set_read_timeout(timeout)?)
    }

    fn keep_engine(mut self, message: String) -> Result<Self> {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| isocast_diagnostics::diagnostic!("warn"; "{message}"));
        self.handoff_warning = Some(message);
        self.local_timeout(None)?;
        Ok(self)
    }

    fn connect_replacement() -> Result<Self> {
        let mut client = match Self::connect_local()? {
            Some(client) => client,
            None => Self::launch_local()?,
        };
        client.local_timeout(Some(BUSY_TIMEOUT))?;
        let actual = client.call::<Hello>(Method::Hello)?.build;
        if !same_local_build(&actual) {
            bail!(
                "the replacement isocastd is {}; install the engine matching this client ({})",
                describe_build(&actual.version, &actual.commit),
                describe_build(env!("CARGO_PKG_VERSION"), COMMIT)
            );
        }
        client.local_timeout(None)?;
        Ok(client)
    }

    /// A busy older local engine remains fully usable (unlike a remote
    /// compatibility error). The watcher shows this in the window.
    pub fn handoff_warning(&self) -> Option<&str> {
        self.handoff_warning.as_deref()
    }

    pub fn pending_update(&self) -> Option<&PendingEngineUpdate> {
        self.pending_update.as_ref()
    }

    fn launch_local() -> Result<Self> {
        // Several clients can all observe the old endpoint close. Serialize
        // spawning, not just binding: a redundant child waiting for the
        // daemon lock could otherwise take over on the *next* shutdown.
        // Keep this separate from the daemon's lifetime lock. Never unlink
        // it: waiters must all lock the same inode, including after a crash.
        let path = lock_path().with_extension("launch.lock");
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)?;
        }
        let guard = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("could not open isocastd launch lock {}", path.display()))?;
        let deadline = Instant::now() + BUSY_TIMEOUT;
        loop {
            match guard.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(25))
                }
                Err(error) => bail!(
                    "could not acquire isocastd launch lock {}: {error}",
                    path.display()
                ),
            }
        }
        if let Some(client) = Self::connect_local()? {
            return Ok(client);
        }
        launch()?;
        let deadline = Instant::now() + SPAWN_TIMEOUT;
        loop {
            if let Some(client) = Self::connect_local()? {
                return Ok(client);
            }
            if Instant::now() > deadline {
                bail!(
                    "isocastd did not start listening on {}; inspect `isocast logs` (folder {}) and bootstrap stderr {}",
                    socket_path().display(),
                    isocast_diagnostics::logs_folder().display(),
                    log_path().display()
                );
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn new(stream: UnixStream) -> Result<Self> {
        Ok(Self {
            writer: stream.try_clone()?,
            reader: BufReader::new(stream),
            next_id: 1,
            by: default_by(),
            hello: None,
            compatibility_error: None,
            handoff_warning: None,
            pending_update: None,
        })
    }

    /// Stamp every request sent by this client (`call`, `call_value`,
    /// `call_value_until`) with a top-level `by` author label (up to 80 chars).
    pub fn set_by(&mut self, by: impl AsRef<str>) {
        self.by = normalize_by(by.as_ref());
    }

    /// Current top-level `by` author label stamped on requests, if any.
    pub fn by(&self) -> Option<&str> {
        self.by.as_deref()
    }

    /// A way to end this connection from another thread: whatever waits for
    /// an answer on it gets an error. It keeps the connection open, so let
    /// go of it with the client.
    pub fn hang_up(&self) -> std::io::Result<HangUp> {
        self.writer.try_clone().map(HangUp)
    }

    /// Call a method and decode its result. Errors the daemon reports come
    /// back as [`DaemonError`].
    pub fn call<T: DeserializeOwned>(&mut self, method: Method) -> Result<T> {
        let status = matches!(method, Method::Status);
        let id = self.next_id();
        let mut request = Request::new(id, method).with_by(self.by.clone());
        let mut result = match (self.request(&request), &mut request.method) {
            // Older engines reject these fields while parsing, before dispatch.
            // Never replay a change on a transport failure or an apply error.
            (Err(err), Method::Apply(params))
                if (params.by.is_some() || params.message.is_some())
                    && is_unknown_param_error(&err, &["by", "message"]) =>
            {
                params.by = None;
                params.message = None;
                request.id = self.next_id();
                self.request(&request)?
            }
            (other, _) => other?,
        };
        // A running (older) daemon cannot report a client-side handoff
        // decision. Carry it in the existing diagnostics object for CLI
        // status --json and MCP get_status without changing the wire schema.
        if status
            && let Some(warning) = self.handoff_warning()
            && result.is_object()
            && (result["diagnostics"].is_null() || result["diagnostics"].is_object())
        {
            result["diagnostics"]["handoff_warning"] = Value::String(warning.into());
        }
        Ok(serde_json::from_value(result)?)
    }

    /// Call a method by name with JSON params and return its result as
    /// JSON, for clients that relay requests they don't interpret (the
    /// app). Errors the daemon reports come back as [`DaemonError`].
    pub fn call_value(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        let id = self.next_id();
        let mut request = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(by) = &self.by {
            request["by"] = Value::String(by.clone());
        }
        if let Some(params) = params {
            request["params"] = params;
        }
        self.request(&request)
    }

    /// Like [`Self::call_value`], bounded by `deadline`.
    pub fn call_value_until(
        &mut self,
        method: &str,
        params: Option<Value>,
        deadline: Instant,
    ) -> Result<Value> {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("timed out before calling `{method}`");
        }
        let id = self.next_id();
        let mut request = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(by) = &self.by {
            request["by"] = Value::String(by.clone());
        }
        if let Some(params) = params {
            request["params"] = params;
        }
        self.reader.get_ref().set_read_timeout(Some(left))?;
        let res = self.request_until(&request, Some(deadline));
        let _ = self.reader.get_ref().set_read_timeout(None);
        res
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Send one request and read its response's result.
    fn request(&mut self, request: &impl Serialize) -> Result<Value> {
        self.request_until(request, None)
    }

    fn request_until(
        &mut self,
        request: &impl Serialize,
        reply_deadline: Option<Instant>,
    ) -> Result<Value> {
        let started = Instant::now();
        let audit = serde_json::to_value(request)?;
        if let Some(message) = &self.compatibility_error
            && !matches!(
                audit["method"].as_str(),
                Some("hello" | "status" | "remote_update_request")
            )
        {
            return Err(DaemonError(RpcError {
                code: RpcError::WRONG_STATE,
                message: message.clone(),
            })
            .into());
        }
        let method_name = audit["method"].as_str().unwrap_or_default();
        if self.writer.peer().is_some() {
            let default_timeout = remote_read_timeout(&audit);
            let read_timeout = match reply_deadline {
                Some(deadline) => deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1)),
                None => default_timeout,
            };
            self.reader.get_ref().set_read_timeout(Some(read_timeout))?;
            self.writer
                .set_write_timeout(Some(Duration::from_secs(5)))?;
        }
        // Learn credentials without persisting arbitrary client params/prose.
        let _ = isocast_diagnostics::redact::Redactor::default().value(&audit);
        let request = serde_json::to_string(request)?;
        let mut line = Vec::new();
        let received = (|| -> Result<Response> {
            writeln!(self.writer, "{request}").context("lost the connection to isocastd")?;
            loop {
                match (self.reader.read_until(b'\n', &mut line), reply_deadline) {
                    (Ok(_), _) => break,
                    (Err(err), Some(deadline))
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                        ) =>
                    {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            if method_name == "shutdown_if_idle" {
                                bail!(
                                    "timed out waiting for idle shutdown; no replacement was launched"
                                );
                            }
                            bail!("timed out waiting for `{method_name}` reply");
                        }
                        self.reader.get_ref().set_read_timeout(Some(left))?;
                    }
                    (Err(error), _) => {
                        return Err(error).context("lost the connection to isocastd");
                    }
                }
            }
            if line.is_empty() {
                bail!("isocastd closed the connection");
            }
            isocast_diagnostics::daemon_answered();
            serde_json::from_slice(&line).context("isocastd sent an unreadable response")
        })();
        let response = match received {
            Ok(response) => response,
            Err(error) => {
                // A timed-out request may still receive a late reply. Never
                // let another call on this serial client consume that reply
                // as its own result: callers must reconnect and resnapshot.
                if self.is_remote() {
                    let _ = self.writer.shutdown(std::net::Shutdown::Both);
                }
                return Err(error);
            }
        };
        if let Some(error) = response.error {
            isocast_diagnostics::emit(
                // Something this engine can't do here isn't a failure.
                if error.code == RpcError::UNSUPPORTED {
                    "info"
                } else {
                    "error"
                },
                "client",
                "API request failed",
                serde_json::json!({"method":audit["method"],"error":error,"duration_ms":started.elapsed().as_secs_f64()*1000.0}),
            );
            return Err(DaemonError(error).into());
        }
        isocast_diagnostics::poll::record(
            audit["method"].as_str().unwrap_or("unknown"),
            &serde_json::json!({"pid":std::process::id()}),
            started.elapsed().as_secs_f64() * 1000.0,
            line.len(),
        );
        // A `null` result (like shutdown's) arrives as no result at all.
        Ok(response.result.unwrap_or_default())
    }
}

impl Client {
    pub fn is_remote(&self) -> bool {
        self.writer.peer().is_some()
    }
    pub fn hello(&self) -> Option<&isocast_protocol::hello::Hello> {
        self.hello.as_ref()
    }
    /// Why this remote engine's version can't be used (decision 7): set
    /// when `hello` showed a different version or commit. Only `hello`,
    /// `status` and `remote_update_request` may be called then.
    pub fn compatibility_error(&self) -> Option<&str> {
        self.compatibility_error.as_deref()
    }
    /// The engine's address, for a client on another computer.
    pub fn peer_addr(&self) -> Option<std::net::SocketAddr> {
        self.writer.peer().map(|peer| peer.addr)
    }

    /// Start a WebRTC viewer of the program (`whep_offer`, see
    /// docs/server-protocol.md): returns the engine's SDP answer and the
    /// connection that owns the viewer. Closing it stops watching; the
    /// engine closing it (an encoder reconfigure, a revocation) means the
    /// viewer ended and a new connection must offer again.
    pub fn whep(
        mut self,
        params: isocast_protocol::api::WhepOfferParams,
    ) -> Result<(isocast_protocol::api::WhepAnswer, BufReader<UnixStream>)> {
        let answer = self.call(Method::WhepOffer(params))?;
        Ok((answer, self.reader))
    }

    /// Watch a target's picture as H.264 (`frames`): returns the reply and
    /// the connection, positioned at the first binary record (see
    /// [`isocast_protocol::api::frames`]). Closing it stops watching.
    pub fn frames(mut self, params: FramesParams) -> Result<(FrameStream, BufReader<UnixStream>)> {
        let reply: FrameStream = self.call(Method::Frames(params))?;
        Ok((reply, self.reader))
    }

    /// Watch events: returns the live setup, then the stream of events
    /// until the daemon goes away.
    pub fn watch(self) -> Result<(Live, impl Iterator<Item = Result<Event>>)> {
        self.watch_some(None)
    }

    /// Watch the kinds of events `params` asks for (every kind if `None`):
    /// returns the live setup, then the stream of events until the daemon
    /// goes away.
    pub fn watch_some(
        mut self,
        params: Option<WatchParams>,
    ) -> Result<(Live, impl Iterator<Item = Result<Event>>)> {
        let live: Live = self.call(Method::Watch(params))?;
        if self.is_remote() {
            self.reader
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(6)))?;
        }
        let events = self.reader.lines().map(|line| {
            let line = line.context("lost the connection to isocastd")?;
            let notification: Notification = serde_json::from_str(&line)
                .with_context(|| format!("isocastd sent an unreadable event: {line}"))?;
            Ok(notification.params)
        });
        Ok((live, events))
    }

    /// Watch events as JSON, including kinds this build doesn't know:
    /// returns the live setup, then each event's `params` until the daemon
    /// goes away.
    pub fn watch_values(self) -> Result<(Value, impl Iterator<Item = Result<Value>>)> {
        self.watch_values_some(None)
    }

    /// [`Client::watch_values`] of the kinds `params` asks for.
    pub fn watch_values_some(
        mut self,
        params: Option<WatchParams>,
    ) -> Result<(Value, impl Iterator<Item = Result<Value>>)> {
        let params = params.map(serde_json::to_value).transpose()?;
        let live = self.call_value("watch", params)?;
        if self.is_remote() {
            self.reader
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(6)))?;
        }
        let events = self.reader.lines().map(|line| {
            let line = line.context("lost the connection to isocastd")?;
            let mut notification: Value = serde_json::from_str(&line)
                .with_context(|| format!("isocastd sent an unreadable event: {line}"))?;
            Ok(notification
                .get_mut("params")
                .map(Value::take)
                .unwrap_or_default())
        });
        Ok((live, events))
    }

    /// Turn this connection into an interruptible event stream whose reads
    /// return `Ok(None)` when a bounded timeout expires.
    pub fn watch_stream(mut self, params: Option<WatchParams>) -> Result<(Value, EventStream)> {
        let params = params.map(serde_json::to_value).transpose()?;
        let live = self.call_value("watch", params)?;
        Ok((
            live,
            EventStream {
                reader: self.reader,
                line: String::new(),
            },
        ))
    }
}

/// Ends a client's connection (see [`Client::hang_up`]).
pub struct HangUp(UnixStream);

impl HangUp {
    pub fn now(&self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

/// Event-driven reader over a `watch` connection supporting bounded timeouts.
pub struct EventStream {
    reader: BufReader<UnixStream>,
    line: String,
}

impl EventStream {
    /// Wait up to `timeout` for the next event. Returns `Ok(None)` on timeout
    /// so callers can check cancellation or an outer deadline cleanly.
    pub fn next_timeout(&mut self, timeout: Duration) -> Result<Option<Value>> {
        self.reader.get_ref().set_read_timeout(Some(timeout))?;
        self.line.clear();
        match self.reader.read_line(&mut self.line) {
            Ok(0) => bail!("lost the connection to isocastd"),
            Ok(_) => {
                let trimmed = self.line.trim_end_matches(['\r', '\n']);
                let mut notification: Value = serde_json::from_str(trimmed)
                    .with_context(|| format!("isocastd sent an unreadable event: {trimmed}"))?;
                Ok(Some(
                    notification
                        .get_mut("params")
                        .map(Value::take)
                        .unwrap_or_default(),
                ))
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                Ok(None)
            }
            Err(err) => Err(err).context("lost the connection to isocastd"),
        }
    }
}

/// Start `isocastd` (next to this binary) in the background, detached from
/// the terminal so Ctrl-C there doesn't stop a recording. Its output goes
/// to a log next to the socket.
fn launch() -> Result<()> {
    let daemon = daemon_path()?;
    let log = log_path();
    if let Some(folder) = log.parent() {
        std::fs::create_dir_all(folder)?;
    }
    spawn_daemon(&daemon, &log).with_context(|| format!("could not launch {}", daemon.display()))
}

/// Start the daemon in its own process group, detached from the terminal,
/// and on macOS as its own "responsible process": privacy permissions
/// (camera, microphone, screen recording) then belong to isocastd, not to
/// whichever terminal or agent app started it, so they are granted once.
#[cfg(target_os = "macos")]
fn spawn_daemon(daemon: &Path, log: &Path) -> std::io::Result<()> {
    // Launch bundled helpers through LaunchServices when possible so CLI, MCP
    // and shell starts (including launchd Standard agents) land in macOS's app
    // domain, where the engine can lift from TASK_NONUI_APPLICATION (31) to
    // TASK_BACKGROUND_APPLICATION (46), without putting env vars in argv.
    // Falls back to posix_spawn for unbundled binaries or headless sessions.
    // LaunchServices starts in `/`, so keep posix_spawn whenever any path
    // environment variable or the bundle/log path itself is relative.
    if let Some(bundle) = app_bundle_root(daemon)
        && bundle.is_absolute()
        && log.is_absolute()
        && !has_relative_path_env()
        && launch_via_workspace(bundle, log)
    {
        return Ok(());
    }
    let pid = spawn_daemon_with(daemon, log, None)?;
    // Reap it if it exits while this process is still running.
    std::thread::spawn(move || unsafe {
        let mut status = 0;
        libc::waitpid(pid, &mut status, 0);
    });
    Ok(())
}

#[cfg(target_os = "macos")]
fn app_bundle_root(daemon: &Path) -> Option<&Path> {
    let macos = daemon
        .parent()
        .filter(|p| p.file_name() == Some(std::ffi::OsStr::new("MacOS")))?;
    let contents = macos
        .parent()
        .filter(|p| p.file_name() == Some(std::ffi::OsStr::new("Contents")))?;
    let bundle = contents.parent()?;
    (bundle.extension() == Some(std::ffi::OsStr::new("app"))).then_some(bundle)
}

#[cfg(target_os = "macos")]
fn has_relative_path_env() -> bool {
    const PATH_VARS: &[&str] = &[
        "ISOCAST_SOCKET",
        "ISOCAST_SETUP",
        "ISOCAST_LOG_DIR",
        "ISOCAST_PLUGINS",
        "ISOCAST_DAEMON",
        "ISOCAST_DEV_APP",
        "ISOCAST_TEST_SCREEN",
        "ISOCAST_TEST_REPORT_CA",
        "ISOCAST_VCAM_PROBE",
        "ISOCAST_REMOTE_CLIENT",
    ];
    PATH_VARS.iter().any(|name| {
        std::env::var_os(name)
            .is_some_and(|value| !value.is_empty() && !Path::new(&value).is_absolute())
    })
}

#[cfg(target_os = "macos")]
fn launch_via_workspace(bundle: &Path, log: &Path) -> bool {
    use block2::RcBlock;
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration};
    use objc2_foundation::{NSError, NSMutableDictionary, NSProcessInfo, NSString, NSURL};
    use std::sync::mpsc;
    use std::time::Duration;

    let (Some(path), Some(log_path)) = (bundle.to_str(), log.to_str()) else {
        return false;
    };
    autoreleasepool(|_| {
        let url = NSURL::fileURLWithPath(&NSString::from_str(path));
        let config = NSWorkspaceOpenConfiguration::configuration();
        config.setActivates(false);
        config.setHides(true);
        config.setAddsToRecentItems(false);
        config.setCreatesNewApplicationInstance(true);
        config.setPromptsUserIfNeeded(false);
        let env = NSMutableDictionary::dictionaryWithDictionary(
            &NSProcessInfo::processInfo().environment(),
        );
        let key = NSString::from_str("ISOCAST_BOOTSTRAP_LOG");
        let val = NSString::from_str(log_path);
        env.insert(&*key, &val);
        config.setEnvironment(&env);

        let (tx, rx) = mpsc::sync_channel(1);
        let handler = RcBlock::new(move |app: *mut NSRunningApplication, err: *mut NSError| {
            let _ = tx.try_send(!app.is_null() && err.is_null());
        });
        NSWorkspace::sharedWorkspace().openApplicationAtURL_configuration_completionHandler(
            &url,
            &config,
            Some(&handler),
        );
        rx.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
    })
}

#[cfg(target_os = "macos")]
fn spawn_daemon_with(
    daemon: &Path,
    log: &Path,
    isolated: Option<&isolated::SpawnOptions>,
) -> std::io::Result<libc::pid_t> {
    use std::ffi::{CString, c_char, c_int};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::ptr;

    unsafe extern "C" {
        // libSystem; not in public headers, but stable since macOS 10.14
        // and what browsers use for their helpers.
        fn responsibility_spawnattrs_setdisclaim(
            attrs: *mut libc::posix_spawnattr_t,
            disclaim: c_int,
        ) -> c_int;
        fn _NSGetEnviron() -> *mut *const *const c_char;
    }

    let check = |status: c_int| {
        if status == 0 {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(status))
        }
    };
    let program = CString::new(daemon.as_os_str().as_bytes())?;
    let log = CString::new(log.as_os_str().as_bytes())?;
    let null = c"/dev/null";
    let mut argv = vec![program.as_ptr()];
    if isolated.is_some() {
        argv.push(c"--exit-on-stdin-close".as_ptr());
    }
    argv.push(ptr::null());
    // Only the isolated path takes an environment snapshot. Normal launch
    // still passes the process environment straight through _NSGetEnviron.
    let environment = isolated
        .map(|options| {
            std::env::vars_os()
                .filter(|(key, _)| {
                    !options
                        .env
                        .iter()
                        .any(|(name, _)| key.as_os_str() == std::ffi::OsStr::new(name))
                })
                .chain(
                    options
                        .env
                        .iter()
                        .map(|(key, value)| ((*key).into(), value.as_os_str().to_owned())),
                )
                .map(|(key, value)| {
                    let mut entry = key.into_vec();
                    entry.push(b'=');
                    entry.extend_from_slice(value.as_bytes());
                    CString::new(entry).map_err(std::io::Error::from)
                })
                .collect::<std::io::Result<Vec<_>>>()
        })
        .transpose()?;
    let envp = environment.as_ref().map(|entries| {
        entries
            .iter()
            .map(|entry| entry.as_ptr())
            .chain([ptr::null()])
            .collect::<Vec<_>>()
    });
    unsafe {
        let mut attrs: libc::posix_spawnattr_t = ptr::null_mut();
        check(libc::posix_spawnattr_init(&mut attrs))?;
        let mut actions: libc::posix_spawn_file_actions_t = ptr::null_mut();
        check(libc::posix_spawn_file_actions_init(&mut actions))?;
        let result = (|| {
            check(libc::posix_spawnattr_setflags(
                &mut attrs,
                (libc::POSIX_SPAWN_SETPGROUP | libc::POSIX_SPAWN_CLOEXEC_DEFAULT) as i16,
            ))?;
            check(libc::posix_spawnattr_setpgroup(&mut attrs, 0))?;
            check(responsibility_spawnattrs_setdisclaim(&mut attrs, 1))?;
            if let Some(options) = isolated {
                let input = options.input.as_raw_fd();
                check(libc::posix_spawn_file_actions_adddup2(
                    &mut actions,
                    input,
                    0,
                ))?;
                // A descriptor mentioned in file actions escapes CLOEXEC_DEFAULT;
                // keep the pipe reader only as stdin, never at its old fd too.
                if input != 0 {
                    check(libc::posix_spawn_file_actions_addclose(&mut actions, input))?;
                }
            } else {
                check(libc::posix_spawn_file_actions_addopen(
                    &mut actions,
                    0,
                    null.as_ptr(),
                    libc::O_RDONLY,
                    0,
                ))?;
            }
            check(libc::posix_spawn_file_actions_addopen(
                &mut actions,
                1,
                log.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND,
                0o600,
            ))?;
            check(libc::posix_spawn_file_actions_adddup2(&mut actions, 1, 2))?;
            let mut pid = 0;
            check(libc::posix_spawn(
                &mut pid,
                program.as_ptr(),
                &actions,
                &attrs,
                argv.as_ptr().cast(),
                envp.as_ref().map_or_else(
                    || (*_NSGetEnviron()).cast(),
                    |entries| entries.as_ptr().cast(),
                ),
            ))?;
            Ok(pid)
        })();
        libc::posix_spawn_file_actions_destroy(&mut actions);
        libc::posix_spawnattr_destroy(&mut attrs);
        result
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_daemon(daemon: &Path, log: &Path) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)?;
    std::process::Command::new(daemon)
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .map(|_| ())
}

#[cfg(windows)]
fn spawn_daemon(daemon: &Path, log: &Path) -> std::io::Result<()> {
    windows::spawn_daemon(daemon, log)
}

/// The daemon to launch: `$ISOCAST_DAEMON`; else this distribution's bundled
/// helper; else the signed development app from `scripts/sign-dev.sh`, which
/// keeps its privacy permissions across rebuilds; else the adjacent build.
fn daemon_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("ISOCAST_DAEMON") {
        return Ok(PathBuf::from(path));
    }
    let exe = std::env::current_exe().context("could not find the isocast binary")?;
    // Resolve a CLI symlink installed on PATH. A distribution must use its own
    // engine, even on a developer's Mac with an older Isocast Dev.app present.
    let exe = exe.canonicalize().unwrap_or(exe);
    if let Some(helper) = bundled_helper(&exe) {
        return Ok(helper);
    }
    let built = exe.with_file_name(if cfg!(windows) {
        "isocastd.exe"
    } else {
        "isocastd"
    });
    #[cfg(target_os = "macos")]
    {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let app = std::env::var_os("ISOCAST_DEV_APP").map_or_else(
            || home.join("Library/Application Support/Isocast/Isocast Dev.app"),
            PathBuf::from,
        );
        let signed = app.join("Contents/MacOS/isocastd");
        if signed.exists() {
            let modified = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
            if modified(&built) > modified(&signed) {
                isocast_diagnostics::diagnostic!("warn";
                    "warning: {} is newer than the signed daemon in {}; run scripts/sign-dev.sh",
                    built.display(),
                    app.display()
                );
            }
            return Ok(signed);
        }
    }
    if !built.exists() {
        #[cfg(windows)]
        bail!(
            "{} is missing; reinstall Isocast so isocastd.exe is beside the app and CLI (in a development checkout, run `cargo build -p isocast-daemon`)",
            built.display()
        );
        #[cfg(not(windows))]
        bail!(
            "{} is missing; build it with `cargo build -p isocast-daemon`",
            built.display()
        );
    }
    Ok(built)
}

/// The engine a distribution bundles next to `exe` (its
/// `Contents/MacOS/…`): `Contents/Helpers/Isocast Engine.app`'s
/// "Isocast Engine" (#83), or its `isocastd` in releases made before that.
#[cfg(target_os = "macos")]
fn bundled_helper(exe: &Path) -> Option<PathBuf> {
    use isocast_protocol::api::{ENGINE_EXECUTABLE, OLD_ENGINE_EXECUTABLE};
    let contents = exe.parent().and_then(Path::parent)?;
    if contents.file_name().is_none_or(|name| name != "Contents") {
        return None;
    }
    let macos = contents.join("Helpers/Isocast Engine.app/Contents/MacOS");
    [ENGINE_EXECUTABLE, OLD_ENGINE_EXECUTABLE]
        .into_iter()
        .map(|name| macos.join(name))
        .find(|helper| helper.is_file())
}

#[cfg(not(target_os = "macos"))]
fn bundled_helper(_exe: &Path) -> Option<PathBuf> {
    None
}

/// An isocastd older than the one this client would launch: left running
/// from before an update (Sparkle replaced the app while it ran), or
/// another, older copy's engine on the same socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleEngine {
    /// The running engine's version and build, as people read it
    /// (`0.0.4 (build 1760400000)`), or that it is too old to say.
    pub running: String,
    /// Its pid, when it reports one.
    pub pid: Option<u32>,
    /// The build this client bundles (`CFBundleVersion`).
    pub expected: String,
}

/// Whether the engine that answered `status` (its `daemon`; `None` from an
/// engine older than that field) is older than the one this distribution
/// bundles. Only a distribution knows: a development client (no bundled
/// engine, or `$ISOCAST_DAEMON`) never calls an engine stale. Builds are
/// compared as numbers (release and development builds both number them
/// by time), so a newer engine is never called stale and two copies of
/// Isocast don't restart each other's engines in turn.
pub fn stale_engine(daemon: Option<&isocast_protocol::api::DaemonBuild>) -> Option<StaleEngine> {
    older_engine(daemon, &bundled_build()?)
}

/// The build (`CFBundleVersion`) of the engine this distribution bundles
/// and launches; `None` for a development client or `$ISOCAST_DAEMON`.
pub fn bundled_build() -> Option<String> {
    if std::env::var_os("ISOCAST_DAEMON").is_some() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let helper = bundled_helper(&exe)?;
    let plist = std::fs::read_to_string(helper.parent()?.parent()?.join("Info.plist")).ok()?;
    plist_string(&plist, "CFBundleVersion")
}

/// [`stale_engine`]'s comparison, against the bundled build `expected`.
fn older_engine(
    daemon: Option<&isocast_protocol::api::DaemonBuild>,
    expected: &str,
) -> Option<StaleEngine> {
    let own: u64 = expected.parse().ok()?;
    let Some(daemon) = daemon else {
        return Some(StaleEngine {
            running: "an engine too old to report its version".into(),
            pid: None,
            expected: expected.into(),
        });
    };
    // A build that isn't a number ("unknown") predates numbered builds.
    let older =
        daemon.build.parse::<u64>().is_ok_and(|b| b < own) || daemon.build.parse::<u64>().is_err();
    older.then(|| StaleEngine {
        running: format!("{} (build {})", daemon.version, daemon.build),
        pid: Some(daemon.pid),
        expected: expected.into(),
    })
}

/// A `<string>` value from an XML property list (as `plistlib` and the
/// build scripts write them), by key.
fn plist_string(plist: &str, key: &str) -> Option<String> {
    let after = &plist[plist.find(&format!("<key>{key}</key>"))? + key.len() + 11..];
    let value = after.trim_start().strip_prefix("<string>")?;
    Some(value[..value.find("</string>")?].trim().to_string())
}

/// The pid of the daemon holding the socket's lock ([`lock_path`]), if one
/// is running; the pid is empty if it hasn't written it yet.
fn running_daemon() -> Option<String> {
    let mut file = std::fs::File::open(lock_path()).ok()?;
    match file.try_lock_shared() {
        // Nobody holds it; dropping the file lets go at once.
        Ok(()) => None,
        Err(std::fs::TryLockError::WouldBlock) => {
            let mut pid = String::new();
            let _ = std::io::Read::read_to_string(&mut file, &mut pid);
            Some(pid.trim().to_string())
        }
        Err(std::fs::TryLockError::Error(_)) => None,
    }
}

/// The daemon's log, next to its socket and named after it
/// (`isocastd.sock` → `isocastd.log`), so daemons on sockets of their own
/// in one folder (`$ISOCAST_SOCKET`) don't share a log; on Linux in the
/// support folder (`api::daemon_file`).
pub fn log_path() -> PathBuf {
    isocast_protocol::api::daemon_file("log")
}
