//! A publishing RTMP client, written from Adobe's public "Real-Time
//! Messaging Protocol (RTMP) specification" (1.0): the handshake, the chunk
//! stream both ways, protocol control messages, and the NetConnection and
//! NetStream commands a live encoder sends (`connect`, `releaseStream`,
//! `FCPublish`, `createStream`, `publish`). RTMPS is the same over TLS.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use isocast_protocol::stream::ServerUrl;

use super::amf::{self, Amf};

/// The chunk size this client sends with (the spec's default is 128).
const CHUNK_SIZE: usize = 4096;
/// The acknowledgement window this client asks the server to use.
const WINDOW: u32 = 2_500_000;
/// RTMP version 3, the only one.
const VERSION: u8 = 3;
const HANDSHAKE_SIZE: usize = 1536;
/// How long one write may block before the connection counts as lost.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long each goodbye command in `close` may block on a stalled peer.
const CLOSE_WRITE_TIMEOUT: Duration = Duration::from_millis(250);
/// The longest one read waits while connecting, so a stop is noticed.
const READ_SLICE: Duration = Duration::from_millis(100);
/// Bounds on inbound RTMP chunk framing so a peer cannot exhaust memory or CPU.
const MIN_CHUNK_SIZE: usize = 128;
const MAX_CHUNK_SIZE: usize = 1024 * 1024;
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
const MAX_IN_FLIGHT_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHUNK_STREAMS: usize = 64;
/// Largest payload length an RTMP 24-bit message header can encode.
const MAX_U24: usize = 0xff_ffff;
/// Cap one `poll()` call so a trickling or flooding peer cannot stall sending.
const POLL_MAX_READS: usize = 16;
const POLL_MAX_BYTES: usize = 64 * 1024;

// Chunk streams: 2 is reserved for protocol control; the rest are ours.
const CONTROL_CSID: u32 = 2;
const COMMAND_CSID: u32 = 3;
const STREAM_CSID: u32 = 4;
const AUDIO_CSID: u32 = 5;
const VIDEO_CSID: u32 = 6;

// Message types.
const SET_CHUNK_SIZE: u8 = 1;
const ABORT: u8 = 2;
const ACKNOWLEDGEMENT: u8 = 3;
const USER_CONTROL: u8 = 4;
const WINDOW_ACK_SIZE: u8 = 5;
const SET_PEER_BANDWIDTH: u8 = 6;
const AUDIO: u8 = 8;
const VIDEO: u8 = 9;
const DATA_AMF0: u8 = 18;
const COMMAND_AMF0: u8 = 20;

// User control events.
const PING_REQUEST: u16 = 6;
const PING_RESPONSE: u16 = 7;

/// A trusted extra certificate authority for RTMPS, for testing against a
/// local server with its own certificate. It only adds trust; the system's
/// roots and every other check stay as they are.
pub const CA_FILE_ENV: &str = "ISOCAST_STREAM_CA_FILE";

/// The server answered and explicitly refused the connection or publish
/// (bad stream key, stream not allowed, unauthorized), rather than a
/// network or transport failure.
#[derive(Debug)]
pub(crate) struct ServerRefused(pub String);

impl std::fmt::Display for ServerRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ServerRefused {}

/// Whether `err` came from an explicit server refusal (rejected key,
/// disallowed stream, or RTMP `_error`).
pub(crate) fn is_server_refused(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.is::<ServerRefused>())
}

/// Replace `key` (and its prefix before `?`) in `err`, preserving
/// [`ServerRefused`] classification when the message changes.
pub(super) fn redact_error(err: anyhow::Error, key: &str) -> anyhow::Error {
    let raw = format!("{err:#}");
    let clean = super::redact(&raw, key);
    if clean == raw {
        return err;
    }
    if is_server_refused(&err) {
        ServerRefused(clean).into()
    } else {
        anyhow!(clean)
    }
}

/// Retries `EINTR` before it reaches `native-tls` backends (SecureTransport
/// and OpenSSL treat an interrupted read or write as a fatal failure).
#[derive(Debug)]
struct RetryTcp(TcpStream);

impl Read for RetryTcp {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.0.read(buf) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
}

impl Write for RetryTcp {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            match self.0.write(buf) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        loop {
            match self.0.flush() {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
}

/// TCP, or TLS over TCP for RTMPS.
enum Transport {
    Plain(TcpStream),
    Tls(Box<native_tls::TlsStream<RetryTcp>>),
}

impl Transport {
    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(tcp) => tcp,
            Self::Tls(tls) => &tls.get_ref().0,
        }
    }
}

/// Switches the socket to non-blocking strictly around one `read`, restoring
/// blocking mode before any later write (including on unwind).
struct BlockingGuard<'a> {
    transport: &'a mut Transport,
    restored: bool,
}

impl<'a> BlockingGuard<'a> {
    fn read_nonblocking(transport: &'a mut Transport, buf: &mut [u8]) -> io::Result<usize> {
        transport.tcp().set_nonblocking(true)?;
        let mut guard = Self {
            transport,
            restored: false,
        };
        let result = guard.transport.read(buf);
        let restore = guard.transport.tcp().set_nonblocking(false);
        guard.restored = true;
        restore?;
        result
    }
}

impl Drop for BlockingGuard<'_> {
    fn drop(&mut self) {
        if !self.restored {
            let _ = self.transport.tcp().set_nonblocking(false);
        }
    }
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.read(buf),
            Self::Tls(tls) => tls.read(buf),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.write(buf),
            Self::Tls(tls) => tls.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(tcp) => tcp.flush(),
            Self::Tls(tls) => tls.flush(),
        }
    }
}

/// A connection publishing one live stream.
pub(crate) struct Connection {
    transport: Transport,
    reader: ChunkReader,
    /// Kept solely to redact the stream key if the server echoes it in errors.
    key: String,
    /// The message stream `createStream` gave us.
    stream_id: u32,
    next_transaction: f64,
    /// Bytes received, and the count last acknowledged.
    received: u64,
    acknowledged: u64,
    /// How often the server wants acknowledgements, in bytes.
    server_window: Option<u32>,
    /// The acknowledgement window we want from the server, and the last sent.
    our_window: u32,
    sent_window: Option<u32>,
    /// Last `(timestamp, stream_id)` sent on outgoing media chunk streams.
    last_sent: [Option<(u32, u32)>; 7],
    /// Bytes written to the socket, protocol included.
    pub(crate) bytes_sent: u64,
    /// None when the server did not advertise the enhancement.
    pub(super) multitrack: Option<bool>,
    /// The server's first and latest acknowledgement (when, and its byte
    /// count), for the upload test.
    acks: Option<((Instant, u32), (Instant, u32))>,
}

/// When waiting for the server while connecting ends: at the deadline, or
/// as soon as the stream is stopped.
#[derive(Clone, Copy)]
struct Until<'a> {
    deadline: Instant,
    stop: &'a AtomicBool,
}

impl Until<'_> {
    /// Time left before the deadline, or why waiting is over.
    fn remaining(&self) -> Result<Duration> {
        if self.stop.load(Ordering::SeqCst) {
            bail!("the stream was stopped while connecting");
        }
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("the server didn't answer in time");
        }
        Ok(remaining)
    }

    /// How long the next read may wait, or why waiting is over.
    fn next_wait(&self) -> Result<Duration> {
        Ok(self.remaining()?.min(READ_SLICE))
    }
}

/// A message read off the chunk stream.
#[derive(Debug)]
struct Message {
    csid: u32,
    stream: u32,
    type_id: u8,
    payload: Vec<u8>,
}

impl Connection {
    fn new(transport: Transport, key: &str) -> Self {
        Self {
            transport,
            reader: ChunkReader::default(),
            key: key.to_string(),
            stream_id: 0,
            next_transaction: 1.0,
            received: 0,
            acknowledged: 0,
            server_window: None,
            our_window: WINDOW,
            sent_window: None,
            last_sent: [None; 7],
            bytes_sent: 0,
            multitrack: None,
            acks: None,
        }
    }

    fn describe(&self, values: &[Amf]) -> String {
        super::redact(&describe(values), &self.key)
    }

    fn set_write_budget(&self, until: Until) -> Result<()> {
        self.transport
            .tcp()
            .set_write_timeout(Some(until.remaining()?))?;
        Ok(())
    }

    /// Connect to `server` and start publishing the stream named `key`,
    /// within `timeout`, giving up early once `stop` is set. Errors never
    /// contain the key.
    pub(crate) fn publish(
        server: &ServerUrl,
        key: &str,
        timeout: Duration,
        stop: &AtomicBool,
        vod: bool,
    ) -> Result<Self> {
        Self::publish_inner(server, key, timeout, stop, vod).map_err(|err| redact_error(err, key))
    }

    fn publish_inner(
        server: &ServerUrl,
        key: &str,
        timeout: Duration,
        stop: &AtomicBool,
        vod: bool,
    ) -> Result<Self> {
        let until = Until {
            deadline: Instant::now() + timeout,
            stop,
        };
        let began = Instant::now();
        let transport = open(server, until)?;
        isocast_diagnostics::debug!("rtmp: connected in {:?}", began.elapsed());
        let mut connection = Self::new(transport, key);
        // Bound handshake and command writes by the remaining connect budget,
        // not a 100 ms read slice or a fresh live-media write timeout.
        connection.handshake(until).context("RTMP handshake")?;
        connection.set_write_budget(until)?;
        connection.send_control(SET_CHUNK_SIZE, &(CHUNK_SIZE as u32).to_be_bytes())?;
        connection.start(server, key, until, vod)?;
        until.remaining()?;
        connection
            .transport
            .tcp()
            .set_write_timeout(Some(WRITE_TIMEOUT))?;
        // `poll()` reads non-blocking; keep a bounded timeout for any read a
        // TLS backend may perform inside a blocking write.
        connection
            .transport
            .tcp()
            .set_read_timeout(Some(WRITE_TIMEOUT))?;
        isocast_diagnostics::debug!("rtmp: publishing after {:?}", began.elapsed());
        Ok(connection)
    }

    /// C0+C1 out, S0+S1 in, C2 (an echo of S1) out, S2 in. A zero version
    /// field in C1 asks for the plain handshake.
    fn handshake(&mut self, until: Until) -> Result<()> {
        let mut hello = vec![VERSION];
        hello.extend_from_slice(&[0; 8]);
        hello.extend(random_bytes(HANDSHAKE_SIZE - 8));
        self.set_write_budget(until)?;
        self.write_all(&hello)?;
        let mut reply = vec![0; 1 + HANDSHAKE_SIZE];
        self.read_exact(&mut reply, until)?;
        if reply[0] != VERSION {
            bail!(
                "the server answered with RTMP version {} instead of {VERSION}; is this an RTMP \
                 server?",
                reply[0]
            );
        }
        let echo = reply[1..].to_vec();
        self.set_write_budget(until)?;
        self.write_all(&echo)?;
        let mut s2 = vec![0; HANDSHAKE_SIZE];
        self.read_exact(&mut s2, until)?;
        Ok(())
    }

    /// `connect`, then `releaseStream`, `FCPublish`, `createStream` and
    /// `publish`, waiting for the server's answers.
    fn start(&mut self, server: &ServerUrl, key: &str, until: Until, vod: bool) -> Result<()> {
        self.set_write_budget(until)?;
        let connect = self.command("connect", &[connect_properties(server, vod)], 0)?;
        let reply = self.wait_for_result(connect, until).context("connect")?;
        if vod {
            self.multitrack = multitrack_support(&reply);
        }
        if let Some(code) = info(&reply)
            .and_then(|i| i.get("code"))
            .and_then(Amf::as_str)
            && code != "NetConnection.Connect.Success"
        {
            return Err(ServerRefused(format!(
                "the server refused the connection: {}",
                self.describe(&reply)
            ))
            .into());
        }
        self.set_write_budget(until)?;
        let release = self.command("releaseStream", &[Amf::Null, Amf::string(key)], 0)?;
        let fc_publish = self.command("FCPublish", &[Amf::Null, Amf::string(key)], 0)?;
        let create = self.command("createStream", &[Amf::Null], 0)?;
        let reply = self
            .wait_for_result(create, until)
            .context("createStream")?;
        self.stream_id = parse_stream_id(&reply)?;
        let stream = self.stream_id;
        self.set_write_budget(until)?;
        // RTMP 1.0 §7.2.2.6 fixes `publish`'s transaction ID to 0.
        self.command_with_id(
            "publish",
            0.0,
            &[Amf::Null, Amf::string(key), Amf::string("live")],
            stream,
        )?;
        loop {
            let values = self.next_command(until).context("publish")?;
            let name = values.first().and_then(Amf::as_str).unwrap_or_default();
            let id = values.get(1).and_then(Amf::as_f64);
            let info = info(&values);
            let code = info
                .and_then(|i| i.get("code"))
                .and_then(Amf::as_str)
                .unwrap_or_default();
            let level = info
                .and_then(|i| i.get("level"))
                .and_then(Amf::as_str)
                .unwrap_or_default();
            match name {
                "onStatus" if code == "NetStream.Publish.Start" => return Ok(()),
                "onStatus"
                    if level == "error" || code.contains("Fail") || is_refusal_code(code) =>
                {
                    return Err(ServerRefused(format!(
                        "the server refused to publish: {}; check the stream key",
                        self.describe(&values)
                    ))
                    .into());
                }
                // Optional FMLE commands; ignore late `_error` replies just as
                // `wait_for_result` ignores earlier ones.
                "_error" if id == Some(release) || id == Some(fc_publish) => {}
                "_error" | "close" => {
                    return Err(ServerRefused(format!(
                        "the server refused to publish: {}",
                        self.describe(&values)
                    ))
                    .into());
                }
                _ => {}
            }
        }
    }

    /// Send a command (`_result` comes back with its transaction number).
    fn command(&mut self, name: &str, arguments: &[Amf], stream: u32) -> Result<f64> {
        let transaction = self.next_transaction;
        self.next_transaction += 1.0;
        self.command_with_id(name, transaction, arguments, stream)?;
        Ok(transaction)
    }

    fn command_with_id(
        &mut self,
        name: &str,
        transaction: f64,
        arguments: &[Amf],
        stream: u32,
    ) -> Result<()> {
        let mut values = vec![Amf::string(name), Amf::Number(transaction)];
        values.extend_from_slice(arguments);
        let csid = if stream == 0 {
            COMMAND_CSID
        } else {
            STREAM_CSID
        };
        self.send(csid, COMMAND_AMF0, stream, 0, &amf::encode(&values))
    }

    /// The `_result` of `transaction`, or an error for its `_error`.
    fn wait_for_result(&mut self, transaction: f64, until: Until) -> Result<Vec<Amf>> {
        loop {
            let values = self.next_command(until)?;
            let name = values.first().and_then(Amf::as_str).unwrap_or_default();
            let id = values.get(1).and_then(Amf::as_f64);
            match name {
                "_result" if id == Some(transaction) => return Ok(values),
                "_error" if id == Some(transaction) => {
                    return Err(ServerRefused(format!(
                        "the server refused: {}",
                        self.describe(&values)
                    ))
                    .into());
                }
                "close" => bail!(
                    "the server closed the connection: {}",
                    self.describe(&values)
                ),
                _ => {}
            }
        }
    }

    /// The next command message, handling control messages on the way.
    fn next_command(&mut self, until: Until) -> Result<Vec<Amf>> {
        loop {
            let message = self.next_message(until)?;
            if message.type_id == COMMAND_AMF0 {
                return amf::decode(&message.payload);
            }
        }
    }

    /// The next message other than protocol control, which is answered
    /// here.
    fn next_message(&mut self, until: Until) -> Result<Message> {
        loop {
            let wait = until.next_wait()?;
            if let Some(message) = self.reader.next()? {
                self.set_write_budget(until)?;
                if let Some(message) = self.handle(message)? {
                    return Ok(message);
                }
                continue;
            }
            self.transport.tcp().set_read_timeout(Some(wait))?;
            self.set_write_budget(until)?;
            self.fill(false)?;
        }
    }

    /// Read what has arrived into the chunk reader. Returns `Some(n)` when a
    /// read completed (`0` on `EINTR`), or `None` when nothing is ready yet.
    fn fill(&mut self, nonblocking: bool) -> Result<Option<usize>> {
        let mut buffer = [0u8; 16 * 1024];
        let read = if nonblocking {
            BlockingGuard::read_nonblocking(&mut self.transport, &mut buffer)
        } else {
            self.transport.read(&mut buffer)
        };
        match read {
            Ok(0) => bail!("the server closed the connection"),
            Ok(n) => {
                self.received += n as u64;
                self.reader.push(&buffer[..n])?;
                self.acknowledge()?;
                Ok(Some(n))
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => Ok(Some(0)),
            Err(err) => Err(err).context("lost the connection"),
        }
    }

    /// Acknowledge received bytes once a window's worth has come.
    fn acknowledge(&mut self) -> Result<()> {
        if let Some(window) = self.server_window
            && self.received - self.acknowledged >= u64::from(window)
        {
            self.acknowledged = self.received;
            let count = (self.received & 0xffff_ffff) as u32;
            self.send_control(ACKNOWLEDGEMENT, &count.to_be_bytes())?;
        }
        Ok(())
    }

    /// Act on protocol control messages; anything else is returned.
    fn handle(&mut self, message: Message) -> Result<Option<Message>> {
        if matches!(
            message.type_id,
            SET_CHUNK_SIZE
                | ABORT
                | ACKNOWLEDGEMENT
                | USER_CONTROL
                | WINDOW_ACK_SIZE
                | SET_PEER_BANDWIDTH
        ) && (message.csid != CONTROL_CSID || message.stream != 0)
        {
            bail!(
                "the server sent RTMP control message {} on chunk stream {} / stream {} \
                 (expected {CONTROL_CSID} / 0)",
                message.type_id,
                message.csid,
                message.stream
            );
        }
        let payload = &message.payload;
        let u32_at = |at: usize| {
            payload
                .get(at..at + 4)
                .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        };
        match message.type_id {
            SET_CHUNK_SIZE => {
                let size = u32_at(0).context("a short Set Chunk Size message")?;
                if !(MIN_CHUNK_SIZE as u32..=MAX_CHUNK_SIZE as u32).contains(&size) {
                    bail!(
                        "the server set an unsupported RTMP chunk size ({size}; expected \
                         {MIN_CHUNK_SIZE}..={MAX_CHUNK_SIZE})"
                    );
                }
                self.reader.chunk_size = size as usize;
            }
            ABORT => {
                if let Some(csid) = u32_at(0) {
                    self.reader.abort(csid);
                }
            }
            WINDOW_ACK_SIZE => self.server_window = u32_at(0).filter(|w| *w > 0),
            SET_PEER_BANDWIDTH => {
                // RTMP 1.0 §5.4.5: reply only when the window differs from
                // the last one sent, so we keep any custom ack window.
                if self.sent_window != Some(self.our_window) {
                    let window = self.our_window;
                    self.send_control(WINDOW_ACK_SIZE, &window.to_be_bytes())?;
                    self.sent_window = Some(window);
                }
            }
            USER_CONTROL => {
                let event = payload.get(0..2).map(|b| u16::from_be_bytes([b[0], b[1]]));
                if event == Some(PING_REQUEST) {
                    let mut pong = PING_RESPONSE.to_be_bytes().to_vec();
                    pong.extend_from_slice(payload.get(2..6).unwrap_or(&[0; 4]));
                    self.send_control(USER_CONTROL, &pong)?;
                }
            }
            ACKNOWLEDGEMENT => {
                if let Some(count) = u32_at(0) {
                    let now = (Instant::now(), count);
                    self.acks = Some(self.acks.map_or((now, now), |(first, _)| (first, now)));
                }
            }
            _ => return Ok(Some(message)),
        }
        Ok(None)
    }

    /// Answer whatever the server sent since the last call, without
    /// waiting. Fails if the server closed the connection or refused the
    /// stream.
    pub(crate) fn poll(&mut self) -> Result<()> {
        self.poll_inner()
            .map_err(|err| redact_error(err, &self.key))
    }

    fn poll_inner(&mut self) -> Result<()> {
        let mut reads = 0;
        let mut bytes = 0;
        loop {
            self.drain_messages()?;
            if reads >= POLL_MAX_READS || bytes >= POLL_MAX_BYTES {
                return Ok(());
            }
            reads += 1;
            match self.fill(true)? {
                Some(n) => bytes += n,
                None => return Ok(()),
            }
        }
    }

    fn drain_messages(&mut self) -> Result<()> {
        while let Some(message) = self.reader.next()? {
            let Some(message) = self.handle(message)? else {
                continue;
            };
            if message.type_id != COMMAND_AMF0 {
                continue;
            }
            let values = amf::decode(&message.payload)?;
            let name = values.first().and_then(Amf::as_str).unwrap_or_default();
            let details = info(&values);
            let level = details
                .and_then(|i| i.get("level"))
                .and_then(Amf::as_str)
                .unwrap_or_default();
            let code = details
                .and_then(|i| i.get("code"))
                .and_then(Amf::as_str)
                .unwrap_or_default();
            if name == "close" || (name == "onStatus" && level == "error") {
                let message = format!("the server stopped the stream: {}", self.describe(&values));
                if name == "onStatus" && is_refusal_code(code) {
                    return Err(ServerRefused(message).into());
                }
                bail!("{message}");
            }
        }
        Ok(())
    }

    /// Ask the server to acknowledge every `window` bytes it receives (the
    /// upload test measures by them).
    pub(crate) fn ask_acknowledgements(&mut self, window: u32) -> Result<()> {
        self.our_window = window;
        if self.sent_window != Some(window) {
            self.send_control(WINDOW_ACK_SIZE, &window.to_be_bytes())?;
            self.sent_window = Some(window);
        }
        Ok(())
    }

    /// The server's first and latest acknowledgement: when, and how many
    /// bytes it had received.
    pub(crate) fn acknowledgements(&self) -> Option<((Instant, u32), (Instant, u32))> {
        self.acks
    }

    /// Describe the stream (`@setDataFrame onMetaData`).
    pub(crate) fn send_metadata(&mut self, body: &[u8]) -> Result<()> {
        self.send(STREAM_CSID, DATA_AMF0, self.stream_id, 0, body)
    }

    pub(crate) fn send_audio(&mut self, timestamp_ms: u32, body: &[u8]) -> Result<()> {
        self.send(AUDIO_CSID, AUDIO, self.stream_id, timestamp_ms, body)
    }

    pub(crate) fn send_video(&mut self, timestamp_ms: u32, body: &[u8]) -> Result<()> {
        self.send(VIDEO_CSID, VIDEO, self.stream_id, timestamp_ms, body)
    }

    /// Another handle on the connection's socket.
    pub(crate) fn socket(&self) -> io::Result<TcpStream> {
        self.transport.tcp().try_clone()
    }

    /// Say goodbye (`FCUnpublish`, `deleteStream`) and close.
    pub(crate) fn close(mut self, key: &str) {
        let _ = self
            .transport
            .tcp()
            .set_write_timeout(Some(CLOSE_WRITE_TIMEOUT));
        let stream = f64::from(self.stream_id);
        if self
            .command("FCUnpublish", &[Amf::Null, Amf::string(key)], 0)
            .is_ok()
        {
            let _ = self.command("deleteStream", &[Amf::Null, Amf::Number(stream)], 0);
            let _ = self.transport.flush();
        }
        let _ = self.transport.tcp().shutdown(Shutdown::Both);
    }

    fn send_control(&mut self, type_id: u8, payload: &[u8]) -> Result<()> {
        self.send(CONTROL_CSID, type_id, 0, 0, payload)
    }

    /// Write one message, cut into chunks, in a single write.
    fn send(
        &mut self,
        csid: u32,
        type_id: u8,
        stream: u32,
        timestamp: u32,
        payload: &[u8],
    ) -> Result<()> {
        let media = matches!(csid, AUDIO_CSID | VIDEO_CSID);
        let previous = media.then(|| self.last_sent[csid as usize]).flatten();
        let bytes = chunks(csid, type_id, stream, timestamp, payload, previous)?;
        self.write_all(&bytes)?;
        if media {
            self.last_sent[csid as usize] = Some((timestamp, stream));
        }
        Ok(())
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        self.transport
            .write_all(bytes)
            .and_then(|()| self.transport.flush())
            .context("lost the connection (sending)")?;
        self.bytes_sent += bytes.len() as u64;
        Ok(())
    }

    fn read_exact(&mut self, buffer: &mut [u8], until: Until) -> Result<()> {
        let mut at = 0;
        while at < buffer.len() {
            let wait = until.next_wait()?;
            self.transport.tcp().set_read_timeout(Some(wait))?;
            match self.transport.read(&mut buffer[at..]) {
                Ok(0) => bail!("the server closed the connection"),
                Ok(n) => {
                    at += n;
                    self.received += n as u64;
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(err) => return Err(err).context("lost the connection"),
            }
        }
        Ok(())
    }
}

/// Open TCP (and TLS for RTMPS) on the connect worker. Uses the full
/// remaining connect budget on the socket (Windows SChannel treats a short
/// `SO_RCVTIMEO` as a fatal handshake error); `open` shuts down the cloned
/// handle in `shared_socket` on stop or deadline.
fn open_now(
    server: &ServerUrl,
    until: Until,
    shared_socket: &Mutex<Option<TcpStream>>,
) -> Result<Transport> {
    let host = server.host.as_str();
    let tcp = connect_now(host, server.port, until)?;
    if let Ok(clone) = tcp.try_clone() {
        *shared_socket.lock().unwrap_or_else(|e| e.into_inner()) = Some(clone);
    }
    if until.stop.load(Ordering::SeqCst) {
        let _ = tcp.shutdown(Shutdown::Both);
        bail!("the stream was stopped while connecting");
    }
    let remaining = until.remaining()?;
    tcp.set_nodelay(true)?;
    tcp.set_write_timeout(Some(remaining))?;
    if !server.secure {
        *shared_socket.lock().unwrap_or_else(|e| e.into_inner()) = None;
        return Ok(Transport::Plain(tcp));
    }
    let mut builder = native_tls::TlsConnector::builder();
    if let Some(path) = std::env::var_os(CA_FILE_ENV) {
        let pem = std::fs::read(&path)
            .with_context(|| format!("could not read {CA_FILE_ENV} ({})", path.display()))?;
        let ca = native_tls::Certificate::from_pem(&pem).with_context(|| {
            format!(
                "{CA_FILE_ENV} ({}) is not a PEM certificate",
                path.display()
            )
        })?;
        builder.add_root_certificate(ca);
    }
    let connector = builder.build().context("could not set up TLS")?;
    let remaining = until.remaining()?;
    tcp.set_read_timeout(Some(remaining))?;
    tcp.set_write_timeout(Some(remaining))?;
    let mut attempt = connector.connect(host, RetryTcp(tcp));
    loop {
        match attempt {
            Ok(tls) => {
                *shared_socket.lock().unwrap_or_else(|e| e.into_inner()) = None;
                return Ok(Transport::Tls(Box::new(tls)));
            }
            Err(native_tls::HandshakeError::Failure(err)) => {
                bail!("TLS with {host} failed: {err}")
            }
            Err(native_tls::HandshakeError::WouldBlock(mid)) => {
                let remaining = until
                    .remaining()
                    .with_context(|| format!("TLS with {host} didn't finish"))?;
                mid.get_ref().0.set_read_timeout(Some(remaining))?;
                mid.get_ref().0.set_write_timeout(Some(remaining))?;
                attempt = mid.handshake();
            }
        }
    }
}

/// DNS, a local-network permission prompt and native TLS can all block
/// past a socket timeout. Only the sender can publish; a late worker has
/// neither a receiver nor the stream key.
fn open(server: &ServerUrl, until: Until) -> Result<Transport> {
    let target = server.clone();
    let deadline = until.deadline;
    let cancelled = Arc::new(AtomicBool::new(false));
    let stop = cancelled.clone();
    let socket: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));
    let worker_socket = socket.clone();
    let (tx, rx) = mpsc::channel();
    let failed = tx.clone();
    isocast_diagnostics::spawn(
        "stream connect",
        move || {
            let _ = tx.send(open_now(
                &target,
                Until {
                    deadline,
                    stop: &stop,
                },
                &worker_socket,
            ));
        },
        move |why| {
            let _ = failed.send(Err(anyhow!(why)));
        },
    )?;
    let result = wait_for_open(server, until, rx);
    cancelled.store(true, Ordering::SeqCst);
    if result.is_err()
        && let Some(tcp) = socket.lock().unwrap_or_else(|e| e.into_inner()).take()
    {
        let _ = tcp.shutdown(Shutdown::Both);
    }
    result
}

fn wait_for_open(
    server: &ServerUrl,
    until: Until,
    rx: mpsc::Receiver<Result<Transport>>,
) -> Result<Transport> {
    let port = server.port;
    loop {
        if until.stop.load(Ordering::SeqCst) {
            bail!("the stream was stopped while connecting");
        }
        let remaining = until.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let hint = if maybe_local(&server.host) {
                LOCAL_NETWORK_HINT
            } else {
                ""
            };
            bail!(
                "could not connect to {} port {port} in time{hint}",
                server.host
            );
        }
        match rx.recv_timeout(remaining.min(READ_SLICE)) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                bail!("could not connect to {} port {port}", server.host)
            }
        }
    }
}

/// Look up `host` (IPv4 and IPv6) and try each address in turn, the
/// families alternating, until one connects (#57).
fn connect_now(host: &str, port: u16, until: Until) -> Result<TcpStream> {
    until.next_wait()?;
    let found: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|err| {
            let hint = if host.ends_with(".local") || host.ends_with(".local.") {
                LOCAL_NETWORK_HINT
            } else {
                ""
            };
            anyhow!("could not look up {host}: {err}{hint}")
        })?
        .collect();
    let addresses = alternate_families(found);
    let mut failures: Vec<(SocketAddr, io::Error)> = Vec::new();
    for (i, address) in addresses.iter().enumerate() {
        let remaining = until.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || until.stop.load(Ordering::SeqCst) {
            break;
        }
        // Leave a slice for reporting the addresses' errors (including
        // any earlier Local Network denial) before the sender times out.
        let remaining = remaining - READ_SLICE.min(remaining / 2);
        let wait = if i + 1 < addresses.len() {
            remaining.min(ATTEMPT_TIMEOUT)
        } else {
            remaining
        };
        match TcpStream::connect_timeout(address, wait) {
            Ok(stream) => return Ok(stream),
            Err(err) => failures.push((*address, err)),
        }
    }
    let tried = failures
        .iter()
        .map(|(a, _)| a.ip().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    // macOS's Local Network privacy refuses a local address with
    // EHOSTUNREACH, without a prompt if the app can't ask: whichever
    // address it was, not just the last one tried (#65).
    let hint = if failures.iter().any(|(a, err)| blocked_locally(a, err))
        || (failures.is_empty() && maybe_local(host))
    {
        LOCAL_NETWORK_HINT
    } else {
        ""
    };
    Err(match failures.as_slice() {
        [] => anyhow!("could not connect to {host} port {port} in time{hint}"),
        [.., (_, last)]
            if failures
                .iter()
                .all(|(_, err)| err.to_string() == last.to_string()) =>
        {
            anyhow!("could not connect to {host} port {port} (tried {tried}): {last}{hint}")
        }
        // Different failures: each address's.
        _ => {
            let each = failures
                .iter()
                .map(|(a, err)| format!("{}: {err}", a.ip()))
                .collect::<Vec<_>>()
                .join("; ");
            anyhow!("could not connect to {host} port {port} ({each}){hint}")
        }
    })
}

/// The longest one address may take to connect while others remain.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(3);

/// What to do when macOS keeps Isocast off the local network.
const LOCAL_NETWORK_HINT: &str = if cfg!(target_os = "macos") {
    "; if the server is on your local network, macOS may be blocking Isocast from it: turn on \
     Isocast (or Isocast Engine) in System Settings → Privacy & Security → Local Network, then \
     start the stream again"
} else {
    ""
};

/// `addresses` in the resolver's order, but IPv6 and IPv4 taking turns, so
/// a family that doesn't work costs one attempt rather than all of them.
fn alternate_families(addresses: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let mut unique = Vec::new();
    for address in addresses {
        if !unique.contains(&address) {
            unique.push(address);
        }
    }
    let first_v6 = unique.first().is_some_and(SocketAddr::is_ipv6);
    let (mut first, mut second): (Vec<_>, Vec<_>) =
        unique.into_iter().partition(|a| a.is_ipv6() == first_v6);
    first.reverse();
    second.reverse();
    let mut out = Vec::with_capacity(first.len() + second.len());
    while let Some(a) = first.pop() {
        out.push(a);
        if let Some(b) = second.pop() {
            out.push(b);
        }
    }
    out.extend(second.into_iter().rev());
    out
}

/// Whether `err` connecting to `address` looks like the local network
/// being off limits: "no route" to a private or link-local address.
fn blocked_locally(address: &SocketAddr, err: &io::Error) -> bool {
    let unreachable = matches!(
        err.kind(),
        io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable
    );
    unreachable && is_local(address.ip())
}

/// A private, link-local or unique-local address, or (IPv6) one on the
/// same link as this Mac by its interfaces' prefixes: global IPv6 LAN
/// addresses are local networks too (#65).
fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_unicast_link_local() || ip.is_unique_local() || on_link(ip),
    }
}

/// `host` (as given) may be on the local network: a `.local` name or a
/// local address.
fn maybe_local(host: &str) -> bool {
    host.ends_with(".local")
        || host.ends_with(".local.")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse()
            .is_ok_and(is_local)
}

/// Whether `ip` is inside the prefix of one of this Mac's IPv6 interface
/// addresses (its own subnet).
#[cfg(unix)]
fn on_link(ip: std::net::Ipv6Addr) -> bool {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list`, freed below; each entry's addr and
    // netmask, when set, point at sockaddrs of the entry's family.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return false;
        }
        let mut found = false;
        let mut entry = list;
        while !entry.is_null() && !found {
            let e = &*entry;
            if !e.ifa_addr.is_null()
                && !e.ifa_netmask.is_null()
                && i32::from((*e.ifa_addr).sa_family) == libc::AF_INET6
            {
                let addr = (*e.ifa_addr.cast::<libc::sockaddr_in6>()).sin6_addr.s6_addr;
                let mask = (*e.ifa_netmask.cast::<libc::sockaddr_in6>())
                    .sin6_addr
                    .s6_addr;
                found = same_prefix(&ip.octets(), &addr, &mask);
            }
            entry = e.ifa_next;
        }
        libc::freeifaddrs(list);
        found
    }
}

#[cfg(not(unix))]
fn on_link(_ip: std::net::Ipv6Addr) -> bool {
    false
}

/// `a` and `b` agree on the bits `mask` sets (a mask of all zeros, as a
/// default route's, matches nothing).
#[cfg(any(unix, test))]
fn same_prefix(a: &[u8; 16], b: &[u8; 16], mask: &[u8; 16]) -> bool {
    mask.iter().any(|&m| m != 0) && (0..16).all(|i| a[i] & mask[i] == b[i] & mask[i])
}

// Enhanced RTMP v2, "Extending NetConnection connect": publish AAC
// (CanEncode) and advertise only the multitrack bit of capsEx.
fn connect_properties(server: &ServerUrl, vod: bool) -> Amf {
    let url = server.to_string();
    let mut fields = vec![
        ("app", Amf::string(&server.app)),
        ("type", Amf::string("nonprivate")),
        ("flashVer", Amf::string("FMLE/3.0 (compatible; FMSc/1.0)")),
        ("swfUrl", Amf::string(&url)),
        ("tcUrl", Amf::string(&url)),
    ];
    if vod {
        fields.push(("capsEx", Amf::Number(2.0)));
        fields.push((
            "audioFourCcInfoMap",
            Amf::object(&[("mp4a", Amf::Number(2.0))]),
        ));
    }
    Amf::object(&fields)
}

/// A server SHOULD echo capabilities, but many (including FFmpeg in
/// listen mode) omit them. Distinguish that from an explicit refusal.
fn multitrack_support(reply: &[Amf]) -> Option<bool> {
    let data = reply.get(3).and_then(|v| v.get("data"));
    let field = |name: &str| {
        reply
            .iter()
            .skip(2)
            .find_map(|v| v.get(name))
            .or_else(|| data.and_then(|d| d.get(name)))
    };
    fn as_mask(value: &Amf) -> Option<u32> {
        value
            .as_f64()
            .filter(|n| (0.0..=f64::from(u32::MAX)).contains(n))
            .map(|n| n as u32)
    }
    let multi = field("capsEx").and_then(as_mask).map(|mask| mask & 2 != 0);
    let aac = field("audioFourCcInfoMap")
        .and_then(|map| {
            if !matches!(map, Amf::Object(_) | Amf::EcmaArray(_)) {
                return None;
            }
            // Check `mp4a` before `*` so an explicit `"mp4a": 0` overrides a
            // wildcard. Either CanDecode (1) or CanForward (4) suffices.
            match map.get("mp4a").or_else(|| map.get("*")) {
                Some(value) => as_mask(value).map(|mask| mask & 5 != 0),
                None => Some(false),
            }
        })
        .or_else(|| match field("fourCcList") {
            // Legacy `fourCcList` lists video codecs; omitting `mp4a` does
            // not refuse multitrack AAC.
            Some(Amf::StrictArray(codecs))
                if codecs
                    .iter()
                    .any(|c| matches!(c.as_str(), Some("*" | "mp4a"))) =>
            {
                Some(true)
            }
            _ => None,
        });
    match (multi, aac) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

/// Whether an RTMP status code represents an explicit auth or stream-name
/// refusal rather than a transient failure.
fn is_refusal_code(code: &str) -> bool {
    code.contains("Bad")
        || code.contains("Reject")
        || code.contains("Denied")
        || code.contains("Unauth")
        || code.contains("Forbidden")
}

/// Validate the message stream ID returned by `createStream`.
fn parse_stream_id(reply: &[Amf]) -> Result<u32> {
    let id = reply
        .get(3)
        .and_then(Amf::as_f64)
        .context("createStream answered without a stream id")?;
    if !(1.0..=f64::from(u32::MAX)).contains(&id) || id.fract() != 0.0 {
        bail!("createStream answered with an invalid stream id ({id})");
    }
    Ok(id as u32)
}

/// The info object of a `_result`, `_error` or `onStatus`: prefer
/// `values[3]` (`Information`, after `Properties` at index 2), accepting
/// either an object or an ECMA array.
fn info(values: &[Amf]) -> Option<&Amf> {
    fn is_map(value: &&Amf) -> bool {
        matches!(value, Amf::Object(_) | Amf::EcmaArray(_))
    }
    values
        .get(3)
        .filter(is_map)
        .or_else(|| values.iter().skip(2).find(is_map))
}

/// A server's code and description, for errors.
fn describe(values: &[Amf]) -> String {
    let info = info(values);
    let field = |name| info.and_then(|i| i.get(name)).and_then(Amf::as_str);
    match (field("code"), field("description")) {
        (Some(code), Some(text)) if !text.is_empty() => format!("{code} ({text})"),
        (Some(code), _) => code.to_string(),
        (None, Some(text)) => text.to_string(),
        (None, None) => values
            .first()
            .and_then(Amf::as_str)
            .unwrap_or("no reason given")
            .to_string(),
    }
}

/// One message as chunks: a type 1 delta header when `previous` shares
/// `stream` and the forward delta is below `0xff_ffff` (avoiding extended
/// timestamps on type 3 continuations past 4.66 h), otherwise a type 0
/// header, followed by type 3 continuations.
fn chunks(
    csid: u32,
    type_id: u8,
    stream: u32,
    timestamp: u32,
    payload: &[u8],
    previous: Option<(u32, u32)>,
) -> Result<Vec<u8>> {
    debug_assert!((2..64).contains(&csid));
    if payload.len() > MAX_U24 {
        bail!(
            "RTMP message payload is {} bytes (limit {MAX_U24})",
            payload.len()
        );
    }
    let delta = previous.and_then(|(last_ts, last_stream)| {
        let d = timestamp.wrapping_sub(last_ts);
        (last_stream == stream && d < 0xff_ffff).then_some(d)
    });
    let (fmt, raw_stamp, extended) = match delta {
        Some(d) => (0x40, d, false),
        None => (0x00, timestamp, timestamp >= 0xff_ffff),
    };
    let mut out = Vec::with_capacity(payload.len() + 16 + payload.len() / CHUNK_SIZE * 5);
    out.push(fmt | csid as u8);
    let stamp = if extended { 0xff_ffff } else { raw_stamp };
    out.extend_from_slice(&stamp.to_be_bytes()[1..]);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
    out.push(type_id);
    if delta.is_none() {
        out.extend_from_slice(&stream.to_le_bytes());
    }
    if extended {
        out.extend_from_slice(&timestamp.to_be_bytes());
    }
    for (i, chunk) in payload.chunks(CHUNK_SIZE).enumerate() {
        if i > 0 {
            out.push(0xc0 | csid as u8);
            if extended {
                out.extend_from_slice(&timestamp.to_be_bytes());
            }
        }
        out.extend_from_slice(chunk);
    }
    Ok(out)
}

/// Reassembles messages from the server's chunk stream.
struct ChunkReader {
    buffer: Vec<u8>,
    offset: usize,
    chunk_size: usize,
    streams: HashMap<u32, InStream>,
    /// Total bytes buffered across incomplete `streams[*].payload` messages.
    in_flight: usize,
}

impl Default for ChunkReader {
    fn default() -> Self {
        Self {
            buffer: Vec::new(),
            offset: 0,
            chunk_size: 128,
            streams: HashMap::new(),
            in_flight: 0,
        }
    }
}

/// The last header seen on one chunk stream, and a message in progress.
#[derive(Default)]
struct InStream {
    timestamp: u32,
    delta: u32,
    has_delta: bool,
    length: usize,
    type_id: u8,
    stream: u32,
    extended: bool,
    payload: Vec<u8>,
}

impl ChunkReader {
    fn push(&mut self, bytes: &[u8]) -> Result<()> {
        let unread = self.buffer.len() - self.offset;
        if unread.saturating_add(bytes.len()) > MAX_IN_FLIGHT_BYTES {
            bail!("the server buffered more than {MAX_IN_FLIGHT_BYTES} unread RTMP bytes");
        }
        if self.offset > 0
            && (unread == 0
                || (self.offset >= 16 * 1024 && self.offset >= unread)
                || self.buffer.len().saturating_add(bytes.len()) > MAX_IN_FLIGHT_BYTES)
        {
            self.compact();
        }
        self.buffer.extend_from_slice(bytes);
        Ok(())
    }

    fn compact(&mut self) {
        if self.offset == self.buffer.len() {
            self.buffer.clear();
        } else if self.offset > 0 {
            let unread = self.buffer.len() - self.offset;
            self.buffer.copy_within(self.offset.., 0);
            self.buffer.truncate(unread);
        }
        self.offset = 0;
    }

    fn abort(&mut self, csid: u32) {
        if let Some(stream) = self.streams.get_mut(&csid) {
            self.in_flight -= stream.payload.len();
            stream.payload = Vec::new();
        }
    }

    /// The next complete message, if the buffer holds one.
    fn next(&mut self) -> Result<Option<Message>> {
        loop {
            match self.chunk()? {
                Some(Some(message)) => return Ok(Some(message)),
                Some(None) => continue,
                None => return Ok(None),
            }
        }
    }

    /// Parse one chunk: `None` if it hasn't fully arrived, `Some(None)` if
    /// it was part of a message still in progress.
    fn chunk(&mut self) -> Result<Option<Option<Message>>> {
        let b = &self.buffer[self.offset..];
        let Some(&first) = b.first() else {
            return Ok(None);
        };
        let format = first >> 6;
        let (csid, mut at) = match first & 0x3f {
            0 => match b.get(1) {
                Some(&next) => (64 + u32::from(next), 2),
                None => return Ok(None),
            },
            1 => match b.get(1..3) {
                Some(next) => (64 + u32::from(next[0]) + 256 * u32::from(next[1]), 3),
                None => return Ok(None),
            },
            id => (u32::from(id), 1),
        };
        let header = [11, 7, 3, 0][usize::from(format)];
        let Some(fields) = b.get(at..at + header) else {
            return Ok(None);
        };
        let u24 = |f: &[u8]| u32::from_be_bytes([0, f[0], f[1], f[2]]);
        let previous = self.streams.get(&csid);
        if previous.is_none() {
            if format != 0 {
                bail!("the server continued chunk stream {csid} before starting it");
            }
            if self.streams.len() >= MAX_CHUNK_STREAMS {
                bail!("the server opened more than {MAX_CHUNK_STREAMS} RTMP chunk streams");
            }
        }
        let mut state = previous.map_or_else(InStream::default, |p| InStream {
            payload: Vec::new(),
            ..*p
        });
        let stamp = if header >= 3 { u24(fields) } else { 0 };
        if header >= 7 {
            state.length = u24(&fields[3..]) as usize;
            state.type_id = fields[6];
        }
        if state.length > MAX_MESSAGE_BYTES {
            bail!(
                "the server sent an RTMP message of {} bytes (limit {MAX_MESSAGE_BYTES})",
                state.length
            );
        }
        if header == 11 {
            state.stream = u32::from_le_bytes([fields[7], fields[8], fields[9], fields[10]]);
        }
        at += header;
        let extended = match format {
            3 => state.extended,
            _ => stamp == 0xff_ffff,
        };
        let mut stamp = stamp;
        if extended {
            let Some(ext) = b.get(at..at + 4) else {
                return Ok(None);
            };
            stamp = u32::from_be_bytes([ext[0], ext[1], ext[2], ext[3]]);
            at += 4;
        }
        let progress = previous.map_or(0, |p| p.payload.len());
        let continuing = format == 3 && progress > 0;
        let done = if continuing { progress } else { 0 };
        let size = (state.length - done).min(self.chunk_size);
        let base_in_flight = if continuing {
            self.in_flight
        } else {
            self.in_flight - progress
        };
        if base_in_flight.saturating_add(size) > MAX_IN_FLIGHT_BYTES {
            bail!("the server exceeded {MAX_IN_FLIGHT_BYTES} bytes of in-flight RTMP messages");
        }
        if b.len() < at + size {
            return Ok(None);
        }
        let start = self.offset + at;
        let end = start + size;
        let data = &self.buffer[start..end];
        let entry = self.streams.entry(csid).or_default();
        if continuing {
            entry.payload.extend_from_slice(data);
        } else {
            match format {
                0 => {
                    state.timestamp = stamp;
                    state.delta = 0;
                    state.has_delta = false;
                }
                1 | 2 => {
                    state.delta = stamp;
                    state.timestamp = state.timestamp.wrapping_add(stamp);
                    state.has_delta = true;
                }
                _ if extended && !state.has_delta => {
                    state.timestamp = stamp;
                }
                _ => {
                    if extended {
                        state.delta = stamp;
                    }
                    state.timestamp = state.timestamp.wrapping_add(state.delta);
                }
            }
            state.extended = extended;
            state.payload = data.to_vec();
            *entry = state;
        }
        self.in_flight = base_in_flight + size;
        self.offset = end;
        if self.offset == self.buffer.len() {
            self.buffer.clear();
            self.offset = 0;
        }
        if entry.payload.len() >= entry.length {
            let payload = std::mem::take(&mut entry.payload);
            self.in_flight -= payload.len();
            return Ok(Some(Some(Message {
                csid,
                stream: entry.stream,
                type_id: entry.type_id,
                payload,
            })));
        }
        Ok(Some(None))
    }
}

/// Bytes for the handshake's random field. They only need to differ
/// between connections, not be secret.
fn random_bytes(n: usize) -> Vec<u8> {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let mut x = seed ^ 0x9e37_79b9_7f4a_7c15 ^ (u64::from(std::process::id()) << 32);
    (0..n)
        .map(|_| {
            // xorshift64
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stalled_open_honours_the_deadline_and_stop() {
        let server = ServerUrl::parse("rtmp://relay.local/live").unwrap();
        let stop = AtomicBool::new(false);
        let until = Until {
            deadline: Instant::now(),
            stop: &stop,
        };
        let (_tx, rx) = mpsc::channel();
        let error = wait_for_open(&server, until, rx).err().unwrap().to_string();
        assert!(error.contains("relay.local port 1935 in time"));
        assert_eq!(error.contains("Local Network"), cfg!(target_os = "macos"));
        stop.store(true, Ordering::SeqCst);
        let (_tx, rx) = mpsc::channel();
        let until = Until {
            deadline: Instant::now() + Duration::from_secs(10),
            stop: &stop,
        };
        let error = wait_for_open(&server, until, rx).err().unwrap().to_string();
        assert!(error.contains("stopped while connecting"));
    }

    #[test]
    fn addresses_alternate_families_and_name_local_network_trouble() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let found = vec![
            a("[fe80::1%1]:1935"),
            a("[fd00::2]:1935"),
            a("[fd00::3]:1935"),
            a("10.0.0.5:1935"),
            a("[fe80::1%1]:1935"),
        ];
        assert_eq!(
            alternate_families(found),
            vec![
                a("[fe80::1%1]:1935"),
                a("10.0.0.5:1935"),
                a("[fd00::2]:1935"),
                a("[fd00::3]:1935"),
            ]
        );
        assert_eq!(
            alternate_families(vec![a("10.0.0.5:1"), a("10.0.0.6:1"), a("[::1]:1")]),
            vec![a("10.0.0.5:1"), a("[::1]:1"), a("10.0.0.6:1")]
        );
        let unreachable = io::Error::from(io::ErrorKind::HostUnreachable);
        assert!(blocked_locally(&a("10.0.0.2:1935"), &unreachable));
        assert!(blocked_locally(&a("[fe80::1%1]:1935"), &unreachable));
        assert!(!blocked_locally(&a("8.8.8.8:1935"), &unreachable));
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        assert!(!blocked_locally(&a("10.0.0.2:1935"), &refused));
        let v6 = |s: &str| s.parse::<std::net::Ipv6Addr>().unwrap().octets();
        let slash64 = v6("ffff:ffff:ffff:ffff::");
        assert!(same_prefix(
            &v6("2001:db8:1:2::5"),
            &v6("2001:db8:1:2::9"),
            &slash64
        ));
        assert!(!same_prefix(
            &v6("2001:db8:1:3::5"),
            &v6("2001:db8:1:2::9"),
            &slash64
        ));
        assert!(!same_prefix(
            &v6("2001:db8:1:3::5"),
            &v6("2001:db8:1:2::9"),
            &[0; 16]
        ));
        assert!(maybe_local("studio.local") && maybe_local("[fd00::2]") && maybe_local("10.0.0.5"));
        assert!(!maybe_local("live.twitch.tv") && !maybe_local("8.8.8.8"));
    }

    #[test]
    fn vod_negotiation_distinguishes_silence_from_refusal_and_leaves_legacy_connect_alone() {
        let server = ServerUrl::parse("rtmp://127.0.0.1/live").unwrap();
        let legacy = Amf::object(&[
            ("app", Amf::string("live")),
            ("type", Amf::string("nonprivate")),
            ("flashVer", Amf::string("FMLE/3.0 (compatible; FMSc/1.0)")),
            ("swfUrl", Amf::string(&server.to_string())),
            ("tcUrl", Amf::string(&server.to_string())),
        ]);
        assert_eq!(
            amf::encode(&[connect_properties(&server, false)]),
            amf::encode(&[legacy])
        );
        let enhanced = connect_properties(&server, true);
        assert_eq!(enhanced.get("capsEx"), Some(&Amf::Number(2.0)));
        assert_eq!(
            enhanced.get("audioFourCcInfoMap").unwrap().get("mp4a"),
            Some(&Amf::Number(2.0))
        );
        let mut reply = vec![Amf::string("_result"), Amf::Number(1.0), Amf::Null];
        assert_eq!(multitrack_support(&reply), None);
        reply.push(Amf::object(&[("capsEx", Amf::Number(0.0))]));
        assert_eq!(multitrack_support(&reply), Some(false));
        reply[3] = Amf::object(&[("capsEx", Amf::Number(3.0))]);
        reply[2] = Amf::object(&[(
            "audioFourCcInfoMap",
            Amf::object(&[("*", Amf::Number(4.0))]),
        )]);
        assert_eq!(multitrack_support(&reply), Some(true));
        reply[2] = Amf::object(&[(
            "audioFourCcInfoMap",
            Amf::object(&[("Opus", Amf::Number(1.0))]),
        )]);
        assert_eq!(multitrack_support(&reply), Some(false));
        // Explicit `mp4a: 0` overrides wildcard `*`.
        reply[2] = Amf::object(&[(
            "audioFourCcInfoMap",
            Amf::object(&[("*", Amf::Number(4.0)), ("mp4a", Amf::Number(0.0))]),
        )]);
        assert_eq!(multitrack_support(&reply), Some(false));
        // Video-only legacy `fourCcList` does not refuse AAC.
        reply[2] = Amf::Null;
        reply[3] = Amf::object(&[
            ("capsEx", Amf::Number(2.0)),
            (
                "fourCcList",
                Amf::StrictArray(vec![Amf::string("hvc1"), Amf::string("av01")]),
            ),
        ]);
        assert_eq!(multitrack_support(&reply), None);
        reply[3] = Amf::object(&[
            ("capsEx", Amf::Number(2.0)),
            ("fourCcList", Amf::StrictArray(vec![Amf::string("mp4a")])),
        ]);
        assert_eq!(multitrack_support(&reply), Some(true));
        // Nested `Information.data` is inspected.
        reply[3] = Amf::object(&[(
            "data",
            Amf::object(&[
                ("capsEx", Amf::Number(2.0)),
                (
                    "audioFourCcInfoMap",
                    Amf::object(&[("mp4a", Amf::Number(1.0))]),
                ),
            ]),
        )]);
        assert_eq!(multitrack_support(&reply), Some(true));
        // Invalid (negative/non-finite) masks do not produce false refusals.
        for bad in [f64::NAN, -1.0, f64::INFINITY, f64::NEG_INFINITY] {
            reply[3] = Amf::object(&[("capsEx", Amf::Number(bad))]);
            assert_eq!(multitrack_support(&reply), None);
            reply[3] = Amf::object(&[
                ("capsEx", Amf::Number(2.0)),
                (
                    "audioFourCcInfoMap",
                    Amf::object(&[("mp4a", Amf::Number(bad))]),
                ),
            ]);
            assert_eq!(multitrack_support(&reply), None);
        }
    }

    #[test]
    fn messages_round_trip_through_chunks_of_any_size() {
        let payload: Vec<u8> = (0..10_000u32).map(|i| i as u8).collect();
        let bytes = chunks(VIDEO_CSID, VIDEO, 1, 1234, &payload, None).unwrap();
        // A type 0 header, then two type 3 continuations.
        assert_eq!(bytes.len(), 12 + payload.len() + 2);
        assert_eq!(&bytes[..4], &[VIDEO_CSID as u8, 0, 0x04, 0xd2]);
        let mut reader = ChunkReader {
            chunk_size: CHUNK_SIZE,
            ..ChunkReader::default()
        };
        // Arriving a few bytes at a time.
        let mut got = None;
        for piece in bytes.chunks(7) {
            reader.push(piece).unwrap();
            if let Some(message) = reader.next().unwrap() {
                got = Some(message);
            }
        }
        let message = got.expect("a message");
        assert_eq!(message.type_id, VIDEO);
        assert_eq!(message.payload, payload);
        assert_eq!(reader.streams[&VIDEO_CSID].timestamp, 1234);
        assert_eq!(
            (reader.in_flight, reader.offset, reader.buffer.len()),
            (0, 0, 0)
        );
    }

    #[test]
    fn extended_timestamps_and_header_compression_are_read() {
        let mut reader = ChunkReader::default();
        // Type 0 with an extended timestamp, then a type 2 delta and a type
        // 3 repeat, each a one-byte audio message.
        let mut bytes = chunks(AUDIO_CSID, AUDIO, 1, 0x0100_0000, &[1], None).unwrap();
        bytes.extend_from_slice(&[0x80 | AUDIO_CSID as u8, 0, 0, 20, 2]);
        bytes.extend_from_slice(&[0xc0 | AUDIO_CSID as u8, 3]);
        reader.push(&bytes).unwrap();
        let mut stamps = Vec::new();
        while let Some(message) = reader.next().unwrap() {
            stamps.push((message.payload[0], reader.streams[&AUDIO_CSID].timestamp));
        }
        assert_eq!(
            stamps,
            [(1, 0x0100_0000), (2, 0x0100_0014), (3, 0x0100_0028)]
        );

        // Non-continuing extended type 3 applies its stamp after type 0 and type 2.
        let mut ext = chunks(AUDIO_CSID, AUDIO, 1, 0x0100_0000, &[1], None).unwrap();
        ext.extend_from_slice(&[0xc0 | AUDIO_CSID as u8, 0x01, 0x00, 0x00, 0x20, 2]);
        ext.extend_from_slice(&[
            0x80 | AUDIO_CSID as u8,
            0xff,
            0xff,
            0xff,
            0x01,
            0x00,
            0x00,
            0x00,
            3,
        ]);
        ext.extend_from_slice(&[0xc0 | AUDIO_CSID as u8, 0x01, 0x00, 0x00, 0x05, 4]);
        reader.push(&ext).unwrap();
        let mut got = Vec::new();
        while let Some(message) = reader.next().unwrap() {
            got.push((message.payload[0], reader.streams[&AUDIO_CSID].timestamp));
        }
        assert_eq!(
            got,
            [
                (1, 0x0100_0000),
                (2, 0x0100_0020),
                (3, 0x0200_0020),
                (4, 0x0300_0025),
            ]
        );
    }

    #[test]
    fn server_answers_are_described_by_code_and_text() {
        let values = vec![
            Amf::string("onStatus"),
            Amf::Number(0.0),
            Amf::Null,
            Amf::object(&[
                ("level", Amf::string("error")),
                ("code", Amf::string("NetStream.Publish.BadName")),
                ("description", Amf::string("already publishing")),
            ]),
        ];
        assert_eq!(
            describe(&values),
            "NetStream.Publish.BadName (already publishing)"
        );
        // Prefer `values[3]` (`Information`) over `values[2]` (`Properties`).
        let rejected = vec![
            Amf::string("_error"),
            Amf::Number(1.0),
            Amf::object(&[("fmsVer", Amf::string("FMS/3"))]),
            Amf::object(&[
                ("code", Amf::string("NetConnection.Connect.Rejected")),
                ("description", Amf::string("nope")),
            ]),
        ];
        assert_eq!(describe(&rejected), "NetConnection.Connect.Rejected (nope)");
        // Accept `EcmaArray` as the info map.
        let ecma = vec![
            Amf::string("onStatus"),
            Amf::Number(0.0),
            Amf::Null,
            Amf::EcmaArray(vec![(
                "code".into(),
                Amf::string("NetStream.Publish.Start"),
            )]),
        ];
        assert_eq!(describe(&ecma), "NetStream.Publish.Start");
    }

    #[test]
    fn type_1_deltas_cross_u24_and_u32_and_reject_oversized_payloads() {
        let payload = vec![0x5au8; 10_000];
        let first = chunks(VIDEO_CSID, VIDEO, 1, 0x00ff_fff0, &payload, None).unwrap();
        let second = chunks(
            VIDEO_CSID,
            VIDEO,
            1,
            0x0100_0004,
            &payload,
            Some((0x00ff_fff0, 1)),
        )
        .unwrap();
        assert_eq!(second[0], 0x40 | VIDEO_CSID as u8);
        assert_eq!(second.len(), 8 + payload.len() + 2);
        let ext = chunks(VIDEO_CSID, VIDEO, 1, 0xffff_fff0, &payload, None).unwrap();
        assert_eq!(ext.len(), 16 + payload.len() + 10);
        let wrapped = chunks(VIDEO_CSID, VIDEO, 1, 4, &[7], Some((0xffff_fff0, 1))).unwrap();
        assert_eq!(wrapped[0], 0x40 | VIDEO_CSID as u8);

        let mut reader = ChunkReader {
            chunk_size: CHUNK_SIZE,
            ..ChunkReader::default()
        };
        for (wire, expected_ts, expected_len) in [
            (&first, 0x00ff_fff0, payload.len()),
            (&second, 0x0100_0004, payload.len()),
            (&ext, 0xffff_fff0, payload.len()),
            (&wrapped, 4, 1),
        ] {
            reader.push(wire).unwrap();
            let msg = reader.next().unwrap().expect("complete message");
            assert_eq!(msg.payload.len(), expected_len);
            assert_eq!(msg.stream, 1);
            assert_eq!(reader.streams[&VIDEO_CSID].timestamp, expected_ts);
        }
        assert_eq!(
            chunks(VIDEO_CSID, VIDEO, 1, 90, &[1], Some((100, 1))).unwrap()[0],
            VIDEO_CSID as u8
        );
        assert_eq!(
            chunks(VIDEO_CSID, VIDEO, 2, 110, &[1], Some((100, 1))).unwrap()[0],
            VIDEO_CSID as u8
        );
        let oversized = vec![0u8; MAX_U24 + 1];
        assert!(chunks(VIDEO_CSID, VIDEO, 1, 0, &oversized, None).is_err());
    }

    #[test]
    fn chunk_reader_enforces_message_stream_and_in_flight_limits() {
        let mut reader = ChunkReader::default();
        let too_big = (MAX_MESSAGE_BYTES as u32 + 1).to_be_bytes();
        reader
            .push(&[
                VIDEO_CSID as u8,
                0,
                0,
                0,
                too_big[1],
                too_big[2],
                too_big[3],
                VIDEO,
                1,
                0,
                0,
                0,
            ])
            .unwrap();
        assert!(reader.next().is_err());

        let mut reader = ChunkReader::default();
        for i in 0..MAX_CHUNK_STREAMS {
            let hdr = [0, i as u8, 0, 0, 0, 0, 0, 0, AUDIO, 1, 0, 0, 0];
            reader.push(&hdr).unwrap();
            assert!(reader.next().unwrap().is_some());
        }
        let extra = [
            0,
            MAX_CHUNK_STREAMS as u8,
            0,
            0,
            0,
            0,
            0,
            0,
            AUDIO,
            1,
            0,
            0,
            0,
        ];
        reader.push(&extra).unwrap();
        assert!(reader.next().is_err());

        let mut reader = ChunkReader {
            chunk_size: 800 * 1024,
            ..ChunkReader::default()
        };
        let len = (900 * 1024u32).to_be_bytes();
        let body = vec![0u8; 800 * 1024];
        for csid in [3u8, 4u8] {
            reader
                .push(&[csid, 0, 0, 0, len[1], len[2], len[3], VIDEO, 1, 0, 0, 0])
                .unwrap();
            reader.push(&body).unwrap();
            assert!(reader.next().unwrap().is_none());
        }
        reader
            .push(&[5, 0, 0, 0, len[1], len[2], len[3], VIDEO, 1, 0, 0, 0])
            .unwrap();
        assert!(reader.next().is_err());
        reader.abort(3);
        assert_eq!(reader.in_flight, 800 * 1024);
        assert!(reader.next().unwrap().is_none());

        let mut reader = ChunkReader::default();
        let flood = vec![0u8; MAX_IN_FLIGHT_BYTES + 1];
        assert!(reader.push(&flood).is_err());
    }

    fn loopback_pair() -> (TcpStream, TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    #[test]
    fn control_messages_window_and_stream_id_are_validated() {
        let (client, _peer) = loopback_pair();
        let mut conn = Connection::new(Transport::Plain(client), "live_123_abc");
        for bad in [
            0,
            1,
            127,
            MAX_CHUNK_SIZE as u32 + 1,
            0x7fff_ffff,
            0x8000_0080,
        ] {
            let msg = Message {
                csid: CONTROL_CSID,
                stream: 0,
                type_id: SET_CHUNK_SIZE,
                payload: bad.to_be_bytes().to_vec(),
            };
            assert!(conn.handle(msg).is_err(), "chunk size {bad}");
        }
        for good in [MIN_CHUNK_SIZE as u32, MAX_CHUNK_SIZE as u32] {
            let msg = Message {
                csid: CONTROL_CSID,
                stream: 0,
                type_id: SET_CHUNK_SIZE,
                payload: good.to_be_bytes().to_vec(),
            };
            assert!(conn.handle(msg).unwrap().is_none());
            assert_eq!(conn.reader.chunk_size, good as usize);
        }
        for type_id in SET_CHUNK_SIZE..=SET_PEER_BANDWIDTH {
            for (csid, stream) in [(COMMAND_CSID, 0), (CONTROL_CSID, 1)] {
                let msg = Message {
                    csid,
                    stream,
                    type_id,
                    payload: 4096u32.to_be_bytes().to_vec(),
                };
                assert!(
                    conn.handle(msg).is_err(),
                    "type {type_id} on {csid}/{stream}"
                );
            }
        }
        // SET_PEER_BANDWIDTH replies once and never clobbers a custom ack window.
        let peer_bw = || Message {
            csid: CONTROL_CSID,
            stream: 0,
            type_id: SET_PEER_BANDWIDTH,
            payload: vec![0, 0x26, 0x25, 0xa0, 2],
        };
        conn.handle(peer_bw()).unwrap();
        let after_first = conn.bytes_sent;
        assert_eq!(after_first, 16);
        conn.handle(peer_bw()).unwrap();
        assert_eq!(conn.bytes_sent, after_first);
        conn.ask_acknowledgements(256 * 1024).unwrap();
        let after_custom = conn.bytes_sent;
        assert_eq!(after_custom, after_first + 16);
        conn.handle(peer_bw()).unwrap();
        assert_eq!(conn.bytes_sent, after_custom);

        let reply = |id: f64| {
            vec![
                Amf::string("_result"),
                Amf::Number(4.0),
                Amf::Null,
                Amf::Number(id),
            ]
        };
        assert_eq!(parse_stream_id(&reply(1.0)).unwrap(), 1);
        assert_eq!(
            parse_stream_id(&reply(f64::from(u32::MAX))).unwrap(),
            u32::MAX
        );
        for bad in [
            0.0,
            -1.0,
            1.5,
            f64::NAN,
            f64::INFINITY,
            f64::from(u32::MAX) + 1.0,
        ] {
            assert!(parse_stream_id(&reply(bad)).is_err(), "stream id {bad}");
        }
    }

    #[test]
    fn start_ignores_late_fc_publish_error_and_uses_zero_publish_txn() {
        let (client, mut peer) = loopback_pair();
        let mut conn = Connection::new(Transport::Plain(client), "live_123_abc?x=1");
        conn.reader.chunk_size = CHUNK_SIZE;
        let send_cmd = |peer: &mut TcpStream, values: &[Amf]| {
            let wire =
                chunks(COMMAND_CSID, COMMAND_AMF0, 0, 0, &amf::encode(values), None).unwrap();
            peer.write_all(&wire).unwrap();
        };
        send_cmd(
            &mut peer,
            &[
                Amf::string("_result"),
                Amf::Number(1.0),
                Amf::object(&[("fmsVer", Amf::string("FMS/3"))]),
                Amf::object(&[("code", Amf::string("NetConnection.Connect.Success"))]),
            ],
        );
        send_cmd(
            &mut peer,
            &[
                Amf::string("_result"),
                Amf::Number(4.0),
                Amf::Null,
                Amf::Number(1.0),
            ],
        );
        send_cmd(
            &mut peer,
            &[
                Amf::string("_error"),
                Amf::Number(3.0),
                Amf::Null,
                Amf::object(&[("code", Amf::string("NetConnection.Call.Failed"))]),
            ],
        );
        send_cmd(
            &mut peer,
            &[
                Amf::string("onStatus"),
                Amf::Number(0.0),
                Amf::Null,
                Amf::object(&[
                    ("level", Amf::string("status")),
                    ("code", Amf::string("NetStream.Publish.Start")),
                ]),
            ],
        );
        let stop = AtomicBool::new(false);
        let until = Until {
            deadline: Instant::now() + Duration::from_secs(5),
            stop: &stop,
        };
        let server = ServerUrl::parse("rtmp://127.0.0.1/live").unwrap();
        conn.start(&server, "live_123_abc?x=1", until, false)
            .unwrap();
        assert_eq!(conn.stream_id, 1);

        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut sent = vec![0u8; conn.bytes_sent as usize];
        peer.read_exact(&mut sent).unwrap();
        let mut reader = ChunkReader {
            chunk_size: CHUNK_SIZE,
            ..ChunkReader::default()
        };
        reader.push(&sent).unwrap();
        let mut publish_txn = None;
        while let Some(msg) = reader.next().unwrap() {
            let values = amf::decode(&msg.payload).unwrap();
            if values.first().and_then(Amf::as_str) == Some("publish") {
                publish_txn = values.get(1).and_then(Amf::as_f64);
            }
        }
        assert_eq!(publish_txn, Some(0.0));
    }

    #[test]
    fn poll_is_nonblocking_bounded_and_redacts_refusals() {
        let (client, mut peer) = loopback_pair();
        let mut conn = Connection::new(Transport::Plain(client), "live_123_abc?bandwidthtest=true");
        conn.transport
            .tcp()
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let began = Instant::now();
        conn.poll().unwrap();
        assert!(began.elapsed() < Duration::from_secs(1));
        // Blocking mode is restored after `poll()`.
        conn.transport
            .tcp()
            .set_read_timeout(Some(Duration::from_millis(60)))
            .unwrap();
        let began = Instant::now();
        let mut one = [0u8; 1];
        let _ = conn.transport.read(&mut one);
        assert!(began.elapsed() >= Duration::from_millis(20));

        // A burst of inbound data stops at the per-poll byte cap.
        let ack = chunks(
            CONTROL_CSID,
            ACKNOWLEDGEMENT,
            0,
            0,
            &1u32.to_be_bytes(),
            None,
        )
        .unwrap();
        let flood = ack.repeat((128 * 1024) / ack.len());
        peer.set_nonblocking(true).unwrap();
        let mut written = 0;
        while written < flood.len() {
            match peer.write(&flood[written..]) {
                Ok(0) => break,
                Ok(n) => written += n,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => panic!("{err}"),
            }
        }
        conn.transport
            .tcp()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(conn.transport.tcp().peek(&mut one).unwrap(), 1);
        conn.poll().unwrap();
        assert!(conn.received > 0);
        assert!(conn.received <= (POLL_MAX_BYTES + 16 * 1024) as u64);

        // Post-publish `onStatus` errors redact full and bare keys and
        // classify auth/bad-name codes as `ServerRefused`.
        for (code, expected_refused) in [
            ("NetStream.Publish.BadName", true),
            ("NetStream.Failed", false),
        ] {
            let (client, mut peer) = loopback_pair();
            let mut conn =
                Connection::new(Transport::Plain(client), "live_123_abc?bandwidthtest=true");
            conn.reader.chunk_size = CHUNK_SIZE;
            let body = amf::encode(&[
                Amf::string("onStatus"),
                Amf::Number(0.0),
                Amf::Null,
                Amf::object(&[
                    ("level", Amf::string("error")),
                    ("code", Amf::string(code)),
                    (
                        "description",
                        Amf::string("live_123_abc?bandwidthtest=true / live_123_abc"),
                    ),
                ]),
            ]);
            let wire = chunks(COMMAND_CSID, COMMAND_AMF0, 0, 0, &body, None).unwrap();
            peer.write_all(&wire).unwrap();
            let mut got = None;
            for _ in 0..100 {
                if let Err(err) = conn.poll() {
                    got = Some(err);
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let err = got.expect("onStatus error");
            assert_eq!(is_server_refused(&err), expected_refused, "{code}");
            let text = format!("{err:#}");
            assert!(!text.contains("live_123_abc"), "{text}");
            assert!(text.contains("<stream key>"), "{text}");
        }
    }

    #[test]
    fn rtmps_open_waits_past_read_slice_and_cancels_on_stop() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let accepted = Arc::new(AtomicBool::new(false));
        let stop_s = stop.clone();
        let accepted_s = accepted.clone();
        let handle = std::thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            accepted_s.store(true, Ordering::SeqCst);
            peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut buf = [0u8; 256];
            if peer.read(&mut buf).unwrap_or(0) == 0 {
                return false;
            }
            std::thread::sleep(Duration::from_millis(250));
            stop_s.store(true, Ordering::SeqCst);
            loop {
                match peer.read(&mut buf) {
                    Ok(0) => return true,
                    Ok(_) => continue,
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                        ) =>
                    {
                        return false;
                    }
                    Err(_) => return true,
                }
            }
        });
        let server = ServerUrl::parse(&format!("rtmps://127.0.0.1:{}/live", addr.port())).unwrap();
        let began = Instant::now();
        let err = open(
            &server,
            Until {
                deadline: began + Duration::from_secs(5),
                stop: &stop,
            },
        )
        .err()
        .expect("stalled TLS handshake should stop");
        let elapsed = began.elapsed();
        if !accepted.load(Ordering::SeqCst) {
            let _ = TcpStream::connect(addr);
        }
        let closed = handle.join().unwrap();
        assert!(
            stop.load(Ordering::SeqCst),
            "TLS handshake failed before stop (at {elapsed:?}): {err:#}"
        );
        assert!(
            err.to_string().contains("stopped while connecting"),
            "{err:#}"
        );
        assert!(elapsed < Duration::from_secs(3), "cancel took {elapsed:?}");
        assert!(closed, "worker socket was not shut down after stop");
    }
}
