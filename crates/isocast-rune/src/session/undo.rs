//! Undo takes back one change of this window's, not everything since: a
//! hotkey, an agent or another window may have changed the setup meanwhile.
use std::collections::BTreeSet;

use isocast_protocol::Setup;
use isocast_protocol::change::item_key;
use serde_json::{Map, Value};

/// The setup before and after a change.
pub(crate) struct Step {
    pub before: Value,
    /// None until the change is known to be made.
    pub after: Option<Value>,
}

impl Step {
    /// `now` with this change taken back, or None if that changes nothing.
    pub fn taken_back(&self, now: &Value) -> Option<Value> {
        let [before, after, now] = [&self.before, self.after.as_ref()?, now].map(typed);
        let next = back(Some(&before), Some(&after), Some(&now))?;
        (next != now).then_some(next)
    }
}

/// With what was left out written out: the engine does so in its own time,
/// which is no change.
fn typed(setup: &Value) -> Value {
    serde_json::from_value::<Setup>(setup.clone())
        .and_then(serde_json::to_value)
        .unwrap_or_else(|_| setup.clone())
}

/// `now`, where the change from `before` to `after` is taken back. What
/// someone else has changed again since stays theirs.
fn back(before: Option<&Value>, after: Option<&Value>, now: Option<&Value>) -> Option<Value> {
    if before == after {
        return now.cloned();
    }
    if now == after {
        return before.cloned();
    }
    match (before, after, now) {
        (Some(Value::Object(b)), Some(Value::Object(a)), Some(Value::Object(n)))
            if b.get("kind") == a.get("kind") =>
        {
            let fields: BTreeSet<_> = b.keys().chain(n.keys()).collect();
            let field = |key: &String| {
                let value = back(b.get(key), a.get(key), n.get(key))?;
                Some((key.clone(), value))
            };
            let fields = fields.into_iter().filter_map(field);
            Some(Value::Object(fields.collect::<Map<_, _>>()))
        }
        (Some(Value::Array(b)), Some(Value::Array(a)), Some(Value::Array(n)))
            if [b, a, n]
                .into_iter()
                .flatten()
                .all(|item| name(item).is_some()) =>
        {
            Some(Value::Array(list(b, a, n)))
        }
        // The change added all of it.
        (None, Some(Value::Object(_) | Value::Array(_)), _) => None,
        _ => now.cloned(),
    }
}

/// What tells an item of a list from the others.
fn name(item: &Value) -> Option<&str> {
    item.as_str().or_else(|| item_key(item))
}

fn place(items: &[Value], id: &Value) -> Option<usize> {
    items.iter().position(|item| name(item) == name(id))
}

fn list(before: &[Value], after: &[Value], now: &[Value]) -> Vec<Value> {
    let find = |items: &'_ [Value], id: &Value| place(items, id).map(|at| items[at].clone());
    let mut out = Vec::new();
    for item in now {
        match (find(before, item), find(after, item)) {
            // The change added it.
            (None, Some(_)) => {}
            (b, a) => out.extend(back(b.as_ref(), a.as_ref(), Some(item))),
        }
    }
    // What the change removed goes back behind what it was behind.
    for (at, item) in before.iter().enumerate() {
        if place(after, item).is_none() && place(now, item).is_none() {
            let behind = before[..at].iter().rev().find_map(|b| place(&out, b));
            out.insert(behind.map_or(0, |at| at + 1), item.clone());
        }
    }
    // The order, if the change was to it: only of what it moved.
    let common = |of: &[Value], other: &[Value]| -> Vec<Value> {
        let both = |item: &&Value| place(other, item).is_some() && place(&out, item).is_some();
        of.iter().filter(both).cloned().collect()
    };
    let (was, is) = (common(before, after), common(after, before));
    if was.iter().map(name).ne(is.iter().map(name)) {
        let mut slots: Vec<_> = was.iter().filter_map(|item| place(&out, item)).collect();
        slots.sort_unstable();
        let moved: Vec<_> = was.iter().filter_map(|item| find(&out, item)).collect();
        for (slot, item) in slots.into_iter().zip(moved) {
            out[slot] = item;
        }
    }
    out
}
