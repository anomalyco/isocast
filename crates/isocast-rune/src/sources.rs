//! Sources lists the edited canvas's stack front to back. The session keeps a
//! single primary selection shared with the viewer; extra marks group siblings.
mod actions;
mod create;
mod iso;
mod items;

use std::collections::HashSet;

use crate::palette::Item;
use crate::{App, engine, kit, model, properties, scenes};
use isocast_protocol::{
    CanvasId, Scene, SceneItem, Setup, SourceKind,
    api::{Method, ScreenPickParams, SourceRun},
};
use rune::{El, Key, KeyEvent, Mods, Phase, Tx, col, el, row};
use serde_json::Value;

type Scope = (CanvasId, String);

#[derive(Default)]
pub struct State {
    draft: create::Draft,
    name: String,
    serial: u64,
    saving: bool,
    target: Option<Scope>,
    /// What Rename gives a name to: the list it is in and its id, the same
    /// in every scene. A group's name is in its scene.
    named: Option<(&'static str, String)>,
    clipboard: Option<Value>,
    marked: Vec<String>,
    marked_in: Option<Scope>,
    collapsed: HashSet<String>,
    drop_at: Option<usize>,
    narrow: bool,
    estimating: Option<String>,
}

/// An ISO toggle first waits for capacity, then for the setup edit to land.
pub(crate) fn iso_pending(s: &App) -> bool {
    s.sources.estimating.is_some()
        || (s.session.editing()
            && s.session
                .setup
                .as_ref()
                .zip(s.session.confirmed_setup())
                .is_some_and(|(shown, saved)| shown.recording.iso != saved.recording.iso))
}

fn current(s: &App) -> Option<(&Setup, &Scene)> {
    let setup = s.session.edited_setup()?;
    let id = s.session.editing_scene()?;
    Some((setup, model::find_scene(setup, &id)?))
}

fn scope(s: &App) -> Option<Scope> {
    Some((s.session.edit_canvas(), s.session.editing_scene()?))
}

fn selected(s: &App) -> Option<&str> {
    let selection = s.session.selection.as_ref()?;
    (s.session.editing_scene().as_ref() == Some(&selection.scene))
        .then_some(selection.path.as_str())
}

fn item_at<'a>(s: &'a App, path: &str) -> Option<&'a SceneItem> {
    let (_, scene) = current(s)?;
    model::item_chain(scene, path)?.pop()
}

fn begin(s: &mut App, kind: &str, arg: &str) {
    s.sources.serial = s.sources.serial.wrapping_add(1);
    s.sources.saving = false;
    s.sources.target = scope(s);
    s.open_dialog(kind, arg);
}

fn same_scene(s: &mut App) -> bool {
    if s.sources.target.is_some() && s.sources.target == scope(s) {
        return true;
    }
    s.close_dialog();
    s.error("The scene changed. Select the item again.");
    false
}

pub fn add(s: &mut App) {
    if current(s).is_none() {
        s.error("Add a scene before adding sources.");
        return;
    }
    begin(s, "sources:add", "");
    s.load_devices();
}

pub fn delete_selected(s: &mut App) {
    if let Some(path) = selected(s).map(str::to_owned) {
        items::remove(s, &path);
    }
}

fn pick_screen(s: &mut App, id: &str) {
    if engine::is_local() && !s.headless {
        s.send(Method::ScreenPick(ScreenPickParams {
            source: id.to_owned(),
        }));
    } else {
        s.toast("Choose the screen or window on the engine’s desktop.");
    }
}

// An accepted edit can arrive after the operator has switched scenes,
// selected another item, or dismissed and reopened the same form.
fn finish(s: &mut App, change: Value, selection: Option<String>, source: Option<String>) {
    let target = scope(s);
    let dialog = s.dialog.clone();
    let serial = s.sources.serial;
    let prior = s.session.selection.clone();
    if !dialog.is_empty() {
        if s.sources.saving {
            return;
        }
        s.sources.saving = true;
    }
    s.edit_then(change, move |s, applied| {
        if s.dialog != dialog || s.sources.serial != serial {
            return;
        }
        s.sources.saving = false;
        if !applied {
            return;
        }
        if !dialog.is_empty() {
            s.close_dialog();
        }
        if target != scope(s)
            || s.session
                .selection
                .as_ref()
                .is_some_and(|sel| Some(sel) != prior.as_ref())
        {
            return;
        }
        s.sources.marked.clear();
        if let Some(path) = selection {
            s.select(&path);
        }
        if let Some(id) = source {
            let pick = s
                .session
                .setup
                .as_ref()
                .and_then(|setup| setup.source(&id))
                .is_some_and(|src| create::portal(src.kind.label()));
            properties::open(s, &id);
            if pick {
                pick_screen(s, &id);
            }
        }
    });
}

/// For Search: what the rows of the scene being edited do, and every source's
/// properties.
pub fn actions(s: &App, out: &mut Vec<Item>) {
    const HERE: &str = "Sources";
    fn walk<'a>(
        list: &'a [SceneItem],
        prefix: &str,
        place: &str,
        setup: &Setup,
        each: &mut dyn FnMut(&'a SceneItem, &str, String, &str),
    ) {
        for item in list.iter().rev() {
            let Some(key) = item.key() else { continue };
            let path = items::path_in(prefix, key);
            let label = model::item_label(setup, item);
            walk(&item.children, &path, &label, setup, each);
            each(item, &path, label, place);
        }
    }
    let Some(whole) = s.session.setup.as_deref() else {
        return;
    };
    if let (Some((setup, scene)), Some((canvas, _))) = (current(s), scope(s)) {
        let now = selected(s);
        let mut each = |item: &SceneItem, path: &str, name: String, place: &str| {
            let subject = format!("item/{canvas}/{}/{path}", scene.id);
            let key = item.key().unwrap_or_default();
            let bound = vec![("scene", scene.id.clone()), ("item", key.to_owned())];
            let target = path.to_owned();
            out.push(
                Item::new(
                    format!("{subject}/select/do"),
                    format!("Select {name}"),
                    place.to_owned(),
                    move |s| select(s, &target, Mods::NONE),
                )
                .live()
                .about(1)
                .also(kind_words(setup, item))
                .unless(now == Some(path), "Selected"),
            );
            for (visible, verb, already) in [(true, "Show", "Shown"), (false, "Hide", "Hidden")] {
                let target = path.to_owned();
                let keys: &'static [&'static str] = if visible {
                    &["item.show", "item.toggle"]
                } else {
                    &["item.hide", "item.toggle"]
                };
                out.push(
                    Item::new(
                        format!("{subject}/visible/{verb}"),
                        format!("{verb} {name}"),
                        place.to_owned(),
                        move |s| items::toggle(s, &target, "visible"),
                    )
                    .live()
                    .by_verb()
                    .about(1)
                    .also(kind_words(setup, item))
                    .bound_to(keys, bound.clone())
                    .unless(item.visible == visible, already),
                );
            }
        };
        walk(&scene.items, "", HERE, setup, &mut each);
    }
    for src in &whole.sources {
        let id = src.id.clone();
        out.push(
            Item::new(
                format!("source/{id}/properties/open"),
                format!("{} Properties…", model::source_name(src)),
                HERE,
                move |s| open_properties(s, &id),
            )
            .properties()
            .also(words_for(src.kind.label())),
        );
    }
}

/// With its row selected when the scene being edited shows it, as from there.
pub(crate) fn open_properties(s: &mut App, id: &str) {
    fn find(list: &[SceneItem], prefix: &str, id: &str) -> Option<String> {
        list.iter().rev().find_map(|item| {
            let path = items::path_in(prefix, item.key()?);
            if item.source.as_deref() == Some(id) {
                return Some(path);
            }
            find(&item.children, &path, id)
        })
    }
    match current(s).and_then(|(_, scene)| find(&scene.items, "", id)) {
        Some(path) => actions::properties(s, &path),
        None => properties::open(s, id),
    }
}

/// The display source to hide apps in: the selected one, or the first.
pub fn screen(s: &App) -> Option<&str> {
    let sources = &s.session.setup.as_deref()?.sources;
    let screens = || {
        let all = sources.iter();
        all.filter(|src| matches!(src.kind, isocast_protocol::SourceKind::Display(_)))
    };
    let chosen = selected(s).and_then(|path| item_at(s, path)?.source.as_deref());
    let chosen = chosen.and_then(|id| screens().find(|src| src.id == id));
    chosen
        .or_else(|| screens().next())
        .map(|src| src.id.as_str())
}

pub fn screen_properties(s: &mut App) {
    if let Some(id) = screen(s).map(str::to_owned) {
        open_properties(s, &id);
    }
}

fn kind_words(setup: &Setup, item: &SceneItem) -> &'static [&'static str] {
    let source = item.source.as_ref().and_then(|id| setup.source(id));
    source.map_or(&[], |src| words_for(src.kind.label()))
}

/// What people call a source of this kind, whatever its name.
pub(crate) fn words_for(kind: &str) -> &'static [&'static str] {
    match kind {
        "display" => &["display capture", "screen", "monitor", "desktop"],
        "window" => &["window capture", "game capture"],
        "application" => &["application capture", "app", "game capture"],
        "camera" => &["video capture device", "webcam", "camera", "facecam"],
        "microphone" => &["audio input capture", "microphone", "mic"],
        "system_audio" => &["audio output capture", "desktop audio", "system audio"],
        "application_audio" => &["application audio capture", "app audio"],
        "image" => &["image", "picture", "logo", "overlay"],
        "slideshow" => &["image slide show", "slideshow"],
        "media" => &["media source", "video file", "music"],
        "text" => &["text", "title", "countdown", "timer", "clock"],
        "browser" => &["browser source", "web page", "alerts", "overlay"],
        "chat" => &["chat"],
        "color" => &["color source", "colour", "background"],
        "test_pattern" => &["test pattern", "bars"],
        "tone" => &["tone", "beep"],
        _ => &[],
    }
}
pub fn dialog(s: &App) -> Option<El> {
    Some(match s.dialog.as_str() {
        "sources" | "sources:add" => create::picker(s),
        "sources:create" => create::form(s),
        "sources:actions" => actions::menu(s),
        "sources:rename" => actions::rename_form(s),
        "sources:iso" => iso::form(s),
        _ => return None,
    })
}

fn folded_key(s: &App, path: &str) -> String {
    format!(
        "{}:{}:{path}",
        s.session.edit_canvas(),
        s.session.editing_scene().unwrap_or_default()
    )
}

fn expand(s: &mut App, path: &str) {
    let key = folded_key(s, path);
    s.sources.collapsed.remove(&key);
}

fn fold(s: &mut App, path: &str) {
    let key = folded_key(s, path);
    if !s.sources.collapsed.remove(&key) {
        s.sources.collapsed.insert(key);
        if selected(s).is_some_and(|v| {
            v.strip_prefix(path)
                .is_some_and(|rest| rest.starts_with('/'))
        }) {
            s.select(path);
            s.sources.marked.clear();
        }
    }
}

struct Layer<'a> {
    item: &'a SceneItem,
    path: String,
    depth: usize,
    expanded: bool,
    index: usize,
}

fn layers(s: &App) -> Vec<Layer<'_>> {
    fn walk<'a>(
        s: &App,
        out: &mut Vec<Layer<'a>>,
        list: &'a [SceneItem],
        prefix: &str,
        depth: usize,
    ) {
        for (index, item) in list.iter().enumerate().rev() {
            let path = match item.key() {
                Some(id) => items::path_in(prefix, id),
                None => items::path_in(prefix, &format!("@{index}")),
            };
            let expanded = item.key().is_some()
                && !item.children.is_empty()
                && !s.sources.collapsed.contains(&folded_key(s, &path));
            out.push(Layer {
                item,
                path: path.clone(),
                depth,
                expanded,
                index,
            });
            if expanded {
                walk(s, out, &item.children, &path, depth + 1);
            }
        }
    }
    let mut rows = Vec::new();
    if let Some((_, scene)) = current(s) {
        walk(s, &mut rows, &scene.items, "", 0);
    }
    rows
}

fn marks_active(s: &App) -> bool {
    !s.sources.marked.is_empty()
        && s.sources.marked_in == scope(s)
        && selected(s).is_some_and(|path| s.sources.marked.iter().any(|v| v == path))
}

fn select(s: &mut App, path: &str, mods: Mods) {
    let mut next = path.to_owned();
    let mut marked = Vec::new();
    if (mods.cmd || mods.shift)
        && let Some(from) = selected(s)
        && items::parent(from) == items::parent(path)
    {
        if marks_active(s) {
            marked.clone_from(&s.sources.marked);
        } else {
            marked.push(from.to_owned());
        }
        if mods.shift {
            let rows = layers(s);
            let find = |p: &str| rows.iter().position(|r| r.path == p);
            if let (Some(a), Some(b)) = (find(from), find(path)) {
                for layer in &rows[a.min(b)..=a.max(b)] {
                    if layer.item.key().is_some()
                        && items::parent(&layer.path) == items::parent(path)
                        && !marked.contains(&layer.path)
                    {
                        marked.push(layer.path.clone());
                    }
                }
            }
        } else if let Some(index) = marked.iter().position(|p| p == path) {
            marked.remove(index);
            next = marked.last().cloned().unwrap_or_default();
        } else {
            marked.push(next.clone());
        }
    }
    if marked.len() < 2 {
        marked.clear();
    }
    s.sources.marked = marked;
    s.sources.marked_in = scope(s);
    s.select(&next);
}

fn focus(s: &mut App, tx: &mut Tx, path: &str, mods: Mods) {
    select(s, path, mods);
    let key = format!("source:row:{path}");
    tx.focus(key.clone(), true);
    tx.scroll_into_view(key);
}

fn key(s: &mut App, path: &str, event: &KeyEvent, tx: &mut Tx) -> bool {
    if tx
        .focused()
        .is_some_and(|key| !key.starts_with("source:row:"))
    {
        return false;
    }
    match event.key {
        Key::Up | Key::Down if event.mods.alt => items::step(s, path, event.key == Key::Up),
        Key::Up | Key::Down | Key::Home | Key::End => {
            let rows = layers(s);
            let mut paths = rows
                .iter()
                .filter(|r| r.item.key().is_some())
                .map(|r| r.path.as_str());
            let target = match event.key {
                Key::Home => paths.next(),
                Key::End => paths.next_back(),
                Key::Up => paths.rev().skip_while(|p| *p != path).nth(1),
                _ => paths.skip_while(|p| *p != path).nth(1),
            }
            .map(str::to_owned);
            if let Some(target) = target {
                focus(s, tx, &target, event.mods);
            }
        }
        Key::Left | Key::Right => {
            let right = event.key == Key::Right;
            let expanded = !s.sources.collapsed.contains(&folded_key(s, path));
            let Some(item) = item_at(s, path) else {
                return false;
            };
            if !item.children.is_empty() && right != expanded {
                fold(s, path);
            } else if !right && !items::parent(path).is_empty() {
                focus(s, tx, items::parent(path), Mods::NONE);
            } else if right && let Some(child) = item.children.iter().rev().find_map(SceneItem::key)
            {
                let next = items::path_in(path, child);
                focus(s, tx, &next, Mods::NONE);
            }
        }
        Key::Enter => actions::properties(s, path),
        Key::Function(2) => actions::rename(s, path),
        Key::Backspace | Key::Delete => items::remove(s, path),
        Key::Command('c') => items::copy(s, path),
        Key::Command('v') => items::paste(s, None, false),
        Key::Command('d') => items::paste(s, Some(path), true),
        Key::Command('g') if event.mods.shift && crate::desktop::plain_command(event.mods) => {
            items::ungroup(s, path)
        }
        Key::Command('g') if crate::desktop::plain_command(event.mods) => {
            items::group(s, path, None)
        }
        Key::Command('l') => items::toggle(s, path, "locked"),
        _ => return false,
    }
    true
}

// Drop slots are in the flat, expanded view; only sibling rows consume a
// slot in this stack. A drop in the middle of a different group is ignored.
fn drop_at(s: &mut App, path: &str, at: usize) {
    let rows = layers(s);
    let parent = items::parent(path);
    let sibling = |r: &Layer<'_>| items::parent(&r.path) == parent;
    let Some(from) = rows.iter().position(|r| r.path == path) else {
        return;
    };
    if at > rows.len() {
        return;
    }
    if let Some(next) = rows.get(at)
        && !sibling(next)
        && next.depth >= rows[from].depth
    {
        return;
    }
    if !parent.is_empty() {
        let Some(start) = rows.iter().position(|r| r.path == parent) else {
            return;
        };
        if at <= start
            || rows[start + 1..at]
                .iter()
                .any(|r| r.depth < rows[from].depth)
        {
            return;
        }
    }
    let before = rows[..at].iter().filter(|r| sibling(r)).count();
    items::reorder(s, path, before.saturating_sub(usize::from(from < at)));
}

fn row_events(face: El, path: &str, index: usize, count: usize) -> El {
    face.on_press({
        let path = path.to_owned();
        move |s: &mut App, tx: &mut Tx| select(s, &path, tx.mods())
    })
    .on_double_press({
        let path = path.to_owned();
        move |s: &mut App| actions::properties(s, &path)
    })
    .on_secondary_press({
        let path = path.to_owned();
        move |s: &mut App, _, _| actions::open(s, &path)
    })
    .on_key({
        let path = path.to_owned();
        move |s: &mut App, event, tx| key(s, &path, event, tx)
    })
    .on_drag({
        let path = path.to_owned();
        move |s: &mut App, drag, tx| match drag.phase {
            Phase::Down => s.sources.drop_at = None,
            Phase::Move => {
                s.sources.drop_at =
                    (drag.dy.abs() > 4.0).then(|| scenes::drop_index(index, drag.y, count));
            }
            Phase::Up => {
                if s.sources.drop_at.take().is_some() && !drag.cancelled() {
                    tx.animated();
                    drop_at(s, &path, scenes::drop_index(index, drag.y, count));
                }
            }
        }
    })
}

fn indicator(s: &App, source: &str, path: &str) -> Option<El> {
    let run = s.session.running.get(source)?;
    let id = source.to_owned();
    let key = format!("source:status:{path}");
    if run.needs_pick {
        return Some(
            kit::icon(key, "clock", "Choose a screen or window", move |s| {
                pick_screen(s, &id)
            })
            .size(20., 22.),
        );
    }
    if run.state == SourceRun::Opening && run.warning.is_none() {
        return Some(
            el().size(6., 6.)
                .mr(6.)
                .radius(3.)
                .fill(kit::accent())
                .help(run.detail.as_deref().unwrap_or("Starting…")),
        );
    }
    let message = match run.state {
        SourceRun::Failed => run.error.as_deref().unwrap_or("Couldn’t start the source."),
        SourceRun::WaitingForPermission => {
            run.error.as_deref().unwrap_or("Waiting for permission.")
        }
        _ => run.warning.as_deref()?,
    };
    Some(kit::icon(key, "warning", message, move |s| properties::open(s, &id)).size(20., 22.))
}

fn layer_row(s: &App, setup: &Setup, layer: &Layer<'_>, index: usize, count: usize) -> El {
    let Layer {
        item,
        path,
        depth,
        expanded,
        ..
    } = layer;
    let selected =
        selected(s) == Some(path.as_str()) || (marks_active(s) && s.sources.marked.contains(path));
    let narrow = s.sources.narrow;
    let indent = if narrow { 8. } else { 16. };
    let mut label = model::item_label(setup, item);
    let source = item.source.as_ref().and_then(|id| setup.source(id));
    if item.source.is_some() && source.is_none() {
        label.push_str(" · Missing");
    }
    let is_camera = source.is_some_and(|src| matches!(src.kind, SourceKind::Camera(_)));
    let run = source.and_then(|src| s.session.running.get(&src.id));
    let camera_off = match run {
        Some(run) => run.state == SourceRun::Off,
        None => source.is_some_and(|src| src.kind.is_disabled()),
    };
    if let Some(run) = run {
        if run.state == SourceRun::Paused {
            label.push_str(" · Paused");
        } else if run.state == SourceRun::Off {
            label.push_str(" · Off");
        } else if is_camera && !item.visible && run.state == SourceRun::Running {
            label.push_str(" · On");
        } else if let Some(detail) = &run.detail {
            label.push_str(" · ");
            label.push_str(detail);
        }
    } else if camera_off {
        label.push_str(" · Off");
    }
    let face = scenes::list_row(selected)
        .key(format!("source:row:{path}"))
        .role("option")
        .a11y_selected(selected)
        .label(&label)
        .focusable(true)
        .tab_always(true)
        .hover_group()
        .px(4.)
        .pl(4. + (*depth as f32 * indent).min(if narrow { 16. } else { 48. }));
    let mut face = if item.key().is_none() {
        // Inline boxes may have no identity. Never let their controls act
        // on the parent; give the box a stable key when explicitly requested.
        let parent = items::parent(path).to_owned();
        let index = layer.index;
        face.help("Assign an item ID to edit this box")
            .press_on_return()
            .child(kit::label(label).grow(1.).truncate_fade())
            .child(kit::muted("Make editable"))
            .on_press(move |s: &mut App| items::identify(s, &parent, index))
    } else {
        let mut face = row_events(face, path, index, count);
        let icon = if item.children.is_empty() {
            let p = path.clone();
            kit::icon(
                format!("source:glyph:{path}"),
                model::item_icon(setup, item),
                &label,
                move |s| s.select(&p),
            )
            .inert()
            .a11y_hidden()
        } else {
            let p = path.clone();
            let (icon, hint) = if *expanded {
                ("chevron-down", "Collapse")
            } else {
                ("chevron-right", "Expand")
            };
            kit::icon(
                format!("source:fold:{path}"),
                icon,
                format!("{hint} {label}"),
                move |s| fold(s, &p),
            )
        };
        let opacity = if item.visible && !camera_off {
            1.
        } else {
            0.55
        };
        face.push_child(icon.size(20., 22.).opacity(opacity));
        face.push_child(
            kit::label(&label)
                .grow(1.)
                .min_w(0.)
                .ml(4.)
                .mr(3.)
                .truncate_fade()
                .help_when_truncated(&label)
                .opacity(opacity),
        );
        if let Some(src) = source {
            if let Some(status) = indicator(s, &src.id, path) {
                face.push_child(status);
            }
            if src.kind.has_video() {
                face.push_child(iso::badge(s, setup, src, path));
            }
        }
        let p = path.clone();
        let (eye, verb) = if item.visible {
            ("eye", "Hide")
        } else {
            ("eye-off", "Show")
        };
        face.push_child(
            kit::icon(
                format!("source:eye:{path}"),
                eye,
                format!("{verb} {label}"),
                move |s| items::toggle(s, &p, "visible"),
            )
            .size(22., 22.),
        );
        if !narrow || item.locked {
            let p = path.clone();
            let (icon, verb) = if item.locked {
                ("lock", "Unlock")
            } else {
                ("unlock", "Lock")
            };
            face.push_child(
                kit::icon(
                    format!("source:lock:{path}"),
                    icon,
                    format!("{verb} {label}"),
                    move |s| items::toggle(s, &p, "locked"),
                )
                .size(22., 22.),
            );
        }
        face
    };
    if !item.visible {
        face = face.description("Hidden");
    }
    scenes::drop_line(face, index, count, s.sources.drop_at)
}

fn toolbar(s: &App) -> El {
    let path = selected(s);
    let position = path.and_then(|p| items::place(s, p));
    let can_add = current(s).is_some();
    row()
        .w_full()
        .items_center()
        .justify_between()
        .child(
            row()
                .items_center()
                .child(scenes::tool(
                    "sources:add",
                    "plus",
                    "Add a source",
                    can_add,
                    add,
                ))
                .child(scenes::tool(
                    "sources:remove",
                    "minus",
                    "Remove source",
                    path.is_some(),
                    delete_selected,
                ))
                .child(scenes::tool(
                    "sources:props",
                    "settings",
                    "Properties",
                    path.is_some(),
                    |s| {
                        if let Some(path) = selected(s).map(str::to_owned) {
                            actions::properties(s, &path);
                        }
                    },
                ))
                .child(scenes::tool(
                    "sources:more",
                    "more",
                    "Source actions",
                    can_add,
                    |s| {
                        let path = selected(s).unwrap_or_default().to_owned();
                        actions::open(s, &path);
                    },
                )),
        )
        .child(
            row()
                .items_center()
                .child(scenes::tool(
                    "sources:up",
                    "chevron-up",
                    "Move up",
                    position.is_some_and(|(i, _)| i > 0),
                    |s| {
                        if let Some(path) = selected(s).map(str::to_owned) {
                            items::step(s, &path, true);
                        }
                    },
                ))
                .child(scenes::tool(
                    "sources:down",
                    "chevron-down",
                    "Move down",
                    position.is_some_and(|(i, n)| i + 1 < n),
                    |s| {
                        if let Some(path) = selected(s).map(str::to_owned) {
                            items::step(s, &path, false);
                        }
                    },
                )),
        )
}

pub fn dock(s: &App) -> El {
    let mut list = col()
        .key("sources:list")
        .role("listbox")
        .label("Sources")
        .w_full()
        .min_w(0.)
        .min_h(0.)
        .grow(1.)
        .padding(6.)
        .scroll(Default::default())
        .on_layout(|s: &mut App, [_, _, width, _]| {
            s.sources.narrow = width < 220.;
            s.palette.changed(true);
        })
        .on_background_press(|s: &mut App| select(s, "", Mods::NONE))
        .on_secondary_press(|s: &mut App, _, _| {
            if current(s).is_some() {
                actions::open(s, "");
            }
        });
    let rows = layers(s);
    if rows.is_empty() {
        let message = if current(s).is_some() {
            "No sources in this scene"
        } else {
            "No scene selected"
        };
        list = list.center().child(kit::muted(message).wrap());
    } else if let Some((setup, _)) = current(s) {
        for (i, layer) in rows.iter().enumerate() {
            list.push_child(layer_row(s, setup, layer, i, rows.len()));
        }
    }
    kit::dock("Sources", list, toolbar(s))
}
