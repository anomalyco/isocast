//! One client's connection: the handshake (Hello, Identify with the
//! SHA-256 challenge, Identified, Reidentify), requests, request batches
//! and events, as obs-websocket's protocol describes them.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess};
use serde_json::{Value, json};
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::protocol::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Message, WebSocket};

use crate::events::{self, Tracker, sub};
use crate::requests::{self, Ctx, code};
use crate::{
    CUSTOM_QUEUE_DEPTH, CustomSubscriber, OBS_WEBSOCKET_VERSION, RPC_VERSION, Shared, UnauthSlot,
    Watching, lock,
};
use isocast_protocol::api::Event;

/// How often a session looks for events while the client is quiet.
const POLL: Duration = Duration::from_millis(15);
/// A client that stops reading is let go after this.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Total time allowed for the HTTP WebSocket upgrade (not per read).
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest single socket wait during the upgrade, so `stop` is noticed quickly.
const HANDSHAKE_SLICE: Duration = Duration::from_millis(100);
/// Total time from accept until `Identify` must finish.
const IDENTIFY_TIMEOUT: Duration = Duration::from_secs(10);
/// Incoming frame/message cap before `Identify` succeeds.
pub(crate) const MAX_PREAUTH_MESSAGE: usize = 4 << 10;
/// Incoming frame/message cap after `Identify` (outgoing responses such as
/// screenshots are not limited by tungstenite's `max_message_size`).
pub(crate) const MAX_MESSAGE: usize = 2 << 20;
/// Nesting limits for MessagePack (matching `serde_json`'s 128 after auth).
const MAX_PREAUTH_DEPTH: usize = 16;
const MAX_MSGPACK_DEPTH: usize = 128;
/// Maximum requests in one `RequestBatch`.
pub(crate) const MAX_BATCH_REQUESTS: usize = 128;
/// Maximum combined JSON-encoded bytes of a `RequestBatchResponse`.
pub(crate) const MAX_BATCH_RESPONSE_BYTES: usize = 16 << 20;
/// RFC 6455 control-frame payload limit (125 bytes minus the 2-byte code).
const MAX_CLOSE_REASON_BYTES: usize = 123;
/// Refused web pages are logged at most this often.
const ORIGIN_LOG_EVERY: Duration = Duration::from_secs(10);
/// Events a pump takes at most; the rest wait for the next one.
const PUMP_BATCH: usize = 1024;
/// Tries to read the setup and status a session starts from.
const TRACKER_TRIES: u32 = 3;

const JSON_PROTOCOL: &str = "obswebsocket.json";
const MSGPACK_PROTOCOL: &str = "obswebsocket.msgpack";

/// obs-websocket's WebSocketCloseCode values.
mod close {
    pub const UNKNOWN_REASON: u16 = 4000;
    pub const MESSAGE_DECODE_ERROR: u16 = 4002;
    pub const MISSING_DATA_FIELD: u16 = 4003;
    pub const INVALID_DATA_FIELD_TYPE: u16 = 4004;
    pub const INVALID_DATA_FIELD_VALUE: u16 = 4005;
    pub const UNKNOWN_OP_CODE: u16 = 4006;
    pub const NOT_IDENTIFIED: u16 = 4007;
    pub const ALREADY_IDENTIFIED: u16 = 4008;
    pub const AUTHENTICATION_FAILED: u16 = 4009;
    pub const UNSUPPORTED_RPC_VERSION: u16 = 4010;
    pub const UNSUPPORTED_FEATURE: u16 = 4012;
}

/// The protocol's OpCodes.
mod op {
    pub const HELLO: u64 = 0;
    pub const IDENTIFY: u64 = 1;
    pub const IDENTIFIED: u64 = 2;
    pub const REIDENTIFY: u64 = 3;
    pub const EVENT: u64 = 5;
    pub const REQUEST: u64 = 6;
    pub const REQUEST_RESPONSE: u64 = 7;
    pub const REQUEST_BATCH: u64 = 8;
    pub const REQUEST_BATCH_RESPONSE: u64 = 9;
}

/// A session's message counts, for `GetStats`.
#[derive(Default)]
pub struct Stats {
    pub incoming: AtomicU64,
    pub outgoing: AtomicU64,
}

/// Send `data` to every identified session of `shared`'s server without
/// cloning the payload per client. Slow sessions drop overflow; disconnected
/// ones are removed.
pub fn broadcast(shared: &Shared, data: Value) {
    let data = Arc::new(data);
    lock(&shared.custom).retain(|sub| {
        !matches!(
            sub.tx.try_send(data.clone()),
            Err(mpsc::TrySendError::Disconnected(_))
        )
    });
}

/// A session's bounded `BroadcastCustomEvent` inbox; unregisters on drop so
/// sessions that disconnect without a subsequent broadcast never leak.
pub(crate) struct CustomInbox {
    id: u64,
    shared: Arc<Shared>,
    pub(crate) rx: mpsc::Receiver<Arc<Value>>,
}

impl CustomInbox {
    pub(crate) fn subscribe(shared: &Arc<Shared>) -> Self {
        let id = shared.next_custom_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(CUSTOM_QUEUE_DEPTH);
        lock(&shared.custom).push(CustomSubscriber { id, tx });
        Self {
            id,
            shared: shared.clone(),
            rx,
        }
    }
}

impl Drop for CustomInbox {
    fn drop(&mut self) {
        lock(&self.shared.custom).retain(|sub| sub.id != self.id);
    }
}

/// A client's TCP socket, enforcing one total deadline and checking
/// `Shared::stop` across every read and write of the HTTP upgrade.
pub(crate) struct Conn {
    tcp: TcpStream,
    shared: Arc<Shared>,
    deadline: Option<Instant>,
}

impl Conn {
    pub(crate) fn new(tcp: TcpStream, shared: Arc<Shared>, deadline: Instant) -> Self {
        Self {
            tcp,
            shared,
            deadline: Some(deadline),
        }
    }

    fn handshake_slice(&self, deadline: Instant) -> io::Result<Duration> {
        if self.shared.stop.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "server is stopping",
            ));
        }
        let Some(left) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "WebSocket handshake timed out",
            ));
        };
        Ok(left.clamp(Duration::from_millis(1), HANDSHAKE_SLICE))
    }
}

impl io::Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(deadline) = self.deadline else {
            return io::Read::read(&mut self.tcp, buf);
        };
        loop {
            let slice = self.handshake_slice(deadline)?;
            self.tcp.set_read_timeout(Some(slice))?;
            match io::Read::read(&mut self.tcp, buf) {
                Err(err) if would_block(&err) => continue,
                other => return other,
            }
        }
    }
}

impl io::Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(deadline) = self.deadline else {
            return io::Write::write(&mut self.tcp, buf);
        };
        loop {
            let slice = self.handshake_slice(deadline)?;
            self.tcp.set_write_timeout(Some(slice))?;
            match io::Write::write(&mut self.tcp, buf) {
                Err(err) if would_block(&err) => continue,
                other => return other,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        io::Write::flush(&mut self.tcp)
    }
}

/// Why a session ends: either the peer is already gone, or we send a close
/// frame with a code and reason.
enum End {
    Gone,
    Close(u16, String),
}

fn closing(code: u16, reason: impl Into<String>) -> End {
    End::Close(code, reason.into())
}

struct Session<'a> {
    /// Messages are MessagePack (binary frames), not JSON.
    msgpack: bool,
    /// The HTTP upgrade carried an `Origin` header (a browser client).
    has_origin: bool,
    shared: &'a Arc<Shared>,
    peer: SocketAddr,
    challenge: Option<String>,
    identified: bool,
    unauth: Option<UnauthSlot>,
    subscriptions: u32,
    stats: Stats,
    tracker: Option<Tracker>,
    watching: Option<Watching>,
    /// Events still queued on a watch that `Reidentify` replaced (bounded to
    /// [`PUMP_BATCH`] so repeated `Reidentify` calls cannot grow memory).
    carried: VecDeque<Arc<[u8]>>,
    custom: Option<CustomInbox>,
}

pub fn run(stream: TcpStream, peer: SocketAddr, shared: &Arc<Shared>, unauth: UnauthSlot) {
    // Ensure blocking mode so the socket read/write timeouts below apply.
    if stream.set_nonblocking(false).is_err() {
        return;
    }
    let _ = stream.set_nodelay(true);
    let connected = Instant::now();
    let conn = Conn::new(stream, shared.clone(), connected + HANDSHAKE_TIMEOUT);
    // JSON unless the client asks for MessagePack first; refuse one that
    // offers neither.
    let mut msgpack = false;
    let mut has_origin = false;
    let mut refused_origin = None;
    #[allow(clippy::result_large_err)] // tungstenite's callback type.
    let negotiate =
        |request: &Request, mut response: Response| -> Result<Response, ErrorResponse> {
            // Browsers always send Origin and OBS tools don't: without a
            // password, a web page must not drive the recorder (#74). With a
            // password, remember it so browser auth failures stay isolated.
            if let Some(origin) = request.headers().get("Origin") {
                has_origin = true;
                if shared.password.is_none() {
                    refused_origin = Some(String::from_utf8_lossy(origin.as_bytes()).into_owned());
                    let mut refusal = ErrorResponse::new(Some(
                        "Isocast's obs-websocket has no password, so it refuses connections from \
                         web pages; set a password to connect from a browser"
                            .into(),
                    ));
                    *refusal.status_mut() = tungstenite::http::StatusCode::FORBIDDEN;
                    return Err(refusal);
                }
            }
            let offered: Vec<String> = request
                .headers()
                .get_all("Sec-WebSocket-Protocol")
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|v| v.split(',').map(|p| p.trim().to_string()))
                .collect();
            if let Some(chosen) = offered
                .iter()
                .find(|p| *p == JSON_PROTOCOL || *p == MSGPACK_PROTOCOL)
            {
                msgpack = chosen == MSGPACK_PROTOCOL;
                response.headers_mut().insert(
                    "Sec-WebSocket-Protocol",
                    chosen.parse().expect("a valid header value"),
                );
            } else if !offered.is_empty() {
                let mut refusal = ErrorResponse::new(Some(
                    "Isocast speaks obswebsocket.json and obswebsocket.msgpack".into(),
                ));
                *refusal.status_mut() = tungstenite::http::StatusCode::BAD_REQUEST;
                return Err(refusal);
            }
            Ok(response)
        };
    let config = tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_PREAUTH_MESSAGE))
        .max_frame_size(Some(MAX_PREAUTH_MESSAGE));
    // (A failed handshake holds the callback, so `.ok()` before logging.)
    let accepted = tungstenite::accept_hdr_with_config(conn, negotiate, Some(config)).ok();
    if let Some(origin) = refused_origin {
        log_refused_origin(shared, peer, &origin);
    }
    let Some(mut ws) = accepted else {
        return;
    };
    ws.get_mut().deadline = None;
    let _ = ws.get_ref().tcp.set_read_timeout(Some(POLL));
    let _ = ws.get_ref().tcp.set_write_timeout(Some(WRITE_TIMEOUT));
    let mut session = Session {
        msgpack,
        has_origin,
        shared,
        peer,
        challenge: None,
        identified: false,
        unauth: Some(unauth),
        subscriptions: 0,
        stats: Stats::default(),
        tracker: None,
        watching: None,
        carried: VecDeque::new(),
        custom: None,
    };
    let ended = session.serve(&mut ws, connected);
    let identified = session.identified;
    // Release the unauth slot, watch and custom-event inbox before any wait.
    drop(session);
    if let Err(End::Close(code, mut reason)) = ended {
        if reason.len() > MAX_CLOSE_REASON_BYTES {
            let end = reason
                .char_indices()
                .map(|(i, _)| i)
                .take_while(|&i| i <= MAX_CLOSE_REASON_BYTES)
                .last()
                .unwrap_or(0);
            reason.truncate(end);
        }
        let _ = ws.close(Some(CloseFrame {
            code: CloseCode::from(code),
            reason: reason.into(),
        }));
        // Let an identified client answer the close briefly; skip the wait on
        // shutdown, auth failure, oversized frames, or unauthenticated peers.
        let wait = identified
            && !shared.stop.load(Ordering::SeqCst)
            && !matches!(code, 1001 | 1009 | close::AUTHENTICATION_FAILED);
        if wait {
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline && !shared.stop.load(Ordering::SeqCst) {
                match ws.read() {
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(e)) if would_block(&e) => {}
                    Err(_) => break,
                }
            }
        }
    }
    let _ = ws.get_ref().tcp.shutdown(std::net::Shutdown::Both);
}

/// Say in the engine's log that a web page was refused (a page can retry
/// in a loop, so at most one line per 10 s, counting the rest).
fn log_refused_origin(shared: &Shared, peer: SocketAddr, origin: &str) {
    let mut last = lock(&shared.origin_log);
    if last.0.is_some_and(|at| at.elapsed() < ORIGIN_LOG_EVERY) {
        last.1 += 1;
        return;
    }
    let others = std::mem::take(&mut last.1);
    *last = (Some(Instant::now()), 0);
    drop(last);
    // The page chose the header: quoted and cut short.
    let origin: String = origin.chars().take(200).collect();
    let mut line = format!(
        "isocastd: obs-websocket refused a web page's connection from {peer} (Origin {origin:?}): \
         it has no password, so browsers may not connect"
    );
    if others > 0 {
        line.push_str(&format!(" ({others} more refused since the last line)"));
    }
    shared.engine.log(&line);
}

fn would_block(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

/// Whether the peer has closed (FIN) or reset the TCP socket, without
/// consuming queued bytes (a pipelined frame leaves this `false`).
fn peer_gone(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return true;
    }
    let mut byte = [0u8; 1];
    let gone = match stream.peek(&mut byte) {
        Ok(0) => true,
        Ok(_) => false,
        Err(err) => !would_block(&err),
    };
    let _ = stream.set_nonblocking(false);
    gone
}

/// Exact JSON-encoded byte length of `value` without allocating.
fn json_size(value: &Value) -> usize {
    struct Count(usize);
    impl io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}

impl Session<'_> {
    fn ctx(&self) -> Ctx<'_> {
        Ctx {
            shared: self.shared,
            peer: self.peer,
            stats: &self.stats,
        }
    }

    /// Serve the client until it leaves (`Ok`) or must be closed (`Err`).
    fn serve(&mut self, ws: &mut WebSocket<Conn>, connected: Instant) -> Result<(), End> {
        let mut hello = json!({
            "obsWebSocketVersion": OBS_WEBSOCKET_VERSION,
            "rpcVersion": RPC_VERSION,
        });
        if self.shared.password.is_some() {
            let challenge = crate::random_base64(32)
                .map_err(|_| closing(close::UNKNOWN_REASON, "no randomness for the challenge"))?;
            hello["authentication"] = json!({ "challenge": challenge, "salt": self.shared.salt });
            self.challenge = Some(challenge);
        }
        self.send(ws, op::HELLO, hello)?;
        loop {
            if self.shared.stop.load(Ordering::SeqCst) {
                if self.identified && self.subscriptions & sub::GENERAL != 0 {
                    let _ = self.send(
                        ws,
                        op::EVENT,
                        json!({ "eventType": "ExitStarted", "eventIntent": sub::GENERAL }),
                    );
                }
                return Err(closing(1001, "Isocast's obs-websocket server is stopping"));
            }
            // Clients that never identify are let go.
            if !self.identified && connected.elapsed() > IDENTIFY_TIMEOUT {
                return Err(closing(
                    close::NOT_IDENTIFIED,
                    "You did not identify in time.",
                ));
            }
            match ws.read() {
                Ok(Message::Text(text)) => {
                    if self.msgpack {
                        return Err(closing(
                            close::MESSAGE_DECODE_ERROR,
                            "Expected a binary MessagePack frame.",
                        ));
                    }
                    self.handle_payload(ws, Payload::Json(text.as_str()))?;
                }
                Ok(Message::Binary(bytes)) => {
                    if !self.msgpack {
                        return Err(closing(
                            close::MESSAGE_DECODE_ERROR,
                            "Expected a text JSON frame.",
                        ));
                    }
                    self.handle_payload(ws, Payload::MsgPack(&bytes))?;
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e)) if would_block(&e) => {}
                Err(tungstenite::Error::Capacity(_)) => {
                    return Err(closing(1009, "Message exceeds the maximum allowed size."));
                }
                Err(_) => return Ok(()),
            }
            if self.identified {
                self.pump(ws)?;
            }
        }
    }

    fn handle_payload(
        &mut self,
        ws: &mut WebSocket<Conn>,
        payload: Payload<'_>,
    ) -> Result<(), End> {
        self.stats.incoming.fetch_add(1, Ordering::Relaxed);
        let replies = if self.identified {
            let message: Value = payload.decode(MAX_MSGPACK_DEPTH)?;
            self.message(&ws.get_ref().tcp, &message)?
        } else {
            let message: PreAuthMessage = payload.decode(MAX_PREAUTH_DEPTH)?;
            let reply = self.identify(message)?;
            ws.set_config(|cfg| {
                cfg.max_message_size = Some(MAX_MESSAGE);
                cfg.max_frame_size = Some(MAX_MESSAGE);
            });
            vec![reply]
        };
        for (op, data) in replies {
            self.send(ws, op, data)?;
        }
        Ok(())
    }

    fn send(&self, ws: &mut WebSocket<Conn>, op: u64, data: Value) -> Result<(), End> {
        let message = json!({ "op": op, "d": data });
        let message = if self.msgpack {
            match rmp_serde::to_vec_named(&message) {
                Ok(bytes) => Message::binary(bytes),
                Err(_) => return Err(closing(close::UNKNOWN_REASON, "could not encode a message")),
            }
        } else {
            Message::text(message.to_string())
        };
        match ws.send(message) {
            Ok(()) => {
                self.stats.outgoing.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            // The client is gone or not reading: nothing more to say.
            Err(_) => Err(End::Gone),
        }
    }

    /// Pass on the events that came since last time.
    fn pump(&mut self, ws: &mut WebSocket<Conn>) -> Result<(), End> {
        let mut queued = Vec::new();
        let mut lost = false;
        while queued.len() < PUMP_BATCH {
            let Some(bytes) = self.carried.pop_front() else {
                break;
            };
            if let Ok(note) = serde_json::from_slice::<isocast_protocol::api::Notification>(&bytes)
            {
                queued.push(note.params);
            }
        }
        if let Some(watching) = &self.watching {
            while queued.len() < PUMP_BATCH {
                match watching.events.try_recv() {
                    Ok(bytes) => {
                        if let Ok(note) =
                            serde_json::from_slice::<isocast_protocol::api::Notification>(&bytes)
                        {
                            queued.push(note.params);
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        lost = true;
                        break;
                    }
                }
            }
        }
        let mut out = Vec::new();
        let ctx = Ctx {
            shared: self.shared,
            peer: self.peer,
            stats: &self.stats,
        };
        if let Some(tracker) = self.tracker.as_mut() {
            // One read of the setup covers every setup_changed queued (a
            // canvas drag sends many a second): it reads the newest
            // setup, so the later ones would find nothing new (#74).
            // Leave a failed read for the next pump, not every notification
            // in this one. A dropped watch gets its own resync below.
            let mut compared = false;
            for event in queued {
                if matches!(event, Event::SetupChanged { .. }) {
                    if compared {
                        continue;
                    }
                    compared = true;
                }
                out.extend(tracker.translate(&ctx, event));
            }
            if !compared && !lost && tracker.setup_stale() {
                out.extend(tracker.retry_setup(&ctx));
            }
        }
        if lost {
            // It fell behind and was dropped: watch again, and send what
            // changed meanwhile.
            self.watching = Some(self.shared.engine.watch(events::kinds(
                self.subscriptions & sub::INPUT_VOLUME_METERS != 0,
            )));
            if let Some(tracker) = self.tracker.as_mut() {
                out.extend(tracker.resync(&ctx));
            }
        }
        if let Some(custom) = &self.custom {
            let wanted = self.subscriptions & sub::GENERAL != 0;
            for _ in 0..PUMP_BATCH {
                let Ok(data) = custom.rx.try_recv() else {
                    break;
                };
                if wanted && data.is_object() {
                    out.push(events::ObsEvent {
                        subscription: sub::GENERAL,
                        kind: "CustomEvent",
                        data: Arc::unwrap_or_clone(data),
                    });
                }
            }
        }
        for event in out {
            if self.subscriptions & event.subscription == 0 {
                continue;
            }
            let mut data = json!({ "eventType": event.kind, "eventIntent": event.subscription });
            if !event.data.is_null() {
                data["eventData"] = event.data;
            }
            self.send(ws, op::EVENT, data)?;
        }
        Ok(())
    }

    /// What the session's events start from. Reading the setup and status
    /// can fail while isocastd is busy or stopping: try again briefly,
    /// then close rather than run without events (#74).
    fn start_tracker(&self) -> Result<Tracker, End> {
        for attempt in 1..=TRACKER_TRIES {
            if let Some(tracker) = Tracker::new(&self.ctx()) {
                return Ok(tracker);
            }
            if attempt < TRACKER_TRIES {
                std::thread::sleep(Duration::from_millis(50 * u64::from(attempt)));
            }
        }
        Err(closing(
            close::UNKNOWN_REASON,
            "Isocast could not read its setup and status to follow events; connect again.",
        ))
    }

    fn watch(&mut self) {
        let meters = self.subscriptions & sub::INPUT_VOLUME_METERS != 0;
        // Watch again before letting the old watch go, and keep what was
        // still queued on it: a change made just before a `Reidentify`
        // must not be lost.
        let new = self.shared.engine.watch(events::kinds(meters));
        if let Some(old) = self.watching.replace(new) {
            for bytes in old.events.try_iter() {
                if self.carried.len() >= PUMP_BATCH {
                    self.carried.pop_front();
                }
                self.carried.push_back(bytes);
            }
        }
    }

    /// Handle the pre-authentication `Identify` message (decoded into a typed
    /// struct so unauthenticated peers cannot allocate arbitrary `Value` trees).
    fn identify(&mut self, message: PreAuthMessage) -> Result<(u64, Value), End> {
        let op = match message.op {
            None => {
                return Err(closing(
                    close::MISSING_DATA_FIELD,
                    "Your request is missing an `op`.",
                ));
            }
            Some(PreAuthField::U64(n)) => n,
            Some(_) => {
                return Err(closing(
                    close::INVALID_DATA_FIELD_TYPE,
                    "Your `op` is not a number.",
                ));
            }
        };
        let data = match message.d {
            None => {
                return Err(closing(
                    close::MISSING_DATA_FIELD,
                    "Your request is missing a `d`.",
                ));
            }
            Some(PreAuthData::Object(data)) => data,
            Some(PreAuthData::Other) => {
                return Err(closing(
                    close::INVALID_DATA_FIELD_TYPE,
                    "Your `d` is not an object.",
                ));
            }
        };
        if op != op::IDENTIFY {
            return Err(closing(
                close::NOT_IDENTIFIED,
                "You must identify before you can send other messages.",
            ));
        }
        let rpc = match data.rpc_version {
            None => {
                return Err(closing(
                    close::MISSING_DATA_FIELD,
                    "You must specify an `rpcVersion`.",
                ));
            }
            Some(PreAuthField::U64(n)) => n,
            Some(_) => {
                return Err(closing(
                    close::INVALID_DATA_FIELD_TYPE,
                    "Your `rpcVersion` is not a number.",
                ));
            }
        };
        if rpc != u64::from(RPC_VERSION) {
            return Err(closing(
                close::UNSUPPORTED_RPC_VERSION,
                format!("Your requested RPC version is not supported. Supported: {RPC_VERSION}."),
            ));
        }
        if let (Some(password), Some(challenge)) = (&self.shared.password, &self.challenge) {
            // An address that got the password wrong too often waits before
            // its next try is even checked. The try is counted under the same
            // lock, so tries on many connections at once are counted too.
            let ip = self.peer.ip();
            let admitted =
                lock(&self.shared.auth_limit).attempt(ip, self.has_origin, Instant::now());
            let ticket = match admitted {
                Ok(ticket) => ticket,
                Err(wait) => {
                    return Err(closing(
                        close::AUTHENTICATION_FAILED,
                        format!(
                            "Too many failed authentication attempts; try again in {} s.",
                            wait.as_secs_f64().ceil() as u64
                        ),
                    ));
                }
            };
            let expected = crate::authentication(password, &self.shared.salt, challenge);
            let good = matches!(
                &data.authentication,
                Some(PreAuthField::Str(g)) if constant_time_eq(g.as_bytes(), expected.as_bytes())
            );
            lock(&self.shared.auth_limit).finish(ticket, good, Instant::now());
            if !good {
                self.shared.engine.log(&format!(
                    "isocastd: obs-websocket: wrong password from {}",
                    self.peer
                ));
                return Err(closing(
                    close::AUTHENTICATION_FAILED,
                    if data.authentication.is_none() {
                        "Your payload's data is missing an `authentication` string, however authentication is required."
                    } else {
                        "Authentication failed."
                    },
                ));
            }
        }
        self.subscriptions = match data.event_subscriptions {
            None | Some(PreAuthField::Null) => sub::ALL,
            Some(PreAuthField::U64(n)) => n as u32,
            Some(_) => {
                return Err(closing(
                    close::INVALID_DATA_FIELD_TYPE,
                    "Your `eventSubscriptions` is not a number.",
                ));
            }
        };
        // Queue changes made while the initial snapshot is read.
        self.watch();
        self.tracker = Some(self.start_tracker()?);
        self.identified = true;
        self.unauth.take();
        self.custom = Some(CustomInbox::subscribe(self.shared));
        Ok((
            op::IDENTIFIED,
            json!({ "negotiatedRpcVersion": RPC_VERSION }),
        ))
    }

    /// Handle one message from an identified client; the replies to send, or
    /// why to close.
    fn message(&mut self, stream: &TcpStream, message: &Value) -> Result<Vec<(u64, Value)>, End> {
        let Some(op) = message.get("op") else {
            return Err(closing(
                close::MISSING_DATA_FIELD,
                "Your request is missing an `op`.",
            ));
        };
        let Some(op) = op.as_u64() else {
            return Err(closing(
                close::INVALID_DATA_FIELD_TYPE,
                "Your `op` is not a number.",
            ));
        };
        let Some(data) = message.get("d") else {
            return Err(closing(
                close::MISSING_DATA_FIELD,
                "Your request is missing a `d`.",
            ));
        };
        if !data.is_object() {
            return Err(closing(
                close::INVALID_DATA_FIELD_TYPE,
                "Your `d` is not an object.",
            ));
        }
        match op {
            op::IDENTIFY => Err(closing(
                close::ALREADY_IDENTIFIED,
                "You are already identified with the obs-websocket server.",
            )),
            op::REIDENTIFY => {
                let meters = self.subscriptions & sub::INPUT_VOLUME_METERS;
                if let Some(subs) = subscriptions(data)? {
                    self.subscriptions = subs;
                }
                if self.subscriptions & sub::INPUT_VOLUME_METERS != meters {
                    self.watch();
                }
                Ok(vec![(
                    op::IDENTIFIED,
                    json!({ "negotiatedRpcVersion": RPC_VERSION }),
                )])
            }
            op::REQUEST => {
                let Some(id) = data.get("requestId") else {
                    return Err(closing(
                        close::MISSING_DATA_FIELD,
                        "Your payload data is missing a `requestId`.",
                    ));
                };
                let Some(kind) = data.get("requestType") else {
                    return Err(closing(
                        close::MISSING_DATA_FIELD,
                        "Your payload's data is missing an `requestType`.",
                    ));
                };
                let Some(kind) = kind.as_str() else {
                    return Err(closing(
                        close::INVALID_DATA_FIELD_TYPE,
                        "Your `requestType` is not a string.",
                    ));
                };
                let mut sleep_budget = requests::MAX_SLEEP;
                let mut result = self.request(
                    stream,
                    kind,
                    data.get("requestData"),
                    None,
                    &mut sleep_budget,
                );
                result["requestId"] = id.clone();
                Ok(vec![(op::REQUEST_RESPONSE, result)])
            }
            op::REQUEST_BATCH => {
                let Some(id) = data.get("requestId") else {
                    return Err(closing(
                        close::MISSING_DATA_FIELD,
                        "Your payload data is missing a `requestId`.",
                    ));
                };
                let execution = match data.get("executionType").filter(|v| !v.is_null()) {
                    None => 0,
                    Some(v) => match v.as_i64() {
                        Some(n @ 0..=2) => n,
                        Some(_) => {
                            return Err(closing(
                                close::INVALID_DATA_FIELD_VALUE,
                                "Your `executionType` has an invalid value.",
                            ));
                        }
                        None => {
                            return Err(closing(
                                close::INVALID_DATA_FIELD_TYPE,
                                "Your `executionType` is not a number.",
                            ));
                        }
                    },
                };
                if execution == 2 && data.get("variables").is_some_and(|v| !v.is_null()) {
                    return Err(closing(
                        close::UNSUPPORTED_FEATURE,
                        "Variables are not supported in Parallel mode.",
                    ));
                }
                let halt = match data.get("haltOnFailure").filter(|v| !v.is_null()) {
                    None => false,
                    Some(Value::Bool(b)) => *b,
                    Some(_) => {
                        return Err(closing(
                            close::INVALID_DATA_FIELD_TYPE,
                            "Your `haltOnFailure` is not a boolean.",
                        ));
                    }
                };
                let Some(requests) = data.get("requests") else {
                    return Err(closing(
                        close::MISSING_DATA_FIELD,
                        "Your payload data is missing a `requests`.",
                    ));
                };
                let Some(requests) = requests.as_array() else {
                    return Err(closing(
                        close::INVALID_DATA_FIELD_TYPE,
                        "Your `requests` is not an array.",
                    ));
                };
                if requests.len() > MAX_BATCH_REQUESTS {
                    return Err(closing(
                        close::INVALID_DATA_FIELD_VALUE,
                        format!(
                            "Request batch has {} requests; the limit is {MAX_BATCH_REQUESTS}.",
                            requests.len()
                        ),
                    ));
                }
                // Parallel batches run in order too: nothing promises an
                // order, so in order is a valid one.
                let mut results = Vec::with_capacity(requests.len());
                let mut response_bytes = json_size(id);
                let mut sleep_budget = requests::MAX_SLEEP;
                for request in requests {
                    if self.shared.stop.load(Ordering::SeqCst) {
                        return Err(closing(1001, "Isocast's obs-websocket server is stopping"));
                    }
                    if peer_gone(stream) {
                        return Err(End::Gone);
                    }
                    let kind = request
                        .get("requestType")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let mut result = self.request(
                        stream,
                        kind,
                        request.get("requestData"),
                        Some(execution),
                        &mut sleep_budget,
                    );
                    if kind == "Sleep" {
                        if self.shared.stop.load(Ordering::SeqCst) {
                            return Err(closing(
                                1001,
                                "Isocast's obs-websocket server is stopping",
                            ));
                        }
                        if peer_gone(stream) {
                            return Err(End::Gone);
                        }
                    }
                    if let Some(id) = request.get("requestId") {
                        result["requestId"] = id.clone();
                    }
                    response_bytes = response_bytes.saturating_add(json_size(&result));
                    if response_bytes > MAX_BATCH_RESPONSE_BYTES {
                        return Err(closing(
                            1009,
                            "Request batch response exceeds the 16 MiB limit.",
                        ));
                    }
                    let failed = result["requestStatus"]["result"] != json!(true);
                    results.push(result);
                    if failed && halt {
                        break;
                    }
                }
                Ok(vec![(
                    op::REQUEST_BATCH_RESPONSE,
                    json!({ "requestId": id, "results": results }),
                )])
            }
            op::HELLO
            | op::IDENTIFIED
            | op::EVENT
            | op::REQUEST_RESPONSE
            | op::REQUEST_BATCH_RESPONSE => Err(closing(
                close::UNKNOWN_OP_CODE,
                format!("Unknown OpCode: {op}"),
            )),
            other => Err(closing(
                close::UNKNOWN_OP_CODE,
                format!("Unknown OpCode: {other}"),
            )),
        }
    }

    /// Run one request: its RequestResponse fields (without the id).
    fn request(
        &self,
        stream: &TcpStream,
        kind: &str,
        data: Option<&Value>,
        execution: Option<i64>,
        sleep_budget: &mut Duration,
    ) -> Value {
        let empty = json!({});
        let data = data.filter(|d| d.is_object()).unwrap_or(&empty);
        let answer = if kind == "Sleep" {
            requests::sleep(&self.ctx(), data, execution, sleep_budget, || {
                peer_gone(stream)
            })
        } else {
            requests::handle(&self.ctx(), kind, data)
        };
        let mut out = json!({ "requestType": kind });
        match answer {
            Ok(response) => {
                out["requestStatus"] = json!({ "result": true, "code": code::SUCCESS });
                if response.is_object() {
                    out["responseData"] = response;
                }
            }
            Err(fail) => {
                out["requestStatus"] =
                    json!({ "result": false, "code": fail.code, "comment": fail.comment });
            }
        }
        out
    }
}

fn subscriptions(data: &Value) -> Result<Option<u32>, End> {
    match data.get("eventSubscriptions").filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => v.as_u64().map(|n| Some(n as u32)).ok_or_else(|| {
            closing(
                close::INVALID_DATA_FIELD_TYPE,
                "Your `eventSubscriptions` is not a number.",
            )
        }),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

enum Payload<'a> {
    Json(&'a str),
    MsgPack(&'a [u8]),
}

impl<'a> Payload<'a> {
    fn decode<T: Deserialize<'a>>(self, msgpack_depth: usize) -> Result<T, End> {
        match self {
            Self::Json(text) => serde_json::from_str(text).map_err(|e| {
                closing(
                    close::MESSAGE_DECODE_ERROR,
                    format!("Unable to decode JSON: {e}"),
                )
            }),
            Self::MsgPack(bytes) => {
                let mut de = rmp_serde::Deserializer::from_read_ref(bytes);
                de.set_max_depth(msgpack_depth);
                T::deserialize(&mut de).map_err(|e| {
                    closing(
                        close::MESSAGE_DECODE_ERROR,
                        format!("Unable to decode MessagePack: {e}"),
                    )
                })
            }
        }
    }
}

/// Typed pre-auth envelope so unauthenticated frames never allocate arbitrary
/// `serde_json::Value` trees while preserving v5's 4003/4004/4007 close codes.
#[derive(Default)]
struct PreAuthMessage {
    op: Option<PreAuthField>,
    d: Option<PreAuthData>,
}

#[derive(Default)]
struct IdentifyData {
    rpc_version: Option<PreAuthField>,
    authentication: Option<PreAuthField>,
    event_subscriptions: Option<PreAuthField>,
}

enum PreAuthData {
    Object(IdentifyData),
    Other,
}

enum PreAuthField {
    U64(u64),
    Str(String),
    Null,
    Other,
}

enum PreAuthKey {
    Op,
    D,
    RpcVersion,
    Authentication,
    EventSubscriptions,
    Other,
}

fn drain_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<(), A::Error> {
    while seq.next_element::<de::IgnoredAny>()?.is_some() {}
    Ok(())
}

fn drain_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<(), A::Error> {
    while map
        .next_entry::<de::IgnoredAny, de::IgnoredAny>()?
        .is_some()
    {}
    Ok(())
}

impl<'de> Deserialize<'de> for PreAuthKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl de::Visitor<'_> for KeyVisitor {
            type Value = PreAuthKey;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a field name")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(match v {
                    "op" => PreAuthKey::Op,
                    "d" => PreAuthKey::D,
                    "rpcVersion" => PreAuthKey::RpcVersion,
                    "authentication" => PreAuthKey::Authentication,
                    "eventSubscriptions" => PreAuthKey::EventSubscriptions,
                    _ => PreAuthKey::Other,
                })
            }
        }
        deserializer.deserialize_str(KeyVisitor)
    }
}

impl<'de> Deserialize<'de> for PreAuthMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MessageVisitor;
        impl<'de> de::Visitor<'de> for MessageVisitor {
            type Value = PreAuthMessage;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an obs-websocket message object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = PreAuthMessage::default();
                while let Some(key) = map.next_key::<PreAuthKey>()? {
                    match key {
                        PreAuthKey::Op => out.op = Some(map.next_value()?),
                        PreAuthKey::D => out.d = Some(map.next_value()?),
                        _ => {
                            map.next_value::<de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_map(MessageVisitor)
    }
}

impl<'de> Deserialize<'de> for PreAuthData {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DataVisitor;
        impl<'de> de::Visitor<'de> for DataVisitor {
            type Value = PreAuthData;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an Identify data object")
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(PreAuthData::Other)
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(PreAuthData::Other)
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(PreAuthData::Other)
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(PreAuthData::Other)
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(PreAuthData::Other)
            }
            fn visit_bytes<E: de::Error>(self, _: &[u8]) -> Result<Self::Value, E> {
                Ok(PreAuthData::Other)
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(PreAuthData::Other)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(PreAuthData::Other)
            }
            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
                d.deserialize_any(self)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                drain_seq(seq)?;
                Ok(PreAuthData::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = IdentifyData::default();
                while let Some(key) = map.next_key::<PreAuthKey>()? {
                    match key {
                        PreAuthKey::RpcVersion => out.rpc_version = Some(map.next_value()?),
                        PreAuthKey::Authentication => out.authentication = Some(map.next_value()?),
                        PreAuthKey::EventSubscriptions => {
                            out.event_subscriptions = Some(map.next_value()?);
                        }
                        _ => {
                            map.next_value::<de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(PreAuthData::Object(out))
            }
        }
        deserializer.deserialize_any(DataVisitor)
    }
}

impl<'de> Deserialize<'de> for PreAuthField {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldVisitor;
        impl<'de> de::Visitor<'de> for FieldVisitor {
            type Value = PreAuthField;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a pre-auth field value")
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(PreAuthField::Other)
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(u64::try_from(v).map_or(PreAuthField::Other, PreAuthField::U64))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(PreAuthField::U64(v))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(PreAuthField::Other)
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(PreAuthField::Str(v.to_owned()))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(PreAuthField::Str(v))
            }
            fn visit_bytes<E: de::Error>(self, _: &[u8]) -> Result<Self::Value, E> {
                Ok(PreAuthField::Other)
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(PreAuthField::Null)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(PreAuthField::Null)
            }
            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
                d.deserialize_any(self)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                drain_seq(seq)?;
                Ok(PreAuthField::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                drain_map(map)?;
                Ok(PreAuthField::Other)
            }
        }
        deserializer.deserialize_any(FieldVisitor)
    }
}
