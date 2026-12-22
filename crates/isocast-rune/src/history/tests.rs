use isocast_protocol::api::RpcError;
use rune::Key;
use serde_json::{Value, json};

use crate::desk::Desk;

/// Open History on `versions`, the newest selected and checked.
fn history(versions: Value) -> Desk {
    let mut desk = Desk::new();
    desk.rt.update(|s, _| super::open(s));
    desk.settle();
    let (id, params) = desk.asks("history_list");
    assert_eq!(params["collection"], "show");
    desk.answer(id, json!({"versions": versions, "more": false}));
    let (id, params) = desk.asks("history_restore");
    assert_eq!(params["dry_run"], true);
    desk.answer(id, plan(json!([])));
    desk
}

fn plan(changes: Value) -> Value {
    json!({"applied": false, "changes": changes, "version": null})
}

fn version(id: &str, by: &str, revision: u64, message: &str) -> Value {
    json!({
        "id": id, "at": "2026-12-20T10:00:00Z", "by": by, "origin": "local", "message": message,
        "summary": ["Mic (mic): gain 0 → 6 dB"], "revision": revision, "collection": "show"
    })
}

fn volume() -> Value {
    json!([
        {"path": "sources[mic].audio.gain_db", "before": 6, "after": -3.5},
        {"path": "canvas.fps", "before": 60, "after": 30}
    ])
}

fn three() -> Value {
    let mut kept = version("v1", "engine", 8, "Levels checked");
    kept["name"] = json!("Ready for Friday");
    json!([
        version("v3", "mcp:Claude Code", 10, "Bring up the mic"),
        version("v2", "app", 9, ""),
        kept
    ])
}

#[test]
fn versions_say_what_changed_and_who_did_it_and_page_in() {
    let mut desk = Desk::new();
    let mut many: Vec<_> = (0..50)
        .map(|n| version(&format!("v{}", 99 - n), "cli", 99 - n, ""))
        .collect();
    many[0] = version("v99", "mcp:Claude Code", 99, "Bring up the mic");
    many[1]["name"] = json!("Ready for Friday");
    desk.rt.update(|s, _| super::open(s));
    desk.settle();
    let (id, _) = desk.asks("history_list");
    desk.answer(id, json!({"versions": many, "more": true}));
    desk.shows("Bring up the mic, ");
    desk.shows(", current setup");
    desk.shows("Claude Code · Mic: volume 0 → 6 dB");
    desk.shows("Checkpoint: Ready for Friday");
    desk.shows("Command line");
    let (id, _) = desk.asks("history_restore");
    desk.answer(id, plan(json!([])));
    desk.shows("This is the current setup.");
    assert!(!desk.enabled("history:restore"));

    // The list has the keyboard without a click. Its end reads on.
    desk.key(Key::End);
    let restore = desk.asks("history_restore");
    assert_eq!(restore.1["version"], "v50");
    let (id, params) = desk.asks("history_list");
    assert_eq!(params["before"], "v50");
    desk.answer(
        id,
        json!({"versions": [version("v49", "cli", 49, "")], "more": false}),
    );
    assert!(desk.rt.find("history:version:v49").is_some());
}

#[test]
fn a_version_is_previewed_then_restored_and_can_be_undone() {
    let mut desk = history(three());
    desk.click("history:version:v1");
    let (id, params) = desk.asks("history_restore");
    assert_eq!(
        (&params["version"], &params["dry_run"]),
        (&json!("v1"), &json!(true))
    );
    assert!(
        !desk.enabled("history:restore"),
        "restorable before the check"
    );
    desk.answer(id, plan(volume()));
    for text in [
        "What restoring changes",
        "Volume",
        "+6.0 dB",
        "−3.5 dB",
        "Frame rate",
    ] {
        desk.shows(text);
    }

    desk.click("history:restore");
    let (id, params) = desk.asks("history_restore");
    assert_eq!(
        params,
        json!({"version": "v1", "revision": 10, "dry_run": false})
    );
    desk.answer(
        id,
        json!({"applied": true, "changes": volume(), "version": "v4"}),
    );
    assert!(desk.rt.state.dialog.is_empty());
    desk.shows("Restored the setup from “Ready for Friday”");

    // Its own event is no news.
    desk.changed("v4");
    desk.wait(1.);
    assert!(desk.calls.is_empty());
    desk.click("notice-offer");
    let (id, params) = desk.asks("history_restore");
    assert_eq!(
        params,
        json!({"version": "v3", "revision": 11, "dry_run": false})
    );
    desk.answer(id, json!({"applied": true, "changes": [], "version": "v5"}));
    desk.shows("Restore undone");
}

#[test]
fn one_source_can_be_restored_when_the_engine_refuses_the_rest() {
    let mut desk = history(three());
    desk.click("history:version:v2");
    let (id, _) = desk.asks("history_restore");
    desk.refuse(
        id,
        RpcError::FAILED,
        "the change leaves problems, so nothing was applied:\n  canvas: the canvas stays \
         1920×1080 at 60 fps while recording",
    );
    // Compared the other way around: from the version to what's live.
    let (id, params) = desk.asks("history_diff");
    assert_eq!(params, json!({"from": "v2"}));
    desk.answer(
        id,
        json!({"summary": [], "changes": [
            {"path": "sources[mic].audio.gain_db", "before": -3.5, "after": 6},
            {"path": "canvas.fps", "before": 30, "after": 60}
        ]}),
    );
    desk.shows("The canvas stays 1920×1080 at 60 fps while recording");
    assert!(!desk.enabled("history:restore"));

    desk.rt.click_by_role("button", "Restore only Mic");
    desk.settle();
    let (id, params) = desk.asks("history_restore");
    assert_eq!(params["only"], json!({"sources": ["mic"], "scenes": []}));
    desk.refuse(id, RpcError::FAILED, "microphone in use");
    desk.shows("Microphone in use");
    assert_eq!(desk.rt.state.dialog, "history");
}

#[test]
fn a_setup_that_moved_on_is_checked_again_instead_of_restored() {
    let mut desk = history(three());
    desk.click("history:version:v2");
    let (id, _) = desk.asks("history_restore");
    desk.answer(id, plan(volume()));
    desk.click("history:restore");
    let (id, _) = desk.asks("history_restore");
    desk.revision += 1;
    desk.refuse(
        id,
        RpcError::WRONG_STATE,
        "revision: the live setup is at 11, not 10; plan the restore again",
    );
    desk.shows("The setup just changed.");
    desk.asks("history_list");
    let (id, params) = desk.asks("history_restore");
    assert_eq!(params["dry_run"], true);
    desk.answer(id, plan(volume()));
    desk.click("history:restore");
    let (_, params) = desk.asks("history_restore");
    assert_eq!(params["revision"], 11);
}

#[test]
fn a_checkpoint_is_named_and_saved() {
    let mut desk = history(three());
    desk.click("history:checkpoint");
    assert!(!desk.enabled("history:save"), "saved without a name");
    desk.rt
        .update(|s, _| s.history.page.name = "  Before Saturday ".into());
    desk.settle();
    desk.click("history:save");
    let (id, params) = desk.asks("history_checkpoint");
    assert_eq!(params, json!({"name": "Before Saturday"}));
    desk.answer(id, json!({"version": "v4"}));
    let (id, _) = desk.asks("history_list");
    let mut versions = three();
    let mut saved = version("v4", "engine", 10, "");
    saved["name"] = json!("Before Saturday");
    versions.as_array_mut().unwrap().insert(0, saved);
    desk.answer(id, json!({"versions": versions, "more": false}));
    desk.shows("Checkpoint: Before Saturday");
    // The engine can't say who saved it. This window can.
    desk.shows("You · ");
}

#[test]
fn versions_of_another_collection_are_listed_but_not_restored_here() {
    let mut desk = history(three());
    desk.click("history:everything");
    let (id, params) = desk.asks("history_list");
    assert!(params.get("collection").is_none());
    let mut other = version("p1", "cli", 3, "Set up guests");
    other["collection"] = json!("pod");
    desk.answer(id, json!({"versions": [other], "more": false}));
    desk.shows("Switch to “Podcast” to restore it.");
    assert!(desk.calls.is_empty(), "asked the engine for a refusal");
    assert!(!desk.enabled("history:restore"));
}

#[test]
fn a_failure_to_read_history_can_be_retried() {
    let mut desk = Desk::new();
    desk.rt.update(|s, _| super::open(s));
    desk.settle();
    let (id, _) = desk.asks("history_list");
    desk.hides("Reading history…");
    // Drawn again once when it takes long, not at every poll until it's there.
    let mut again = |after: f64| {
        let mut changed = false;
        desk.rt.update(|s, tx| {
            let now = s.now + after;
            changed = super::poll(s, now, tx);
        });
        changed
    };
    assert_eq!(
        [0.1, 0.3, 0.35, 0.4].map(&mut again),
        [false, true, false, false]
    );
    desk.wait(0.5);
    desk.shows("Reading history…");
    desk.refuse(id, RpcError::FAILED, "disk unavailable");
    desk.shows("Couldn’t read history. Disk unavailable");
    desk.click("history:retry");
    let (id, _) = desk.asks("history_list");
    desk.answer(id, json!({"versions": [], "more": false}));
    desk.shows("No history yet");
}

#[test]
fn a_burst_from_an_agent_is_one_notice_that_undoes_all_of_it() {
    let mut desk = Desk::new();
    for id in ["v4", "v5", "v6"] {
        desk.changed(id);
        desk.wait(0.2);
    }
    assert!(desk.calls.is_empty(), "asked before the burst ended");
    desk.wait(1.);
    let (id, _) = desk.asks("history_list");
    let mut versions = three().as_array().unwrap().clone();
    for (n, id) in ["v4", "v5", "v6"].into_iter().enumerate() {
        versions.insert(
            0,
            version(id, "mcp:Claude Code", 11 + n as u64, "Trim levels"),
        );
    }
    desk.answer(id, json!({"versions": versions, "more": false}));
    desk.shows("Claude Code made 3 changes");

    // One more joins the notice that's up.
    desk.changed("v7");
    desk.wait(1.);
    let (id, _) = desk.asks("history_list");
    versions.insert(0, version("v7", "mcp:Claude Code", 14, "Trim levels"));
    desk.answer(id, json!({"versions": versions, "more": false}));
    desk.shows("Claude Code made 4 changes");
    desk.click("notice-offer");
    let (_, params) = desk.asks("history_restore");
    assert_eq!(
        params,
        json!({"version": "v3", "revision": 14, "dry_run": false})
    );
}

#[test]
fn only_changes_made_elsewhere_are_announced() {
    // This window's own edit, a checkpoint, and one the engine can't name.
    for (by, name) in [("app", None), ("cli", Some("Kept")), ("engine", None)] {
        let mut desk = Desk::new();
        desk.changed("v4");
        desk.wait(1.);
        let (id, _) = desk.asks("history_list");
        let mut new = version("v4", by, 11, "Quiet");
        new["name"] = json!(name);
        desk.answer(
            id,
            json!({"versions": [new, version("v3", "cli", 10, "")], "more": false}),
        );
        assert!(desk.rt.state.notice.is_none(), "announced {by} {name:?}");
    }
}

#[test]
fn an_undo_made_elsewhere_is_announced_without_a_name() {
    let mut desk = Desk::new();
    desk.changed("v4");
    desk.wait(1.);
    let (id, _) = desk.asks("history_list");
    let mut undo = version("v4", "engine", 11, "Undo to v2");
    undo["restored_from"] = json!("v2");
    let mut kept = version("v2", "app", 9, "");
    kept["name"] = json!("Ready for Friday");
    let versions = json!([undo, version("v3", "app", 10, ""), kept]);
    desk.answer(id, json!({"versions": versions, "more": false}));
    let notice = desk.rt.state.notice.as_ref().unwrap();
    assert_eq!(notice.message, "Undid changes back to “Ready for Friday”");
}

#[test]
fn a_notice_waits_for_the_sheet_and_loses_undo_to_a_later_edit() {
    let mut desk = Desk::new();
    desk.rt.update(|s, _| s.open_dialog("mixer:strip", "mic"));
    desk.changed("v4");
    desk.wait(2.);
    assert!(desk.calls.is_empty(), "announced under a sheet");
    desk.click("mixer:close");
    desk.wait(0.1);
    let (id, _) = desk.asks("history_list");
    let versions = json!([version("v4", "cli", 11, ""), version("v3", "app", 10, "")]);
    desk.answer(id, json!({"versions": versions, "more": false}));
    desk.shows("Command line · Mic: volume 0 → 6 dB");
    assert!(desk.rt.find("notice-offer").is_some());

    // Undo would take this edit back too.
    desk.click("mixer:M:mic");
    let (id, params) = desk.asks("apply");
    assert_eq!(
        (&params["by"], &params["revision"]),
        (&json!("app"), &json!(11))
    );
    desk.revision = 12;
    desk.answer(
        id,
        json!({"revision": 12, "changes": [], "notes": [], "version": "v5"}),
    );
    desk.shows("Command line · ");
    assert!(desk.rt.find("notice-offer").is_none());
}
