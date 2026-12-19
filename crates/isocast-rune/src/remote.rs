//! Remote control is opt-in. Each window stays on its original engine;
//! choosing another opens a second window with its own verified client.
mod access;
mod picker;

use isocast_protocol::platform_text::select_linux;
use rune::{El, ScrollSpec, Tx, col, row};

use crate::{App, desktop, engine, kit};

const THIS_MACHINE: &str = select_linux("This Mac", "This PC", "This computer");
const WAKE: rune::WakeKey = rune::WakeKey::new(u64::from_be_bytes(*b"isormte1"));

#[derive(Default)]
pub struct State {
    active: bool,
    // The app's choice is independent of the engine's persistent listener.
    control_others: bool,
    generation: u64,
    access: access::Access,
    picker: picker::Picker,
    confirm: Option<String>,
}

impl State {
    fn reset(&mut self, active: bool) {
        *self = Self {
            active,
            control_others: self.control_others,
            generation: self.generation.wrapping_add(1),
            ..Self::default()
        };
    }
}

pub fn open(s: &mut App) {
    s.open_dialog("remote", "");
    s.remote.reset(true);
    if !s.headless && engine::is_local() {
        let path = desktop::prefs_path().with_file_name("isocast-ui-remote.json");
        if let Ok(saved) = desktop::read_prefs(&path) {
            s.remote.control_others = saved["control_others"].as_bool().unwrap_or(false);
        }
    }
    access::start(s);
    if s.remote.control_others || !engine::is_local() {
        picker::start(s);
    }
}

pub fn poll(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    if s.dialog != "remote" {
        if s.remote.active {
            // Also handles Escape, the sheet's close button and modal replacement.
            s.remote.reset(false);
            tx.cancel_wake(WAKE);
        }
        return false;
    }
    if !s.remote.active {
        open(s);
    }
    if s.headless {
        return false;
    }
    let changed = picker::poll(s, tx);
    if s.dialog != "remote" {
        s.remote.reset(false);
        tx.cancel_wake(WAKE);
        return true;
    }
    access::poll(s, now, tx) || changed
}

pub fn dialog(s: &App) -> Option<El> {
    if s.dialog != "remote" {
        return None;
    }
    if let Some(sheet) = picker::pairing(s) {
        return Some(sheet);
    }
    let local = engine::is_local();
    let mut body = col().gap(16.0);
    if local {
        let control = kit::toggle(
            "remote-control",
            "Control Other Computers",
            s.remote.control_others,
            |s| {
                let path = desktop::prefs_path().with_file_name("isocast-ui-remote.json");
                let on = !s.remote.control_others;
                if let Err(e) = desktop::read_prefs(&path).and_then(|mut saved| {
                    saved["control_others"] = on.into();
                    desktop::write_prefs(&path, saved)
                }) {
                    s.error(format!("Couldn’t save remote preferences: {e}"));
                    return;
                }
                s.remote.control_others = on;
                s.remote.confirm = None;
                if s.remote.control_others {
                    picker::start(s);
                } else {
                    s.remote.picker = picker::Picker::default();
                }
            },
        );
        body = body.child(
            col()
                .items_start()
                .gap(8.0)
                .child(available(control, !s.headless && !s.remote.picker.busy()))
                .child(access::toggle(s)),
        );
    }
    if !local || s.remote.control_others {
        body = body.child(picker::engines(s));
    }
    body = body.child(access::view(s));
    let footer =
        row()
            .gap(8.0)
            .center_y()
            .justify_end()
            .child(kit::primary("remote-done", "Done", |s| s.close_dialog()));
    Some(sheet(
        s,
        "Remote Engines",
        "remote-scroll",
        608.0,
        body,
        footer,
    ))
}

fn sheet(s: &App, title: &str, key: &'static str, width: f32, body: El, footer: El) -> El {
    let viewport = col()
        .key(key)
        .w_full()
        .min_h(0.0)
        .max_h((s.height - 152.0).clamp(104.0, 600.0))
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(12.0)
        .child(body.w_full().px(4.0).py(4.0));
    kit::sheet(
        title,
        width.min((s.width - 32.0).max(300.0)),
        viewport,
        footer,
    )
}

fn line() -> El {
    row().w_full().center_y().gap(8.0).min_h(28.0)
}

fn group(name: &str) -> El {
    col().gap(8.0).child(kit::title(name))
}

fn note(text: impl Into<String>) -> El {
    kit::muted(text).w_full().wrap_anywhere()
}

fn problem(text: impl Into<String>) -> El {
    note(text).color(kit::danger_color()).role("alert")
}

fn available(control: El, enabled: bool) -> El {
    if enabled {
        control
    } else {
        control.disabled(true).inert().opacity(0.4)
    }
}

/// Confirm on the peer's own row. Never identify a peer by a mutable row index or name.
fn removal(
    s: &App,
    key: String,
    verb: &'static str,
    name: &str,
    action: impl Fn(&mut App) + 'static,
) -> El {
    if s.remote.confirm.as_deref() == Some(key.as_str()) {
        return row()
            .center_y()
            .gap(4.0)
            .child(kit::quiet("remote-cancel-removal", "Cancel", |s| {
                s.remote.confirm = None
            }))
            .child(
                kit::danger(format!("{key}-confirm"), verb, move |s| {
                    s.remote.confirm = None;
                    action(s);
                })
                .label(format!("Confirm {verb} {name}")),
            );
    }
    kit::quiet(key.clone(), verb, move |s| {
        s.remote.confirm = Some(key.clone())
    })
    .label(format!("{verb} {name}"))
}
