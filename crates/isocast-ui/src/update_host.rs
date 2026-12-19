//! Drive the shared native updater from Slint's event loop.
use crate::{ToastKind, update, window::with_app};

pub fn start() {
    update::start();
    #[cfg(target_os = "macos")]
    {
        thread_local! {
            static TICKER: slint::Timer = slint::Timer::default();
        }
        TICKER.with(|timer| {
            timer.start(
                slint::TimerMode::Repeated,
                std::time::Duration::from_secs(1),
                || {
                    with_app(|app| {
                        if let Ok(session) = app.session.try_borrow() {
                            update::tick(&session);
                        }
                    });
                },
            );
        });
    }
}

pub fn dispatch(f: impl FnOnce() + Send + 'static) {
    let _ = slint::invoke_from_event_loop(f);
}

pub fn warning(title: &'static str, message: String) {
    dispatch(move || {
        with_app(|app| {
            app.toast(ToastKind::Warning, title, message);
        })
    });
}

#[cfg(windows)]
pub fn quit() {
    dispatch(|| {
        let _ = slint::quit_event_loop();
    });
}

#[cfg(target_os = "macos")]
pub use mac::*;

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use crate::toasts::Toast;

    const STALE_KEY: &str = "stale-engine";

    pub fn busy() -> Option<&'static str> {
        let mut reason = Some("the engine’s work");
        with_app(|app| {
            if let Ok(s) = app.session.try_borrow() {
                reason = update::busy(&s);
            }
        });
        reason
    }

    pub fn refresh() {
        dispatch(|| with_app(|app| app.refresh_status(true)));
    }

    pub fn info(title: &'static str, message: String) {
        with_app(|app| {
            app.toast(ToastKind::Info, title, message);
        });
    }

    pub fn older(message: String, warning: bool) {
        with_app(|app| {
            let kind = if warning {
                ToastKind::Warning
            } else {
                ToastKind::Info
            };
            app.show_toast(
                Toast::new(kind, "Older engine running", message)
                    .key(STALE_KEY)
                    .action2("OK", |_| {}),
            );
        });
    }

    pub fn restarted(message: String) {
        with_app(|app| {
            app.show_toast(Toast::new(ToastKind::Info, "Engine restarted", message).key(STALE_KEY));
        });
    }
}
