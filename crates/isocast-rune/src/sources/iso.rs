//! Per-source files share the recording settings across all item placements.
use super::begin;
use crate::{App, kit, model};
use isocast_protocol::{
    Setup, Source,
    api::{CapacityEstimate, CapacityParams, Method, RpcError},
};
use rune::{El, TextStyle, col, row};
use serde_json::{Value, json};

fn enabled(setup: &Setup, id: &str) -> bool {
    let iso = &setup.recording.iso;
    iso.enabled && iso.sources.iter().any(|s| s == id)
}

fn set(s: &mut App, id: &str, on: bool) {
    let Some(setup) = s
        .session
        .setup
        .as_ref()
        .filter(|setup| setup.source(id).is_some())
    else {
        return;
    };
    let iso = &setup.recording.iso;
    let mut ids = if on && !iso.enabled {
        Vec::new()
    } else {
        iso.sources.clone()
    };
    ids.retain(|v| v != id);
    if on {
        ids.push(id.to_owned());
    }
    let mut patch = json!({"recording":{"iso":{"sources":ids}}});
    if on {
        patch["recording"]["iso"]["enabled"] = json!(true);
    }
    s.edit(patch);
}

fn toggle(s: &mut App, id: &str) {
    if s.sources.estimating.is_some() {
        return;
    }
    let Some(setup) = &s.session.setup else {
        return;
    };
    if enabled(setup, id) {
        set(s, id, false);
        return;
    }
    let id = id.to_owned();
    let before = (
        setup.recording.iso.enabled,
        setup.recording.iso.sources.clone(),
    );
    s.sources.estimating = Some(id.clone());
    let params = CapacityParams {
        add_iso: Some(id.clone()),
        ..Default::default()
    };
    s.call(
        Method::EstimateCapacity(Box::new(params)),
        move |s, result| {
            s.sources.estimating = None;
            let Some(setup) = &s.session.setup else {
                return;
            };
            let Some(src) = setup.source(&id) else { return };
            if enabled(setup, &id) {
                return;
            }
            if before.0 != setup.recording.iso.enabled || before.1 != setup.recording.iso.sources {
                s.error("ISO recording changed. Choose the source again.");
                return;
            }
            let admission = match result {
                Ok(value) => match serde_json::from_value::<CapacityEstimate>(value) {
                    Ok(estimate) => match estimate.admission {
                        Some(admission) => admission,
                        None => {
                            set(s, &id, true);
                            return;
                        }
                    },
                    Err(error) => {
                        s.error(format!("Couldn’t check ISO capacity: {error}"));
                        return;
                    }
                },
                // Engines without a capacity estimate still support ISO
                // recording. Keep INVALID_PARAMS until Windows/Linux daemons
                // report UNSUPPORTED instead.
                Err(error)
                    if error.is_unknown_method()
                        || matches!(
                            error.code,
                            Some(RpcError::UNSUPPORTED | RpcError::INVALID_PARAMS)
                        ) =>
                {
                    set(s, &id, true);
                    return;
                }
                Err(error) => {
                    s.error(format!("Couldn’t check ISO capacity: {error}"));
                    return;
                }
            };
            let name = model::source_name(src).to_owned();
            if !admission.on {
                let reason = admission
                    .reason
                    .as_deref()
                    .unwrap_or("Turn off another ISO file or reduce the program size.");
                s.error(format!("Can’t record “{name}” separately. {reason}"));
            } else if let Some(change) = admission.change {
                s.edit_then(change, move |s, applied| {
                    if applied && !admission.as_is {
                        let detail = admission.reason.unwrap_or_default();
                        s.toast(format!("{} · {detail}", admission.description));
                    }
                });
            } else {
                if !admission.as_is {
                    let reason = admission
                        .reason
                        .as_deref()
                        .unwrap_or("Reloading the setup.");
                    s.error(format!("Couldn’t record “{name}” separately. {reason}"));
                }
                s.reload();
            }
        },
    );
}

pub(super) fn open(s: &mut App, id: &str) {
    begin(s, "sources:iso", id);
}

pub(super) fn badge(s: &App, setup: &Setup, src: &Source, path: &str) -> El {
    let on = enabled(setup, &src.id);
    let busy = s.sources.estimating.as_ref() == Some(&src.id);
    let name = model::source_name(src);
    let label = if on {
        format!("Stop recording “{name}” separately")
    } else {
        format!("Record “{name}” to its own ISO file")
    };
    let id = src.id.clone();
    let menu_id = id.clone();
    let badge = row()
        .key(format!("source:iso:{path}"))
        .role("checkbox")
        .checked(on)
        .label(&label)
        .help(label)
        .focusable(true)
        .tab_always(true)
        .press_on_return()
        .focus_ring(1., 1., kit::accent())
        .size(31., 18.)
        .radius(9.)
        .center()
        .fill(kit::control())
        .hover_fill(kit::line())
        .child(
            kit::label(if busy { "…" } else { "ISO" })
                .font(TextStyle::new(10., 600.))
                .color(kit::ink()),
        )
        .on_press(move |s: &mut App| toggle(s, &id))
        .on_secondary_press(move |s: &mut App, _, _| open(s, &menu_id));
    let badge = if on || busy {
        badge
    } else {
        badge.group_opacity(0., 0.65)
    };
    row()
        .w(if s.sources.narrow { 32. } else { 40. })
        .items_center()
        .justify_end()
        .mr(3.)
        .child(badge)
}

fn track(s: &mut App, id: &str, audio: Option<&str>) {
    let Some(setup) = &s.session.setup else {
        return;
    };
    let Some(source) = setup.source(id) else {
        return;
    };
    let value = if let Some(audio) = audio {
        let mut tracks = setup
            .recording
            .iso
            .audio_for(source, source.kind.has_audio());
        if let Some(i) = tracks.iter().position(|v| v == audio) {
            tracks.remove(i);
        } else {
            tracks.push(audio.to_owned());
        }
        json!(tracks)
    } else {
        Value::Null
    };
    let mut change = json!({"recording":{"iso":{"source_audio":{(id):value}}}});
    // An explicit own-audio switch takes precedence over the list.
    if audio == Some(id) && source.audio.iso.is_some() {
        change["sources"] = json!([{"id":id,"audio":{"iso":null}}]);
    }
    s.edit(change);
}

pub(super) fn form(s: &App) -> El {
    let mut body = col().w_full().gap(10.);
    if let Some(setup) = &s.session.setup
        && let Some(src) = setup.source(&s.arg)
    {
        let id = src.id.clone();
        let iso = &setup.recording.iso;
        let tracks = iso.audio_for(src, src.kind.has_audio());
        body.push_child(kit::title(model::source_name(src)).truncate_fade());
        let pending = s.sources.estimating.is_some();
        let label = if pending {
            "Checking capacity…"
        } else {
            "Record a separate ISO file"
        };
        let toggle = kit::toggle("source:iso:record", label, enabled(setup, &id), move |s| {
            toggle(s, &id)
        });
        body.push_child(if pending {
            toggle.disabled(true).inert()
        } else {
            toggle
        });
        body.push_child(kit::muted("Audio tracks"));
        let id = src.id.clone();
        body.push_child(kit::toggle(
            "source:iso:default",
            "Same as other ISO files",
            !iso.source_audio.contains_key(&id),
            move |s| {
                if let Some(setup) = &s.session.setup
                    && let Some(source) = setup.source(&id)
                    && !setup.recording.iso.source_audio.contains_key(&id)
                {
                    let tracks = setup
                        .recording
                        .iso
                        .audio_for(source, source.kind.has_audio());
                    s.edit(json!({"recording":{"iso":{"source_audio":{(&id):tracks}}}}));
                } else {
                    track(s, &id, None);
                }
            },
        ));
        let audio = setup.sources.iter().filter(|src| src.kind.has_audio());
        let mut list = col().w_full().key("source:iso:tracks").gap(6.);
        let mut count = 0;
        for input in audio {
            let id = src.id.clone();
            let audio_id = input.id.clone();
            list.push_child(kit::toggle(
                format!("source:iso:track:{audio_id}"),
                model::source_name(input),
                tracks.contains(&audio_id),
                move |s| track(s, &id, Some(&audio_id)),
            ));
            count += 1;
        }
        if count != 0 {
            body.push_child(
                list.h((count as f32 * 28.).min((s.height - 300.).clamp(54., 215.)))
                    .scroll(Default::default()),
            );
        }
    } else {
        body.push_child(kit::muted("This source was removed."));
    }
    kit::sheet(
        "ISO recording",
        370.,
        body,
        kit::primary("source:iso:done", "Done", App::close_dialog),
    )
}

#[test]
fn start_waits_for_iso_capacity_and_edit_but_stop_stays_available() {
    let mut desk = crate::desk::Desk::new();
    desk.calls.clear();
    assert!(desk.enabled("controls-record"));
    desk.rt.update(|s, _| toggle(s, "brb-art"));
    desk.settle();
    let (request, _) = desk.asks("estimate_capacity");
    assert!(!desk.enabled("controls-record"));
    desk.rt.update(|s, _| crate::controls::record(s));
    desk.settle();
    assert!(desk.calls.is_empty());
    desk.refuse(request, RpcError::UNSUPPORTED, "unsupported");
    assert!(desk.rt.state.session.editing());
    assert!(!desk.enabled("controls-record"));
    desk.rt.update(|s, _| {
        s.session.status.as_mut().unwrap().state = isocast_protocol::api::EngineState::Recording;
    });
    desk.settle();
    assert!(desk.enabled("controls-record"));
}
