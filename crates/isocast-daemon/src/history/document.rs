//! Only this projection may be hashed, stored, or returned in a history diff.
//! Stream keys and websocket passwords live outside Setup. Browser sources,
//! custom servers, plugin settings and free text may still carry credentials.

use anyhow::{Context, Result, bail};
use isocast_diagnostics::redact::{Redactor, sensitive};
use isocast_protocol::change::indexed_diff;
use isocast_protocol::history::{HistoryChange, HistoryDiff, HistoryOnly};
use isocast_protocol::{AudioSettings, Setup, as_written};
use serde_json::{Value, json};

const MASK: &str = "[redacted]";

pub(super) fn project(setup: &Setup) -> Result<Value> {
    let mut value = serde_json::to_value(setup)?;
    // An explicit {} clears bindings on apply, while omission preserves
    // them. Once live, both empty representations mean no bindings.
    if let Some(fields) = value.as_object_mut()
        && fields
            .get("hotkeys")
            .and_then(Value::as_object)
            .is_some_and(|m| m.is_empty())
    {
        fields.remove("hotkeys");
    }
    scrub(&mut value, &mut Redactor::default());
    Ok(value)
}

/// Known ingest applications contain no key. Retain these so undoing a
/// destination removal also restores its server. Other RTMP and overlay
/// paths can themselves be capabilities. Parse URL fields as a whole:
/// credentials can contain delimiters that would end a URL in prose.
fn safe_url(raw: &str, redactor: &mut Redactor) -> String {
    let Ok(url) = url::Url::parse(raw) else {
        return MASK.into();
    };
    let clean = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    if clean
        && matches!(url.scheme(), "rtmp" | "rtmps")
        && matches!(url.path(), "/app" | "/live" | "/live2" | "/rtmp")
        && let Some(host) = raw.strip_suffix(url.path())
        && !host.contains('@')
        && redactor.credentials(host) == host
    {
        return raw.into();
    }
    if !clean || (url.scheme() != "file" && !matches!(url.path(), "" | "/")) {
        let public = &url[url::Position::BeforeHost..url::Position::AfterPort];
        return format!("{}://{}/{MASK}", url.scheme(), redactor.credentials(public));
    }
    redactor.credentials(raw)
}

fn scrub(value: &mut Value, redactor: &mut Redactor) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                if sensitive(key) {
                    *value = Value::String(MASK.into());
                } else if matches!(key.as_str(), "url" | "server")
                    && let Value::String(text) = value
                {
                    *text = safe_url(text, redactor);
                } else {
                    scrub(value, redactor);
                }
            }
        }
        Value::Array(values) => {
            for item in values {
                scrub(item, redactor);
            }
        }
        Value::String(text) => {
            let safe = redactor.credentials(text);
            if safe != *text {
                // Even a stripped query, fragment or userinfo with no remaining
                // path needs a marker: never silently load a stripped URL.
                *text = if safe.contains(MASK) {
                    safe
                } else {
                    format!("{safe}{MASK}")
                };
            }
        }
        _ => {}
    }
}

fn key(item: &Value) -> Option<&str> {
    ["id", "source", "scene", "kind"]
        .iter()
        .find_map(|k| item[*k].as_str())
}

/// Keep a private value only from the same field of the same live item.
/// Never send a literal placeholder to an engine, or transplant a credential
/// to another source just because two arrays now have the same length.
fn keep_private(target: &mut Value, public: &Value, live: &Value, path: &str) -> Result<()> {
    if target == public {
        *target = live.clone();
        return Ok(());
    }
    match target {
        Value::Object(map) => {
            for (field, item) in map {
                keep_private(
                    item,
                    &public[field.as_str()],
                    &live[field.as_str()],
                    &format!("{path}.{field}"),
                )?;
            }
        }
        Value::Array(items) => {
            for (i, item) in items.iter_mut().enumerate() {
                let at = if let Some(id) = key(item) {
                    public
                        .as_array()
                        .and_then(|values| values.iter().position(|v| key(v) == Some(id)))
                } else {
                    Some(i)
                };
                let (safe, raw) =
                    at.map_or((&Value::Null, &Value::Null), |j| (&public[j], &live[j]));
                keep_private(item, safe, raw, &format!("{path}[{i}]"))?;
            }
        }
        Value::String(text) if text.contains(MASK) => {
            bail!(
                "{path}: this version omits private data; configure this field first or restore only other sources or scenes"
            );
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn restore(live: &Setup, snapshot: Value, only: Option<HistoryOnly>) -> Result<Setup> {
    let public = project(live)?;
    let mut target = if let Some(only) = only {
        if only.sources.is_empty() && only.scenes.is_empty() {
            bail!("only: give at least one source or scene id");
        }
        let mut selected = public.clone();
        for (field, ids) in [("sources", only.sources), ("scenes", only.scenes)] {
            let entries = selected[field]
                .as_array_mut()
                .context("expected a setup list")?;
            let saved = snapshot[field]
                .as_array()
                .context("missing list in setup version")?;
            for id in ids {
                let position = entries.iter().position(|v| v["id"] == id);
                match (position, saved.iter().find(|v| v["id"] == id)) {
                    (Some(i), Some(value)) => entries[i] = value.clone(),
                    (None, Some(value)) => entries.push(value.clone()),
                    (Some(i), None) => {
                        entries.remove(i);
                    }
                    (None, None) => {
                        bail!("only.{field}: no {id:?} in either the live setup or that version")
                    }
                }
            }
        }
        selected
    } else {
        snapshot
    };
    keep_private(&mut target, &public, &serde_json::to_value(live)?, "setup")?;
    // Whole-setup apply treats omitted bindings as "preserve". Restoring a
    // snapshot from before the first binding needs an explicit clear.
    if target.get("hotkeys").is_none() && !live.hotkeys.is_absent() {
        target["hotkeys"] = json!({});
    }
    let setup = Setup::from_value(target)?;
    // Check the exact selection before plan() can repair a removed camera target.
    if let Some(issue) = setup.validate_loaded().first() {
        bail!("{}: {}; nothing was restored", issue.path, issue.message);
    }
    Ok(setup)
}

pub(super) fn compare(mut before: Value, mut after: Value) -> HistoryDiff {
    // A source at unity omits the entire audio object. Diff against its
    // effective defaults so the first gain change reads "0 → 6 dB".
    // Only expand a default when its counterpart has explicit settings.
    // Whole-source additions and removals retain their actual wire shape.
    let audio_ids = |value: &Value| -> std::collections::HashSet<String> {
        value["sources"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s.get("audio").is_some())
            .filter_map(|s| s["id"].as_str().map(str::to_owned))
            .collect()
    };
    let (old_audio, new_audio) = (audio_ids(&before), audio_ids(&after));
    for (setup, other) in [(&mut before, new_audio), (&mut after, old_audio)] {
        for source in setup["sources"].as_array_mut().into_iter().flatten() {
            if source.get("audio").is_none()
                && source["id"].as_str().is_some_and(|id| other.contains(id))
            {
                source["audio"] = json!(AudioSettings::default());
            }
        }
    }
    let mut changes = Vec::new();
    let mut summary = Vec::new();
    let mut summarized_total = 0usize;
    for diff in indexed_diff(&before, &after) {
        // Versions are stored, and named, with widened numbers.
        let change = HistoryChange {
            path: diff.path,
            before: as_written(diff.from.unwrap_or_default()),
            after: as_written(diff.to.unwrap_or_default()),
        };
        let is_engine_device_meta =
            change.path.ends_with(".device_name") || change.path.ends_with(".device_model");
        if !is_engine_device_meta {
            summarized_total += 1;
            if summary.len() < 8 {
                summary.push(describe(&change, &before, &after));
            }
        }
        changes.push(change);
    }
    // If every single change was device metadata, still include it so summary isn't empty.
    if summary.is_empty() && !changes.is_empty() {
        summarized_total = changes.len();
        for change in changes.iter().take(8) {
            summary.push(describe(change, &before, &after));
        }
    }
    if summarized_total > summary.len() {
        summary.push(format!("{} more changes", summarized_total - summary.len()));
    }
    HistoryDiff { changes, summary }
}

fn short(s: &str) -> String {
    let mut chars = s.chars();
    let mut out: String = chars
        .by_ref()
        .take(100)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::Bool(b) => Some(if *b { "on" } else { "off" }.into()),
        Value::Number(n) => Some(n.to_string().trim_end_matches(".0").into()),
        Value::String(s) => Some(short(s)),
        _ => None,
    }
}

fn describe(change: &HistoryChange, before: &Value, after: &Value) -> String {
    let mut label = String::new();
    let mut field = change.path.as_str();
    for (list, kind) in [
        ("scenes", "scene"),
        ("sources", "source"),
        ("canvases", "canvas"),
    ] {
        let Some((id, rest)) = field
            .strip_prefix(list)
            .and_then(|s| s.strip_prefix('['))
            .and_then(|s| s.split_once(']'))
        else {
            continue;
        };
        let name = [after, before].into_iter().find_map(|setup| {
            setup[list].as_array()?.iter().find(|v| v["id"] == id)?["name"].as_str()
        });
        label = match name {
            Some(name) if name != id => format!("{} ({id})", short(name)),
            _ => id.to_owned(),
        };
        if rest.is_empty() {
            let verb = if change.before.is_null() {
                "Added"
            } else {
                "Removed"
            };
            return format!("{verb} {kind} {label}");
        }
        label.push_str(": ");
        field = rest.trim_start_matches('.');
        break;
    }
    let (field, suffix) = match field {
        "audio.gain_db" => ("gain", " dB"),
        "audio.muted" => ("mute", ""),
        "audio.offset_ms" => ("sync offset", " ms"),
        _ => (field, ""),
    };
    if let Some(named) = describe_object_change(field, &label, &change.before, &change.after) {
        return named;
    }
    let what = format!("{label}{}", short(&field.replace('_', " ")));
    // VST3 state chunks are opaque base64; keep them out of summary lines.
    if field.starts_with("audio_filters[")
        && (field.ends_with(".state") || field.ends_with(".controller_state"))
    {
        return if change.after.is_null() {
            format!("Removed {what}")
        } else if change.before.is_null() {
            format!("Saved {what}")
        } else {
            format!("Changed {what}")
        };
    }
    match (scalar(&change.before), scalar(&change.after)) {
        (Some(a), Some(b)) => format!("{what} {a} → {b}{suffix}"),
        (_, Some(b)) => format!("{what}: {b}{suffix}"),
        _ if change.after.is_null() => format!("Removed {what}"),
        _ if change.before.is_null() => format!("Added {what}"),
        _ => format!("Changed {what}"),
    }
}

fn service_label(obj: &Value) -> Option<String> {
    let svc = obj.get("service")?.as_str()?;
    let pretty = match svc {
        "twitch" => "Twitch",
        "youtube" => "YouTube",
        "facebook" => "Facebook",
        "kick" => "Kick",
        "custom" => {
            if let Some(server) = obj
                .get("server")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Some(format!("custom ({})", short(server)));
            }
            "custom"
        }
        other => other,
    };
    Some(pretty.to_string())
}

fn describe_object_change(
    field: &str,
    label: &str,
    before: &Value,
    after: &Value,
) -> Option<String> {
    let (verb, obj) = if before.is_null() && after.is_object() {
        ("Added", after)
    } else if after.is_null() && before.is_object() {
        ("Removed", before)
    } else {
        return None;
    };
    if (field == "stream" || field.ends_with(".stream"))
        && let Some(svc) = service_label(obj)
    {
        let prefix = if field == "vertical.stream" {
            "vertical "
        } else {
            ""
        };
        return Some(format!("{verb} {label}{prefix}{svc} stream"));
    }
    if field.starts_with("stream.destinations[") || field.contains(".stream.destinations[") {
        let dest_id = field
            .rsplit_once('[')
            .and_then(|(_, r)| r.strip_suffix(']'));
        if let Some(svc) = service_label(obj) {
            return Some(match dest_id {
                Some(id) => format!("{verb} {label}{svc} stream destination {id}"),
                None => format!("{verb} {label}{svc} stream destination"),
            });
        }
    }
    if field == "vertical"
        && let (Some(w), Some(h)) = (
            obj.get("width").and_then(Value::as_u64),
            obj.get("height").and_then(Value::as_u64),
        )
    {
        return Some(format!("{verb} vertical canvas ({w}×{h})"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widened_numbers_show_as_written() {
        let version =
            |opacity: f32| json!({ "style": { "opacity": opacity }, "keep_free_gb": 0.1 });
        let diff = compare(version(0.6), version(0.7));
        assert_eq!(diff.changes[0].before, json!(0.6));
        assert_eq!(diff.changes[0].after, json!(0.7));
        assert!(diff.summary[0].ends_with("0.6 → 0.7"), "{diff:?}");
    }

    #[test]
    fn summary_names_stream_service_and_omits_engine_device_metadata() {
        let before = json!({
            "sources": [{"id": "cam", "kind": "camera", "device": "Cam 1"}],
            "scenes": []
        });
        let after = json!({
            "sources": [{
                "id": "cam",
                "kind": "camera",
                "device": "Cam 1",
                "device_name": "Desk Camera",
                "device_model": "USB-123"
            }],
            "scenes": [],
            "stream": { "service": "twitch" }
        });
        let diff = compare(before, after);
        assert!(
            diff.summary.iter().any(|s| s == "Added Twitch stream"),
            "summary: {:?}",
            diff.summary
        );
        assert!(
            diff.summary
                .iter()
                .all(|s| !s.contains("device name") && !s.contains("device model")),
            "engine device metadata leaked into summary: {:?}",
            diff.summary
        );
    }

    #[test]
    fn summary_omits_raw_vst3_state_base64() {
        let before = json!({
            "sources": [{
                "id": "music",
                "kind": "tone",
                "audio_filters": [{"id": "g", "kind": "vst3"}]
            }],
            "scenes": []
        });
        let saved = json!({
            "sources": [{
                "id": "music",
                "kind": "tone",
                "audio_filters": [{
                    "id": "g",
                    "kind": "vst3",
                    "state": "AACAPgAAAAAAAAAA",
                    "controller_state": "AEgAZQBsAGwAbw=="
                }]
            }],
            "scenes": []
        });
        let changed = json!({
            "sources": [{
                "id": "music",
                "kind": "tone",
                "audio_filters": [{
                    "id": "g",
                    "kind": "vst3",
                    "state": "AACAPwAAAAAAAAAA",
                    "controller_state": "AEgAZQBsAGwAbw=="
                }]
            }],
            "scenes": []
        });
        let d1 = compare(before.clone(), saved.clone());
        assert!(
            d1.summary
                .iter()
                .all(|s| !s.contains("AACAPg") && !s.contains("AEgAZQ")),
            "{:?}",
            d1.summary
        );
        assert!(
            d1.summary.iter().any(|s| s.starts_with("Saved ")),
            "{:?}",
            d1.summary
        );
        let d2 = compare(saved.clone(), changed);
        assert!(
            d2.summary
                .iter()
                .all(|s| !s.contains("AACAPw") && s.starts_with("Changed ")),
            "{:?}",
            d2.summary
        );
        let d3 = compare(saved, before);
        assert!(
            d3.summary.iter().all(|s| s.starts_with("Removed ")),
            "{:?}",
            d3.summary
        );
    }
}
