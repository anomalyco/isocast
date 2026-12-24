//! Setup-wide scene transition, timing and properties.

use isocast_protocol::{MAX_TRANSITION_MS, Transition};
use rune::{El, FileDialogOptions, ScrollSpec, Tx, col, row};
use serde_json::{Value, json};

use super::{close_button, enabled, form_row, picker, ready, sheet, warning};
use crate::palette::Item;
use crate::{App, engine, kit};

const KINDS: &[(&str, &str)] = &[
    ("cut", "Cut"),
    ("fade", "Fade"),
    ("swipe", "Swipe"),
    ("slide", "Slide"),
    ("fade_to_color", "Fade to Color"),
    ("luma_wipe", "Luma Wipe"),
    ("stinger", "Stinger"),
    ("move", "Move"),
];

fn name(kind: &str) -> &str {
    KINDS
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or(kind, |(_, label)| *label)
}

fn kind(s: &App) -> &'static str {
    s.session
        .setup
        .as_ref()
        .map_or("cut", |setup| setup.transition.kind.label())
}

fn selected_preset(s: &App) -> Option<&str> {
    let setup = s.session.setup.as_ref()?;
    setup
        .transition_presets
        .iter()
        .find_map(|(name, preset)| (preset == &setup.transition).then_some(name.as_str()))
}

fn duration(s: &App) -> u32 {
    s.session
        .setup_json()
        .and_then(|v| v["transition"]["duration_ms"].as_u64())
        .unwrap_or(300) as u32
}

fn timed(s: &App) -> bool {
    !matches!(kind(s), "cut" | "stinger")
}

fn current(s: &App) -> Value {
    s.session
        .setup_json()
        .map(|v| v["transition"].clone())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({"kind":"cut"}))
}

// Merge-patch retains omitted keys. Remove fields no longer present, including
// nested fields when changing easing or matte modes.
fn patch(from: &Value, to: &Value) -> Value {
    let (Some(from), Some(to)) = (from.as_object(), to.as_object()) else {
        return to.clone();
    };
    // `merge_patch` strips non-envelope keys when `kind` changes, so send the
    // full target object to keep equal fields like `duration_ms` and `easing`.
    if matches!(
        (
            from.get("kind").and_then(Value::as_str),
            to.get("kind").and_then(Value::as_str),
        ),
        (Some(old), Some(new)) if old != new
    ) {
        return Value::Object(to.clone());
    }
    let mut out = json!({});
    for key in from.keys().filter(|k| !to.contains_key(*k)) {
        out[key] = Value::Null;
    }
    for (key, v) in to {
        if from.get(key) != Some(v) {
            out[key] = from.get(key).map_or_else(|| v.clone(), |old| patch(old, v));
        }
    }
    out
}

fn set_duration(s: &mut App, ms: u32) {
    let ms = ms.clamp(1, MAX_TRANSITION_MS);
    if ready(s) && timed(s) && ms != duration(s) {
        s.edit_live(json!({"transition":{"duration_ms":ms}}), "transition-ms");
    }
}

fn commit_duration(s: &mut App) {
    let Some((old_kind, old_ms, input)) = s.controls.duration.take() else {
        return;
    };
    if old_kind != kind(s) || old_ms != duration(s) {
        return;
    }
    match input.trim().parse::<u32>() {
        Ok(ms) if (1..=MAX_TRANSITION_MS).contains(&ms) => set_duration(s, ms),
        _ => s.error("Enter a duration from 1 to 10,000 ms."),
    }
}

fn duration_row(s: &App) -> El {
    let ms = duration(s);
    let shown = ms.to_string();
    let value = s
        .controls
        .duration
        .as_ref()
        .filter(|(k, old, _)| *k == kind(s) && *old == ms)
        .map_or(shown.as_str(), |(_, _, value)| value.as_str());
    let mut group = row()
        .gap(3.)
        .items_center()
        .h(30.)
        .child(kit::muted("Duration").grow(1.).min_w(48.))
        .child(
            kit::field("trans-ms", value, "ms", |s, value| {
                let (k, ms) = (kind(s), duration(s));
                s.controls.duration = Some((k, ms, value));
            })
            .w(49.)
            .px(4.)
            .label("Duration in milliseconds")
            .on_submit(|s: &mut App, _| commit_duration(s)),
        )
        .child(kit::muted("ms"))
        .child(
            col()
                .child(enabled(
                    kit::icon("trans-longer", "chevron-up", "Increase by 50 ms", |s| {
                        set_duration(s, duration(s).saturating_add(50));
                    })
                    .size(20., 15.),
                    ms < MAX_TRANSITION_MS,
                ))
                .child(enabled(
                    kit::icon("trans-shorter", "chevron-down", "Decrease by 50 ms", |s| {
                        set_duration(s, duration(s).saturating_sub(50).max(1));
                    })
                    .size(20., 15.),
                    ms > 1,
                )),
        );
    group = group.on_focus_within_change(|s: &mut App, focused, _| {
        if !focused {
            commit_duration(s);
        }
    });
    if timed(s) {
        group
    } else {
        row()
            .child(enabled(group.w_full(), false))
            .help(if kind(s) == "cut" {
                "A cut is immediate"
            } else {
                "A stinger lasts as long as its video"
            })
    }
}

pub fn transitions(s: &App) -> El {
    let k = kind(s);
    let label = selected_preset(s).unwrap_or_else(|| name(k));
    let choose = kit::button("trans-kind", format!("{label}  ▾"), |s| {
        s.open_dialog("controls:choose", "")
    })
    .px(4.)
    .label(format!("Transition: {label}"))
    .help("Choose a scene transition");
    let gear = kit::icon("trans-props", "settings", "Transition properties", |s| {
        open(s, kind(s))
    });
    // Keep the gear next to the title as in Console. Studio's Take and
    // one-shot overrides live between its two monitors.
    let header = row()
        .h(32.)
        .px(8.)
        .pl(12.)
        .items_center()
        .fill(kit::header())
        .border_sides([0., 0., 1., 0.], kit::line())
        .child(
            kit::muted("Scene Transitions")
                .font(rune::TextStyle::new(12., 500.).lh(16.))
                .grow(1.)
                .min_w(0.)
                .truncate()
                .a11y_hidden(),
        )
        .child(enabled(gear, ready(s) && !matches!(k, "cut" | "fade")));
    let body = col()
        .key("transitions-body")
        .grow(1.)
        .min_h(0.)
        .min_w(0.)
        .scroll(ScrollSpec::default())
        .padding(8.)
        .gap(5.)
        .child(enabled(choose, ready(s)))
        .child(enabled(duration_row(s), ready(s)));
    col()
        .key("dock:Scene Transitions")
        .role("region")
        .label("Scene Transitions")
        .w_full()
        .h_full()
        .shrink()
        .min_h(0.)
        .clip_soft(0.)
        .fill(kit::panel())
        .child(header)
        .child(body)
}

/// What this dock does, for Search.
pub fn actions(s: &App, out: &mut Vec<Item>) {
    const HERE: &str = "Scene Transitions";
    let (now, preset) = (kind(s), selected_preset(s));
    for &(id, title) in KINDS {
        let more = if id == "stinger" { "…" } else { "" };
        out.push(
            Item::new(
                format!("transition/{id}/kind/set"),
                format!("Set Transition to {title}{more}"),
                HERE,
                move |s| choose(s, id),
            )
            .unless(preset.is_none() && now == id, "In use")
            .when(ready(s)),
        );
    }
    let presets = s.session.setup.iter().flat_map(|x| &x.transition_presets);
    for (label, _) in presets {
        let id = label.clone();
        out.push(
            Item::new(
                format!("transition/{label}/preset/set"),
                format!("Set Transition to {label}"),
                HERE,
                move |s| choose_preset(s, &id),
            )
            .also(&["transition preset"])
            .unless(preset == Some(label.as_str()), "In use")
            .when(ready(s)),
        );
    }
    out.push(
        Item::new(
            "transition/current/properties/open",
            format!("{} Transition Properties…", name(now)),
            HERE,
            |s| open(s, kind(s)),
        )
        .also(&["easing", "direction"])
        .when(ready(s) && !matches!(now, "cut" | "fade")),
    );
}

fn choose(s: &mut App, k: &'static str) {
    if !ready(s) {
        return;
    }
    s.controls.duration = None;
    if k == kind(s) && selected_preset(s).is_none() {
        s.close_dialog();
        return;
    }
    if k == "stinger" {
        open(s, k);
        return;
    }
    let target = json!({"kind":k,"duration_ms":duration(s)});
    select(s, target);
}

fn select(s: &mut App, target: Value) {
    s.edit(json!({"transition":patch(&current(s),&target)}));
    s.close_dialog();
}

fn choose_preset(s: &mut App, label: &str) {
    if !ready(s) {
        return;
    }
    s.controls.duration = None;
    if let Some(setup) = &s.session.setup
        && let Some(preset) = setup.transition_presets.get(label)
        && preset != &setup.transition
    {
        let target = isocast_protocol::to_json(preset).unwrap_or_else(|_| json!(preset));
        select(s, target);
    } else {
        s.close_dialog();
    }
}

pub(super) fn choices(s: &App) -> El {
    let mut body = col().gap(2.);
    let selected = selected_preset(s);
    let radio = |option: El, active: bool| {
        let option = option.role("radio").checked(active);
        if active {
            option.fill(kit::selected()).border(1., kit::accent())
        } else {
            option
        }
    };
    for &(id, title) in KINDS {
        let option = kit::quiet(format!("trans-select-{id}"), title, move |s| choose(s, id));
        body.push_child(radio(option, selected.is_none() && id == kind(s)));
    }
    if let Some(setup) = &s.session.setup
        && !setup.transition_presets.is_empty()
    {
        body.push_child(kit::muted("Presets"));
        for (label, preset) in &setup.transition_presets {
            let id = label.clone();
            let option = kit::quiet(format!("trans-preset-{label}"), label, move |s| {
                choose_preset(s, &id);
            })
            .help(name(preset.kind.label()));
            body.push_child(radio(option, selected == Some(label.as_str())));
        }
    }
    sheet(
        s,
        "Scene Transition",
        324.,
        enabled(body, ready(s)),
        close_button(),
    )
}

#[derive(Default)]
pub(super) struct Draft {
    generation: u64,
    original: Value,
    shown: Value,
    value: Value,
    saving: bool,
    error: String,
}

fn open(s: &mut App, k: &'static str) {
    if !ready(s) {
        return;
    }
    let original = current(s);
    let value = if kind(s) == k {
        original.clone()
    } else {
        json!({"kind":k,"duration_ms":duration(s)})
    };
    s.controls.expanded.clear();
    s.controls.transition = Draft {
        generation: s.controls.transition.generation.wrapping_add(1),
        shown: original.clone(),
        original,
        value,
        ..Draft::default()
    };
    s.open_dialog("controls:transition", k);
}

fn active(s: &App, generation: u64) -> bool {
    s.dialog == "controls:transition" && s.controls.transition.generation == generation
}

impl Draft {
    // Preserve intermediate text ("0.", an empty optional field, etc.)
    // without passing it to the engine until it is valid.
    fn parsed(&self) -> Result<Value, String> {
        let mut v = self.value.clone();
        if v["kind"] == "stinger" && v["file"].as_str().is_none_or(|x| x.trim().is_empty()) {
            return Err("Choose a stinger video.".into());
        }
        for (key, title) in [("softness", "Softness"), ("switch_point", "Switch point")] {
            if let Some(raw) = v[key].as_str() {
                let n = raw
                    .trim()
                    .parse::<f32>()
                    .ok()
                    .filter(|n| n.is_finite())
                    .ok_or_else(|| format!("{title} needs a number."))?;
                v[key] = json!(n);
            }
        }
        if let Some(raw) = v["cut_point_ms"].as_str() {
            let n = raw
                .trim()
                .parse::<u32>()
                .map_err(|_| "Enter a whole number of milliseconds.")?;
            v["cut_point_ms"] = json!(n);
        }
        if let Some(raw) = v["easing"]["steps"].as_str() {
            let n = raw
                .trim()
                .parse::<u32>()
                .map_err(|_| "Enter a whole number of steps.")?;
            v["easing"]["steps"] = json!(n);
        }
        if let Some(raw) = v["easing"]["cubic_bezier"].as_str() {
            let points: Vec<_> = raw
                .split(',')
                .map(|p| p.trim().parse::<f32>())
                .collect::<Result<_, _>>()
                .map_err(|_| "Enter four numbers separated by commas.")?;
            if points.len() != 4 || !points.iter().all(|p| p.is_finite()) {
                return Err("Enter four numbers separated by commas.".into());
            }
            v["easing"]["cubic_bezier"] = json!(points);
        }
        let transition: Transition =
            serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
        if let Some(issue) = transition.issues("transition").first() {
            return Err(format!("{}: {}", issue.path, issue.message));
        }
        Ok(v)
    }
}

fn apply(s: &mut App, close: bool) {
    let d = &s.controls.transition;
    if !ready(s) || d.saving || s.dialog != "controls:transition" {
        return;
    }
    // An unconfigured stinger cannot be installed even momentarily.
    if !close && d.original["kind"] != d.value["kind"] {
        return;
    }
    let next = match d.parsed() {
        Ok(v) => v,
        Err(e) => {
            s.controls.transition.error = e;
            return;
        }
    };
    let before = current(s);
    if before != d.shown {
        s.controls.transition.error =
            "The transition changed elsewhere. Reopen its properties to edit the new settings."
                .into();
        return;
    }
    let generation = d.generation;
    s.controls.transition.error.clear();
    if next == before {
        if close {
            s.close_dialog();
        }
        return;
    }
    let edit = json!({"transition":patch(&before,&next)});
    if !close {
        s.controls.transition.shown = next;
        s.edit_live(edit, "transition-properties");
        return;
    }
    s.controls.transition.saving = true;
    s.edit_then(edit, move |s, ok| {
        if !active(s, generation) {
            return;
        }
        s.controls.transition.saving = false;
        if ok {
            s.close_dialog();
        } else {
            s.controls.transition.error = s
                .session
                .last_refusal
                .clone()
                .unwrap_or_else(|| "Couldn’t set the transition.".into());
        }
    });
}

fn cancel(s: &mut App) {
    let d = &s.controls.transition;
    if !d.saving && d.shown != d.original && current(s) == d.shown {
        s.edit(json!({"transition":patch(&d.shown,&d.original)}));
    }
    s.close_dialog();
}

fn defaults(s: &mut App) {
    let d = &mut s.controls.transition;
    if let Some(fields) = d.value.as_object_mut() {
        fields.retain(|k, _| matches!(k.as_str(), "kind" | "duration_ms" | "file"));
    }
    d.error.clear();
    s.controls.expanded.clear();
    apply(s, false);
}

fn set(s: &mut App, key: &str, new: Value) {
    let d = &mut s.controls.transition;
    if d.saving {
        return;
    }
    d.error.clear();
    let (object, field) = match key.split_once('.') {
        Some((parent, field)) => (&mut d.value[parent], field),
        None => (&mut d.value, key),
    };
    if new.is_null() {
        if let Some(obj) = object.as_object_mut() {
            obj.remove(field);
        }
    } else {
        object[field] = new;
    }
}

fn value<'a>(s: &'a App, key: &str) -> &'a Value {
    let v = &s.controls.transition.value;
    match key.split_once('.') {
        Some((parent, key)) => &v[parent][key],
        None => &v[key],
    }
}

fn choice(
    s: &App,
    key: &'static str,
    title: &'static str,
    default: &str,
    choices: &[(&str, &str)],
) -> El {
    let selected = value(s, key).as_str().unwrap_or(default);
    picker(
        s,
        key,
        title,
        selected,
        choices
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        move |s, id| {
            set(s, key, json!(id));
            apply(s, false);
        },
    )
}

fn check(s: &App, key: &'static str, title: &str, default: bool) -> El {
    let on = value(s, key).as_bool().unwrap_or(default);
    kit::toggle(format!("trans-{key}"), title, on, move |s| {
        set(s, key, json!(!on));
        apply(s, false);
    })
}

fn input(s: &App, key: &'static str, title: &str, default: &str, hint: &str) -> El {
    let text = match value(s, key) {
        Value::String(value) => value.clone(),
        Value::Null => default.into(),
        Value::Array(a) => a
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    };
    let field = kit::field(format!("trans-{key}"), &text, hint, move |s, text| {
        let clear = matches!(key, "cut_point_ms" | "image") && text.trim().is_empty();
        set(s, key, if clear { Value::Null } else { json!(text) });
    })
    .grow(1.)
    .min_w(0.)
    .label(title)
    .on_submit(|s: &mut App, _| apply(s, false));
    let mut line = row().items_center().gap(6.).child(field);
    if matches!(key, "file" | "image") && engine::is_local() {
        let generation = s.controls.transition.generation;
        let pick = kit::icon(
            format!("trans-browse-{key}"),
            "folder-open",
            "Choose file",
            |_| {},
        )
        .on_press(move |_: &mut App, tx: &mut Tx| {
            let options = if key == "file" {
                FileDialogOptions::new().filter("Stinger video", &["mov", "webm", "mp4", "mkv"])
            } else {
                FileDialogOptions::new()
                    .filter("Luma image", &["png", "jpg", "jpeg", "webp", "bmp"])
            };
            tx.open_file(options, move |s: &mut App, answer, _| {
                if !active(s, generation) || s.controls.transition.saving {
                    return;
                }
                match answer {
                    Ok(Some(path)) => {
                        set(s, key, json!(path.to_string_lossy()));
                        apply(s, false);
                    }
                    Ok(None) => {}
                    Err(e) => s.controls.transition.error = e.to_string(),
                }
            });
        });
        line.push_child(pick);
    }
    form_row(title, line).on_focus_within_change(|s: &mut App, focused, _| {
        if !focused {
            apply(s, false);
        }
    })
}

fn easing(s: &App) -> El {
    let easing = value(s, "easing");
    let selected = if easing["steps"].is_number() || easing["steps"].is_string() {
        "steps"
    } else if !easing["cubic_bezier"].is_null() {
        "cubic_bezier"
    } else {
        easing.as_str().unwrap_or("ease_in_out")
    };
    let choices = [
        ("linear", "Linear"),
        ("ease_in", "Ease in"),
        ("ease_out", "Ease out"),
        ("ease_in_out", "Ease in and out"),
        ("cubic_bezier", "Cubic Bézier"),
        ("steps", "Steps"),
    ];
    let mut body = col().gap(8.).child(picker(
        s,
        "trans-easing",
        "Easing",
        selected,
        choices
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect(),
        |s, id| {
            let v = match id {
                "steps" => json!({"steps":4}),
                "cubic_bezier" => json!({"cubic_bezier":[0.42,0,0.58,1]}),
                _ => json!(id),
            };
            set(s, "easing", v);
            apply(s, false);
        },
    ));
    if selected == "steps" {
        body.push_child(input(s, "easing.steps", "Steps", "4", "Number of steps"));
        body.push_child(choice(
            s,
            "easing.position",
            "Jump at",
            "end",
            &[
                ("start", "Start"),
                ("end", "End"),
                ("both", "Both"),
                ("none", "Neither"),
            ],
        ));
    } else if selected == "cubic_bezier" {
        body.push_child(input(
            s,
            "easing.cubic_bezier",
            "x₁, y₁, x₂, y₂",
            "",
            "Four control coordinates",
        ));
    }
    body
}

pub(super) fn properties(s: &App) -> El {
    let draft = &s.controls.transition;
    let k = draft.value["kind"].as_str().unwrap_or("cut");
    let mut body = col().gap(10.).w_full();
    match k {
        "swipe" | "slide" | "move" => {
            if k != "move" {
                body.push_child(choice(
                    s,
                    "direction",
                    "Direction",
                    "left",
                    &[
                        ("left", "Left"),
                        ("right", "Right"),
                        ("up", "Up"),
                        ("down", "Down"),
                    ],
                ));
            }
            if k == "swipe" {
                body.push_child(check(
                    s,
                    "swipe_in",
                    "Slide the next scene over the current one",
                    true,
                ));
            }
            body.push_child(easing(s));
        }
        "fade_to_color" => {
            body.push_child(input(s, "color", "Color", "#000000", "#rrggbb"));
            body.push_child(input(s, "switch_point", "Switch at (%)", "50", "0–100"));
        }
        "luma_wipe" => {
            let patterns = [
                ("horizontal", "Horizontal"),
                ("vertical", "Vertical"),
                ("diagonal", "Diagonal"),
                ("barn_door_horizontal", "Barn door · horizontal"),
                ("barn_door_vertical", "Barn door · vertical"),
                ("box", "Box"),
                ("circle", "Circle"),
                ("diamond", "Diamond"),
                ("clock", "Clock"),
                ("blinds_horizontal", "Horizontal blinds"),
                ("blinds_vertical", "Vertical blinds"),
                ("checkerboard", "Checkerboard"),
            ];
            body.push_child(choice(s, "pattern", "Pattern", "horizontal", &patterns));
            body.push_child(input(
                s,
                "image",
                "Image",
                "",
                "Leave blank to use the pattern",
            ));
            body.push_child(input(s, "softness", "Softness", "0.03", "0–1"));
            body.push_child(check(s, "invert", "Show bright areas first", false));
        }
        "stinger" => {
            body.push_child(input(s, "file", "Video", "", "Video path on the engine"));
            let matte = draft.value["matte"].is_object();
            body.push_child(kit::toggle(
                "trans-matte",
                "Use a track matte",
                matte,
                move |s| {
                    set(s, "matte", if matte { Value::Null } else { json!({}) });
                    set(s, "cut_point_ms", Value::Null);
                    apply(s, false);
                },
            ));
            if matte {
                body.push_child(choice(
                    s,
                    "matte.layout",
                    "Layout",
                    "side_by_side",
                    &[("side_by_side", "Side by side"), ("stacked", "Stacked")],
                ));
                body.push_child(check(s, "matte.invert", "Invert matte", false));
            } else {
                body.push_child(input(
                    s,
                    "cut_point_ms",
                    "Cut at (ms)",
                    "",
                    "Halfway through the video",
                ));
            }
        }
        _ => {
            return sheet(
                s,
                name(k),
                370.,
                kit::muted("This transition has no additional properties."),
                close_button(),
            );
        }
    }
    if !draft.error.is_empty() {
        body.push_child(kit::label(&draft.error).color(warning()).wrap());
    }
    let footer = row()
        .gap(8.)
        .child(kit::quiet("trans-reset", "Defaults", defaults))
        .child(kit::button("trans-cancel", "Cancel", cancel))
        .child(kit::primary("trans-apply", "OK", |s| apply(s, true)));
    sheet(
        s,
        &format!("{} Properties", name(k)),
        484.,
        enabled(body, !draft.saving),
        enabled(footer, !draft.saving),
    )
}
