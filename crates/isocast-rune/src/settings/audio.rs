//! Which devices are heard, and when to warn about sound.
use isocast_protocol::SourceKind;
use isocast_protocol::mic_watch::{
    AudioAlertsSettings, DEFAULT_DEAD_MIC_SECONDS, DEFAULT_SILENT_PROGRAM_SECONDS,
    MAX_ALERT_SECONDS,
};
use rune::{El, col, row};

use super::rows::{Field, choice, number, setting, toggle, units};
use super::{App, Draft, Group, at, band, change, edit, kit, model};

pub(super) fn groups(s: &App, d: &Draft) -> Vec<Group> {
    let devices = s.session.devices.as_ref();
    let mut rows = vec![];
    for source in &d.setup.sources {
        if let SourceKind::Microphone(mic) = &source.kind {
            let name = model::source_name(source);
            let picker = device(
                d,
                Some(&source.id),
                name,
                &mic.device,
                devices
                    .into_iter()
                    .flat_map(|v| &v.microphones)
                    .map(|m| (m.id.as_str(), m.name.as_str(), m.default)),
            );
            rows.push(at("audio/microphones", picker).named(name));
        }
    }
    if rows.is_empty() {
        let none = band().child(kit::muted(
            "Add an Audio Input Capture in Sources to choose a microphone.",
        ));
        rows.push(at("audio/microphones", none));
    }
    let monitoring = device(
        d,
        None,
        "Monitoring device",
        &d.setup.audio.monitoring_device,
        devices
            .into_iter()
            .flat_map(|v| &v.audio_outputs)
            .map(|m| (m.id.as_str(), m.name.as_str(), m.default)),
    );
    rows.push(at("audio/monitoring", monitoring));
    let refresh =
        kit::quiet("settings/refresh", "Refresh", |s| s.load_devices()).label("Refresh devices");
    vec![Group::new("Devices", rows).action(refresh), warnings(d)]
}

fn warnings(d: &Draft) -> Group {
    let alerts = d.setup.audio.alerts;
    let after = |id, name: &str, seconds: u32, set: fn(&mut AudioAlertsSettings, u32)| {
        let key = format!("{id}-after");
        let field = Field(id, &key, name);
        let seconds = number(d, field, seconds, 1..=MAX_ALERT_SECONDS, move |d, n| {
            set(&mut d.setup.audio.alerts, n)
        });
        row()
            .center_y()
            .gap(6.0)
            .child(kit::muted("after"))
            .child(units(seconds.w(64.0), "s"))
    };
    let talking = toggle(
        "alerts/talking",
        "I talk into a muted mic",
        alerts.talking_while_muted,
        |d, on| d.setup.audio.alerts.talking_while_muted = on,
    );
    let mut dead = toggle(
        "alerts/dead",
        "A mic has no sound at all",
        alerts.dead_mic_seconds > 0,
        |d, on| {
            d.setup.audio.alerts.dead_mic_seconds = if on { DEFAULT_DEAD_MIC_SECONDS } else { 0 }
        },
    );
    if alerts.dead_mic_seconds > 0 {
        dead = dead.justify_between().child(after(
            "alerts/dead",
            "Seconds without sound from a mic",
            alerts.dead_mic_seconds,
            |alerts, n| alerts.dead_mic_seconds = n,
        ));
    }
    let mut silent = toggle(
        "alerts/silent",
        "Viewers hear nothing",
        alerts.silent_program_seconds > 0,
        |d, on| {
            d.setup.audio.alerts.silent_program_seconds = if on {
                DEFAULT_SILENT_PROGRAM_SECONDS
            } else {
                0
            }
        },
    );
    if alerts.silent_program_seconds > 0 {
        silent = silent.justify_between().child(after(
            "alerts/silent",
            "Seconds of silence",
            alerts.silent_program_seconds,
            |alerts, n| alerts.silent_program_seconds = n,
        ));
    }
    Group::new(
        "Warn Me When",
        [
            at("alerts/talking", talking),
            at("alerts/dead", dead),
            at("alerts/silent", silent),
        ],
    )
    .hint("Only while you stream or record.")
}
fn device<'a>(
    d: &Draft,
    source: Option<&str>,
    label: &str,
    current: &str,
    devices: impl Iterator<Item = (&'a str, &'a str, bool)>,
) -> El {
    let key = source.map_or_else(|| "monitor".into(), |id| format!("mic/{id}"));
    let open = d.device_picker.as_deref() == Some(key.as_str());
    let mut options = vec![("default", "System default".to_owned())];
    for (id, name, default) in devices {
        if default {
            options[0].1 = format!("System default · {name}");
        }
        options.push((id, name.to_string()));
    }
    let selected = options
        .iter()
        .find(|(id, name)| *id == current || name == current);
    let text = selected.map_or_else(
        || format!("{current} · unavailable"),
        |(_, name)| name.clone(),
    );
    let id = key.clone();
    let row = setting(
        label,
        choice(
            format!("settings/{key}"),
            format!("{text}  ▾"),
            open,
            move |s| {
                edit(s, |d| {
                    d.device_picker = (!open).then(|| id.clone());
                })
            },
        )
        .grow(1.0)
        .shrink()
        .justify_between()
        .label(format!("{label}: {text}")),
    );
    let mut picker = col().gap(1.0).child(row);
    if open {
        for (id, name) in options {
            let active = id == current || name == current;
            let key = format!("settings/{key}/{id}");
            let source = source.map(str::to_owned);
            let id = id.to_owned();
            picker = picker.child(
                choice(key, name, active, move |s| {
                    change(s, |d| {
                        if let Some(source) = &source {
                            if let Some(mic) = d.setup.sources.iter_mut().find(|m| &m.id == source)
                                && let SourceKind::Microphone(mic) = &mut mic.kind
                            {
                                mic.device = id.clone();
                            }
                        } else {
                            d.setup.audio.monitoring_device = id.clone();
                        }
                        d.device_picker = None;
                    })
                })
                .h(28.0)
                .ml(154.0),
            );
        }
    }
    picker
}
