use isocast_protocol::api::InitParams;
use isocast_protocol::devices::{CameraKind, Devices, Permission};
use isocast_protocol::hello::EngineOs;
use isocast_protocol::init::{InitOptions, Initialized, Layout};
use isocast_protocol::library::{Collection, Profile};
use isocast_protocol::{Codec, Setup};
use rune::FileDialogOptions;

use super::{
    App, El, Method, Page, Tx, access, actions, available, call, choice, col, current, el, engine,
    first_run, go, heading, install, kit, note, optimize, radio, row, segments,
};

pub(super) struct Choices {
    display: String,
    camera: Option<String>,
    microphone: String,
    system_audio: bool,
    layout: Layout,
    size: (u32, u32),
    fps: u32,
    name: String,
    folder: String,
}

impl Default for Choices {
    fn default() -> Self {
        Self {
            display: "main".into(),
            camera: None,
            microphone: "default".into(),
            system_audio: true,
            layout: Layout::BottomRight,
            size: (1920, 1080),
            fps: 60,
            name: "My setup".into(),
            folder: String::new(),
        }
    }
}

fn default_folder() -> &'static str {
    if engine::os() == EngineOs::Macos {
        "~/Movies/Isocast"
    } else {
        "~/Videos/Isocast"
    }
}

pub(super) fn blank(s: &mut App) {
    // InitSetup always creates a display or a placeholder. A blank collection
    // instead has one real scene, no items and no capture devices.
    let mut profile = Profile::starter("New");
    profile.recording.folder = default_folder().into();
    let codec = if engine::os() == EngineOs::Linux {
        Codec::H264
    } else {
        Codec::Hevc
    };
    profile.recording.program.encoder.codec = codec;
    profile.recording.iso.encoder.codec = codec;
    let setup = Setup::from_parts(Collection::blank("New", 1920, 1080), profile);
    install(s, setup, App::close_dialog);
}

pub(super) fn start(s: &mut App) {
    if first_run(s) {
        access::start_guide(s);
    }
}

pub(super) fn show_devices(s: &mut App) {
    go(s, Page::Devices);
    refresh(s);
}

fn refresh(s: &mut App) {
    call(
        s,
        "Looking for devices…",
        Method::Devices,
        |s, list: Devices| {
            let g = &mut s.wizard.guide;
            if !list.displays.iter().any(|d| d.id == g.display) {
                g.display = "main".into();
            }
            if let Some(id) = &g.camera
                && id != "none"
                && !list.cameras.iter().any(|c| c.id == *id && !c.suspended)
            {
                g.camera = Some("none".into());
            }
            if !matches!(g.microphone.as_str(), "none" | "default")
                && !list.microphones.iter().any(|m| m.id == g.microphone)
            {
                g.microphone = "none".into();
            }
            s.session.devices = Some(list);
        },
    );
}

fn group(name: &str) -> El {
    col()
        .min_w(0.)
        .gap(2.)
        .role("radiogroup")
        .label(name)
        .child(kit::title(name).pb(6.))
}

fn screens(g: &Choices, d: &Devices, x11: bool) -> El {
    let mut list = group("Screen");
    if d.displays.is_empty() {
        list = list.child(note("No display found. The screen will be a placeholder."));
    }
    let has_main = d.displays.iter().any(|display| display.main);
    for (i, display) in d.displays.iter().enumerate() {
        let main = display.main || (!has_main && i == 0);
        let id = if main {
            "main".into()
        } else {
            display.id.clone()
        };
        let mut meta = Vec::new();
        if main {
            meta.push("Main display".to_string());
        }
        if display.width > 0 && display.height > 0 {
            meta.push(format!("{}×{}", display.width, display.height));
        }
        list = list.child(choice(
            format!("wizard/display/{}", display.id),
            &display.name,
            &meta.join(" · "),
            g.display == id,
            move |s| s.wizard.guide.display = id.clone(),
        ));
    }
    if engine::os() == EngineOs::Linux {
        list = list.child(
            note(if !engine::is_local() {
                "Choose the screen on the recording computer after setup."
            } else if x11 {
                "After setup, choose a screen in Isocast’s X11 picker."
            } else {
                "After setup, choose a screen in the desktop sharing dialog."
            })
            .pt(6.),
        );
    }
    list
}

fn cameras(g: &Choices, d: &Devices) -> El {
    let mut list = group("Camera").child(choice(
        "wizard/camera/auto".into(),
        "Automatic",
        if d.cameras.is_empty() {
            "No camera found"
        } else {
            "Best available camera"
        },
        g.camera.is_none(),
        |s| s.wizard.guide.camera = None,
    ));
    for c in d.cameras.iter().filter(|c| c.kind != CameraKind::DeskView) {
        let id = c.id.clone();
        let detail = if c.suspended {
            "Unavailable".into()
        } else if d.cameras.iter().filter(|item| item.name == c.name).count() > 1 {
            id.clone()
        } else {
            c.kind.label().replace('_', " ")
        };
        let pick = choice(
            format!("wizard/camera/{id}"),
            &c.name,
            &detail,
            g.camera.as_deref() == Some(id.as_str()),
            move |s| s.wizard.guide.camera = Some(id.clone()),
        );
        list = list.child(available(pick, !c.suspended));
    }
    list.child(choice(
        "wizard/camera/none".into(),
        "No camera",
        "",
        g.camera.as_deref() == Some("none"),
        |s| s.wizard.guide.camera = Some("none".into()),
    ))
}

fn microphones(g: &Choices, d: &Devices) -> El {
    let default = d.microphones.iter().find(|m| m.default).map_or(
        if d.microphones.is_empty() {
            "No microphone found"
        } else {
            "Follows system settings"
        },
        |m| m.name.as_str(),
    );
    let mut list = group("Microphone").child(choice(
        "wizard/mic/default".into(),
        "System default",
        default,
        g.microphone == "default",
        |s| s.wizard.guide.microphone = "default".into(),
    ));
    for m in &d.microphones {
        let id = m.id.clone();
        let detail = if d
            .microphones
            .iter()
            .filter(|item| item.name == m.name)
            .count()
            > 1
        {
            m.id.as_str()
        } else {
            m.manufacturer.as_str()
        };
        list = list.child(choice(
            format!("wizard/mic/{id}"),
            &m.name,
            detail,
            g.microphone == id,
            move |s| s.wizard.guide.microphone = id.clone(),
        ));
    }
    list.child(choice(
        "wizard/mic/none".into(),
        "No microphone",
        "",
        g.microphone == "none",
        |s| s.wizard.guide.microphone = "none".into(),
    ))
}

pub(super) fn devices(s: &App) -> (El, El) {
    let g = &s.wizard.guide;
    let mut body = col().gap(14.).child(
        row()
            .center_y()
            .gap(8.)
            .child(heading("Choose your sources").grow(1.))
            .child(kit::quiet("wizard/permissions", "Permissions…", |s| {
                access::open(s, access::From::Devices)
            }))
            .child(kit::button("wizard/refresh", "Refresh", refresh)),
    );
    if let Some(d) = &s.session.devices {
        let narrow = s.width < 680.;
        let lists = if narrow { col() } else { row() };
        let groups = [
            screens(g, d, s.wizard.access.x11),
            cameras(g, d),
            microphones(g, d),
        ];
        body = body
            .child(
                lists.gap(12.).children(
                    groups
                        .into_iter()
                        .map(|group| if narrow { group } else { group.grow(1.) }),
                ),
            )
            .child(kit::toggle(
                "wizard/system-audio",
                "Capture desktop audio",
                g.system_audio,
                |s| s.wizard.guide.system_audio ^= true,
            ));
        if !matches!(
            d.permissions.screen_recording,
            Permission::Granted | Permission::Unknown
        ) {
            body = body.child(note("Without screen recording access, the screen will be a placeholder and desktop audio will be left out."));
        }
        if d.notes
            .iter()
            .any(|n| n.starts_with("PipeWire audio devices:"))
        {
            body = body.child(note("PipeWire audio is unavailable. Check that PipeWire is running, then refresh devices."));
        }
        body = body.children(
            s.wizard
                .access
                .hints
                .iter()
                .map(|hint| note(hint).selectable(true)),
        );
    } else if s.wizard.busy.is_none() {
        body = body.child(note(
            "Refresh to check for displays, cameras and microphones.",
        ));
    }
    let back = kit::button("wizard/devices-back", "Back", |s| {
        if s.wizard.access.step {
            access::open(s, access::From::Guide);
        } else {
            go(s, Page::Welcome);
        }
    });
    let next = kit::primary("wizard/devices-next", "Next: Layout", |s| {
        go(s, Page::Layout)
    });
    (
        body,
        actions(back, available(next, s.session.devices.is_some())),
    )
}

fn tile(layout: Layout, label: &str, g: &Choices) -> El {
    let selected = layout == g.layout;
    let top = matches!(layout, Layout::TopLeft | Layout::TopRight);
    let left = matches!(layout, Layout::BottomLeft | Layout::TopLeft);
    let (x, y, w, h) = if layout == Layout::SideBySide {
        (57., 0., 23., 45.)
    } else {
        (
            if left { 4. } else { 54. },
            if top { 4. } else { 27. },
            22.,
            14.,
        )
    };
    let preview = el().size(80., 45.).fill(kit::stage()).a11y_hidden().child(
        el().absolute(x, y)
            .size(w, h)
            .fill(if selected { kit::accent() } else { kit::dim() }),
    );
    radio(
        format!("wizard/layout/{layout:?}"),
        label,
        selected,
        move |s| s.wizard.guide.layout = layout,
    )
    .grow(1.)
    .py(10.)
    .radius(6.)
    .center()
    .child(
        col()
            .center_y()
            .gap(6.)
            .child(preview)
            .child(kit::label(label)),
    )
}

fn browse_folder() -> El {
    kit::button("wizard/browse", "Choose…", |_| {}).on_press(|s: &mut App, tx: &mut Tx| {
        let run = s.wizard.run;
        let options = FileDialogOptions {
            title: "Recordings folder".into(),
            ..Default::default()
        };
        tx.open_folder(options, move |s: &mut App, result, _| {
            if !current(s, run) || s.wizard.page != Page::Layout {
                return;
            }
            match result {
                Ok(Some(path)) => s.wizard.guide.folder = path.to_string_lossy().into_owned(),
                Ok(None) => {}
                Err(e) => s.wizard.error = e.to_string(),
            }
        });
    })
}

pub(super) fn layout(s: &App) -> (El, El) {
    let g = &s.wizard.guide;
    let mut body = col().gap(14.).child(heading("Layout and recording"));
    let camera = g.camera.as_deref() != Some("none")
        && s.session
            .devices
            .as_ref()
            .is_some_and(|d| !d.cameras.is_empty());
    if camera {
        let entries = [
            (Layout::BottomRight, "Bottom right"),
            (Layout::BottomLeft, "Bottom left"),
            (Layout::TopRight, "Top right"),
            (Layout::TopLeft, "Top left"),
            (Layout::SideBySide, "Side by side"),
        ];
        let mut tiles = col().role("radiogroup").label("Camera layout").gap(6.);
        for line in entries.chunks(if s.width < 650. { 2 } else { 5 }) {
            tiles = tiles.child(
                row()
                    .gap(6.)
                    .children(line.iter().map(|&(layout, label)| tile(layout, label, g))),
            );
        }
        body = body.child(tiles);
        if g.size.1 > g.size.0 {
            body = body.child(note("On a vertical canvas, the camera sits above the screen for top layouts and below it otherwise."));
        }
    } else {
        body = body.child(note(
            "The screen fills the scene. You can add a camera later in Sources.",
        ));
    }
    let size = segments(
        "canvas",
        "Canvas size",
        g.size,
        &[
            ((1920, 1080), "1080p"),
            ((2560, 1440), "1440p"),
            ((3840, 2160), "4K"),
            ((1080, 1920), "Vertical"),
        ],
        |s, size| s.wizard.guide.size = size,
    );
    let fps = segments(
        "rate",
        "Frame rate",
        g.fps,
        &[(30, "30 fps"), (60, "60 fps")],
        |s, fps| s.wizard.guide.fps = fps,
    );
    let format = if s.width < 610. { col() } else { row() };
    body = body.child(
        format
            .gap(16.)
            .child(col().gap(6.).child(kit::title("Canvas size")).child(size))
            .child(col().gap(6.).child(kit::title("Frame rate")).child(fps)),
    );
    let mut folder = row().center_y().gap(8.).child(
        kit::field("wizard/folder", &g.folder, default_folder(), |s, text| {
            s.wizard.guide.folder = text
        })
        .label("Recordings folder")
        .grow(1.)
        .min_w(0.),
    );
    if engine::is_local() {
        folder = folder.child(browse_folder());
    }
    body = body
        .child(
            col()
                .gap(6.)
                .child(kit::title("Save recordings to"))
                .child(folder),
        )
        .child(
            col().gap(6.).child(kit::title("Setup name")).child(
                kit::field("wizard/name", &g.name, "My setup", |s, text| {
                    s.wizard.guide.name = text
                })
                .label("Setup name"),
            ),
        );
    let back = kit::button("wizard/layout-back", "Back", |s| go(s, Page::Devices));
    let create = kit::primary("wizard/create", "Create Setup", create);
    (body, actions(back, create))
}

fn create(s: &mut App) {
    if !first_run(s) {
        return;
    }
    let g = &s.wizard.guide;
    let options = InitOptions {
        display: Some(g.display.clone()),
        camera: g.camera.clone(),
        microphone: Some(g.microphone.clone()),
        system_audio: Some(g.system_audio),
        layout: Some(g.layout),
        width: Some(g.size.0),
        height: Some(g.size.1),
        fps: Some(g.fps),
        name: Some(g.name.trim().to_owned()).filter(|n| !n.is_empty()),
        folder: Some(g.folder.trim().to_owned()).filter(|f| !f.is_empty()),
    };
    let params = InitParams {
        options,
        apply: false,
    };
    call(
        s,
        "Setting up sources…",
        Method::InitSetup(Box::new(params)),
        |s, made: Initialized| {
            if let Some(issue) = made.problems.first() {
                s.wizard.error = format!("{}: {}", issue.path, issue.message);
                return;
            }
            s.wizard.notes = made.notes;
            install(s, made.setup, optimize::open);
        },
    );
}
