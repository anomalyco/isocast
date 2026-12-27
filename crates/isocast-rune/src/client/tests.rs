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

#[test]
fn pipelined_revision_gap_blocks_stale_setup_and_keeps_external_mute() {
    use crate::daemon::Update;
    use isocast_protocol::api::RpcError;

    let mut desk = Desk::new();
    let move_x = |x: i64| json!({"scenes": [{"id": "main", "items": [{"id": "camera-inset", "rect": {"x": x}}]}]});
    desk.rt.update(|s, _| s.edit_live(move_x(100), "drag:1"));
    desk.wait(0.02);
    let (e1, p1) = desk.asks("apply");
    assert_eq!(p1["revision"], 10);
    desk.rt.update(|s, _| s.edit_live(move_x(200), "drag:1"));
    desk.settle();
    let (e2, p2) = desk.asks("apply");
    assert_eq!(p2["revision"], 11);

    // An external hotkey mutes mic and an agent adds a scene at rev 11.
    let stale_copy = desk.setup.clone();
    desk.setup = merge_patch(&desk.setup, &mic(true));
    desk.setup = merge_patch(
        &desk.setup,
        &json!({"scenes": [{"id": "agent", "name": "Agent", "items": []}]}),
    );
    desk.revision = 11;
    desk.refuse(
        e1,
        RpcError::WRONG_STATE,
        "the live setup is at revision 11, not 10; plan the change again",
    );

    // E2 matches rev 11 and returns rev 12. Deliver it without auto-answering
    // the triggered `get` so we can verify immediate undo/replace_setup blocking.
    desk.setup = merge_patch(&desk.setup, &move_x(200));
    desk.revision = 12;
    desk.rt.update(|s, _| {
        s.update_client(Update::Reply {
            id: e2,
            result: Ok(json!({"revision": 12, "changes": [], "notes": []})),
        });
        assert!(s.session.confirmed_gap);
        assert!(s.client.reading_setup);
        s.undo();
        s.replace_setup(stale_copy);
        assert!(s.session.queue.is_empty());
        assert!(s.session.inflight.is_empty());
    });

    // Completing the reload clears the gap without baking rev 11 into undo.
    desk.settle();
    assert!(!desk.rt.state.session.confirmed_gap);
    assert!(desk.calls.is_empty(), "{:?}", desk.calls);
    undo(&mut desk);
    assert!(muted(&desk), "undo after revision gap unmuted mic");
    assert_eq!(
        names(&desk.setup["scenes"]),
        ["main", "intro", "brb", "agent"]
    );
    assert_eq!(
        desk.setup["scenes"][0]["items"][1]["rect"]["x"],
        json!(1392)
    );
}

#[test]
fn queued_setup_is_dropped_when_reload_advances_revision() {
    let mut desk = Desk::new();
    hide(&mut desk);

    // Queue an undo while a `get` for an external hotkey mute is in flight.
    desk.setup = merge_patch(&desk.setup, &mic(true));
    desk.revision += 1;
    desk.rt.update(|s, _| {
        s.reload();
        assert!(s.client.reading_setup);
        s.undo();
        assert_eq!(s.session.queue.len(), 1);
    });
    desk.settle();
    assert!(
        desk.calls.is_empty(),
        "stale undo was re-stamped: {:?}",
        desk.calls
    );
    assert!(muted(&desk));
    assert!(hidden(&desk));

    // The rolled-back undo step remains and now merges cleanly against rev 12.
    undo(&mut desk);
    assert!(!hidden(&desk));
    assert!(muted(&desk));

    // Same for `replace_setup` queued while `reading_setup`.
    let stale = desk.setup.clone();
    desk.setup = merge_patch(
        &desk.setup,
        &json!({"scenes": [{"id": "agent", "name": "Agent", "items": []}]}),
    );
    desk.revision += 1;
    desk.rt.update(|s, _| {
        s.reload();
        s.replace_setup(stale);
    });
    desk.settle();
    assert!(
        desk.calls.is_empty(),
        "stale replace_setup was re-stamped: {:?}",
        desk.calls
    );
    assert_eq!(
        names(&desk.setup["scenes"]),
        ["main", "intro", "brb", "agent"]
    );
}

#[test]
fn keep_muted_covers_starting_busy_and_replay_and_surfaces_notes() {
    use isocast_protocol::api::EngineState;
    use isocast_protocol::replay::{ReplayState, ReplayStatus};

    for case in 0..6 {
        let mut desk = Desk::new();
        edit(&mut desk, mic(true));
        desk.rt.update(|s, _| match case {
            0 => s.session.status.as_mut().unwrap().state = EngineState::Starting,
            1 => s.session.busy_record = true,
            2 => s.session.busy_stream = true,
            3 => s.session.busy_canvas_stream = true,
            4 => {
                s.session.replay = Some(ReplayStatus {
                    state: ReplayState::Running,
                    seconds: 30,
                    ..ReplayStatus::default()
                });
            }
            _ => {
                s.session.canvases.push(
                    serde_json::from_value(json!({
                        "id": "vertical",
                        "name": "Vertical",
                        "canvas": {"width": 1080, "height": 1920, "fps": 30},
                        "follow_main": true,
                        "recorded": false,
                        "replay": {"canvas": "vertical", "state": "running", "seconds": 30}
                    }))
                    .unwrap(),
                );
            }
        });
        desk.rt.update(|s, _| s.undo());
        desk.settle();
        assert!(desk.calls.is_empty(), "case {case} sent a no-op apply");
        assert!(muted(&desk), "case {case} unmuted mic");
        desk.shows("Mic stays muted");
    }

    // Combined edit: undo keeps mic muted, updates redo.after, and surfaces notes.
    let mut desk = Desk::new();
    let both = merge_patch(&serde_json::from_str(HIDE).unwrap(), &mic(true));
    edit(&mut desk, both);
    desk.rt.update(|s, _| {
        s.session.busy_stream = true;
        s.undo();
    });
    desk.settle();
    let (id, params) = desk.asks("apply");
    desk.setup = params["setup"].clone();
    desk.revision += 1;
    desk.answer(
        id,
        json!({"revision": desk.revision, "changes": [], "notes": ["Messages stays hidden in Desk"]}),
    );
    assert!(!hidden(&desk) && muted(&desk));
    desk.shows("Mic stays muted");
    desk.shows("Messages stays hidden in Desk");

    // Because redo.after kept `muted: true`, an external unmute survives redo.
    desk.rt.update(|s, _| s.session.busy_stream = false);
    elsewhere(&mut desk, &mic(false));
    redo(&mut desk);
    assert!(hidden(&desk));
    assert!(!muted(&desk), "redo.after was not updated after keep_muted");
}

#[test]
fn undo_merges_omitted_defaults_checks_kind_unique_keys_order_and_f32() {
    // Omitted default `Source.audio` keeps a concurrent mute when undoing gain.
    let mut desk = Desk::new();
    edit(
        &mut desk,
        json!({"sources": [{"id": "mic", "audio": {"gain_db": -3.0}}]}),
    );
    elsewhere(&mut desk, &mic(true));
    undo(&mut desk);
    assert!(muted(&desk), "undo wiped concurrent mute on default audio");
    assert_eq!(desk.setup["sources"][3]["audio"]["gain_db"], json!(0.0));

    // Omitted empty `filters` keeps a concurrently added filter without
    // widening `f32` `0.6` in the session's JSON.
    let mut desk = Desk::new();
    edit(
        &mut desk,
        json!({"sources": [{"id": "camera", "filters": [{"id": "a", "kind": "sharpen", "sharpness": 0.6}]}]}),
    );
    elsewhere(
        &mut desk,
        &json!({"sources": [{"id": "camera", "filters": [{"id": "b", "kind": "sharpen", "sharpness": 0.6}]}]}),
    );
    desk.rt.update(|s, _| {
        s.undo();
        let filters = &s.session.setup_json().unwrap()["sources"][0]["filters"];
        assert_eq!(names(filters), ["b"]);
        assert_eq!(filters[0]["sharpness"], json!(0.6));
    });
    accept(&mut desk);
    assert_eq!(names(&desk.setup["sources"][0]["filters"]), ["b"]);

    // Duplicate-key (id-less same-kind) filters keep `now` instead of mis-merging.
    let mut desk = Desk::new();
    let mut dupes = desk.setup.clone();
    dupes["sources"][0]["filters"] = json!([
        {"kind": "sharpen", "sharpness": 0.25},
        {"kind": "sharpen", "sharpness": 0.5}
    ]);
    desk.rt.update(|s, _| s.replace_setup(dupes));
    accept(&mut desk);
    desk.setup["sources"][0]["filters"] = json!([
        {"kind": "sharpen", "sharpness": 0.25},
        {"kind": "sharpen", "sharpness": 0.75}
    ]);
    desk.changed("dupes");
    desk.wait(1.);
    undo(&mut desk);
    let filters = desk.setup["sources"][0]["filters"].as_array().unwrap();
    assert_eq!(filters.len(), 2);
    assert_eq!(filters[1]["sharpness"], json!(0.75));

    // Concurrent `kind` swap keeps the new variant without old-variant fields.
    let mut desk = Desk::new();
    edit(&mut desk, json!({"sources": [{"id": "camera", "fps": 24}]}));
    desk.setup["sources"][0] =
        json!({"id": "camera", "name": "Camera", "kind": "color", "color": "#112233"});
    desk.changed("swap");
    desk.wait(1.);
    undo(&mut desk);
    assert_eq!(desk.setup["sources"][0]["kind"], "color");
    assert!(desk.setup["sources"][0].get("fps").is_none());

    // Disjoint reorder made elsewhere is preserved instead of reverted.
    let mut desk = Desk::new();
    elsewhere(
        &mut desk,
        &json!({"scenes": [{"id": "d", "name": "D", "items": []}]}),
    );
    let mut moved = desk.setup.clone();
    moved["scenes"].as_array_mut().unwrap().swap(0, 1);
    desk.rt.update(|s, _| s.replace_setup(moved));
    accept(&mut desk);
    desk.setup["scenes"].as_array_mut().unwrap().swap(2, 3);
    desk.changed("reorder");
    desk.wait(1.);
    undo(&mut desk);
    assert_eq!(names(&desk.setup["scenes"]), ["intro", "main", "d", "brb"]);
}

#[test]
fn undo_rolls_back_on_failed_apply_and_failed_history_restore() {
    use isocast_protocol::api::RpcError;

    let mut desk = Desk::new();
    hide(&mut desk);
    // A stale undo keeps its step on the undo stack.
    desk.rt.update(|s, _| s.undo());
    desk.settle();
    let (id, _) = desk.asks("apply");
    desk.refuse(id, RpcError::WRONG_STATE, "revision changed");
    assert!(hidden(&desk));
    undo(&mut desk);
    assert!(!hidden(&desk));

    // A refused edit removes its phantom step and restores the redo stack.
    desk.rt.update(|s, _| s.edit(mic(true)));
    desk.settle();
    let (id, _) = desk.asks("apply");
    desk.refuse(id, RpcError::FAILED, "refused");
    redo(&mut desk);
    assert!(hidden(&desk));

    // A failed HistoryRestore pops its dangling step instead of capturing the
    // next external change.
    let mut desk = Desk::new();
    let ver = |id: &str, rev: u64| {
        json!({
            "id": id, "at": "2026-12-20T10:00:00Z", "by": "app", "origin": "local",
            "message": "", "summary": ["Change"], "revision": rev, "collection": "show"
        })
    };
    desk.rt.update(|s, _| crate::history::open(s));
    desk.settle();
    let (id, _) = desk.asks("history_list");
    desk.answer(
        id,
        json!({"versions": [ver("v2", 10), ver("v1", 9)], "more": false}),
    );
    let (id, _) = desk.asks("history_restore");
    desk.answer(
        id,
        json!({"applied": false, "changes": [], "version": null}),
    );
    desk.click("history:version:v1");
    let (id, _) = desk.asks("history_restore");
    desk.answer(
        id,
        json!({"applied": false, "changes": [{"path": "canvas.fps", "before": 30, "after": 60}], "version": null}),
    );
    desk.click("history:restore");
    let (id, params) = desk.asks("history_restore");
    assert_eq!(params["dry_run"], false);
    desk.refuse(id, RpcError::WRONG_STATE, "revision changed");
    desk.rt.update(|s, _| s.close_dialog());
    desk.calls.clear();
    elsewhere(&mut desk, &mic(true));
    undo(&mut desk);
    assert!(muted(&desk), "failed restore captured external mute");
}

#[test]
fn early_stop_streaming_stops_late_canvas_and_never_suppresses_stop() {
    let one = |canvas: &str, state: &str| {
        json!({"id": "main", "canvas": canvas, "service": "custom",
            "server": "rtmp://127.0.0.1/live", "state": state,
            "enabled": true, "key_set": true})
    };
    let mut desk = Desk::new();
    desk.setup["stream"] = json!({"service": "custom", "server": "rtmp://127.0.0.1/live"});
    desk.status["stream"] = one("main", "offline");
    desk.status["vertical_streams"] = json!([one("vertical", "offline")]);
    desk.changed("streams");
    desk.wait(4.);
    desk.calls.clear();

    // Start both canvases, then immediately stop (<500 ms) once main is live.
    desk.click("controls-stream");
    let (start_main, p_main) = desk.asks("stream_start");
    let (start_vert, p_vert) = desk.asks("stream_start");
    assert!(p_main.is_null());
    assert_eq!(p_vert["canvas"], "vertical");

    desk.event(json!({"type": "stream", "stream": one("main", "live")}));
    desk.settle();
    desk.click("controls-stream");
    let (stop_main, _) = desk.asks("stream_stop");
    let (stop_vert, sp_vert) = desk.asks("stream_stop");
    assert_eq!(sp_vert["canvas"], "vertical");

    desk.refuse(start_main, -32000, "stopped");
    desk.answer(stop_main, one("main", "offline"));
    desk.answer(stop_vert, one("vertical", "offline"));
    assert!(desk.calls.is_empty(), "{:?}", desk.calls);

    // Late vertical StreamStart returning active triggers an immediate stop.
    desk.answer(start_vert, one("vertical", "live"));
    let (_, late_stop) = desk.asks("stream_stop");
    assert_eq!(late_stop["canvas"], "vertical");

    // Stop Recording right after Start Recording (<500 ms) is never suppressed.
    desk.click("controls-record");
    let (start_rec, _) = desk.asks("start");
    desk.status["state"] = json!("recording");
    desk.answer(start_rec, json!({"files": []}));
    desk.click("controls-record");
    desk.asks("request_stop");
}

#[test]
fn disconnect_keeps_offline_bug_report_and_levels_redraw_only_on_peak_change() {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    use isocast_protocol::api::{AudioLevel, Event, Method};
    use isocast_protocol::diagnostics::BugReportParams;

    use crate::daemon::{Link, Update};

    let mut desk = Desk::new();
    let offline_ok = Rc::new(Cell::new(None));
    let online_ok = Rc::new(Cell::new(None));
    let off = offline_ok.clone();
    let on = online_ok.clone();
    let slot = Arc::new(Mutex::new(Some(vec![AudioLevel {
        source: "mic".into(),
        rms_db: -10.0,
        peak_db: -10.0,
        channels: None,
    }])));
    let slot_ref = slot.clone();
    desk.rt.update(move |s, _| {
        s.client.levels = Some(slot_ref);
        s.call(
            Method::BugReport(BugReportParams {
                preview_id: Some("app-1".into()),
                ..BugReportParams::default()
            }),
            move |_, res| off.set(Some(res.is_ok())),
        );
        s.call(Method::Devices, move |_, res| on.set(Some(res.is_ok())));
    });
    desk.settle();
    let (report_id, _) = desk.asks("bug_report");
    let _ = desk.asks("devices");
    // Re-populate buffered levels right before disconnect.
    *slot.lock().unwrap() = Some(vec![AudioLevel {
        source: "mic".into(),
        rms_db: -5.0,
        peak_db: -5.0,
        channels: None,
    }]);
    desk.reconnect(Update::Link(Link::Disconnected, String::new()));
    assert_eq!(online_ok.get(), Some(false));
    assert_eq!(offline_ok.get(), None, "offline report was cancelled");
    assert!(slot.lock().unwrap().is_none());
    assert!(desk.rt.state.session.levels.is_empty());
    desk.answer(report_id, json!({}));
    assert_eq!(offline_ok.get(), Some(true));

    // Properties redraws on Levels only when the inspected source's db_text changes.
    let pkt = |peak_db: f64| Event::Levels {
        levels: vec![AudioLevel {
            source: "mic".into(),
            rms_db: peak_db,
            peak_db,
            channels: None,
        }],
    };
    desk.rt.update(|s, _| {
        s.dialog = "properties".into();
        s.arg = "camera".into();
        assert!(!s.event(pkt(-12.0)));
        s.arg = "mic".into();
        assert!(!s.event(pkt(-12.01)));
        assert!(s.event(pkt(-11.5)));
    });
}

#[test]
fn failed_source_skips_properties_feed_and_failed_start_does_not_double_toast() {
    use isocast_protocol::api::{Event, SourceRun, SourceStatus};

    let mut desk = Desk::new();
    desk.rt.update(|s, _| {
        let id = s
            .session
            .setup
            .as_ref()
            .unwrap()
            .sources
            .iter()
            .find(|src| src.kind.has_video())
            .expect("a video source in Desk::new()")
            .id
            .clone();
        crate::properties::open(s, &id);
        assert_eq!(
            crate::properties::target(s),
            Some((id.clone(), 960, 540, 30))
        );
        let failed: SourceStatus = serde_json::from_value(json!({
            "source": id,
            "state": SourceRun::Failed,
            "error": "camera.device: \"Cam\" not found (no cameras connected)"
        }))
        .unwrap();
        s.session.running.insert(id, failed);
        assert_eq!(crate::properties::target(s), None);

        // A refused Start emits Stopped(report=None, by_itself=false) alongside
        // the RPC error; keep "Couldn’t start recording" without a duplicate.
        let why = "camera.device: \"Cam\" not found (no cameras connected)";
        s.session.busy_record = true;
        let stopped: Event = serde_json::from_value(json!({
            "type": "stopped",
            "error": why,
            "report": null,
            "by_itself": false
        }))
        .unwrap();
        s.event(stopped.clone());
        assert!(s.notice.is_none());

        s.session.busy_record = false;
        s.error(format!("Couldn’t start recording: {why}"));
        s.event(stopped);
        assert!(
            s.notice
                .as_ref()
                .is_some_and(|n| n.message.starts_with("Couldn’t start recording:")),
            "{:?}",
            s.notice.as_ref().map(|n| &n.message)
        );
    });
}
