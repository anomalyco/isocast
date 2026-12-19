//! Rune owns one state per window. Worker replies enter only at the poll
//! boundary, before the view for that frame is built.
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use rune::{Tx, Waker};

use crate::{
    canvas, client, controls, daemon::Link, desktop, diagnostics, engine, hotkeys, library, mixer,
    preview, projectors, properties, remote, scenes, session::Session, settings, sources, wizard,
};

pub struct Confirmation {
    pub title: String,
    pub body: String,
    pub action: Box<dyn FnOnce(&mut App)>,
}

pub struct Notice {
    pub message: String,
    pub error: bool,
    until: f64,
}

#[derive(Default)]
pub struct App {
    pub session: Session,
    pub client: client::ClientState,
    #[cfg(any(target_os = "macos", windows))]
    pub updater: crate::update_host::Host,
    pub feeds: preview::Feeds,
    pub waker: Option<Waker>,
    pub now: f64,
    pub width: f32,
    pub height: f32,
    pub headless: bool,
    pub layout: desktop::Layout,
    pub kit: crate::kit::State,
    pub scenes: scenes::State,
    pub sources: sources::State,
    pub canvas: canvas::State,
    pub controls: controls::State,
    pub mixer: mixer::State,
    pub properties: properties::State,
    pub settings: settings::State,
    pub remote: remote::State,
    pub library: library::State,
    pub hotkeys: hotkeys::State,
    pub projectors: projectors::State,
    pub diagnostics: diagnostics::State,
    pub wizard: wizard::State,
    pub dialog: String,
    pub arg: String,
    pub confirmation: Option<Confirmation>,
    pub notice: Option<Notice>,
    pub menu: Option<usize>,
    pub exit: bool,
    pub quit: desktop::Quit,
    clear_focus: bool,
    welcome_checked: bool,
    initial_panel: Option<String>,
    initial_wait: Duration,
    first_frame: Option<mpsc::Receiver<()>>,
}

impl App {
    pub fn new(projector: Option<&str>, headless: bool, panel: Option<String>, wait: u64) -> Self {
        let mut state = Self {
            width: 1280.,
            height: 800.,
            headless,
            initial_panel: panel,
            initial_wait: Duration::from_millis(wait),
            ..Self::default()
        };
        projectors::init(&mut state, projector.map(str::to_owned));
        if !headless && projector.is_none() {
            state.layout = desktop::Layout::load();
        }
        state
    }

    pub fn connected(&self) -> bool {
        self.session.link == Some(Link::Connected) && self.session.loaded
    }

    pub fn open_dialog(&mut self, kind: &str, arg: impl Into<String>) {
        self.menu = None;
        self.clear_focus = true;
        self.kit = Default::default();
        self.dialog = kind.to_owned();
        self.arg = arg.into();
    }

    pub fn close_dialog(&mut self) {
        if self.quit == desktop::Quit::Stopping {
            return;
        }
        if self.quit == desktop::Quit::Asking {
            self.quit = desktop::Quit::Idle;
        } else if self.confirmation.take().is_none() {
            self.kit = Default::default();
            self.dialog.clear();
            self.arg.clear();
        }
        self.clear_focus = true;
    }

    pub fn confirm(
        &mut self,
        title: impl Into<String>,
        body: impl Into<String>,
        action: impl FnOnce(&mut App) + 'static,
    ) {
        self.menu = None;
        self.confirmation = Some(Confirmation {
            title: title.into(),
            body: body.into(),
            action: Box::new(action),
        });
    }

    pub fn toast(&mut self, message: impl Into<String>) {
        self.notice = Some(Notice {
            message: message.into(),
            error: false,
            until: self.now + 4.,
        });
    }

    pub fn error(&mut self, message: impl Into<String>) {
        self.notice = Some(Notice {
            message: message.into(),
            error: true,
            until: self.now + 8.,
        });
    }
}

pub fn start(s: &mut App, wake: Waker) {
    let wake: Waker = if s.headless {
        let (notify, rx) = mpsc::sync_channel(1);
        s.first_frame = Some(rx);
        Arc::new(move || {
            // One pending wake covers every update currently queued.
            let _ = notify.try_send(());
            wake();
        })
    } else {
        wake
    };
    s.waker = Some(wake.clone());
    s.feeds.set_waker(wake.clone());
    #[cfg(any(target_os = "macos", windows))]
    crate::update_host::start(s, wake.clone());
    client::start(s, wake);
}

fn pump(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    let mut changed = client::poll(s, now, tx);
    #[cfg(any(target_os = "macos", windows))]
    {
        changed |= crate::update_host::poll(s, tx);
    }
    mixer::poll(s, tx);
    changed |= remote::poll(s, now, tx);
    changed |= hotkeys::poll(s, now, tx);
    changed |= wizard::poll(s, now, tx);
    changed |= projectors::poll(s, now, tx);
    if s.connected()
        && !projectors::active(s)
        && !s.welcome_checked
        && (s.initial_panel.is_none() || s.session.status.is_some())
    {
        s.welcome_checked = true;
        if let Some(panel) = s.initial_panel.take() {
            desktop::open_panel(s, &panel);
        } else if s.session.setup.is_none() && s.dialog.is_empty() && engine::is_local() {
            wizard::open(s);
        }
        changed = true;
    }
    let targets = if !s.connected() || s.session.setup.is_none() {
        Vec::new()
    } else if projectors::active(s) {
        projectors::targets(s)
    } else {
        let mut monitors = canvas::targets(s);
        monitors.extend(properties::target(s));
        if s.layout.preview.limit_fps {
            for (_, _, _, rate) in &mut monitors {
                *rate = (*rate).min(30);
            }
        }
        monitors
    };
    s.feeds.sync(&targets);
    changed | s.feeds.poll()
}

pub fn poll(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    s.now = now;
    let mut changed = pump(s, now, tx);
    if let Some(wakes) = s.first_frame.take() {
        // A snapshot's virtual clock advances without waiting for isocastd.
        // Only an isolated offscreen run waits for the watcher and a picture.
        let start = Instant::now();
        let deadline = start + Duration::from_secs(6) + s.initial_wait;
        let mut ready_at = None;
        loop {
            let wall = Instant::now();
            if s.connected()
                && s.session.status.is_some()
                && s.capture_ready()
                && (s.session.setup.is_none() || s.feeds.ready_for_snapshot())
            {
                ready_at.get_or_insert(wall + s.initial_wait);
            }
            let until = ready_at.unwrap_or(deadline).min(deadline);
            if wall >= until || wakes.recv_timeout(until - wall).is_err() {
                break;
            }
            changed |= pump(s, now, tx);
        }
        changed |= pump(s, now, tx);
    }
    if std::mem::take(&mut s.clear_focus) {
        tx.blur();
    }
    if let Some(notice) = &s.notice {
        if now >= notice.until {
            s.notice = None;
            changed = true;
        } else {
            tx.wake_after(Duration::from_secs_f64(notice.until - now));
        }
    }
    if s.exit {
        tx.quit();
    }
    changed
}
