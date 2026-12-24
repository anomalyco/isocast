//! The apps a display source leaves out of its picture. Hiding one is part of
//! the draft's patch. Showing one again is a call of its own, which works on
//! air too: the engine refuses it from anything but a person's choice.
use isocast_protocol::api::{HiddenApps, HideAppParams, Method, UnhideAppParams};
use isocast_protocol::devices::Devices;
use isocast_protocol::hello::EngineOs;
use rune::{El, FileDialogOptions, Tx, row};
use serde_json::{Value, json};

use super::{Options, State, choice, fields::write, line};
use crate::{App, engine, kit};

pub(super) const FIELD: &str = "hidden_apps";

fn list(source: &Value) -> &[Value] {
    source[FIELD].as_array().map_or(&[], Vec::as_slice)
}

/// Bundle ids are the same whatever their case.
fn same(a: &Value, b: &Value) -> bool {
    match (a["id"].as_str(), b["id"].as_str()) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => a == b,
    }
}

fn missing<'a>(from: &'a [Value], there: &'a [Value]) -> impl Iterator<Item = &'a Value> {
    from.iter()
        .filter(|app| !there.iter().any(|other| same(app, other)))
}

/// What the draft hides that the source doesn't yet, for its patch. An app
/// chosen as a file has no id here: the engine reads it.
pub(super) fn added(original: &Value, draft: &Value) -> Vec<Value> {
    missing(list(draft), list(original))
        .filter(|app| app["id"].is_string())
        .cloned()
        .collect()
}

/// The calls that do the rest of what the draft changes.
pub(super) fn calls(p: &State, source: &str) -> Vec<Method> {
    let (before, after) = (list(&p.original), list(&p.source));
    let source = || Some(source.to_owned());
    let files = after.iter().filter_map(|app| app["path"].as_str());
    let hide = files.map(|path| {
        Method::HideApp(HideAppParams {
            app: path.to_owned(),
            source: source(),
        })
    });
    let shown = missing(before, after).filter_map(|app| app["id"].as_str());
    let show = shown.map(|id| {
        Method::UnhideApp(UnhideAppParams {
            app: id.to_owned(),
            source: source(),
        })
    });
    hide.chain(show).collect()
}

pub(super) enum Step {
    Hide(String),
    Unhide(String),
}

pub(super) fn step(method: &Method) -> Option<Step> {
    match method {
        Method::HideApp(params) => Some(Step::Hide(params.app.clone())),
        Method::UnhideApp(params) => Some(Step::Unhide(params.app.clone())),
        _ => None,
    }
}

fn put(source: &mut Value, apps: &[Value]) {
    if apps.is_empty() {
        if let Some(obj) = source.as_object_mut() {
            obj.remove(FIELD);
        }
    } else {
        source[FIELD] = Value::Array(apps.to_vec());
    }
}

/// Replace only the draft's `hidden_apps` field (preserving pending picks and
/// removals after a setup patch lands).
pub(super) fn put_draft(p: &mut State, apps: Option<Value>) {
    let items = apps
        .as_ref()
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    put(&mut p.source, items);
}

/// The source's list after one call, updating only the finished entry in the
/// open draft so a later failure in the same queue keeps pending edits.
pub(super) fn answered(p: &mut State, source: &str, step: Option<&Step>, answer: Value) {
    let Ok(answer) = serde_json::from_value::<HiddenApps>(answer) else {
        return;
    };
    let Some(now) = answer.sources.into_iter().find(|s| s.source == source) else {
        return;
    };
    let after: Vec<Value> = now.hidden_apps.into_iter().map(|app| json!(app)).collect();
    let before = list(&p.original).to_vec();
    put(&mut p.original, &after);
    let mut draft = list(&p.source).to_vec();
    match step {
        Some(Step::Hide(path)) => {
            let added: Vec<Value> = missing(&after, &before).cloned().collect();
            let mut at = match draft
                .iter()
                .position(|app| app["path"].as_str() == Some(path.as_str()))
            {
                Some(i) => {
                    draft.remove(i);
                    i
                }
                None => draft.len(),
            };
            for app in added {
                if !draft.iter().any(|other| same(&app, other)) {
                    draft.insert(at, app);
                    at += 1;
                }
            }
        }
        Some(Step::Unhide(id)) => {
            draft.retain(|app| {
                !app["id"]
                    .as_str()
                    .is_some_and(|other| other.eq_ignore_ascii_case(id))
            });
        }
        None => return,
    }
    put(&mut p.source, &draft);
}

/// The source hides `apps` now, and the draft too.
pub(super) fn set(p: &mut State, apps: Value) {
    let items = apps.as_array().map_or(&[][..], Vec::as_slice);
    put(&mut p.original, items);
    put(&mut p.source, items);
}

fn add(p: &mut State, app: Value) {
    let mut apps = list(&p.source).to_vec();
    if !apps.iter().any(|other| same(&app, other)) {
        apps.push(app);
        write(p, FIELD, Value::Array(apps));
    }
}

pub(super) fn control(s: &App, mut body: El, d: &Devices) -> El {
    if engine::os() != EngineOs::Macos {
        return body;
    }
    let apps = list(&s.properties.source);
    for (i, app) in apps.iter().enumerate() {
        let name = [&app["name"], &app["id"]]
            .into_iter()
            .filter_map(Value::as_str)
            .find(|name| !name.is_empty())
            .unwrap_or_default();
        let entry = row()
            .h(28.)
            .pl(9.)
            .center_y()
            .child(kit::label(name).grow(1.).truncate().shrink())
            .child(kit::icon(
                format!("properties/hidden/{i}"),
                "minus",
                format!("Show {name} again"),
                move |s| {
                    let mut apps = list(&s.properties.source).to_vec();
                    if i < apps.len() {
                        apps.remove(i);
                        write(&mut s.properties, FIELD, Value::Array(apps));
                    }
                },
            ));
        body = body.child(line(if i == 0 { "Hidden apps" } else { "" }, entry));
    }
    let running: Options = missing(&json!(d.apps).as_array().cloned().unwrap_or_default(), apps)
        .map(|app| (app.clone(), app["name"].as_str().unwrap_or_default().into()))
        .collect();
    let prompt = json!("Choose an app…");
    let mut pick = row().gap(8.).items_start().child(
        choice(s, "hide", "Hide an app", &prompt, running, |s, app| {
            add(&mut s.properties, app)
        })
        .grow(1.)
        .min_w(0.),
    );
    if engine::is_local() {
        pick = pick.child(other(s));
    }
    body.child(line(if apps.is_empty() { "Hide apps" } else { "" }, pick))
}

/// One that isn't running, from the engine's own disk.
fn other(s: &App) -> El {
    let generation = s.properties.generation;
    kit::button("properties/hidden/other", "Other…", |_| {}).on_press(
        move |_: &mut App, tx: &mut Tx| {
            let options = FileDialogOptions {
                title: "Hide an app".into(),
                directory: Some("/Applications".into()),
                ..Default::default()
            };
            tx.open_file(options, move |s: &mut App, result, _| {
                let p = &mut s.properties;
                if s.dialog != "properties" || p.saving || p.generation != generation {
                    return;
                }
                match result {
                    Ok(Some(path)) => {
                        let name = path.file_stem().unwrap_or_default().to_string_lossy();
                        add(p, json!({ "name": name, "path": path.to_string_lossy() }));
                    }
                    Ok(None) => {}
                    Err(e) => s.error(e.to_string()),
                }
            })
        },
    )
}
