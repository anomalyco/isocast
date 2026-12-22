//! Create a source and its placement or audio route atomically. Inputs are
//! enumerated by the connected engine, which may not be this computer.
use super::{begin, current, finish, items};
use crate::{App, engine, kit, model};
use isocast_protocol::{SceneItem, Setup, Source, SourceKind, hello::EngineOs};
use rune::{El, FileDialogOptions, Tx, col, el, row};
use serde_json::{Value, json};

#[derive(Default)]
pub(super) struct Draft {
    kind: &'static str,
    name: String,
    input: String,
    files: Vec<String>,
    pick: Option<Value>,
    visible: bool,
}

fn title(kind: &str) -> &'static str {
    match kind {
        "scene" => "Scene",
        "group" => "Group",
        "existing" => "Existing source",
        _ => model::kind_info(kind).label,
    }
}

fn start(s: &mut App, kind: &'static str) {
    let Some((setup, _)) = current(s) else { return };
    let base = title(kind);
    let name = if kind == "group" {
        model::new_id(base, items::taken(s))
            .replacen("group", "Group", 1)
            .replace('-', " ")
    } else if setup.sources.iter().any(|v| model::source_name(v) == base) {
        (2..)
            .map(|i| format!("{base} {i}"))
            .find(|name| setup.sources.iter().all(|v| model::source_name(v) != name))
            .unwrap_or_else(|| base.into())
    } else {
        base.into()
    };
    s.sources.draft = Draft {
        kind,
        name,
        input: match kind {
            "text" => "Text",
            "color" => "#2e3338",
            "browser" => "https://",
            _ => "",
        }
        .into(),
        files: vec![String::new()],
        pick: None,
        visible: true,
    };
    begin(s, "sources:create", kind);
}

pub(super) fn picker(s: &App) -> El {
    let mut kinds = model::KINDS
        .iter()
        .map(|k| (k.kind, k.icon))
        .chain([("scene", "scene"), ("group", "group"), ("existing", "link")])
        .collect::<Vec<_>>();
    kinds.sort_by_key(|(kind, _)| title(kind).to_lowercase());
    let mut body = col()
        .key("source:kinds")
        .w_full()
        .h((s.height - 168.0).clamp(128.0, 9.0 * 34.0))
        .scroll(Default::default());
    for pair in kinds.chunks(2) {
        let mut line = row().w_full().h(34.0).gap(6.0).items_center();
        for &(kind, icon) in pair {
            let label = title(kind);
            line.push_child(
                row()
                    .key(format!("source:add:{kind}"))
                    .role("button")
                    .label(label)
                    .focusable(true)
                    .tab_always(true)
                    .press_on_return()
                    .w(0.0)
                    .grow(1.0)
                    .h(32.0)
                    .px(6.0)
                    .gap(8.0)
                    .items_center()
                    .radius(5.0)
                    .hover_fill(kit::hover())
                    .focus_ring(1.0, -1.0, kit::accent())
                    .child(
                        kit::icon(format!("source:add:glyph:{kind}"), icon, label, move |s| {
                            start(s, kind)
                        })
                        .size(16.0, 16.0)
                        .inert()
                        .a11y_hidden(),
                    )
                    .child(kit::label(label).truncate_fade().help_when_truncated(label))
                    .on_press(move |s: &mut App| start(s, kind)),
            );
        }
        body.push_child(line);
    }
    kit::sheet(
        "Add source",
        (s.width - 40.0).clamp(338.0, 522.0),
        body,
        kit::quiet("source:add:cancel", "Cancel", App::close_dialog),
    )
}

pub(super) fn portal(kind: &str) -> bool {
    matches!(kind, "display" | "window") && engine::os() == EngineOs::Linux
}

fn is_choice(kind: &str) -> bool {
    matches!(
        kind,
        "existing"
            | "scene"
            | "display"
            | "camera"
            | "microphone"
            | "window"
            | "application"
            | "application_audio"
    ) && !portal(kind)
}

fn shows(
    setup: &Setup,
    items: &[SceneItem],
    id: &str,
    seen: &mut std::collections::HashSet<String>,
) -> bool {
    items.iter().any(|item| {
        item.scene.as_deref().is_some_and(|other| {
            other == id
                || (seen.insert(other.to_owned())
                    && model::find_scene(setup, other)
                        .is_some_and(|scene| shows(setup, &scene.items, id, seen)))
        }) || shows(setup, &item.children, id, seen)
    })
}

type Choice = (String, Value);

fn choices(s: &App, kind: &str) -> Vec<Choice> {
    let Some((setup, scene)) = current(s) else {
        return Vec::new();
    };
    if kind == "scene" {
        return setup
            .scenes
            .iter()
            .filter(|other| {
                other.id != scene.id
                    && !shows(setup, &other.items, &scene.id, &mut Default::default())
            })
            .map(|sc| (model::scene_name(sc).into(), json!({"scene":sc.id})))
            .collect();
    }
    if kind == "existing" {
        return setup
            .sources
            .iter()
            .filter(|src| src.kind.has_video())
            .map(|src| {
                (
                    format!(
                        "{} · {}",
                        model::source_name(src),
                        model::kind_info(src.kind.label()).label
                    ),
                    json!({"source":src.id}),
                )
            })
            .collect();
    }

    let mut options = Vec::new();
    let devices = s.session.devices.as_ref();
    match kind {
        "display" => {
            if let Some(devices) = devices {
                for display in &devices.displays {
                    let size = if display.width > 0 && display.height > 0 {
                        format!(" · {}×{}", display.width, display.height)
                    } else {
                        String::new()
                    };
                    let label = format!("{}{size}", display.name);
                    let option = (label, json!({"display":display.id}));
                    if display.main {
                        options.insert(0, option);
                    } else {
                        options.push(option);
                    }
                }
            }
            if options.is_empty() {
                options.push(("Main display".into(), json!({"display":"main"})));
            }
        }
        "camera" => {
            if let Some(devices) = devices {
                for cam in devices
                    .cameras
                    .iter()
                    .filter(|cam| !cam.suspended && !cam.id.is_empty())
                {
                    let mut v = json!({"device": cam.id});
                    if !cam.name.is_empty() {
                        v["device_name"] = json!(cam.name);
                    }
                    if !cam.model.is_empty() {
                        v["device_model"] = json!(cam.model);
                    }
                    options.push((cam.name.clone(), v));
                }
            }
        }
        "microphone" => {
            options.push(("System default".into(), json!({"device":"default"})));
            if let Some(devices) = devices {
                for mic in devices.microphones.iter().filter(|mic| !mic.id.is_empty()) {
                    let mut v = json!({"device": mic.id});
                    if !mic.name.is_empty() {
                        v["device_name"] = json!(mic.name);
                    }
                    if !mic.model.is_empty() {
                        v["device_model"] = json!(mic.model);
                    }
                    options.push((mic.name.clone(), v));
                }
            }
        }
        "application" | "application_audio" | "window" => {
            let Some(devices) = devices else {
                return options;
            };
            if kind == "application_audio" {
                for app in &devices.audio_apps {
                    let id = if !app.id.is_empty() {
                        &app.id
                    } else {
                        app.bundle_id.as_ref().unwrap_or(&app.name)
                    };
                    if !id.is_empty() {
                        let label = if app.playing {
                            format!("{} · Playing", app.name)
                        } else {
                            app.name.clone()
                        };
                        options.push((label, json!({"app":id})));
                    }
                }
            }
            for window in devices.windows.iter().filter(|w| !w.app.is_empty()) {
                let id = if window.bundle_id.is_empty() {
                    &window.app
                } else {
                    &window.bundle_id
                };
                let mut value = json!({"app":id});
                let mut label = window.app.clone();
                if kind == "window"
                    && let Some(title) = window.title.as_deref().filter(|v| !v.is_empty())
                {
                    value["title"] = json!(title);
                    label = format!("{label} · {title}");
                }
                if !options.iter().any(|(_, v)| v == &value) {
                    options.push((label, value));
                }
            }
            if kind != "application_audio" {
                options.sort_by_key(|(label, _)| label.to_lowercase());
            }
        }
        _ => {}
    }
    options
}

fn picked<'a>(draft: &Draft, options: &'a [Choice]) -> Option<&'a Value> {
    if let Some(pick) = &draft.pick {
        return options.iter().find(|(_, v)| v == pick).map(|(_, v)| v);
    }
    match draft.kind {
        "camera" | "display" | "microphone" => options.first().map(|(_, v)| v),
        _ => None,
    }
}

fn choose_input(s: &App) -> El {
    let draft = &s.sources.draft;
    let kind = draft.kind;
    let options = choices(s, kind);
    let pick = picked(draft, &options);
    let label = match kind {
        "existing" => "Source",
        "scene" => "Scene",
        "display" => "Display",
        "window" => "Window",
        "application" | "application_audio" => "Application",
        _ => "Device",
    };
    let mut heading = row()
        .w_full()
        .h(24.0)
        .items_center()
        .justify_between()
        .child(kit::muted(label));
    if !matches!(kind, "existing" | "scene") {
        heading.push_child(kit::icon(
            "source:new:refresh",
            "refresh",
            "Refresh devices",
            App::load_devices,
        ));
    }
    if options.is_empty() && matches!(kind, "application" | "window" | "application_audio") {
        return col().w_full().gap(4.).child(heading).child(
            kit::field(
                "source:new:app",
                &draft.input,
                "Application name or ID",
                |s, v| s.sources.draft.input = v,
            )
            .on_submit(|s: &mut App, _| submit(s)),
        );
    }
    let mut list = col()
        .key("source:new:inputs")
        .role("listbox")
        .label(label)
        .w_full()
        .h((options.len() as f32 * 30.0 + 8.0).clamp(52.0, 158.0))
        .padding(4.0)
        .fill(kit::inset())
        .radius(5.0)
        .scroll(Default::default());
    if options.is_empty() {
        let empty = match kind {
            "existing" => "No video sources yet.",
            "scene" => "No other scene can be nested here.",
            _ if s.session.devices.is_none() => "Looking for devices…",
            "camera" => "No cameras available.",
            _ => "No applications available.",
        };
        list = list.center().child(kit::muted(empty));
    }
    for (i, (text, value)) in options.iter().enumerate() {
        let active = pick == Some(value);
        let value = value.clone();
        let mut option = crate::scenes::list_row(active)
            .key(format!("source:new:choice:{i}"))
            .role("option")
            .a11y_selected(active)
            .label(text)
            .focusable(true)
            .tab_always(true)
            .press_on_return()
            .px(8.0)
            .child(
                kit::label(text)
                    .grow(1.0)
                    .truncate_fade()
                    .help_when_truncated(text),
            )
            .on_press(move |s: &mut App| s.sources.draft.pick = Some(value.clone()));
        if active {
            option.push_child(kit::label("✓").color(kit::accent()));
        }
        list.push_child(option);
    }
    col().w_full().gap(4.0).child(heading).child(list)
}

fn browse(s: &mut App, tx: &mut Tx) {
    let serial = s.sources.serial;
    let image = s.sources.draft.kind == "image";
    let options = FileDialogOptions::new();
    let options = if matches!(s.sources.draft.kind, "image" | "slideshow") {
        options.filter(
            "Images",
            &["png", "jpg", "jpeg", "gif", "webp", "bmp", "tga", "svg"],
        )
    } else {
        options
    };
    let done = move |s: &mut App, result: rune::FileDialogFilesResult, _: &mut Tx| {
        if s.dialog != "sources:create" || serial != s.sources.serial {
            return;
        }
        match result {
            Ok(Some(paths)) if !paths.is_empty() => {
                let files = &mut s.sources.draft.files;
                if image {
                    files.clear();
                }
                files.retain(|path| !path.is_empty());
                files.extend(
                    paths
                        .into_iter()
                        .map(|path| path.to_string_lossy().into_owned()),
                );
            }
            Ok(_) => {}
            Err(error) => s.error(error.to_string()),
        }
    };
    if image {
        tx.open_file(options, move |s: &mut App, result, tx| {
            done(s, result.map(|file| file.map(|path| vec![path])), tx)
        });
    } else {
        tx.open_files(options, done);
    }
}

fn files(s: &App) -> El {
    let draft = &s.sources.draft;
    let single = draft.kind == "image";
    let local = engine::is_local() && !s.headless;
    let mut heading = row()
        .w_full()
        .h(28.0)
        .items_center()
        .gap(6.0)
        .child(kit::muted(if local {
            "File"
        } else {
            "Path on the engine"
        }))
        .child(el().grow(1.0));
    if !single {
        heading.push_child(kit::icon(
            "source:new:more-files",
            "plus",
            "Add another path",
            |s| s.sources.draft.files.push(String::new()),
        ));
    }
    if local {
        heading.push_child(
            row()
                .key("source:new:browse")
                .role("button")
                .label("Browse files")
                .h(26.0)
                .px(10.0)
                .center()
                .radius(5.0)
                .focusable(true)
                .tab_always(true)
                .press_on_return()
                .focus_ring(1.0, 0.0, kit::accent())
                .fill(kit::control())
                .hover_fill(kit::hover())
                .child(kit::label("Browse…"))
                .on_press(browse),
        );
    }
    let mut paths = col()
        .key("source:new:files")
        .w_full()
        .gap(4.0)
        .h((draft.files.len() as f32 * 34.0).min(136.0))
        .scroll(Default::default());
    for (i, path) in draft.files.iter().enumerate() {
        let mut line = row().w_full().h(30.0).gap(4.0).items_center().child(
            kit::field(
                format!("source:new:file:{i}"),
                path,
                "File path",
                move |s, value| {
                    if let Some(file) = s.sources.draft.files.get_mut(i) {
                        *file = value;
                    }
                },
            )
            .min_w(0.0)
            .grow(1.0),
        );
        if draft.files.len() > 1 {
            line.push_child(kit::icon(
                format!("source:new:remove-file:{i}"),
                "minus",
                "Remove file",
                move |s| {
                    let files = &mut s.sources.draft.files;
                    if files.len() > 1 && i < files.len() {
                        files.remove(i);
                    }
                },
            ));
        }
        paths.push_child(line);
    }
    col().w_full().gap(4.0).child(heading).child(paths)
}

fn video(kind: &str) -> bool {
    !matches!(
        kind,
        "application_audio" | "system_audio" | "microphone" | "tone"
    )
}

pub(super) fn form(s: &App) -> El {
    let d = &s.sources.draft;
    let kind = d.kind;
    let mut body = col().w_full().gap(10.0);
    if !matches!(kind, "existing" | "scene") {
        body.push_child(
            col().w_full().gap(5.0).child(kit::muted("Name")).child(
                kit::field("source:new:name", &d.name, "Source name", |s, v| {
                    s.sources.draft.name = v
                })
                .select_all_on_focus(true)
                .on_mount(|_: &mut App, tx| tx.focus("source:new:name", true))
                .on_submit(|s: &mut App, _| submit(s)),
            ),
        );
    }
    if is_choice(kind) {
        body.push_child(choose_input(s));
    } else if portal(kind) {
        body.push_child(
            kit::muted(if engine::is_local() {
                "Choose what to share in the desktop dialog after adding the source."
            } else {
                "Choose what to share on the engine’s desktop."
            })
            .wrap(),
        );
    } else if matches!(kind, "image" | "media" | "slideshow") {
        body.push_child(files(s));
    } else if matches!(kind, "text" | "browser" | "chat" | "color") {
        let (label, example) = match kind {
            "text" => ("Text", "Text"),
            "browser" => ("URL", "https://"),
            "chat" => ("Twitch channel", "twitch.tv/name"),
            _ => ("Color", "#rrggbb"),
        };
        body.push_child(
            col().w_full().gap(5.0).child(kit::muted(label)).child(
                kit::field("source:new:input", &d.input, example, |s, v| {
                    s.sources.draft.input = v
                })
                .on_submit(|s: &mut App, _| submit(s)),
            ),
        );
    }
    if video(kind) {
        body.push_child(kit::toggle(
            "source:new:visible",
            "Make source visible",
            d.visible,
            |s| {
                s.sources.draft.visible = !s.sources.draft.visible;
            },
        ));
    }
    let footer = row()
        .w_full()
        .items_center()
        .gap(8.0)
        .child(kit::quiet("source:new:back", "Back", |s| {
            begin(s, "sources:add", "")
        }))
        .child(el().grow(1.0))
        .child(kit::quiet("source:new:cancel", "Cancel", App::close_dialog))
        .child(kit::primary(
            "source:new:add",
            if s.sources.saving { "Adding…" } else { "Add" },
            submit,
        ));
    kit::sheet(
        title(kind),
        (s.width - 40.0).clamp(330.0, 444.0),
        body,
        footer,
    )
}

fn settings(s: &App) -> Result<Value, &'static str> {
    let d = &s.sources.draft;
    let input = d.input.trim();
    let settings = match d.kind {
        "window" if portal(d.kind) => json!({"app":d.name.trim()}),
        "display" if portal(d.kind) => json!({"display":"main"}),
        kind if is_choice(kind) => {
            let options = choices(s, kind);
            if matches!(kind, "application" | "window" | "application_audio")
                && options.is_empty()
                && !input.is_empty()
            {
                json!({"app":input})
            } else {
                picked(d, &options)
                    .cloned()
                    .ok_or("Choose an input from the list.")?
            }
        }
        "text" if !input.is_empty() => {
            json!({"text":d.input,"size":96,"weight":600,"color":"#eeeae2"})
        }
        "text" => return Err("Enter the text to show."),
        "browser" => {
            if !["https://", "http://", "file://"]
                .iter()
                .any(|prefix| input.starts_with(prefix) && input.len() > prefix.len())
            {
                return Err("Enter a full http, https or file URL.");
            }
            json!({"url":input})
        }
        "chat" => {
            if isocast_protocol::ChatSource::new(input).login().is_err() {
                return Err("Enter a Twitch channel, like twitch.tv/name.");
            }
            json!({"channel":input})
        }
        "color" => {
            if isocast_protocol::Color(input.into()).rgba().is_none() {
                return Err("Enter a color like #2e3338.");
            }
            json!({"color":input})
        }
        "image" | "slideshow" | "media" => {
            let files = d
                .files
                .iter()
                .map(|file| file.trim())
                .filter(|file| !file.is_empty())
                .collect::<Vec<_>>();
            let Some(first) = files.first() else {
                return Err("Choose a file.");
            };
            if d.kind == "image" {
                json!({"path":first})
            } else {
                json!({"files":files})
            }
        }
        "system_audio" | "test_pattern" | "tone" | "group" => json!({}),
        _ => return Err("Choose a source type."),
    };
    Ok(settings)
}

// Match the viewer's hit box to the native picture when its size is known.
// A device or file that hasn't opened yet can still fit itself as it starts.
fn native_size(s: &App, source: &Source) -> Option<(u32, u32)> {
    if let Some(run) = s.session.running.get(&source.id)
        && let Some(size) = run.width.zip(run.height).filter(|&(w, h)| w > 0 && h > 0)
    {
        return Some(size);
    }
    match &source.kind {
        SourceKind::Browser(v) => Some((v.width, v.height)),
        SourceKind::Chat(v) => Some((v.width, v.height)),
        SourceKind::TestPattern(v) => Some((v.width, v.height)),
        SourceKind::Camera(v) => v.width.zip(v.height),
        SourceKind::Image(v) => v.width.zip(v.height),
        SourceKind::Slideshow(v) => v.width.zip(v.height),
        SourceKind::Text(v) => v.width.zip(v.height),
        SourceKind::Color(v) => {
            let main = &s.session.setup.as_ref()?.canvas;
            Some(v.width.zip(v.height).unwrap_or((main.width, main.height)))
        }
        SourceKind::Display(v) if !portal("display") => {
            let d = s
                .session
                .devices
                .as_ref()?
                .displays
                .iter()
                .find(|d| d.id == v.display || (v.display == "main" && d.main))?;
            Some((d.width, d.height))
        }
        _ => None,
    }
}

fn place(item: &mut Value, setup: &Setup, size: Option<(u32, u32)>) {
    let (cw, ch) = (setup.canvas.width, setup.canvas.height);
    if let Some((width, height)) = size.filter(|&(w, h)| w > 0 && h > 0) {
        let x = ((cw as f64 - width as f64) / 2.).round() as i32;
        let y = ((ch as f64 - height as f64) / 2.).round() as i32;
        let scale = 1.0_f64
            .min(cw as f64 / width as f64)
            .min(ch as f64 / height as f64);
        item["rect"] = json!({"x":x,"y":y,"width":width,"height":height});
        item["fit"] = json!("none");
        item["style"] = json!({"transform":{"scale":scale}});
    } else {
        item["rect"] = json!({"x":0,"y":0,"width":cw,"height":ch});
        item["fit"] = json!("scale_down");
    }
}

fn submit(s: &mut App) {
    if s.sources.saving || !super::same_scene(s) {
        return;
    }
    let mut source = match settings(s) {
        Ok(config) => config,
        Err(message) => {
            s.error(message);
            return;
        }
    };
    let Some((setup, scene)) = current(s) else {
        return;
    };
    let draft = &s.sources.draft;
    let kind = draft.kind;
    let name = draft.name.trim();
    let existing = matches!(kind, "scene" | "existing");
    let mut item = json!({});
    let mut added = None;
    let mut audio = None;
    let mut size = None;
    if existing {
        item = source.take();
        let original = item["scene"]
            .as_str()
            .or(item["source"].as_str())
            .unwrap_or_default();
        if kind == "existing" {
            size = setup.source(original).and_then(|src| native_size(s, src));
        }
        // An explicit item id is only needed if this picture already has
        // a placement with that key somewhere in the scene.
        if items::item_keys(scene).contains(&original) {
            item["id"] = json!(model::new_id(original, items::taken(s)));
        }
    } else {
        if name.is_empty() {
            s.error("Enter a name.");
            return;
        }
        let id = model::new_id(name, items::taken(s));
        if kind == "group" {
            item["id"] = json!(id);
        } else {
            if setup.sources.iter().any(|v| model::source_name(v) == name) {
                s.error("A source already has that name.");
                return;
            }
            source["kind"] = json!(kind);
            source["id"] = json!(id);
            source["name"] = json!(name);
            let typed = match serde_json::from_value::<Source>(source.clone()) {
                Ok(value) => value,
                Err(error) => {
                    s.error(error.to_string());
                    return;
                }
            };
            if typed.kind.has_audio() {
                let mut mix = setup.recording.program.audio.clone();
                mix.push(id.clone());
                audio = Some(mix);
            }
            if typed.kind.has_video() {
                size = native_size(s, &typed);
                item["source"] = json!(id);
            }
            added = Some(id);
        }
    }
    let mut selection = None;
    let mut change = if existing || kind == "group" || item["source"].is_string() {
        if kind == "group" {
            item["rect"] = json!({"x":0,"y":0,"width":1,"height":1});
        } else {
            place(&mut item, setup, size);
        }
        if !draft.visible {
            item["visible"] = json!(false);
        }
        selection = item["id"]
            .as_str()
            .or(item["source"].as_str())
            .or(item["scene"].as_str())
            .map(str::to_owned);
        let Some(change) = items::append(s, "", item) else {
            return;
        };
        change
    } else {
        json!({})
    };
    if added.is_some() {
        change["sources"] = json!([source]);
    }
    if let Some(audio) = audio {
        change["recording"] = json!({"program":{"audio":audio}});
    }
    finish(s, change, selection, added);
}
