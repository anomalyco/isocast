//! Diagnostics uses the window's engine. Only the Report page can request
//! a bundle, and only its Save ZIP action asks the engine to write one.

mod checks;
mod errors;
mod recovery;
mod report;

use std::path::Path;

use isocast_diagnostics::redact::Redactor;
use isocast_protocol::api::Method;
use rune::{El, col, el, row};
use serde::de::DeserializeOwned;

use crate::{App, engine, kit, model};

pub use recovery::status_changed;

const CHECKS: &str = "diagnostics";
const RECOVERY: &str = "diagnostics:recovery";
const ERRORS: &str = "diagnostics:error";
const REPORT: &str = "diagnostics:report";

#[derive(Default)]
pub struct State {
    checks: checks::State,
    errors: errors::State,
    notices: recovery::Notices,
    report: report::State,
}

pub fn open(s: &mut App) {
    s.open_dialog(CHECKS, "");
    checks::refresh(s);
}

fn ensure_devices(s: &mut App) {
    if s.connected() && s.session.devices.is_none() {
        s.load_devices();
    }
}

fn switch(s: &mut App, page: &str) {
    if s.dialog == page {
        return;
    }
    s.open_dialog(page, "");
    match page {
        CHECKS if s.diagnostics.checks.needs_check() => checks::refresh(s),
        RECOVERY => {
            ensure_devices(s);
            status_changed(s);
            s.refresh_status();
        }
        ERRORS => {
            ensure_devices(s);
            s.refresh_status();
        }
        _ => ensure_devices(s),
    }
}

/// The error sheet can open `diagnostics:error` with the engine's message
/// as the argument. It's displayed here only, never used as report text.
pub fn dialog(s: &App) -> Option<El> {
    let (content, actions) = match s.dialog.as_str() {
        CHECKS => checks::view(s),
        RECOVERY => recovery::view(s),
        ERRORS => errors::view(s),
        REPORT => report::view(s),
        _ => return None,
    };
    let interrupted = s
        .session
        .status
        .as_ref()
        .map_or(0, |st| st.interrupted.len());
    let recovery = if interrupted == 0 {
        "Recovery".to_owned()
    } else {
        format!("Recovery ({interrupted})")
    };
    let tabs = row().gap(4.0).flex_wrap().children(
        [
            (CHECKS, "Checks"),
            (RECOVERY, recovery.as_str()),
            (ERRORS, "Errors"),
            (REPORT, "Report a Bug"),
        ]
        .into_iter()
        .map(|(page, label)| {
            let active = s.dialog == page;
            let button = kit::quiet(format!("diagnostics/page/{page}"), label, move |s| {
                switch(s, page);
            })
            .checked(active);
            if active {
                button.fill(kit::selected()).border(1.0, kit::accent())
            } else {
                button
            }
        }),
    );
    let scroll_key = if s.dialog == REPORT {
        s.diagnostics.report.scroll_key()
    } else {
        format!("diagnostics/body/{}", s.dialog)
    };
    let body = col().w_full().gap(12.0).child(tabs).child(
        col()
            .key(scroll_key)
            .w_full()
            .h((s.height - 200.0).clamp(100.0, 496.0))
            .scroll(Default::default())
            .scroll_edge_fade(12.0)
            .child(content.w_full().shrink_by(0.0)),
    );
    let footer = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(actions)
        .child(el().grow(1.0))
        .child(kit::button("diagnostics/close", "Close", App::close_dialog));
    Some(kit::sheet(
        "Diagnostics",
        (s.width - 40.0).clamp(320.0, 740.0),
        body,
        footer,
    ))
}

fn call<T: DeserializeOwned + 'static>(
    s: &mut App,
    method: Method,
    done: impl FnOnce(&mut App, Result<T, String>) + 'static,
) {
    s.call(method, move |s, reply| {
        let result = reply.map_err(|e| clean(&e.message)).and_then(|value| {
            serde_json::from_value(value)
                .map_err(|_| "The engine returned an unreadable response.".into())
        });
        done(s, result);
    });
}

fn clean(text: &str) -> String {
    let text = Redactor::default().text(text);
    if isocast_diagnostics::scan::find(&text).is_some() {
        "Sensitive detail omitted.".into()
    } else {
        text
    }
}

fn source_name(s: &App, id: &str) -> String {
    if id == isocast_protocol::PROGRAM {
        return "Program".into();
    }
    s.session
        .setup
        .as_deref()
        .and_then(|setup| model::find_source(setup, id))
        .map(model::source_name)
        .filter(|name| !name.is_empty())
        .unwrap_or(id)
        .to_owned()
}

fn section(title: impl Into<String>) -> El {
    col()
        .w_full()
        .gap(8.0)
        .child(kit::title(title).wrap_anywhere())
}

fn detail(text: impl Into<String>) -> El {
    kit::mono(text).wrap_anywhere().selectable(true)
}

fn problem(text: impl Into<String>) -> El {
    kit::label(text)
        .color(kit::danger_color())
        .wrap_anywhere()
        .selectable(true)
}

fn pair(label: impl Into<String>, value: impl Into<String>) -> El {
    row()
        .w_full()
        .gap(12.0)
        .child(kit::muted(label).w(148.0).wrap_anywhere())
        .child(detail(value).grow(1.0).shrink())
}

/// Paths on a remote engine belong to its filesystem, not this computer.
fn location(key: String, path: &Path) -> El {
    let line = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(detail(path.display().to_string()).grow(1.0).shrink());
    if !engine::is_local() || !path.is_absolute() {
        return line;
    }
    let path = path.to_owned();
    line.child(kit::button(key, engine::words().show_in_files, move |s| {
        if let Err(error) = rune::reveal_path(&path) {
            s.error(format!("Couldn’t show the file: {error}"));
        }
    }))
}
