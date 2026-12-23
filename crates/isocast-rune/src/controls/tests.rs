use isocast_protocol::stream::StreamStatus;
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
