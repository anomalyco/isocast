//! Every screen at every size. Each state is opened once and its window then
//! resized, so what is open has to stand that too.
use serde_json::{Value, json};

use super::look::{places, problems};
use super::{LONG, WORD, crowd, long};
use crate::daemon::Link;
use crate::desk::Desk;
use crate::{desktop, palette, properties, settings, wizard};

/// The smallest the window goes, a laptop's, a monitor's, a strip across an
/// ultrawide and a tall one beside something else.
const SIZES: [(f32, f32); 5] = [
    (960., 620.),
    (1280., 800.),
    (1920., 1080.),
    (3440., 640.),
    (980., 2000.),
];

/// More than any list in the main window has room for, and enough to scroll
/// in a sheet.
const MANY: usize = 40;
const SOME: usize = 8;

/// Ends the test with everything found, a sentence each.
#[track_caller]
fn none(found: Vec<String>) {
    let count = found.len();
    assert!(found.is_empty(), "{count} faults:\n{}", found.join("\n"));
}

/// What is wrong in STATE at every size, and whether it ends up as if the
/// window had opened at the last one.
fn at_every_size(state: &str, open: impl Fn(&mut Desk)) -> Vec<String> {
    let mut found = Vec::new();
    let mut desk = Desk::window((1280., 800.));
    open(&mut desk);
    desk.wait(1.);
    for size in SIZES {
        desk.resize(size);
        for problem in problems(&mut desk) {
            found.push(format!("{state}, {}×{}: {problem}", size.0, size.1));
        }
    }
    let size = SIZES[1];
    desk.resize(size);
    let mut fresh = Desk::window(size);
    open(&mut fresh);
    fresh.wait(1.);
    fresh.rest();
    let (is, should) = (places(&desk), places(&fresh));
    if let Some((is, should)) = is.iter().zip(&should).find(|(is, should)| is != should) {
        let (path, rect) = is;
        found.push(format!(
            "{state}, resized to {}×{}: {path} is at {rect:?}; in a window opened at that size {} is at {:?}",
            size.0, size.1, should.0, should.1
        ));
    }
    found
}

fn panel(desk: &mut Desk, name: &str) {
    desk.rt.update(|s, _| desktop::open_panel(s, name));
    desk.settle();
}

fn dialog(desk: &mut Desk, name: &str, arg: &str) {
    desk.rt.update(|s, _| s.open_dialog(name, arg));
    desk.settle();
}

fn studio(desk: &mut Desk) {
    desk.status["preview"] = json!("intro");
    desk.rt.update(|s, _| s.set_studio(true));
    desk.settle();
}

fn vertical(setup: &mut Value) {
    setup["vertical"] = json!({"name": LONG, "recording": {"enabled": true}});
    setup["canvases"] = json!([{"id": "square", "name": "Square", "width": 1080, "height": 1080}]);
}

/// Recording, live, with a cue waiting and a mic that says nothing.
fn busy(desk: &mut Desk) {
    desk.status["state"] = json!("recording");
    desk.status["stream"] = json!({
        "id": "main", "service": "twitch", "server": "rtmp://127.0.0.1/live",
        "state": "live", "enabled": true, "key_set": true
    });
    let cue = json!({
        "id": "go", "when": {"at": "20:00"},
        "do": {"action": "scene.switch", "args": {"scene": "main"}},
        "words": "At 20:00:00, switch to it.", "state": "scheduled",
        "fires_at": "2026-12-22T20:00:00+00:00", "seconds_left": 3700,
        "set_at": "2026-12-22T19:00:00+00:00", "by": LONG
    });
    desk.cues = json!({"text": "", "cues": [cue], "held": false});
    desk.event(json!({"type": "cues_changed", "waiting": 1, "held": false}));
    let since = "2026-12-21T21:00:00Z";
    let alert = json!({"kind": "dead_mic", "source": "mic", "since": since});
    desk.status["audio_alerts"] = json!([alert]);
    desk.event(json!({
        "type": "audio_alert", "kind": "dead_mic", "source": "mic",
        "state": "raised", "since": since
    }));
    desk.wait(4.);
}

#[test]
fn the_main_window_fits_at_every_size() {
    let mut found = Vec::new();
    found.extend(at_every_size("Nothing set up", |desk| {
        desk.change(|setup| *setup = Value::Null);
    }));
    found.extend(at_every_size("No scenes", |desk| {
        desk.change(|setup| {
            setup["scenes"] = json!([]);
            setup["sources"] = json!([]);
            setup["recording"]["program"]["audio"] = json!([]);
            setup["recording"]["iso"] = Value::Null;
        });
    }));
    found.extend(at_every_size("No engine", |desk| {
        desk.rt.update(|s, _| {
            s.session.link = Some(Link::Failed);
            s.session.link_error = [LONG; 4].join(" ");
        });
    }));
    found.extend(at_every_size("A normal setup", |_| {}));
    found.extend(at_every_size("Live and recording", busy));
    found.extend(at_every_size("Studio Mode", studio));
    found.extend(at_every_size("A vertical canvas", |desk| {
        desk.change(vertical);
    }));
    found.extend(at_every_size(
        "Studio Mode with a vertical canvas",
        |desk| {
            desk.change(vertical);
            studio(desk);
        },
    ));
    none(found);
}

#[test]
fn a_crowded_window_fits_at_every_size() {
    let mut found = Vec::new();
    found.extend(at_every_size("Many long names", |desk| {
        desk.change(|setup| crowd(setup, MANY));
        desk.rt.update(|s, _| s.select(&format!("{WORD}-1")));
    }));
    found.extend(at_every_size(
        "Many long names, live in Studio Mode",
        |desk| {
            desk.change(|setup| {
                crowd(setup, MANY);
                vertical(setup);
            });
            busy(desk);
            studio(desk);
            desk.rt.update(|s, _| s.error([LONG; 3].join(" ")));
        },
    ));
    none(found);
}

#[test]
fn settings_fit_at_every_size() {
    let mut desk = Desk::window((1280., 800.));
    desk.rt.update(|s, _| settings::open(s));
    desk.settle();
    let keys = desk.rt.elements().into_iter().filter_map(|e| e.key);
    let page = |key: String| key.strip_prefix("settings/tab/").map(str::to_owned);
    let pages: Vec<_> = keys.filter_map(page).collect();
    assert!(pages.len() >= 8, "only these pages: {pages:?}");
    let mut found = Vec::new();
    for page in pages {
        found.extend(at_every_size(&format!("Settings, {page}"), |desk| {
            desk.change(|setup| {
                crowd(setup, SOME);
                vertical(setup);
            });
            desk.rt.update(|s, _| settings::open(s));
            desk.settle();
            desk.click(&format!("settings/tab/{page}"));
        }));
    }
    none(found);
}

#[test]
fn properties_fit_at_every_size() {
    let sources = [
        json!({"kind": "display"}),
        json!({"kind": "window", "app": "com.example.app", "title": LONG}),
        json!({"kind": "camera", "device": "cam", "device_name": LONG}),
        json!({"kind": "microphone", "device": "mic", "device_name": LONG}),
        json!({"kind": "slideshow", "files": [long(1), long(2)]}),
        json!({"kind": "text", "text": LONG}),
        json!({"kind": "media", "files": [long(3)]}),
        json!({"kind": "browser", "url": "https://example.com/"}),
        json!({"kind": "chat", "channel": WORD}),
    ];
    let mut found = Vec::new();
    for source in &sources {
        let kind = source["kind"].as_str().unwrap();
        for tab in ["Properties", "Filters", "Transform"] {
            // The tabs after the first are the same for every kind.
            if tab != "Properties" && kind != "camera" {
                continue;
            }
            found.extend(at_every_size(&format!("{tab} of a {kind}"), |desk| {
                desk.change(|setup| {
                    let mut source = source.clone();
                    source["id"] = json!("it");
                    source["name"] = json!(LONG);
                    setup["sources"].as_array_mut().unwrap().push(source);
                    let rect = json!({"x": 10, "y": 10, "width": 640, "height": 360});
                    let item = json!({"source": "it", "rect": rect});
                    let items = setup["scenes"][0]["items"].as_array_mut().unwrap();
                    items.push(item);
                });
                desk.rt.update(|s, _| {
                    s.select("it");
                    properties::open(s, "it");
                });
                desk.settle();
                desk.click(&format!("properties/tab/{tab}"));
            }));
        }
    }
    none(found);
}

#[test]
fn a_vst3_filter_fits_at_every_size() {
    let class = "A".repeat(32);
    let path = format!("/Library/Audio/Plug-Ins/VST3/{WORD}.vst3");
    let params: Vec<Value> = (0..60)
        .map(|id| {
            json!({
                "id": id, "title": if id < 3 { long(id) } else { format!("Band {id} gain") },
                "value": 0.5, "default_value": 0.0, "display": if id < 6 { LONG } else { "-6.0" },
                "units": "dB", "step_count": id % 3, "automatable": true,
                "read_only": id % 4 == 0, "is_bypass": false, "is_list": false, "hidden": false,
            })
        })
        .collect();
    none(at_every_size("A VST3 filter", |desk| {
        desk.change(|setup| {
            setup["sources"][3]["audio_filters"] = json!([{
                "kind": "vst3", "plugin": path, "class_id": class, "plugin_name": LONG,
            }]);
        });
        desk.rt.update(|s, _| properties::open(s, "mic"));
        desk.settle();
        desk.click("properties/tab/Filters");
        let mut answer = |method: &str, result: Value| {
            let asked = desk.calls.iter().position(|(_, name, _)| name == method);
            let (id, ..) = desk
                .calls
                .remove(asked.unwrap_or_else(|| panic!("no {method}")));
            desk.answer(id, result);
        };
        answer(
            "vst3_list",
            json!({
                "folders": [], "available": true,
                "plugins": [{
                    "path": path, "class_id": class, "name": LONG, "main_inputs": 2,
                    "main_outputs": 2, "sidechain_inputs": 2, "has_sidechain": true,
                }],
                "failed": [{"path": path, "error": LONG}, {"path": path, "error": LONG}],
            }),
        );
        answer(
            "vst3_params",
            json!({
                "source": "mic", "filter": "vst3", "plugin_name": LONG, "class_id": class,
                "running": false, "editor_open": true, "has_sidechain": true,
                "latency_samples": 128, "params": params,
            }),
        );
    }));
}

#[test]
fn sheets_menus_and_search_fit_at_every_size() {
    let mut found = Vec::new();
    let mut check = |state: &str, open: &dyn Fn(&mut Desk)| {
        found.extend(at_every_size(state, |desk| {
            desk.change(|setup| crowd(setup, SOME));
            open(desk);
        }));
    };
    for name in [
        "sources",
        "scenes",
        "library",
        "history",
        "shows",
        "projectors",
        "remote",
        "diagnostics",
    ] {
        check(&format!("The {name} sheet"), &|desk| panel(desk, name));
    }
    for (name, arg) in [
        ("scenes:rename", "main"),
        ("scenes:actions", "main"),
        ("sources:actions", "camera-inset"),
        ("mixer", ""),
        ("mixer:strip", "mic"),
        ("cues:add", ""),
        ("controls:recording", ""),
        ("controls:stream", ""),
        ("controls:choose", ""),
        ("wizard:permissions", ""),
    ] {
        check(&format!("The {name} sheet"), &|desk| {
            dialog(desk, name, arg)
        });
    }
    check("A question", &|desk| {
        desk.rt
            .update(|s, _| s.confirm(LONG, [LONG; 4].join(" "), |_| {}));
        desk.settle();
    });
    check("Search", &|desk| {
        desk.rt.update(|s, _| palette::open(s));
        desk.settle();
    });
    check("Search with results", &|desk| {
        desk.rt.update(|s, _| palette::open(s));
        desk.settle();
        desk.typing("donau");
    });
    check("The View menu", &|desk| desk.click("canvas:view"));
    found.extend(at_every_size("The first-run guide", |desk| {
        desk.change(|setup| *setup = Value::Null);
        desk.rt.update(|s, _| wizard::open(s));
    }));
    none(found);
}
