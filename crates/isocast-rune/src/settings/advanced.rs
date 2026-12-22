//! What hardly anyone changes.
use isocast_protocol::api::Method;
use isocast_protocol::hello::EngineOs;
use isocast_protocol::{CanvasId, PanLaw};
use rune::{El, row};

use super::rows::{Field, bands, button, choices, optional, setting, toggle, units};
use super::{App, Draft, Group, at, band, edit, engine, kit, model, stream};

pub(super) fn groups(s: &App, d: &Draft) -> Vec<Group> {
    let mut groups = vec![file_names(d)];
    groups.extend(reconnects(d));
    groups.push(quality(s, d));
    groups.push(balance(d));
    if engine::os() == EngineOs::Macos {
        groups.push(calibration(s));
    }
    if engine::is_local() {
        groups.push(developer(d));
    }
    groups
}

fn file_names(d: &Draft) -> Group {
    let recording = &d.setup.recording;
    let program = kit::field(
        "settings/file-name",
        &recording.program.filename,
        "File name",
        |s, text| edit(s, |d| d.setup.recording.program.filename = text),
    )
    .label("File name");
    let iso = kit::field(
        "settings/iso-file-name",
        &recording.iso.filename,
        "ISO file name",
        |s, text| edit(s, |d| d.setup.recording.iso.filename = text),
    )
    .label("ISO file name");
    Group::new(
        "Recording",
        [
            at("advanced/file-name", setting("File name", program)),
            at("advanced/iso-file-name", setting("ISO file name", iso)),
        ],
    )
    .hint("{date}, {time} and, for ISO files, {source} or {SOURCE} are filled in.")
}

/// Each canvas reconnects its own streams.
fn reconnects(d: &Draft) -> Vec<Group> {
    let canvases: Vec<_> = d
        .setup
        .canvas_ids()
        .into_iter()
        .filter(|&canvas| d.setup.stream_of(canvas).is_some())
        .collect();
    if canvases.is_empty() {
        let none = band().child(kit::muted("Set up a stream first."));
        return vec![Group::new("Stream", [at("reconnect", none)])];
    }
    canvases
        .iter()
        .map(|&canvas| {
            let title = if canvases.len() == 1 {
                "Stream".to_owned()
            } else {
                format!("Stream · {}", model::canvas_label(&d.setup, canvas))
            };
            reconnect(d, canvas, title)
        })
        .collect()
}

fn reconnect(d: &Draft, canvas: CanvasId, title: String) -> Group {
    let settings = d
        .setup
        .stream_of(canvas)
        .map(|stream| stream.reconnect.clone())
        .unwrap_or_default();
    let key = |name: &str| format!("{name}/{canvas}");
    let automatic = toggle(
        &key("reconnect"),
        "Reconnect automatically",
        settings.enabled,
        move |d, on| {
            if let Some(stream) = stream::of(&mut d.setup, canvas) {
                stream.reconnect.enabled = on;
            }
        },
    );
    let mut group = Group::new(title, [at("reconnect", automatic)]);
    if settings.enabled {
        let delay = key("retry-delay");
        let delay = optional(
            d,
            Field("reconnect/delay", &delay, "Retry delay"),
            settings.delay_seconds,
            1..=300,
            move |d, seconds| {
                if let Some(stream) = stream::of(&mut d.setup, canvas) {
                    stream.reconnect.delay_seconds = seconds;
                }
            },
        );
        let retries = key("retries");
        let retries = optional(
            d,
            Field("reconnect/retries", &retries, "Maximum retries"),
            settings.max_retries,
            0..=1000,
            move |d, retries| {
                if let Some(stream) = stream::of(&mut d.setup, canvas) {
                    stream.reconnect.max_retries = retries;
                }
            },
        );
        group.push(at(
            "reconnect/delay",
            setting("Retry delay", units(delay, "s")),
        ));
        group.push(at("reconnect/retries", setting("Maximum retries", retries)));
    }
    group
}

fn quality(s: &App, d: &Draft) -> Group {
    let g = &d.setup.governor;
    let mut rows = vec![toggle(
        "governor",
        "Adjust automatically under load",
        g.enabled,
        |d, on| d.setup.governor.enabled = on,
    )];
    let pin = |name: &str, path: String| {
        let key = format!("pin/{path}");
        toggle(&key, name, g.pinned(&path), move |d, on| {
            let pins = &mut d.setup.governor.pins;
            pins.retain(|p| p != &path);
            if on {
                pins.push(path.clone());
            }
        })
    };
    if g.enabled {
        rows.push(pin("Keep preview refresh rate", "preview.fps".into()));
        if !d.setup.extra_canvas_ids().is_empty() {
            rows.push(pin("Keep extra canvas frame rates", "vertical.fps".into()));
        }
        if d.setup.stream.is_some() {
            rows.push(pin(
                "Keep stream bitrate",
                "stream.video_bitrate_kbps".into(),
            ));
        }
        rows.push(toggle(
            "thin",
            "Allow ISO frame thinning",
            g.allow_iso_thinning,
            |d, on| d.setup.governor.allow_iso_thinning = on,
        ));
        if g.allow_iso_thinning {
            rows.push(pin("Keep all ISO frame rates", "recording.iso.fps".into()));
            if d.setup.recording.iso.enabled && !g.pinned("recording.iso.fps") {
                for id in &d.setup.recording.iso.sources {
                    if let Some(source) = d.setup.source(id) {
                        rows.push(pin(
                            &format!("Keep {} frame rate", model::source_name(source)),
                            format!("recording.iso.sources.{id}.fps"),
                        ));
                    }
                }
            }
        }
    }
    let mut group = Group::new("Automatic Quality", [at("quality", bands(rows))]);
    if g.enabled {
        group = group.hint(
            "Frame thinning skips frames in the ISO files. Skipped frames can’t be recovered.",
        );
        if let Some(now) = s
            .session
            .status
            .as_ref()
            .and_then(|x| x.governor.as_ref())
            .filter(|x| !x.reason.is_empty())
        {
            group = group.hint(format!("Now: {}", now.reason));
        }
    }
    group
}

fn balance(d: &Draft) -> Group {
    let law = d.setup.audio.pan_law;
    let laws = choices(
        "pan",
        Some(law),
        [
            (PanLaw::Sine, "Sine"),
            (PanLaw::Square, "Constant power"),
            (PanLaw::Linear, "Linear"),
        ],
        |d, value| d.setup.audio.pan_law = value,
    );
    Group::new(
        "Audio",
        [at("advanced/balance", setting("Balance law", laws))],
    )
    .hint(match law {
        PanLaw::Sine => "At half balance, the quieter side drops by 5.3 dB.",
        PanLaw::Square => "At half balance, the quieter side drops by 3 dB.",
        PanLaw::Linear => "At half balance, the quieter side drops by 6 dB.",
    })
}

fn calibration(s: &App) -> Group {
    let profile = s
        .session
        .status
        .as_ref()
        .and_then(|x| x.machine_profile.as_ref());
    let running = profile.is_some_and(|x| x.running);
    let result = kit::muted(profile.map_or("Not calibrated", |p| p.summary.as_str()))
        .wrap_anywhere()
        .shrink();
    let start = engine::is_local().then(|| -> El {
        let label = if running { "Cancel" } else { "Calibrate" };
        button("settings/calibrate", label, move |s| {
            s.send(if running {
                Method::MachineCancel
            } else {
                Method::MachineCalibrate
            });
        })
        .shrink_by(0.0)
    });
    let row = row()
        .min_w(0.0)
        .shrink()
        .center_y()
        .gap(10.0)
        .child(result)
        .children(start);
    Group::new(
        "Machine Profile",
        [at("advanced/calibration", setting("Calibration", row))],
    )
}

fn developer(d: &Draft) -> Group {
    let dev = d.setup.developer;
    let mut rows = vec![toggle(
        "developer",
        "Developer mode",
        dev.enabled,
        |d, on| d.setup.developer.enabled = on,
    )];
    if dev.enabled {
        let hours = [dev.auto_off_hours, d.base.developer.auto_off_hours]
            .into_iter()
            .find(|h| *h > 0)
            .unwrap_or(isocast_protocol::developer::DEFAULT_AUTO_OFF_HOURS);
        let unit = if hours == 1 { "hour" } else { "hours" };
        rows.push(toggle(
            "auto-off",
            format!("Turn off after {hours} {unit}"),
            dev.auto_off_hours > 0,
            move |d, on| d.setup.developer.auto_off_hours = if on { hours } else { 0 },
        ));
    }
    Group::new("Developer", [at("developer", bands(rows))])
        .hint("Logs engine calls, debug messages and frame timing on this computer.")
}
