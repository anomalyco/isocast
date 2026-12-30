//! What can be set, and what people call it. The search in Settings and the
//! command palette both read this list.
use isocast_protocol::hello::EngineOs;

use super::{App, CAMERA, DIAGNOSTICS, Link, Page, REMOTE, SCREEN, ZOOM, engine, open_page};

/// Somewhere a setting is changed.
#[derive(Clone, Copy)]
pub(super) enum Place {
    Page(Page),
    Window(Link),
}

/// One setting. `words` are what someone would type for it: OBS's names,
/// units and values that its own title doesn't say.
#[derive(Clone, Copy)]
pub struct Entry {
    pub id: &'static str,
    pub title: &'static str,
    pub page: &'static str,
    pub words: &'static [&'static str],
    pub(super) place: Place,
}

impl Entry {
    /// It is in Settings, and not in a window of its own.
    pub fn in_settings(&self) -> bool {
        matches!(self.place, Place::Page(_))
    }
}

const fn on(
    page: Page,
    id: &'static str,
    title: &'static str,
    words: &'static [&'static str],
) -> Entry {
    Entry {
        id,
        title,
        page: page.name(),
        words,
        place: Place::Page(page),
    }
}

const fn window(
    link: Link,
    id: &'static str,
    title: &'static str,
    words: &'static [&'static str],
) -> Entry {
    Entry {
        id,
        title,
        page: link.name,
        words,
        place: Place::Window(link),
    }
}

const ENTRIES: &[Entry] = &[
    on(
        Page::Output,
        "recording/folder",
        "Recording path",
        &["folder", "directory", "save", "location", "output", "where"],
    ),
    on(
        Page::Output,
        "recording/quality",
        "Recording quality",
        &["output", "crf", "cq", "preset", "file size", "bitrate"],
    ),
    on(
        Page::Output,
        "program/quality",
        "Program quality",
        &["output", "crf", "cq", "bitrate"],
    ),
    on(
        Page::Output,
        "iso/quality",
        "ISO quality",
        &["crf", "cq", "bitrate"],
    ),
    on(
        Page::Output,
        "recording/free",
        "Keep free",
        &["disk", "space", "storage", "full", "gb"],
    ),
    on(
        Page::Output,
        "program",
        "Record program",
        &["output", "video", "main", "file"],
    ),
    on(
        Page::Output,
        "program/encoder",
        "Program encoder",
        &["codec", "h264", "hevc", "h265", "prores", "nvenc", "x264"],
    ),
    on(
        Page::Output,
        "program/format",
        "Program recording format",
        &["container", "mov", "mp4", "mkv", "file type"],
    ),
    on(
        Page::Output,
        "program/depth",
        "Program color depth",
        &["colour", "8-bit", "10-bit", "10 bit", "hdr", "banding"],
    ),
    on(
        Page::Output,
        "iso",
        "Record separate ISO files",
        &["source record", "isolated", "camera", "per source", "raw"],
    ),
    on(
        Page::Output,
        "iso/encoder",
        "ISO encoder",
        &["codec", "h264", "hevc", "h265", "prores", "nvenc", "x264"],
    ),
    on(
        Page::Output,
        "iso/format",
        "ISO recording format",
        &["container", "mov", "mp4", "mkv", "file type"],
    ),
    on(
        Page::Output,
        "iso/depth",
        "ISO color depth",
        &["colour", "screen", "8-bit", "10-bit", "10 bit", "banding"],
    ),
    on(
        Page::Output,
        "iso/filtered",
        "Record ISO files with filters",
        &["effects", "chroma key", "clean"],
    ),
    on(
        Page::Output,
        "iso/sources",
        "Sources with their own ISO file",
        &["source record", "camera", "screen", "audio tracks"],
    ),
    on(
        Page::Output,
        "replay/time",
        "Maximum replay time",
        &["replay buffer", "instant replay", "clip", "seconds"],
    ),
    on(
        Page::Output,
        "replay/memory",
        "Maximum replay memory",
        &["replay buffer", "ram", "mb"],
    ),
    on(
        Page::Video,
        "video/size",
        "Base (canvas) resolution",
        &[
            "canvas size",
            "output scaled resolution",
            "1080p",
            "1440p",
            "4k",
            "720p",
            "dimensions",
            "width",
            "height",
        ],
    ),
    on(
        Page::Video,
        "video/fps",
        "Frame rate",
        &["fps", "common fps values", "60", "30", "hz"],
    ),
    on(
        Page::Video,
        "video/canvases",
        "Extra canvases",
        &[
            "vertical", "portrait", "square", "shorts", "reels", "tiktok", "9:16", "multi",
        ],
    ),
    on(
        Page::Audio,
        "audio/microphones",
        "Microphones",
        &["mic/aux", "input", "device", "interface"],
    ),
    on(
        Page::Audio,
        "audio/monitoring",
        "Monitoring device",
        &["headphones", "speakers", "listen", "output"],
    ),
    on(
        Page::Audio,
        "alerts/talking",
        "Warn when I talk into a muted mic",
        &["alert", "microphone", "muted", "notification"],
    ),
    on(
        Page::Audio,
        "alerts/dead",
        "Warn when a mic has no sound",
        &["alert", "dead mic", "microphone", "silent", "notification"],
    ),
    on(
        Page::Audio,
        "alerts/silent",
        "Warn when viewers hear nothing",
        &["alert", "silence", "no audio", "notification"],
    ),
    on(
        Page::Stream,
        "stream/canvas",
        "Canvas to stream",
        &["vertical", "shorts", "multi"],
    ),
    on(
        Page::Stream,
        "stream/destinations",
        "Destinations",
        &[
            "twitch",
            "youtube",
            "kick",
            "facebook",
            "custom",
            "rtmp",
            "add",
            "multistream",
            "restream",
            "simulcast",
        ],
    ),
    on(
        Page::Stream,
        "stream/service",
        "Service",
        &["twitch", "youtube", "kick", "facebook", "custom", "rtmp"],
    ),
    on(
        Page::Stream,
        "stream/server",
        "Server",
        &["ingest", "rtmp", "rtmps", "url"],
    ),
    on(
        Page::Stream,
        "stream/key",
        "Stream key",
        &["twitch", "youtube", "account", "password", "token"],
    ),
    on(
        Page::Stream,
        "stream/own",
        "Separate bitrate or resolution",
        &["destination", "output", "override"],
    ),
    on(
        Page::Stream,
        "stream/bitrate",
        "Video bitrate",
        &["output", "kbps", "kb/s", "quality", "upload"],
    ),
    on(
        Page::Stream,
        "stream/rate-control",
        "Rate control",
        &["cbr", "vbr", "abr", "constant", "average"],
    ),
    on(
        Page::Stream,
        "stream/audio",
        "Audio bitrate",
        &["output", "kbps", "kb/s", "aac", "sound quality"],
    ),
    on(
        Page::Stream,
        "stream/keyframe",
        "Keyframe interval",
        &["gop", "seconds"],
    ),
    on(
        Page::Stream,
        "stream/size",
        "Custom output resolution",
        &["rescale output", "scaled", "downscale", "720p", "1080p"],
    ),
    on(
        Page::Stream,
        "stream/remove",
        "Remove stream setup",
        &["turn off", "delete", "disable", "reset"],
    ),
    on(
        Page::Cover,
        "cover/scene",
        "What viewers see while covered",
        &["cover scene", "be right back", "brb", "privacy", "black"],
    ),
    on(
        Page::Cover,
        "cover/mute",
        "Mute microphones while covered",
        &["cover", "mic", "privacy"],
    ),
    on(
        Page::Cover,
        "cover/hotkey",
        "Cover hotkey",
        &["shortcut", "key", "panic", "privacy"],
    ),
    on(
        Page::General,
        "general/name",
        "Setup name",
        &["profile", "rename"],
    ),
    on(
        Page::General,
        "general/file",
        "Setup file",
        &["where", "path", "toml", "location"],
    ),
    on(
        Page::General,
        "general/wizard",
        "Auto-Configuration Wizard",
        &["setup", "optimize", "first run", "recommended"],
    ),
    on(
        Page::General,
        "general/snapping",
        "Snap sources to edges and center",
        &["source alignment snapping", "align", "guides", "magnet"],
    ),
    on(
        Page::General,
        "general/snap-distance",
        "Snap distance",
        &["snap sensitivity", "source alignment snapping"],
    ),
    on(
        Page::General,
        "general/preview-rate",
        "Preview frame rate",
        &["fps", "30", "battery", "power"],
    ),
    on(
        Page::General,
        "general/projector-rate",
        "Projector frame rate",
        &["fps", "30", "15", "multiview", "cpu", "battery", "power"],
    ),
    on(
        Page::General,
        "general/preview-resolution",
        "Preview resolution",
        &[
            "maximum width",
            "blurry",
            "sharp",
            "projector",
            "960",
            "1280",
            "1920",
            "2560",
            "1440p",
            "4k",
            "scale",
            "quality",
        ],
    ),
    on(
        Page::General,
        "general/updates",
        "Check for updates automatically",
        &["update", "version", "upgrade"],
    ),
    on(
        Page::General,
        "general/permissions",
        "Permissions",
        &[
            "screen recording",
            "camera",
            "microphone",
            "system audio",
            "access",
            "privacy",
        ],
    ),
    on(
        Page::Hotkeys,
        "hotkeys",
        "Hotkeys",
        &["shortcuts", "keyboard", "keys", "stream deck"],
    ),
    on(
        Page::Advanced,
        "advanced/file-name",
        "File name",
        &["filename formatting", "naming", "date", "time", "template"],
    ),
    on(
        Page::Advanced,
        "advanced/iso-file-name",
        "ISO file name",
        &["filename formatting", "naming", "date", "time", "template"],
    ),
    on(
        Page::Advanced,
        "reconnect",
        "Reconnect automatically",
        &["automatically reconnect", "stream", "dropped", "connection"],
    ),
    on(
        Page::Advanced,
        "reconnect/delay",
        "Retry delay",
        &["automatically reconnect", "seconds", "wait"],
    ),
    on(
        Page::Advanced,
        "reconnect/retries",
        "Maximum retries",
        &["automatically reconnect", "attempts", "give up"],
    ),
    on(
        Page::Advanced,
        "quality",
        "Adjust quality automatically under load",
        &[
            "dynamic bitrate",
            "congestion",
            "governor",
            "performance",
            "dropped frames",
            "cpu",
            "gpu",
        ],
    ),
    on(
        Page::Advanced,
        "advanced/balance",
        "Balance law",
        &["audio", "pan", "panning"],
    ),
    on(
        Page::Advanced,
        "advanced/calibration",
        "Calibration",
        &["machine profile", "self-test", "benchmark", "performance"],
    ),
    on(
        Page::Advanced,
        "developer",
        "Developer mode",
        &["debug", "logs", "logging", "trace"],
    ),
    window(
        REMOTE,
        "remote/allow",
        "Let other computers control this one",
        &["remote access", "pair", "network", "allow", "enable"],
    ),
    window(
        REMOTE,
        "remote/control",
        "Control other computers",
        &["connect", "pair", "network"],
    ),
    window(
        SCREEN,
        "screen/hide-apps",
        "Hide apps from the screen",
        &[
            "exclude",
            "leave out",
            "privacy",
            "private",
            "messages",
            "notifications",
            "password",
            "window",
            "display capture",
        ],
    ),
    window(
        CAMERA,
        "camera",
        "Virtual camera output",
        &["webcam", "zoom", "teams", "meet", "discord"],
    ),
    window(ZOOM, "source/zoom", "Zoom to mouse", crate::zoom::WORDS),
    window(
        DIAGNOSTICS,
        "diagnostics",
        "Checks, recovery and bug reports",
        &["logs", "log files", "doctor", "errors", "crash"],
    ),
];

pub(super) const fn all() -> &'static [Entry] {
    ENTRIES
}

pub(super) fn page_of(id: &str) -> Page {
    ENTRIES
        .iter()
        .find(|entry| entry.id == id)
        .and_then(|entry| match entry.place {
            Place::Page(page) => Some(page),
            Place::Window(_) => None,
        })
        .unwrap_or_default()
}

fn offered(s: &App, entry: &Entry) -> bool {
    let setup = s.session.setup.as_deref();
    match entry.id {
        "general/preview-resolution" => crate::preview::has_resolution_setting(),
        "general/updates" => crate::update::automatic_available(),
        "advanced/calibration" => engine::os() == EngineOs::Macos,
        "screen/hide-apps" => {
            engine::os() == EngineOs::Macos && crate::sources::screen(s).is_some()
        }
        "developer" => engine::is_local(),
        "source/zoom" => crate::zoom::offered(s),
        "stream/canvas" => setup.is_some_and(|setup| !setup.extra_canvas_ids().is_empty()),
        "stream/own" => setup
            .and_then(|setup| setup.stream.as_ref())
            .is_some_and(|stream| !stream.destinations.is_empty()),
        "stream/remove" => setup.is_some_and(|setup| setup.stream.is_some()),
        "general/file" => s
            .session
            .status
            .as_ref()
            .is_some_and(|status| status.setup_file.is_some()),
        _ => true,
    }
}

/// Every setting this window can change now.
pub fn entries(s: &App) -> Vec<Entry> {
    ENTRIES
        .iter()
        .filter(|entry| offered(s, entry))
        .filter(|entry| matches!(entry.place, Place::Window(_)) || s.session.setup.is_some())
        .copied()
        .collect()
}

/// Opens the setting's page with the setting in view, marked for a moment.
pub fn open_at(s: &mut App, id: &str) {
    let Some(entry) = ENTRIES.iter().find(|entry| entry.id == id) else {
        return super::open(s);
    };
    match entry.place {
        // All of that page is the one setting.
        Place::Page(Page::Hotkeys) => open_page(s, Page::Hotkeys, None),
        Place::Page(page) => open_page(s, page, Some(entry.id)),
        Place::Window(link) => (link.open)(s),
    }
}
