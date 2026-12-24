//! Each canvas has its own destinations. Credentials go straight to the
//! engine's credential store, addressed by the same account as the encoder.
use std::collections::BTreeMap;

use isocast_protocol::api::{Method, StreamKeyParams, StreamKeyTarget};
use isocast_protocol::stream::{
    AUDIO_BITRATES, Destination, MAIN_DESTINATION, MAX_DESTINATIONS, RateControl,
    StreamDestination, StreamService, StreamSettings, StreamState, StreamStatus,
    canvas_key_account, key_account,
};
use isocast_protocol::{CanvasId, Setup};
use serde_json::json;

use super::rows::{Field, bands, choice, choices, number, setting, size, toggle, units};
use super::{App, Draft, El, Group, Row, at, band, change, current, edit, engine, kit, model, row};

const SERVICES: [(StreamService, &str); 5] = [
    (StreamService::Twitch, "Twitch"),
    (StreamService::Youtube, "YouTube"),
    (StreamService::Kick, "Kick"),
    (StreamService::Facebook, "Facebook"),
    (StreamService::Custom, "Custom"),
];

#[derive(Default)]
pub(super) struct Editor {
    pub(super) canvas: CanvasId,
    destination: String,
    // Only transient, newly typed input. Never populate this from the setup,
    // the result of a call, or a value returned by status.
    key: String,
    pub(super) busy: bool,
    removing: bool,
    // Not-yet-applied accounts have no stream status. Remember just the flag.
    saved: BTreeMap<String, bool>,
}

impl Editor {
    pub(super) fn has_input(&self) -> bool {
        !self.key.is_empty()
    }

    pub(super) fn select_canvas(&mut self, canvas: CanvasId) {
        self.canvas = canvas;
        self.select(MAIN_DESTINATION);
    }

    pub(super) fn reconcile(&mut self, setup: &Setup) {
        if !setup.has_canvas(self.canvas) {
            self.select_canvas(CanvasId::Main);
        } else if !self.destination.is_empty()
            && self.destination != MAIN_DESTINATION
            && !setup
                .stream_of(self.canvas)
                .is_some_and(|s| s.destinations.iter().any(|x| x.id == self.destination))
        {
            self.select(MAIN_DESTINATION);
        }
    }

    fn select(&mut self, id: &str) {
        self.destination = id.to_string();
        self.clear_input();
    }

    fn clear_input(&mut self) {
        self.key = String::new();
        self.removing = false;
    }

    fn saved(&self, dest: &Destination, status: Option<&StreamStatus>) -> bool {
        self.saved
            .get(&dest.key_account)
            .copied()
            .unwrap_or_else(|| {
                status.is_some_and(|x| {
                    x.key_set
                        && canvas_key_account(self.canvas, &x.id, x.service, Some(&x.server))
                            == dest.key_account
                })
            })
    }
}

pub(super) fn statuses(s: &App, canvas: CanvasId) -> &[StreamStatus] {
    match canvas {
        CanvasId::Main if s.session.streams.is_empty() => s.session.stream.as_slice(),
        CanvasId::Main => &s.session.streams,
        CanvasId::Vertical => &s.session.vertical_streams,
        _ => s
            .session
            .canvases
            .iter()
            .find(|c| c.id == canvas)
            .map_or(&[], |c| &c.streams),
    }
}

fn slot(setup: &mut Setup, canvas: CanvasId) -> Option<&mut Option<StreamSettings>> {
    if canvas.is_main() {
        Some(&mut setup.stream)
    } else {
        setup.extra_canvas_mut(canvas).map(|c| &mut c.stream)
    }
}

pub(super) fn of(setup: &mut Setup, canvas: CanvasId) -> Option<&mut StreamSettings> {
    slot(setup, canvas)?.as_mut()
}

/// Which row to show for `id` while its own isn't there.
pub(super) fn visible_row(d: &Draft, id: &'static str) -> &'static str {
    let editor = &d.broadcast;
    let Some(stream) = d.setup.stream_of(editor.canvas) else {
        return "stream/destinations";
    };
    let main = editor.destination.is_empty() || editor.destination == MAIN_DESTINATION;
    let server = stream
        .resolve_canvas(editor.canvas)
        .iter()
        .find(|x| x.id == editor.destination || (main && x.id == MAIN_DESTINATION))
        .is_some_and(|x| server_ok(&x.settings));
    match id {
        "stream/own" if main => "stream/destinations",
        "stream/key" if !server => "stream/server",
        "stream/canvas" if d.setup.extra_canvas_ids().is_empty() => "stream/destinations",
        _ => id,
    }
}

fn stream_mut(d: &mut Draft) -> Option<&mut StreamSettings> {
    slot(&mut d.setup, d.broadcast.canvas)?.as_mut()
}

fn extra_mut(d: &mut Draft) -> Option<&mut StreamDestination> {
    let stream = slot(&mut d.setup, d.broadcast.canvas)?.as_mut()?;
    stream
        .destinations
        .iter_mut()
        .find(|x| x.id == d.broadcast.destination)
}

fn add(d: &mut Draft, service: StreamService) {
    let Some(slot) = slot(&mut d.setup, d.broadcast.canvas) else {
        return;
    };
    // Deserialize the minimal setup form so all encode and reconnect defaults
    // come from the protocol, just as they do for a newly added stream.
    if let Some(stream) = slot {
        if stream.destinations.len() + 1 >= MAX_DESTINATIONS {
            return;
        }
        let id = model::new_id(
            service.id(),
            stream.destinations.iter().map(|x| x.id.as_str()),
        );
        if let Ok(dest) = serde_json::from_value(json!({"id":id,"service":service})) {
            stream.destinations.push(dest);
            d.broadcast.select(&id);
        }
    } else if let Ok(stream) = serde_json::from_value(json!({"service":service})) {
        *slot = Some(stream);
        d.broadcast.select(MAIN_DESTINATION);
    }
}

fn selected_fields(d: &mut Draft) -> Option<(&mut StreamService, &mut Option<String>)> {
    let id = &d.broadcast.destination;
    let stream = slot(&mut d.setup, d.broadcast.canvas)?.as_mut()?;
    if id.is_empty() || id == MAIN_DESTINATION {
        Some((&mut stream.service, &mut stream.server))
    } else {
        let dest = stream.destinations.iter_mut().find(|x| &x.id == id)?;
        Some((&mut dest.service, &mut dest.server))
    }
}

fn set_service(d: &mut Draft, service: StreamService) {
    if let Some((old, server)) = selected_fields(d)
        && *old != service
    {
        *old = service;
        *server = None;
        d.broadcast.clear_input();
    }
}

fn server_ok(settings: &StreamSettings) -> bool {
    settings.server().is_ok_and(|server| {
        !server.app.is_empty() && (!settings.service.requires_tls() || server.secure)
    }) && settings.pasted_key().is_none()
}

fn key_action(s: &mut App, remove: bool) {
    if !super::can_write(s) {
        return;
    }
    let generation = s.settings.generation;
    let Some(d) = s.settings.draft.as_mut() else {
        return;
    };
    let editor = &mut d.broadcast;
    if editor.busy || s.settings.applying {
        return;
    }
    let Some(stream) = d.setup.stream_of(editor.canvas) else {
        return;
    };
    let id = if editor.destination.is_empty() {
        MAIN_DESTINATION
    } else {
        &editor.destination
    };
    let Some(dest) = stream
        .resolve_canvas(editor.canvas)
        .into_iter()
        .find(|x| x.id == id)
    else {
        return;
    };
    let settings = dest.settings;
    if !server_ok(&settings) {
        s.settings.error = "Enter a valid server without the stream key first.".into();
        return;
    }
    // Keep `None` for standard and official preset ingests (including Kick's
    // bare account); forward `server` only for `custom` or an explicit
    // override that scopes to a distinct credential account.
    let server = settings
        .server
        .as_deref()
        .map(str::trim)
        .filter(|&url| {
            !url.is_empty()
                && (settings.service == StreamService::Custom
                    || key_account(settings.service, Some(url))
                        != key_account(settings.service, None))
        })
        .map(str::to_owned);
    let target = StreamKeyTarget {
        canvas: editor.canvas,
        destination: (dest.id != MAIN_DESTINATION).then_some(dest.id),
        service: Some(settings.service),
        server,
        revision: Some(s.session.revision),
    };
    let method = if remove {
        Method::StreamKeyClear(Box::new(target))
    } else {
        let key = editor.key.trim();
        if key.is_empty() || key.chars().any(|c| c.is_whitespace() || c.is_control()) {
            s.settings.error = "Enter the key alone, without spaces or line breaks.".into();
            return;
        }
        Method::StreamKeySet(Box::new(StreamKeyParams {
            target,
            key: key.to_owned(),
        }))
    };
    editor.clear_input();
    editor.busy = true;
    s.settings.error.clear();
    s.call(method, move |s, result| {
        let error = result.as_ref().err().map(|err| {
            if err.is_stale() {
                "The setup changed. Reopen Settings and check the destination.".to_owned()
            } else {
                format!(
                    "Couldn’t update the stream key in the engine’s {}.",
                    engine::words().credential_store
                )
            }
        });
        if error.is_none() {
            s.refresh_status();
        }
        if !current(s, generation) {
            if let Some(message) = error {
                s.error(message);
            }
            return;
        }
        let Some(d) = &mut s.settings.draft else {
            if let Some(message) = error {
                s.error(message);
            }
            return;
        };
        d.broadcast.busy = false;
        match error {
            None => {
                d.broadcast.saved.insert(dest.key_account, !remove);
                s.toast(if remove {
                    "Stream key removed"
                } else {
                    "Stream key saved"
                });
            }
            Some(message) => s.settings.error = message,
        }
    });
}

fn key_row(d: &Draft, dest: &Destination, saved: bool) -> El {
    let editor = &d.broadcast;
    if editor.removing {
        return setting(
            "Remove saved key?",
            row()
                .center_y()
                .gap(6.0)
                .child(kit::button("settings/key/keep", "Keep", |s| {
                    edit(s, |d| d.broadcast.removing = false)
                }))
                .child(kit::danger("settings/key/confirm", "Remove Key", |s| {
                    key_action(s, true)
                })),
        );
    }
    let placeholder = if saved {
        "Saved · paste to replace"
    } else {
        "Paste the key"
    };
    let mut controls = row().w_full().min_w(0.0).center_y().gap(6.0).child(
        kit::password(
            format!("settings/key/{}/{}", editor.canvas, dest.id),
            &editor.key,
            placeholder,
            |s, text| edit(s, |d| d.broadcast.key = text),
        )
        .label("Stream key"),
    );
    if editor.has_input() {
        controls = controls.child(
            kit::button("settings/key/save", "Save Key", |s| key_action(s, false))
                .fill(kit::chrome()),
        );
    } else if saved {
        controls = controls.child(kit::quiet("settings/key/remove", "Remove", |s| {
            edit(s, |d| d.broadcast.removing = true)
        }));
    }
    setting("Stream key", controls)
}

pub(super) fn groups(s: &App, d: &Draft) -> Vec<Group> {
    let canvas = d.broadcast.canvas;
    let mut rows = vec![];
    if !d.setup.extra_canvas_ids().is_empty() {
        let canvases = d
            .setup
            .canvas_ids()
            .into_iter()
            .map(|id| (id, model::canvas_label(&d.setup, id)));
        let canvases = choices("stream/canvas", Some(canvas), canvases, |d, v| {
            if d.broadcast.canvas != v {
                d.broadcast.select_canvas(v);
            }
        });
        rows.push(at("stream/canvas", setting("Canvas", canvases)));
    }
    let services = || choices("stream/new", None, SERVICES, add);
    let Some(stream) = d.setup.stream_of(canvas) else {
        let first = setting("Stream to", services());
        rows.push(at("stream/destinations", first));
        return vec![Group::new("Destinations", rows)];
    };
    let statuses = statuses(s, canvas);
    let live = statuses.iter().any(StreamStatus::is_active);
    let destinations = stream.resolve_canvas(canvas);
    for dest in &destinations {
        rows.extend(destination(d, stream, dest, statuses));
    }
    if destinations.len() < MAX_DESTINATIONS {
        let more = setting("Add a destination", services());
        rows.push(at("stream/destinations", more).lead());
    }
    let mut places = Group::new("Destinations", rows).hint(format!(
        "Stream keys are saved in the {} at once.",
        engine::words().credential_store
    ));
    if live {
        places = places.hint("Other changes take effect the next time you start streaming.");
    }
    let mut groups = vec![places, output(d, stream)];
    if !live {
        let remove = kit::quiet("settings/stream/off", "Remove Stream Setup", |s| {
            change(s, |d| {
                if let Some(slot) = slot(&mut d.setup, d.broadcast.canvas) {
                    *slot = None;
                }
                d.broadcast.select(MAIN_DESTINATION);
            })
        });
        let remove = band().justify_end().child(remove);
        groups[1].push(at("stream/remove", remove));
    }
    groups
}

fn destination(
    d: &Draft,
    stream: &StreamSettings,
    dest: &Destination,
    statuses: &[StreamStatus],
) -> Vec<Row> {
    let editor = &d.broadcast;
    let id = dest.id.clone();
    let selected =
        editor.destination == id || (editor.destination.is_empty() && id == MAIN_DESTINATION);
    let status = statuses.iter().find(|x| x.id == id);
    let saved = editor.saved(dest, status);
    let state = match status.map(|x| x.state) {
        Some(StreamState::Live) => "Live",
        Some(StreamState::Connecting) => "Connecting",
        Some(StreamState::Reconnecting) => "Reconnecting",
        Some(StreamState::Failed) => "Failed",
        _ if saved => "Key saved",
        _ => "No key",
    };
    let service = dest.settings.service;
    let label = SERVICES
        .iter()
        .find(|(v, _)| *v == service)
        .map_or(service.id(), |(_, label)| *label);
    let name = if id == MAIN_DESTINATION {
        format!("{label} · Main")
    } else if id == service.id() {
        label.to_owned()
    } else {
        format!("{label} · {id}")
    };
    let select = choice(
        format!("settings/stream/destination/{id}"),
        &name,
        selected,
        move |s| {
            if !selected {
                change(s, |d| d.broadcast.select(&id));
            }
        },
    )
    .grow(1.0)
    .shrink();
    let state = kit::muted(state).color(if status.is_some_and(StreamStatus::is_active) {
        kit::onair()
    } else {
        kit::dim()
    });
    let id = dest.id.clone();
    let on = dest.enabled;
    let enable = kit::toggle(
        format!("settings/stream/enable/{id}"),
        "Enabled",
        on,
        move |s| {
            change(s, |d| {
                if let Some(stream) = stream_mut(d) {
                    if id == MAIN_DESTINATION {
                        stream.enabled = !on;
                    } else if let Some(extra) = stream.destinations.iter_mut().find(|x| x.id == id)
                    {
                        extra.enabled = !on;
                    }
                }
            })
        },
    )
    .label(format!("Stream to {name}"));
    let line = band().child(select).child(state).child(enable);
    let mut rows = vec![at("stream/destinations", line).named(name).lead()];
    if !selected {
        return rows;
    }
    let services = choices("stream/service", Some(service), SERVICES, set_service);
    rows.push(at("stream/service", setting("Service", services)));
    let server = dest.settings.server.as_deref().unwrap_or_default();
    let placeholder = service.default_server().unwrap_or("rtmps://host/app");
    let on_server = |s: &mut App, text: String| {
        edit(s, |d| {
            let next = text.trim();
            if let Some((_, server)) = selected_fields(d) {
                *server = (!next.is_empty()).then(|| next.to_owned());
                d.broadcast.clear_input();
            }
        })
    };
    let field = if dest.settings.pasted_key().is_some() {
        kit::password("settings/stream/server", server, placeholder, on_server)
    } else {
        kit::field("settings/stream/server", server, placeholder, on_server)
    };
    let server = setting("Server", field.label("Ingest server without key"));
    if server_ok(&dest.settings) {
        rows.push(at("stream/server", server));
        let mut key = vec![key_row(d, dest, saved)];
        if let Some(problem) = status
            .filter(|x| {
                canvas_key_account(editor.canvas, &x.id, x.service, Some(&x.server))
                    == dest.key_account
            })
            .and_then(|x| x.key_problem.as_deref())
            && !editor.saved.contains_key(&dest.key_account)
        {
            key.push(
                band().child(
                    kit::label(problem)
                        .color(kit::danger_color())
                        .wrap()
                        .shrink()
                        .grow(1.0),
                ),
            );
        }
        rows.push(at("stream/key", bands(key)));
    } else {
        let why = if service.requires_tls() {
            "Enter an RTMPS server without the stream key."
        } else {
            "Enter an RTMP or RTMPS server without the stream key."
        };
        let why = band().child(
            kit::label(why)
                .color(kit::accent())
                .wrap()
                .shrink()
                .grow(1.0),
        );
        rows.push(at("stream/server", bands([server, why])));
    }
    if let Some(extra) = stream.destinations.iter().find(|x| x.id == dest.id) {
        let mut own = overrides(d, extra);
        if !status.is_some_and(StreamStatus::is_active) {
            let id = dest.id.clone();
            own.push(band().justify_end().child(kit::quiet(
                "settings/stream/remove",
                "Remove Destination",
                move |s| {
                    change(s, |d| {
                        if let Some(stream) = stream_mut(d) {
                            stream.destinations.retain(|x| x.id != id);
                            d.broadcast.select(MAIN_DESTINATION);
                        }
                    })
                },
            )));
        }
        rows.push(at("stream/own", bands(own)));
    }
    rows
}
fn overrides(d: &Draft, extra: &StreamDestination) -> Vec<El> {
    let mut rows = vec![toggle(
        "stream/own-bitrate",
        "Use a separate video bitrate",
        extra.video_bitrate_kbps.is_some(),
        |d, on| {
            let bitrate = d
                .setup
                .stream_of(d.broadcast.canvas)
                .map(|s| s.video_bitrate_kbps);
            if let Some(extra) = extra_mut(d) {
                extra.video_bitrate_kbps = bitrate.filter(|_| on);
            }
        },
    )];
    if let Some(kbps) = extra.video_bitrate_kbps {
        rows.push(setting(
            "Video bitrate",
            units(
                number(
                    d,
                    Field("stream/own", "stream/own-rate", "Destination bitrate"),
                    kbps,
                    200..=50_000,
                    |d, v| {
                        if let Some(extra) = extra_mut(d) {
                            extra.video_bitrate_kbps = Some(v);
                        }
                    },
                ),
                "kb/s",
            ),
        ));
    }
    rows.extend(resolution(d, true, extra.width, extra.height));
    rows
}

fn output(d: &Draft, stream: &StreamSettings) -> Group {
    let bitrate = number(
        d,
        Field("stream/bitrate", "stream/kbps", "Video bitrate"),
        stream.video_bitrate_kbps,
        200..=50_000,
        |d, v| {
            if let Some(stream) = stream_mut(d) {
                stream.video_bitrate_kbps = v;
            }
        },
    );
    let control = choices(
        "stream/control",
        Some(stream.rate_control()),
        [
            (RateControl::Constant, "Constant (CBR)"),
            (RateControl::Average, "Average"),
        ],
        |d, v| {
            if let Some(stream) = stream_mut(d) {
                stream.rate_control = Some(v);
            }
        },
    );
    let audio = choices(
        "stream/audio",
        Some(stream.audio_bitrate_kbps),
        AUDIO_BITRATES.map(|v| (v, v.to_string())),
        |d, v| {
            if let Some(stream) = stream_mut(d) {
                stream.audio_bitrate_kbps = v;
            }
        },
    );
    let keyframe = number(
        d,
        Field("stream/keyframe", "stream/keyframe", "Keyframe interval"),
        stream.keyframe_interval_seconds,
        1..=10,
        |d, v| {
            if let Some(stream) = stream_mut(d) {
                stream.keyframe_interval_seconds = v;
            }
        },
    );
    let size = resolution(d, false, stream.width, stream.height);
    let group = Group::new(
        "Output",
        [
            at(
                "stream/bitrate",
                setting("Video bitrate", units(bitrate, "kb/s")),
            ),
            at("stream/rate-control", setting("Rate control", control)),
            at("stream/audio", setting("Audio bitrate (kb/s)", audio)),
            at(
                "stream/keyframe",
                setting("Keyframe interval", units(keyframe, "s")),
            ),
            at("stream/size", bands(size)),
        ],
    );
    let Some(canvas) = d.setup.canvas_of(d.broadcast.canvas) else {
        return group;
    };
    let (w, h) = stream.output_size((canvas.width, canvas.height));
    group.hint(format!("Sends {w}×{h}, H.264 video and AAC audio."))
}
fn dimensions(d: &mut Draft, extra: bool) -> Option<(&mut Option<u32>, &mut Option<u32>)> {
    if extra {
        let dest = extra_mut(d)?;
        Some((&mut dest.width, &mut dest.height))
    } else {
        let stream = stream_mut(d)?;
        Some((&mut stream.width, &mut stream.height))
    }
}

fn resolution(d: &Draft, extra: bool, width: Option<u32>, height: Option<u32>) -> Vec<El> {
    let (id, key) = if extra {
        ("stream/own", "stream/override")
    } else {
        ("stream/size", "stream/output")
    };
    let name = if extra {
        "Use a separate resolution"
    } else {
        "Custom output resolution"
    };
    let mut rows = vec![toggle(key, name, width.is_some(), move |d, on| {
        let portrait = d
            .setup
            .canvas_of(d.broadcast.canvas)
            .is_some_and(|c| c.height > c.width);
        let (w, h) = if portrait { (720, 1280) } else { (1280, 720) };
        if let Some((width, height)) = dimensions(d, extra) {
            *width = on.then_some(w);
            *height = on.then_some(h);
        }
    })];
    if let (Some(width), Some(height)) = (width, height) {
        rows.push(setting(
            "Output size",
            size(
                number(
                    d,
                    Field(id, &format!("{key}/width"), "Stream width"),
                    width,
                    16..=4096,
                    move |d, v| {
                        if let Some((w, _)) = dimensions(d, extra) {
                            *w = Some(v);
                        }
                    },
                ),
                number(
                    d,
                    Field(id, &format!("{key}/height"), "Stream height"),
                    height,
                    16..=4096,
                    move |d, v| {
                        if let Some((_, h)) = dimensions(d, extra) {
                            *h = Some(v);
                        }
                    },
                ),
            ),
        ));
    }
    rows
}
