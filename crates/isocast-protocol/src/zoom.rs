//! Zoom to the mouse (`mouse_zoom`): one call or hotkey that enlarges a
//! screen source around the pointer and follows it, and back.
//!
//! The setup only says how a source zooms (`sources[].mouse_zoom`). Being
//! zoomed is the engine's own state, like being covered: never part of the
//! setup or its history. The picture viewers see zooms; the source's own
//! ISO file stays whole.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Issues, Source, SourceKind};

/// The kinds of source that can zoom to the mouse: those that show a whole
/// display, so the pointer always has a place on them.
pub const ZOOM_KINDS: [&str; 2] = ["display", "application"];

/// The least and most a source can be enlarged.
pub const ZOOM_AMOUNT: std::ops::RangeInclusive<f64> = 1.1..=10.0;

/// How a screen source zooms to the mouse (`mouse_zoom`). Setting it, even
/// to `{}`, also keeps the pointer's path with every take from its start;
/// without it, from a take's first zoom.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MouseZoom {
    /// How many times larger, from 1.1 to 10.
    #[serde(default = "amount")]
    pub amount: f64,
    /// Keep up with the pointer once it leaves the middle of the picture.
    /// Off, the picture stays where the pointer was when it zoomed.
    #[serde(default = "yes")]
    pub follow: bool,
    /// Draw a ring where the mouse is clicked, while zoomed. The ISO file
    /// has none.
    #[serde(default)]
    pub clicks: bool,
}

fn amount() -> f64 {
    2.0
}

fn yes() -> bool {
    true
}

impl Default for MouseZoom {
    fn default() -> Self {
        Self {
            amount: amount(),
            follow: true,
            clicks: false,
        }
    }
}

/// `mouse_zoom`'s params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MouseZoomParams {
    /// The source (an id): a display or application source.
    pub source: String,
    /// True zooms in, false zooms out; absent does the other of the two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
}

/// What `mouse_zoom` did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MouseZoomed {
    pub source: String,
    /// Whether it is zoomed now (or on its way there).
    pub on: bool,
    /// False if it already was.
    pub changed: bool,
    /// How it zooms: the source's `mouse_zoom`, or the defaults.
    pub zoom: MouseZoom,
    /// Something to know, like that no canvas shows the source now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// What one item of a program or preview frame shows of its source while
/// the source is zoomed to the mouse, for marks a client draws over it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ZoomedItem {
    /// The item: its id, else its source, after those of the groups it is
    /// in (`group/screen`).
    pub item: String,
    /// The part of the source's picture, as its filters leave it, that
    /// fills the item: left, top, right and bottom, from 0 to 1.
    pub shows: [f32; 4],
}

/// Whether sources of `kind` can zoom to the mouse (see [`ZOOM_KINDS`]).
pub fn zoomable(kind: &SourceKind) -> bool {
    ZOOM_KINDS.contains(&kind.label())
}

/// Check `source`'s zoom, at `path` (like `sources[2]`).
pub(crate) fn check(path: &str, source: &Source, issues: &mut Issues) {
    let Some(zoom) = &source.mouse_zoom else {
        return;
    };
    if !zoomable(&source.kind) {
        issues.add(
            format!("{path}.mouse_zoom"),
            format!(
                "only {} sources zoom to the mouse, and {:?} is a {} source; remove mouse_zoom",
                ZOOM_KINDS.join(" and "),
                source.id,
                source.kind.label()
            ),
        );
    } else if !ZOOM_AMOUNT.contains(&zoom.amount) {
        issues.add(
            format!("{path}.mouse_zoom.amount"),
            format!(
                "{} is not from {} to {}; 2 shows half the screen's width and height",
                zoom.amount,
                ZOOM_AMOUNT.start(),
                ZOOM_AMOUNT.end()
            ),
        );
    }
}
