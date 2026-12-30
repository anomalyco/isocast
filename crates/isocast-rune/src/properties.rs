//! Source-wide settings and filter chains, and the selected occurrence's placement.
//! Keep edits local until Apply: closing the sheet (including Escape) never needs a
//! compensating edit, and a file or mask can be configured before it goes live.
use std::collections::{BTreeMap, VecDeque};

use isocast_protocol::api::{Method, SourceRun};
use rune::{El, col, el, row};
use serde_json::{Map, Value, json};

use crate::{App, kit, model};

mod devices;
mod fields;
mod filters;
mod hidden;
mod schema;
pub(crate) use schema::humanize;
mod transform;
mod vst3;
pub(crate) use vst3::poll;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Tab {
    #[default]
    Properties,
    Filters,
    Transform,
}

#[derive(Default)]
pub struct State {
    generation: u64,
    tab: Tab,
    original: Value,
    source: Value,
    fields: Vec<schema::Field>,
    paragraph: rune::TextEdit,
    video: bool,
    audio: bool,
    filter: Option<filters::Selection>,
    renames: BTreeMap<(&'static str, String), String>,
    clipboard: Option<(&'static str, Value)>,
    item: Option<transform::Item>,
    vst3: vst3::Rack,
    menu: String,
    // A field can temporarily hold "-", "1." or incomplete JSON. Only its
    // parsed value belongs in the draft; don't lose the user's spelling.
    inputs: BTreeMap<String, (String, Option<String>)>,
    /// What the countdown switches to when it ends, once changed here.
    cue: Option<Value>,
    saving: bool,
    picking: bool,
    error: String,
}

fn resettable(kind: &str, field: &schema::Field) -> bool {
    // Keep capture targets, exclusions, and fields required as a group.
    field.optional
        && !matches!(
            (kind, field.name.as_str()),
            (_, "name" | "audio" | "filters" | "audio_filters")
                // Not something to show again in passing.
                | ("display", hidden::FIELD)
                | ("display" | "application", "display")
                | ("window", "title")
                | ("microphone", "device")
                // Never turn a camera back on via Defaults.
                | ("camera", "enabled")
                | ("camera" | "microphone", "device_name" | "device_model")
                | ("system_audio", "exclude")
                | ("text", "text" | "file" | "data" | "countdown_seconds")
                | ("browser", "url" | "file")
        )
}

fn source<'a>(s: &'a App, id: &str) -> Option<&'a Value> {
    s.session.setup_json()?["sources"]
        .as_array()?
        .iter()
        .find(|src| src["id"] == id)
}

impl State {
    fn kind(&self) -> &str {
        self.source["kind"].as_str().unwrap_or_default()
    }

    pub(crate) fn is_camera(&self) -> bool {
        self.kind() == "camera"
    }

    fn has_audio(&self) -> bool {
        if self.kind() == "browser" {
            self.source["control_audio"] == true
        } else {
            self.audio
        }
    }

    fn scope(&self) -> String {
        match (self.tab, &self.filter) {
            (Tab::Filters, Some(f)) => format!("properties/{}/{}/", f.list, f.key),
            (Tab::Transform, _) => "properties/item/".into(),
            _ => "properties/source/".into(),
        }
    }

    fn discard_inputs(&mut self, prefix: &str) {
        self.inputs.retain(|k, _| !k.starts_with(prefix));
        self.menu.clear();
        self.error.clear();
    }

    fn dirty(&self) -> bool {
        self.source != self.original
            || !self.renames.is_empty()
            || self.cue.is_some()
            || self.item.as_ref().is_some_and(transform::Item::dirty)
            || self.inputs.values().any(|(_, error)| error.is_some())
    }

    fn has_defaults(&self) -> bool {
        let kind = self.kind();
        self.fields.iter().any(|f| resettable(kind, f)) || self.source.get("encoder").is_some()
    }

    fn defaults(&mut self) {
        self.discard_inputs(&self.scope());
        match self.tab {
            Tab::Properties => {
                let kind = self.kind().to_owned();
                if let Some(obj) = self.source.as_object_mut() {
                    for f in &self.fields {
                        if resettable(&kind, f) {
                            obj.remove(&f.name);
                        }
                    }
                    obj.remove("encoder");
                }
                fields::seed_paragraph(self);
            }
            Tab::Filters => filters::defaults(self),
            Tab::Transform => {
                if let Some(item) = &mut self.item {
                    item.reset();
                }
            }
        }
    }
}

/// An empty id opens just the selected item's transform (including groups
/// and nested scenes). A source id also offers it when that source is selected.
pub fn open(s: &mut App, source_id: &str) {
    let item = transform::Item::selected(s, source_id);
    let mut state = State {
        generation: s.properties.generation.wrapping_add(1),
        item,
        ..State::default()
    };
    if source_id.is_empty() {
        if state.item.is_none() {
            s.error("Select a scene item to edit its transform.");
            return;
        }
        state.tab = Tab::Transform;
    } else {
        let Some((src, typed)) = source(s, source_id).zip(
            s.session
                .setup
                .as_deref()
                .and_then(|x| model::find_source(x, source_id)),
        ) else {
            s.error("This source is no longer in the setup.");
            return;
        };
        state.source = src.clone();
        state.original = src.clone();
        state.video = typed.kind.has_video();
        state.audio = typed.kind.has_audio();
        state.fields = schema::kind_fields("Source", typed.kind.label());
        fields::seed_paragraph(&mut state);
        state.filter = filters::first(&state);
    }
    state.clipboard = s.properties.clipboard.take();
    state.vst3 = std::mem::take(&mut s.properties.vst3);
    s.properties = state;
    s.open_dialog("properties", source_id);
    if devices::uses_devices(s.properties.kind()) {
        s.load_devices();
    }
    if s.properties.is_camera() {
        s.refresh_status();
    }
}

fn shows_preview(s: &App) -> bool {
    s.dialog == "properties"
        && s.properties.video
        && s.properties.tab != Tab::Transform
        && !s.arg.is_empty()
}

/// Included alongside the monitor targets in the window's shared feed pool.
/// Skips sources already known to be failed or awaiting a picker so opening
/// Properties doesn't trigger failing `shared_frames`/`snapshot` retries.
pub fn target(s: &App) -> Option<(String, u32, u32, u32)> {
    let unavailable = match s.session.running.get(&s.arg) {
        Some(r) => r.needs_pick || matches!(r.state, SourceRun::Failed | SourceRun::Off),
        None => s
            .session
            .setup
            .as_deref()
            .and_then(|setup| setup.source(&s.arg))
            .is_some_and(|src| src.kind.is_disabled()),
    };
    (shows_preview(s) && !unavailable).then(|| (s.arg.clone(), 960, 540, 30))
}

/// Sparse object edits. Sending the whole typed object would materialize
/// defaults and overwrite unrelated changes (notably the mixer).
fn changes(before: &Value, after: &Value) -> Map<String, Value> {
    let mut patch = Map::new();
    if let Some(old) = before.as_object() {
        for key in old.keys().filter(|k| after.get(*k).is_none()) {
            patch.insert(key.clone(), Value::Null);
        }
    }
    if let Some(new) = after.as_object() {
        for (key, value) in new {
            let old = &before[key];
            if old != value {
                let delta = if old.is_object() && value.is_object() {
                    Value::Object(changes(old, value))
                } else {
                    value.clone()
                };
                patch.insert(key.clone(), delta);
            }
        }
    }
    patch
}

fn patch(s: &App) -> Result<Value, String> {
    let p = &s.properties;
    if let Some(error) = p.inputs.values().find_map(|(_, error)| error.as_ref()) {
        return Err(error.clone());
    }
    let mut patch = json!({});
    if p.source != p.original || !p.renames.is_empty() {
        let current = source(s, &s.arg).ok_or("This source is no longer in the setup.")?;
        let mut draft = p.source.clone();
        filters::rename(p, &mut draft)?;
        fields::pair_size(s, &mut draft);
        let mut changed = changes(&p.original, &draft);
        if current["kind"] != draft["kind"] {
            return Err("This source changed elsewhere. Revert to reload its settings.".into());
        }
        // The post-Apply read may have filled omitted filter defaults. Only
        // count a difference in the typed values as a concurrent edit.
        if current != &p.original {
            let normalized = |src: &Value| {
                serde_json::from_value::<isocast_protocol::Source>(src.clone())
                    .map(|source| json!(source))
                    .unwrap_or_else(|_| src.clone())
            };
            let now = normalized(current);
            let before = normalized(&p.original);
            if changed
                .keys()
                .any(|k| now[k] != before[k] && current[k] != draft[k])
            {
                return Err("This source changed elsewhere. Revert to reload its settings.".into());
            }
        }
        for list in filters::LISTS {
            if changed.contains_key(list) {
                changed.insert(list.into(), filters::patch(&p.original[list], &draft[list]));
            }
        }
        if changed.remove(hidden::FIELD).is_some() {
            let added = hidden::added(&p.original, &draft);
            if !added.is_empty() {
                changed.insert(hidden::FIELD.into(), json!(added));
            }
        }
        let mut extra_sources = Vec::new();
        if p.kind() == "browser"
            && let Some(setup) = s.session.setup.as_deref()
        {
            let was_audio = p.original["control_audio"] == true;
            let now_audio = draft["control_audio"] == true;
            if was_audio != now_audio {
                if !now_audio {
                    for field in ["audio", "audio_filters"] {
                        if current.get(field).is_some() || draft.get(field).is_some() {
                            changed.insert(field.into(), Value::Null);
                        }
                    }
                }
                extra_sources = sync_browser_audio(setup, &s.arg, now_audio, &mut patch);
            }
        }
        let mut sources = Vec::new();
        if !changed.is_empty() {
            changed.insert("id".into(), json!(s.arg));
            sources.push(Value::Object(changed));
        }
        sources.extend(extra_sources);
        if !sources.is_empty() {
            patch["sources"] = Value::Array(sources);
        }
    }
    if let Some(item) = p.item.as_ref().filter(|item| item.dirty()) {
        patch["scenes"] = item.patch(s)?["scenes"].clone();
    }
    Ok(patch)
}

/// Keep audio routes and sidechain references valid when a browser source's
/// `control_audio` flips (which toggles `SourceKind::has_audio`).
fn sync_browser_audio(
    setup: &isocast_protocol::Setup,
    id: &str,
    enable: bool,
    patch: &mut Value,
) -> Vec<Value> {
    let mut extra_sources = Vec::new();
    if enable {
        if !setup.recording.program.audio.iter().any(|v| v == id) {
            let mut audio = setup.recording.program.audio.clone();
            audio.push(id.to_owned());
            patch["recording"]["program"]["audio"] = json!(audio);
        }
        return extra_sources;
    }
    let without = |list: &[String]| -> Vec<String> {
        list.iter().filter(|v| v.as_str() != id).cloned().collect()
    };
    if setup.recording.program.audio.iter().any(|v| v == id) {
        patch["recording"]["program"]["audio"] = json!(without(&setup.recording.program.audio));
    }
    if let Some(list) = &setup.recording.iso.audio
        && list.iter().any(|v| v == id)
    {
        patch["recording"]["iso"]["audio"] = json!(without(list));
    }
    for (iso, list) in &setup.recording.iso.source_audio {
        if list.iter().any(|v| v == id) {
            let kept = without(list);
            patch["recording"]["iso"]["source_audio"][iso] = if iso == id && kept.is_empty() {
                Value::Null
            } else {
                json!(kept)
            };
        }
    }
    for other in &setup.sources {
        if other.id == id {
            continue;
        }
        let cleared: Vec<Value> = other
            .audio_filters
            .iter()
            .filter(|f| f.sidechain() == Some(id))
            .map(|f| {
                let mut entry = Map::new();
                if let Some(fid) = &f.id {
                    entry.insert("id".into(), json!(fid));
                } else {
                    entry.insert("kind".into(), json!(f.kind.label()));
                }
                entry.insert(
                    isocast_protocol::plugin::SIDECHAIN_PARAM.into(),
                    Value::Null,
                );
                Value::Object(entry)
            })
            .collect();
        if !cleared.is_empty() {
            extra_sources.push(json!({"id": other.id, "audio_filters": cleared}));
        }
    }
    extra_sources
}

fn reload(s: &mut App) {
    let tab = s.properties.tab;
    let selection = filters::selection_after_reload(&s.properties, source(s, &s.arg));
    let id = s.arg.clone();
    let before = s.properties.generation;
    s.properties.saving = false;
    open(s, &id);
    if s.properties.generation == before {
        if s.dialog == "properties" {
            s.close_dialog();
        }
        return;
    }
    let p = &mut s.properties;
    if tab != Tab::Transform || p.item.is_some() {
        p.tab = tab;
    }
    if let Some((list, key)) = selection {
        filters::select(p, list, &key);
    }
}

/// What Apply goes on to once the changes are in.
#[derive(Clone, Copy, PartialEq)]
enum Then {
    Stay,
    Close,
    /// Edit this filter, a mask, on the picture.
    EditMask(usize),
    /// Open the selected VST3 plugin's own window.
    OpenPlugin,
}

impl Then {
    fn go(self, s: &mut App) {
        let id = s.arg.clone();
        match self {
            Self::Stay => reload(s),
            Self::Close => s.close_dialog(),
            Self::EditMask(at) => {
                s.close_dialog();
                crate::canvas::edit_filter(s, &id, at);
            }
            Self::OpenPlugin => {
                reload(s);
                s.properties.vst3.open = true;
            }
        }
    }
}

fn apply(s: &mut App, then: Then) {
    if s.properties.saving {
        return;
    }
    vst3::sync(s);
    let patch = match patch(s) {
        Ok(patch) => patch,
        Err(message) => {
            s.properties.error = message;
            return;
        }
    };
    let cue = s.properties.cue.clone();
    let id = s.arg.clone();
    let set_cue = move |s: &mut App| {
        if let Some(scene) = &cue {
            crate::cues::set_after_countdown(s, &id, scene);
        }
    };
    let calls = hidden::calls(&s.properties, &s.arg);
    if patch == json!({}) && calls.is_empty() {
        set_cue(s);
        s.properties.cue = None;
        then.go(s);
        return;
    }
    if !s.connected() {
        s.properties.error = "Reconnect to the engine to apply changes.".into();
        return;
    }
    let generation = s.properties.generation;
    let id = s.arg.clone();
    s.properties.saving = true;
    s.properties.error.clear();
    if patch == json!({}) {
        set_cue(s);
        s.properties.cue = None;
        return finish(s, calls.into(), then);
    }
    let cleared_audio = s.properties.kind() == "browser"
        && s.properties.original["control_audio"] == true
        && s.properties.source["control_audio"] != true
        && (s.properties.original.get("audio").is_some()
            || s.properties
                .original
                .get("audio_filters")
                .and_then(Value::as_array)
                .is_some_and(|list| !list.is_empty()));
    s.edit_then(patch, move |s, ok| {
        // It may be the change that made it a countdown.
        if ok {
            set_cue(s);
            if cleared_audio {
                s.toast("Cleared this browser source’s audio settings and routes.");
            }
        }
        if s.dialog != "properties" || s.arg != id || s.properties.generation != generation {
            if s.properties.generation == generation {
                s.properties.saving = false;
            }
            if ok && !calls.is_empty() {
                drain_hides(s, calls.into(), false);
            }
            return;
        }
        if ok && !calls.is_empty() {
            let pending = s.properties.source.get(hidden::FIELD).cloned();
            if let Some(current) = source(s, &id).cloned() {
                s.properties.original = current.clone();
                s.properties.source = current;
                hidden::put_draft(&mut s.properties, pending);
            }
            s.properties.renames.clear();
            s.properties.cue = None;
            if let Some(item) = &mut s.properties.item {
                item.commit();
            }
            return finish(s, calls.into(), then);
        }
        s.properties.saving = false;
        if ok {
            then.go(s);
        }
    });
}

/// If the sheet was dismissed mid-save, still finish queued `HideApp` calls
/// (never unstarted `UnhideApp` calls) and surface any error.
fn drain_hides(s: &mut App, mut calls: VecDeque<Method>, ran: bool) {
    while let Some(next) = calls.pop_front() {
        if matches!(next, Method::HideApp(_)) {
            s.call(next, move |s, reply| match reply {
                Ok(_) => drain_hides(s, calls, true),
                Err(error) => s.error(error.message),
            });
            return;
        }
    }
    if ran {
        s.reload();
    }
}

/// What a patch can't do, one call after the other.
fn finish(s: &mut App, mut calls: VecDeque<Method>, then: Then) {
    let Some(next) = calls.pop_front() else {
        s.properties.saving = false;
        if then != Then::Stay {
            return then.go(s);
        }
        // The setup may not have been read again yet; the answers have.
        let hidden = s.properties.source[hidden::FIELD].clone();
        let id = s.arg.clone();
        reload(s);
        if s.dialog == "properties" && s.arg == id {
            hidden::set(&mut s.properties, hidden);
        }
        s.reload();
        return;
    };
    let (generation, id) = (s.properties.generation, s.arg.clone());
    let step = hidden::step(&next);
    s.call(next, move |s, reply| {
        if s.dialog != "properties" || s.arg != id || s.properties.generation != generation {
            if s.properties.generation == generation {
                s.properties.saving = false;
            }
            match reply {
                Ok(_) => drain_hides(s, calls, true),
                Err(error) => s.error(error.message),
            }
            return;
        }
        match reply {
            Ok(answer) => {
                hidden::answered(&mut s.properties, &id, step.as_ref(), answer);
                finish(s, calls, then);
            }
            Err(error) => {
                s.properties.saving = false;
                s.properties.error = error.message;
            }
        }
    });
}

fn width(s: &App) -> f32 {
    (s.width - 36.).clamp(410., 770.)
}

fn picture_size(s: &App, id: &str) -> Option<[u32; 2]> {
    if let Some(r) = s.session.running.get(id)
        && let (Some(w), Some(h)) = (r.width, r.height)
        && w > 0
        && h > 0
    {
        return Some([w, h]);
    }
    let src = source(s, id)?;
    let setup = s.session.setup.as_deref()?;
    match (src["width"].as_u64(), src["height"].as_u64()) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some([w as u32, h as u32]),
        _ if src["kind"] == "color" => Some([setup.canvas.width, setup.canvas.height]),
        _ if src["kind"] == "browser" => Some([800, 600]),
        _ if src["kind"] == "chat" => Some([480, 720]),
        _ if src["kind"] == "test_pattern" => Some([1920, 1080]),
        _ => None,
    }
}

fn preview(s: &App) -> El {
    let p = &s.properties;
    let status = s.session.running.get(&s.arg);
    let mut view = col().w_full().fill(kit::stage());
    if shows_preview(s) {
        let target = s.arg.as_str();
        let disabled = s
            .session
            .setup
            .as_deref()
            .and_then(|setup| setup.source(target))
            .is_some_and(|src| src.kind.is_disabled());
        let note = match status {
            Some(r) if r.needs_pick => Some("Choose a screen or window to start capture."),
            Some(r) if r.state == SourceRun::Failed => Some("Source unavailable"),
            Some(r) if r.state == SourceRun::Off => Some(
                if r.detail.as_deref() == Some(isocast_protocol::api::SOURCE_OFF_HIDDEN) {
                    "Off while not shown"
                } else {
                    "Camera is off"
                },
            ),
            None if disabled => Some("Camera is off"),
            _ if s.feeds.has_picture(target) => None,
            _ => (s.feeds.error(target))
                .or_else(|| s.feeds.is_late(target).then_some("Waiting for video…")),
        };
        let height = (s.height * 0.23).clamp(90., 200.);
        let picture = match note {
            Some(message) => col()
                .w_full()
                .h_full()
                .center()
                .child(kit::muted(message).wrap()),
            None => {
                let [w, h] = picture_size(s, target).unwrap_or([16, 9]).map(|v| v as f32);
                let scale = ((width(s) - 58.) / w).min((height - 16.) / h);
                s.feeds.picture(target).size(w * scale, h * scale)
            }
        };
        view = view.child(col().h(height).w_full().center().padding(8.).child(picture));
    }
    let mut info = row()
        .w_full()
        .center_y()
        .gap(12.)
        .px(14.)
        .h(30.)
        .child(kit::muted(model::kind_info(p.kind()).label))
        .child(el().grow(1.));
    if let Some(r) = status {
        info = info.child(kit::mono(model::source_format(r)));
    }
    if let Some(level) = s.session.levels.get(&s.arg) {
        info = info.child(kit::mono(model::db_text(level.peak_db)));
    }
    view = view.child(info);
    if let Some(note) = status.and_then(|r| {
        r.error
            .as_ref()
            .or(r.warning.as_ref())
            .or_else(|| r.detail.as_ref().filter(|_| r.state != SourceRun::Off))
    }) {
        view = view.child(kit::muted(note).wrap().px(14.).max_h(48.).clip_soft(0.));
    }
    view
}

pub fn dialog(s: &App) -> Option<El> {
    if s.dialog != "properties" {
        return None;
    }
    let p = &s.properties;
    let only_item = s.arg.is_empty();
    let name = if only_item {
        p.item.as_ref().map_or("", |i| i.name.as_str())
    } else {
        p.original["name"].as_str().unwrap_or(&s.arg)
    };
    let heading = if only_item {
        "Edit Transform"
    } else {
        "Properties"
    };
    let mut body = col()
        .w_full()
        .h((s.height - 154.).clamp(240., 710.))
        .min_h(0.);
    if !only_item {
        let mut tabs = row()
            .role("tablist")
            .label("Source settings")
            .w_full()
            .h(42.)
            .px(12.)
            .gap(4.)
            .center_y()
            .fill(kit::header());
        for (tab, title) in [
            (Tab::Properties, "Properties"),
            (Tab::Filters, "Filters"),
            (Tab::Transform, "Transform"),
        ] {
            if tab == Tab::Transform && p.item.is_none() {
                continue;
            }
            let active = tab == p.tab;
            tabs = tabs.child(
                kit::quiet(format!("properties/tab/{title}"), title, move |s| {
                    s.properties.menu.clear();
                    s.properties.tab = tab;
                })
                .fill(if active {
                    kit::selected()
                } else {
                    kit::header()
                })
                .role("tab")
                .checked(active),
            );
        }
        if p.tab == Tab::Properties && devices::uses_devices(p.kind()) {
            tabs = tabs.child(el().grow(1.)).child(kit::icon(
                "properties/rescan",
                "refresh",
                "Refresh devices",
                |s| s.load_devices(),
            ));
        }
        body = body.child(tabs);
        if p.tab != Tab::Transform {
            body = body.child(preview(s));
        }
    }
    let editor = if p.saving {
        col()
            .grow(1.)
            .center()
            .child(kit::muted("Applying changes…"))
    } else {
        match p.tab {
            Tab::Properties => scroll("properties/settings", fields::properties(s)),
            Tab::Filters => filters::editor(s),
            Tab::Transform => scroll("properties/transform", transform::editor(s)),
        }
    };
    body = body.child(editor);
    if !p.error.is_empty() {
        body = body.child(
            kit::label(&p.error)
                .color(kit::danger_color())
                .wrap()
                .px(14.)
                .py(6.),
        );
    }
    let mut footer = row().w_full().center_y().gap(8.);
    if !p.saving {
        let defaults = match p.tab {
            Tab::Transform if p.item.as_ref().is_some_and(|i| !i.locked) => Some("Reset Transform"),
            Tab::Filters if p.filter.is_some() => Some("Reset Filter"),
            Tab::Properties if p.has_defaults() => Some("Defaults"),
            _ => None,
        };
        if let Some(label) = defaults {
            footer = footer.child(kit::button("properties/defaults", label, |s| {
                s.properties.defaults()
            }));
        }
        let dirty = p.dirty();
        if dirty {
            footer = footer.child(kit::quiet("properties/revert", "Revert", reload));
        }
        footer =
            footer
                .child(el().grow(1.))
                .child(kit::button("properties/cancel", "Cancel", |s| {
                    s.close_dialog()
                }));
        if dirty {
            footer = footer.child(kit::button("properties/apply", "Apply", |s| {
                apply(s, Then::Stay)
            }));
        }
        footer = footer.child(kit::primary("properties/ok", "OK", |s| {
            apply(s, Then::Close)
        }));
    }
    Some(kit::sheet(
        &format!("{heading} for “{name}”"),
        width(s),
        body,
        footer,
    ))
}

fn scroll(key: impl Into<String>, body: El) -> El {
    let key: String = key.into();
    col()
        .key(key)
        .grow(1.)
        .flex_basis(0.)
        .min_h(0.)
        .min_w(0.)
        .scroll(Default::default())
        .child(body.w_full().shrink_by(0.))
}

fn form() -> El {
    col().w_full().px(16.).py(12.).gap(8.)
}

fn line(label: &str, control: El) -> El {
    row()
        .w_full()
        .gap(12.)
        .items_start()
        .child(
            row()
                .w(142.)
                .min_h(28.)
                .center_y()
                .justify_end()
                .child(kit::muted(label).shrink().wrap_anywhere()),
        )
        .child(col().grow(1.).flex_basis(0.).min_w(0.).child(control))
}

fn section(title: &str) -> El {
    row()
        .center_y()
        .gap(10.)
        .h(26.)
        .child(
            kit::title(title)
                .shrink()
                .truncate()
                .help_when_truncated(title),
        )
        .child(el().grow(1.).h(1.).fill(kit::line()))
}

type Options = Vec<(Value, String)>;

/// An inline picker works with the same keyboard and pointer controls on
/// Linux as on macOS and Windows, including in a modal sheet.
fn choice(
    s: &App,
    key: &str,
    label: &str,
    current: &Value,
    options: Options,
    pick: impl Fn(&mut App, Value) + 'static,
) -> El {
    let key = format!("{}{key}", s.properties.scope());
    let open = s.properties.menu == key;
    let shown = options
        .iter()
        .find(|(v, _)| v == current)
        .map(|(_, name)| name.clone())
        .unwrap_or_else(|| {
            if current.is_null() {
                "Choose…".into()
            } else {
                fields::text(current)
            }
        });
    if options.is_empty() {
        return kit::muted(shown).wrap().py(5.);
    }
    let menu_key = key.clone();
    let trigger = row()
        .key(key.clone())
        .role("button")
        .focusable(true)
        .tab_always(true)
        .focus_ring(2., 1., kit::accent())
        .press_on_return()
        .cursor(rune::Cursor::Pointer)
        .label(format!("{label}: {shown}"))
        .w_full()
        .h(28.)
        .center_y()
        .gap(8.)
        .px(9.)
        .fill(kit::control())
        .radius(6.)
        .hover_fill(kit::hover())
        .child(
            kit::label(&shown)
                .truncate()
                .shrink()
                .grow(1.)
                .help_when_truncated(shown),
        )
        .child(kit::muted(if open { "▴" } else { "▾" }))
        .on_press(move |s: &mut App| {
            s.properties.menu = if open {
                String::new()
            } else {
                menu_key.clone()
            }
        });
    let mut view = col().w_full().gap(2.).child(trigger);
    if open {
        let height = (options.len() as f32 * 28.).min(168.);
        let pick = std::rc::Rc::new(pick);
        let mut list = col().w_full().shrink_by(0.);
        for (i, (value, name)) in options.into_iter().enumerate() {
            let selected = current == &value;
            let pick = pick.clone();
            list = list.child(
                row()
                    .key(format!("{key}/{i}"))
                    .h(28.)
                    .px(9.)
                    .center_y()
                    .role("option")
                    .focusable(true)
                    .checked(selected)
                    .label(&name)
                    .tab_always(true)
                    .focus_ring(2., 1., kit::accent())
                    .press_on_return()
                    .cursor(rune::Cursor::Pointer)
                    .fill(if selected {
                        kit::selected()
                    } else {
                        kit::inset()
                    })
                    .hover_fill(kit::hover())
                    .child(
                        kit::label(&name)
                            .shrink()
                            .truncate()
                            .help_when_truncated(name),
                    )
                    .on_press(move |s: &mut App| {
                        s.properties.menu.clear();
                        pick(s, value.clone());
                    }),
            );
        }
        view = view.child(
            col()
                .key(format!("{key}/choices"))
                .role("listbox")
                .label(label)
                .h(height)
                .scroll(Default::default())
                .child(list),
        );
    }
    view
}

fn input(
    s: &App,
    key: &str,
    label: &str,
    value: &str,
    placeholder: &str,
    update: impl Fn(&mut App, &str) -> Result<(), String> + 'static,
) -> El {
    let key = format!("{}{key}", s.properties.scope());
    let current = s.properties.inputs.get(&key);
    let value = current.map_or(value, |(text, _)| text.as_str());
    let id = key.clone();
    let field = kit::field(key.clone(), value, placeholder, move |s, text| {
        let error = update(s, &text).err();
        s.properties.inputs.insert(id.clone(), (text, error));
        s.properties.error.clear();
    })
    .label(label)
    .chain_on_focus_change(move |s: &mut App, focused, _| {
        if !focused
            && s.properties
                .inputs
                .get(&key)
                .is_some_and(|(_, e)| e.is_none())
        {
            s.properties.inputs.remove(&key);
        }
    });
    let mut wrap = col()
        .grow(1.)
        .min_w(0.)
        .gap(3.)
        .child(row().w_full().child(field));
    if let Some((_, Some(error))) = current {
        wrap = wrap.child(kit::muted(error).color(kit::danger_color()).wrap());
    }
    wrap
}
