//! Undo takes back one change of this window's, not everything since: a
//! hotkey, an agent or another window may have changed the setup meanwhile.
use std::collections::{BTreeSet, HashMap, HashSet};

use isocast_protocol::Setup;
use isocast_protocol::change::item_key;
use serde_json::{Map, Value};

/// The setup before and after a change.
pub(crate) struct Step {
    pub id: u64,
    pub before: Value,
    /// None until the change is known to be made.
    pub after: Option<Value>,
}

impl Step {
    /// `now` with this change taken back, or None if that changes nothing.
    pub fn taken_back(&self, now: &Value) -> Option<Value> {
        let [before, after, now] = [&self.before, self.after.as_ref()?, now].map(typed);
        let next = back(Some(&before), Some(&after), Some(&now), true)?;
        let next = match serde_json::from_value::<Setup>(next.clone()) {
            Ok(parsed) => isocast_protocol::to_json(parsed).unwrap_or(next),
            Err(_) if serde_json::from_value::<Setup>(now.clone()).is_ok() => {
                // Merging an added optional object against an empty map can
                // drop a required field (such as `stream.service`); keep `now`
                // for added objects in that case rather than breaking `Setup`.
                let fallback = back(Some(&before), Some(&after), Some(&now), false)?;
                typed(&fallback)
            }
            Err(_) => next,
        };
        (next != now).then_some(next)
    }
}

/// With what was left out written out: the engine does so in its own time,
/// which is no change. Uses `to_json` so `f32` fields are not widened.
fn typed(setup: &Value) -> Value {
    serde_json::from_value::<Setup>(setup.clone())
        .and_then(isocast_protocol::to_json)
        .unwrap_or_else(|_| setup.clone())
}

/// `now`, where the change from `before` to `after` is taken back. What
/// someone else has changed again since stays theirs.
fn back(
    before: Option<&Value>,
    after: Option<&Value>,
    now: Option<&Value>,
    merge_added: bool,
) -> Option<Value> {
    if before == after {
        return now.cloned();
    }
    if now == after {
        return before.cloned();
    }
    match (before, after, now) {
        (Some(Value::Object(b)), Some(Value::Object(a)), Some(Value::Object(n)))
            if b.get("kind") == a.get("kind") && a.get("kind") == n.get("kind") =>
        {
            Some(Value::Object(object(b, a, n, merge_added)))
        }
        // `skip_serializing_if` omits default objects (e.g. `Source.audio`,
        // `Setup.{chat,hotkeys,cover}`): merge sibling edits made elsewhere
        // against an empty map instead of deleting the whole section. Tagged
        // objects (`kind`) keep `now` so their tag is never stripped.
        (None, Some(Value::Object(a)), Some(Value::Object(n)))
            if merge_added && a.get("kind").is_none() && n.get("kind").is_none() =>
        {
            let merged = object(&Map::new(), a, n, merge_added);
            (!merged.is_empty()).then_some(Value::Object(merged))
        }
        (Some(Value::Array(b)), Some(Value::Array(a)), Some(Value::Array(n)))
            if uniquely_keyed(b) && uniquely_keyed(a) && uniquely_keyed(n) =>
        {
            Some(Value::Array(list(b, a, n, merge_added)))
        }
        // Same for `skip_serializing_if` empty lists (e.g. `filters`,
        // `hidden_apps`, `canvases`).
        (None, Some(Value::Array(a)), Some(Value::Array(n)))
            if uniquely_keyed(a) && uniquely_keyed(n) =>
        {
            let merged = list(&[], a, n, merge_added);
            (!merged.is_empty()).then_some(Value::Array(merged))
        }
        _ => now.cloned(),
    }
}

fn object(
    b: &Map<String, Value>,
    a: &Map<String, Value>,
    n: &Map<String, Value>,
    merge_added: bool,
) -> Map<String, Value> {
    let fields: BTreeSet<&String> = b.keys().chain(n.keys()).collect();
    fields
        .into_iter()
        .filter_map(|key| {
            let value = back(b.get(key), a.get(key), n.get(key), merge_added)?;
            Some((key.clone(), value))
        })
        .collect()
}

/// What tells an item of a list from the others.
fn name(item: &Value) -> Option<&str> {
    item.as_str().or_else(|| item_key(item))
}

fn uniquely_keyed(items: &[Value]) -> bool {
    let mut seen = HashSet::with_capacity(items.len());
    items
        .iter()
        .all(|item| name(item).is_some_and(|key| seen.insert(key)))
}

fn index(items: &[Value]) -> HashMap<&str, &Value> {
    items
        .iter()
        .filter_map(|item| Some((name(item)?, item)))
        .collect()
}

fn place(items: &[Value], key: &str) -> Option<usize> {
    items.iter().position(|item| name(item) == Some(key))
}

fn list(before: &[Value], after: &[Value], now: &[Value], merge_added: bool) -> Vec<Value> {
    let before_by = index(before);
    let after_by = index(after);
    let now_by = index(now);
    let mut out = Vec::with_capacity(now.len());
    for item in now {
        let Some(key) = name(item) else { continue };
        match (before_by.get(key).copied(), after_by.get(key).copied()) {
            // The change added it.
            (None, Some(_)) => {}
            (b, a) => out.extend(back(b, a, Some(item), merge_added)),
        }
    }
    // What the change removed goes back behind what it was behind.
    for (at, item) in before.iter().enumerate() {
        let Some(key) = name(item) else { continue };
        if !after_by.contains_key(key) && !now_by.contains_key(key) {
            let behind = before[..at]
                .iter()
                .rev()
                .find_map(|b| place(&out, name(b)?));
            out.insert(behind.map_or(0, |at| at + 1), item.clone());
        }
    }
    // Revert the order of shared items only when this change moved them and
    // nothing else has reordered them since.
    let out_pos: HashMap<&str, usize> = out
        .iter()
        .enumerate()
        .filter_map(|(i, item)| Some((name(item)?, i)))
        .collect();
    let was: Vec<&str> = before
        .iter()
        .filter_map(name)
        .filter(|&k| after_by.contains_key(k) && out_pos.contains_key(k))
        .collect();
    let is: Vec<&str> = after
        .iter()
        .filter_map(name)
        .filter(|&k| before_by.contains_key(k) && out_pos.contains_key(k))
        .collect();
    let current: Vec<&str> = now
        .iter()
        .filter_map(name)
        .filter(|&k| {
            before_by.contains_key(k) && after_by.contains_key(k) && out_pos.contains_key(k)
        })
        .collect();
    if was != is && current == is {
        let order: Vec<usize> = was
            .iter()
            .filter_map(|&k| out_pos.get(k).copied())
            .collect();
        let mut slots = order.clone();
        slots.sort_unstable();
        drop(out_pos);
        let moved: Vec<Value> = order
            .into_iter()
            .map(|at| std::mem::replace(&mut out[at], Value::Null))
            .collect();
        for (slot, item) in slots.into_iter().zip(moved) {
            out[slot] = item;
        }
    }
    out
}
