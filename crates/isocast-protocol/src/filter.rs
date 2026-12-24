//! Effect filters on a source's picture, as OBS has them, by `kind`. The
//! engine runs a source's enabled filters on the GPU, in order, before the
//! program or a snapshot draws it.
//!
//! To add a filter: a settings struct whose doc comments describe each
//! field (they become the JSON Schema), an `impl Check`, and a line in
//! `filter_kinds!` at the bottom; then its pass in the engine's `filter`
//! module.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Color, GradientMask, Issues, ShapeMask, SourceMask};

/// One filter in a source or scene's chain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(remote = "Self")]
pub struct Filter {
    /// Identifies the filter for patches; its kind if absent. Unique within
    /// its source or scene.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// A filter that is off is skipped.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub enabled: bool,
    #[serde(flatten)]
    pub kind: FilterKind,
    /// Fields its kind doesn't have, kept for validation to report.
    #[serde(flatten)]
    #[schemars(skip)]
    pub unknown: crate::UnknownFields,
}

crate::fields::keep_unknown_fields!(Filter, kind, FilterKind);

/// The fields every filter has, besides its kind's.
pub(crate) const FILTER_FIELDS: &[&str] = &["id", "enabled", "kind"];

impl Filter {
    /// What patches call it: its id, else its kind.
    pub fn key(&self) -> &str {
        self.id.as_deref().unwrap_or(self.kind.label())
    }
}

impl FilterKind {
    /// The importer and setup validation must agree on what a scene can
    /// render. Nested scenes have a fixed canvas; live mask dependencies
    /// are resolved before the scene pass, on sources only.
    pub(crate) fn scene_problem(&self) -> Option<&'static str> {
        match self {
            Self::CropPad(_) | Self::Scaling(_) => {
                Some("scene filters must keep the canvas size; crop or scale a source instead")
            }
            Self::Scroll(scroll) if scroll.width.is_some() || scroll.height.is_some() => {
                Some("scene scroll must keep the canvas size; remove width and height")
            }
            Self::SourceMask(_) => {
                Some("live source and scene masks can only be applied to individual sources")
            }
            _ => None,
        }
    }
}

/// What every filter kind's settings provide.
pub(crate) trait Check {
    /// Check the settings of the filter at `path` (like
    /// `sources[2].filters[0]`).
    fn check(&self, _path: &str, _issues: &mut Issues) {}
}

/// Colour, brightness and opacity changes (OBS's Color Correction).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ColorCorrection {
    /// −3 to 3: above 0 lifts the midtones, below 0 darkens them.
    #[serde(default)]
    pub gamma: f32,
    /// −4 to 4: above 0 spreads colours away from middle grey, below 0
    /// pulls them towards it.
    #[serde(default)]
    pub contrast: f32,
    /// −1 to 1, added to every colour.
    #[serde(default)]
    pub brightness: f32,
    /// −1 (grey) to 5.
    #[serde(default)]
    pub saturation: f32,
    /// −180 to 180 degrees around the colour wheel.
    #[serde(default)]
    pub hue_shift: f32,
    /// 0 (invisible) to 1.
    #[serde(default = "one")]
    pub opacity: f32,
    /// Every colour is multiplied by this, tinting the light ones; white
    /// leaves them as they are.
    #[serde(default = "white")]
    pub color_multiply: Color,
    /// Added to every colour, lifting the dark ones; black leaves them.
    #[serde(default = "black")]
    pub color_add: Color,
}

impl Default for ColorCorrection {
    fn default() -> Self {
        Self {
            gamma: 0.0,
            contrast: 0.0,
            brightness: 0.0,
            saturation: 0.0,
            hue_shift: 0.0,
            opacity: 1.0,
            color_multiply: white(),
            color_add: black(),
        }
    }
}

impl Check for ColorCorrection {
    fn check(&self, path: &str, issues: &mut Issues) {
        within(issues, path, "gamma", self.gamma, -3.0, 3.0);
        within(issues, path, "contrast", self.contrast, -4.0, 4.0);
        within(issues, path, "brightness", self.brightness, -1.0, 1.0);
        within(issues, path, "saturation", self.saturation, -1.0, 5.0);
        within(issues, path, "hue_shift", self.hue_shift, -180.0, 180.0);
        within(issues, path, "opacity", self.opacity, 0.0, 1.0);
        color(issues, path, "color_multiply", &self.color_multiply);
        color(issues, path, "color_add", &self.color_add);
    }
}

/// Which colour a key removes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum KeyColorType {
    #[default]
    Green,
    Blue,
    Magenta,
    /// The filter's `key_color`.
    Custom,
}

impl KeyColorType {
    /// The colour removed, given the filter's `custom` colour.
    pub fn rgb(self, custom: &Color) -> [f32; 3] {
        match self {
            Self::Green => [0.0, 1.0, 0.0],
            Self::Blue => [0.0, 0.0, 1.0],
            Self::Magenta => [1.0, 0.0, 1.0],
            Self::Custom => {
                let [r, g, b, _] = custom.rgba().unwrap_or([0.0, 1.0, 0.0, 1.0]);
                [r, g, b]
            }
        }
    }
}

/// Picture adjustments the key filters offer after keying.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, JsonSchema)]
pub struct KeyAdjust {
    /// −4 to 4, as in Color Correction.
    #[serde(default)]
    pub contrast: f32,
    /// −1 to 1, added to every colour.
    #[serde(default)]
    pub brightness: f32,
    /// −1 to 1: above 0 lifts the midtones.
    #[serde(default)]
    pub gamma: f32,
}

/// Flattened into the key filters, where serde can't say which of its
/// fields is wrong, so it reads them itself and names the field.
impl<'de> Deserialize<'de> for KeyAdjust {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let fields = serde_json::Map::deserialize(deserializer)?;
        let read = |name: &str| match fields.get(name) {
            None => Ok(0.0),
            Some(value) => f32::deserialize(value).map_err(|err| {
                crate::located::Located {
                    path: name.into(),
                    message: err.to_string(),
                }
                .into_error()
            }),
        };
        Ok(Self {
            contrast: read("contrast")?,
            brightness: read("brightness")?,
            gamma: read("gamma")?,
        })
    }
}

impl KeyAdjust {
    fn check(&self, path: &str, issues: &mut Issues) {
        within(issues, path, "contrast", self.contrast, -4.0, 4.0);
        within(issues, path, "brightness", self.brightness, -1.0, 1.0);
        within(issues, path, "gamma", self.gamma, -1.0, 1.0);
    }
}

/// Removes a colour by its hue and saturation, whatever its brightness,
/// for green and blue screens (OBS's Chroma Key).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ChromaKey {
    #[serde(default)]
    pub key_color_type: KeyColorType,
    /// The colour removed when `key_color_type` is `custom`.
    #[serde(default = "green")]
    pub key_color: Color,
    /// 1 to 1000: how far from the key colour a pixel may be and still be
    /// removed. Higher removes more.
    #[serde(default = "chroma_similarity")]
    pub similarity: u32,
    /// 1 to 1000: how gradually removed areas fade at their edges.
    #[serde(default = "chroma_smoothness")]
    pub smoothness: u32,
    /// 1 to 1000: how much of the key colour is taken out of what remains
    /// near it, like green fringes on hair.
    #[serde(default = "chroma_spill")]
    pub spill: u32,
    /// 0 to 1.
    #[serde(default = "one")]
    pub opacity: f32,
    #[serde(flatten)]
    pub adjust: KeyAdjust,
}

impl Check for ChromaKey {
    fn check(&self, path: &str, issues: &mut Issues) {
        color(issues, path, "key_color", &self.key_color);
        for (field, value) in [
            ("similarity", self.similarity),
            ("smoothness", self.smoothness),
            ("spill", self.spill),
        ] {
            within(issues, path, field, value as f32, 1.0, 1000.0);
        }
        within(issues, path, "opacity", self.opacity, 0.0, 1.0);
        self.adjust.check(path, issues);
    }
}

/// Removes one exact colour and those close to it, for graphics and
/// windows (OBS's Color Key).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ColorKey {
    #[serde(default)]
    pub key_color_type: KeyColorType,
    /// The colour removed when `key_color_type` is `custom`.
    #[serde(default = "green")]
    pub key_color: Color,
    /// 1 to 1000: how far from the key colour a pixel may be and still be
    /// removed.
    #[serde(default = "color_similarity")]
    pub similarity: u32,
    /// 1 to 1000: how gradually removed areas fade at their edges.
    #[serde(default = "color_smoothness")]
    pub smoothness: u32,
    /// 0 to 1.
    #[serde(default = "one")]
    pub opacity: f32,
    #[serde(flatten)]
    pub adjust: KeyAdjust,
}

impl Check for ColorKey {
    fn check(&self, path: &str, issues: &mut Issues) {
        color(issues, path, "key_color", &self.key_color);
        for (field, value) in [
            ("similarity", self.similarity),
            ("smoothness", self.smoothness),
        ] {
            within(issues, path, field, value as f32, 1.0, 1000.0);
        }
        within(issues, path, "opacity", self.opacity, 0.0, 1.0);
        self.adjust.check(path, issues);
    }
}

/// Removes the brightest and/or darkest parts (OBS's Luma Key).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LumaKey {
    /// 0 to 1: brighter than this is removed.
    #[serde(default = "one")]
    pub luma_max: f32,
    /// 0 to 1: how far below `luma_max` the removal fades in.
    #[serde(default)]
    pub luma_max_smooth: f32,
    /// 0 to 1: darker than this is removed.
    #[serde(default)]
    pub luma_min: f32,
    /// 0 to 1: how far above `luma_min` the removal fades out.
    #[serde(default)]
    pub luma_min_smooth: f32,
}

impl Check for LumaKey {
    fn check(&self, path: &str, issues: &mut Issues) {
        within(issues, path, "luma_max", self.luma_max, 0.0, 1.0);
        within(
            issues,
            path,
            "luma_max_smooth",
            self.luma_max_smooth,
            0.0,
            1.0,
        );
        within(issues, path, "luma_min", self.luma_min, 0.0, 1.0);
        within(
            issues,
            path,
            "luma_min_smooth",
            self.luma_min_smooth,
            0.0,
            1.0,
        );
        if self.luma_min > self.luma_max {
            issues.add(
                format!("{path}.luma_min"),
                "must not be above luma_max, or everything is removed",
            );
        }
    }
}

/// Cuts pixels from the edges, or adds transparent ones (OBS's Crop/Pad).
/// Unlike an item's crop, it changes the source everywhere it is shown.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CropPad {
    /// Pixels cut from the left edge; negative adds transparent ones.
    #[serde(default)]
    pub left: i32,
    #[serde(default)]
    pub top: i32,
    #[serde(default)]
    pub right: i32,
    #[serde(default)]
    pub bottom: i32,
    /// Instead of edges, the area to keep: its top-left corner and size
    /// (OBS's absolute mode). A size of 0 reaches the far edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area: Option<CropArea>,
}

/// An area of a picture, in its pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CropArea {
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
}

const LEGACY_MAX_FILTER_DIMENSION: u32 = 16_384;

impl CropPad {
    fn check_with_previous(
        &self,
        path: &str,
        issues: &mut Issues,
        check_new_limits: bool,
        prev: Option<&Self>,
    ) {
        let max = crate::MAX_PICTURE_DIMENSION as i32;
        if self.area.is_some() && (self.left, self.top, self.right, self.bottom) != (0, 0, 0, 0) {
            issues.add(
                format!("{path}.area"),
                "give edges (left, top, right, bottom) or an area, not both",
            );
        }
        for (field, value, prev_val) in [
            ("left", self.left, prev.map(|p| p.left)),
            ("top", self.top, prev.map(|p| p.top)),
            ("right", self.right, prev.map(|p| p.right)),
            ("bottom", self.bottom, prev.map(|p| p.bottom)),
        ] {
            if !(-max..=max).contains(&value) && check_new_limits && prev_val != Some(value) {
                issues.add(
                    format!("{path}.{field}"),
                    format!("must be from -{max} to {max}, got {value}"),
                );
            }
        }
        if let Some(area) = self.area {
            let prev_area = prev.and_then(|p| p.area);
            for (field, value, prev_val) in [
                ("area.x", area.x, prev_area.map(|a| a.x)),
                ("area.y", area.y, prev_area.map(|a| a.y)),
            ] {
                if !(-max..=max).contains(&value) && check_new_limits && prev_val != Some(value) {
                    issues.add(
                        format!("{path}.{field}"),
                        format!("must be from -{max} to {max}, got {value}"),
                    );
                }
            }
            for (field, value, prev_val) in [
                ("area.width", area.width, prev_area.map(|a| a.width)),
                ("area.height", area.height, prev_area.map(|a| a.height)),
            ] {
                if value > crate::MAX_PICTURE_DIMENSION
                    && check_new_limits
                    && prev_val != Some(value)
                {
                    issues.add(
                        format!("{path}.{field}"),
                        format!(
                            "must be from 0 to {}, got {value}",
                            crate::MAX_PICTURE_DIMENSION
                        ),
                    );
                }
            }
        }
    }

    fn legacy_limit_warnings(&self, path: &str, out: &mut Issues) {
        let max = crate::MAX_PICTURE_DIMENSION as i32;
        for (field, value) in [
            ("left", self.left),
            ("top", self.top),
            ("right", self.right),
            ("bottom", self.bottom),
        ] {
            if !(-max..=max).contains(&value) {
                out.add(
                    format!("{path}.{field}"),
                    format!(
                        "legacy crop_pad {field} ({value}) is outside -{max} to {max}; output is clamped to {max}×{max}"
                    ),
                );
            }
        }
        if let Some(area) = self.area {
            for (field, value) in [("area.x", area.x), ("area.y", area.y)] {
                if !(-max..=max).contains(&value) {
                    out.add(
                        format!("{path}.{field}"),
                        format!(
                            "legacy crop_pad {field} ({value}) is outside -{max} to {max}; output is clamped to {max}×{max}"
                        ),
                    );
                }
            }
            for (field, value) in [("area.width", area.width), ("area.height", area.height)] {
                if value > crate::MAX_PICTURE_DIMENSION {
                    out.add(
                        format!("{path}.{field}"),
                        format!(
                            "legacy crop_pad {field} ({value}) exceeds {}; output is clamped to {}×{}",
                            crate::MAX_PICTURE_DIMENSION,
                            crate::MAX_PICTURE_DIMENSION,
                            crate::MAX_PICTURE_DIMENSION
                        ),
                    );
                }
            }
        }
    }
}

impl Check for CropPad {
    fn check(&self, path: &str, issues: &mut Issues) {
        self.check_with_previous(path, issues, true, None);
    }
}

/// How a picture is resampled to a new size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScaleFilter {
    /// Nearest pixel: blocky, for pixel art.
    Point,
    Bilinear,
    /// Sharper than bilinear.
    #[default]
    Bicubic,
    /// Sharpest, with slight ringing.
    Lanczos,
    /// Averages the pixels each one covers: best for shrinking a lot.
    Area,
}

/// Resizes the picture or changes its shape (OBS's Scaling/Aspect Ratio).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Scaling {
    /// The new size in pixels (with `height`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Or a new shape, like "4:3", keeping the height.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aspect: Option<String>,
    #[serde(default)]
    pub scale_filter: ScaleFilter,
    /// When narrowing a wide picture, squeeze the sides more and the middle
    /// less, so the middle keeps its proportions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undistort: bool,
}

impl Scaling {
    /// The width-to-height ratio `aspect` names, if it is valid.
    pub fn ratio(&self) -> Option<f64> {
        let (w, h) = self.aspect.as_deref()?.split_once(':')?;
        let (w, h): (f64, f64) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
        (w > 0.0 && h > 0.0).then_some(w / h)
    }
}

impl Scaling {
    fn check_with_previous(
        &self,
        path: &str,
        issues: &mut Issues,
        check_new_limits: bool,
        prev: Option<&Self>,
    ) {
        match (self.width, self.height, &self.aspect) {
            (Some(_), None, _) | (None, Some(_), _) => {
                issues.add(format!("{path}.height"), "give width and height together")
            }
            (Some(_), Some(_), Some(_)) => issues.add(
                format!("{path}.aspect"),
                "give a size (width and height) or an aspect, not both",
            ),
            _ => {}
        }
        for (field, value, prev_val) in [
            ("width", self.width, prev.and_then(|p| p.width)),
            ("height", self.height, prev.and_then(|p| p.height)),
        ] {
            if let Some(value) = value {
                let valid_in_0011 = (1..=LEGACY_MAX_FILTER_DIMENSION).contains(&value);
                if !valid_in_0011
                    || (value > crate::MAX_PICTURE_DIMENSION
                        && check_new_limits
                        && prev_val != Some(value))
                {
                    issues.add(
                        format!("{path}.{field}"),
                        format!(
                            "must be from 1 to {}, got {value}",
                            crate::MAX_PICTURE_DIMENSION
                        ),
                    );
                }
            }
        }
        if self.aspect.is_some() {
            match self.ratio() {
                None => issues.add(
                    format!("{path}.aspect"),
                    "must be two positive numbers like \"16:9\" or \"4:3\"",
                ),
                Some(ratio) if !ratio.is_finite() => issues.add(
                    format!("{path}.aspect"),
                    "aspect ratio must be between 1:100 and 100:1",
                ),
                Some(ratio)
                    if !(0.01..=100.0).contains(&ratio)
                        && check_new_limits
                        && prev.and_then(|p| p.aspect.as_deref()) != self.aspect.as_deref() =>
                {
                    issues.add(
                        format!("{path}.aspect"),
                        "aspect ratio must be between 1:100 and 100:1",
                    );
                }
                Some(_) => {}
            }
        }
    }

    fn legacy_limit_warnings(&self, path: &str, out: &mut Issues) {
        for (field, value) in [("width", self.width), ("height", self.height)] {
            if let Some(value) = value
                && value > crate::MAX_PICTURE_DIMENSION
            {
                out.add(
                    format!("{path}.{field}"),
                    format!(
                        "legacy scaling {field} ({value}) exceeds {}; clamped to {} when rendering",
                        crate::MAX_PICTURE_DIMENSION,
                        crate::MAX_PICTURE_DIMENSION
                    ),
                );
            }
        }
        if let Some(ratio) = self.ratio()
            && ratio.is_finite()
            && !(0.01..=100.0).contains(&ratio)
        {
            out.add(
                format!("{path}.aspect"),
                format!(
                    "legacy scaling aspect ({:?}) is outside 1:100 to 100:1; output is clamped to {}×{}",
                    self.aspect.as_deref().unwrap_or_default(),
                    crate::MAX_PICTURE_DIMENSION,
                    crate::MAX_PICTURE_DIMENSION
                ),
            );
        }
    }
}

impl Check for Scaling {
    fn check(&self, path: &str, issues: &mut Issues) {
        self.check_with_previous(path, issues, true, None);
    }
}

/// Moves the picture continuously, wrapping around (OBS's Scroll).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Scroll {
    /// Pixels per second; positive moves right.
    #[serde(default)]
    pub horizontal_speed: f32,
    /// Pixels per second; positive moves up.
    #[serde(default)]
    pub vertical_speed: f32,
    /// Show only this many pixels across (a window onto the scrolling
    /// picture); its own width if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Likewise down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Repeat the picture as it scrolls; without it, it scrolls away once.
    #[serde(default = "yes", rename = "loop")]
    pub repeat: bool,
}

impl Scroll {
    fn check_with_previous(
        &self,
        path: &str,
        issues: &mut Issues,
        check_new_limits: bool,
        prev: Option<&Self>,
    ) {
        within(
            issues,
            path,
            "horizontal_speed",
            self.horizontal_speed,
            -10_000.0,
            10_000.0,
        );
        within(
            issues,
            path,
            "vertical_speed",
            self.vertical_speed,
            -10_000.0,
            10_000.0,
        );
        for (field, value, prev_val) in [
            ("width", self.width, prev.and_then(|p| p.width)),
            ("height", self.height, prev.and_then(|p| p.height)),
        ] {
            if let Some(value) = value {
                let valid_in_0011 = (1..=LEGACY_MAX_FILTER_DIMENSION).contains(&value);
                if !valid_in_0011
                    || (value > crate::MAX_PICTURE_DIMENSION
                        && check_new_limits
                        && prev_val != Some(value))
                {
                    issues.add(
                        format!("{path}.{field}"),
                        format!(
                            "must be from 1 to {}, got {value}",
                            crate::MAX_PICTURE_DIMENSION
                        ),
                    );
                }
            }
        }
    }

    fn legacy_limit_warnings(&self, path: &str, out: &mut Issues) {
        for (field, value) in [("width", self.width), ("height", self.height)] {
            if let Some(value) = value
                && value > crate::MAX_PICTURE_DIMENSION
            {
                out.add(
                    format!("{path}.{field}"),
                    format!(
                        "legacy scroll {field} ({value}) exceeds {}; clamped to {} when rendering",
                        crate::MAX_PICTURE_DIMENSION,
                        crate::MAX_PICTURE_DIMENSION
                    ),
                );
            }
        }
    }
}

impl Check for Scroll {
    fn check(&self, path: &str, issues: &mut Issues) {
        self.check_with_previous(path, issues, true, None);
    }
}

/// Sharpens edges (OBS's Sharpen).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Sharpen {
    /// 0 to 1.
    #[serde(default = "sharpness")]
    pub sharpness: f32,
}

impl Check for Sharpen {
    fn check(&self, path: &str, issues: &mut Issues) {
        within(issues, path, "sharpness", self.sharpness, 0.0, 1.0);
    }
}

/// How an image masks or blends with the picture.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MaskMode {
    /// The image's colour (the channels `color` names; white: all of
    /// them) sets how much of the picture shows.
    #[default]
    AlphaMaskColor,
    /// The image's transparency sets how much of the picture shows.
    AlphaMaskAlpha,
    /// The picture's colours multiplied by the image's.
    BlendMultiply,
    /// The image's colours added to the picture's.
    BlendAdd,
    /// The image's colours taken from the picture's.
    BlendSubtract,
}

/// Masks the picture with an image, or blends an image into it (OBS's
/// Image Mask/Blend).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ImageMask {
    #[serde(default)]
    pub mode: MaskMode,
    /// The image: absolute, `~/...`, or relative to the setup file.
    pub path: String,
    /// Which channels a colour mask reads, or the tint of a blend.
    #[serde(default = "white")]
    pub color: Color,
    /// 0 to 1: how strongly the image masks or blends.
    #[serde(default = "one")]
    pub opacity: f32,
    /// Stretch the image over the picture; otherwise it keeps its shape
    /// and covers the picture, centred, its overflow cut off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stretch: bool,
}

impl Check for ImageMask {
    fn check(&self, path: &str, issues: &mut Issues) {
        if self.path.trim().is_empty() {
            issues.add(format!("{path}.path"), "name the image file");
        } else if self.path.contains('\0') {
            issues.add(format!("{path}.path"), "path must not contain NUL bytes");
        } else if is_device_path(&self.path) {
            issues.add(
                format!("{path}.path"),
                "must be a file path, not a device path",
            );
        }
        color(issues, path, "color", &self.color);
        within(issues, path, "opacity", self.opacity, 0.0, 1.0);
    }
}

/// Colour grading with a lookup table (OBS's Apply LUT).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ApplyLut {
    /// A .cube file, or a .png LUT (512×512 tiles or a strip): absolute,
    /// `~/...`, or relative to the setup file.
    pub path: String,
    /// 0 (off) to 1 (full).
    #[serde(default = "one")]
    pub amount: f32,
}

impl Check for ApplyLut {
    fn check(&self, path: &str, issues: &mut Issues) {
        let trimmed = self.path.trim();
        let lower = self.path.to_ascii_lowercase();
        if self.path.contains('\0') {
            issues.add(format!("{path}.path"), "path must not contain NUL bytes");
        } else if is_device_path(&self.path) {
            issues.add(
                format!("{path}.path"),
                "must be a file path, not a device path",
            );
        } else if trimmed.is_empty() || (!lower.ends_with(".cube") && !lower.ends_with(".png")) {
            issues.add(format!("{path}.path"), "must be a .cube or .png LUT");
        }
        within(issues, path, "amount", self.amount, 0.0, 1.0);
    }
}

/// Shows the picture later, to line it up with sound that arrives late
/// (OBS's Render Delay). Recordings only: a snapshot shows the moment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RenderDelay {
    /// 0 to 500 milliseconds.
    #[serde(default)]
    pub delay_ms: u32,
}

impl Check for RenderDelay {
    fn check(&self, path: &str, issues: &mut Issues) {
        within(issues, path, "delay_ms", self.delay_ms as f32, 0.0, 500.0);
    }
}

/// Custom WGSL fragment shader effect (Shader ABI 1).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ShaderFilter {
    /// Path to the `.wgsl` shader file: absolute, `~/...`, or relative to
    /// the setup file.
    pub file: String,
    /// Named parameters matching `struct Params` in the shader (missing fields
    /// default to zero; `#rrggbb` / `#rrggbbaa` strings fill `vec4<f32>`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, serde_json::Value>,
    /// Keep the previous output frame in `prev` (`sample_prev(uv)`) for
    /// temporal feedback effects. Only allocates a feedback texture when
    /// enabled or referenced by the shader.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub feedback: bool,
}

impl Check for ShaderFilter {
    fn check(&self, path: &str, issues: &mut Issues) {
        check_shader_file(path, &self.file, issues);
    }
}

/// True when any segment of `file` has a reserved Windows DOS device stem
/// (such as `CON`, `NUL.wgsl`, `COM1`, `LPT9`, `CONIN$`, or `CONOUT$`).
fn has_dos_device_component(file: &str) -> bool {
    let rest = file
        .strip_prefix(r"\\?\")
        .or_else(|| file.strip_prefix("//?/"))
        .unwrap_or(file);
    let rest = match rest.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => &rest[2..],
        _ => rest,
    };
    rest.split(['/', '\\'])
        .filter(|seg| !seg.is_empty())
        .any(|seg| {
            let name = seg.split(':').next().unwrap_or(seg);
            crate::is_reserved_device_name(name)
        })
}

/// True when `file` names a Windows device namespace (`\\.\`, `\??\`, `\\??\`,
/// or non-drive/non-UNC `\\?\...`) or a reserved DOS device stem. Allows
/// ordinary UNC shares (`\\server\share`, `\\?\UNC\...`) for local asset
/// filters that may read from a NAS.
fn is_device_path(file: &str) -> bool {
    let norm = file.replace('/', "\\");
    if norm.starts_with(r"\\.\")
        || norm.starts_with(r"\??\")
        || norm.starts_with(r"\\??\")
        || matches!(norm.as_str(), r"\\." | r"\\?" | r"\??")
    {
        return true;
    }
    if let Some(rest) = norm.strip_prefix(r"\\?\") {
        let is_local_drive = matches!(
            rest.as_bytes(),
            [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic()
        );
        let is_unc = rest
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"unc\"));
        if !is_local_drive && !is_unc {
            return true;
        }
    }
    has_dos_device_component(&norm)
}

/// True when `file` names a Windows UNC network share (`\\server\share`,
/// `//server/share`, `\\?\UNC\...`), Windows device namespace (`\\.\...`,
/// `\??\...`, `\\??\...`, `\\?\GLOBALROOT\...`), or a DOS device stem, while
/// still allowing canonicalized local drive paths (`\\?\C:\...`).
pub(crate) fn is_unc_or_device_path(file: &str) -> bool {
    if is_device_path(file) {
        return true;
    }
    if let Some(rest) = file.strip_prefix(r"\\?\") {
        let is_local_drive = matches!(
            rest.as_bytes(),
            [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic()
        );
        return !is_local_drive;
    }
    matches!(file.as_bytes(), [b'\\' | b'/', b'\\' | b'/', ..])
        || has_windows_unc_or_device_prefix(file)
}

#[cfg(windows)]
fn has_windows_unc_or_device_prefix(file: &str) -> bool {
    use std::path::{Component, Prefix};
    matches!(
        std::path::Path::new(file).components().next(),
        Some(Component::Prefix(prefix))
            if matches!(
                prefix.kind(),
                Prefix::UNC(..)
                    | Prefix::VerbatimUNC(..)
                    | Prefix::Verbatim(..)
                    | Prefix::DeviceNS(..)
            )
    )
}

#[cfg(not(windows))]
fn has_windows_unc_or_device_prefix(_file: &str) -> bool {
    false
}

/// True when `file` contains any parent directory traversal segment (`..`),
/// including Windows backslash separators and drive-relative paths like
/// `C:..\evil.wgsl`.
pub(crate) fn has_parent_traversal(file: &str) -> bool {
    if std::path::Path::new(file)
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return true;
    }
    let stripped = match file.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => &file[2..],
        _ => file,
    };
    stripped.split(['/', '\\']).any(|seg| seg == "..")
}

/// Reject empty, NUL-containing, UNC/device, parent-traversing, or non-`.wgsl` shader paths.
pub(crate) fn check_shader_file(path: &str, file: &str, issues: &mut Issues) {
    if file.trim().is_empty() {
        issues.add(format!("{path}.file"), "give the shader's .wgsl file");
        return;
    }
    if file.contains('\0') {
        issues.add(format!("{path}.file"), "path must not contain NUL bytes");
        return;
    }
    if is_unc_or_device_path(file) {
        issues.add(
            format!("{path}.file"),
            format!("{file:?} must be a local file path, not a network share or device path"),
        );
        return;
    }
    if has_parent_traversal(file) {
        issues.add(
            format!("{path}.file"),
            format!("{file:?} contains parent directory traversal ('..'), which is not allowed"),
        );
        return;
    }
    if !file.to_ascii_lowercase().ends_with(".wgsl") {
        issues.add(format!("{path}.file"), "must be a .wgsl shader file");
    }
}

/// Report `field` of the filter at `path` unless it is from `min` to `max`.
pub(crate) fn within(issues: &mut Issues, path: &str, field: &str, value: f32, min: f32, max: f32) {
    if !(min..=max).contains(&value) {
        issues.add(
            format!("{path}.{field}"),
            format!("{value} is out of range; use {min} to {max}"),
        );
    }
}

fn color(issues: &mut Issues, path: &str, field: &str, value: &Color) {
    if value.rgba().is_none() {
        issues.add(
            format!("{path}.{field}"),
            format!(
                "{:?} is not a colour; use #rgb, #rrggbb or #rrggbbaa",
                value.0
            ),
        );
    }
}

pub(crate) fn yes() -> bool {
    true
}

pub(crate) fn is_true(value: &bool) -> bool {
    *value
}

fn one() -> f32 {
    1.0
}

fn green() -> Color {
    Color("#00ff00".into())
}

fn sharpness() -> f32 {
    0.08
}

fn chroma_similarity() -> u32 {
    400
}

fn chroma_smoothness() -> u32 {
    80
}

fn chroma_spill() -> u32 {
    100
}

fn color_similarity() -> u32 {
    80
}

fn color_smoothness() -> u32 {
    50
}

fn white() -> Color {
    Color("#ffffff".into())
}

fn black() -> Color {
    Color("#000000".into())
}

macro_rules! filter_kinds {
    ($($name:literal => $variant:ident($settings:ident),)*) => {
        /// What a filter does, by `kind`.
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
        #[serde(tag = "kind")]
        pub enum FilterKind {
            $(#[serde(rename = $name)] $variant($settings),)*
        }

        impl FilterKind {
            /// Every kind's name, as setups write it.
            pub const NAMES: &[&str] = &[$($name),*];

            /// Where `value`, an object of the kind named `name`, is wrong
            /// in that kind's fields (see [`crate::located`]).
            pub(crate) fn locate(
                name: &str,
                value: &serde_json::Value,
            ) -> Option<crate::located::Located> {
                match name {
                    $($name => crate::located::from_value::<$settings>(value).err(),)*
                    _ => None,
                }
            }

            /// The kind's name, as setups write it.
            pub fn label(&self) -> &'static str {
                match self {
                    $(Self::$variant(_) => $name,)*
                }
            }

            /// Check the kind's settings for the filter at `path`.
            pub(crate) fn check(&self, path: &str, issues: &mut Issues) {
                match self {
                    $(Self::$variant(settings) => settings.check(path, issues),)*
                }
            }

            /// The kind's own fields, as setups write them.
            pub fn fields(&self) -> &'static [String] {
                static FIELDS: std::sync::OnceLock<Vec<Vec<String>>> = std::sync::OnceLock::new();
                let table = FIELDS.get_or_init(|| vec![$(crate::fields::names::<$settings>()),*]);
                let index = Self::NAMES.iter().position(|name| *name == self.label());
                &table[index.unwrap_or_default()]
            }
        }
    };
}

impl FilterKind {
    pub(crate) fn check_with_previous(
        &self,
        path: &str,
        issues: &mut Issues,
        check_new_limits: bool,
        prev: Option<&Self>,
    ) {
        match self {
            Self::CropPad(cur) => {
                let prev = prev.and_then(|p| match p {
                    Self::CropPad(c) => Some(c),
                    _ => None,
                });
                cur.check_with_previous(path, issues, check_new_limits, prev);
            }
            Self::Scaling(cur) => {
                let prev = prev.and_then(|p| match p {
                    Self::Scaling(s) => Some(s),
                    _ => None,
                });
                cur.check_with_previous(path, issues, check_new_limits, prev);
            }
            Self::Scroll(cur) => {
                let prev = prev.and_then(|p| match p {
                    Self::Scroll(s) => Some(s),
                    _ => None,
                });
                cur.check_with_previous(path, issues, check_new_limits, prev);
            }
            other => other.check(path, issues),
        }
    }

    pub(crate) fn legacy_limit_warnings(&self, path: &str, out: &mut Issues) {
        match self {
            Self::CropPad(cur) => cur.legacy_limit_warnings(path, out),
            Self::Scaling(cur) => cur.legacy_limit_warnings(path, out),
            Self::Scroll(cur) => cur.legacy_limit_warnings(path, out),
            _ => {}
        }
    }
}

filter_kinds! {
    "color_correction" => ColorCorrection(ColorCorrection),
    "chroma_key" => ChromaKey(ChromaKey),
    "color_key" => ColorKey(ColorKey),
    "luma_key" => LumaKey(LumaKey),
    "crop_pad" => CropPad(CropPad),
    "scaling" => Scaling(Scaling),
    "scroll" => Scroll(Scroll),
    "sharpen" => Sharpen(Sharpen),
    "image_mask" => ImageMask(ImageMask),
    "lut" => ApplyLut(ApplyLut),
    "render_delay" => RenderDelay(RenderDelay),
    "shape_mask" => ShapeMask(ShapeMask),
    "gradient_mask" => GradientMask(GradientMask),
    "source_mask" => SourceMask(SourceMask),
    "shader" => Shader(ShaderFilter),
}
