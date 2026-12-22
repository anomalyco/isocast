//! The main output canvas and each additional program.
use super::rows::{Field, bands, choices, number, setting, size, toggle};
use super::{App, Draft, Group, at, band, change, col, edit, engine, kit, model, row, stream};
use isocast_protocol::api::EngineState;
use isocast_protocol::hello::EngineOs;
use isocast_protocol::replay::ReplayState;
use isocast_protocol::{
    CanvasId, Codec, MAX_EXTRA_CANVASES, VerticalCanvas, VerticalRecording, canvas_filename,
};

const SIZES: [((u32, u32), &str); 5] = [
    ((1280, 720), "720p"),
    ((1920, 1080), "1080p"),
    ((2560, 1440), "1440p"),
    ((3840, 2160), "4K"),
    ((1080, 1920), "9:16 Vertical"),
];
const FPS: [u32; 5] = [24, 25, 30, 50, 60];
const PRESETS: [((u32, u32), &str); 4] = [
    ((1080, 1920), "9:16 Vertical"),
    ((1080, 1080), "1:1 Square"),
    ((1080, 1350), "4:5 Portrait"),
    ((1280, 720), "16:9 Landscape"),
];

fn add(d: &mut Draft, (width, height): (u32, u32)) {
    if d.setup.extra_canvas_ids().len() >= MAX_EXTRA_CANVASES {
        return;
    }
    if height > width && d.setup.vertical.is_none() {
        let mut vertical = d.base.vertical.clone().unwrap_or_default();
        vertical.width = width;
        vertical.height = height;
        d.setup.vertical = Some(vertical);
        d.canvas = Some(CanvasId::Vertical);
        return;
    }
    let (stem, name) = match (width, height) {
        (w, h) if w == h => ("square", "Square"),
        (1080, 1350) => ("portrait", "Portrait 4:5"),
        (w, h) if h > w => ("shorts", "Vertical"),
        _ => ("landscape", "Landscape"),
    };
    let id = model::new_id(
        stem,
        d.setup.canvases.iter().filter_map(|x| x.id.as_deref()),
    );
    let Ok(canvas) = CanvasId::parse(&id) else {
        return;
    };
    let label = model::next_name(name, d.setup.canvases.iter().map(VerticalCanvas::label));
    d.setup.canvases.push(VerticalCanvas {
        width,
        height,
        name: Some(label),
        ..VerticalCanvas::with_id(&id)
    });
    d.canvas = Some(canvas);
}

fn remove(d: &mut Draft, canvas: CanvasId) {
    if d.setup
        .scenes
        .iter()
        .any(|scene| scene.arrangement(canvas).is_some())
    {
        return;
    }
    if canvas.is_vertical() {
        d.setup.vertical = None;
    } else {
        d.setup
            .canvases
            .retain(|c| c.id.as_deref() != Some(canvas.as_str()));
    }
    if d.broadcast.canvas == canvas {
        d.broadcast.select_canvas(CanvasId::Main);
    }
    d.canvas = d.setup.extra_canvas_ids().first().copied();
}

pub(super) fn groups(s: &App, d: &Draft) -> Vec<Group> {
    vec![main(d), extra(s, d)]
}

fn main(d: &Draft) -> Group {
    let c = &d.setup.canvas;
    let presets = choices(
        "main/size",
        Some((c.width, c.height)),
        SIZES,
        |d, (width, height)| {
            d.setup.canvas.width = width;
            d.setup.canvas.height = height;
        },
    );
    let pixels = size(
        number(
            d,
            Field("video/size", "main/width", "Canvas width"),
            c.width,
            16..=8192,
            |d, v| d.setup.canvas.width = v,
        ),
        number(
            d,
            Field("video/size", "main/height", "Canvas height"),
            c.height,
            16..=8192,
            |d, v| d.setup.canvas.height = v,
        ),
    );
    let size = col()
        .min_w(0.0)
        .shrink()
        .items_end()
        .gap(6.0)
        .py(2.0)
        .child(presets)
        .child(pixels);
    let rates = row()
        .center_y()
        .gap(8.0)
        .child(choices(
            "main/rate",
            Some(c.fps),
            FPS.map(|f| (f, f.to_string())),
            |d, v| d.setup.canvas.fps = v,
        ))
        .child(number(
            d,
            Field("video/fps", "main/fps", "Canvas frame rate"),
            c.fps,
            1..=240,
            |d, v| d.setup.canvas.fps = v,
        ));
    Group::new(
        "Main Canvas",
        [
            at("video/size", setting("Base (canvas) resolution", size)),
            at("video/fps", setting("Frame rate (fps)", rates)),
        ],
    )
    .hint("Sources keep their pixel positions when the size changes.")
}
fn extra(s: &App, d: &Draft) -> Group {
    let mut group = Group::new("Extra Canvases", []);
    let recording = s
        .session
        .status
        .as_ref()
        .is_some_and(|x| x.state != EngineState::Idle);
    let ids = d.setup.extra_canvas_ids();
    for &id in &ids {
        let Some(c) = d.setup.extra_canvas(id) else {
            continue;
        };
        let selected = d.canvas == Some(id);
        let label = model::canvas_label(&d.setup, id);
        let info = format!(
            "{}×{}  ·  {} fps",
            c.width,
            c.height,
            c.fps.unwrap_or(d.setup.canvas.fps)
        );
        let mut rows = vec![
            band()
                .key(format!("settings/canvas/{id}"))
                .role("button")
                .focusable(true)
                .tab_always(true)
                .press_on_return()
                .label(format!("{label} · {info}"))
                .checked(selected)
                .focus_ring(1.0, -1.0, kit::accent())
                .fill(if selected {
                    kit::selected()
                } else {
                    kit::control()
                })
                .hover_fill(kit::hover())
                .on_press(move |s: &mut App| change(s, |d| d.canvas = (!selected).then_some(id)))
                .child(
                    kit::label(&label)
                        .color(if selected { kit::accent() } else { kit::ink() })
                        .grow(1.0)
                        .truncate(),
                )
                .child(kit::muted(info)),
        ];
        if !selected {
            group.push(at("video/canvases", bands(rows)).named(label));
            continue;
        }
        let name = kit::field(
            format!("settings/{id}/name"),
            c.name.as_deref().unwrap_or_default(),
            &label,
            move |s, text| {
                edit(s, |d| {
                    if let Some(c) = d.setup.extra_canvas_mut(id) {
                        c.name = (!text.trim().is_empty()).then_some(text);
                    }
                })
            },
        );
        rows.push(setting("Name", name.label("Canvas name")));
        let pixels = size(
            number(
                d,
                Field("video/canvases", &format!("{id}/w"), "Extra canvas width"),
                c.width,
                16..=8192,
                move |d, v| {
                    if let Some(c) = d.setup.extra_canvas_mut(id) {
                        c.width = v;
                    }
                },
            ),
            number(
                d,
                Field("video/canvases", &format!("{id}/h"), "Extra canvas height"),
                c.height,
                16..=8192,
                move |d, v| {
                    if let Some(c) = d.setup.extra_canvas_mut(id) {
                        c.height = v;
                    }
                },
            ),
        );
        rows.push(setting("Resolution", pixels));
        let mut rates = vec![(None, format!("Main ({})", d.setup.canvas.fps))];
        rates.extend(FPS.map(|v| (Some(v), v.to_string())));
        if let Some(v) = c.fps
            && !FPS.contains(&v)
        {
            rates.push((Some(v), v.to_string()));
        }
        rows.push(setting(
            "Frame rate (fps)",
            choices(&format!("{id}/fps"), Some(c.fps), rates, move |d, v| {
                if let Some(c) = d.setup.extra_canvas_mut(id) {
                    c.fps = v;
                }
            }),
        ));
        rows.push(toggle(
            &format!("{id}/follow"),
            "Follow main scenes",
            c.follow_main,
            move |d, on| {
                if let Some(c) = d.setup.extra_canvas_mut(id) {
                    c.follow_main = on;
                }
            },
        ));
        rows.push(toggle(
            &format!("{id}/record"),
            "Record this canvas",
            c.recording.as_ref().is_some_and(|r| r.enabled),
            move |d, on| {
                if let Some(c) = d.setup.extra_canvas_mut(id) {
                    let recording = c.recording.get_or_insert_with(|| {
                        let mut recording = VerticalRecording {
                            filename: canvas_filename(id),
                            ..VerticalRecording::default()
                        };
                        // The engine can be on another OS with different encoders.
                        recording.encoder.codec = match engine::os() {
                            EngineOs::Linux => Codec::H264,
                            EngineOs::Macos | EngineOs::Windows => Codec::Hevc,
                            EngineOs::Unknown => Codec::platform_default(),
                        };
                        recording
                    });
                    recording.enabled = on;
                }
            },
        ));
        let streaming = stream::statuses(s, id).iter().any(|st| st.is_active());
        let replay = s
            .session
            .canvases
            .iter()
            .find(|x| x.id == id)
            .and_then(|x| x.replay.as_ref())
            .is_some_and(|r| r.state == ReplayState::Running);
        if let Some(scene) = d
            .setup
            .scenes
            .iter()
            .find(|scene| scene.arrangement(id).is_some())
        {
            let name = model::scene_name(scene);
            let reason = format!(
                "{name} has its own layout here. Remove that layout before removing this canvas."
            );
            rows.push(band().child(kit::muted(reason).grow(1.0).shrink().wrap_anywhere()));
        } else if recording || streaming || replay {
            rows.push(band().child(kit::muted(
                "Stop active outputs before removing this canvas.",
            )));
        } else {
            rows.push(band().justify_end().child(kit::quiet(
                format!("settings/{id}/remove"),
                "Remove Canvas",
                move |s| change(s, |d| remove(d, id)),
            )));
        }
        group.push(at("video/canvases", bands(rows)).named(label));
    }
    if ids.len() < MAX_EXTRA_CANVASES {
        let add = choices("canvas/add", None, PRESETS, add);
        group.push(at("video/canvases", setting("Add a canvas", add)));
    }
    group.hint("Each canvas can have its own layout, recording and stream.")
}
