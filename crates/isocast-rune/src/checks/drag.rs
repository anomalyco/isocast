//! What is dragged ends where the pointer let go: it doesn't jump on the
//! first move, follows on the way, stays put after, and comes back on
//! Escape. Letting go outside the window is letting go.
use std::cmp::Ordering;

use serde_json::{Value, json};

use super::{FRAME, crowd};
use crate::desk::Desk;
use crate::mixer;

/// A point for rounding to whole pixels.
const SLACK: f32 = 1.5;
/// How far a drag goes before it is one and not a click.
const CLICK: f32 = 4.;

type Point = [f32; 2];

/// One thing to drag: where to take hold of it, how far to take it, and where
/// it is in the window. Its name says in what state and at what size.
struct Thing<'a> {
    name: String,
    grab: Point,
    by: Point,
    /// It starts only after a few points, so that a click doesn't move it.
    waits: bool,
    at: &'a dyn Fn(&Desk) -> Point,
}

fn gap(a: Point, b: Point) -> f32 {
    (a[0] - b[0]).abs().max((a[1] - b[1]).abs())
}

fn plus(a: Point, b: Point) -> Point {
    [a[0] + b[0], a[1] + b[1]]
}

impl Desk {
    fn hold(&mut self, [x, y]: Point) {
        self.rt.pointer_move(x, y);
        self.tick(FRAME);
        self.rt.pointer_down(x, y);
        self.tick(FRAME);
    }

    fn take(&mut self, [x, y]: Point) {
        self.rt.pointer_move(x, y);
        self.tick(FRAME);
    }

    fn let_go(&mut self, [x, y]: Point) {
        self.rt.pointer_up(x, y);
        self.tick(FRAME);
        self.tick(1.);
    }

    /// Nothing holds the pointer, and moving it moves nothing.
    #[track_caller]
    fn is_free(&mut self, what: &str, at: &dyn Fn(&Desk) -> Point) {
        assert!(
            !self.rt.pressing(),
            "{what}: the window still holds the pointer"
        );
        let before = at(self);
        for to in [[300., 300.], [700., 500.]] {
            self.take(to);
        }
        self.tick(1.);
        let moved = gap(before, at(self));
        assert!(
            moved <= SLACK,
            "{what}: moves {moved} points with no button held"
        );
    }

    fn middle(&self, key: &str) -> Point {
        let (x, y) = self.rt.find(key).unwrap_or_else(|| panic!("no {key}"));
        [x, y]
    }
}

fn check(open: &dyn Fn() -> Desk, thing: Thing<'_>) {
    let Thing {
        name,
        grab,
        by,
        waits,
        at,
    } = thing;
    let end = plus(grab, by);
    let still = if waits { CLICK } else { 0. };

    let mut desk = open();
    let start = at(&desk);
    desk.hold(grab);
    let jump = gap(start, at(&desk));
    assert!(
        jump <= SLACK,
        "{name}: jumps {jump} points when it is pressed"
    );
    let steps = 24;
    for n in 1..=steps {
        // A point at first, then faster.
        let part = (n * n) as f32 / (steps * steps) as f32;
        let went = by.map(|v| v * part);
        desk.take(plus(grab, went));
        let off = gap(plus(start, went), at(&desk));
        let far = went[0].abs().max(went[1].abs());
        let slack = SLACK + if far <= still { still } else { 0. };
        assert!(
            off <= slack,
            "{name}: {off} points from the pointer, {far} points into the drag"
        );
    }
    desk.let_go(end);
    let off = gap(plus(start, by), at(&desk));
    assert!(
        off <= SLACK,
        "{name}: ends {off} points from where it was let go"
    );
    desk.is_free(&name, at);

    // Outside the window: it stays where it was when the pointer let go.
    for out in [[-400., -300.], [5000., 4000.]] {
        let mut desk = open();
        desk.hold(grab);
        desk.take(plus(grab, by.map(|v| v / 2.)));
        desk.take(out);
        let last = at(&desk);
        desk.let_go(out);
        let off = gap(last, at(&desk));
        let what = format!("{name}, let go outside the window");
        assert!(off <= SLACK, "{what}: moves {off} points after that");
        desk.is_free(&what, at);
    }

    // Escape puts it back, and the rest of that press does nothing.
    let mut desk = open();
    desk.hold(grab);
    desk.take(plus(grab, by.map(|v| v / 2.)));
    desk.take(end);
    desk.escape();
    desk.tick(1.);
    let what = format!("{name}, Escape during the drag");
    let off = gap(start, at(&desk));
    assert!(off <= SLACK, "{what}: stays {off} points from where it was");
    desk.take(plus(grab, by.map(|v| v / 3.)));
    desk.let_go(end);
    let off = gap(start, at(&desk));
    assert!(
        off <= SLACK,
        "{what}: moves {off} points as the button comes up"
    );
    desk.is_free(&what, at);
}

fn open() -> Desk {
    Desk::window((1280., 800.))
}

#[test]
fn panel_dividers_follow_the_pointer_and_stay() {
    for (size, dividers) in [
        ((1280., 800.), [30., 40., -40., -20., -60.]),
        // Hardly more than the panels need.
        ((960., 620.), [8., -8., 8., 8., -30.]),
    ] {
        let open = || Desk::window(size);
        let keys = [
            "split-0-1",
            "split-1-2",
            "split-2-3",
            "split-3-4",
            "split-height",
        ];
        for (key, far) in keys.into_iter().zip(dividers) {
            let down = usize::from(key == "split-height");
            // Off its middle, as a hand would take it.
            let mut grab = plus(open().middle(key), [40., 40.]);
            grab[down] -= 38.;
            let mut by = [0.; 2];
            by[down] = far;
            let at = |desk: &Desk| {
                let mut at = [0.; 2];
                at[down] = desk.middle(key)[down];
                at
            };
            let name = format!("{key} in a normal setup, {}×{}", size.0, size.1);
            check(
                &open,
                Thing {
                    name,
                    grab,
                    by,
                    waits: false,
                    at: &at,
                },
            );
        }
    }
}

#[test]
fn faders_follow_the_pointer_and_stay() {
    let open = || {
        let mut desk = open();
        desk.change(|setup| setup["sources"][3]["audio"] = json!({"gain_db": -30.}));
        desk
    };
    let sheet = || {
        let mut desk = open();
        desk.rt.update(|s, _| mixer::open(s));
        desk.settle();
        desk
    };
    let read = |setup: &Value, field: &str| {
        let sources = setup["sources"].as_array().unwrap();
        let mic = sources.iter().find(|source| source["id"] == "mic").unwrap();
        mic["audio"][field].as_f64().unwrap_or(0.) as f32
    };
    for (field, radius, [least, most], by) in [
        ("gain_db", 6., [-60., 0.], [25., 0.]),
        ("balance", 5., [-1., 1.], [-20., 0.]),
    ] {
        let open: &dyn Fn() -> Desk = if field == "gain_db" { &open } else { &sheet };
        let key = format!("mixer:{field}:mic");
        let at = |desk: &Desk| {
            let shown = desk.rt.state.session.setup_json().unwrap();
            let value = read(shown, field);
            let [x, _, w, _] = desk.rt.presented(&key).unwrap().0;
            [
                x + radius + (value - least) / (most - least) * (w - 2. * radius),
                0.,
            ]
        };
        let desk = open();
        // The edge of the knob, not its middle.
        let grab = [at(&desk)[0] + 3., desk.middle(&key)[1]];
        let name = format!("{key} in a normal setup, 1280×800");
        check(
            open,
            Thing {
                name,
                grab,
                by,
                waits: false,
                at: &at,
            },
        );
    }
}

/// A point of the camera in the monitor MONITOR, from 0 to 1 across and down,
/// in the window.
fn corner(desk: &Desk, monitor: &str, [across, down]: Point) -> Point {
    let picture = format!("{monitor}/view/picture");
    let [x, y, w, _] = desk.rt.presented(&picture).unwrap().0;
    let zoom = w / 1920.;
    let shown = desk.rt.state.session.setup_json().unwrap();
    let rect = &shown["scenes"][0]["items"][1]["rect"];
    let of = |field: &str| rect[field].as_f64().unwrap() as f32;
    [
        x + (of("x") + of("width") * across) * zoom,
        y + (of("y") + of("height") * down) * zoom,
    ]
}

const PROGRAM: &str = "canvas:program";
/// How far the handle that turns a mask is from it.
const KNOB: f32 = 22.;

#[test]
fn items_in_the_picture_follow_the_pointer_and_stay() {
    for (state, monitor) in [
        ("a normal setup", PROGRAM),
        ("Studio Mode", "canvas:editor"),
    ] {
        let open = || {
            let mut desk = open();
            if monitor != PROGRAM {
                desk.status["preview"] = json!("main");
                desk.rt.update(|s, _| s.set_studio(true));
                desk.tick(4.);
            }
            // Snapping pulls it to an edge on purpose.
            desk.rt.update(|s, _| {
                s.layout.preview.snapping = false;
                s.select("camera-inset");
            });
            desk.settle();
            desk
        };
        let desk = open();
        let ratio = 270. / 480.;
        for (part, side, by) in [
            ("The camera", [0.5, 0.5], [-90., -60.]),
            ("The camera’s right edge", [1., 0.5], [-20., 0.]),
            (
                "The camera’s top left corner",
                [0., 0.],
                [-48., -48. * ratio],
            ),
        ] {
            let at = |desk: &Desk| {
                let [x, y] = corner(desk, monitor, side);
                // An edge moves one way only.
                [x, if by[1] == 0. { 0. } else { y }]
            };
            let grab = corner(&desk, monitor, side);
            let name = format!("{part} in the picture, {state}, 1280×800");
            check(
                &open,
                Thing {
                    name,
                    grab,
                    by,
                    waits: true,
                    at: &at,
                },
            );
        }
    }
}

/// The camera with a mask of half its size in its middle, being edited.
fn masked() -> Desk {
    let mut desk = open();
    desk.change(|setup| {
        setup["sources"][0]["filters"] = json!([
            {"id": "round", "kind": "shape_mask", "shape": "circle", "width": 0.5, "height": 0.5}
        ]);
    });
    desk.rt.update(|s, _| {
        s.layout.preview.snapping = false;
        crate::canvas::edit_mask(s, "camera-inset", "round");
    });
    desk.settle();
    desk.shows("Editing mask: Camera");
    desk
}

/// A number of that mask, as the window has it.
fn mask(desk: &Desk, field: &str) -> f32 {
    let shown = desk.rt.state.session.setup_json().unwrap();
    let filter = &shown["sources"][0]["filters"][0];
    let usual = if field == "rotation" { 0. } else { 0.5 };
    filter[field].as_f64().unwrap_or(usual) as f32
}

/// A point of the mask, from its middle in halves of its size.
fn mask_point(desk: &Desk, [across, down]: Point) -> Point {
    let x = mask(desk, "x") + mask(desk, "width") / 2. * across;
    let y = mask(desk, "y") + mask(desk, "height") / 2. * down;
    corner(desk, PROGRAM, [x, y])
}

#[test]
fn a_mask_and_its_handles_follow_the_pointer_and_stay() {
    let ratio = 270. / 480.;
    for (part, side, by) in [
        ("The mask", [0., 0.], [-20., 14.]),
        ("The mask’s right edge", [1., 0.], [16., 0.]),
        ("The mask’s bottom edge", [0., 1.], [0., 12.]),
        (
            "The mask’s bottom right corner",
            [1., 1.],
            [16., 16. * ratio],
        ),
    ] {
        let at = |desk: &Desk| {
            let [x, y] = mask_point(desk, side);
            // An edge moves one way only.
            [
                if by[0] == 0. { 0. } else { x },
                if by[1] == 0. { 0. } else { y },
            ]
        };
        let grab = mask_point(&masked(), side);
        let name = format!("{part} on the camera, a normal setup, 1280×800");
        check(
            &masked,
            Thing {
                name,
                grab,
                by,
                waits: true,
                at: &at,
            },
        );
    }
}

#[test]
fn a_mask_turns_with_the_pointer_and_stays() {
    let mut desk = masked();
    let middle = mask_point(&desk, [0., 0.]);
    // The handle that turns it is straight above it.
    let top = mask_point(&desk, [0., -1.]);
    let grab = [top[0], top[1] - KNOB];
    let far = middle[1] - grab[1];
    let around = |degrees: f32| {
        let (sin, cos) = degrees.to_radians().sin_cos();
        [middle[0] + far * sin, middle[1] - far * cos]
    };
    let what = "The mask’s turning handle, a normal setup, 1280×800";
    desk.hold(grab);
    assert_eq!(
        mask(&desk, "rotation"),
        0.,
        "{what}: turns when it is pressed"
    );
    for degrees in [10, 25, 50, 80, 130, 100, 70] {
        let degrees = degrees as f32;
        desk.take(around(degrees));
        let off = (mask(&desk, "rotation") - degrees).abs();
        assert!(off <= 2., "{what}: {off}° from the pointer at {degrees}°");
    }
    desk.let_go(around(70.));
    let turn = |desk: &Desk| [mask(desk, "rotation"), 0.];
    assert!(
        (turn(&desk)[0] - 70.).abs() <= 2.,
        "{what}: ends at {}°",
        turn(&desk)[0]
    );
    desk.is_free(what, &turn);

    let mut desk = masked();
    desk.hold(grab);
    desk.take(around(60.));
    desk.escape();
    desk.let_go(around(60.));
    assert_eq!(
        mask(&desk, "rotation"),
        0.,
        "{what}: Escape leaves it turned"
    );
}

#[test]
fn a_dragged_item_is_where_the_engine_was_told() {
    let mut desk = open();
    desk.rt.update(|s, _| s.select("camera-inset"));
    desk.settle();
    let grab = corner(&desk, PROGRAM, [0.5, 0.5]);
    desk.hold(grab);
    for n in 1..=20 {
        desk.take(plus(grab, [-6. * n as f32, -4. * n as f32]));
    }
    desk.let_go(plus(grab, [-120., -80.]));
    let off = gap(
        corner(&desk, PROGRAM, [0.5, 0.5]),
        plus(grab, [-120., -80.]),
    );
    // Snapping may pull it this far to an edge.
    assert!(off <= 8. + SLACK, "it ends {off} points from the pointer");
    let shown = desk.rt.state.session.setup_json().unwrap();
    let item = |setup: &Value| setup["scenes"][0]["items"][1]["rect"].clone();
    assert_eq!(
        item(shown),
        item(&desk.setup),
        "the window and the engine disagree"
    );
    // One drag, one step back.
    desk.rt.update(|s, _| s.undo());
    desk.tick(1.);
    let back = corner(&desk, PROGRAM, [0.5, 0.5]);
    assert!(
        gap(back, grab) <= SLACK,
        "Undo leaves it {} points off",
        gap(back, grab)
    );
}

/// The rows of a list from the top, by the name in their keys.
fn rows(desk: &Desk, prefix: &str, ids: &[&str]) -> Vec<String> {
    let mut rows: Vec<_> = ids
        .iter()
        .map(|id| (desk.middle(&format!("{prefix}{id}"))[1], (*id).to_owned()))
        .collect();
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    rows.into_iter().map(|(_, id)| id).collect()
}

#[test]
fn scenes_and_sources_drop_where_the_pointer_let_go() {
    let scenes = ["main", "intro", "brb"];
    let sources = ["lower-third", "camera-inset", "slides"];
    for (prefix, ids) in [("scene:", scenes), ("source:row:", sources)] {
        let order = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        let lined = |desk: &Desk| {
            desk.rt
                .elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("drop"))
        };
        for from in 0..ids.len() {
            for to in 0..ids.len() {
                let mut desk = open();
                if prefix == "source:row:" {
                    // The lower third's own rows are in between.
                    desk.click("source:fold:lower-third");
                    desk.tick(1.);
                }
                assert_eq!(rows(&desk, prefix, &ids), order(&ids));
                let grab = desk.middle(&format!("{prefix}{}", ids[from]));
                let end = desk.middle(&format!("{prefix}{}", ids[to]));
                // Past the middle of the row whose place it takes.
                let past = match from.cmp(&to) {
                    Ordering::Less => 6.,
                    Ordering::Equal => 0.,
                    Ordering::Greater => -6.,
                };
                let end = [end[0], end[1] + past];
                let what = format!(
                    "{prefix}{} dragged onto {prefix}{} in a normal setup, 1280×800",
                    ids[from], ids[to]
                );
                desk.hold(grab);
                desk.take([grab[0], grab[1] + 2.]);
                assert!(!lined(&desk), "{what}: a click’s wobble already moves it");
                desk.take([end[0], (grab[1] + end[1]) / 2.]);
                desk.take(end);
                assert_eq!(
                    rows(&desk, prefix, &ids),
                    order(&ids),
                    "{what}: moves before it is let go"
                );
                assert_eq!(lined(&desk), from != to, "{what}: the line that says where");
                desk.let_go(end);
                let mut wanted = order(&ids);
                let row = wanted.remove(from);
                wanted.insert(to, row);
                assert_eq!(rows(&desk, prefix, &ids), wanted, "{what}");
                assert!(!lined(&desk), "{what}: the line stays");

                let mut desk = open();
                if prefix == "source:row:" {
                    desk.click("source:fold:lower-third");
                    desk.tick(1.);
                }
                desk.hold(grab);
                desk.take(end);
                desk.escape();
                assert!(!lined(&desk), "{what}: Escape leaves the line");
                desk.let_go(end);
                assert_eq!(
                    rows(&desk, prefix, &ids),
                    order(&ids),
                    "{what}: Escape still drops it"
                );
                desk.is_free(&what, &|_| [0., 0.]);
            }
        }
        let mut desk = open();
        let grab = desk.middle(&format!("{prefix}{}", ids[0]));
        desk.hold(grab);
        desk.take([grab[0], grab[1] + 40.]);
        desk.take([-300., 4000.]);
        desk.let_go([-300., 4000.]);
        let what = format!("{prefix}{} let go outside the window, 1280×800", ids[0]);
        assert!(!lined(&desk), "{what}: the line stays");
        desk.is_free(&what, &|_| [0., 0.]);
    }
}

/// Far down a long list it is still the row under the pointer that moves.
#[test]
fn a_scrolled_list_drops_where_the_pointer_let_go() {
    let mut desk = open();
    desk.change(|setup| crowd(setup, 40));
    let [x, y] = desk.middle("scenes:list");
    desk.rt.wheel(x, y, -300.);
    desk.tick(1.);
    let ids = |desk: &Desk| {
        let scenes = desk.setup["scenes"].as_array().unwrap().iter();
        scenes
            .map(|scene| scene["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let before = ids(&desk);
    let [_, top, _, height] = desk.rt.presented("scenes:list").unwrap().0;
    let seen = |id: &&String| {
        let y = desk.middle(&format!("scene:{id}"))[1];
        y > top + 20. && y < top + height - 20.
    };
    let visible: Vec<_> = before.iter().filter(seen).cloned().collect();
    assert!(visible.len() >= 3 && visible[0] != before[0], "{visible:?}");
    let (first, last) = (&visible[0], visible.last().unwrap());
    let grab = desk.middle(&format!("scene:{first}"));
    let end = desk.middle(&format!("scene:{last}"));
    desk.hold(grab);
    desk.take([grab[0], grab[1] + 10.]);
    let end = [end[0], end[1] + 6.];
    desk.take(end);
    desk.let_go(end);
    let after = ids(&desk);
    let place = |id: &String| after.iter().position(|other| other == id).unwrap();
    assert_eq!(
        place(first),
        place(last) + 1,
        "Many scenes, 1280×800: {first} isn’t right after {last}: {after:?}"
    );
}

#[test]
fn a_window_resized_during_a_drag_lets_go_of_it() {
    for key in [
        "split-1-2",
        "split-height",
        "mixer:gain_db:mic",
        "canvas:surface",
    ] {
        let mut desk = open();
        let grab = desk.middle(key);
        desk.hold(grab);
        desk.take(plus(grab, [20., 20.]));
        desk.resize((960., 620.));
        desk.take(plus(grab, [-20., -20.]));
        desk.let_go(plus(grab, [-20., -20.]));
        let what = format!("{key} in a normal setup, resized to 960×620 during the drag");
        desk.is_free(&what, &|_| [0., 0.]);
        let found = super::look::problems(&mut desk);
        assert!(found.is_empty(), "{what}:\n{}", found.join("\n"));
    }
}
