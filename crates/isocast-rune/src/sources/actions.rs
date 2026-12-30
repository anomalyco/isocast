//! The same commands are available from the toolbar, a secondary click and
//! the focused row's keyboard menu. Keep the target independent of focus.
use crate::{App, kit, model};
use isocast_protocol::{Fit, SceneItem, SourceKind};
use rune::{El, col, row};
use serde_json::json;

use super::{add, begin, current, finish, iso, item_at, items, marks_active, same_scene, scope};

pub(super) fn open(s: &mut App, path: &str) {
    if !path.is_empty() && !(marks_active(s) && s.sources.marked.iter().any(|v| v == path)) {
        s.sources.marked.clear();
        s.select(path);
    }
    begin(s, "sources:actions", path);
}

pub(super) fn properties(s: &mut App, path: &str) {
    let Some(item) = item_at(s, path) else { return };
    let id = item.source.clone().unwrap_or_default();
    s.select(path);
    crate::properties::open(s, &id);
}

pub(super) fn rename(s: &mut App, path: &str) {
    let Some((setup, _)) = current(s) else { return };
    let Some(item) = item_at(s, path) else { return };
    let name = model::item_label(setup, item);
    s.sources.named = match (&item.source, &item.scene) {
        (Some(id), _) => Some(("sources", id.clone())),
        (_, Some(id)) => Some(("scenes", id.clone())),
        _ => None,
    };
    s.sources.name = name;
    begin(s, "sources:rename", path);
}

fn save(s: &mut App) {
    if s.sources.saving || s.sources.named.is_none() && !same_scene(s) {
        return;
    }
    let name = s.sources.name.trim();
    if name.is_empty() {
        s.error("Enter a name.");
        return;
    }
    let Some((change, selection)) = items::rename(s, &s.arg, name) else {
        s.error("The item was removed.");
        return;
    };
    let here = s.sources.target == scope(s);
    finish(s, change, here.then_some(selection), None);
}

pub(super) fn rename_form(s: &App) -> El {
    let body = col().gap(6.).child(kit::muted("Name")).child(
        kit::field("sources:rename:name", &s.sources.name, "Name", |s, name| {
            s.sources.name = name
        })
        .select_all_on_focus(true)
        .on_mount(|_: &mut App, tx| tx.focus("sources:rename:name", true))
        .on_submit(|s: &mut App, _| save(s)),
    );
    let footer = row()
        .gap(8.)
        .child(kit::quiet(
            "sources:rename:cancel",
            "Cancel",
            App::close_dialog,
        ))
        .child(kit::primary(
            "sources:rename:save",
            if s.sources.saving {
                "Saving…"
            } else {
                "Save"
            },
            save,
        ));
    kit::sheet("Rename item", 348., body, footer)
}

fn action(key: &str, label: &str, handler: impl Fn(&mut App, &str) + 'static) -> El {
    kit::button(format!("sources:action:{key}"), label, move |s| {
        if !same_scene(s) {
            return;
        }
        let path = s.arg.clone();
        s.close_dialog();
        handler(s, &path);
    })
    .grow(1.)
    .min_w(0.)
    .help(label)
}

fn group(item: &SceneItem) -> bool {
    item.source.is_none() && item.scene.is_none() && item.content.is_none()
}

fn fill(s: &mut App, path: &str) {
    let Some(item) = item_at(s, path) else {
        return;
    };
    let fit = if item.fit == Fit::Cover {
        Fit::Contain
    } else {
        Fit::Cover
    };
    if let Some(change) = items::patch(s, path, json!({"fit":fit})) {
        s.edit(change);
    }
}

pub(super) fn menu(s: &App) -> El {
    let path = &s.arg;
    let mut commands = Vec::new();
    let mut heading = "Source actions".to_owned();
    let mut footer = row().w_full().items_center().justify_end();
    if let (Some((setup, scene)), Some(item)) = (current(s), item_at(s, path)) {
        heading = model::item_label(setup, item);
        commands.push(action("properties", "Properties…", properties));
        for (name, key, on) in crate::canvas::mask_choices(s, path) {
            if !on {
                let label = name.replacen("Mask", "mask", 1);
                commands.push(action(&format!("mask:{key}"), &label, move |s, p| {
                    crate::canvas::edit_mask(s, p, &key)
                }));
            }
        }
        commands.push(action("rename", "Rename…", rename));
        commands.push(action(
            "visible",
            if item.visible { "Hide" } else { "Show" },
            |s, p| items::toggle(s, p, "visible"),
        ));
        if let Some(src) = item.source.as_deref().and_then(|id| setup.source(id))
            && let SourceKind::Camera(cam) = &src.kind
        {
            let id = src.id.clone();
            let next = !cam.enabled;
            commands.push(action(
                "camera-power",
                if cam.enabled {
                    "Turn camera off"
                } else {
                    "Turn camera on"
                },
                move |s, _| {
                    s.edit(json!({ "sources": [{ "id": id, "enabled": next }] }));
                },
            ));
        }
        commands.push(action(
            "locked",
            if item.locked { "Unlock" } else { "Lock" },
            |s, p| items::toggle(s, p, "locked"),
        ));
        commands.push(action("copy", "Copy", items::copy));
        commands.push(action("duplicate", "Duplicate", |s, p| {
            items::paste(s, Some(p), true)
        }));
        if let Some((at, count)) = items::place(s, path) {
            if at > 0 {
                commands.push(action("front", "Move to front", |s, p| {
                    items::reorder(s, p, 0)
                }));
            }
            if at + 1 < count {
                commands.push(action("back", "Move to back", move |s, p| {
                    items::reorder(s, p, count - 1)
                }));
            }
        }
        if let Some(src) = item
            .source
            .as_deref()
            .and_then(|id| setup.source(id))
            .filter(|src| src.kind.has_video())
        {
            let id = src.id.clone();
            commands.push(action("iso", "ISO recording…", move |s, _| {
                iso::open(s, &id)
            }));
            if let Some(label) = crate::zoom::command(s, src) {
                let id = src.id.clone();
                commands.push(action("zoom", label, move |s, _| {
                    crate::zoom::press(s, &id)
                }));
            }
        }
        let unlocked =
            model::item_chain(scene, path).is_some_and(|chain| chain.iter().all(|i| !i.locked));
        if unlocked && !group(item) {
            commands.push(action(
                "clip",
                if item.fit == Fit::Cover {
                    "Fit inside"
                } else {
                    "Fill and clip"
                },
                fill,
            ));
        }
        if unlocked && !item.children.is_empty() {
            commands.push(action(
                "clip-children",
                if items::clipped(item) {
                    "Stop clipping children"
                } else {
                    "Clip children"
                },
                items::clip,
            ));
        }
        if unlocked && group(item) && !item.children.is_empty() && item.rect.is_some() {
            commands.push(action("ungroup", "Ungroup", items::ungroup));
        }
        if item.rect.is_some() && items::can_group(s, path, None) {
            let multiple = marks_active(s) && s.sources.marked.contains(path);
            commands.push(action(
                "group",
                if multiple {
                    "Group selected items"
                } else {
                    "New group from item"
                },
                |s, p| items::group(s, p, None),
            ));
            let parent = items::parent(path);
            let siblings = item_at(s, parent).map_or(&scene.items, |i| &i.children);
            for sibling in siblings
                .iter()
                .filter(|i| group(i) && i.rect.is_some() && !i.locked)
            {
                let Some(id) = sibling.key() else { continue };
                let other = items::path_in(parent, id);
                if other == *path || (multiple && s.sources.marked.contains(&other)) {
                    continue;
                }
                let target = id.to_owned();
                let label = format!("Move to {}", model::item_label(setup, sibling));
                commands.push(action(&format!("into:{id}"), &label, move |s, p| {
                    items::group(s, p, Some(&target))
                }));
            }
        }
        footer.push_child(kit::danger("sources:action:remove", "Remove…", |s| {
            if !same_scene(s) {
                return;
            }
            let path = s.arg.clone();
            s.close_dialog();
            items::remove(s, &path);
        }));
        footer.push_child(rune::el().grow(1.));
    }
    commands.push(action("add", "Add source…", |s, _| add(s)));
    if s.sources.clipboard.is_some() {
        commands.push(action("paste", "Paste reference", |s, _| {
            items::paste(s, None, false)
        }));
        commands.push(action("paste-copy", "Paste duplicate", |s, _| {
            items::paste(s, None, true)
        }));
    }
    let height = (commands.len().div_ceil(2) as f32 * 34.).min((s.height - 158.).max(90.));
    let mut body = col()
        .w_full()
        .h(height)
        .key("sources:actions:list")
        .scroll(Default::default());
    let mut commands = commands.into_iter();
    while let Some(first) = commands.next() {
        let mut line = row().w_full().h(34.).items_center().gap(6.).child(first);
        if let Some(second) = commands.next() {
            line.push_child(second);
        }
        body.push_child(line);
    }
    footer.push_child(kit::quiet(
        "sources:action:cancel",
        "Cancel",
        App::close_dialog,
    ));
    kit::sheet(&heading, (s.width - 40.).clamp(326., 416.), body, footer)
}
