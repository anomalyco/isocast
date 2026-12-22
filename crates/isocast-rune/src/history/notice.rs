//! A change made elsewhere while the window is open. A burst (an agent at
//! work) is one notice, and its Undo goes back to before the first of them.
use std::rc::Rc;

use isocast_protocol::api::Method;
use isocast_protocol::history::{HistoryList, HistoryListParams, HistoryVersion};
use rune::WakeKey;

use super::{ask, shown, undo, words};
use crate::{App, engine, projectors};

/// Quiet that ends a burst, and the longest one goes unsaid.
const QUIET: f64 = 0.7;
const LONGEST: f64 = 3.;

#[derive(Default)]
pub(super) struct Heard {
    /// Versions announced by events, kept while their notice is up so the
    /// next change joins it.
    ids: Vec<String>,
    first: f64,
    due: Option<f64>,
    asking: bool,
}

/// A `setup_changed` event. Only the event of a settled change names its
/// version, so the steps of a drag elsewhere stay quiet.
pub fn changed(s: &mut App, version: Option<String>, by: Option<String>) {
    let Some(version) = version else { return };
    let own = s.history.own.ids.contains(&version);
    if own && by.is_some() {
        s.history.own.name = by;
    }
    if shown(s) {
        // The list itself shows it, whoever made it.
        s.history.heard = Heard::default();
        super::list(s, false);
        return;
    }
    if own || projectors::active(s) {
        return;
    }
    let up = s.notice.as_ref().is_some_and(|n| n.offers());
    let heard = &mut s.history.heard;
    if !up && heard.due.is_none() && !heard.asking {
        heard.ids.clear();
    }
    if heard.due.is_none() {
        heard.first = s.now;
    }
    heard.ids.push(version);
    heard.due = Some((s.now + QUIET).min(heard.first + LONGEST));
}

pub(super) fn poll(s: &mut App, now: f64, tx: &mut rune::Tx) -> bool {
    const WAKE: WakeKey = WakeKey::new(u64::from_be_bytes(*b"isohist1"));
    let Some(due) = s.history.heard.due else {
        return false;
    };
    if s.busy_with_dialog() {
        // Its Undo couldn't be pressed under a sheet. Closing that polls.
        return false;
    }
    // Whatever is on screen is read first.
    let due = s
        .notice
        .as_ref()
        .filter(|n| !n.offers())
        .map_or(due, |n| due.max(n.until()));
    if s.history.heard.asking {
        // Its reply polls again.
        return false;
    }
    if now < due {
        tx.wake_at_key(WAKE, due);
        return false;
    }
    tx.cancel_wake(WAKE);
    let heard = &mut s.history.heard;
    heard.due = None;
    heard.asking = true;
    let params = HistoryListParams {
        limit: Some((heard.ids.len() * 2 + 10).min(super::MOST)),
        before: None,
        collection: s.client.collection().map(str::to_owned),
    };
    ask::<HistoryList>(s, Method::HistoryList(Some(params)), |s, result| {
        s.history.heard.asking = false;
        // Failing to say so is no reason to interrupt.
        if let Ok(list) = result
            && !shown(s)
        {
            announce(s, &list.versions);
        }
    });
    false
}

/// Made elsewhere, for certain. The engine puts its own name on changes
/// that come without one, some of them this window's (hotkeys, imports).
fn elsewhere(s: &App, v: &HistoryVersion) -> bool {
    let nameless = v.by == "engine" && v.origin == "local" && v.restored_from.is_none();
    let this_app = v.by == "app" && v.origin == "local" && engine::is_local();
    s.history.heard.ids.contains(&v.id)
        && v.name.is_none()
        && !nameless
        && !this_app
        && s.history.own.name.as_ref() != Some(&v.by)
        && !s.history.own.made(v)
}

fn announce(s: &mut App, versions: &[HistoryVersion]) {
    let all: Vec<_> = versions.iter().filter(|v| elsewhere(s, v)).collect();
    let Some(newest) = all.first() else { return };
    // Undo covers them only while nothing else came after or between. A
    // checkpoint changes nothing, so it doesn't count.
    let edits: Vec<_> = versions.iter().filter(|v| v.name.is_none()).collect();
    let run = edits.iter().take_while(|v| elsewhere(s, v)).count();
    let before = edits.get(run).filter(|_| run == all.len());

    // An undo or restore comes without its client's name.
    let mut people: Vec<String> = Vec::new();
    for v in all.iter().rev().filter(|v| v.by != "engine") {
        let who = words::who(v, false);
        if !people.contains(&who) {
            people.push(who);
        }
    }
    let who = match people.as_slice() {
        [] => None,
        [one] => Some(one.clone()),
        [one, two] => Some(format!("{one} and {}", words::inside(two))),
        [one, rest @ ..] => Some(format!("{one} and {} others", rest.len())),
    };
    let message = if all.len() == 1 {
        let title = words::title(
            newest,
            versions,
            &[],
            s.session.setup.as_deref(),
            words::ROW,
        );
        let title = words::short(&title, 90);
        who.map_or_else(|| title.clone(), |who| format!("{who} · {title}"))
    } else {
        let who = who.unwrap_or_else(|| "Something else".into());
        format!("{who} made {} changes", all.len())
    };
    let said = if all.len() == 1 {
        "Change undone"
    } else {
        "Changes undone"
    };
    let revision = newest.revision;
    if let Some(before) = before.map(|v| v.id.clone()) {
        s.offer(
            message,
            "Undo",
            Some(revision),
            Rc::new(move |s| {
                s.history.heard = Heard::default();
                undo(s, before.clone(), revision, said);
            }),
        );
    } else {
        s.offer(message, "History…", None, Rc::new(super::open));
    }
}
