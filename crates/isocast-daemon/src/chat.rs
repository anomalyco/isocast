//! Live chat is demand-driven. Only socket workers touch Twitch. They do
//! not hold the engine lock, and never forward errors or lines to logs.

use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use isocast_chat::{
    Feed,
    twitch::{self, Command},
};
use isocast_protocol::api::{Event, RpcError};
use isocast_protocol::chat::{Item, Read, ReadParams, SiteState, SiteStatus};
use parking_lot::{Condvar, Mutex};
use tungstenite::{Message, client_tls_with_config, protocol::WebSocketConfig};

use crate::{Daemon, UnixStream};

const INTERVAL: Duration = Duration::from_millis(100);
const DEMAND: Duration = Duration::from_secs(60);
const GAP: Duration = Duration::from_secs(30);
const UNAVAILABLE: &str = "Can't reach Twitch chat";
const DISCONNECTED: &str = "Lost the connection to Twitch chat";

#[derive(Default)]
pub(super) struct Chat {
    configured: AtomicBool,
    inner: Mutex<Inner>,
    changed: Condvar,
}

#[derive(Default)]
struct Inner {
    rooms: Vec<Room>,
    feed: Feed,
    last_read: Option<Instant>,
    workers: usize,
    serial: u64,
    waiting: usize,
    remote_waiting: usize,
    announced: Option<Instant>,
    pending: bool,
}

struct Room {
    status: SiteStatus,
    worker: Option<u64>,
    gap: Option<Instant>,
    retry: Instant,
    delay: u64,
    second: Instant,
    messages: u32,
}

impl Room {
    fn new(channel: String) -> Self {
        Self {
            status: SiteStatus {
                site: "twitch".into(),
                channel,
                state: SiteState::Idle,
                last_error: None,
                messages_per_second: 0,
            },
            worker: None,
            gap: None,
            retry: Instant::now(),
            delay: 1,
            second: Instant::now(),
            messages: 0,
        }
    }

    fn rate(&mut self) {
        let elapsed = self.second.elapsed();
        if elapsed.as_secs() >= 1 {
            self.status.messages_per_second =
                (self.messages as f64 / elapsed.as_secs_f64()).round() as u32;
            self.second = Instant::now();
            self.messages = 0;
        }
    }

    // After a timed-out gap there is nothing left to clear on idle or removal.
    fn needs_clear(&self) -> bool {
        self.status.state == SiteState::Reading || self.gap.is_some()
    }

    fn failed(&mut self, reason: &'static str) {
        if self.status.state == SiteState::Reading {
            self.gap = Some(Instant::now());
        }
        self.worker = None;
        self.status.state = SiteState::Retrying;
        self.status.last_error = Some(reason.into());
        self.retry = Instant::now() + Duration::from_secs(self.delay);
        self.delay = (self.delay * 2).min(30);
    }
}

impl Inner {
    fn room(&mut self, worker: u64) -> Option<&mut Room> {
        self.rooms.iter_mut().find(|r| r.worker == Some(worker))
    }

    fn status(&self) -> Vec<SiteStatus> {
        self.rooms.iter().map(|room| room.status.clone()).collect()
    }

    fn clear(&mut self, channel: &str) {
        self.feed.clear(channel, "gap");
        self.pending = true;
    }

    fn announce(&mut self, daemon: &Daemon) {
        if self.pending && self.announced.is_none_or(|at| at.elapsed() >= INTERVAL) {
            self.pending = false;
            self.announced = Some(Instant::now());
            daemon.send_event(Event::ChatChanged {
                next: self.feed.next(),
            });
        }
    }
}

impl Chat {
    pub(super) fn status(&self) -> Option<isocast_protocol::chat::Status> {
        if !self.configured.load(Ordering::Acquire) {
            return None;
        }
        let inner = self.inner.lock();
        let (entries, bytes) = inner.feed.storage();
        Some(isocast_protocol::chat::Status {
            sites: inner.status(),
            entries,
            bytes,
            waiting: inner.waiting,
        })
    }

    pub(super) fn stop(&self) {
        let mut inner = self.inner.lock();
        inner.rooms.clear();
        self.changed.notify_all();
    }
}

impl Daemon {
    pub(super) fn configure_chat(&self) {
        let state = self.state.read();
        let channels = state
            .setup
            .as_ref()
            .map_or(&[][..], |s| s.chat.channels.as_slice());
        if channels.is_empty() && !self.chat.configured.load(Ordering::Acquire) {
            return;
        }
        let mut inner = self.chat.inner.lock();
        let mut old = std::mem::take(&mut inner.rooms);
        for channel in channels {
            let name = channel.channel.to_ascii_lowercase();
            let room = old
                .iter()
                .position(|r| r.status.channel == name)
                .map(|i| old.swap_remove(i))
                .unwrap_or_else(|| Room::new(name));
            inner.rooms.push(room);
        }
        drop(state);
        for room in old {
            if room.needs_clear() {
                inner.clear(&room.status.channel);
            }
        }
        self.chat
            .configured
            .store(!inner.rooms.is_empty(), Ordering::Release);
        self.chat.changed.notify_all();
        inner.announce(self);
    }

    /// Called by the existing idle monitor and on reads. Empty profiles
    /// have no chat thread, allocation for entries or polling of the engine.
    pub(super) fn tick_chat(self: &Arc<Self>, read: bool) {
        if !read && !self.chat.configured.load(Ordering::Acquire) && !self.chat.inner.lock().pending
        {
            return;
        }
        let streaming = self.state.read().streaming();
        let mut inner = self.chat.inner.lock();
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        if read {
            inner.last_read = Some(Instant::now());
        }
        let active = streaming || inner.last_read.is_some_and(|at| at.elapsed() < DEMAND);
        for i in 0..inner.rooms.len() {
            let room = &mut inner.rooms[i];
            room.rate();
            if !active {
                if room.status.state != SiteState::Idle {
                    let clear = room.needs_clear();
                    let channel = room.status.channel.clone();
                    *room = Room::new(channel.clone());
                    if clear {
                        inner.clear(&channel);
                    }
                }
                continue;
            }
            if room.gap.is_some_and(|at| at.elapsed() >= GAP) {
                room.gap = None;
                let channel = room.status.channel.clone();
                inner.clear(&channel);
            }
            let room = &inner.rooms[i];
            if room.worker.is_some() || room.retry > Instant::now() || inner.workers >= 8 {
                continue;
            }
            let channel = room.status.channel.clone();
            inner.serial += 1;
            let worker = inner.serial;
            inner.rooms[i].worker = Some(worker);
            inner.rooms[i].status.state = SiteState::Connecting;
            let daemon = self.clone();
            let spawned = std::thread::Builder::new()
                .name("Twitch chat".into())
                .spawn(move || {
                    let reason = listen(&daemon, worker, &channel)
                        .err()
                        .unwrap_or(DISCONNECTED);
                    let mut inner = daemon.chat.inner.lock();
                    inner.workers -= 1;
                    if let Some(room) = inner.room(worker) {
                        room.failed(reason);
                    }
                });
            if spawned.is_ok() {
                inner.workers += 1;
            } else {
                inner.rooms[i].failed("Can't start the chat reader");
            }
        }
        if inner.pending {
            self.chat.changed.notify_all();
            inner.announce(self);
        }
    }

    pub(super) fn chat_read(
        self: &Arc<Self>,
        params: ReadParams,
        connection: Option<&UnixStream>,
    ) -> Result<Read, RpcError> {
        params.check().map_err(|message| RpcError {
            code: RpcError::INVALID_PARAMS,
            message: format!("params.{message}"),
        })?;
        self.tick_chat(true);
        let mut inner = self.chat.inner.lock();
        // Park the connection's own thread. No engine, output or worker
        // lock survives the wait. Leave remote connection slots for controls.
        if params.wait_seconds > 0. && !inner.feed.ready(params.after) {
            let remote = connection.is_some_and(|c| c.peer().is_some());
            if inner.waiting >= 32 || (remote && inner.remote_waiting >= 8) {
                return Err(RpcError {
                    code: RpcError::WRONG_STATE,
                    message: "wait_seconds: at most 32 waiting readers (8 remote); retry with 0"
                        .into(),
                });
            }
            inner.waiting += 1;
            inner.remote_waiting += usize::from(remote);
            let until = Instant::now() + Duration::from_secs_f64(params.wait_seconds);
            while !inner.feed.ready(params.after) && !self.shutting_down.load(Ordering::SeqCst) {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() || connection.is_some_and(UnixStream::hung_up) {
                    break;
                }
                self.chat
                    .changed
                    .wait_for(&mut inner, left.min(Duration::from_millis(250)));
            }
            inner.waiting -= 1;
            inner.remote_waiting -= usize::from(remote);
        }
        let sites = inner.status();
        let page = inner.feed.page(&params);
        drop(inner);
        page.read(sites).map_err(|_| RpcError {
            code: RpcError::FAILED,
            message: "couldn't read chat".into(),
        })
    }
}

fn listen(daemon: &Daemon, worker: u64, channel: &str) -> Result<(), &'static str> {
    let test = std::env::var("ISOCAST_TEST_TWITCH_CHAT")
        .ok()
        .and_then(|s| s.strip_prefix("ws://127.0.0.1:")?.parse::<u16>().ok());
    let (host, port, url) = match test {
        Some(port) => ("127.0.0.1", port, format!("ws://127.0.0.1:{port}")),
        None => (
            "irc-ws.chat.twitch.tv",
            443,
            "wss://irc-ws.chat.twitch.tv/".into(),
        ),
    };
    let timeout = Duration::from_secs(5);
    let tcp = (host, port)
        .to_socket_addrs()
        .map_err(|_| UNAVAILABLE)?
        .take(4)
        .find_map(|addr| TcpStream::connect_timeout(&addr, timeout).ok())
        .ok_or(UNAVAILABLE)?;
    tcp.set_read_timeout(Some(timeout))
        .map_err(|_| UNAVAILABLE)?;
    tcp.set_write_timeout(Some(timeout))
        .map_err(|_| UNAVAILABLE)?;
    let control = tcp.try_clone().map_err(|_| UNAVAILABLE)?;
    let config = WebSocketConfig::default()
        .read_buffer_size(8192)
        .write_buffer_size(1024)
        .max_write_buffer_size(8192)
        .max_frame_size(Some(65536))
        .max_message_size(Some(65536));
    let (mut socket, _) =
        client_tls_with_config(url.as_str(), tcp, Some(config), None).map_err(|_| UNAVAILABLE)?;
    control
        .set_read_timeout(Some(INTERVAL))
        .map_err(|_| UNAVAILABLE)?;
    if daemon.chat.inner.lock().room(worker).is_none() {
        return Ok(());
    }
    let guest = 10_000 + chrono::Utc::now().timestamp_subsec_nanos() % 90_000;
    for line in [
        "CAP REQ :twitch.tv/tags twitch.tv/commands",
        &format!("NICK justinfan{guest}"),
        &format!("JOIN #{channel}"),
    ] {
        socket.send(Message::text(line)).map_err(|_| UNAVAILABLE)?;
    }
    let started = Instant::now();
    let mut heard = started;
    let mut asked = false;
    let mut joined = false;
    loop {
        {
            let mut inner = daemon.chat.inner.lock();
            inner.announce(daemon);
            if inner.room(worker).is_none() {
                return Ok(());
            }
        }
        if !joined && started.elapsed() > timeout {
            return Err("Twitch didn't confirm the channel");
        }
        if heard.elapsed().as_secs() >= 75 {
            return Err(DISCONNECTED);
        }
        if !asked && heard.elapsed().as_secs() >= 60 {
            socket
                .send(Message::text("PING :isocast"))
                .map_err(|_| DISCONNECTED)?;
            asked = true;
        }
        let frame = match socket.read() {
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) | Ok(Message::Close(_)) => return Err(DISCONNECTED),
            Ok(frame) => frame,
        };
        heard = Instant::now();
        asked = false;
        let Message::Text(text) = frame else { continue };
        for line in text.split("\r\n") {
            match twitch::parse(line) {
                Some(Command::Ping(args)) => socket
                    .send(Message::text(format!("PONG {args}")))
                    .map_err(|_| DISCONNECTED)?,
                Some(Command::Reconnect) => return Err("Twitch asked to reconnect"),
                Some(Command::Suspended(room)) if room.eq_ignore_ascii_case(channel) => {
                    return Err("Twitch suspended the channel");
                }
                Some(Command::Joined(name)) if name.eq_ignore_ascii_case(channel) => {
                    let mut inner = daemon.chat.inner.lock();
                    let Some(room) = inner.room(worker) else {
                        return Ok(());
                    };
                    joined = true;
                    room.delay = 1;
                    room.status.state = SiteState::Reading;
                    room.status.last_error = None;
                    if room.gap.take().is_some() {
                        inner.clear(channel);
                        daemon.chat.changed.notify_all();
                    }
                }
                Some(Command::Entry(name, item))
                    if joined && name.eq_ignore_ascii_case(channel) =>
                {
                    let mut inner = daemon.chat.inner.lock();
                    let Some(room) = inner.room(worker) else {
                        return Ok(());
                    };
                    if matches!(item, Item::Message(_)) {
                        room.messages = room.messages.saturating_add(1);
                    }
                    inner.feed.push(channel, item);
                    inner.pending = true;
                    daemon.chat.changed.notify_all();
                }
                _ => {}
            }
        }
    }
}
