//! Keyframe animations (5.2a). Items' `animations` are compiled with the
//! scenes into tracks of floats (stops, easings, timings), and the
//! compositor evaluates them at each tick: for each animated item, the
//! time on its animations' clocks gives each property's value, which the
//! draw list composes into the records of the item and of the items inside
//! it. Nothing is laid out, parsed or allocated per tick, and a frame is a
//! pure function of the compiled scenes and the tick's time.

use std::collections::HashMap;
use std::ops::Range;

use isocast_protocol::{
    Animation, AnimationStart, Color, Easing, Fill, Iterations, Keyframe, Keyframes, PlayDirection,
    SceneItem, Transform, translate_px,
};

use crate::render::{Affine, LayerShadow, Placed};

/// What an item's animations can change, as floats: each [`Property`]'s
/// span. Colours are premultiplied, so they interpolate as CSS's do.
pub(crate) type Values = [f32; VALUES];

const VALUES: usize = 29;

/// The widest property (a shadow: x, y, blur and a colour).
const WIDEST: usize = 7;

/// A property animations can change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Property {
    Translate,
    Scale,
    Rotate,
    Opacity,
    Background,
    BorderColor,
    BorderWidth,
    Radius,
    Shadow,
    Crop,
}

impl Property {
    const ALL: [Self; 10] = [
        Self::Translate,
        Self::Scale,
        Self::Rotate,
        Self::Opacity,
        Self::Background,
        Self::BorderColor,
        Self::BorderWidth,
        Self::Radius,
        Self::Shadow,
        Self::Crop,
    ];

    /// Where its floats are in [`Values`].
    const fn span(self) -> Range<usize> {
        match self {
            Self::Translate => 0..2,
            Self::Scale => 2..3,
            Self::Rotate => 3..4,
            Self::Opacity => 4..5,
            Self::Background => 5..9,
            Self::BorderColor => 9..13,
            Self::BorderWidth => 13..14,
            Self::Radius => 14..18,
            Self::Shadow => 18..25,
            Self::Crop => 25..29,
        }
    }

    const fn bit(self) -> u16 {
        1 << self as u16
    }

    /// Its value at a keyframe stop, for an item `size` pixels big, if the
    /// stop sets it.
    fn at(self, frame: &Keyframe, size: [f32; 2]) -> Option<[f32; WIDEST]> {
        let mut out = [0.0; WIDEST];
        match self {
            Self::Translate => {
                let [x, y] = frame.translate.as_ref()?;
                out[0] = translate_px(x, size[0]).unwrap_or(0.0);
                out[1] = translate_px(y, size[1]).unwrap_or(0.0);
            }
            Self::Scale => out[0] = frame.scale?,
            Self::Rotate => out[0] = frame.rotate?,
            Self::Opacity => out[0] = frame.opacity?,
            Self::Background => {
                out[..4].copy_from_slice(&premultiplied(frame.background.as_ref()?))
            }
            Self::BorderColor => {
                out[..4].copy_from_slice(&premultiplied(frame.border_color.as_ref()?));
            }
            Self::BorderWidth => out[0] = frame.border_width?,
            Self::Radius => out[..4].copy_from_slice(&frame.radius?.corners()),
            Self::Shadow => {
                let shadow = frame.shadow.as_ref()?;
                out[..3].copy_from_slice(&[shadow.x, shadow.y, shadow.blur]);
                out[3..7].copy_from_slice(&premultiplied(&shadow.color));
            }
            Self::Crop => {
                let crop = frame.crop?;
                out[..4].copy_from_slice(
                    &[crop.left, crop.top, crop.right, crop.bottom].map(|v| v as f32),
                );
            }
        }
        Some(out)
    }
}

/// Properties that change where an item is drawn: its transform.
pub(crate) const TRANSFORMS: u16 =
    Property::Translate.bit() | Property::Scale.bit() | Property::Rotate.bit();

/// Properties that change an item and everything inside it: its transform
/// and opacity.
pub(crate) const MOVES: u16 = TRANSFORMS | Property::Opacity.bit();

/// The animations of a setup's scenes, compiled.
#[derive(Default)]
pub(crate) struct Animations {
    /// Animated items, parents before children, in ranges by scene
    /// (`CompiledScene::animated`).
    pub items: Vec<AnimatedItem>,
    runs: Vec<Run>,
    tracks: Vec<Track>,
    stops: Vec<Stop>,
    /// Items whose records animations change (animated ones, and those
    /// inside an item whose transform or opacity animates), parents before
    /// children, in ranges by scene (`CompiledScene::touched`): what the
    /// compositor walks each tick, with all it needs from their nodes.
    pub touched: Vec<Touched>,
}

/// An item whose records animations change, with what the compositor needs
/// of its node each tick (kept together, so the pass reads little memory).
pub(crate) struct Touched {
    /// Its node.
    pub node: u32,
    /// Its parent (node index + 1) if animations touch it too, or 0: then
    /// it is placed in `outer`.
    pub parent: u32,
    /// Its animations (their index + 1 in `Animations::items`), or 0.
    pub item: u32,
    /// Its own draws.
    pub draws: Range<u32>,
    /// The clip it makes for its children (index + 1), or 0.
    pub clip: u32,
    /// An animation of its own or of an item it is inside changes its
    /// transform or opacity.
    pub moved: bool,
    /// Its animations change its style, so its records are written whole.
    pub styled: bool,
    /// Its parent's transform (or its scene's root), as compiled.
    pub outer: Affine,
    /// Where it is placed in its parent, as compiled.
    pub place: Affine,
}

/// An item with animations.
pub(crate) struct AnimatedItem {
    /// Its node id, if an animation runs on the `shown` clock (which is
    /// kept by node id).
    pub shown: Option<u32>,
    /// Its values with no animation: its own style and crop, not moved.
    pub base: Values,
    /// Where its centre is in its parent.
    center: [f32; 2],
    /// Its own transform about its centre, from its own pixels: what the
    /// animated translate, rotate and scale go around (as CSS's
    /// `translate`, `rotate` and `scale` go around `transform`).
    own: Affine,
    /// Its animations, in `Animations::runs`.
    runs: Range<u32>,
    /// What its animations change ([`Property::bit`]s).
    pub props: u16,
    /// How many properties its animations animate (each animation's
    /// count), for the compositor's status.
    pub tracks: u32,
}

/// One animation of an item.
struct Run {
    timing: Timing,
    /// Its tracks, in `Animations::tracks`.
    tracks: Range<u32>,
}

/// When an animation runs, on which clock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Timing {
    /// One run, in nanoseconds.
    duration: i64,
    delay: i64,
    /// `f64::INFINITY` for infinite.
    iterations: f64,
    direction: PlayDirection,
    fill: Fill,
    pub clock: AnimationStart,
}

/// One property of one animation: its stops.
struct Track {
    property: Property,
    /// In `Animations::stops`, in order of `at`, the first at 0 and the
    /// last at 1.
    stops: Range<u32>,
}

#[derive(Debug, Clone, Copy)]
struct Stop {
    at: f32,
    /// Its value, or `None` for the value underneath (the item's own, or
    /// an earlier animation's): a property's implicit first or last stop.
    value: Option<[f32; WIDEST]>,
    /// How the stretch to the next stop goes.
    easing: Easing,
}

/// The times an item's animation clocks started.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Clocks {
    /// When its scene came on air (for the feed being drawn).
    pub on_air: crate::Time,
    /// When it was shown.
    pub shown: crate::Time,
    /// When the engine started.
    pub epoch: crate::Time,
}

impl Animations {
    /// Compile `item`'s animations (its node id is `id`, its rect at `rect`
    /// in its parent), with the setup's keyframe sets `sets`: its index
    /// among the animated items, or `None` if they change nothing.
    pub(crate) fn add(
        &mut self,
        item: &SceneItem,
        id: u32,
        rect: [f32; 4],
        sets: &HashMap<&str, &Keyframes>,
    ) -> Option<u32> {
        if item.animations.is_empty() {
            return None;
        }
        let [x, y, width, height] = rect;
        let size = [width, height];
        let runs = self.runs.len() as u32;
        let first_track = self.tracks.len();
        let mut props = 0;
        for animation in &item.animations {
            let Some(set) = lookup_keyframes(animation.keyframes.as_str(), sets) else {
                continue;
            };
            let tracks = self.tracks.len() as u32;
            for property in Property::ALL {
                if self.track(property, set, animation, size) {
                    props |= property.bit();
                }
            }
            if self.tracks.len() as u32 > tracks {
                self.runs.push(Run {
                    timing: Timing::of(animation),
                    tracks: tracks..self.tracks.len() as u32,
                });
            }
        }
        if props == 0 {
            return None;
        }
        let index = self.items.len() as u32;
        let shown = self.runs[runs as usize..]
            .iter()
            .any(|run| run.timing.clock == AnimationStart::Shown);
        self.items.push(AnimatedItem {
            shown: shown.then_some(id),
            base: base(item),
            center: [x + width / 2.0, y + height / 2.0],
            own: own_transform(item.style.transform, size),
            runs: runs..self.runs.len() as u32,
            props,
            tracks: (self.tracks.len() - first_track) as u32,
        });
        Some(index)
    }

    /// Add `property`'s track of `animation` playing `set` on an item
    /// `size` pixels big, if any stop sets it; returns whether it did.
    fn track(
        &mut self,
        property: Property,
        set: &Keyframes,
        animation: &Animation,
        size: [f32; 2],
    ) -> bool {
        let first = self.stops.len() as u32;
        for frame in &set.frames {
            if let Some(value) = property.at(frame, size) {
                self.stops.push(Stop {
                    at: frame.at.clamp(0.0, 1.0),
                    value: Some(value),
                    easing: frame.easing.unwrap_or(animation.easing),
                });
            }
        }
        let stops = &mut self.stops;
        if stops.len() as u32 == first {
            return false;
        }
        // From and to the value underneath where no stop sets it (CSS's
        // implicit 0% and 100% keyframes).
        let implicit = |at| Stop {
            at,
            value: None,
            easing: animation.easing,
        };
        if stops[first as usize].at > 0.0 {
            stops.insert(first as usize, implicit(0.0));
        }
        if stops.last().is_some_and(|stop| stop.at < 1.0) {
            stops.push(implicit(1.0));
        }
        self.tracks.push(Track {
            property,
            stops: first..self.stops.len() as u32,
        });
        true
    }

    /// Animated item `index`'s values at `at` (its clocks started at
    /// `clocks`), into `values`.
    pub(crate) fn evaluate(
        &self,
        index: usize,
        at: crate::Time,
        clocks: &Clocks,
        values: &mut Values,
    ) {
        let item = &self.items[index];
        *values = item.base;
        for run in &self.runs[range(&item.runs)] {
            let start = match run.timing.clock {
                AnimationStart::OnAir => clocks.on_air,
                AnimationStart::Shown => clocks.shown,
                AnimationStart::Clock => clocks.epoch,
            };
            let elapsed = at.as_nanos().saturating_sub(start.as_nanos()).max(0);
            let Some(progress) = run.timing.progress(elapsed) else {
                continue;
            };
            for track in &self.tracks[range(&run.tracks)] {
                let stops = &self.stops[range(&track.stops)];
                sample(stops, progress as f32, &mut values[track.property.span()]);
            }
        }
    }
}

impl AnimatedItem {
    /// Where it is placed in its parent with `values`: its own transform,
    /// with the animated translate, rotate and scale around it.
    pub(crate) fn place(&self, values: &Values) -> Affine {
        let mut place = Affine::translate(self.center[0] + values[0], self.center[1] + values[1]);
        if values[3] != 0.0 {
            place = place.after(Affine::rotate(values[3]));
        }
        if values[2] != 1.0 {
            place = place.after(Affine::scale(values[2]));
        }
        place.after(self.own)
    }

    /// Whether its transform animates.
    pub(crate) fn moves(&self) -> bool {
        self.props & TRANSFORMS != 0
    }

    /// Its animated opacity, which multiplies its own and its children's.
    pub(crate) fn opacity(&self, values: &Values) -> f32 {
        match self.props & Property::Opacity.bit() {
            0 => 1.0,
            _ => values[4].clamp(0.0, 1.0),
        }
    }

    /// Put the style properties it animates into `placed`.
    pub(crate) fn style(&self, values: &Values, placed: &mut Placed) {
        apply_style_props(self.props, values, placed);
    }

    /// Evaluate all runs on top of an explicit `base` (e.g. from live
    /// `animate_changes`) into `values`.
    pub(crate) fn evaluate_with_base(
        animations: &Animations,
        index: usize,
        base: &Values,
        at: crate::Time,
        clocks: &Clocks,
        values: &mut Values,
    ) {
        let item = &animations.items[index];
        *values = *base;
        for run in &animations.runs[range(&item.runs)] {
            let start = match run.timing.clock {
                AnimationStart::OnAir => clocks.on_air,
                AnimationStart::Shown => clocks.shown,
                AnimationStart::Clock => clocks.epoch,
            };
            let elapsed = at.as_nanos().saturating_sub(start.as_nanos()).max(0);
            let Some(progress) = run.timing.progress(elapsed) else {
                continue;
            };
            for track in &animations.tracks[range(&run.tracks)] {
                let stops = &animations.stops[range(&track.stops)];
                sample(stops, progress as f32, &mut values[track.property.span()]);
            }
        }
    }

    /// Its animated radius, if it animates one (for the clip it makes).
    pub(crate) fn radius(&self, values: &Values) -> Option<[f32; 4]> {
        (self.props & Property::Radius.bit() != 0)
            .then(|| std::array::from_fn(|i| values[14 + i].max(0.0)))
    }

    /// Whether it animates its background or border (so it needs a fill
    /// draw), or its shadow (so it needs a shadow draw).
    pub(crate) fn fills(&self) -> bool {
        let fill =
            Property::Background.bit() | Property::BorderColor.bit() | Property::BorderWidth.bit();
        self.props & fill != 0
    }
}

impl Animations {
    /// Whether animated item `index` animates its shadow, and the margin its
    /// shadow draw needs for the largest shadow it reaches.
    pub(crate) fn shadow_margin(&self, index: usize) -> Option<f32> {
        let item = &self.items[index];
        if item.props & Property::Shadow.bit() == 0 {
            return None;
        }
        let reach = |value: &[f32]| 1.5 * value[2].max(0.0) + value[0].abs().max(value[1].abs());
        let mut most = reach(&item.base[Property::Shadow.span()]);
        for run in &self.runs[range(&item.runs)] {
            for track in &self.tracks[range(&run.tracks)] {
                if track.property != Property::Shadow {
                    continue;
                }
                for stop in &self.stops[range(&track.stops)] {
                    if let Some(value) = &stop.value {
                        most = most.max(reach(value));
                    }
                }
            }
        }
        // As `Placed::shadow_margin` (cubic Béziers may overshoot a little).
        Some(most * 1.25 + 2.0)
    }
}

impl Timing {
    pub(crate) fn of(animation: &Animation) -> Self {
        const MS: i64 = 1_000_000;
        Self {
            duration: i64::from(animation.duration_ms) * MS,
            delay: i64::from(animation.delay_ms) * MS,
            iterations: match animation.iterations {
                Iterations::Count(count) => f64::from(count.max(0.0)),
                Iterations::Infinite => f64::INFINITY,
            },
            direction: animation.direction,
            fill: animation.fill,
            clock: animation.start,
        }
    }

    /// How far through a run (0 to 1, after its direction) it is
    /// `elapsed` nanoseconds after its clock started; `None` while it has
    /// no effect (before or after its runs without a fill). Whole
    /// nanoseconds throughout, so a loop stays on schedule however long it
    /// runs.
    pub(crate) fn progress(&self, elapsed: i64) -> Option<f64> {
        let local = elapsed - self.delay;
        let holds_start = matches!(self.fill, Fill::Backwards | Fill::Both);
        let holds_end = matches!(self.fill, Fill::Forwards | Fill::Both);
        if local < 0 {
            return holds_start.then(|| self.directed(0, 0.0));
        }
        let ended = self.duration == 0
            || (self.iterations.is_finite()
                && local as f64 >= self.duration as f64 * self.iterations);
        if ended {
            if !holds_end {
                return None;
            }
            // Where the last run ends: part of the way through it if the
            // count isn't whole.
            let (iteration, simple) = match self.iterations {
                count if !count.is_finite() => (0, 1.0),
                0.0 => (0, 0.0),
                count if count.fract() == 0.0 => (count as i64 - 1, 1.0),
                count => (count.floor() as i64, count.fract()),
            };
            return Some(self.directed(iteration, simple));
        }
        let iteration = local / self.duration;
        let simple = (local % self.duration) as f64 / self.duration as f64;
        Some(self.directed(iteration, simple))
    }

    /// `simple` (0 to 1) of the way through run `iteration`, after the
    /// direction.
    fn directed(&self, iteration: i64, simple: f64) -> f64 {
        let forwards = match self.direction {
            PlayDirection::Normal => true,
            PlayDirection::Reverse => false,
            PlayDirection::Alternate => iteration % 2 == 0,
            PlayDirection::AlternateReverse => iteration % 2 != 0,
        };
        if forwards { simple } else { 1.0 - simple }
    }
}

/// A track's value `progress` (0 to 1) of the way through a run, into
/// `values` (its property's span), which hold the value under it (what its
/// implicit stops take).
fn sample(stops: &[Stop], progress: f32, values: &mut [f32]) {
    let mut at = 0;
    while at + 2 < stops.len() && stops[at + 1].at <= progress {
        at += 1;
    }
    let (from, to) = (&stops[at], &stops[(at + 1).min(stops.len() - 1)]);
    let span = to.at - from.at;
    let t = match span > 0.0 {
        true => from.easing.apply((progress - from.at) / span),
        false => 1.0,
    };
    let width = values.len();
    let mut out = [0.0; WIDEST];
    let under = &*values;
    let a = from.value.as_ref().map_or(under, |value| &value[..width]);
    let b = to.value.as_ref().map_or(under, |value| &value[..width]);
    for ((out, a), b) in out.iter_mut().zip(a).zip(b) {
        *out = a + (b - a) * t;
    }
    values.copy_from_slice(&out[..width]);
}

/// An item's own transform (`style.transform`) about the centre of its
/// `size`, from its own pixels.
fn own_transform(own: Transform, size: [f32; 2]) -> Affine {
    Affine::translate(own.translate[0], own.translate[1])
        .after(Affine::rotate(own.rotate))
        .after(Affine::scale(own.scale))
        .after(Affine::flip(own.flip_horizontal, own.flip_vertical))
        .after(Affine::translate(-size[0] / 2.0, -size[1] / 2.0))
}

/// `range` as `usize`s, to index with.
fn range(range: &Range<u32>) -> Range<usize> {
    range.start as usize..range.end as usize
}

/// `item`'s values with no animation running.
fn base(item: &SceneItem) -> Values {
    let style = &item.style;
    let mut values = [0.0; VALUES];
    values[2] = 1.0;
    values[4] = 1.0;
    if let Some(color) = &style.background {
        values[5..9].copy_from_slice(&premultiplied(color));
    }
    if let Some(border) = &style.border {
        values[9..13].copy_from_slice(&premultiplied(&border.color));
        values[13] = border.width;
    }
    values[14..18].copy_from_slice(&style.radius.corners());
    if let Some(shadow) = &style.shadow {
        values[18..21].copy_from_slice(&[shadow.x, shadow.y, shadow.blur]);
        values[21..25].copy_from_slice(&premultiplied(&shadow.color));
    }
    let crop = item.crop;
    values[25..29]
        .copy_from_slice(&[crop.left, crop.top, crop.right, crop.bottom].map(|v| v as f32));
    values
}

/// `color` with its alpha multiplied in (transparent if it isn't one).
fn premultiplied(color: &Color) -> [f32; 4] {
    let [r, g, b, a] = color.rgba().unwrap_or([0.0; 4]);
    [r * a, g * a, b * a, a]
}

/// A premultiplied colour as straight RGBA, each within 0 to 1.
fn straight(premultiplied: &[f32]) -> [f32; 4] {
    let a = premultiplied[3].clamp(0.0, 1.0);
    if a <= 0.0 {
        return [0.0; 4];
    }
    let channel = |c: f32| (c / a).clamp(0.0, 1.0);
    [
        channel(premultiplied[0]),
        channel(premultiplied[1]),
        channel(premultiplied[2]),
        a,
    ]
}

/// Look up a keyframe set by `id` in `sets`, falling back to built-in sets.
pub(crate) fn lookup_keyframes<'a>(
    id: &str,
    sets: &HashMap<&str, &'a Keyframes>,
) -> Option<&'a Keyframes> {
    sets.get(id)
        .copied()
        .or_else(|| isocast_protocol::built_in_keyframes(id))
}

/// One compiled keyframe animation (for `enter`, `exit`, `keyframes` scene
/// transitions, and unmatched items in `move` transitions).
#[derive(Debug, Clone)]
pub(crate) struct CompiledAnim {
    timing: Timing,
    tracks: Vec<CompiledTrack>,
    props: u16,
    duration_ms: u32,
}

#[derive(Debug, Clone)]
struct CompiledTrack {
    property: Property,
    stops: Vec<Stop>,
}

impl CompiledAnim {
    /// Compile `animation` on a box `size` pixels big, looking up its
    /// keyframe set in `sets` or the built-ins.
    pub(crate) fn compile(
        animation: &Animation,
        size: [f32; 2],
        sets: &HashMap<&str, &Keyframes>,
    ) -> Option<Self> {
        let set = lookup_keyframes(&animation.keyframes, sets)?;
        Self::compile_with_set(
            set,
            Timing::of(animation),
            animation.easing,
            animation.duration_ms,
            size,
        )
    }

    /// Compile `set` for a single forward run with `easing` and `duration_ms`
    /// on a `size` box (used by `keyframes` scene transitions).
    pub(crate) fn from_keyframe_set(
        set: &Keyframes,
        easing: Easing,
        duration_ms: u32,
        size: [f32; 2],
    ) -> Option<Self> {
        let timing = Timing {
            duration: i64::from(duration_ms) * 1_000_000,
            delay: 0,
            iterations: 1.0,
            direction: PlayDirection::Normal,
            fill: Fill::Both,
            clock: AnimationStart::OnAir,
        };
        Self::compile_with_set(set, timing, easing, duration_ms, size)
    }

    fn compile_with_set(
        set: &Keyframes,
        timing: Timing,
        easing: Easing,
        duration_ms: u32,
        size: [f32; 2],
    ) -> Option<Self> {
        let mut tracks = Vec::new();
        let mut props = 0;
        for property in Property::ALL {
            let mut stops = Vec::new();
            for frame in &set.frames {
                if let Some(value) = property.at(frame, size) {
                    stops.push(Stop {
                        at: frame.at.clamp(0.0, 1.0),
                        value: Some(value),
                        easing: frame.easing.unwrap_or(easing),
                    });
                }
            }
            if stops.is_empty() {
                continue;
            }
            let implicit = |at| Stop {
                at,
                value: None,
                easing,
            };
            if stops[0].at > 0.0 {
                stops.insert(0, implicit(0.0));
            }
            if stops.last().is_some_and(|stop| stop.at < 1.0) {
                stops.push(implicit(1.0));
            }
            props |= property.bit();
            tracks.push(CompiledTrack { property, stops });
        }
        (props != 0).then_some(Self {
            timing,
            tracks,
            props,
            duration_ms,
        })
    }

    pub(crate) fn duration_ms(&self) -> u32 {
        self.duration_ms
    }

    /// Total finite duration from start (`began`) in nanoseconds, clamped to
    /// [`MAX_TRANSITION_NS`] so unvalidated animations cannot outlive the
    /// protocol cap; returns `None` for infinite iterations.
    pub(crate) fn total_duration_ns(&self) -> Option<i64> {
        if !self.timing.iterations.is_finite() {
            return None;
        }
        let total = self.timing.delay as f64
            + self.timing.duration as f64 * self.timing.iterations.max(0.0);
        if !total.is_finite() || total >= MAX_TRANSITION_NS as f64 {
            return Some(MAX_TRANSITION_NS);
        }
        if total <= 0.0 {
            return Some(0);
        }
        Some(total.round() as i64)
    }

    /// Whether this finite animation has finished at `elapsed_ns` after start.
    /// Infinite animations (if an unvalidated setup bypassed protocol checks)
    /// are also capped at [`MAX_TRANSITION_NS`].
    pub(crate) fn is_finished(&self, elapsed_ns: i64) -> bool {
        elapsed_ns >= self.capped_duration_ns()
    }

    /// Total duration capped at [`MAX_TRANSITION_NS`] (including infinite
    /// animations on unvalidated setups).
    pub(crate) fn capped_duration_ns(&self) -> i64 {
        self.total_duration_ns().unwrap_or(MAX_TRANSITION_NS)
    }

    pub(crate) fn props(&self) -> u16 {
        self.props
    }

    pub(crate) fn track_count(&self) -> u32 {
        self.tracks.len() as u32
    }

    pub(crate) fn moves(&self) -> bool {
        self.props & TRANSFORMS != 0
    }

    pub(crate) fn fills(&self) -> bool {
        let fill =
            Property::Background.bit() | Property::BorderColor.bit() | Property::BorderWidth.bit();
        self.props & fill != 0
    }

    pub(crate) fn shadow_margin(&self, base: &Values) -> Option<f32> {
        if self.props & Property::Shadow.bit() == 0 {
            return None;
        }
        let reach = |value: &[f32]| 1.5 * value[2].max(0.0) + value[0].abs().max(value[1].abs());
        let mut most = reach(&base[Property::Shadow.span()]);
        for track in &self.tracks {
            if track.property != Property::Shadow {
                continue;
            }
            for stop in &track.stops {
                if let Some(value) = &stop.value {
                    most = most.max(reach(value));
                }
            }
        }
        Some(most * 1.25 + 2.0)
    }

    /// Evaluate at `elapsed_ns` after start, writing into `values` (which
    /// starts as the underlying values). Returns true if the animation had an
    /// effect at `elapsed_ns`.
    pub(crate) fn evaluate_elapsed(&self, elapsed_ns: i64, values: &mut Values) -> bool {
        let Some(progress) = self.timing.progress(elapsed_ns.max(0)) else {
            return false;
        };
        for track in &self.tracks {
            sample(
                &track.stops,
                progress as f32,
                &mut values[track.property.span()],
            );
        }
        true
    }

    /// Evaluate at normalized `progress` (0 to 1) of one run (honoring
    /// direction), writing into `values`.
    pub(crate) fn evaluate_progress(&self, progress: f32, values: &mut Values) {
        let directed = self.timing.directed(0, f64::from(progress.clamp(0.0, 1.0))) as f32;
        for track in &self.tracks {
            sample(&track.stops, directed, &mut values[track.property.span()]);
        }
    }

    pub(crate) fn opacity(&self, values: &Values) -> f32 {
        match self.props & Property::Opacity.bit() {
            0 => 1.0,
            _ => values[4].clamp(0.0, 1.0),
        }
    }

    pub(crate) fn style(&self, values: &Values, placed: &mut Placed) {
        apply_style_props(self.props, values, placed);
    }

    /// Apply this animation at normalized `progress` (0 to 1) directly onto a
    /// [`crate::render::Layer`] (used by `keyframes` scene transitions and
    /// unmatched items in `move` transitions).
    pub(crate) fn apply_to_layer(&self, layer: &mut crate::render::Layer<'_>, progress: f32) {
        let mut values = values_from_layer(layer);
        self.evaluate_progress(progress, &mut values);
        if self.moves() {
            let [a, b, tx, c, d, ty] = layer.transform.0;
            let (hw, hh) = (layer.size[0] / 2.0, layer.size[1] / 2.0);
            let cx = a * hw + b * hh + tx;
            let cy = c * hw + d * hh + ty;
            let mut delta = Affine::translate(cx + values[0], cy + values[1]);
            if values[3] != 0.0 {
                delta = delta.after(Affine::rotate(values[3]));
            }
            if values[2] != 1.0 {
                delta = delta.after(Affine::scale(values[2]));
            }
            delta = delta.after(Affine::translate(-cx, -cy));
            layer.transform = delta.after(layer.transform);
        }
        if self.props & Property::Opacity.bit() != 0 {
            layer.opacity = (layer.opacity * values[4].clamp(0.0, 1.0)).clamp(0.0, 1.0);
        }
        if self.props & !MOVES != 0 {
            let mut placed = layer.placed();
            self.style(&values, &mut placed);
            layer.background = placed.background;
            layer.border = placed.border;
            layer.radius = placed.radius;
            layer.shadow = placed.shadow;
            let [left, top, right, bottom] = placed.crop.map(|v| v.round().max(0.0) as u32);
            layer.crop = isocast_protocol::Crop {
                left,
                top,
                right,
                bottom,
            };
        }
    }
}

/// Write style properties present in `props` from `values` into `placed`.
pub(crate) fn apply_style_props(props: u16, values: &Values, placed: &mut Placed) {
    let has = |property: Property| props & property.bit() != 0;
    let color = |property: Property| straight(&values[property.span()]);
    if has(Property::Background) {
        placed.background = Some(color(Property::Background));
    }
    if has(Property::BorderColor) || has(Property::BorderWidth) {
        placed.border = Some((values[13].max(0.0), color(Property::BorderColor)));
    }
    if has(Property::Radius) {
        placed.radius = std::array::from_fn(|i| values[14 + i].max(0.0));
    }
    if has(Property::Shadow) {
        placed.shadow = Some(LayerShadow {
            offset: [values[18], values[19]],
            blur: values[20].max(0.0),
            color: straight(&values[21..25]),
        });
    }
    if has(Property::Crop) {
        placed.crop = std::array::from_fn(|i| values[25 + i].max(0.0));
    }
}

fn values_from_layer(layer: &crate::render::Layer<'_>) -> Values {
    let premul_rgba = |c: [f32; 4]| [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]];
    let mut values = [0.0; VALUES];
    values[2] = 1.0;
    values[4] = 1.0;
    if let Some(bg) = layer.background {
        values[5..9].copy_from_slice(&premul_rgba(bg));
    }
    if let Some((width, color)) = layer.border {
        values[9..13].copy_from_slice(&premul_rgba(color));
        values[13] = width;
    }
    values[14..18].copy_from_slice(&layer.radius);
    if let Some(shadow) = layer.shadow {
        values[18..21].copy_from_slice(&[shadow.offset[0], shadow.offset[1], shadow.blur]);
        values[21..25].copy_from_slice(&premul_rgba(shadow.color));
    }
    let crop = layer.crop;
    values[25..29]
        .copy_from_slice(&[crop.left, crop.top, crop.right, crop.bottom].map(|v| v as f32));
    values
}

/// All `animate_changes`-eligible properties of an item as flat floats.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ItemSnapshot {
    /// Resolved rect in parent coordinates: `[x, y, width, height]`.
    pub layout: [f32; 4],
    /// Own opacity (0..1).
    pub opacity: f32,
    /// Own transform: `[tx, ty, scale, rotate, flip_h, flip_v]`.
    pub transform: [f32; 6],
    /// Premultiplied RGBA background (`[0; 4]` when absent).
    pub background: [f32; 4],
    pub has_background: bool,
    /// Border width and premultiplied RGBA colour.
    pub border: [f32; 5],
    pub has_border: bool,
    /// Corner radii `[tl, tr, br, bl]`.
    pub radius: [f32; 4],
    /// Shadow `[x, y, blur, r*a, g*a, b*a, a]`.
    pub shadow: [f32; 7],
    pub has_shadow: bool,
    /// Crop `[left, top, right, bottom]`.
    pub crop: [f32; 4],
}

impl ItemSnapshot {
    pub(crate) fn of(item: &SceneItem, rect: [f32; 4]) -> Self {
        let style = &item.style;
        let t = style.transform;
        let sign = |flip: bool| if flip { -1.0 } else { 1.0 };
        let (has_background, background) = match &style.background {
            Some(color) => (true, premultiplied(color)),
            None => (false, [0.0; 4]),
        };
        let (has_border, border) = match style.border.as_ref().filter(|b| b.width > 0.0) {
            Some(b) => {
                let c = premultiplied(&b.color);
                (true, [b.width, c[0], c[1], c[2], c[3]])
            }
            None => (false, [0.0; 5]),
        };
        let (has_shadow, shadow) = match &style.shadow {
            Some(s) => {
                let c = premultiplied(&s.color);
                (true, [s.x, s.y, s.blur, c[0], c[1], c[2], c[3]])
            }
            None => (false, [0.0; 7]),
        };
        let crop = item.crop;
        Self {
            layout: rect,
            opacity: style.opacity,
            transform: [
                t.translate[0],
                t.translate[1],
                t.scale,
                t.rotate,
                sign(t.flip_horizontal),
                sign(t.flip_vertical),
            ],
            background,
            has_background,
            border,
            has_border,
            radius: style.radius.corners(),
            shadow,
            has_shadow,
            crop: [crop.left, crop.top, crop.right, crop.bottom].map(|v| v as f32),
        }
    }

    /// Item placement transform in parent coordinates, with optional keyframe
    /// translate/scale/rotate composed around `style.transform`.
    pub(crate) fn place_with_keyframes(
        &self,
        kf_tx: f32,
        kf_ty: f32,
        kf_scale: f32,
        kf_rotate: f32,
    ) -> Affine {
        let [x, y, w, h] = self.layout;
        let [tx, ty, scale, rotate, flip_h, flip_v] = self.transform;
        let own = Affine::translate(tx, ty)
            .after(Affine::rotate(rotate))
            .after(Affine::scale(scale))
            .after(Affine::scale_xy(flip_h, flip_v))
            .after(Affine::translate(-w / 2.0, -h / 2.0));
        let mut place = Affine::translate(x + w / 2.0 + kf_tx, y + h / 2.0 + kf_ty);
        if kf_rotate != 0.0 {
            place = place.after(Affine::rotate(kf_rotate));
        }
        if kf_scale != 1.0 {
            place = place.after(Affine::scale(kf_scale));
        }
        place.after(own)
    }

    /// Its `center` (`[x + w/2, y + h/2]`) and `own` transform (for composing
    /// keyframe animations around live layout/transform values).
    pub(crate) fn center_and_own(&self) -> ([f32; 2], Affine) {
        let [x, y, w, h] = self.layout;
        let [tx, ty, scale, rotate, flip_h, flip_v] = self.transform;
        let own = Affine::translate(tx, ty)
            .after(Affine::rotate(rotate))
            .after(Affine::scale(scale))
            .after(Affine::scale_xy(flip_h, flip_v))
            .after(Affine::translate(-w / 2.0, -h / 2.0));
        ([x + w / 2.0, y + h / 2.0], own)
    }

    /// Base [`Values`] derived from this snapshot (so keyframes inherit live
    /// animated-change style values as implicit 0%/100% stops).
    pub(crate) fn base_values(&self) -> Values {
        let mut values = [0.0; VALUES];
        values[2] = 1.0;
        values[4] = 1.0;
        values[5..9].copy_from_slice(&self.background);
        values[9..13].copy_from_slice(&self.border[1..5]);
        values[13] = self.border[0];
        values[14..18].copy_from_slice(&self.radius);
        values[18..25].copy_from_slice(&self.shadow);
        values[25..29].copy_from_slice(&self.crop);
        values
    }

    /// Apply this snapshot's size and style fields to `placed`.
    pub(crate) fn apply_to_placed(&self, placed: &mut Placed) {
        placed.size = [self.layout[2].max(0.0), self.layout[3].max(0.0)];
        placed.background =
            (self.has_background || self.background[3] > 0.0).then(|| straight(&self.background));
        placed.border = (self.has_border || self.border[0] > 0.0)
            .then(|| (self.border[0].max(0.0), straight(&self.border[1..5])));
        placed.radius = self.radius.map(|r| r.max(0.0));
        placed.shadow = (self.has_shadow || self.shadow[6] > 0.0).then(|| LayerShadow {
            offset: [self.shadow[0], self.shadow[1]],
            blur: self.shadow[2].max(0.0),
            color: straight(&self.shadow[3..7]),
        });
        placed.crop = self.crop.map(|v| v.max(0.0));
    }
}

/// Hard cap on finite enter/exit and spring transition lifetimes (matches
/// `isocast_protocol::MAX_TRANSITION_MS`, 10 s).
const MAX_TRANSITION_NS: i64 = isocast_protocol::MAX_TRANSITION_MS as i64 * 1_000_000;

/// Safety cap for spring-driven `animate_changes` tracks (10 s).
const MAX_SPRING_NS: i64 = MAX_TRANSITION_NS;

/// One in-flight `animate_changes` property transition.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChangeTrack<const N: usize> {
    pub from: [f32; N],
    /// Initial velocity at `began` (units per second), preserved across
    /// mid-flight retargets for `Easing::Spring`.
    pub vel: [f32; N],
    pub to: [f32; N],
    pub began: crate::Time,
    pub duration_ns: i64,
    pub easing: Easing,
}

impl<const N: usize> ChangeTrack<N> {
    /// Evaluate `(value, velocity, finished)` at `at` with settling
    /// tolerances `(pos_tol, vel_tol)` for spring tracks.
    pub(crate) fn eval(
        &self,
        at: crate::Time,
        pos_tol: f32,
        vel_tol: f32,
    ) -> ([f32; N], [f32; N], bool) {
        let elapsed = at.as_nanos().saturating_sub(self.began.as_nanos()).max(0);
        if let Easing::Spring {
            stiffness,
            damping,
            mass,
        } = self.easing
        {
            if self.duration_ns <= 0 || elapsed >= MAX_SPRING_NS {
                return (self.to, [0.0; N], true);
            }
            let t_sec = (elapsed as f64 / 1e9) as f32;
            let mut val = [0.0; N];
            let mut vel = [0.0; N];
            let mut all_settled = true;
            for i in 0..N {
                let (x, v) = isocast_protocol::spring_eval(
                    stiffness,
                    damping,
                    mass,
                    t_sec,
                    self.from[i],
                    self.vel[i],
                    self.to[i],
                );
                val[i] = x;
                vel[i] = v;
                if !isocast_protocol::spring_settled(
                    stiffness, damping, mass, x, v, self.to[i], pos_tol, vel_tol,
                ) {
                    all_settled = false;
                }
            }
            if all_settled {
                return (self.to, [0.0; N], true);
            }
            return (val, vel, false);
        }
        if self.duration_ns <= 0 || elapsed >= self.duration_ns {
            return (self.to, [0.0; N], true);
        }
        let dur_sec = (self.duration_ns as f64 / 1e9) as f32;
        let p = (elapsed as f64 / self.duration_ns as f64).clamp(0.0, 1.0) as f32;
        let t = self.easing.apply(p);
        let deriv = self.easing.derivative(p) / dur_sec;
        let mut val = [0.0; N];
        let mut vel = [0.0; N];
        for i in 0..N {
            let delta = self.to[i] - self.from[i];
            val[i] = self.from[i] + delta * t;
            vel[i] = delta * deriv;
        }
        (val, vel, false)
    }
}

/// Active `animate_changes` tracks for one scene item.
#[derive(Debug, Clone, Default)]
pub(crate) struct NodeChangeState {
    pub layout: Option<ChangeTrack<4>>,
    pub opacity: Option<ChangeTrack<1>>,
    pub transform: Option<ChangeTrack<6>>,
    pub background: Option<ChangeTrack<4>>,
    pub border: Option<ChangeTrack<5>>,
    pub radius: Option<ChangeTrack<4>>,
    pub shadow: Option<ChangeTrack<7>>,
    pub crop: Option<ChangeTrack<4>>,
}

impl NodeChangeState {
    pub(crate) fn is_empty(&self) -> bool {
        self.layout.is_none()
            && self.opacity.is_none()
            && self.transform.is_none()
            && self.background.is_none()
            && self.border.is_none()
            && self.radius.is_none()
            && self.shadow.is_none()
            && self.crop.is_none()
    }

    pub(crate) fn active_tracks(&self) -> u32 {
        u32::from(self.layout.is_some())
            + u32::from(self.opacity.is_some())
            + u32::from(self.transform.is_some())
            + u32::from(self.background.is_some())
            + u32::from(self.border.is_some())
            + u32::from(self.radius.is_some())
            + u32::from(self.shadow.is_some())
            + u32::from(self.crop.is_some())
    }

    /// Update tracks when adopting `new` over `old` at `at` with `cfg`.
    /// Active tracks whose target changed are retargeted smoothly from their
    /// live value at `at`.
    pub(crate) fn sync(
        &mut self,
        old: &ItemSnapshot,
        new: &ItemSnapshot,
        cfg: &isocast_protocol::AnimateChanges,
        at: crate::Time,
    ) {
        use isocast_protocol::AnimatedProperty as P;
        const PX_TOL: (f32, f32) = (0.05, 0.5);
        const UNIT_TOL: (f32, f32) = (0.0005, 0.005);
        sync_track(
            &mut self.layout,
            old.layout,
            new.layout,
            cfg.includes(P::Layout),
            at,
            cfg,
            PX_TOL,
        );
        sync_track(
            &mut self.opacity,
            [old.opacity],
            [new.opacity],
            cfg.includes(P::Opacity),
            at,
            cfg,
            UNIT_TOL,
        );
        sync_track(
            &mut self.transform,
            old.transform,
            new.transform,
            cfg.includes(P::Transform),
            at,
            cfg,
            UNIT_TOL,
        );
        sync_track(
            &mut self.background,
            old.background,
            new.background,
            cfg.includes(P::Background),
            at,
            cfg,
            UNIT_TOL,
        );
        sync_track(
            &mut self.border,
            old.border,
            new.border,
            cfg.includes(P::Border),
            at,
            cfg,
            UNIT_TOL,
        );
        sync_track(
            &mut self.radius,
            old.radius,
            new.radius,
            cfg.includes(P::Radius),
            at,
            cfg,
            PX_TOL,
        );
        let old_shadow = match (old.has_shadow, new.has_shadow) {
            (false, true) => [
                new.shadow[0],
                new.shadow[1],
                new.shadow[2],
                0.0,
                0.0,
                0.0,
                0.0,
            ],
            _ => old.shadow,
        };
        let new_shadow = match (old.has_shadow, new.has_shadow) {
            (true, false) => [
                old.shadow[0],
                old.shadow[1],
                old.shadow[2],
                0.0,
                0.0,
                0.0,
                0.0,
            ],
            _ => new.shadow,
        };
        sync_track(
            &mut self.shadow,
            old_shadow,
            new_shadow,
            cfg.includes(P::Shadow),
            at,
            cfg,
            UNIT_TOL,
        );
        sync_track(
            &mut self.crop,
            old.crop,
            new.crop,
            cfg.includes(P::Crop),
            at,
            cfg,
            PX_TOL,
        );
    }

    /// Evaluate live [`ItemSnapshot`] at `at`, pruning finished tracks.
    /// Returns `(live_snapshot, any_still_active)`.
    pub(crate) fn evaluate(
        &mut self,
        target: &ItemSnapshot,
        at: crate::Time,
    ) -> (ItemSnapshot, bool) {
        const PX_TOL: (f32, f32) = (0.05, 0.5);
        const UNIT_TOL: (f32, f32) = (0.0005, 0.005);
        let mut out = *target;
        let mut active = false;
        if let Some(track) = self.layout {
            let (val, _, done) = track.eval(at, PX_TOL.0, PX_TOL.1);
            out.layout = val;
            if done {
                self.layout = None;
            } else {
                active = true;
            }
        }
        if let Some(track) = self.opacity {
            let (val, _, done) = track.eval(at, UNIT_TOL.0, UNIT_TOL.1);
            out.opacity = val[0].clamp(0.0, 1.0);
            if done {
                self.opacity = None;
            } else {
                active = true;
            }
        }
        if let Some(track) = self.transform {
            let (val, _, done) = track.eval(at, UNIT_TOL.0, UNIT_TOL.1);
            out.transform = val;
            if done {
                self.transform = None;
            } else {
                active = true;
            }
        }
        if let Some(track) = self.background {
            let (val, _, done) = track.eval(at, UNIT_TOL.0, UNIT_TOL.1);
            out.background = val;
            if val[3] > 0.0 {
                out.has_background = true;
            }
            if done {
                self.background = None;
            } else {
                active = true;
            }
        }
        if let Some(track) = self.border {
            let (val, _, done) = track.eval(at, UNIT_TOL.0, UNIT_TOL.1);
            out.border = val;
            if val[0] > 0.0 && val[4] > 0.0 {
                out.has_border = true;
            }
            if done {
                self.border = None;
            } else {
                active = true;
            }
        }
        if let Some(track) = self.radius {
            let (val, _, done) = track.eval(at, PX_TOL.0, PX_TOL.1);
            out.radius = val;
            if done {
                self.radius = None;
            } else {
                active = true;
            }
        }
        if let Some(track) = self.shadow {
            let (val, _, done) = track.eval(at, UNIT_TOL.0, UNIT_TOL.1);
            out.shadow = val;
            if val[6] > 0.0 {
                out.has_shadow = true;
            }
            if done {
                self.shadow = None;
            } else {
                active = true;
            }
        }
        if let Some(track) = self.crop {
            let (val, _, done) = track.eval(at, PX_TOL.0, PX_TOL.1);
            out.crop = val;
            if done {
                self.crop = None;
            } else {
                active = true;
            }
        }
        (out, active)
    }

    /// Non-mutating sample of the live snapshot at `at` (for capturing ghosts
    /// or inspecting state without pruning).
    pub(crate) fn peek(&self, target: &ItemSnapshot, at: crate::Time) -> ItemSnapshot {
        let mut copy = self.clone();
        copy.evaluate(target, at).0
    }
}

fn differs<const N: usize>(a: &[f32; N], b: &[f32; N]) -> bool {
    a.iter().zip(b).any(|(x, y)| (x - y).abs() > 1e-5)
}

fn sync_track<const N: usize>(
    slot: &mut Option<ChangeTrack<N>>,
    old: [f32; N],
    new: [f32; N],
    enabled: bool,
    at: crate::Time,
    cfg: &isocast_protocol::AnimateChanges,
    tol: (f32, f32),
) {
    if !enabled || cfg.duration_ms == 0 {
        *slot = None;
        return;
    }
    let duration_ns = i64::from(cfg.duration_ms) * 1_000_000;
    if let Some(track) = slot {
        if differs(&track.to, &new) {
            let (curr, vel, _) = track.eval(at, tol.0, tol.1);
            *track = ChangeTrack {
                from: curr,
                vel,
                to: new,
                began: at,
                duration_ns,
                easing: cfg.easing,
            };
        } else {
            let (_, _, done) = track.eval(at, tol.0, tol.1);
            if done {
                *slot = None;
            }
        }
    } else if differs(&old, &new) {
        *slot = Some(ChangeTrack {
            from: old,
            vel: [0.0; N],
            to: new,
            began: at,
            duration_ns,
            easing: cfg.easing,
        });
    }
}

/// An active `enter` animation on a scene item.
#[derive(Debug, Clone)]
pub(crate) struct ActiveEnter {
    pub began: crate::Time,
    pub anim: CompiledAnim,
}

/// What an exiting ghost draw samples.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExitingSample {
    Nothing,
    Source(std::sync::Arc<str>),
    Scene(std::sync::Arc<str>),
    Content(u64),
}

/// One draw belonging to an exiting item (root or visible descendant).
#[derive(Debug, Clone)]
pub(crate) struct ExitingDraw {
    pub is_root: bool,
    pub rel_transform: Affine,
    pub rel_opacity: f32,
    pub shadow: bool,
    pub margin: f32,
    pub target: (u32, u32),
    pub placed: Placed,
    pub sample: ExitingSample,
    /// Slot in `DrawList::records` assigned on adoption.
    pub record_index: usize,
    /// Whether this draw is currently visible (opacity > 0, size > 0).
    pub shown: bool,
}

/// An item currently playing its `exit` animation after being hidden or
/// removed from a scene.
#[derive(Debug, Clone)]
pub(crate) struct ExitingItem {
    pub id: u32,
    pub scene_id: std::sync::Arc<str>,
    pub parent_id: Option<u32>,
    /// First visible node after this subtree in `old` that is still present in `new`.
    pub next_sibling_id: Option<u32>,
    /// Fallback parent world transform if `parent_id` is no longer shown.
    pub outer: Affine,
    /// Captured live center and own transform of the exiting root at `began`.
    pub center: [f32; 2],
    pub own: Affine,
    /// Captured live effective opacity of the exiting root at `began`.
    pub live_opacity: f32,
    /// Captured base values for keyframe interpolation.
    pub base: Values,
    pub began: crate::Time,
    pub anim: CompiledAnim,
    /// Draws of the exiting root and its visible descendants.
    pub draws: Vec<ExitingDraw>,
    /// Last evaluated root world transform and opacity.
    pub current_world: Affine,
    pub current_opacity: f32,
}

impl ExitingItem {
    /// Place transform for the exiting root with keyframe `values`.
    pub(crate) fn place(&self, values: &Values) -> Affine {
        let mut place = Affine::translate(self.center[0] + values[0], self.center[1] + values[1]);
        if values[3] != 0.0 {
            place = place.after(Affine::rotate(values[3]));
        }
        if values[2] != 1.0 {
            place = place.after(Affine::scale(values[2]));
        }
        place.after(self.own)
    }

    /// Evaluate the exit animation at `at`, updating `current_world` and
    /// `current_opacity` and returning the animated [`Values`] (or `None` if
    /// the exit animation has finished).
    pub(crate) fn evaluate(&mut self, at: crate::Time, parent_world: Affine) -> Option<Values> {
        let elapsed = at.as_nanos().saturating_sub(self.began.as_nanos()).max(0);
        if self.anim.is_finished(elapsed) {
            return None;
        }
        let mut values = self.base;
        self.anim.evaluate_elapsed(elapsed, &mut values);
        self.current_world = parent_world.after(self.place(&values));
        self.current_opacity = (self.live_opacity * self.anim.opacity(&values)).clamp(0.0, 1.0);
        Some(values)
    }
}

/// Hard cap on simultaneously active exiting ghost items so repeated
/// additions/removals cannot accumulate unbounded draw records, content
/// textures, or retained source frames.
pub(crate) const MAX_EXIT_GHOSTS: usize = 64;

/// Hard cap on total [`ExitingDraw`] records across all active exit ghosts,
/// so a handful of large exiting groups cannot exceed the ghost budget.
pub(crate) const MAX_EXIT_DRAWS: usize = 512;

/// Pure-CPU temporal state across scene adoptions: `animate_changes`, `enter`
/// animations, and `exit` ghosts (for hidden or removed items). Owned by
/// `DrawList` and testable directly without a GPU.
#[derive(Default)]
pub(crate) struct MotionState {
    initialized: bool,
    /// Per-node live world transform (matching `compiled.nodes`).
    pub world: Vec<Affine>,
    /// Per-node live effective opacity product down the tree.
    pub opacity: Vec<f32>,
    /// Per-node live [`ItemSnapshot`] (reflecting active `animate_changes`).
    pub live_snap: Vec<ItemSnapshot>,
    /// Per-node effective visibility (node and all ancestors visible).
    pub shown: Vec<bool>,
    /// Active `animate_changes` tracks by `NodeId`.
    pub changes: HashMap<u32, NodeChangeState>,
    /// Active `enter` animations by `NodeId`.
    pub enters: HashMap<u32, ActiveEnter>,
    /// Active `exit` items (hidden or removed from their scene).
    pub exits: Vec<ExitingItem>,
    /// Incremented whenever the set of active exits changes.
    pub exit_generation: u64,
    /// Per-scene flag: true if the scene had active changes/enters that need
    /// a pass (including one final pass to write resting values on finish).
    pub scene_dirty: Vec<bool>,
    /// How each of the old scenes' draws was zoomed to the mouse; empty
    /// when none was.
    pub zooms: Vec<Option<crate::zoom::Zoom>>,
}

impl MotionState {
    /// Adopt `new` scenes (previously `old`, if any) at `at`. Starts/retargets
    /// `animate_changes`, starts `enter` animations for newly appearing items,
    /// and captures `exit` ghosts for newly hidden/removed items.
    pub(crate) fn adopt(
        &mut self,
        old: Option<&crate::compiled::CompiledScenes>,
        new: &crate::compiled::CompiledScenes,
        at: crate::Time,
    ) {
        let mut new_shown = vec![false; new.nodes.len()];
        let mut new_shown_by_id: HashMap<u32, bool> = HashMap::with_capacity(new.nodes.len());
        for (ni, node) in new.nodes.iter().enumerate() {
            let parent = node.parent.is_none_or(|p| new_shown[p]);
            let s = parent && node.visible;
            new_shown[ni] = s;
            new_shown_by_id.insert(node.id, s);
        }

        if self.initialized
            && let Some(old) = old
        {
            let mut old_index_by_id: HashMap<u32, usize> = HashMap::with_capacity(old.nodes.len());
            for (oi, node) in old.nodes.iter().enumerate() {
                old_index_by_id.insert(node.id, oi);
            }

            // Compute exact live snapshots & world transforms for `old` at `at`
            // so newly exiting items start from their exact on-screen pose.
            let mut old_snap = self.live_snap.clone();
            if old_snap.len() != old.nodes.len() {
                old_snap = old.nodes.iter().map(|n| n.snapshot).collect();
            }
            let mut old_world = vec![Affine::IDENTITY; old.nodes.len()];
            let mut old_opacity = vec![1.0f32; old.nodes.len()];
            for (oi, node) in old.nodes.iter().enumerate() {
                if let Some(change) = self.changes.get(&node.id) {
                    old_snap[oi] = change.peek(&node.snapshot, at);
                }
                let parent_world = node.parent.map_or(Affine::IDENTITY, |p| old_world[p]);
                let parent_opacity = node.parent.map_or(1.0, |p| old_opacity[p]);
                let place = old_snap[oi].place_with_keyframes(0.0, 0.0, 1.0, 0.0);
                // If `self.world` already has animated keyframe offsets from the
                // last tick, preserve them when no change track moved this node.
                old_world[oi] = if self.changes.contains_key(&node.id) {
                    parent_world.after(place)
                } else {
                    self.world
                        .get(oi)
                        .copied()
                        .unwrap_or_else(|| parent_world.after(place))
                };
                old_opacity[oi] = if self.changes.contains_key(&node.id) {
                    parent_opacity * old_snap[oi].opacity
                } else {
                    self.opacity
                        .get(oi)
                        .copied()
                        .unwrap_or(parent_opacity * old_snap[oi].opacity)
                };
            }

            // Prune finished/reappeared/gone-scene exits from earlier adoptions.
            self.prune_expired_exits(at);
            let before_exits = self.exits.len();
            self.exits.retain(|exit| {
                new_shown_by_id.get(&exit.id) != Some(&true)
                    && new.list.iter().any(|s| s.id == exit.scene_id)
            });
            if self.exits.len() != before_exits {
                self.exit_generation += 1;
            }

            // Detect newly hidden or removed items with `exit`.
            let mut ancestor_exiting = vec![false; old.nodes.len()];
            for scene in &old.list {
                if !new.list.iter().any(|s| s.id == scene.id) {
                    continue;
                }
                let range = scene.nodes.clone();
                for oi in range.clone() {
                    let was_shown = self.shown.get(oi).copied().unwrap_or(false);
                    if !was_shown {
                        continue;
                    }
                    let old_node = &old.nodes[oi];
                    if old_node.parent.is_some_and(|p| ancestor_exiting[p]) {
                        ancestor_exiting[oi] = true;
                        continue;
                    }
                    let still_shown = new_shown_by_id.get(&old_node.id) == Some(&true);
                    if still_shown {
                        continue;
                    }
                    let Some(exit_idx) = old_node.exit else {
                        continue;
                    };
                    ancestor_exiting[oi] = true;
                    if self.exits.iter().any(|e| e.id == old_node.id) {
                        continue;
                    }
                    let anim = old.item_anims[exit_idx as usize].clone();
                    if anim.is_finished(0) {
                        continue;
                    }
                    // Collect subtree range in `old.nodes`.
                    let mut end = oi + 1;
                    while end < range.end {
                        let mut cur = old.nodes[end].parent;
                        let mut inside = false;
                        while let Some(p) = cur {
                            if p == oi {
                                inside = true;
                                break;
                            }
                            cur = old.nodes[p].parent;
                        }
                        if !inside {
                            break;
                        }
                        end += 1;
                    }
                    let next_sibling_id = (end..range.end)
                        .find(|&k| new_shown_by_id.get(&old.nodes[k].id) == Some(&true))
                        .map(|k| old.nodes[k].id);
                    let outer = old_node.parent.map_or(Affine::IDENTITY, |p| old_world[p]);
                    let root_world = old_world[oi];
                    let root_inv = root_world.inverse();
                    let root_opacity = old_opacity[oi];
                    let (center, own) = old_snap[oi].center_and_own();
                    let base = old_snap[oi].base_values();
                    let mut draws = Vec::new();
                    for di in oi..end {
                        if !self.shown.get(di).copied().unwrap_or(false) {
                            continue;
                        }
                        let dnode = &old.nodes[di];
                        let rel_transform = if di == oi {
                            Affine::IDENTITY
                        } else {
                            root_inv.after(old_world[di])
                        };
                        let rel_opacity = if di == oi || root_opacity <= 0.0 {
                            1.0
                        } else {
                            (old_opacity[di] / root_opacity).clamp(0.0, 1.0)
                        };
                        for draw_idx in dnode.draws.clone() {
                            let draw = &old.draws[draw_idx as usize];
                            let mut placed = draw.placed;
                            old_snap[di].apply_to_placed(&mut placed);
                            placed.transform = old_world[di];
                            placed.opacity = old_opacity[di];
                            // Exiting ghost isn't tied to old compiled clip indices.
                            placed.clip = 0;
                            // It leaves as it was seen, zoomed or not.
                            placed.zoom = self.zooms.get(draw_idx as usize).copied().flatten();
                            let sample = match draw.sample {
                                crate::compiled::Sample::Nothing => ExitingSample::Nothing,
                                crate::compiled::Sample::Source(s) => {
                                    ExitingSample::Source(old.sources[s as usize].clone())
                                }
                                crate::compiled::Sample::Scene(sc) => {
                                    ExitingSample::Scene(old.list[sc as usize].id.clone())
                                }
                                crate::compiled::Sample::Content(c) => {
                                    ExitingSample::Content(old.contents[c as usize].key)
                                }
                                crate::compiled::Sample::Temporal(ti) => {
                                    let s = old.temporal[ti as usize].source;
                                    ExitingSample::Source(old.sources[s as usize].clone())
                                }
                            };
                            draws.push(ExitingDraw {
                                is_root: di == oi,
                                rel_transform,
                                rel_opacity,
                                shadow: draw.shadow,
                                margin: draw.margin,
                                target: draw.target,
                                placed,
                                sample,
                                record_index: 0,
                                shown: true,
                            });
                        }
                    }
                    if !draws.is_empty() {
                        draws.truncate(MAX_EXIT_DRAWS);
                        self.exits.push(ExitingItem {
                            id: old_node.id,
                            scene_id: scene.id.clone(),
                            parent_id: old_node.parent.map(|p| old.nodes[p].id),
                            next_sibling_id,
                            outer,
                            center,
                            own,
                            live_opacity: root_opacity,
                            base,
                            began: at,
                            anim,
                            draws,
                            current_world: root_world,
                            current_opacity: root_opacity,
                        });
                        self.exit_generation += 1;
                        self.enforce_exit_cap();
                    }
                }
            }
            self.enforce_exit_cap();

            // Retain valid active `enter` animations and start new ones.
            self.enters.retain(|id, enter| {
                let elapsed = at.as_nanos().saturating_sub(enter.began.as_nanos()).max(0);
                !enter.anim.is_finished(elapsed) && new_shown_by_id.get(id) == Some(&true)
            });
            for (ni, node) in new.nodes.iter().enumerate() {
                if !new_shown[ni] {
                    continue;
                }
                let was_shown = old_index_by_id
                    .get(&node.id)
                    .is_some_and(|&oi| self.shown.get(oi).copied().unwrap_or(false));
                if !was_shown && let Some(enter_idx) = node.enter {
                    let anim = new.item_anims[enter_idx as usize].clone();
                    if !anim.is_finished(0) {
                        self.enters.insert(node.id, ActiveEnter { began: at, anim });
                    }
                }
            }

            // Sync `animate_changes` for items shown in both `old` and `new`.
            self.changes
                .retain(|id, _| new_shown_by_id.get(id) == Some(&true));
            for (ni, node) in new.nodes.iter().enumerate() {
                if !new_shown[ni] {
                    self.changes.remove(&node.id);
                    continue;
                }
                let Some(cfg_idx) = node.animate_changes else {
                    self.changes.remove(&node.id);
                    continue;
                };
                let Some(&oi) = old_index_by_id.get(&node.id) else {
                    self.changes.remove(&node.id);
                    continue;
                };
                if !self.shown.get(oi).copied().unwrap_or(false) {
                    self.changes.remove(&node.id);
                    continue;
                }
                let cfg = &new.animate_changes[cfg_idx as usize];
                let entry = self.changes.entry(node.id).or_default();
                entry.sync(&old.nodes[oi].snapshot, &node.snapshot, cfg, at);
                if entry.is_empty() {
                    self.changes.remove(&node.id);
                }
            }
        }

        // Rebuild per-node arrays for `new`.
        self.world = new.nodes.iter().map(|n| n.transform).collect();
        self.opacity = vec![1.0; new.nodes.len()];
        for (ni, node) in new.nodes.iter().enumerate() {
            let parent = node.parent.map_or(1.0, |p| self.opacity[p]);
            self.opacity[ni] = parent * node.opacity;
        }
        self.live_snap = new.nodes.iter().map(|n| n.snapshot).collect();
        self.shown = new_shown;
        self.scene_dirty = new
            .list
            .iter()
            .map(|scene| {
                scene.nodes.clone().any(|ni| {
                    let id = new.nodes[ni].id;
                    self.changes.contains_key(&id) || self.enters.contains_key(&id)
                })
            })
            .collect();
        self.initialized = true;
    }

    /// Whether scene `scene_idx` has any active `animate_changes`, `enter`,
    /// or `exit` state (or needs one cleanup tick).
    pub(crate) fn has_work(
        &self,
        compiled: &crate::compiled::CompiledScenes,
        scene_idx: usize,
    ) -> bool {
        self.scene_dirty.get(scene_idx).copied().unwrap_or(false)
            || self
                .exits
                .iter()
                .any(|exit| exit.scene_id == compiled.list[scene_idx].id)
    }

    /// Pure-CPU evaluation of one scene's `animate_changes`, `enter`, and
    /// `exit` state at `at` (updating `world`, `opacity`, `live_snap`, and
    /// `exits`). Returns `(active_tracks_evaluated, any_exits_changed)`.
    #[cfg(test)]
    pub(crate) fn step_scene_cpu(
        &mut self,
        compiled: &crate::compiled::CompiledScenes,
        scene_idx: usize,
        at: crate::Time,
    ) -> (u32, bool) {
        let mut evaluated = 0u32;
        let scene = &compiled.list[scene_idx];
        let mut any_still_active = false;
        if self.scene_dirty.get(scene_idx).copied().unwrap_or(false) {
            for ni in scene.nodes.clone() {
                let node = &compiled.nodes[ni];
                let mut snap = node.snapshot;
                if let Some(change) = self.changes.get_mut(&node.id) {
                    evaluated += change.active_tracks();
                    let (live, active) = change.evaluate(&node.snapshot, at);
                    snap = live;
                    if active {
                        any_still_active = true;
                    } else {
                        self.changes.remove(&node.id);
                    }
                }
                self.live_snap[ni] = snap;
                let mut kf_tx = 0.0;
                let mut kf_ty = 0.0;
                let mut kf_scale = 1.0;
                let mut kf_rot = 0.0;
                let mut enter_opacity = 1.0;
                if let Some(enter) = self.enters.get(&node.id) {
                    let elapsed = at.as_nanos().saturating_sub(enter.began.as_nanos()).max(0);
                    if enter.anim.is_finished(elapsed) {
                        self.enters.remove(&node.id);
                    } else {
                        any_still_active = true;
                        evaluated += enter.anim.track_count();
                        let mut vals = snap.base_values();
                        enter.anim.evaluate_elapsed(elapsed, &mut vals);
                        kf_tx = vals[0];
                        kf_ty = vals[1];
                        kf_scale = vals[2];
                        kf_rot = vals[3];
                        enter_opacity = enter.anim.opacity(&vals);
                    }
                }
                let parent_world = node.parent.map_or(Affine::IDENTITY, |p| self.world[p]);
                let parent_opacity = node.parent.map_or(1.0, |p| self.opacity[p]);
                self.world[ni] =
                    parent_world.after(snap.place_with_keyframes(kf_tx, kf_ty, kf_scale, kf_rot));
                self.opacity[ni] = (parent_opacity * snap.opacity * enter_opacity).clamp(0.0, 1.0);
            }
            self.scene_dirty[scene_idx] = any_still_active;
        }
        let before_exits = self.exits.len();
        let scene_id = &scene.id;
        let mut i = 0;
        while i < self.exits.len() {
            if &self.exits[i].scene_id != scene_id {
                i += 1;
                continue;
            }
            let parent_world = self.exits[i]
                .parent_id
                .and_then(|pid| {
                    scene.nodes.clone().find(|&ni| {
                        compiled.nodes[ni].id == pid && self.shown.get(ni).copied().unwrap_or(false)
                    })
                })
                .map_or(self.exits[i].outer, |pi| self.world[pi]);
            if self.exits[i].evaluate(at, parent_world).is_some() {
                evaluated += self.exits[i].anim.track_count();
                i += 1;
            } else {
                self.exits.remove(i);
            }
        }
        let exits_changed = self.exits.len() != before_exits;
        if exits_changed {
            self.exit_generation += 1;
        }
        (evaluated, exits_changed)
    }

    /// All video source ids referenced by currently active exiting items.
    pub(crate) fn exit_sources(&self) -> Vec<std::sync::Arc<str>> {
        let mut out = Vec::new();
        for exit in &self.exits {
            for draw in &exit.draws {
                if let ExitingSample::Source(id) = &draw.sample
                    && !out.contains(id)
                {
                    out.push(id.clone());
                }
            }
        }
        out
    }

    /// Remove every exit ghost across all scenes whose animation has finished
    /// at `at`, leaving `scene_dirty`, `enters`, and `changes` intact so
    /// off-air scenes still write their resting records when next drawn.
    pub(crate) fn prune_expired_exits(&mut self, at: crate::Time) -> bool {
        let before = self.exits.len();
        self.exits.retain(|exit| {
            let elapsed = at.as_nanos().saturating_sub(exit.began.as_nanos()).max(0);
            !exit.anim.is_finished(elapsed)
        });
        if self.exits.len() != before {
            self.exit_generation += 1;
            true
        } else {
            false
        }
    }

    /// Cap `self.exits` at [`MAX_EXIT_GHOSTS`] and [`MAX_EXIT_DRAWS`],
    /// evicting the oldest entries first (earliest `began`, breaking ties by
    /// insertion order) and bumping `exit_generation` so records, content
    /// textures, and ghost frames drop evicted entries cleanly.
    fn enforce_exit_cap(&mut self) {
        let mut total_draws: usize = self.exits.iter().map(|e| e.draws.len()).sum();
        if self.exits.len() <= MAX_EXIT_GHOSTS && total_draws <= MAX_EXIT_DRAWS {
            return;
        }
        while self.exits.len() > MAX_EXIT_GHOSTS || total_draws > MAX_EXIT_DRAWS {
            let oldest = self
                .exits
                .iter()
                .enumerate()
                .min_by_key(|(_, exit)| exit.began.as_nanos())
                .map(|(idx, _)| idx)
                .unwrap_or(0);
            let removed = self.exits.remove(oldest);
            total_draws = total_draws.saturating_sub(removed.draws.len());
        }
        self.exit_generation += 1;
    }

    /// All content picture keys referenced by currently active exiting items.
    pub(crate) fn exit_content_keys(&self) -> Vec<u64> {
        let mut out = Vec::new();
        for exit in &self.exits {
            for draw in &exit.draws {
                if let ExitingSample::Content(key) = draw.sample
                    && !out.contains(&key)
                {
                    out.push(key);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Time;
    use serde_json::{Value, json};

    fn animated(set: Value, animation: Value) -> (Animations, Clocks) {
        let set: Keyframes = serde_json::from_value(set).unwrap();
        let animation: Animation = serde_json::from_value(animation).unwrap();
        let item: SceneItem = serde_json::from_value(json!({
            "rect": {"x": 0, "y": 0, "width": 200, "height": 100},
            "style": {"opacity": 0.5},
            "animations": [animation],
        }))
        .unwrap();
        let mut animations = Animations::default();
        let sets = HashMap::from([(set.id.as_str(), &set)]);
        animations
            .add(&item, 0, [0.0, 0.0, 200.0, 100.0], &sets)
            .unwrap();
        let start = Time::from_nanos(1_000_000_000);
        let clocks = Clocks {
            on_air: start,
            shown: start,
            epoch: start,
        };
        (animations, clocks)
    }

    fn at_ms(animations: &Animations, clocks: &Clocks, ms: i64) -> Values {
        let at = Time::from_nanos(clocks.on_air.as_nanos() + ms * 1_000_000);
        evaluate(animations, at, clocks)
    }

    fn evaluate(animations: &Animations, at: Time, clocks: &Clocks) -> Values {
        let mut values = animations.items[0].base;
        animations.evaluate(0, at, clocks, &mut values);
        values
    }

    #[test]
    fn linear_translate_moves_evenly_and_holds_its_end() {
        let (animations, clocks) = animated(
            json!({"id": "slide", "frames": [
                {"at": 0.0, "translate": [0, 0]},
                {"at": 1.0, "translate": [300, "50%"]},
            ]}),
            json!({"keyframes": "slide", "duration_ms": 1000, "easing": "linear"}),
        );
        for frame in 0..=60 {
            // 60 fps: exactly 5 px a frame.
            let ns = frame * 1_000_000_000 / 60;
            let at = Time::from_nanos(clocks.on_air.as_nanos() + ns);
            let values = evaluate(&animations, at, &clocks);
            assert!(
                (values[0] - 5.0 * frame as f32).abs() < 1e-3,
                "{frame}: {values:?}"
            );
            assert!((values[1] - 50.0 * frame as f32 / 60.0).abs() < 1e-3);
        }
        // Filled forwards (the default, both).
        assert_eq!(at_ms(&animations, &clocks, 5000)[0], 300.0);
        // Nothing else moves.
        assert_eq!(animations.items[0].props, Property::Translate.bit());
        assert_eq!(animations.items[0].tracks, 1);
    }

    #[test]
    fn implicit_stops_start_from_the_items_own_values() {
        let (animations, clocks) = animated(
            json!({"id": "glow", "frames": [{"at": 0.5, "background": "#ff0000", "opacity": 0.0}]}),
            json!({"keyframes": "glow", "duration_ms": 1000, "easing": "linear"}),
        );
        // No background of its own: from transparent, to red at the middle
        // and back.
        let quarter = at_ms(&animations, &clocks, 250);
        assert!((quarter[8] - 0.5).abs() < 1e-6, "{quarter:?}");
        assert!((quarter[5] - 0.5).abs() < 1e-6, "premultiplied red");
        assert!((quarter[4] - 0.5).abs() < 1e-6, "opacity from 1 to 0");
        let middle = at_ms(&animations, &clocks, 500);
        assert_eq!(&middle[5..9], &[1.0, 0.0, 0.0, 1.0]);
        assert_eq!(animations.items[0].tracks, 2);
    }

    #[test]
    fn delays_iterations_directions_and_fills_follow_css() {
        let set =
            json!({"id": "a", "frames": [{"at": 0.0, "scale": 0.0}, {"at": 1.0, "scale": 1.0}]});
        let (alternate, clocks) = animated(
            set.clone(),
            json!({"keyframes": "a", "duration_ms": 1000, "easing": "linear",
                   "iterations": "infinite", "direction": "alternate"}),
        );
        assert!((at_ms(&alternate, &clocks, 250)[2] - 0.25).abs() < 1e-6);
        assert!((at_ms(&alternate, &clocks, 1250)[2] - 0.75).abs() < 1e-6);
        // After 60 s (60 runs), exactly at the start of a forward run.
        assert_eq!(at_ms(&alternate, &clocks, 60_000)[2], 0.0);
        assert_eq!(at_ms(&alternate, &clocks, 61_000)[2], 1.0);
        let (delayed, clocks) = animated(
            set.clone(),
            json!({"keyframes": "a", "duration_ms": 1000, "delay_ms": 500, "easing": "linear",
                   "iterations": 1.5, "fill": "none"}),
        );
        // Before its delay with no fill: its own value (a scale of 1).
        assert_eq!(at_ms(&delayed, &clocks, 100)[2], 1.0);
        assert!((at_ms(&delayed, &clocks, 750)[2] - 0.25).abs() < 1e-6);
        // Ended half way through its second run, without a fill.
        assert_eq!(at_ms(&delayed, &clocks, 3000)[2], 1.0);
        let (negative, clocks) = animated(
            set,
            json!({"keyframes": "a", "duration_ms": 1000, "delay_ms": -250, "easing": "linear",
                   "iterations": 1.5, "direction": "reverse"}),
        );
        // Started a quarter of the way through, backwards.
        assert!((at_ms(&negative, &clocks, 0)[2] - 0.75).abs() < 1e-6);
        // Held where the half run ended.
        assert!((at_ms(&negative, &clocks, 9000)[2] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn steps_jump_exactly_where_they_should() {
        let (animations, clocks) = animated(
            json!({"id": "s", "frames": [{"at": 0.0, "translate": [0, 0]}, {"at": 1.0, "translate": [300, 0]}]}),
            json!({"keyframes": "s", "duration_ms": 1000, "easing": {"steps": 4}}),
        );
        let mut jumps = 0;
        let mut last = 0.0;
        for frame in 0..=70 {
            let at = Time::from_nanos(clocks.on_air.as_nanos() + frame * 1_000_000_000 / 60);
            let x = evaluate(&animations, at, &clocks)[0];
            if x != last {
                jumps += 1;
                // At a quarter second's frame exactly.
                assert_eq!(frame % 15, 0, "{frame}: {x}");
            }
            last = x;
        }
        assert_eq!(jumps, 4);
    }
    fn compile_with_layout(
        setup: &isocast_protocol::Setup,
        layouter: &mut crate::layout::Layouter,
        ids: &mut crate::compiled::NodeIds,
    ) -> crate::compiled::CompiledScenes {
        let canvas = (setup.canvas.width, setup.canvas.height);
        let mut scenes = setup.scenes.clone();
        let mut used = Vec::new();
        layouter.resolve(
            &mut scenes,
            canvas,
            &|_| None,
            &mut crate::layout::NoContent,
            ids,
            &mut used,
        );
        crate::compiled::compile(
            scenes.into(),
            canvas,
            ids,
            None,
            &setup.keyframes,
            &mut |_| None,
        )
    }

    #[test]
    fn flip_animate_changes_follows_eased_path_and_retargets_without_jump() {
        let mut setup = isocast_protocol::Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 1920
height = 1080
fps = 60
[[scenes]]
id = "main"
items = [
  { id = "card", rect = { x = 0, y = 100, width = 200, height = 100 },
    animate_changes = { duration_ms = 500, easing = "ease_in_out", properties = ["layout"] },
    style = { background = "#ff0000" } }
]
[recording]
folder = "."
[recording.program]
enabled = false
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();
        let mut layouter = crate::layout::Layouter::default();
        let mut ids = crate::compiled::NodeIds::default();
        let mut motion = MotionState::default();
        let t0 = Time::from_nanos(1_000_000_000);
        let c0 = compile_with_layout(&setup, &mut layouter, &mut ids);
        motion.adopt(None, &c0, t0);

        // Patch 1: move card from x = 0 to x = 300 over 500 ms with ease_in_out.
        setup.scenes[0].items[0].rect.as_mut().unwrap().x = 300;
        let c1 = compile_with_layout(&setup, &mut layouter, &mut ids);
        motion.adopt(Some(&c0), &c1, t0);

        // Verify per-frame path for the first 15 frames (250 ms at 60 fps) within 0.5 px.
        let mut last_x = 0.0f32;
        for frame in 0..=15u64 {
            let at = t0.add_ticks(frame, 60);
            motion.step_scene_cpu(&c1, 0, at);
            let x = motion.world[0].0[2];
            let p = (frame as f32 / 30.0).clamp(0.0, 1.0);
            let want = 300.0 * Easing::EaseInOut.apply(p);
            assert!(
                (x - want).abs() <= 0.5,
                "frame {frame}: got x={x}, want {want}"
            );
            last_x = x;
        }
        assert!((last_x - 150.0).abs() <= 0.5, "halfway at 250ms: {last_x}");

        // Patch 2 mid-way at frame 15 (250 ms): retarget to x = 50 without a jump!
        let t_mid = t0.add_ticks(15, 60);
        setup.scenes[0].items[0].rect.as_mut().unwrap().x = 50;
        let c2 = compile_with_layout(&setup, &mut layouter, &mut ids);
        motion.adopt(Some(&c1), &c2, t_mid);

        // Max per-frame speed of cubic ease_in_out over 500ms for delta=100px:
        // max derivative of ease_in_out is 3.0 -> 3.0 * 100 / 0.5 * (1/60) = 10.0 px/frame.
        let max_step = 3.0 * (last_x - 50.0).abs() / 0.5 / 60.0 + 0.1;
        let mut prev_x = last_x;
        for frame in 0..=30u64 {
            let at = t_mid.add_ticks(frame, 60);
            motion.step_scene_cpu(&c2, 0, at);
            let x = motion.world[0].0[2];
            if frame == 0 {
                assert!(
                    (x - last_x).abs() < 1e-3,
                    "retarget jumped: {x} vs {last_x}"
                );
            } else {
                let step = (x - prev_x).abs();
                assert!(
                    step <= max_step,
                    "frame {frame}: step {step} exceeded max {max_step} ({prev_x} -> {x})"
                );
            }
            prev_x = x;
        }
        assert!((prev_x - 50.0).abs() < 1e-3, "settled at target: {prev_x}");
        assert!(
            motion.changes.is_empty(),
            "finished change tracks are pruned"
        );
    }

    #[test]
    fn removing_and_hiding_item_with_exit_draws_exact_frames_while_sibling_slides() {
        let base_toml = r##"
version = 1
name = "t"
[canvas]
width = 1920
height = 1080
fps = 60
[[sources]]
id = "cam"
kind = "color"
color = "#00ff00"
[[scenes]]
id = "main"
layout = { display = "flex", direction = "column" }
items = [
  { id = "top", source = "cam",
    layout = { width = 200, height = 100 },
    exit = { keyframes = "fade-out", duration_ms = 300, easing = "linear" } },
  { id = "bottom",
    layout = { width = 200, height = 100 },
    animate_changes = { duration_ms = 300, easing = "linear", properties = ["layout"] },
    style = { background = "#0000ff" } }
]
[recording]
folder = "."
[recording.program]
enabled = false
encoder = { codec = "hevc", quality = 70 }
"##;

        // Test both removal and hiding: both draw exit for exact 18 frames at 60 fps
        // while `bottom` slides up from y=100 to y=0.
        for remove_item in [true, false] {
            let mut setup = isocast_protocol::Setup::from_toml(base_toml).unwrap();
            let mut layouter = crate::layout::Layouter::default();
            let mut ids = crate::compiled::NodeIds::default();
            let mut motion = MotionState::default();
            let t0 = Time::from_nanos(1_000_000_000);

            let c0 = compile_with_layout(&setup, &mut layouter, &mut ids);
            motion.adopt(None, &c0, t0);
            assert_eq!(c0.nodes[0].snapshot.layout[1], 0.0);
            assert_eq!(c0.nodes[1].snapshot.layout[1], 100.0);

            if remove_item {
                setup.scenes[0].items.remove(0);
            } else {
                setup.scenes[0].items[0].visible = false;
            }
            let c1 = compile_with_layout(&setup, &mut layouter, &mut ids);
            motion.adopt(Some(&c0), &c1, t0);

            let bottom_idx = if remove_item { 0 } else { 1 };
            // Sibling immediately left old flow slot in compiled layout (y = 0).
            assert_eq!(c1.nodes[bottom_idx].snapshot.layout[1], 0.0);

            let mut exit_frames = 0u32;
            for frame in 0..=25u64 {
                let at = t0.add_ticks(frame, 60);
                motion.step_scene_cpu(&c1, 0, at);
                if !motion.exits.is_empty() {
                    exit_frames += 1;
                    // Source stays alive while exiting.
                    assert_eq!(
                        motion
                            .exit_sources()
                            .iter()
                            .map(|s| &**s)
                            .collect::<Vec<_>>(),
                        ["cam"]
                    );
                }
                if frame == 9 {
                    // Halfway (150ms): sibling at y = 50, exiting item opacity = 0.5.
                    let bottom_y = motion.world[bottom_idx].0[5];
                    assert!((bottom_y - 50.0).abs() <= 0.5, "bottom_y={bottom_y}");
                    assert!(
                        (motion.exits[0].current_opacity - 0.5).abs() < 1e-3,
                        "exit opacity={}",
                        motion.exits[0].current_opacity
                    );
                }
            }
            assert_eq!(
                exit_frames, 18,
                "remove={remove_item}: 300ms exit at 60fps must draw for exactly 18 frames"
            );
            assert!(motion.exit_sources().is_empty());
            assert!(motion.world[bottom_idx].0[5].abs() < 1e-3);
        }
    }
    #[test]
    fn spring_animate_changes_preserves_position_and_velocity_on_mid_flight_retarget() {
        let mut setup = isocast_protocol::Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 1920
height = 1080
fps = 60
[[scenes]]
id = "main"
items = [
  { id = "box", rect = { x = 0, y = 0, width = 100, height = 100 },
    animate_changes = { duration_ms = 800, easing = { spring = { stiffness = 180, damping = 18, mass = 1 } }, properties = ["layout"] },
    style = { background = "#ff0000" } }
]
[recording]
folder = "."
[recording.program]
enabled = false
encoder = { codec = "hevc", quality = 70 }
"##,
        )
        .unwrap();
        let mut layouter = crate::layout::Layouter::default();
        let mut ids = crate::compiled::NodeIds::default();
        let mut motion = MotionState::default();
        let t0 = Time::from_nanos(1_000_000_000);
        let c0 = compile_with_layout(&setup, &mut layouter, &mut ids);
        motion.adopt(None, &c0, t0);

        // Move 0 -> 400 px on a spring.
        setup.scenes[0].items[0].rect.as_mut().unwrap().x = 400;
        let c1 = compile_with_layout(&setup, &mut layouter, &mut ids);
        motion.adopt(Some(&c0), &c1, t0);

        // Interrupt at 100 ms while moving fast in +x direction!
        let t_int = t0 + std::time::Duration::from_millis(100);
        let node_id = c1.nodes[0].id;
        let (x_before, v_before, _) = motion.changes[&node_id]
            .layout
            .unwrap()
            .eval(t_int, 0.05, 0.5);
        assert!(v_before[0] > 500.0, "moving fast in +x: v={}", v_before[0]);

        // Retarget back to x = 0 at t_int!
        setup.scenes[0].items[0].rect.as_mut().unwrap().x = 0;
        let c2 = compile_with_layout(&setup, &mut layouter, &mut ids);
        motion.adopt(Some(&c1), &c2, t_int);

        let track_after = motion.changes[&node_id].layout.unwrap();
        let (x_after, v_after, _) = track_after.eval(t_int, 0.05, 0.5);
        assert!((x_after[0] - x_before[0]).abs() < 1e-3, "pos continuous");
        assert!((v_after[0] - v_before[0]).abs() < 1e-3, "vel continuous");

        // Momentum carries x slightly past x_before on the next 1/60s tick before reversing!
        motion.step_scene_cpu(&c2, 0, t_int.add_ticks(1, 60));
        let x_next = motion.world[0].0[2];
        assert!(
            x_next > x_before[0],
            "initial +x velocity must carry forward briefly before reversing: {x_next} vs {}",
            x_before[0]
        );

        // Eventually settles cleanly at 0 and prunes track.
        motion.step_scene_cpu(&c2, 0, t_int + std::time::Duration::from_secs(3));
        assert!(motion.world[0].0[2].abs() < 0.1);
        assert!(motion.changes.is_empty());
    }

    #[test]
    fn compiled_anim_total_duration_caps_unvalidated_huge_or_infinite_durations() {
        let sets = HashMap::new();
        for anim_json in [
            json!({"keyframes": "fade-out", "duration_ms": 1000, "iterations": 1e30}),
            json!({"keyframes": "fade-out", "duration_ms": u32::MAX, "iterations": 1}),
            json!({"keyframes": "fade-out", "duration_ms": 500, "delay_ms": i32::MAX}),
        ] {
            let anim: Animation = serde_json::from_value(anim_json).unwrap();
            let compiled = CompiledAnim::compile(&anim, [100.0, 100.0], &sets).unwrap();
            assert_eq!(compiled.total_duration_ns(), Some(MAX_TRANSITION_NS));
            assert!(!compiled.is_finished(MAX_TRANSITION_NS - 1));
            assert!(compiled.is_finished(MAX_TRANSITION_NS));
        }

        let infinite: Animation = serde_json::from_value(json!({
            "keyframes": "fade-out",
            "duration_ms": 500,
            "iterations": "infinite"
        }))
        .unwrap();
        let compiled_inf = CompiledAnim::compile(&infinite, [100.0, 100.0], &sets).unwrap();
        assert_eq!(compiled_inf.total_duration_ns(), None);
        assert!(!compiled_inf.is_finished(MAX_TRANSITION_NS - 1));
        assert!(compiled_inf.is_finished(MAX_TRANSITION_NS));
    }

    #[test]
    fn adopt_caps_exit_ghosts_at_max_and_evicts_oldest() {
        let mut toml = String::from(
            r##"
version = 1
name = "t"
[canvas]
width = 1920
height = 1080
fps = 60
"##,
        );
        for i in 0..100 {
            toml.push_str(&format!(
                "[[sources]]\nid = \"src-{i:03}\"\nkind = \"color\"\ncolor = \"#00ff00\"\n"
            ));
        }
        toml.push_str("[[scenes]]\nid = \"main\"\nitems = [\n");
        for i in 0..100 {
            toml.push_str(&format!(
                "  {{ id = \"item-{i:03}\", source = \"src-{i:03}\", rect = {{ x = {i}, y = 0, width = 20, height = 20 }}, exit = {{ keyframes = \"fade-out\", duration_ms = 5000, easing = \"linear\" }} }},\n"
            ));
        }
        toml.push_str(
            r##"]
[recording]
folder = "."
[recording.program]
enabled = false
encoder = { codec = "hevc", quality = 70 }
"##,
        );

        let mut setup = isocast_protocol::Setup::from_toml(&toml).unwrap();
        assert!(setup.validate().is_empty(), "{:?}", setup.validate());

        let mut layouter = crate::layout::Layouter::default();
        let mut ids = crate::compiled::NodeIds::default();
        let mut motion = MotionState::default();
        let t0 = Time::from_nanos(1_000_000_000);

        let c0 = compile_with_layout(&setup, &mut layouter, &mut ids);
        motion.adopt(None, &c0, t0);
        let initial_ids: Vec<u32> = c0.nodes.iter().map(|n| n.id).collect();
        assert_eq!(initial_ids.len(), 100);
        let gen_before = motion.exit_generation;

        // Flood MotionState::adopt with 100 simultaneous exits.
        let t1 = t0 + std::time::Duration::from_millis(100);
        setup.scenes[0].items.clear();
        let c1 = compile_with_layout(&setup, &mut layouter, &mut ids);
        motion.adopt(Some(&c0), &c1, t1);

        assert_eq!(motion.exits.len(), MAX_EXIT_GHOSTS);
        assert!(motion.exit_generation > gen_before);
        let kept_ids: Vec<u32> = motion.exits.iter().map(|e| e.id).collect();
        let oldest_dropped = 100 - MAX_EXIT_GHOSTS;
        assert_eq!(kept_ids, initial_ids[oldest_dropped..]);

        let exit_sources: Vec<String> = motion
            .exit_sources()
            .into_iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(exit_sources.len(), MAX_EXIT_GHOSTS);
        assert!(
            !exit_sources
                .iter()
                .any(|s| s == "src-000" || s == "src-035")
        );
        assert!(exit_sources.iter().any(|s| s == "src-036"));
        assert!(exit_sources.iter().any(|s| s == "src-099"));

        // A second wave at a later timestamp evicts the oldest surviving ghosts.
        let t2 = t1 + std::time::Duration::from_millis(100);
        for i in 0..10 {
            let item: SceneItem = serde_json::from_value(json!({
                "id": format!("wave2-{i:02}"),
                "source": format!("src-{i:03}"),
                "rect": {"x": i, "y": 40, "width": 20, "height": 20},
                "exit": {"keyframes": "fade-out", "duration_ms": 5000, "easing": "linear"}
            }))
            .unwrap();
            setup.scenes[0].items.push(item);
        }
        let c2 = compile_with_layout(&setup, &mut layouter, &mut ids);
        motion.adopt(Some(&c1), &c2, t2);
        let wave2_ids: Vec<u32> = c2.nodes.iter().map(|n| n.id).collect();
        assert_eq!(wave2_ids.len(), 10);
        let gen_before_wave2 = motion.exit_generation;

        let t3 = t2 + std::time::Duration::from_millis(100);
        setup.scenes[0].items.clear();
        let c3 = compile_with_layout(&setup, &mut layouter, &mut ids);
        motion.adopt(Some(&c2), &c3, t3);

        assert_eq!(motion.exits.len(), MAX_EXIT_GHOSTS);
        assert!(motion.exit_generation > gen_before_wave2);
        let kept_after_wave2: Vec<u32> = motion.exits.iter().map(|e| e.id).collect();
        let mut expected = initial_ids[oldest_dropped + 10..].to_vec();
        expected.extend_from_slice(&wave2_ids);
        assert_eq!(kept_after_wave2, expected);

        // Global exit pruning drops finished exits across all scenes without
        // clearing `scene_dirty`.
        motion.scene_dirty = vec![true];
        assert!(!motion.prune_expired_exits(t3));
        let gen_before_prune = motion.exit_generation;
        assert!(motion.prune_expired_exits(t3 + std::time::Duration::from_secs(6)));
        assert!(motion.exits.is_empty());
        assert!(motion.exit_generation > gen_before_prune);
        assert_eq!(motion.scene_dirty, vec![true]);
    }
}
