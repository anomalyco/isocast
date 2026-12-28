//! An obs-websocket v5 server (rpcVersion 1) on top of isocastd's method
//! table (#71), so tools written for OBS (Stream Deck's and Touch Portal's
//! OBS actions, Streamer.bot, Companion, bots, overlays, scripts) drive
//! Isocast unchanged.
//!
//! It is a thin client: every request becomes calls of the same methods
//! the CLI and MCP use ([`Engine::call`]), and every OBS event comes from
//! the engine's own events ([`Engine::watch`]) or from comparing the live
//! setup before and after a `setup_changed`. OBS names and uuids map to
//! Isocast ids deterministically (see `world`). Requests it doesn't map
//! answer `UnknownRequestType` (204) with a comment saying Isocast doesn't
//! support them.
//!
//! The protocol: <https://github.com/obsproject/obs-websocket/blob/master/docs/generated/protocol.md>.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use isocast_protocol::api::{EventKinds, Method, RpcError};
use serde_json::Value;

mod auth_limit;
mod events;
mod requests;
mod session;
mod world;

pub use requests::SUPPORTED;

/// The obs-websocket version this server speaks (the newest whose
/// requests it maps: `CreateRecordChapter` is 5.5).
pub const OBS_WEBSOCKET_VERSION: &str = "5.5.0";
/// The OBS version it reports: one that has every request it maps.
pub const OBS_VERSION: &str = "30.2.0";
/// The protocol's rpcVersion.
pub const RPC_VERSION: u32 = 1;
/// Clients connected at once; more are refused with 503 (#74).
pub const MAX_CLIENTS: u32 = 32;
/// Unauthenticated sockets (pre-`Identify`) allowed at once, reserving the
/// rest of [`MAX_CLIENTS`] for identified clients.
pub(crate) const MAX_UNAUTH_CLIENTS: u32 = 8;
/// Custom events queued per identified session before newer ones are dropped.
pub(crate) const CUSTOM_QUEUE_DEPTH: usize = 64;
/// Brief grace wait when all unauthenticated slots are busy, so a burst of
/// legitimate clients identifying in parallel is not spuriously refused.
const UNAUTH_WAIT: Duration = Duration::from_millis(250);
const ACCEPT_BACKOFF_MIN: Duration = Duration::from_millis(50);
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_millis(500);

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// isocastd, as the server sees it.
pub trait Engine: Send + Sync + 'static {
    /// Call the method table for the client at `peer`: a network caller,
    /// held to the engine's local-only policy and named in the audit log.
    fn call(&self, method: Method, peer: SocketAddr) -> Result<Value, RpcError>;
    /// Watch events of `kinds`: each a JSON-RPC `event` notification line,
    /// as `watch` sends them. The channel closes if the watcher falls too
    /// far behind; dropping the [`Watching`] stops it.
    fn watch(&self, kinds: EventKinds) -> Watching;
    /// Write a line to the engine's log.
    fn log(&self, line: &str);
}

/// Events coming from [`Engine::watch`].
pub struct Watching {
    pub events: mpsc::Receiver<Arc<[u8]>>,
    /// Stops the watch when dropped.
    pub guard: Box<dyn Send>,
}

/// How to run the server.
#[derive(Clone)]
pub struct Config {
    pub addr: SocketAddr,
    /// Clients must authenticate with this, if given.
    pub password: Option<String>,
    /// Isocast's version, for `GetVersion`'s platformDescription.
    pub isocast_version: String,
}

/// A running server; stops (disconnecting its clients) when dropped.
pub struct Server {
    addr: SocketAddr,
    shared: Arc<Shared>,
    accept: Option<thread::JoinHandle<()>>,
}

pub(crate) struct CustomSubscriber {
    pub id: u64,
    pub tx: mpsc::SyncSender<Arc<Value>>,
}

/// Releases a connection's unauthenticated slot once it identifies or exits.
pub(crate) struct UnauthSlot(Arc<Shared>);

impl Drop for UnauthSlot {
    fn drop(&mut self) {
        let mut unauth = lock(&self.0.unauth);
        *unauth = unauth.saturating_sub(1);
        drop(unauth);
        self.0.unauth_ready.notify_one();
    }
}

struct ClientSlot(Arc<Shared>);

impl ClientSlot {
    fn new(shared: Arc<Shared>) -> Self {
        shared.clients.fetch_add(1, Ordering::SeqCst);
        Self(shared)
    }
}

impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.0.clients.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) struct Shared {
    pub stop: AtomicBool,
    pub clients: AtomicU32,
    /// Clients accepted that have not yet finished `Identify`.
    pub unauth: Mutex<u32>,
    pub unauth_ready: Condvar,
    pub engine: Arc<dyn Engine>,
    pub password: Option<String>,
    /// One salt per server, as obs-websocket keeps one per run.
    pub salt: String,
    pub isocast_version: String,
    pub next_custom_id: AtomicU64,
    /// Each identified session's bounded inbox for `BroadcastCustomEvent`.
    pub custom: Mutex<Vec<CustomSubscriber>>,
    /// When a refused web page's connection was last logged, and how many
    /// were refused since without a log line.
    pub origin_log: Mutex<(Option<Instant>, u32)>,
    /// Wrong passwords per address, and how long each must wait.
    pub auth_limit: Mutex<auth_limit::AuthLimit>,
}

impl Shared {
    pub(crate) fn new(
        engine: Arc<dyn Engine>,
        password: Option<String>,
        salt: String,
        isocast_version: String,
    ) -> Self {
        Self {
            stop: AtomicBool::new(false),
            clients: AtomicU32::new(0),
            unauth: Mutex::new(0),
            unauth_ready: Condvar::new(),
            engine,
            password: password.filter(|p| !p.is_empty()),
            salt,
            isocast_version,
            next_custom_id: AtomicU64::new(0),
            custom: Mutex::new(Vec::new()),
            origin_log: Mutex::new((None, 0)),
            auth_limit: Default::default(),
        }
    }

    fn acquire_unauth(&self) -> bool {
        let mut unauth = lock(&self.unauth);
        let deadline = Instant::now() + UNAUTH_WAIT;
        while *unauth >= MAX_UNAUTH_CLIENTS {
            if self.stop.load(Ordering::SeqCst) {
                return false;
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next, _) = self
                .unauth_ready
                .wait_timeout(unauth, left)
                .unwrap_or_else(PoisonError::into_inner);
            unauth = next;
        }
        if self.stop.load(Ordering::SeqCst) {
            return false;
        }
        *unauth += 1;
        true
    }

    fn wait_stop(&self, wait: Duration) {
        let mut guard = lock(&self.unauth);
        let deadline = Instant::now() + wait;
        while !self.stop.load(Ordering::SeqCst) {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next, _) = self
                .unauth_ready
                .wait_timeout(guard, left)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next;
        }
    }
}

impl Server {
    /// Listen on `config.addr` and serve clients until dropped. Fails if
    /// the address can't be bound (the port is taken).
    pub fn start(config: Config, engine: Arc<dyn Engine>) -> io::Result<Self> {
        if !config.addr.ip().is_loopback() && config.password.as_deref().is_none_or(str::is_empty) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "obs-websocket without a password requires a loopback address",
            ));
        }
        let listener = TcpListener::bind(config.addr)?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared::new(
            engine,
            config.password,
            random_base64(32)?,
            config.isocast_version,
        ));
        let accept = thread::Builder::new().name("obs-websocket".into()).spawn({
            let shared = shared.clone();
            move || accept_loop(listener, shared)
        })?;
        Ok(Self {
            addr,
            shared,
            accept: Some(accept),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Clients connected now.
    pub fn clients(&self) -> u32 {
        self.shared.clients.load(Ordering::SeqCst)
    }

    pub fn authentication(&self) -> bool {
        self.shared.password.is_some()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // Synchronize with `acquire_unauth` and `wait_stop` before notifying
        // so neither can miss the `stop` store and sleep until its timeout.
        drop(lock(&self.shared.unauth));
        self.shared.unauth_ready.notify_all();
        if let Some(accept) = self.accept.take() {
            let mut woke = wake_listener(self.addr).is_ok();
            if !woke {
                let deadline = Instant::now() + Duration::from_secs(2);
                while !accept.is_finished() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(20));
                    if wake_listener(self.addr).is_ok() {
                        woke = true;
                        break;
                    }
                }
            }
            if woke || accept.is_finished() {
                let _ = accept.join();
            }
        }
        // Sessions notice within one poll, say goodbye and close.
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.shared.clients.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn wake_target(addr: SocketAddr) -> SocketAddr {
    match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port())
        }
        IpAddr::V6(v6) if v6.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port())
        }
        _ => addr,
    }
}

/// Wake a blocking `TcpListener::accept` with a loopback self-connect.
fn wake_listener(addr: SocketAddr) -> io::Result<()> {
    TcpStream::connect_timeout(&wake_target(addr), Duration::from_millis(200)).map(|_| ())
}

fn refuse_busy(stream: &mut TcpStream) {
    use std::io::{Read, Write};
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let _ = stream.write_all(
        b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\
          Content-Length: 0\r\n\r\n",
    );
    // Drain any already-queued upgrade request so closing sends FIN rather
    // than RST before the client reads the 503.
    if stream.set_nonblocking(true).is_ok() {
        let mut sink = [0u8; 4096];
        for _ in 0..4 {
            match stream.read(&mut sink) {
                Ok(n) if n == sink.len() => continue,
                _ => break,
            }
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    let mut backoff = ACCEPT_BACKOFF_MIN;
    while !shared.stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((mut stream, peer)) => {
                if shared.stop.load(Ordering::SeqCst) {
                    break;
                }
                backoff = ACCEPT_BACKOFF_MIN;
                if shared.clients.load(Ordering::SeqCst) >= MAX_CLIENTS {
                    // Each client is a thread; a flood mustn't exhaust them.
                    refuse_busy(&mut stream);
                    continue;
                }
                if !shared.acquire_unauth() {
                    if shared.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    refuse_busy(&mut stream);
                    continue;
                }
                let unauth = UnauthSlot(shared.clone());
                let client = ClientSlot::new(shared.clone());
                let shared = shared.clone();
                let _ = thread::Builder::new()
                    .name("obs-websocket client".into())
                    .spawn(move || {
                        let _client = client;
                        session::run(stream, peer, &shared, unauth);
                    });
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                // Back off on transient accept errors (such as EMFILE/ENFILE)
                // instead of spinning a core, waking promptly on shutdown.
                shared.wait_stop(backoff);
                backoff = backoff.saturating_mul(2).min(ACCEPT_BACKOFF_MAX);
            }
        }
    }
}

/// `bytes` random bytes, base64-encoded.
pub(crate) fn random_base64(bytes: usize) -> io::Result<String> {
    use base64::Engine as _;
    Ok(base64::engine::general_purpose::STANDARD.encode(random_bytes(bytes)?))
}

pub(crate) fn random_bytes(count: usize) -> io::Result<Vec<u8>> {
    #[cfg(unix)]
    use std::io::Read;
    let mut out = vec![0u8; count];
    #[cfg(unix)]
    std::fs::File::open("/dev/urandom")?.read_exact(&mut out)?;
    #[cfg(not(unix))]
    getrandom::fill(&mut out)?;
    Ok(out)
}

/// A password to show once and type into an OBS client: 16 letters and
/// digits (about 95 bits), without look-alikes.
pub fn generate_password() -> io::Result<String> {
    const ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut out = String::new();
    while out.len() < 16 {
        for byte in random_bytes(32)? {
            // Rejection sampling keeps every character equally likely.
            let limit = 256 - 256 % ALPHABET.len();
            if (byte as usize) < limit && out.len() < 16 {
                out.push(ALPHABET[byte as usize % ALPHABET.len()] as char);
            }
        }
    }
    Ok(out)
}

/// What a client must send to authenticate: base64(SHA-256(base64(SHA-256(
/// password + salt)) + challenge)).
pub fn authentication(password: &str, salt: &str, challenge: &str) -> String {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    let b64 = &base64::engine::general_purpose::STANDARD;
    let secret = b64.encode(Sha256::digest(format!("{password}{salt}")));
    b64.encode(Sha256::digest(format!("{secret}{challenge}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authentication_matches_the_protocol() {
        // The protocol's example inputs; the expected value computed
        // independently (Python's hashlib and base64).
        let salt = "lM1GncleQOaCu9lT1yeUZhFYnqhsLLP1G5lAGo3ixaI=";
        let challenge = "+IxH4CnCiqpX1rM9scsNynZzbOe4KhDeYcTNS3PDaeY=";
        assert_eq!(
            authentication("supersecretpassword", salt, challenge),
            "1Ct943GAT+6YQUUX47Ia/ncufilbe6+oD6lY+5kaCu4="
        );
    }

    /// An engine whose method table always fails, logging to a list.
    struct Failing(std::sync::Mutex<Vec<String>>);

    impl Engine for Failing {
        fn call(&self, _: Method, _: SocketAddr) -> Result<Value, RpcError> {
            Err(RpcError {
                code: RpcError::WRONG_STATE,
                message: "isocastd is stopping".into(),
            })
        }
        fn watch(&self, _: EventKinds) -> Watching {
            Watching {
                events: mpsc::channel().1,
                guard: Box::new(()),
            }
        }
        fn log(&self, line: &str) {
            self.0.lock().unwrap().push(line.into());
        }
    }

    fn serve(password: Option<&str>) -> (Server, Arc<Failing>) {
        let engine = Arc::new(Failing(Default::default()));
        let config = Config {
            addr: "127.0.0.1:0".parse().unwrap(),
            password: password.map(Into::into),
            isocast_version: "test".into(),
        };
        (Server::start(config, engine.clone()).unwrap(), engine)
    }

    fn connect(
        server: &Server,
        origin: Option<&str>,
    ) -> Result<tungstenite::WebSocket<TcpStream>, tungstenite::Error> {
        connect_proto(server, origin, None)
    }

    fn connect_proto(
        server: &Server,
        origin: Option<&str>,
        protocol: Option<&str>,
    ) -> Result<tungstenite::WebSocket<TcpStream>, tungstenite::Error> {
        use tungstenite::client::IntoClientRequest;
        let mut request = format!("ws://{}", server.local_addr())
            .into_client_request()
            .unwrap();
        if let Some(origin) = origin {
            request
                .headers_mut()
                .insert("Origin", origin.parse().unwrap());
        }
        if let Some(protocol) = protocol {
            request
                .headers_mut()
                .insert("Sec-WebSocket-Protocol", protocol.parse().unwrap());
        }
        let stream = TcpStream::connect(server.local_addr()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        tungstenite::client::client(request, stream)
            .map(|(ws, _)| ws)
            .map_err(|err| match err {
                tungstenite::HandshakeError::Failure(err) => err,
                tungstenite::HandshakeError::Interrupted(_) => tungstenite::Error::ConnectionClosed,
            })
    }

    #[test]
    fn identify_closes_when_the_engine_cannot_be_read() {
        let (server, _) = serve(None);
        let mut ws = connect(&server, None).unwrap();
        let hello = ws.read().unwrap();
        assert!(hello.to_text().unwrap().contains("\"op\":0"));
        ws.send(tungstenite::Message::text(
            r#"{"op":1,"d":{"rpcVersion":1}}"#,
        ))
        .unwrap();
        let started = Instant::now();
        let close = match ws.read() {
            Ok(tungstenite::Message::Close(frame)) => frame.unwrap(),
            other => panic!("expected a close, got {other:?}"),
        };
        assert_eq!(u16::from(close.code), 4000, "{close:?}");
        assert!(close.reason.contains("connect again"), "{close:?}");
        // It tried again before giving up (50 + 100 ms).
        assert!(started.elapsed() >= Duration::from_millis(150));
    }

    #[test]
    fn refused_web_pages_are_logged_once_per_interval() {
        let (server, engine) = serve(None);
        for _ in 0..3 {
            let refused = connect(&server, Some("https://evil.example"));
            assert!(
                matches!(&refused, Err(tungstenite::Error::Http(r)) if r.status() == 403),
                "{refused:?}"
            );
        }
        // The server logs after it answers: wait until all three were
        // handled (one line, two counted), not for a fixed time (#74).
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&server.shared.origin_log).1 < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(lock(&server.shared.origin_log).1, 2);
        let lines = engine.0.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("127.0.0.1:"), "{lines:?}");
        assert!(lines[0].contains("\"https://evil.example\""), "{lines:?}");
        // With a password, browsers may connect (and nothing is logged).
        let (server, engine) = serve(Some("secret"));
        assert!(connect(&server, Some("https://example.com")).is_ok());
        assert!(engine.0.lock().unwrap().is_empty());
    }

    #[test]
    fn generated_passwords_are_long_and_plain() {
        let a = generate_password().unwrap();
        let b = generate_password().unwrap();
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(a, b);
    }

    struct OkEngine {
        setup: isocast_protocol::Setup,
        snapshot_len: usize,
        snapshots: AtomicU32,
    }

    impl Engine for OkEngine {
        fn call(&self, method: Method, _: SocketAddr) -> Result<Value, RpcError> {
            match method {
                Method::Get(_) => Ok(serde_json::json!({ "revision": 1, "setup": self.setup })),
                Method::Status => Ok(serde_json::json!({ "state": "idle" })),
                Method::Snapshot(_) => {
                    self.snapshots.fetch_add(1, Ordering::SeqCst);
                    Ok(serde_json::json!({
                        "width": 8,
                        "height": 8,
                        "png_base64": "A".repeat(self.snapshot_len),
                    }))
                }
                _ => Err(RpcError {
                    code: RpcError::WRONG_STATE,
                    message: "unsupported".into(),
                }),
            }
        }

        fn watch(&self, _: EventKinds) -> Watching {
            let (tx, rx) = mpsc::channel();
            Watching {
                events: rx,
                guard: Box::new(tx),
            }
        }

        fn log(&self, _: &str) {}
    }

    fn serve_ok(password: Option<&str>, snapshot_len: usize) -> (Server, Arc<OkEngine>) {
        let engine = Arc::new(OkEngine {
            setup: isocast_protocol::Setup::quick(&["test-pattern".into()]).unwrap(),
            snapshot_len,
            snapshots: AtomicU32::new(0),
        });
        let config = Config {
            addr: "127.0.0.1:0".parse().unwrap(),
            password: password.map(Into::into),
            isocast_version: "test".into(),
        };
        (Server::start(config, engine.clone()).unwrap(), engine)
    }

    fn read_close(ws: &mut tungstenite::WebSocket<TcpStream>) -> tungstenite::protocol::CloseFrame {
        match ws.read() {
            Ok(tungstenite::Message::Close(Some(frame))) => frame,
            other => panic!("expected a close frame, got {other:?}"),
        }
    }

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        pred()
    }

    fn identify_json(ws: &mut tungstenite::WebSocket<TcpStream>) {
        let _hello = ws.read().unwrap();
        ws.send(tungstenite::Message::text(
            r#"{"op":1,"d":{"rpcVersion":1,"eventSubscriptions":0}}"#,
        ))
        .unwrap();
        let reply: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(reply["op"], 2);
    }

    #[test]
    fn preauth_caps_frames_enforces_encoding_and_types_identify() {
        let (server, _) = serve_ok(None, 4);

        // Oversized pre-auth JSON frame (64 KiB > 4 KiB) closes immediately.
        let mut ws = connect(&server, None).unwrap();
        let _ = ws.read().unwrap();
        let _ = ws.send(tungstenite::Message::text("x".repeat(64 << 10)));
        match ws.read() {
            Ok(tungstenite::Message::Close(Some(f))) => assert_eq!(u16::from(f.code), 1009),
            Err(_) => {}
            other => panic!("expected close 1009 or reset, got {other:?}"),
        }

        // Oversized pre-auth MessagePack array32 of nils closes immediately.
        let mut ws = connect_proto(&server, None, Some("obswebsocket.msgpack")).unwrap();
        let _ = ws.read().unwrap();
        let mut big = vec![0xdd];
        big.extend_from_slice(&(64u32 << 10).to_be_bytes());
        big.resize(5 + (64 << 10), 0xc0);
        let _ = ws.send(tungstenite::Message::binary(big));
        match ws.read() {
            Ok(tungstenite::Message::Close(Some(f))) => assert_eq!(u16::from(f.code), 1009),
            Err(_) => {}
            other => panic!("expected close 1009 or reset, got {other:?}"),
        }

        // Small and truncated array32 payloads are rejected without allocating a Value.
        let mut small = vec![0xdd, 0, 0, 0, 100];
        small.resize(105, 0xc0);
        for bad in [small, vec![0xdd, 0xff, 0xff, 0xff, 0xff]] {
            let mut ws = connect_proto(&server, None, Some("obswebsocket.msgpack")).unwrap();
            let _ = ws.read().unwrap();
            ws.send(tungstenite::Message::binary(bad)).unwrap();
            assert_eq!(u16::from(read_close(&mut ws).code), 4002);
        }

        // Negotiated frame type is enforced in both directions.
        let valid_mp =
            rmp_serde::to_vec_named(&serde_json::json!({"op": 1, "d": {"rpcVersion": 1}})).unwrap();
        let mut ws = connect_proto(&server, None, Some("obswebsocket.json")).unwrap();
        let _ = ws.read().unwrap();
        ws.send(tungstenite::Message::binary(valid_mp.clone()))
            .unwrap();
        assert_eq!(u16::from(read_close(&mut ws).code), 4002);

        let mut ws = connect_proto(&server, None, Some("obswebsocket.msgpack")).unwrap();
        let _ = ws.read().unwrap();
        ws.send(tungstenite::Message::text(
            r#"{"op":1,"d":{"rpcVersion":1}}"#,
        ))
        .unwrap();
        assert_eq!(u16::from(read_close(&mut ws).code), 4002);

        // Typed Identify keeps v5 close codes.
        for (payload, expected) in [
            (r#"{"op":6,"d":{"requestType":"GetVersion"}}"#, 4007),
            (r#"{"op":"1","d":{}}"#, 4004),
            (r#"{"op":1,"d":[]}"#, 4004),
            (r#"{"op":1,"d":{}}"#, 4003),
            (r#"{"op":1,"d":{"rpcVersion":99}}"#, 4010),
        ] {
            let mut ws = connect(&server, None).unwrap();
            let _ = ws.read().unwrap();
            ws.send(tungstenite::Message::text(payload)).unwrap();
            assert_eq!(u16::from(read_close(&mut ws).code), expected, "{payload}");
        }

        // Valid MessagePack Identify succeeds.
        let mut ws = connect_proto(&server, None, Some("obswebsocket.msgpack")).unwrap();
        let _ = ws.read().unwrap();
        ws.send(tungstenite::Message::binary(valid_mp)).unwrap();
        let tungstenite::Message::Binary(reply) = ws.read().unwrap() else {
            panic!("expected binary Identified frame");
        };
        let reply: Value = rmp_serde::from_slice(&reply).unwrap();
        assert_eq!(reply["op"], 2);

        // After Identify, frames larger than MAX_PREAUTH_MESSAGE are accepted.
        let mut ws = connect(&server, None).unwrap();
        identify_json(&mut ws);
        let req = serde_json::json!({
            "op": 6,
            "d": {
                "requestType": "BroadcastCustomEvent",
                "requestId": "big",
                "requestData": { "eventData": { "pad": "a".repeat(session::MAX_PREAUTH_MESSAGE * 2) } }
            }
        });
        ws.send(tungstenite::Message::text(req.to_string()))
            .unwrap();
        let reply: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(reply["op"], 7);
        assert_eq!(reply["d"]["requestStatus"]["result"], true);
    }

    #[test]
    fn custom_inbox_is_bounded_and_removed_on_disconnect() {
        let (server, _) = serve_ok(None, 4);
        let inbox = session::CustomInbox::subscribe(&server.shared);
        for i in 0..CUSTOM_QUEUE_DEPTH + 20 {
            session::broadcast(&server.shared, serde_json::json!({ "i": i }));
        }
        let mut got = Vec::new();
        while let Ok(item) = inbox.rx.try_recv() {
            got.push(item["i"].as_u64().unwrap());
        }
        assert_eq!(got.len(), CUSTOM_QUEUE_DEPTH);
        assert_eq!(got[0], 0);
        assert_eq!(*got.last().unwrap(), (CUSTOM_QUEUE_DEPTH - 1) as u64);
        assert_eq!(lock(&server.shared.custom).len(), 1);
        drop(inbox);
        assert!(lock(&server.shared.custom).is_empty());

        // A real session removes its sender on disconnect without a broadcast.
        let mut ws = connect(&server, None).unwrap();
        identify_json(&mut ws);
        assert_eq!(lock(&server.shared.custom).len(), 1);
        drop(ws);
        assert!(wait_until(Duration::from_secs(2), || server.clients() == 0));
        assert!(lock(&server.shared.custom).is_empty());
    }

    #[test]
    fn request_batch_caps_and_sleep_aborts_on_hangup() {
        let (server, engine) = serve_ok(None, session::MAX_BATCH_RESPONSE_BYTES / 4);

        let mut ws = connect(&server, None).unwrap();
        identify_json(&mut ws);
        let too_many: Vec<Value> = (0..=session::MAX_BATCH_REQUESTS)
            .map(|_| serde_json::json!({ "requestType": "GetVersion" }))
            .collect();
        let batch = serde_json::json!({
            "op": 8,
            "d": { "requestId": "many", "requests": too_many }
        });
        ws.send(tungstenite::Message::text(batch.to_string()))
            .unwrap();
        assert_eq!(u16::from(read_close(&mut ws).code), 4005);
        drop(ws);

        let mut ws = connect(&server, None).unwrap();
        identify_json(&mut ws);
        let shots: Vec<Value> = (0..5)
            .map(|_| {
                serde_json::json!({
                    "requestType": "GetSourceScreenshot",
                    "requestData": { "sourceName": "test-pattern", "imageFormat": "png" }
                })
            })
            .collect();
        let batch = serde_json::json!({
            "op": 8,
            "d": { "requestId": "big", "requests": shots }
        });
        ws.send(tungstenite::Message::text(batch.to_string()))
            .unwrap();
        assert_eq!(u16::from(read_close(&mut ws).code), 1009);
        assert_eq!(engine.snapshots.load(Ordering::SeqCst), 4);
        drop(ws);

        assert!(wait_until(Duration::from_secs(2), || server.clients() == 0));
        let mut ws = connect(&server, None).unwrap();
        identify_json(&mut ws);
        let sleepy = serde_json::json!({
            "op": 8,
            "d": {
                "requestId": "sleep",
                "executionType": 0,
                "requests": [{ "requestType": "Sleep", "requestData": { "sleepMillis": 9000 } }]
            }
        });
        ws.send(tungstenite::Message::text(sleepy.to_string()))
            .unwrap();
        thread::sleep(Duration::from_millis(80));
        let _ = ws.get_ref().shutdown(std::net::Shutdown::Both);
        drop(ws);
        assert!(wait_until(Duration::from_secs(3), || server.clients() == 0));
    }

    #[test]
    fn unauth_cap_origin_isolation_handshake_deadline_and_stop() {
        let (server, _) = serve_ok(None, 4);
        let mut held = Vec::new();
        for _ in 0..MAX_UNAUTH_CLIENTS {
            let mut ws = connect(&server, None).unwrap();
            let _ = ws.read().unwrap();
            held.push(ws);
        }
        let refused = connect(&server, None);
        assert!(
            matches!(&refused, Err(tungstenite::Error::Http(r)) if r.status() == 503),
            "{refused:?}"
        );
        // Identifying one frees its unauth slot while keeping it connected.
        held[0]
            .send(tungstenite::Message::text(
                r#"{"op":1,"d":{"rpcVersion":1,"eventSubscriptions":0}}"#,
            ))
            .unwrap();
        let reply: Value =
            serde_json::from_str(held[0].read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(reply["op"], 2);
        assert!(wait_until(Duration::from_secs(2), || {
            *lock(&server.shared.unauth) == MAX_UNAUTH_CLIENTS - 1
        }));
        let ninth = connect(&server, None).unwrap();
        drop(ninth);
        drop(held);
        assert!(wait_until(Duration::from_secs(2), || server.clients() == 0));

        // Total handshake deadline stops a trickling client.
        assert_eq!(session::HANDSHAKE_TIMEOUT, Duration::from_secs(5));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let writer = thread::spawn({
            let done = done.clone();
            move || {
                use std::io::Write;
                let mut client = TcpStream::connect(addr).unwrap();
                let _ = client.set_nodelay(true);
                for _ in 0..50 {
                    if done.load(Ordering::Relaxed) || client.write_all(b"G").is_err() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(40));
                }
            }
        });
        let (srv, _) = listener.accept().unwrap();
        let conn = session::Conn::new(
            srv,
            server.shared.clone(),
            Instant::now() + Duration::from_millis(180),
        );
        let started = Instant::now();
        let res = tungstenite::accept_hdr_with_config(
            conn,
            tungstenite::handshake::server::NoCallback,
            None,
        );
        done.store(true, Ordering::Relaxed);
        match res {
            Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Io(e))) => {
                assert_eq!(e.kind(), io::ErrorKind::TimedOut);
            }
            Err(tungstenite::HandshakeError::Failure(other)) => {
                panic!("expected TimedOut, got {other:?}");
            }
            Err(tungstenite::HandshakeError::Interrupted(_)) => {
                panic!("expected TimedOut, got Interrupted");
            }
            Ok(_) => panic!("expected TimedOut, got Ok"),
        }
        assert!(started.elapsed() < Duration::from_secs(2));
        let _ = writer.join();

        // Blocking accept and a stalled HTTP upgrade both stop promptly on drop.
        assert_eq!(
            wake_target("0.0.0.0:4455".parse().unwrap()),
            "127.0.0.1:4455".parse().unwrap()
        );
        assert_eq!(
            wake_target("[::]:4455".parse().unwrap()),
            "[::1]:4455".parse().unwrap()
        );
        let _stalled = TcpStream::connect(server.local_addr()).unwrap();
        assert!(wait_until(Duration::from_secs(2), || server.clients() == 1));
        let started = Instant::now();
        drop(server);
        assert!(started.elapsed() < Duration::from_secs(1));

        // Browser wrong-password lockout does not block a local native tool.
        let (authed, _) = serve_ok(Some("secret"), 4);
        for _ in 0..=auth_limit::FREE_FAILURES {
            let mut ws = connect(&authed, Some("https://evil.example")).unwrap();
            let _ = ws.read().unwrap();
            ws.send(tungstenite::Message::text(
                r#"{"op":1,"d":{"rpcVersion":1,"authentication":"wrong"}}"#,
            ))
            .unwrap();
            assert_eq!(u16::from(read_close(&mut ws).code), 4009);
        }
        let mut ws = connect(&authed, Some("https://evil.example")).unwrap();
        let _ = ws.read().unwrap();
        ws.send(tungstenite::Message::text(
            r#"{"op":1,"d":{"rpcVersion":1,"authentication":"wrong"}}"#,
        ))
        .unwrap();
        let locked = read_close(&mut ws);
        assert_eq!(u16::from(locked.code), 4009);
        assert!(locked.reason.contains("Too many failed"), "{locked:?}");

        let mut local = connect(&authed, None).unwrap();
        let hello: Value = serde_json::from_str(local.read().unwrap().to_text().unwrap()).unwrap();
        let auth = &hello["d"]["authentication"];
        let token = authentication(
            "secret",
            auth["salt"].as_str().unwrap(),
            auth["challenge"].as_str().unwrap(),
        );
        local
            .send(tungstenite::Message::text(
                serde_json::json!({
                    "op": 1,
                    "d": { "rpcVersion": 1, "authentication": token }
                })
                .to_string(),
            ))
            .unwrap();
        let reply: Value = serde_json::from_str(local.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(reply["op"], 2);
        drop(local);
        let started = Instant::now();
        drop(authed);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// An engine whose second watch finds one event still queued on the
    /// first (an event that arrived just before the client's Reidentify).
    struct RacingEngine {
        setup: isocast_protocol::Setup,
        senders: Mutex<Vec<mpsc::Sender<Arc<[u8]>>>>,
    }

    impl Engine for RacingEngine {
        fn call(&self, method: Method, _: SocketAddr) -> Result<Value, RpcError> {
            match method {
                Method::Get(_) => Ok(serde_json::json!({ "revision": 1, "setup": self.setup })),
                Method::Status => Ok(serde_json::json!({ "state": "idle" })),
                _ => Err(RpcError {
                    code: RpcError::WRONG_STATE,
                    message: "unsupported".into(),
                }),
            }
        }

        fn watch(&self, _: EventKinds) -> Watching {
            let mut senders = lock(&self.senders);
            if let Some(previous) = senders.last() {
                let note = isocast_protocol::api::Notification::event(
                    isocast_protocol::api::Event::SceneChanged {
                        scene: "intro".into(),
                        take: None,
                        time_seconds: None,
                        transition: None,
                    },
                );
                let line: Arc<[u8]> = serde_json::to_vec(&note).unwrap().into();
                let _ = previous.send(line);
            }
            let (tx, rx) = mpsc::channel();
            senders.push(tx);
            Watching {
                events: rx,
                guard: Box::new(()),
            }
        }

        fn log(&self, _: &str) {}
    }

    #[test]
    fn reidentify_keeps_events_queued_on_the_old_watch() {
        let engine = Arc::new(RacingEngine {
            setup: isocast_protocol::Setup::quick(&["test-pattern".into()]).unwrap(),
            senders: Mutex::new(Vec::new()),
        });
        let config = Config {
            addr: "127.0.0.1:0".parse().unwrap(),
            password: None,
            isocast_version: "test".into(),
        };
        let server = Server::start(config, engine).unwrap();
        let mut ws = connect(&server, None).unwrap();
        let _hello = ws.read().unwrap();
        let scenes = events::sub::SCENES;
        ws.send(tungstenite::Message::text(format!(
            r#"{{"op":1,"d":{{"rpcVersion":1,"eventSubscriptions":{scenes}}}}}"#
        )))
        .unwrap();
        let reply: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(reply["op"], 2);
        // Turning meters on watches again; the scene change already queued
        // must still reach the client.
        let meters = scenes | events::sub::INPUT_VOLUME_METERS;
        ws.send(tungstenite::Message::text(format!(
            r#"{{"op":3,"d":{{"eventSubscriptions":{meters}}}}}"#
        )))
        .unwrap();
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match ws.read() {
                Ok(tungstenite::Message::Text(text)) => {
                    let message: Value = serde_json::from_str(text.as_str()).unwrap();
                    seen.push(message["d"]["eventType"].as_str().unwrap_or("").to_string());
                    if seen.iter().any(|kind| kind == "CurrentProgramSceneChanged") {
                        break;
                    }
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(e) => panic!("{e:?}"),
            }
        }
        assert!(
            seen.iter().any(|kind| kind == "CurrentProgramSceneChanged"),
            "the scene change queued before Reidentify was lost: {seen:?}"
        );
    }
}
