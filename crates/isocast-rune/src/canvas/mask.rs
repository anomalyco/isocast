//! A shape mask's box on the canvas. Its numbers are fractions of the picture
//! its filter gets, so between them and the canvas are the filters after it,
//! the item's crop and fit, the zoom to the mouse and the item's transform.
use isocast_protocol::{CropPad, Filter, FilterKind, Fit, Rect, SceneItem, Setup, ShapeMask};
use rune::{Cursor, Mods};
use serde_json::{Value, json};

use super::geometry::{Frame, Kind, Lines, Placement, Point, Step, lines};

/// Left, top, right and bottom.
type Edges = [f32; 4];

/// Fields a drag changes.
const FIELDS: [&str; 5] = ["x", "y", "width", "height", "rotation"];

/// How close to a multiple of 45° a turn snaps to it, and Shift's steps.
const NEAR: f32 = 3.;
const TURN: f32 = 45.;
const SHIFT_TURN: f32 = 15.;

/// A picture on its way through filters: its size, and where a point of the
/// one a mask gets is on it, in fractions of each: a scale, then an offset.
#[derive(Clone, Copy)]
struct Stage {
    size: Point,
    scale: Point,
    offset: Point,
}

fn limited(size: Point) -> Point {
    size.map(|n| n.clamp(1., isocast_protocol::MAX_PICTURE_DIMENSION as f32))
}

/// What a crop or pad keeps, from its corner: the engine's `crop_pad`.
fn cut(c: &CropPad, [w, h]: Point) -> (Point, Point) {
    let (at, size) = match c.area {
        Some(a) => {
            let reach = |size: u32, from: i32, whole: f32| match size {
                0 => whole - from as f32,
                size => size as f32,
            };
            let size = [reach(a.width, a.x, w), reach(a.height, a.y, h)];
            ([a.x as f32, a.y as f32], size)
        }
        None => {
            let size = [w - (c.left + c.right) as f32, h - (c.top + c.bottom) as f32];
            ([c.left as f32, c.top as f32], size)
        }
    };
    (at, limited(size))
}

/// The size of the picture mask `key` gets of a source `size` big, and the
/// source's picture after every filter. None if a filter after the mask bends
/// or scrolls the picture, which no box follows.
fn through(filters: &[Filter], key: &str, size: Point) -> Option<(Point, Stage)> {
    let mut now = Stage {
        size,
        scale: [1.; 2],
        offset: [0.; 2],
    };
    let mut masked = None;
    for filter in filters.iter().filter(|f| f.enabled) {
        if filter.key() == key {
            masked = Some(now.size);
            now.scale = [1.; 2];
            now.offset = [0.; 2];
        }
        let before = now.size;
        match &filter.kind {
            FilterKind::CropPad(crop) => {
                let (at, size) = cut(crop, before);
                now.size = size;
                for i in 0..2 {
                    let grown = before[i] / size[i];
                    now.scale[i] *= grown;
                    now.offset[i] = now.offset[i] * grown - at[i] / size[i];
                }
            }
            FilterKind::Scaling(to) => {
                now.size = match (to.width, to.height, to.ratio()) {
                    (Some(w), Some(h), _) => limited([w as f32, h as f32]),
                    (.., Some(ratio)) => {
                        limited([(f64::from(before[1]) * ratio).round() as f32, before[1]])
                    }
                    _ => before,
                };
                let narrower = now.size[0] * before[1] < now.size[1] * before[0];
                if masked.is_some() && to.undistort && narrower {
                    return None;
                }
            }
            FilterKind::Scroll(_) if masked.is_some() => return None,
            FilterKind::Scroll(to) => {
                let [w, h] = before;
                now.size = limited([
                    to.width.map_or(w, |w| w as f32),
                    to.height.map_or(h, |h| h as f32),
                ]);
            }
            _ => {}
        }
    }
    Some((masked?, now))
}

/// Where a `picture` big picture goes in a `size` big item: left, top, width
/// and height, as the engine's `place` says.
fn place(item: &SceneItem, size: Point, picture: Point) -> [f32; 4] {
    let [across, down] = [size[0] / picture[0], size[1] / picture[1]];
    let scale = match item.fit {
        Fit::Legacy | Fit::Stretch => return [0., 0., size[0], size[1]],
        Fit::Contain => across.min(down),
        Fit::Cover => across.max(down),
        Fit::Width => across,
        Fit::Height => down,
        Fit::ScaleDown => across.min(down).min(1.),
        Fit::None => 1.,
    };
    let [w, h] = picture.map(|n| n * scale);
    let [ax, ay] = item.align.factors();
    [
        ((size[0] - w) * ax).round(),
        ((size[1] - h) * ay).round(),
        w,
        h,
    ]
}

/// The part of a `picture` big picture that shows in the item, and where:
/// left, top, width and height. Zoomed to the mouse, less of the picture
/// shows in the same place.
fn window(
    item: &SceneItem,
    size: Point,
    picture: Point,
    zoomed: Option<Edges>,
) -> Option<(Edges, [f32; 4])> {
    let c = item.crop;
    let (from, to) = ([c.left, c.top], [c.right, c.bottom]);
    let from: Point = std::array::from_fn(|i| from[i] as f32 / picture[i]);
    let to: Point = std::array::from_fn(|i| 1. - to[i] as f32 / picture[i]);
    if from[0] >= to[0] || from[1] >= to[1] {
        return None;
    }
    let left = std::array::from_fn(|i| (to[i] - from[i]) * picture[i]);
    let at = place(item, size, left);
    let axis = |i: usize| {
        let (start, end) = (at[i].max(0.), (at[i] + at[i + 2]).min(size[i]));
        let per = (to[i] - from[i]) / at[i + 2];
        let part = [start, end].map(|edge| from[i] + (edge - at[i]) * per);
        (end > start).then_some((part, start, end - start))
    };
    let ((x, left, width), (y, top, height)) = (axis(0)?, axis(1)?);
    let part = zoomed.unwrap_or([x[0], y[0], x[1], y[1]]);
    Some((part, [left, top, width, height]))
}

fn numbers(mask: &ShapeMask) -> [f32; 5] {
    [mask.x, mask.y, mask.width, mask.height, mask.rotation]
}

/// A mask being edited, where its picture is now.
#[derive(Clone, Copy)]
pub(super) struct Mask {
    /// From pixels of the picture its filter gets to the canvas.
    picture: Frame,
    size: Point,
    numbers: [f32; 5],
    /// Where the item shows its picture.
    window: Placement,
    pub placement: Placement,
}

impl Mask {
    /// Mask `key` of the source the item at the end of `chain` shows, which
    /// is `source` big. `zoomed` is what the item shows of its picture while
    /// that is zoomed to the mouse.
    pub fn of(
        setup: &Setup,
        chain: &[&SceneItem],
        key: &str,
        source: Point,
        zoomed: Option<Edges>,
    ) -> Option<Self> {
        let item = *chain.last()?;
        let filters = &setup.source(item.source.as_deref()?)?.filters;
        let filter = filters.iter().find(|f| f.enabled && f.key() == key)?;
        let FilterKind::ShapeMask(mask) = &filter.kind else {
            return None;
        };
        let (size, last) = through(filters, key, source)?;
        let mut rect = item.rect?;
        if item.fit == Fit::None && item.layout.is_none() {
            // The engine gives it its picture's own size, whatever the setup
            // says.
            let c = item.crop;
            let side = |n: f32, cut: u32| (n as u32).saturating_sub(cut).max(1);
            rect = Rect {
                width: side(last.size[0], c.left + c.right),
                height: side(last.size[1], c.top + c.bottom),
                ..rect
            };
        }
        let whole = Placement::with_rect(item, rect, Frame::parent(chain)?)?;
        let (part, at) = window(item, whole.size, last.size, zoomed)?;
        // From the picture's fractions to the item's pixels.
        let per: Point = std::array::from_fn(|i| at[i + 2] / (part[i + 2] - part[i]));
        let corner: Point = std::array::from_fn(|i| {
            at[i] + (last.offset[i] - part[i]) * per[i] - whole.size[i] / 2.
        });
        let scale: Point = std::array::from_fn(|i| last.scale[i] * per[i] / size[i]);
        let middle: Point = std::array::from_fn(|i| at[i] + (at[i + 2] - whole.size[i]) / 2.);
        let picture = Frame {
            origin: whole.frame.point(corner[0], corner[1]),
            x: whole.frame.vector(scale[0], 0.),
            y: whole.frame.vector(0., scale[1]),
        };
        let numbers = numbers(mask);
        Some(Self {
            picture,
            size,
            numbers,
            window: Placement {
                frame: Frame {
                    origin: whole.frame.point(middle[0], middle[1]),
                    ..whole.frame
                },
                size: [at[2], at[3]],
            },
            placement: placed(picture, size, numbers),
        })
    }

    /// The point of its picture under `point` of the canvas, in fractions.
    fn local(&self, point: Point) -> Point {
        let [x, y] = self.picture.local(point);
        [x / self.size[0], y / self.size[1]]
    }

    /// Its numbers once its box is moved or resized to `to`.
    fn fields(&self, to: Placement) -> [f64; 4] {
        let [x, y] = self.local(to.frame.origin);
        let [w, h] = [to.size[0] / self.size[0], to.size[1] / self.size[1]];
        [
            x.clamp(-10., 10.),
            y.clamp(-10., 10.),
            w.min(10.),
            h.min(10.),
        ]
        .map(tidy)
    }

    /// Moved by `delta` on the canvas.
    pub fn nudged(&self, [dx, dy]: Point) -> Value {
        let mut to = self.placement;
        to.frame.origin = [to.frame.origin[0] + dx, to.frame.origin[1] + dy];
        let [x, y, ..] = self.fields(to);
        json!({"x": x, "y": y})
    }
}

/// A hundred-thousandth of the picture is well under a pixel of it.
fn tidy(n: f32) -> f64 {
    (f64::from(n) * 100_000.).round() / 100_000.
}

fn placed(picture: Frame, size: Point, [x, y, w, h, rotation]: [f32; 5]) -> Placement {
    let (sin, cos) = rotation.to_radians().sin_cos();
    Placement {
        frame: Frame {
            origin: picture.point(x * size[0], y * size[1]),
            x: picture.vector(cos, sin),
            y: picture.vector(-sin, cos),
        },
        // One with no size still has handles to pull.
        size: [(w * size[0]).max(1.), (h * size[1]).max(1.)],
    }
}

/// A mask as it was when a drag began. Each step is made from this and from
/// where the picture is by then: zoomed to the mouse, it moves meanwhile.
pub(super) struct MaskStart {
    pub key: String,
    /// Where it was pressed, on the mask's picture.
    press: Point,
    numbers: [f32; 5],
    /// The fields as the setup had them, to put back.
    before: [Value; 5],
    lines: Lines,
}

impl MaskStart {
    /// `raw` is the filter in the setup's JSON.
    pub fn new(
        setup: &Setup,
        items: &[SceneItem],
        mask: &Mask,
        key: &str,
        raw: &Value,
        press: Point,
    ) -> Self {
        let mut lines = lines(setup, items, None);
        for (axis, values) in lines.iter_mut().enumerate() {
            values.extend(mask.window.lines(axis));
        }
        let usual = numbers(&ShapeMask::default());
        Self {
            key: key.to_owned(),
            press: mask.local(press),
            numbers: mask.numbers,
            before: std::array::from_fn(|i| match &raw[FIELDS[i]] {
                Value::Null => json!(tidy(usual[i])),
                value => value.clone(),
            }),
            lines,
        }
    }

    /// Every field a drag of `kind` can have changed.
    pub fn restore(&self, kind: Kind) -> Value {
        let changed = match kind {
            Kind::Move => 0..2,
            Kind::Turn => 4..5,
            _ => 0..4,
        };
        let fields = changed.map(|i| (FIELDS[i].to_owned(), self.before[i].clone()));
        Value::Object(fields.collect())
    }

    /// The pointer is at `point` of the canvas; `now` is the mask there.
    pub fn step(&self, now: &Mask, kind: Kind, point: Point, mods: Mods, limit: f32) -> Step {
        let start = placed(now.picture, now.size, self.numbers);
        let press = [self.press[0] * now.size[0], self.press[1] * now.size[1]];
        if kind == Kind::Turn {
            let [cx, cy] = [self.numbers[0], self.numbers[1]];
            let middle = [cx * now.size[0], cy * now.size[1]];
            let angle = |[x, y]: Point| (y - middle[1]).atan2(x - middle[0]).to_degrees();
            let turned = angle(now.picture.local(point)) - angle(press);
            let mut rotation = self.numbers[4] + turned;
            let nearest = (rotation / TURN).round() * TURN;
            if mods.shift {
                rotation = (rotation / SHIFT_TURN).round() * SHIFT_TURN;
            } else if limit > 0. && (rotation - nearest).abs() <= NEAR {
                rotation = nearest;
            }
            // From −180 to 180, a tenth of a degree at a time.
            let rotation = 180. - (180. - f64::from(rotation)).rem_euclid(360.);
            let rotation = (rotation * 10.).round() / 10.;
            let [x, y, w, h, _] = self.numbers;
            let to = placed(now.picture, now.size, [x, y, w, h, rotation as f32]);
            return Step {
                fields: json!({"rotation": rotation}),
                guides: [None; 2],
                readout: format!("{rotation}°"),
                at: to.handle([-1., -1.]),
            };
        }
        let from = now.picture.point(press[0], press[1]);
        let delta = [point[0] - from[0], point[1] - from[1]];
        if let Kind::Size(side) = kind {
            let corner = side[0] != 0. && side[1] != 0.;
            let keep = corner != mods.shift;
            let (size, guides) = start.resized(delta, side, keep, &self.lines, limit);
            let to = start.grown(side, size);
            let [x, y, w, h] = now.fields(to);
            return Step {
                fields: json!({"x": x, "y": y, "width": w, "height": h}),
                guides,
                readout: format!("{:.1}% × {:.1}%", w * 100., h * 100.),
                at: to.handle([-1., -1.]),
            };
        }
        let (delta, guides) = start.moved(delta, mods.shift, &self.lines, limit);
        let mut to = start;
        to.frame.origin = [
            start.frame.origin[0] + delta[0],
            start.frame.origin[1] + delta[1],
        ];
        let [x, y, ..] = now.fields(to);
        Step {
            fields: json!({"x": x, "y": y}),
            guides,
            readout: format!("{:.1}%, {:.1}%", x * 100., y * 100.),
            at: [to.lines(0)[0], to.lines(1)[0]],
        }
    }
}

/// What a press at `point` does to a mask at `p` whose turning handle is at
/// `knob`.
pub(super) fn grab(p: Placement, knob: Point, point: Point, zoom: f32) -> Option<(Kind, Cursor)> {
    let near = |i: usize| (knob[i] - point[i]).abs() * zoom <= 6.;
    if near(0) && near(1) {
        return Some((Kind::Turn, Cursor::Grab));
    }
    if let Some((side, cursor)) = p.handle_at(point, zoom) {
        return Some((Kind::Size(side), cursor));
    }
    p.contains(point).then_some((Kind::Move, Cursor::Move))
}

#[cfg(test)]
mod tests {
    use super::super::geometry::HANDLES;
    use super::*;
    use crate::model;

    const SOURCE: Point = [1600., 900.];

    /// A 1920×1080 canvas with `item` showing "cam" through `filters`.
    fn setup(item: Value, filters: Value) -> Value {
        json!({
            "version": 1, "name": "t",
            "canvas": {"width": 1920, "height": 1080, "fps": 30},
            "sources": [{"id": "cam", "kind": "test_pattern", "filters": filters}],
            "scenes": [{"id": "main", "items": [item]}],
            "recording": {"folder": "/nonexistent", "program": {"encoder": {"codec": "hevc"}}}
        })
    }

    fn round(numbers: Value) -> Value {
        let mut mask = json!({"id": "round", "kind": "shape_mask"});
        mask.as_object_mut()
            .unwrap()
            .extend(numbers.as_object().unwrap().clone());
        mask
    }

    fn typed(setup: &Value) -> Setup {
        serde_json::from_value(setup.clone()).unwrap()
    }

    fn mask(setup: &Value, path: &str, zoomed: Option<Edges>) -> Option<Mask> {
        let setup = typed(setup);
        let chain = model::item_chain(&setup.scenes[0], path)?;
        Mask::of(&setup, &chain, "round", SOURCE, zoomed)
    }

    #[track_caller]
    fn near(a: Point, b: Point) {
        let off = (a[0] - b[0]).abs().max((a[1] - b[1]).abs());
        assert!(off < 0.1, "{a:?} is not {b:?}");
    }

    #[test]
    fn a_mask_is_where_the_picture_shows_it() {
        let rect = json!({"x": 100, "y": 50, "width": 800, "height": 450});
        let half = round(json!({"width": 0.5, "height": 0.5}));
        let cam = |more: Value| {
            let mut item = json!({"source": "cam", "rect": rect});
            item.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            item
        };
        let turned = |transform: Value| json!({"style": {"transform": transform}});
        // Its middle, and its corner before anything turns or flips it.
        let cases = [
            (
                cam(json!({})),
                json!([half]),
                None,
                [500., 275.],
                [300., 162.5],
            ),
            // 400 of the 1600 pixels across are cut away, so 1200 fill 800.
            (
                cam(json!({"crop": {"left": 400}})),
                json!([half]),
                None,
                [366.67, 275.],
                [100., 162.5],
            ),
            // The same seen in a mirror.
            (
                cam(json!({
                    "crop": {"left": 400}, "style": {"transform": {"flip_horizontal": true}}
                })),
                json!([half]),
                None,
                [633.33, 275.],
                [900., 162.5],
            ),
            // Fitted in a square there are bars above and below.
            (
                json!({
                    "source": "cam", "fit": "contain",
                    "rect": {"x": 0, "y": 0, "width": 800, "height": 800}
                }),
                json!([half]),
                None,
                [400., 400.],
                [200., 287.5],
            ),
            // Filling it, the sides are cut off.
            (
                json!({
                    "source": "cam", "fit": "cover",
                    "rect": {"x": 0, "y": 0, "width": 900, "height": 900}
                }),
                json!([half]),
                None,
                [450., 450.],
                [50., 225.],
            ),
            // The left of a picture turned clockwise is its top.
            (
                cam(turned(json!({"rotate": 90}))),
                json!([round(json!({"x": 0.25, "width": 0.5, "height": 0.5}))]),
                None,
                [500., 75.],
                [612.5, -125.],
            ),
            // Unfitted it has the picture's size, whatever its rect says.
            (
                cam(json!({"fit": "none", "style": {"transform": {"scale": 0.5}}})),
                json!([half]),
                None,
                [900., 500.],
                [700., 387.5],
            ),
            // A filter after it cuts the masked picture, one before it makes
            // the picture it masks.
            (
                cam(json!({})),
                json!([half, {"kind": "crop_pad", "left": 400}]),
                None,
                [366.67, 275.],
                [100., 162.5],
            ),
            (
                cam(json!({})),
                json!([{"kind": "crop_pad", "left": 400}, half]),
                None,
                [500., 275.],
                [300., 162.5],
            ),
            (
                cam(json!({})),
                json!([half, {"kind": "scaling", "width": 640, "height": 640}]),
                None,
                [500., 275.],
                [300., 162.5],
            ),
            // Zoomed to the mouse it grows with the picture.
            (
                cam(json!({})),
                json!([half]),
                Some([0.25, 0.25, 0.75, 0.75]),
                [500., 275.],
                [100., 50.],
            ),
            (
                cam(json!({})),
                json!([half]),
                Some([0.5, 0.5, 1., 1.]),
                [100., 50.],
                [-300., -175.],
            ),
        ];
        for (i, (item, filters, zoomed, middle, corner)) in cases.into_iter().enumerate() {
            let p = mask(&setup(item, filters), "cam", zoomed)
                .unwrap()
                .placement;
            println!("case {i}");
            near(p.handle([0., 0.]), middle);
            near(p.handle([-1., -1.]), corner);
        }

        // In a group, twice as large.
        let item = json!({
            "id": "group", "rect": {"x": 200, "y": 100, "width": 400, "height": 400},
            "style": {"transform": {"scale": 2}},
            "children": [{
                "source": "cam", "rect": {"x": 10, "y": 20, "width": 100, "height": 50}
            }]
        });
        let p = mask(&setup(item, json!([half])), "group/cam", None);
        let p = p.unwrap().placement;
        near(p.handle([0., 0.]), [120., -10.]);
        near(p.handle([-1., -1.]), [70., -35.]);
    }

    #[test]
    fn a_mask_no_box_can_show_has_no_handles() {
        let item = json!({"source": "cam", "rect": {"x": 0, "y": 0, "width": 800, "height": 450}});
        let has = |filters: Value| mask(&setup(item.clone(), filters), "cam", None).is_some();
        let shape = round(json!({}));
        let mut off = shape.clone();
        off["enabled"] = json!(false);
        assert!(!has(json!([off])));
        assert!(!has(json!([{"id": "round", "kind": "gradient_mask"}])));
        // It moves, or bends, what the mask left. Before the mask neither
        // matters.
        let scroll = json!({"kind": "scroll", "horizontal_speed": 100});
        let bend = json!({"kind": "scaling", "aspect": "4:3", "undistort": true});
        for filter in [scroll, bend] {
            assert!(!has(json!([shape, filter])));
            assert!(has(json!([filter, shape])));
        }
    }

    /// The setup once `fields` were changed.
    fn changed(setup: &Value, fields: &Value) -> Value {
        let mut setup = setup.clone();
        let filter = setup["sources"][0]["filters"][0].as_object_mut().unwrap();
        filter.extend(fields.as_object().unwrap().clone());
        setup
    }

    fn start(setup: &Value, press: Point) -> MaskStart {
        let mask = mask(setup, "cam", None).unwrap();
        let raw = &setup["sources"][0]["filters"][0];
        let typed = typed(setup);
        MaskStart::new(&typed, &typed.scenes[0].items, &mask, "round", raw, press)
    }

    const SHIFT: Mods = Mods {
        shift: true,
        ..Mods::NONE
    };

    /// Turned, mirrored, stretched out of shape and cropped, with a turned
    /// mask of each shape.
    fn awkward() -> impl Iterator<Item = Value> {
        let shapes = ["rectangle", "circle", "ellipse", "polygon", "star", "heart"];
        shapes.into_iter().map(|shape| {
            let item = json!({
                "source": "cam", "crop": {"left": 100, "bottom": 60},
                "rect": {"x": 300, "y": 200, "width": 900, "height": 300},
                "style": {"transform": {"rotate": 30, "flip_horizontal": true, "scale": 1.2}}
            });
            let mask = json!({
                "shape": shape, "x": 0.4, "y": 0.6, "width": 0.3, "height": 0.5, "rotation": 20
            });
            setup(item, json!([round(mask)]))
        })
    }

    #[test]
    fn a_handle_follows_the_pointer_and_the_far_side_stays() {
        for before in awkward() {
            let old = mask(&before, "cam", None).unwrap();
            let p = old.placement;
            for side in HANDLES {
                let press = p.handle(side);
                let to = [press[0] + 23., press[1] - 17.];
                // Shift lets a corner go where it likes; a side does anyway.
                let corner = side[0] != 0. && side[1] != 0.;
                let mods = if corner { SHIFT } else { Mods::NONE };
                let step = start(&before, press).step(&old, Kind::Size(side), to, mods, 0.);
                let after = changed(&before, &step.fields);
                let new = mask(&after, "cam", None).unwrap().placement;
                near(
                    new.handle([-side[0], -side[1]]),
                    p.handle([-side[0], -side[1]]),
                );
                if corner {
                    near(new.handle(side), to);
                }
            }
            // Pulled by a corner it keeps its proportions.
            let press = p.handle([1., 1.]);
            let to = [press[0] + 40., press[1] + 10.];
            let step = start(&before, press);
            let step = step.step(&old, Kind::Size([1., 1.]), to, Mods::NONE, 0.);
            let ratio = |v: &Value| v["width"].as_f64().unwrap() / v["height"].as_f64().unwrap();
            assert!((ratio(&step.fields) - 0.6).abs() < 0.001, "{}", step.fields);
        }
    }

    #[test]
    fn a_mask_moves_with_the_pointer_and_snaps_as_items_do() {
        for before in awkward() {
            let old = mask(&before, "cam", None).unwrap();
            let middle = old.placement.handle([0., 0.]);
            let to = [middle[0] + 31., middle[1] + 12.];
            let step = start(&before, middle).step(&old, Kind::Move, to, Mods::NONE, 0.);
            let new = mask(&changed(&before, &step.fields), "cam", None).unwrap();
            near(new.placement.handle([0., 0.]), to);
            // Shift keeps it on one axis.
            let step = start(&before, middle).step(&old, Kind::Move, to, SHIFT, 0.);
            let new = mask(&changed(&before, &step.fields), "cam", None).unwrap();
            near(new.placement.handle([0., 0.]), [to[0], middle[1]]);
        }

        // To the middle of the picture it is on, not only the canvas's.
        let item =
            json!({"source": "cam", "rect": {"x": 100, "y": 50, "width": 800, "height": 450}});
        let mask_at = round(json!({"x": 0.4, "y": 0.3, "width": 0.2, "height": 0.2}));
        let before = setup(item, json!([mask_at]));
        let old = mask(&before, "cam", None).unwrap();
        let middle = old.placement.handle([0., 0.]);
        let to = [middle[0] + 76., middle[1] + 93.];
        let step = start(&before, middle).step(&old, Kind::Move, to, Mods::NONE, 8.);
        assert_eq!(step.fields, json!({"x": 0.5, "y": 0.5}));
        assert_eq!(step.guides, [Some(500.), Some(275.)]);
        assert_eq!(step.readout, "50.0%, 50.0%");
        // And a side to the edge of it.
        let press = old.placement.handle([-1., 0.]);
        let step = start(&before, press);
        let step = step.step(
            &old,
            Kind::Size([-1., 0.]),
            [105., press[1]],
            Mods::NONE,
            8.,
        );
        assert_eq!(step.guides, [Some(100.), None]);
        let expected = json!({"x": 0.25, "y": 0.3, "width": 0.5, "height": 0.2});
        assert_eq!(step.fields, expected);
    }

    #[test]
    fn a_mask_turns_to_the_pointer() {
        for before in awkward() {
            let old = mask(&before, "cam", None).unwrap();
            let press = old.placement.handle([0., -1.5]);
            let to = [press[0] + 90., press[1] + 40.];
            let step = start(&before, press).step(&old, Kind::Turn, to, Mods::NONE, 0.);
            let new = mask(&changed(&before, &step.fields), "cam", None).unwrap();
            // The pointer is straight above it, in the mask's own terms.
            let [x, y] = new.placement.frame.local(to);
            assert!((x / y).abs() < 0.002 && y < 0., "{x}, {y}");
            // Shift turns it in steps, and near one it finds the quarters.
            let step = start(&before, press).step(&old, Kind::Turn, to, SHIFT, 0.);
            assert_eq!(step.fields["rotation"].as_f64().unwrap() % 15., 0.);
        }
        let item = json!({"source": "cam", "rect": {"x": 0, "y": 0, "width": 1600, "height": 900}});
        let before = setup(item, json!([round(json!({"rotation": 170}))]));
        let old = mask(&before, "cam", None).unwrap();
        let [cx, cy] = old.placement.handle([0., 0.]);
        let at = |degrees: f32| {
            let (sin, cos) = degrees.to_radians().sin_cos();
            [cx + 300. * sin, cy - 300. * cos]
        };
        let turn = |to: f32, limit: f32| {
            let start = start(&before, at(170.));
            let step = start.step(&old, Kind::Turn, at(to), Mods::NONE, limit);
            step.fields["rotation"].as_f64().unwrap()
        };
        assert_eq!(turn(178., 8.), 180.);
        assert_eq!(turn(178., 0.), 178.);
        // Past half way round it is less than nothing.
        assert_eq!(turn(200., 8.), -160.);
        assert_eq!(turn(43., 8.), 45.);
    }

    #[test]
    fn a_zoom_that_moves_during_a_drag_takes_the_mask_along() {
        let item = json!({"source": "cam", "rect": {"x": 0, "y": 0, "width": 1600, "height": 900}});
        let before = setup(item, json!([round(json!({"width": 0.2, "height": 0.2}))]));
        let begin = start(&before, [800., 450.]);
        for shows in [[0., 0., 0.5, 0.5], [0.3, 0.2, 0.7, 0.6]] {
            let now = mask(&before, "cam", Some(shows)).unwrap();
            let to = [1000., 300.];
            let step = begin.step(&now, Kind::Move, to, Mods::NONE, 0.);
            let new = mask(&changed(&before, &step.fields), "cam", Some(shows)).unwrap();
            near(new.placement.handle([0., 0.]), to);
        }
    }

    #[test]
    fn a_cancelled_drag_puts_back_what_the_setup_said() {
        let item = json!({"source": "cam", "rect": {"x": 0, "y": 0, "width": 1600, "height": 900}});
        let before = setup(
            item,
            json!([round(json!({"x": 0.123456789, "rotation": 7}))]),
        );
        let start = start(&before, [800., 450.]);
        let moved = json!({"x": 0.123456789, "y": 0.5});
        assert_eq!(start.restore(Kind::Move), moved);
        let sized = json!({"x": 0.123456789, "y": 0.5, "width": 0.8, "height": 0.8});
        assert_eq!(start.restore(Kind::Size([1., 0.])), sized);
        assert_eq!(start.restore(Kind::Turn), json!({"rotation": 7}));
    }
}
