//! Device selectors come from this window's engine, including its OS and
//! camera formats. The values sent to the engine are persistent selectors.
use std::collections::{BTreeSet, HashSet};

use isocast_protocol::api::{Method, SOURCE_OFF_HIDDEN, ScreenPickParams, SourceRun, SourceStatus};
use isocast_protocol::devices::{Camera, Devices, Microphone};
use isocast_protocol::hello::EngineOs;
use rune::{Color, El, row};
use serde_json::{Value, json};

use super::{Options, choice, fields::write, hidden, line};
use crate::{App, engine, kit};

pub(super) fn uses_devices(kind: &str) -> bool {
    matches!(
        kind,
        "camera"
            | "microphone"
            | "display"
            | "window"
            | "application"
            | "application_audio"
            | "system_audio"
    )
}

fn matches_device(name: &str, id: &str, query: &str) -> bool {
    id == query || name.eq_ignore_ascii_case(query)
}

fn camera<'a>(d: &'a Devices, v: &Value) -> Option<&'a Camera> {
    let q = v["device"].as_str().filter(|q| !q.is_empty())?;
    d.cameras
        .iter()
        .find(|c| matches_device(&c.name, &c.id, q))
        .or_else(|| {
            d.cameras
                .iter()
                .filter(|c| c.name.to_lowercase().contains(&q.to_lowercase()))
                .min_by_key(|c| c.name.len())
        })
}

fn mic<'a>(d: &'a Devices, v: &Value) -> Option<&'a Microphone> {
    let q = v["device"].as_str().unwrap_or("default");
    if q == "default" {
        return d.microphones.iter().find(|m| m.default);
    }
    d.microphones
        .iter()
        .find(|m| matches_device(&m.name, &m.id, q))
        .or_else(|| {
            d.microphones
                .iter()
                .filter(|m| m.name.to_lowercase().contains(&q.to_lowercase()))
                .min_by_key(|m| m.name.len())
        })
}

fn linux() -> bool {
    engine::os() == EngineOs::Linux
}

/// If a device isn't enumerated or has no format table, retain the schema's
/// editable fields. A saved selector should still be fixable while offline.
pub(super) fn handled(s: &App, key: &str) -> bool {
    if key == hidden::FIELD
        || (s.properties.kind() == "camera" && matches!(key, "enabled" | "shutdown_when_hidden"))
    {
        return true;
    }
    let Some(d) = s.session.devices.as_ref() else {
        return false;
    };
    let src = &s.properties.source;
    match (s.properties.kind(), key) {
        ("camera" | "microphone", "device_name" | "device_model") => true,
        ("camera", "device") => !d.cameras.is_empty(),
        ("camera", "width" | "height" | "fps") => {
            camera(d, src).is_some_and(|c| !c.formats.is_empty())
        }
        ("microphone", "device") => !d.microphones.is_empty(),
        ("microphone", "channels") => mic(d, src).is_some_and(|m| m.channels > 0),
        ("display" | "application", "display") => !d.displays.is_empty(),
        ("window" | "application", "app") => !linux() && !d.windows.is_empty(),
        ("application_audio", "app") => !d.audio_apps.is_empty() || !d.windows.is_empty(),
        ("window", "title") => linux(),
        ("system_audio", "exclude") => true,
        _ => false,
    }
}

pub(super) fn append(s: &App, mut body: El) -> El {
    let p = &s.properties;
    let kind = p.kind();
    if !uses_devices(kind) {
        return body;
    }
    if linux() && matches!(kind, "display" | "window") {
        let name = if kind == "window" {
            "Choose window…"
        } else {
            "Choose screen…"
        };
        let pick = if !engine::is_local() {
            kit::muted("Choose on the engine’s desktop.")
        } else if p.picking {
            kit::muted("Waiting for the sharing dialog…")
        } else if !s.headless {
            kit::button("properties/share", name, screen_pick)
        } else {
            kit::muted("Choose on the desktop.")
        };
        body = body.child(line("Sharing", pick));
    }
    let Some(d) = s.session.devices.as_ref() else {
        return body.child(kit::muted("Looking for devices…"));
    };
    let src = &p.source;
    if kind == "camera" && handled(s, "device") {
        let cam = camera(d, src);
        let options = d
            .cameras
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let mut name = c.name.clone();
                if d.cameras
                    .iter()
                    .any(|other| other.id != c.id && other.name == name)
                {
                    name.push_str(&format!(" · {}", i + 1));
                }
                if c.suspended {
                    name.push_str(" · unavailable");
                }
                (json!(c.id), name)
            })
            .collect();
        let selected = cam.map_or_else(|| src["device"].clone(), |c| json!(c.id));
        body = body.child(line(
            "Device",
            choice(s, "device", "Camera", &selected, options, |s, value| {
                write(&mut s.properties, "device", value);
                let found = s
                    .session
                    .devices
                    .as_ref()
                    .and_then(|d| camera(d, &s.properties.source))
                    .map(|c| (c.name.clone(), c.model.clone()));
                let (name, model) = match found {
                    Some((n, m)) => (
                        (!n.is_empty()).then_some(json!(n)).unwrap_or(Value::Null),
                        (!m.is_empty()).then_some(json!(m)).unwrap_or(Value::Null),
                    ),
                    None => (Value::Null, Value::Null),
                };
                write(&mut s.properties, "device_name", name);
                write(&mut s.properties, "device_model", model);
                reconcile_camera(s);
            }),
        ));
        if let Some(cam) = cam.filter(|c| !c.formats.is_empty()) {
            body = camera_format(s, body, cam);
        }
    }
    if kind == "camera" {
        let (note, warn) = receiving(s.session.running.get(&s.arg));
        let mut status = kit::muted(note).key("properties/camera/receiving").wrap();
        if warn {
            status = status.color(Color::srgb(0xff8f3f));
        }
        body = body.child(line("", status));
    }
    if kind == "microphone" && handled(s, "device") {
        body = microphone(s, body, d);
    }
    if handled(s, "display") {
        let mut options = vec![(json!("main"), "Main display".to_owned())];
        options.extend(d.displays.iter().filter(|d| d.id != "main").map(|d| {
            (
                json!(d.id),
                format!("{} · {}×{}", d.name, d.width, d.height),
            )
        }));
        let selected = src.get("display").cloned().unwrap_or(json!("main"));
        body = body.child(line(
            "Display",
            choice(s, "display", "Display", &selected, options, |s, v| {
                write(&mut s.properties, "display", v)
            }),
        ));
    }
    if handled(s, "app") {
        let options = apps(d, kind == "application_audio");
        body = body.child(line(
            "Application",
            choice(s, "app", "Application", &src["app"], options, |s, v| {
                if s.properties.kind() == "window" && s.properties.source["app"] != v {
                    write(&mut s.properties, "title", Value::Null);
                }
                write(&mut s.properties, "app", v);
            }),
        ));
    }
    if kind == "window" && !linux() {
        let app = src["app"].as_str().unwrap_or_default();
        let mut options = vec![(Value::Null, "Any window".into())];
        let mut seen = HashSet::new();
        for w in &d.windows {
            if !matches_device(&w.app, &w.bundle_id, app) {
                continue;
            }
            if let Some(title) = w
                .title
                .as_deref()
                .filter(|t| !t.is_empty() && seen.insert(*t))
            {
                options.push((json!(title), format!("{title} · {}×{}", w.width, w.height)));
            }
        }
        if options.len() > 1 {
            body = body.child(line(
                "Window",
                choice(s, "window", "Window", &src["title"], options, |s, v| {
                    write(&mut s.properties, "title", v)
                }),
            ));
        }
    }
    if kind == "system_audio" {
        body = exclude(s, body, d);
    }
    if kind == "display" {
        body = hidden::control(s, body, d);
    }
    body
}

fn screen_pick(s: &mut App) {
    let generation = s.properties.generation;
    s.properties.picking = true;
    s.call(
        Method::ScreenPick(ScreenPickParams {
            source: s.arg.clone(),
        }),
        move |s, result| {
            if s.dialog == "properties" && s.properties.generation == generation {
                s.properties.picking = false;
                match result {
                    Ok(v)
                        if v["after_recording"]
                            .as_array()
                            .is_some_and(|a| !a.is_empty()) =>
                    {
                        s.toast("The source will switch when recording stops.")
                    }
                    Ok(_) => s.refresh_status(),
                    Err(e) => s.error(e.to_string()),
                }
            }
        },
    );
}

fn size(v: &Value) -> Option<(u32, u32)> {
    Some((v["width"].as_u64()? as u32, v["height"].as_u64()? as u32))
}

fn rates(cam: &Camera, size: Option<(u32, u32)>) -> BTreeSet<u32> {
    let mut rates = BTreeSet::new();
    for format in cam
        .formats
        .iter()
        .filter(|f| size.is_none_or(|n| n == (f.width, f.height)))
    {
        rates.extend(format.frame_rates.iter().map(|fps| fps.round() as u32));
        for range in &format.frame_rate_ranges {
            rates.insert(range.max.round() as u32);
            for fps in [24, 25, 30, 50, 60] {
                if (range.min - 0.5..=range.max + 0.5).contains(&f64::from(fps)) {
                    rates.insert(fps);
                }
            }
        }
    }
    rates.remove(&0);
    rates
}

fn reconcile_camera(s: &mut App) {
    let p = &mut s.properties;
    let Some(cam) = s
        .session
        .devices
        .as_ref()
        .and_then(|d| camera(d, &p.source))
    else {
        return;
    };
    if size(&p.source).is_some_and(|wh| !cam.formats.iter().any(|f| wh == (f.width, f.height))) {
        write(p, "width", Value::Null);
    }
    if let Some(rate) = p.source["fps"].as_u64()
        && !rates(cam, size(&p.source)).contains(&(rate as u32))
    {
        write(p, "fps", Value::Null);
    }
}

fn camera_format(s: &App, mut body: El, cam: &Camera) -> El {
    let src = &s.properties.source;
    let size = size(src);
    let mut seen = HashSet::new();
    let mut sizes = vec![(Value::Null, "Auto".into())];
    for f in &cam.formats {
        if seen.insert((f.width, f.height)) {
            sizes.push((
                json!([f.width, f.height]),
                format!("{}×{}", f.width, f.height),
            ));
        }
    }
    let mut fps = vec![(Value::Null, "Auto".into())];
    fps.extend(
        rates(cam, size)
            .into_iter()
            .rev()
            .map(|n| (json!(n), format!("{n} fps"))),
    );
    body = body.child(line(
        "Resolution",
        choice(
            s,
            "resolution",
            "Resolution",
            &json!(size),
            sizes,
            |s, v| {
                write(&mut s.properties, "width", v[0].clone());
                write(&mut s.properties, "height", v[1].clone());
                reconcile_camera(s);
            },
        ),
    ));
    body.child(line(
        "Frame rate",
        choice(s, "fps", "Frame rate", &src["fps"], fps, |s, v| {
            write(&mut s.properties, "fps", v)
        }),
    ))
}

/// Manual and automatic power toggles for a camera source, rendered whether
/// or not device discovery has finished or found a connected camera.
pub(super) fn camera_power(s: &App, body: El) -> El {
    let src = &s.properties.source;
    let enabled = src["enabled"].as_bool().unwrap_or(true);
    let auto_off = src["shutdown_when_hidden"].as_bool().unwrap_or(false);
    let scope = s.properties.scope();
    body.child(line(
        "",
        kit::toggle(format!("{scope}enabled"), "Camera on", enabled, move |s| {
            write(
                &mut s.properties,
                "enabled",
                if enabled { json!(false) } else { Value::Null },
            );
        }),
    ))
    .child(line(
        "",
        kit::toggle(
            format!("{scope}shutdown_when_hidden"),
            "Turn off when not shown",
            auto_off,
            move |s| {
                write(
                    &mut s.properties,
                    "shutdown_when_hidden",
                    if auto_off { Value::Null } else { json!(true) },
                );
            },
        ),
    ))
}

/// What the engine is actually receiving from a camera source, matching the
/// web properties view.
fn receiving(status: Option<&SourceStatus>) -> (String, bool) {
    let Some(status) = status else {
        return ("Not running: no scene or output uses it now.".into(), false);
    };
    match status.state {
        SourceRun::Opening => return ("Opening…".into(), false),
        SourceRun::Failed => return ("Not running.".into(), false),
        SourceRun::Off => {
            let text = if status.detail.as_deref() == Some(SOURCE_OFF_HIDDEN) {
                "Off while not shown."
            } else {
                "Turned off."
            };
            return (text.into(), false);
        }
        _ => {}
    }
    let (Some(w), Some(h)) = (status.width, status.height) else {
        return ("Running.".into(), false);
    };
    let size = format!("{w}×{h}");
    let opened = status.fps.unwrap_or(0);
    match status.received_fps {
        None => (format!("Opened at {size}, {opened} fps."), false),
        Some(0.0) => (
            format!("Opened at {size}, {opened} fps, but no frames are arriving."),
            true,
        ),
        Some(got) => {
            let rate = if (got - got.round()).abs() < 0.05 {
                format!("{}", got.round() as i64)
            } else {
                format!("{got:.1}")
            };
            let mut text = format!("Receiving {size} at {rate} fps");
            let warn = opened > 0 && got < f64::from(opened) - 1.5;
            if warn {
                text.push_str(&format!(" (set to {opened}; the camera sends fewer)"));
            }
            (text, warn)
        }
    }
}

fn microphone(s: &App, body: El, d: &Devices) -> El {
    let src = &s.properties.source;
    let mic_now = mic(d, src);
    let mut options = vec![(json!("default"), "System default".into())];
    for (i, m) in d.microphones.iter().enumerate() {
        let label = if d
            .microphones
            .iter()
            .any(|other| other.name == m.name && other.id != m.id)
        {
            format!("{} · {}", m.name, i + 1)
        } else {
            m.name.clone()
        };
        options.push((json!(m.id), label));
    }
    let current = if src["device"].is_null() || src["device"] == "default" {
        json!("default")
    } else {
        mic_now.map_or_else(|| src["device"].clone(), |m| json!(m.id))
    };
    let body = body.child(line(
        "Device",
        choice(s, "device", "Microphone", &current, options, |s, v| {
            let is_default = v.as_str() == Some("default");
            let p = &mut s.properties;
            write(p, "device", v);
            let matched = if is_default {
                None
            } else {
                s.session.devices.as_ref().and_then(|d| mic(d, &p.source))
            };
            let (name, model) = match matched {
                Some(m) => (
                    (!m.name.is_empty())
                        .then_some(json!(m.name))
                        .unwrap_or(Value::Null),
                    (!m.model.is_empty())
                        .then_some(json!(m.model))
                        .unwrap_or(Value::Null),
                ),
                None => (Value::Null, Value::Null),
            };
            write(p, "device_name", name);
            write(p, "device_model", model);
            if let Some(m) = s.session.devices.as_ref().and_then(|d| mic(d, &p.source))
                && let Some(channels) = p.source["channels"].as_array()
                && channels
                    .iter()
                    .any(|n| n.as_u64().is_some_and(|n| n > u64::from(m.channels)))
            {
                write(p, "channels", Value::Null);
            }
        }),
    ));
    let Some(m) = mic_now.filter(|m| m.channels > 0) else {
        return body;
    };
    let mut channels = vec![(Value::Null, "Default".into())];
    for n in 1..=m.channels {
        let name = m
            .channel_names
            .get((n - 1) as usize)
            .filter(|name| !name.is_empty())
            .map_or_else(|| format!("Input {n}"), Clone::clone);
        channels.push((json!([n]), format!("{name} · mono")));
    }
    for n in (1..m.channels).step_by(2) {
        channels.push((
            json!([n, n + 1]),
            format!("Inputs {n} + {} · stereo", n + 1),
        ));
    }
    body.child(line(
        "Channels",
        choice(
            s,
            "channels",
            "Input channels",
            &src["channels"],
            channels,
            |s, v| write(&mut s.properties, "channels", v),
        ),
    ))
}

fn apps(d: &Devices, audio: bool) -> Options {
    let mut options = Vec::new();
    let mut seen = HashSet::new();
    if audio {
        for a in &d.audio_apps {
            let id = if !a.id.is_empty() {
                &a.id
            } else {
                a.bundle_id.as_ref().unwrap_or(&a.name)
            };
            if seen.insert(id) {
                let mut label = a.name.clone();
                if a.playing {
                    label.push_str(" · playing");
                }
                options.push((json!(id), label));
            }
        }
    }
    for w in &d.windows {
        let id = if w.bundle_id.is_empty() {
            &w.app
        } else {
            &w.bundle_id
        };
        if !id.is_empty() && seen.insert(id) {
            options.push((json!(id), w.app.clone()));
        }
    }
    options
}

fn exclude(s: &App, mut body: El, d: &Devices) -> El {
    let current = s.properties.source["exclude"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut options = apps(d, true);
    for (i, v) in current.iter().enumerate() {
        let name = options
            .iter()
            .find(|(id, _)| id == v)
            .map_or_else(|| super::fields::text(v), |(_, n)| n.clone());
        body = body.child(line(
            if i == 0 { "Excluded apps" } else { "" },
            row()
                .center_y()
                .child(kit::label(name).grow(1.).truncate().shrink())
                .child(kit::icon(
                    format!("properties/exclude/{i}"),
                    "minus",
                    "Include app",
                    move |s| {
                        if let Some(apps) = s.properties.source["exclude"]
                            .as_array_mut()
                            .filter(|a| i < a.len())
                        {
                            apps.remove(i);
                        }
                    },
                )),
        ));
    }
    options.retain(|(id, _)| !current.contains(id));
    if options.is_empty() {
        return body.child(line("Exclude", kit::muted("No other apps found.")));
    }
    body.child(line(
        "Exclude",
        choice(
            s,
            "exclude",
            "Exclude application",
            &json!("Choose an app…"),
            options,
            |s, v| {
                let mut list = s.properties.source["exclude"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                list.push(v);
                write(&mut s.properties, "exclude", Value::Array(list));
            },
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(state: SourceRun, fps: Option<u32>, received_fps: Option<f64>) -> SourceStatus {
        serde_json::from_value(json!({
            "source": "camera",
            "state": state,
            "width": 1920,
            "height": 1080,
            "fps": fps,
            "received_fps": received_fps,
        }))
        .unwrap()
    }

    #[test]
    fn receiving_flags_cameras_sending_fewer_frames_than_configured() {
        assert!(!receiving(None).1);
        assert!(!receiving(Some(&status(SourceRun::Opening, Some(60), None))).1);
        assert!(!receiving(Some(&status(SourceRun::Failed, Some(60), Some(0.0)))).1);
        assert_eq!(
            receiving(Some(&status(SourceRun::Running, Some(60), None))),
            ("Opened at 1920×1080, 60 fps.".into(), false)
        );
        assert_eq!(
            receiving(Some(&status(SourceRun::Running, Some(60), Some(0.0)))),
            (
                "Opened at 1920×1080, 60 fps, but no frames are arriving.".into(),
                true
            )
        );
        assert_eq!(
            receiving(Some(&status(SourceRun::Running, Some(60), Some(59.96)))),
            ("Receiving 1920×1080 at 60 fps".into(), false)
        );
        assert_eq!(
            receiving(Some(&status(SourceRun::Running, Some(60), Some(59.4)))),
            ("Receiving 1920×1080 at 59.4 fps".into(), false)
        );
        assert_eq!(
            receiving(Some(&status(SourceRun::Running, Some(60), Some(25.0)))),
            (
                "Receiving 1920×1080 at 25 fps (set to 60; the camera sends fewer)".into(),
                true
            )
        );
        let mut off = status(SourceRun::Off, None, None);
        off.detail = Some(isocast_protocol::api::SOURCE_OFF_MANUAL.into());
        assert_eq!(receiving(Some(&off)), ("Turned off.".into(), false));
        off.detail = Some(SOURCE_OFF_HIDDEN.into());
        assert_eq!(
            receiving(Some(&off)),
            ("Off while not shown.".into(), false)
        );
    }

    #[test]
    fn camera_power_state_shows_in_sources_and_properties() {
        let mut desk = crate::desk::Desk::new();
        desk.setup["sources"][0] = json!({
            "id": "camera",
            "name": "Camera",
            "kind": "camera",
            "device": "Webcam",
        });
        desk.changed("a camera");
        desk.wait(4.);
        let set_run = |desk: &mut crate::desk::Desk, state: SourceRun, detail: Option<&str>| {
            desk.rt.update(|s, _| {
                let mut st = status(state, Some(30), Some(30.0));
                st.detail = detail.map(str::to_owned);
                s.session.running.insert("camera".into(), st);
            });
            desk.settle();
        };

        // Visible + running keeps the plain label; hidden + running shows On.
        set_run(&mut desk, SourceRun::Running, None);
        desk.hides("Camera · On");
        desk.hides("Camera · Off");
        desk.setup["scenes"][0]["items"][1]["visible"] = json!(false);
        desk.changed("hide camera");
        set_run(&mut desk, SourceRun::Running, None);
        desk.shows("Camera · On");

        // Off shows Off (and skips the live preview feed in Properties).
        desk.setup["sources"][0]["enabled"] = json!(false);
        desk.setup["scenes"][0]["items"][1]["visible"] = json!(true);
        desk.changed("turn camera off");
        set_run(
            &mut desk,
            SourceRun::Off,
            Some(isocast_protocol::api::SOURCE_OFF_MANUAL),
        );
        desk.shows("Camera · Off");

        desk.rt.update(|s, _| crate::properties::open(s, "camera"));
        desk.settle();
        assert!(crate::properties::target(&desk.rt.state).is_none());
        desk.shows("Camera is off");
        desk.shows("Camera on");
        desk.shows("Turn off when not shown");

        // Defaults must not turn a disabled camera back on.
        desk.rt.update(|s, _| s.properties.defaults());
        desk.settle();
        assert_eq!(desk.rt.state.properties.source["enabled"], json!(false));

        // Toggling Camera on clears `enabled` (back to default true).
        let enabled_key = format!("{}enabled", desk.rt.state.properties.scope());
        desk.click(&enabled_key);
        assert!(desk.rt.state.properties.source.get("enabled").is_none());

        // The Sources actions menu toggles the camera directly.
        desk.rt.update(|s, _| {
            s.close_dialog();
            s.select("camera-inset");
        });
        desk.settle();
        desk.calls.clear();
        desk.click("sources:more");
        desk.shows("Turn camera on");
        desk.click("sources:action:camera-power");
        let (_, params) = desk.asks("apply");
        assert_eq!(
            params["patch"],
            json!({ "sources": [{ "id": "camera", "enabled": true }] })
        );
    }
}
