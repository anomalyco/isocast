//! Each canvas has its own destinations. Credentials go straight to the
//! engine's credential store, addressed by the same account as the encoder.
use std::collections::BTreeMap;

use isocast_protocol::api::{Method, StreamKeyParams, StreamKeyTarget};
use isocast_protocol::stream::{
    AUDIO_BITRATES, Destination, MAIN_DESTINATION, MAX_DESTINATIONS, RateControl,
    StreamDestination, StreamService, StreamSettings, StreamState, StreamStatus,
    canvas_key_account,
};
use isocast_protocol::{CanvasId, Setup};
use serde_json::json;

use super::{
    App, Draft, El, band, change, choices, col, current, edit, engine, group, group_with, hint,
    kit, model, number, row, setting, size, toggle, units,
};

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
    adding: bool,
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
        self.adding = false;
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
    let target = StreamKeyTarget {
        canvas: editor.canvas,
        destination: (dest.id != MAIN_DESTINATION).then_some(dest.id),
        service: Some(settings.service),
        server: if settings.service == StreamService::Custom {
            settings.server
        } else {
            None
        },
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
        if result.is_ok() {
            s.refresh_status();
        }
        if !current(s, generation) {
            return;
        }
        let Some(d) = &mut s.settings.draft else {
            return;
        };
        d.broadcast.busy = false;
        match result {
            Ok(_) => {
                d.broadcast.saved.insert(dest.key_account, !remove);
                s.toast(if remove {
                    "Stream key removed"
                } else {
                    "Stream key saved"
                });
            }
            Err(err) => {
                s.settings.error = if err.is_stale() {
                    "The setup changed. Reopen Settings and check the destination.".into()
                } else {
                    format!(
                        "Couldn’t update the stream key in the engine’s {}.",
                        engine::words().credential_store
                    )
                };
            }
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

pub(super) fn view(s: &App, d: &Draft) -> El {
    let editor = &d.broadcast;
    let canvas = editor.canvas;
    let mut body = col();
    if !d.setup.extra_canvas_ids().is_empty() {
        let canvases = d
            .setup
            .canvas_ids()
            .into_iter()
            .map(|id| (id, model::canvas_label(&d.setup, id)));
        body = body.child(group(
            "Canvas",
            [setting(
                "Streams of",
                choices("stream/canvas", Some(canvas), canvases, |d, v| {
                    if d.broadcast.canvas != v {
                        d.broadcast.select_canvas(v);
                    }
                }),
            )],
        ));
    }
    let stream = d.setup.stream_of(canvas);
    if stream.is_none() || editor.adding {
        let back = editor.adding.then(|| {
            kit::quiet("settings/stream/back", "Back", |s| {
                edit(s, |d| d.broadcast.adding = false)
            })
        });
        return body.child(
            group_with(
                if editor.adding {
                    "Add Destination"
                } else {
                    "Stream"
                },
                back,
                [setting(
                    "Service",
                    choices("stream/new", None, SERVICES, add),
                )],
            )
            .child(hint(
                "Choose a service or enter a custom RTMP or RTMPS server.",
            )),
        );
    }
    let Some(stream) = stream else {
        return body;
    };
    let statuses = statuses(s, canvas);
    let live = statuses.iter().any(StreamStatus::is_active);
    if live {
        body = body.child(hint(
            "Changes take effect the next time you start streaming.",
        ));
    }
    let destinations = stream.resolve_canvas(canvas);
    let mut rows = vec![];
    for dest in &destinations {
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
        } else {
            format!("{label} · {id}")
        };
        let mut line = band()
            .child(
                super::choice(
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
                .shrink(),
            )
            .child(
                kit::muted(state).color(if status.is_some_and(StreamStatus::is_active) {
                    kit::onair()
                } else {
                    kit::dim()
                }),
            );
        let id = dest.id.clone();
        let on = dest.enabled;
        line = line.child(
            kit::toggle(
                format!("settings/stream/enable/{id}"),
                "Enabled",
                on,
                move |s| {
                    change(s, |d| {
                        if let Some(stream) = stream_mut(d) {
                            if id == MAIN_DESTINATION {
                                stream.enabled = !on;
                            } else if let Some(extra) =
                                stream.destinations.iter_mut().find(|x| x.id == id)
                            {
                                extra.enabled = !on;
                            }
                        }
                    })
                },
            )
            .label(format!("Stream to {name}")),
        );
        rows.push(line);
        if !selected {
            continue;
        }
        rows.push(setting(
            "Service",
            choices("stream/service", Some(service), SERVICES, set_service),
        ));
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
        rows.push(setting("Server", field.label("Ingest server without key")));
        if server_ok(&dest.settings) {
            rows.push(key_row(d, dest, saved));
            if let Some(problem) = status
                .filter(|x| {
                    canvas_key_account(canvas, &x.id, x.service, Some(&x.server))
                        == dest.key_account
                })
                .and_then(|x| x.key_problem.as_deref())
                && !editor.saved.contains_key(&dest.key_account)
            {
                rows.push(
                    band().child(
                        kit::label(problem)
                            .color(kit::danger_color())
                            .wrap()
                            .shrink()
                            .grow(1.0),
                    ),
                );
            }
        } else {
            let why = if service.requires_tls() {
                "Enter an RTMPS server without the stream key."
            } else {
                "Enter an RTMP or RTMPS server without the stream key."
            };
            rows.push(
                band().child(
                    kit::label(why)
                        .color(kit::accent())
                        .wrap()
                        .shrink()
                        .grow(1.0),
                ),
            );
        }
        if let Some(extra) = stream.destinations.iter().find(|x| x.id == dest.id) {
            rows.extend(overrides(d, extra));
            if !status.is_some_and(StreamStatus::is_active) {
                let id = dest.id.clone();
                rows.push(band().justify_end().child(kit::quiet(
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
        }
    }
    let add = (destinations.len() < MAX_DESTINATIONS).then(|| {
        kit::quiet("settings/stream/add", "Add Destination…", |s| {
            change(s, |d| {
                d.broadcast.adding = true;
                d.broadcast.clear_input();
            })
        })
    });
    body = body.child(group_with("Destinations", add, rows).child(hint(format!(
        "Save Key and Remove update the engine’s {} immediately.",
        engine::words().credential_store
    ))));
    body = body.child(output(d, stream));
    if !live {
        body = body.child(row().justify_end().child(kit::quiet(
            "settings/stream/off",
            "Turn Off Streaming",
            |s| {
                change(s, |d| {
                    if let Some(slot) = slot(&mut d.setup, d.broadcast.canvas) {
                        *slot = None;
                    }
                    d.broadcast.select(MAIN_DESTINATION);
                })
            },
        )));
    }
    body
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
                    "stream/own-rate",
                    "Destination bitrate",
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

fn output(d: &Draft, stream: &StreamSettings) -> El {
    let mut rows = vec![
        setting(
            "Video bitrate",
            units(
                number(
                    d,
                    "stream/kbps",
                    "Video bitrate",
                    stream.video_bitrate_kbps,
                    200..=50_000,
                    |d, v| {
                        if let Some(stream) = stream_mut(d) {
                            stream.video_bitrate_kbps = v;
                        }
                    },
                ),
                "kb/s",
            ),
        ),
        setting(
            "Rate control",
            choices(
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
            ),
        ),
        setting(
            "Audio bitrate (kb/s)",
            choices(
                "stream/audio",
                Some(stream.audio_bitrate_kbps),
                AUDIO_BITRATES.map(|v| (v, v.to_string())),
                |d, v| {
                    if let Some(stream) = stream_mut(d) {
                        stream.audio_bitrate_kbps = v;
                    }
                },
            ),
        ),
        setting(
            "Keyframe interval",
            units(
                number(
                    d,
                    "stream/keyframe",
                    "Keyframe interval",
                    stream.keyframe_interval_seconds,
                    1..=10,
                    |d, v| {
                        if let Some(stream) = stream_mut(d) {
                            stream.keyframe_interval_seconds = v;
                        }
                    },
                ),
                "s",
            ),
        ),
    ];
    rows.extend(resolution(d, false, stream.width, stream.height));
    let mut output = group("Stream Output", rows);
    if let Some(canvas) = d.setup.canvas_of(d.broadcast.canvas) {
        let (w, h) = stream.output_size((canvas.width, canvas.height));
        output = output.child(hint(format!(
            "Default output: {w}×{h} · H.264 video and AAC audio."
        )));
    }
    output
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
    let key = if extra {
        "stream/override"
    } else {
        "stream/output"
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
                    &format!("{key}/width"),
                    "Stream width",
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
                    &format!("{key}/height"),
                    "Stream height",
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
