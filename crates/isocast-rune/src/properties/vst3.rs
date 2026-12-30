//! A native VST3 effect: which plugin, its own window, and the parameters it
//! reports. The plugin is chosen in the draft, like any filter setting. What
//! the plugin itself holds changes at once: the engine saves that in the live
//! setup as `state`, and the draft follows it here.
use std::collections::HashMap;
use std::rc::Rc;

use isocast_protocol::Setup;
use isocast_protocol::api::{Method, PluginFilterState};
use isocast_protocol::vst3::{
    Vst3EditorStatus, Vst3ListParams, Vst3ParamInfo, Vst3ParamsInfo, Vst3PluginInfo, Vst3Plugins,
    Vst3SetParamParams, Vst3Target,
};
use rune::{Cursor, El, Phase, Shape, Tx, WakeKey, col, el, row};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use super::{Options, State, Tab, Then, apply, choice, fields, filters, line, schema, section};
use crate::session::Session;
use crate::{App, engine, kit};

pub(super) const KIND: &str = "vst3";
/// Which plugin it is, and what that plugin saved. One without the other is
/// another plugin's settings.
pub(super) const PLUGIN: [&str; 3] = ["plugin", "class_id", "plugin_name"];
const SAVED: [&str; 2] = ["state", "controller_state"];

/// How often the plugin is read while its window is open: closing that window
/// is no event.
const WATCH: f64 = 1.5;
/// A slider at rest this long is no longer being dragged.
const QUIET: f64 = 0.3;
/// Parameters drawn at once. Some plugins have thousands.
const ROOM: usize = 48;

/// Outlives the reload after Apply.
#[derive(Default)]
pub(super) struct Rack {
    list: Option<List>,
    listing: bool,
    /// Why there is no list, or no newer one.
    unlisted: String,
    shown: Option<Shown>,
    count: u64,
    /// Parameters sent and not answered, with the value to send after that.
    /// Closing the sheet doesn't lose the last one.
    sent: HashMap<(Target, u32), Option<f64>>,
    /// Open the plugin's window as soon as it is in use.
    pub open: bool,
    /// The setup the draft has caught up with.
    seen: Option<Rc<Setup>>,
}

impl Rack {
    fn forget(&mut self) {
        self.list = None;
        self.unlisted.clear();
        self.shown = None;
        self.open = false;
        self.seen = None;
    }

    fn current(&mut self, id: u64) -> Option<&mut Shown> {
        self.shown.as_mut().filter(|shown| shown.id == id)
    }
}

struct List {
    found: Vst3Plugins,
    /// What the picker calls each of them.
    names: Vec<String>,
}

impl List {
    fn new(found: Vst3Plugins) -> Self {
        let names = names(&found.plugins);
        Self { found, names }
    }

    fn at(&self, f: &Value) -> Option<usize> {
        let path = f["plugin"].as_str()?;
        let plugins = &self.found.plugins;
        let mut inside = (0..plugins.len()).filter(|at| plugins[*at].path == path);
        match f["class_id"].as_str() {
            Some(id) => inside.find(|at| plugins[*at].class_id.eq_ignore_ascii_case(id)),
            // Only a bundle with a single effect can leave out which.
            None => inside.next().filter(|_| inside.next().is_none()),
        }
    }
}

/// By name, and by whatever else it takes to tell two apart.
fn names(plugins: &[Vst3PluginInfo]) -> Vec<String> {
    let mut shared: HashMap<(&str, Option<&str>), usize> = HashMap::new();
    for x in plugins {
        let (name, vendor) = (x.name.as_str(), x.vendor.as_str());
        *shared.entry((name, None)).or_default() += 1;
        *shared.entry((name, Some(vendor))).or_default() += 1;
    }
    plugins
        .iter()
        .map(|x| {
            if shared[&(x.name.as_str(), None)] == 1 {
                return x.name.clone();
            }
            let alone = shared[&(x.name.as_str(), Some(x.vendor.as_str()))] == 1;
            let by = if alone && !x.vendor.is_empty() {
                &x.vendor
            } else {
                &x.path
            };
            format!("{} ({by})", x.name)
        })
        .collect()
}

/// A bundle can hold several effects, so its path alone doesn't say which.
fn identity(x: &Vst3PluginInfo) -> Value {
    json!([x.path, x.class_id])
}

/// One plugin in one filter of the live setup.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Target {
    source: String,
    filter: String,
    plugin: String,
    class_id: String,
}

impl Target {
    fn of(source: &str, f: &Value) -> Option<Self> {
        Some(Self {
            source: source.to_owned(),
            filter: filters::key(f).to_owned(),
            plugin: f["plugin"].as_str()?.to_owned(),
            class_id: f["class_id"].as_str().unwrap_or_default().to_owned(),
        })
    }

    fn is_live(&self, session: &Session) -> bool {
        live(session, &self.source)
            .and_then(|list| find(list, &self.filter))
            .and_then(|f| Self::of(&self.source, f))
            .is_some_and(|now| now == *self)
    }

    fn call(&self) -> Vst3Target {
        Vst3Target {
            source: self.source.clone(),
            filter: self.filter.clone(),
        }
    }
}

/// The plugin the sheet shows, while the live setup has it as drafted.
struct Shown {
    id: u64,
    target: Target,
    info: Option<Vst3ParamsInfo>,
    /// Why it couldn't be read.
    failed: String,
    /// Why the last thing asked of it wasn't done.
    refused: String,
    /// The filter in the setup when it was last found to have changed.
    live: Value,
    stale: bool,
    reading: bool,
    read_at: f64,
    /// Not to be read again before this.
    wait: f64,
    /// Counts what was asked of it and answered. A reading from before the
    /// latest of those is out of date.
    changes: u64,
    /// Its window is opening or closing.
    busy: bool,
    query: String,
    room: usize,
}

impl Shown {
    fn new(id: u64, target: Target) -> Self {
        Self {
            id,
            target,
            info: None,
            failed: String::new(),
            refused: String::new(),
            live: Value::Null,
            stale: true,
            reading: false,
            read_at: 0.,
            wait: 0.,
            changes: 0,
            busy: false,
            query: String::new(),
            room: ROOM,
        }
    }

    fn param(&mut self, id: u32) -> Option<&mut Vst3ParamInfo> {
        self.info.as_mut()?.params.iter_mut().find(|p| p.id == id)
    }

    fn has_window(&self) -> bool {
        self.info.as_ref().is_some_and(|info| info.editor_open)
    }
}

fn find<'a>(list: &'a Value, id: &str) -> Option<&'a Value> {
    list.as_array()?
        .iter()
        .find(|f| f["kind"] == KIND && filters::key(f) == id)
}

fn find_mut<'a>(source: &'a mut Value, id: &str) -> Option<&'a mut Value> {
    source
        .get_mut(filters::AUDIO)?
        .as_array_mut()?
        .iter_mut()
        .find(|f| f["kind"] == KIND && filters::key(f) == id)
}

/// The source's audio filters in the live setup.
fn live<'a>(session: &'a Session, source: &str) -> Option<&'a Value> {
    session.setup_json()?["sources"]
        .as_array()?
        .iter()
        .find(|src| src["id"] == source)?
        .get(filters::AUDIO)
}

/// The filter being edited, if it is one of these.
fn drafted(p: &State) -> Option<&Value> {
    let sel = p.filter.as_ref()?;
    if p.tab != Tab::Filters || sel.list != filters::AUDIO {
        return None;
    }
    find(&p.source[filters::AUDIO], &sel.key)
}

/// Its plugin, unless the draft has another one or other settings for it.
fn in_use(s: &App) -> Option<Target> {
    let draft = drafted(&s.properties)?;
    let now = find(live(&s.session, &s.arg)?, filters::key(draft))?;
    let same = ["plugin", "class_id", "state", "controller_state"]
        .into_iter()
        .all(|field| draft[field] == now[field]);
    if same { Target::of(&s.arg, now) } else { None }
}

/// The plugin's name, for a filter that wasn't given one of its own.
pub(super) fn name(f: &Value) -> Option<&str> {
    let number = |rest: &str| {
        rest.strip_prefix('-')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let unnamed = filters::key(f)
        .strip_prefix(KIND)
        .is_some_and(|rest| rest.is_empty() || number(rest));
    f["plugin_name"]
        .as_str()
        .filter(|name| f["kind"] == KIND && unnamed && !name.trim().is_empty())
}

/// Take over what the engine saved for a plugin since the draft was made.
/// Apply would otherwise take that for someone else's edit, or undo it.
pub(super) fn sync(s: &mut App) {
    let p = &mut s.properties;
    let Some(list) = live(&s.session, &s.arg).and_then(Value::as_array) else {
        return;
    };
    for now in list.iter().filter(|f| f["kind"] == KIND) {
        let id = filters::key(now);
        let Some(was) = find_mut(&mut p.original, id) else {
            continue;
        };
        // Another plugin is an edit, not something it saved.
        let same = was["plugin"] == now["plugin"]
            && (was["class_id"].is_null() || was["class_id"] == now["class_id"]);
        if !same {
            continue;
        }
        let mut draft = find_mut(&mut p.source, id)
            .filter(|f| f["plugin"] == was["plugin"] && f["class_id"] == was["class_id"]);
        for field in ["class_id", "plugin_name", "state", "controller_state"] {
            if was[field] == now[field] {
                continue;
            }
            // Settings reset in the draft stay reset.
            if let Some(f) = draft.as_deref_mut()
                && f[field] == was[field]
            {
                fields::set(f, field, now[field].clone());
            }
            fields::set(was, field, now[field].clone());
        }
    }
}

/// For a filter's patch: another plugin never gets the last one's settings,
/// whatever the engine has saved that this window hasn't heard of.
pub(super) fn separate(before: &Value, after: &Value, update: &mut Map<String, Value>) {
    let same = before["plugin"] == after["plugin"] && before["class_id"] == after["class_id"];
    if after["kind"] == KIND && !same {
        for field in SAVED {
            update.entry(field).or_insert(Value::Null);
        }
    }
}

fn choose(p: &mut State, plugin: Option<&Vst3PluginInfo>) {
    let Some(id) = drafted(p).map(|f| filters::key(f).to_owned()) else {
        return;
    };
    // Back to the one in use, with the settings it has there.
    let used = find(&p.original[filters::AUDIO], &id)
        .filter(|f| {
            let class = f["class_id"].as_str().unwrap_or_default();
            plugin.is_some_and(|x| {
                f["plugin"] == x.path.as_str() && x.class_id.eq_ignore_ascii_case(class)
            })
        })
        .cloned();
    let from = match (&used, plugin) {
        (Some(used), _) => used.clone(),
        (None, Some(x)) => {
            json!({"plugin": x.path, "class_id": x.class_id, "plugin_name": x.name})
        }
        (None, None) => Value::Null,
    };
    let Some(f) = find_mut(&mut p.source, &id) else {
        return;
    };
    for field in PLUGIN.into_iter().chain(SAVED) {
        fields::set(f, field, from[field].clone());
    }
    let field = "sidechain_source";
    if plugin.is_none_or(|x| !x.has_sidechain) {
        fields::set(f, field, Value::Null);
    } else if let Some(used) = used
        && f[field].is_null()
    {
        fields::set(f, field, used[field].clone());
    }
    p.error.clear();
}

fn ask<T: DeserializeOwned>(
    s: &mut App,
    method: Method,
    done: impl FnOnce(&mut App, Result<T, String>) + 'static,
) {
    s.call(method, move |s, reply| {
        let result = reply.map_err(|e| e.message).and_then(|value| {
            serde_json::from_value(value).map_err(|e| format!("Unexpected engine reply: {e}"))
        });
        done(s, result);
    });
}

fn scan(s: &mut App, rescan: bool) {
    let rack = &mut s.properties.vst3;
    if std::mem::replace(&mut rack.listing, true) {
        return;
    }
    rack.unlisted.clear();
    let method = Method::Vst3List(rescan.then_some(Vst3ListParams { rescan }));
    ask::<Vst3Plugins>(s, method, |s, reply| {
        let rack = &mut s.properties.vst3;
        rack.listing = false;
        match reply {
            Ok(found) => {
                rack.list = Some(List::new(found));
                // It may have been installed or repaired since.
                if let Some(shown) = &mut rack.shown {
                    shown.stale |= !shown.failed.is_empty();
                }
            }
            Err(error) => rack.unlisted = error,
        }
    });
}

fn read(s: &mut App) {
    let Some(shown) = &mut s.properties.vst3.shown else {
        return;
    };
    shown.stale = false;
    shown.reading = true;
    let (id, changes) = (shown.id, shown.changes);
    let method = Method::Vst3Params(shown.target.call());
    ask::<Vst3ParamsInfo>(s, method, move |s, reply| {
        let now = s.now;
        let Some(shown) = s.properties.vst3.current(id) else {
            return;
        };
        shown.reading = false;
        shown.read_at = now;
        match reply {
            Ok(_) if shown.changes != changes => shown.stale = true,
            Ok(info) => {
                shown.failed.clear();
                shown.info = Some(info);
            }
            Err(error) => {
                shown.failed = error;
                shown.info = None;
            }
        }
    });
}

fn retry(s: &mut App) {
    if let Some(shown) = &mut s.properties.vst3.shown {
        shown.failed.clear();
        shown.refused.clear();
        shown.stale = true;
    }
}

/// Open the plugin's own window, or bring it to the front, or close it.
fn window(s: &mut App, open: bool) {
    let Some(shown) = &mut s.properties.vst3.shown else {
        return;
    };
    if std::mem::replace(&mut shown.busy, true) {
        return;
    }
    shown.refused.clear();
    let id = shown.id;
    let target = shown.target.call();
    let method = if open {
        Method::Vst3OpenEditor(target)
    } else {
        Method::Vst3CloseEditor(target)
    };
    ask::<Vst3EditorStatus>(s, method, move |s, reply| {
        let Some(shown) = s.properties.vst3.current(id) else {
            if let Err(error) = reply {
                s.error(error);
            }
            return;
        };
        shown.busy = false;
        shown.changes += 1;
        shown.stale = true;
        match reply {
            Ok(status) => {
                if let Some(info) = &mut shown.info {
                    info.editor_open = status.open;
                }
            }
            Err(error) => shown.refused = error,
        }
    });
}

fn snap(value: f64, steps: i32) -> f64 {
    let value = value.clamp(0., 1.);
    if steps > 1 {
        let steps = f64::from(steps);
        (value * steps).round() / steps
    } else {
        value
    }
}

fn set(s: &mut App, id: u64, param: u32, value: f64) {
    let rack = &mut s.properties.vst3;
    let Some(shown) = rack.shown.as_mut().filter(|shown| shown.id == id) else {
        return;
    };
    let Some(p) = shown.param(param) else { return };
    let value = snap(value, p.step_count);
    if !value.is_finite() || p.value == value {
        return;
    }
    p.value = value;
    shown.changes += 1;
    shown.refused.clear();
    let key = (shown.target.clone(), param);
    if let Some(next) = rack.sent.get_mut(&key) {
        *next = Some(value);
    } else {
        send(s, key, value);
    }
}

/// One call per parameter at a time. What it moves through meanwhile is
/// skipped, and where it ends up is always sent.
fn send(s: &mut App, key: (Target, u32), value: f64) {
    let param = key.1;
    let Vst3Target { source, filter } = key.0.call();
    let method = Method::Vst3SetParam(Vst3SetParamParams {
        source,
        filter,
        param_id: param,
        value,
    });
    s.properties.vst3.sent.insert(key.clone(), None);
    ask::<Vst3ParamInfo>(s, method, move |s, reply| {
        let next = s.properties.vst3.sent.remove(&key).flatten();
        // Not to a plugin that has taken its place since.
        let next = next.filter(|_| reply.is_ok() && key.0.is_live(&s.session));
        let now = s.now;
        let shown = s.properties.vst3.shown.as_mut();
        if let Some(shown) = shown.filter(|shown| shown.target == key.0) {
            shown.changes += 1;
            shown.wait = now + QUIET;
            match reply {
                Ok(answer) => {
                    if let Some(p) = shown.param(param) {
                        p.display = answer.display;
                        if next.is_none() {
                            p.value = answer.value;
                        }
                    }
                }
                Err(error) => {
                    shown.refused = error;
                    shown.stale = true;
                }
            }
        }
        if let Some(value) = next {
            send(s, key, value);
        }
    });
}

pub(crate) fn poll(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    const WAKE: WakeKey = WakeKey::new(u64::from_be_bytes(*b"isovst31"));
    let (changed, due) = follow(s, now, tx.window_visible() || s.headless);
    if let Some(at) = due {
        tx.wake_at_key(WAKE, at);
    } else {
        tx.cancel_wake(WAKE);
    }
    changed
}

/// Keep the draft and what is shown up to date with the live setup. Returns
/// whether something changed, and when to look again.
fn follow(s: &mut App, now: f64, visible: bool) -> (bool, Option<f64>) {
    if s.dialog != "properties" || !s.connected() {
        s.properties.vst3.forget();
        return (false, None);
    }
    if s.properties.saving {
        return (false, None);
    }
    let moved = match (&s.properties.vst3.seen, &s.session.setup) {
        (Some(seen), Some(setup)) => !Rc::ptr_eq(seen, setup),
        (seen, setup) => seen.is_some() || setup.is_some(),
    };
    if moved {
        sync(s);
        s.properties.vst3.seen = s.session.setup.clone();
    }
    if drafted(&s.properties).is_none() {
        let rack = &mut s.properties.vst3;
        rack.shown = None;
        rack.open = false;
        return (moved, None);
    }
    let mut changed = moved;
    let rack = &s.properties.vst3;
    if rack.list.is_none() && !rack.listing && rack.unlisted.is_empty() {
        scan(s, false);
        changed = true;
    }
    let target = in_use(s);
    let rack = &mut s.properties.vst3;
    let renewed = rack.shown.as_ref().map(|shown| &shown.target) != target.as_ref();
    if renewed {
        rack.count += 1;
        let id = rack.count;
        rack.shown = target.map(|target| Shown::new(id, target));
        changed = true;
    }
    if std::mem::take(&mut rack.open) {
        window(s, true);
    }
    if (moved || renewed)
        && let Some(shown) = &mut s.properties.vst3.shown
        && let Some(filter) =
            live(&s.session, &s.arg).and_then(|list| find(list, &shown.target.filter))
        && shown.live != *filter
    {
        shown.live = filter.clone();
        shown.stale = true;
    }
    let rack = &s.properties.vst3;
    let Some(shown) = &rack.shown else {
        return (changed, None);
    };
    let busy = shown.reading
        || shown.busy
        || rack.list.as_ref().is_some_and(|x| !x.found.available)
        || rack.sent.keys().any(|(target, _)| *target == shown.target);
    let due = if busy {
        None
    } else if shown.stale {
        Some(shown.wait)
    } else {
        (visible && shown.has_window()).then_some(shown.read_at + WATCH)
    };
    if due.is_some_and(|at| now >= at) {
        read(s);
        return (changed, None);
    }
    (changed, due)
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// As tall as a row's label with one line in it.
fn note(text: impl Into<String>) -> El {
    kit::muted(text).wrap_anywhere().py(6.)
}

fn wrong(text: &str) -> El {
    note(kit::sentence(text)).color(kit::danger_color())
}

fn picker(s: &App, f: &Value) -> El {
    let rack = &s.properties.vst3;
    let at = rack.list.as_ref().and_then(|list| list.at(f));
    let mut options: Options = vec![(Value::Null, "None".into())];
    let mut now = Value::Null;
    if let (Some(list), Some(at)) = (&rack.list, at) {
        now = identity(&list.found.plugins[at]);
    } else if let Some(path) = f["plugin"].as_str() {
        let mut name = f["plugin_name"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| file_name(path))
            .to_owned();
        if let Some(list) = rack.list.as_ref().filter(|list| list.found.available) {
            let failed = list.found.failed.iter().any(|x| x.path == path);
            name.push_str(if failed { " (failed)" } else { " (missing)" });
        }
        now = json!([path, f["class_id"]]);
        options.push((now.clone(), name));
    }
    if let Some(list) = &rack.list {
        let names = list.names.iter().cloned();
        options.extend(list.found.plugins.iter().map(identity).zip(names));
    }
    if !engine::is_local() {
        // Its name alone: without options there is nothing to press.
        let name = options.into_iter().find(|(plugin, _)| *plugin == now);
        let name = name.map_or_else(String::new, |(_, name)| name);
        return choice(s, "plugin", "Plugin", &json!(name), Vec::new(), |_, _| {});
    }
    let current = now.clone();
    let pick = choice(
        s,
        "plugin",
        "Plugin",
        &current,
        options,
        move |s, picked| {
            if picked == now {
                return;
            }
            let list = s.properties.vst3.list.as_ref();
            let plugin = list
                .and_then(|list| list.found.plugins.iter().find(|x| identity(x) == picked))
                .cloned();
            if plugin.is_some() || picked.is_null() {
                choose(&mut s.properties, plugin.as_ref());
            }
        },
    );
    let label = if rack.listing {
        "Scanning…"
    } else {
        "Rescan"
    };
    let rescan = kit::button("properties/vst3/rescan", label, |s| scan(s, true))
        .min_w(100.)
        .shrink_by(0.);
    row()
        .gap(8.)
        .items_start()
        .child(pick.grow(1.).min_w(0.))
        .child(if rack.listing {
            rescan.disabled(true).inert().opacity(0.4)
        } else {
            rescan
        })
}

/// What there is to say about the plugins on the engine's computer.
fn about_list(rack: &Rack) -> Option<El> {
    if !rack.unlisted.is_empty() {
        return Some(wrong(&rack.unlisted));
    }
    let found = &rack.list.as_ref()?.found;
    if !found.available {
        return Some(wrong(
            "The isocast-vst3 helper is not installed beside isocastd.",
        ));
    }
    if let Some(first) = found.failed.first() {
        let name = file_name(&first.path);
        let text = match found.failed.len() {
            1 => format!("1 plugin failed to scan: {name}"),
            n => format!("{n} plugins failed to scan: {name} and {} more", n - 1),
        };
        let why: Vec<_> = found
            .failed
            .iter()
            .take(8)
            .map(|x| format!("{}: {}", file_name(&x.path), x.error))
            .collect();
        return Some(note(text).help(why.join("\n")));
    }
    if !found.plugins.is_empty() {
        return None;
    }
    Some(note(match found.folders.first() {
        Some(folder) => format!("No VST3 audio effects in {}", folder.display()),
        None => "No VST3 audio effects found.".to_owned(),
    }))
}

/// Whether to offer a sidechain: the plugin has an input for one, or one is
/// set and can be cleared.
pub(super) fn takes_sidechain(s: &App, f: &Value) -> bool {
    let rack = &s.properties.vst3;
    let listed = rack
        .list
        .as_ref()
        .and_then(|list| list.found.plugins.get(list.at(f)?));
    let read = rack.shown.as_ref().and_then(|shown| shown.info.as_ref());
    !f["sidechain_source"].is_null()
        || listed.is_some_and(|x| x.has_sidechain)
        || read.is_some_and(|info| info.has_sidechain)
}

/// Why the engine passes the sound through without it.
fn trouble(s: &App, target: &Target) -> Option<String> {
    let sources = &s.session.setup.as_deref()?.sources;
    let i = sources.iter().position(|src| src.id == target.source)?;
    let j = sources[i]
        .audio_filters
        .iter()
        .position(|f| f.key() == target.filter)?;
    let path = format!("sources[{i}].audio_filters[{j}]");
    let engine = s.session.status.as_ref()?.engine.as_ref()?;
    let run = engine.audio_filters.iter().find(|run| {
        run.path == path
            && run.kind == KIND
            && run.state != PluginFilterState::Running
            && run.reason.is_some()
    })?;
    let why = run.reason.as_deref()?.trim_end_matches('.');
    // It gave up on a plugin that kept failing.
    let gone = run.failures > 0 && run.state == PluginFilterState::Off;
    Some(if gone {
        format!("{why}. Turn the filter off and on to restart it.")
    } else {
        format!("{why}.")
    })
}

pub(super) fn editor(s: &App, body: El, f: &Value, settings: &[schema::Field]) -> El {
    let rack = &s.properties.vst3;
    let local = engine::is_local();
    let mut body = body.child(line("Plugin", picker(s, f)));
    if !local {
        let words = "Choose plugins and open plugin windows on the engine’s computer.";
        body = body.child(line("", note(words)));
    }
    if let Some(about) = about_list(rack) {
        body = body.child(line("", about));
    }
    body = fields::append(s, body, f, settings);
    let available = rack.list.as_ref().is_none_or(|list| list.found.available);
    if f["plugin"].is_null() || !available {
        return body;
    }
    let shown = rack.shown.as_ref();
    if local {
        body = body.child(line("", window_buttons(shown)));
    }
    let Some(shown) = shown else {
        return body.child(line("", note("Apply changes to load the plugin.")));
    };
    if !shown.refused.is_empty() {
        body = body.child(line("", wrong(&shown.refused)));
    }
    let info = shown.info.as_ref();
    let stopped = !shown.failed.is_empty() || info.is_some_and(|info| !info.running);
    let why = if shown.failed.is_empty() {
        trouble(s, &shown.target)
            .or_else(|| stopped.then(|| "The plugin isn’t running.".to_owned()))
    } else {
        Some(shown.failed.clone())
    };
    if let Some(why) = why {
        let why = wrong(&why).grow(1.).flex_basis(0.).min_w(0.);
        let mut says = row().gap(8.).items_start().child(why);
        if stopped {
            says.push_child(kit::button("properties/vst3/retry", "Retry", retry).shrink_by(0.));
        }
        body = body.child(line("", says));
    }
    let Some(info) = info else {
        if shown.failed.is_empty() {
            body = body.child(line("", note("Loading plugin…")));
        }
        return body;
    };
    if info.latency_samples > 0 {
        let n = info.latency_samples;
        let samples = if n == 1 { "sample" } else { "samples" };
        let text = format!("{:.1} ms ({n} {samples})", f64::from(n) / 48.);
        body = body.child(line("Plugin latency", note(text)));
    }
    parameters(body, shown, info)
}

fn window_buttons(shown: Option<&Shown>) -> El {
    let open = shown.is_some_and(Shown::has_window);
    let label = if open {
        "Show Interface"
    } else {
        "Open Interface"
    };
    let show = kit::button("properties/vst3/open", label, |s| {
        if s.properties.vst3.shown.is_some() {
            window(s, true);
        } else {
            apply(s, Then::OpenPlugin);
        }
    });
    let mut buttons = row().gap(6.).child(show);
    if open {
        let close = kit::quiet("properties/vst3/close", "Close Interface", |s| {
            window(s, false)
        });
        buttons.push_child(close);
    }
    if shown.is_some_and(|shown| shown.busy) {
        buttons.inert().opacity(0.4)
    } else {
        buttons
    }
}

fn parameters(mut body: El, shown: &Shown, info: &Vst3ParamsInfo) -> El {
    let id = shown.id;
    let all: Vec<_> = info.params.iter().filter(|p| !p.hidden).collect();
    if all.is_empty() {
        return body;
    }
    body = body.child(section("Parameters"));
    if all.len() > ROOM {
        let key = "properties/vst3/search";
        let search = kit::field(key, &shown.query, "Search", move |s, text| {
            if let Some(shown) = s.properties.vst3.current(id) {
                shown.query = text;
                shown.room = ROOM;
            }
        });
        let search = search.label("Search parameters");
        body = body.child(line("", row().child(search)));
    }
    let query = shown.query.trim().to_lowercase();
    let found: Vec<_> = all
        .into_iter()
        .filter(|p| query.is_empty() || p.title.to_lowercase().contains(&query))
        .collect();
    if found.is_empty() {
        return body.child(line("", note("No matching parameters.")));
    }
    for p in found.iter().take(shown.room) {
        body = body.child(parameter(id, p));
    }
    if found.len() > shown.room {
        let more = kit::button("properties/vst3/more", "Show More", move |s| {
            if let Some(shown) = s.properties.vst3.current(id) {
                shown.room += ROOM;
            }
        });
        body = body.child(line("", row().child(more)));
    }
    body
}

/// Its value as the plugin writes it, with the unit unless that is in there.
fn readout(p: &Vst3ParamInfo) -> String {
    let (text, unit) = (p.display.trim(), p.units.trim());
    if text.is_empty() {
        format!("{:.0}%", p.value * 100.)
    } else if unit.is_empty() || text.to_lowercase().ends_with(&unit.to_lowercase()) {
        text.to_owned()
    } else {
        format!("{text} {unit}")
    }
}

fn parameter(shown: u64, p: &Vst3ParamInfo) -> El {
    let id = p.id;
    let title = [&p.title, &p.short_title]
        .into_iter()
        .map(|title| title.trim())
        .find(|title| !title.is_empty())
        .map_or_else(|| format!("Parameter {id}"), str::to_owned);
    let text = readout(p);
    if p.read_only {
        return line(&title, kit::label(text).wrap_anywhere().py(5.));
    }
    if p.step_count == 1 {
        let on = p.value >= 0.5;
        let key = format!("properties/vst3/param/{id}");
        let toggle = kit::toggle(key, &title, on, move |s| {
            set(s, shown, id, if on { 0. } else { 1. });
        });
        return line("", toggle);
    }
    let slider = slider(shown, p, &title, &text);
    let value = kit::mono(&text)
        .shrink()
        .truncate()
        .help_when_truncated(text);
    let control = row()
        .h(28.)
        .center_y()
        .gap(10.)
        .child(col().grow(1.).min_w(0.).child(slider))
        .child(row().w(96.).justify_end().child(value));
    line(&title, control)
}

/// Drawn as the mixer's balance slider, filled from the left.
fn slider(shown: u64, p: &Vst3ParamInfo, title: &str, text: &str) -> El {
    const RADIUS: f32 = 5.;
    let id = p.id;
    let value = p.value.clamp(0., 1.);
    let first = p.default_value.clamp(0., 1.);
    let step = if p.step_count > 1 {
        1. / f64::from(p.step_count)
    } else {
        0.01
    };
    let fraction = value as f32;
    el().key(format!("properties/vst3/param/{id}"))
        .role("slider")
        .label(title)
        .range_value(value, 0., 1.)
        .range_step(step)
        .a11y_value(text)
        .help(format!("{title}: {text}. Double-click to reset."))
        .focusable(true)
        .tab_always(true)
        .focus_ring(1., 1., kit::accent())
        .cursor(Cursor::ResizeEw)
        .w_full()
        .h(22.)
        .instant_changes()
        .shape_with(move |[w, h], _| {
            let span = (w - 2. * RADIUS).max(0.);
            let x = RADIUS + span * fraction;
            let top = h / 2. - 1.;
            Shape::with_capacity(3)
                .rounded_rect([RADIUS, top, span, 2.], 1., kit::control())
                .rounded_rect([RADIUS, top, x - RADIUS, 2.], 1., kit::accent())
                .rounded_rect(
                    [x - RADIUS, h / 2. - RADIUS, 2. * RADIUS, 2. * RADIUS],
                    RADIUS,
                    kit::ink(),
                )
        })
        .on_drag(move |s: &mut App, drag, tx| {
            let span = (drag.w - 2. * RADIUS).max(1.);
            if drag.phase == Phase::Down {
                let offset = drag.x - (RADIUS + span * fraction);
                let held = if offset.abs() <= RADIUS { offset } else { 0. };
                drag.set_data_xy([fraction, held]);
            }
            let [start, offset] = drag.data_xy();
            let value = if drag.cancelled() {
                f64::from(start)
            } else if drag.clicks == 2 {
                first
            } else {
                f64::from((drag.x - RADIUS - offset) / span)
            };
            tx.instant();
            set(s, shown, id, value);
        })
        .on_step(move |s: &mut App, count, tx| {
            let n = if tx.mods().shift { 10. } else { 1. };
            let now = s.properties.vst3.current(shown);
            let now = now.and_then(|shown| shown.param(id)).map(|p| p.value);
            if let Some(now) = now {
                set(s, shown, id, now + f64::from(count) * step * n);
            }
        })
        .on_step_limit(move |s: &mut App, end, _| set(s, shown, id, if end { 1. } else { 0. }))
        .on_set_value(move |s: &mut App, value, _| set(s, shown, id, value))
}
