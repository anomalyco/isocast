//! One-shot edits share the same selected path and canvas routing as drags.
use crate::{App, kit, model};
use isocast_protocol::{Fit, Rect, SceneItem, Setup};
use rune::El;
use serde_json::{Value, json};

use super::{dimensions, editor::natural_size, menus::entry};

const ACTIONS: &[(&str, &str)] = &[
    ("transform_edit", "Edit Transform…"),
    ("fit_screen", "Fit to Screen"),
    ("stretch_screen", "Stretch to Screen"),
    ("center_screen", "Center to Screen"),
    ("center_horizontal", "Center Horizontally"),
    ("center_vertical", "Center Vertically"),
    ("rotate_cw", "Rotate 90° Clockwise"),
    ("rotate_ccw", "Rotate 90° Counterclockwise"),
    ("rotate_180", "Rotate 180°"),
    ("flip_horizontal", "Flip Horizontal"),
    ("flip_vertical", "Flip Vertical"),
    ("transform_reset", "Reset Transform"),
];

pub(super) fn entries(s: &App) -> Vec<El> {
    let mut items = Vec::new();
    let Some((setup, chain)) = s.session.edited_setup().and_then(|setup| {
        let sel = s.session.selection.as_ref()?;
        let scene = model::find_scene(setup, &sel.scene)?;
        Some((setup, model::item_chain(scene, &sel.path)?))
    }) else {
        return items;
    };
    let Some(item) = chain.last() else {
        return items;
    };
    if let Some(id) = item.source.clone() {
        items.push(entry(
            "properties",
            "Source Properties…",
            None,
            move |s| crate::properties::open(s, &id),
        ));
    }
    items.push(entry("visible", "Visible", Some(item.visible), |s| {
        transform(s, "visible");
    }));
    items.push(entry("locked", "Lock Source", Some(item.locked), |s| {
        transform(s, "locked");
    }));
    let path = s.session.selection.as_ref().map_or("", |sel| &sel.path);
    for (name, key, on) in super::mask_choices(s, path) {
        let path = path.to_owned();
        items.push(entry(format!("mask:{key}"), name, Some(on), move |s| {
            if on {
                super::leave_mask(s);
            } else {
                super::edit_mask(s, &path, &key);
            }
        }));
    }
    if !chain.iter().any(|it| it.locked) && !s.canvas.locked && item.rect.is_some() {
        for &(action, title) in ACTIONS {
            items.push(entry(action, title, None, move |s| {
                transform(s, action);
            }));
        }
    }
    let label = model::item_label(setup, item);
    items.push(
        entry(
            "remove",
            "Remove Source…",
            None,
            crate::sources::delete_selected,
        )
        .help(format!("Remove {label}"))
        .hover_fill(kit::danger_color().alpha(0.15)),
    );
    items
}

pub fn transform(s: &mut App, action: &str) -> bool {
    if action == "transform_edit" {
        if s.canvas.locked
            || !s
                .session
                .selected(|_, chain| chain.iter().all(|it| !it.locked))
                .unwrap_or(false)
        {
            return false;
        }
        crate::properties::open(s, "");
        return true;
    }
    let change = s
        .session
        .selected(|scene, chain| {
            let item = *chain.last()?;
            let setup = s.session.edited_setup()?;
            if s.session.editing_scene().as_deref() != Some(scene.id.as_str()) {
                return None;
            }
            let fields = match action {
                "locked" => json!({"locked": !item.locked}),
                "visible" => json!({"visible": !item.visible}),
                _ if chain.iter().any(|it| it.locked) || s.canvas.locked => return None,
                _ => geometry(s, setup, item, action)?,
            };
            super::editor::item_patch(s, scene, chain, fields)
        })
        .flatten();
    let Some(change) = change else { return false };
    s.edit(change);
    true
}

fn geometry(s: &App, setup: &Setup, item: &SceneItem, action: &str) -> Option<Value> {
    let [cw, ch] = dimensions(setup);
    let rect = item.rect?;
    let [w, h] = [rect.width as f32, rect.height as f32];
    let t = &item.style.transform;
    let centered = |width: f32, height: f32| Rect {
        x: ((cw - width) / 2.).round() as i32,
        y: ((ch - height) / 2.).round() as i32,
        width: width as u32,
        height: height as u32,
    };
    let fields = match action {
        "rotate_cw" | "rotate_ccw" | "rotate_180" => {
            let angle = match action {
                "rotate_cw" => 90.,
                "rotate_ccw" => -90.,
                _ => 180.,
            };
            let mut next = (t.rotate + angle).rem_euclid(360.);
            if next > 180. {
                next -= 360.;
            }
            json!({"style": {"transform": {"rotate": next}}})
        }
        "flip_horizontal" => {
            json!({"style": {"transform": {"flip_horizontal": !t.flip_horizontal}}})
        }
        "flip_vertical" => json!({"style": {"transform": {"flip_vertical": !t.flip_vertical}}}),
        "center_screen" | "center_horizontal" | "center_vertical" => {
            let mut pos = json!({});
            if action != "center_vertical" {
                pos["x"] = json!(((cw - w) / 2. - t.translate[0]).round() as i32);
            }
            if action != "center_horizontal" {
                pos["y"] = json!(((ch - h) / 2. - t.translate[1]).round() as i32);
            }
            json!({"rect": pos})
        }
        "stretch_screen" => json!({
            "rect": centered(cw, ch), "fit": "stretch",
            "style": {"transform": {"scale": null, "translate": null}},
        }),
        "fit_screen" => {
            let crop = item.crop;
            let [width, height] = natural_size(s, setup, item)
                .map(|[nx, ny]| {
                    [
                        (nx - crop.left as f32 - crop.right as f32).max(1.),
                        (ny - crop.top as f32 - crop.bottom as f32).max(1.),
                    ]
                })
                .unwrap_or([w, h]);
            let k = (cw / width).min(ch / height);
            if item.fit == Fit::None && item.layout.is_none() {
                let scale = ((k * 10000.).round() / 10000.).max(0.0001);
                json!({"rect": centered(width, height), "style": {"transform": {"scale": scale, "translate": null}}})
            } else {
                let bounds = centered((width * k).round().max(1.), (height * k).round().max(1.));
                json!({"rect": bounds, "style": {"transform": {"scale": null, "translate": null}}})
            }
        }
        "transform_reset" => {
            let [width, height] = natural_size(s, setup, item).unwrap_or([w, h]);
            let bounds = Rect {
                x: 0,
                y: 0,
                width: width as u32,
                height: height as u32,
            };
            json!({"rect": bounds, "crop": null, "fit": "none", "align": null, "style": {"transform": null}})
        }
        _ => return None,
    };
    Some(fields)
}
