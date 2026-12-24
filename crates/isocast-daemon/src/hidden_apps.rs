//! Apps left out of display sources (`hidden_apps`): `hide_app`,
//! `unhide_app`, and what keeps any other change from showing one again
//! while someone is watching.
//!
//! Every change to the setup is planned in one place, so the rule is checked
//! there: a patch that uncovers an app is refused, a whole setup (undo, a
//! restored version, a file) keeps it hidden, and a display source added
//! meanwhile starts with it hidden. Only `unhide_app` gets past, which MCP
//! leaves to a person. So is adding a window or app source of a hidden app:
//! the app and `isocast` may, agents and plugins are refused.

use std::cell::{Cell, RefCell};

use isocast_protocol::api::{HiddenApps, HideAppParams, SourceHiddenApps, UnhideAppParams};
use isocast_protocol::{DisplaySource, HiddenApp, Source, app_names};

use super::*;

/// How often a change is made again on a setup that changed meanwhile.
const ATTEMPTS: usize = 5;

thread_local! {
    /// The app `unhide_app` is showing again on this thread.
    static UNHIDING: RefCell<Option<String>> = const { RefCell::new(None) };
    /// This thread is putting back a version that was in use before.
    static RESTORING: Cell<bool> = const { Cell::new(false) };
}

pub(crate) struct Restoring;

impl Restoring {
    pub(crate) fn enter() -> Self {
        RESTORING.set(true);
        Self
    }
}

impl Drop for Restoring {
    fn drop(&mut self) {
        RESTORING.set(false);
    }
}

struct Unhiding;

impl Unhiding {
    fn of(id: &str) -> Self {
        UNHIDING.set(Some(id.to_owned()));
        Self
    }

    fn is(app: &HiddenApp) -> bool {
        may_unhide() && UNHIDING.with_borrow(|id| id.as_deref().is_some_and(|id| app.is(id)))
    }
}

impl Drop for Unhiding {
    fn drop(&mut self) {
        UNHIDING.set(None);
    }
}

fn display(source: &Source) -> Option<&DisplaySource> {
    match &source.kind {
        SourceKind::Display(display) => Some(display),
        _ => None,
    }
}

fn display_mut(source: &mut Source) -> Option<&mut DisplaySource> {
    match &mut source.kind {
        SourceKind::Display(display) => Some(display),
        _ => None,
    }
}

/// The apps display source `id` hides, if it is one.
fn hidden<'a>(setup: &'a Setup, id: &str) -> Option<&'a [HiddenApp]> {
    Some(&display(setup.source(id)?)?.hidden_apps)
}

/// Those of `apps` that `list` lacks.
fn missing(apps: &[HiddenApp], list: &[HiddenApp]) -> Vec<HiddenApp> {
    let lacks = |app: &&HiddenApp| !list.iter().any(|other| other.is(&app.id));
    apps.iter().filter(lacks).cloned().collect()
}

/// Whether `source` shows `app` by itself. It is matched as ScreenCaptureKit
/// capture matches it: by bundle id, name or part of the name.
fn captures(source: &Source, app: &HiddenApp) -> bool {
    let query = match &source.kind {
        SourceKind::Window(window) => &window.app,
        SourceKind::Application(application) => &application.app,
        _ => return false,
    };
    let own = query.get(..app.id.len()).is_some_and(|id| app.is(id))
        && matches!(query.as_bytes().get(app.id.len()), None | Some(b'.'));
    own || app.name.to_lowercase().contains(&query.to_lowercase())
}

/// Whether someone asks for this change themselves, in the app or with
/// `isocast`. Agents sign as `mcp`; one that doesn't sign isn't known.
/// Whether the caller is neither a plugin, an MCP client, nor an
/// obs-websocket client (a local client or a paired remote operator window).
fn may_unhide() -> bool {
    PluginCaller::current().is_none()
        && !callers::is_mcp()
        && !matches!(
            callers::current().origin,
            isocast_protocol::caller::Origin::ObsWebsocket { .. }
        )
}

pub(crate) fn by_person() -> bool {
    may_unhide() && matches!(callers::request_by().as_deref(), Some("app" | "cli"))
}

fn name(source: &Source) -> &str {
    source.name.as_deref().unwrap_or(&source.id)
}

impl State {
    /// Whether viewers, a call or a file get what the sources show.
    pub(crate) fn watched(&self) -> bool {
        self.on_air() || self.camera.active() || self.replay.active()
    }

    /// Every app hidden now, or since it is watched.
    pub(crate) fn hidden(&self) -> Vec<HiddenApp> {
        let mut all = self.hidden_while_watched.clone();
        for source in self.setup.iter().flat_map(|setup| &setup.sources) {
            if let Some(display) = display(source) {
                all.extend(missing(&display.hidden_apps, &all));
            }
        }
        all
    }

    /// Before the setup changes: a source that goes takes its list along,
    /// but what comes in its place must not show those apps.
    pub(crate) fn remember_hidden(&mut self) {
        self.hidden_while_watched = match self.watched() {
            true => self.hidden(),
            false => Vec::new(),
        };
    }
}

/// Keep hidden what a whole setup from before would show again while it is
/// watched. Says what it kept.
pub(crate) fn keep(state: &State, target: &mut Setup) -> Vec<String> {
    keep_hidden(state.setup.as_ref().filter(|_| state.watched()), target)
}

pub(crate) fn keep_hidden(current: Option<&Setup>, target: &mut Setup) -> Vec<String> {
    let mut kept = Vec::new();
    for source in &mut target.sources {
        let Some(now) = current.and_then(|setup| hidden(setup, &source.id)) else {
            continue;
        };
        let title = name(source).to_owned();
        let Some(display) = display_mut(source) else {
            continue;
        };
        let mut lost = missing(now, &display.hidden_apps);
        lost.retain(|app| !Unhiding::is(app));
        if !lost.is_empty() {
            kept.push(format!("{} stays hidden in {title}", app_names(&lost)));
            display.hidden_apps.extend(lost);
        }
    }
    kept
}

/// Hide in display sources that `new` adds what is hidden in others while it
/// is watched. Whether it changed any.
pub(crate) fn carry(state: &State, new: &mut Setup, notes: &mut Vec<String>) -> bool {
    let (true, Some(old)) = (state.watched() && native().hides_apps(), &state.setup) else {
        return false;
    };
    carry_hidden(&state.hidden(), old, new, notes)
}

pub(crate) fn carry_hidden(
    apps: &[HiddenApp],
    old: &Setup,
    new: &mut Setup,
    notes: &mut Vec<String>,
) -> bool {
    let mut changed = false;
    for source in &mut new.sources {
        let before = old.source(&source.id).and_then(self::display);
        let title = name(source).to_owned();
        let Some(display) = display_mut(source) else {
            continue;
        };
        // A display source retargeted onto another display while watched must
        // carry other displays' hidden apps too, while leaving its own prior
        // list to `uncovered` so a patch can't drop them in the same edit.
        if before.is_some_and(|before| before.display == display.display) {
            continue;
        }
        let mut lacks = missing(apps, &display.hidden_apps);
        if let Some(before) = before {
            lacks.retain(|app| !before.hidden_apps.iter().any(|was| was.is(&app.id)));
        }
        if !lacks.is_empty() {
            notes.push(format!("{} is hidden in {title} too", app_names(&lacks)));
            display.hidden_apps.extend(lacks);
            changed = true;
        }
    }
    changed
}

/// Apply the live hidden-app list to a `Setup::quick` snapshot: copy `hidden`
/// onto quick display sources, and refuse a quick window/application source
/// matching a hidden app while watched or from a non-local-person caller.
pub(crate) fn guard_quick_snapshot(
    quick: &mut Setup,
    hidden: &[HiddenApp],
    watched: bool,
) -> Result<(), RpcError> {
    guard_quick_with(quick, hidden, watched, native().hides_apps(), |app| {
        native().find_app(&app.id).ok()
    })
}

pub(crate) fn guard_quick_with(
    quick: &mut Setup,
    hidden: &[HiddenApp],
    watched: bool,
    hides_apps: bool,
    really: impl Fn(&HiddenApp) -> Option<HiddenApp>,
) -> Result<(), RpcError> {
    if !hides_apps || hidden.is_empty() {
        return Ok(());
    }
    for source in &mut quick.sources {
        if let Some(display) = display_mut(source) {
            let lacks = missing(hidden, &display.hidden_apps);
            display.hidden_apps.extend(lacks);
        }
    }
    let has_app_source = quick.sources.iter().any(|source| {
        matches!(
            source.kind,
            SourceKind::Window(_) | SourceKind::Application(_)
        )
    });
    if has_app_source && (watched || !callers::is_local_owner() || !by_person()) {
        let mut apps = hidden.to_vec();
        apps.extend(hidden.iter().filter_map(really));
        for source in &quick.sources {
            if let Some(app) = apps.iter().find(|app| captures(source, app)) {
                return Err(RpcError {
                    code: RpcError::NOT_PERMITTED,
                    message: format!(
                        "source: it would show {}, which is hidden. Show the app first in the \
                         screen source's Properties or with `isocast app show` (method \
                         `unhide_app`)",
                        app.label()
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Problems with what `new` hides: apps it would show again while someone
/// watches, or a list this system can't follow. `edited` by a patch, rather
/// than opened as a whole (a file made on a Mac).
pub(crate) fn check(
    state: &State,
    new: &Setup,
    edited: bool,
    problems: &mut Vec<Issue>,
    notes: &mut Vec<String>,
) {
    let old = state.setup.as_ref();
    if !native().hides_apps() {
        return check_unsupported(old, new, edited, problems, notes);
    }
    if let Some(old) = old.filter(|_| state.watched()) {
        problems.extend(uncovered(old, new));
        if !by_person() && !(RESTORING.get() && callers::is_local_owner()) {
            let names = |app: &HiddenApp| native().find_app(&app.id).ok();
            problems.extend(revealed(state.hidden(), names, old, new));
        }
    }
}

/// Sources in `new` that show one of `apps` by itself and didn't in `old`.
/// `really` looks an app up: the name in the list is whatever someone wrote.
pub(crate) fn revealed(
    mut apps: Vec<HiddenApp>,
    really: impl Fn(&HiddenApp) -> Option<HiddenApp>,
    old: &Setup,
    new: &Setup,
) -> Vec<Issue> {
    let added = |source: &&Source| {
        matches!(
            source.kind,
            SourceKind::Window(_) | SourceKind::Application(_)
        ) && old
            .source(&source.id)
            .is_none_or(|was| was.kind != source.kind)
    };
    let added: Vec<&Source> = new.sources.iter().filter(added).collect();
    if added.is_empty() {
        return Vec::new();
    }
    // The same app under both its names.
    apps.extend(apps.iter().filter_map(really).collect::<Vec<_>>());
    let shows = |source: &Source, id: &str| {
        let mut named = apps.iter().filter(|app| app.is(id));
        named.any(|app| captures(source, app))
    };
    let shown = |source: &&Source| {
        let was = old.source(&source.id);
        apps.iter()
            .find(|app| captures(source, app) && !was.is_some_and(|was| shows(was, &app.id)))
    };
    added
        .iter()
        .filter_map(|source| {
            let app = shown(source)?.label();
            Some(Issue {
                path: format!("sources.{}.app", source.id),
                message: format!(
                    "it would show {app}, which is hidden while recording, streaming or on the \
                     virtual camera. Show the app first: a person can, in the screen source's \
                     Properties or with `isocast app show` (method `unhide_app`)"
                ),
            })
        })
        .collect()
}

pub(crate) fn uncovered(old: &Setup, new: &Setup) -> Vec<Issue> {
    let mut issues = Vec::new();
    for source in &new.sources {
        let (Some(before), Some(after)) = (hidden(old, &source.id), display(source)) else {
            continue;
        };
        let mut lost = missing(before, &after.hidden_apps);
        lost.retain(|app| !Unhiding::is(app));
        if !lost.is_empty() {
            issues.push(Issue {
                path: format!("sources.{}.hidden_apps", source.id),
                message: format!(
                    "{} stays hidden in {:?} while recording, streaming or on the virtual \
                     camera. A person can show it again in the source's Properties or with \
                     `isocast app show` (method `unhide_app`)",
                    app_names(&lost),
                    name(source),
                ),
            });
        }
    }
    issues
}

pub(crate) fn check_unsupported(
    old: Option<&Setup>,
    new: &Setup,
    edited: bool,
    problems: &mut Vec<Issue>,
    notes: &mut Vec<String>,
) {
    for source in &new.sources {
        let list = display(source).map_or(&[][..], |display| &display.hidden_apps);
        let before = old.and_then(|old| hidden(old, &source.id));
        let added = missing(list, before.unwrap_or_default());
        if added.is_empty() {
            continue;
        }
        let path = format!("sources.{}.hidden_apps", source.id);
        let reason = isocast_engine::HIDING_NEEDS_A_MAC;
        if edited {
            problems.push(Issue {
                path,
                message: reason.into(),
            });
        } else {
            let apps = app_names(&added);
            notes.push(format!("{path}: {apps} would show here: {reason}"));
        }
    }
}

impl Daemon {
    pub(crate) fn hide_app(&self, params: HideAppParams) -> Result<HiddenApps, RpcError> {
        if !callers::is_local_unrestricted()
            && (params.app.contains(['/', '\\']) || params.app.starts_with('~'))
        {
            return Err(RpcError {
                code: RpcError::NOT_PERMITTED,
                message: "params.app: give an app name or bundle id, not a file path, from a \
                          plugin, MCP client or another computer"
                    .into(),
            });
        }
        let app = native().find_app(&params.app).map_err(|err| RpcError {
            code: match native().hides_apps() {
                true => RpcError::INVALID_PARAMS,
                false => RpcError::UNSUPPORTED,
            },
            message: format!("{err:#}"),
        })?;
        self.change_hidden(params.source.as_deref(), |source| {
            let list = &mut source.hidden_apps;
            list.extend(missing(std::slice::from_ref(&app), list));
        })
    }

    pub(crate) fn unhide_app(&self, params: UnhideAppParams) -> Result<HiddenApps, RpcError> {
        let app = params.app.trim();
        // Plugins, MCP clients and obs-websocket clients act without a person
        // deciding this; paired remote operator windows may still unhide.
        if !may_unhide() {
            let who = if let Some(plugin) = PluginCaller::current() {
                format!("plugin {plugin}")
            } else if callers::is_mcp() {
                "an MCP client".into()
            } else {
                "an obs-websocket client".into()
            };
            return Err(RpcError {
                code: RpcError::NOT_PERMITTED,
                message: format!(
                    "{who} can't show a hidden app; a person can on {}, in the source's \
                     Properties or with `isocast app show`",
                    callers::machine_name()
                ),
            });
        }
        let named = |hidden: &HiddenApp| hidden.is(app) || hidden.name.eq_ignore_ascii_case(app);
        let id = {
            let state = self.state.read();
            let mut all = Vec::new();
            for source in state.setup.iter().flat_map(|setup| &setup.sources) {
                let asked = params.source.as_ref().is_none_or(|id| *id == source.id);
                if let Some(display) = display(source).filter(|_| asked) {
                    all.extend(missing(&display.hidden_apps, &all));
                }
            }
            let found = all.iter().find(|hidden| named(hidden));
            let found = found.map(|hidden| hidden.id.clone());
            found.ok_or_else(|| RpcError {
                code: RpcError::INVALID_PARAMS,
                message: match all.is_empty() {
                    true => format!("app: {app:?} isn't hidden; no app is"),
                    false => format!("app: {app:?} isn't hidden; hidden: {}", app_names(&all)),
                },
            })?
        };
        let _person = Unhiding::of(&id);
        let changed = self.change_hidden(params.source.as_deref(), |source| {
            source.hidden_apps.retain(|hidden| !hidden.is(&id));
        })?;
        let mut state = self.state.lock();
        let still = |setup: &Setup| {
            let mut lists = setup.sources.iter().filter_map(display);
            lists.any(|display| display.hidden_apps.iter().any(|app| app.is(&id)))
        };
        if !state.setup.as_ref().is_some_and(still) {
            state.hidden_while_watched.retain(|app| !app.is(&id));
        }
        Ok(changed)
    }

    /// Edit the lists of display source `only`, or of every one.
    fn change_hidden(
        &self,
        only: Option<&str>,
        edit: impl Fn(&mut DisplaySource),
    ) -> Result<HiddenApps, RpcError> {
        let mut attempt = 1;
        loop {
            let (revision, mut setup) = {
                let state = self.state.read();
                let setup = state.setup.clone();
                let none = || state.no_setup("there is no display source to hide apps from");
                (state.revision, setup.ok_or_else(none)?)
            };
            let displays: Vec<String> = setup
                .sources
                .iter()
                .filter(|source| display(source).is_some())
                .map(|source| source.id.clone())
                .collect();
            if displays.is_empty() || only.is_some_and(|id| !displays.iter().any(|d| d == id)) {
                let there = match displays.is_empty() {
                    true => "none; add one first".into(),
                    false => displays.join(", "),
                };
                return Err(RpcError {
                    code: RpcError::INVALID_PARAMS,
                    message: match only {
                        Some(id) => format!(
                            "source: {id:?} is not a display source; display sources: {there}"
                        ),
                        None => format!("source: display sources: {there}"),
                    },
                });
            }
            let asked = |source: &&mut Source| only.is_none_or(|id| source.id == id);
            for list in setup
                .sources
                .iter_mut()
                .filter(asked)
                .filter_map(display_mut)
            {
                edit(list);
            }
            let applied = self.apply(ApplyParams {
                message: None,
                by: None,
                revision,
                change: Change::Setup(Box::new(setup)),
                live: false,
            });
            let applied = match applied {
                // Someone else's change came first.
                Err(error) if error.code == RpcError::WRONG_STATE && attempt < ATTEMPTS => {
                    if self.state.read().revision == revision {
                        return Err(error);
                    }
                    attempt += 1;
                    continue;
                }
                applied => applied?,
            };
            let state = self.state.read();
            let sources = state.setup.iter().flat_map(|setup| &setup.sources);
            return Ok(HiddenApps {
                revision: applied.revision,
                sources: sources
                    .filter_map(|source| {
                        Some(SourceHiddenApps {
                            source: source.id.clone(),
                            hidden_apps: display(source)?.hidden_apps.clone(),
                        })
                    })
                    .collect(),
                notes: applied.notes,
            });
        }
    }
}
