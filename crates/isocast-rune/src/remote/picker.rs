//! DNS-SD suggests addresses only. Neither an advertisement nor a typed
//! address is a trusted target for `open_window`; only a paired id is.
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, Sender};

use anyhow::{Context, Result, ensure};
use isocast_client::{Engine, remote};
use isocast_discovery::{self as discovery, Event, Found};
use isocast_protocol::remote::{DEFAULT_PORT, RemotePeer};
use rune::{El, InputMode, SecretString, Tx, col, row, task};

use super::{THIS_MACHINE, available, group, line, note, problem, removal, sheet};
use crate::{App, engine, kit};

#[derive(Default)]
pub(super) struct Picker {
    paired: Vec<RemotePeer>,
    nearby: BTreeMap<String, Found>,
    watch: Option<Watch>,
    discovery_error: Option<String>,
    job: Option<task::Reply<Result<Update>>>,
    error: Option<String>,
    step: Step,
    focus: Option<&'static str>,
    address: String,
    code: SecretString,
    public: bool,
    confirmed: bool,
}

impl Picker {
    pub(super) fn busy(&self) -> bool {
        self.job.is_some()
    }
}

#[derive(Default)]
enum Step {
    #[default]
    List,
    Address,
    Code,
    Done {
        id: String,
        name: String,
    },
}

enum Update {
    Loaded(Vec<RemotePeer>),
    Checked { local: bool },
    Paired(RemotePeer),
    Forgotten(String),
    Opened,
}

// Starting a watch can wait for the OS resolver, and dropping it joins
// its worker. Keep both operations on the owning thread. Closing the sheet
// or switching discovery off drops the sender and releases that thread.
struct Watch {
    _lifetime: Sender<()>,
    events: Receiver<Event>,
}

impl Watch {
    fn start(wake: Option<rune::Waker>) -> std::io::Result<Self> {
        let (lifetime, stop) = mpsc::channel();
        let (send, events) = mpsc::sync_channel(discovery::MAX_ENGINES * 2);
        let deliver = move |event| {
            if send.try_send(event).is_ok()
                && let Some(wake) = &wake
            {
                wake();
            }
        };
        std::thread::Builder::new()
            .name("isocast-engine-picker".into())
            .spawn(move || match discovery::watch(Box::new(deliver.clone())) {
                Ok(_watch) => {
                    let _ = stop.recv();
                }
                Err(e) => deliver(Event::Error(format!("{e:#}"))),
            })?;
        Ok(Self {
            _lifetime: lifetime,
            events,
        })
    }
}

fn background(s: &mut App, work: impl FnOnce() -> Result<Update> + Send + 'static) {
    if s.headless || s.remote.picker.busy() || s.dialog != "remote" {
        return;
    }
    let p = &mut s.remote.picker;
    p.error = None;
    match task::spawn_reply("isocast-remote", s.waker.clone(), work) {
        Ok(job) => p.job = Some(job),
        Err(e) => p.error = Some(format!("Couldn’t start the remote operation: {e}")),
    }
}

pub(super) fn start(s: &mut App) {
    if s.headless || s.remote.picker.busy() {
        return;
    }
    let p = &mut s.remote.picker;
    p.nearby.clear();
    p.discovery_error = None;
    p.watch = None;
    if engine::is_local() && s.remote.control_others {
        match Watch::start(s.waker.clone()) {
            Ok(watch) => p.watch = Some(watch),
            Err(e) => p.discovery_error = Some(e.to_string()),
        }
    }
    background(s, || remote::engines().map(Update::Loaded));
}

pub(super) fn poll(s: &mut App, tx: &mut Tx) -> bool {
    let p = &mut s.remote.picker;
    let mut changed = false;
    if let Some(key) = p.focus.take() {
        tx.focus(key, true);
        changed = true;
    }
    if let Some(watch) = &p.watch {
        for event in watch.events.try_iter().take(discovery::MAX_ENGINES * 2) {
            changed = true;
            match event {
                Event::Found(found) => {
                    p.discovery_error = None;
                    // Bound the UI's cache even if a burst filled the queue
                    // and a removal was lost.
                    if p.nearby.len() < discovery::MAX_ENGINES || p.nearby.contains_key(&found.name)
                    {
                        p.nearby.insert(found.name.clone(), found);
                    }
                }
                Event::Lost { name } => {
                    p.nearby.remove(&name);
                }
                Event::Error(error) => p.discovery_error = Some(error),
            }
        }
    }
    let Some(result) = p.job.as_mut().and_then(task::Reply::take) else {
        return changed;
    };
    p.job = None;
    match result
        .map_err(anyhow::Error::from)
        .and_then(|answer| answer)
    {
        Ok(Update::Loaded(peers)) => p.paired = peers,
        Ok(Update::Checked { local: true }) => {
            p.step = Step::Code;
            tx.focus("remote-code", true);
        }
        Ok(Update::Checked { local: false }) => {
            p.public = true;
            tx.focus("remote-confirm-address", true);
        }
        Ok(Update::Paired(peer)) => {
            p.step = Step::Done {
                id: peer.id.clone(),
                name: peer.name.clone(),
            };
            p.paired.retain(|known| known.id != peer.id);
            p.paired.push(peer);
            tx.focus("remote-next", true);
        }
        Ok(Update::Forgotten(id)) => p.paired.retain(|peer| peer.id != id),
        Ok(Update::Opened) => s.close_dialog(),
        Err(error) => {
            let message = format!("{error:#}");
            p.error = Some(match p.step {
                Step::Code => {
                    tx.focus("remote-code", true);
                    pair_error(&message)
                }
                Step::Address => {
                    tx.focus("remote-address", true);
                    message
                }
                _ => message,
            });
        }
    }
    true
}

fn open_engine(s: &mut App, id: Option<&str>) {
    let engine = match id {
        Some(id) if s.remote.picker.paired.iter().any(|peer| peer.id == id) => {
            Engine::Remote { target: id.into() }
        }
        None if !engine::is_local() => Engine::Local,
        _ => return,
    };
    // The new process runs the client's normal pin, hello and build checks.
    background(s, move || {
        engine::open_window(&engine).map(|()| Update::Opened)
    });
}

pub(super) fn local_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_private()
                || v4.is_link_local()
                || v4.is_loopback()
                || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

// Check *all* answers before asking for a code. This is a warning about
// internet addresses, never an identity check or a substitute for pairing.
fn check_address(address: &str) -> Result<Update> {
    let target = address.strip_prefix("tls://").unwrap_or(address);
    ensure!(
        !target.is_empty()
            && !target
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '/' | '@' | '?' | '#')),
        "Enter a host or IP address, optionally followed by a port."
    );
    let local = if let Ok(ip) = target.parse::<IpAddr>() {
        local_ip(ip)
    } else if let Ok(socket) = target.parse::<SocketAddr>() {
        ensure!(socket.port() != 0, "Use a port from 1 to 65535.");
        local_ip(socket.ip())
    } else if let Some(ip) = target.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        local_ip(
            ip.parse()
                .context("Enter an IPv6 address between the brackets.")?,
        )
    } else {
        let (host, port) = match target.rsplit_once(':') {
            Some((host, port)) => (
                host,
                port.parse::<u16>().context("Use a port from 1 to 65535.")?,
            ),
            None => (target, DEFAULT_PORT),
        };
        ensure!(
            !host.is_empty() && !host.contains(':') && port != 0,
            "Enter a host and a valid port."
        );
        let mut addresses = (host, port)
            .to_socket_addrs()
            .context("Couldn’t find that host. Check the engine address.")?
            .peekable();
        ensure!(
            addresses.peek().is_some(),
            "No addresses found for this host."
        );
        addresses.all(|socket| local_ip(socket.ip()))
    };
    Ok(Update::Checked { local })
}

fn pair_error(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    if lower.contains("identity changed") {
        "This engine’s identity changed. Forget it in Remote Engines, then pair again.".into()
    } else if lower.contains("confirmation failed") {
        "The code didn’t match. Show a new code on the engine. Three wrong attempts pause pairing for a minute.".into()
    } else if lower.contains("expired")
        || lower.contains("timed out")
        || lower.contains("pairing is closed")
    {
        "The pairing window closed or timed out. Show a new code on the engine.".into()
    } else if lower.contains("could not connect") || lower.contains("could not be resolved") {
        format!("Check that the engine is reachable and showing a pairing code. {message}")
    } else {
        message.into()
    }
}

fn add(s: &mut App, address: &str) {
    if !engine::is_local() || !s.remote.control_others || s.remote.picker.busy() {
        return;
    }
    s.remote.confirm = None;
    let p = &mut s.remote.picker;
    p.step = Step::Address;
    p.address = address.into();
    p.public = false;
    p.confirmed = false;
    p.error = None;
    p.code.clear();
    if address.is_empty() {
        p.focus = Some("remote-address");
    } else {
        advance(s);
    }
}

fn advance(s: &mut App) {
    let p = &mut s.remote.picker;
    if !engine::is_local() || !s.remote.control_others || p.busy() || s.headless {
        return;
    }
    match &p.step {
        Step::List => {}
        Step::Address if !p.address.trim().is_empty() => {
            if p.public {
                if p.confirmed {
                    p.step = Step::Code;
                    p.focus = Some("remote-code");
                }
                return;
            }
            p.address = p.address.trim().into();
            let address = p.address.clone();
            background(s, move || check_address(&address));
        }
        Step::Code if p.code.len() == 6 => {
            let address = p.address.clone();
            // Each attempt consumes a code, including unsuccessful ones.
            let code = std::mem::take(&mut p.code);
            background(s, move || {
                code.expose_secret(|code| remote::pair(&address, code, None))
                    .map(Update::Paired)
            });
        }
        Step::Done { id, .. } => {
            let id = id.clone();
            open_engine(s, Some(&id));
        }
        _ => {}
    }
}

fn back(s: &mut App) {
    let p = &mut s.remote.picker;
    if !p.busy() {
        p.step = Step::List;
        p.focus = Some("remote-add");
        p.error = None;
        p.code.clear();
        p.address.clear();
    }
}

fn details(name: &str, address: &str) -> El {
    col()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(2.0)
        .child(kit::label(name).truncate_fade().help(name))
        .child(
            kit::mono(address)
                .color(kit::dim())
                .truncate_middle()
                .help(address),
        )
}

fn discovered_address(found: &Found) -> String {
    // Prefer the host so a DHCP change doesn't invalidate the pairing.
    let host = found.host.trim_end_matches('.');
    if host.is_empty() {
        found
            .addrs
            .first()
            .map(ToString::to_string)
            .unwrap_or_default()
    } else {
        format!("{host}:{}", found.port)
    }
}

pub(super) fn engines(s: &App) -> El {
    let p = &s.remote.picker;
    let current = engine::current();
    let local = current.is_local();
    let hello = engine::hello();
    let here = || kit::label("This window").color(kit::accent());
    let mut list = group("Engines").child(line().child(kit::label(THIS_MACHINE).grow(1.0)).child(
        if local {
            here()
        } else {
            kit::button("remote-open-local", "Open", |s| open_engine(s, None))
                .label(format!("Open {THIS_MACHINE}"))
        },
    ));
    for peer in &p.paired {
        let address = peer
            .address
            .as_deref()
            .unwrap_or_default()
            .trim_start_matches("tls://");
        let active = match &current {
            Engine::Local => false,
            Engine::Remote { target } => hello
                .as_ref()
                .and_then(|h| h.engine_id.as_ref())
                .map_or_else(
                    || {
                        target == &peer.id
                            || target == &peer.name
                            || target.trim_start_matches("tls://") == address
                    },
                    |id| id == &peer.id,
                ),
        };
        let id = peer.id.clone();
        let mut item = line().child(details(&peer.name, address)).child(if active {
            here()
        } else {
            kit::button(format!("remote-open-{id}"), "Open", move |s| {
                open_engine(s, Some(&id))
            })
            .label(format!("Open {} in a new window", peer.name))
        });
        if local {
            let id = peer.id.clone();
            item = item.child(removal(
                s,
                format!("remote-forget-{id}"),
                "Forget",
                &peer.name,
                move |s| {
                    let id = id.clone();
                    background(s, move || {
                        remote::forget(&id)?;
                        Ok(Update::Forgotten(id))
                    });
                },
            ));
        }
        list = list.child(item);
    }
    if let Some(error) = &p.error {
        list = list.child(problem(error));
    }
    if p.busy() {
        list = list.child(note("Working…"));
    }
    if !local {
        return available(list, !p.busy());
    }
    if !p.paired.is_empty() {
        list = list.child(note(
            "Forget removes the pairing here. Revoke access on the engine to disconnect this app.",
        ));
    }
    let own = s.remote.access.identity_id();
    let mut network = group("On This Network");
    let mut any = false;
    for f in p.nearby.values() {
        if own == Some(f.txt.id.as_str()) || p.paired.iter().any(|peer| peer.id == f.txt.id) {
            continue;
        }
        let address = discovered_address(f);
        if address.is_empty() {
            continue;
        }
        any = true;
        let name = if f.txt.name.is_empty() {
            &f.name
        } else {
            &f.txt.name
        };
        network = network.child(
            line().child(details(name, &address)).child(
                kit::button(format!("remote-found-{}", f.name), "Pair…", move |s| {
                    add(s, &address)
                })
                .label(format!("Pair with {name}")),
            ),
        );
    }
    if let Some(error) = &p.discovery_error {
        network = network.child(problem(format!("Discovery unavailable: {error}")));
    } else if !any {
        network = network.child(note("No new engines found. You can add one by address."));
    }
    let actions = line()
        .justify_end()
        .child(kit::quiet("remote-refresh", "Refresh", start))
        .child(kit::button("remote-add", "Add Engine…", |s| add(s, "")));
    available(
        col().gap(16.0).child(list).child(network.child(actions)),
        !p.busy() && !s.headless,
    )
}

pub(super) fn pairing(s: &App) -> Option<El> {
    let p = &s.remote.picker;
    let mut body = col().gap(12.0);
    let (title, submit, ready, progress) = match &p.step {
        Step::List => return None,
        Step::Address => {
            let input = kit::field(
                "remote-address",
                &p.address,
                "Host or IP address, optional port",
                |s, value| {
                    let p = &mut s.remote.picker;
                    if p.busy() || !matches!(p.step, Step::Address) {
                        return;
                    }
                    p.address = value;
                    p.public = false;
                    p.confirmed = false;
                    p.error = None;
                },
            )
            .label("Engine address")
            .autofocus()
            .on_submit(|s: &mut App, _| advance(s));
            body = body
                .child(kit::label("Engine address"))
                .child(line().child(available(input, !p.busy())));
            if p.public {
                let warning =
                    "Not recommended over the internet. This host resolves to a public address.";
                let confirm = kit::toggle(
                    "remote-confirm-address",
                    "Connect anyway",
                    p.confirmed,
                    |s| {
                        s.remote.picker.confirmed = !s.remote.picker.confirmed;
                    },
                );
                body = body
                    .child(note(warning).color(kit::accent()))
                    .child(confirm.self_start());
            }
            (
                "Add Engine",
                "Next",
                !p.address.trim().is_empty() && (!p.public || p.confirmed),
                "Checking address…",
            )
        }
        Step::Code => {
            let input = p
                .code
                .expose_secret(|code| {
                    kit::password("remote-code", code, "6-digit code", |s, mut value| {
                        let p = &mut s.remote.picker;
                        if p.busy() || !matches!(p.step, Step::Code) {
                            return;
                        }
                        value.retain(|c| c.is_ascii_digit());
                        p.error = (value.len() > 6).then(|| "Enter exactly six digits.".into());
                        p.code.replace(value);
                    })
                })
                .label("Pairing code")
                .input_mode(InputMode::Numeric)
                .autofocus()
                .on_submit(|s: &mut App, _| advance(s));
            let hint = "On the engine, open Settings › Remote Engines › Pair a Computer. Enter its one-time code within 2 minutes.";
            body = body
                .child(kit::mono(&p.address).wrap_anywhere())
                .child(note(hint))
                .child(line().child(available(input, !p.busy())));
            ("Pair with Engine", "Pair", p.code.len() == 6, "Pairing…")
        }
        Step::Done { name, .. } => {
            body = body
                .child(kit::label(format!("Paired with {name}")).wrap_anywhere())
                .child(note("Open the engine in a new window."));
            ("Engine Paired", "Open", true, "Opening…")
        }
    };
    if let Some(error) = &p.error {
        body = body.child(problem(error));
    }
    if p.busy() {
        body = body.child(note(progress));
    }
    let cancel = if matches!(p.step, Step::Done { .. }) {
        "Done"
    } else {
        "Cancel"
    };
    let footer = row()
        .center_y()
        .justify_end()
        .gap(8.0)
        .child(available(
            kit::button("remote-back", cancel, back),
            !p.busy(),
        ))
        .child(available(
            kit::primary("remote-next", submit, advance).default_button(),
            ready && !p.busy(),
        ));
    Some(sheet(s, title, "remote-pairing", 472.0, body, footer))
}
