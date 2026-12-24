//! A single capture surface, shared by every source and handle. Reordering
//! or removing a scene item during a drag must never retarget the edit.
use super::{
    Monitor, Slot,
    geometry::{DragStart, Frame, HANDLES, Kind, Placement, Point, Step},
    mask::{self, Mask, MaskStart},
    menus::Menu,
};
use crate::palette::Item;
use crate::{App, kit, model, session::Selection};
use isocast_protocol::{CanvasId, FilterKind, Scene, SceneItem, Setup, SourceKind};
use rune::{
    Color, Cursor, Drag, El, Key, KeyEvent, LineCap, Phase, Shape, TextStyle, Transition, Tx, el,
    row,
};
use serde_json::{Value, json};

const BLEED: f32 = 6.;
/// How far past a mask's box the handle that turns it is.
const KNOB: f32 = 22.;
const SURFACE: &str = "canvas:surface";

#[derive(Default)]
pub(super) struct State {
    hover: Option<Hit>,
    gesture: Option<Gesture>,
    released: Option<Released>,
    mask: Option<MaskEdit>,
    /// The press before this one ended a mask's editing: as the first of a
    /// double-click it doesn't begin it again.
    left: bool,
}

/// The selected item's mask has the handles, instead of the item.
struct MaskEdit {
    selection: Selection,
    canvas: CanvasId,
    /// The filter, as patches call it.
    key: String,
}

struct Gesture {
    selection: Selection,
    canvas: CanvasId,
    studio: bool,
    key: String,
    zoom: f32,
    kind: Kind,
    start: Start,
    last: Option<Step>,
}

enum Start {
    Item(DragStart),
    /// And where on the canvas it was pressed.
    Mask(MaskStart, Point),
}

impl Gesture {
    fn current(&self, s: &App) -> bool {
        self.canvas == s.session.edit_canvas()
            && self.studio == s.session.studio
            && Some(&self.selection) == s.session.selection.as_ref()
            && edited(s).is_some_and(|scene| scene.id == self.selection.scene)
    }
}

struct Released {
    selection: Selection,
    canvas: CanvasId,
    shape: Placement,
    until: f64,
}

#[derive(PartialEq)]
struct Hit {
    path: String,
    /// On the mask being edited, not on the item.
    mask: bool,
    kind: Kind,
    cursor: Cursor,
}

/// The hold on a resized shape ends without a new picture to say so.
pub(super) fn poll(s: &mut App) -> bool {
    let left = s.canvas.editor.mask.is_some() && editing(s).is_none() && leave_mask(s);
    let editor = &mut s.canvas.editor;
    s.feeds.follow_zooms(editor.mask.is_some());
    let over = editor.released.as_ref().is_some_and(|r| s.now >= r.until);
    if over {
        editor.released = None;
    }
    over || left
}

fn edited(s: &App) -> Option<&Scene> {
    let session = &s.session;
    let id = if session.studio {
        session.staged()
    } else {
        session.on_air()
    }?;
    model::find_scene(session.edited_setup()?, id)
}

fn chain<'a>(items: &'a [SceneItem], path: &str) -> Option<Vec<&'a SceneItem>> {
    let mut list = items;
    let mut chain = Vec::new();
    for id in model::path_keys(path) {
        let item = list.iter().find(|item| model::key(item) == id)?;
        chain.push(item);
        list = &item.children;
    }
    (!chain.is_empty()).then_some(chain)
}

fn placement(items: &[SceneItem], path: &str) -> Option<Placement> {
    Placement::chain(&chain(items, path)?)
}

/// What the picture that is edited is called.
fn target(s: &App) -> String {
    let canvas = s.session.edit_canvas();
    if s.session.studio {
        canvas.preview_target()
    } else {
        canvas.program_target()
    }
}

/// Mask `key` of the item at `path` among `items`, on the picture `target`
/// shows now.
fn mask_at(
    s: &App,
    target: &str,
    setup: &Setup,
    items: &[SceneItem],
    path: &str,
    key: &str,
) -> Option<Mask> {
    let chain = chain(items, path)?;
    let item = *chain.last()?;
    let source = natural_size(s, setup, item)?;
    let zoomed = match s.feeds.zoomed(target) {
        Some(items) => items.iter().find(|z| z.item == path).map(|z| z.shows),
        // Another computer's stills don't say what a zoomed item shows.
        None if crate::zoom::on(s, item.source.as_deref()?) => return None,
        None => None,
    };
    Mask::of(setup, &chain, key, source, zoomed)
}

/// The shape masks on the item at `path` that can be edited on the picture,
/// last first: what patches call each, and where it is.
fn masks(s: &App, path: &str) -> Vec<(String, Mask)> {
    let found = || {
        let (setup, scene) = (s.session.edited_setup()?, edited(s)?);
        let chain = model::item_chain(scene, path)?;
        if s.canvas.locked || chain.iter().any(|it| it.locked) {
            return None;
        }
        let source = setup.source(chain.last()?.source.as_deref()?)?;
        let target = target(s);
        let shape = |f: &&isocast_protocol::Filter| matches!(f.kind, FilterKind::ShapeMask(_));
        let keys = source.filters.iter().rev().filter(shape).map(|f| f.key());
        let at = |key: &str| mask_at(s, &target, setup, &scene.items, path, key);
        let masks = keys.filter_map(|key| Some((key.to_owned(), at(key)?)));
        Some(masks.collect())
    };
    found().unwrap_or_default()
}

/// The mask that has the handles, for as long as it can.
fn editing(s: &App) -> Option<(&str, Mask)> {
    let edit = s.canvas.editor.mask.as_ref()?;
    let (setup, scene) = (s.session.edited_setup()?, edited(s)?);
    let Selection { path, .. } = &edit.selection;
    let locked = || model::item_chain(scene, path).is_none_or(|c| c.iter().any(|it| it.locked));
    if edit.canvas != s.session.edit_canvas()
        || s.session.selection.as_ref() != Some(&edit.selection)
        || edit.selection.scene != scene.id
        || s.canvas.locked
        || locked()
    {
        return None;
    }
    let mask = mask_at(s, &target(s), setup, &scene.items, path, &edit.key)?;
    Some((&edit.key, mask))
}

/// Give the handles to mask `key` of the item at `path`.
pub fn edit_mask(s: &mut App, path: &str, key: &str) {
    s.select(path);
    s.canvas.editor.released = None;
    s.canvas.editor.hover = None;
    s.canvas.editor.mask = s.session.selection.clone().map(|selection| MaskEdit {
        selection,
        canvas: s.session.edit_canvas(),
        key: key.to_owned(),
    });
}

/// Give them back to the item.
pub fn leave_mask(s: &mut App) -> bool {
    s.canvas.editor.hover = None;
    s.canvas.editor.mask.take().is_some()
}

/// The masks the item at `path` has to edit: what a menu calls each, what
/// patches do, and whether it has the handles.
pub fn mask_choices(s: &App, path: &str) -> Vec<(String, String, bool)> {
    let selected = s.session.selection.as_ref();
    let now = editing(s).filter(|_| selected.is_some_and(|sel| sel.path == path));
    let masks = masks(s, path);
    let several = masks.len() > 1;
    let choice = |(key, _): (String, Mask)| {
        let name = if several {
            let filter = crate::properties::humanize(&key.replace('-', "_"));
            format!("Edit Mask: {filter}")
        } else {
            "Edit Mask".to_owned()
        };
        let on = now.is_some_and(|(now, _)| now == key);
        (name, key, on)
    };
    masks.into_iter().rev().map(choice).collect()
}

/// An item of the scene being edited that shows source `id` and can be
/// changed: the selected one, if it does.
fn showing(s: &App, id: &str) -> Option<String> {
    fn find(items: &[SceneItem], id: &str, parent: &str) -> Option<String> {
        let mut free = items
            .iter()
            .rev()
            .filter(|it| !it.locked && it.key().is_some());
        free.find_map(|it| {
            let path = format!("{parent}{}", model::key(it));
            if it.source.as_deref() == Some(id) && it.rect.is_some() {
                return Some(path);
            }
            find(&it.children, id, &format!("{path}/"))
        })
    }
    let scene = edited(s).filter(|_| !s.canvas.locked)?;
    let selected = s.session.selection.as_ref().filter(|x| x.scene == scene.id);
    let shows = |chain: Vec<&SceneItem>| {
        chain.iter().all(|it| !it.locked)
            && chain
                .last()
                .is_some_and(|it| it.source.as_deref() == Some(id))
    };
    selected
        .filter(|x| model::item_chain(scene, &x.path).is_some_and(shows))
        .map(|x| x.path.clone())
        .or_else(|| find(&scene.items, id, ""))
}

/// Whether the picture being edited shows source `id`.
pub fn shows(s: &App, id: &str) -> bool {
    showing(s, id).is_some()
}

/// Edit filter `at` of source `id`, a shape mask, on the picture.
pub fn edit_filter(s: &mut App, id: &str, at: usize) {
    let source = s.session.setup.as_deref().and_then(|x| x.source(id));
    let key = source.and_then(|src| Some(src.filters.get(at)?.key().to_owned()));
    let Some((path, key)) = showing(s, id).zip(key) else {
        return;
    };
    if masks(s, &path).iter().any(|(k, _)| *k == key) {
        edit_mask(s, &path, &key);
    } else {
        s.toast("This mask’s place can’t be shown on the picture. Its numbers are in Filters.");
    }
}

pub fn actions(s: &App, out: &mut Vec<Item>) {
    fn walk(s: &App, setup: &Setup, items: &[SceneItem], parent: &str, out: &mut Vec<Item>) {
        for item in items {
            let path = format!("{parent}{}", model::key(item));
            let name = model::item_label(setup, item);
            for (choice, key, on) in mask_choices(s, &path) {
                let name = choice.replacen("Edit Mask", &format!("Edit Mask of {name}"), 1);
                let id = format!("source/{path}/mask/{key}/edit");
                let path = path.clone();
                let edit = move |s: &mut App| edit_mask(s, &path, &key);
                let item = Item::new(id, name, "Sources", edit).also(&["shape mask", "crop"]);
                out.push(item.unless(on, "Editing"));
            }
            walk(s, setup, &item.children, &format!("{path}/"), out);
        }
    }
    if let (Some(setup), Some(scene)) = (s.session.edited_setup(), edited(s)) {
        walk(s, setup, &scene.items, "", out);
    }
    if editing(s).is_some() {
        let done = |s: &mut App| {
            leave_mask(s);
        };
        out.push(Item::new(
            "canvas/mask/done",
            "Stop Editing Mask",
            "Sources",
            done,
        ));
    }
}

/// The picture can be several live edits behind the optimistic setup.
/// Look up the selected path in that picture's setup, not the latest one:
/// `at` finds the item, or its mask, there.
/// For an inherited layout, only the selected top-level subtree needs fitting.
fn shown(
    s: &App,
    m: &Monitor<'_>,
    selected: &Selection,
    current: Placement,
    at: impl Fn(&Setup, &[SceneItem]) -> Option<Placement>,
) -> Option<Placement> {
    let state = &s.canvas.editor;
    if state
        .gesture
        .as_ref()
        .is_some_and(|g| g.current(s) && g.kind != Kind::Move)
        || state.released.as_ref().is_some_and(|r| {
            r.canvas == m.canvas
                && r.selection == *selected
                && r.shape == current
                && s.now < r.until
        })
    {
        return Some(current);
    }
    let Some(revision) = s.feeds.revision(&m.target) else {
        return Some(current);
    };
    if revision == s.session.revision && !s.session.editing() {
        return Some(current);
    }
    let setup = s.session.setup_at(revision)?;
    let scene = model::find_scene(&setup, &selected.scene)?;
    if m.canvas.is_main() {
        return at(&setup, &scene.items);
    }
    if let Some(layout) = scene.arrangement(m.canvas) {
        return at(&setup, &layout.items);
    }
    let extra = setup.extra_canvas(m.canvas)?;
    let key = selected.path.split('/').next()?;
    let mut root = [scene.items.iter().find(|it| model::key(it) == key)?.clone()];
    isocast_protocol::fit_items(
        &mut root,
        (setup.canvas.width, setup.canvas.height),
        (extra.width, extra.height),
        &|id| model::find_scene(&setup, id).is_some_and(|sc| sc.letterboxed_on(m.canvas)),
    );
    at(&setup, &root)
}

fn hit(s: &App, point: Point, surface: Surface) -> Option<Hit> {
    let zoom = surface.zoom;
    let scene = edited(s)?;
    let selected = s
        .session
        .selection
        .as_ref()
        .filter(|sel| sel.scene == scene.id);
    let editing = editing(s);
    if let (Some(sel), Some((_, mask))) = (selected, &editing) {
        let p = mask.placement;
        let [x, y] = surface.knob(p).1;
        let knob = surface.canvas(x, y);
        if let Some((kind, cursor)) = mask::grab(p, knob, point, zoom) {
            return Some(Hit {
                path: sel.path.clone(),
                mask: true,
                kind,
                cursor,
            });
        }
    }
    let free = !s.canvas.locked && editing.is_none();
    if let Some(sel) = selected
        && let Some(chain) = model::item_chain(scene, &sel.path)
        && let Some(p) = Placement::chain(&chain)
    {
        let movable = free && !chain.iter().any(|it| it.locked);
        if movable && let Some((side, cursor)) = p.handle_at(point, zoom) {
            return Some(Hit {
                path: sel.path.clone(),
                mask: false,
                kind: Kind::Size(side),
                cursor,
            });
        }
        // A child picked in Sources gets priority over the group containing it.
        if chain.len() > 1 && p.contains(point) {
            return Some(Hit {
                path: sel.path.clone(),
                mask: false,
                kind: Kind::Move,
                cursor: if movable {
                    Cursor::Move
                } else {
                    Cursor::Default
                },
            });
        }
    }
    for item in scene.items.iter().rev() {
        let path = model::key(item);
        let chosen = selected.is_some_and(|sel| sel.path == path);
        if (chosen || item.visible)
            && !path.is_empty()
            && Placement::of(item, Frame::ROOT).is_some_and(|p| p.contains(point))
        {
            let movable = chosen && free && !item.locked;
            return Some(Hit {
                path: path.to_string(),
                mask: false,
                kind: Kind::Move,
                cursor: if movable {
                    Cursor::Move
                } else {
                    Cursor::Default
                },
            });
        }
    }
    None
}

pub(super) fn natural_size(s: &App, setup: &Setup, item: &SceneItem) -> Option<Point> {
    let id = item.source.as_deref()?;
    if let Some(source) = s.session.running.get(id)
        && let (Some(w), Some(h)) = (source.width, source.height)
        && w > 0
        && h > 0
    {
        return Some([w as f32, h as f32]);
    }
    let (w, h) = match &model::find_source(setup, id)?.kind {
        SourceKind::Browser(b) => (b.width, b.height),
        SourceKind::Chat(c) => (c.width, c.height),
        SourceKind::TestPattern(t) => (t.width, t.height),
        SourceKind::Camera(c) => (c.width?, c.height?),
        SourceKind::Image(img) => (img.width?, img.height?),
        SourceKind::Slideshow(slides) => (slides.width?, slides.height?),
        SourceKind::Text(text) => (text.width?, text.height?),
        SourceKind::Color(c) => c
            .width
            .zip(c.height)
            .unwrap_or((setup.canvas.width, setup.canvas.height)),
        _ => return None,
    };
    (w > 0 && h > 0).then_some([w as f32, h as f32])
}

/// Its own for each drag, so that each is a step to undo.
fn drag_key(s: &App) -> String {
    format!("drag:{}", s.now)
}

/// A drag of the mask being edited.
fn begin_mask(s: &mut App, point: Point, zoom: f32, kind: Kind) -> Option<Gesture> {
    let selection = s.session.selection.clone()?;
    let canvas = s.session.edit_canvas();
    let (setup, scene) = (s.session.edited_setup()?, edited(s)?);
    let (key, mask) = editing(s)?;
    let id = model::item_chain(scene, &selection.path)?
        .last()?
        .source
        .clone()?;
    let raw = mask_json(s, &id, key)?;
    let start = MaskStart::new(setup, &scene.items, &mask, key, raw, point);
    Some(Gesture {
        key: drag_key(s),
        canvas,
        selection,
        studio: s.session.studio,
        zoom,
        kind,
        start: Start::Mask(start, point),
        last: None,
    })
}

/// Mask `key` of source `id` as the setup has it.
fn mask_json<'a>(s: &'a App, id: &str, key: &str) -> Option<&'a Value> {
    let sources = s.session.setup_json()?["sources"].as_array()?;
    let filters = &sources.iter().find(|src| src["id"] == id)?["filters"];
    let named = |f: &&Value| f["id"].as_str().or(f["kind"].as_str()) == Some(key);
    filters.as_array()?.iter().find(named)
}

/// The change to `fields` of mask `key` on the selected item.
fn mask_patch(s: &App, key: &str, mut fields: Value) -> Option<Value> {
    let id = s
        .session
        .selected(|_, chain| chain.last()?.source.clone())??;
    let name = if mask_json(s, &id, key)?["id"].is_string() {
        "id"
    } else {
        "kind"
    };
    fields[name] = json!(key);
    Some(json!({"sources": [{"id": id, "filters": [fields]}]}))
}

fn begin(s: &mut App, surface: Surface, d: &Drag) -> Option<Gesture> {
    let (point, zoom, mods) = (surface.canvas(d.x, d.y), surface.zoom, d.press_mods());
    let mut found = hit(s, point, surface);
    s.canvas.editor.released = None;
    if s.canvas.editor.mask.is_some() {
        if let Some(hit) = found.as_ref().filter(|hit| hit.mask) {
            let kind = hit.kind;
            return begin_mask(s, point, zoom, kind);
        }
        // A press beside the mask ends its editing. On the same item, or on
        // nothing, that is all it does.
        leave_mask(s);
        s.canvas.editor.left = true;
        let selected = s.session.selection.as_ref().map(|sel| sel.path.as_str());
        found = found.filter(|hit| Some(hit.path.as_str()) != selected);
        found.as_ref()?;
    }
    let Some(found) = found else {
        s.select("");
        return None;
    };
    s.select(&found.path);
    let left = std::mem::take(&mut s.canvas.editor.left);
    if d.clicks == 2 && !left && found.kind == Kind::Move {
        let masks = masks(s, &found.path);
        let under = masks.iter().find(|(_, m)| m.placement.contains(point));
        if let Some((key, _)) = under.or(masks.first()) {
            edit_mask(s, &found.path, key);
            return None;
        }
    }
    let selection = s.session.selection.clone()?;
    let setup = s.session.edited_setup()?;
    let scene = edited(s)?;
    let chain = model::item_chain(scene, &selection.path)?;
    let item = *chain.last()?;
    if s.canvas.locked || chain.iter().any(|it| it.locked) {
        return None;
    }
    let kind = match found.kind {
        Kind::Size(side) if mods.alt && item.source.is_some() => Kind::Crop(side),
        Kind::Size(side) => Kind::Size(side),
        _ => Kind::Move,
    };
    let natural = if matches!(kind, Kind::Crop(_)) {
        natural_size(s, setup, item)
    } else {
        None
    };
    let start = DragStart::new(setup, &scene.items, &chain, kind, natural)?;
    let canvas = s.session.edit_canvas();
    Some(Gesture {
        key: drag_key(s),
        canvas,
        selection,
        studio: s.session.studio,
        zoom,
        kind,
        start: Start::Item(start),
        last: None,
    })
}

/// A list containing an anonymous box is replaced as a whole by the
/// protocol, rather than merged by id. Expand only those lists, from the
/// inside out, preserving the other items exactly as the editor saw them.
pub(crate) fn item_patch(
    s: &App,
    scene: &Scene,
    chain: &[&SceneItem],
    fields: Value,
) -> Option<Value> {
    fn key(v: &Value) -> Option<&str> {
        v["id"]
            .as_str()
            .or_else(|| v["source"].as_str())
            .or_else(|| v["scene"].as_str())
    }

    fn expand(items: &[Value], patch: &mut Value, depth: usize) -> Option<()> {
        let change = patch.get_mut(0)?;
        let id = key(change)?;
        let at = items.iter().position(|v| key(v) == Some(id))?;
        if depth > 0
            && let Some(children) = change.get_mut("children")
        {
            expand(items[at]["children"].as_array()?, children, depth - 1)?;
        }
        if items.iter().any(|v| key(v).is_none()) {
            let mut full = items.to_vec();
            full[at] = isocast_protocol::change::merge_patch(&items[at], change);
            *patch = Value::Array(full);
        }
        Some(())
    }

    let mut patch = s.session.canvas_item_patch(&scene.id, chain, fields);
    let mut siblings = &scene.items;
    for item in chain {
        if siblings.iter().any(|it| it.key().is_none()) {
            let raw = s.session.canvas_json()?["scenes"]
                .as_array()?
                .iter()
                .find(|v| v["id"] == scene.id)?;
            expand(
                raw["items"].as_array()?,
                &mut patch["scenes"][0]["items"],
                chain.len().saturating_sub(1),
            )?;
            break;
        }
        siblings = &item.children;
    }
    Some(patch)
}

fn patch(s: &App, fields: Value) -> Option<Value> {
    let scene = edited(s)?;
    let selected = s.session.selection.as_ref()?;
    if s.canvas.locked || selected.scene != scene.id {
        return None;
    }
    let chain = model::item_chain(scene, &selected.path)?;
    let item = chain.last()?;
    if chain.iter().any(|it| it.locked) || item.rect.is_none() {
        return None;
    }
    item_patch(s, scene, &chain, fields)
}

fn drag(s: &mut App, d: &Drag, tx: &mut Tx, surface: Surface) {
    tx.instant();
    if d.phase == Phase::Down {
        tx.focus(SURFACE, false);
        s.canvas.editor.gesture = begin(s, surface, d);
        return;
    }
    let Some(mut g) = s.canvas.editor.gesture.take() else {
        return;
    };
    if !g.current(s) {
        return;
    }
    if d.phase == Phase::Up {
        s.canvas.editor.hover = None;
    }
    if d.cancelled() {
        if g.last.is_some()
            && let Some(change) = match &g.start {
                Start::Item(start) => patch(s, start.restore()),
                Start::Mask(start, _) => mask_patch(s, &start.key, start.restore(g.kind)),
            }
        {
            s.edit_live(change, g.key);
        }
        return;
    }
    if g.last.is_some() || d.dx.hypot(d.dy) >= 3. {
        let mods = tx.mods();
        let limit = if !s.layout.preview.snapping || mods.cmd || mods.ctrl {
            0.
        } else {
            s.layout.preview.distance as f32 / g.zoom
        };
        let delta = [d.dx / g.zoom, d.dy / g.zoom];
        let step = match &g.start {
            Start::Item(start) => start.step(delta, mods, limit),
            Start::Mask(start, press) => {
                let Some((_, now)) = editing(s).filter(|(key, _)| *key == start.key) else {
                    return;
                };
                let point = [press[0] + delta[0], press[1] + delta[1]];
                start.step(&now, g.kind, point, mods, limit)
            }
        };
        if g.last
            .as_ref()
            .is_none_or(|last| last.fields != step.fields)
        {
            let change = match &g.start {
                Start::Item(_) => patch(s, step.fields.clone()),
                Start::Mask(start, _) => mask_patch(s, &start.key, step.fields.clone()),
            };
            let Some(change) = change else {
                return;
            };
            s.edit_live(change, g.key.clone());
        }
        g.last = Some(step);
    }
    if d.phase != Phase::Up {
        s.canvas.editor.gesture = Some(g);
    } else if g.last.is_some()
        && g.kind != Kind::Move
        && let Some(shape) = match &g.start {
            Start::Item(_) => s
                .session
                .selected(|_, chain| Placement::chain(chain))
                .flatten(),
            Start::Mask(..) => editing(s).map(|(_, mask)| mask.placement),
        }
    {
        // Avoid a jump back to an older picture on release. Bound the hold
        // in case the daemon refused the change or the feed stopped.
        let until = s.now + 0.5;
        s.canvas.editor.released = Some(Released {
            selection: g.selection,
            canvas: g.canvas,
            shape,
            until,
        });
        tx.wake_at(until);
    }
}

/// The shell can route unhandled shortcuts here when focus is outside
/// the viewer. Source rows and text fields get their own bindings first.
pub fn key(s: &mut App, ev: &KeyEvent) -> bool {
    key_with_repeat(s, ev, false)
}

fn key_with_repeat(s: &mut App, ev: &KeyEvent, repeat: bool) -> bool {
    if s.canvas.menu.is_some() || !s.dialog.is_empty() || s.confirmation.is_some() {
        return false;
    }
    if !ev.mods.shift && crate::desktop::plain_command(ev.mods) {
        for (key, action) in [
            ('e', "transform_edit"),
            ('f', "fit_screen"),
            ('s', "stretch_screen"),
            ('d', "center_screen"),
            ('r', "transform_reset"),
            ('l', "locked"),
        ] {
            if ev.is_command(key) {
                return super::transform(s, action);
            }
        }
    }
    if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt || ev.mods.logo {
        return false;
    }
    let n = if ev.mods.shift { 10 } else { 1 };
    match ev.key {
        Key::Left => super::nudge(s, -n, 0),
        Key::Right => super::nudge(s, n, 0),
        Key::Up => super::nudge(s, 0, -n),
        Key::Down => super::nudge(s, 0, n),
        Key::Enter if !ev.mods.shift && s.session.studio && s.session.staged().is_some() => {
            // Holding Return must take once, even past `DOUBLE_CLICK`.
            if !repeat {
                s.take(None);
            }
            true
        }
        _ => false,
    }
}

pub fn nudge(s: &mut App, dx: i32, dy: i32) -> bool {
    if let Some((key, mask)) = editing(s) {
        let fields = mask.nudged([dx as f32, dy as f32]);
        let gesture = format!("nudge:mask:{key}");
        let Some(change) = mask_patch(s, key, fields) else {
            return false;
        };
        s.edit_live(change, gesture);
        return true;
    }
    let Some(sel) = &s.session.selection else {
        return false;
    };
    let Some(rect) = s.session.selected(|_, chain| chain.last()?.rect).flatten() else {
        return false;
    };
    let fields = json!({"rect": {"x": rect.x.saturating_add(dx), "y": rect.y.saturating_add(dy)}});
    let Some(change) = patch(s, fields) else {
        return false;
    };
    let key = format!(
        "nudge:{}:{}:{}",
        s.session.edit_canvas(),
        sel.scene,
        sel.path
    );
    s.edit_live(change, key);
    true
}

#[derive(Clone, Copy)]
struct Surface {
    origin: Point,
    zoom: f32,
    size: Point,
}

impl Surface {
    fn canvas(self, x: f32, y: f32) -> Point {
        [
            (x - self.origin[0]) / self.zoom,
            (y - self.origin[1]) / self.zoom,
        ]
    }

    fn screen(self, [x, y]: Point) -> Point {
        [
            self.origin[0] + x * self.zoom,
            self.origin[1] + y * self.zoom,
        ]
    }

    /// The handle that turns `p`, and the edge it hangs from: past its top,
    /// or its foot, or inside it where neither has room.
    fn knob(self, p: Placement) -> (Point, Point) {
        let [x, y] = p.frame.y;
        let down = [x, y].map(|n| n / x.hypot(y));
        let from = |side: f32, by: f32| {
            let edge = self.screen(p.handle([0., side]));
            let at = [edge[0] + down[0] * by, edge[1] + down[1] * by];
            (edge, at)
        };
        let fits = |&(_, at): &(Point, Point)| {
            (0..2).all(|i| at[i] >= BLEED && at[i] <= self.size[i] - BLEED)
        };
        [from(-1., -KNOB), from(1., KNOB)]
            .into_iter()
            .find(fits)
            .unwrap_or_else(|| from(-1., KNOB))
    }

    fn outline(self, p: Placement, shape: Shape, width: f32, color: Color) -> Shape {
        let corners = [0, 2, 4, 6].map(|i| self.screen(p.handle(HANDLES[i])));
        shape.stroke_with(corners, true, width, LineCap::Round, color)
    }
}

/// What is drawn over the picture, in canvas pixels.
#[derive(Default)]
struct Marks {
    hover: Option<Placement>,
    selected: Option<Placement>,
    /// Being edited, with the handles the item has otherwise.
    mask: Option<Placement>,
    locked: bool,
    crop: bool,
    guides: [Option<f32>; 2],
}

impl Marks {
    fn is_empty(&self) -> bool {
        self.hover.is_none() && self.selected.is_none() && self.guides == [None; 2]
    }

    fn draw(&self, surface: Surface, picture: Point) -> Shape {
        let mut shape = Shape::new();
        if let Some(p) = self.hover {
            shape = surface.outline(p, shape, 1., Color::srgb(0xf5f5f5).alpha(0.55));
        }
        if let Some(p) = self.selected {
            let line = if self.locked || self.mask.is_some() {
                kit::dim()
            } else {
                kit::accent()
            };
            shape = surface.outline(p, shape, 3., Color::BLACK.alpha(0.5));
            shape = surface.outline(p, shape, 1., line);
        }
        let mut knob = None;
        if let Some(p) = self.mask {
            let (edge, at) = surface.knob(p);
            for (width, color) in [(3., Color::BLACK.alpha(0.5)), (1., kit::accent())] {
                shape = surface.outline(p, shape, width, color);
                shape = shape.segment(edge, at, width, LineCap::Round, color);
            }
            knob = Some(at);
        }
        // Move the handles and the outline together. Only a resize or crop
        // follows the pointer ahead of the video's revision.
        if let Some(p) = self.mask.or(self.selected.filter(|_| !self.locked)) {
            let color = if self.crop {
                kit::accent()
            } else {
                Color::srgb(0xf5f5f5)
            };
            let sides = HANDLES.map(|side| surface.screen(p.handle(side)));
            for [hx, hy] in sides.into_iter().chain(knob) {
                shape = shape
                    .rounded_rect([hx - 4., hy - 4., 8., 8.], 4., Color::BLACK.alpha(0.6))
                    .rounded_rect([hx - 3., hy - 3., 6., 6.], 3., color);
            }
        }
        let [ox, oy] = surface.origin;
        if let Some(v) = self.guides[0] {
            let x = ox + (v * surface.zoom).round();
            shape = shape.rect([x, oy, 1., picture[1]], kit::accent());
        }
        if let Some(v) = self.guides[1] {
            let y = oy + (v * surface.zoom).round();
            shape = shape.rect([ox, y, picture[0], 1.], kit::accent());
        }
        shape
    }
}

pub(super) fn overlay(s: &App, m: &Monitor<'_>) -> El {
    let Slot {
        x,
        y,
        w,
        h,
        zoom,
        offset,
        picture,
        ..
    } = m.slot;
    let left = offset[0].max(0.) - BLEED;
    let top = offset[1].max(0.) - BLEED;
    let width = w.min(picture[0]) + BLEED * 2.;
    let height = h.min(picture[1]) + BLEED * 2.;
    let surface = Surface {
        origin: [offset[0] - left, offset[1] - top],
        zoom,
        size: [width, height],
    };
    let state = &s.canvas.editor;
    let selected = s
        .session
        .selection
        .as_ref()
        .filter(|sel| m.scene.is_some_and(|sc| sc.id == sel.scene));
    let gesture = state.gesture.as_ref().filter(|g| g.current(s));
    let hover = state
        .hover
        .as_ref()
        .filter(|_| s.dialog.is_empty() && s.canvas.menu.is_none());
    let mut cursor = hover.map_or(Cursor::Default, |h| h.cursor);
    match gesture.map(|g| g.kind) {
        Some(Kind::Move) => cursor = Cursor::Move,
        Some(Kind::Turn) => cursor = Cursor::Grabbing,
        _ => {}
    }
    let mut marks = Marks::default();
    if let Some(hit) = hover
        && gesture.is_none()
        && selected.is_none_or(|sel| sel.path != hit.path)
    {
        marks.hover = m.scene.and_then(|scene| placement(&scene.items, &hit.path));
    }
    let mut label = "Canvas".to_string();
    if let Some(sel) = selected
        && let Some(scene) = m.scene
        && let Some(chain) = model::item_chain(scene, &sel.path)
        && let Some(item) = chain.last()
        && let Some(current) = Placement::chain(&chain)
    {
        label = format!("Selected: {}", model::item_label(m.setup, item));
        marks.locked = s.canvas.locked || chain.iter().any(|it| it.locked);
        let path = &sel.path;
        marks.crop = gesture.is_some_and(|g| matches!(g.kind, Kind::Crop(_)));
        if let Some((key, mask)) = editing(s) {
            label = format!("Editing mask: {}", model::item_label(m.setup, item));
            let at = |setup: &Setup, items: &[SceneItem]| {
                Some(mask_at(s, &m.target, setup, items, path, key)?.placement)
            };
            marks.mask = shown(s, m, sel, mask.placement, at);
        }
        marks.selected = shown(s, m, sel, current, |_, items| placement(items, path));
    }
    let mut layer = el()
        .key(SURFACE)
        .role("group")
        .label(label)
        .absolute(left, top)
        .size(width, height)
        .clip_soft(0.)
        .cursor(cursor)
        .focusable(true)
        .focus_ring(1., -1., kit::accent())
        .on_hover_change(|s: &mut App, inside, tx| {
            if inside || s.canvas.editor.hover.take().is_none() {
                tx.live_only();
            }
        })
        .on_pointer_move_local(move |s: &mut App, p, tx| {
            if s.canvas
                .editor
                .gesture
                .as_ref()
                .is_some_and(|g| g.current(s))
            {
                tx.live_only();
                return;
            }
            let found = hit(s, surface.canvas(p.x, p.y), surface);
            if s.canvas.editor.hover == found {
                tx.live_only();
            } else {
                s.canvas.editor.hover = found;
            }
        })
        .on_drag(move |s: &mut App, d, tx| drag(s, d, tx, surface))
        .on_secondary_press_local(move |s: &mut App, p, _| {
            let at = [x + left + p.x, y + top + p.y];
            s.canvas.menu = Some(
                if let Some(found) = hit(s, surface.canvas(p.x, p.y), surface) {
                    s.select(&found.path);
                    Menu::item(at)
                } else {
                    Menu::view(at)
                },
            );
        })
        .on_key(move |s: &mut App, ev, tx| match ev.key {
            Key::Escape if ev.mods.is_empty() && leave_mask(s) => true,
            Key::Escape if ev.mods.is_empty() && s.session.selection.is_some() => {
                s.select("");
                true
            }
            Key::ContextMenu => {
                let at = [x + w / 2., y + h / 2.];
                s.canvas.menu = Some(if s.session.selection.is_some() {
                    Menu::item(at)
                } else {
                    Menu::view(at)
                });
                true
            }
            _ => key_with_repeat(s, ev, tx.key_repeat()),
        });
    let step = gesture.and_then(|g| g.last.as_ref());
    if let Some(step) = step {
        marks.guides = step.guides;
    }
    // Clip the marks to the monitor, including the handle overhang. The
    // clip on a Rune element applies to its children, not its own ink.
    if !marks.is_empty() {
        // Drawn to the size it has now, so they keep to a picture that is
        // still on its way to another one.
        let fitted = picture == [w, h];
        let draw = move |size @ [now, _]: [f32; 2], _: f32| {
            let k = if fitted {
                (now - BLEED * 2.) / picture[0]
            } else {
                1.
            };
            let surface = Surface {
                zoom: zoom * k,
                size,
                ..surface
            };
            marks.draw(surface, picture.map(|side| side * k))
        };
        layer.push_child(
            el().key("marks")
                .transition(Transition::none())
                .absolute(0., 0.)
                .w_full()
                .h_full()
                .inert()
                .shape_with(draw),
        );
    }
    if let Some(step) = step {
        let [rx, ry] = surface.screen(step.at);
        let max_x = (width - 16. - step.readout.chars().count() as f32 * 7.).max(10.);
        layer.push_child(
            row()
                .absolute(
                    rx.clamp(10., max_x),
                    (ry - 24.).clamp(10., (height - 28.).max(10.)),
                )
                .h(19.)
                .items_center()
                .px(6.)
                .radius(4.)
                .fill(Color::BLACK.alpha(0.8))
                .inert()
                .child(kit::label(step.readout.clone()).font(TextStyle::new(11., 400.))),
        );
    }
    layer
}
