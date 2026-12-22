//! Keyframe animations: keyframe sets by id (`[[keyframes]]`, CSS's
//! `@keyframes`) and the animations scene items play with them (CSS's
//! `animation`), each on one of three clocks. Only what the compositor can
//! change without laying out or drawing text again animates: opacity,
//! translate, scale, rotate, background, border, radius, shadow and crop.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::layout::{Length, LengthValue};
use crate::{Color, Crop, Easing, Issues, Radius, Shadow, negative_or_nan};

/// Ids kept for the built-in show and hide keyframe sets (5.2b): setups
/// can't use them for their own.
pub const BUILT_IN_KEYFRAMES: &[&str] = &[
    "fade-in",
    "fade-out",
    "slide-in-left",
    "slide-in-right",
    "slide-in-up",
    "slide-in-down",
    "slide-out-left",
    "slide-out-right",
    "slide-out-up",
    "slide-out-down",
];

/// Every built-in keyframe set (matching `BUILT_IN_KEYFRAMES` in order).
pub fn built_in_keyframe_sets() -> &'static [Keyframes] {
    static SETS: std::sync::OnceLock<Vec<Keyframes>> = std::sync::OnceLock::new();
    SETS.get_or_init(|| {
        let zero = || Length::Px(0.0);
        let pct = |s: &str| Length::Text(s.to_string());
        let fade = |id: &str, a: f32, b: f32| Keyframes {
            id: id.to_string(),
            frames: vec![
                Keyframe {
                    at: 0.0,
                    opacity: Some(a),
                    ..Keyframe::default()
                },
                Keyframe {
                    at: 1.0,
                    opacity: Some(b),
                    ..Keyframe::default()
                },
            ],
        };
        let slide = |id: &str, a: [Length; 2], b: [Length; 2]| Keyframes {
            id: id.to_string(),
            frames: vec![
                Keyframe {
                    at: 0.0,
                    translate: Some(a),
                    ..Keyframe::default()
                },
                Keyframe {
                    at: 1.0,
                    translate: Some(b),
                    ..Keyframe::default()
                },
            ],
        };
        vec![
            fade("fade-in", 0.0, 1.0),
            fade("fade-out", 1.0, 0.0),
            slide("slide-in-left", [pct("-100%"), zero()], [zero(), zero()]),
            slide("slide-in-right", [pct("100%"), zero()], [zero(), zero()]),
            slide("slide-in-up", [zero(), pct("-100%")], [zero(), zero()]),
            slide("slide-in-down", [zero(), pct("100%")], [zero(), zero()]),
            slide("slide-out-left", [zero(), zero()], [pct("-100%"), zero()]),
            slide("slide-out-right", [zero(), zero()], [pct("100%"), zero()]),
            slide("slide-out-up", [zero(), zero()], [zero(), pct("-100%")]),
            slide("slide-out-down", [zero(), zero()], [zero(), pct("100%")]),
        ]
    })
}

/// The built-in keyframe set named `id`, if any.
pub fn built_in_keyframes(id: &str) -> Option<&'static Keyframes> {
    built_in_keyframe_sets().iter().find(|set| set.id == id)
}

/// Animates changes to an item's properties from their current on-screen
/// values to the new ones (CSS's `transition`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AnimateChanges {
    /// How long each change takes, in milliseconds.
    pub duration_ms: u32,
    /// How motion speeds up and slows down (`ease_in_out` if absent).
    #[serde(default, skip_serializing_if = "is_ease_in_out")]
    pub easing: Easing,
    /// Which properties animate when they change; all of them if absent or
    /// empty (`layout`, `opacity`, `transform`, `background`, `border`,
    /// `radius`, `shadow`, `crop`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub properties: Vec<AnimatedProperty>,
}

impl AnimateChanges {
    /// Whether `property` animates when it changes.
    pub fn includes(&self, property: AnimatedProperty) -> bool {
        self.properties.is_empty() || self.properties.contains(&property)
    }
}

/// A property [`AnimateChanges`] can interpolate when an apply, data or
/// layout change alters it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnimatedProperty {
    /// The item's resolved rect (FLIP: layout never runs per frame).
    Layout,
    /// The item's opacity.
    Opacity,
    /// The item's `style.transform`.
    Transform,
    /// The item's `style.background` colour.
    Background,
    /// The item's `style.border` width and colour.
    Border,
    /// The item's `style.radius`.
    Radius,
    /// The item's `style.shadow`.
    Shadow,
    /// The item's `crop`.
    Crop,
}

/// A keyframe set: how an item's properties change over one run of an
/// animation, as stops along it (CSS's `@keyframes`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Keyframes {
    /// What animations call it.
    pub id: String,
    /// The stops, in order of `at`. A property no stop at 0 (or 1) sets
    /// runs from (or to) the item's own value, as in CSS.
    pub frames: Vec<Keyframe>,
}

/// One stop of a keyframe set: the values it gives at `at`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Keyframe {
    /// How far through a run it is, from 0 (the start) to 1 (the end).
    pub at: f32,
    /// Multiplies the item's opacity (and its children's): 0 to 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opacity: Option<f32>,
    /// Moves the item [x, y]: pixels, or `"50%"` of its own width and
    /// height. Applied around its own `style.transform`, like CSS's
    /// `translate` property.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub translate: Option<[Length; 2]>,
    /// Scales the item about its centre (1 is its size; 0 or more).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f32>,
    /// Turns the item about its centre, in degrees clockwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotate: Option<f32>,
    /// In place of the item's background colour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<Color>,
    /// In place of its border's colour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_color: Option<Color>,
    /// In place of its border's width, in pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_width: Option<f32>,
    /// In place of its corner radius.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radius: Option<Radius>,
    /// In place of its shadow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow: Option<Shadow>,
    /// In place of its crop, in pixels of its picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crop: Option<Crop>,
    /// How the stretch from this stop to the next speeds up and slows
    /// down, in place of the animation's `easing`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub easing: Option<Easing>,
}

/// A keyframe set played on an item (CSS's `animation`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Animation {
    /// The id of the keyframe set it plays.
    pub keyframes: String,
    /// How long one run takes, in milliseconds.
    pub duration_ms: u32,
    /// How long after its clock starts it starts, in milliseconds; less
    /// than 0 starts it part of the way through.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub delay_ms: i32,
    /// How each stretch between stops speeds up and slows down, unless a
    /// stop says otherwise (as CSS's `animation-timing-function`):
    /// `ease_in_out` if absent.
    #[serde(default, skip_serializing_if = "is_ease_in_out")]
    pub easing: Easing,
    /// How many runs: a number (1 if absent; 2.5 ends half way through the
    /// third) or `"infinite"`.
    #[serde(default, skip_serializing_if = "Iterations::is_once")]
    pub iterations: Iterations,
    /// Which way runs go: `normal` (the default), `reverse`, `alternate`
    /// (forwards, then backwards) or `alternate_reverse`.
    #[serde(default, skip_serializing_if = "PlayDirection::is_normal")]
    pub direction: PlayDirection,
    /// Whether its first stop holds before it starts and its last after it
    /// ends: `both` (the default), `forwards`, `backwards` or `none`.
    #[serde(default, skip_serializing_if = "Fill::is_both")]
    pub fill: Fill,
    /// The clock it runs on: `on_air` (the default; from when the program,
    /// or studio mode's preview, starts showing the item's scene, again
    /// each time), `shown` (from when the item appears or is made visible)
    /// or `clock` (the engine's clock: loops stay in step across scene
    /// switches and recordings).
    #[serde(default, skip_serializing_if = "AnimationStart::is_on_air")]
    pub start: AnimationStart,
}

pub(crate) fn is_zero(value: &i32) -> bool {
    *value == 0
}

pub(crate) fn is_ease_in_out(easing: &Easing) -> bool {
    *easing == Easing::EaseInOut
}

/// How many times an animation runs.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(from = "IterationsForm", into = "IterationsForm")]
pub enum Iterations {
    /// This many runs (0 or more, and may end part of the way through).
    Count(f32),
    /// Runs for as long as its clock does.
    Infinite,
}

impl Default for Iterations {
    fn default() -> Self {
        Self::Count(1.0)
    }
}

impl Iterations {
    pub(crate) fn is_once(&self) -> bool {
        *self == Self::Count(1.0)
    }
}

/// How iterations are written: a number or `"infinite"`.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(untagged, expecting = "a number of runs (1 if absent) or \"infinite\"")]
enum IterationsForm {
    Count(#[serde(serialize_with = "crate::layout::whole")] f32),
    Infinite(Infinite),
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Infinite {
    /// For as long as its clock runs.
    Infinite,
}

impl From<IterationsForm> for Iterations {
    fn from(form: IterationsForm) -> Self {
        match form {
            IterationsForm::Count(count) => Self::Count(count),
            IterationsForm::Infinite(_) => Self::Infinite,
        }
    }
}

impl From<Iterations> for IterationsForm {
    fn from(iterations: Iterations) -> Self {
        match iterations {
            Iterations::Count(count) => Self::Count(count),
            Iterations::Infinite => Self::Infinite(Infinite::Infinite),
        }
    }
}

/// Which way an animation's runs go (CSS's `animation-direction`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlayDirection {
    /// From the first stop to the last, every run.
    #[default]
    Normal,
    /// From the last stop to the first, every run (easings run backwards
    /// too).
    Reverse,
    /// Forwards, then backwards, and so on.
    Alternate,
    /// Backwards, then forwards, and so on.
    AlternateReverse,
}

impl PlayDirection {
    pub(crate) fn is_normal(&self) -> bool {
        *self == Self::Normal
    }
}

/// Whether an animation's values hold outside its runs (CSS's
/// `animation-fill-mode`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Fill {
    /// Its start holds before it starts, and its end after it ends.
    #[default]
    Both,
    /// Its end holds after it ends; before it starts the item looks as
    /// its own values say.
    Forwards,
    /// Its start holds before it starts; after it ends the item looks as
    /// its own values say.
    Backwards,
    /// Neither: outside its runs the item looks as its own values say.
    None,
}

impl Fill {
    pub(crate) fn is_both(&self) -> bool {
        *self == Self::Both
    }
}

/// The clock an animation runs on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnimationStart {
    /// From when the program (or studio mode's preview, which keeps its
    /// own) starts showing the item's scene, again each time it does; a
    /// scene shown inside another starts with that one.
    #[default]
    OnAir,
    /// From when the item appears (with the engine, or added by a change)
    /// or is made visible.
    Shown,
    /// The engine's clock, from when it started: never restarts, so loops
    /// stay in step across scene switches and recordings.
    Clock,
}

impl AnimationStart {
    pub(crate) fn is_on_air(&self) -> bool {
        *self == Self::OnAir
    }
}

/// A translate length's value for an item `size` pixels long: pixels, or
/// a percentage of `size`. `None` for `auto`, which can't move anything.
pub fn translate_px(length: &Length, size: f32) -> Option<f32> {
    match length.value().ok()? {
        LengthValue::Px(px) => Some(px),
        LengthValue::Percent(percent) => Some(percent / 100.0 * size),
        LengthValue::Auto => None,
    }
}

impl crate::Setup {
    /// The keyframe set with `id` (only setup-defined sets).
    pub fn keyframe_set(&self, id: &str) -> Option<&Keyframes> {
        self.keyframes.iter().find(|set| set.id == id)
    }

    /// The keyframe set with `id`, checking setup-defined sets then built-ins.
    pub fn keyframe_set_or_builtin(&self, id: &str) -> Option<&Keyframes> {
        self.keyframe_set(id).or_else(|| built_in_keyframes(id))
    }
}

/// Whether `id` names a keyframe set in `keyframes` or a built-in set.
pub fn is_known_keyframe(id: &str, keyframes: &[&str]) -> bool {
    keyframes.contains(&id) || BUILT_IN_KEYFRAMES.contains(&id)
}

/// Report if `id` does not name a known (setup or built-in) keyframe set.
pub(crate) fn check_keyframe_id(path: String, id: &str, keyframes: &[&str], issues: &mut Issues) {
    if is_known_keyframe(id, keyframes) {
        return;
    }
    let mut valid: Vec<&str> = Vec::with_capacity(keyframes.len() + BUILT_IN_KEYFRAMES.len());
    valid.extend_from_slice(keyframes);
    valid.extend_from_slice(BUILT_IN_KEYFRAMES);
    issues.add(
        path,
        format!("{id:?} is not a keyframe set; valid: {}", valid.join(", ")),
    );
}

/// Check the setup's keyframe sets.
pub(crate) fn check_keyframes(keyframes: &[Keyframes], issues: &mut Issues) {
    let mut ids = std::collections::HashSet::new();
    for (i, set) in keyframes.iter().enumerate() {
        let path = format!("keyframes[{i}]");
        issues.check_id(format!("{path}.id"), &set.id, &mut ids);
        if BUILT_IN_KEYFRAMES.contains(&set.id.as_str()) {
            issues.add(
                format!("{path}.id"),
                format!(
                    "{:?} is kept for the built-in show and hide animations; pick another id",
                    set.id
                ),
            );
        }
        if set.frames.is_empty() {
            issues.add(
                format!("{path}.frames"),
                "give at least one stop, like { at = 0.0, opacity = 0.0 }",
            );
        }
        let mut last: Option<f32> = None;
        for (j, frame) in set.frames.iter().enumerate() {
            check_frame(&format!("{path}.frames[{j}]"), frame, last, issues);
            if frame.at.is_finite() {
                last = Some(frame.at);
            }
        }
    }
}

/// Check one stop at `path`, coming after a stop at `last`.
fn check_frame(path: &str, frame: &Keyframe, last: Option<f32>, issues: &mut Issues) {
    if !(0.0..=1.0).contains(&frame.at) {
        issues.add(
            format!("{path}.at"),
            format!("{} is outside 0 (the start) to 1 (the end)", frame.at),
        );
    } else if let Some(last) = last
        && frame.at <= last
    {
        issues.add(
            format!("{path}.at"),
            format!(
                "stops go in order of `at`, each at its own time, and this one ({}) isn't \
                 after the one before ({last})",
                frame.at
            ),
        );
    }
    if let Some(opacity) = frame.opacity
        && !(0.0..=1.0).contains(&opacity)
    {
        issues.add(
            format!("{path}.opacity"),
            format!("must be between 0 and 1, got {opacity}"),
        );
    }
    if let Some(translate) = &frame.translate {
        for (k, length) in translate.iter().enumerate() {
            match length.value() {
                Ok(LengthValue::Auto) => issues.add(
                    format!("{path}.translate[{k}]"),
                    "\"auto\" can't move an item; use a number of pixels, or \"50%\" of its \
                     own size",
                ),
                Ok(_) => {}
                Err(message) => issues.add(format!("{path}.translate[{k}]"), message),
            }
        }
    }
    if let Some(scale) = frame.scale
        && negative_or_nan(scale)
    {
        issues.add(format!("{path}.scale"), "must be 0 or more");
    }
    if let Some(rotate) = frame.rotate
        && !rotate.is_finite()
    {
        issues.add(format!("{path}.rotate"), "give a number of degrees");
    }
    let mut colors = Vec::new();
    if let Some(color) = &frame.background {
        colors.push(("background", color));
    }
    if let Some(color) = &frame.border_color {
        colors.push(("border_color", color));
    }
    if let Some(shadow) = &frame.shadow {
        colors.push(("shadow.color", &shadow.color));
        if negative_or_nan(shadow.blur) {
            issues.add(format!("{path}.shadow.blur"), "must be 0 or more");
        }
        if !shadow.x.is_finite() || !shadow.y.is_finite() {
            issues.add(
                format!("{path}.shadow"),
                "give x and y as numbers of pixels",
            );
        }
    }
    for (field, color) in colors {
        if color.rgba().is_none() {
            issues.add(
                format!("{path}.{field}"),
                format!(
                    "{:?} is not a colour; use #rgb, #rrggbb or #rrggbbaa",
                    color.0
                ),
            );
        }
    }
    if let Some(width) = frame.border_width
        && negative_or_nan(width)
    {
        issues.add(format!("{path}.border_width"), "must be 0 or more");
    }
    if let Some(radius) = frame.radius
        && radius.corners().into_iter().any(negative_or_nan)
    {
        issues.add(format!("{path}.radius"), "must be 0 or more");
    }
    if let Some(easing) = &frame.easing {
        easing.check(&format!("{path}.easing"), issues);
    }
}

/// Check one animation at `path` against `keyframes` (setup + built-in).
/// When `finite` is true (for `enter` and `exit`), `"infinite"` iterations are
/// refused and the total duration (`delay_ms + duration_ms * iterations`) is
/// capped at [`crate::MAX_TRANSITION_MS`] (10 s).
pub(crate) fn check_animation(
    path: &str,
    animation: &Animation,
    keyframes: &[&str],
    finite: bool,
    issues: &mut Issues,
) {
    check_keyframe_id(
        format!("{path}.keyframes"),
        &animation.keyframes,
        keyframes,
        issues,
    );
    match animation.iterations {
        Iterations::Count(count) if negative_or_nan(count) || (finite && !count.is_finite()) => {
            issues.add(
                format!("{path}.iterations"),
                match finite {
                    true => "give a finite number of runs (0 or more)",
                    false => "give 0 or more runs, or \"infinite\"",
                },
            );
        }
        Iterations::Count(count) if finite => {
            let total =
                f64::from(animation.delay_ms) + f64::from(animation.duration_ms) * f64::from(count);
            if !total.is_finite() || total > f64::from(crate::MAX_TRANSITION_MS) {
                issues.add(
                    format!("{path}.duration_ms"),
                    format!(
                        "total duration (delay_ms + duration_ms * iterations) must be at most {} ms (10 s)",
                        crate::MAX_TRANSITION_MS
                    ),
                );
            }
        }
        Iterations::Infinite if finite => {
            issues.add(
                format!("{path}.iterations"),
                "must end; give a finite number of iterations",
            );
        }
        _ => {}
    }
    animation.easing.check(&format!("{path}.easing"), issues);
}

/// Check an item's `animate_changes` at `path`.
pub(crate) fn check_animate_changes(path: &str, changes: &AnimateChanges, issues: &mut Issues) {
    changes.easing.check(&format!("{path}.easing"), issues);
}

/// Check an item's animations at `path` (`….animations`), against the
/// setup's keyframe set ids (and built-ins).
pub(crate) fn check_animations(
    path: &str,
    animations: &[Animation],
    keyframes: &[&str],
    issues: &mut Issues,
) {
    for (k, animation) in animations.iter().enumerate() {
        check_animation(&format!("{path}[{k}]"), animation, keyframes, false, issues);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn animations_read_and_save_as_written() {
        let animation: Animation = toml::from_str(
            r#"keyframes = "slide-in"
               duration_ms = 400
               easing = { cubic_bezier = [0.0, 0.0, 0.58, 1.0] }
               iterations = "infinite"
               direction = "alternate""#,
        )
        .unwrap();
        assert_eq!(animation.iterations, Iterations::Infinite);
        assert_eq!(animation.easing, Easing::CubicBezier([0.0, 0.0, 0.58, 1.0]));
        assert_eq!(animation.fill, Fill::Both);
        assert_eq!(animation.start, AnimationStart::OnAir);
        let text = toml::to_string(&animation).unwrap();
        assert!(text.contains("iterations = \"infinite\""), "{text}");
        assert!(!text.contains("fill"), "{text}");
        let twice: Animation =
            toml::from_str("keyframes = \"a\"\nduration_ms = 1\niterations = 2").unwrap();
        assert_eq!(twice.iterations, Iterations::Count(2.0));
        let text = toml::to_string(&twice).unwrap();
        assert!(text.contains("iterations = 2\n"), "{text}");
        let steps: Easing = serde_json::from_str(r#"{"steps": 4}"#).unwrap();
        assert_eq!(steps, Easing::Steps(4, crate::StepPosition::End));
        assert_eq!(serde_json::to_string(&steps).unwrap(), r#"{"steps":4}"#);
        assert_eq!(
            serde_json::to_string(&Easing::EaseIn).unwrap(),
            r#""ease_in""#
        );
    }

    #[test]
    fn bad_easings_and_iterations_say_what_is_valid() {
        let err = serde_json::from_str::<Easing>(r#""ease""#).unwrap_err();
        assert!(err.to_string().contains("cubic_bezier"), "{err}");
        let err = serde_json::from_str::<Easing>(r#"{"steps": 2, "jump": "start"}"#).unwrap_err();
        assert!(err.to_string().contains("steps = n"), "{err}");
        let err = serde_json::from_str::<Iterations>(r#""forever""#).unwrap_err();
        assert!(err.to_string().contains("infinite"), "{err}");
    }

    #[test]
    fn keyframes_are_checked_with_their_paths() {
        let sets: Vec<Keyframes> = serde_json::from_value(serde_json::json!([
            {"id": "fade-in", "frames": [{"at": 0.0, "opacity": 0.0}]},
            {"id": "pop", "frames": [
                {"at": 0.5, "scale": -1.0},
                {"at": 0.25, "translate": ["auto", "10%"], "background": "red"},
                {"at": 2.0, "easing": {"cubic_bezier": [1.5, 0.0, 0.5, 1.0]}},
            ]},
            {"id": "empty", "frames": []},
        ]))
        .unwrap();
        let mut issues = Issues::default();
        check_keyframes(&sets, &mut issues);
        let paths: Vec<&str> = issues.0.iter().map(|issue| issue.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "keyframes[0].id",
                "keyframes[1].frames[0].scale",
                "keyframes[1].frames[1].at",
                "keyframes[1].frames[1].translate[0]",
                "keyframes[1].frames[1].background",
                "keyframes[1].frames[2].at",
                "keyframes[1].frames[2].easing.cubic_bezier",
                "keyframes[2].frames",
            ],
            "{:?}",
            issues.0
        );
        let mut issues = Issues::default();
        let animations: Vec<Animation> = serde_json::from_value(serde_json::json!([
            {"keyframes": "slid-in", "duration_ms": 400, "iterations": -1},
        ]))
        .unwrap();
        check_animations("a", &animations, &["slide-in", "chat-pop"], &mut issues);
        assert_eq!(issues.0[0].path, "a[0].keyframes");
        assert!(
            issues.0[0].message.contains("valid: slide-in, chat-pop"),
            "{:?}",
            issues.0
        );
        assert_eq!(issues.0[1].path, "a[0].iterations");
    }
    #[test]
    fn animate_changes_rejects_params_and_lists_valid_properties() {
        let ok: AnimateChanges = serde_json::from_value(serde_json::json!({
            "duration_ms": 250,
            "easing": "ease_out",
            "properties": ["layout", "opacity", "transform", "background", "border", "radius", "shadow", "crop"]
        }))
        .unwrap();
        assert_eq!(ok.duration_ms, 250);
        assert!(ok.includes(AnimatedProperty::Layout));

        let err = serde_json::from_value::<AnimateChanges>(serde_json::json!({
            "duration_ms": 250,
            "properties": ["params"]
        }))
        .unwrap_err()
        .to_string();
        assert!(err.contains("params"), "{err}");
        for valid in [
            "layout",
            "opacity",
            "transform",
            "background",
            "border",
            "radius",
            "shadow",
            "crop",
        ] {
            assert!(err.contains(valid), "missing {valid} in {err}");
        }
    }

    #[test]
    fn built_in_keyframes_are_accepted_and_cover_all_reserved_names() {
        assert_eq!(built_in_keyframe_sets().len(), BUILT_IN_KEYFRAMES.len());
        for &id in BUILT_IN_KEYFRAMES {
            let set = built_in_keyframes(id).unwrap_or_else(|| panic!("missing built-in {id}"));
            assert_eq!(set.id, id);
            assert_eq!(set.frames.len(), 2);
        }
        let mut issues = Issues::default();
        let animations: Vec<Animation> = serde_json::from_value(serde_json::json!([
            {"keyframes": "fade-in", "duration_ms": 300},
            {"keyframes": "slide-out-left", "duration_ms": 300},
        ]))
        .unwrap();
        check_animations("a", &animations, &[], &mut issues);
        assert!(issues.0.is_empty(), "{:?}", issues.0);
    }

    #[test]
    fn show_hide_and_enter_exit_mutual_exclusion_and_transition_from_precedence() {
        let mut setup = crate::Setup::from_toml(
            r##"
version = 1
name = "t"
transition = { kind = "fade", duration_ms = 200 }
[canvas]
width = 1920
height = 1080
fps = 60
[[keyframes]]
id = "custom-in"
frames = [{ at = 0.0, opacity = 0.0, scale = 0.8 }, { at = 1.0, opacity = 1.0, scale = 1.0 }]
[[scenes]]
id = "a"
items = [
  { id = "box", rect = { x = 0, y = 0, width = 100, height = 100 },
    show_transition = { kind = "fade", duration_ms = 200 },
    enter = { keyframes = "fade-in", duration_ms = 200 },
    hide_transition = { kind = "fade", duration_ms = 200 },
    exit = { keyframes = "fade-out", duration_ms = 200, iterations = "infinite" } }
]
[[scenes]]
id = "b"
transition = { kind = "slide", direction = "left", duration_ms = 400 }
transition_from = { a = { kind = "keyframes", exit = "slide-out-left", enter = "custom-in", duration_ms = 600 }, ghost = { kind = "fade", duration_ms = 100 } }
items = []
[[scenes]]
id = "c"
items = []
[recording]
folder = "."
[recording.program]
enabled = false
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();
        let issues = setup.validate();
        let paths: Vec<&str> = issues.iter().map(|i| i.path.as_str()).collect();
        assert!(paths.contains(&"scenes[0].items[0].enter"), "{issues:?}");
        assert!(paths.contains(&"scenes[0].items[0].exit"), "{issues:?}");
        assert!(
            paths.contains(&"scenes[0].items[0].exit.iterations"),
            "{issues:?}"
        );
        assert!(
            paths.contains(&"scenes[1].transition_from.ghost"),
            "{issues:?}"
        );

        // Remove bad fields; setup becomes valid and exercises all 4 precedence levels.
        setup.scenes[0].items[0].show_transition = None;
        setup.scenes[0].items[0].hide_transition = None;
        setup.scenes[0].items[0].exit.as_mut().unwrap().iterations = Iterations::Count(1.0);
        setup.scenes[1].transition_from.remove("ghost");
        assert!(setup.validate().is_empty(), "{:?}", setup.validate());

        // Level 4: setup default (a -> c, neither transition_from nor scene.transition).
        let t4 = setup.resolve_transition(Some("a"), "c", None);
        assert_eq!(t4.kind.label(), "fade");
        assert_eq!(t4.duration_ms, 200);

        // Level 3: scene's transition (c -> b, no transition_from.c).
        let t3 = setup.resolve_transition(Some("c"), "b", None);
        assert_eq!(t3.kind.label(), "slide");
        assert_eq!(t3.duration_ms, 400);

        // Level 2: transition_from.<from> (a -> b).
        let t2 = setup.resolve_transition(Some("a"), "b", None);
        assert_eq!(t2.kind.label(), "keyframes");
        assert_eq!(t2.duration_ms, 600);

        // Level 1: switch's own override beats transition_from.
        let explicit = crate::Transition::fade(900);
        let t1 = setup.resolve_transition(Some("a"), "b", Some(&explicit));
        assert_eq!(t1, explicit);
    }

    #[test]
    fn finite_enter_and_exit_duration_is_capped_at_ten_seconds() {
        let base_toml = r##"
version = 1
name = "t"
[canvas]
width = 1920
height = 1080
fps = 60
[[scenes]]
id = "a"
items = [
  { id = "box", rect = { x = 0, y = 0, width = 100, height = 100 },
    enter = { keyframes = "fade-in", duration_ms = 200 },
    exit = { keyframes = "fade-out", duration_ms = 200 } }
]
[recording]
folder = "."
[recording.program]
enabled = false
encoder = { codec = "hevc", quality = 70 }
"##;

        // Huge iterations (1e30) on exit must be rejected without overflowing.
        let mut setup = crate::Setup::from_toml(base_toml).unwrap();
        setup.scenes[0].items[0].exit.as_mut().unwrap().iterations = Iterations::Count(1e30);
        let issues = setup.validate();
        assert!(
            issues
                .iter()
                .any(|i| i.path == "scenes[0].items[0].exit.duration_ms"
                    && i.message.contains("10 s")),
            "{issues:?}"
        );

        // u32::MAX duration_ms on exit must be rejected.
        let mut setup = crate::Setup::from_toml(base_toml).unwrap();
        setup.scenes[0].items[0].exit.as_mut().unwrap().duration_ms = u32::MAX;
        let issues = setup.validate();
        assert!(
            issues
                .iter()
                .any(|i| i.path == "scenes[0].items[0].exit.duration_ms"
                    && i.message.contains("10000 ms")),
            "{issues:?}"
        );

        // delay_ms + duration_ms * iterations > 10 s must be rejected.
        let mut setup = crate::Setup::from_toml(base_toml).unwrap();
        {
            let exit = setup.scenes[0].items[0].exit.as_mut().unwrap();
            exit.delay_ms = 6_000;
            exit.duration_ms = 2_500;
            exit.iterations = Iterations::Count(2.0);
        }
        let issues = setup.validate();
        assert!(
            issues
                .iter()
                .any(|i| i.path == "scenes[0].items[0].exit.duration_ms"),
            "{issues:?}"
        );

        // Non-finite float count on exit is rejected on iterations.
        let mut setup = crate::Setup::from_toml(base_toml).unwrap();
        setup.scenes[0].items[0].exit.as_mut().unwrap().iterations =
            Iterations::Count(f32::INFINITY);
        let issues = setup.validate();
        assert!(
            issues
                .iter()
                .any(|i| i.path == "scenes[0].items[0].exit.iterations"),
            "{issues:?}"
        );

        // Same finite cap applies to enter.
        let mut setup = crate::Setup::from_toml(base_toml).unwrap();
        setup.scenes[0].items[0].enter.as_mut().unwrap().duration_ms = u32::MAX;
        let issues = setup.validate();
        assert!(
            issues
                .iter()
                .any(|i| i.path == "scenes[0].items[0].enter.duration_ms"),
            "{issues:?}"
        );

        let mut setup = crate::Setup::from_toml(base_toml).unwrap();
        setup.scenes[0].items[0].enter.as_mut().unwrap().iterations = Iterations::Infinite;
        let issues = setup.validate();
        assert!(
            issues
                .iter()
                .any(|i| i.path == "scenes[0].items[0].enter.iterations"),
            "{issues:?}"
        );

        // Exact 10 s boundary (delay_ms + duration_ms * iterations == 10_000) is accepted.
        let mut setup = crate::Setup::from_toml(base_toml).unwrap();
        let item = &mut setup.scenes[0].items[0];
        for anim in [item.enter.as_mut().unwrap(), item.exit.as_mut().unwrap()] {
            anim.delay_ms = 2_000;
            anim.duration_ms = 4_000;
            anim.iterations = Iterations::Count(2.0);
        }
        assert!(setup.validate().is_empty(), "{:?}", setup.validate());
    }
}
