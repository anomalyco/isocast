use serde_json::{Value, json};

use crate::desk::Desk;

#[test]
fn the_vod_switch_marks_a_source_and_says_when_it_takes_effect() {
    let mut desk = Desk::new();
    let stream = |vod: Value| {
        let mut stream = json!({
            "id": "main", "service": "twitch", "server": "rtmp://127.0.0.1/live",
            "state": "live", "enabled": true, "key_set": true
        });
        stream
            .as_object_mut()
            .unwrap()
            .extend(vod.as_object().unwrap().clone());
        serde_json::from_value::<isocast_protocol::stream::StreamStatus>(stream).unwrap()
    };
    desk.rt.update(|s, _| s.open_dialog("mixer:strip", "mic"));
    desk.settle();
    desk.shows("Leave out of Twitch VOD");
    desk.hides("next stream");
    let live = stream(json!({}));
    desk.rt.update(|s, _| s.session.set_stream(live));
    desk.settle();
    desk.shows("You’re live, so this starts with your next stream.");

    desk.click("mixer:vod:mic");
    let (id, params) = desk.asks("apply");
    assert_eq!(
        params["patch"],
        json!({"sources": [{"id": "mic", "audio": {"leave_out_of_vod": true}}]})
    );
    desk.setup["sources"][3]["audio"] = json!({"leave_out_of_vod": true});
    desk.revision = 11;
    desk.answer(id, json!({"revision": 11, "changes": [], "notes": []}));
    let why = "Music IS going into the VOD. The server refused it.";
    let live = stream(json!({"vod_warning": why}));
    desk.rt.update(|s, _| s.session.set_stream(live));
    desk.click("mixer:close");
    desk.shows(&format!("main · {why}"));
    desk.hides("Not in VOD");

    // Confirmed, the stream says so and the warning goes.
    let live = stream(json!({"vod_track": true}));
    desk.rt.update(|s, _| s.session.set_stream(live));
    desk.rt.update(|s, _| s.open_dialog("controls:stream", ""));
    desk.settle();
    desk.shows("Separate mix");
    desk.hides("Music IS");
    desk.rt.update(|s, _| s.close_dialog());
    desk.settle();
    desk.shows("Not in VOD");
}

#[test]
fn the_vod_switch_is_only_there_for_twitch() {
    let mut desk = Desk::new();
    desk.setup["stream"] = json!({"service": "youtube"});
    desk.changed("v4");
    desk.rt.update(|s, _| s.open_dialog("mixer:strip", "mic"));
    desk.settle();
    desk.hides("Leave out of Twitch VOD");
}
