//! Canvas pixels, independent of the viewer's zoom. A child's coordinate
//! system starts at the top left of its parent, *after* its transform.
use isocast_protocol::{Crop, Fit, Rect, SceneItem, Setup};
use rune::{Cursor, Mods};
use serde_json::{Value, json};

pub(super) type Point = [f32; 2];
pub(super) const HANDLES: [Point; 8] = [
    [-1., -1.],
    [0., -1.],
    [1., -1.],
    [1., 0.],
    [1., 1.],
    [0., 1.],
    [-1., 1.],
    [-1., 0.],
];

/// The basis vectors include uniform scale and mirroring. Keeping the
/// signs matters for cropping the correct edge of a flipped source.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct Frame {
    pub origin: Point,
    pub x: Point,
    pub y: Point,
}

impl Frame {
    pub const ROOT: Self = Self {
        origin: [0., 0.],
        x: [1., 0.],
        y: [0., 1.],
    };

    pub fn vector(self, x: f32, y: f32) -> Point {
        [x * self.x[0] + y * self.y[0], x * self.x[1] + y * self.y[1]]
    }

    pub fn point(self, x: f32, y: f32) -> Point {
        let [dx, dy] = self.vector(x, y);
        [self.origin[0] + dx, self.origin[1] + dy]
    }

    /// A turned mask on a stretched picture leans, so the axes needn't be
    /// at right angles.
    fn inverse_vector(self, [dx, dy]: Point) -> Point {
        let Self { x, y, .. } = self;
        let area = x[0] * y[1] - x[1] * y[0];
        [
            (dx * y[1] - dy * y[0]) / area,
            (dy * x[0] - dx * x[1]) / area,
        ]
    }

    pub fn local(self, [x, y]: Point) -> Point {
        self.inverse_vector([x - self.origin[0], y - self.origin[1]])
    }

    pub fn parent(chain: &[&SceneItem]) -> Option<Self> {
        let (_, parents) = chain.split_last()?;
        let mut parent = Self::ROOT;
        for item in parents {
            let p = Placement::of(item, parent)?;
            parent = Self {
                origin: p.handle([-1., -1.]),
                ..p.frame
            };
        }
        Some(parent)
    }
}

/// Centred coordinates of a source, in the source rect's pixels.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct Placement {
    pub frame: Frame,
    pub size: Point,
}

impl Placement {
    pub fn of(item: &SceneItem, parent: Frame) -> Option<Self> {
        // A CSS-layout item has no editable rect.
        Self::with_rect(item, item.rect?, parent)
    }

    pub fn with_rect(item: &SceneItem, rect: Rect, parent: Frame) -> Option<Self> {
        let t = &item.style.transform;
        let (w, h) = (rect.width as f32, rect.height as f32);
        let (sin, cos) = t.rotate.to_radians().sin_cos();
        let sx = if t.flip_horizontal { -t.scale } else { t.scale };
        let sy = if t.flip_vertical { -t.scale } else { t.scale };
        let frame = Frame {
            origin: parent.point(
                rect.x as f32 + w / 2. + t.translate[0],
                rect.y as f32 + h / 2. + t.translate[1],
            ),
            x: parent.vector(sx * cos, sx * sin),
            y: parent.vector(-sy * sin, sy * cos),
        };
        (w > 0. && h > 0. && t.scale > 0.).then_some(Self {
            frame,
            size: [w, h],
        })
    }

    pub fn chain(chain: &[&SceneItem]) -> Option<Self> {
        Self::of(chain.last()?, Frame::parent(chain)?)
    }

    pub fn handle(self, [ax, ay]: Point) -> Point {
        self.frame
            .point(ax * self.size[0] / 2., ay * self.size[1] / 2.)
    }

    pub fn contains(self, point: Point) -> bool {
        let [x, y] = self.frame.local(point);
        x.abs() <= self.size[0] / 2. && y.abs() <= self.size[1] / 2.
    }

    pub fn handle_at(self, [x, y]: Point, zoom: f32) -> Option<(Point, Cursor)> {
        HANDLES
            .into_iter()
            .filter_map(|side| {
                let [hx, hy] = self.handle(side);
                let distance = ((hx - x).abs().max((hy - y).abs())) * zoom;
                (distance <= 6.).then_some((side, distance))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(side, _)| {
                let [dx, dy] = self.frame.vector(side[0], side[1]);
                let eighth = (dy.atan2(dx).to_degrees() / 45.).round() as i32;
                let cursor = match eighth.rem_euclid(4) {
                    0 => Cursor::ResizeEw,
                    1 => Cursor::ResizeNwse,
                    2 => Cursor::ResizeNs,
                    _ => Cursor::ResizeNesw,
                };
                (side, cursor)
            })
    }

    /// Projected edges and centre of the turned rectangle on one axis.
    pub fn lines(self, axis: usize) -> [f32; 3] {
        let c = self.frame.origin[axis];
        let half = (self.size[0] * self.frame.x[axis].abs()
            + self.size[1] * self.frame.y[axis].abs())
            / 2.;
        [c - half, c, c + half]
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Move,
    Size(Point),
    Crop(Point),
    Turn,
}

/// The lines a drag snaps to, across and down the canvas.
pub(super) type Lines = [Vec<f32>; 2];

/// The canvas's edges and middle, and those of the items shown on it.
pub(super) fn lines(setup: &Setup, items: &[SceneItem], except: Option<&SceneItem>) -> Lines {
    let mut lines =
        [setup.canvas.width, setup.canvas.height].map(|n| vec![0., n as f32 / 2., n as f32]);
    for other in items {
        if other.visible
            && !except.is_some_and(|item| std::ptr::eq(item, other))
            && let Some(p) = Placement::of(other, Frame::ROOT)
        {
            for (axis, values) in lines.iter_mut().enumerate() {
                values.extend(p.lines(axis));
            }
        }
    }
    lines
}

/// The closest edge or centre within the screen-space snap distance.
fn snap(lines: &[f32], positions: &[f32], limit: f32) -> Option<(f32, f32)> {
    if limit <= 0. {
        return None;
    }
    let mut best: Option<(f32, f32)> = None;
    for &p in positions {
        for &line in lines {
            let d = line - p;
            if d.abs() <= limit && best.is_none_or(|(prev, _)| d.abs() < prev.abs()) {
                best = Some((d, line));
            }
        }
    }
    best
}

impl Placement {
    /// How far a drag of `delta` moves it, and the lines it snapped to.
    pub fn moved(
        self,
        mut delta: Point,
        shift: bool,
        lines: &Lines,
        limit: f32,
    ) -> (Point, [Option<f32>; 2]) {
        let mut guides = [None; 2];
        let fixed = usize::from(delta[0].abs() > delta[1].abs());
        for axis in 0..2 {
            if shift && axis == fixed {
                delta[axis] = 0.;
                continue;
            }
            let positions = self.lines(axis).map(|v| v + delta[axis]);
            if let Some((offset, line)) = snap(&lines[axis], &positions, limit) {
                delta[axis] += offset;
                guides[axis] = Some(line);
            }
        }
        (delta, guides)
    }

    /// Its size once the handle on `side` was dragged by `delta`, keeping
    /// its proportions if `keep`, and the lines it snapped to.
    pub fn resized(
        self,
        delta: Point,
        side: Point,
        keep: bool,
        lines: &Lines,
        limit: f32,
    ) -> (Point, [Option<f32>; 2]) {
        let p = self;
        let d = p.frame.inverse_vector(delta);
        let mut size = [
            (p.size[0] + d[0] * side[0]).max(1.),
            (p.size[1] + d[1] * side[1]).max(1.),
        ];
        if keep {
            let ratio = if side[0] != 0. && side[1] != 0. {
                (size[0] / p.size[0]).max(size[1] / p.size[1])
            } else if side[0] != 0. {
                size[0] / p.size[0]
            } else {
                size[1] / p.size[1]
            };
            size = p.size.map(|v| v * ratio);
        }

        // Only axis-parallel edges can coincide with a guide. One snapped
        // edge controls both dimensions when the aspect ratio is fixed.
        let mut guides = [None; 2];
        let axes = [(p.frame.x, p.frame.y), (p.frame.y, p.frame.x)];
        for (i, (basis, edge)) in axes.into_iter().enumerate() {
            let axis = usize::from(basis[1].abs() > basis[0].abs());
            let direction = side[i] * basis[axis];
            if direction == 0. || edge[axis].abs() > edge[1 - axis].abs() * 0.00001 {
                continue;
            }
            let edge = p.frame.origin[axis] + direction * (size[i] - p.size[i] / 2.);
            if let Some((offset, line)) = snap(&lines[axis], &[edge], limit) {
                let next = size[i] + offset / direction;
                if next < 1. {
                    continue;
                }
                guides[axis] = Some(line);
                size[i] = next;
                if keep {
                    size[1 - i] = next * p.size[1 - i] / p.size[i];
                    break;
                }
            }
        }
        (size, guides)
    }

    /// Resized to `size` by the handle on `side`, the far one staying put.
    pub fn grown(self, side: Point, size: Point) -> Self {
        let [x, y] = [0, 1].map(|i| side[i] * (size[i] - self.size[i]) / 2.);
        let origin = self.frame.point(x, y);
        let frame = Frame {
            origin,
            ..self.frame
        };
        Self { frame, size }
    }
}

pub(super) struct Step {
    pub fields: Value,
    pub guides: [Option<f32>; 2],
    pub readout: String,
    pub at: Point,
}

/// Immutable press geometry: edits are absolute, never deltas from a
/// previous step, so coalescing and late daemon replies cannot add drift.
pub(super) struct DragStart {
    pub kind: Kind,
    parent: Frame,
    original: Placement,
    rect: Rect,
    scale: f32,
    scales: bool,
    crop: Crop,
    natural: Point,
    targets: Lines,
}

impl DragStart {
    pub fn new(
        setup: &Setup,
        items: &[SceneItem],
        chain: &[&SceneItem],
        kind: Kind,
        natural: Option<Point>,
    ) -> Option<Self> {
        let item = *chain.last()?;
        let parent = Frame::parent(chain)?;
        let rect = item.rect?;
        let crop = item.crop;
        Some(Self {
            kind,
            parent,
            original: Placement::of(item, parent)?,
            rect,
            scale: item.style.transform.scale,
            scales: item.fit == Fit::None && item.layout.is_none(),
            crop,
            natural: natural.unwrap_or([
                rect.width as f32 + crop.left as f32 + crop.right as f32,
                rect.height as f32 + crop.top as f32 + crop.bottom as f32,
            ]),
            targets: lines(setup, items, Some(item)),
        })
    }

    pub fn restore(&self) -> Value {
        let mut fields = json!({"rect": self.rect});
        if matches!(self.kind, Kind::Crop(_)) {
            // Explicit zeros also undo an already-sent crop when the client
            // folds this restoration into a pending live patch.
            fields["crop"] = json!(self.crop);
        } else if self.scales && matches!(self.kind, Kind::Size(_)) {
            fields["style"] = json!({"transform": {"scale": self.scale}});
        }
        fields
    }

    pub fn step(&self, delta: Point, mods: Mods, limit: f32) -> Step {
        match self.kind {
            Kind::Move => self.moving(delta, mods.shift, limit),
            Kind::Size(side) => self.resizing(delta, side, mods.shift, limit),
            Kind::Crop(side) => self.cropping(delta, side),
            // Only a mask has a handle to turn it.
            Kind::Turn => self.moving([0.; 2], false, 0.),
        }
    }

    fn moving(&self, delta: Point, shift: bool, limit: f32) -> Step {
        let (delta, guides) = self.original.moved(delta, shift, &self.targets, limit);
        let [dx, dy] = self.parent.inverse_vector(delta);
        let x = (self.rect.x as f32 + dx).round() as i32;
        let y = (self.rect.y as f32 + dy).round() as i32;
        Step {
            fields: json!({"rect": {"x": x, "y": y}}),
            guides,
            readout: format!("{x}, {y}"),
            at: [
                self.original.lines(0)[0] + delta[0],
                self.original.lines(1)[0] + delta[1],
            ],
        }
    }

    fn resizing(&self, delta: Point, side: Point, shift: bool, limit: f32) -> Step {
        let p = self.original;
        let corner = side[0] != 0. && side[1] != 0.;
        let keep = self.scales || corner != shift;
        let (mut size, guides) = p.resized(delta, side, keep, &self.targets, limit);

        let (rect, mut fields, readout) = if self.scales {
            // Fit::None keeps the source's native rect and changes only
            // its uniform scale and the position of its centre.
            let scale = ((size[0] / p.size[0] * self.scale * 10000.).round() / 10000.).max(0.0001);
            size = p.size.map(|v| v * scale / self.scale);
            (
                self.resized_rect(side, size, p.size),
                json!({"style": {"transform": {"scale": scale}}}),
                format!(
                    "{:.0} × {:.0} ({:.0}%)",
                    size[0] * self.scale,
                    size[1] * self.scale,
                    scale * 100.
                ),
            )
        } else {
            size = size.map(|v| v.round().max(1.));
            (
                self.resized_rect(side, size, size),
                json!({}),
                format!("{} × {}", size[0], size[1]),
            )
        };
        fields["rect"] = json!(rect);
        Step {
            fields,
            guides,
            readout,
            at: self.corner(side, size),
        }
    }

    fn cropping(&self, delta: Point, side: Point) -> Step {
        let p = self.original;
        let d = p.frame.inverse_vector(delta);
        let c = self.crop;
        let mut edges = [c.left, c.top, c.right, c.bottom];
        let mut size = p.size;
        for axis in 0..2 {
            if side[axis] == 0. {
                continue;
            }
            let i = if side[axis] > 0. { axis + 2 } else { axis };
            let visible =
                (self.natural[axis] - edges[axis] as f32 - edges[axis + 2] as f32).max(1.);
            let per = visible / size[axis];
            let change = (-side[axis] * d[axis] * per)
                .round()
                .clamp(-(edges[i] as f32), visible - 1.);
            edges[i] = (edges[i] as f32 + change) as u32;
            size[axis] = (size[axis] - change / per).round().max(1.);
        }
        let [left, top, right, bottom] = edges;
        let crop = Crop {
            left,
            top,
            right,
            bottom,
        };
        let rect = self.resized_rect(side, size, size);
        Step {
            fields: json!({"rect": rect, "crop": crop}),
            guides: [None; 2],
            readout: format!("Crop {left} {top} {right} {bottom}"),
            at: self.corner(side, size),
        }
    }

    /// Move the centre by half the dragged edge's displacement, in the
    /// parent's axes, so the opposite edge stays fixed at any rotation.
    fn resized_rect(&self, side: Point, size: Point, rect_size: Point) -> Rect {
        let p = self.original;
        let shift = p.frame.vector(
            side[0] * (size[0] - p.size[0]) / 2.,
            side[1] * (size[1] - p.size[1]) / 2.,
        );
        let [dx, dy] = self.parent.inverse_vector(shift);
        Rect {
            x: (self.rect.x as f32 + dx + (p.size[0] - rect_size[0]) / 2.).round() as i32,
            y: (self.rect.y as f32 + dy + (p.size[1] - rect_size[1]) / 2.).round() as i32,
            width: rect_size[0] as u32,
            height: rect_size[1] as u32,
        }
    }

    fn corner(&self, side: Point, size: Point) -> Point {
        let p = self.original;
        p.frame.point(
            (side[0] * (size[0] - p.size[0]) - size[0]) / 2.,
            (side[1] * (size[1] - p.size[1]) - size[1]) / 2.,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_only_items_have_no_placement_or_snap_targets() {
        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 1280
height = 720
fps = 30
[[sources]]
id = "bg"
kind = "color"
color = "#112233"
[[sources]]
id = "mic"
kind = "microphone"
[[sources]]
id = "music"
kind = "media"
files = ["music.mp3"]
[[scenes]]
id = "main"
items = [
  { source = "bg", rect = { x = 100, y = 100, width = 400, height = 300 } },
  { source = "mic" },
  { source = "music" },
]
[recording]
folder = "/nonexistent/rec"
[recording.program]
encoder = { codec = "h264", quality = 70 }
"##,
        )
        .unwrap();
        let items = &setup.scenes[0].items;
        assert!(Placement::of(&items[0], Frame::ROOT).is_some());
        assert!(Placement::of(&items[1], Frame::ROOT).is_none());
        assert!(Placement::of(&items[2], Frame::ROOT).is_none());
        let drag = DragStart::new(&setup, items, &[&items[0]], Kind::Move, None).unwrap();
        assert_eq!(drag.targets[0], [0.0, 640.0, 1280.0]);
        assert_eq!(drag.targets[1], [0.0, 360.0, 720.0]);
    }
}
