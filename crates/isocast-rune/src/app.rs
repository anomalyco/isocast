//! Rune owns one state per window. Worker replies enter only at the poll
//! boundary, before the view for that frame is built.
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use rune::{Tx, Waker};

use crate::{
    alerts, canvas, client, clock, controls, cover, cues, daemon::Link, desktop, diagnostics,
    engine, history, hotkeys, library, mixer, palette, preview, projectors, properties, remote,
    scenes, session::Session, settings, shows, sources, wizard,
};

/// Ask for a wake this soon to draw at the next refresh. Due before it at 60
/// and 120 Hz, a timer keeps Rune from stopping the display's clock, which then
/// wakes the app once a refresh. Never ask for "now" instead: where no display
/// paces the window, that turns the loop as fast as it can.
pub const NEXT_REFRESH: f64 = 0.008;

pub struct Confirmation {
    pub title: String,
    pub body: String,
    pub action: Box<dyn FnOnce(&mut App)>,
}

pub struct Notice {
    pub message: String,
    pub error: bool,
    until: f64,
    offer: Option<Offer>,
}

/// A press this soon after the last one is the end of a double-click.
const DOUBLE_CLICK: Duration = Duration::from_millis(500);

/// A notice's one button.
#[derive(Clone)]
pub struct Offer {
    pub label: &'static str,
    /// The setup revision it answers. An edit since then takes the button
    /// away: it would undo that edit too.
    revision: Option<u64>,
    pub run: Rc<dyn Fn(&mut App)>,
}

impl Notice {
    pub fn offers(&self) -> bool {
        self.offer.is_some()
    }

    pub fn until(&self) -> f64 {
        self.until
    }

    pub fn offer(&self, session: &Session) -> Option<&Offer> {
        self.offer.as_ref().filter(|offer| {
            offer
                .revision
                .is_none_or(|revision| !session.editing() && session.revision <= revision)
        })
    }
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
    pub cover: cover::State,
    pub zoom: crate::zoom::State,
    pub alerts: alerts::State,
    pub cues: cues::State,
    pub mixer: mixer::State,
    pub properties: properties::State,
    pub settings: settings::State,
    pub remote: remote::State,
    pub library: library::State,
    pub palette: palette::State,
    pub history: history::State,
    pub shows: shows::State,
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
    /// `(started_at, shown)` while `quit == Quit::Stopping`, so the 10 s
    /// escape buttons redraw once even with no stream clock ticking.
    pub(crate) quit_stopping: Cell<Option<(f64, bool)>>,
    quit_wake: bool,
    /// When each button that does the opposite the next time was last pressed.
    pressed: HashMap<Cow<'static, str>, Instant>,
    /// Something came, went or moved that nobody pressed for here: it moves
    /// as it would after a press. Rune lands such changes at once otherwise.
    pub animate: bool,
    /// The room the lines under the program took when last drawn.
    pub lines: Cell<f32>,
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
        state.feeds.set_headless(headless);
        projectors::init(&mut state, projector.map(str::to_owned));
        if !headless {
            if projector.is_none() {
                state.layout = desktop::Layout::load();
                state.palette = palette::State::load();
            } else {
                // Projectors run in their own process and share the saved
                // projector preferences; desktop::save skips them so they never
                // overwrite the main window's layout.
                let saved = desktop::Layout::load().preview;
                state.layout.preview.projector_rate = saved.projector_rate;
                state.layout.preview.resolution = saved.resolution;
            }
        }
        state
    }

    /// A sheet is up, and nothing outside it takes a press.
    pub fn busy_with_dialog(&self) -> bool {
        !self.dialog.is_empty() || self.confirmation.is_some() || self.quit != desktop::Quit::Idle
    }

    /// The end of a double-click on `button`, which would undo what its start
    /// did: stop and start again, so that a show just ended is live once more.
    /// Only an accepted press updates the timestamp, so rapid repeated clicks
    /// cannot extend the window indefinitely.
    pub fn pressed_twice(&mut self, button: impl Into<Cow<'static, str>>) -> bool {
        let button = button.into();
        let now = clock::now();
        if self
            .pressed
            .get(&button)
            .is_some_and(|at| now.saturating_duration_since(*at) < DOUBLE_CLICK)
        {
            return true;
        }
        self.pressed.insert(button, now);
        false
    }

    /// Record an accepted press that must never be suppressed (such as Stop),
    /// so a rapid follow-up click cannot immediately restart the output.
    pub fn note_pressed(&mut self, button: impl Into<Cow<'static, str>>) {
        self.pressed.insert(button.into(), clock::now());
    }

    pub fn connected(&self) -> bool {
        self.session.link == Some(Link::Connected) && self.session.loaded
    }

    pub fn open_dialog(&mut self, kind: &str, arg: impl Into<String>) {
        self.menu = None;
        self.kit = Default::default();
        self.dialog = kind.to_owned();
        self.arg = arg.into();
    }

    /// Escape or the sheet's cross: a question comes first when it would lose
    /// unsaved changes.
    pub fn dismiss_dialog(&mut self) {
        let top = self.confirmation.is_none() && self.quit == desktop::Quit::Idle;
        if !(top && self.dialog == "settings" && settings::stays(self)) {
            self.close_dialog();
        }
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

    fn notify(&mut self, notice: Notice) {
        self.notice = Some(notice);
        self.animate = true;
    }

    pub fn toast(&mut self, message: impl Into<String>) {
        self.notify(Notice {
            message: message.into(),
            error: false,
            until: self.now + 4.,
            offer: None,
        });
    }

    /// A toast that takes a while to read.
    pub fn toast_long(&mut self, message: impl Into<String>) {
        self.toast(message);
        if let Some(notice) = &mut self.notice {
            notice.until = self.now + 8.;
        }
    }

    /// A toast with a button, up as long as an error: it is there to be used.
    pub fn offer(
        &mut self,
        message: impl Into<String>,
        label: &'static str,
        revision: Option<u64>,
        run: Rc<dyn Fn(&mut App)>,
    ) {
        self.notify(Notice {
            message: message.into(),
            error: false,
            until: self.now + 8.,
            offer: Some(Offer {
                label,
                revision,
                run,
            }),
        });
    }

    pub fn error(&mut self, message: impl Into<String>) {
        self.notify(Notice {
            message: message.into(),
            error: true,
            until: self.now + 8.,
            offer: None,
        });
    }
}

pub fn visibility(s: &mut App, visible: bool, _tx: &mut Tx) {
    let seen = visible || s.headless;
    client::set_visible(s, seen);
    s.feeds.set_visible(seen);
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
    changed |= cover::poll(s);
    changed |= canvas::poll(s);
    changed |= cues::poll(s, now, tx);
    changed |= history::poll(s, now, tx);
    changed |= properties::poll(s, now, tx);
    shows::poll(s, now, tx);
    changed |= remote::poll(s, now, tx);
    changed |= hotkeys::poll(s, now, tx);
    changed |= wizard::poll(s, now, tx);
    changed |= palette::poll(s, now, tx);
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
    let visible = tx.window_visible() || s.headless;
    s.feeds.set_resolution(s.layout.preview.resolution);
    s.feeds.sync_visible(&targets, visible, now, tx);
    if changed {
        s.palette.changed(true);
    }
    let was_paced = s.feeds.is_paced();
    let pictures = s.feeds.poll(now, tx);
    if was_paced && !s.feeds.is_paced() {
        client::wake_if_pending(s);
    }
    if pictures {
        s.palette.changed(false);
    }
    changed | pictures
}

pub fn poll(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    let prev_now = std::mem::replace(&mut s.now, now);
    let state = |s: &App| (s.session.studio, controls::recording(s));
    let before = state(s);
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
    if settings::poll(s, now, tx) {
        s.palette.changed(true);
        changed = true;
    }
    if let Some(notice) = &s.notice {
        if now >= notice.until {
            s.notice = None;
            s.animate = true;
            changed = true;
        } else {
            tx.wake_after(Duration::from_secs_f64(notice.until - now));
        }
    }
    const QUIT_WAKE: rune::WakeKey = rune::WakeKey::new(u64::from_be_bytes(*b"isoquit1"));
    if s.quit == desktop::Quit::Stopping && !s.exit {
        // `stop_and_quit` snapshots `s.now` before this poll advances it.
        let (started, shown) = s.quit_stopping.get().unwrap_or((prev_now, false));
        if now - started >= desktop::QUIT_STALL_SECONDS {
            s.quit_stopping.set(Some((started, true)));
            s.quit_wake = false;
            if !shown {
                changed = true;
            }
        } else {
            s.quit_stopping.set(Some((started, false)));
            let due = started + desktop::QUIT_STALL_SECONDS;
            tx.wake_at_key(QUIT_WAKE, if due > now { due } else { now + NEXT_REFRESH });
            s.quit_wake = true;
        }
    } else {
        s.quit_stopping.set(None);
        if std::mem::take(&mut s.quit_wake) {
            tx.cancel_wake(QUIT_WAKE);
        }
    }
    if changed {
        s.animate |= s.lines.get() != desktop::lines(s) || state(s) != before;
    }
    if std::mem::take(&mut s.animate) {
        tx.animated();
    }
    if s.exit {
        tx.quit();
    }
    changed
}
