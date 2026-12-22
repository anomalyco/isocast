//! Advanced Audio Properties and the strip's secondary actions.
use isocast_protocol::{Monitoring, Setup, Source};
use rune::{El, InputMode, Key, TextStyle, col, el, row};
use serde_json::json;

use super::{Param, edit_audio, set_monitor, slider, source, streams_to_twitch, toggle_mute};
use crate::controls::{live_on_twitch, warning};
use crate::{App, kit, model};

// Leave partially typed numbers alone, including a leading minus sign. Only
// submit or blur commits a field, and only to the source that owned the edit.
pub(super) struct Draft {
    id: String,
    param: Param,
    text: String,
}

fn draft<'a>(s: &'a App, id: &str, param: Param) -> Option<&'a str> {
    s.mixer
        .number
        .as_ref()
        .filter(|d| d.param == param && d.id == id)
        .map(|d| d.text.as_str())
}

fn parse(text: &str) -> Option<f64> {
    text.trim()
        .replace('−', "-")
        .replace(',', ".")
        .parse::<f64>()
        .ok()
        .filter(|x| x.is_finite())
}

fn commit(s: &mut App) {
    if let Some(d) = s.mixer.number.take()
        && let Some(value) = parse(&d.text)
    {
        d.param.set(s, &d.id, value, false);
    }
}

fn number(s: &App, src: &Source, param: Param) -> El {
    let id = &src.id;
    let (label, unit, value) = match param {
        Param::Gain => ("Volume", "dB", format!("{:.1}", src.audio.gain_db)),
        Param::Offset => ("Sync offset", "ms", src.audio.offset_ms.to_string()),
        Param::Balance => unreachable!("balance has a slider"),
    };
    let value = draft(s, id, param).unwrap_or(&value);
    let (min, max, step) = param.limits();
    let field = kit::field(format!("mixer:edit:{}:{id}", param.field()), value, "", {
        let id = id.clone();
        move |s, text| {
            s.mixer.number = Some(Draft {
                id: id.clone(),
                param,
                text,
            })
        }
    })
    .label(format!("{label} of {} ({unit})", model::source_name(src)))
    .help(format!("{min} to {max} {unit}"))
    .input_mode(if param == Param::Offset {
        InputMode::Numeric
    } else {
        InputMode::Decimal
    })
    .select_all_on_focus(true)
    .on_submit(|s: &mut App, tx| {
        commit(s);
        tx.blur();
    })
    .chain_on_focus_change({
        let id = id.clone();
        move |s: &mut App, focused, _| {
            if !focused && draft(s, &id, param).is_some() {
                commit(s);
            }
        }
    })
    .on_input_key({
        let id = id.clone();
        move |s: &mut App, ev, tx| {
            if ev.key == Key::Escape {
                s.mixer.number = None;
                tx.blur();
                return true;
            }
            let direction = match ev.key {
                Key::Up => 1.,
                Key::Down => -1.,
                _ => return false,
            };
            if let Some(src) = source(s, &id) {
                let base = draft(s, &id, param)
                    .and_then(parse)
                    .unwrap_or_else(|| param.read(src));
                s.mixer.number = None;
                let scale = if ev.mods.shift { 10. } else { 1. };
                param.set(s, &id, base + direction * step * scale, true);
            }
            true
        }
    });
    row()
        .center_y()
        .gap(6.)
        .child(col().grow(1.).min_w(0.).child(field))
        .child(kit::muted(unit).w(22.))
}

fn toggle_mono(s: &mut App, id: &str) {
    if let Some(src) = source(s, id) {
        let on = !src.audio.mono;
        edit_audio(s, id, json!({"mono": on}));
    }
}

fn toggled(list: &[String], id: &str) -> Vec<String> {
    let mut new: Vec<_> = list.iter().filter(|x| *x != id).cloned().collect();
    if new.len() == list.len() {
        new.push(id.to_owned());
    }
    new
}

fn toggle_program(s: &mut App, id: &str) {
    if let Some(setup) = s.session.setup.as_deref()
        && setup.source(id).is_some_and(|src| src.kind.has_audio())
    {
        let audio = toggled(&setup.recording.program.audio, id);
        s.edit(json!({"recording": {"program": {"audio": audio}}}));
    }
}

// A camera following the implicit policy, or with an override, controls
// its own sound. Other rows edit the tracks shared by uncustomized files.
fn own_track(setup: &Setup, src: &Source) -> bool {
    let iso = &setup.recording.iso;
    iso.sources.contains(&src.id)
        && (iso.audio.is_none()
            || src.audio.iso.is_some()
            || iso.source_audio.contains_key(&src.id))
}

fn iso_checked(setup: &Setup, src: &Source) -> bool {
    let iso = &setup.recording.iso;
    if own_track(setup, src) {
        iso.audio_for(src, true).contains(&src.id)
    } else {
        iso.audio
            .as_ref()
            .is_some_and(|tracks| tracks.contains(&src.id))
    }
}

fn toggle_iso(s: &mut App, id: &str) {
    let Some(setup) = s.session.setup.as_deref() else {
        return;
    };
    let Some(src) = source(s, id) else { return };
    let iso = &setup.recording.iso;
    if own_track(setup, src) {
        let on = !iso_checked(setup, src);
        edit_audio(s, id, json!({"iso": on}));
        return;
    }
    let audio = toggled(iso.audio.as_deref().unwrap_or_default(), id);
    let mut patch = json!({"recording": {"iso": {"audio": audio}}});
    if iso.audio.is_none() {
        // An explicit list replaces the implicit "each file's own sound".
        // Pin just the files relying on that default in the same edit.
        let keep: Vec<_> = iso
            .sources
            .iter()
            .filter_map(|video| setup.source(video))
            .filter(|video| {
                video.kind.has_audio()
                    && video.audio.iso.is_none()
                    && !iso.source_audio.contains_key(&video.id)
            })
            .map(|video| json!({"id": video.id, "audio": {"iso": true}}))
            .collect();
        if !keep.is_empty() {
            patch["sources"] = keep.into();
        }
    }
    s.edit(patch);
}

fn tracks(setup: &Setup, src: &Source) -> El {
    let name = model::source_name(src);
    let id = &src.id;
    let iso = &setup.recording.iso;
    let program = kit::toggle(
        format!("mixer:program:{id}"),
        "Program",
        setup.recording.program.audio.contains(id),
        {
            let id = id.clone();
            move |s| toggle_program(s, &id)
        },
    )
    .label(format!("Record {name} in the program mix"));
    let route = if own_track(setup, src) {
        "its own ISO file"
    } else {
        "ISO files using shared audio"
    };
    let help = format!("Record {name} in {route}");
    let iso_track = kit::toggle(format!("mixer:iso:{id}"), "ISO", iso_checked(setup, src), {
        let id = id.clone();
        move |s| toggle_iso(s, &id)
    })
    .label(&help)
    .help(if iso.enabled {
        help
    } else {
        "ISO recording is off in Recording Settings".into()
    })
    .opacity(if iso.enabled { 1. } else { 0.60 });
    row().gap(12.).center_y().child(program).child(iso_track)
}

/// Only Twitch keeps a separate mix for the VOD. The track is reserved when
/// a stream starts, so the first source marked mid-stream waits for the next.
fn vod(s: &App, setup: &Setup, src: &Source) -> Option<El> {
    let on = src.audio.leave_out_of_vod;
    if !on && !streams_to_twitch(setup) {
        return None;
    }
    let id = src.id.clone();
    let toggle = kit::toggle(
        format!("mixer:vod:{id}"),
        "Leave out of Twitch VOD",
        on,
        move |s| {
            if let Some(src) = source(s, &id) {
                let on = !src.audio.leave_out_of_vod;
                edit_audio(s, &id, json!({"leave_out_of_vod": on}));
            }
        },
    );
    let live: Vec<_> = live_on_twitch(s).collect();
    let note = if let Some(why) = live.iter().find_map(|x| x.vod_warning.as_ref()) {
        kit::muted(why).role("status").color(warning())
    } else if live.iter().any(|x| !x.vod_track) {
        kit::muted("You’re live, so this starts with your next stream.")
    } else {
        // The tooltip would cover a note.
        return Some(toggle.help("Viewers still hear it live. Recordings keep it too."));
    };
    Some(col().w_full().gap(4.).child(toggle).child(note.wrap()))
}

fn mode_name(mode: Monitoring) -> &'static str {
    match mode {
        Monitoring::Off => "Monitor Off",
        Monitoring::MonitorOnly => "Monitor Only (mute output)",
        Monitoring::MonitorAndOutput => "Monitor and Output",
    }
}

fn modes(src: &Source, dropdown: bool) -> El {
    let mut list = col()
        .role("radiogroup")
        .label(format!("Audio monitoring of {}", model::source_name(src)))
        .w_full()
        .radius(6.)
        .fill(kit::inset());
    for mode in [
        Monitoring::Off,
        Monitoring::MonitorOnly,
        Monitoring::MonitorAndOutput,
    ] {
        let name = mode_name(mode);
        let id = src.id.clone();
        let selected = mode == src.audio.monitor;
        list.push_child(
            row()
                .key(format!("mixer:mode:{mode:?}:{id}"))
                .role("radio")
                .label(name)
                .checked(selected)
                .focusable(true)
                .press_on_return()
                .tab_always(true)
                .focus_ring(1., -1., kit::accent())
                .cursor(rune::Cursor::Pointer)
                .h(28.)
                .px(7.)
                .gap(5.)
                .center_y()
                .radius(5.)
                .fill(if selected {
                    kit::selected()
                } else {
                    kit::inset()
                })
                .hover_fill(kit::hover())
                .child(el().size(7., 7.).radius(4.).fill(if selected {
                    kit::accent()
                } else {
                    kit::control()
                }))
                .child(
                    kit::muted(name)
                        .color(kit::ink())
                        .shrink()
                        .truncate_fade()
                        .help_when_truncated(name),
                )
                .on_press(move |s: &mut App, tx: &mut rune::Tx| {
                    set_monitor(s, &id, mode);
                    if dropdown {
                        s.arg.clear();
                        tx.focus(format!("mixer:monitoring:{id}"), tx.focus_visible());
                    }
                }),
        );
    }
    list
}

// The expanded monitoring picker occupies its row, so it also works in
// Linux and headless windows without native popup menus.
fn monitor(src: &Source, open: bool) -> El {
    let id = &src.id;
    let name = mode_name(src.audio.monitor);
    let label = format!("Audio monitoring of {}: {name}", model::source_name(src));
    let toggle = row()
        .key(format!("mixer:monitoring:{id}"))
        .role("button")
        .label(&label)
        .help(label)
        .expanded(open)
        .focusable(true)
        .press_on_return()
        .tab_always(true)
        .focus_ring(1., 1., kit::accent())
        .cursor(rune::Cursor::Pointer)
        .h(28.)
        .px(8.)
        .gap(4.)
        .center_y()
        .fill(kit::control())
        .hover_brightness(1.2)
        .radius(5.)
        .child(
            kit::muted(name)
                .color(kit::ink())
                .min_w(0.)
                .grow(1.)
                .truncate_fade(),
        )
        .child(kit::muted(if open { "▴" } else { "▾" }))
        .on_press({
            let id = id.clone();
            move |s: &mut App| {
                if s.arg == id {
                    s.arg.clear()
                } else {
                    s.arg.clone_from(&id)
                }
            }
        });
    let mut picker = col()
        .key(format!("mixer:picker:{id}"))
        .gap(2.)
        .child(toggle)
        .on_focus_within_change({
            let id = id.clone();
            move |s: &mut App, within, _| {
                if !within && s.arg == id {
                    s.arg.clear();
                }
            }
        });
    if open {
        picker = picker
            .child(modes(src, true))
            .on_key(|s: &mut App, ev, tx| {
                if ev.key != Key::Escape {
                    return false;
                }
                tx.focus(format!("mixer:monitoring:{}", s.arg), true);
                s.arg.clear();
                true
            });
    }
    picker
}

fn check(src: &Source, mono: bool) -> El {
    let id = src.id.clone();
    let (action, on) = if mono {
        ("Mono", src.audio.mono)
    } else {
        ("Mute", src.audio.muted)
    };
    let label = format!("{action} {}", model::source_name(src));
    let check = kit::toggle(format!("mixer:{action}:{id}"), "", on, move |s| {
        if mono {
            toggle_mono(s, &id);
        } else {
            toggle_mute(s, &id);
        }
    })
    .label(&label)
    .help(if mono {
        "Downmix to mono in the program and monitoring. ISO files keep the original audio.".into()
    } else {
        label
    });
    row().center().child(check)
}

const HEAD: [&str; 8] = [
    "Name",
    "Volume",
    "Mute",
    "Mono",
    "Balance",
    "Sync Offset",
    "Audio Monitoring",
    "Tracks",
];
const ROW: f32 = 46.;
const PICKER: f32 = 3. * 28. + 2.;

fn columns(width: f32, cells: [El; 8]) -> El {
    // Name yields first, then the balance slider and the picker. At the
    // minimum width the viewport scrolls instead of clipping controls.
    let mut widths = [0., 104., 40., 44., 166., 106., 200., 148.];
    let space = width - 24. - 7. * 10.;
    let spare = space - widths.iter().sum::<f32>();
    let deficit = (90. - spare).max(0.);
    widths[0] = spare.max(90.);
    widths[4] -= deficit * 0.55;
    widths[6] -= deficit * 0.45;
    let mut line = row().w(width).px(12.).center_y().gap(10.).shrink_by(0.);
    for (cell, w) in cells.into_iter().zip(widths) {
        line.push_child(cell.w(w));
    }
    line
}

fn audio_row(s: &App, setup: &Setup, src: &Source, width: f32) -> El {
    let name = model::source_name(src);
    let balance = row()
        .center_y()
        .gap(6.)
        .child(col().grow(1.).min_w(0.).child(slider(src, Param::Balance)))
        .child(
            row()
                .w(32.)
                .justify_end()
                .child(kit::mono(Param::Balance.display(src.audio.balance))),
        );
    let open = s.arg == src.id;
    columns(
        width,
        [
            kit::label(name)
                .truncate_fade()
                .help_when_truncated(name)
                .h(ROW - 2.)
                .fill(kit::panel())
                .sticky_left(0.),
            number(s, src, Param::Gain),
            check(src, false),
            check(src, true),
            balance,
            number(s, src, Param::Offset),
            monitor(src, open),
            tracks(setup, src),
        ],
    )
    .key(format!("mixer:properties:{}", src.id))
    .role("group")
    .label(name)
    .h(ROW + if open { PICKER } else { 0. })
    .fill(kit::panel())
    .border_sides([0., 0., 1., 0.], kit::line())
}

fn close() -> El {
    kit::primary("mixer:close", "Close", |s| {
        commit(s);
        s.close_dialog();
    })
}

pub(super) fn sheet(s: &App) -> El {
    let width = (s.width - 40.).clamp(320., 1116.);
    let table = (width - 42.).max(900.);
    let header = columns(
        table,
        HEAD.map(|title| {
            let mut cell = row().center_y();
            if matches!(title, "Mute" | "Mono") {
                cell = cell.justify_center();
            } else if title == "Name" {
                cell = cell.h(28.).fill(kit::chrome()).sticky_left(0.);
            }
            cell.child(kit::muted(title).font(TextStyle::new(11., 500.)))
        }),
    )
    .h(28.)
    .fill(kit::chrome())
    .sticky_top(0.);
    let mut body = col()
        .key("mixer:audio-table")
        .w_full()
        .scroll_xy()
        .child(header);
    let mut height: f32 = 28.;
    if let Some(setup) = s.session.setup.as_deref() {
        for src in setup.sources.iter().filter(|src| src.kind.has_audio()) {
            let open = s.arg == src.id;
            height += ROW + if open { PICKER } else { 0. };
            let id = &src.id;
            let a = src.audio;
            let audio = (
                a.gain_db.to_bits(),
                a.muted,
                a.mono,
                a.balance.to_bits(),
                a.offset_ms,
                a.monitor as u8,
            );
            let routes = (
                setup.recording.program.audio.contains(id),
                setup.recording.iso.enabled,
                own_track(setup, src),
                iso_checked(setup, src),
            );
            let edits = (draft(s, id, Param::Gain), draft(s, id, Param::Offset));
            let version = (
                model::source_name(src),
                audio,
                routes,
                edits,
                open,
                table.to_bits(),
            );
            // Rune also invalidates a memo when the kit's provided editor
            // changes (selection, focus or an active IME composition).
            body.push_child(rune::memo(format!("mixer:audio-row:{id}"), version, || {
                audio_row(s, setup, src, table)
            }));
        }
    }
    if height == 28. {
        body = col().center().child(kit::muted("No audio sources"));
        height = ROW;
    }
    kit::sheet(
        "Advanced Audio Properties",
        width,
        body.h(height.min((s.height - 180.).max(ROW))),
        close(),
    )
}

pub(super) fn actions(s: &App) -> El {
    let Some((setup, src)) = s.session.setup.as_deref().zip(source(s, &s.arg)) else {
        return kit::sheet("Audio Mixer", 360., kit::muted("Source removed"), close());
    };
    let name = model::source_name(src);
    let id = &src.id;
    let mut visibility = row().gap(6.).child(kit::button("mixer:hide", "Hide", {
        let id = id.clone();
        move |s| {
            s.mixer.hidden.insert(id.clone());
            s.close_dialog();
        }
    }));
    if !s.mixer.hidden.is_empty() {
        visibility.push_child(kit::quiet("mixer:unhide-all", "Unhide All", |s| {
            s.mixer.hidden.clear();
            s.close_dialog();
        }));
    }
    let body = col()
        .w_full()
        .gap(10.)
        .child(kit::title("Audio Monitoring"))
        .child(modes(src, false))
        .child(
            row()
                .center_y()
                .gap(18.)
                .child(kit::toggle("mixer:mono", "Mono", src.audio.mono, {
                    let id = id.clone();
                    move |s| toggle_mono(s, &id)
                }))
                .child(tracks(setup, src)),
        )
        .children(vod(s, setup, src))
        .child(visibility)
        .child(
            kit::button("mixer:properties", "Properties & Filters…", {
                let id = id.clone();
                move |s| crate::properties::open(s, &id)
            })
            .help("Rename the source, edit its properties or change audio filters"),
        )
        .child(kit::button(
            "mixer:all",
            "Advanced Audio Properties…",
            |s| s.open_dialog("mixer", ""),
        ));
    kit::sheet(
        name,
        376.,
        body.max_h((s.height - 164.).max(96.))
            .scroll(Default::default()),
        close(),
    )
}
