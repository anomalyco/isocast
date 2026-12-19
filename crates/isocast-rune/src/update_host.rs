//! Sparkle and WinSparkle callbacks can arrive outside a Rune poll, including
//! on installer threads. Deliver them to the one local main window only.
use crate::{App, update};
use std::sync::{OnceLock, mpsc};

type Action = Box<dyn FnOnce(&mut App) + Send>;
static MAIN: OnceLock<(mpsc::Sender<Action>, rune::Waker)> = OnceLock::new();

#[derive(Default)]
pub struct Host {
    actions: Option<mpsc::Receiver<Action>>,
    #[cfg(target_os = "macos")]
    next_check: f64,
}

pub fn start(s: &mut App, wake: rune::Waker) {
    if s.headless || crate::projectors::active(s) || !crate::engine::is_local() {
        return;
    }
    let (tx, rx) = mpsc::channel();
    if MAIN.set((tx, wake)).is_ok() {
        s.updater.actions = Some(rx);
        update::start();
    }
}

fn post(f: impl FnOnce(&mut App) + Send + 'static) {
    if let Some((actions, wake)) = MAIN.get()
        && actions.send(Box::new(f)).is_ok()
    {
        wake();
    }
}

pub fn poll(s: &mut App, _tx: &mut rune::Tx) -> bool {
    if s.updater.actions.is_none() {
        return false;
    }
    let mut changed = false;
    while let Some(f) = s.updater.actions.as_ref().and_then(|rx| rx.try_recv().ok()) {
        f(s);
        changed = true;
    }
    #[cfg(target_os = "macos")]
    {
        BUSY.set(update::busy(&s.session));
        if s.now >= s.updater.next_check {
            s.updater.next_check = s.now + 1.;
            update::tick(&s.session);
        }
        _tx.wake_after(std::time::Duration::from_secs_f64(
            s.updater.next_check - s.now,
        ));
    }
    changed
}

pub fn warning(title: &'static str, message: String) {
    post(move |s| s.error(format!("{title}: {message}")));
}

#[cfg(windows)]
pub fn quit() {
    post(|s| s.exit = true);
}

#[cfg(target_os = "macos")]
pub use mac::*;

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    // Sparkle asks synchronously, outside Rune's exclusive borrow of App.
    // ShutdownIfIdle still decides atomically on the engine before install.
    thread_local! {
        pub(super) static BUSY: std::cell::Cell<Option<&'static str>> = const {
            std::cell::Cell::new(Some("the engine’s work"))
        };
    }

    pub fn busy() -> Option<&'static str> {
        BUSY.get()
    }

    pub fn dispatch(f: impl FnOnce() + Send + 'static) {
        post(move |_| f());
    }

    pub fn refresh() {
        post(App::refresh_status);
    }

    pub fn info(title: &'static str, message: String) {
        post(move |s| s.toast(format!("{title}: {message}")));
    }

    pub fn older(message: String, failed: bool) {
        if failed {
            warning("Older engine running", message);
        } else {
            info("Older engine running", message);
        }
    }

    pub fn restarted(message: String) {
        info("Engine restarted", message);
    }
}
