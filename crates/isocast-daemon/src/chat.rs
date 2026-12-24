//! Live chat is demand-driven. Only socket workers touch Twitch. They do
//! not hold the engine lock, and never forward errors or lines to logs.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use isocast_chat::{
    Feed,
    twitch::{self, Command},
};
use isocast_protocol::api::{Event, RpcError};
use isocast_protocol::caller::Origin;
use isocast_protocol::chat::{Item, Read, ReadParams, SiteState, SiteStatus};
use parking_lot::{Condvar, Mutex};
use tungstenite::{Message, client_tls_with_config, protocol::WebSocketConfig};

use crate::{Daemon, UnixStream};

const INTERVAL: Duration = Duration::from_millis(100);
const IDLE_READ: Duration = Duration::from_secs(15);
const DEMAND: Duration = Duration::from_secs(60);
const GAP: Duration = Duration::from_secs(30);
const MAX_WAITERS: usize = 32;
const MAX_REMOTE_WAITERS: usize = 8;
const MAX_WAITERS_PER_CALLER: usize = 4;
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
    waiting_by: HashMap<String, usize>,
    announced: Option<Instant>,
    pending: bool,
}

enum StopReason {
    Retry(&'static str),
    Suspended(&'static str),
}

struct WorkerGuard<'a> {
    chat: &'a Chat,
    worker: u64,
    reason: StopReason,
}

impl Drop for WorkerGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.chat.inner.lock();
        inner.workers = inner.workers.saturating_sub(1);
        if let Some(room) = inner.room(self.worker) {
            match self.reason {
                StopReason::Retry(reason) => room.failed(reason),
                StopReason::Suspended(reason) => room.suspend(reason),
            }
        }
    }
}

struct WaiterGuard<'a> {
    chat: &'a Chat,
    remote: bool,
    key: Option<String>,
    active: bool,
}

impl WaiterGuard<'_> {
    fn release(&mut self, inner: &mut Inner) {
        if !self.active {
            return;
        }
        self.active = false;
        inner.waiting = inner.waiting.saturating_sub(1);
        if self.remote {
            inner.remote_waiting = inner.remote_waiting.saturating_sub(1);
        }
        if let Some(key) = &self.key
            && let Some(count) = inner.waiting_by.get_mut(key)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                inner.waiting_by.remove(key);
            }
        }
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut inner = self.chat.inner.lock();
            self.release(&mut inner);
        }
    }
}

fn waiter_identity(connection: Option<&UnixStream>) -> (bool, Option<String>) {
    if let Some(plugin) = crate::PluginCaller::current() {
        return (false, Some(format!("plugin:{plugin}")));
    }
    match crate::callers::current().origin {
        Origin::Remote { client_id, .. } => (true, Some(format!("remote:{client_id}"))),
        Origin::ObsWebsocket { addr } => (true, Some(format!("obsws:{}", addr.ip()))),
        Origin::Local => match connection.and_then(UnixStream::peer) {
            Some(peer) => (true, Some(format!("remote:{}", peer.client_id))),
            // Local non-plugin callers share the 32-waiter cap (e2e chat_feed
            // opens all 32 waiters from one local process).
            None => (false, None),
        },
    }
}

struct Room {
    status: SiteStatus,
    worker: Option<u64>,
    control: Option<TcpStream>,
    paused: bool,
    gap: Option<Instant>,
    retry: Instant,
    delay: u64,
    second: Instant,
    messages: u32,
}

impl Drop for Room {
    fn drop(&mut self) {
        if let Some(control) = self.control.take() {
            let _ = control.shutdown(Shutdown::Both);
        }
    }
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
            control: None,
            paused: false,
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
        self.control = None;
        self.status.state = SiteState::Retrying;
        self.status.last_error = Some(reason.into());
        self.retry = Instant::now() + Duration::from_secs(self.delay);
        self.delay = (self.delay * 2).min(30);
    }

    fn suspend(&mut self, reason: &'static str) {
        if self.status.state == SiteState::Reading {
            self.gap = Some(Instant::now());
        }
        self.worker = None;
        self.control = None;
        self.paused = true;
        self.status.state = SiteState::Idle;
        self.status.last_error = Some(reason.into());
        self.delay = 1;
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
            let mut room = old
                .iter()
                .position(|r| r.status.channel == name)
                .map(|i| old.swap_remove(i))
                .unwrap_or_else(|| Room::new(name));
            if room.paused {
                room.paused = false;
                room.retry = Instant::now();
                room.delay = 1;
            }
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
                if room.status.state != SiteState::Idle || room.paused {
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
            if room.worker.is_some()
                || room.paused
                || room.retry > Instant::now()
                || inner.workers >= 8
            {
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
                    let mut guard = WorkerGuard {
                        chat: &daemon.chat,
                        worker,
                        reason: StopReason::Retry(DISCONNECTED),
                    };
                    if let Err(reason) = listen(&daemon, worker, &channel) {
                        guard.reason = reason;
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
        // Declared before `inner` so unwinding drops the mutex guard before
        // `WaiterGuard` re-locks it to release the slot.
        let mut waiter = WaiterGuard {
            chat: &self.chat,
            remote: false,
            key: None,
            active: false,
        };
        let mut inner = self.chat.inner.lock();
        // Park the connection's own thread. No engine, output or worker
        // lock survives the wait. Leave remote connection slots for controls.
        if params.wait_seconds > 0. && !inner.feed.ready(params.after) {
            let (remote, caller_key) = waiter_identity(connection);
            if inner.waiting >= MAX_WAITERS
                || (remote && inner.remote_waiting >= MAX_REMOTE_WAITERS)
            {
                return Err(RpcError {
                    code: RpcError::WRONG_STATE,
                    message: "wait_seconds: at most 32 waiting readers (8 remote); retry with 0"
                        .into(),
                });
            }
            if let Some(key) = &caller_key
                && inner.waiting_by.get(key).copied().unwrap_or(0) >= MAX_WAITERS_PER_CALLER
            {
                return Err(RpcError {
                    code: RpcError::WRONG_STATE,
                    message: format!(
                        "wait_seconds: at most {MAX_WAITERS_PER_CALLER} waiting readers per \
                         client; retry with 0"
                    ),
                });
            }
            inner.waiting += 1;
            inner.remote_waiting += usize::from(remote);
            if let Some(key) = &caller_key {
                *inner.waiting_by.entry(key.clone()).or_default() += 1;
            }
            waiter.remote = remote;
            waiter.key = caller_key;
            waiter.active = true;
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
            waiter.release(&mut inner);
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

fn listen(daemon: &Daemon, worker: u64, channel: &str) -> Result<(), StopReason> {
    let still_wanted = || {
        !daemon.shutting_down.load(Ordering::SeqCst)
            && daemon.chat.inner.lock().room(worker).is_some()
    };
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
    let connect_deadline = Instant::now() + timeout;
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|_| StopReason::Retry(UNAVAILABLE))?;
    let mut tcp = None;
    for addr in addrs.take(4) {
        if !still_wanted() {
            return Ok(());
        }
        let left = connect_deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        if let Ok(stream) = TcpStream::connect_timeout(&addr, left) {
            tcp = Some(stream);
            break;
        }
    }
    let tcp = tcp.ok_or(StopReason::Retry(UNAVAILABLE))?;
    tcp.set_read_timeout(Some(timeout))
        .map_err(|_| StopReason::Retry(UNAVAILABLE))?;
    tcp.set_write_timeout(Some(timeout))
        .map_err(|_| StopReason::Retry(UNAVAILABLE))?;
    let control = tcp
        .try_clone()
        .map_err(|_| StopReason::Retry(UNAVAILABLE))?;
    let cancel = tcp
        .try_clone()
        .map_err(|_| StopReason::Retry(UNAVAILABLE))?;
    {
        let mut inner = daemon.chat.inner.lock();
        if daemon.shutting_down.load(Ordering::SeqCst) {
            return Ok(());
        }
        let Some(room) = inner.room(worker) else {
            return Ok(());
        };
        room.control = Some(cancel);
    }
    let config = WebSocketConfig::default()
        .read_buffer_size(8192)
        .write_buffer_size(1024)
        .max_write_buffer_size(8192)
        .max_frame_size(Some(65536))
        .max_message_size(Some(65536));
    let (mut socket, _) = client_tls_with_config(url.as_str(), tcp, Some(config), None)
        .map_err(|_| StopReason::Retry(UNAVAILABLE))?;
    if !still_wanted() {
        return Ok(());
    }
    let guest = 10_000 + chrono::Utc::now().timestamp_subsec_nanos() % 90_000;
    for line in [
        "CAP REQ :twitch.tv/tags twitch.tv/commands",
        &format!("NICK justinfan{guest}"),
        &format!("JOIN #{channel}"),
    ] {
        socket
            .send(Message::text(line))
            .map_err(|_| StopReason::Retry(UNAVAILABLE))?;
    }
    let started = Instant::now();
    let mut heard = started;
    let mut asked = false;
    let mut joined = false;
    let mut read_timeout = Some(timeout);
    loop {
        let pending = {
            let mut inner = daemon.chat.inner.lock();
            inner.announce(daemon);
            if daemon.shutting_down.load(Ordering::SeqCst) || inner.room(worker).is_none() {
                return Ok(());
            }
            inner.pending
        };
        if !joined && started.elapsed() > timeout {
            return Err(StopReason::Retry("Twitch didn't confirm the channel"));
        }
        if heard.elapsed().as_secs() >= 75 {
            return Err(StopReason::Retry(DISCONNECTED));
        }
        if !asked && heard.elapsed().as_secs() >= 60 {
            socket
                .send(Message::text("PING :isocast"))
                .map_err(|_| StopReason::Retry(DISCONNECTED))?;
            asked = true;
        }
        // Only wake every 100 ms while a throttled `ChatChanged` waits to be
        // sent; stop, removal and idle cancel immediately via `Room::drop`.
        let now = Instant::now();
        let want_timeout = if pending {
            INTERVAL
        } else if !joined {
            timeout
                .saturating_sub(now.saturating_duration_since(started))
                .max(Duration::from_millis(1))
        } else {
            let due = if asked {
                Duration::from_secs(75)
            } else {
                Duration::from_secs(60)
            };
            due.saturating_sub(now.saturating_duration_since(heard))
                .clamp(Duration::from_millis(1), IDLE_READ)
        };
        if read_timeout != Some(want_timeout) {
            control
                .set_read_timeout(Some(want_timeout))
                .map_err(|_| StopReason::Retry(DISCONNECTED))?;
            read_timeout = Some(want_timeout);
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
            Err(_) | Ok(Message::Close(_)) => return Err(StopReason::Retry(DISCONNECTED)),
            Ok(frame) => frame,
        };
        heard = Instant::now();
        asked = false;
        let Message::Text(text) = frame else { continue };
        for line in text.split("\r\n") {
            match twitch::parse(line) {
                Some(Command::Ping(args)) => socket
                    .send(Message::text(format!("PONG {args}")))
                    .map_err(|_| StopReason::Retry(DISCONNECTED))?,
                Some(Command::Reconnect) => {
                    return Err(StopReason::Retry("Twitch asked to reconnect"));
                }
                Some(Command::Suspended(room)) if room.eq_ignore_ascii_case(channel) => {
                    return Err(StopReason::Suspended("Twitch suspended the channel"));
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
