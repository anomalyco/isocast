use isocast_protocol::stream::StreamStatus;
use rune::ElementInfo;
use serde_json::json;

use crate::desk::Desk;

fn dropped(id: &str, wait: f64) -> StreamStatus {
    serde_json::from_value(json!({
        "id": id, "service": "twitch", "server": "rtmp://127.0.0.1/live",
        "state": "reconnecting", "enabled": true, "key_set": true,
        "next_retry_in_seconds": wait, "outage_frames": 1
    }))
    .unwrap()
}

#[test]
fn a_dropped_stream_says_when_it_tries_next() {
    let mut desk = Desk::new();
    desk.rt
        .update(|s, _| s.session.set_stream(dropped("main", 3.2)));
    desk.settle();
    desk.shows("Reconnecting, next try in 4 s · 1 frame lost to outages");
    desk.hides("main ·");

    // Trying right now.
    desk.rt
        .update(|s, _| s.session.set_stream(dropped("main", 0.)));
    desk.settle();
    desk.hides("next try");

    // With another destination, which one it is matters.
    desk.rt.update(|s, _| {
        s.session.set_stream(dropped("main", 2.));
        s.session.streams.push(dropped("backup", 2.));
    });
    desk.settle();
    desk.shows("main · Reconnecting, next try in 2 s");
}

#[test]
fn a_stream_that_comes_back_says_so_instead_of_reconnecting() {
    let mut desk = Desk::new();
    let now = |desk: &mut Desk, state: &str| {
        let mut stream = json!(dropped("main", 2.));
        stream["state"] = json!(state);
        desk.event(json!({"type": "stream", "stream": stream}));
        desk.settle();
    };
    now(&mut desk, "live");
    desk.hides("live again");
    now(&mut desk, "reconnecting");
    desk.shows("Stream is reconnecting");
    now(&mut desk, "live");
    desk.shows("Stream is live again");
    desk.hides("Stream is reconnecting");
}

#[test]
fn a_streams_clock_ticks_every_second_between_the_engines_answers() {
    let mut desk = Desk::new();
    let stream = |state: &str, elapsed: f64| {
        let mut stream = json!(dropped("main", 2.6));
        stream["state"] = json!(state);
        stream["elapsed_seconds"] = json!(elapsed);
        stream
    };
    desk.event(json!({"type": "stream", "stream": stream("live", 63.2)}));
    desk.settle();
    desk.shows("LIVE 00:01:03");
    for (seconds, clock) in [(0.7, "00:01:03"), (0.2, "00:01:04"), (1., "00:01:05")] {
        desk.wait(seconds);
        desk.shows(&format!("LIVE {clock}"));
        desk.shows(&format!("Streaming for {clock}"));
    }

    // The engine's own time wins when it answers.
    desk.event(json!({"type": "stream", "stream": stream("reconnecting", 65.9)}));
    desk.settle();
    desk.shows("RECONNECTING 00:01:05");
    desk.shows("next try in 3 s");
    desk.wait(0.7);
    desk.shows("RECONNECTING 00:01:06");
    desk.shows("next try in 2 s");
}

#[test]
fn the_selected_source_is_named_in_one_frame() {
    let mut desk = Desk::new();
    desk.status["scene"] = json!("main");
    desk.wait(4.);
    let words = |desk: &Desk| -> Vec<String> {
        let words: Vec<_> = desk
            .rt
            .elements()
            .into_iter()
            .filter(|e| e.path.contains("transport:source") && e.text.is_some())
            .collect();
        for e in &words {
            assert!(!e.exiting && e.opacity == 1., "half there: {:?}", e.text);
            let off = (0..4).map(|i| (e.rect[i] - e.target[i]).abs());
            assert!(off.fold(0., f32::max) < 0.5, "on its way: {:?}", e.text);
        }
        words.into_iter().filter_map(|e| e.text).collect()
    };
    assert_eq!(words(&desk), ["No source selected"]);
    desk.rt.update(|s, _| s.select("camera-inset"));
    desk.rt.frame(1. / 60.);
    let named = words(&desk);
    assert!(named.iter().any(|w| w == "Properties"), "{named:?}");
    assert!(!named.iter().any(|w| w.contains("No source")), "{named:?}");
    desk.rt.update(|s, _| s.select(""));
    desk.rt.frame(1. / 60.);
    assert_eq!(words(&desk), ["No source selected"]);
}

/// The camera of the stand-in setup as a display, selected.
fn screen() -> Desk {
    let mut desk = Desk::new();
    desk.setup["sources"][0] = json!({"id": "camera", "name": "Desk", "kind": "display"});
    desk.changed("a screen");
    desk.wait(4.);
    desk.rt.update(|s, _| s.select("camera-inset"));
    desk.settle();
    desk.calls.clear();
    desk
}

#[test]
#[cfg(target_os = "macos")]
fn a_screen_zooms_to_the_mouse_from_its_button_its_menu_and_search() {
    use crate::palette;
    use rune::{Key, Mods};

    let mut desk = screen();
    desk.click("transport-zoom");
    let (id, params) = desk.asks("mouse_zoom");
    assert_eq!(params, json!({"source": "camera", "on": true}));
    // Not before the engine says so.
    desk.shows("Zoom to Mouse");
    let zoom = json!({"amount": 2.0, "follow": true, "clicks": false});
    let answer = |on| json!({"source": "camera", "on": on, "changed": true, "zoom": zoom});
    desk.answer(id, answer(true));
    desk.shows("Zoom Out");
    // A status asked for before that doesn't take it back; a hotkey does.
    desk.event(json!({"type": "mouse_zoom_changed", "source": "camera", "on": false}));
    desk.shows("Zoom to Mouse");
    // The rest of a double-click doesn't start over.
    desk.click("transport-zoom");
    assert!(desk.calls.is_empty(), "{:?}", desk.calls);

    std::thread::sleep(std::time::Duration::from_millis(600));
    desk.click("sources:more");
    desk.click("sources:action:zoom");
    let (id, _) = desk.asks("mouse_zoom");
    desk.refuse(id, -32000, "mouse_zoom: not today");
    desk.shows("Couldn’t zoom: mouse_zoom: not today");

    desk.press(Key::Command('k'), Mods::CMD, false);
    desk.typing("zoom");
    let (rows, _) = palette::found(&desk.rt.state);
    assert_eq!(rows[0].0, "Zoom to Mouse in Desk", "{rows:#?}");
    assert!(
        rows.iter().any(|(name, _)| name == "Zoom to mouse"),
        "{rows:#?}"
    );
    desk.press(Key::Enter, Mods::NONE, false);
    let (id, params) = desk.asks("mouse_zoom");
    assert_eq!(params, json!({"source": "camera", "on": true}));
    desk.answer(id, answer(true));

    // How it zooms is the source's own, and Settings knows where.
    desk.rt
        .update(|s, _| crate::settings::open_at(s, "source/zoom"));
    desk.settle();
    let (id, _) = desk.asks("devices");
    desk.refuse(id, -32000, "none here");
    desk.shows("Follow the mouse");
    desk.click("properties/source/mouse_zoom.clicks");
    desk.click("properties/apply");
    let (_, params) = desk.asks("apply");
    let source = json!({"id": "camera", "mouse_zoom": {"clicks": true}});
    assert_eq!(params["patch"], json!({"sources": [source]}));
}

#[test]
fn only_a_whole_screen_on_a_mac_offers_to_zoom_to_the_mouse() {
    let mut desk = screen();
    if !cfg!(target_os = "macos") {
        desk.hides("Zoom to Mouse");
    }
    for source in [
        json!({"id": "camera", "name": "Desk", "kind": "camera", "device": "Logi"}),
        json!({"id": "camera", "name": "Desk", "kind": "window", "app": "Safari"}),
    ] {
        desk.setup["sources"][0] = source;
        desk.changed("another kind");
        desk.wait(4.);
        desk.shows("Properties");
        desk.hides("Zoom to Mouse");
        desk.rt.update(|s, _| crate::properties::open(s, "camera"));
        desk.settle();
        desk.hides("Follow the mouse");
        desk.rt.update(|s, _| s.close_dialog());
    }
}

/// The end of a double-click must not undo what its start did, however fast
/// the engine is: a stream just ended would be live again.
#[test]
fn a_double_click_on_an_output_does_one_thing() {
    let live = |state: &str| {
        json!({"id": "main", "service": "custom", "server": "rtmp://127.0.0.1/live",
            "state": state, "enabled": true, "key_set": true})
    };
    let mut desk = Desk::new();
    desk.status["stream"] = live("live");
    desk.status["state"] = json!("recording");
    desk.wait(4.);
    desk.calls.clear();
    desk.click("controls-stream");
    let (id, _) = desk.asks("stream_stop");
    desk.status["stream"] = live("offline");
    desk.answer(id, live("offline"));
    desk.wait(4.);
    desk.shows("Start Streaming");
    desk.click("controls-stream");
    assert!(desk.calls.is_empty(), "{:?}", desk.calls);

    desk.click("controls-record");
    let (id, _) = desk.asks("request_stop");
    desk.status["state"] = json!("idle");
    desk.answer(id, json!({"session_id": 1, "finalizing": false}));
    desk.wait(4.);
    desk.click("controls-record");
    assert!(desk.calls.is_empty(), "{:?}", desk.calls);

    std::thread::sleep(std::time::Duration::from_millis(600));
    desk.click("controls-record");
    desk.asks("start");
}

/// Going live is finished once every service has answered, which one that is
/// down takes ten seconds over. Viewers of the others see the program by then.
#[test]
fn a_stream_can_be_stopped_while_another_service_is_still_being_reached() {
    let one = |id: &str, state: &str| {
        json!({"id": id, "service": "custom", "server": "rtmp://127.0.0.1/live",
            "state": state, "enabled": true, "key_set": true})
    };
    let mut desk = Desk::new();
    desk.setup["stream"] = json!({"service": "custom", "server": "rtmp://127.0.0.1/live"});
    desk.status["stream"] = one("main", "offline");
    desk.changed("a stream");
    desk.wait(4.);
    desk.calls.clear();
    desk.click("controls-stream");
    let (start, _) = desk.asks("stream_start");
    // Nobody sees anything yet: there is nothing to stop.
    std::thread::sleep(std::time::Duration::from_millis(600));
    desk.click("controls-stream");
    assert!(desk.calls.is_empty(), "{:?}", desk.calls);

    desk.event(json!({"type": "stream", "stream": one("main", "live")}));
    desk.settle();
    desk.shows("Stop Streaming");
    std::thread::sleep(std::time::Duration::from_millis(600));
    desk.click("controls-stream");
    let (stop, _) = desk.asks("stream_stop");
    // The start gives up because of it: that is no news.
    desk.refuse(start, -32000, "the stream was stopped before it went live");
    desk.status["stream"] = one("main", "offline");
    desk.answer(stop, one("main", "offline"));
    desk.wait(1.);
    desk.hides("Couldn’t start streaming");
    desk.shows("Start Streaming");
}

fn element<'a>(
    elements: &'a [ElementInfo],
    what: &str,
    find: impl Fn(&ElementInfo) -> bool,
) -> &'a ElementInfo {
    elements
        .iter()
        .find(|e| find(e))
        .unwrap_or_else(|| panic!("missing {what}"))
}

fn inside(inner: &ElementInfo, outer: [f32; 4]) {
    let [x, y, w, h] = inner.rect;
    assert!(w > 0. && h > 0., "empty rect {:?}", inner.rect);
    assert!(
        x >= outer[0] - 0.5,
        "{:?} outside left {:?}",
        inner.rect,
        outer
    );
    assert!(
        x + w <= outer[0] + outer[2] + 0.5,
        "{:?} outside right {:?}",
        inner.rect,
        outer
    );
    assert!(
        y >= outer[1] - 0.5,
        "{:?} outside top {:?}",
        inner.rect,
        outer
    );
    assert!(
        y + h <= outer[1] + outer[3] + 0.5,
        "{:?} outside bottom {:?}",
        inner.rect,
        outer
    );
}

#[test]
fn a_long_destination_keeps_iso_count_and_warnings_in_the_status_bar() {
    let path = "/tmp/isocast-virtual-4CvJNg/home/Videos/Isocast-qa-status-bar-recording-destination-with-a-long-synthetic-folder-name/level-two-test-directory";
    let warning = "Automatic Quality · Preview at 30 fps";
    for sized in [(960., 620.), (1280., 800.)] {
        let mut desk = Desk::sized(sized);
        desk.setup["recording"]["folder"] = json!(path);
        desk.setup["recording"]["iso"]["enabled"] = json!(true);
        desk.setup["recording"]["iso"]["sources"] = json!(["camera"]);
        desk.status["load_warning"] = json!({
            "cause": "encoder_contention",
            "message": warning,
            "encode_latency_ms": 12.0,
            "pending_frames": 1,
            "system_cpu_percent": null,
            "thermal_state": 0
        });
        desk.changed("a long destination");
        desk.wait(4.);

        let full = format!("Records to {path} · 1 ISO file · {warning}");
        desk.shows(&full);
        let elements = desk.rt.elements();
        let row = desk.rt.presented("output-status").unwrap().0;
        let summary = element(&elements, "status summary", |e| {
            e.key.as_deref() == Some("status-summary")
        });
        assert_eq!(summary.help.as_deref(), Some(full.as_str()));
        assert_eq!(summary.label.as_deref(), Some(full.as_str()));
        assert_eq!(summary.text.as_deref(), Some(full.as_str()));
        assert_eq!(summary.accessible_name.as_deref(), Some(full.as_str()));
        // AccessKit/AT-SPI names a Label from its value, not its label property.
        let tree = desk.rt.accessibility_tree();
        let (_, node) = tree
            .nodes
            .iter()
            .find(|(_, n)| n.author_id() == Some("status-summary"))
            .expect("status-summary node");
        assert_eq!(node.role(), rune::accesskit::Role::Label);
        assert_eq!(node.value(), Some(full.as_str()));
        let path_at = element(&elements, "destination path", |e| {
            e.key.as_deref() == Some("status-summary-path")
        });
        assert_eq!(path_at.text.as_deref(), Some(path));
        assert!(path_at.truncate);
        let iso = element(&elements, "ISO count", |e| {
            e.key.as_deref() != Some("status-summary")
                && e.text.as_deref().is_some_and(|t| t.contains("1 ISO file"))
        });
        let warn = element(&elements, "warning", |e| {
            e.key.as_deref() != Some("status-summary")
                && e.text.as_deref().is_some_and(|t| t.contains(warning))
        });
        assert!(!iso.text_cut, "ISO count is cut: {iso:?}");
        assert!(!warn.text_cut, "warning is cut: {warn:?}");
        for part in [path_at, iso, warn] {
            inside(part, row);
        }
        assert!(
            iso.rect[0] >= path_at.rect[0] + path_at.rect[2] - 0.5,
            "path {:?} iso {:?} warn {:?} row {row:?} summary {:?}",
            path_at.rect,
            iso.rect,
            warn.rect,
            summary.rect
        );
        assert!(
            warn.rect[0] >= iso.rect[0] + iso.rect[2] - 0.5,
            "iso {:?} warn {:?}",
            iso.rect,
            warn.rect
        );
        let drops = desk.rt.presented("status-drops").unwrap().0;
        assert!(
            warn.rect[0] + warn.rect[2] <= drops[0] + 0.5,
            "warning overlaps dropped frames: {:?} vs {drops:?}",
            warn.rect
        );
        if sized.0 < 1000. {
            assert!(
                path_at.text_cut,
                "path should middle-truncate at compact width"
            );
            assert!(
                path_at.rect[2] < desk.rt.presented("status-summary").unwrap().0[2],
                "path should shrink instead of the ISO count or warning"
            );
            // A recording take uses the same destination treatment.
            desk.status["state"] = json!("recording");
            desk.wait(4.);
            let recording = format!("Recording to {path} · 1 ISO file · {warning}");
            desk.shows(&recording);
            let elements = desk.rt.elements();
            let path_at = element(&elements, "recording path", |e| {
                e.key.as_deref() == Some("status-summary-path")
            });
            assert!(path_at.text_cut);
            let warn = element(&elements, "recording warning", |e| {
                e.key.as_deref() != Some("status-summary")
                    && e.text.as_deref().is_some_and(|t| t.contains(warning))
            });
            assert!(!warn.text_cut);
        }
    }
}

#[test]
fn a_long_destination_fits_in_full_at_wide_width() {
    let path = "/tmp/isocast-virtual-4CvJNg/home/Videos/Isocast-qa-status-bar-recording-destination-with-a-long-synthetic-folder-name/level-two-test-directory";
    // Desk uses the host fallback font (not main.rs's bundled Mona Sans);
    // 1920 px leaves room for the 142-char path even in wider DejaVu Sans.
    let mut desk = Desk::sized((1920., 800.));
    desk.setup["recording"]["folder"] = json!(path);
    desk.setup["recording"]["iso"]["enabled"] = json!(true);
    desk.setup["recording"]["iso"]["sources"] = json!(["camera"]);
    desk.changed("a long destination");
    desk.wait(4.);
    let full = format!("Records to {path} · 1 ISO file");
    desk.shows(&full);
    let elements = desk.rt.elements();
    let path_at = element(&elements, "destination path", |e| {
        e.key.as_deref() == Some("status-summary-path")
    });
    assert!(!path_at.text_cut, "wide path should fit whole: {path_at:?}");
    let iso = element(&elements, "ISO count", |e| {
        e.key.as_deref() != Some("status-summary")
            && e.text.as_deref().is_some_and(|t| t.contains("1 ISO file"))
    });
    assert!(!iso.text_cut);
}

#[test]
fn a_unicode_destination_keeps_its_leaf_count_and_warning_visible() {
    let path =
        "/tmp/isocast-qa-録画/ホーム/ビデオ/日本語のフォルダー名-с-кириллицей-café-🎬-final-目录";
    let warning = "Automatic Quality · Preview at 30 fps";
    let mut desk = Desk::sized((960., 620.));
    desk.setup["recording"]["folder"] = json!(path);
    desk.setup["recording"]["iso"]["enabled"] = json!(true);
    desk.setup["recording"]["iso"]["sources"] = json!(["camera"]);
    desk.status["load_warning"] = json!({
        "cause": "encoder_contention",
        "message": warning,
        "encode_latency_ms": 12.0,
        "pending_frames": 1,
        "system_cpu_percent": null,
        "thermal_state": 0
    });
    desk.changed("a Unicode destination");
    desk.wait(4.);
    let full = format!("Records to {path} · 1 ISO file · {warning}");
    desk.shows(&full);
    let elements = desk.rt.elements();
    let summary = element(&elements, "status summary", |e| {
        e.key.as_deref() == Some("status-summary")
    });
    assert_eq!(summary.help.as_deref(), Some(full.as_str()));
    assert_eq!(summary.accessible_name.as_deref(), Some(full.as_str()));
    let path_at = element(&elements, "Unicode destination", |e| {
        e.key.as_deref() == Some("status-summary-path")
    });
    assert_eq!(path_at.text.as_deref(), Some(path));
    assert!(path_at.text_cut);
    let iso = element(&elements, "ISO count", |e| {
        e.key.as_deref() != Some("status-summary")
            && e.text.as_deref().is_some_and(|t| t.contains("1 ISO file"))
    });
    let warn = element(&elements, "warning", |e| {
        e.key.as_deref() != Some("status-summary")
            && e.text.as_deref().is_some_and(|t| t.contains(warning))
    });
    assert!(!iso.text_cut);
    assert!(!warn.text_cut);
    let row = desk.rt.presented("output-status").unwrap().0;
    for part in [path_at, iso, warn] {
        inside(part, row);
    }
}
