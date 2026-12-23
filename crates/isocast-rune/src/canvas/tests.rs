//! Editing a mask on the picture, with a real pointer and keys.
use rune::{Key, Mods};
use serde_json::{Value, json};

use crate::desk::Desk;
use crate::palette;

/// The camera of the stand-in setup, 480×270 at 1392, 704 of the canvas,
/// with a mask of half its size in its middle.
fn masked() -> Desk {
    let mut desk = Desk::new();
    desk.setup["sources"][0]["filters"] = json!([
        {"id": "round", "kind": "shape_mask", "shape": "circle", "width": 0.5, "height": 0.5}
    ]);
    desk.changed("a mask");
    desk.status["scene"] = json!("main");
    desk.wait(4.);
    desk
}

const MIDDLE: [f32; 2] = [1632., 839.];

/// Where a point of the canvas is in the window.
fn at(desk: &Desk, [x, y]: [f32; 2], canvas: [f32; 2]) -> (f32, f32) {
    let [left, top, w, h] = desk.rt.presented("canvas:surface").unwrap().0;
    // The surface is a little larger than the picture.
    let zoom = [(w - 12.) / canvas[0], (h - 12.) / canvas[1]];
    (left + 6. + x * zoom[0], top + 6. + y * zoom[1])
}

fn screen(desk: &Desk, point: [f32; 2]) -> (f32, f32) {
    at(desk, point, [1920., 1080.])
}

fn down(desk: &mut Desk, point: [f32; 2]) {
    let (x, y) = screen(desk, point);
    desk.rt.pointer_move(x, y);
    desk.rt.pointer_down(x, y);
    desk.settle();
}

fn to(desk: &mut Desk, point: [f32; 2]) {
    let (x, y) = screen(desk, point);
    desk.rt.pointer_move(x, y);
    answer(desk);
}

fn up(desk: &mut Desk, point: [f32; 2]) {
    let (x, y) = screen(desk, point);
    desk.rt.pointer_up(x, y);
    answer(desk);
}

fn click(desk: &mut Desk, point: [f32; 2]) {
    down(desk, point);
    up(desk, point);
}

/// Say yes to every change, and make it.
fn answer(desk: &mut Desk) {
    desk.settle();
    desk.wait(0.05);
    while let Some(n) = desk.calls.iter().position(|(_, name, _)| name == "apply") {
        let (id, _, params) = desk.calls.remove(n);
        desk.setup = match params.get("patch") {
            Some(patch) => isocast_protocol::change::merge_patch(&desk.setup, patch),
            None => params["setup"].clone(),
        };
        desk.revision += 1;
        let revision = desk.revision;
        desk.answer(
            id,
            json!({"revision": revision, "changes": [], "notes": []}),
        );
        desk.wait(0.05);
    }
}

fn mask(desk: &Desk) -> Value {
    desk.setup["sources"][0]["filters"][0].clone()
}

fn number(desk: &Desk, field: &str) -> f64 {
    mask(desk)[field].as_f64().unwrap_or(f64::NAN)
}

/// Double-click the camera.
fn begin(desk: &mut Desk) {
    click(desk, MIDDLE);
    desk.shows("Selected: Camera");
    click(desk, MIDDLE);
    desk.shows("Editing mask: Camera");
}

#[test]
fn a_double_click_gives_a_mask_the_handles_and_a_press_beside_it_takes_them() {
    let mut desk = masked();
    begin(&mut desk);
    // Beside the mask, on the camera: that ends it and moves nothing.
    let beside = [1420., 720.];
    down(&mut desk, beside);
    to(&mut desk, [1300., 700.]);
    up(&mut desk, [1300., 700.]);
    desk.shows("Selected: Camera");
    desk.hides("Editing mask");
    let item = &desk.setup["scenes"][0]["items"][1];
    assert_eq!(
        (&item["rect"]["x"], &item["rect"]["y"]),
        (&json!(1392), &json!(704))
    );
    // As the first of a double-click too.
    desk.wait(1.);
    begin(&mut desk);
    click(&mut desk, beside);
    click(&mut desk, beside);
    desk.hides("Editing mask");

    // Escape gives the item its handles back, and then lets go of it.
    desk.wait(1.);
    begin(&mut desk);
    desk.key(Key::Escape);
    desk.shows("Selected: Camera");
    desk.key(Key::Escape);
    desk.hides("Selected: Camera");
    // Without a mask a double-click is two clicks.
    desk.wait(1.);
    click(&mut desk, [300., 300.]);
    click(&mut desk, [300., 300.]);
    desk.shows("Selected: Slides");
    // So it is on one that is locked.
    desk.setup["scenes"][0]["items"][1]["locked"] = json!(true);
    desk.changed("locked");
    desk.wait(1.);
    click(&mut desk, MIDDLE);
    click(&mut desk, MIDDLE);
    desk.shows("Selected: Camera");
    desk.hides("Editing mask");
}

#[test]
fn a_drag_of_a_mask_is_one_step_to_undo_however_long_it_takes() {
    let mut desk = masked();
    desk.rt.state.layout.preview.snapping = false;
    let whole = desk.setup.clone();
    begin(&mut desk);
    desk.wait(1.);
    down(&mut desk, MIDDLE);
    to(&mut desk, [1652., 850.]);
    // Longer than edits of one kind are gathered for.
    std::thread::sleep(std::time::Duration::from_millis(1600));
    to(&mut desk, [1680., 866.]);
    up(&mut desk, [1680., 866.]);
    // 48 and 27 canvas pixels are a tenth of the camera's picture.
    assert!((number(&desk, "x") - 0.6).abs() < 0.003, "{}", mask(&desk));
    assert!((number(&desk, "y") - 0.6).abs() < 0.003, "{}", mask(&desk));
    let moved = desk.setup.clone();

    // The next one straight after it is a step of its own: a corner.
    let corner = [1680. + 120., 866. + 67.5];
    down(&mut desk, corner);
    to(&mut desk, [corner[0] + 24., corner[1] + 13.5]);
    up(&mut desk, [corner[0] + 24., corner[1] + 13.5]);
    assert!(
        (number(&desk, "width") - 0.55).abs() < 0.004,
        "{}",
        mask(&desk)
    );
    assert!(
        (number(&desk, "height") - 0.55).abs() < 0.004,
        "{}",
        mask(&desk)
    );

    undoes(&mut desk, &moved);
    undoes(&mut desk, &whole);
    desk.shows("Editing mask: Camera");
}

/// One undo leads back to `setup`.
fn undoes(desk: &mut Desk, setup: &Value) {
    desk.rt.update(|s, _| s.undo());
    answer(desk);
    // An undo sends the setup with its defaults written out.
    let typed = |setup: &Value| serde_json::from_value::<isocast_protocol::Setup>(setup.clone());
    assert_eq!(typed(&desk.setup).unwrap(), typed(setup).unwrap());
}

#[test]
fn a_drag_of_an_item_is_one_step_to_undo_however_long_it_takes() {
    let mut desk = Desk::new();
    desk.status["scene"] = json!("main");
    desk.wait(4.);
    desk.rt.state.layout.preview.snapping = false;
    click(&mut desk, MIDDLE);
    desk.shows("Selected: Camera");
    let rest = || std::thread::sleep(std::time::Duration::from_millis(1600));
    let rect = |desk: &Desk| desk.setup["scenes"][0]["items"][1]["rect"].clone();

    // Two moves, one straight after the other, each with a rest in it.
    let mut steps = vec![desk.setup.clone()];
    let mut middle = MIDDLE;
    for _ in 0..2 {
        down(&mut desk, middle);
        to(&mut desk, [middle[0] - 100., middle[1] - 50.]);
        rest();
        middle = [middle[0] - 200., middle[1] - 100.];
        to(&mut desk, middle);
        up(&mut desk, middle);
        steps.push(desk.setup.clone());
    }
    assert_eq!(
        rect(&desk),
        json!({"x": 992, "y": 504, "width": 480, "height": 270})
    );
    // Then its corner.
    down(&mut desk, [992., 504.]);
    to(&mut desk, [1024., 522.]);
    rest();
    to(&mut desk, [1056., 540.]);
    up(&mut desk, [1056., 540.]);
    assert_eq!(rect(&desk)["x"], json!(1056));
    for before in steps.iter().rev() {
        undoes(&mut desk, before);
    }

    // Arrow keys in quick succession are gathered into one step.
    desk.key(Key::Right);
    desk.key(Key::Right);
    answer(&mut desk);
    assert_eq!(rect(&desk)["x"], json!(1394));
    undoes(&mut desk, &steps[0]);
}

#[test]
fn escape_puts_a_dragged_mask_back_and_goes_on_editing_it() {
    let mut desk = masked();
    begin(&mut desk);
    desk.wait(1.);
    down(&mut desk, MIDDLE);
    to(&mut desk, [1700., 900.]);
    assert!(number(&desk, "x") > 0.6);
    desk.key(Key::Escape);
    answer(&mut desk);
    assert_eq!((number(&desk, "x"), number(&desk, "y")), (0.5, 0.5));
    desk.shows("Editing mask: Camera");
    up(&mut desk, [1700., 900.]);
    assert_eq!(number(&desk, "x"), 0.5);
}

#[test]
fn a_mask_turns_by_the_handle_above_it() {
    let mut desk = masked();
    begin(&mut desk);
    desk.wait(1.);
    // 22 points above its top, in canvas pixels.
    let (_, top) = screen(&desk, [0., 0.]);
    let (_, foot) = screen(&desk, [0., 1080.]);
    let knob = 67.5 + 22. * 1080. / (foot - top);
    down(&mut desk, [MIDDLE[0], MIDDLE[1] - knob]);
    to(&mut desk, [MIDDLE[0] + knob, MIDDLE[1]]);
    up(&mut desk, [MIDDLE[0] + knob, MIDDLE[1]]);
    assert_eq!(number(&desk, "rotation"), 90.);
    assert!(number(&desk, "x").is_nan(), "{}", mask(&desk));
}

#[test]
fn a_mask_is_edited_without_a_pointer() {
    let mut desk = masked();
    // From Search, whatever is selected. A bare name is for its Properties.
    desk.press(Key::Command('k'), Mods::CMD, false);
    desk.typing("camera");
    let (rows, _) = palette::found(&desk.rt.state);
    assert!(!rows[0].0.contains("Mask"), "{rows:#?}");
    desk.press(Key::Escape, Mods::NONE, false);
    desk.press(Key::Command('k'), Mods::CMD, false);
    desk.typing("edit mask");
    let (rows, _) = palette::found(&desk.rt.state);
    assert_eq!(rows[0].0, "Edit Mask of Camera", "{rows:#?}");
    desk.press(Key::Enter, Mods::NONE, false);
    desk.shows("Editing mask: Camera");
    // Arrows move it by pixels of the canvas: the camera is 480 across.
    for (key, mods) in [(Key::Right, Mods::NONE), (Key::Right, Mods::SHIFT)] {
        desk.rt.update(|s, _| {
            assert!(crate::canvas::key(s, &rune::KeyEvent { key, mods }));
        });
        answer(&mut desk);
    }
    assert!((number(&desk, "x") - (0.5 + 11. / 480.)).abs() < 0.0001);
    let item = &desk.setup["scenes"][0]["items"][1];
    assert_eq!(item["rect"]["x"], 1392);
    desk.press(Key::Command('k'), Mods::CMD, false);
    desk.typing("stop editing");
    desk.press(Key::Enter, Mods::NONE, false);
    desk.shows("Selected: Camera");

    // From its menu in Sources, by name where there are several.
    let filters = desk.setup["sources"][0]["filters"].as_array_mut().unwrap();
    filters.push(json!({"id": "side-cut", "kind": "shape_mask", "combine": "subtract"}));
    desk.changed("two");
    desk.wait(1.);
    desk.click("sources:more");
    desk.shows("Edit mask: Round");
    desk.click("sources:action:mask:side-cut");
    desk.shows("Editing mask: Camera");
}

#[test]
fn filters_goes_on_to_the_picture() {
    let mut desk = masked();
    desk.rt.update(|s, _| crate::properties::open(s, "camera"));
    desk.settle();
    desk.click("properties/tab/Filters");
    desk.click("properties/filters/round/toggle");
    desk.hides("Edit on Picture");
    desk.click("properties/filters/round/toggle");
    // What is changed there is applied first.
    desk.rt.update(|s, _| {
        assert!(s.dialog == "properties");
    });
    desk.click("properties/filter/on-picture");
    answer(&mut desk);
    desk.hides("Edit on Picture");
    desk.shows("Editing mask: Camera");
}

#[test]
fn a_mask_is_edited_on_the_vertical_canvas_too() {
    let mut desk = masked();
    desk.setup["vertical"] = json!({"width": 1080, "height": 1920});
    // On its own there, turned upside down.
    desk.setup["scenes"][0]["vertical"] = json!({"items": [{
        "source": "camera", "rect": {"x": 60, "y": 200, "width": 960, "height": 540},
        "style": {"transform": {"rotate": 180}}
    }]});
    desk.changed("vertical");
    desk.wait(1.);
    desk.rt.update(|s, _| {
        s.session.extra_edit = true;
        s.session.refresh_extra();
    });
    desk.wait(1.);
    let tall = [1080., 1920.];
    let middle = [540., 470.];
    for _ in 0..2 {
        let (x, y) = at(&desk, middle, tall);
        desk.rt.pointer_move(x, y);
        desk.rt.pointer_down(x, y);
        desk.rt.pointer_up(x, y);
        desk.settle();
    }
    desk.shows("Editing mask: Camera");
    desk.wait(1.);
    let (x, y) = at(&desk, middle, tall);
    desk.rt.pointer_move(x, y);
    desk.rt.pointer_down(x, y);
    // 96 to the right is a tenth to the left on a picture upside down.
    let (x, y) = at(&desk, [middle[0] + 96., middle[1]], tall);
    desk.rt.pointer_move(x, y);
    desk.settle();
    desk.rt.pointer_up(x, y);
    answer(&mut desk);
    assert!((number(&desk, "x") - 0.4).abs() < 0.004, "{}", mask(&desk));
    // The mask is the source's, so no canvas's layout changed.
    let items = &desk.setup["scenes"][0]["items"];
    assert_eq!(items[1]["rect"]["x"], 1392);
}
