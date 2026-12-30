//! Settings owns a local draft. Only Apply and OK edit the setup; stream keys
//! and hotkeys have their own commands and are saved at once.
mod advanced;
mod audio;
mod cover;
mod entries;
mod general;
mod output;
mod patch;
mod rows;
mod search;
mod stream;
mod video;

use std::collections::BTreeMap;
use std::rc::Rc;

use isocast_protocol::devices::PermissionsReport;
use isocast_protocol::{CanvasId, Setup};
use rune::{El, Key, KeyEvent, ScrollSpec, Spring, Tx, WakeKey, col, el, row};

use crate::{App, desktop::PreviewPrefs, engine, hotkeys, kit, model};
pub use entries::entries;
pub use entries::open_at;
pub(crate) use rows::{Group, Row, at, band};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Output,
    Video,
    Audio,
    Stream,
    Cover,
    General,
    Hotkeys,
    Advanced,
}

/// The pages as the list shows them, with a gap between the groups.
const PAGES: [&[Page]; 3] = [
    &[Page::Output, Page::Video, Page::Audio],
    &[Page::Stream, Page::Cover],
    &[Page::General, Page::Hotkeys, Page::Advanced],
];

impl Page {
    const fn name(self) -> &'static str {
        match self {
            Self::Output => "Recording",
            Self::Video => "Video",
            Self::Audio => "Audio",
            Self::Stream => "Stream",
            Self::Cover => "Cover",
            Self::General => "General",
            Self::Hotkeys => "Hotkeys",
            Self::Advanced => "Advanced",
        }
    }

    fn all() -> impl Iterator<Item = Self> {
        PAGES.into_iter().flatten().copied()
    }
}

/// A window of its own that Settings leads to, or just out of it.
#[derive(Clone, Copy)]
struct Link {
    name: &'static str,
    open: fn(&mut App),
}

const CLOSE: Link = Link {
    name: "",
    open: App::close_dialog,
};
const REMOTE: Link = Link {
    name: "Remote Engines",
    open: crate::remote::open,
};
const DIAGNOSTICS: Link = Link {
    name: "Diagnostics",
    open: crate::diagnostics::open,
};
const CAMERA: Link = Link {
    name: "Virtual Camera",
    open: crate::controls::camera_settings,
};
const SCREEN: Link = Link {
    name: "Source Properties",
    open: crate::sources::screen_properties,
};
const ZOOM: Link = Link {
    name: "Source Properties",
    open: crate::zoom::open_settings,
};
const WIZARD: Link = Link {
    name: "Auto-Configuration Wizard",
    open: crate::wizard::open,
};
const PERMISSIONS: Link = Link {
    name: "Permissions",
    open: |s| s.open_dialog("wizard:permissions", ""),
};

#[derive(Default)]
pub struct State {
    generation: u64,
    library: Option<(String, String)>,
    page: Page,
    query: String,
    draft: Option<Draft>,
    applying: bool,
    error: String,
    leaving: Option<Link>,
    permissions: Option<PermissionsReport>,
    checking: bool,
}

/// The setting `open_at` was asked for: brought into view once, then marked
/// until `until`.
struct Mark {
    id: &'static str,
    until: Option<f64>,
}

const MARKED_SECONDS: f64 = 1.6;

/// Unfinished input. It must survive rendering without putting e.g. a blank
/// width or an out-of-range quality into the engine's typed data.
struct Invalid {
    raw: String,
    message: String,
    id: &'static str,
}

struct Draft {
    mark: Option<Mark>,
    base: Rc<Setup>,
    original_preview: PreviewPrefs,
    updates: bool,
    original_updates: bool,
    preview: PreviewPrefs,
    setup: Setup,
    invalid: BTreeMap<String, Invalid>,
    device_picker: Option<String>,
    canvas: Option<CanvasId>,
    broadcast: stream::Editor,
}

impl Draft {
    fn new(base: Rc<Setup>, preview: PreviewPrefs) -> Self {
        let updates = crate::update::automatic();
        Self {
            mark: None,
            original_preview: preview,
            updates,
            original_updates: updates,
            preview,
            setup: (*base).clone(),
            canvas: base.extra_canvas_ids().first().copied(),
            base,
            invalid: BTreeMap::new(),
            device_picker: None,
            broadcast: stream::Editor::default(),
        }
    }

    fn dirty(&self) -> bool {
        !self.invalid.is_empty()
            || self.setup != *self.base
            || self.preview != self.original_preview
            || self.updates != self.original_updates
    }
}

pub fn open(s: &mut App) {
    s.settings = State {
        generation: s.settings.generation.wrapping_add(1),
        library: library(s).map(|(collection, profile)| (collection.into(), profile.into())),
        draft: s
            .session
            .setup
            .clone()
            .map(|base| Draft::new(base, s.layout.preview)),
        ..State::default()
    };
    s.open_dialog("settings", "");
}

fn open_page(s: &mut App, to: Page, id: Option<&'static str>) {
    if s.dialog != "settings" || s.settings.draft.is_none() {
        open(s);
    }
    page(s, to);
    if let Some(d) = &mut s.settings.draft {
        let id = id.map(|id| visible_row(d, id));
        d.mark = id.map(|id| Mark { id, until: None });
    }
}

/// Where a canvas is streamed to.
pub fn open_stream(s: &mut App, canvas: CanvasId) {
    open(s);
    if let Some(d) = &mut s.settings.draft {
        d.broadcast.select_canvas(canvas);
    }
    open_at(s, "stream/destinations");
}

/// An extra canvas's size, frame rate and recording.
pub fn open_canvas(s: &mut App, canvas: Option<CanvasId>) {
    open(s);
    if let Some(d) = &mut s.settings.draft
        && canvas.is_some()
    {
        d.canvas = canvas;
    }
    open_at(s, "video/canvases");
}

/// Whether hotkeys are on screen to be read and set.
pub fn shows_hotkeys(s: &App) -> bool {
    let st = &s.settings;
    s.dialog == "settings"
        && st.draft.is_some()
        && (matches!(st.page, Page::Hotkeys | Page::Cover) || !st.query.is_empty())
}

/// A setting that another one switches off has no row: that one stands for it.
fn visible_row(d: &Draft, id: &'static str) -> &'static str {
    let recording = &d.setup.recording;
    match id {
        _ if id.starts_with("program/") && !recording.program.enabled => "program",
        _ if id.starts_with("iso/") && !recording.iso.enabled => "iso",
        "program/quality" if !output::variable(recording.program.encoder.codec) => {
            "program/encoder"
        }
        "iso/quality" if !output::variable(recording.iso.encoder.codec) => "iso/encoder",
        "program/depth" if !output::variable(recording.program.encoder.codec) => "program/format",
        "iso/depth" if !output::variable(recording.iso.encoder.codec) => "iso/format",
        "recording/quality"
            if !output::program_quality(recording) && !output::iso_quality(recording) =>
        {
            visible_row(d, "program/encoder")
        }
        _ if id.starts_with("stream/") => stream::visible_row(d, id),
        _ if id.starts_with("reconnect/")
            && !d.setup.stream.as_ref().is_some_and(|x| x.reconnect.enabled) =>
        {
            "reconnect"
        }
        _ => id,
    }
}

pub fn poll(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    const WAKE: WakeKey = WakeKey::new(u64::from_be_bytes(*b"isomark1"));
    let page = s.settings.page.name();
    let open = s.dialog == "settings";
    let Some(d) = s.settings.draft.as_mut().filter(|_| open) else {
        return false;
    };
    let Some(mark) = &mut d.mark else {
        return false;
    };
    let Some(until) = mark.until else {
        let row = format!("settings/row/{}", mark.id);
        tx.scroll_center_in_instant(format!("settings/page/{page}"), row.clone());
        tx.focus(row, tx.focus_visible());
        let until = now + MARKED_SECONDS;
        mark.until = Some(until);
        tx.wake_at_key(WAKE, until);
        return true;
    };
    if now >= until {
        d.mark = None;
        tx.animated();
        tx.color_motion(Spring::new(0.4, 0.0));
        return true;
    }
    tx.wake_at_key(WAKE, until);
    false
}

/// ⌘F goes to the search.
pub fn key(s: &mut App, e: &KeyEvent, tx: &mut Tx) -> bool {
    let open = s.dialog == "settings" && s.settings.draft.is_some() && s.confirmation.is_none();
    let find = open
        && ((e.is_command('f') && !e.mods.shift && crate::desktop::plain_command(e.mods))
            || crate::palette::is_shortcut(e));
    if find {
        tx.focus("settings/search", true);
    }
    find
}

fn library(s: &App) -> Option<(&str, &str)> {
    let status = s.session.status.as_ref()?;
    Some((
        &status.collection.as_ref()?.id,
        &status.profile.as_ref()?.id,
    ))
}

// A profile switch can leave the same canvas and destination IDs in view.
// Don't send pending edits or credentials to that other profile.
fn can_write(s: &mut App) -> bool {
    if !s.connected() {
        s.settings.error = "Waiting for the engine to reconnect.".into();
        return false;
    }
    if let Some((collection, profile)) = &s.settings.library
        && library(s) != Some((collection.as_str(), profile.as_str()))
    {
        s.settings.error = "The profile or scene collection changed. Reopen Settings.".into();
        return false;
    }
    true
}

fn current(s: &App, generation: u64) -> bool {
    s.dialog == "settings" && s.settings.generation == generation
}

fn cancel(s: &mut App) {
    s.settings.draft = None;
    s.close_dialog();
}

/// Escape or the cross with changes that aren't applied asks before it drops
/// them, and once more keeps them.
pub fn stays(s: &mut App) -> bool {
    if s.settings.leaving.take().is_some() {
        return true;
    }
    if s.settings.applying || !unsaved(s) {
        return false;
    }
    s.settings.leaving = Some(CLOSE);
    true
}

fn unsaved(s: &App) -> bool {
    let draft = s.settings.draft.as_ref();
    draft.is_some_and(|d| d.dirty() || d.broadcast.has_input())
}

fn leave(s: &mut App, link: Link) {
    if s.settings.applying {
        return;
    }
    if unsaved(s) {
        s.settings.leaving = Some(link);
    } else {
        s.settings.draft = None;
        (link.open)(s);
    }
}

fn page(s: &mut App, page: Page) {
    let st = &mut s.settings;
    if st.applying || (st.page == page && st.query.is_empty()) {
        return;
    }
    st.leaving = None;
    st.query.clear();
    st.page = page;
    if let Some(d) = &mut st.draft {
        d.mark = None;
    }
    if page == Page::Audio {
        s.load_devices();
    }
    if page == Page::General {
        general::check(s);
    }
}

fn search(s: &mut App, text: String) {
    let starts = s.settings.query.is_empty();
    s.settings.query = text;
    s.settings.leaving = None;
    if starts && !s.settings.query.is_empty() {
        // The rows of these pages say what the engine told them.
        if s.session.devices.is_none() {
            s.load_devices();
        }
        general::check(s);
    }
}
fn apply(s: &mut App, close: bool) {
    let Some(d) = s.settings.draft.as_ref() else {
        return cancel(s);
    };
    if s.settings.applying || d.broadcast.busy {
        return;
    }
    if d.broadcast.has_input() {
        open_page(s, Page::Stream, Some("stream/key"));
        s.settings.error = "Save the stream key or clear the key field first.".into();
        return;
    }
    if let Some(id) = d.invalid.values().next().map(|invalid| invalid.id) {
        open_at(s, id);
        return;
    }
    if !d.dirty() {
        if close {
            cancel(s);
        }
        return;
    }
    let preview = d.preview;
    let updates = d.updates;
    let apply_preferences = move |s: &mut App| {
        let preview_changed = s.layout.preview != preview;
        let projector_changed = s.layout.preview.resolution != preview.resolution
            || s.layout.preview.projector_rate != preview.projector_rate;
        s.layout.preview = preview;
        if preview_changed && !s.headless && !crate::projectors::active(s) {
            // Save right away so newly opened and already-open projector
            // processes pick up the change without waiting for quit.
            if let Err(e) = s.layout.save() {
                eprintln!("Cannot save window layout: {e}");
            } else if projector_changed {
                crate::projectors::refresh_prefs(s);
            }
        }
        if crate::update::automatic_available() && crate::update::automatic() != updates {
            crate::update::set_automatic(updates);
        }
    };
    let checked = patch::checked(d, &s.session);
    let patch = match checked {
        Ok(Some(patch)) => {
            if !can_write(s) {
                return;
            }
            patch
        }
        Ok(None) => {
            apply_preferences(s);
            if close {
                cancel(s);
            } else {
                if let Some(d) = s.settings.draft.as_mut() {
                    d.original_preview = preview;
                    d.original_updates = updates;
                    if d.setup != *d.base
                        && let Some(setup) = s.session.setup.clone()
                    {
                        d.setup = (*setup).clone();
                        d.base = setup;
                        d.broadcast.reconcile(&d.setup);
                    }
                }
                s.settings.error.clear();
            }
            return;
        }
        Err(why) => {
            s.settings.error = why;
            return;
        }
    };
    let generation = s.settings.generation;
    s.settings.applying = true;
    s.settings.error.clear();
    s.session.last_refusal = None;
    s.edit_then(patch, move |s, ok| {
        if s.settings.generation != generation {
            return;
        }
        s.settings.applying = false;
        if !current(s, generation) {
            if ok {
                apply_preferences(s);
                s.refresh_status();
            }
            return;
        }
        if !ok {
            s.settings.error = s.session.last_refusal.take().unwrap_or_else(|| {
                "The engine couldn’t apply these settings. Your changes are still here.".into()
            });
            return;
        }
        apply_preferences(s);
        if close {
            cancel(s);
        } else if let Some(d) = s.settings.draft.as_mut() {
            d.original_preview = preview;
            d.original_updates = updates;
            // Keep the page and selection; Cancel now discards only later edits.
            if let Some(setup) = s.session.setup.clone() {
                d.setup = (*setup).clone();
                d.base = setup;
                d.broadcast.reconcile(&d.setup);
            } else {
                d.base = Rc::new(d.setup.clone());
            }
        }
        s.refresh_status();
    });
}

fn groups(s: &App, d: &Draft, page: Page) -> Vec<Group> {
    match page {
        Page::Output => output::groups(s, d),
        Page::Video => video::groups(s, d),
        Page::Audio => audio::groups(s, d),
        Page::Stream => stream::groups(s, d),
        Page::Cover => cover::groups(s, d),
        Page::General => general::groups(s, d),
        Page::Hotkeys => hotkeys::groups(s),
        Page::Advanced => advanced::groups(s, d),
    }
}

fn content(s: &App, d: &Draft) -> El {
    let (key, content) = if let Some(query) = search::Query::new(&s.settings.query) {
        // A new list for every word typed starts at its top, at once.
        let key = format!("settings/found/{}", s.settings.query);
        (key, search::view(s, d, &query))
    } else {
        let page = s.settings.page;
        let marked = d.mark.as_ref().map(|mark| mark.id);
        (
            format!("settings/page/{}", page.name()),
            rows::stack(groups(s, d, page), marked, |_, group| {
                kit::title(&group.title)
            }),
        )
    };
    col()
        .key(key)
        .h(0.0)
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(12.0)
        .child(content.px(24.0).pt(12.0).pb(20.0))
}

pub fn dialog(s: &App) -> Option<El> {
    if s.dialog != "settings" {
        return None;
    }
    let st = &s.settings;
    let height = (s.height - 144.0).clamp(260.0, 544.0);
    let mut main = col().w(0.0).grow(1.0).min_w(0.0).min_h(0.0);
    let mut footer = row().w_full().center_y().justify_end().gap(8.0);
    if let Some(d) = &st.draft {
        if let Some((key, invalid)) = d.invalid.first_key_value() {
            let key = key.clone();
            let page = entries::page_of(invalid.id).name();
            let label = format!("{page}: {}", invalid.message);
            main = main.child(
                row()
                    .px(24.0)
                    .pt(10.0)
                    .center_y()
                    .gap(8.0)
                    .child(
                        kit::label(label)
                            .color(kit::danger_color())
                            .grow(1.0)
                            .shrink()
                            .wrap(),
                    )
                    .child(kit::quiet("settings/reset-input", "Undo input", move |s| {
                        edit(s, |d| {
                            d.invalid.remove(&key);
                        });
                    })),
            );
        } else if !st.error.is_empty() {
            main = main.child(
                col()
                    .key("settings/error")
                    .px(24.0)
                    .pt(10.0)
                    .max_h(84.0)
                    .scroll(ScrollSpec::default())
                    .child(
                        kit::label(&st.error)
                            .color(kit::danger_color())
                            .wrap_anywhere(),
                    ),
            );
        }
        main = main.child(content(s, d));
        if let Some(link) = st.leaving {
            let (question, discard) = if link.name.is_empty() {
                ("Discard changes?".into(), "Discard")
            } else {
                (
                    format!("Discard changes and open {}?", link.name),
                    "Discard and open",
                )
            };
            footer = footer
                .child(kit::label(question).grow(1.0))
                .child(kit::button("settings/stay", "Stay", |s| {
                    s.settings.leaving = None
                }))
                .child(kit::danger("settings/discard", discard, move |s| {
                    s.settings.draft = None;
                    (link.open)(s);
                }));
        } else if st.applying || d.broadcast.busy {
            footer = footer.child(kit::muted(if st.applying {
                "Applying changes…"
            } else {
                "Updating stream key…"
            }));
        } else {
            footer = footer
                .child(output::summary(s, d).grow(1.0).min_w(0.0))
                .child(kit::button("settings/cancel", "Cancel", cancel));
            if d.dirty() {
                footer = footer.child(kit::button("settings/apply", "Apply", |s| apply(s, false)));
            }
            footer = footer.child(kit::primary("settings/ok", "OK", |s| apply(s, true)));
        }
    } else {
        main = main
            .center()
            .gap(12.0)
            .child(kit::muted(
                "Set up your first scene to edit recording settings.",
            ))
            .child(kit::primary(
                "settings/start",
                "Set Up Isocast…",
                crate::wizard::open,
            ));
        footer = footer.child(kit::button("settings/close", "Close", cancel));
    }
    let body = row()
        .h(height)
        .w_full()
        .min_h(0.0)
        .child(rail(st))
        .child(el().w(1.0).fill(kit::line()))
        .child(main);
    let body = if st.applying || st.draft.as_ref().is_some_and(|d| d.broadcast.busy) {
        body.inert()
    } else {
        body
    };
    let generation = st.generation;
    Some(
        kit::sheet("Settings", 860.0, body, footer).on_focus_within_change(
            move |s: &mut App, within, _| {
                // The shared close button and Escape dismiss the sheet directly.
                if !within && s.dialog != "settings" && s.settings.generation == generation {
                    s.settings.draft = None;
                }
            },
        ),
    )
}

fn search_field(st: &State) -> El {
    let field = kit::field("settings/search", &st.query, "Search", search)
        .label("Search settings")
        .pl(30.0)
        .on_input_key(|s: &mut App, e, tx| match e.key {
            Key::Escape if !s.settings.query.is_empty() => {
                search(s, String::new());
                true
            }
            Key::Enter | Key::Down if !s.settings.query.is_empty() => {
                tx.focus(format!("settings/found/{}", s.settings.query), true);
                true
            }
            _ => false,
        });
    let glyph = kit::glyph("search", kit::dim()).absolute(9.0, 6.0).inert();
    let clear = (!st.query.is_empty()).then(|| {
        kit::icon("settings/search/clear", "x", "Clear search", |s| {
            search(s, String::new())
        })
        .pin(None, Some(2.0), Some(2.0), None)
    });
    row().child(field).child(glyph).children(clear)
}

fn rail(st: &State) -> El {
    let tab = |p: Page| {
        let active = p == st.page && st.query.is_empty();
        row()
            .key(format!("settings/tab/{}", p.name()))
            .h(30.0)
            .px(10.0)
            .center_y()
            .radius(6.0)
            .fill(if active {
                kit::selected()
            } else {
                kit::panel()
            })
            .hover_fill(if active {
                kit::selected()
            } else {
                kit::hover()
            })
            .role("tab")
            .label(p.name())
            .checked(active)
            .focusable(true)
            .tab_always(true)
            .press_on_return()
            .focus_ring(1.0, -1.0, kit::accent())
            .on_press(move |s: &mut App| page(s, p))
            .child(kit::label(p.name()).color(if active { kit::accent() } else { kit::ink() }))
    };
    let link = |link: Link| {
        let name = link.name;
        kit::quiet(
            format!("settings/open/{name}"),
            format!("{name}…"),
            move |s| leave(s, link),
        )
        .h(30.0)
        .justify_start()
        .px(10.0)
    };
    let part = || col().gap(2.0);
    let mut list = col().gap(12.0).px(8.0).py(10.0);
    if st.draft.is_some() {
        list.push_child(search_field(st));
        for pages in PAGES {
            list.push_child(part().children(pages.iter().map(|&p| tab(p))));
        }
    }
    list.push_child(part().child(link(REMOTE)).child(link(DIAGNOSTICS)));
    col()
        .key("settings/rail")
        .w(200.0)
        .min_h(0.0)
        .fill(kit::panel())
        .scroll(ScrollSpec::default())
        .role("navigation")
        .label("Settings pages")
        .child(list)
}

fn edit(s: &mut App, f: impl FnOnce(&mut Draft)) {
    let st = &mut s.settings;
    if !st.applying
        && let Some(d) = &mut st.draft
        && !d.broadcast.busy
    {
        st.error.clear();
        st.leaving = None;
        f(d);
    }
}

// Keep an unfinished number visible until it is repaired, even if the
// control that would hide it is pressed.
fn change(s: &mut App, f: impl FnOnce(&mut Draft)) {
    edit(s, |d| {
        if d.invalid.is_empty() {
            f(d);
        }
    });
}
