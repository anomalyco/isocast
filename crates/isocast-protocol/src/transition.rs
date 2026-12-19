//! Scene transitions, as OBS has them, by `kind`: how the program changes
//! from the scene on air to the next. The setup has a default
//! (`transition`), a scene can override it for switches to that scene
//! (`scenes[].transition`), and a switch can name its own.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Color, Issues};

/// How the program changes from one scene to the next.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(remote = "Self")]
pub struct Transition {
    #[serde(flatten)]
    pub kind: TransitionKind,
    /// How long it takes, in milliseconds (300 if absent, at most 10 s). A
    /// cut ignores it, and a stinger lasts as long as its video.
    #[serde(default = "default_duration")]
    pub duration_ms: u32,
    /// Freeze the outgoing scene on the exact tick the transition begins so
    /// it holds that still frame (or pose for `move`) while the incoming
    /// scene runs live underneath. Ignored on `cut`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub freeze_before: bool,
    /// Fields its kind doesn't have, kept for validation to report.
    #[serde(flatten)]
    #[schemars(skip)]
    pub unknown: crate::UnknownFields,
}

crate::fields::keep_unknown_fields!(Transition, kind, TransitionKind);

/// The longest a transition may take.
pub const MAX_TRANSITION_MS: u32 = 10_000;

/// The longest per-item stagger on a `move` transition.
pub const MAX_STAGGER_MS: u32 = 2_000;

fn default_duration() -> u32 {
    300
}

impl Transition {
    /// Straight to the next scene: a cut, or anything but a stinger that
    /// takes no time.
    pub fn is_cut(&self) -> bool {
        match self.kind {
            TransitionKind::Cut => true,
            TransitionKind::Stinger(_) => false,
            _ => self.duration_ms == 0,
        }
    }

    /// A crossfade lasting `ms` milliseconds.
    pub fn fade(ms: u32) -> Self {
        Self {
            kind: TransitionKind::Fade,
            duration_ms: ms,
            freeze_before: false,
            unknown: crate::UnknownFields::new(),
        }
    }

    /// Report fields its kind doesn't have, as at `path`.
    pub(crate) fn check_unknown(&self, path: &str, issues: &mut Issues) {
        crate::fields::report(
            issues,
            path,
            &self.unknown,
            &format!("a {} transition", self.kind.label()),
            self.kind.fields(),
            &["kind", "duration_ms", "freeze_before"],
        );
    }

    /// The problems with this transition, as at `path` (like
    /// `scenes[1].transition`).
    pub fn issues(&self, path: &str) -> Vec<crate::Issue> {
        let mut issues = Issues::default();
        self.check(path, &mut issues);
        issues.0
    }

    /// The problems with this transition, also validating keyframe set ids
    /// against `keyframes` (and built-ins).
    pub fn issues_with_keyframes(&self, path: &str, keyframes: &[&str]) -> Vec<crate::Issue> {
        let mut issues = Issues::default();
        self.check_with_keyframes(path, keyframes, &mut issues);
        issues.0
    }

    pub(crate) fn check(&self, path: &str, issues: &mut Issues) {
        self.check_inner(path, None, issues);
    }

    pub(crate) fn check_with_keyframes(&self, path: &str, keyframes: &[&str], issues: &mut Issues) {
        self.check_inner(path, Some(keyframes), issues);
    }

    fn check_inner(&self, path: &str, keyframes: Option<&[&str]>, issues: &mut Issues) {
        self.check_unknown(path, issues);
        let stinger = matches!(self.kind, TransitionKind::Stinger(_));
        if !stinger && self.duration_ms > MAX_TRANSITION_MS {
            issues.add(
                format!("{path}.duration_ms"),
                format!("{} ms is longer than 10 s", self.duration_ms),
            );
        }
        match &self.kind {
            TransitionKind::Cut | TransitionKind::Fade => {}
            TransitionKind::Swipe(Swipe { easing, .. })
            | TransitionKind::Slide(Slide { easing, .. }) => {
                easing.check(&format!("{path}.easing"), issues);
            }
            TransitionKind::Move(Move { easing, stagger_ms }) => {
                easing.check(&format!("{path}.easing"), issues);
                if *stagger_ms > MAX_STAGGER_MS {
                    issues.add(
                        format!("{path}.stagger_ms"),
                        format!("{stagger_ms} ms is longer than {MAX_STAGGER_MS} ms"),
                    );
                }
            }
            TransitionKind::FadeToColor(fade) => {
                if fade.color.rgba().is_none() {
                    issues.add(
                        format!("{path}.color"),
                        format!(
                            "{:?} is not a colour; use #rgb, #rrggbb or #rrggbbaa",
                            fade.color.0
                        ),
                    );
                }
                if !(0.0..=100.0).contains(&fade.switch_point) {
                    issues.add(
                        format!("{path}.switch_point"),
                        format!("{} is out of range; use 0 to 100 (%)", fade.switch_point),
                    );
                }
            }
            TransitionKind::LumaWipe(wipe) => {
                if !(0.0..=1.0).contains(&wipe.softness) {
                    issues.add(
                        format!("{path}.softness"),
                        format!("{} is out of range; use 0 to 1", wipe.softness),
                    );
                }
                if wipe.image.as_deref() == Some("") {
                    issues.add(
                        format!("{path}.image"),
                        "give a picture file, or leave image out to use the pattern",
                    );
                }
            }
            TransitionKind::Stinger(stinger) => {
                if stinger.file.is_empty() {
                    issues.add(format!("{path}.file"), "give the stinger's video file");
                }
                if stinger.matte.is_some() && stinger.cut_point_ms.is_some() {
                    issues.add(
                        format!("{path}.cut_point_ms"),
                        "with a matte the matte switches the scenes, so there is no cut \
                         point; remove one of them",
                    );
                }
            }
            TransitionKind::Keyframes(kf) => {
                kf.easing.check(&format!("{path}.easing"), issues);
                for (field, id) in [("exit", &kf.exit), ("enter", &kf.enter)] {
                    if let Some(id) = id {
                        if let Some(known) = keyframes {
                            crate::animation::check_keyframe_id(
                                format!("{path}.{field}"),
                                id,
                                known,
                                issues,
                            );
                        } else if id.is_empty() {
                            issues.add(
                                format!("{path}.{field}"),
                                "give a keyframe set id, or leave it out",
                            );
                        }
                    }
                }
            }
            TransitionKind::Shader(shader) => {
                shader.easing.check(&format!("{path}.easing"), issues);
                crate::filter::check_shader_file(path, &shader.file, issues);
            }
        }
    }

    /// The file it reads (a luma wipe's picture, a stinger's video, or a shader's WGSL file).
    pub fn file(&self) -> Option<&str> {
        match &self.kind {
            TransitionKind::LumaWipe(wipe) => wipe.image.as_deref(),
            TransitionKind::Stinger(stinger) => Some(&stinger.file),
            TransitionKind::Shader(shader) => Some(&shader.file),
            _ => None,
        }
    }

    pub(crate) fn files_mut(&mut self) -> Option<&mut String> {
        match &mut self.kind {
            TransitionKind::LumaWipe(wipe) => wipe.image.as_mut(),
            TransitionKind::Stinger(stinger) => Some(&mut stinger.file),
            TransitionKind::Shader(shader) => Some(&mut shader.file),
            _ => None,
        }
    }
}

impl crate::Setup {
    /// Every transition the setup names, with its field path: the setup's,
    /// each scene's `transition` and `transition_from` entries, and the
    /// collection's presets.
    pub fn transitions(&self) -> Vec<(String, &Transition)> {
        let mut out = vec![("transition".to_string(), &self.transition)];
        for (i, scene) in self.scenes.iter().enumerate() {
            if let Some(transition) = scene.transition.as_ref() {
                out.push((format!("scenes[{i}].transition"), transition));
            }
            for (from, transition) in &scene.transition_from {
                out.push((format!("scenes[{i}].transition_from.{from}"), transition));
            }
        }
        for (name, preset) in &self.transition_presets {
            out.push((format!("transition_presets.{name}"), preset));
        }
        out
    }

    /// Resolve the transition for a switch to `to` (from `from`, if any),
    /// with optional switch-level override `explicit`.
    /// Precedence: switch's own > `to.transition_from[from]` > `to.transition` > setup's.
    pub fn resolve_transition(
        &self,
        from: Option<&str>,
        to: &str,
        explicit: Option<&Transition>,
    ) -> Transition {
        if let Some(transition) = explicit {
            return transition.clone();
        }
        if let Some(scene) = self.scenes.iter().find(|s| s.id == to) {
            if let Some(from) = from
                && let Some(transition) = scene.transition_from.get(from)
            {
                return transition.clone();
            }
            if let Some(transition) = &scene.transition {
                return transition.clone();
            }
        }
        self.transition.clone()
    }
}

/// What a transition does, by `kind`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind")]
pub enum TransitionKind {
    /// Straight to the next scene.
    #[default]
    #[serde(rename = "cut")]
    Cut,
    /// The next scene fades in over the current one.
    #[serde(rename = "fade")]
    Fade,
    /// The next scene slides in over the current one, or the current one
    /// slides away to uncover it.
    #[serde(rename = "swipe")]
    Swipe(Swipe),
    /// The next scene pushes the current one off the canvas.
    #[serde(rename = "slide")]
    Slide(Slide),
    /// The current scene fades to a colour, then the colour fades to the
    /// next scene.
    #[serde(rename = "fade_to_color")]
    FadeToColor(FadeToColor),
    /// The next scene appears in the order of a greyscale pattern's
    /// brightness, dark first.
    #[serde(rename = "luma_wipe")]
    LumaWipe(LumaWipe),
    /// A video plays over the switch, hiding it (OBS's Stinger).
    #[serde(rename = "stinger")]
    Stinger(Stinger),
    /// Items in both scenes (the same id, showing the same thing) move,
    /// resize, turn and fade to their new place; the others play their own
    /// enter/exit animation or fade out or in.
    #[serde(rename = "move")]
    Move(Move),
    /// Keyframe sets played on the outgoing and incoming scenes' canvases.
    #[serde(rename = "keyframes")]
    Keyframes(KeyframesTransition),
    /// Custom WGSL fragment shader transition (Shader ABI 1).
    #[serde(rename = "shader")]
    Shader(ShaderTransition),
}

impl TransitionKind {
    /// Every kind's name, as setups write it.
    pub const NAMES: &[&str] = &[
        "cut",
        "fade",
        "swipe",
        "slide",
        "fade_to_color",
        "luma_wipe",
        "stinger",
        "move",
        "keyframes",
        "shader",
    ];

    /// Where `value`, a transition of the kind named `name`, is wrong in
    /// that kind's fields (see [`crate::located`]).
    pub(crate) fn locate(name: &str, value: &serde_json::Value) -> Option<crate::located::Located> {
        use crate::located::from_value;
        match name {
            "swipe" => from_value::<Swipe>(value).err(),
            "slide" => from_value::<Slide>(value).err(),
            "fade_to_color" => from_value::<FadeToColor>(value).err(),
            "luma_wipe" => from_value::<LumaWipe>(value).err(),
            "stinger" => from_value::<Stinger>(value).err(),
            "move" => from_value::<Move>(value).err(),
            "keyframes" => from_value::<KeyframesTransition>(value).err(),
            "shader" => from_value::<ShaderTransition>(value).err(),
            _ => None,
        }
    }

    /// The kind's own fields, as setups write them.
    pub fn fields(&self) -> &'static [String] {
        static FIELDS: std::sync::OnceLock<Vec<Vec<String>>> = std::sync::OnceLock::new();
        let table = FIELDS.get_or_init(|| {
            use crate::fields::names;
            vec![
                Vec::new(),
                Vec::new(),
                names::<Swipe>(),
                names::<Slide>(),
                names::<FadeToColor>(),
                names::<LumaWipe>(),
                names::<Stinger>(),
                names::<Move>(),
                names::<KeyframesTransition>(),
                names::<ShaderTransition>(),
            ]
        });
        let index = Self::NAMES.iter().position(|name| *name == self.label());
        &table[index.unwrap_or_default()]
    }

    /// The kind's name, as setups write it.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Cut => "cut",
            Self::Fade => "fade",
            Self::Swipe(_) => "swipe",
            Self::Slide(_) => "slide",
            Self::FadeToColor(_) => "fade_to_color",
            Self::LumaWipe(_) => "luma_wipe",
            Self::Stinger(_) => "stinger",
            Self::Move(_) => "move",
            Self::Keyframes(_) => "keyframes",
            Self::Shader(_) => "shader",
        }
    }
}

/// How a scene item appears when it becomes visible, or disappears when
/// hidden (OBS's show and hide transitions).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ItemTransition {
    pub kind: ItemTransitionKind,
    /// How long it takes, in milliseconds (300 if absent, at most 10 s).
    #[serde(default = "item_transition_ms")]
    pub duration_ms: u32,
    /// Where a slide comes in from (or goes out to): `left` (the default),
    /// `right`, `up` or `down`.
    #[serde(default, skip_serializing_if = "is_left")]
    pub direction: Direction,
    #[serde(default, skip_serializing_if = "is_ease_in_out")]
    pub easing: Easing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ItemTransitionKind {
    /// Fades in or out.
    Fade,
    /// The picture slides in from (or out to) a side of the item, within
    /// the item's rect.
    Slide,
}

fn item_transition_ms() -> u32 {
    300
}

fn is_left(direction: &Direction) -> bool {
    *direction == Direction::Left
}

fn is_ease_in_out(easing: &Easing) -> bool {
    *easing == Easing::EaseInOut
}

impl ItemTransition {
    /// How the item looks `progress` (0 to 1) of the way through showing
    /// (`showing`) or hiding: its opacity, and how far its picture is moved
    /// out of its rect, as fractions of its width and height.
    pub fn look(&self, showing: bool, progress: f32) -> (f32, [f32; 2]) {
        let shown = self.easing.apply(match showing {
            true => progress,
            false => 1.0 - progress,
        });
        match self.kind {
            ItemTransitionKind::Fade => (shown, [0.0; 2]),
            ItemTransitionKind::Slide => {
                let out = 1.0 - shown;
                let shift = match self.direction {
                    Direction::Left => [-out, 0.0],
                    Direction::Right => [out, 0.0],
                    Direction::Up => [0.0, -out],
                    Direction::Down => [0.0, out],
                };
                (1.0, shift)
            }
        }
    }
}

/// Which way something moves across the canvas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    #[default]
    Left,
    Right,
    Up,
    Down,
}

/// How motion speeds up and slows down: one of four names, CSS's
/// `cubic-bezier()` and `steps()`, or a damped harmonic oscillator `spring`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(from = "EasingForm", into = "EasingForm")]
pub enum Easing {
    /// At an even speed.
    Linear,
    /// Starting slowly.
    EaseIn,
    /// Ending slowly.
    EaseOut,
    /// Starting and ending slowly (cubic).
    #[default]
    EaseInOut,
    /// CSS's `cubic-bezier(x1, y1, x2, y2)`: a curve from (0, 0) to (1, 1)
    /// through those two control points, time across and progress up.
    CubicBezier([f32; 4]),
    /// CSS's `steps(n, position)`: `n` equal steps, jumping where
    /// `position` says.
    Steps(u32, StepPosition),
    /// Analytic damped harmonic oscillator (`m·x'' + c·x' + k·(x - target) = 0`):
    /// `{ spring = { stiffness = 170, damping = 26, mass = 1 } }`.
    Spring {
        stiffness: f32,
        damping: f32,
        mass: f32,
    },
}

/// Default spring stiffness (N/m).
pub const DEFAULT_SPRING_STIFFNESS: f32 = 170.0;
/// Default spring damping (N·s/m).
pub const DEFAULT_SPRING_DAMPING: f32 = 26.0;
/// Default spring mass (kg).
pub const DEFAULT_SPRING_MASS: f32 = 1.0;

fn default_spring_stiffness() -> f32 {
    DEFAULT_SPRING_STIFFNESS
}

fn default_spring_damping() -> f32 {
    DEFAULT_SPRING_DAMPING
}

fn default_spring_mass() -> f32 {
    DEFAULT_SPRING_MASS
}

/// Where `steps` jumps (CSS's `jump-start`, `jump-end`, `jump-both` and
/// `jump-none`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepPosition {
    /// At the start of each step: the first jump is at once.
    Start,
    /// At the end of each step: the last jump is at the end.
    #[default]
    End,
    /// At both ends: n + 1 levels, from 0 to 1, each held as long.
    Both,
    /// At neither: n levels from 0 to 1, the first and last held as long as
    /// the others.
    None,
}

impl StepPosition {
    fn is_end(&self) -> bool {
        *self == Self::End
    }
}

/// How an easing is written in a setup.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(
    untagged,
    expecting = "an easing: \"linear\", \"ease_in\", \"ease_out\", \"ease_in_out\", \
                 { cubic_bezier = [x1, y1, x2, y2] }, { steps = n, position = \"end\" } or \
                 { spring = { stiffness = 170, damping = 26, mass = 1 } }"
)]
enum EasingForm {
    Named(EasingName),
    CubicBezier(CubicBezierForm),
    Steps(StepsForm),
    Spring(SpringForm),
}

/// How motion speeds up and slows down over a transition.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum EasingName {
    /// At an even speed.
    Linear,
    /// Starting slowly.
    EaseIn,
    /// Ending slowly.
    EaseOut,
    /// Starting and ending slowly (cubic).
    EaseInOut,
}

/// CSS's `cubic-bezier()`: `{ cubic_bezier = [x1, y1, x2, y2] }`, the two
/// control points of a curve from (0, 0) to (1, 1), time across (x1 and
/// x2 from 0 to 1) and progress up (y1 and y2 may overshoot).
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CubicBezierForm {
    cubic_bezier: [f32; 4],
}

/// CSS's `steps()`: `{ steps = 4 }` or `{ steps = 4, position = "start" }`.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StepsForm {
    /// How many steps (at least 1; 2 with `position = "none"`).
    steps: u32,
    /// Where each step jumps: `start`, `end` (the default), `both` or
    /// `none`.
    #[serde(default, skip_serializing_if = "StepPosition::is_end")]
    position: StepPosition,
}

/// Parameters for a damped harmonic oscillator spring.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SpringParams {
    /// Spring stiffness (> 0, finite; 170 if absent).
    #[serde(default = "default_spring_stiffness")]
    stiffness: f32,
    /// Damping coefficient (> 0, finite; 26 if absent).
    #[serde(default = "default_spring_damping")]
    damping: f32,
    /// Mass (> 0, finite; 1 if absent).
    #[serde(default = "default_spring_mass")]
    mass: f32,
}

/// Spring easing: `{ spring = { stiffness = 170, damping = 26, mass = 1 } }`.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SpringForm {
    spring: SpringParams,
}

impl From<EasingForm> for Easing {
    fn from(form: EasingForm) -> Self {
        match form {
            EasingForm::Named(EasingName::Linear) => Self::Linear,
            EasingForm::Named(EasingName::EaseIn) => Self::EaseIn,
            EasingForm::Named(EasingName::EaseOut) => Self::EaseOut,
            EasingForm::Named(EasingName::EaseInOut) => Self::EaseInOut,
            EasingForm::CubicBezier(form) => Self::CubicBezier(form.cubic_bezier),
            EasingForm::Steps(form) => Self::Steps(form.steps, form.position),
            EasingForm::Spring(form) => Self::Spring {
                stiffness: form.spring.stiffness,
                damping: form.spring.damping,
                mass: form.spring.mass,
            },
        }
    }
}

impl From<Easing> for EasingForm {
    fn from(easing: Easing) -> Self {
        match easing {
            Easing::Linear => Self::Named(EasingName::Linear),
            Easing::EaseIn => Self::Named(EasingName::EaseIn),
            Easing::EaseOut => Self::Named(EasingName::EaseOut),
            Easing::EaseInOut => Self::Named(EasingName::EaseInOut),
            Easing::CubicBezier(cubic_bezier) => {
                Self::CubicBezier(CubicBezierForm { cubic_bezier })
            }
            Easing::Steps(steps, position) => Self::Steps(StepsForm { steps, position }),
            Easing::Spring {
                stiffness,
                damping,
                mass,
            } => Self::Spring(SpringForm {
                spring: SpringParams {
                    stiffness,
                    damping,
                    mass,
                },
            }),
        }
    }
}

/// Exact analytic damped harmonic oscillator solution for
/// `m·x'' + c·x' + k·(x - target) = 0` with initial conditions `(x0, v0)` at
/// `t = 0`, returning `(value, velocity)` at `t_sec`. Handles underdamped,
/// critically damped, and overdamped regimes with zero allocations.
pub fn spring_eval(
    stiffness: f32,
    damping: f32,
    mass: f32,
    t_sec: f32,
    x0: f32,
    v0: f32,
    target: f32,
) -> (f32, f32) {
    if !t_sec.is_finite() || t_sec <= 0.0 {
        return (x0, v0);
    }
    let k = f64::from(stiffness);
    let c = f64::from(damping);
    let m = f64::from(mass);
    if !k.is_finite() || !c.is_finite() || !m.is_finite() || k <= 0.0 || c <= 0.0 || m <= 0.0 {
        return (target, 0.0);
    }
    let t = f64::from(t_sec);
    let y0 = f64::from(x0) - f64::from(target);
    let v0 = f64::from(v0);
    let omega0 = (k / m).sqrt();
    let zeta = c / (2.0 * (k * m).sqrt());
    const CRIT_EPS: f64 = 1e-6;

    let (y, dy) = if zeta < 1.0 - CRIT_EPS {
        // Underdamped: y(t) = e^(-zeta*omega0*t) * (A*cos(wd*t) + B*sin(wd*t))
        let decay_exp = -zeta * omega0 * t;
        if decay_exp < -700.0 {
            (0.0, 0.0)
        } else {
            let decay = decay_exp.exp();
            let wd = omega0 * (1.0 - zeta * zeta).sqrt();
            let a = y0;
            let b = (v0 + zeta * omega0 * y0) / wd;
            let (sin, cos) = (wd * t).sin_cos();
            let y = decay * (a * cos + b * sin);
            let dy =
                decay * ((-zeta * omega0 * a + wd * b) * cos + (-zeta * omega0 * b - wd * a) * sin);
            (y, dy)
        }
    } else if zeta <= 1.0 + CRIT_EPS {
        // Critically damped: y(t) = e^(-omega0*t) * (A + B*t)
        let decay_exp = -omega0 * t;
        if decay_exp < -700.0 {
            (0.0, 0.0)
        } else {
            let decay = decay_exp.exp();
            let a = y0;
            let b = v0 + omega0 * y0;
            let poly = a + b * t;
            let y = decay * poly;
            let dy = decay * (b - omega0 * poly);
            (y, dy)
        }
    } else {
        // Overdamped: y(t) = C1*e^(r1*t) + C2*e^(r2*t), r2 < r1 < 0.
        // Compute r1 via Vieta's identity (r1 * r2 = k / m) to avoid
        // catastrophic cancellation when zeta is very large.
        let s = omega0 * (zeta * zeta - 1.0).sqrt();
        let r2 = -zeta * omega0 - s;
        let r1 = (k / m) / r2;
        let c1 = (v0 - r2 * y0) / (r1 - r2);
        let c2 = y0 - c1;
        let e1 = if r1 * t < -700.0 { 0.0 } else { (r1 * t).exp() };
        let e2 = if r2 * t < -700.0 { 0.0 } else { (r2 * t).exp() };
        let y = c1 * e1 + c2 * e2;
        let dy = c1 * r1 * e1 + c2 * r2 * e2;
        (y, dy)
    };
    ((f64::from(target) + y) as f32, dy as f32)
}

/// Whether a spring state `(x, v)` has settled within `(pos_tol, vel_tol)` of
/// `target`. Uses the exact energy envelope `sqrt((x - target)^2 + (m/k)*v^2)`
/// so an underdamped oscillator passing through `target` with high velocity is
/// never falsely considered settled.
#[allow(clippy::too_many_arguments)]
pub fn spring_settled(
    stiffness: f32,
    damping: f32,
    mass: f32,
    x: f32,
    v: f32,
    target: f32,
    pos_tol: f32,
    vel_tol: f32,
) -> bool {
    let dx = f64::from(x) - f64::from(target);
    let dv = f64::from(v);
    let k = f64::from(stiffness);
    let c = f64::from(damping);
    let m = f64::from(mass);
    if !k.is_finite()
        || !c.is_finite()
        || !m.is_finite()
        || k <= 0.0
        || c <= 0.0
        || m <= 0.0
        || !dx.is_finite()
        || !dv.is_finite()
    {
        return true;
    }
    let max_excursion = (dx * dx + (m / k) * dv * dv).sqrt();
    max_excursion <= f64::from(pos_tol) && dv.abs() <= f64::from(vel_tol)
}

/// Deterministic settling duration in seconds for a unit spring step
/// (`0 -> 1`, `v0 = 0`) to stay within `1e-3` of `1.0`, capped at
/// `MAX_TRANSITION_MS / 1000` (10 s).
pub fn spring_settling_secs(stiffness: f32, damping: f32, mass: f32) -> f32 {
    const TOL: f64 = 1e-3;
    const MAX_SECS: f64 = MAX_TRANSITION_MS as f64 / 1000.0;
    let k = f64::from(stiffness);
    let c = f64::from(damping);
    let m = f64::from(mass);
    if !k.is_finite() || !c.is_finite() || !m.is_finite() || k <= 0.0 || c <= 0.0 || m <= 0.0 {
        return 0.0;
    }
    let omega0 = (k / m).sqrt();
    let zeta = c / (2.0 * (k * m).sqrt());
    let secs = if zeta < 1.0 - 1e-6 {
        // Envelope bound: (1 / sqrt(1 - zeta^2)) * e^(-zeta * omega0 * t) <= TOL
        let amp = 1.0 / (1.0 - zeta * zeta).sqrt();
        (amp / TOL).ln() / (zeta * omega0)
    } else if zeta <= 1.0 + 1e-6 {
        // (1 + u) * e^(-u) <= TOL -> solve u by Newton iterations from u = 10.
        let mut u = 10.0f64;
        for _ in 0..8 {
            let f = (1.0 + u) * (-u).exp() - TOL;
            let df = -u * (-u).exp();
            if df.abs() < 1e-18 {
                break;
            }
            u -= f / df;
        }
        u / omega0
    } else {
        // Slower root dominates: C1 * e^(r1 * t) <= TOL.
        // Vieta's identity keeps r1 accurate at arbitrarily large damping.
        let s = omega0 * (zeta * zeta - 1.0).sqrt();
        let r2 = -zeta * omega0 - s;
        let r1 = (k / m) / r2;
        let c1 = (-r2 / (r1 - r2)).abs().max(1.0);
        (c1 / TOL).ln() / (-r1)
    };
    secs.clamp(1e-3, MAX_SECS) as f32
}

impl Easing {
    /// How far motion has got when `t` (0 to 1) of the time has passed. The
    /// four names keep their cubic formulas; a cubic Bézier or underdamped
    /// spring may overshoot 0 and 1.
    pub fn apply(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Self::Linear => t,
            Self::EaseIn => t * t * t,
            Self::EaseOut => 1.0 - (1.0 - t).powi(3),
            Self::EaseInOut if t < 0.5 => 4.0 * t * t * t,
            Self::EaseInOut => 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0,
            Self::CubicBezier([x1, y1, x2, y2]) => cubic_bezier(x1, y1, x2, y2, t),
            Self::Steps(steps, position) => stepped(steps, position, t),
            Self::Spring {
                stiffness,
                damping,
                mass,
            } => {
                if t <= 0.0 {
                    0.0
                } else if t >= 1.0 {
                    1.0
                } else {
                    let duration = spring_settling_secs(stiffness, damping, mass);
                    spring_eval(stiffness, damping, mass, t * duration, 0.0, 0.0, 1.0).0
                }
            }
        }
    }

    /// Instantaneous rate `d(apply(t))/dt` with respect to normalized time
    /// `t` in `[0, 1]` (used to carry continuous velocity into retargeted
    /// springs).
    pub fn derivative(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Self::Linear => 1.0,
            Self::EaseIn => 3.0 * t * t,
            Self::EaseOut => 3.0 * (1.0 - t) * (1.0 - t),
            Self::EaseInOut if t < 0.5 => 12.0 * t * t,
            Self::EaseInOut => 12.0 * (1.0 - t) * (1.0 - t),
            Self::CubicBezier([x1, y1, x2, y2]) => cubic_bezier_slope(x1, y1, x2, y2, t),
            Self::Steps(_, _) => 0.0,
            Self::Spring {
                stiffness,
                damping,
                mass,
            } => {
                let duration = spring_settling_secs(stiffness, damping, mass);
                let (_, v) = spring_eval(stiffness, damping, mass, t * duration, 0.0, 0.0, 1.0);
                v * duration
            }
        }
    }

    /// Report what is wrong with it at `path`: control points' times
    /// outside 0 to 1, too few steps, or non-positive/non-finite spring params.
    pub(crate) fn check(&self, path: &str, issues: &mut Issues) {
        match *self {
            Self::CubicBezier(points) => {
                if points.iter().any(|value| !value.is_finite()) {
                    issues.add(
                        format!("{path}.cubic_bezier"),
                        "give four numbers: [x1, y1, x2, y2]",
                    );
                } else if !(0.0..=1.0).contains(&points[0]) || !(0.0..=1.0).contains(&points[2]) {
                    issues.add(
                        format!("{path}.cubic_bezier"),
                        format!(
                            "x1 and x2 (the first and third numbers) are times, from 0 to 1, \
                             and these are {} and {}",
                            points[0], points[2]
                        ),
                    );
                }
            }
            Self::Steps(steps, position) => {
                let least = if position == StepPosition::None { 2 } else { 1 };
                if steps < least {
                    issues.add(
                        format!("{path}.steps"),
                        match position {
                            StepPosition::None => "give at least 2 steps with position \"none\"",
                            _ => "give at least 1 step",
                        },
                    );
                }
            }
            Self::Spring {
                stiffness,
                damping,
                mass,
            } => {
                if !stiffness.is_finite() || stiffness <= 0.0 {
                    issues.add(
                        format!("{path}.spring.stiffness"),
                        "stiffness must be a positive finite number",
                    );
                }
                if !damping.is_finite() || damping <= 0.0 {
                    issues.add(
                        format!("{path}.spring.damping"),
                        "damping must be a positive finite number so the spring settles",
                    );
                }
                if !mass.is_finite() || mass <= 0.0 {
                    issues.add(
                        format!("{path}.spring.mass"),
                        "mass must be a positive finite number",
                    );
                }
            }
            _ => {}
        }
    }
}

/// CSS's `cubic-bezier(x1, y1, x2, y2)` at time `t` (0 to 1): the curve's
/// x solved for `t` (Newton's method, then halving), then its y.
fn cubic_bezier(x1: f32, y1: f32, x2: f32, y2: f32, t: f32) -> f32 {
    let [x1, y1, x2, y2, x] = [x1, y1, x2, y2, t].map(f64::from);
    // B(s) = 3(1 - s)²s·p1 + 3(1 - s)s²·p2 + s³, as a polynomial in s.
    let coefficients = |p1: f64, p2: f64| {
        let c = 3.0 * p1;
        let b = 3.0 * (p2 - p1) - c;
        (1.0 - c - b, b, c)
    };
    let (ax, bx, cx) = coefficients(x1, x2);
    let (ay, by, cy) = coefficients(y1, y2);
    let curve_x = |s: f64| ((ax * s + bx) * s + cx) * s;
    let slope_x = |s: f64| (3.0 * ax * s + 2.0 * bx) * s + cx;
    let curve_y = |s: f64| ((ay * s + by) * s + cy) * s;
    const CLOSE: f64 = 1e-9;
    let mut s = x;
    for _ in 0..8 {
        let error = curve_x(s) - x;
        if error.abs() < CLOSE {
            return curve_y(s) as f32;
        }
        let slope = slope_x(s);
        if slope.abs() < 1e-9 {
            break;
        }
        s -= error / slope;
    }
    // x rises from 0 to 1 (its control points' times are within 0 to 1),
    // so halving always finds it.
    let (mut low, mut high) = (0.0, 1.0);
    s = x;
    for _ in 0..64 {
        let at = curve_x(s);
        if (at - x).abs() < CLOSE {
            break;
        }
        if at < x {
            low = s;
        } else {
            high = s;
        }
        s = (low + high) / 2.0;
    }
    curve_y(s) as f32
}

/// Slope `dy/dx` of CSS's `cubic-bezier(x1, y1, x2, y2)` at `t` (0 to 1).
fn cubic_bezier_slope(x1: f32, y1: f32, x2: f32, y2: f32, t: f32) -> f32 {
    const H: f32 = 1e-3;
    let a = (t - H).max(0.0);
    let b = (t + H).min(1.0);
    if (b - a).abs() < 1e-6 {
        return 0.0;
    }
    (cubic_bezier(x1, y1, x2, y2, b) - cubic_bezier(x1, y1, x2, y2, a)) / (b - a)
}

/// CSS's `steps(steps, position)` at time `t` (0 to 1).
fn stepped(steps: u32, position: StepPosition, t: f32) -> f32 {
    let steps = steps.max(1) as f32;
    let mut step = (t * steps).floor();
    if matches!(position, StepPosition::Start | StepPosition::Both) {
        step += 1.0;
    }
    let jumps = match position {
        StepPosition::Start | StepPosition::End => steps,
        StepPosition::Both => steps + 1.0,
        StepPosition::None => (steps - 1.0).max(1.0),
    };
    step.min(jumps) / jumps
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Swipe {
    /// Which way the moving scene goes: left (it comes in from the right
    /// edge, or leaves by the left), right, up or down.
    #[serde(default)]
    pub direction: Direction,
    /// The next scene slides in over the current one (true, the default),
    /// or the current one slides away to uncover the next (false).
    #[serde(default = "yes")]
    pub swipe_in: bool,
    #[serde(default)]
    pub easing: Easing,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Slide {
    /// Which way both scenes move: left (the next comes in from the right
    /// edge), right, up or down.
    #[serde(default)]
    pub direction: Direction,
    #[serde(default)]
    pub easing: Easing,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FadeToColor {
    /// The colour passed through (`#rgb` or `#rrggbb`; black by default).
    #[serde(default = "black")]
    pub color: Color,
    /// How far through the transition, 0 to 100 (%), the colour is at its
    /// fullest and the scenes switch behind it.
    #[serde(default = "half")]
    pub switch_point: f32,
}

impl Default for FadeToColor {
    fn default() -> Self {
        Self {
            color: black(),
            switch_point: half(),
        }
    }
}

/// A built-in greyscale pattern for a luma wipe; the next scene appears
/// where it is darkest first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LumaPattern {
    /// From the left edge to the right.
    #[default]
    Horizontal,
    /// From the top edge to the bottom.
    Vertical,
    /// From the top left corner to the bottom right.
    Diagonal,
    /// From a vertical line down the middle out to the left and right.
    BarnDoorHorizontal,
    /// From a horizontal line across the middle out to the top and bottom.
    BarnDoorVertical,
    /// A rectangle growing from the centre.
    Box,
    /// A circle growing from the centre.
    Circle,
    /// A diamond growing from the centre.
    Diamond,
    /// A hand sweeping clockwise from twelve o'clock.
    Clock,
    /// Eight horizontal bands, each wiping down.
    BlindsHorizontal,
    /// Eight vertical bands, each wiping right.
    BlindsVertical,
    /// A checkerboard of squares wiping right, the white squares after the
    /// black.
    Checkerboard,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LumaWipe {
    #[serde(default)]
    pub pattern: LumaPattern,
    /// Or a picture whose brightness gives the order (dark first),
    /// stretched over the canvas: absolute, `~/...`, or relative to the
    /// setup file. If it can't be read, the pattern is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// How soft the edge is, 0 (sharp) to 1.
    #[serde(default = "softness")]
    pub softness: f32,
    /// Reverse the order: bright first.
    #[serde(default)]
    pub invert: bool,
}

impl Default for LumaWipe {
    fn default() -> Self {
        Self {
            pattern: LumaPattern::default(),
            image: None,
            softness: softness(),
            invert: false,
        }
    }
}

/// A video played over the switch (OBS's Stinger). It lasts as long as the
/// video. Transparent parts need a video with alpha (ProRes 4444 or HEVC
/// with alpha in a .mov, or VP9 or VP8 with alpha in a .webm, as OBS uses),
/// or a matte.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Stinger {
    /// The video: absolute, `~/...`, or relative to the setup file. It
    /// must be in the setup's transitions when a recording starts, which
    /// loads it.
    pub file: String,
    /// When the scenes switch behind the video, in milliseconds from its
    /// start; half way through if absent. Not used with a matte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut_point_ms: Option<u32>,
    /// A track matte in the same video (OBS's track matte): where it is
    /// white the next scene shows, where black the current one, and grey
    /// blends them; the video's other half plays on top.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matte: Option<Matte>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Matte {
    #[serde(default)]
    pub layout: MatteLayout,
    /// Swap black and white.
    #[serde(default)]
    pub invert: bool,
}

/// Where the matte is in the stinger's video.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MatteLayout {
    /// The picture on the left half, the matte on the right.
    #[default]
    SideBySide,
    /// The picture on the top half, the matte below.
    Stacked,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Move {
    #[serde(default)]
    pub easing: Easing,
    /// Delay between successive items starting their motion, in
    /// milliseconds (0 if absent, at most 2000). Items cascade in
    /// deterministic draw order, clamped cleanly inside `duration_ms`.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub stagger_ms: u32,
}

/// Keyframe sets played on the outgoing and incoming scenes' canvases.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct KeyframesTransition {
    /// Keyframe set id played on the outgoing scene's canvas (a setup or
    /// built-in keyframe set id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<String>,
    /// Keyframe set id played on the incoming scene's canvas (a setup or
    /// built-in keyframe set id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enter: Option<String>,
    /// How each stretch between stops speeds up and slows down unless a
    /// stop sets its own (`ease_in_out` if absent).
    #[serde(default, skip_serializing_if = "is_ease_in_out")]
    pub easing: Easing,
}

/// Custom WGSL fragment shader transition (Shader ABI 1).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ShaderTransition {
    /// Path to the `.wgsl` shader file: absolute, `~/...`, or relative to
    /// the setup file.
    pub file: String,
    /// Named parameters matching `struct Params` in the shader (missing fields
    /// default to zero; `#rrggbb` / `#rrggbbaa` strings fill `vec4<f32>`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, serde_json::Value>,
    /// Easing applied to `globals.progress` (0 to 1).
    #[serde(default)]
    pub easing: Easing,
    /// Keep the previous composited transition frame in `prev`
    /// (`sample_prev(uv)`, initialized to `before` on frame 0) for temporal
    /// feedback transitions. Only allocates a feedback texture when enabled or
    /// referenced by the shader.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub feedback: bool,
}

fn yes() -> bool {
    true
}

fn black() -> Color {
    Color("#000000".into())
}

fn half() -> f32 {
    50.0
}

fn softness() -> f32 {
    0.03
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_fade_and_slide_in_and_out() {
        let fade: ItemTransition = toml::from_str("kind = \"fade\"\neasing = \"linear\"").unwrap();
        assert_eq!(fade.duration_ms, 300);
        assert_eq!(fade.look(true, 0.25), (0.25, [0.0, 0.0]));
        assert_eq!(fade.look(false, 0.25), (0.75, [0.0, 0.0]));
        let slide = ItemTransition {
            kind: ItemTransitionKind::Slide,
            duration_ms: 500,
            direction: Direction::Right,
            easing: Easing::Linear,
        };
        // Coming in from the right: three quarters out at the start.
        assert_eq!(slide.look(true, 0.25), (1.0, [0.75, 0.0]));
        // Going out to the right.
        assert_eq!(slide.look(false, 0.25), (1.0, [0.25, 0.0]));
        let up = ItemTransition {
            direction: Direction::Up,
            ..slide
        };
        assert_eq!(up.look(false, 1.0), (1.0, [0.0, -1.0]));
    }

    fn parse(toml: &str) -> Result<Transition, String> {
        toml::from_str(toml).map_err(|err| err.to_string())
    }

    #[test]
    fn transitions_read_their_kind_and_settings() {
        let fade = parse("kind = \"fade\"\nduration_ms = 500").unwrap();
        assert_eq!(fade, Transition::fade(500));
        let swipe = parse("kind = \"swipe\"\ndirection = \"up\"\nswipe_in = false").unwrap();
        assert_eq!(swipe.duration_ms, 300);
        assert_eq!(
            swipe.kind,
            TransitionKind::Swipe(Swipe {
                direction: Direction::Up,
                swipe_in: false,
                easing: Easing::EaseInOut,
            })
        );
        let cut = parse("kind = \"cut\"").unwrap();
        assert!(cut.is_cut());
        // A stinger lasts as long as its video, whatever its duration.
        let stinger = parse("kind = \"stinger\"\nfile = \"a.mov\"\nduration_ms = 0").unwrap();
        assert!(!stinger.is_cut());
    }

    #[test]
    fn presets_are_optional_and_their_files_and_settings_are_checked() {
        let mut setup = crate::Setup::quick(&["test-pattern".into()]).unwrap();
        let legacy = serde_json::to_value(&setup).unwrap();
        assert!(legacy.get("transition_presets").is_none());
        let logo = parse("kind = \"stinger\"\nfile = \"intro.mov\"").unwrap();
        setup.transition_presets.insert("Logo".into(), logo);
        let base = std::path::Path::new("media");
        setup.resolve_paths(base);
        let path = base.join("intro.mov").to_string_lossy().into_owned();
        let files = setup.file_paths();
        assert_eq!(
            files,
            [("transition_presets.Logo".to_string(), path.clone())]
        );
        let all = setup.transitions();
        assert!(all.iter().any(|(_, t)| t.file() == Some(path.as_str())));
        let slow = Transition::fade(MAX_TRANSITION_MS + 1);
        setup.transition_presets.insert("Slow".into(), slow);
        let issues = setup.validate();
        assert!(
            issues
                .iter()
                .any(|i| i.path == "transition_presets.Slow.duration_ms")
        );
    }

    #[test]
    fn unknown_kinds_and_settings_are_refused_with_the_options() {
        let err = parse("kind = \"wipe\"").unwrap_err();
        assert!(
            err.contains("luma_wipe") && err.contains("fade_to_color"),
            "{err}"
        );
        // A field the kind lacks is a problem at its path, listing the
        // kind's fields.
        let slide = parse("kind = \"slide\"\nswipe_in = true").unwrap();
        let issues = slide.issues("t");
        assert_eq!(issues[0].path, "t.swipe_in", "{issues:?}");
        assert!(
            issues[0].message.contains("direction, easing"),
            "{issues:?}"
        );
        let err = parse("kind = \"slide\"\ndirection = \"sideways\"").unwrap_err();
        assert!(err.contains("left"), "{err}");
    }

    #[test]
    fn settings_out_of_range_name_their_field() {
        let wipe = parse("kind = \"luma_wipe\"\nsoftness = 2.0\nduration_ms = 20000").unwrap();
        let paths: Vec<String> = wipe.issues("t").into_iter().map(|i| i.path).collect();
        assert_eq!(paths, ["t.duration_ms", "t.softness"]);
        let fade = parse("kind = \"fade_to_color\"\ncolor = \"red\"\nswitch_point = 120").unwrap();
        let paths: Vec<String> = fade.issues("t").into_iter().map(|i| i.path).collect();
        assert_eq!(paths, ["t.color", "t.switch_point"]);
    }

    #[test]
    fn easing_runs_from_zero_to_one() {
        for easing in [
            Easing::Linear,
            Easing::EaseIn,
            Easing::EaseOut,
            Easing::EaseInOut,
        ] {
            assert_eq!(easing.apply(0.0), 0.0);
            assert!((easing.apply(1.0) - 1.0).abs() < 1e-6);
        }
        assert!((Easing::EaseInOut.apply(0.5) - 0.5).abs() < 1e-6);
        assert!(Easing::EaseIn.apply(0.25) < 0.25 && Easing::EaseOut.apply(0.25) > 0.25);
    }

    #[test]
    fn the_four_names_keep_their_cubic_formulas() {
        // Bit for bit, so existing transitions record the same frames.
        for i in 0..=1000 {
            let t = i as f32 / 1000.0;
            assert_eq!(Easing::Linear.apply(t), t);
            assert_eq!(Easing::EaseIn.apply(t), t * t * t);
            assert_eq!(Easing::EaseOut.apply(t), 1.0 - (1.0 - t).powi(3));
            let in_out = match t < 0.5 {
                true => 4.0 * t * t * t,
                false => 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0,
            };
            assert_eq!(Easing::EaseInOut.apply(t), in_out);
        }
    }

    #[test]
    fn cubic_beziers_and_steps_are_csss() {
        // CSS's `ease` half way: 0.8024 (browsers agree to 4 places).
        let ease = Easing::CubicBezier([0.25, 0.1, 0.25, 1.0]);
        assert!(
            (ease.apply(0.5) - 0.802_403_4).abs() < 1e-5,
            "{}",
            ease.apply(0.5)
        );
        // A Bézier along the diagonal is linear.
        let straight = Easing::CubicBezier([0.25, 0.25, 0.75, 0.75]);
        for i in 0..=20 {
            let t = i as f32 / 20.0;
            assert!((straight.apply(t) - t).abs() < 1e-6);
        }
        // Control points beyond 0 and 1 overshoot.
        let back = Easing::CubicBezier([0.68, -0.55, 0.27, 1.55]);
        assert!(back.apply(0.1) < 0.0 && back.apply(0.9) > 1.0);
        let steps = |n, position, t| Easing::Steps(n, position).apply(t);
        assert_eq!(steps(4, StepPosition::End, 0.0), 0.0);
        assert_eq!(steps(4, StepPosition::End, 0.24), 0.0);
        assert_eq!(steps(4, StepPosition::End, 0.25), 0.25);
        assert_eq!(steps(4, StepPosition::End, 1.0), 1.0);
        assert_eq!(steps(4, StepPosition::Start, 0.0), 0.25);
        assert_eq!(steps(4, StepPosition::Start, 0.8), 1.0);
        assert_eq!(steps(4, StepPosition::Both, 0.0), 0.2);
        assert_eq!(steps(4, StepPosition::Both, 1.0), 1.0);
        assert_eq!(steps(4, StepPosition::None, 0.0), 0.0);
        assert_eq!(steps(4, StepPosition::None, 0.5), 2.0 / 3.0);
        assert_eq!(steps(4, StepPosition::None, 1.0), 1.0);
        // Checked in setups.
        let mut issues = Issues::default();
        Easing::CubicBezier([1.5, 0.0, 0.5, 1.0]).check("e", &mut issues);
        Easing::Steps(1, StepPosition::None).check("f", &mut issues);
        let paths: Vec<&str> = issues.0.iter().map(|issue| issue.path.as_str()).collect();
        assert_eq!(paths, ["e.cubic_bezier", "f.steps"]);
    }
    #[test]
    fn keyframes_transition_validates_setup_and_builtin_ids() {
        let t: Transition = toml::from_str(
            r#"kind = "keyframes"
               exit = "slide-out-left"
               enter = "custom-in"
               duration_ms = 600"#,
        )
        .unwrap();
        assert_eq!(t.kind.label(), "keyframes");
        assert!(t.issues_with_keyframes("t", &["custom-in"]).is_empty());
        let bad = t.issues_with_keyframes("t", &[]);
        assert_eq!(bad.len(), 1, "{bad:?}");
        assert_eq!(bad[0].path, "t.enter");
        assert!(bad[0].message.contains("fade-in"), "{bad:?}");

        let bad_exit: Transition = toml::from_str(
            r#"kind = "keyframes"
               exit = "no-such"
               duration_ms = 500"#,
        )
        .unwrap();
        let issues = bad_exit.issues_with_keyframes("t", &["my-set"]);
        assert_eq!(issues[0].path, "t.exit");
        assert!(issues[0].message.contains("my-set"), "{issues:?}");
    }
    #[test]
    fn spring_analytic_accuracy_across_all_regimes_and_validation() {
        // Underdamped: k=100, c=4, m=1 => omega0=10, zeta=0.2, wd=sqrt(96).
        let (k, c, m) = (100.0, 4.0, 1.0);
        assert_eq!(spring_eval(k, c, m, 0.0, 0.0, 0.0, 1.0), (0.0, 0.0));
        let wd = 10.0f64 * (1.0 - 0.04f64).sqrt();
        let t_peak = (std::f64::consts::PI / wd) as f32;
        let (x_peak, v_peak) = spring_eval(k, c, m, t_peak, 0.0, 0.0, 1.0);
        let want_peak = 1.0 + (-2.0 * f64::from(t_peak)).exp() as f32;
        assert!(
            (x_peak - want_peak).abs() < 1e-4,
            "x_peak={x_peak} want={want_peak}"
        );
        assert!(
            x_peak > 1.5,
            "underdamped spring should overshoot: {x_peak}"
        );
        assert!(v_peak.abs() < 1e-3, "peak velocity should be ~0: {v_peak}");

        // Energy settling check: at first zero-crossing x == 1.0, velocity is high
        // so spring_settled MUST be false!
        let t_cross = (0.5 * std::f64::consts::PI / wd) as f32;
        let (x_cross, v_cross) = spring_eval(k, c, m, t_cross, 0.0, 0.0, 1.0);
        assert!(!spring_settled(k, c, m, x_cross, v_cross, 1.0, 1e-3, 1e-2));
        // After settling duration, it is settled within tolerance.
        let settle = spring_settling_secs(k, c, m);
        let (x_end, v_end) = spring_eval(k, c, m, settle, 0.0, 0.0, 1.0);
        assert!((x_end - 1.0).abs() <= 2e-3, "x_end={x_end} at {settle}s");
        assert!(v_end.abs() <= 2e-2, "v_end={v_end} at {settle}s");

        // Critically damped: k=100, c=20, m=1 => x(t) = 1 - (1 + 10t)e^(-10t), v(t) = 100t e^(-10t).
        let (xc, vc) = spring_eval(100.0, 20.0, 1.0, 0.1, 0.0, 0.0, 1.0);
        let want_xc = (1.0 - 2.0 * (-1.0f64).exp()) as f32;
        let want_vc = (10.0 * (-1.0f64).exp()) as f32;
        assert!((xc - want_xc).abs() < 1e-5, "xc={xc} want={want_xc}");
        assert!((vc - want_vc).abs() < 1e-4, "vc={vc} want={want_vc}");
        // Critically damped never overshoots from rest.
        for i in 0..=100 {
            let t = i as f32 * 0.01;
            let (x, _) = spring_eval(100.0, 20.0, 1.0, t, 0.0, 0.0, 1.0);
            assert!(x <= 1.0 + 1e-6, "critically damped overshot at {t}: {x}");
        }

        // Overdamped: k=100, c=25, m=1 => r1=-5, r2=-20,
        // x(t) = 1 - (4/3)e^(-5t) + (1/3)e^(-20t), v(t) = (20/3)(e^(-5t) - e^(-20t)).
        let (xo, vo) = spring_eval(100.0, 25.0, 1.0, 0.2, 0.0, 0.0, 1.0);
        let want_xo = (1.0 - (4.0 / 3.0) * (-1.0f64).exp() + (1.0 / 3.0) * (-4.0f64).exp()) as f32;
        let want_vo = ((20.0 / 3.0) * ((-1.0f64).exp() - (-4.0f64).exp())) as f32;
        assert!((xo - want_xo).abs() < 1e-5, "xo={xo} want={want_xo}");
        assert!((vo - want_vo).abs() < 1e-4, "vo={vo} want={want_vo}");

        // Non-zero initial velocity v0 = -50: verify ODE residual m*a + c*v + k*(x - target) ~ 0
        // and analytic velocity matches central finite difference across all 3 regimes.
        for (stiffness, damping, mass) in [
            (180.0, 12.0, 1.0),
            (180.0, 26.832815, 1.0),
            (180.0, 40.0, 1.0),
        ] {
            let t = 0.15f32;
            let h = 1e-4f32;
            let (x_m, v_m) = spring_eval(stiffness, damping, mass, t - h, 10.0, -50.0, 100.0);
            let (x_0, v_0) = spring_eval(stiffness, damping, mass, t, 10.0, -50.0, 100.0);
            let (x_p, v_p) = spring_eval(stiffness, damping, mass, t + h, 10.0, -50.0, 100.0);
            let fd_v = (x_p - x_m) / (2.0 * h);
            let fd_a = (v_p - v_m) / (2.0 * h);
            assert!((v_0 - fd_v).abs() < 0.05, "v mismatch: {v_0} vs {fd_v}");
            let residual = mass * fd_a + damping * v_0 + stiffness * (x_0 - 100.0);
            assert!(residual.abs() < 1.0, "ODE residual={residual}");
        }

        // Easing::apply endpoints + serialization round-trip.
        let spring: Easing = toml::from_str("spring = { stiffness = 170, damping = 26 }").unwrap();
        assert_eq!(
            spring,
            Easing::Spring {
                stiffness: 170.0,
                damping: 26.0,
                mass: 1.0,
            }
        );
        assert_eq!(spring.apply(0.0), 0.0);
        assert_eq!(spring.apply(1.0), 1.0);

        // Invalid spring parameters rejected with exact field paths.
        let mut issues = Issues::default();
        Easing::Spring {
            stiffness: 0.0,
            damping: -1.0,
            mass: f32::NAN,
        }
        .check("e", &mut issues);
        let paths: Vec<&str> = issues.0.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(
            paths,
            ["e.spring.stiffness", "e.spring.damping", "e.spring.mass"]
        );

        // Non-finite and non-positive spring params never produce NaN or hang unsettled.
        for (k, c, m) in [
            (f32::NAN, 26.0, 1.0),
            (170.0, f32::NAN, 1.0),
            (170.0, f32::INFINITY, 1.0),
            (f32::INFINITY, 26.0, 1.0),
            (170.0, 26.0, f32::NEG_INFINITY),
            (-10.0, 0.0, -1.0),
        ] {
            let (x, v) = spring_eval(k, c, m, 0.25, 0.0, 0.0, 1.0);
            assert!(x.is_finite() && v.is_finite(), "({k},{c},{m}) -> ({x},{v})");
            assert!(
                spring_settled(k, c, m, x, v, 1.0, 1e-3, 1e-2),
                "invalid spring ({k},{c},{m}) must settle immediately"
            );
            assert_eq!(spring_settling_secs(k, c, m), 0.0);
            let e = Easing::Spring {
                stiffness: k,
                damping: c,
                mass: m,
            };
            assert!(e.apply(0.5).is_finite());
            assert!(e.derivative(0.5).is_finite());
            let mut bad = Issues::default();
            e.check("s", &mut bad);
            assert!(!bad.0.is_empty(), "({k},{c},{m}) must fail validation");
        }

        // Extreme overdamping stays finite and monotonic without root cancellation.
        let (x_ext, v_ext) = spring_eval(1.0, 1e6, 1.0, 1.0, 0.0, 0.0, 100.0);
        assert!(x_ext.is_finite() && v_ext.is_finite() && (0.0..=100.0).contains(&x_ext));
        assert!(spring_settling_secs(1.0, 1e6, 1.0).is_finite());
    }

    #[test]
    fn move_stagger_and_freeze_before_round_trip_and_validate() {
        let tr: Transition = toml::from_str(
            r#"kind = "move"
               duration_ms = 600
               stagger_ms = 50
               freeze_before = true"#,
        )
        .unwrap();
        assert!(tr.freeze_before);
        assert!(tr.issues("t").is_empty(), "{:?}", tr.issues("t"));
        let json = serde_json::to_string(&tr).unwrap();
        assert!(json.contains("\"freeze_before\":true"), "{json}");
        assert!(json.contains("\"stagger_ms\":50"), "{json}");

        // Default transition omits freeze_before.
        let fade = Transition::fade(300);
        assert!(
            !serde_json::to_string(&fade)
                .unwrap()
                .contains("freeze_before")
        );

        // Stagger above 2000 ms is rejected with field path.
        let bad: Transition = toml::from_str(
            r#"kind = "move"
               duration_ms = 600
               stagger_ms = 2500"#,
        )
        .unwrap();
        let issues = bad.issues("t");
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].path, "t.stagger_ms");
    }
}
