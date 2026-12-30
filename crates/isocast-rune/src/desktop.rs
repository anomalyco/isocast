//! Window composition, menu actions and key routing shared by all desktop hosts.
mod layout;
mod menus;
mod quit;

#[cfg(target_os = "macos")]
pub(crate) use layout::preview_video_layer;
pub use layout::{Layout, PreviewPrefs, PreviewResolution, ProjectorRate};
pub(crate) use layout::{lines, path as prefs_path, read_prefs, stage_height, write_prefs};
pub use menus::menus;
pub(crate) use menus::{menu_actions, plain_command};
pub use quit::Quit;

use rune::{Color, Cx, El, Transition, col, row};

use crate::{
    App, alerts, canvas, controls, cues, daemon::Link, diagnostics, history, hotkeys, kit, library,
    mixer, palette, projectors, properties, remote, scenes, settings, shows, sources, wizard,
};

pub(crate) const QUIT_STALL_SECONDS: f64 = quit::STALL_SECONDS;

pub fn key(s: &mut App, e: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
    // Holding Return outside the canvas must not re-fire Studio Mode's Take
    // through `menus::key` -> `canvas::key` once `DOUBLE_CLICK` elapses.
    // Nothing else in `menus::key` or `settings::key` handles `Key::Enter`.
    if e.key == rune::Key::Enter && tx.key_repeat() {
        return false;
    }
    menus::key(s, e, tx)
}

pub fn open_panel(s: &mut App, panel: &str) {
    match panel {
        "main" | "default" => {}
        "settings" => settings::open(s),
        "diagnostics" => diagnostics::open(s),
        "hotkeys" => hotkeys::open(s),
        "library" => library::open(s),
        "history" => history::open(s),
        "shows" => shows::open(s),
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
            } else if let Some(id) = panel.strip_prefix("settings:") {
                settings::open_at(s, id);
            } else {
                s.error(format!("Unknown panel: {panel}"));
            }
        }
    }
}

fn dialog(s: &App) -> Option<El> {
    if s.quit != Quit::Stopping {
        s.quit_stopping.set(None);
    }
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
        "history" => history::dialog(s),
        "cues" => cues::dialog(s),
        "shows" => shows::dialog(s),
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
    pane.child(kit::button(
        "choose-engine",
        "Remote Engines…",
        remote::open,
    ))
}

fn workspace(s: &App, cx: &mut Cx<App>) -> El {
    let (width, height) = cx.window_size();
    let mut body = col().key("workspace").w_full().h_full().fill(kit::chrome());
    if cfg!(target_os = "linux") {
        body = body.child(menus::bar(s));
    }
    if s.connected() {
        if s.session.setup.is_some() {
            body = body.child(palette::behind_monitors(s, || {
                col()
                    .key("stage")
                    .w_full()
                    .min_h(0.)
                    .grow(1.)
                    .clip_soft(0.)
                    .fill(kit::stage())
                    .child(canvas::view(s, cx))
            }));
            s.lines.set(layout::lines(s));
            body = body.children(alerts::strip(s)).children(cues::strip(s));
            if s.layout.transport {
                body = body.child(palette::behind_rest(s, "transport", || controls::bar(s)));
            }
            if s.layout.visible.contains(&true) {
                let docks = || layout::docks(s, width, height);
                body = body.child(palette::behind_rest(s, "docks", docks));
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
    // Every letter typed is a new scope, and lays out what is in it again.
    if palette::is_open(s) {
        window(s, cx)
    } else {
        s.kit.scope(cx, |cx| window(s, cx))
    }
}

fn window(s: &App, cx: &mut Cx<App>) -> El {
    s.palette.drawing();
    let mut root = if projectors::active(s) {
        projectors::view(s, cx)
    } else {
        workspace(s, cx)
    };
    let cover = s.cover.in_sheets().clone();
    if let Some(card) = cx.provide(&cover, |_| dialog(s)) {
        let id = if s.quit != Quit::Idle {
            "quit"
        } else if s.confirmation.is_some() {
            "confirmation"
        } else {
            &s.dialog
        };
        // It comes and goes with the scrim. A sheet that follows another one
        // takes its place at once: two half-seen sheets can't be read.
        let surface = card
            .key(format!("dialog-{id}"))
            .role("dialog")
            .transition(Transition::none())
            .animated_changes()
            .modal(false, App::dismiss_dialog);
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
    if !projectors::active(s) {
        let search = |cx: &mut Cx<App>| cx.provide(&cover, |_| palette::view(s));
        let overlay = if palette::is_open(s) {
            s.kit.scope(cx, search)
        } else {
            search(cx)
        };
        root = root.children(overlay);
    }
    if let Some(notice) = &s.notice {
        let color = if notice.error {
            kit::danger_color()
        } else {
            kit::ink()
        };
        let close = kit::icon("dismiss-notice", "x", "Dismiss", |s| s.notice = None);
        let offer = notice.offer(&s.session).filter(|_| !s.busy_with_dialog());
        let offer = offer.map(|offer| {
            let run = offer.run.clone();
            kit::button("notice-offer", offer.label, move |s| run(s)).shrink_by(0.)
        });
        // Above the docks, or, with a sheet up, in the corner away from its
        // buttons.
        let sheet = s.busy_with_dialog();
        let above = if sheet || projectors::active(s) || !s.connected() {
            34.
        } else {
            layout::below_stage(s, s.height) + 10.
        };
        let side = Some(16.);
        let (left, right) = if sheet { (side, None) } else { (None, side) };
        let banner = row()
            // A sheet sends it to the other side: another place, not a trip.
            .key(if sheet { "notice:sheet" } else { "notice" })
            .role("status")
            .instant_changes()
            .pin(left, None, right, Some(above))
            .max_w(520.)
            .center_y()
            .justify_between()
            .fill(kit::header())
            .border(1., kit::line())
            .radius(6.)
            .px(12.)
            .py(6.)
            .gap(8.)
            .child(
                kit::label(&notice.message)
                    .max_w(if offer.is_some() { 380. } else { 448. })
                    .wrap()
                    .color(color),
            )
            .child(row().center_y().gap(8.).children(offer).child(close));
        root = root.child(banner);
    }
    root.on_layout(|s: &mut App, [_, _, w, h]| {
        s.width = w;
        s.height = h;
        s.palette.changed(true);
    })
}

pub fn save(s: &mut App, _: &mut rune::Tx) {
    if !s.headless
        && !projectors::active(s)
        && let Err(e) = s.layout.save().and_then(|()| s.palette.save())
    {
        eprintln!("Cannot save window layout: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::Desk;
    use rune::{Chrome, ChromeInsets, Env, Key, Mods, Runtime};

    fn connected_app(projector: Option<&str>, studio: bool) -> App {
        let mut app = App::new(projector, true, None, 0);
        let setup = isocast_protocol::Setup::from_toml(include_str!(
            "../../../scripts/screenshots/offscreen.toml"
        ))
        .unwrap();
        let active = setup.scenes[0].id.clone();
        let staged = setup.scenes.get(1).unwrap_or(&setup.scenes[0]).id.clone();
        app.session
            .confirm(Some(serde_json::to_value(setup).unwrap()), 1);
        app.session.recompute();
        app.session.scene = Some(active);
        app.session.preview = studio.then_some(staged);
        app.session.studio = studio;
        app.session.loaded = true;
        app.session.link = Some(Link::Connected);
        app
    }

    fn settle(rt: &mut Runtime<App>) {
        rt.frame(0.);
        rt.settle_all();
        rt.frame(1. / 60.);
    }

    fn insets_with(leading: f32, trailing: f32) -> ChromeInsets {
        let mut insets = ChromeInsets::default();
        insets.leading = leading;
        insets.trailing = trailing;
        insets
    }

    #[test]
    fn the_transport_repeats_only_a_hidden_controls_dock() {
        for docked in [true, false] {
            let mut app = connected_app(None, false);
            app.layout.visible[4] = docked;
            let mut rt = Runtime::new(app, view, (1280., 800.), Env::new(true, 1.));
            settle(&mut rt);
            assert_eq!(rt.presented("controls-record").is_some(), docked);
            for key in ["stream", "record", "studio"] {
                let shown = rt.presented(&format!("transport-{key}")).is_some();
                assert_eq!(shown, !docked, "{key}");
            }
            // Nothing is being recorded.
            for key in ["pause", "split", "marker"] {
                assert!(rt.presented(&format!("transport-{key}")).is_none(), "{key}");
            }
        }
    }

    #[test]
    fn stage_header_clears_window_controls_without_shifting_the_scene_title() {
        let inset = Chrome::DEFAULT.titlebar_inset();
        assert!(inset > 0.);
        for &(w, h) in &[(1280., 800.), (960., 620.)] {
            let mut rt = Runtime::new(connected_app(None, false), view, (w, h), Env::new(true, 1.));
            settle(&mut rt);

            let fmt0 = rt.presented("canvas:editor:format").unwrap().0;
            let name0 = rt.presented("canvas:editor:name").unwrap().0;
            let view0 = rt.presented("canvas:view").unwrap().0;
            assert!((fmt0[0] - 14.).abs() <= 0.5, "{w}x{h}: {fmt0:?}");
            assert!(
                (name0[0] + name0[2] / 2. - w / 2.).abs() <= 0.5,
                "{w}x{h}: {name0:?}"
            );
            assert!(
                (view0[0] + view0[2] - (w - 14.)).abs() <= 0.5,
                "{w}x{h}: {view0:?}"
            );

            // LTR macOS traffic lights: leading clears the buttons, title stays centered.
            rt.set_chrome_insets(insets_with(inset, 0.));
            settle(&mut rt);
            let fmt_ltr = rt.presented("canvas:editor:format").unwrap().0;
            let name_ltr = rt.presented("canvas:editor:name").unwrap().0;
            let view_ltr = rt.presented("canvas:view").unwrap().0;
            // All of it on the buttons' centre line, and on the row's without them.
            // Elsewhere the menu bar is above the row.
            if cfg!(target_os = "macos") {
                let line = crate::canvas::LIGHTS.1 + Chrome::TRAFFIC_LIGHT / 2.;
                for r in [fmt_ltr, name_ltr, view_ltr] {
                    assert!((r[1] + r[3] / 2. - line).abs() <= 0.5, "{w}x{h}: {r:?}");
                }
                for r in [fmt0, name0, view0] {
                    assert!((r[1] + r[3] / 2. - 14.).abs() <= 0.5, "{w}x{h}: {r:?}");
                }
            }
            assert!(
                (fmt_ltr[0] - (inset + 14.)).abs() <= 0.5,
                "{w}x{h} LTR: {fmt_ltr:?}"
            );
            assert!(
                fmt_ltr[0] + fmt_ltr[2] <= name_ltr[0] + 0.5,
                "{w}x{h} LTR overlap"
            );
            assert!(
                (name_ltr[0] + name_ltr[2] / 2. - w / 2.).abs() <= 0.5,
                "{w}x{h} LTR: {name_ltr:?}"
            );
            assert!(
                (view_ltr[0] + view_ltr[2] - (w - 14.)).abs() <= 0.5,
                "{w}x{h} LTR: {view_ltr:?}"
            );

            // RTL macOS traffic lights: trailing clears the buttons, title stays centered.
            rt.set_chrome_insets(insets_with(0., inset));
            settle(&mut rt);
            let fmt_rtl = rt.presented("canvas:editor:format").unwrap().0;
            let name_rtl = rt.presented("canvas:editor:name").unwrap().0;
            let view_rtl = rt.presented("canvas:view").unwrap().0;
            assert!((fmt_rtl[0] - 14.).abs() <= 0.5, "{w}x{h} RTL: {fmt_rtl:?}");
            assert!(
                (name_rtl[0] + name_rtl[2] / 2. - w / 2.).abs() <= 0.5,
                "{w}x{h} RTL: {name_rtl:?}"
            );
            assert!(
                (view_rtl[0] + view_rtl[2] - (w - inset - 14.)).abs() <= 0.5,
                "{w}x{h} RTL: {view_rtl:?}"
            );

            // Full screen clears insets back to the resting margin.
            rt.set_chrome_insets(ChromeInsets::default());
            settle(&mut rt);
            let fmt_fs = rt.presented("canvas:editor:format").unwrap().0;
            assert!((fmt_fs[0] - 14.).abs() <= 0.5, "{w}x{h} FS: {fmt_fs:?}");
        }
    }

    #[test]
    fn studio_headers_and_multiview_tiles_clear_the_titlebar_band_when_controls_overlap() {
        let inset = Chrome::DEFAULT.titlebar_inset();

        // Short Studio window: header drops below the 28 pt titlebar band under chrome insets.
        let mut short = Runtime::new(
            connected_app(None, true),
            view,
            (1280., 620.),
            Env::new(true, 1.),
        );
        settle(&mut short);
        let head_plain = short.presented("canvas:editor:head").unwrap().0;
        // Linux draws the menu bar in the window, above the stage.
        assert!(
            cfg!(target_os = "linux") || head_plain[1] < 28.,
            "expected tight studio header: {head_plain:?}"
        );
        short.set_chrome_insets(insets_with(inset, 0.));
        settle(&mut short);
        let head_chrome = short.presented("canvas:editor:head").unwrap().0;
        assert!(
            head_chrome[1] >= 28.,
            "studio header overlapped traffic lights: {head_chrome:?}"
        );
        let editor_rect = short.presented("canvas:editor").unwrap().0;
        let targets = canvas::targets(&short.state);
        assert!(
            (targets[0].2 as f32 - editor_rect[3]).abs() <= 1.5,
            "targets must match inset slot"
        );

        // Tall Studio window: already well below 28 pt, so layout is unchanged.
        let mut tall = Runtime::new(
            connected_app(None, true),
            view,
            (1280., 800.),
            Env::new(true, 1.),
        );
        settle(&mut tall);
        let tall_plain = tall.presented("canvas:editor:head").unwrap().0;
        assert!(
            tall_plain[1] > 28.,
            "expected roomy studio header: {tall_plain:?}"
        );
        tall.set_chrome_insets(insets_with(inset, 0.));
        settle(&mut tall);
        assert_eq!(tall.presented("canvas:editor:head").unwrap().0, tall_plain);

        // Zooming the tall Studio window to Canvas (100%) still clears the 28 pt band.
        tall.click("canvas:zoom");
        settle(&mut tall);
        tall.click("canvas:menu:actual");
        settle(&mut tall);
        let zoomed = tall.presented("canvas:editor:head").unwrap().0;
        assert!(
            zoomed[1] >= 28.,
            "100% studio header overlapped traffic lights: {zoomed:?}"
        );

        // Windowed Multiview projector pushes top tiles below the 28 pt titlebar band.
        for &(w, h) in &[(1280., 720.), (640., 360.)] {
            let mut mv = Runtime::new(
                connected_app(Some("multiview"), false),
                view,
                (w, h),
                Env::new(true, 1.),
            );
            settle(&mut mv);
            assert!((mv.presented("projector-cell-0").unwrap().0[1] - 12.).abs() <= 0.5);
            mv.set_chrome_insets(insets_with(inset, 0.));
            settle(&mut mv);
            let cell = mv.presented("projector-cell-0").unwrap().0;
            assert!(
                cell[1] >= 28.,
                "multiview {w}x{h} overlapped traffic lights: {cell:?}"
            );
            mv.set_chrome_insets(ChromeInsets::default());
            settle(&mut mv);
            assert!((mv.presented("projector-cell-0").unwrap().0[1] - 12.).abs() <= 0.5);
        }
    }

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
    fn every_setting_can_be_opened_marked_and_reached() {
        use crate::desk::Desk;
        let mut desk = Desk::new();
        let entries = settings::entries(&desk.rt.state);
        assert!(entries.len() > 40);
        for entry in &entries {
            desk.rt.update(|s, _| settings::open_at(s, entry.id));
            desk.settle();
            desk.settle();
            let row = format!("settings/row/{}", entry.id);
            let id = entry.id;
            if desk.rt.state.dialog != "settings" {
                assert!(
                    ["remote", "diagnostics", "controls:camera"].contains(&&*desk.rt.state.dialog)
                );
                desk.rt.update(|s, _| s.close_dialog());
                continue;
            }
            desk.shows(entry.page);
            let [_, y, _, h] = desk
                .rt
                .presented(&row)
                .unwrap_or_else(|| panic!("no row: {id}"))
                .0;
            let [_, top, _, height] = desk
                .rt
                .presented(&format!("settings/page/{}", entry.page))
                .unwrap()
                .0;
            assert!(y + h > top && y < top + height, "{id} is out of view");
            desk.rt.update(|s, _| s.close_dialog());
            desk.settle();
        }
    }

    fn search(desk: &mut Desk, text: &str) {
        desk.press(Key::Command('k'), Mods::CMD, false);
        desk.typing(text);
    }

    fn enter(desk: &mut Desk) {
        desk.press(Key::Enter, Mods::NONE, false);
    }

    fn focused(desk: &Desk) -> Option<String> {
        let all = desk.rt.elements();
        all.into_iter().find(|e| e.focused).and_then(|e| e.key)
    }

    #[test]
    fn search_finds_things_by_the_words_people_use() {
        let mut desk = Desk::new();
        desk.setup["sources"][0] = serde_json::json!({"id": "camera", "name": "Logi 4K", "kind": "camera", "device": "Logi"});
        desk.changed("renamed");
        desk.wait(1.);
        assert_eq!(desk.rt.state.session.revision, desk.revision);
        for (typed, first) in [
            ("go live", "Start Streaming"),
            ("start rec", "Start Recording"),
            ("strec", "Start Recording"),
            ("sr", "Start Recording"),
            ("recrod", "Start Recording"),
            ("stert streming", "Start Streaming"),
            ("brb", "Switch to Be Right Back"),
            ("br", "Switch to Be Right Back"),
            ("b", "Switch to Be Right Back"),
            ("be right", "Switch to Be Right Back"),
            ("intro", "Switch to Intro"),
            ("bitrate", "Video bitrate"),
            ("fps", "Frame rate"),
            ("import from obs", "Profiles and Scene Collections…"),
            ("preferences", "Settings…"),
            ("webcam", "Select Logi 4K"),
            ("chapters", "Past Shows…"),
            ("panic", "Cover"),
            ("save clip", "Save Replay"),
            ("podcast", "Switch to Scene Collection Podcast"),
            ("fade", "Set Transition to Fade"),
            ("multiview", "Projectors and Multiview…"),
            ("sl", "Select Slides"),
            ("mute mic", "Mute Mic"),
            ("mu", "Mute Mic"),
            ("int", "Switch to Intro"),
            // One vague word never goes live.
            ("stream", "Stream Details…"),
            ("start", "Start Recording"),
            ("start stream", "Start Streaming"),
        ] {
            search(&mut desk, typed);
            let (rows, chosen) = palette::found(&desk.rt.state);
            assert!(!rows.is_empty(), "{typed}: nothing");
            assert_eq!(
                rows[0].0,
                first,
                "{typed}: {:#?}",
                &rows[..rows.len().min(6)]
            );
            assert_eq!(chosen.as_deref(), Some(first), "{typed}");
            desk.press(Key::Escape, Mods::NONE, false);
            assert!(!palette::is_open(&desk.rt.state));
        }
        // Near misses only show when nothing was typed right.
        search(&mut desk, "intro");
        let (rows, _) = palette::found(&desk.rt.state);
        assert!(
            rows.iter().all(|(name, _)| name.contains("Intro")),
            "{rows:#?}"
        );
        desk.press(Key::Escape, Mods::NONE, false);
        // Nor does a name hold it up that could be typed in endless ways:
        // trying them all, this wouldn't come to an end.
        desk.setup["scenes"][1]["name"] = serde_json::json!("ab ".repeat(30).trim());
        desk.changed("long");
        desk.wait(1.);
        search(&mut desk, "aaaaaaaaaaaaaaaaaaaaz");
        assert!(palette::found(&desk.rt.state).0.is_empty());
        desk.press(Key::Escape, Mods::NONE, false);
        search(&mut desk, "zzxq");
        assert!(palette::found(&desk.rt.state).0.is_empty());
        desk.shows("No results");
        desk.calls.clear();
        enter(&mut desk);
        assert!(palette::is_open(&desk.rt.state) && desk.calls.is_empty());
    }

    /// Every row is a thing to do, never a switch: what it says is what Enter
    /// does, and what is so already it leaves alone.
    #[test]
    fn search_never_does_the_opposite_of_what_its_row_says() {
        let mut desk = Desk::new();
        let mute = |on: bool| serde_json::json!({"muted": on});
        search(&mut desk, "mute mic");
        // Someone mutes it first. The row that is chosen still says Mute.
        desk.setup["sources"][3]["audio"] = mute(true);
        desk.changed("agent");
        desk.wait(1.);
        let muted = ("Mute Mic".to_owned(), "Muted".to_owned());
        let (rows, chosen) = palette::found(&desk.rt.state);
        assert_eq!(chosen.as_deref(), Some("Mute Mic"));
        assert_eq!(rows.last(), Some(&muted));
        desk.calls.clear();
        enter(&mut desk);
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);
        assert!(palette::is_open(&desk.rt.state));
        desk.press(Key::Escape, Mods::NONE, false);
        // Typed when it is so already, Enter doesn't take the next best.
        search(&mut desk, "mute mic");
        let (rows, chosen) = palette::found(&desk.rt.state);
        assert!(rows.len() > 1 && rows.last() == Some(&muted), "{rows:#?}");
        assert_eq!(chosen, None);
        enter(&mut desk);
        assert!(desk.calls.is_empty() && palette::is_open(&desk.rt.state));
        desk.press(Key::Escape, Mods::NONE, false);

        search(&mut desk, "unmute mic");
        assert_eq!(
            palette::found(&desk.rt.state).1.as_deref(),
            Some("Unmute Mic")
        );
        enter(&mut desk);
        let (_, params) = desk.asks("apply");
        let patch = &params["patch"]["sources"][0];
        assert_eq!(
            *patch,
            serde_json::json!({"id": "mic", "audio": mute(false)})
        );
        assert!(!palette::is_open(&desk.rt.state));

        // A take that a hotkey starts meanwhile isn't stopped by a row that
        // says Start.
        let mut desk = Desk::new();
        search(&mut desk, "start recording");
        desk.status["state"] = serde_json::json!("recording");
        desk.wait(4.);
        let (rows, chosen) = palette::found(&desk.rt.state);
        assert!(rows.contains(&("Start Recording".into(), "Recording".into())));
        assert_eq!(chosen.as_deref(), Some("Start Recording"));
        enter(&mut desk);
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);
        // Nor does a vague word end the take that is running.
        desk.press(Key::Escape, Mods::NONE, false);
        search(&mut desk, "rec");
        let (rows, chosen) = palette::found(&desk.rt.state);
        assert_eq!(chosen.as_deref(), Some("Recording Details…"), "{rows:#?}");
        // And "go live" on air doesn't end the stream.
        desk.press(Key::Escape, Mods::NONE, false);
        desk.status["stream"] = serde_json::json!({
            "id": "main", "service": "twitch", "server": "rtmp://127.0.0.1/live",
            "state": "live", "enabled": true, "key_set": true
        });
        desk.wait(4.);
        search(&mut desk, "go live");
        let (rows, _) = palette::found(&desk.rt.state);
        assert!(rows.contains(&("Start Streaming".into(), "Live".into())));
        assert!(rows[0].0 != "Stop Streaming", "{rows:#?}");
        enter(&mut desk);
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);
    }

    /// Rows that put the show on air or end some of it.
    const CAREFUL: [&str; 8] = [
        "Start Streaming",
        "Stop Streaming",
        "Stop Recording",
        "Cancel Start",
        "Pause Recording",
        "Stop Replay Buffer",
        "Stop Virtual Camera",
        "Uncover",
    ];

    fn on_air(desk: &mut Desk, covered: bool) {
        desk.status["state"] = serde_json::json!("recording");
        desk.status["stream"] = serde_json::json!({
            "id": "main", "service": "twitch", "server": "rtmp://127.0.0.1/live",
            "state": "live", "enabled": true, "key_set": true
        });
        if covered {
            desk.status["cover"] =
                serde_json::json!({"on": true, "scene": "brb", "muted": ["mic"]});
        }
        desk.wait(4.);
        desk.wait(4.);
    }

    #[test]
    fn of_equal_answers_what_is_done_live_comes_first_and_what_is_so_already_last() {
        let mut desk = Desk::new();
        desk.setup["sources"].as_array_mut().unwrap().push(
            serde_json::json!({"id": "music", "name": "Music", "kind": "tone", "frequency": 440}),
        );
        desk.changed("music");
        desk.wait(1.);
        let names = |desk: &mut Desk, text: &str| {
            search(desk, text);
            let (rows, chosen) = palette::found(&desk.rt.state);
            desk.press(Key::Escape, Mods::NONE, false);
            let names: Vec<_> = rows.into_iter().map(|(name, _)| name).collect();
            (names, chosen)
        };
        let (rows, chosen) = names(&mut desk, "mu");
        assert_eq!(rows[..3], ["Mute Music", "Mute Mic", "Music Properties…"]);
        assert_eq!(chosen.as_deref(), Some("Mute Music"));
        let at = |rows: &[String], name: &str| rows.iter().position(|row| row == name).unwrap();
        let setting = at(&rows, "Mute microphones while covered");
        assert!(at(&rows, "Music Properties…") < setting, "{rows:#?}");
        assert_eq!(rows.last().unwrap(), "Unmute Music");
        // The one that shows the source comes before the one that sets it up.
        let (rows, _) = names(&mut desk, "sl");
        assert_eq!(
            rows[..3],
            ["Select Slides", "Hide Slides", "Slides Properties…"]
        );

        // A bare name never shows or hides by itself what viewers see, not even
        // when there is nothing left to select.
        desk.rt.update(|s, _| s.select("camera-inset"));
        for (verb, other) in [("Hide", "show"), ("Show", "hide")] {
            let (rows, chosen) = names(&mut desk, "camera");
            assert_eq!(rows[0], format!("{verb} Camera"));
            assert_eq!(chosen, None, "{rows:#?}");
            search(&mut desk, "camera");
            desk.calls.clear();
            enter(&mut desk);
            assert!(desk.calls.is_empty(), "{:?}", desk.calls);
            desk.press(Key::Escape, Mods::NONE, false);
            // Its verb does, once it can.
            let (_, chosen) = names(&mut desk, &format!("{verb} cam"));
            assert_eq!(chosen, Some(format!("{verb} Camera")));
            let (_, chosen) = names(&mut desk, &format!("{other} cam"));
            assert_ne!(chosen, Some(format!("{verb} Camera")));

            let items = desk.setup["scenes"][0]["items"].as_array_mut().unwrap();
            let camera = items.iter_mut().find(|item| item["id"] == "camera-inset");
            camera.unwrap()["visible"] = serde_json::json!(false);
            desk.changed("hidden");
            desk.wait(1.);
        }

        // Already on it: Enter doesn't take something else that answers.
        desk.status["scene"] = serde_json::json!("brb");
        desk.wait(4.);
        let (rows, chosen) = names(&mut desk, "be right");
        assert_eq!(rows.last().unwrap(), "Switch to Be Right Back");
        assert!(rows.len() > 1 && chosen.is_none(), "{rows:#?}");
    }

    #[test]
    fn a_vague_word_never_comes_first_to_going_live_or_ending_something() {
        for (live, covered) in [(false, false), (true, false), (true, true)] {
            let mut desk = Desk::new();
            if live {
                on_air(&mut desk, covered);
            }
            for word in [
                "streaming",
                "recording",
                "start",
                "stop",
                "pause",
                "end",
                "live",
                "uncove",
                "virtual",
                "replay",
                "buffer",
            ] {
                for end in 1..=word.len() {
                    let typed = &word[..end];
                    search(&mut desk, typed);
                    let (rows, chosen) = palette::found(&desk.rt.state);
                    let careful = |name: &str| CAREFUL.contains(&name);
                    assert!(
                        !chosen.as_deref().is_some_and(careful),
                        "{typed}: {chosen:?}"
                    );
                    // First only when nothing else answers.
                    if rows.first().is_some_and(|(name, _)| careful(name)) {
                        assert_eq!(chosen, None, "{typed}: {rows:#?}");
                        let state = |at: &str| !matches!(at, "Controls");
                        let others = rows
                            .iter()
                            .filter(|(name, at)| !careful(name) && !state(at));
                        assert_eq!(others.count(), 0, "{typed}: {rows:#?}");
                    }
                    desk.press(Key::Escape, Mods::NONE, false);
                }
            }
        }
    }

    #[test]
    fn nothing_typed_lists_scenes_before_outputs_and_never_a_stop_near_the_top() {
        let mut desk = Desk::new();
        search(&mut desk, "");
        let first = |desk: &Desk, n: usize| {
            let (rows, chosen) = palette::found(&desk.rt.state);
            assert_eq!(chosen, None);
            let names = rows.into_iter().take(n).map(|(name, _)| name);
            names.collect::<Vec<_>>()
        };
        let scenes = [
            "Switch to Main",
            "Switch to Intro",
            "Switch to Be Right Back",
        ];
        let rows = first(&desk, 5);
        assert_eq!(rows[0], "Cover");
        assert_eq!(rows[1..4], scenes);
        assert_eq!(rows[4], "Start Streaming");
        desk.press(Key::Escape, Mods::NONE, false);

        // Whatever the arrows choose is in sight, clear of the fading end.
        search(&mut desk, "");
        let in_sight = |desk: &Desk| {
            let chosen = palette::chosen_row(&desk.rt.state).unwrap();
            let at = |key: &str| desk.rt.presented(key).expect(key).0;
            let (row, view) = (at(&chosen), at("palette:view"));
            row[1] >= view[1] - 0.5 && row[1] + row[3] <= view[1] + view[3] + 0.5
        };
        for _ in 0..30 {
            desk.key(Key::Down);
            desk.wait(0.1);
            assert!(in_sight(&desk));
        }
        for _ in 0..31 {
            desk.key(Key::Up);
            desk.wait(0.1);
            assert!(in_sight(&desk));
        }
        desk.press(Key::Escape, Mods::NONE, false);

        // Used a moment ago or not, and with one scene to go to or none.
        for used in [
            "output/record/marker",
            "output/record/pause",
            "output/stream/run",
            "output/record/run",
        ] {
            palette::used(&mut desk.rt.state, used);
        }
        desk.setup["scenes"].as_array_mut().unwrap().truncate(1);
        desk.changed("one scene");
        desk.status["scene"] = serde_json::json!("main");
        on_air(&mut desk, false);
        search(&mut desk, "");
        let rows = first(&desk, usize::MAX);
        let ends = [
            "Stop Streaming",
            "Stop Recording",
            "Pause Recording",
            "Split into a New Take",
            "Add Marker",
        ];
        assert_eq!(rows[0], "Cover");
        let at = |name: &str| rows.iter().position(|row| row == name);
        assert!(at("Stop Recording").is_some() && at("Add Marker").is_some());
        for name in ends {
            assert!(at(name).is_none_or(|at| at >= 5), "{name}: {rows:#?}");
        }
    }

    #[test]
    fn search_keeps_the_chosen_item_while_the_list_changes_under_it() {
        let mut desk = Desk::new();
        search(&mut desk, "switch");
        desk.key(Key::Down);
        let chosen = |desk: &Desk| palette::found(&desk.rt.state).1;
        assert_eq!(chosen(&desk).as_deref(), Some("Switch to Intro"));
        // An agent puts scenes before it, and it stays chosen as typing goes
        // on too.
        for name in ["Aux", "Bee", "Cat"] {
            let scene = serde_json::json!({"id": name.to_lowercase(), "name": name, "items": []});
            desk.setup["scenes"]
                .as_array_mut()
                .unwrap()
                .insert(0, scene);
        }
        desk.changed("agent");
        desk.wait(1.);
        let (rows, _) = palette::found(&desk.rt.state);
        assert_eq!(rows[0].0, "Switch to Cat");
        assert_eq!(chosen(&desk).as_deref(), Some("Switch to Intro"));
        desk.typing(" t");
        assert_eq!(chosen(&desk).as_deref(), Some("Switch to Intro"));

        // The scene goes away: nothing is chosen, and Enter does nothing.
        let scenes = desk.setup["scenes"].as_array_mut().unwrap();
        scenes.retain(|scene| scene["id"] != "intro");
        desk.changed("agent");
        desk.wait(1.);
        assert_eq!(chosen(&desk), None);
        desk.calls.clear();
        enter(&mut desk);
        assert!(desk.calls.is_empty() && palette::is_open(&desk.rt.state));
        // The arrows go on from where it was.
        desk.key(Key::Down);
        assert_eq!(chosen(&desk).as_deref(), Some("Switch to Be Right Back"));
        enter(&mut desk);
        let (_, params) = desk.asks("switch_scene");
        assert_eq!(params["scene"], "brb");
    }

    #[test]
    fn a_second_enter_or_a_held_one_goes_nowhere() {
        // Focus was on a button that acts on Return.
        let mut desk = Desk::new();
        desk.rt.update(|_, tx| tx.focus("controls-stream", true));
        desk.settle();
        assert_eq!(focused(&desk).as_deref(), Some("controls-stream"));
        search(&mut desk, "switch to intro");
        enter(&mut desk);
        let (_, params) = desk.asks("switch_scene");
        assert_eq!(params["scene"], "intro");
        assert_eq!(focused(&desk).as_deref(), Some("controls-stream"));
        enter(&mut desk);
        desk.wait(1.);
        // Still the same press, held.
        desk.press(Key::Enter, Mods::NONE, true);
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);

        // What it opened doesn't get the second one either: Add Scene would
        // put an empty scene on air.
        let mut desk = Desk::new();
        search(&mut desk, "add scene");
        enter(&mut desk);
        assert_eq!(desk.rt.state.dialog, "scenes:add");
        enter(&mut desk);
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);
        assert_eq!(desk.rt.state.dialog, "scenes:add");
        desk.wait(0.5);
        assert_eq!(focused(&desk).as_deref(), Some("scenes:name"));
        enter(&mut desk);
        desk.asks("apply");

        // Nor the second click of a double-click.
        let mut desk = Desk::new();
        search(&mut desk, "switch to intro");
        desk.click("palette:row:scene/intro/show/air");
        desk.asks("switch_scene");
        assert!(desk.rt.presented("palette:settling").is_some());
        desk.wait(0.5);
        desk.wait(0.5);
        assert!(desk.rt.presented("palette:settling").is_none());

        // With nothing typed, nothing is chosen.
        search(&mut desk, "");
        enter(&mut desk);
        assert!(desk.calls.is_empty() && palette::is_open(&desk.rt.state));
    }

    #[test]
    fn search_asks_what_its_buttons_ask_and_leaves_sheets_alone() {
        let mut desk = Desk::new();
        desk.rt.update(|s, _| s.select("camera-inset"));
        search(&mut desk, "delete source");
        enter(&mut desk);
        assert!(desk.rt.state.confirmation.is_some() && desk.calls.is_empty());
        // Not over a question, nor over a sheet with unsaved changes in it.
        desk.press(Key::Command('k'), Mods::CMD, false);
        assert!(!palette::is_open(&desk.rt.state));
        desk.click("cancel");
        desk.rt.update(|s, _| settings::open(s));
        desk.press(Key::Command('k'), Mods::CMD, false);
        assert!(!palette::is_open(&desk.rt.state));
        assert_eq!(desk.rt.state.dialog, "settings");
        // There it goes to the search that Settings has.
        let find = command('k');
        desk.rt.update(|s, tx| assert!(key(s, &find, tx)));
        desk.settle();
        assert_eq!(focused(&desk).as_deref(), Some("settings/search"));
        desk.rt.update(|s, _| s.close_dialog());
        desk.settle();
        // A question about closing the window comes first.
        search(&mut desk, "sta");
        desk.status["state"] = serde_json::json!("recording");
        desk.wait(4.);
        desk.rt.update(|s, _| assert!(!s.can_leave()));
        desk.settle();
        assert!(!palette::is_open(&desk.rt.state));
        desk.rt.update(|s, _| s.close_dialog());
        desk.settle();
        assert!(!palette::is_open(&desk.rt.state));
        // Never in a projector.
        let mut viewer = connected_app(Some("program"), false);
        palette::open(&mut viewer);
        assert!(!palette::is_open(&viewer) && palette::view(&viewer).is_empty());
    }

    #[test]
    fn a_scenes_own_hotkey_still_works_while_searching() {
        let mut desk = Desk::new();
        desk.setup["hotkeys"] = serde_json::json!({
            "intro": {"keys": "ctrl+f9", "action": "scene.switch", "args": {"scene": "intro"}},
            "plain": {"keys": "numpad_1", "action": "scene.switch", "args": {"scene": "brb"}}
        });
        desk.changed("hotkeys");
        desk.wait(1.);
        search(&mut desk, "switch to");
        let ctrl = Mods {
            ctrl: true,
            ..Mods::NONE
        };
        let pressed = |desk: &mut Desk, key: Key, mods: Mods| {
            let event = rune::KeyEvent { key, mods };
            let mut taken = false;
            desk.rt.update(|s, tx| taken = hotkeys::key(s, &event, tx));
            taken
        };
        desk.calls.clear();
        assert!(pressed(&mut desk, Key::Function(9), ctrl));
        // A digit is for the words being typed.
        assert!(!pressed(&mut desk, Key::Text("1".into()), Mods::NONE));
        desk.settle();
        let (_, params) = desk.asks("hotkeys_input");
        assert_eq!(params["keys"], "ctrl+f9");
        desk.event(
            serde_json::json!({"type": "scene_changed", "scene": "intro", "transition": null}),
        );
        let (rows, chosen) = palette::found(&desk.rt.state);
        assert!(
            rows.contains(&("Switch to Intro".into(), "On air".into())),
            "{rows:?}"
        );
        assert_eq!(chosen.as_deref(), Some("Switch to Main"));
        assert!(palette::is_open(&desk.rt.state));
    }

    #[test]
    fn search_waits_for_an_input_method_and_keeps_the_caret_through_a_stray_click() {
        let mut desk = Desk::new();
        desk.setup["scenes"][1]["name"] = serde_json::json!("開始");
        desk.changed("renamed");
        desk.wait(1.);
        search(&mut desk, "");
        let before = palette::found(&desk.rt.state).0;
        desk.rt
            .ime(rune::Ime::Preedit("かいし".into(), Some((9, 9)), vec![]));
        desk.settle();
        // Not words yet, and its Enter only accepts them.
        assert_eq!(palette::found(&desk.rt.state).0, before);
        desk.calls.clear();
        desk.key(Key::Enter);
        desk.key(Key::Down);
        assert_eq!(palette::found(&desk.rt.state), (before, None));
        desk.rt.ime(rune::Ime::Commit("開".into()));
        desk.settle();
        let (_, chosen) = palette::found(&desk.rt.state);
        assert_eq!(chosen.as_deref(), Some("Switch to 開始"));
        assert!(desk.calls.is_empty());
        desk.press(Key::Escape, Mods::NONE, false);

        search(&mut desk, "unmute mic");
        desk.click("palette:row:source/mic/mute/Unmute");
        assert!(desk.calls.is_empty() && palette::is_open(&desk.rt.state));
        assert_eq!(focused(&desk).as_deref(), Some("palette:field"));
    }

    #[test]
    fn what_was_used_lately_comes_first_and_the_list_stays_small() {
        let mut desk = Desk::new();
        for text in ["mute mic", "switch to intro", "status bar", "mute mic"] {
            search(&mut desk, text);
            enter(&mut desk);
            desk.wait(1.);
            while let Some((id, _, _)) = desk.calls.pop() {
                desk.refuse(id, -32000, "not now");
            }
            desk.wait(5.);
        }
        search(&mut desk, "");
        let (rows, chosen) = palette::found(&desk.rt.state);
        let first: Vec<_> = rows[..3].iter().map(|(name, _)| name.as_str()).collect();
        // By what they are about: the bar is hidden now, so it can be shown.
        assert_eq!(first, ["Mute Mic", "Show Status Bar", "Switch to Intro"]);
        assert_eq!(chosen, None);
        for n in 0..20 {
            palette::used(&mut desk.rt.state, &format!("scene/{n}/show"));
        }
        assert_eq!(palette::remembered(&desk.rt.state).len(), 8);
    }

    #[test]
    fn escape_asks_before_it_drops_changed_settings() {
        let mut desk = Desk::new();
        let open = |desk: &Desk| desk.rt.state.dialog == "settings";
        desk.rt.update(|s, _| settings::open(s));
        desk.settle();
        desk.key(Key::Escape);
        assert!(!open(&desk), "nothing was changed");

        desk.rt.update(|s, _| settings::open(s));
        desk.settle();
        desk.click("settings/tab/Video");
        desk.click("settings/main/size/2");
        desk.key(Key::Escape);
        assert!(open(&desk));
        desk.shows("Discard changes?");
        // A second one is no answer.
        desk.key(Key::Escape);
        assert!(open(&desk));
        desk.hides("Discard changes?");
        desk.shows("Apply");
        // So does the cross.
        desk.click("sheet:close");
        assert!(open(&desk));
        desk.click("settings/discard");
        assert!(!open(&desk));
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);
        // Cancel says what it does.
        desk.rt.update(|s, _| settings::open(s));
        desk.settle();
        desk.click("settings/tab/Video");
        desk.click("settings/main/size/2");
        desk.click("settings/cancel");
        assert!(!open(&desk));
    }

    #[test]
    fn a_scene_on_air_is_refused_instead_of_asked_about() {
        let mut desk = Desk::new();
        desk.status["state"] = serde_json::json!("recording");
        desk.status["scene"] = serde_json::json!("main");
        desk.wait(4.);
        desk.click("scene:main");
        desk.calls.clear();
        desk.click("scenes:remove");
        assert!(desk.rt.state.confirmation.is_none());
        desk.shows("is on air. Switch to another scene first.");
        // Idle, the engine lets it go, so it is asked about.
        desk.status["state"] = serde_json::json!("idle");
        desk.wait(4.);
        desk.click("scenes:remove");
        assert!(desk.rt.state.confirmation.is_some());
    }

    #[test]
    fn a_source_is_renamed_though_the_scene_changed_meanwhile() {
        let mut desk = Desk::new();
        desk.click("source:row:camera-inset");
        desk.key(Key::Function(2));
        desk.wait(0.5);
        assert_eq!(desk.rt.state.dialog, "sources:rename");
        desk.press(Key::Command('a'), Mods::CMD, false);
        desk.typing("Front camera");
        // A cue, a hotkey or an agent switches.
        desk.event(serde_json::json!({"type": "scene_changed", "scene": "intro"}));
        desk.wait(0.5);
        enter(&mut desk);
        let (_, params) = desk.asks("apply");
        let named = serde_json::json!({"sources": [{"id": "camera", "name": "Front camera"}]});
        assert_eq!(params["patch"], named);
    }

    #[test]
    fn a_closed_dialog_hands_focus_back() {
        let mut desk = Desk::new();
        // All of what the window does between frames.
        let poll = |desk: &mut Desk| {
            desk.rt.update(|s, tx| {
                crate::app::poll(s, s.now, tx);
            });
            desk.wait(0.5);
        };
        desk.rt.update(|_, tx| tx.focus("scene:intro", true));
        desk.settle();
        for opens in [Key::Delete, Key::Function(2)] {
            desk.key(opens.clone());
            poll(&mut desk);
            assert!(desk.rt.state.busy_with_dialog(), "{opens:?}");
            assert_ne!(focused(&desk).as_deref(), Some("scene:intro"));
            desk.key(Key::Escape);
            poll(&mut desk);
            assert!(!desk.rt.state.busy_with_dialog(), "{opens:?}");
            assert_eq!(focused(&desk).as_deref(), Some("scene:intro"), "{opens:?}");
        }
        // Held Return answers no question, let alone asks the next one.
        desk.rt.update(|_, tx| tx.focus("scenes:remove", true));
        desk.settle();
        enter(&mut desk);
        for _ in 0..20 {
            desk.wait(0.1);
            desk.press(Key::Enter, Mods::NONE, true);
        }
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);
    }

    #[test]
    fn search_reads_out_and_hands_focus_back() {
        let mut desk = Desk::sized((960., 620.));
        desk.rt.update(|_, tx| tx.focus("scene:intro", true));
        desk.settle();
        search(&mut desk, "mute");
        assert_eq!(focused(&desk).as_deref(), Some("palette:field"));
        // Up at once, not faded in.
        let all = desk.rt.elements();
        let opacity = |key: &str| {
            let one = all.iter().find(|e| e.key.as_deref() == Some(key));
            one.unwrap().opacity
        };
        assert_eq!(opacity("palette:surface"), 1.);
        // The field, how many answers there are and which one is chosen.
        let tree = desk.rt.accessibility_json().to_string();
        let row = "palette:row:source/mic/mute/Mute";
        let count = palette::found(&desk.rt.state).0.len();
        for said in [
            "\"role\":\"editable-combo-box\"".to_owned(),
            format!("\"activeDescendant\":\"{row}\""),
            "\"name\":\"Mute Mic, Audio Mixer\"".into(),
            format!("{count} results"),
        ] {
            assert!(tree.contains(&said), "{said}: {tree}");
        }
        // Behind it is out of reach.
        assert!(!tree.contains("Start Streaming"));
        // All of it fits the smallest window.
        let surface = desk.rt.presented("palette:surface").unwrap().0;
        assert!(
            surface[0] >= 0. && surface[1] + surface[3] <= 620.,
            "{surface:?}"
        );
        desk.press(Key::Escape, Mods::NONE, false);
        assert_eq!(focused(&desk).as_deref(), Some("scene:intro"));
        // Holding the shortcut opens it once.
        desk.press(Key::Command('k'), Mods::CMD, false);
        desk.press(Key::Command('k'), Mods::CMD, true);
        assert!(palette::is_open(&desk.rt.state));
        desk.press(Key::Command('k'), Mods::CMD, false);
        assert!(!palette::is_open(&desk.rt.state));
    }

    fn command(c: char) -> rune::KeyEvent {
        rune::KeyEvent {
            key: rune::Key::Command(c),
            mods: rune::Mods {
                cmd: true,
                ..Default::default()
            },
        }
    }

    fn settings_with(typed: &str) -> crate::desk::Desk {
        let mut desk = crate::desk::Desk::new();
        desk.rt.update(|s, _| settings::open(s));
        desk.settle();
        desk.rt.update(|s, tx| assert!(key(s, &command('f'), tx)));
        desk.settle();
        desk.rt.paste(typed);
        desk.settle();
        // What the pages found have to say: devices and permissions.
        for method in ["devices", "permissions"] {
            let (id, _) = desk.asks(method);
            desk.refuse(id, -32000, "none here");
        }
        desk
    }

    #[test]
    fn a_search_in_settings_finds_rows_on_every_page_and_edits_the_draft() {
        let mut desk = settings_with("audio bitrate");
        desk.shows("Audio bitrate (kb/s)");
        desk.hides("Recording path");
        desk.click("settings/stream/audio/5");
        desk.click("settings/ok");
        let (_, params) = desk.asks("apply");
        assert_eq!(
            params["patch"],
            serde_json::json!({"stream": {"audio_bitrate_kbps": 256}})
        );

        // OBS's names, a source's name, a hotkey, and a window of its own.
        for (typed, found) in [
            ("filename formatting", "ISO file name"),
            ("iso slides", "Slides"),
            ("push to talk", "Push to talk: “Mic”"),
            ("h264", "H.264"),
            ("remote access", "Let other computers control this one"),
            ("webcam", "Virtual camera output"),
        ] {
            let desk = settings_with(typed);
            desk.shows(found);
            desk.hides("Recording path");
            desk.hides("Nothing in Settings");
        }
        settings_with("qwerty").shows("Nothing in Settings matches “qwerty”.");
    }

    #[test]
    fn escape_ends_the_search_before_it_closes_settings_and_a_heading_goes_to_its_page() {
        let mut desk = settings_with("keyframe");
        desk.shows("Keyframe interval");
        desk.key(rune::Key::Escape);
        desk.shows("Recording path");
        assert_eq!(desk.rt.state.dialog, "settings");

        let mut desk = settings_with("keyframe");
        desk.click("settings/found/0");
        desk.shows("Destinations");
        let row = desk.rt.presented("settings/row/stream/keyframe").unwrap().0;
        let page = desk.rt.presented("settings/page/Stream").unwrap().0;
        assert!(row[1] >= page[1] && row[1] + row[3] <= page[1] + page[3]);
        // Its control has the focus: typing replaces nothing else.
        assert_eq!(
            desk.rt.presented_focus_key(),
            Some("settings/stream/keyframe")
        );
    }

    #[test]
    fn tab_goes_from_the_search_through_the_pages_to_the_rows_and_buttons() {
        let mut desk = settings_with("replay time");
        let mut order = vec![];
        for _ in 0..14 {
            desk.key(rune::Key::Tab);
            order.extend(desk.rt.presented_focus_key().map(str::to_owned));
        }
        let expected = [
            "settings/search/clear",
            "settings/tab/Recording",
            "settings/tab/Video",
            "settings/tab/Audio",
            "settings/tab/Stream",
            "settings/tab/Cover",
            "settings/tab/General",
            "settings/tab/Hotkeys",
            "settings/tab/Advanced",
            "settings/open/Remote Engines",
            "settings/open/Diagnostics",
            "settings/found/0",
            "settings/replay/time",
            "settings/cancel",
        ];
        assert_eq!(order, expected);
        // Enter in the search skips the pages.
        desk.click("settings/search");
        desk.key(rune::Key::Enter);
        assert_eq!(desk.rt.presented_focus_key(), Some("settings/found/0"));
    }

    #[test]
    fn unfinished_input_from_a_search_survives_and_ok_goes_back_to_it() {
        let mut desk = settings_with("video bitrate");
        desk.click("settings/stream/kbps");
        desk.rt.paste("x");
        desk.settle();
        desk.click("settings/tab/Advanced");
        desk.shows("Stream: Video bitrate: enter a number from 200 to 50000.");
        desk.click("settings/ok");
        assert!(desk.calls.is_empty());
        desk.shows("Destinations");
        assert_eq!(desk.rt.presented_focus_key(), Some("settings/stream/kbps"));
        desk.click("settings/reset-input");
        desk.click("settings/ok");
        assert!(desk.calls.is_empty());
        assert!(desk.rt.state.dialog.is_empty());
    }

    #[test]
    fn hotkeys_are_a_page_of_settings_and_keep_the_draft() {
        let mut desk = crate::desk::Desk::new();
        desk.rt.update(|s, _| settings::open_at(s, "cover/mute"));
        desk.settle();
        desk.click("settings/cover/mute");
        desk.click("settings/tab/Hotkeys");
        desk.shows("Cover or uncover");
        desk.click("hotkeys:record:recording.toggle:{}");
        desk.shows("Press the keys");
        desk.key(rune::Key::Function(13));
        let (id, params) = desk.asks("hotkeys_set");
        assert_eq!(
            params["patch"],
            serde_json::json!({"recording-toggle": {
                "keys": "f13", "action": "recording.toggle", "args": {}
            }})
        );
        desk.refuse(id, -32000, "taken by the system");
        desk.shows("taken by the system");
        // The change on the other page is still waiting for OK.
        desk.click("settings/ok");
        let (_, params) = desk.asks("apply");
        assert_eq!(
            params["patch"],
            serde_json::json!({"cover": {"mute": false}})
        );
    }

    #[test]
    fn a_retry_delay_left_alone_stays_automatic() {
        let mut desk = crate::desk::Desk::new();
        desk.rt
            .update(|s, _| settings::open_at(s, "reconnect/delay"));
        desk.settle();
        desk.rt.paste("5");
        desk.settle();
        desk.click("settings/apply");
        let (_, params) = desk.asks("apply");
        assert_eq!(
            params["patch"],
            serde_json::json!({"stream": {"reconnect": {"delay_seconds": 5}}})
        );
    }

    #[test]
    fn going_live_without_a_destination_opens_the_stream_page() {
        let mut desk = crate::desk::Desk::new();
        desk.setup["stream"] = serde_json::Value::Null;
        desk.changed("v1");
        desk.rt.update(|s, _| controls::stream(s));
        desk.settle();
        desk.shows("Stream to");
        desk.click("settings/stream/new/1");
        desk.shows("YouTube · Main");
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

    fn native_cmd() -> Mods {
        Mods {
            cmd: true,
            logo: cfg!(target_os = "macos"),
            ctrl: !cfg!(target_os = "macos"),
            ..Mods::NONE
        }
    }

    #[test]
    fn kit_scope_reuses_provided_id_until_a_field_changes() {
        let mut desk = Desk::new();
        desk.rt.update(|s, _| settings::open(s));
        desk.settle();
        desk.rt.update(|s, tx| assert!(key(s, &command('f'), tx)));
        desk.settle();
        desk.rt.paste("a");
        desk.settle();
        let first = desk
            .rt
            .state
            .kit
            .provided_id()
            .expect("focused field cached");
        desk.rt.update(|s, _| s.toast("unrelated"));
        desk.settle();
        assert_eq!(desk.rt.state.kit.provided_id(), Some(first));
        desk.rt.paste("b");
        desk.settle();
        let second = desk
            .rt
            .state
            .kit
            .provided_id()
            .expect("updated field cached");
        assert_ne!(first, second);
    }

    #[test]
    fn stop_and_quit_stops_streams_and_recording_together_and_escapes_stalls() {
        let mut desk = Desk::new();
        desk.status["state"] = serde_json::json!("recording");
        desk.status["session"] = serde_json::json!("s1");
        desk.status["stream"] = serde_json::json!({
            "id": "main", "service": "twitch", "server": "rtmp://127.0.0.1/live",
            "state": "live", "enabled": true, "key_set": true,
        });
        desk.wait(4.);
        desk.calls.clear();

        desk.rt.update(|s, _| assert!(!s.can_leave()));
        desk.settle();
        desk.click("stop-quit");
        let (stream_id, _) = desk.asks("stream_stop");
        let (stop_id, _) = desk.asks("stop");
        desk.refuse(stop_id, -32000, "disk busy");
        assert!(desk.rt.state.quit == Quit::Stopping);
        assert!(!desk.rt.state.exit);
        desk.answer(stream_id, serde_json::json!({}));
        assert!(desk.rt.state.quit == Quit::Idle);
        assert!(!desk.rt.state.exit);
        assert!(
            desk.rt
                .state
                .notice
                .as_ref()
                .is_some_and(|n| n.error && n.message.contains("disk busy"))
        );

        desk.calls.clear();
        desk.rt.update(|s, _| assert!(!s.can_leave()));
        desk.settle();
        desk.click("stop-quit");
        let (stream_id, _) = desk.asks("stream_stop");
        let (stop_id, _) = desk.asks("stop");
        assert!(!desk.enabled("quit-stay"));
        desk.wait(quit::STALL_SECONDS + 0.5);
        desk.click("quit-stay");
        assert!(desk.rt.state.quit == Quit::Idle);
        desk.answer(stream_id, serde_json::json!({}));
        desk.answer(stop_id, serde_json::json!({}));
        assert!(!desk.rt.state.exit);
    }

    #[test]
    fn expand_home_expands_tilde_prefixes_only() {
        assert_eq!(
            menus::expand_home("~other/dir"),
            std::path::PathBuf::from("~other/dir")
        );
        assert_eq!(
            menus::expand_home("relative/dir"),
            std::path::PathBuf::from("relative/dir")
        );
        #[cfg(not(windows))]
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            let home = std::path::PathBuf::from(home);
            assert_eq!(menus::expand_home("~"), home);
            assert_eq!(
                menus::expand_home("~/Movies/Isocast"),
                home.join("Movies/Isocast")
            );
        }
    }

    #[test]
    fn projector_keys_gate_digits_escape_and_close_modifiers() {
        let ev = |k: Key, mods: Mods| rune::KeyEvent { key: k, mods };
        let send = |rt: &mut Runtime<App>, e: rune::KeyEvent| {
            let mut taken = false;
            rt.update(|s, tx| taken = projectors::key(s, &e, tx));
            taken
        };
        let mut app = connected_app(Some("program"), false);
        let (client, _asked, _tell) = crate::client::ClientState::stand_in();
        app.client = client;
        let mut rt = Runtime::new(app, view, (640., 360.), Env::new(true, 1.));
        settle(&mut rt);

        assert!(!send(&mut rt, ev(Key::Text("2".into()), Mods::NONE)));
        assert_eq!(rt.state.session.scene.as_deref(), Some("main"));
        assert!(!send(&mut rt, ev(Key::Escape, Mods::NONE)));
        rt.update(|s, tx| {
            assert!(!key(
                s,
                &ev(
                    Key::Escape,
                    Mods {
                        shift: true,
                        ..Mods::NONE
                    }
                ),
                tx
            ));
            assert!(key(s, &ev(Key::Escape, Mods::NONE), tx));
        });
        rt.set_full_screen(true);
        settle(&mut rt);
        assert!(send(&mut rt, ev(Key::Escape, Mods::NONE)));

        let cmd = native_cmd();
        assert!(!send(
            &mut rt,
            ev(Key::Command('w'), Mods { shift: true, ..cmd })
        ));
        assert!(!send(
            &mut rt,
            ev(Key::Command('w'), Mods { alt: true, ..cmd })
        ));
        assert!(!send(
            &mut rt,
            ev(
                Key::Command('w'),
                Mods {
                    ctrl: true,
                    logo: true,
                    ..cmd
                }
            )
        ));
        assert!(send(&mut rt, ev(Key::Command('w'), cmd)));

        let mut mv_app = connected_app(Some("multiview:2x2"), false);
        let (client, _asked, _tell) = crate::client::ClientState::stand_in();
        mv_app.client = client;
        let mut mv = Runtime::new(mv_app, view, (640., 360.), Env::new(true, 1.));
        settle(&mut mv);
        assert!(!send(&mut mv, ev(Key::Text("3".into()), Mods::NONE)));
        assert_eq!(mv.state.session.scene.as_deref(), Some("main"));
        assert!(send(&mut mv, ev(Key::Text("2".into()), Mods::NONE)));
        assert_eq!(mv.state.session.scene.as_deref(), Some("intro"));
    }

    #[test]
    fn shortcuts_accept_platform_command_and_reject_extra_modifiers() {
        let ev = |k: Key, mods: Mods| rune::KeyEvent { key: k, mods };
        let cmd = native_cmd();
        let extra = Mods {
            ctrl: true,
            logo: true,
            ..cmd
        };
        let alt = Mods { alt: true, ..cmd };
        assert!(palette::is_shortcut(&ev(Key::Command('k'), cmd)));
        assert!(palette::is_shortcut(&ev(Key::Command('k'), Mods::CMD)));
        assert!(!palette::is_shortcut(&ev(Key::Command('k'), extra)));
        assert!(!palette::is_shortcut(&ev(Key::Command('k'), alt)));
        assert!(!palette::is_shortcut(&ev(
            Key::Command('k'),
            Mods { shift: true, ..cmd }
        )));

        let mut desk = Desk::new();
        desk.rt.update(|s, tx| {
            s.session.scene = Some("main".into());
            s.select("camera-inset");
            assert!(!canvas::key(s, &ev(Key::Command('f'), extra)));
            assert!(!key(s, &ev(Key::Command(','), alt), tx));
            assert!(!key(s, &ev(Key::Command(','), extra), tx));
            assert!(key(s, &ev(Key::Command(','), cmd), tx));
            assert_eq!(s.dialog, "settings");
            s.quit = Quit::Asking;
            assert!(!key(s, &ev(Key::Command('f'), cmd), tx));
            s.quit = Quit::Idle;
            s.close_dialog();
        });
        desk.settle();

        palette::used(&mut desk.rt.state, "output/stream/run");
        search(&mut desk, "");
        let (rows, _) = palette::found(&desk.rt.state);
        assert_ne!(rows[0].0, "Start Streaming");
    }

    #[test]
    fn stage_header_clears_chrome_top_and_rtl_narrow_extra_canvas() {
        let mut app = connected_app(None, false);
        let mut raw = app.session.setup_json().unwrap().clone();
        raw["vertical"] = serde_json::json!({"width": 1080, "height": 1920});
        app.session.confirm(Some(raw), 2);
        app.session.recompute();
        let mut rt = Runtime::new(app, view, (1280., 620.), Env::new(true, 1.));
        settle(&mut rt);

        let inset = 200.;
        rt.set_chrome_insets(insets_with(0., inset));
        settle(&mut rt);
        let view_btn = rt.presented("canvas:view").unwrap().0;
        assert!(
            view_btn[0] + view_btn[2] <= 1280. - inset - 14. + 0.5,
            "{view_btn:?}"
        );

        let mut top = insets_with(0., 0.);
        top.top = 32.;
        rt.set_chrome_insets(top);
        settle(&mut rt);
        let bar = rt.presented("canvas:bar").unwrap().0;
        let base_y = if cfg!(target_os = "linux") {
            menus::BAR_HEIGHT
        } else {
            0.
        };
        assert!((bar[1] - (base_y + 32.)).abs() <= 0.5, "{bar:?}");

        let mut mv = Runtime::new(
            connected_app(Some("multiview"), false),
            view,
            (1280., 720.),
            Env::new(true, 1.),
        );
        mv.set_chrome_insets(top);
        settle(&mut mv);
        let cell = mv.presented("projector-cell-0").unwrap().0;
        assert!((cell[1] - 44.).abs() <= 0.5, "{cell:?}");
    }

    #[test]
    fn cover_sheet_and_hotkey_respect_replay_vcam_and_blocks() {
        use isocast_protocol::replay::{ReplayState, ReplayStatus};
        use isocast_protocol::virtual_camera::{VirtualCameraState, VirtualCameraStatus};

        let mut desk = Desk::new();
        desk.setup["hotkeys"] = serde_json::json!({
            "on": {"keys": "ctrl+f10", "action": "cover.on"},
            "off": {"keys": "ctrl+f11", "action": "cover.off"},
            "toggle": {"keys": "ctrl+f12", "action": "cover.toggle"},
        });
        desk.changed("hk");
        desk.rt.update(|s, _| settings::open(s));
        desk.settle();
        assert!(!desk.enabled("cover:sheet"));

        desk.status["replay"] = serde_json::json!(ReplayStatus {
            state: ReplayState::Running,
            ..Default::default()
        });
        desk.wait(4.);
        assert!(desk.enabled("cover:sheet"));

        desk.status["replay"] = serde_json::Value::Null;
        desk.status["virtual_camera"] = serde_json::json!(VirtualCameraStatus {
            state: VirtualCameraState::Starting,
            ..Default::default()
        });
        desk.wait(4.);
        assert!(desk.enabled("cover:sheet"));

        let ctrl = Mods {
            ctrl: true,
            ..Mods::NONE
        };
        let press = |desk: &mut Desk, n: u8| {
            let ev = rune::KeyEvent {
                key: Key::Function(n),
                mods: ctrl,
            };
            let mut taken = false;
            desk.rt.update(|s, tx| taken = hotkeys::key(s, &ev, tx));
            taken
        };
        desk.rt.update(|s, tx| assert!(key(s, &command('f'), tx)));
        desk.settle();
        assert!(press(&mut desk, 10));
        assert!(!press(&mut desk, 11));
        assert!(press(&mut desk, 12));

        desk.rt.update(|s, _| s.confirm("Ask?", "Body", |_| {}));
        desk.settle();
        assert!(press(&mut desk, 10));
        assert!(!press(&mut desk, 11));

        // The window's outer `on_key_capture` must also let non-typing
        // `cover.on` and `cover.toggle` bypass open menus and quit prompts.
        let capture = |desk: &mut Desk, n: u8| {
            let ev = rune::KeyEvent {
                key: Key::Function(n),
                mods: ctrl,
            };
            let mut taken = false;
            desk.rt
                .update(|s, tx| taken = crate::key_capture(s, &ev, tx));
            taken
        };
        desk.rt.update(|s, _| {
            s.confirmation = None;
            s.dialog.clear();
            s.menu = Some(0);
        });
        assert!(capture(&mut desk, 10));
        assert!(!capture(&mut desk, 11));
        assert!(capture(&mut desk, 12));

        desk.rt.update(|s, _| {
            s.menu = None;
            s.quit = Quit::Asking;
        });
        assert!(capture(&mut desk, 10));
        assert!(!capture(&mut desk, 11));
        assert!(capture(&mut desk, 12));

        desk.rt.update(|s, _| s.quit = Quit::Stopping);
        assert!(capture(&mut desk, 10));
        assert!(!capture(&mut desk, 11));
        assert!(capture(&mut desk, 12));
    }

    #[test]
    fn item_patch_transition_readouts_and_ungroup_keep_state_safe() {
        use isocast_protocol::change::merge_patch;
        use serde_json::json;

        let mut app = connected_app(None, false);
        let mut raw = app.session.setup_json().unwrap().clone();
        raw["scenes"][0]["items"]
            .as_array_mut()
            .unwrap()
            .push(json!({"rect": {"x": 0, "y": 0, "width": 10, "height": 10}}));
        app.session.confirm(Some(raw.clone()), 2);
        app.session.recompute();
        let setup = app.session.setup.as_deref().unwrap();
        let scene = &setup.scenes[0];
        let patch =
            canvas::item_patch(&app, scene, &[&scene.items[1]], json!({"rect": {"x": 100}}))
                .unwrap();
        let merged = merge_patch(&raw, &patch);
        assert_eq!(merged["scenes"][0]["items"].as_array().unwrap().len(), 4);
        assert_eq!(merged["scenes"][0]["items"][1]["rect"]["x"], 100);
        assert_eq!(merged["scenes"][0]["items"][1]["rect"]["width"], 480);
        assert_eq!(merged["scenes"][0]["items"][1]["source"], "camera");
        assert!(isocast_protocol::Setup::from_value(merged).is_ok());

        let mut desk = Desk::new();
        desk.setup["transition"] = json!({"kind": "fade", "duration_ms": 500});
        desk.setup["scenes"][0]["items"][2]["visible"] = json!(false);
        desk.changed("t1");
        desk.calls.clear();
        desk.rt.update(|s, _| s.open_dialog("controls:choose", ""));
        desk.settle();
        desk.click("trans-select-slide");
        let (id, params) = desk.asks("apply");
        assert_eq!(
            params["patch"],
            json!({"transition": {"kind": "slide", "duration_ms": 500}})
        );
        desk.revision += 1;
        desk.answer(
            id,
            json!({"revision": desk.revision, "changes": [], "notes": []}),
        );

        desk.status["scene"] = json!("main");
        desk.status["state"] = json!("recording");
        desk.status["live"] = json!({
            "elapsed_seconds": 5.,
            "files": [{"source": "program", "frames": 100, "dropped_frames": 2, "audio_dropouts": 0}],
        });
        desk.status["stream"] = json!({
            "id": "main", "service": "twitch", "server": "rtmp://127.0.0.1/live",
            "state": "live", "enabled": true, "key_set": true,
            "dropped_frames": 3, "frames_sent": 97,
        });
        desk.status["vertical_streams"] = json!([{
            "id": "main", "canvas": "vertical", "service": "twitch",
            "server": "rtmp://127.0.0.1/live", "state": "live", "enabled": true, "key_set": true,
            "dropped_frames": 4, "frames_sent": 96,
        }]);
        desk.wait(4.);
        desk.shows("2 rec · 7 stream dropped");

        desk.calls.clear();
        desk.rt.update(|s, _| s.select("lower-third"));
        desk.settle();
        desk.click("sources:more");
        desk.click("sources:action:ungroup");
        let (_, params) = desk.asks("apply");
        let merged = merge_patch(&desk.setup, &params["patch"]);
        let items = merged["scenes"][0]["items"].as_array().unwrap();
        for id in ["lower-third-title", "lower-third-sub"] {
            let child = items.iter().find(|it| it["id"] == id).unwrap();
            assert_eq!(child["visible"], false, "{id}");
        }

        let mut locked = Desk::new();
        locked.setup["scenes"][0]["items"][2]["locked"] = json!(true);
        locked.status["scene"] = json!("main");
        locked.changed("l1");
        locked.wait(4.);
        locked.rt.update(|s, _| s.select("lower-third"));
        locked.settle();
        locked.click("sources:more");
        assert!(!locked.enabled("sources:action:ungroup"));
        assert!(!locked.enabled("sources:action:group"));
    }

    #[test]
    fn settings_incredible_eight_bit_and_offline_local_prefs() {
        use serde_json::json;

        let mut desk = Desk::new();
        desk.setup["recording"]["program"]["encoder"] =
            json!({"codec": "hevc", "quality": "incredible", "bit_depth": 10});
        desk.changed("q1");
        desk.calls.clear();
        desk.rt.update(|s, _| settings::open_at(s, "program/depth"));
        desk.settle();
        desk.settle();
        desk.click("settings/program/depth/0");
        desk.click("settings/ok");
        let (_, params) = desk.asks("apply");
        assert_eq!(
            params["patch"],
            json!({"recording": {"program": {"encoder": {"bit_depth": 8, "quality": 100}}}})
        );

        let mut offline = Desk::new();
        offline
            .rt
            .update(|s, _| settings::open_at(s, "general/snapping"));
        offline.settle();
        offline.settle();
        offline.calls.clear();
        offline
            .rt
            .update(|s, _| s.session.link = Some(Link::Disconnected));
        offline.settle();
        offline.click("settings/snapping");
        offline.click("settings/ok");
        assert!(offline.rt.state.dialog.is_empty());
        assert!(!offline.rt.state.layout.preview.snapping);
        assert!(offline.calls.is_empty(), "{:?}", offline.calls);
    }

    #[test]
    fn report_overlaps_page_scans_guards_disconnect_and_warns_on_bad_zip() {
        use serde_json::json;

        let mut desk = Desk::new();
        desk.rt
            .update(|s, _| s.open_dialog("diagnostics:report", ""));
        desk.settle();
        desk.calls.clear();
        desk.click("diagnostics/report/preview");
        let (id, _) = desk.asks("bug_report");
        let preview = json!({
            "preview_id": "p1",
            "file_sizes": {"log.txt": 27},
            "archive": null,
            "issue_body": "ok",
            "repository_url": null,
            "files": ["log.txt"],
            "redaction": {"hash_paths": true},
        });
        desk.answer(id, preview.clone());

        desk.click("diagnostics/file/0");
        let (id, _) = desk.asks("report_file");
        desk.answer(
            id,
            json!({"file": "log.txt", "content": "\"stream_key\": \"[red", "next_offset": 19, "total_bytes": 27}),
        );
        desk.hides("The preview was discarded");
        assert!(desk.enabled("diagnostics/file/next"));
        desk.click("diagnostics/file/next");
        let (id, _) = desk.asks("report_file");
        desk.answer(
            id,
            json!({"file": "log.txt", "content": "acted]\"\n", "next_offset": null, "total_bytes": 27}),
        );
        assert!(desk.enabled("diagnostics/file/prev"));
        desk.click("diagnostics/file/back");

        desk.rt
            .update(|s, _| s.session.link = Some(Link::Disconnected));
        desk.settle();
        desk.click("diagnostics/report/save");
        desk.shows("The engine disconnected.");
        assert!(desk.calls.is_empty());

        desk.rt
            .update(|s, _| s.session.link = Some(Link::Connected));
        desk.settle();
        desk.click("diagnostics/report/preview");
        let (id, _) = desk.asks("bug_report");
        desk.answer(id, preview.clone());
        desk.click("diagnostics/file/0");
        let (id, _) = desk.asks("report_file");
        desk.answer(
            id,
            json!({"file": "log.txt", "content": "\"stream_key\": \"[red", "next_offset": 19, "total_bytes": 27}),
        );
        desk.click("diagnostics/file/next");
        let (id, _) = desk.asks("report_file");
        desk.answer(
            id,
            json!({"file": "log.txt", "content": "secret\"\n", "next_offset": null, "total_bytes": 27}),
        );
        desk.shows("The preview was discarded");

        desk.click("diagnostics/report/preview");
        let (id, _) = desk.asks("bug_report");
        desk.answer(id, preview);
        desk.click("diagnostics/report/save");
        let (id, _) = desk.asks("bug_report");
        desk.answer(
            id,
            json!({
                "preview_id": null,
                "file_sizes": {},
                "archive": "/tmp/bad.zip",
                "issue_body": "password is hunter2",
                "repository_url": null,
                "files": [],
                "redaction": {"hash_paths": true},
            }),
        );
        desk.shows("do not share");
        desk.shows("Do not share it");
    }

    #[test]
    fn quit_stopping_poll_redraws_once_after_stall_without_stream() {
        let mut desk = Desk::new();
        desk.status["state"] = serde_json::json!("recording");
        desk.status["session"] = serde_json::json!("s1");
        desk.wait(4.);
        let start = desk.rt.state.now;
        desk.rt.update(|s, tx| {
            crate::app::poll(s, start, tx);
        });
        desk.rt.update(|s, _| assert!(!s.can_leave()));
        desk.settle();
        desk.calls.clear();
        desk.click("stop-quit");
        let _ = desk.asks("stop");
        assert!(desk.rt.state.quit == Quit::Stopping);
        assert!(!desk.enabled("quit-stay"));

        let poll_at = |desk: &mut Desk, at: f64| {
            let mut changed = false;
            desk.rt
                .update(|s, tx| changed = crate::app::poll(s, at, tx));
            changed
        };
        assert!(!poll_at(&mut desk, start + QUIT_STALL_SECONDS - 0.5));
        assert!(poll_at(&mut desk, start + QUIT_STALL_SECONDS));
        assert!(!poll_at(&mut desk, start + QUIT_STALL_SECONDS + 1.0));
        desk.rt.frame(1. / 60.);
        assert!(desk.enabled("quit-stay"));
        assert!(desk.enabled("quit-anyway"));

        // A second attempt without an intervening poll still resets the timer.
        desk.rt.click("quit-stay");
        desk.rt.update(|s, _| assert!(!s.can_leave()));
        desk.rt.frame(1. / 60.);
        desk.rt.click("stop-quit");
        let second = desk.rt.state.now;
        assert!(!poll_at(&mut desk, second + QUIT_STALL_SECONDS - 0.5));
        assert!(poll_at(&mut desk, second + QUIT_STALL_SECONDS));
    }

    #[test]
    fn event_status_tidies_ended_output_before_view() {
        use isocast_protocol::api::{EngineState, Event, LiveStatus};
        use isocast_protocol::manifest::{
            VideoFaultKind, VideoIncident, VideoRecovery, VideoRecoveryScope, VideoRecoveryState,
        };

        let mut app = connected_app(None, false);
        let (client, _asked, tell) = crate::client::ClientState::stand_in();
        app.client = client;
        let mut rt = Runtime::new(app, view, (1280., 800.), Env::new(true, 1.));
        let recovery = VideoRecovery {
            incident_count: 1,
            history_limited: false,
            incidents: vec![VideoIncident {
                incident_id: 7,
                scope: VideoRecoveryScope::Output,
                owner_id: "camera".into(),
                state: VideoRecoveryState::EndedEarly,
                fault_kind: VideoFaultKind::WriterFailed,
                attempts_started: 1,
                reason: "disk stall".into(),
                fps: 30,
                first_lost_slot: 60,
                end_slot_exclusive: 90,
                lost_slots: 30,
                rollover: None,
            }],
        };
        let live: LiveStatus = serde_json::from_value(serde_json::json!({
            "elapsed_seconds": 3.0,
            "files": [],
            "video_recovery": recovery,
        }))
        .unwrap();
        tell.send(crate::daemon::Update::Event(Box::new(Event::Status {
            live,
        })))
        .unwrap();
        rt.update(|s, tx| {
            assert!(crate::client::poll(s, 1.0, tx));
            let status = s.session.status.as_mut().unwrap();
            status.state = EngineState::Idle;
            status.live = None;
        });
        assert!(alerts::height(&rt.state) > 0.);
    }

    #[test]
    fn stream_key_save_redacts_closed_error_and_scopes_server() {
        use isocast_protocol::stream::{StreamService, key_account};
        use serde_json::json;

        let save_key = |desk: &mut Desk| {
            desk.rt.update(|s, _| settings::open_at(s, "stream/key"));
            desk.settle();
            desk.settle();
            desk.calls.clear();
            desk.click("settings/key/main/main");
            desk.typing("tk9876");
            desk.click("settings/key/save");
            desk.asks("stream_key_set")
        };

        let mut desk = Desk::new();
        let (id, params) = save_key(&mut desk);
        assert_eq!(params["service"], "twitch");
        assert!(params.get("server").is_none(), "{params}");
        desk.rt.update(|s, _| s.dismiss_dialog());
        desk.settle();
        assert!(desk.rt.state.dialog.is_empty());
        desk.refuse(id, -32000, "store failed for tk9876");
        let notice = desk.rt.state.notice.as_ref().expect("error notice");
        assert!(notice.error);
        assert!(notice.message.contains("Couldn’t update the stream key"));
        assert!(!notice.message.contains("tk9876"), "{}", notice.message);

        let kick_url = "rtmps://fa723fc1b171.global-contribute.live-video.net/app";
        let custom_url = "rtmps://ingest.example.invalid/app";
        let relay_url = "rtmp://127.0.0.1:1935/app";
        let relay_expected = (key_account(StreamService::Twitch, Some(relay_url))
            != key_account(StreamService::Twitch, None))
        .then_some(relay_url);
        for (tag, service, url, expected) in [
            ("k1", "kick", kick_url, None),
            ("c1", "custom", custom_url, Some(custom_url)),
            ("t1", "twitch", relay_url, relay_expected),
        ] {
            desk.setup["stream"] = json!({"service": service, "server": url});
            desk.changed(tag);
            let (id, params) = save_key(&mut desk);
            assert_eq!(
                params.get("server").and_then(serde_json::Value::as_str),
                expected,
                "{service}: {params}"
            );
            desk.answer(id, json!({}));
            desk.rt.update(|s, _| s.close_dialog());
            desk.settle();
        }
    }

    #[test]
    fn diagnostics_loads_devices_and_redacts_copied_checks() {
        use isocast_protocol::api::{Check, CheckStatus, Doctor, Machine};
        use isocast_protocol::devices::{Camera, CameraKind, Devices};
        use serde_json::json;

        let machine = || Machine {
            chip: "TestChip".into(),
            memory_gb: 16.0,
            cores: 8,
            os: "TestOS".into(),
            hardware_encoders: Vec::new(),
        };
        let mut desk = Desk::new();
        desk.calls.clear();
        desk.rt.update(|s, _| diagnostics::open(s));
        desk.settle();
        let (dev_id, _) = desk.asks("devices");
        let (doc_id, _) = desk.asks("doctor");
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);

        desk.answer(
            dev_id,
            json!(Devices {
                cameras: vec![Camera {
                    id: "cam-uid-99".into(),
                    name: "Acme DeskCam Pro".into(),
                    model: "DC900".into(),
                    manufacturer: "Acme".into(),
                    kind: CameraKind::External,
                    formats: Vec::new(),
                    suspended: false,
                }],
                ..Default::default()
            }),
        );
        desk.answer(
            doc_id,
            json!(Doctor {
                machine: machine(),
                checks: vec![Check {
                    name: "live media source: private-clip".into(),
                    status: CheckStatus::Warning,
                    detail: "Acme DeskCam Pro stalled".into(),
                    fix: None,
                }],
                windows_gpu: None,
            }),
        );
        desk.click("diagnostics/copy");
        let copied = desk.rt.take_copy_request().expect("copy request");
        let text: &str = &copied;
        assert!(text.contains("Live media source:"), "{text}");
        assert!(!text.contains("private-clip"), "{text}");
        assert!(!text.contains("Acme DeskCam Pro"), "{text}");

        desk.click("diagnostics/refresh");
        let (doc_id, _) = desk.asks("doctor");
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);
        desk.answer(
            doc_id,
            json!(Doctor {
                machine: machine(),
                checks: vec![Check {
                    name: "disk: https://example.invalid/secret-path".into(),
                    status: CheckStatus::Ok,
                    detail: "ok".into(),
                    fix: None,
                }],
                windows_gpu: None,
            }),
        );
        desk.hides("secret-path");

        // Tab switch fetches devices only when connected and not yet loaded.
        desk.click("diagnostics/page/diagnostics:report");
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);
        desk.rt.update(|s, _| s.session.devices = None);
        desk.click("diagnostics/page/diagnostics:error");
        let _ = desk.asks("devices");
        desk.rt
            .update(|s, _| s.session.link = Some(Link::Disconnected));
        desk.click("diagnostics/page/diagnostics:report");
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);
    }

    #[test]
    fn virtual_camera_stop_and_held_return_take() {
        use isocast_protocol::virtual_camera::{VirtualCameraState, VirtualCameraStatus};
        use serde_json::json;

        let vcam = |state| VirtualCameraStatus {
            state,
            transport: "windows-directshow".into(),
            removable: true,
            ..Default::default()
        };
        let mut desk = Desk::new();
        desk.status["virtual_camera"] = json!(vcam(VirtualCameraState::Stopped));
        desk.status["scene"] = json!("main");
        desk.status["preview"] = json!("intro");
        desk.wait(4.);
        desk.calls.clear();

        // Stop is never suppressed by the double-click guard, while an
        // immediate restart right after Stop is.
        desk.click("controls-camera");
        let (start_id, _) = desk.asks("virtual_camera_start");
        desk.status["virtual_camera"] = json!(vcam(VirtualCameraState::Running));
        desk.answer(start_id, json!(vcam(VirtualCameraState::Running)));
        desk.click("controls-camera");
        let (stop_id, _) = desk.asks("virtual_camera_stop");
        desk.status["virtual_camera"] = json!(vcam(VirtualCameraState::Stopped));
        desk.answer(stop_id, json!(vcam(VirtualCameraState::Stopped)));
        desk.click("controls-camera");
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);

        // Held Return repeats never re-fire Take, even past DOUBLE_CLICK,
        // whether the canvas surface is focused or focus is empty.
        desk.rt.on_key = Some(key);
        desk.rt.update(|_, tx| tx.focus("canvas:surface", false));
        desk.settle();
        desk.press(Key::Enter, Mods::NONE, false);
        let _ = desk.asks("take");
        std::thread::sleep(std::time::Duration::from_millis(600));
        desk.press(Key::Enter, Mods::NONE, true);
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);

        desk.rt.update(|_, tx| tx.blur());
        desk.settle();
        desk.press(Key::Enter, Mods::NONE, true);
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);
        desk.press(Key::Enter, Mods::NONE, false);
        let _ = desk.asks("take");
    }

    #[test]
    fn preview_resolution_pref_round_trips_and_matches_platform_setting() {
        let dir = std::env::temp_dir().join(format!(
            "isocast-preview-res-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("isocast-ui.json");
        let mut layout = Layout::default();
        assert_eq!(layout.preview.resolution, PreviewResolution::W960);
        layout.save_to(&path).unwrap();
        let saved = read_prefs(&path).unwrap();
        if cfg!(target_os = "linux") {
            assert_eq!(saved["preview_resolution"], "960");
        } else {
            assert!(saved.get("preview_resolution").is_none());
        }
        for (value, raw) in [
            (PreviewResolution::W1280, "1280"),
            (PreviewResolution::W1920, "1920"),
            (PreviewResolution::View, "view"),
            (PreviewResolution::W960, "960"),
        ] {
            layout.preview.resolution = value;
            layout.save_to(&path).unwrap();
            assert_eq!(read_prefs(&path).unwrap()["preview_resolution"], raw);
            assert_eq!(Layout::load_from(&path).preview.resolution, value);
        }
        let mut bad = read_prefs(&path).unwrap();
        bad["preview_resolution"] = serde_json::json!("unknown");
        write_prefs(&path, bad).unwrap();
        assert_eq!(
            Layout::load_from(&path).preview.resolution,
            PreviewResolution::W960
        );
        let _ = std::fs::remove_dir_all(&dir);

        if crate::preview::has_resolution_setting() {
            for query in ["blurry", "sharp", "preview resolution", "max width"] {
                let desk = settings_with(query);
                desk.shows("Maximum width");
                desk.shows("Match view");
            }
            let mut desk = settings_with("blurry");
            desk.calls.clear();
            desk.click("settings/preview-resolution/3");
            desk.click("settings/ok");
            assert!(desk.rt.state.dialog.is_empty());
            assert_eq!(
                desk.rt.state.layout.preview.resolution,
                PreviewResolution::View
            );
            assert!(desk.calls.is_empty(), "{:?}", desk.calls);
        } else {
            let mut desk = Desk::new();
            assert!(
                !settings::entries(&desk.rt.state)
                    .iter()
                    .any(|e| e.id == "general/preview-resolution")
            );
            desk.rt
                .update(|s, _| settings::open_at(s, "general/preview-rate"));
            desk.settle();
            desk.hides("Maximum width");
        }
    }

    #[test]
    fn projector_rate_pref_round_trips_edits_and_caps_targets() {
        let dir = std::env::temp_dir().join(format!(
            "isocast-projector-rate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("isocast-ui.json");
        let mut layout = Layout::default();
        assert_eq!(layout.preview.projector_rate, ProjectorRate::Canvas);
        for (value, raw) in [
            (ProjectorRate::Canvas, "canvas"),
            (ProjectorRate::Fps30, "30"),
            (ProjectorRate::Fps15, "15"),
            (ProjectorRate::Canvas, "canvas"),
        ] {
            layout.preview.projector_rate = value;
            layout.save_to(&path).unwrap();
            assert_eq!(read_prefs(&path).unwrap()["projector_rate"], raw);
            assert_eq!(Layout::load_from(&path).preview.projector_rate, value);
        }
        let mut bad = read_prefs(&path).unwrap();
        bad["projector_rate"] = serde_json::json!("unknown");
        write_prefs(&path, bad).unwrap();
        assert_eq!(
            Layout::load_from(&path).preview.projector_rate,
            ProjectorRate::Canvas
        );
        let _ = std::fs::remove_dir_all(&dir);

        // Searchable and editable in Settings without calling the engine.
        for query in ["projector frame rate", "15"] {
            let desk = settings_with(query);
            desk.shows("Projector frame rate");
            desk.shows("Up to 15 fps");
        }
        let mut desk = settings_with("projector frame rate");
        desk.calls.clear();
        desk.click("settings/projector-rate/2");
        desk.click("settings/ok");
        assert!(desk.rt.state.dialog.is_empty());
        assert_eq!(
            desk.rt.state.layout.preview.projector_rate,
            ProjectorRate::Fps15
        );
        assert!(desk.calls.is_empty(), "{:?}", desk.calls);

        // Caps single and multiview projector targets without raising slower
        // canvases or coupling to the main preview's limit_fps toggle.
        let with_fps = |target: &str, canvas_fps: u32, studio: bool| {
            let mut app = connected_app(Some(target), studio);
            let mut setup = app.session.setup.as_deref().unwrap().clone();
            setup.canvas.fps = canvas_fps;
            app.session
                .confirm(Some(serde_json::to_value(setup).unwrap()), 2);
            app.session.recompute();
            app
        };
        let mut single = with_fps("program", 60, false);
        single.layout.preview.limit_fps = true;
        for (rate, expected) in [
            (ProjectorRate::Canvas, 60),
            (ProjectorRate::Fps30, 30),
            (ProjectorRate::Fps15, 15),
        ] {
            single.layout.preview.projector_rate = rate;
            let targets = projectors::targets(&single);
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].3, expected, "60 fps canvas @ {rate:?}");
        }

        let mut slow = with_fps("program", 24, false);
        for (rate, expected) in [
            (ProjectorRate::Canvas, 24),
            (ProjectorRate::Fps30, 24),
            (ProjectorRate::Fps15, 15),
        ] {
            slow.layout.preview.projector_rate = rate;
            assert_eq!(projectors::targets(&slow)[0].3, expected);
        }

        let mut fast = with_fps("program", 120, false);
        for (rate, expected) in [
            (ProjectorRate::Canvas, 60),
            (ProjectorRate::Fps30, 30),
            (ProjectorRate::Fps15, 15),
        ] {
            fast.layout.preview.projector_rate = rate;
            assert_eq!(projectors::targets(&fast)[0].3, expected);
        }

        let mut multi = with_fps("multiview", 60, true);
        for (rate, main_fps, scene_fps) in [
            (ProjectorRate::Canvas, 60, 30),
            (ProjectorRate::Fps30, 30, 30),
            (ProjectorRate::Fps15, 15, 15),
        ] {
            multi.layout.preview.projector_rate = rate;
            let targets = projectors::targets(&multi);
            assert!(targets.iter().any(|(t, ..)| t == "program"));
            assert!(targets.iter().any(|(t, ..)| t == "preview"));
            assert!(targets.iter().any(|(t, ..)| t.starts_with("scene:")));
            for (target, _, _, fps) in targets {
                let want = if target.starts_with("scene:") {
                    scene_fps
                } else {
                    main_fps
                };
                assert_eq!(fps, want, "{target} @ {rate:?}");
            }
        }
    }
}
