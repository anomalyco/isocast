//! Scene item edits. Keep the original JSON for structural changes: serializing
//! the typed setup would materialize defaults and alter unrelated settings.
use super::{current, finish, item_at, selected};
use crate::{App, model};
use isocast_protocol::{Rect, SceneItem, Setup, change::merge_patch};
use serde_json::{Value, json};

pub(super) fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(p, _)| p)
}

pub(super) fn path_in(parent: &str, key: &str) -> String {
    if parent.is_empty() {
        key.to_owned()
    } else {
        format!("{parent}/{key}")
    }
}

fn key(item: &Value) -> Option<&str> {
    item["id"]
        .as_str()
        .or(item["source"].as_str())
        .or(item["scene"].as_str())
}

fn roots(s: &App) -> Option<&[Value]> {
    let (_, scene) = current(s)?;
    let raw = s.session.canvas_json()?["scenes"]
        .as_array()?
        .iter()
        .find(|sc| sc["id"] == scene.id)?;
    Some(raw["items"].as_array().map_or(&[], Vec::as_slice))
}

fn list<'a>(s: &'a App, path: &str) -> Option<&'a [Value]> {
    let mut level = roots(s)?;
    for id in model::path_keys(path) {
        let parent = level.iter().find(|v| key(v) == Some(id))?;
        level = parent["children"].as_array().map_or(&[], Vec::as_slice);
    }
    Some(level)
}

fn index(items: &[Value], path: &str) -> Option<usize> {
    let id = path.rsplit('/').next()?;
    items.iter().position(|v| key(v) == Some(id))
}

// Keyed lists merge by id, so moving a layer requires removing it before
// inserting it at its new position. An anonymous box makes its list a plain
// replacement instead. Preserve the other boxes in either case.
fn replace(old: &[Value], next: Vec<Value>) -> Vec<Value> {
    if old.iter().chain(&next).any(|v| key(v).is_none()) {
        return next;
    }
    old.iter()
        .map(|v| json!({"id":key(v), "remove":true}))
        .chain(next)
        .collect()
}

fn change_list(
    s: &App,
    path: &str,
    mutate: impl FnOnce(&mut Vec<Value>) -> Option<()>,
) -> Option<Value> {
    let (_, scene) = current(s)?;
    let mut parents = Vec::new();
    let mut old = roots(s)?;
    for id in model::path_keys(path) {
        let at = old.iter().position(|v| key(v) == Some(id))?;
        parents.push((old, at));
        old = old[at]["children"].as_array().map_or(&[], Vec::as_slice);
    }
    let mut next = old.to_vec();
    mutate(&mut next)?;
    let mut patch = replace(old, next);
    for (siblings, at) in parents.into_iter().rev() {
        let parent = &siblings[at];
        if siblings.iter().all(|i| key(i).is_some()) {
            let field = ["id", "source", "scene"]
                .into_iter()
                .find(|field| parent[*field].is_string())?;
            patch = vec![json!({(field):parent[field], "children":patch})];
        } else {
            let mut full = siblings.to_vec();
            full[at] = merge_patch(parent, &json!({"children":patch}));
            patch = full;
        }
    }
    Some(json!({"scenes":[{"id":scene.id, "items":patch}]}))
}

pub(super) fn patch(s: &App, path: &str, fields: Value) -> Option<Value> {
    let (_, scene) = current(s)?;
    let chain = model::item_chain(scene, path)?;
    let mut siblings = &scene.items;
    for item in &chain {
        if siblings.iter().any(|i| i.key().is_none()) {
            return change_list(s, parent(path), |items| {
                let i = index(items, path)?;
                if fields["remove"] == true {
                    items.remove(i);
                } else {
                    items[i] = merge_patch(&items[i], &fields);
                }
                Some(())
            });
        }
        siblings = &item.children;
    }
    Some(model::item_patch(&scene.id, &chain, fields))
}

pub(super) fn identify(s: &mut App, parent: &str, at: usize) {
    let id = model::new_id("Box", taken(s));
    let change = change_list(s, parent, |items| {
        let item = items.get_mut(at)?;
        if key(item).is_some() {
            return None;
        }
        item["id"] = json!(id);
        Some(())
    });
    if let Some(change) = change {
        finish(s, change, Some(path_in(parent, &id)), None);
    }
}

pub(super) fn clipped(item: &SceneItem) -> bool {
    item.layout.as_ref().and_then(|layout| layout.overflow)
        == Some(isocast_protocol::layout::Overflow::Hidden)
}

// A rect is shorthand for absolute layout. Only convert back when the
// layout contains exactly these pixel coordinates; preserve authored CSS.
pub(super) fn clip(s: &mut App, path: &str) {
    let Some(item) = item_at(s, path) else { return };
    let fields = if let Some(r) = item.rect {
        json!({"rect":null,"layout":{"position":"absolute","left":r.x,"top":r.y,
            "width":r.width,"height":r.height,"overflow":"hidden"}})
    } else if clipped(item) {
        let Some(raw) = raw_item(s, path) else { return };
        let layout = &raw["layout"];
        let rect = json!({"x":layout["left"],"y":layout["top"],"width":layout["width"],"height":layout["height"]});
        if layout["position"] == "absolute"
            && layout.as_object().is_some_and(|obj| obj.len() == 6)
            && serde_json::from_value::<Rect>(rect.clone())
                .is_ok_and(|r| r.width > 0 && r.height > 0)
        {
            json!({"layout":null,"rect":rect})
        } else {
            json!({"layout":{"overflow":null}})
        }
    } else {
        json!({"layout":{"overflow":"hidden"}})
    };
    if let Some(change) = patch(s, path, fields) {
        s.edit(change);
    }
}

pub(super) fn toggle(s: &mut App, path: &str, field: &str) {
    let Some(item) = item_at(s, path) else { return };
    let on = match field {
        "visible" => item.visible,
        "locked" => item.locked,
        _ => return,
    };
    if let Some(change) = patch(s, path, json!({(field): !on})) {
        s.edit(change);
    }
}

pub(super) fn append(s: &App, path: &str, item: Value) -> Option<Value> {
    let (_, scene) = current(s)?;
    if path.is_empty() && scene.items.iter().all(|i| i.key().is_some()) {
        Some(json!({"scenes":[{"id":scene.id, "items":[item]}]}))
    } else {
        change_list(s, path, |items| {
            items.push(item);
            Some(())
        })
    }
}

pub(super) fn place(s: &App, path: &str) -> Option<(usize, usize)> {
    let items = list(s, parent(path))?;
    let back = index(items, path)?;
    Some((items.len() - 1 - back, items.len()))
}

pub(super) fn step(s: &mut App, path: &str, up: bool) {
    if let Some((from, _)) = place(s, path) {
        reorder(s, path, if up { from.saturating_sub(1) } else { from + 1 });
    }
}

pub(super) fn reorder(s: &mut App, path: &str, front_index: usize) {
    let change = change_list(s, parent(path), |items| {
        let from = index(items, path)?;
        let to = items.len().checked_sub(front_index + 1)?;
        if from == to {
            return None;
        }
        let layer = items.remove(from);
        items.insert(to, layer);
        Some(())
    });
    if let Some(change) = change {
        s.edit(change);
    }
}

fn uses(setup: &Setup, id: &str) -> usize {
    fn count(items: &[SceneItem], id: &str) -> usize {
        items
            .iter()
            .map(|i| usize::from(i.source.as_deref() == Some(id)) + count(&i.children, id))
            .sum()
    }
    setup
        .scenes
        .iter()
        .map(|sc| {
            count(&sc.items, id)
                + sc.vertical
                    .iter()
                    .chain(sc.canvases.values())
                    .map(|layout| count(&layout.items, id))
                    .sum::<usize>()
        })
        .sum()
}

fn last_source<'a>(s: &'a App, path: &str) -> Option<&'a str> {
    let setup = s.session.setup.as_deref()?;
    let id = item_at(s, path)?.source.as_deref()?;
    (s.session.edit_canvas().is_main()
        && setup.source(id)?.kind.has_video()
        && uses(setup, id) == 1)
        .then_some(id)
}

// The last video placement takes its source with it. Drop its mixer and ISO
// routes in the same edit. An omitted ISO audio list means "use own audio".
fn remove_source(setup: &Setup, id: &str, change: &mut Value) {
    change["sources"] = json!([{"id":id, "remove":true}]);
    let recording = &setup.recording;
    let exclude = |list: &[String]| -> Value {
        Value::Array(list.iter().filter(|v| *v != id).map(|v| json!(v)).collect())
    };
    if recording.program.audio.iter().any(|v| v == id) {
        change["recording"]["program"]["audio"] = exclude(&recording.program.audio);
    }
    let iso = &recording.iso;
    if iso.sources.iter().any(|v| v == id) {
        change["recording"]["iso"]["sources"] = exclude(&iso.sources);
    }
    if let Some(list) = &iso.audio
        && list.iter().any(|v| v == id)
    {
        change["recording"]["iso"]["audio"] = exclude(list);
    }
    for (source, list) in &iso.source_audio {
        if source == id {
            change["recording"]["iso"]["source_audio"][source] = Value::Null;
        } else if list.iter().any(|v| v == id) {
            change["recording"]["iso"]["source_audio"][source] = exclude(list);
        }
    }
}

pub(super) fn remove(s: &mut App, path: &str) {
    let Some((setup, scene)) = current(s) else {
        return;
    };
    let Some(item) = item_at(s, path) else { return };
    let name = model::item_label(setup, item);
    let scene_id = scene.id.clone();
    let canvas = s.session.edit_canvas();
    let path = path.to_owned();
    let body = if last_source(s, &path).is_some() {
        "This is its last use. The source and its recording routes will also be removed."
    } else if !item.children.is_empty() {
        "This also removes the items inside it from this scene."
    } else {
        "Remove this item from the scene?"
    };
    s.confirm(format!("Remove “{name}”?"), body, move |s| {
        if s.session.editing_scene().as_ref() != Some(&scene_id)
            || s.session.edit_canvas() != canvas
        {
            return;
        }
        let Some(mut change) = patch(s, &path, json!({"remove":true})) else {
            return;
        };
        if let (Some(setup), Some(id)) = (s.session.setup.as_deref(), last_source(s, &path)) {
            remove_source(setup, id, &mut change);
        }
        if selected(s) == Some(path.as_str()) {
            s.select("");
        }
        s.sources.marked.clear();
        s.edit(change);
    });
}

pub(super) fn rename(s: &App, path: &str, name: &str) -> Option<(Value, String)> {
    if let Some((list, id)) = &s.sources.named {
        // Whichever scene is edited by now.
        let setup = s.session.edited_setup()?;
        match *list {
            "sources" => setup.source(id).map(|_| ())?,
            _ => model::find_scene(setup, id).map(|_| ())?,
        }
        return Some((json!({*list: [{"id": id, "name": name}]}), path.to_owned()));
    }
    let item = item_at(s, path)?;
    // Groups and inline content have no name field; the model displays
    // the words of their key. Replace in place rather than appending.
    let id = model::new_id(
        name,
        taken(s).into_iter().filter(|k| *k != model::key(item)),
    );
    let update = change_list(s, parent(path), |items| {
        let i = index(items, path)?;
        items[i]["id"] = json!(id);
        Some(())
    })?;
    Some((update, path_in(parent(path), &id)))
}

pub(super) fn item_keys(scene: &isocast_protocol::Scene) -> Vec<&str> {
    fn walk<'a>(items: &'a [SceneItem], keys: &mut Vec<&'a str>) {
        for item in items {
            if let Some(k) = item.key() {
                keys.push(k);
            }
            walk(&item.children, keys);
        }
    }
    let mut keys = Vec::new();
    walk(&scene.items, &mut keys);
    keys
}

pub(super) fn taken(s: &App) -> Vec<&str> {
    let Some((setup, scene)) = current(s) else {
        return Vec::new();
    };
    let mut keys = model::taken_ids(setup);
    keys.extend(item_keys(scene));
    keys
}

fn raw_item(s: &App, path: &str) -> Option<Value> {
    let items = list(s, parent(path))?;
    Some(items[index(items, path)?].clone())
}

pub(super) fn copy(s: &mut App, path: &str) {
    if let Some(layer) = raw_item(s, path) {
        s.sources.clipboard = Some(layer);
    }
}

// Keys are unique across a scene, including the descendants of a copied
// group. Preserve each source/scene reference when assigning fresh ids.
fn rekey(item: &mut Value, keys: &mut Vec<String>) {
    if let Some(k) = key(item) {
        let id = model::new_id(k, keys.iter().map(String::as_str));
        if id != k {
            item["id"] = json!(id);
        }
        keys.push(id);
    }
    if let Some(children) = item.get_mut("children").and_then(Value::as_array_mut) {
        for child in children {
            rekey(child, keys);
        }
    }
}

pub(super) fn paste(s: &mut App, path: Option<&str>, duplicate: bool) {
    let Some((setup, _)) = current(s) else { return };
    let mut layer = match path {
        Some(path) => raw_item(s, path),
        None => s.sources.clipboard.clone(),
    };
    let Some(ref mut layer) = layer else {
        s.toast("Copy a source first.");
        return;
    };
    let target = path.map_or("", parent);
    let mut keys: Vec<String> = taken(s).into_iter().map(str::to_owned).collect();
    let mut source_copy = None;
    let mut audio = None;
    if duplicate && let Some(id) = layer["source"].as_str() {
        let Some(source) = model::find_source(setup, id) else {
            s.error("The copied source was removed.");
            return;
        };
        let Some(mut copy) = s
            .session
            .setup_json()
            .and_then(|v| v["sources"].as_array())
            .and_then(|sources| sources.iter().find(|v| v["id"] == id))
            .cloned()
        else {
            return;
        };
        let name = model::next_name(
            model::source_name(source),
            setup.sources.iter().map(model::source_name),
        );
        let new_id = model::new_id(&name, keys.iter().map(String::as_str));
        copy["name"] = json!(name);
        copy["id"] = json!(new_id);
        if setup.recording.program.audio.iter().any(|v| v == id) {
            let mut mix = setup.recording.program.audio.clone();
            mix.push(new_id.clone());
            audio = Some(mix);
        }
        source_copy = Some(copy);
        layer["source"] = json!(new_id);
        if let Some(map) = layer.as_object_mut() {
            map.remove("id");
        }
    }
    rekey(layer, &mut keys);
    let Some(id) = key(layer) else { return };
    let selection = path_in(target, id);
    let Some(mut change) = append(s, target, layer.take()) else {
        return;
    };
    if let Some(copy) = source_copy {
        change["sources"] = json!([copy]);
    }
    if let Some(audio) = audio {
        change["recording"] = json!({"program":{"audio":audio}});
    }
    finish(s, change, Some(selection), None);
}

fn rect(item: &Value) -> Option<Rect> {
    serde_json::from_value(item["rect"].clone()).ok()
}

fn offset(item: &mut Value, dx: i64, dy: i64) -> Option<()> {
    let mut r = rect(item)?;
    r.x = i32::try_from(i64::from(r.x) + dx).ok()?;
    r.y = i32::try_from(i64::from(r.y) + dy).ok()?;
    item["rect"] = json!(r);
    Some(())
}

pub(super) fn unlocked(s: &App, path: &str) -> bool {
    current(s)
        .and_then(|(_, scene)| model::item_chain(scene, path))
        .is_some_and(|chain| chain.iter().all(|i| !i.locked))
}

fn group_members<'a>(s: &'a App, path: &'a str) -> Vec<&'a str> {
    let at = parent(path);
    let mut members = vec![path];
    if super::marks_active(s) && s.sources.marked.iter().any(|v| v == path) {
        for marked in &s.sources.marked {
            if marked != path && parent(marked) == at {
                members.push(marked);
            }
        }
    }
    members
}

pub(super) fn can_group(s: &App, path: &str, into: Option<&str>) -> bool {
    let at = parent(path);
    group_members(s, path).into_iter().all(|m| unlocked(s, m))
        && into.is_none_or(|id| unlocked(s, &path_in(at, id)))
}

// Siblings move as one edit. Their new parent occupies the frontmost
// member's slot; rects are in parent pixels, not canvas coordinates.
pub(super) fn group(s: &mut App, path: &str, into: Option<&str>) {
    if !can_group(s, path, into) {
        s.error("Unlock the item and its group before grouping.");
        return;
    }
    let at = parent(path);
    let members = group_members(s, path);
    let id = into.map_or_else(|| model::new_id("Group", taken(s)), str::to_owned);
    let mut paths = members
        .iter()
        .filter_map(|p| p.rsplit('/').next())
        .collect::<Vec<_>>();
    if paths.contains(&id.as_str()) {
        return;
    }
    let change = change_list(s, at, |items| {
        let mut group = if into.is_some() {
            items[index(items, &id)?].clone()
        } else {
            json!({"id": id})
        };
        let mut children = group["children"].as_array().cloned().unwrap_or_default();
        if !children.is_empty() {
            let r = rect(&group)?;
            for child in &mut children {
                offset(child, r.x.into(), r.y.into())?;
            }
        }
        let mut slot = 0;
        let mut keep = Vec::new();
        for item in items.drain(..) {
            if key(&item) == Some(id.as_str()) {
                slot = keep.len();
            } else if let Some(i) = paths.iter().position(|k| Some(*k) == key(&item)) {
                paths.remove(i);
                children.push(item);
                if into.is_none() {
                    slot = keep.len();
                }
            } else {
                keep.push(item);
            }
        }
        if !paths.is_empty() {
            return None;
        }
        let rects = children.iter().map(rect).collect::<Option<Vec<_>>>()?;
        let x = rects.iter().map(|r| r.x).min()?;
        let y = rects.iter().map(|r| r.y).min()?;
        let right = rects
            .iter()
            .map(|r| i64::from(r.x) + i64::from(r.width))
            .max()?;
        let bottom = rects
            .iter()
            .map(|r| i64::from(r.y) + i64::from(r.height))
            .max()?;
        for child in &mut children {
            offset(child, -i64::from(x), -i64::from(y))?;
        }
        group["rect"] = json!(Rect {
            x,
            y,
            width: u32::try_from(right - i64::from(x)).ok()?,
            height: u32::try_from(bottom - i64::from(y)).ok()?
        });
        group["children"] = Value::Array(children);
        keep.insert(slot, group);
        *items = keep;
        Some(())
    });
    if let Some(change) = change {
        let path = path_in(at, &id);
        super::expand(s, &path);
        finish(s, change, Some(path), None);
    } else {
        s.error("Group items placed by a rectangle in the same list.");
    }
}

pub(super) fn ungroup(s: &mut App, path: &str) {
    if !unlocked(s, path) {
        s.error("Unlock the group before ungrouping it.");
        return;
    }
    let change = change_list(s, parent(path), |items| {
        let i = index(items, path)?;
        let group = items.remove(i);
        if !group["source"].is_null() || !group["scene"].is_null() || !group["content"].is_null() {
            return None;
        }
        let hidden = group["visible"] == false;
        let r = rect(&group)?;
        let mut children = group["children"].as_array()?.clone();
        for child in &mut children {
            offset(child, r.x.into(), r.y.into())?;
            if hidden {
                child["visible"] = json!(false);
            }
        }
        items.splice(i..i, children);
        Some(())
    });
    if let Some(change) = change {
        finish(s, change, Some(parent(path).to_owned()), None);
    } else {
        s.error("Ungroup requires items placed by a rectangle.");
    }
}
