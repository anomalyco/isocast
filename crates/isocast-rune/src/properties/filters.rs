//! Filter lists merge by id (by kind for older, unnamed filters). Only a
//! reorder needs to remove and reinsert the surviving entries.
use rune::{El, col, el, row};
use serde_json::{Value, json};

use super::{State, Then, apply, changes, choice, fields, form, line, schema, scroll, vst3};
use crate::{App, kit, model};

const VIDEO: &str = "filters";
pub(super) const AUDIO: &str = "audio_filters";
pub(super) const LISTS: [&str; 2] = [VIDEO, AUDIO];

pub(super) struct Selection {
    pub list: &'static str,
    pub key: String,
    fields: Vec<schema::Field>,
}

fn def(list: &str) -> &'static str {
    if list == AUDIO {
        "AudioFilter"
    } else {
        "Filter"
    }
}

pub(super) fn key(f: &Value) -> &str {
    f["id"].as_str().or(f["kind"].as_str()).unwrap_or_default()
}

fn name(f: &Value) -> String {
    vst3::name(f).map_or_else(
        || schema::humanize(&key(f).replace('-', "_")),
        str::to_owned,
    )
}

fn chain(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn find<'a>(p: &'a State, list: &str, id: &str) -> Option<&'a Value> {
    chain(&p.source[list]).iter().find(|f| key(f) == id)
}

fn label(p: &State, list: &'static str, filter: &Value) -> String {
    p.renames
        .get(&(list, key(filter).to_owned()))
        .cloned()
        .unwrap_or_else(|| name(filter))
}

// Names are filter ids. Keep the original id for controls (and focus)
// while typing, then replace the filter in the same position on Apply.
pub(super) fn rename(p: &State, draft: &mut Value) -> Result<(), String> {
    for ((list, old), name) in &p.renames {
        if !name.chars().any(|c| c.is_ascii_alphanumeric()) {
            return Err("A filter name needs at least one letter or number.".into());
        }
        let Some(items) = draft[*list].as_array_mut() else {
            continue;
        };
        let Some(i) = items.iter().position(|f| key(f) == old.as_str()) else {
            continue;
        };
        let id = model::new_id(
            name.trim(),
            items.iter().map(key).filter(|k| *k != old.as_str()),
        );
        items[i]["id"] = json!(id);
    }
    Ok(())
}

pub(super) fn selection_after_reload(
    p: &State,
    current: Option<&Value>,
) -> Option<(&'static str, String)> {
    let sel = p.filter.as_ref()?;
    let list = sel.list;
    let id = if p.renames.contains_key(&(list, sel.key.clone())) {
        let at = chain(&p.source[list])
            .iter()
            .position(|f| key(f) == sel.key)?;
        key(current?.get(list)?.get(at)?).to_owned()
    } else {
        sel.key.clone()
    };
    Some((list, id))
}

pub(super) fn selected_mut(p: &mut State) -> Option<&mut Value> {
    let selected = p.filter.as_ref()?;
    p.source[selected.list]
        .as_array_mut()?
        .iter_mut()
        .find(|f| key(f) == selected.key)
}

pub(super) fn patch(before: &Value, after: &Value) -> Value {
    let old = chain(before);
    let new = chain(after);
    let existed = |f: &&Value| old.iter().any(|o| key(o) == key(f));
    let kept = |f: &&Value| new.iter().any(|n| key(n) == key(f));
    let in_order = old
        .iter()
        .filter(kept)
        .chain(new.iter().filter(|f| !existed(f)))
        .map(|f| (&f["id"], &f["kind"]))
        .eq(new.iter().map(|f| (&f["id"], &f["kind"])));
    let mut patch = Vec::new();
    for filter in old.iter().filter(|f| !in_order || !kept(f)) {
        patch.push(if let Some(id) = filter.get("id") {
            json!({ "id": id, "remove": true })
        } else {
            json!({ "kind": filter["kind"], "remove": true })
        });
    }
    for filter in new {
        if in_order && let Some(previous) = old.iter().find(|f| key(f) == key(filter)) {
            let mut update = changes(previous, filter);
            vst3::separate(previous, filter, &mut update);
            if !update.is_empty() {
                let field = if previous["id"].is_string() {
                    "id"
                } else {
                    "kind"
                };
                update.insert(field.into(), previous[field].clone());
                patch.push(Value::Object(update));
            }
        } else {
            patch.push(filter.clone());
        }
    }
    Value::Array(patch)
}

fn selection(list: &'static str, f: &Value) -> Selection {
    Selection {
        list,
        key: key(f).to_owned(),
        fields: schema::kind_fields(def(list), f["kind"].as_str().unwrap_or_default()),
    }
}

pub(super) fn first(p: &State) -> Option<Selection> {
    LISTS
        .into_iter()
        .find_map(|list| chain(&p.source[list]).first().map(|f| selection(list, f)))
}

pub(super) fn select(p: &mut State, list: &'static str, id: &str) {
    if let Some(f) = find(p, list, id) {
        p.filter = Some(selection(list, f));
        p.menu.clear();
    }
}

fn insert(p: &mut State, list: &'static str, mut filter: Value, after: Option<usize>) {
    let taken: Vec<_> = chain(&p.source[list])
        .iter()
        .map(|f| key(f).replace('_', "-"))
        .collect();
    let id = model::new_id(key(&filter), taken.iter().map(String::as_str));
    filter["id"] = json!(id);
    p.filter = Some(selection(list, &filter));
    if !p.source[list].is_array() {
        p.source[list] = json!([]);
    }
    if let Some(chain) = p.source[list].as_array_mut() {
        let index = after.map_or(chain.len(), |i| (i + 1).min(chain.len()));
        chain.insert(index, filter);
    }
    p.menu.clear();
}

fn remove(p: &mut State) {
    p.discard_inputs(&p.scope());
    let Some(selected) = p.filter.take() else {
        return;
    };
    p.renames.remove(&(selected.list, selected.key.clone()));
    if let Some(items) = p.source[selected.list].as_array_mut()
        && let Some(at) = items.iter().position(|f| key(f) == selected.key)
    {
        items.remove(at);
        if let Some(next) = items.get(at).or_else(|| items.last()) {
            p.filter = Some(selection(selected.list, next));
            return;
        }
        if p.original.get(selected.list).is_none()
            && let Some(src) = p.source.as_object_mut()
        {
            src.remove(selected.list);
        }
    }
    p.filter = first(p);
}

fn move_by(p: &mut State, distance: isize) {
    let Some(selected) = &p.filter else { return };
    if let Some(items) = p.source[selected.list].as_array_mut()
        && let Some(at) = items.iter().position(|f| key(f) == selected.key)
        && let Some(next) = at.checked_add_signed(distance).filter(|i| *i < items.len())
    {
        items.swap(at, next);
    }
}

pub(super) fn defaults(p: &mut State) {
    if let Some(f) = selected_mut(p).and_then(Value::as_object_mut) {
        let hosts = f.get("kind").is_some_and(|kind| kind == vst3::KIND);
        f.retain(|k, _| {
            matches!(
                k.as_str(),
                "id" | "kind" | "enabled" | "path" | "mask_source" | "mask_scene"
            ) || (hosts && vst3::PLUGIN.contains(&k.as_str()))
        });
    }
}

fn list_view(s: &App, list: &'static str, allowed: bool) -> El {
    let p = &s.properties;
    let items = chain(&p.source[list]);
    let heading = if list == AUDIO {
        "Audio Filters"
    } else {
        "Effect Filters"
    };
    let mut header = row()
        .w_full()
        .h(32.)
        .center_y()
        .px(9.)
        .fill(kit::header())
        .child(kit::title(heading))
        .child(el().grow(1.));
    if allowed && p.clipboard.as_ref().is_some_and(|(from, _)| *from == list) {
        header = header.child(kit::quiet(
            format!("properties/{list}/paste"),
            "Paste",
            move |s| {
                if let Some((_, f)) = s.properties.clipboard.clone() {
                    insert(&mut s.properties, list, f, None);
                }
            },
        ));
    }
    let mut view = col().w_full().gap(2.).child(header);
    for f in items {
        let id = key(f).to_owned();
        let active = p
            .filter
            .as_ref()
            .is_some_and(|sel| sel.list == list && sel.key == id);
        let name = label(p, list, f);
        let label = row()
            .key(format!("properties/{list}/{id}"))
            .role("option")
            .checked(active)
            .label(&name)
            .tab_always(true)
            .focus_ring(2., 1., kit::accent())
            .press_on_return()
            .cursor(rune::Cursor::Pointer)
            .focusable(true)
            .center_y()
            .grow(1.)
            .min_w(0.)
            .flex_basis(0.)
            .px(9.)
            .h(30.)
            .child(
                kit::label(&name)
                    .shrink()
                    .truncate()
                    .help_when_truncated(name)
                    .color(if active { kit::accent() } else { kit::ink() }),
            )
            .on_press(move |s: &mut App| select(&mut s.properties, list, &id));
        let id = key(f).to_owned();
        let on = f["enabled"] != false;
        view = view.child(
            row()
                .w_full()
                .center_y()
                .pr(6.)
                .fill(if active {
                    kit::selected()
                } else {
                    kit::inset()
                })
                .hover_fill(kit::hover())
                .child(label)
                .child(kit::icon(
                    format!("properties/{list}/{id}/toggle"),
                    if on { "eye" } else { "eye-off" },
                    if on {
                        "Disable filter"
                    } else {
                        "Enable filter"
                    },
                    move |s| {
                        if let Some(filters) = s.properties.source[list].as_array_mut()
                            && let Some(item) = filters.iter_mut().find(|f| key(f) == id)
                        {
                            item["enabled"] = json!(!on);
                        }
                    },
                )),
        );
    }
    if allowed {
        let key = format!("add-{list}");
        let options = schema::kinds_of(def(list))
            .into_iter()
            .map(|kind| (json!(kind), schema::humanize(&kind)))
            .collect();
        view = view.child(col().padding(6.).child(choice(
            s,
            &key,
            "Add filter",
            &json!("Add filter…"),
            options,
            move |s, kind| insert(&mut s.properties, list, json!({"kind": kind}), None),
        )));
    }
    view
}

pub(super) fn editor(s: &App) -> El {
    let p = &s.properties;
    let mut lists = col().gap(8.);
    for (list, allowed) in [(VIDEO, p.video), (AUDIO, p.has_audio())] {
        if allowed || !chain(&p.source[list]).is_empty() {
            lists = lists.child(list_view(s, list, allowed));
        }
    }
    let mut detail = form();
    if let Some(sel) = &p.filter
        && let Some(f) = find(p, sel.list, &sel.key)
    {
        let items = chain(&p.source[sel.list]);
        let mut tools = row()
            .center_y()
            .w_full()
            .gap(4.)
            .child(
                kit::title(schema::humanize(f["kind"].as_str().unwrap_or_default()))
                    .truncate()
                    .shrink(),
            )
            .child(el().grow(1.));
        if items.first() != Some(f) {
            tools = tools.child(kit::icon(
                "properties/filter/up",
                "chevron-up",
                "Move filter up",
                |s| move_by(&mut s.properties, -1),
            ));
        }
        if items.last() != Some(f) {
            tools = tools.child(kit::icon(
                "properties/filter/down",
                "chevron-down",
                "Move filter down",
                |s| move_by(&mut s.properties, 1),
            ));
        }
        let list = sel.list;
        if f["kind"] == "shape_mask"
            && f["enabled"] != false
            && crate::canvas::shows(s, &s.arg)
            && let Some(at) = items.iter().position(|item| item == f)
        {
            tools = tools.child(kit::quiet(
                "properties/filter/on-picture",
                "Edit on Picture",
                move |s| apply(s, Then::EditMask(at)),
            ));
        }
        tools = tools
            .child(kit::quiet(
                "properties/filter/duplicate",
                "Duplicate",
                move |s| {
                    let p = &mut s.properties;
                    let Some(sel) = &p.filter else { return };
                    let items = chain(&p.source[list]);
                    if let Some(at) = items.iter().position(|f| key(f) == sel.key) {
                        let copy = items[at].clone();
                        insert(p, list, copy, Some(at));
                    }
                },
            ))
            .child(kit::icon(
                "properties/filter/copy",
                "copy",
                "Copy filter",
                move |s| {
                    if let Some(f) = selected_mut(&mut s.properties).cloned() {
                        s.properties.clipboard = Some((list, f));
                        s.toast("Filter copied");
                    }
                },
            ))
            .child(kit::icon(
                "properties/filter/remove",
                "trash",
                "Remove filter",
                |s| remove(&mut s.properties),
            ));
        let identity = (list, sel.key.clone());
        let initial = name(f);
        let field = kit::field(
            format!("{}name", p.scope()),
            &label(p, list, f),
            "Filter name",
            move |s, value| {
                let p = &mut s.properties;
                p.error.clear();
                if value == initial {
                    p.renames.remove(&identity);
                } else {
                    p.renames.insert(identity.clone(), value);
                }
            },
        )
        .label("Filter name");
        detail = detail
            .child(tools)
            .child(line("Name", row().child(field)))
            .child(kit::toggle(
                "properties/filter/enabled",
                "Enabled",
                f["enabled"] != false,
                |s| {
                    if let Some(f) = selected_mut(&mut s.properties) {
                        f["enabled"] = json!(f["enabled"] == false);
                    }
                },
            ));
        detail = if f["kind"] == vst3::KIND {
            vst3::editor(s, detail, f, &sel.fields)
        } else {
            fields::append(s, detail, f, &sel.fields)
        };
    } else {
        detail = detail.child(kit::muted("Add a filter to edit its settings."));
    }
    row()
        .grow(1.)
        .flex_basis(0.)
        .min_h(0.)
        .w_full()
        .child(
            scroll("properties/chains", lists)
                .grow(0.)
                .flex_basis((s.width * 0.27).clamp(158., 220.))
                .fill(kit::inset()),
        )
        .child(el().w(1.).fill(kit::line()))
        .child(scroll(format!("{}form", p.scope()), detail))
}
