//! Templates (`template_list`, `template_apply`): a whole scene collection
//! made from this machine's devices and a few choices, in one call.
//!
//! There is one, `stream-starter`: Starting soon, Live, Camera, Be right
//! back and Ending, for streaming. It is laid out for the canvas's own size,
//! and again for the vertical and other canvases there are, on one grid per
//! shape. A device that isn't there never stops it: a screen or camera
//! becomes a plain placeholder, anything else is left out, and `missing`
//! says so.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::devices::{Devices, Permission};
use crate::init::{best_camera, find, list, unique_name};
use crate::layout::{Layout, LayoutDisplay, Length, Position, Sides};
use crate::library::{
    Collection, CollectionCanvas, CollectionIso, CollectionProgram, CollectionRecording,
    CollectionVertical,
};
use crate::*;

/// A template's id.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum TemplateId {
    /// Starting soon, Live (screen with camera), Camera, Be right back and
    /// Ending.
    #[default]
    #[serde(rename = "stream-starter")]
    StreamStarter,
}

impl TemplateId {
    pub const NAMES: &[&str] = &["stream-starter"];
}

/// The choices of `stream-starter`. All are optional: with none it uses the
/// main display, the best camera and the default microphone.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TemplateOptions {
    /// What the stream is about, shown under your handle in Starting soon, Be
    /// right back and Ending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Your name or handle, as viewers should read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    /// The channel's colour, `#rgb` or `#rrggbb`: it fills Starting soon, Be
    /// right back and Ending and the name plate, which are near-black
    /// without. The words on it are near-black or off-white, whichever reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent: Option<Color>,
    /// The display to show: "main" (if absent), or an id or name from
    /// `isocast devices`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<String>,
    /// The camera: an id, a name or part of one, or "none". The best real
    /// camera if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<String>,
    /// The microphone: "default" (if absent), an id, a name or part of one,
    /// or "none".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microphone: Option<String>,
    /// A Twitch channel whose chat to show, as in twitch.tv/NAME. No chat if
    /// absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<String>,
    /// A music file (absolute, or `~/...`) that loops in Starting soon, Be
    /// right back and Ending. No music if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub music: Option<String>,
    /// Count down this many minutes in Starting soon, from when it goes on
    /// air. No countdown if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub countdown_minutes: Option<u32>,
    /// A new collection's canvas size, both or neither; the current canvas's
    /// if absent, else 1920×1080. Not with `target: "merge"`, which uses the
    /// canvas there is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// A new collection's canvas height, with `width`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

/// Where `template_apply` puts a template.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TemplateTarget {
    /// A scene collection of its own; the current one isn't touched.
    #[default]
    NewCollection,
    /// The current collection: scenes and sources are added, and none there
    /// is changed or replaced.
    Merge,
}

/// Parameters of `template_apply`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TemplateApplyParams {
    pub template: TemplateId,
    #[serde(default)]
    pub options: TemplateOptions,
    #[serde(default)]
    pub target: TemplateTarget,
    /// The new collection's name; "Stream" if absent. Not with
    /// `target: "merge"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Switch to the new collection (refused while recording or streaming).
    /// If absent, only when no collection is in use yet. Not with
    /// `target: "merge"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch: Option<bool>,
    /// Change nothing; return the setup it would make.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

/// The templates there are.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Templates {
    pub templates: Vec<TemplateInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateInfo {
    pub id: TemplateId,
    pub name: String,
    pub description: String,
    /// The scenes it makes, in order.
    pub scenes: Vec<TemplateScene>,
    /// What `template_apply`'s `options` takes.
    pub options: Vec<TemplateOption>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateOption {
    pub name: String,
    pub description: String,
}

/// A scene a template made.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateScene {
    pub id: String,
    pub name: String,
    /// The items it holds, back to front, by id (a source's own if the item
    /// has none).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}

/// A source a template uses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateSource {
    pub id: String,
    pub kind: String,
    /// What it shows or plays, like the camera's name.
    pub what: String,
    /// The setup already had it (`merge` only).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub existing: bool,
}

/// Something a template would show but couldn't find or may not use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateMissing {
    /// The source it is for (`screen`, `camera`, `mic`, `desktop-audio`).
    pub source: String,
    pub why: String,
    /// A plain colour stands in for it; else it was left out.
    pub placeholder: bool,
}

/// An id or name `merge` changed because it was taken.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateRenamed {
    /// `scene` or `source`.
    pub what: String,
    /// The id in the template.
    pub from: String,
    /// Its id in the setup.
    pub to: String,
    /// Its label in the setup.
    pub name: String,
}

/// What `template_apply` made, or would make.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateApplied {
    pub template: TemplateId,
    pub target: TemplateTarget,
    /// False for a dry run.
    pub applied: bool,
    pub canvas: CollectionCanvas,
    pub scenes: Vec<TemplateScene>,
    pub sources: Vec<TemplateSource>,
    /// Devices it couldn't use, and what it did instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<TemplateMissing>,
    /// Ids and names that were taken (`merge` only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renamed: Vec<TemplateRenamed>,
    /// How it works and what to do next.
    pub notes: Vec<String>,
    /// Problems the setup would have; none normally.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<Issue>,
    /// The new collection's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    /// The live setup's revision, if this changed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// The whole setup, for a dry run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<Setup>,
}

/// Every template, with its options as the schema describes them.
pub fn templates() -> Templates {
    let schema = schemars::schema_for!(TemplateOptions);
    let properties = schema.get("properties").and_then(|p| p.as_object());
    let options = fields::names::<TemplateOptions>()
        .into_iter()
        .map(|name| TemplateOption {
            description: properties
                .and_then(|p| p.get(&name)?.get("description")?.as_str())
                .unwrap_or_default()
                .to_string(),
            name,
        })
        .collect();
    Templates {
        templates: vec![TemplateInfo {
            id: TemplateId::StreamStarter,
            name: "Stream starter".into(),
            description: "Everything a first stream needs: a starting screen, the screen with \
                          the camera, the camera alone, a break and an ending, with optional \
                          Twitch chat, music and countdown."
                .into(),
            scenes: SCENES
                .iter()
                .map(|(id, name)| TemplateScene {
                    id: (*id).into(),
                    name: (*name).into(),
                    items: Vec::new(),
                })
                .collect(),
            options,
        }],
    }
}

const STARTING: &str = "starting-soon";
const LIVE: &str = "live";
const CAMERA: &str = "camera";
const BREAK: &str = "be-right-back";
const ENDING: &str = "ending";

const SCENES: [(&str, &str); 5] = [
    (STARTING, "Starting soon"),
    (LIVE, "Live"),
    (CAMERA, "Camera"),
    (BREAK, "Be right back"),
    (ENDING, "Ending"),
];

/// The canvases a template is laid out on.
#[derive(Debug, Clone, PartialEq)]
pub struct Canvases {
    pub width: u32,
    pub height: u32,
    /// The vertical canvas and the others, by id.
    pub others: Vec<(CanvasId, u32, u32)>,
}

impl Canvases {
    /// The canvases of `setup`.
    pub fn of(setup: &Setup) -> Self {
        let vertical = setup
            .vertical
            .iter()
            .map(|v| (CanvasId::Vertical, v.width, v.height));
        let others = setup.canvases.iter().filter_map(|c| {
            let id = CanvasId::parse(c.id.as_deref()?).ok()?;
            Some((id, c.width, c.height))
        });
        Self {
            width: setup.canvas.width,
            height: setup.canvas.height,
            others: vertical.chain(others).collect(),
        }
    }
}

/// A template's scenes and sources, not yet in a setup.
#[derive(Debug, Clone, PartialEq)]
pub struct Built {
    pub sources: Vec<Source>,
    pub scenes: Vec<Scene>,
    /// What each source shows or plays, by id.
    what: Vec<(String, String)>,
    /// Video sources worth an ISO file: the real screen and camera.
    iso: Vec<String>,
    pub missing: Vec<TemplateMissing>,
    pub notes: Vec<String>,
}

// The look: flat fields of near-black and the channel's colour, and type in
// near-black or off-white.
const BACKGROUND: &str = "#121212";
const PLACEHOLDER: &str = "#262626";
const INK: &str = "#f2f2f2";

/// The chat's size and text on a 1920×1080 canvas. Every scene shows it in
/// this shape, so its text is only ever scaled down.
const CHAT: (f32, f32) = (560.0, 780.0);
const CHAT_TEXT: f32 = 40.0;
/// The narrowest it is shown, on a canvas whose short side is 1080: its text
/// is 28 pixels there, about 10 points on a phone.
const CHAT_LEAST: f32 = 392.0;

const SCOPED_AUDIO_SUFFIX: &str =
    "heard only in Live and Camera, never in Starting soon, Be right back or Ending.";

fn scoped_audio_note(scoped: &[&str]) -> Option<String> {
    let subject = match scoped {
        [] => return None,
        ["mic"] => "The microphone is",
        ["desktop-audio"] => "Desktop audio is",
        _ => "The microphone and desktop audio are",
    };
    Some(format!("{subject} {SCOPED_AUDIO_SUFFIX}"))
}

/// Make `stream-starter` from `devices` for `canvases`. Fails only for a
/// choice that can't be right (a bad colour, an empty channel), naming the
/// option; a device that isn't there is reported in `missing`.
pub fn build(
    devices: &Devices,
    options: &TemplateOptions,
    canvases: &Canvases,
) -> Result<Built, String> {
    let line = |field: &str, value: &Option<String>, most: usize| match value.as_deref() {
        None => Ok(None),
        Some(text) => {
            let text = text.trim();
            if text.contains(['\n', '\r']) || text.chars().count() > most {
                return Err(format!(
                    "options.{field}: give one line of at most {most} characters"
                ));
            }
            Ok((!text.is_empty()).then(|| text.to_string()))
        }
    };
    let mut made = Built {
        sources: Vec::new(),
        scenes: Vec::new(),
        what: Vec::new(),
        iso: Vec::new(),
        missing: Vec::new(),
        notes: Vec::new(),
    };
    let (accent, ink) = accent(options.accent.as_ref(), &mut made.notes)?;
    let screen_aspect = made.screen(devices, options.screen.as_deref());
    let camera = made.camera(devices, options.camera.as_deref());
    let mut talk = Vec::new();
    talk.extend(made.microphone(devices, options.microphone.as_deref()));
    talk.extend(made.desktop_audio(devices));
    let scoped: Vec<&str> = talk
        .iter()
        .map(String::as_str)
        .filter(|id| {
            made.sources
                .iter()
                .any(|s| s.id == *id && s.audio.follow_scene)
        })
        .collect();
    if let Some(note) = scoped_audio_note(&scoped) {
        made.notes.push(note);
    }

    // The chat is drawn at the main canvas's scale.
    let main = Frame::new(canvases.width, canvases.height);
    let chat = match options.chat.as_deref() {
        None => false,
        Some(channel) => {
            let (width, height) = main.chat();
            let chat = ChatSource {
                width: width as u32,
                height: height as u32,
                text_size: ((CHAT_TEXT * width / CHAT.0).round() as u32).max(8),
                ..ChatSource::new(channel)
            };
            let login = chat
                .login()
                .map_err(|problem| format!("options.chat: {problem}"))?;
            let others = canvases.others.iter();
            let frames: Vec<Frame> = std::iter::once(main)
                .chain(others.map(|(_, width, height)| Frame::new(*width, *height)))
                .collect();
            if frames.iter().any(|frame| frame.tall) {
                made.notes.push(
                    "The chat isn't in vertical layouts: phone apps draw their own over the \
                     picture."
                        .into(),
                );
            }
            let shown = frames.iter().any(|frame| !frame.tall);
            if shown {
                made.add(
                    "chat",
                    "Chat",
                    SourceKind::Chat(ChatSource {
                        channel: login.clone(),
                        ..chat
                    }),
                    format!("twitch.tv/{login}"),
                );
            }
            shown
        }
    };
    let music = match line("music", &options.music, 4096)? {
        None => false,
        Some(file) => {
            if !file.starts_with("~/") && !std::path::Path::new(&file).is_absolute() {
                return Err(format!(
                    "options.music: {file:?} must be an absolute path, or start with ~/"
                ));
            }
            made.notes.push(
                "The music loops in Starting soon, Be right back and Ending, at −12 dB; change \
                 it with the music source's `audio.gain_db`."
                    .into(),
            );
            let what = file.clone();
            let kind = SourceKind::Media(MediaSource {
                files: vec![file],
                repeat: true,
                speed: 1.0,
                restart_on_activate: true,
            });
            made.add("music", "Music", kind, what);
            let audio = &mut made.sources.last_mut().expect("just added").audio;
            audio.follow_scene = true;
            audio.gain_db = -12.0;
            // The chat says this stream is on Twitch, the only service that
            // takes a second audio track for its archive.
            audio.leave_out_of_vod = chat;
            made.notes.push(if chat {
                "The music is left out of the Twitch VOD; change it with the music source's \
                 `audio.leave_out_of_vod`."
                    .into()
            } else {
                "To keep the music out of a Twitch VOD, set the music source's \
                 `audio.leave_out_of_vod`."
                    .into()
            });
            true
        }
    };
    let countdown = match options.countdown_minutes {
        None => false,
        Some(minutes) => {
            if !(1..=600).contains(&minutes) {
                return Err("options.countdown_minutes: must be from 1 to 600".into());
            }
            let size = main.px(main.message_text());
            let kind = SourceKind::Text(TextSource {
                text: None,
                countdown_seconds: Some(minutes * 60),
                width: Some((size * 4.5).round() as u32),
                height: Some((size * COUNTDOWN_LINE).round() as u32),
                ..text("", size, 700, ink)
            });
            made.add("countdown", "Countdown", kind, format!("{minutes}:00"));
            made.notes.push(format!(
                "The countdown starts at {minutes}:00 each time Starting soon goes on air: \
                 switch to another scene and back to start it again."
            ));
            true
        }
    };

    let look = Look {
        title: line("title", &options.title, 120)?,
        handle: line("handle", &options.handle, 50)?,
        accent,
        ink,
        screen_aspect,
        camera,
        chat,
        countdown,
        hold_audio: if music { vec!["music".into()] } else { vec![] },
        talk,
    };
    for (id, name) in SCENES {
        let mut scene = Scene {
            id: id.into(),
            name: Some(name.into()),
            layout: None,
            items: look.items(id, main),
            transition: None,
            transition_from: Default::default(),
            vertical: None,
            canvases: Default::default(),
            filters: Vec::new(),
        };
        for (canvas, width, height) in &canvases.others {
            let items = look.items(id, Frame::new(*width, *height));
            scene.set_arrangement(
                *canvas,
                Some(SceneLayout {
                    layout: None,
                    items,
                }),
            );
        }
        made.scenes.push(scene);
    }
    Ok(made)
}

/// The accent to fill with, if one is given, and what reads on it: near-black
/// or off-white.
fn accent(
    given: Option<&Color>,
    notes: &mut Vec<String>,
) -> Result<(Option<String>, &'static str), String> {
    let Some(given) = given else {
        notes.push(
            "Starting soon, Be right back and Ending are near-black: `options.accent`, a colour \
             that suits the channel, fills them and makes them its own."
                .into(),
        );
        return Ok((None, INK));
    };
    let Some([r, g, b, _]) = given.rgba() else {
        return Err(format!(
            "options.accent: {:?} is not a colour; use #rgb or #rrggbb",
            given.0
        ));
    };
    let contrast = |ink: &str| {
        let [ir, ig, ib, _] = Color(ink.into()).rgba().expect("a colour");
        let (a, b) = (luminance([r, g, b]) + 0.05, luminance([ir, ig, ib]) + 0.05);
        a.max(b) / a.min(b)
    };
    let ink = if contrast(BACKGROUND) >= contrast(INK) {
        BACKGROUND
    } else {
        INK
    };
    let hex = [r, g, b].map(|c| format!("{:02x}", (c * 255.0).round() as u8));
    Ok((Some(format!("#{}", hex.concat())), ink))
}

/// WCAG's relative luminance of an sRGB colour.
fn luminance(color: [f32; 3]) -> f32 {
    let [r, g, b] = color.map(|c| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

impl Built {
    fn add(&mut self, id: &str, name: &str, kind: SourceKind, what: String) {
        self.sources.push(Source {
            id: id.into(),
            name: Some(name.into()),
            kind,
            audio: AudioSettings::default(),
            filters: Vec::new(),
            audio_filters: Vec::new(),
            encoder: SourceEncoder::default(),
            history_frames: 0,
            mouse_zoom: None,
            unknown: UnknownFields::new(),
        });
        self.what.push((id.into(), what));
    }

    /// Say `source` is missing; with `name`, a plain colour stands in.
    fn miss(&mut self, source: &str, name: Option<&str>, why: String) {
        if let Some(name) = name {
            let placeholder_for = match source {
                "screen" => Some(crate::PlaceholderFor::Screen),
                "camera" => Some(crate::PlaceholderFor::Camera),
                _ => None,
            };
            let kind = SourceKind::Color(ColorSource {
                color: Color(PLACEHOLDER.into()),
                width: None,
                height: None,
                placeholder_for,
            });
            self.add(source, name, kind, "a placeholder".into());
        }
        self.missing.push(TemplateMissing {
            source: source.into(),
            why,
            placeholder: name.is_some(),
        });
    }

    /// The screen, or a placeholder. Returns its shape, width over height.
    fn screen(&mut self, devices: &Devices, wanted: Option<&str>) -> f32 {
        let wide = 16.0 / 9.0;
        let displays = &devices.displays;
        let main = displays.iter().find(|d| d.main).or(displays.first());
        let (display, query) = match wanted {
            None | Some("main") => (main, "main".to_string()),
            Some(query) => {
                let found = find(displays, query, |d| (&d.id, &d.name));
                (found, found.map(|d| d.id.clone()).unwrap_or_default())
            }
        };
        let Some(display) = display else {
            let why = match wanted {
                Some(query) if query != "main" => format!(
                    "no display matches {query:?}; displays: {}",
                    list(displays.iter().map(|d| (&d.name, &d.id)))
                ),
                _ => "no display was found".into(),
            };
            self.miss("screen", Some("Screen"), why);
            return wide;
        };
        let allowed = matches!(
            devices.permissions.screen_recording,
            Permission::Granted | Permission::Unknown
        );
        if !allowed {
            self.miss(
                "screen",
                Some("Screen"),
                "screen recording isn't allowed yet; `isocast permissions` says where to allow \
                 it, then make the source a `display`"
                    .into(),
            );
            return wide;
        }
        let kind = SourceKind::Display(DisplaySource {
            display: query,
            cursor: true,
            hidden_apps: Vec::new(),
        });
        self.add("screen", "Screen", kind, display.name.clone());
        self.iso.push("screen".into());
        let pick = crate::platform_text::select_linux(
            "",
            "",
            "Choose what the screen shows with `isocast screen pick screen`.",
        );
        if !pick.is_empty() {
            self.notes.push(pick.into());
        }
        match (display.width, display.height) {
            (0, _) | (_, 0) => wide,
            (width, height) => (width as f32 / height as f32).clamp(0.4, 4.0),
        }
    }

    /// The camera, or a placeholder. Returns whether it is real.
    fn camera(&mut self, devices: &Devices, wanted: Option<&str>) -> bool {
        let cameras = &devices.cameras;
        let camera = match wanted {
            None => best_camera(cameras),
            Some("none") => None,
            Some(query) => find(cameras, query, |c| (&c.id, &c.name)),
        };
        let Some(camera) = camera else {
            let why = match wanted {
                Some("none") => "left out as asked".into(),
                Some(query) => format!(
                    "no camera matches {query:?}; cameras: {}",
                    list(cameras.iter().map(|c| (&c.name, &c.id)))
                ),
                None => "no camera was found".into(),
            };
            self.miss("camera", Some("Camera"), why);
            return false;
        };
        let permission = devices.permissions.camera;
        if !usable(permission) {
            self.miss(
                "camera",
                Some("Camera"),
                format!(
                    "camera access is {}; `isocast permissions` says where to allow it, then \
                     make the source a `camera`",
                    permission.label()
                ),
            );
            return false;
        }
        if camera.suspended {
            self.notes.push(format!(
                "{} shows no picture until it is available (a closed laptop's camera isn't), so \
                 it is left out of ISO recording; add \"camera\" to recording.iso.sources once it \
                 is available.",
                camera.name
            ));
        } else if permission == Permission::NotDetermined {
            self.notes.push(format!(
                "Camera access for {} isn't granted yet, so it is left out of ISO recording until \
                 you allow it; add \"camera\" to recording.iso.sources afterwards.",
                camera.name
            ));
        }
        let kind = SourceKind::Camera(CameraSource {
            device: unique_name(camera, cameras),
            device_name: (!camera.name.is_empty()).then(|| camera.name.clone()),
            device_model: (!camera.model.is_empty()).then(|| camera.model.clone()),
            width: None,
            height: None,
            fps: None,
            enabled: true,
            shutdown_when_hidden: false,
        });
        self.add("camera", "Camera", kind, camera.name.clone());
        if !camera.suspended && permission != Permission::NotDetermined {
            self.iso.push("camera".into());
        }
        true
    }

    fn microphone(&mut self, devices: &Devices, wanted: Option<&str>) -> Option<String> {
        let microphones = &devices.microphones;
        let (microphone, device) = match wanted {
            Some("none") => return None,
            None | Some("default") => (
                microphones.iter().find(|m| m.default),
                "default".to_string(),
            ),
            Some(query) => {
                let found = devices.find_microphone(query);
                let device = found.map(|found| {
                    let same = microphones.iter().filter(|m| m.name == found.name);
                    match same.count() {
                        1 if !devices.is_device_screen(&found.id) => found.name.clone(),
                        _ => found.id.clone(),
                    }
                });
                (found, device.unwrap_or_default())
            }
        };
        let Some(microphone) = microphone else {
            let why = match wanted {
                Some(query) if query != "default" => format!(
                    "no microphone matches {query:?}; microphones: {}",
                    list(microphones.iter().map(|m| (&m.name, &m.id)))
                ),
                _ => "no microphone was found".into(),
            };
            self.miss("mic", None, why);
            return None;
        };
        let permission = devices.permissions.microphone;
        if !usable(permission) {
            self.miss(
                "mic",
                None,
                format!(
                    "microphone access is {}; `isocast permissions` says where to allow it",
                    permission.label()
                ),
            );
            return None;
        }
        let what = if device == "default" {
            format!("{} (the system's default)", microphone.name)
        } else {
            microphone.name.clone()
        };
        let mut source = MicrophoneSource::new(device);
        if source.device != "default" {
            source.device_name = (!microphone.name.is_empty()).then(|| microphone.name.clone());
            source.device_model = (!microphone.model.is_empty()).then(|| microphone.model.clone());
        }
        self.add("mic", "Mic", SourceKind::Microphone(source), what);
        self.sources.last_mut()?.audio.follow_scene = true;
        Some("mic".into())
    }

    fn desktop_audio(&mut self, devices: &Devices) -> Option<String> {
        // System audio needs the permission screens do.
        let allowed = matches!(
            devices.permissions.screen_recording,
            Permission::Granted | Permission::Unknown
        );
        if !allowed {
            self.miss(
                "desktop-audio",
                None,
                "it needs the same permission as the screen".into(),
            );
            return None;
        }
        let kind = SourceKind::SystemAudio(SystemAudioSource::default());
        let what = format!("what this {} plays", crate::platform_text::MACHINE);
        self.add("desktop-audio", "Desktop audio", kind, what);
        self.sources.last_mut()?.audio.follow_scene = true;
        Some("desktop-audio".into())
    }

    /// Its audio sources, for `recording.program.audio`.
    fn audio(&self) -> Vec<String> {
        let audio = self.sources.iter().filter(|s| s.kind.has_audio());
        audio.map(|s| s.id.clone()).collect()
    }

    fn what(&self, id: &str) -> String {
        let found = self.what.iter().find(|(source, _)| source == id);
        found.map(|(_, what)| what.clone()).unwrap_or_default()
    }

    /// Its sources, as a result lists them.
    pub fn source_list(&self) -> Vec<TemplateSource> {
        let source = |s: &Source| TemplateSource {
            id: s.id.clone(),
            kind: s.kind.label().into(),
            what: self.what(&s.id),
            existing: false,
        };
        self.sources.iter().map(source).collect()
    }

    /// Its scenes, as a result lists them.
    pub fn scene_list(&self) -> Vec<TemplateScene> {
        let scene = |s: &Scene| TemplateScene {
            id: s.id.clone(),
            name: s.name.clone().unwrap_or_else(|| s.id.clone()),
            items: s
                .items
                .iter()
                .filter_map(|item| item.key().map(str::to_string))
                .collect(),
        };
        self.scenes.iter().map(scene).collect()
    }

    /// A scene collection named `name` of it, with `like`'s other canvases.
    pub fn into_collection(
        self,
        name: &str,
        canvases: &Canvases,
        like: Option<&Setup>,
    ) -> Collection {
        let part = |canvas: &VerticalCanvas| CollectionVertical {
            id: canvas.id.clone(),
            name: canvas.name.clone(),
            width: canvas.width,
            height: canvas.height,
            follow_main: canvas.follow_main,
        };
        let mics: Vec<String> = self
            .sources
            .iter()
            .filter(|s| matches!(s.kind, SourceKind::Microphone(_)))
            .map(|s| s.id.clone())
            .collect();
        Collection {
            recording: CollectionRecording {
                program: CollectionProgram {
                    audio: self.audio(),
                },
                iso: CollectionIso {
                    sources: self.iso,
                    audio: Some(mics),
                    source_audio: Default::default(),
                },
            },
            sources: self.sources,
            scenes: self.scenes,
            vertical: like.and_then(|s| s.vertical.as_ref()).map(part),
            canvases: like
                .map(|s| s.canvases.iter().map(part).collect())
                .unwrap_or_default(),
            ..Collection::blank(name, canvases.width, canvases.height)
        }
    }
}

/// Whether a device may be opened, or macOS will ask when it is.
fn usable(permission: Permission) -> bool {
    matches!(
        permission,
        Permission::Granted | Permission::NotDetermined | Permission::Unknown
    )
}
/// A canvas's scale and shape. Sizes are designed at 1920×1080, or
/// 1080×1920 for a tall canvas, and drawn as large as fits.
#[derive(Debug, Clone, Copy)]
struct Frame {
    width: f32,
    height: f32,
    tall: bool,
    scale: f32,
}

impl Frame {
    fn new(width: u32, height: u32) -> Self {
        let (width, height) = (width as f32, height as f32);
        let tall = width < height * 0.9;
        let (w, h) = if tall {
            (1080.0, 1920.0)
        } else {
            (1920.0, 1080.0)
        };
        Self {
            width,
            height,
            tall,
            scale: (width / w).min(height / h),
        }
    }

    /// A designed size in this canvas's pixels.
    fn px(&self, size: f32) -> f32 {
        (size * self.scale).round()
    }

    /// The size of a holding scene's words: "Thanks for" fills the line.
    fn message_text(&self) -> f32 {
        if self.tall { 164.0 } else { 220.0 }
    }

    /// The narrowest the chat reads on a phone.
    fn chat_least(&self) -> f32 {
        (CHAT_LEAST * self.width.min(self.height) / 1080.0).round()
    }

    /// The chat at its designed size, or as large as it must be to read.
    fn chat(&self) -> (f32, f32) {
        let width = self.px(CHAT.0).max(self.chat_least());
        (width, (width * CHAT.1 / CHAT.0).round())
    }
}

/// What phone apps draw over a tall picture, at 1080×1920: their bars at the
/// top, captions, comments and gifts at the bottom, buttons down the right
/// (the widest of TikTok's, Shorts' and Reels' own guides). Words, faces and
/// the screen keep clear of them.
const PHONE_TOP: f32 = 270.0;
const PHONE_BOTTOM: f32 = 670.0;
const PHONE_RIGHT: f32 = 130.0;

/// A box in canvas pixels.
#[derive(Debug, Clone, Copy)]
struct Area {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

impl Area {
    fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    fn right(&self) -> f32 {
        self.x + self.width
    }

    fn bottom(&self) -> f32 {
        self.y + self.height
    }

    fn rect(&self) -> Rect {
        let (x, y) = (self.x.round(), self.y.round());
        Rect {
            x: x as i32,
            y: y as i32,
            width: (self.right().round() - x).max(1.0) as u32,
            height: (self.bottom().round() - y).max(1.0) as u32,
        }
    }

    /// The largest box of shape `aspect` (width over height) that fits,
    /// against its left and top.
    fn fit(&self, aspect: f32) -> Self {
        let width = self.width.min(self.height * aspect);
        Self::new(self.x, self.y, width, width / aspect)
    }
}

/// The words of a holding scene, on the lines they are drawn. A countdown is
/// the second line.
fn message(scene: &str, countdown: bool) -> &'static [&'static str] {
    match scene {
        STARTING if countdown => &["Starting in"],
        STARTING => &["Starting", "soon"],
        BREAK => &["Be right", "back"],
        _ => &["Thanks for", "watching"],
    }
}

/// A message of two lines is set tight, with padding for what hangs below its
/// last line; one line above a countdown has that room in its line.
const MESSAGE_LINE: f32 = 1.18;
const TIGHT_LINE: f32 = 1.0;
const TIGHT_PAD: f32 = 32.0;
const COUNTDOWN_LINE: f32 = 1.15;
/// The handle and title of the holding scenes, and the name on the camera.
/// With the words' own size, the only two there are; the countdown is as
/// large as the words.
const LABEL_TEXT: f32 = 56.0;
const LABEL_LINE: f32 = 1.2;
/// How far apart pictures sit.
const GAP: f32 = 24.0;

/// Everything the scenes show.
struct Look {
    title: Option<String>,
    handle: Option<String>,
    accent: Option<String>,
    /// What reads on the accent, or on near-black without one.
    ink: &'static str,
    /// The screen's width over its height.
    screen_aspect: f32,
    /// There is a real camera (else a placeholder).
    camera: bool,
    chat: bool,
    countdown: bool,
    /// Audio heard in the holding scenes, and while live.
    hold_audio: Vec<String>,
    talk: Vec<String>,
}

impl Look {
    /// Scene `id`'s items on `frame`, back to front.
    fn items(&self, id: &str, frame: Frame) -> Vec<SceneItem> {
        let mut items = Vec::new();
        let ground = match &self.accent {
            Some(accent) if !matches!(id, LIVE | CAMERA) => accent,
            _ => BACKGROUND,
        };
        let whole = Area::new(0.0, 0.0, frame.width, frame.height);
        items.push(SceneItem {
            locked: true,
            ..field("background", whole, ground)
        });
        let audio = match id {
            LIVE if frame.tall => {
                self.live_tall(frame, &mut items);
                &self.talk
            }
            LIVE => {
                self.live_wide(frame, &mut items);
                &self.talk
            }
            CAMERA => {
                self.camera_alone(frame, &mut items);
                &self.talk
            }
            _ => {
                self.holding(id, frame, &mut items);
                &self.hold_audio
            }
        };
        // Items that are only heard. A media file may have a picture, so its
        // item needs a place; it is drawn invisibly.
        items.extend(audio.iter().map(|source| {
            let mut item = item(Area::new(0.0, 0.0, 16.0, 16.0));
            item.source = Some(source.clone());
            if source == "music" {
                item.style.opacity = 0.0;
            } else {
                item.rect = None;
            }
            item
        }));
        items
    }

    /// Starting soon, Be right back and Ending: who and what at the top, the
    /// scene's words large at the bottom, all on the channel's colour, and
    /// the chat beside them on near-black, where its names' colours read.
    fn holding(&self, id: &str, frame: Frame, items: &mut Vec<SceneItem>) {
        let px = |size| frame.px(size);
        let (side, right, top, bottom) = if frame.tall {
            let bottom = frame.height - px(PHONE_BOTTOM);
            (px(72.0), px(PHONE_RIGHT), px(PHONE_TOP), bottom)
        } else {
            (px(64.0), px(64.0), px(56.0), frame.height - px(40.0))
        };
        let mut width = frame.width - side - right;
        if self.chat && !frame.tall {
            let margin = px(48.0);
            let w = px(488.0).max(frame.chat_least());
            let h = (w * CHAT.1 / CHAT.0).round();
            let column = w + 2.0 * margin;
            width -= column;
            if self.accent.is_some() {
                let panel = Area::new(frame.width - column, 0.0, column, frame.height);
                items.push(field("chat-panel", panel, BACKGROUND));
            }
            let (x, y) = (frame.width - margin - w, frame.height - px(64.0) - h);
            items.push(chat(Area::new(x, y, w, h), Align::BottomRight));
        }

        let mut y = top;
        let label = px(LABEL_TEXT);
        if let Some(handle) = &self.handle {
            let area = Area::new(side, y, width, (label * LABEL_LINE).round());
            items.push(words(
                "handle",
                handle,
                area,
                Align::TopLeft,
                label,
                700,
                self.ink,
            ));
            y = area.bottom();
        }
        if let Some(title) = &self.title {
            let area = Area::new(side, y, width, (label * LABEL_LINE * 3.0).round());
            items.push(words(
                "title",
                title,
                area,
                Align::TopLeft,
                label,
                700,
                self.ink,
            ));
        }

        let size = px(frame.message_text());
        let countdown = self.countdown && id == STARTING;
        let lines = message(id, countdown);
        let (line_height, pad) = if countdown {
            (MESSAGE_LINE, 0.0)
        } else {
            (TIGHT_LINE, px(TIGHT_PAD))
        };
        let line = (size * line_height).round();
        let area = Area::new(
            side - pad,
            bottom - 2.0 * line - pad,
            width + 2.0 * pad,
            line * lines.len() as f32 + 2.0 * pad,
        );
        let mut big = words(
            "message",
            &lines.join("\n"),
            area,
            Align::BottomLeft,
            size,
            700,
            self.ink,
        );
        if let Some(Content {
            kind: ContentKind::Text(text),
            ..
        }) = &mut big.content
        {
            text.line_height = line_height;
            text.padding = pad as u32;
            text.wrap_width = None;
        }
        items.push(big);
        if countdown {
            let (w, h) = ((size * 4.5).round(), (size * COUNTDOWN_LINE).round());
            let area = Area::new(side, area.bottom(), w.min(width), h);
            items.push(SceneItem {
                source: Some("countdown".into()),
                fit: Fit::Contain,
                align: Align::Left,
                ..item(area)
            });
        }
    }

    /// The screen as large as it goes. With chat, the camera and the chat
    /// share a column beside it; without, the camera sits in its corner.
    fn live_wide(&self, frame: Frame, items: &mut Vec<SceneItem>) {
        let px = |size| frame.px(size);
        let (margin, gap) = (px(48.0), px(GAP));
        if !self.chat {
            let full = Area::new(0.0, 0.0, frame.width, frame.height);
            items.push(SceneItem {
                source: Some("screen".into()),
                fit: Fit::Contain,
                scale_filter: ScaleFilter::Area,
                ..item(full)
            });
            let (w, h) = (px(480.0), px(270.0));
            let corner = Area::new(frame.width - margin - w, frame.height - margin - h, w, h);
            items.push(self.camera_box(corner));
            return;
        }
        let room = frame.width - 2.0 * margin - gap;
        let tall = frame.height - 2.0 * margin;
        let column = (room - tall * self.screen_aspect).clamp(frame.chat_least(), frame.chat().0);
        let screen = Area::new(margin, 0.0, room - column, tall).fit(self.screen_aspect);
        let screen = Area {
            y: ((frame.height - screen.height) / 2.0).round(),
            ..screen
        };
        items.push(SceneItem {
            source: Some("screen".into()),
            fit: Fit::Contain,
            scale_filter: ScaleFilter::Area,
            ..item(screen)
        });
        let left = frame.width - margin - column;
        let camera = Area::new(left, screen.y, column, (column * 9.0 / 16.0).round());
        items.push(self.camera_box(camera));
        let from = if self.camera {
            camera.bottom() + gap
        } else {
            screen.y
        };
        // A short screen (an ultrawide, or a squarer canvas) leaves the chat
        // room below it.
        let least = (frame.chat_least() * CHAT.1 / CHAT.0).round();
        let bottom = screen
            .bottom()
            .max((from + least).min(frame.height - margin));
        let area = Area::new(left, from, column, bottom - from);
        let shown = area.fit(CHAT.0 / CHAT.1);
        items.push(chat(
            Area {
                y: bottom - shown.height,
                ..shown
            },
            Align::BottomLeft,
        ));
    }

    /// The screen under phone apps' top bars, and the camera from there to the
    /// bottom edge: a face sits in a picture's upper half, above what the apps
    /// draw at the bottom, their own chat included.
    fn live_tall(&self, frame: Frame, items: &mut Vec<SceneItem>) {
        let (top, bottom) = (frame.px(PHONE_TOP), frame.height - frame.px(PHONE_BOTTOM));
        let most = if self.camera {
            frame.px(640.0)
        } else {
            bottom - top
        };
        let mut screen = Area::new(0.0, top, frame.width, most).fit(self.screen_aspect);
        screen.x = ((frame.width - screen.width) / 2.0).round();
        if !self.camera {
            screen.y = (top + (most - screen.height) / 2.0).round();
        }
        items.push(SceneItem {
            source: Some("screen".into()),
            fit: Fit::Contain,
            scale_filter: ScaleFilter::Area,
            ..item(screen)
        });
        let from = screen.bottom().round();
        let camera = Area::new(0.0, from, frame.width, frame.height - from);
        items.push(self.camera_box(camera));
    }

    /// The camera filling the canvas, with a name plate and the chat.
    fn camera_alone(&self, frame: Frame, items: &mut Vec<SceneItem>) {
        let px = |size| frame.px(size);
        let margin = px(48.0);
        items.push(SceneItem {
            source: Some("camera".into()),
            fit: Fit::Cover,
            ..item(Area::new(0.0, 0.0, frame.width, frame.height))
        });
        if self.chat && !frame.tall {
            let w = px(CHAT.0 * 0.8).max(frame.chat_least());
            let h = (w * CHAT.1 / CHAT.0).round();
            let (x, y) = (frame.width - margin - w, frame.height - margin - h);
            items.push(chat(Area::new(x, y, w, h), Align::BottomLeft));
        }
        // Phone apps show the name and the title themselves.
        if frame.tall {
            return;
        }
        let Some(handle) = &self.handle else {
            return;
        };
        let pad = Sides::Pair([Length::Px(px(16.0)), Length::Px(px(28.0))]);
        let name = text(handle, px(LABEL_TEXT), 700, self.ink);
        items.push(SceneItem {
            rect: None,
            layout: Some(Layout {
                position: Some(Position::Absolute),
                left: Some(Length::Px(margin)),
                bottom: Some(Length::Px(margin)),
                max_width: Some(Length::Px((frame.width * 0.62).round())),
                display: Some(LayoutDisplay::Flex),
                padding: Some(pad),
                ..Layout::default()
            }),
            children: vec![SceneItem {
                id: Some("handle".into()),
                content: Some(Content::text(name)),
                rect: None,
                layout: Some(Layout::default()),
                fit: Fit::ScaleDown,
                align: Align::Left,
                ..item(Area::new(0.0, 0.0, 1.0, 1.0))
            }],
            ..field(
                "name-plate",
                Area::new(0.0, 0.0, 1.0, 1.0),
                self.accent.as_deref().unwrap_or(BACKGROUND),
            )
        });
    }

    /// The camera cropped to `area`; hidden while it is a placeholder.
    fn camera_box(&self, area: Area) -> SceneItem {
        SceneItem {
            source: Some("camera".into()),
            fit: Fit::Cover,
            scale_filter: ScaleFilter::Area,
            visible: self.camera,
            ..item(area)
        }
    }
}

/// A plain box of one colour.
fn field(id: &str, area: Area, color: &str) -> SceneItem {
    SceneItem {
        id: Some(id.into()),
        style: Style {
            background: Some(Color(color.into())),
            ..Style::default()
        },
        ..item(area)
    }
}

fn chat(area: Area, align: Align) -> SceneItem {
    SceneItem {
        source: Some("chat".into()),
        fit: Fit::Contain,
        align,
        scale_filter: ScaleFilter::Area,
        ..item(area)
    }
}

/// Text wrapped at `area`'s width against one of its corners, and shrunk
/// if it still doesn't fit.
fn words(
    id: &str,
    words: &str,
    area: Area,
    align: Align,
    size: f32,
    weight: u16,
    color: &str,
) -> SceneItem {
    SceneItem {
        id: Some(id.into()),
        content: Some(Content::text(TextSource {
            wrap_width: Some(area.width as u32),
            ..text(words, size, weight, color)
        })),
        fit: Fit::ScaleDown,
        align,
        ..item(area)
    }
}

fn text(words: &str, size: f32, weight: u16, color: &str) -> TextSource {
    TextSource {
        text: Some(words.into()),
        file: None,
        data: None,
        countdown_seconds: None,
        font: "Helvetica Neue".into(),
        size,
        weight,
        italic: false,
        color: Color(color.into()),
        outline: None,
        shadow: None,
        background: None,
        align: TextAlign::Left,
        wrap_width: None,
        padding: 0,
        line_height: LABEL_LINE,
        width: None,
        height: None,
    }
}

fn item(area: Area) -> SceneItem {
    SceneItem {
        id: None,
        source: None,
        scene: None,
        content: None,
        rect: Some(area.rect()),
        layout: None,
        crop: Crop::default(),
        fit: Fit::Legacy,
        align: Align::Center,
        scale_filter: ScaleFilter::Bilinear,
        blend: Blend::Normal,
        visible: true,
        locked: false,
        show_transition: None,
        hide_transition: None,
        animations: Vec::new(),
        animate_changes: None,
        enter: None,
        exit: None,
        temporal: None,
        style: Style::default(),
        children: Vec::new(),
    }
}

/// What [`merge`] made.
#[derive(Debug, Clone, PartialEq)]
pub struct Merged {
    pub setup: Setup,
    pub sources: Vec<TemplateSource>,
    pub scenes: Vec<TemplateScene>,
    pub renamed: Vec<TemplateRenamed>,
    pub notes: Vec<String>,
}

/// Add `made` to `setup`, changing nothing already in it. A device the
/// setup already captures is used as it is rather than captured twice;
/// anything else whose id is taken gets a free one.
pub fn merge(setup: &Setup, made: Built, devices: &Devices) -> Merged {
    let mut merged = setup.clone();
    let mut sources = made.source_list();
    let mut notes: Vec<String> = made
        .notes
        .into_iter()
        .filter(|note| !note.ends_with(SCOPED_AUDIO_SUFFIX))
        .collect();
    let mut warnings = Vec::new();
    let mut scoped: Vec<&'static str> = Vec::new();
    let mut renamed = Vec::new();
    // The template's source ids and what they are in the setup.
    let mut ids: Vec<(String, String)> = Vec::new();
    let reserved: Vec<String> = made.sources.iter().map(|s| s.id.clone()).collect();
    for (source, listed) in made.sources.into_iter().zip(&mut sources) {
        let from = source.id.clone();
        let talk_role = match from.as_str() {
            "mic" => Some("mic"),
            "desktop-audio" => Some("desktop-audio"),
            _ => None,
        };
        if let Some(have) = setup
            .sources
            .iter()
            .find(|s| same_input(&s.kind, &source.kind, devices))
        {
            if have.audio.follow_scene {
                scoped.extend(talk_role);
            }
            if source.audio.follow_scene && !have.audio.follow_scene {
                warnings.push(format!(
                    "Warning: {:?} is the setup's own source with `audio.follow_scene` off, so it \
                     stays live in every scene, including Starting soon, Be right back and \
                     Ending; set its `audio.follow_scene` to true to hear it only where a scene \
                     lists it.",
                    have.id
                ));
            }
            if have.kind.has_audio() && !merged.recording.program.audio.contains(&have.id) {
                warnings.push(format!(
                    "Warning: {:?} is reused from the setup and is not in \
                     `recording.program.audio`, so it will not be in the program mix until you \
                     add it there.",
                    have.id
                ));
            }
            listed.id = have.id.clone();
            listed.existing = true;
            ids.push((from, have.id.clone()));
            continue;
        }
        if source.audio.follow_scene {
            scoped.extend(talk_role);
        }
        let taken = |id: &str| {
            merged.source(id).is_some() || (id != from && reserved.iter().any(|other| other == id))
        };
        let id = free(&from, "-", taken);
        let label = source.name.clone().unwrap_or_else(|| from.clone());
        let name = free(&label, " ", |name| {
            let names = merged.sources.iter();
            names
                .map(|s| s.name.as_deref().unwrap_or(&s.id))
                .any(|n| n == name)
        });
        if id != from || name != label {
            renamed.push(TemplateRenamed {
                what: "source".into(),
                from: from.clone(),
                to: id.clone(),
                name: name.clone(),
            });
        }
        listed.id = id.clone();
        if source.kind.has_audio() && !merged.recording.program.audio.contains(&id) {
            merged.recording.program.audio.push(id.clone());
        }
        ids.push((from, id.clone()));
        merged.sources.push(Source {
            id,
            name: Some(name),
            ..source
        });
    }
    if let Some(note) = scoped_audio_note(&scoped) {
        notes.push(note);
    }
    notes.extend(warnings);

    let first = merged.scenes.len();
    let reserved: Vec<String> = made.scenes.iter().map(|s| s.id.clone()).collect();
    for mut scene in made.scenes {
        let from = scene.id.clone();
        let taken = |id: &str| {
            merged.scenes.iter().any(|s| s.id == id)
                || (id != from && reserved.iter().any(|other| other == id))
        };
        scene.id = free(&from, "-", taken);
        let label = scene.name.clone().unwrap_or_else(|| from.clone());
        let name = free(&label, " ", |name| {
            let names = merged.scenes.iter();
            names
                .map(|s| s.name.as_deref().unwrap_or(&s.id))
                .any(|n| n == name)
        });
        if scene.id != from || name != label {
            renamed.push(TemplateRenamed {
                what: "scene".into(),
                from,
                to: scene.id.clone(),
                name: name.clone(),
            });
        }
        scene.name = Some(name);
        let others = scene.vertical.iter_mut().chain(scene.canvases.values_mut());
        for items in std::iter::once(&mut scene.items).chain(others.map(|o| &mut o.items)) {
            for item in items {
                if let Some(source) = &mut item.source
                    && let Some((_, id)) = ids.iter().find(|(from, _)| from == source)
                {
                    source.clone_from(id);
                }
            }
        }
        merged.scenes.push(scene);
    }
    let scenes = merged.scenes[first..]
        .iter()
        .map(|scene| TemplateScene {
            id: scene.id.clone(),
            name: scene.name.clone().unwrap_or_default(),
            items: scene
                .items
                .iter()
                .filter_map(|item| item.key().map(str::to_string))
                .collect(),
        })
        .collect();
    Merged {
        setup: merged,
        sources,
        scenes,
        renamed,
        notes,
    }
}

/// `base`, or `base` with the first number after it that isn't taken.
fn free(base: &str, between: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(base) {
        return base.into();
    }
    (2..)
        .map(|n| format!("{base}{between}{n}"))
        .find(|name| !taken(name))
        .expect("numbers don't run out")
}

/// Whether two sources capture the same device, or show the same chat or
/// file, so one is enough.
fn same_input(a: &SourceKind, b: &SourceKind, devices: &Devices) -> bool {
    use SourceKind::*;
    let display = |query: &str| match query {
        "main" => devices.displays.iter().find(|d| d.main),
        query => find(&devices.displays, query, |d| (&d.id, &d.name)),
    };
    let camera = |query: &str| find(&devices.cameras, query, |c| (&c.id, &c.name));
    let microphone = |query: &str| match query {
        "default" => devices.microphones.iter().find(|m| m.default),
        query => devices.find_microphone(query),
    };
    match (a, b) {
        (Display(a), Display(b)) => {
            a.display == b.display
                || display(&a.display)
                    .zip(display(&b.display))
                    .is_some_and(|(a, b)| a.id == b.id)
        }
        (Camera(a), Camera(b)) => {
            a.device == b.device
                || camera(&a.device)
                    .zip(camera(&b.device))
                    .is_some_and(|(a, b)| a.id == b.id)
        }
        (Microphone(a), Microphone(b)) => {
            a.device == b.device
                || microphone(&a.device)
                    .zip(microphone(&b.device))
                    .is_some_and(|(a, b)| a.id == b.id)
        }
        (SystemAudio(_), SystemAudio(_)) => true,
        (Chat(a), Chat(b)) => a.service == b.service && a.login().ok() == b.login().ok(),
        _ => false,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::{Camera, CameraKind, Display, Microphone, Permissions};
    use crate::library::Profile;

    fn devices() -> Devices {
        Devices {
            displays: vec![Display {
                id: "D1".into(),
                name: "Studio Display".into(),
                main: true,
                built_in: false,
                width: 5120,
                height: 2880,
                refresh_rate: 60.0,
            }],
            windows: Vec::new(),
            cameras: vec![Camera {
                id: "C1".into(),
                name: "Desk Camera".into(),
                model: String::new(),
                manufacturer: String::new(),
                kind: CameraKind::External,
                formats: Vec::new(),
                suspended: false,
            }],
            microphones: vec![Microphone {
                id: "M1".into(),
                name: "Desk Microphone".into(),
                model: String::new(),
                manufacturer: String::new(),
                default: true,
                sample_rates: vec![48000.0],
                channels: 1,
                channel_names: Vec::new(),
            }],
            audio_outputs: Vec::new(),
            audio_apps: Vec::new(),
            apps: Vec::new(),
            permissions: Permissions {
                screen_recording: Permission::Granted,
                camera: Permission::Granted,
                microphone: Permission::Granted,
                system_audio: Permission::Granted,
            },
            notes: Vec::new(),
        }
    }

    fn everything() -> TemplateOptions {
        TemplateOptions {
            title: Some("Writing a compiler from scratch, live, with a very long title".into()),
            handle: Some("@someone".into()),
            chat: Some("https://twitch.tv/Someone".into()),
            music: Some("~/song.m4a".into()),
            countdown_minutes: Some(5),
            accent: Some(Color("#6cc24a".into())),
            ..TemplateOptions::default()
        }
    }

    fn canvases(width: u32, height: u32) -> Canvases {
        Canvases {
            width,
            height,
            others: vec![
                (CanvasId::Vertical, 1080, 1920),
                (CanvasId::parse("square").unwrap(), 1080, 1080),
            ],
        }
    }

    /// A setup with these canvases and nothing else.
    fn bare(canvases: &Canvases) -> Setup {
        let mut setup = Setup::from_parts(
            Collection::blank("Mine", canvases.width, canvases.height),
            Profile::starter("Default"),
        );
        for (id, width, height) in &canvases.others {
            let canvas = VerticalCanvas {
                width: *width,
                height: *height,
                ..VerticalCanvas::default()
            };
            if id.is_vertical() {
                setup.vertical = Some(canvas);
            } else {
                setup.canvases.push(VerticalCanvas {
                    id: Some(id.as_str().into()),
                    ..canvas
                });
            }
        }
        setup
    }

    fn setup(options: &TemplateOptions, devices: &Devices, canvases: &Canvases) -> Setup {
        let made = build(devices, options, canvases).unwrap();
        let like = bare(canvases);
        let collection = made.into_collection("Stream", canvases, Some(&like));
        Setup::from_parts(collection, like.into_parts("Default").1)
    }

    fn ids(setup: &Setup) -> Vec<&str> {
        setup.scenes.iter().map(|s| s.id.as_str()).collect()
    }

    /// Where a scene's items are on a canvas, by what they are called.
    fn boxes(items: &[SceneItem]) -> Vec<(&str, Rect)> {
        let visible = items
            .iter()
            .filter(|item| item.visible && item.style.opacity > 0.0);
        visible
            .filter_map(|item| Some((item.key()?, item.rect?)))
            .collect()
    }

    fn overlap(a: &Rect, b: &Rect) -> bool {
        let (ar, ab) = (a.x + a.width as i32, a.y + a.height as i32);
        let (br, bb) = (b.x + b.width as i32, b.y + b.height as i32);
        a.x < br && b.x < ar && a.y < bb && b.y < ab
    }

    #[test]
    fn every_size_and_choice_makes_a_valid_setup_that_stays_on_its_canvas() {
        let only = |change: fn(&mut TemplateOptions)| {
            let mut options = TemplateOptions::default();
            change(&mut options);
            options
        };
        let choices = [
            TemplateOptions::default(),
            everything(),
            only(|o| o.chat = Some("someone".into())),
            only(|o| o.title = Some("Only a title".into())),
            TemplateOptions {
                camera: Some("none".into()),
                ..everything()
            },
        ];
        for (width, height) in [
            (1920, 1080),
            (2560, 1440),
            (3840, 2160),
            (1280, 720),
            (1440, 1080),
            (3440, 1440),
            (1080, 1920),
        ] {
            let canvases = canvases(width, height);
            for options in &choices {
                let setup = setup(options, &devices(), &canvases);
                assert_eq!(setup.validate(), [], "{width}×{height} {options:?}");
                assert_eq!(
                    ids(&setup),
                    ["starting-soon", "live", "camera", "be-right-back", "ending"]
                );
                let text = setup.to_toml().unwrap();
                assert_eq!(Setup::from_toml(&text).unwrap(), setup);
                for scene in &setup.scenes {
                    let vertical = &scene.vertical.as_ref().unwrap().items;
                    let square = &scene.canvases["square"].items;
                    for (items, w, h) in [
                        (&scene.items, width, height),
                        (vertical, 1080, 1920),
                        (square, 1080, 1080),
                    ] {
                        let at = format!("{} on {w}×{h}: {options:?}", scene.id);
                        let boxes = boxes(items);
                        for (name, r) in &boxes {
                            assert!(
                                r.x >= 0
                                    && r.y >= 0
                                    && r.x + r.width as i32 <= w as i32
                                    && r.y + r.height as i32 <= h as i32,
                                "{name} leaves the canvas in {at}: {r:?}"
                            );
                        }
                        // Words, chat and pictures never cover each other,
                        // but for a camera in a full screen's corner and the
                        // chat over a full camera.
                        let full = |r: &Rect| (r.width, r.height) == (w, h);
                        let placed: Vec<_> = boxes
                            .iter()
                            .filter(|(id, r)| *id != "chat-panel" && !full(r))
                            .collect();
                        for (i, (a, ra)) in placed.iter().enumerate() {
                            for (b, rb) in &placed[i + 1..] {
                                assert!(!overlap(ra, rb), "{a} covers {b} in {at}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn with_no_choices_it_uses_the_machines_devices_and_silences_them_when_away() {
        let canvases = canvases(1920, 1080);
        let made = build(&devices(), &TemplateOptions::default(), &canvases).unwrap();
        assert_eq!(made.missing, []);
        let kinds: Vec<_> = made
            .source_list()
            .into_iter()
            .map(|s| (s.id, s.kind))
            .collect();
        assert_eq!(
            kinds,
            [
                ("screen", "display"),
                ("camera", "camera"),
                ("mic", "microphone"),
                ("desktop-audio", "system_audio"),
            ]
            .map(|(id, kind)| (id.to_string(), kind.to_string()))
        );
        let setup = setup(&TemplateOptions::default(), &devices(), &canvases);
        assert_eq!(setup.recording.program.audio, ["mic", "desktop-audio"]);
        assert_eq!(setup.recording.iso.sources, ["screen", "camera"]);
        assert!(setup.source("mic").unwrap().audio.follow_scene);
        for scene in &setup.scenes {
            let heard = scene.shown_sources(&setup.scenes).contains(&"mic");
            let vertical = &scene.vertical.as_ref().unwrap().items;
            let there = vertical.iter().any(|i| i.source.as_deref() == Some("mic"));
            let talking = matches!(scene.id.as_str(), "live" | "camera");
            assert_eq!((heard, there), (talking, talking), "{}", scene.id);
        }
    }

    #[test]
    fn missing_devices_leave_a_valid_setup_and_are_reported() {
        let canvases = canvases(1920, 1080);
        let mut none = devices();
        none.displays.clear();
        none.cameras.clear();
        none.microphones.clear();
        let made = build(&none, &everything(), &canvases).unwrap();
        let missing: Vec<_> = made
            .missing
            .iter()
            .map(|m| (m.source.as_str(), m.placeholder))
            .collect();
        assert_eq!(
            missing,
            [("screen", true), ("camera", true), ("mic", false)]
        );
        let setup = setup(&everything(), &none, &canvases);
        assert_eq!(setup.validate(), []);
        assert!(setup.source("mic").is_none());
        assert!(setup.recording.iso.sources.is_empty());
        // The placeholder camera waits in Live, hidden.
        let live = &setup.scenes[1].items;
        let camera = live.iter().find(|i| i.source.as_deref() == Some("camera"));
        assert!(!camera.unwrap().visible);

        // A device asked for by name that isn't there says which are.
        let options = TemplateOptions {
            camera: Some("Elsewhere".into()),
            ..TemplateOptions::default()
        };
        let made = build(&devices(), &options, &canvases).unwrap();
        assert_eq!(made.missing.len(), 1);
        assert!(made.missing[0].why.contains("Desk Camera"), "{made:?}");

        let mut denied = devices();
        denied.permissions.screen_recording = Permission::Denied;
        denied.permissions.microphone = Permission::Denied;
        let made = build(&denied, &TemplateOptions::default(), &canvases).unwrap();
        let missing: Vec<_> = made.missing.iter().map(|m| m.source.as_str()).collect();
        assert_eq!(missing, ["screen", "mic", "desktop-audio"]);
    }

    #[test]
    fn merging_changes_nothing_that_was_there_and_says_what_it_renamed() {
        let canvases = canvases(1920, 1080);
        let mut before = bare(&canvases);
        before.sources = serde_json::from_value(serde_json::json!([
            // The same camera, by its id and with the user's own filter.
            { "id": "face", "kind": "camera", "device": "C1",
              "filters": [{ "id": "look", "kind": "color_correction", "saturation": 0.2 }] },
            // Something else that has a template's id and name.
            { "id": "chat", "name": "Chat", "kind": "browser", "url": "https://example.com" },
            { "id": "voice", "kind": "microphone", "device": "default" },
        ]))
        .unwrap();
        before.recording.program.audio = vec!["voice".into()];
        before.scenes[0].id = "live".into();
        before.scenes[0].name = Some("My live scene".into());
        assert_eq!(before.validate(), []);

        let made = build(&devices(), &everything(), &canvases).unwrap();
        let merged = merge(&before, made, &devices());
        let after = &merged.setup;
        assert_eq!(after.validate(), []);
        assert_eq!(after.sources[..3], before.sources[..]);
        assert_eq!(after.scenes[..1], before.scenes[..]);
        assert_eq!(after.recording.iso, before.recording.iso);
        assert_eq!(after.recording.program.audio[0], "voice");
        // The rest of the setup is as it was.
        let mut rest = after.clone();
        rest.sources = before.sources.clone();
        rest.scenes = before.scenes.clone();
        rest.recording.program.audio = before.recording.program.audio.clone();
        assert_eq!(rest, before);

        let renamed: Vec<_> = merged
            .renamed
            .iter()
            .map(|r| {
                (
                    r.what.as_str(),
                    r.from.as_str(),
                    r.to.as_str(),
                    r.name.as_str(),
                )
            })
            .collect();
        assert_eq!(
            renamed,
            [
                ("source", "chat", "chat-2", "Chat 2"),
                ("scene", "live", "live-2", "Live"),
            ]
        );
        // The camera and microphone there were are used, not opened twice.
        let existing: Vec<_> = merged.sources.iter().filter(|s| s.existing).collect();
        assert_eq!(existing.len(), 2, "{existing:?}");
        let live = &after
            .scenes
            .iter()
            .find(|s| s.id == "live-2")
            .unwrap()
            .items;
        let shown: Vec<_> = live.iter().filter_map(|i| i.source.as_deref()).collect();
        assert_eq!(
            shown,
            ["screen", "face", "chat-2", "voice", "desktop-audio"]
        );
        assert!(merged.notes.iter().any(|n| n.contains("\"voice\"")));

        // Again: more scenes, no more captures.
        let made = build(&devices(), &everything(), &canvases).unwrap();
        let twice = merge(after, made, &devices());
        assert_eq!(twice.setup.validate(), []);
        assert_eq!(twice.setup.scenes.len(), after.scenes.len() + 5);
        let captures = |setup: &Setup| {
            let kinds = setup.sources.iter().map(|s| s.kind.label());
            kinds
                .filter(|k| {
                    matches!(
                        *k,
                        "display" | "camera" | "microphone" | "system_audio" | "chat"
                    )
                })
                .count()
        };
        assert_eq!(captures(&twice.setup), captures(after));
    }

    #[test]
    fn wrong_choices_name_the_option() {
        let canvases = canvases(1920, 1080);
        let error = |options| build(&devices(), &options, &canvases).unwrap_err();
        let choice = TemplateOptions::default;
        for (options, field) in [
            (
                TemplateOptions {
                    chat: Some("not a channel".into()),
                    ..choice()
                },
                "options.chat",
            ),
            (
                TemplateOptions {
                    accent: Some(Color("teal".into())),
                    ..choice()
                },
                "options.accent",
            ),
            (
                TemplateOptions {
                    countdown_minutes: Some(0),
                    ..choice()
                },
                "options.countdown_minutes",
            ),
            (
                TemplateOptions {
                    music: Some("song.mp3".into()),
                    ..choice()
                },
                "options.music",
            ),
            (
                TemplateOptions {
                    title: Some("a\nb".into()),
                    ..choice()
                },
                "options.title",
            ),
        ] {
            let error = error(options);
            assert!(error.starts_with(field), "{field}: {error}");
        }
    }

    #[test]
    fn an_accent_is_kept_and_the_words_on_it_read() {
        let mut notes = Vec::new();
        for (given, kept, words) in [
            ("#ffcc00", "#ffcc00", BACKGROUND),
            ("#6cc24a", "#6cc24a", BACKGROUND),
            ("#1a1a80", "#1a1a80", INK),
            ("#000", "#000000", INK),
        ] {
            let made = accent(Some(&Color(given.into())), &mut notes).unwrap();
            assert_eq!(made, (Some(kept.into()), words), "{given}");
        }
        assert_eq!(notes, [] as [String; 0]);
        // Without one, the result says what it would do.
        assert_eq!(accent(None, &mut notes).unwrap(), (None, INK));
        assert!(notes[0].contains("options.accent"));
    }

    #[test]
    fn the_list_describes_every_option() {
        let list = templates();
        let options = &list.templates[0].options;
        assert_eq!(options.len(), fields::names::<TemplateOptions>().len());
        assert!(options.iter().all(|o| !o.description.is_empty()));
    }

    #[test]
    fn channels_are_read_as_people_give_them() {
        for given in [
            "Some_One",
            "@some_one",
            "#some_one",
            " https://www.Twitch.tv/some_one/ ",
        ] {
            assert_eq!(
                ChatSource::new(given).login().unwrap(),
                "some_one",
                "{given}"
            );
        }
        for given in [
            "",
            "@",
            "two words",
            "name;DROP",
            "é",
            "a_name_that_is_longer_than_25",
        ] {
            assert!(ChatSource::new(given).login().is_err(), "{given}");
        }
    }

    #[test]
    fn unready_camera_is_kept_in_scenes_without_iso() {
        let canvases = canvases(1920, 1080);
        let mut suspended = devices();
        suspended.cameras[0].suspended = true;
        let made = build(&suspended, &TemplateOptions::default(), &canvases).unwrap();
        assert!(made.missing.is_empty());
        assert!(
            made.notes
                .iter()
                .any(|n| n.contains("recording.iso.sources"))
        );
        let built = setup(&TemplateOptions::default(), &suspended, &canvases);
        assert_eq!(built.validate(), []);
        assert_eq!(built.recording.iso.sources, ["screen"]);
        let live_cam = built.scenes[1]
            .items
            .iter()
            .find(|i| i.source.as_deref() == Some("camera"))
            .unwrap();
        assert!(live_cam.visible);

        let mut unasked = devices();
        unasked.permissions.camera = Permission::NotDetermined;
        let made = build(&unasked, &TemplateOptions::default(), &canvases).unwrap();
        assert!(
            made.notes
                .iter()
                .any(|n| n.contains("recording.iso.sources"))
        );
        let built = setup(&TemplateOptions::default(), &unasked, &canvases);
        assert_eq!(built.validate(), []);
        assert_eq!(built.recording.iso.sources, ["screen"]);

        unasked.permissions.camera = Permission::Unknown;
        let built = setup(&TemplateOptions::default(), &unasked, &canvases);
        assert_eq!(built.recording.iso.sources, ["screen", "camera"]);
    }

    #[test]
    fn merge_reports_only_scoped_audio_and_warns_on_global_or_unrouted_reuse() {
        let devs = devices();
        let initial = crate::init::init(&devs, &crate::init::InitOptions::default())
            .unwrap()
            .setup;
        let c = Canvases::of(&initial);
        let made = build(&devs, &TemplateOptions::default(), &c).unwrap();
        assert!(made.notes.iter().any(|n| n.ends_with(SCOPED_AUDIO_SUFFIX)));
        let merged = merge(&initial, made, &devs);
        assert_eq!(merged.setup.validate(), []);
        assert!(
            merged
                .notes
                .iter()
                .all(|n| !n.ends_with(SCOPED_AUDIO_SUFFIX)),
            "{:?}",
            merged.notes
        );
        assert!(
            merged
                .notes
                .iter()
                .any(|n| n.contains("\"mic\"") && n.contains("stays live in every scene"))
        );
        assert!(merged.notes.iter().any(|n| {
            n.contains("\"desktop-audio\"") && n.contains("stays live in every scene")
        }));

        // Global reused mic + fresh desktop audio: only desktop audio is scoped,
        // and an unrouted reused mic gets a program-mix warning.
        let mut partial = bare(&c);
        partial.sources = serde_json::from_value(serde_json::json!([
            { "id": "voice", "kind": "microphone", "device": "default" },
        ]))
        .unwrap();
        let made = build(&devs, &TemplateOptions::default(), &c).unwrap();
        let merged = merge(&partial, made, &devs);
        assert_eq!(merged.setup.validate(), []);
        assert!(merged.notes.iter().any(|n| {
            n == "Desktop audio is heard only in Live and Camera, never in Starting soon, Be \
                  right back or Ending."
        }));
        assert!(
            merged
                .notes
                .iter()
                .all(|n| !n.starts_with("The microphone"))
        );
        assert!(
            merged
                .notes
                .iter()
                .any(|n| n.contains("\"voice\"") && n.contains("recording.program.audio"))
        );
        assert!(
            !merged
                .setup
                .recording
                .program
                .audio
                .iter()
                .any(|id| id == "voice")
        );
    }
}
