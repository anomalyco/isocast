//! OBS keeps global shortcuts in basic.ini and object shortcuts in the
//! collection. Resolve them together before writing a single Isocast profile.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Value, json};

use super::{Findings, Importer, Obs, Profile, Target, flag, text};
use crate::hotkeys::{self, Binding, Bindings, Chord, Config};

fn chord(binding: &Value) -> Result<String, String> {
    let fields = binding.as_object().ok_or("expected a key and modifiers")?;
    let mut keys = String::new();
    for (name, value) in fields {
        let modifier = match name.as_str() {
            "key" => continue,
            "control" => "ctrl+",
            "command" => "cmd+",
            "shift" => "shift+",
            "alt" => "alt+",
            _ => return Err(format!("unknown binding field {name:?}")),
        };
        if value
            .as_bool()
            .ok_or_else(|| format!("{name} must be a boolean"))?
        {
            keys.push_str(modifier);
        }
    }
    let key = text(binding, "key")
        .and_then(|key| key.strip_prefix("OBS_KEY_"))
        .filter(|key| !key.is_empty() && !key.contains('+'))
        .ok_or("expected one OBS_KEY_ key")?;
    if let Some(digit) = key.strip_prefix("NUM")
        && digit.len() == 1
        && digit.as_bytes()[0].is_ascii_digit()
    {
        keys.push_str("numpad_");
        keys.push_str(digit);
    } else {
        keys.push_str(match key {
            "BRACKETLEFT" => "left_bracket",
            "BRACKETRIGHT" => "right_bracket",
            "APOSTROPHE" => "quote",
            "QUOTELEFT" => "grave",
            "NUMASTERISK" => "numpad_multiply",
            "NUMPLUS" => "numpad_plus",
            "NUMMINUS" => "numpad_minus",
            "NUMPERIOD" => "numpad_decimal",
            "NUMSLASH" => "numpad_divide",
            "NUMEQUAL" => "numpad_equal",
            "NUMENTER" | "ENTER" => "numpad_enter",
            "VOLUMEUP" => "media_volume_up",
            "VOLUMEDOWN" => "media_volume_down",
            "VOLUMEMUTE" => "media_mute",
            "MEDIATOGGLEPLAYPAUSE" => "media_play_pause",
            "MEDIAPREVIOUS" => "media_previous",
            "MEDIANEXT" => "media_next",
            _ => key,
        });
    }
    Chord::parse(&keys)
        .map(|chord| chord.canonical())
        .map_err(|reason| {
            format!(
                "{}: {}",
                hotkeys::bounded(&keys, 64),
                hotkeys::bounded(&reason, 180)
            )
        })
}

type Action = Result<(&'static str, Value), &'static str>;

// Only these actions, with arguments we construct. Never deserialize an
// Isocast action, command or destination path from the OBS input.
fn global(name: &str) -> Action {
    let action = match name {
        "OBSBasic.StartRecording" => "recording.start",
        "OBSBasic.StopRecording" => "recording.stop",
        "OBSBasic.PauseRecording" => "recording.pause",
        "OBSBasic.UnpauseRecording" => "recording.resume",
        "OBSBasic.SplitFile" => "recording.split",
        "OBSBasic.AddChapterMarker" => return Ok(("recording.marker", json!({"label":"Chapter"}))),
        "OBSBasic.StartStreaming" => "streaming.start",
        "OBSBasic.StopStreaming" => "streaming.stop",
        "OBSBasic.StartReplayBuffer" => "replay.start",
        "OBSBasic.StopReplayBuffer" => "replay.stop",
        "ReplayBuffer.Save" => "replay.save",
        "OBSBasic.ToggleStudioMode" => "studio.toggle",
        "OBSBasic.Transition" => "transition.take",
        _ => return Err("no equivalent global hotkey in Isocast"),
    };
    Ok((action, json!({})))
}

fn local(importer: &Importer<'_, '_>, obs: Obs<'_>, target: &Target, name: &str) -> Action {
    match name {
        "OBSBasic.SelectScene" => match target {
            Target::Scene(id) => Ok(("scene.switch", json!({"scene":id}))),
            _ => Err("not an imported scene"),
        },
        "libobs.mute" | "libobs.unmute" | "libobs.push-to-talk" | "libobs.push-to-mute" => {
            let Target::Source {
                id, audio: true, ..
            } = target
            else {
                return Err("not an imported audio source");
            };
            let mode = name.trim_start_matches("libobs.");
            if mode.starts_with("push-") {
                if obs.json.get(mode).is_some() && flag(obs.json, mode) != Some(true) {
                    return Err("not enabled in OBS");
                }
                if let Some(delay) = obs.json.get(format!("{mode}-delay"))
                    && delay.as_f64() != Some(0.0)
                {
                    return Err(
                        "Isocast push keys release immediately; OBS release delay not supported",
                    );
                }
            }
            let action = match mode {
                "mute" => "audio.mute",
                "unmute" => "audio.unmute",
                "push-to-talk" => "audio.push_to_talk",
                _ => "audio.push_to_mute",
            };
            Ok((action, json!({"source":id})))
        }
        _ => {
            let (action, source) = if let Some(name) = name.strip_prefix("libobs.show_scene_item.")
            {
                ("item.show", name)
            } else if let Some(name) = name.strip_prefix("libobs.hide_scene_item.") {
                ("item.hide", name)
            } else {
                return Err("no equivalent source hotkey in Isocast");
            };
            let Target::Scene(id) = target else {
                return Err("item visibility needs an imported scene");
            };
            let mut sources = importer
                .sources
                .iter()
                .filter(|s| s.name.as_deref() == Some(source));
            let Some(source_id) = sources.next().map(|s| &s.id) else {
                return Err("item has no imported source");
            };
            let mut matches = importer
                .scenes
                .iter()
                .filter(|scene| scene.id == *id)
                .flat_map(|scene| &scene.items)
                .filter(|item| item.source.as_ref() == Some(source_id));
            let item = matches
                .next()
                .and_then(|item| item.key())
                .ok_or("no matching video source directly in this scene")?;
            if source.is_empty() || sources.next().is_some() || matches.next().is_some() {
                return Err("ambiguous item name in this scene");
            }
            Ok((action, json!({"scene":id,"item":item})))
        }
    }
}

// OBS lets the two halves of a toggle share a key. Nothing else can
// share one, including a pair for two different sources or scene items.
fn toggle(a: &Binding, b: &Binding) -> Option<&'static str> {
    if a.args != b.args {
        return None;
    }
    let (a, b) = (a.action.as_str(), b.action.as_str());
    match (a.min(b), a.max(b)) {
        ("recording.start", "recording.stop") => Some("recording.toggle"),
        ("recording.pause", "recording.resume") => Some("recording.pause_toggle"),
        ("streaming.start", "streaming.stop") => Some("streaming.toggle"),
        ("replay.start", "replay.stop") => Some("replay.toggle"),
        ("audio.mute", "audio.unmute") => Some("audio.toggle"),
        ("item.hide", "item.show") => Some("item.toggle"),
        _ => None,
    }
}

#[derive(Default)]
struct Keys {
    groups: BTreeMap<String, Vec<(String, Binding)>>,
    // A key also used by an unsupported action is not free to reassign.
    blocked: HashSet<String>,
}

impl Keys {
    fn add(&mut self, label: String, raw: &Value, action: Action, findings: &mut Findings) {
        let Some(bindings) = raw.get("bindings").unwrap_or(raw).as_array() else {
            findings.unsupported(label, "hotkey", "expected a bindings array");
            return;
        };
        for binding in bindings {
            match (chord(binding), &action) {
                (Err(reason), _) => findings.unsupported(&label, "hotkey", reason),
                (Ok(keys), Err(reason)) => {
                    findings.unsupported(&label, "hotkey", format!("{keys}: {reason}"));
                    self.blocked.insert(keys);
                }
                (Ok(keys), Ok((action, args))) => {
                    let binding = Binding {
                        keys: keys.clone(),
                        action: (*action).into(),
                        args: args.clone(),
                    };
                    self.groups
                        .entry(keys)
                        .or_default()
                        .push((label.clone(), binding));
                }
            }
        }
    }

    fn read_profile(&mut self, obs: &Profile, findings: &mut Findings) {
        for (name, raw) in &obs.hotkeys {
            let label = format!("profile hotkey {name}");
            let Ok(json) = serde_json::from_str::<Value>(raw) else {
                findings.unsupported(label, "hotkey", "invalid binding JSON");
                continue;
            };
            if name == "ReplayBuffer"
                && let Some(actions) = json.as_object()
            {
                for (name, raw) in actions {
                    let action = if name == "ReplayBuffer.Save" {
                        global(name)
                    } else {
                        Err("unknown replay buffer action")
                    };
                    self.add(format!("{label}.{name}"), raw, action, findings);
                }
            } else {
                self.add(label, &json, global(name), findings);
            }
        }
    }

    fn resolve(&mut self, findings: &mut Findings) {
        self.groups.retain(|keys, group| {
            if let [(_, a), (_, b)] = group.as_mut_slice()
                && let Some(action) = toggle(a, b)
            {
                a.action = action.into();
                group.truncate(1);
            }
            if group.len() == 1 && !self.blocked.contains(keys) {
                return true;
            }
            self.blocked.insert(keys.clone());
            for (label, _) in group.iter() {
                findings.unsupported(
                    label,
                    "hotkey",
                    format!("{keys}: conflicting bindings; none imported"),
                );
            }
            false
        });
    }

    fn finish(mut self, findings: &mut Findings) -> Config {
        self.resolve(findings);
        let mut bindings = Bindings::new();
        for (keys, mut group) in self.groups {
            let id = format!("obs-{}", keys.replace(['+', '_'], "-"));
            bindings.insert(id, group.remove(0).1);
        }
        if bindings.is_empty() {
            // An explicit empty map clears the current profile on setup apply.
            return Config::default();
        }
        let issues = hotkeys::issues(&bindings);
        if !issues.is_empty() {
            findings.unsupported("OBS hotkeys", "hotkey", hotkeys::describe(&issues));
            return Config::default();
        }
        bindings.into()
    }
}

pub(super) fn profile(obs: &Profile, findings: &mut Findings) -> Config {
    let mut keys = Keys::default();
    keys.read_profile(obs, findings);
    keys.finish(findings)
}

pub(super) fn collection(importer: &mut Importer<'_, '_>, include: bool) -> Config {
    let mut keys = Keys::default();
    let mut findings = Findings::default();
    if include && let Some(profile) = importer.options.profile {
        keys.read_profile(profile, &mut importer.profile);
        // Keep profile-only problems with the profile, but remember the
        // occupied chords when resolving collection bindings below.
        keys.resolve(&mut importer.profile);
    }
    let objects = importer
        .objects
        .iter()
        .zip(&importer.targets)
        .map(|(obs, target)| (obs.json, Some((*obs, target))));
    for (json, owner) in std::iter::once((importer.collection, None)).chain(objects) {
        let Some(raw) = json.get("hotkeys") else {
            continue;
        };
        let label = owner.map_or_else(|| "collection".into(), |(obs, _)| obs.label());
        let Some(actions) = raw.as_object() else {
            findings.unsupported(label, "hotkey", "expected a hotkeys object");
            continue;
        };
        for (name, raw) in actions {
            if raw.as_array().is_some_and(Vec::is_empty) {
                continue;
            }
            let action = match owner {
                Some((obs, target)) => local(importer, obs, target, name),
                None => global(name),
            };
            keys.add(format!("{label} hotkey {name}"), raw, action, &mut findings);
        }
    }
    let config = if include {
        let config = keys.finish(&mut findings);
        if !config.is_absent() {
            importer.profile.notes.push("Applying this setup replaces the profile's hotkeys; omit hotkeys to keep existing bindings".into());
        }
        config
    } else {
        if !keys.groups.is_empty() {
            findings.unsupported(
                "collection hotkeys",
                "hotkey",
                "hotkeys belong to a profile; import the OBS profile with this collection",
            );
        }
        Config::default()
    };
    importer.unsupported.extend(findings.unsupported);
    config
}
