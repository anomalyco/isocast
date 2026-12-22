//! The active profile's shortcuts. Each edit patches exactly one binding at
//! the revision shown; a capture is never replayed into another profile.
mod input;
mod rows;

use std::collections::BTreeMap;

use isocast_protocol::api::Method;
use isocast_protocol::hotkeys::{Binding, Catalogue, Chord, Hotkeys, SetParams};
use rune::{Cursor, El, Tx, WakeKey, col, row};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::settings::{self, Group, at, band};
use crate::{App, daemon::CallError, kit};
pub use input::{focus, key, key_up, modifiers};
use rows::rows;

#[derive(Default)]
pub struct State {
    keyboard: input::Keyboard,
    catalogue: Option<Catalogue>,
    current: Option<Hotkeys>,
    recording: Option<String>,
    refusal: Option<(String, String)>,
    problem: String,
    request: u64,
    busy: bool,
    recheck: Option<f64>,
    shown: bool,
}

/// The keys bound to `action`, as people read them.
pub fn chord(setup: &isocast_protocol::Setup, action: &str) -> Option<String> {
    let (bindings, _) = setup.hotkeys.usable();
    let keys = &bindings.values().find(|b| b.action == action)?.keys;
    Some(written(keys))
}

/// A chord as people read it: "⇧⌘N", "Ctrl+Shift+N".
pub fn written(chord: &str) -> String {
    let between = if cfg!(target_os = "macos") { "" } else { "+" };
    input::keycaps(chord).join(between)
}

/// One of the app's own shortcuts, "shift+n", as a chord on this computer.
pub fn primary(keys: &str) -> String {
    let command = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };
    match keys.strip_prefix("shift+") {
        Some(key) => format!("{command}+shift+{key}"),
        None => format!("{command}+{keys}"),
    }
}

pub fn app_keys(keys: &str) -> String {
    written(&primary(keys))
}

struct Edit {
    row: String,
    id: String,
    binding: Option<Binding>,
}

pub fn open(s: &mut App) {
    settings::open_at(s, "hotkeys");
}

/// They are read again each time they come up, and an answer to a page that
/// has gone changes nothing.
fn show(s: &mut App, shown: bool) {
    let page = &mut s.hotkeys;
    if page.shown != shown {
        page.shown = shown;
        page.request += 1;
        page.current = None;
        page.recording = None;
        page.refusal = None;
        page.problem.clear();
        page.busy = false;
        page.recheck = None;
    }
}

fn decode<T: DeserializeOwned>(result: Result<Value, CallError>) -> Result<T, String> {
    serde_json::from_value(result.map_err(|e| e.message)?)
        .map_err(|e| format!("Invalid hotkey reply: {e}"))
}

fn reload(s: &mut App) {
    if !settings::shows_hotkeys(s) || s.hotkeys.busy {
        return;
    }
    let page = &mut s.hotkeys;
    page.recording = None;
    page.refusal = None;
    page.problem.clear();
    page.recheck = None;
    page.busy = true;
    page.request += 1;
    if page.catalogue.is_some() {
        read(s, None);
        return;
    }
    let request = page.request;
    s.call(Method::HotkeysActions, move |s, result| {
        if request != s.hotkeys.request {
            return;
        }
        match decode(result) {
            Ok(catalogue) => {
                s.hotkeys.catalogue = Some(catalogue);
                read(s, None);
            }
            Err(message) => {
                s.hotkeys.problem = message;
                s.hotkeys.busy = false;
            }
        }
    });
}

fn install(s: &mut App, current: Hotkeys) {
    s.hotkeys.recheck = current.pending.then_some(s.now + 0.5);
    s.hotkeys.current = Some(current);
    s.hotkeys.problem.clear();
    s.hotkeys.busy = false;
}

fn read(s: &mut App, retry: Option<Edit>) {
    let request = s.hotkeys.request;
    s.call(Method::HotkeysGet, move |s, result| {
        if request != s.hotkeys.request {
            return;
        }
        let current = match decode::<Hotkeys>(result) {
            Ok(current) => current,
            Err(message) => {
                s.hotkeys.busy = false;
                s.hotkeys.problem = message;
                s.hotkeys.current = None;
                return;
            }
        };
        let unchanged = s.hotkeys.current.as_ref().is_some_and(|old| {
            old.profile == current.profile && old.configured == current.configured
        });
        install(s, current);
        if let Some(edit) = retry {
            if unchanged {
                send(s, edit, false);
            } else {
                s.hotkeys.problem =
                    "The profile or its shortcuts changed. Review them and try again.".into();
            }
        }
    });
}

// Use the session's live revision for changes from other clients. A native
// registration can finish later without another setup change.
pub fn poll(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    const WAKE: WakeKey = WakeKey::new(u64::from_be_bytes(*b"isokeys1"));
    if !s.connected() {
        // The old connection owns its holds. No release or pending edit
        // from it should be sent to the next engine.
        if s.hotkeys.recheck.is_some() {
            tx.cancel_wake(WAKE);
        }
        s.hotkeys = State {
            request: s.hotkeys.request,
            ..State::default()
        };
        return false;
    }
    let shown = settings::shows_hotkeys(s);
    if !shown && s.hotkeys.recheck.is_some() {
        tx.cancel_wake(WAKE);
    }
    show(s, shown);
    if !shown {
        return false;
    }
    if s.hotkeys.busy || (s.hotkeys.current.is_none() && !s.hotkeys.problem.is_empty()) {
        return false;
    }
    let stale = s
        .hotkeys
        .current
        .as_ref()
        .is_none_or(|h| h.revision < s.session.revision);
    if stale || s.hotkeys.recheck.is_some_and(|due| due <= now) {
        reload(s);
        return true;
    }
    if let Some(due) = s.hotkeys.recheck {
        tx.wake_at_key(WAKE, due);
    }
    false
}

fn bind(s: &mut App, key: &str, chord: Option<Chord>) {
    if s.hotkeys.busy || !s.hotkeys.shown {
        return;
    }
    s.hotkeys.recording = None;
    s.hotkeys.refusal = None;
    s.hotkeys.problem.clear();
    let (Some(current), Some(catalogue)) = (&s.hotkeys.current, &s.hotkeys.catalogue) else {
        return;
    };
    let all = rows(s.session.setup.as_deref(), catalogue, current);
    let Some(target) = all.iter().find(|r| r.key == key) else {
        s.hotkeys.problem = "That action is no longer available.".into();
        return;
    };
    let binding = if let Some(chord) = chord {
        if let Some(other) = all
            .iter()
            .find(|r| r.id.is_some() && Chord::parse(&r.binding.keys).as_ref() == Ok(&chord))
        {
            if other.key != key {
                s.hotkeys.refusal = Some((
                    key.into(),
                    format!("Already assigned to “{}”.", other.label),
                ));
            }
            return;
        }
        Some(Binding {
            keys: chord.canonical(),
            ..target.binding.clone()
        })
    } else if target.id.is_some() {
        None
    } else {
        return;
    };
    let id = target.binding_id(current);
    send(
        s,
        Edit {
            row: key.into(),
            id,
            binding,
        },
        true,
    );
}

fn send(s: &mut App, edit: Edit, retry: bool) {
    let Some(current) = &s.hotkeys.current else {
        return;
    };
    let params = SetParams {
        revision: Some(current.revision),
        patch: Some(BTreeMap::from([(edit.id.clone(), edit.binding.clone())])),
        bindings: None,
    };
    let request = s.hotkeys.request;
    s.hotkeys.busy = true;
    s.call(Method::HotkeysSet(Box::new(params)), move |s, result| {
        let active = request == s.hotkeys.request;
        if active && retry && result.as_ref().is_err_and(|e| e.is_stale()) {
            read(s, Some(edit));
            return;
        }
        match decode::<Hotkeys>(result) {
            Ok(current) => {
                if active {
                    install(s, current);
                }
                s.reload();
            }
            Err(message) if active => {
                s.hotkeys.busy = false;
                s.hotkeys.refusal = Some((edit.row, message));
            }
            Err(message) => s.error(message),
        }
    });
}

fn chord_field(s: &App, action: &rows::Row) -> El {
    let key = action.key.clone();
    let recording = s.hotkeys.recording.as_ref() == Some(&key);
    let keys = &action.binding.keys;
    let description = if recording {
        "Press the keys, Escape to cancel"
    } else if keys.is_empty() {
        "Set a hotkey"
    } else {
        keys
    };
    let mut field = row()
        .key(format!("hotkeys:record:{key}"))
        .role("button")
        .label(format!("{}: {description}", action.label))
        .focusable(true)
        .focus_ring(2.0, 1.0, kit::accent())
        .focus_on_press()
        .tab_always(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        // The button that clears it takes the rest of the column.
        .w(if action.id.is_some() { 212.0 } else { 240.0 })
        .h(26.0)
        .px(8.0)
        .gap(4.0)
        .center_y()
        .radius(6.0)
        .fill(kit::inset())
        .hover_fill(kit::hover())
        .on_key_preview(|s: &mut App, e, tx| s.hotkeys.recording.is_some() && input::key(s, e, tx))
        .on_press(move |s: &mut App| {
            if !s.hotkeys.busy {
                s.hotkeys.refusal = None;
                s.hotkeys.recording = Some(key.clone());
            }
        });
    if recording {
        let key = action.key.clone();
        field = field
            .border(1.0, kit::accent())
            .on_focus_change(move |s: &mut App, focused, _| {
                if !focused && s.hotkeys.recording.as_ref() == Some(&key) {
                    s.hotkeys.recording = None;
                }
            })
            .child(kit::muted("Press the keys… (Esc cancels)").color(kit::accent()));
    } else if keys.is_empty() {
        field.push_child(kit::muted("Set…"));
    } else {
        for cap in input::keycaps(keys) {
            field.push_child(
                kit::muted(cap)
                    .color(kit::ink())
                    .px(4.0)
                    .py(2.0)
                    .fill(kit::control())
                    .radius(4.0),
            );
        }
    }
    field
}

fn action_row(s: &App, current: &Hotkeys, action: &rows::Row, label: &str) -> El {
    let key = action.key.clone();
    let value = chord_field(s, action);
    let clear = action.id.is_some().then(|| {
        kit::icon(
            format!("hotkeys:clear:{key}"),
            "x",
            format!("Clear the hotkey for {}", action.label),
            move |s| bind(s, &key, None),
        )
    });
    let name = if label.is_empty() {
        kit::label(&action.label)
            .truncate_fade()
            .help_when_truncated(&action.label)
    } else {
        kit::muted(label)
    };
    let line = row()
        .w_full()
        .center_y()
        .gap(4.0)
        .child(name.grow(1.0))
        .child(value)
        .children(clear);
    let mut body = col().w_full().gap(4.0).child(line);
    if let Some((_, message)) = s.hotkeys.refusal.as_ref().filter(|(k, _)| k == &action.key) {
        body.push_child(
            kit::muted(message)
                .role("alert")
                .color(kit::danger_color())
                .wrap_anywhere(),
        );
    } else if let Some(id) = &action.id
        && let Some(reg) = current.registrations.iter().find(|r| &r.binding == id)
        && let Some(message) = reg
            .warning
            .as_deref()
            .or_else(|| (!reg.global).then_some("Works while Isocast is in front."))
    {
        body.push_child(kit::muted(message).color(kit::accent()).wrap_anywhere());
    }
    let band = band()
        .key(format!("hotkeys:row:{}", action.key))
        .child(body);
    if s.hotkeys.busy { band.inert() } else { band }
}

/// One action's row on another page.
pub fn row_for(s: &App, action: &str, label: &str) -> El {
    let page = &s.hotkeys;
    if let (Some(catalogue), Some(current)) = (&page.catalogue, &page.current)
        && let Some(found) = rows(s.session.setup.as_deref(), catalogue, current)
            .iter()
            .find(|row| row.binding.action == action)
    {
        return action_row(s, current, found, label);
    }
    let state = if page.problem.is_empty() {
        "Reading hotkeys…"
    } else {
        &page.problem
    };
    band()
        .child(kit::muted(label).grow(1.0))
        .child(kit::muted(state).wrap_anywhere())
}

/// The Hotkeys page in Settings.
pub fn groups(s: &App) -> Vec<Group> {
    let page = &s.hotkeys;
    let mut notes = Group::new("", []);
    if !page.problem.is_empty() {
        let problem = kit::label(&page.problem)
            .role("alert")
            .color(kit::danger_color())
            .wrap_anywhere()
            .shrink()
            .grow(1.0);
        let again = kit::button("hotkeys:refresh", "Try Again", |s| {
            s.hotkeys.busy = false;
            reload(s);
        });
        notes = notes.note(row().center_y().gap(8.0).child(problem).child(again));
    }
    let (Some(catalogue), Some(current)) = (&page.catalogue, &page.current) else {
        if page.problem.is_empty() {
            notes = notes.note(kit::muted("Reading hotkeys…"));
        }
        return vec![notes];
    };
    notes = notes.note(kit::muted("Hotkeys are saved as you set them."));
    if current.pending {
        notes = notes.note(kit::muted("Registering hotkeys…").pt(6.0));
    }
    for message in &current.warnings {
        // Registration warnings already sit below the affected row.
        let on_row = message
            .strip_prefix("hotkeys.")
            .and_then(|text| text.split_once(".keys: "))
            .is_some_and(|(id, text)| {
                current
                    .registrations
                    .iter()
                    .any(|r| r.binding == id && r.warning.as_deref() == Some(text))
            });
        if !on_row {
            notes = notes.note(
                kit::muted(message)
                    .color(kit::accent())
                    .wrap_anywhere()
                    .pt(6.0),
            );
        }
    }
    let mut groups = vec![notes];
    let mut title = "";
    for action in rows(s.session.setup.as_deref(), catalogue, current) {
        if action.group != title {
            title = action.group;
            groups.push(Group::new(title, []));
        }
        let row = at("hotkeys", action_row(s, current, &action, "")).named(&action.label);
        if let Some(group) = groups.last_mut() {
            group.push(row);
        }
    }
    groups
}
