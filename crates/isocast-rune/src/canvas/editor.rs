//! A single capture surface, shared by every source and handle. Reordering
//! or removing a scene item during a drag must never retarget the edit.
use super::{
    Monitor, Slot,
    geometry::{DragStart, Frame, HANDLES, Kind, Placement, Point, Step},
    menus::Menu,
};
use crate::{App, kit, model, session::Selection};
use isocast_protocol::{CanvasId, Scene, SceneItem, Setup, SourceKind};
use rune::{
    Color, Cursor, Drag, El, Key, KeyEvent, LineCap, Mods, Phase, Shape, TextStyle, Transition, Tx,
    el, row,
};
use serde_json::{Value, json};

const BLEED: f32 = 6.;
const SURFACE: &str = "canvas:surface";

#[derive(Default)]
pub(super) struct State {
    hover: Option<Hit>,
    gesture: Option<Gesture>,
    released: Option<Released>,
}

struct Gesture {
    selection: Selection,
    canvas: CanvasId,
    studio: bool,
    key: String,
    zoom: f32,
    start: DragStart,
    last: Option<Step>,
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
    handle: Option<Point>,
    cursor: Cursor,
}

/// The hold on a resized shape ends without a new picture to say so.
pub(super) fn poll(s: &mut App) -> bool {
    let editor = &mut s.canvas.editor;
    let over = editor.released.as_ref().is_some_and(|r| s.now >= r.until);
    if over {
        editor.released = None;
    }
    over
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

fn placement(items: &[SceneItem], path: &str) -> Option<Placement> {
    let mut list = items;
    let mut chain = Vec::new();
    for id in model::path_keys(path) {
        let item = list.iter().find(|item| model::key(item) == id)?;
        chain.push(item);
        list = &item.children;
    }
    Placement::chain(&chain)
}

/// The picture can be several live edits behind the optimistic setup.
/// Look up the selected path in that picture's setup, not the latest one.
/// For an inherited layout, only the selected top-level subtree needs fitting.
fn shown(s: &App, m: &Monitor<'_>, selected: &Selection, current: Placement) -> Option<Placement> {
    let state = &s.canvas.editor;
    if state
        .gesture
        .as_ref()
        .is_some_and(|g| g.current(s) && g.start.kind != Kind::Move)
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
        return placement(&scene.items, &selected.path);
    }
    if let Some(layout) = scene.arrangement(m.canvas) {
        return placement(&layout.items, &selected.path);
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
    placement(&root, &selected.path)
}

fn hit(s: &App, point: Point, zoom: f32) -> Option<Hit> {
    let scene = edited(s)?;
    let selected = s
        .session
        .selection
        .as_ref()
        .filter(|sel| sel.scene == scene.id);
    if let Some(sel) = selected
        && let Some(chain) = model::item_chain(scene, &sel.path)
        && let Some(p) = Placement::chain(&chain)
    {
        let movable = !s.canvas.locked && !chain.iter().any(|it| it.locked);
        if movable && let Some((side, cursor)) = p.handle_at(point, zoom) {
            return Some(Hit {
                path: sel.path.clone(),
                handle: Some(side),
                cursor,
            });
        }
        // A child picked in Sources gets priority over the group containing it.
        if chain.len() > 1 && p.contains(point) {
            return Some(Hit {
                path: sel.path.clone(),
                handle: None,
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
            let movable = chosen && !s.canvas.locked && !item.locked;
            return Some(Hit {
                path: path.to_string(),
                handle: None,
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

fn begin(s: &mut App, point: Point, zoom: f32, mods: Mods) -> Option<Gesture> {
    let found = hit(s, point, zoom);
    s.canvas.editor.released = None;
    let Some(found) = found else {
        s.select("");
        return None;
    };
    s.select(&found.path);
    let selection = s.session.selection.clone()?;
    let setup = s.session.edited_setup()?;
    let scene = edited(s)?;
    let chain = model::item_chain(scene, &selection.path)?;
    let item = *chain.last()?;
    if s.canvas.locked || chain.iter().any(|it| it.locked) {
        return None;
    }
    let (kind, verb) = match found.handle {
        Some(side) if mods.alt && item.source.is_some() => (Kind::Crop(side), "crop"),
        Some(side) => (Kind::Size(side), "size"),
        None => (Kind::Move, "move"),
    };
    let natural = if matches!(kind, Kind::Crop(_)) {
        natural_size(s, setup, item)
    } else {
        None
    };
    let start = DragStart::new(setup, &scene.items, &chain, kind, natural)?;
    let canvas = s.session.edit_canvas();
    Some(Gesture {
        key: format!("{verb}:{canvas}:{}:{}", selection.scene, selection.path),
        canvas,
        selection,
        studio: s.session.studio,
        zoom,
        start,
        last: None,
    })
}

/// A list containing an anonymous box is replaced as a whole by the
/// protocol, rather than merged by id. Expand only those lists, from the
/// inside out, preserving the other items exactly as the editor saw them.
pub(super) fn item_patch(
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

    fn expand(items: &[Value], patch: &mut Value) -> Option<()> {
        let change = patch.get_mut(0)?;
        let id = key(change)?;
        let at = items.iter().position(|v| key(v) == Some(id))?;
        if let Some(children) = change.get_mut("children") {
            expand(items[at]["children"].as_array()?, children)?;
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
            expand(raw["items"].as_array()?, &mut patch["scenes"][0]["items"])?;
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
        s.canvas.editor.gesture = begin(s, surface.canvas(d.x, d.y), surface.zoom, d.press_mods());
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
            && let Some(change) = patch(s, g.start.restore())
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
        let step = g.start.step([d.dx / g.zoom, d.dy / g.zoom], mods, limit);
        if g.last
            .as_ref()
            .is_none_or(|last| last.fields != step.fields)
        {
            let Some(change) = patch(s, step.fields.clone()) else {
                return;
            };
            s.edit_live(change, g.key.clone());
        }
        g.last = Some(step);
    }
    if d.phase != Phase::Up {
        s.canvas.editor.gesture = Some(g);
    } else if g.last.is_some()
        && g.start.kind != Kind::Move
        && let Some(shape) = s
            .session
            .selected(|_, chain| Placement::chain(chain))
            .flatten()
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
    if s.canvas.menu.is_some() || !s.dialog.is_empty() || s.confirmation.is_some() {
        return false;
    }
    if !ev.mods.shift && !ev.mods.alt {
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
            s.take(None);
            true
        }
        _ => false,
    }
}

pub fn nudge(s: &mut App, dx: i32, dy: i32) -> bool {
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
            let line = if self.locked {
                kit::dim()
            } else {
                kit::accent()
            };
            shape = surface.outline(p, shape, 3., Color::BLACK.alpha(0.5));
            shape = surface.outline(p, shape, 1., line);
        }
        // Move the handles and the outline together. Only a resize or crop
        // follows the pointer ahead of the video's revision.
        if let Some(p) = self.selected.filter(|_| !self.locked) {
            let color = if self.crop {
                kit::accent()
            } else {
                Color::srgb(0xf5f5f5)
            };
            for side in HANDLES {
                let [hx, hy] = surface.screen(p.handle(side));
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
    if gesture.is_some_and(|g| g.start.kind == Kind::Move) {
        cursor = Cursor::Move;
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
        marks.selected = shown(s, m, sel, current);
        marks.crop = gesture.is_some_and(|g| matches!(g.start.kind, Kind::Crop(_)));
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
            let found = hit(s, surface.canvas(p.x, p.y), zoom);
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
                if let Some(found) = hit(s, surface.canvas(p.x, p.y), zoom) {
                    s.select(&found.path);
                    Menu::item(at)
                } else {
                    Menu::view(at)
                },
            );
        })
        .on_key(move |s: &mut App, ev, _| match ev.key {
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
            _ => super::key(s, ev),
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
        let draw = move |[now, _]: [f32; 2], _: f32| {
            let k = if fitted {
                (now - BLEED * 2.) / picture[0]
            } else {
                1.
            };
            let surface = Surface {
                zoom: zoom * k,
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
