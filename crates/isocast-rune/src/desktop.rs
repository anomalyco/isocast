//! Window composition, menu actions and key routing shared by all desktop hosts.
mod layout;
mod menus;
mod quit;

pub use layout::{Layout, PreviewPrefs};
pub(crate) use layout::{path as prefs_path, read_prefs, write_prefs};
pub use menus::{key, menus};
pub use quit::Quit;

use rune::{Color, Cx, El, col, row};

use crate::{
    App, canvas, controls, daemon::Link, diagnostics, hotkeys, kit, library, mixer, projectors,
    properties, remote, scenes, settings, sources, wizard,
};

pub fn open_panel(s: &mut App, panel: &str) {
    match panel {
        "main" | "default" => {}
        "settings" => settings::open(s),
        "diagnostics" => diagnostics::open(s),
        "hotkeys" => hotkeys::open(s),
        "library" => library::open(s),
        "projectors" => projectors::open(s),
        "remote" => remote::open(s),
        "scenes" | "add-scene" => scenes::add(s),
        "sources" | "add-source" => sources::add(s),
        "wizard" => wizard::open(s),
        "studio" => s.set_studio(true),
        "record" => controls::record(s),
        _ => {
            if let Some(id) = panel.strip_prefix("properties:") {
                properties::open(s, id);
            } else {
                s.error(format!("Unknown panel: {panel}"));
            }
        }
    }
}

fn dialog(s: &App) -> Option<El> {
    if s.quit != Quit::Idle {
        return Some(quit::prompt(s));
    }
    if let Some(c) = &s.confirmation {
        let footer = row()
            .gap(6.)
            .justify_end()
            .child(kit::button("cancel", "Cancel", App::close_dialog))
            .child(kit::primary("confirm", "Confirm", |s| {
                if let Some(c) = s.confirmation.take() {
                    (c.action)(s);
                }
            }));
        return Some(kit::sheet(
            &c.title,
            420.,
            kit::label(&c.body).wrap().w_full(),
            footer,
        ));
    }
    match s.dialog.split(':').next()? {
        "settings" => settings::dialog(s),
        "controls" => controls::dialog(s),
        "scenes" => scenes::dialog(s),
        "sources" => sources::dialog(s),
        "properties" => properties::dialog(s),
        "mixer" => mixer::dialog(s),
        "wizard" => wizard::dialog(s),
        "remote" => remote::dialog(s),
        "projectors" => projectors::dialog(s),
        "library" => library::dialog(s),
        "hotkeys" => hotkeys::dialog(s),
        "diagnostics" => diagnostics::dialog(s),
        _ => None,
    }
}

fn connection(s: &App) -> El {
    let message = match s.session.link {
        Some(Link::Failed) => "Couldn’t connect to the engine",
        Some(Link::IdentityChanged) => "Engine identity changed",
        Some(Link::Mismatch) => "Engine update required",
        Some(Link::Disconnected) => "Reconnecting to the engine…",
        _ => "Connecting to the engine…",
    };
    let mut pane = col()
        .w_full()
        .grow(1.)
        .center()
        .gap(12.)
        .child(kit::title(message));
    if !s.session.link_error.is_empty() {
        pane = pane.child(kit::muted(&s.session.link_error).w(460.).wrap());
    }
    pane.child(kit::button("choose-engine", "Engines…", remote::open))
}

fn workspace(s: &App, cx: &mut Cx<App>) -> El {
    let (width, height) = cx.window_size();
    let mut body = col().key("workspace").w_full().h_full().fill(kit::chrome());
    if cfg!(target_os = "linux") {
        body = body.child(menus::bar(s));
    }
    if s.connected() {
        if s.session.setup.is_some() {
            body = body.child(
                col()
                    .key("stage")
                    .w_full()
                    .min_h(0.)
                    .grow(1.)
                    .clip_soft(0.)
                    .fill(kit::stage())
                    .child(canvas::view(s, cx)),
            );
            if s.layout.transport {
                body = body.child(controls::bar(s));
            }
            if let Some(strip) = layout::docks(s, width, height) {
                body = body.child(strip);
            }
            if s.layout.status {
                body = body.child(controls::status(s));
            }
        } else {
            body = body.child(
                col()
                    .grow(1.)
                    .w_full()
                    .center()
                    .gap(12.)
                    .child(kit::title("Set up Isocast"))
                    .child(kit::primary("setup", "Get Started", wizard::open))
                    .child(kit::quiet("profiles", "Open Profile…", library::open)),
            );
        }
    } else {
        body = body.child(connection(s));
    }
    if let Some(index) = s.menu {
        body = body.child(menus::dropdown(index, s));
    }
    body
}

pub fn view(s: &App, cx: &mut Cx<App>) -> El {
    s.kit.scope(cx, |cx| window(s, cx))
}

fn window(s: &App, cx: &mut Cx<App>) -> El {
    let mut root = if projectors::active(s) {
        projectors::view(s, cx)
    } else {
        workspace(s, cx)
    };
    if let Some(card) = dialog(s) {
        let id = if s.quit != Quit::Idle {
            "quit"
        } else if s.confirmation.is_some() {
            "confirmation"
        } else {
            &s.dialog
        };
        let surface = card
            .key(format!("dialog-{id}"))
            .role("dialog")
            .modal(false, App::close_dialog);
        root = root.child(
            col()
                .key("scrim")
                .absolute(0., 0.)
                .w_full()
                .h_full()
                .center()
                .fill(Color::BLACK.alpha(0.56))
                .child(surface),
        );
    }
    if let Some(notice) = &s.notice {
        let color = if notice.error {
            kit::danger_color()
        } else {
            kit::ink()
        };
        let close = kit::icon("dismiss-notice", "x", "Dismiss", |s| s.notice = None);
        let banner = row()
            .key("notice")
            .role("status")
            .pin(None, None, Some(16.), Some(34.))
            .max_w(520.)
            .center_y()
            .fill(kit::header())
            .border(1., kit::line())
            .radius(6.)
            .px(12.)
            .py(6.)
            .gap(8.)
            .child(kit::label(&notice.message).max_w(448.).wrap().color(color))
            .child(close);
        root = root.child(banner);
    }
    root.on_layout(|s: &mut App, [_, _, w, h]| {
        s.width = w;
        s.height = h;
    })
}

pub fn save(s: &mut App, _: &mut rune::Tx) {
    if !s.headless
        && !projectors::active(s)
        && let Err(e) = s.layout.save()
    {
        eprintln!("Cannot save window layout: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn the_minimum_window_keeps_all_docks_and_the_record_control_reachable() {
        let mut app = App::new(None, true, None, 0);
        let setup = isocast_protocol::Setup::from_toml(include_str!(
            "../../../scripts/screenshots/offscreen.toml"
        ))
        .unwrap();
        app.session
            .confirm(Some(serde_json::to_value(setup).unwrap()), 1);
        app.session.recompute();
        app.session.loaded = true;
        app.session.link = Some(Link::Connected);
        let mut rt = Runtime::new(app, view, (960., 620.), Env::new(true, 1.));
        rt.frame(0.);
        rt.settle_all();
        rt.frame(1. / 60.);
        let (x, y) = rt.find("split-0-1").unwrap();
        let controls = rt.presented("controls").unwrap().0;
        assert!(controls[0] + controls[2] <= 960.);
        assert!(controls[1] + controls[3] <= 620.);
        let before = rt.presented("sources").unwrap().0;
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_move(x + 20., y);
        rt.frame(1. / 60.);
        rt.pointer_up(x + 20., y);
        rt.frame(1. / 60.);
        let after = rt.presented("sources").unwrap().0;
        assert!(after[0] > before[0] && after[2] < before[2]);
        assert_eq!(rt.presented("controls").unwrap().0, controls);
        let (rx, ry) = rt.find("controls-record").unwrap();
        assert!(rx > controls[0] && rx < 960. && ry > controls[1] && ry < 620.);
    }

    #[test]
    fn cancelling_a_confirmation_returns_to_the_previous_sheet() {
        let mut app = App::new(None, true, None, 0);
        app.confirm("Remove source?", "One scene uses it.", |s| s.exit = true);
        app.dialog = "settings".into();
        let mut rt = Runtime::new(app, view, (960., 620.), Env::new(true, 1.));
        rt.click("cancel");
        assert!(rt.state.confirmation.is_none());
        assert_eq!(rt.state.dialog, "settings");
        assert!(!rt.state.exit);
    }

    #[test]
    fn a_failed_stop_cannot_close_a_recording_window() {
        let mut app = App::new(None, true, None, 0);
        app.session.status =
            Some(serde_json::from_value(serde_json::json!({"state":"recording"})).unwrap());
        assert!(!app.can_leave());
        let mut rt = Runtime::new(app, view, (960., 620.), Env::new(true, 1.));
        // No worker is connected. A stop fails like a dropped RPC.
        rt.click("stop-quit");
        assert!(!rt.state.exit);
        assert!(rt.state.notice.as_ref().is_some_and(|n| n.error));
        rt.update(|s, _| assert!(!s.can_leave()));
        rt.click("keep-going");
        assert!(rt.state.exit);
    }
}
