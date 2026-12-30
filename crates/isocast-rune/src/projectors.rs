//! The control window follows the engine's projector list. Each entry we own
//! gets one Rune process; a projector never starts projectors of its own.
mod tiles;
mod window;

use std::cell::Cell;
use std::collections::HashMap;

use isocast_protocol::CanvasId;
use isocast_protocol::api::{DeviceKind, Event, Method};
use isocast_protocol::projector::{
    CloseParams, MultiviewLayout, OpenParams, Projector, ProjectorView, Projectors,
};
use rune::{Cursor, El, ScrollSpec, Tx, col, el, row};

use crate::palette::Item;
use crate::{App, daemon, engine, kit, model, session::Session};

#[cfg(test)]
pub(crate) use tiles::key;
pub use tiles::{targets, view};
pub use window::placement;

#[derive(Default)]
pub struct State {
    viewer: Option<window::Viewer>,
    chrome: Cell<bool>,
    chrome_top: Cell<f32>,
    full_screen: Cell<bool>,
    list: Projectors,
    children: HashMap<String, window::Child>,
    backoff: HashMap<String, f64>,
    // An event that passed an outstanding list read wins over its reply.
    generation: u64,
    reading: bool,
    link: u64,
    refresh_at: f64,

    // Destination for the next open from the sheet.
    canvas: CanvasId,
    fullscreen: bool,
    display: Option<String>,
}

pub fn init(s: &mut App, target: Option<String>) {
    s.projectors.viewer = target.map(window::Viewer::new);
}

pub fn active(s: &App) -> bool {
    s.projectors.viewer.is_some()
}

pub fn open(s: &mut App) {
    s.projectors.canvas = s.session.edit_canvas();
    s.projectors.refresh_at = 0.0;
    s.open_dialog("projectors", "");
}

/// Called from the same daemon watcher as scene and preview changes. Listing
/// projectors also enumerates capture devices, so avoid polling it per frame.
pub fn event(s: &mut App, event: &Event) {
    if active(s) {
        return;
    }
    match event {
        Event::Projectors { projectors, .. } => {
            let displays = s.projectors.list.displays.clone();
            sync(
                s,
                Projectors {
                    projectors: projectors.clone(),
                    displays,
                },
            );
        }
        Event::DeviceChanged {
            kind: DeviceKind::Display,
            ..
        } => {
            s.projectors.refresh_at = 0.0;
        }
        _ => {}
    }
}

fn sync(s: &mut App, mut list: Projectors) {
    let own = engine::own_projector_owner();
    // A remote window without an identity must not claim the engine's local windows.
    list.projectors
        .retain(|p| p.owner == own && (own.is_some() || engine::is_local()));
    let state = &mut s.projectors;
    state.generation += 1;
    state
        .children
        .retain(|id, _| list.projectors.iter().any(|p| p.id == *id));
    state
        .backoff
        .retain(|id, _| list.projectors.iter().any(|p| p.id == *id));
    if !s.headless {
        for p in &list.projectors {
            if let Some(child) = state.children.get(&p.id) {
                if state.list.displays != list.displays || !state.list.projectors.contains(p) {
                    child.update(p, &list.displays);
                }
            } else if let Some(&until) = state.backoff.get(&p.id)
                && s.now < until
            {
                state.refresh_at = state.refresh_at.min(until);
            } else {
                state.backoff.remove(&p.id);
                let child = window::Child::launch(p, &list.displays, s.waker.clone());
                state.children.insert(p.id.clone(), child);
            }
        }
    }
    if let Some(id) = &state.display
        && !list.displays.iter().any(|d| d.id == *id)
    {
        // Losing a selection must not turn the next open into "full
        // screen on main" while the sheet is open.
        state.fullscreen = false;
        state.display = None;
    }
    state.list = list;
}

/// Nudge open projector windows after saving UI preferences so they reload
/// the updated projector preferences without reopening.
pub fn refresh_prefs(s: &App) {
    if s.headless || active(s) {
        return;
    }
    for p in &s.projectors.list.projectors {
        if let Some(child) = s.projectors.children.get(&p.id) {
            child.update(p, &s.projectors.list.displays);
        }
    }
}

fn refresh(s: &mut App) {
    let generation = s.projectors.generation;
    s.projectors.reading = true;
    s.projectors.refresh_at = f64::INFINITY;
    s.call(Method::ProjectorList, move |s, reply| {
        s.projectors.reading = false;
        let error = match reply {
            Ok(value) => match serde_json::from_value::<Projectors>(value) {
                Ok(mut list) => {
                    if generation != s.projectors.generation {
                        list.projectors = s.projectors.list.projectors.clone();
                    }
                    sync(s, list);
                    return;
                }
                Err(error) => error.to_string(),
            },
            Err(error) if error.is_unknown_method() => return,
            Err(error) => error.to_string(),
        };
        s.projectors.refresh_at = s.now + 5.0;
        if s.dialog == "projectors" {
            s.error(format!("Couldn’t list projectors: {error}"));
        }
    });
}

pub fn poll(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    if active(s) {
        return window::poll(s, now, tx);
    }
    if s.headless && s.dialog != "projectors" {
        return false;
    }
    const LIST: rune::WakeKey = rune::WakeKey::new(u64::from_be_bytes(*b"isoprjls"));
    // A disconnect and a new watch can both arrive within one UI poll.
    let (connected, link) = daemon::link();
    if !connected || !s.connected() {
        s.projectors.refresh_at = 0.0;
        return false;
    }
    if s.projectors.link != link {
        s.projectors.link = link;
        s.projectors.refresh_at = 0.0;
    }
    if !s.projectors.reading && now >= s.projectors.refresh_at {
        refresh(s);
    }
    if s.projectors.refresh_at.is_finite() && !s.projectors.reading {
        tx.wake_at_key(LIST, s.projectors.refresh_at);
    }
    // A native close (including Cmd-Q in a viewer) is also a method-table
    // close. Entries removed by the daemon already lost their receiver.
    let ended: Vec<_> = s
        .projectors
        .children
        .iter_mut()
        .filter_map(|(id, child)| child.finished().map(|result| (id.clone(), result)))
        .collect();
    let changed = !ended.is_empty();
    for (id, result) in ended {
        if let Err(error) = result {
            s.error(format!("Couldn’t show {id}: {error}"));
        }
        close(s, id);
    }
    changed
}

fn close(s: &mut App, id: String) {
    let generation = s.projectors.generation;
    let params = CloseParams {
        id: Some(id.clone()),
        ..Default::default()
    };
    s.call(
        Method::ProjectorClose(params),
        move |s, result| match result {
            Ok(value) if generation == s.projectors.generation => {
                if let Ok(list) = serde_json::from_value(value) {
                    sync(s, list);
                } else {
                    s.projectors.refresh_at = 0.0;
                }
            }
            Ok(_) => s.projectors.refresh_at = 0.0,
            Err(error) => {
                // If the link failed after the native window exited, the
                // next list must be able to launch that entry again, after a
                // short backoff so a failing close cannot spin-respawn it.
                let exited = s
                    .projectors
                    .children
                    .get(&id)
                    .is_some_and(window::Child::exited);
                if exited {
                    s.projectors.children.remove(&id);
                }
                if error.code == Some(isocast_protocol::api::RpcError::INVALID_PARAMS)
                    && error.message.contains("isn't an open projector")
                {
                    s.projectors.backoff.remove(&id);
                    s.projectors.refresh_at = 0.0;
                    return;
                }
                if exited {
                    let until = s.now + 2.0;
                    s.projectors.backoff.insert(id, until);
                    s.projectors.refresh_at = s.projectors.refresh_at.min(until);
                } else {
                    s.projectors.refresh_at = 0.0;
                }
                s.error(format!("Couldn’t close the projector: {error}"));
            }
        },
    );
}

fn show(s: &mut App, mut params: OpenParams) {
    params.fullscreen = Some(s.projectors.fullscreen);
    if s.projectors.fullscreen {
        params.display.clone_from(&s.projectors.display);
    }
    launch(s, params);
}

/// For Search. A projector opened by name is always a window: full screen
/// could land on the screen people are watching.
pub fn actions(s: &App, out: &mut Vec<Item>) {
    const HERE: &str = "Projectors";
    let mut add = |id: String, name: String, params: OpenParams| {
        let open = Item::new(
            format!("projector/{id}/open/window"),
            name,
            HERE,
            move |s| {
                let params = OpenParams {
                    fullscreen: Some(false),
                    ..params.clone()
                };
                launch(s, params);
            },
        );
        out.push(open.also(&["windowed projector"]));
    };
    for canvas in std::iter::once(CanvasId::Main).chain(s.session.extra_canvases()) {
        let (prefix, of) = if canvas.is_main() {
            (String::new(), None)
        } else {
            let label = s.session.canvas_label(canvas);
            (format!("{label} "), Some(canvas.to_string()))
        };
        for (view, name) in [
            (ProjectorView::Program, "Program"),
            (ProjectorView::Preview, "Preview"),
        ] {
            let params = OpenParams {
                view,
                canvas: of.clone(),
                ..Default::default()
            };
            add(
                format!("{canvas}/{name}"),
                format!("Open {prefix}{name} Projector"),
                params,
            );
        }
    }
    for (layout, name) in LAYOUTS {
        let params = OpenParams {
            view: ProjectorView::Multiview,
            layout: Some(layout),
            ..Default::default()
        };
        add(
            format!("multiview/{}", layout.name()),
            format!("Open Multiview: {name}"),
            params,
        );
    }
    let setup = s.session.setup.as_deref();
    for scene in setup.iter().flat_map(|x| &x.scenes) {
        let params = OpenParams {
            view: ProjectorView::Scene,
            scene: Some(scene.id.clone()),
            ..Default::default()
        };
        let name = model::scene_name(scene);
        add(
            format!("scene/{}", scene.id),
            format!("Open Scene Projector: {name}"),
            params,
        );
    }
    let sources = setup.iter().flat_map(|x| &x.sources);
    for src in sources.filter(|src| src.kind.has_video()) {
        let params = OpenParams {
            view: ProjectorView::Source,
            source: Some(src.id.clone()),
            ..Default::default()
        };
        let name = model::source_name(src);
        add(
            format!("source/{}", src.id),
            format!("Open Source Projector: {name}"),
            params,
        );
    }
    for p in &s.projectors.list.projectors {
        let id = p.id.clone();
        out.push(Item::new(
            format!("projector/{id}/window/close"),
            format!("Close {}", title(&s.session, p)),
            HERE,
            move |s| close(s, id.clone()),
        ));
    }
}

const LAYOUTS: [(MultiviewLayout, &str); 3] = [
    (MultiviewLayout::Top8, "Top 8"),
    (MultiviewLayout::Grid3, "3 × 3"),
    (MultiviewLayout::Grid2, "2 × 2"),
];

fn launch(s: &mut App, mut params: OpenParams) {
    if let Some(layout) = params.layout {
        // As in the desktop menu, reserve the last cells for extra programs.
        params.vertical = Some(false);
        params.canvases = Some(
            s.session
                .confirmed_setup()
                .map(|setup| setup.extra_canvas_ids())
                .unwrap_or_default()
                .into_iter()
                .take(layout.canvas_tiles())
                .map(|id| id.to_string())
                .collect(),
        );
    }
    s.call(
        Method::ProjectorOpen(Box::new(params)),
        |s, result| match result {
            Ok(_) => {
                if s.dialog == "projectors" {
                    s.close_dialog();
                }
            }
            Err(error) => s.error(format!("Couldn’t open the projector: {error}")),
        },
    );
}

fn title(session: &Session, p: &Projector) -> String {
    let canvas = p.canvas_id();
    let prefix = if canvas.is_main() {
        String::new()
    } else {
        format!("{} ", session.canvas_label(canvas))
    };
    let setup = session.setup.as_deref();
    match p.view {
        ProjectorView::Program => format!("{prefix}Program Projector"),
        ProjectorView::Preview => format!("{prefix}Preview Projector"),
        ProjectorView::Scene => {
            let id = p.scene.as_deref().unwrap_or_default();
            let name = setup
                .and_then(|setup| model::find_scene(setup, id))
                .map_or(id, model::scene_name);
            format!("{prefix}Scene Projector — {name}")
        }
        ProjectorView::Source => {
            let id = p.source.as_deref().unwrap_or_default();
            let name = setup
                .and_then(|setup| model::find_source(setup, id))
                .map_or(id, model::source_name);
            format!("Source Projector — {name}")
        }
        ProjectorView::Multiview => "Multiview".into(),
    }
}

fn option(key: String, name: &str, selected: bool, action: impl Fn(&mut App) + 'static) -> El {
    row()
        .key(key)
        .w_full()
        .h(30.)
        .items_center()
        .px(8.)
        .gap(8.)
        .role("button")
        .focusable(true)
        .tab_always(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .label(name)
        .fill(if selected {
            kit::selected()
        } else {
            kit::inset()
        })
        .hover_fill(kit::hover())
        .focus_ring(1., -1., kit::accent())
        .child(
            kit::label(name)
                .grow(1.)
                .truncate()
                .help_when_truncated(name),
        )
        .child(if selected {
            kit::label("Selected").color(kit::accent())
        } else {
            kit::muted("Select")
        })
        .on_press(action)
}

fn open_row(key: String, name: &str, params: OpenParams) -> El {
    row()
        .key(key)
        .w_full()
        .h(32.)
        .items_center()
        .px(8.)
        .gap(8.)
        .role("button")
        .focusable(true)
        .tab_always(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .label(format!("Open {name}"))
        .hover_fill(kit::hover())
        .focus_ring(1., -1., kit::accent())
        .child(
            kit::label(name)
                .grow(1.)
                .truncate()
                .help_when_truncated(name),
        )
        .child(kit::muted("Open"))
        .on_press(move |s: &mut App| show(s, params.clone()))
}

pub fn dialog(s: &App) -> Option<El> {
    if s.dialog != "projectors" {
        return None;
    }
    let state = &s.projectors;
    let mut body = col().w_full().gap(8.);
    if !s.connected() {
        body.push_child(kit::muted("Connect to the engine to open projectors."));
    } else {
        if !state.list.projectors.is_empty() {
            body.push_child(
                row()
                    .items_center()
                    .child(kit::title("Open windows").grow(1.))
                    .child(kit::quiet("projectors-close-all", "Close All", |s| {
                        // The local daemon's `all` would also close paired
                        // clients' projectors and clear unplugged displays.
                        let ids: Vec<_> = s
                            .projectors
                            .list
                            .projectors
                            .iter()
                            .map(|p| p.id.clone())
                            .collect();
                        for id in ids {
                            close(s, id);
                        }
                    })),
            );
            for p in &state.list.projectors {
                let id = p.id.clone();
                let label = title(&s.session, p);
                body.push_child(
                    row()
                        .w_full()
                        .items_center()
                        .gap(8.)
                        .px(8.)
                        .child(kit::label(&label).grow(1.).truncate())
                        .child(kit::muted(if !p.shown {
                            "Opening…"
                        } else if p.placement.fullscreen {
                            "Full screen"
                        } else {
                            "Window"
                        }))
                        .child(
                            kit::button(format!("close-{id}"), "Close", move |s| {
                                close(s, id.clone())
                            })
                            .label(format!("Close {label}")),
                        ),
                );
            }
            body.push_child(el().h(1.).w_full().fill(kit::line()));
        }

        body.push_child(
            row()
                .items_center()
                .gap(6.)
                .child(kit::title("Open in").grow(1.))
                .child(kit::toggle(
                    "projectors-window",
                    "Window",
                    !state.fullscreen,
                    |s| s.projectors.fullscreen = false,
                ))
                .child(kit::toggle(
                    "projectors-full",
                    "Full Screen",
                    state.fullscreen,
                    |s| s.projectors.fullscreen = true,
                )),
        );
        if state.fullscreen && engine::is_local() && state.list.displays.len() > 1 {
            for d in &state.list.displays {
                let selected = state.display.as_ref().map_or(d.main, |id| id == &d.id);
                let id = d.id.clone();
                let name = format!(
                    "{} · {} × {}",
                    if d.name.is_empty() {
                        "Display"
                    } else {
                        &d.name
                    },
                    d.width,
                    d.height
                );
                body.push_child(option(
                    format!("projectors-display-{id}"),
                    &name,
                    selected,
                    move |s| {
                        s.projectors.display = Some(id.clone());
                    },
                ));
            }
        }

        let mut grid = row()
            .items_center()
            .gap(6.)
            .child(kit::title("Multiview").grow(1.));
        for (layout, name) in LAYOUTS {
            grid.push_child(
                kit::button(format!("projectors-{}", layout.name()), name, move |s| {
                    show(
                        s,
                        OpenParams {
                            view: ProjectorView::Multiview,
                            layout: Some(layout),
                            ..Default::default()
                        },
                    );
                })
                .label(format!("Open {name} multiview")),
            );
        }
        body.push_child(grid);
        let extra = s.session.extra_canvases();
        let chosen = if extra.contains(&state.canvas) {
            state.canvas
        } else {
            CanvasId::Main
        };
        if !extra.is_empty() {
            body.push_child(kit::title("Canvas"));
            for id in std::iter::once(CanvasId::Main).chain(extra) {
                body.push_child(option(
                    format!("projectors-canvas-{id}"),
                    &s.session.canvas_label(id),
                    chosen == id,
                    move |s| s.projectors.canvas = id,
                ));
            }
        }
        let canvas = (!chosen.is_main()).then(|| chosen.to_string());
        for (view, name) in [
            (ProjectorView::Program, "Program"),
            (ProjectorView::Preview, "Preview"),
        ] {
            body.push_child(open_row(
                format!("projectors-{name}"),
                name,
                OpenParams {
                    view,
                    canvas: canvas.clone(),
                    ..Default::default()
                },
            ));
        }
        if let Some(setup) = s.session.setup.as_deref() {
            if !setup.scenes.is_empty() {
                body.push_child(kit::title("Scenes"));
            }
            for scene in &setup.scenes {
                body.push_child(open_row(
                    format!("projectors-scene-{}", scene.id),
                    model::scene_name(scene),
                    OpenParams {
                        view: ProjectorView::Scene,
                        scene: Some(scene.id.clone()),
                        canvas: canvas.clone(),
                        ..Default::default()
                    },
                ));
            }
            let mut sources = setup
                .sources
                .iter()
                .filter(|src| src.kind.has_video())
                .peekable();
            if sources.peek().is_some() {
                body.push_child(kit::title("Sources"));
            }
            for src in sources {
                body.push_child(open_row(
                    format!("projectors-source-{}", src.id),
                    model::source_name(src),
                    OpenParams {
                        view: ProjectorView::Source,
                        source: Some(src.id.clone()),
                        ..Default::default()
                    },
                ));
            }
        }
    }
    let viewport = col()
        .key("projectors-list")
        .w_full()
        .min_h(0.)
        .max_h((s.height - 170.).clamp(120., 560.))
        .scroll(ScrollSpec::default())
        .child(body);
    let footer = row()
        .w_full()
        .justify_end()
        .child(kit::button("projectors-done", "Done", |s| s.close_dialog()));
    Some(kit::sheet(
        "Projectors and Multiview",
        480.,
        viewport,
        footer,
    ))
}
