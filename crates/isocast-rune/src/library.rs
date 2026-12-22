//! The daemon saves the active pair on every edit. Duplicate copies its live
//! document, including changes that have not yet reached disk.
use isocast_protocol::api::Method;
use isocast_protocol::library::{
    Library, LibraryCreateParams, LibraryEntry, LibraryKind as Kind, LibraryRenameParams,
    LibrarySwitchParams, LibraryTarget,
};
use rune::{El, col, row};

use crate::palette::Item;
use crate::{App, kit, projectors};

#[derive(Default)]
pub struct State {
    listing: Option<Library>,
    request: u64,
    busy: bool,
    again: bool,
    problem: String,
    naming: Option<(Kind, Naming)>,
    name: String,
    /// The library's names for Search, read again whenever it changes, so
    /// that opening Search waits for nothing.
    known: Option<Library>,
    learning: bool,
    outdated: bool,
}

#[derive(Clone, Copy)]
enum Naming {
    New,
    Duplicate,
    Rename,
}

fn entries(list: &Library, kind: Kind) -> &[LibraryEntry] {
    match kind {
        Kind::Collection => &list.collections,
        Kind::Profile => &list.profiles,
    }
}

fn name(entry: &LibraryEntry) -> &str {
    if entry.name.is_empty() {
        &entry.id
    } else {
        &entry.name
    }
}

// Display names, unlike ids, need not be unique.
fn label(entry: &LibraryEntry, all: &[LibraryEntry]) -> String {
    let text = name(entry);
    if all.iter().any(|e| e.id != entry.id && name(e) == text) {
        format!("{text} ({})", entry.id)
    } else {
        text.to_owned()
    }
}

pub fn open(s: &mut App) {
    s.library.listing = None;
    s.library.busy = false;
    s.library.problem.clear();
    s.open_dialog("library", "");
    reload(s);
}

/// Also called on a library change or reconnect. A name being edited stays
/// pinned to its original id; the server validates it on submit.
pub fn reload(s: &mut App) {
    learn(s);
    if s.dialog != "library" {
        return;
    }
    if s.library.busy {
        // A change can arrive after the daemon took the in-flight snapshot.
        s.library.again = true;
        return;
    }
    s.library.again = false;
    s.library.request += 1;
    let request = s.library.request;
    s.library.busy = true;
    s.call(Method::Library, move |s, result| {
        if s.library.request != request || s.dialog != "library" {
            return;
        }
        s.library.busy = false;
        match result.map_err(|e| e.message).and_then(|v| {
            serde_json::from_value::<Library>(v).map_err(|e| format!("Invalid library: {e}"))
        }) {
            Ok(list) => s.library.listing = Some(list),
            Err(message) => {
                s.library.listing = None;
                s.library.problem = message;
            }
        }
        if s.library.again {
            reload(s);
        }
    });
}

fn learn(s: &mut App) {
    if projectors::active(s) {
        return;
    }
    if s.library.learning {
        s.library.outdated = true;
        return;
    }
    s.library.learning = true;
    s.library.outdated = false;
    s.call(Method::Library, |s, result| {
        s.library.learning = false;
        let list = result.ok().and_then(|v| serde_json::from_value(v).ok());
        if list.is_some() {
            s.library.known = list;
        }
        if s.library.outdated && s.connected() {
            learn(s);
        }
    });
}

/// Every profile and scene collection, for Search.
pub fn actions(s: &App, out: &mut Vec<Item>) {
    let Some(list) = &s.library.known else { return };
    for (kind, what, place) in [
        (Kind::Profile, "Profile", "Profiles"),
        (Kind::Collection, "Scene Collection", "Scene Collections"),
    ] {
        let all = entries(list, kind);
        for entry in all {
            let id = entry.id.clone();
            out.push(
                Item::new(
                    format!("library/{}/{id}/use", kind.command()),
                    format!("Switch to {what} {}", label(entry, all)),
                    place,
                    move |s| switch_to(s, kind, &id),
                )
                .also(&["project"])
                .unless(entry.current, "In use")
                .when(entry.problem.is_none()),
            );
        }
    }
}

fn switch_to(s: &mut App, kind: Kind, id: &str) {
    let list = s.library.known.as_ref();
    let Some(params) = list.and_then(|list| switch(list, kind, id)) else {
        return;
    };
    s.call(Method::LibrarySwitch(params), |s, result| match result {
        Ok(_) => {
            s.session.forget_undo();
            s.reload();
        }
        Err(error) => s.error(error.message),
    });
}

// Supply the other part only when there's no live pair yet. Otherwise a
// switch on another client must not be undone by an old list in this one.
fn switch(list: &Library, kind: Kind, id: &str) -> Option<LibrarySwitchParams> {
    let other = |current: &Option<String>, all: &[LibraryEntry]| {
        if current.is_some() {
            Some(None)
        } else {
            all.iter()
                .find(|e| e.problem.is_none())
                .map(|e| Some(e.id.clone()))
        }
    };
    Some(match kind {
        Kind::Collection => LibrarySwitchParams {
            collection: Some(id.into()),
            profile: other(&list.profile, &list.profiles)?,
        },
        Kind::Profile => LibrarySwitchParams {
            collection: other(&list.collection, &list.collections)?,
            profile: Some(id.into()),
        },
    })
}

/// Removing the current entry is a switch followed by a delete. Never
/// delete on a refused switch, or substitute a newly current id.
fn change(s: &mut App, method: Method, then_delete: Option<LibraryTarget>) {
    if s.library.busy {
        return;
    }
    let switching = match &method {
        Method::LibrarySwitch(_) => true,
        Method::LibraryCreate(params) => params.switch,
        _ => false,
    };
    let request = s.library.request;
    s.library.busy = true;
    s.library.problem.clear();
    s.call(method, move |s, result| {
        if result.is_ok() && switching {
            s.session.forget_undo();
            s.reload();
        }
        if result.is_ok()
            && let Some(target) = then_delete
        {
            s.call(Method::LibraryDelete(target), move |s, result| {
                finish(s, request, result.err().map(|e| e.message));
            });
        } else {
            finish(s, request, result.err().map(|e| e.message));
        }
    });
}

fn finish(s: &mut App, request: u64, error: Option<String>) {
    if request != s.library.request || !matches!(s.dialog.as_str(), "library" | "library:name") {
        if let Some(message) = error {
            s.error(message);
        }
        return;
    }
    // Creation can succeed even when the engine refuses the switch.
    s.library.busy = false;
    s.library.problem = error.unwrap_or_default();
    if s.dialog == "library:name" {
        s.open_dialog("library", "");
    }
    reload(s);
}

fn ask_name(s: &mut App, kind: Kind, mode: Naming, id: &str) {
    let Some(list) = &s.library.listing else {
        return;
    };
    let all = entries(list, kind);
    let base = match mode {
        Naming::New => "Untitled",
        _ => {
            let Some(entry) = all.iter().find(|e| e.id == id) else {
                return;
            };
            name(entry)
        }
    };
    let mut suggested = base.to_owned();
    if !matches!(mode, Naming::Rename) {
        let mut n = 2;
        while all.iter().any(|e| name(e) == suggested) {
            let suffix = format!(" {n}");
            suggested = base.chars().take(120 - suffix.len()).collect::<String>() + &suffix;
            n += 1;
        }
    }
    s.library.naming = Some((kind, mode));
    s.library.name = suggested;
    s.open_dialog("library:name", id);
}

fn valid(s: &App) -> bool {
    let name = s.library.name.trim();
    !name.is_empty() && name.chars().count() <= 120 && !name.contains(['\n', '\r'])
}

fn save(s: &mut App) {
    if !valid(s) || s.library.busy {
        return;
    }
    let Some((kind, mode)) = s.library.naming else {
        return;
    };
    let name = s.library.name.trim().to_owned();
    let method = match mode {
        Naming::Rename => Method::LibraryRename(Box::new(LibraryRenameParams {
            kind,
            id: s.arg.clone(),
            name,
        })),
        Naming::New | Naming::Duplicate => Method::LibraryCreate(Box::new(LibraryCreateParams {
            kind,
            name,
            id: None,
            copy_of: matches!(mode, Naming::Duplicate).then(|| s.arg.clone()),
            switch: s
                .library
                .listing
                .as_ref()
                .is_some_and(|l| l.collection.is_some() && l.profile.is_some()),
        })),
    };
    change(s, method, None);
}

fn entry_row(list: &Library, entry: &LibraryEntry) -> El {
    let kind = entry.kind;
    let all = entries(list, kind);
    let key = format!("library:{}:{}", kind.command(), entry.id);
    let title = label(entry, all);
    let mut info = col().grow(1.0).shrink().gap(2.0).child(
        kit::label(&title)
            .truncate_fade()
            .help_when_truncated(&title),
    );
    let mut line = row()
        .key(key.clone())
        .w_full()
        .min_h(44.0)
        .items_center()
        .px(10.0)
        .py(6.0)
        .gap(6.0)
        .fill(if entry.current {
            kit::selected()
        } else {
            kit::panel()
        });
    if let Some(problem) = &entry.problem {
        info.push_child(
            kit::muted(problem)
                .color(kit::danger_color())
                .wrap_anywhere(),
        );
    } else if let Some(summary) = &entry.summary {
        info.push_child(
            kit::muted(summary)
                .truncate_fade()
                .help_when_truncated(summary),
        );
    }
    line.push_child(info);
    if entry.current {
        line.push_child(kit::label("Current").color(kit::accent()));
    } else if entry.problem.is_none()
        && let Some(params) = switch(list, kind, &entry.id)
    {
        line.push_child(
            kit::button(format!("{key}:switch"), "Switch", move |s| {
                change(s, Method::LibrarySwitch(params.clone()), None);
            })
            .label(format!("Switch to {title}")),
        );
    }
    if entry.problem.is_none() {
        for (mode, icon, verb) in [
            (Naming::Duplicate, "copy", "Duplicate"),
            (Naming::Rename, "pencil", "Rename"),
        ] {
            let id = entry.id.clone();
            line.push_child(kit::icon(
                format!("{key}:{icon}"),
                icon,
                format!("{verb} {title}"),
                move |s| {
                    ask_name(s, kind, mode, &id);
                },
            ));
        }
    }
    let next = all.iter().find(|e| e.id != entry.id && e.problem.is_none());
    let replacement = next
        .filter(|_| entry.current)
        .and_then(|e| switch(list, kind, &e.id));
    if !entry.current || replacement.is_some() {
        let id = entry.id.clone();
        let mut detail = String::new();
        if entry.current
            && let Some(next) = next
        {
            detail = format!("Isocast switches to “{}” first. ", label(next, all));
        }
        detail.push_str("The file is kept in the library’s deleted folder.");
        line.push_child(kit::icon(
            format!("{key}:remove"),
            "trash",
            format!("Remove {title}"),
            move |s| {
                let target = LibraryTarget {
                    kind,
                    id: id.clone(),
                };
                let replacement = replacement.clone();
                let request = s.library.request;
                s.confirm(format!("Remove “{title}”?"), detail.clone(), move |s| {
                    if s.library.request != request || s.library.busy {
                        s.error("The library changed. Check the selection and try again.");
                        return;
                    }
                    if let Some(params) = replacement {
                        change(s, Method::LibrarySwitch(params), Some(target));
                    } else {
                        change(s, Method::LibraryDelete(target), None);
                    }
                });
            },
        ));
    }
    line
}

fn name_dialog(s: &App) -> Option<El> {
    let (kind, mode) = s.library.naming?;
    let verb = match mode {
        Naming::New => "New",
        Naming::Duplicate => "Duplicate",
        Naming::Rename => "Rename",
    };
    let field = kit::field("library:name", &s.library.name, "Name", |s, text| {
        s.library.name = text
    })
    .autofocus()
    .select_all_on_focus(true)
    .on_submit(|s: &mut App, _| save(s));
    let mut body = col().gap(6.0).child(kit::muted("Name")).child(field);
    if !valid(s) && !s.library.name.trim().is_empty() {
        body.push_child(
            kit::muted("Use one line of up to 120 characters.").color(kit::danger_color()),
        );
    }
    let button = kit::primary(
        "library:save",
        if s.library.busy { "Saving…" } else { "Save" },
        save,
    );
    let footer = row()
        .gap(8.0)
        .child(kit::quiet("library:cancel", "Cancel", open))
        .child(if valid(s) {
            button.default_button()
        } else {
            button.disabled(true).inert().opacity(0.4)
        });
    let (body, footer) = if s.library.busy {
        (body.inert(), footer.inert())
    } else {
        (body, footer)
    };
    Some(kit::sheet(
        &format!("{verb} {}", kind.label()),
        400.0,
        body,
        footer,
    ))
}

pub fn dialog(s: &App) -> Option<El> {
    match s.dialog.as_str() {
        "library:name" => return name_dialog(s),
        "library" => {}
        _ => return None,
    }
    let mut body = col()
        .key("library:list")
        .w_full()
        .gap(1.0)
        .max_h((s.height - 170.0).clamp(120.0, 460.0))
        .scroll(Default::default());
    if !s.library.problem.is_empty() {
        body.push_child(
            kit::label(&s.library.problem)
                .color(kit::danger_color())
                .wrap_anywhere()
                .pb(8.0),
        );
    }
    if let Some(list) = &s.library.listing {
        for (kind, title) in [
            (Kind::Profile, "Profiles"),
            (Kind::Collection, "Scene Collections"),
        ] {
            let all = entries(list, kind);
            let header = row()
                .w_full()
                .items_center()
                .justify_between()
                .fill(kit::header())
                .px(10.0)
                .py(4.0)
                .child(kit::title(title))
                .child(
                    kit::quiet(
                        format!("library:new:{}", kind.command()),
                        "New…",
                        move |s| {
                            ask_name(s, kind, Naming::New, "");
                        },
                    )
                    .label(format!("New {}", kind.label())),
                );
            body.push_child(header);
            if all.is_empty() {
                body.push_child(kit::muted(format!("No {}s yet", kind.label())).padding(10.0));
            }
            for entry in all {
                body.push_child(entry_row(list, entry));
            }
        }
    } else if s.library.busy {
        body.push_child(kit::muted("Reading library…").py(12.0));
    }
    if s.library.busy {
        body = body.inert().opacity(0.65);
    }
    let footer = row()
        .gap(8.0)
        .child(kit::quiet("library:refresh", "Refresh", |s| {
            s.library.problem.clear();
            reload(s);
        }))
        .child(kit::primary("library:done", "Done", App::close_dialog));
    Some(kit::sheet(
        "Profiles and Scene Collections",
        610.0,
        body,
        footer,
    ))
}
