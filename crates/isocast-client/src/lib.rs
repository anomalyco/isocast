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
    WatchParams, lock_path, path_env, socket_path,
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
/// How long a macOS LaunchServices launch waits for its completion handler.
#[cfg(target_os = "macos")]
const WORKSPACE_LAUNCH_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a running daemon may refuse connections before giving up.
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(25);
/// How long a concurrent launcher waits for `launch.lock` (exceeds a holder's
/// `connect_local` + LaunchServices attempt + `SPAWN_TIMEOUT`).
const LAUNCH_LOCK_TIMEOUT: Duration = Duration::from_secs(35);
/// How long to wait for `shutdown_if_idle` (graceful teardown runs before the
/// daemon replies) and for the old endpoint to close afterward.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(45);
/// Maximum JSON-RPC response line accepted from `isocastd` (64 MiB).
const MAX_RESPONSE_LINE: usize = 64 << 20;
/// Maximum `watch` event line accepted from `isocastd` (16 MiB).
const MAX_EVENT_LINE: usize = 16 << 20;

enum Handoff {
    Keep,
    Busy(String),
    Replace { stopped_by_us: bool },
}

fn same_local_build(build: &BuildIdentity) -> bool {
    build.version == env!("CARGO_PKG_VERSION") && build.commit == COMMIT
}

fn parse_semver(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.');
    let nums = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ];
    parts.next().is_none().then_some(nums)
}

/// Compare this client's build against a running engine's: semver wins over the
/// macOS numeric `CFBundleVersion`, which only breaks ties for equal (or
/// unparseable) versions.
fn compare_builds(
    own_version: &str,
    running_version: &str,
    mac_order: Option<std::cmp::Ordering>,
) -> Option<std::cmp::Ordering> {
    let version_order = parse_semver(own_version)
        .zip(parse_semver(running_version))
        .map(|(own, running)| own.cmp(&running));
    match version_order {
        Some(std::cmp::Ordering::Equal) | None => mac_order.or(version_order),
        Some(order) => Some(order),
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ProbeKey {
    path: PathBuf,
    modified: std::time::SystemTime,
    len: u64,
    #[cfg(unix)]
    ino: u64,
}

struct CachedProbe {
    key: ProbeKey,
    version: String,
    commit: String,
}

fn probe_key(path: &Path) -> Option<ProbeKey> {
    let meta = std::fs::metadata(path).ok()?;
    Some(ProbeKey {
        path: path.to_path_buf(),
        modified: meta.modified().ok()?,
        len: meta.len(),
        #[cfg(unix)]
        ino: std::os::unix::fs::MetadataExt::ino(&meta),
    })
}

/// No launch or shutdown of a live endpoint. A legacy executable may ignore
/// the flag, so give it an impossible socket path *inside a regular file*.
/// Bound the probe and reap only our private child, never the running engine.
pub fn verify_installed_engine() -> Result<PathBuf> {
    use std::io::{Read, Seek};
    use std::process::{Command, Stdio};
    static PROBE_CACHE: std::sync::Mutex<Option<CachedProbe>> = std::sync::Mutex::new(None);

    let path = daemon_path().map_err(|_| anyhow::anyhow!("The installed engine binary is missing or unavailable. Reinstall Isocast or use the app or CLI from the engine's installation."))?;
    let key = probe_key(&path);
    let cached = key.as_ref().and_then(|key| {
        let guard = PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .filter(|entry| &entry.key == key)
            .map(|entry| (entry.version.clone(), entry.commit.clone()))
    });
    let (version, commit) = if let Some(cached) = cached {
        cached
    } else {
        let mut output = tempfile::NamedTempFile::new()?;
        let mut command = Command::new(&path);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        let mut child = command
            .arg("--build-identity")
            .env_remove("ISOCAST_BOOTSTRAP_LOG")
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
                // On Windows `kill` can fail with access denied if the child
                // just exited; still reap it before returning the timeout.
                let _ = child.kill();
                let _ = child.wait();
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
        if let Some(key) = key
            && probe_key(&path).as_ref() == Some(&key)
        {
            *PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(CachedProbe {
                key,
                version: build.version.clone(),
                commit: build.commit.clone(),
            });
        }
        (build.version, build.commit)
    };
    if version != env!("CARGO_PKG_VERSION") || commit != COMMIT {
        bail!(
            "This client ({}) is out of date for the installed engine ({}). Reopen the updated app or CLI.",
            describe_build(env!("CARGO_PKG_VERSION"), COMMIT),
            describe_build(&version, &commit)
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
        Ok(()) => Ok(Handoff::Replace {
            stopped_by_us: true,
        }),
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
                return Ok(Handoff::Replace {
                    stopped_by_us: false,
                });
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
    use std::process::Command;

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
    fn empty_daemon_override_counts_as_unset_in_a_fresh_process() {
        let exe = std::env::current_exe().unwrap();
        let probe = |mode: &str, daemon: Option<&str>| {
            let mut command = Command::new(&exe);
            command
                .arg("--exact")
                .arg("handoff_tests::daemon_override_child")
                .arg("--nocapture")
                .env_clear()
                .env("ISOCAST_QA_DAEMON_CHILD", mode);
            if let Some(daemon) = daemon {
                command.env("ISOCAST_DAEMON", daemon);
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "child {mode} failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        };
        probe("empty", Some(""));
        probe("set", Some("/tmp/isocast-custom-daemon"));
    }

    #[test]
    fn daemon_override_child() {
        let Some(mode) = std::env::var_os("ISOCAST_QA_DAEMON_CHILD") else {
            return;
        };
        match mode.to_str().unwrap() {
            "empty" => match daemon_path() {
                Ok(path) => {
                    let name = path.file_name().and_then(|name| name.to_str());
                    assert!(
                        matches!(name, Some("isocastd" | "isocastd.exe")),
                        "empty override resolved to {path:?}"
                    );
                }
                Err(error) => {
                    let text = format!("{error:#}");
                    assert!(text.contains("isocastd"), "unexpected error: {text}");
                }
            },
            "set" => assert_eq!(
                daemon_path().unwrap(),
                PathBuf::from("/tmp/isocast-custom-daemon")
            ),
            other => panic!("unknown mode {other}"),
        }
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
                Ok(Handoff::Replace {
                    stopped_by_us: true
                })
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
                Ok(Handoff::Replace {
                    stopped_by_us: false
                })
            ));
        }
    }

    #[test]
    fn semver_precedes_mac_build_number() {
        use std::cmp::Ordering::{Equal, Greater, Less};
        assert_eq!(
            compare_builds("0.0.17", "0.0.16", Some(Less)),
            Some(Greater)
        );
        assert_eq!(
            compare_builds("0.0.16", "0.0.17", Some(Greater)),
            Some(Less)
        );
        assert_eq!(compare_builds("0.0.16", "0.0.16", Some(Less)), Some(Less));
        assert_eq!(
            compare_builds("0.0.16", "0.0.16", Some(Greater)),
            Some(Greater)
        );
        assert_eq!(compare_builds("0.0.16", "0.0.16", None), Some(Equal));
        assert_eq!(
            compare_builds("dev", "0.0.16", Some(Greater)),
            Some(Greater)
        );
        assert_eq!(compare_builds("dev", "0.0.16", None), None);
    }

    #[cfg(unix)]
    #[test]
    fn event_stream_keeps_partial_utf8_and_caps_lines() {
        let (ours, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut stream = EventStream {
            reader: BufReader::new(UnixStream::Local(ours)),
            line: Vec::new(),
        };
        assert_eq!(stream.next_timeout(Duration::ZERO).unwrap(), None);

        let payload = "{\"jsonrpc\":\"2.0\",\"method\":\"event\",\"params\":{\"name\":\"café\"}}\n"
            .as_bytes();
        let split = payload.iter().position(|&b| b == 0xc3).unwrap() + 1;
        peer.write_all(&payload[..split]).unwrap();
        assert_eq!(
            stream.next_timeout(Duration::from_millis(20)).unwrap(),
            None
        );
        peer.write_all(&payload[split..]).unwrap();
        assert_eq!(
            stream.next_timeout(Duration::from_secs(1)).unwrap(),
            Some(serde_json::json!({"name": "café"}))
        );

        let mut buf = Vec::new();
        assert_eq!(
            read_line_bounded(&mut std::io::Cursor::new(b"abcde\n"), &mut buf, 6).unwrap(),
            6
        );
        assert_eq!(buf, b"abcde\n");
        buf.clear();
        assert_eq!(
            read_line_bounded(&mut std::io::Cursor::new(b"abcdef\n"), &mut buf, 6)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[cfg(unix)]
    #[test]
    fn request_until_records_peer_hangup_and_rejects_wrong_id() {
        let (ours, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut client = Client::new(UnixStream::Local(ours)).unwrap();
        let err = client
            .call_value_until("status", None, Instant::now() + Duration::from_millis(30))
            .unwrap_err();
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
        assert!(client.broken);
        assert!(!client.peer_hung_up());
        assert!(client.writer.hung_up());
        assert!(
            client
                .call_value("status", None)
                .unwrap_err()
                .to_string()
                .contains("earlier error")
        );
        assert!(!client.peer_hung_up());
        drop(peer);

        let (ours, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut client = Client::new(UnixStream::Local(ours)).unwrap();
        drop(peer);
        assert!(client.call_value("status", None).is_err());
        assert!(client.peer_hung_up());

        let (ours, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut client = Client::new(UnixStream::Local(ours)).unwrap();
        let wrong = Response::ok(999, serde_json::json!({}));
        writeln!(peer, "{}", serde_json::to_string(&wrong).unwrap()).unwrap();
        let err = client.call_value("status", None).unwrap_err();
        assert!(err.to_string().contains("replied with id"), "{err}");
        assert!(client.broken && !client.peer_hung_up());
        drop(peer);

        let (ours, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut client = Client::new(UnixStream::Local(ours)).unwrap();
        let oversized = Response::err(
            None,
            RpcError {
                code: RpcError::INVALID_REQUEST,
                message: "too big".into(),
            },
        );
        writeln!(peer, "{}", serde_json::to_string(&oversized).unwrap()).unwrap();
        let err = client.call_value("status", None).unwrap_err();
        assert_eq!(
            err.downcast_ref::<DaemonError>().unwrap().code(),
            RpcError::INVALID_REQUEST
        );
        drop(peer);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn private_file_options_sets_mode_and_refuses_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh.lock");
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        private_file_options(&mut opts);
        drop(opts.open(&fresh).unwrap());
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o077,
            0
        );
        let link = dir.path().join("link.lock");
        symlink(&fresh, &link).unwrap();
        assert!(opts.open(&link).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn workspace_launch_helpers_filter_env_paths_and_bundle() {
        for allowed in [
            "ISOCAST_SOCKET",
            "ISOCAST_LOG_DIR",
            "ISOCAST_DEBUG_PICTURE_HOLD",
            "PATH",
            "HOME",
            "TMPDIR",
            "USER",
            "LOGNAME",
            "LANG",
            "LC_ALL",
            "TZ",
            "XDG_CONFIG_HOME",
            "SSL_CERT_FILE",
            "RUST_BACKTRACE",
            "RUNE_VIDEO_LAYER",
        ] {
            assert!(forward_workspace_env(allowed), "{allowed}");
        }
        for blocked in [
            "ISOCAST_BOOTSTRAP_LOG",
            "XPC_SERVICE_NAME",
            "__CFBundleIdentifier",
            "DYLD_INSERT_LIBRARIES",
            "SSH_AUTH_SOCK",
            "EXAMPLE_API_TOKEN",
        ] {
            assert!(!forward_workspace_env(blocked), "{blocked}");
        }

        for var in [
            "ISOCAST_LOG_DIR",
            "ISOCAST_MACHINE_PROFILE",
            "ISOCAST_STREAM_CA_FILE",
            "ISOCAST_OBS_FOLDER",
        ] {
            assert!(has_relative_path_in([(var, "rel/path")]), "{var}");
            assert!(!has_relative_path_in([(var, "/abs/path")]), "{var}");
            assert!(!has_relative_path_in([(var, "")]), "{var}");
        }

        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("Isocast Engine.app");
        let macos = bundle.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::write(
            bundle.join("Contents/Info.plist"),
            "<plist><dict><key>CFBundleExecutable</key><string>Isocast Engine</string></dict></plist>",
        )
        .unwrap();
        assert_eq!(
            app_bundle_root(&macos.join("Isocast Engine")),
            Some(bundle.as_path())
        );
        assert_eq!(app_bundle_root(&macos.join("isocastd")), None);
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
    /// Set once a transport, timeout, or framing error shuts down this stream
    /// so no later call can consume a stale reply.
    broken: bool,
    /// Whether the peer had already closed before `request_until` called
    /// `shutdown(Both)` (which otherwise makes `hung_up()` report `true`).
    peer_hung_up: bool,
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
        let Some(mut client) = Self::connect()? else {
            return Ok(());
        };
        let reply_deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        client
            .writer
            .set_write_timeout(Some(Duration::from_secs(5)))?;
        client
            .reader
            .get_ref()
            .set_read_timeout(Some(SHUTDOWN_TIMEOUT))?;
        let request =
            Request::new(client.next_id(), Method::ShutdownIfIdle).with_by(client.by.clone());
        // The daemon finishes graceful teardown before replying; match
        // `use_installed_engine`'s 45 s deadline so we do not drop the socket
        // mid-shutdown.
        let _ = client.request_until(&request, Some(reply_deadline))?;
        // Observe the original connection rather than reconnecting: another
        // client may already have started a new daemon at the same endpoint.
        let exit_deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        while !client.writer.hung_up() {
            if Instant::now() >= exit_deadline {
                bail!("isocastd did not stop after its idle shutdown was accepted");
            }
            thread::sleep(Duration::from_millis(50));
        }
        Ok(())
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
            return client.reconcile_installed_engine(true);
        }
        let (client, spawned) = Self::launch_local()?;
        if spawned {
            Ok(client)
        } else {
            // Joined a daemon another client started concurrently; reconcile
            // it now that `launch.lock` has been released.
            client.reconcile_installed_engine(true)
        }
    }

    /// Reconcile an existing connection with the local installation. `status`
    /// uses this without waking an absent engine: if the peer hangs up while
    /// shutting down, this joins an already-running replacement but does not
    /// launch a new daemon unless this call itself stopped the old idle one.
    /// Explicit test sockets and helpers, remote connections and connect-only
    /// lifecycle probes stay put.
    pub fn use_installed_engine(self) -> Result<Self> {
        self.reconcile_installed_engine(false)
    }

    fn reconcile_installed_engine(mut self, allow_launch: bool) -> Result<Self> {
        if self.is_remote()
            || path_env("ISOCAST_SOCKET").is_some()
            || path_env("ISOCAST_DAEMON").is_some()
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
            Err(error) if error.downcast_ref::<DaemonError>().is_none() && self.peer_hung_up() => {
                return Self::connect_replacement(allow_launch)?.ok_or(error);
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
                Err(error)
                    if error.downcast_ref::<DaemonError>().is_none() && self.peer_hung_up() =>
                {
                    return Self::connect_replacement(allow_launch)?.ok_or(error);
                }
                Err(error) => return Err(error),
            };
            let daemon = &status["daemon"];
            let mac_order = bundled_build()
                .and_then(|n| n.parse::<u64>().ok())
                .zip(daemon["build"].as_str().and_then(|n| n.parse::<u64>().ok()))
                .map(|(own, running)| own.cmp(&running));
            automatic_in_app = mac_order == Some(std::cmp::Ordering::Greater);
            let order = compare_builds(env!("CARGO_PKG_VERSION"), &build.version, mac_order);
            if order == Some(std::cmp::Ordering::Less) {
                return self.keep_engine(format!("This client is out of date. Keeping the newer engine {}. Open the updated app or CLI.", describe_build(&build.version, &build.commit)));
            }
            // Two installations at the same version can have unrelated git
            // hashes. Don't evict another installed copy on a guess. After
            // a package upgrade the running executable is at the same path
            // (or no longer exists); a numbered Mac bundle also has an order.
            if order != Some(std::cmp::Ordering::Greater)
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
            self.request_until(&request, Some(Instant::now() + SHUTDOWN_TIMEOUT))
                .map(|_| ())
        });
        // The winning request can also exit the process before this request
        // receives a refusal. Reconnect and verify, never repeat a stop.
        let decision = match decision {
            Ok(decision) => decision,
            Err(error) if error.downcast_ref::<DaemonError>().is_none() && self.peer_hung_up() => {
                return Self::connect_replacement(allow_launch)?.ok_or(error);
            }
            Err(error) => return Err(error),
        };
        match decision {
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
            Handoff::Replace { stopped_by_us } => {
                // Observe the *old* endpoint. A different client can already
                // have opened a matching daemon at the same socket/pipe name.
                let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
                while !self.writer.hung_up() {
                    if Instant::now() >= deadline {
                        bail!(
                            "isocastd did not exit after accepting idle shutdown; no replacement was launched"
                        );
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                drop(self);
                return Self::connect_replacement(allow_launch || stopped_by_us)?.ok_or_else(
                    || anyhow::anyhow!("isocastd closed the connection while shutting down"),
                );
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

    fn connect_replacement(allow_launch: bool) -> Result<Option<Self>> {
        let mut client = match Self::connect_local()? {
            Some(client) => client,
            None if allow_launch => Self::launch_local()?.0,
            None => return Ok(None),
        };
        client.local_timeout(Some(BUSY_TIMEOUT))?;
        let actual = client.call::<Hello>(Method::Hello)?.build;
        if !same_local_build(&actual) {
            if compare_builds(env!("CARGO_PKG_VERSION"), &actual.version, None)
                == Some(std::cmp::Ordering::Less)
            {
                return client
                    .keep_engine(format!(
                        "This client is out of date. Keeping the newer engine {}. Open the updated app or CLI.",
                        describe_build(&actual.version, &actual.commit)
                    ))
                    .map(Some);
            }
            bail!(
                "the replacement isocastd is {}; install the engine matching this client ({})",
                describe_build(&actual.version, &actual.commit),
                describe_build(env!("CARGO_PKG_VERSION"), COMMIT)
            );
        }
        client.local_timeout(None)?;
        Ok(Some(client))
    }

    /// A busy older local engine remains fully usable (unlike a remote
    /// compatibility error). The watcher shows this in the window.
    pub fn handoff_warning(&self) -> Option<&str> {
        self.handoff_warning.as_deref()
    }

    pub fn pending_update(&self) -> Option<&PendingEngineUpdate> {
        self.pending_update.as_ref()
    }

    /// Returns `(client, spawned)` where `spawned` is `false` when this call
    /// joined a daemon that was already running once `launch.lock` was acquired.
    fn launch_local() -> Result<(Self, bool)> {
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
        let mut options = std::fs::File::options();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        private_file_options(&mut options);
        let guard = options
            .open(&path)
            .with_context(|| format!("could not open isocastd launch lock {}", path.display()))?;
        let deadline = Instant::now() + LAUNCH_LOCK_TIMEOUT;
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
            return Ok((client, false));
        }
        launch()?;
        let deadline = Instant::now() + SPAWN_TIMEOUT;
        loop {
            if let Some(client) = Self::connect_local()? {
                return Ok((client, true));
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
            broken: false,
            peer_hung_up: false,
        })
    }

    fn peer_hung_up(&self) -> bool {
        if self.broken {
            self.peer_hung_up
        } else {
            self.writer.hung_up()
        }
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
        self.writer.set_write_timeout(Some(left))?;
        self.reader.get_ref().set_read_timeout(Some(left))?;
        let res = self.request_until(&request, Some(deadline));
        let _ = self.writer.set_write_timeout(None);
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
        if self.broken {
            bail!("the connection to isocastd was closed after an earlier error");
        }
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
        let expected_id = audit["id"].as_u64();
        if self.writer.peer().is_some() {
            let default_timeout = remote_read_timeout(&audit);
            let read_timeout = match reply_deadline {
                Some(deadline) => deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1)),
                None => default_timeout,
            };
            let write_timeout = match reply_deadline {
                Some(deadline) => deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(5))
                    .max(Duration::from_millis(1)),
                None => Duration::from_secs(5),
            };
            self.reader.get_ref().set_read_timeout(Some(read_timeout))?;
            self.writer.set_write_timeout(Some(write_timeout))?;
        } else if let Some(deadline) = reply_deadline {
            let read_timeout = deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1));
            self.reader.get_ref().set_read_timeout(Some(read_timeout))?;
        }
        // Learn credentials without persisting arbitrary client params/prose.
        let _ = isocast_diagnostics::redact::Redactor::default().value(&audit);
        let request = serde_json::to_string(request)?;
        let mut line = Vec::new();
        let mut saw_eof = false;
        let received = (|| -> Result<Response> {
            writeln!(self.writer, "{request}").context("lost the connection to isocastd")?;
            loop {
                match (
                    read_line_bounded(&mut self.reader, &mut line, MAX_RESPONSE_LINE),
                    reply_deadline,
                ) {
                    (Ok(0), _) => {
                        saw_eof = true;
                        break;
                    }
                    (Ok(_), _) => {
                        if !line.ends_with(b"\n") {
                            saw_eof = true;
                        }
                        break;
                    }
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
            let response: Response =
                serde_json::from_slice(&line).context("isocastd sent an unreadable response")?;
            // Oversized-request errors are returned with `id: null` before the
            // daemon closes the stream; every other reply must match our id.
            let id_matches =
                response.id == expected_id || (response.id.is_none() && response.error.is_some());
            if !id_matches {
                bail!(
                    "isocastd replied with id {:?} to request {:?}",
                    response.id,
                    expected_id
                );
            }
            Ok(response)
        })();
        let response = match received {
            Ok(response) => response,
            Err(error) => {
                // A timed-out or malformed request may still receive a late
                // reply. Record whether the peer already closed, then shut
                // down so no later call on this serial client consumes it.
                if !self.broken {
                    self.peer_hung_up = saw_eof || self.writer.hung_up();
                    self.broken = true;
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
        let events = bounded_lines(self.reader, MAX_EVENT_LINE).map(|line| {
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
        let events = bounded_lines(self.reader, MAX_EVENT_LINE).map(|line| {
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
                line: Vec::new(),
            },
        ))
    }
}

/// Append bytes from `reader` into `buf` up to and including `b'\n'`, capping
/// the total line length at `max` bytes. Partial bytes (including split UTF-8)
/// remain in `buf` on `TimedOut`/`WouldBlock` so callers can resume.
fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<usize> {
    let mut total = 0;
    loop {
        if buf.len() > max {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("line exceeds {max} bytes"),
            ));
        }
        let remaining = max - buf.len() + 1;
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            return Ok(total);
        }
        let search = &available[..available.len().min(remaining)];
        let (take, found) = match search.iter().position(|&byte| byte == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (search.len(), false),
        };
        if buf.len() + take > max {
            reader.consume(take);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("line exceeds {max} bytes"),
            ));
        }
        buf.extend_from_slice(&search[..take]);
        reader.consume(take);
        total += take;
        if found {
            return Ok(total);
        }
    }
}

fn bounded_lines(
    mut reader: BufReader<UnixStream>,
    max: usize,
) -> impl Iterator<Item = std::io::Result<String>> {
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        let mut buf = Vec::new();
        match read_line_bounded(&mut reader, &mut buf, max) {
            Ok(0) => {
                done = true;
                None
            }
            Ok(_) => {
                if buf.last() == Some(&b'\n') {
                    buf.pop();
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                }
                Some(
                    String::from_utf8(buf)
                        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err)),
                )
            }
            Err(err) => {
                done = true;
                Some(Err(err))
            }
        }
    })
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
    line: Vec<u8>,
}

impl EventStream {
    /// Wait up to `timeout` for the next event. Returns `Ok(None)` on timeout
    /// so callers can check cancellation or an outer deadline cleanly.
    pub fn next_timeout(&mut self, timeout: Duration) -> Result<Option<Value>> {
        if timeout.is_zero()
            && !self.reader.buffer().contains(&b'\n')
            && !isocast_ipc::readable(self.reader.get_ref())
                .context("lost the connection to isocastd")?
        {
            return Ok(None);
        }
        self.reader
            .get_ref()
            .set_read_timeout(Some(timeout.max(Duration::from_millis(1))))?;
        match read_line_bounded(&mut self.reader, &mut self.line, MAX_EVENT_LINE) {
            Ok(0) => {
                self.line.clear();
                bail!("lost the connection to isocastd");
            }
            Ok(_) => {
                if !self.line.ends_with(b"\n") {
                    self.line.clear();
                    bail!("lost the connection to isocastd");
                }
                let result = (|| -> Result<Value> {
                    let text = std::str::from_utf8(&self.line)
                        .context("isocastd sent an unreadable event (invalid UTF-8)")?;
                    let trimmed = text.trim_end_matches(['\r', '\n']);
                    let mut notification: Value = serde_json::from_str(trimmed)
                        .with_context(|| format!("isocastd sent an unreadable event: {trimmed}"))?;
                    Ok(notification
                        .get_mut("params")
                        .map(Value::take)
                        .unwrap_or_default())
                })();
                self.line.clear();
                result.map(Some)
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                Ok(None)
            }
            Err(err) => {
                self.line.clear();
                Err(err).context("lost the connection to isocastd")
            }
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
    {
        if launch_via_workspace(bundle, log) {
            return Ok(());
        }
        // LaunchServices may already have started the helper even when its
        // completion handler timed out or failed; avoid racing it with a
        // lower-priority `posix_spawn` child.
        if running_daemon().is_some() || UnixStream::connect(socket_path()).is_ok() {
            isocast_diagnostics::diagnostic!(
                "info";
                "isocastd is already running after LaunchServices launch of {}; skipping posix_spawn fallback",
                bundle.display()
            );
            return Ok(());
        }
        isocast_diagnostics::diagnostic!(
            "warn";
            "falling back to posix_spawn for {} after LaunchServices launch did not confirm",
            daemon.display()
        );
    }
    let pid = spawn_daemon_with(daemon, log, None)?;
    // Reap it if it exits while this process is still running.
    let _ = std::thread::Builder::new()
        .name("isocastd-reaper".into())
        .spawn(move || {
            let mut status = 0;
            // SAFETY: `pid` is the direct child spawned above; retry on EINTR.
            while unsafe { libc::waitpid(pid, &mut status, 0) } < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
            }
        });
    Ok(())
}

#[cfg(target_os = "macos")]
fn app_bundle_root(daemon: &Path) -> Option<&Path> {
    let executable = daemon.file_name()?.to_str()?;
    let macos = daemon
        .parent()
        .filter(|p| p.file_name() == Some(std::ffi::OsStr::new("MacOS")))?;
    let contents = macos
        .parent()
        .filter(|p| p.file_name() == Some(std::ffi::OsStr::new("Contents")))?;
    let bundle = contents.parent()?;
    if bundle.extension() != Some(std::ffi::OsStr::new("app")) {
        return None;
    }
    let plist = std::fs::read_to_string(contents.join("Info.plist")).ok()?;
    (plist_string(&plist, "CFBundleExecutable").as_deref() == Some(executable)).then_some(bundle)
}

#[cfg(target_os = "macos")]
const WORKSPACE_PATH_VARS: &[&str] = &[
    "ISOCAST_SOCKET",
    "ISOCAST_SETUP",
    "ISOCAST_LOG_DIR",
    "ISOCAST_PLUGINS",
    "ISOCAST_DAEMON",
    "ISOCAST_DEV_APP",
    "ISOCAST_MACHINE_PROFILE",
    "ISOCAST_STREAM_CA_FILE",
    "ISOCAST_OBS_FOLDER",
    "ISOCAST_TEST_SCREEN",
    "ISOCAST_TEST_REPORT_CA",
    "ISOCAST_VCAM_PROBE",
    "ISOCAST_REMOTE_CLIENT",
];

#[cfg(target_os = "macos")]
fn has_relative_path_env() -> bool {
    has_relative_path_in(
        WORKSPACE_PATH_VARS
            .iter()
            .filter_map(|name| std::env::var_os(name).map(|value| (*name, value))),
    )
}

#[cfg(target_os = "macos")]
fn has_relative_path_in<I, V>(vars: I) -> bool
where
    I: IntoIterator<Item = (&'static str, V)>,
    V: AsRef<std::ffi::OsStr>,
{
    vars.into_iter().any(|(name, value)| {
        let value = value.as_ref();
        WORKSPACE_PATH_VARS.contains(&name) && !value.is_empty() && !Path::new(value).is_absolute()
    })
}

/// Environment variables safe and expected to cross LaunchServices XPC into
/// `isocastd`. Drops caller secrets, `XPC_*`, `__CFBundleIdentifier`, `DYLD_*`,
/// and any inherited `ISOCAST_BOOTSTRAP_LOG` (set explicitly to `log`).
#[cfg(target_os = "macos")]
fn forward_workspace_env(name: &str) -> bool {
    const EXACT: &[&str] = &[
        "PATH",
        "HOME",
        "TMPDIR",
        "USER",
        "LOGNAME",
        "LANG",
        "TZ",
        "RUST_BACKTRACE",
    ];
    const PREFIXES: &[&str] = &["ISOCAST_", "LC_", "XDG_", "SSL_", "RUNE_"];
    if name == "ISOCAST_BOOTSTRAP_LOG" {
        return false;
    }
    EXACT.contains(&name) || PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

#[cfg(target_os = "macos")]
fn launch_via_workspace(bundle: &Path, log: &Path) -> bool {
    use block2::RcBlock;
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration};
    use objc2_foundation::{NSError, NSMutableDictionary, NSString, NSURL};
    use std::sync::mpsc;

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
        let env = NSMutableDictionary::<NSString, NSString>::new();
        for (key, value) in std::env::vars_os() {
            let Some(name) = key.to_str() else {
                continue;
            };
            if !forward_workspace_env(name) {
                continue;
            }
            let Some(val) = value.to_str() else {
                if name.starts_with("ISOCAST_") {
                    isocast_diagnostics::diagnostic!(
                        "warn";
                        "skipping LaunchServices launch of {}: {name} is not UTF-8",
                        bundle.display()
                    );
                    return false;
                }
                continue;
            };
            let key = NSString::from_str(name);
            let val = NSString::from_str(val);
            env.insert(&*key, &val);
        }
        let key = NSString::from_str("ISOCAST_BOOTSTRAP_LOG");
        let val = NSString::from_str(log_path);
        env.insert(&*key, &val);
        config.setEnvironment(&env);

        let (tx, rx) = mpsc::sync_channel::<std::result::Result<(), String>>(1);
        let handler = RcBlock::new(move |app: *mut NSRunningApplication, err: *mut NSError| {
            // SAFETY: AppKit supplies either null or a valid `NSError` for the
            // duration of the completion callback.
            let outcome = if let Some(err) = unsafe { err.as_ref() } {
                Err(format!(
                    "{} code {}: {}",
                    err.domain(),
                    err.code(),
                    err.localizedDescription()
                ))
            } else if app.is_null() {
                Err("no running application and no NSError returned".to_owned())
            } else {
                Ok(())
            };
            let _ = tx.try_send(outcome);
        });
        NSWorkspace::sharedWorkspace().openApplicationAtURL_configuration_completionHandler(
            &url,
            &config,
            Some(&handler),
        );
        match rx.recv_timeout(WORKSPACE_LAUNCH_TIMEOUT) {
            Ok(Ok(())) => true,
            Ok(Err(reason)) => {
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "LaunchServices could not start {}: {reason}",
                    bundle.display()
                );
                false
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "LaunchServices timed out after {} s starting {}",
                    WORKSPACE_LAUNCH_TIMEOUT.as_secs(),
                    bundle.display()
                );
                false
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "LaunchServices dropped its completion handler while starting {}",
                    bundle.display()
                );
                false
            }
        }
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
    // Snapshot the environment only when overriding isolated-daemon vars or
    // stripping an inherited `ISOCAST_BOOTSTRAP_LOG` (file actions below
    // already attach stdout/stderr to `log`).
    let overrides: &[(&'static str, PathBuf)] = match isolated {
        Some(options) => options.env.as_slice(),
        None => &[],
    };
    let rebuild_env = isolated.is_some() || std::env::var_os("ISOCAST_BOOTSTRAP_LOG").is_some();
    let environment = rebuild_env
        .then(|| {
            std::env::vars_os()
                .filter(|(key, _)| {
                    key.as_os_str() != std::ffi::OsStr::new("ISOCAST_BOOTSTRAP_LOG")
                        && !overrides
                            .iter()
                            .any(|(name, _)| key.as_os_str() == std::ffi::OsStr::new(name))
                })
                .chain(
                    overrides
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
        if let Err(error) = check(libc::posix_spawn_file_actions_init(&mut actions)) {
            libc::posix_spawnattr_destroy(&mut attrs);
            return Err(error);
        }
        let result = (|| {
            let flags = libc::POSIX_SPAWN_SETPGROUP
                | libc::POSIX_SPAWN_CLOEXEC_DEFAULT
                | libc::POSIX_SPAWN_SETSIGDEF
                | libc::POSIX_SPAWN_SETSIGMASK;
            check(libc::posix_spawnattr_setflags(&mut attrs, flags as i16))?;
            check(libc::posix_spawnattr_setpgroup(&mut attrs, 0))?;
            let mut all: libc::sigset_t = 0;
            libc::sigfillset(&mut all);
            check(libc::posix_spawnattr_setsigdefault(&mut attrs, &all))?;
            let mut none: libc::sigset_t = 0;
            libc::sigemptyset(&mut none);
            check(libc::posix_spawnattr_setsigmask(&mut attrs, &none))?;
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
                libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND | libc::O_NOFOLLOW,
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

#[cfg(unix)]
pub(crate) fn private_file_options(
    options: &mut std::fs::OpenOptions,
) -> &mut std::fs::OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    #[cfg(target_os = "macos")]
    const NOFOLLOW: i32 = libc::O_NOFOLLOW;
    // `libc` is a macOS-only dependency of `isocast-client`; use the Linux
    // kernel ABI value for `O_NOFOLLOW` without adding a dependency.
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k",
        )
    ))]
    const NOFOLLOW: i32 = 0x8000;
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "riscv64",
            target_arch = "riscv32",
            target_arch = "s390x",
            target_arch = "loongarch64",
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "sparc64",
        )
    ))]
    const NOFOLLOW: i32 = 0x20000;
    #[cfg(not(any(
        target_os = "macos",
        all(
            target_os = "linux",
            any(
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "powerpc",
                target_arch = "powerpc64",
                target_arch = "m68k",
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "riscv64",
                target_arch = "riscv32",
                target_arch = "s390x",
                target_arch = "loongarch64",
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "sparc64",
            )
        )
    )))]
    const NOFOLLOW: i32 = 0;
    options.mode(0o600).custom_flags(NOFOLLOW)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_daemon(daemon: &Path, log: &Path) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    private_file_options(&mut options);
    let log = options.open(log)?;
    let mut child = std::process::Command::new(daemon)
        .env_remove("ISOCAST_BOOTSTRAP_LOG")
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()?;
    // Reap it if it exits while this process is still running.
    let _ = std::thread::Builder::new()
        .name("isocastd-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

#[cfg(windows)]
fn spawn_daemon(daemon: &Path, log: &Path) -> std::io::Result<()> {
    windows::spawn_daemon(daemon, log)
}

/// The daemon to launch: `$ISOCAST_DAEMON`; else this distribution's bundled
/// helper; else the signed development app from `scripts/sign-dev.sh`, which
/// keeps its privacy permissions across rebuilds; else the adjacent build.
fn daemon_path() -> Result<PathBuf> {
    if let Some(path) = path_env("ISOCAST_DAEMON") {
        return Ok(path);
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
    if path_env("ISOCAST_DAEMON").is_some() {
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
