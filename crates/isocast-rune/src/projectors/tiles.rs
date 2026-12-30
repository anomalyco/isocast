//! The view and the feed subscriptions share a layout. In particular, a
//! scene tile never borrows the program feed while its scene is on air.
use isocast_protocol::api::Method;
use isocast_protocol::projector::{Projector, ProjectorView, scene_target};
use isocast_protocol::{CanvasId, Scene, Transition};
use rune::{Align, Color, Cursor, Cx, El, Family, Key, KeyEvent, TextStyle, Tx, el, row};

use crate::{App, kit, model};

#[derive(Clone, Copy)]
enum Role<'a> {
    Single,
    Preview,
    Program,
    Scene(usize, &'a Scene),
    Extra(CanvasId),
    Empty,
}

struct Tile<'a> {
    role: Role<'a>,
    target: Option<String>,
    bounds: [f32; 4],
    picture: [f32; 4],
    fps: u32,
}

fn tiles<'a>(s: &'a App, p: &Projector, size: (f32, f32)) -> Vec<Tile<'a>> {
    let multi = p.view == ProjectorView::Multiview;
    let setup = s.session.setup.as_deref();
    let layout = p.layout.unwrap_or_default();
    let rects = if multi {
        layout.tiles()
    } else {
        vec![[0., 0., 1., 1.]]
    };
    let mut extras = Vec::new();
    if multi {
        let available = s.session.extra_canvases();
        extras = if p.id.is_empty() {
            available
        } else {
            p.tile_canvases()
                .into_iter()
                .filter(|c| available.contains(c))
                .collect()
        };
        extras.truncate(layout.canvas_tiles());
    }
    let first_extra = rects.len() - extras.len();
    let (pad, gap, head): (f32, f32, f32) = if multi {
        (12., 4., if size.1 < 420. { 18. } else { 28. })
    } else {
        (0., 0., 0.)
    };
    let top = if multi {
        let base = if s.projectors.chrome.get() {
            pad.max(28.)
        } else {
            pad
        };
        base + s.projectors.chrome_top.get()
    } else {
        pad
    };
    let width = (size.0 - 2. * pad + gap).max(0.);
    let height = (size.1 - top - pad + gap).max(0.);
    rects
        .into_iter()
        .enumerate()
        .map(|(i, [x, y, w, h])| {
            let role = match i {
                _ if !multi => Role::Single,
                0 => Role::Preview,
                1 => Role::Program,
                n if n >= first_extra => Role::Extra(extras[n - first_extra]),
                n => setup
                    .and_then(|setup| setup.scenes.get(n - 2))
                    .map_or(Role::Empty, |scene| Role::Scene(n - 1, scene)),
            };
            let canvas = match role {
                Role::Extra(id) => id,
                Role::Single => p.canvas_id(),
                _ => CanvasId::Main,
            };
            let staged = s.session.studio && s.session.preview_on(canvas).is_some();
            let target = match role {
                Role::Single if p.view == ProjectorView::Preview && !staged => None,
                Role::Single => p.target(),
                Role::Program | Role::Extra(_) => Some(canvas.program_target()),
                Role::Preview => staged.then(|| canvas.preview_target()),
                Role::Scene(_, scene) => Some(scene_target(&scene.id)),
                Role::Empty => None,
            };
            let mut format = setup
                .map(|setup| {
                    let main = &setup.canvas;
                    if let Some(extra) = setup.extra_canvas(canvas) {
                        let c = extra.canvas(main);
                        (c.width, c.height, c.fps)
                    } else {
                        (main.width, main.height, main.fps)
                    }
                })
                .unwrap_or((16, 9, 30));
            if let Some(source) = p.source.as_ref().and_then(|id| s.session.running.get(id))
                && let (Some(w), Some(h)) = (source.width, source.height)
            {
                format.0 = w;
                format.1 = h;
            }
            let fps = format.2.clamp(
                1,
                if matches!(role, Role::Scene(..)) {
                    30
                } else {
                    60
                },
            );
            let aspect = format.0.max(1) as f32 / format.1.max(1) as f32;
            let cw = (w * width - gap).max(0.);
            let ch = (h * height - gap).max(0.);
            let room = (ch - head).max(0.);
            let pw = cw.min(room * aspect);
            let ph = pw / aspect;
            Tile {
                role,
                target,
                fps,
                bounds: [pad + x * width, top + y * height, cw, ch],
                picture: [(cw - pw) * 0.5, head + (room - ph) * 0.5, pw, ph],
            }
        })
        .collect()
}

pub fn targets(s: &App) -> Vec<(String, u32, u32, u32)> {
    let Some(v) = &s.projectors.viewer else {
        return Vec::new();
    };
    let Some(p) = &v.projector else {
        return Vec::new();
    };
    let cap = s.layout.preview.projector_rate.max_fps();
    tiles(s, p, (s.width, s.height))
        .into_iter()
        .filter_map(|tile| {
            let [_, _, w, h] = tile.picture;
            let px = |n: f32| ((n * v.scale).round() as u32).max(16);
            let fps = cap.map_or(tile.fps, |cap| tile.fps.min(cap));
            Some((tile.target?, px(w), px(h), fps))
        })
        .collect()
}

fn choose(s: &mut App, id: &str) {
    let current = if s.session.studio {
        s.session.staged()
    } else {
        s.session.on_air()
    };
    if current.is_none_or(|old| old != id) {
        s.choose_scene(id);
    }
}

pub(crate) fn key(s: &mut App, event: &KeyEvent, tx: &mut Tx) -> bool {
    if tx.key_repeat() {
        // Keep a held Escape from falling through to the shell's close action.
        return event.key == Key::Escape;
    }
    let mods = event.mods;
    let close = event.is_command('w')
        || (!cfg!(target_os = "macos")
            && mods.ctrl
            && matches!(&event.key, Key::Text(k) if k.eq_ignore_ascii_case("w")));
    if close && !mods.shift && crate::desktop::plain_command(mods) {
        tx.quit();
        return true;
    }
    if mods.alt || mods.ctrl || mods.cmd || mods.logo {
        return false;
    }
    match &event.key {
        Key::Escape if !mods.shift && s.projectors.full_screen.get() => tx.set_full_screen(false),
        Key::Text(k) if k.eq_ignore_ascii_case("f") => tx.toggle_full_screen(),
        Key::Text(k) if matches!(k.as_bytes(), [b'1'..=b'9']) => {
            let Some(p) = s
                .projectors
                .viewer
                .as_ref()
                .and_then(|v| v.projector.as_ref())
                .filter(|p| p.view == ProjectorView::Multiview)
            else {
                return false;
            };
            let number = usize::from(k.as_bytes()[0] - b'0');
            let Some(id) = tiles(s, p, (s.width, s.height))
                .into_iter()
                .find_map(|tile| match tile.role {
                    Role::Scene(n, scene) if n == number => Some(scene.id.clone()),
                    _ => None,
                })
            else {
                return false;
            };
            choose(s, &id);
        }
        _ => return false,
    }
    true
}

fn caption(s: &App, role: Role<'_>) -> (String, String, Option<Color>) {
    let program = s.session.scene_on(CanvasId::Main);
    let preview = s
        .session
        .preview_on(CanvasId::Main)
        .filter(|_| s.session.studio);
    let name = |id: Option<&String>| {
        id.map(|id| {
            s.session
                .setup
                .as_deref()
                .and_then(|setup| model::find_scene(setup, id))
                .map_or(id.as_str(), model::scene_name)
                .to_owned()
        })
        .unwrap_or_default()
    };
    match role {
        Role::Preview => (
            "PVW".into(),
            if preview.is_some() {
                name(preview)
            } else {
                "Studio Mode off".into()
            },
            Some(kit::onair()),
        ),
        Role::Program => ("PGM".into(), name(program), Some(kit::danger_color())),
        Role::Extra(id) => (
            s.session.canvas_label(id).to_uppercase(),
            name(s.session.scene_on(id)),
            Some(kit::danger_color()),
        ),
        Role::Scene(index, scene) => {
            let tally = if program == Some(&scene.id) {
                Some(kit::danger_color())
            } else if preview == Some(&scene.id) {
                Some(kit::onair())
            } else {
                None
            };
            (
                index.to_string(),
                model::scene_name(scene).to_owned(),
                tally,
            )
        }
        _ => (String::new(), String::new(), None),
    }
}

fn message(s: &App, p: &Projector, tile: &Tile<'_>) -> Option<String> {
    let canvas = match tile.role {
        Role::Single => p.canvas_id(),
        Role::Extra(id) => id,
        _ => CanvasId::Main,
    };
    if !canvas.is_main() {
        if s.session
            .setup
            .as_ref()
            .is_some_and(|setup| !setup.has_canvas(canvas))
        {
            return Some(format!("The setup no longer has a “{canvas}” canvas."));
        }
        if let Some(why) = s
            .session
            .status
            .as_ref()
            .and_then(|x| x.engine.as_ref())
            .and_then(|e| e.canvases.iter().find(|c| c.id == canvas))
            .and_then(|c| c.stopped.as_deref())
        {
            let label = s.session.canvas_label(canvas);
            return Some(format!(
                "{label} stopped. {}",
                model::canvas_recovery(why, &label)
            ));
        }
    }
    if tile.target.is_none() && !matches!(tile.role, Role::Empty) {
        return Some("Turn on Studio Mode to stage a scene".into());
    }
    let target = tile.target.as_deref()?;
    s.feeds.error(target).map(str::to_owned)
}

fn cell(s: &App, p: &Projector, tile: Tile<'_>, index: usize) -> El {
    let [x, y, w, h] = tile.bounds;
    let [px, py, pw, ph] = tile.picture;
    let (tag, name, tally) = caption(s, tile.role);
    let mut face = el().absolute(x, y).size(w, h).clip_soft(0.);
    let mut picture = el()
        .absolute(px, py)
        .size(pw, ph)
        .clip_soft(0.)
        .fill(Color::BLACK);
    if let Some(note) = message(s, p, &tile) {
        picture = picture.center().child(
            kit::muted(note)
                .max_w((pw - 16.).max(0.))
                .wrap()
                .align(Align::Center),
        );
    } else if let Some(target) = &tile.target {
        picture.push_child(s.feeds.picture(target));
    } else {
        picture = picture.fill(kit::panel());
    }
    if !tag.is_empty() {
        let tag_style = if matches!(tile.role, Role::Scene(..)) {
            TextStyle::new(10., 200.).mono()
        } else {
            TextStyle::new(10., 500.).family(Family::Named("Hubot Sans"))
        };
        let head = py.min(28.);
        face.push_child(
            row()
                .absolute(px, py - head)
                .size(pw, head)
                .items_center()
                .px(2.)
                .gap(8.)
                .child(
                    kit::label(&tag)
                        .font(tag_style)
                        .color(tally.unwrap_or_else(kit::dim))
                        .truncate(),
                )
                .child(
                    kit::label(&name)
                        .font(TextStyle::new(12., 400.))
                        .grow(1.)
                        .truncate(),
                ),
        );
    }
    if matches!(tile.role, Role::Program | Role::Preview) {
        for (margin, alpha) in [(0.05, 0.20), (0.10, 0.12)] {
            let scale = 1. - margin * 2.;
            picture.push_child(
                el().absolute(margin * pw, margin * ph)
                    .size(scale * pw, scale * ph)
                    .border(1., Color::WHITE.alpha(alpha))
                    .inert(),
            );
        }
    }
    if let Some(color) = tally {
        picture.push_child(
            el().absolute(0., 0.)
                .w_full()
                .h_full()
                .border(3., color)
                .inert(),
        );
    }
    face.push_child(picture);
    match tile.role {
        Role::Scene(_, scene) => {
            let id = scene.id.clone();
            let cut_id = id.clone();
            face.key(format!("projector-scene-{id}"))
                .role("button")
                .label(format!("{tag} {name}"))
                .focusable(true)
                .tab_always(true)
                .press_on_return()
                .cursor(Cursor::Pointer)
                .focus_ring(2., -1., kit::accent())
                .on_press(move |s: &mut App| choose(s, &id))
                .on_double_press(move |s: &mut App| {
                    // Rune delivers the second press first, so the scene is staged.
                    if s.session.studio {
                        s.take(Some(Transition::default()));
                    } else {
                        s.send(Method::SwitchScene {
                            scene: cut_id.clone(),
                            transition: Some(Transition::default()),
                            canvas: CanvasId::Main,
                        });
                    }
                })
        }
        Role::Preview if tile.target.is_some() => face
            .key("projector-preview")
            .role("group")
            .label(format!("Preview {name}"))
            .on_double_press(|s: &mut App| s.take(None)),
        Role::Single => face
            .key("projector-picture")
            .role("group")
            .label(super::title(&s.session, p))
            .on_double_press(|_: &mut App, tx: &mut Tx| tx.toggle_full_screen()),
        _ => face
            .key(format!("projector-cell-{index}"))
            .role("group")
            .label(format!("{tag} {name}")),
    }
}

pub fn view(s: &App, cx: &mut Cx<App>) -> El {
    let insets = cx.chrome_insets();
    s.projectors
        .chrome
        .set(insets.leading > 0. || insets.trailing > 0.);
    s.projectors.chrome_top.set(insets.top.max(0.));
    s.projectors.full_screen.set(cx.is_full_screen());
    let size = cx.window_size();
    let mut root = el()
        .key("projector")
        .w_full()
        .h_full()
        .fill(Color::BLACK)
        .key_layer(key);
    let Some(p) = s
        .projectors
        .viewer
        .as_ref()
        .and_then(|v| v.projector.as_ref())
    else {
        return root;
    };
    if p.view == ProjectorView::Multiview {
        root = root.fill(kit::stage());
    }
    root.children(
        tiles(s, p, size)
            .into_iter()
            .enumerate()
            .map(|(i, tile)| cell(s, p, tile, i)),
    )
}
