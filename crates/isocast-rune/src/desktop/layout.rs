//! The four outside docks remember their widths. The mixer fills the space
//! left over. A resize only moves a divider until a neighbour hits its minimum.
use std::path::{Path, PathBuf};

use rune::{Cursor, El, Phase, el, row};
use serde_json::{Value, json};

use crate::{App, controls, kit, mixer, scenes, sources};

const DEFAULT: [f32; 5] = [210., 250., 0., 200., 200.];
const MIN: [f32; 5] = [140., 178., 228., 168., 172.];
const WIDTHS: [&str; 5] = [
    "scenes_width",
    "sources_width",
    "",
    "transitions_width",
    "controls_width",
];
const DOCKS: [&str; 5] = ["scenes", "sources", "mixer", "transitions", "controls"];

/// Upper limit on the width Linux asks for on local shared-memory previews.
/// Linux copies each frame through a `memfd` rather than sharing a GPU
/// surface, so 960 px stays the default until the user opts into more.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PreviewResolution {
    #[default]
    W960,
    W1280,
    W1920,
    View,
}

impl PreviewResolution {
    pub const OPTIONS: [(Self, &'static str); 4] = [
        (Self::W960, "960 px"),
        (Self::W1280, "1280 px"),
        (Self::W1920, "1920 px"),
        (Self::View, "Match view"),
    ];

    /// Largest width rung requested on Linux's shared-memory ladder.
    pub const fn max_width(self) -> u32 {
        match self {
            Self::W960 => 960,
            Self::W1280 => 1280,
            Self::W1920 => 1920,
            Self::View => 3840,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::W960 => "960",
            Self::W1280 => "1280",
            Self::W1920 => "1920",
            Self::View => "view",
        }
    }

    pub fn from_pref(value: &Value) -> Self {
        match value.as_str() {
            Some("1280") => Self::W1280,
            Some("1920") => Self::W1920,
            Some("view") => Self::View,
            _ => Self::W960,
        }
    }
}

/// Upper limit on the frame rate projector windows ask the engine for.
/// `shared_frames` already caps viewers at 60 fps (and multiview scene tiles
/// at 30 fps), so `Canvas` matches the canvas up to that limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProjectorRate {
    #[default]
    Canvas,
    Fps30,
    Fps15,
}

impl ProjectorRate {
    pub const OPTIONS: [(Self, &'static str); 3] = [
        (Self::Canvas, "Match canvas"),
        (Self::Fps30, "Up to 30 fps"),
        (Self::Fps15, "Up to 15 fps"),
    ];

    pub const fn max_fps(self) -> Option<u32> {
        match self {
            Self::Canvas => None,
            Self::Fps30 => Some(30),
            Self::Fps15 => Some(15),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Canvas => "canvas",
            Self::Fps30 => "30",
            Self::Fps15 => "15",
        }
    }

    pub fn from_pref(value: &Value) -> Self {
        match value.as_str() {
            Some("30") => Self::Fps30,
            Some("15") => Self::Fps15,
            _ => Self::Canvas,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PreviewPrefs {
    pub snapping: bool,
    pub distance: i32,
    pub limit_fps: bool,
    pub projector_rate: ProjectorRate,
    pub resolution: PreviewResolution,
}

impl Default for PreviewPrefs {
    fn default() -> Self {
        Self {
            snapping: true,
            distance: 8,
            limit_fps: false,
            projector_rate: ProjectorRate::default(),
            resolution: PreviewResolution::default(),
        }
    }
}

pub struct Layout {
    pub preview: PreviewPrefs,
    pub visible: [bool; 5],
    pub locked: bool,
    pub status: bool,
    pub transport: bool,
    pub(super) quit: super::quit::Attempt,
    widths: [f32; 5],
    start: [f32; 5],
    height: f32,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            preview: PreviewPrefs::default(),
            widths: DEFAULT,
            height: 0.,
            visible: [true; 5],
            locked: false,
            start: DEFAULT,
            status: true,
            transport: true,
            quit: super::quit::Attempt::default(),
        }
    }
}

pub(crate) fn path() -> PathBuf {
    std::env::var_os("ISOCAST_UI_PREFS")
        .map(PathBuf::from)
        .unwrap_or_else(|| isocast_protocol::api::support_folder().join("isocast-ui.json"))
}

pub(crate) fn read_prefs(path: &Path) -> std::io::Result<Value> {
    match std::fs::read(path) {
        Ok(data) => {
            let obj = serde_json::from_slice::<Value>(&data)?;
            if !obj.is_object() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "expected an object",
                ));
            }
            Ok(obj)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e),
    }
}

pub(crate) fn write_prefs(path: &Path, obj: Value) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, format!("{obj:#}\n"))?;
    std::fs::rename(tmp, path)
}

/// `"preview_video_layer": true` in the preferences file, which no setting
/// writes, has Core Animation show the previews on layers of their own. That
/// costs less only while nothing else in the window moves, and with a live
/// microphone the meters always do (docs/shared-frames.md).
#[cfg(target_os = "macos")]
pub(crate) fn preview_video_layer() -> bool {
    read_prefs(&path()).is_ok_and(|prefs| prefs["preview_video_layer"] == json!(true))
}

impl Layout {
    pub fn load() -> Self {
        Self::load_from(&path())
    }

    pub(crate) fn load_from(path: &Path) -> Self {
        let mut l = Self::default();
        if let Ok(obj) = read_prefs(path) {
            for (i, key) in WIDTHS.iter().enumerate() {
                if let Some(w) = obj[key].as_f64() {
                    l.widths[i] = w.clamp(0., 8192.) as f32;
                }
                l.visible[i] = obj[DOCKS[i]].as_bool().unwrap_or(true);
            }
            l.height = obj["docks_height"].as_f64().unwrap_or(0.).clamp(0., 8192.) as f32;
            l.status = obj["status_bar"].as_bool().unwrap_or(true);
            l.transport = obj["source_toolbar"].as_bool().unwrap_or(true);
            l.locked = obj["docks_locked"].as_bool().unwrap_or(false);
            l.preview.snapping = obj["snapping"]["enabled"].as_bool().unwrap_or(true);
            l.preview.distance = obj["snapping"]["distance"]
                .as_f64()
                .unwrap_or(8.)
                .round()
                .clamp(1., 40.) as i32;
            l.preview.limit_fps = obj["preview_rate"] == "30";
            l.preview.projector_rate = ProjectorRate::from_pref(&obj["projector_rate"]);
            l.preview.resolution = PreviewResolution::from_pref(&obj["preview_resolution"]);
        }
        l
    }

    // Preserve unrelated preferences when switching between clients.
    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&path())
    }

    pub(crate) fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let mut obj = read_prefs(path)?;
        for (i, key) in WIDTHS.iter().enumerate() {
            if !key.is_empty() {
                obj[key] = json!(self.widths[i]);
            }
            obj[DOCKS[i]] = json!(self.visible[i]);
        }
        obj["status_bar"] = json!(self.status);
        obj["source_toolbar"] = json!(self.transport);
        obj["docks_locked"] = json!(self.locked);
        obj["docks_height"] = json!(self.height);
        obj["snapping"] = json!({"enabled":self.preview.snapping,"distance":self.preview.distance});
        obj["preview_rate"] = json!(if self.preview.limit_fps {
            "30"
        } else {
            "canvas"
        });
        obj["projector_rate"] = json!(self.preview.projector_rate.as_str());
        // Avoid writing a Linux-only "960" cap into macOS/Windows prefs files
        // that never had one, while still overwriting an existing value.
        if cfg!(target_os = "linux")
            || self.preview.resolution != PreviewResolution::default()
            || obj.get("preview_resolution").is_some()
        {
            obj["preview_resolution"] = json!(self.preview.resolution.as_str());
        }
        write_prefs(path, obj)
    }

    pub fn reset_docks(&mut self) {
        self.widths = DEFAULT;
        self.height = 0.;
        self.visible = [true; 5];
        self.locked = false;
    }

    fn fitted(&self, width: f32, shown: &[usize]) -> [f32; 5] {
        let mut result = [0.; 5];
        let free = width - (shown.len() - 1) as f32 - shown.iter().map(|&i| MIN[i]).sum::<f32>();
        let slack = |i: usize| (self.widths[i] - MIN[i]).max(0.);
        let fluid = if shown.contains(&2) {
            2
        } else {
            shown[shown.len() - 1]
        };
        let wanted = shown
            .iter()
            .filter(|&&i| i != fluid)
            .map(|&i| slack(i))
            .sum::<f32>();
        let ratio = (free / wanted.max(1.)).clamp(0., 1.);
        let mut remaining = width - (shown.len() - 1) as f32;
        for &i in shown {
            if i != fluid {
                result[i] = MIN[i] + (slack(i) * ratio).floor();
                remaining -= result[i];
            }
        }
        result[fluid] = remaining;
        result
    }

    fn rows(&self, h: f32) -> f32 {
        if self.height > 0. {
            self.height.clamp(170., (h - 220.).max(170.))
        } else {
            (h * (4. / 15.)).round().clamp(224., 320.)
        }
    }
}

fn dock(s: &App, index: usize) -> El {
    match index {
        0 => scenes::dock(s),
        1 => sources::dock(s),
        2 => mixer::dock(s),
        3 => controls::transitions(s),
        _ => controls::dock(s),
    }
}

fn divider(a: usize, b: usize, x: f32, widths: [f32; 5]) -> El {
    el().key(format!("split-{a}-{b}"))
        .cursor(Cursor::ResizeColumn)
        .absolute(x - 3., 0.)
        .w(7.)
        .h_full()
        .hover_fill(kit::accent().alpha(0.20))
        .label(format!("Resize {} and {}", DOCKS[a], DOCKS[b]))
        .on_drag(move |s: &mut App, d, tx| {
            if d.phase == Phase::Down {
                s.layout.start = widths;
                for (i, w) in widths.iter().enumerate() {
                    if *w == 0. {
                        s.layout.start[i] = s.layout.widths[i];
                    }
                }
            }
            let start = s.layout.start;
            let delta = if d.cancelled() {
                0.
            } else {
                d.dx.round()
                    .clamp((MIN[a] - start[a]).min(0.), (start[b] - MIN[b]).max(0.))
            };
            s.layout.widths = start;
            s.layout.widths[2] = 0.;
            if a != 2 {
                s.layout.widths[a] += delta;
            }
            if b != 2 {
                s.layout.widths[b] -= delta;
            }
            tx.instant();
        })
}

/// The lines that come and go between the stage and the transport.
pub fn lines(s: &App) -> f32 {
    crate::alerts::height(s) + crate::cues::height(s)
}

/// Everything under the stage in a window this high: a toast stays above it,
/// clear of every control (and of Uncover above all).
pub fn below_stage(s: &App, height: f32) -> f32 {
    let docks = if s.layout.visible.contains(&true) {
        s.layout.rows(height)
    } else {
        0.
    };
    let bar = |on: bool, height: f32| if on { height } else { 0. };
    docks + bar(s.layout.status, 24.) + bar(s.layout.transport, 52.) + lines(s)
}

/// What is left of it for the stage.
pub fn stage_height(s: &App, height: f32) -> f32 {
    let menus = if cfg!(target_os = "linux") {
        super::menus::BAR_HEIGHT
    } else {
        0.
    };
    (height - menus - below_stage(s, height)).max(0.)
}

/// The docks that are shown, of which there is at least one.
pub fn docks(s: &App, width: f32, height: f32) -> El {
    let shown: Vec<_> = (0..5).filter(|&i| s.layout.visible[i]).collect();
    let sizes = s.layout.fitted(width, &shown);
    let h = s.layout.rows(height);
    let mut strip = row().key("docks").gap(1.).h(h).w_full().fill(kit::line());
    for &i in &shown {
        strip = strip.child(
            el().key(DOCKS[i])
                .w(sizes[i])
                .h_full()
                .clip_soft(0.)
                .fill(kit::panel())
                .child(dock(s, i)),
        );
    }
    if !s.layout.locked {
        let mut x = 0.;
        for pair in shown.windows(2) {
            x += sizes[pair[0]];
            strip = strip.child(divider(pair[0], pair[1], x, sizes));
            x += 1.;
        }
        strip = strip.child(
            el().key("split-height")
                .label("Resize docks")
                .cursor(Cursor::ResizeRow)
                .absolute(0., -3.)
                .w_full()
                .h(7.)
                .hover_fill(kit::accent().alpha(0.20))
                .on_drag(move |s: &mut App, d, tx| {
                    if d.phase == Phase::Down {
                        d.data = h;
                    }
                    s.layout.height = (d.data - if d.cancelled() { 0. } else { d.dy })
                        .round()
                        .clamp(170., (height - 220.).max(170.));
                    tx.instant();
                }),
        );
    }
    strip
}
