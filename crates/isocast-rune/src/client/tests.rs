//! Changes, undoing them, and takes, against the stand-in engine.
use isocast_protocol::change::merge_patch;
use serde_json::{Value, json};

use crate::desk::Desk;

/// Take the window's changes, as the engine does.
fn accept(desk: &mut Desk) {
    desk.settle();
    while let Some(at) = desk.calls.iter().position(|(_, name, _)| name == "apply") {
        let (id, _, params) = desk.calls.remove(at);
        desk.setup = match params.get("patch") {
            Some(patch) => merge_patch(&desk.setup, patch),
            None => params["setup"].clone(),
        };
        desk.revision += 1;
        let applied = json!({"revision": desk.revision, "changes": [], "notes": []});
        desk.answer(id, applied);
    }
    desk.wait(1.);
}

/// An agent, a hotkey or another window changes the setup.
fn elsewhere(desk: &mut Desk, patch: &Value) {
    desk.setup = merge_patch(&desk.setup, patch);
    desk.changed("theirs");
    desk.wait(1.);
}

fn edit(desk: &mut Desk, patch: Value) {
    desk.rt.update(|s, _| s.edit(patch));
    accept(desk);
}

fn undo(desk: &mut Desk) {
    desk.rt.update(|s, _| s.undo());
    accept(desk);
}

fn redo(desk: &mut Desk) {
    desk.rt.update(|s, _| s.redo());
    accept(desk);
}

fn muted(desk: &Desk) -> bool {
    desk.setup["sources"][3]["audio"]["muted"] == true
}

fn mic(muted: bool) -> Value {
    json!({"sources": [{"id": "mic", "audio": {"muted": muted}}]})
}

fn names(list: &Value) -> Vec<&str> {
    let items = list.as_array().unwrap().iter();
    items
        .map(|item| item["id"].as_str().or(item["source"].as_str()).unwrap())
        .collect()
}

fn hidden(desk: &Desk) -> bool {
    desk.setup["scenes"][0]["items"][1]["visible"] == false
}

const HIDE: &str =
    r#"{"scenes": [{"id": "main", "items": [{"id": "camera-inset", "visible": false}]}]}"#;

fn hide(desk: &mut Desk) {
    edit(desk, serde_json::from_str(HIDE).unwrap());
    assert!(hidden(desk));
}

#[test]
fn undo_takes_back_one_change_and_leaves_what_others_did_since() {
    let mut desk = Desk::new();
    hide(&mut desk);
    // A hotkey mutes the microphone, and an agent builds a scene.
    elsewhere(&mut desk, &mic(true));
    elsewhere(
        &mut desk,
        &json!({"scenes": [{"id": "agent", "name": "Agent", "items": []}]}),
    );
    undo(&mut desk);
    assert!(!hidden(&desk));
    assert!(muted(&desk), "undo turned the microphone on");
    assert_eq!(
        names(&desk.setup["scenes"]),
        ["main", "intro", "brb", "agent"]
    );
    // Nothing is left to undo, and trying changes nothing.
    let before = desk.setup.clone();
    undo(&mut desk);
    assert_eq!(desk.setup, before);

    // Their changes since stay through a redo too.
    elsewhere(
        &mut desk,
        &json!({"scenes": [{"id": "late", "name": "Late", "items": []}]}),
    );
    redo(&mut desk);
    assert!(hidden(&desk) && muted(&desk));
    assert_eq!(
        names(&desk.setup["scenes"]),
        ["main", "intro", "brb", "agent", "late"]
    );
    // What they changed after it is theirs.
    elsewhere(
        &mut desk,
        &json!({"scenes": [{"id": "main", "items": [
            {"id": "camera-inset", "visible": true}
        ]}]}),
    );
    undo(&mut desk);
    assert!(!hidden(&desk));
}

#[test]
fn undo_puts_removed_and_moved_things_back_in_their_places() {
    let mut desk = Desk::new();
    let items = |desk: &Desk| {
        let list = desk.setup["scenes"][0]["items"].clone();
        names(&list).join(" ")
    };
    let first = "slides camera-inset lower-third";
    assert_eq!(items(&desk), first);
    let main = |items: Value| json!({"scenes": [{"id": "main", "items": items}]});
    edit(
        &mut desk,
        main(json!([{"id": "camera-inset", "remove": true}])),
    );
    elsewhere(
        &mut desk,
        &main(
            json!([{"id": "logo", "source": "brb-art", "rect": {"x": 0, "y": 0, "width": 9, "height": 9}}]),
        ),
    );
    assert_eq!(items(&desk), "slides lower-third logo");
    undo(&mut desk);
    assert_eq!(items(&desk), format!("{first} logo"));

    // Moved, with one of theirs in between by then.
    let mut moved = desk.setup.clone();
    moved["scenes"].as_array_mut().unwrap().swap(0, 2);
    desk.rt.update(|s, _| s.replace_setup(moved));
    accept(&mut desk);
    assert_eq!(names(&desk.setup["scenes"]), ["brb", "intro", "main"]);
    elsewhere(
        &mut desk,
        &json!({"scenes": [{"id": "agent", "name": "Agent", "items": []}]}),
    );
    undo(&mut desk);
    assert_eq!(
        names(&desk.setup["scenes"]),
        ["main", "intro", "brb", "agent"]
    );

    // A source that was added goes, with its place in the mix only.
    edit(
        &mut desk,
        json!({
            "sources": [{"id": "music", "name": "Music", "kind": "tone", "frequency": 440}],
            "recording": {"program": {"audio": ["mic", "music"]}}
        }),
    );
    elsewhere(
        &mut desk,
        &json!({
            "sources": [{"id": "guest", "name": "Guest", "kind": "tone", "frequency": 440}],
            "recording": {"program": {"audio": ["mic", "music", "guest"]}}
        }),
    );
    undo(&mut desk);
    assert_eq!(
        desk.setup["recording"]["program"]["audio"],
        json!(["mic", "guest"])
    );
    assert!(names(&desk.setup["sources"]).ends_with(&["mic", "guest"]));
}

#[test]
fn undo_takes_back_what_the_engine_made_of_a_change_too() {
    let mut desk = Desk::new();
    let camera = |desk: &Desk| desk.setup["scenes"][0]["items"][1]["rect"]["x"].clone();
    let there = camera(&desk);
    // It gives the item its picture's own place as it takes the change.
    let made = json!({"visible": false, "rect": {"x": 1000}});
    let mut made =
        json!({"id": "main", "items": [merge_patch(&made, &json!({"id": "camera-inset"}))]});
    made["vertical"] = json!({"items": []});
    desk.rt
        .update(|s, _| s.edit(serde_json::from_str(HIDE).unwrap()));
    desk.settle();
    let (id, _) = desk.asks("apply");
    desk.setup = merge_patch(&desk.setup, &json!({"scenes": [made]}));
    desk.revision += 1;
    let applied = json!({"revision": desk.revision, "changes": [], "notes": []});
    desk.answer(id, applied);
    desk.wait(1.);
    undo(&mut desk);
    assert!(!hidden(&desk));
    assert_eq!(camera(&desk), there);
    redo(&mut desk);
    assert!(hidden(&desk));
    assert_eq!(camera(&desk), json!(1000));
}

#[test]
fn undo_never_turns_a_microphone_on_while_people_hear_it() {
    let mut desk = Desk::new();
    edit(&mut desk, mic(true));
    desk.status["state"] = json!("recording");
    desk.wait(4.);
    undo(&mut desk);
    assert!(muted(&desk));
    desk.shows("Mic stays muted");

    // Off air it is a change like any other.
    let mut desk = Desk::new();
    edit(&mut desk, mic(true));
    undo(&mut desk);
    assert!(!muted(&desk));
}

/// The scenes the window asked to have on air or in preview, by its calls.
fn takes(desk: &mut Desk) -> usize {
    let calls = std::mem::take(&mut desk.calls);
    calls.iter().filter(|(_, name, _)| name == "take").count()
}

#[test]
fn a_double_click_or_a_held_return_takes_once() {
    let mut desk = Desk::new();
    desk.status["scene"] = json!("main");
    desk.status["preview"] = json!("intro");
    desk.wait(4.);
    desk.click("canvas:take");
    desk.click("canvas:take");
    assert_eq!(takes(&mut desk), 1);
    assert_eq!(desk.rt.state.session.scene.as_deref(), Some("intro"));

    std::thread::sleep(std::time::Duration::from_millis(600));
    // Meant, it does put the other one back.
    desk.click("canvas:take");
    assert_eq!(takes(&mut desk), 1);
    assert_eq!(desk.rt.state.session.scene.as_deref(), Some("main"));

    std::thread::sleep(std::time::Duration::from_millis(600));
    desk.rt.update(|_, tx| tx.focus("canvas:surface", false));
    desk.settle();
    desk.press(rune::Key::Enter, rune::Mods::NONE, false);
    for _ in 0..20 {
        desk.press(rune::Key::Enter, rune::Mods::NONE, true);
    }
    assert_eq!(takes(&mut desk), 1);
    // Another scene right after it is another take.
    desk.click("scene:brb");
    desk.click("canvas:take");
    assert_eq!(takes(&mut desk), 1);
    assert_eq!(desk.rt.state.session.scene.as_deref(), Some("brb"));
}

#[test]
fn a_stream_the_engine_dropped_is_said_to_have_ended() {
    use crate::daemon::{Link, Update};
    let live = |state: &str| {
        json!({"id": "main", "service": "custom", "server": "rtmp://127.0.0.1/live",
            "state": state, "enabled": true, "key_set": true})
    };
    let back = |ends: bool| {
        let mut desk = Desk::new();
        desk.status["stream"] = live("live");
        desk.status["state"] = json!("recording");
        desk.wait(4.);
        if ends {
            desk.status["stream"] = live("offline");
            desk.status["state"] = json!("idle");
        }
        desk.reconnect(Update::Link(Link::Disconnected, String::new()));
        desk
    };
    let mut desk = back(true);
    // Each stays until it is dismissed.
    desk.wait(60.);
    assert!(desk.says("Your stream ended at ") && desk.says("Your recording ended at "));
    desk.click("alert:ended:streams:dismiss");
    assert!(!desk.says("Your stream ended at ") && desk.says("Your recording ended at "));
    // Only the connection was gone: nothing ended.
    back(false).hides("ended");
}

#[test]
fn what_ends_by_itself_is_said_until_it_is_dismissed_or_on_again() {
    let mut desk = Desk::new();
    let stopped = |by_itself: bool| {
        json!({"type": "stopped", "report": null, "error": "the disk is full",
            "by_itself": by_itself})
    };
    // Someone ended it.
    desk.event(stopped(false));
    desk.wait(60.);
    assert!(!desk.says("Your recording ended"));
    desk.event(stopped(true));
    desk.wait(60.);
    assert!(desk.says("Your recording ended at ") && desk.says("the disk is full"));
    desk.event(json!({"type": "started", "files": []}));
    desk.settle();
    assert!(!desk.says("Your recording ended"));

    let stream = |state: &str| {
        json!({"type": "stream", "stream": {"id": "main", "service": "custom",
            "server": "rtmp://127.0.0.1/live", "state": state, "enabled": true, "key_set": true,
            "last_error": "the server closed it"}})
    };
    // It was never live: starting it says so.
    for state in ["connecting", "failed"] {
        desk.event(stream(state));
    }
    desk.wait(60.);
    assert!(!desk.says("Your stream ended"));
    for state in ["connecting", "live", "reconnecting", "failed"] {
        desk.event(stream(state));
    }
    desk.wait(60.);
    assert!(desk.says("Your stream ended at ") && desk.says("the server closed it"));
    desk.event(stream("connecting"));
    desk.settle();
    assert!(!desk.says("Your stream ended"));
}
