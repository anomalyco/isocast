//! Zoom to the mouse: a screen source's picture enlarged around the
//! pointer, following it, in every scene that shows the source.
//!
//! [`Motion`] is the whole of how it moves: a function of when the zoom was
//! switched, where the pointer was and what time it is, with no screen,
//! clock or GPU in it. Each item that shows the source steps one, since a
//! cropped item and a tall canvas each see another part of the screen.
//! [`SourceZoom`] is what they share: the switches, the settings and the
//! pointer. Only the composed picture zooms; the source's own frames, and
//! so its ISO file, are never touched.
//!
//! What it promises viewers:
//! - while the pointer stays in the middle of the picture nothing moves
//!   ([`STILL`]), and past that the picture catches up on a spring that
//!   never overshoots;
//! - nothing past the edges of what the item shows of the screen ever
//!   appears, including what the item crops away;
//! - a change of mind (off while zooming in, a new amount) carries on from
//!   where the picture is, at the speed it has.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use isocast_protocol::Setup;
use isocast_protocol::manifest::ZoomSpan;
use isocast_protocol::zoom::{MouseZoom, zoomable};

use crate::Time;
use crate::cover::Cover;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// How stiff the spring in and out is (1/s): 99% there in 0.4 s.
const ZOOM_RATE: f64 = 16.0;

/// How stiff the spring that catches up with the pointer is (1/s): softer,
/// so a flick across the screen pans rather than jumps.
const FOLLOW_RATE: f64 = 7.0;

/// How much of the zoomed picture, across and down, the pointer can move
/// in without the picture following.
pub const STILL: f64 = 0.5;

/// A view not drawn for this long starts again where it should be by now,
/// rather than moving there: nobody saw where it was.
const UNSEEN: Duration = Duration::from_millis(500);

/// How long after switching off a zoom can still be moving.
const SETTLES: Duration = Duration::from_secs(2);

/// Close enough to stop: a fraction of the way in, and of the picture's
/// size (under a fortieth of a pixel at 5K), so a settled zoom draws the
/// same records and costs no more frames.
const ZOOM_REST: f64 = 2e-5;
const FOLLOW_REST: f64 = 5e-6;

/// How long a click's ring shows.
pub(crate) const RING: Duration = Duration::from_millis(450);

/// How often the pointer is read while somebody wants it, and for how long
/// after anybody last did.
const READ_EVERY: Duration = Duration::from_millis(8);
const READ_ON: Duration = Duration::from_secs(1);

/// Presses closer together than this are one press, reported twice.
const ONE_PRESS: Duration = Duration::from_millis(20);

/// The readings kept. They are only made when the pointer moved.
const KEPT: usize = 1024;

/// Maximum zoom switch entries retained per source.
const MAX_SWITCHES: usize = 4096;

/// Where the pointer was from a moment on, as fractions of the screen's
/// width and height; `None` while it was on another display.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerSample {
    pub at: Time,
    pub position: Option<[f64; 2]>,
}

/// What a platform says about the pointer when asked.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerReading {
    pub sample: PointerSample,
    /// When the mouse was last pressed; asked for only while clicks show.
    pub clicked: Option<Time>,
}

/// Reads the pointer over the screen one capture shows, with clicks if
/// asked. It must never ask for a permission. It may be slow at times (the
/// desktop answers): only [`Pointer`]'s own thread and whoever switches a
/// zoom call it, never a thread that draws or records.
pub type PointerReader = Box<dyn Fn(bool) -> PointerReading + Send + Sync>;

/// A press of the mouse, and where.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Click {
    pub at: Time,
    pub position: [f64; 2],
}

/// What the reading thread keeps time by: the platform's media clock, since
/// a background process's ordinary sleeps are stretched to 70 ms, which
/// would make the picture follow in lumps.
pub(crate) trait PointerClock: Send + Sync {
    /// The calling thread reads the pointer from now on.
    fn begin(&self);
    fn wait(&self, time: Duration);
}

impl<P: crate::Platform> PointerClock for P {
    fn begin(&self) {
        self.real_time_thread();
    }

    fn wait(&self, time: Duration) {
        self.sleep_until(self.now() + time);
    }
}

/// The pointer over one capture: read on a thread of its own while anybody
/// wants it, and kept for everybody who does.
pub struct Pointer {
    read: PointerReader,
    clock: Box<dyn PointerClock>,
    /// The size of the capture's pictures.
    pub(crate) size: (u32, u32),
    cover: OnceLock<Arc<Cover>>,
    wanted: Mutex<Wanted>,
    track: Mutex<Track>,
}

#[derive(Default)]
struct Wanted {
    until: Option<Instant>,
    clicks: bool,
    /// A thread is reading.
    running: bool,
    /// The capture ended: there is no screen for it to be on.
    closed: bool,
}

#[derive(Default)]
struct Track {
    samples: VecDeque<PointerSample>,
    clicks: VecDeque<Click>,
    /// When it was last read, moved or not.
    read: Option<Time>,
    /// The last press noticed, on this screen or another.
    pressed: Option<Time>,
}

impl Pointer {
    pub(crate) fn new(
        size: (u32, u32),
        read: PointerReader,
        clock: impl PointerClock + 'static,
    ) -> Self {
        Self {
            read,
            clock: Box::new(clock),
            size,
            cover: OnceLock::new(),
            wanted: Mutex::default(),
            track: Mutex::default(),
        }
    }

    /// Associate the session's [`Cover`] so live click rings never reveal
    /// presses made while the program was covered.
    pub(crate) fn set_cover(&self, cover: Arc<Cover>) {
        let _ = self.cover.set(cover);
    }

    /// Keep reading it for a while, with `clicks` too.
    pub(crate) fn want(self: &Arc<Self>, clicks: bool) {
        let mut wanted = lock(&self.wanted);
        wanted.until = Some(Instant::now() + READ_ON);
        wanted.clicks = clicks;
        if wanted.running || wanted.closed {
            return;
        }
        let pointer = self.clone();
        wanted.running = std::thread::Builder::new()
            .name("pointer".into())
            .spawn(move || pointer.follow())
            .is_ok();
    }

    /// Its capture ended (the display was unplugged, say). What is left of
    /// the picture holds still until the source opens again.
    pub(crate) fn close(&self) {
        lock(&self.wanted).closed = true;
    }

    fn follow(&self) {
        // Clear `running` on unwind so a panicking reader cannot permanently
        // disable tracking; disarmed under the lock on normal exit so it
        // cannot clear a newly spawned successor thread's flag.
        struct Running<'a>(Option<&'a Mutex<Wanted>>);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                if let Some(wanted) = self.0 {
                    lock(wanted).running = false;
                }
            }
        }
        let mut running = Running(Some(&self.wanted));
        self.clock.begin();
        loop {
            let clicks = {
                let mut wanted = lock(&self.wanted);
                let done = wanted.until.is_none_or(|until| Instant::now() >= until);
                if done || wanted.closed {
                    wanted.running = false;
                    running.0 = None;
                    return;
                }
                wanted.clicks
            };
            self.sample(clicks);
            self.clock.wait(READ_EVERY);
        }
    }

    fn sample(&self, clicks: bool) {
        let reading = (self.read)(clicks);
        lock(&self.track).add(reading);
    }

    fn newest(&self) -> Option<Time> {
        lock(&self.track).read
    }

    /// Up to when every move and press is known: a press is only noticed at
    /// the reading after it.
    pub(crate) fn known_until(&self) -> Time {
        if lock(&self.wanted).closed {
            return Time::MAX;
        }
        let read = lock(&self.track).read;
        read.unwrap_or(Time::from_nanos(i64::MIN))
    }

    /// The readings after `from`, and before them the last one on this
    /// screen and the last one at all: where the pointer was at `from`.
    pub(crate) fn since(&self, from: Time) -> Vec<PointerSample> {
        let track = lock(&self.track);
        let new = track.samples.partition_point(|sample| sample.at <= from);
        let mut out = Vec::with_capacity(track.samples.len() - new + 2);
        if let Some(now) = new.checked_sub(1).map(|i| track.samples[i]) {
            if now.position.is_none() {
                let on_screen = |sample: &&PointerSample| sample.position.is_some();
                out.extend(track.samples.range(..new).rev().find(on_screen));
            }
            out.push(now);
        }
        out.extend(track.samples.range(new..));
        out
    }

    fn click(&self, at: Time) -> Option<Click> {
        let last = {
            let track = lock(&self.track);
            *track.clicks.iter().rev().find(|click| click.at <= at)?
        };
        if at.saturating_since(last.at) >= RING {
            return None;
        }
        if let Some(cover) = self.cover.get() {
            let gate = cover.until();
            if last.at < gate {
                let next = Time::from_nanos(last.at.as_nanos().saturating_add(1));
                if gate == Time::MAX || !cover.spans(last.at, next).is_empty() {
                    return None;
                }
            }
        }
        Some(last)
    }

    pub(crate) fn clicks_since(&self, from: Time) -> Vec<Click> {
        let track = lock(&self.track);
        let new = track.clicks.partition_point(|click| click.at <= from);
        track.clicks.range(new..).copied().collect()
    }
}

impl Track {
    fn add(&mut self, reading: PointerReading) {
        let (track, sample) = (self, reading.sample);
        if track
            .samples
            .back()
            .is_none_or(|last| last.position != sample.position && last.at < sample.at)
        {
            if track.samples.len() == KEPT {
                track.samples.pop_front();
            }
            track.samples.push_back(sample);
        }
        let before = track.read;
        track.read = before.max(Some(sample.at));
        let Some(at) = reading.clicked.filter(|at| {
            let last = track.pressed;
            last.is_none_or(|last| at.saturating_since(last) >= ONE_PRESS)
        }) else {
            return;
        };
        track.pressed = Some(at);
        // A press is placed where the pointer is when it is noticed, a
        // frame later at most: pointers stop to click. Where one from
        // before anybody looked was made isn't known.
        if let Some(position) = sample.position
            && before.is_some_and(|before| {
                at + ONE_PRESS > before && sample.at.saturating_since(before) < RING
            })
            && sample.at.saturating_since(at) < RING
        {
            if track.clicks.len() == 64 {
                track.clicks.pop_front();
            }
            track.clicks.push_back(Click { at, position });
        }
    }
}

/// The zoom switched on or off.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Switch {
    pub at: Time,
    pub on: bool,
}

/// What an item shows of its source's picture, in fractions of the
/// picture's width and height: left, top, right, bottom.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    /// What it may show: all its crop leaves.
    pub bounds: [f64; 4],
    /// What it shows unzoomed: less than that if it fills its rect.
    pub rest: [f64; 4],
}

impl View {
    fn same(&self, other: &Self) -> bool {
        let near = |(a, b): (&f64, &f64)| (a - b).abs() < 1e-6;
        self.bounds.iter().zip(&other.bounds).all(near)
            && self.rest.iter().zip(&other.rest).all(near)
    }

    fn middle(&self) -> [f64; 2] {
        let [left, top, right, bottom] = self.rest;
        [(left + right) / 2.0, (top + bottom) / 2.0]
    }

    /// `at` kept where a picture enlarged `amount` times around it stays
    /// inside the bounds.
    fn hold(&self, at: [f64; 2], amount: f64) -> [f64; 2] {
        std::array::from_fn(|i| {
            let half = (self.rest[i + 2] - self.rest[i]) / (2.0 * amount);
            let (low, high) = (self.bounds[i] + half, self.bounds[i + 2] - half);
            at[i].max(low).min(high.max(low))
        })
    }
}

/// How an item's picture is enlarged, for its draw record: `amount` times,
/// about the point `pull` of the way from the middle of what it shows to
/// `focus`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Zoom {
    pub focus: [f32; 2],
    pub amount: f32,
    pub pull: f32,
    /// A click's ring: where on the picture, how large (0 to 1) and how
    /// strong it is.
    pub ring: Option<[f32; 4]>,
}

impl Zoom {
    /// The part of the picture shown by an item that shows `rest` of
    /// `bounds` unzoomed.
    pub(crate) fn region(&self, bounds: [f32; 4], rest: [f32; 4]) -> [f32; 4] {
        let amount = self.amount.max(1.0);
        let axis = |i: usize| {
            let half = (rest[i + 2] - rest[i]) / (2.0 * amount);
            let middle = (rest[i] + rest[i + 2]) / 2.0;
            let at = middle + (self.focus[i] - middle) * self.pull;
            let (low, high) = (bounds[i] + half, bounds[i + 2] - half);
            let at = at.max(low).min(high.max(low));
            (at - half, at + half)
        };
        let ((left, right), (top, bottom)) = (axis(0), axis(1));
        [left, top, right, bottom]
    }
}

/// A value on a critically damped spring: it eases to where it is sent,
/// from the speed it has, and doesn't swing past.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Spring {
    x: f64,
    v: f64,
}

impl Spring {
    fn at(x: f64) -> Self {
        Self { x, v: 0.0 }
    }

    /// `seconds` on towards `to`. Exact, so it doesn't matter how the time
    /// is cut into frames.
    fn step(&mut self, to: f64, rate: f64, seconds: f64) {
        let away = self.x - to;
        let carry = self.v + rate * away;
        let decay = (-rate * seconds).exp();
        self.x = to + (away + carry * seconds) * decay;
        self.v = (self.v - rate * carry * seconds) * decay;
    }

    fn rests(&mut self, to: f64, rate: f64, near: f64) {
        if (self.x - to).abs() < near && self.v.abs() < near * rate {
            *self = Self::at(to);
        }
    }
}

/// One item's zoom under way.
#[derive(Debug, Clone, PartialEq)]
pub struct Motion {
    view: View,
    at: Time,
    on: bool,
    /// 0 unzoomed, 1 zoomed.
    depth: Spring,
    /// The logarithm of how much it enlarges when zoomed.
    amount: Spring,
    /// The middle of the picture when zoomed, and where that is going.
    focus: [Spring; 2],
    goal: [f64; 2],
    /// Where the pointer last was on this screen, and when that was read.
    pointer: Option<[f64; 2]>,
    read: Time,
}

impl Motion {
    /// A view first drawn at `at`, as it would be had it always been drawn.
    /// `switches` and `samples` are in order; those before `at` tell where
    /// it starts.
    pub fn new(
        at: Time,
        view: View,
        settings: &MouseZoom,
        switches: &[Switch],
        samples: &[PointerSample],
    ) -> Self {
        // A switch just made is still to be seen; an old one is over.
        let from = Time::from_nanos(at.as_nanos().saturating_sub(UNSEEN.as_nanos() as i64));
        let on = switches
            .iter()
            .rev()
            .find(|switch| switch.at <= from)
            .is_some_and(|switch| switch.on);
        let pointer = samples
            .iter()
            .filter(|sample| sample.at <= from)
            .filter_map(|sample| sample.position)
            .next_back();
        let mut motion = Self {
            view,
            at: from,
            on,
            depth: Spring::at(if on { 1.0 } else { 0.0 }),
            amount: Spring::at(settings.amount.max(1.0).ln()),
            focus: [Spring::default(); 2],
            goal: [0.0; 2],
            pointer,
            read: from,
        };
        motion.aim(settings);
        motion.focus = motion.goal.map(Spring::at);
        motion.advance(at, view, settings, switches, samples);
        // It was already zoomed and nobody saw it follow: no catching up.
        if on && motion.on {
            motion.focus = motion.goal.map(Spring::at);
        }
        motion
    }

    /// Whether it was drawn lately enough to carry on from.
    pub(crate) fn follows_on(&self, at: Time, view: &View) -> bool {
        at.saturating_since(self.at) < UNSEEN && self.view.same(view)
    }

    /// Head for the pointer in the middle of the picture.
    fn aim(&mut self, settings: &MouseZoom) {
        let at = self.pointer.unwrap_or_else(|| self.view.middle());
        self.goal = self.view.hold(at, settings.amount.max(1.0));
    }

    /// Move only as far as brings the pointer back to the edge of the still
    /// middle of the picture.
    fn follow(&mut self, settings: &MouseZoom) {
        let (Some(pointer), amount) = (self.pointer, settings.amount.max(1.0)) else {
            return;
        };
        let rest = self.view.rest;
        let goal = std::array::from_fn(|i| {
            let still = STILL * (rest[i + 2] - rest[i]) / (2.0 * amount);
            self.goal[i].clamp(pointer[i] - still, pointer[i] + still)
        });
        self.goal = self.view.hold(goal, amount);
    }

    fn step(&mut self, to: Time, settings: &MouseZoom) {
        let seconds = to.saturating_since(self.at).as_secs_f64();
        self.at = self.at.max(to);
        if seconds <= 0.0 {
            return;
        }
        let depth = if self.on { 1.0 } else { 0.0 };
        self.depth.step(depth, ZOOM_RATE, seconds);
        let amount = settings.amount.max(1.0).ln();
        self.amount.step(amount, ZOOM_RATE, seconds);
        for (focus, goal) in self.focus.iter_mut().zip(self.goal) {
            focus.step(goal, FOLLOW_RATE, seconds);
        }
    }

    /// On to `to`: what happened since it was last drawn, in order, each at
    /// its own time. Going back in time changes nothing.
    pub fn advance(
        &mut self,
        to: Time,
        view: View,
        settings: &MouseZoom,
        switches: &[Switch],
        samples: &[PointerSample],
    ) {
        if to <= self.at {
            return;
        }
        if !self.view.same(&view) {
            // Its item was cropped, resized or refitted.
            self.view = view;
            if self.on && settings.follow {
                self.follow(settings);
            }
        }
        // A reading or switch can arrive late (for example while `switch()`
        // sampled the pointer): reconcile with the latest switch at or before
        // `from` so a late toggle is never dropped.
        let (from, read) = (self.at, self.read);
        let late = switches
            .iter()
            .rev()
            .find(|switch| switch.at <= from)
            .copied()
            .filter(|switch| switch.on != self.on)
            .map(|switch| Switch {
                at: from,
                on: switch.on,
            });
        let mut switches = late
            .iter()
            .chain(
                switches
                    .iter()
                    .filter(|switch| switch.at > from && switch.at <= to),
            )
            .peekable();
        let mut samples = samples
            .iter()
            .filter(|sample| sample.at > read && sample.at <= to)
            .peekable();
        loop {
            // At the same moment the pointer comes first: a switch zooms to
            // where it is.
            let moved = match (samples.peek(), switches.peek()) {
                (Some(sample), Some(switch)) => sample.at <= switch.at,
                (sample, None) if sample.is_none() => break,
                (sample, _) => sample.is_some(),
            };
            if moved {
                let sample = samples.next().expect("peeked");
                self.step(sample.at, settings);
                self.read = sample.at;
                if sample.position.is_some() {
                    self.pointer = sample.position;
                    if self.on && settings.follow {
                        self.follow(settings);
                    }
                }
            } else {
                let switch = switches.next().expect("peeked");
                self.step(switch.at, settings);
                if switch.on && !self.on {
                    self.aim(settings);
                    if self.depth == Spring::at(0.0) {
                        self.focus = self.goal.map(Spring::at);
                    }
                }
                self.on = switch.on;
            }
        }
        self.step(to, settings);
        // A new amount can leave less room at the edges.
        self.goal = self.view.hold(self.goal, settings.amount.max(1.0));
        let depth = if self.on { 1.0 } else { 0.0 };
        self.depth.rests(depth, ZOOM_RATE, ZOOM_REST);
        self.amount
            .rests(settings.amount.max(1.0).ln(), ZOOM_RATE, ZOOM_REST);
        for (focus, goal) in self.focus.iter_mut().zip(self.goal) {
            focus.rests(goal, FOLLOW_RATE, FOLLOW_REST);
        }
    }

    /// How the picture is enlarged now; `None` once it is as it was.
    pub fn zoom(&self) -> Option<Zoom> {
        if self.depth == Spring::at(0.0) {
            return None;
        }
        let full = self.amount.x.exp();
        let amount = (self.amount.x * self.depth.x).exp();
        // About one fixed point of the screen all the way, so zooming in
        // doesn't also slide.
        let pull = match full > 1.0 + 1e-9 {
            true => (1.0 - 1.0 / amount) / (1.0 - 1.0 / full),
            false => self.depth.x,
        };
        let focus = self.view.hold(self.focus.map(|axis| axis.x), full);
        Some(Zoom {
            focus: focus.map(|v| v as f32),
            amount: amount as f32,
            pull: pull as f32,
            ring: None,
        })
    }
}

/// One source's zoom: whether it is on, how it is set, and the pointer over
/// what it captures. It outlives the capture, so a display unplugged and
/// plugged in again is still zoomed.
pub struct SourceZoom {
    /// Nothing moves from here on: MAX while it is on.
    until: AtomicI64,
    /// Held by a press throughout, so two never both see it off.
    switching: Mutex<()>,
    state: Mutex<ZoomState>,
}

#[derive(Default)]
struct ZoomState {
    settings: Option<MouseZoom>,
    switches: Vec<Switch>,
    /// How it was set for each of `switches`, for the take.
    set: Vec<MouseZoom>,
    pointer: Option<Arc<Pointer>>,
    /// The newest motion of each view, so another canvas or monitor that
    /// starts showing it joins in where it is.
    views: Vec<Motion>,
}

/// One source's zoom for one frame.
pub(crate) struct Zooming {
    /// The source (its index in the compiled scenes).
    pub source: u32,
    zoom: Arc<SourceZoom>,
    settings: MouseZoom,
    switches: Vec<Switch>,
    samples: Vec<PointerSample>,
    click: Option<Click>,
}

impl Default for SourceZoom {
    fn default() -> Self {
        Self {
            until: AtomicI64::new(i64::MIN),
            switching: Mutex::default(),
            state: Mutex::default(),
        }
    }
}

impl SourceZoom {
    /// It may be drawn zoomed at `at`: one atomic load otherwise.
    pub(crate) fn live(&self, at: Time) -> bool {
        at.as_nanos() < self.until.load(Ordering::Acquire)
    }

    pub fn is_on(&self) -> bool {
        lock(&self.state).is_on()
    }

    /// The source's capture opened, or opened again.
    pub(crate) fn attach(&self, pointer: Arc<Pointer>) {
        lock(&self.state).pointer = Some(pointer);
    }

    /// What `at` needs of it. Reads the pointer if it is on. `map` says,
    /// for a capture's picture size, how to take a point of the screen to
    /// one of the source's filtered picture: scale, then offset.
    pub(crate) fn frame(
        self: &Arc<Self>,
        source: u32,
        at: Time,
        map: impl FnOnce((u32, u32)) -> [[f64; 2]; 2],
    ) -> Zooming {
        // Enough of the past for a view that hasn't been drawn before.
        let from = Time::from_nanos(at.as_nanos().saturating_sub(UNSEEN.as_nanos() as i64));
        let (settings, is_on, pointer, switches) = {
            let state = lock(&self.state);
            let recent = state.switches.partition_point(|switch| switch.at <= from);
            (
                state.settings.unwrap_or_default(),
                state.is_on(),
                state.pointer.clone(),
                state.switches[recent.saturating_sub(1)..].to_vec(),
            )
        };
        let (mut samples, mut click) = (Vec::new(), None);
        let mut scale = [[1.0; 2], [0.0; 2]];
        if let Some(pointer) = &pointer {
            scale = map(pointer.size);
            if is_on && (settings.follow || settings.clicks) {
                pointer.want(settings.clicks);
            }
            samples = pointer.since(from);
            if settings.clicks {
                click = pointer.click(at);
            }
        }
        let place = |p: [f64; 2]| std::array::from_fn(|i| p[i] * scale[0][i] + scale[1][i]);
        for sample in &mut samples {
            sample.position = sample.position.map(place);
        }
        Zooming {
            source,
            zoom: self.clone(),
            settings,
            switches,
            samples,
            click: click.map(|click| Click {
                position: place(click.position),
                ..click
            }),
        }
    }

    /// See [`Zooms::switch`].
    fn switch(&self, mut at: Time, on: Option<bool>) -> (bool, bool) {
        let _switching = lock(&self.switching);
        let (on, clicks, pointer) = {
            let state = lock(&self.state);
            let on = on.unwrap_or(!state.is_on());
            if state.is_on() == on {
                return (on, false);
            }
            let settings = state.settings.unwrap_or_default();
            (on, settings.clicks, state.pointer.clone())
        };
        // Where the pointer is as the key goes down, not at the next frame.
        // Reading it can take a while: never while a drawing thread waits.
        if on && let Some(pointer) = pointer {
            pointer.sample(clicks);
            pointer.want(clicks);
            at = at.max(pointer.newest().unwrap_or(at));
        }
        let mut state = lock(&self.state);
        if let Some(last) = state.switches.last() {
            at = at.max(last.at);
        }
        let settings = state.settings.unwrap_or_default();
        if state.switches.len() >= MAX_SWITCHES {
            let drop_count = state.switches.len() + 1 - MAX_SWITCHES;
            state.switches.drain(..drop_count);
            state.set.drain(..drop_count);
        }
        state.switches.push(Switch { at, on });
        state.set.push(settings);
        let until = match on {
            true => i64::MAX,
            false => at.as_nanos().saturating_add(SETTLES.as_nanos() as i64),
        };
        self.until.store(until, Ordering::Release);
        (on, true)
    }
}

impl ZoomState {
    fn is_on(&self) -> bool {
        self.switches.last().is_some_and(|switch| switch.on)
    }

    /// When it was first zoomed from `from` on: `from` if it already was.
    fn zoomed_since(&self, from: Time) -> Option<Time> {
        let next = self.switches.partition_point(|switch| switch.at <= from);
        if next > 0 && self.switches[next - 1].on {
            return Some(from);
        }
        let on = self.switches[next..].iter().find(|switch| switch.on)?;
        Some(on.at)
    }
}

impl Zooming {
    /// Step `motion` (none yet: this view wasn't drawn before) to `at` for
    /// an item showing `view`; how its picture is enlarged there.
    pub(crate) fn step(&self, motion: &mut Option<Motion>, at: Time, view: View) -> Option<Zoom> {
        let (settings, switches, samples) = (&self.settings, &self.switches, &self.samples);
        let known = motion
            .take_if(|motion| at.saturating_since(motion.at) >= UNSEEN)
            .is_none()
            && motion.is_some();
        if !known {
            let state = lock(&self.zoom.state);
            *motion = state
                .views
                .iter()
                .find(|motion| motion.follows_on(at, &view))
                .cloned();
        }
        let motion = match motion {
            Some(motion) => {
                motion.advance(at, view, settings, switches, samples);
                motion
            }
            None => motion.insert(Motion::new(at, view, settings, switches, samples)),
        };
        {
            let mut state = lock(&self.zoom.state);
            match state.views.iter_mut().find(|kept| kept.view.same(&view)) {
                Some(kept) if kept.at < motion.at => *kept = motion.clone(),
                Some(_) => {}
                None => {
                    state
                        .views
                        .retain(|kept| at.saturating_since(kept.at) < UNSEEN);
                    state.views.push(motion.clone());
                }
            }
        }
        let mut zoom = motion.zoom()?;
        zoom.ring = self.click.map(|click| {
            let through = at.saturating_since(click.at).as_secs_f32() / RING.as_secs_f32();
            let through = through.clamp(0.0, 1.0);
            // Out to its size at once, still, then gone.
            let size = 1.0 - 0.45 * (1.0 - (through / 0.4).min(1.0)).powi(3);
            let strength = ((1.0 - through) / 0.35).min(1.0);
            let [x, y] = click.position.map(|v| v as f32);
            [x, y, size, strength]
        });
        Some(zoom)
    }
}

/// Every source's zoom. The daemon's, handed to each engine it starts (as
/// [`crate::cover::Cover`] is): it isn't part of the setup, so switching it
/// never edits, saves or undoes anything.
#[derive(Default)]
pub struct Zooms(Mutex<BTreeMap<String, Arc<SourceZoom>>>);

impl Zooms {
    /// `setup` is live from now on: its sources' settings apply to zooms
    /// under way, and the zooms of sources that left are forgotten.
    pub fn follow(&self, setup: &Setup) {
        let mut zooms = lock(&self.0);
        zooms.retain(|id, _| setup.source(id).is_some_and(|s| zoomable(&s.kind)));
        for source in setup.sources.iter().filter(|s| zoomable(&s.kind)) {
            let zoom = zooms.entry(source.id.clone()).or_default();
            let mut state = lock(&zoom.state);
            state.settings = source.mouse_zoom;
            if state.is_on()
                && let Some(set) = state.set.last_mut()
            {
                *set = source.mouse_zoom.unwrap_or_default();
            }
        }
    }

    pub(crate) fn source(&self, id: &str) -> Arc<SourceZoom> {
        lock(&self.0).entry(id.to_owned()).or_default().clone()
    }

    /// Switch source `id`'s zoom at `at` (`None`: the other way). Returns
    /// whether it is on now, and whether that is new.
    pub fn switch(&self, id: &str, at: Time, on: Option<bool>) -> (bool, bool) {
        // It asks the desktop where the pointer is: a recording, which looks
        // here every 10 ms, mustn't wait for that.
        self.source(id).switch(at, on)
    }

    /// The sources zoomed now.
    pub fn on(&self) -> Vec<String> {
        let zooms = lock(&self.0);
        let on = zooms.iter().filter(|(_, zoom)| zoom.is_on());
        on.map(|(id, _)| id.clone()).collect()
    }

    /// The pointers the take that began at `epoch` keeps the path of, with
    /// their clicks or not, and since when: from its start those of sources
    /// set up to zoom, and of others from their first zoom in it.
    pub(crate) fn tracked(&self, epoch: Time) -> Vec<(String, Arc<Pointer>, bool, Time)> {
        let zooms = lock(&self.0);
        zooms
            .iter()
            .filter_map(|(id, zoom)| {
                let state = lock(&zoom.state);
                let from = match state.settings {
                    Some(_) => epoch,
                    None => state.zoomed_since(epoch)?,
                };
                let clicks = state.settings.is_some_and(|settings| settings.clicks);
                Some((id.clone(), state.pointer.clone()?, clicks, from))
            })
            .collect()
    }

    /// When each source was zoomed from `from` until `until`, placed on a
    /// take's timeline by `seconds`.
    pub(crate) fn spans(
        &self,
        from: Time,
        until: Time,
        seconds: impl Fn(Time) -> f64,
    ) -> Vec<ZoomSpan> {
        let zooms = lock(&self.0);
        let mut spans = Vec::new();
        for (id, zoom) in zooms.iter() {
            let state = lock(&zoom.state);
            for (i, (switch, settings)) in state.switches.iter().zip(&state.set).enumerate() {
                let end = state.switches.get(i + 1).map(|next| next.at);
                if !switch.on || switch.at >= until || end.is_some_and(|end| end <= from) {
                    continue;
                }
                spans.push(ZoomSpan {
                    source: id.clone(),
                    start_seconds: seconds(switch.at.max(from)),
                    end_seconds: end.filter(|end| *end < until).map(&seconds),
                    amount: settings.amount,
                    follow: settings.follow,
                });
            }
        }
        spans.sort_by(|a, b| a.start_seconds.total_cmp(&b.start_seconds));
        spans
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHOLE: View = View {
        bounds: [0.0, 0.0, 1.0, 1.0],
        rest: [0.0, 0.0, 1.0, 1.0],
    };
    /// The left tenth is cropped away and the rest fills a tall canvas.
    const TALL: View = View {
        bounds: [0.1, 0.0, 1.0, 1.0],
        rest: [0.39, 0.0, 0.71, 1.0],
    };

    fn at(seconds: f64) -> Time {
        Time::from_nanos(10_000_000_000 + (seconds * 1e9).round() as i64)
    }

    fn on(seconds: f64) -> Switch {
        Switch {
            at: at(seconds),
            on: true,
        }
    }

    fn off(seconds: f64) -> Switch {
        Switch {
            at: at(seconds),
            on: false,
        }
    }

    fn pointer(seconds: f64, x: f64, y: f64) -> PointerSample {
        PointerSample {
            at: at(seconds),
            position: Some([x, y]),
        }
    }

    /// What is shown of the picture at each 60th of a second until `until`,
    /// first drawn at 0.
    fn regions(
        view: View,
        settings: &MouseZoom,
        switches: &[Switch],
        samples: &[PointerSample],
        until: f64,
    ) -> Vec<[f64; 4]> {
        let mut motion = Motion::new(at(0.0), view, settings, switches, samples);
        (0..=(until * 60.0).round() as u64)
            .map(|frame| {
                let now = at(0.0).add_ticks(frame, 60);
                motion.advance(now, view, settings, switches, samples);
                region(&motion, view)
            })
            .collect()
    }

    fn region(motion: &Motion, view: View) -> [f64; 4] {
        motion.zoom().map_or(view.rest, |zoom| {
            let [bounds, rest] = [view.bounds, view.rest].map(|v| v.map(|v| v as f32));
            zoom.region(bounds, rest).map(f64::from)
        })
    }

    fn width(region: [f64; 4]) -> f64 {
        region[2] - region[0]
    }

    fn middle(region: [f64; 4]) -> [f64; 2] {
        [(region[0] + region[2]) / 2.0, (region[1] + region[3]) / 2.0]
    }

    /// The furthest any edge moves from one frame to the next.
    fn largest_step(regions: &[[f64; 4]]) -> f64 {
        let pairs = regions.windows(2);
        let step = |i: usize, w: &[[f64; 4]]| (w[1][i] - w[0][i]).abs();
        pairs
            .flat_map(|w| (0..4).map(|i| step(i, w)).collect::<Vec<_>>())
            .fold(0.0, f64::max)
    }

    #[test]
    fn it_eases_in_and_out_without_swinging_past() {
        let samples = [pointer(-1.0, 0.7, 0.4)];
        let switches = [on(0.0), off(2.0)];
        let shown = regions(WHOLE, &MouseZoom::default(), &switches, &samples, 4.0);
        assert_eq!(shown[0], WHOLE.rest);
        // In: narrower every frame, never narrower than half.
        for pair in shown[..=60].windows(2) {
            assert!(width(pair[1]) <= width(pair[0]) + 1e-6, "{pair:?}");
        }
        assert!(shown.iter().all(|r| width(*r) >= 0.5 - 1e-6));
        assert!(
            (width(shown[24]) - 0.5).abs() < 0.01,
            "0.4 s in: {:?}",
            shown[24]
        );
        // There, it is still: the same numbers, so nothing is drawn again.
        assert_eq!(shown[70], shown[119]);
        let [x, y] = middle(shown[70]);
        assert!((x - 0.7).abs() < 1e-6 && (y - 0.4).abs() < 1e-6);
        // Out, to exactly the picture there was.
        assert!((width(shown[144]) - 1.0).abs() < 0.02);
        assert_eq!(shown[200], WHOLE.rest);
        assert!(largest_step(&shown) < 0.055, "{}", largest_step(&shown));
    }

    #[test]
    fn it_moves_the_same_however_its_time_is_cut_into_frames() {
        let settings = MouseZoom::default();
        let switches = [on(0.02), off(0.31), on(0.4)];
        let samples: Vec<_> = (0..80)
            .map(|i| f64::from(i) / 80.0)
            .map(|t| pointer(t, 0.2 + 0.7 * t, 0.9 - 0.8 * t))
            .collect();
        let end = |rate: u32| {
            let mut motion = Motion::new(at(0.0), WHOLE, &settings, &switches, &samples);
            for frame in 1..=u64::from(rate) {
                let now = at(0.0).add_ticks(frame, rate);
                motion.advance(now, WHOLE, &settings, &switches, &samples);
            }
            region(&motion, WHOLE)
        };
        let sixty = end(60);
        for rate in [1, 7, 24, 144] {
            let other = end(rate);
            for i in 0..4 {
                assert!(
                    (sixty[i] - other[i]).abs() < 1e-5,
                    "{rate}: {sixty:?} {other:?}"
                );
            }
        }
    }

    #[test]
    fn the_picture_stands_still_until_the_pointer_leaves_its_middle() {
        let settings = MouseZoom::default();
        let mut samples = vec![pointer(-1.0, 0.5, 0.5)];
        // Around inside the still middle, a quarter of the screen across.
        for i in 0..60 {
            let turn = f64::from(i) * 0.4;
            let (x, y) = (0.5 + 0.12 * turn.cos(), 0.5 + 0.12 * turn.sin());
            samples.push(pointer(1.0 + f64::from(i) / 60.0, x, y));
        }
        // Then out to the right, and still.
        samples.push(pointer(2.5, 0.8, 0.5));
        let shown = regions(WHOLE, &settings, &[on(0.0)], &samples, 5.0);
        assert!(shown[60..150].iter().all(|r| *r == shown[60]));
        // Only as far as brings it back to the edge of the middle.
        let [x, y] = middle(shown[300]);
        assert!(
            (x - 0.675).abs() < 1e-6 && (y - 0.5).abs() < 1e-6,
            "{x} {y}"
        );
        assert_eq!(shown[290], shown[300]);
        for pair in shown[150..].windows(2) {
            assert!(pair[1][0] >= pair[0][0] - 1e-6, "it swung past: {pair:?}");
        }
    }

    #[test]
    fn a_trembling_pointer_does_not_shake_the_picture() {
        // Resting right on the edge of the still middle, a pixel either way
        // at 5K, which is the worst place for it.
        let pixel = 1.0 / 5120.0;
        let mut samples = vec![pointer(-1.0, 0.5, 0.5), pointer(1.0, 0.625, 0.5)];
        for i in 0..240 {
            let shake = if i % 2 == 0 { pixel } else { -pixel };
            samples.push(pointer(1.5 + f64::from(i) / 120.0, 0.625 + shake, 0.5));
        }
        let shown = regions(WHOLE, &MouseZoom::default(), &[on(0.0)], &samples, 4.0);
        // It gives way once, by that pixel, and never comes back.
        assert!((middle(shown[240])[0] - 0.5 - pixel).abs() < 1e-6);
        assert!(shown[200..].iter().all(|r| *r == shown[200]));
    }

    #[test]
    fn nothing_past_the_edges_or_the_crop_ever_shows() {
        let mut seed = 7u64;
        let mut random = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) as f64 / (1u64 << 31) as f64
        };
        for view in [WHOLE, TALL] {
            for amount in [1.1, 2.0, 7.5] {
                let settings = MouseZoom {
                    amount,
                    ..MouseZoom::default()
                };
                let mut samples = Vec::new();
                let mut switches = Vec::new();
                for i in 0..120 {
                    let t = f64::from(i) / 12.0;
                    // Corners as often as anywhere else.
                    let mut place = || (random() * 1.6 - 0.3).clamp(0.0, 1.0);
                    samples.push(pointer(t, place(), place()));
                    if i % 17 == 0 {
                        switches.push(if i % 2 == 0 { on(t) } else { off(t) });
                    }
                }
                let shown = regions(view, &settings, &switches, &samples, 10.0);
                for region in &shown {
                    for i in 0..2 {
                        assert!(region[i] >= view.bounds[i] - 1e-6, "{view:?} {region:?}");
                        assert!(region[i + 2] <= view.bounds[i + 2] + 1e-6, "{region:?}");
                    }
                    // Never stretched, never looking further out than it did.
                    let across = width(*region) / width(view.rest);
                    let down = (region[3] - region[1]) / (view.rest[3] - view.rest[1]);
                    assert!((across - down).abs() < 1e-5, "{region:?}");
                    assert!(across <= 1.0 + 1e-6 && across >= 1.0 / amount - 1e-5);
                }
            }
        }
    }

    #[test]
    fn a_tall_canvas_follows_the_pointer_over_the_whole_screen() {
        let samples = [pointer(-1.0, 0.9, 0.2)];
        let shown = regions(TALL, &MouseZoom::default(), &[on(0.0)], &samples, 2.0);
        let [left, top, right, bottom] = shown[120];
        assert!(left < 0.9 && 0.9 < right && top < 0.2 && 0.2 < bottom);
        assert!((right - 0.98).abs() < 1e-6, "{right}");
    }

    #[test]
    fn a_change_of_mind_carries_on_from_where_the_picture_is() {
        let samples = [pointer(-1.0, 0.3, 0.6)];
        let settings = MouseZoom::default();
        let switches = [on(0.0), off(0.1), on(0.2), off(0.3), on(0.35)];
        let shown = regions(WHOLE, &settings, &switches, &samples, 2.0);
        assert!(largest_step(&shown) < 0.055, "{}", largest_step(&shown));
        // It never goes back to the start or the end first, and its speed
        // changes gradually too.
        let widths: Vec<f64> = shown.iter().map(|r| width(*r)).collect();
        assert!(widths[1..].iter().all(|w| *w < 1.0));
        let speeds: Vec<f64> = widths.windows(2).map(|w| w[1] - w[0]).collect();
        let jolt = speeds.windows(2).map(|s| (s[1] - s[0]).abs());
        assert!(jolt.fold(0.0, f64::max) < 0.035);
        assert!((widths[120] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn a_new_amount_eases_too() {
        let samples = [pointer(-1.0, 0.95, 0.5)];
        let mut settings = MouseZoom::default();
        let mut motion = Motion::new(at(0.0), WHOLE, &settings, &[on(0.0)], &samples);
        let mut shown = Vec::new();
        for frame in 1..=240 {
            if frame == 100 {
                settings.amount = 4.0;
            }
            if frame == 170 {
                settings.amount = 1.5;
            }
            let now = at(0.0).add_ticks(frame, 60);
            motion.advance(now, WHOLE, &settings, &[on(0.0)], &samples);
            shown.push(region(&motion, WHOLE));
        }
        assert!(largest_step(&shown[60..]) < 0.05);
        assert!((width(shown[160]) - 0.25).abs() < 1e-5);
        assert!((width(shown[239]) - 1.0 / 1.5).abs() < 1e-5);
        assert!(shown.iter().all(|r| r[2] <= 1.0 + 1e-6));
    }

    #[test]
    fn it_holds_still_while_the_pointer_is_on_another_display() {
        let away = PointerSample {
            at: at(1.0),
            position: None,
        };
        let samples = [pointer(-1.0, 0.6, 0.6), away, pointer(3.0, 0.1, 0.6)];
        let shown = regions(WHOLE, &MouseZoom::default(), &[on(0.0)], &samples, 6.0);
        assert!(shown[60..=180].iter().all(|r| *r == shown[60]));
        assert!(shown[360][0] < 0.1);
        // Zoomed while it is away: where it last was, or the middle.
        let shown = regions(WHOLE, &MouseZoom::default(), &[on(2.0)], &samples[..2], 4.0);
        assert!((middle(shown[240])[0] - 0.6).abs() < 1e-6);
        let nowhere = [PointerSample {
            at: at(-1.0),
            position: None,
        }];
        let shown = regions(WHOLE, &MouseZoom::default(), &[on(0.0)], &nowhere, 2.0);
        assert_eq!(middle(shown[120]), [0.5, 0.5]);
    }

    #[test]
    fn it_can_stay_where_the_pointer_was() {
        let settings = MouseZoom {
            follow: false,
            ..MouseZoom::default()
        };
        let samples = [pointer(-1.0, 0.4, 0.4), pointer(1.5, 1.0, 1.0)];
        let shown = regions(WHOLE, &settings, &[on(0.0)], &samples, 4.0);
        assert_eq!(shown[80], shown[240]);
        assert!((middle(shown[240])[0] - 0.4).abs() < 1e-6);
    }

    #[test]
    fn a_view_nobody_saw_starts_where_it_should_be() {
        let settings = MouseZoom::default();
        let samples = [pointer(-9.0, 0.3, 0.3), pointer(-0.1, 0.75, 0.3)];
        // On for a while: a scene that comes on air is zoomed already, at
        // the pointer, not panning over from where it was.
        let shown = regions(WHOLE, &settings, &[on(-9.0)], &samples, 1.0);
        assert!((width(shown[0]) - 0.5).abs() < 1e-6);
        assert!(shown.iter().all(|r| *r == shown[0]));
        assert!(shown[0][2] > 0.75);
        // Switched just before its first frame: that still eases.
        let shown = regions(WHOLE, &settings, &[on(-0.01)], &samples, 1.0);
        assert!(width(shown[0]) > 0.98);
    }

    #[test]
    fn a_reading_that_comes_late_still_counts() {
        let settings = MouseZoom::default();
        let mut samples = vec![pointer(-1.0, 0.5, 0.5)];
        let mut motion = Motion::new(at(0.0), WHOLE, &settings, &[on(0.0)], &samples);
        motion.advance(at(1.0), WHOLE, &settings, &[on(0.0)], &samples);
        samples.push(pointer(0.9, 0.9, 0.5));
        motion.advance(at(3.0), WHOLE, &settings, &[on(0.0)], &samples);
        assert!((region(&motion, WHOLE)[2] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn a_press_counts_once_and_where_it_was_made() {
        let mut track = Track::default();
        let mut read = |seconds: f64, position, clicked: f64| {
            track.add(PointerReading {
                sample: PointerSample {
                    at: at(seconds),
                    position,
                },
                clicked: Some(at(clicked)),
            });
            let clicks = track.clicks.iter().map(|click| (click.at, click.position));
            (track.read, clicks.collect::<Vec<_>>())
        };
        let (here, there) = (Some([0.2, 0.2]), Some([0.8, 0.8]));
        // Made before anybody looked: who knows where.
        assert_eq!(read(1.000, here, 0.9), (Some(at(1.0)), vec![]));
        // Noticed 5 ms late, by a pointer that didn't move, and then said
        // again a hair off.
        let first = (at(1.003), [0.2, 0.2]);
        assert_eq!(read(1.008, here, 1.003), (Some(at(1.008)), vec![first]));
        assert_eq!(read(1.016, here, 1.0031).1, [first]);
        // Made on another display just before the pointer came back.
        assert_eq!(read(1.100, None, 1.095).1, [first]);
        assert_eq!(read(1.108, there, 1.095).1, [first]);
        let second = (at(1.150), [0.8, 0.8]);
        assert_eq!(read(1.156, there, 1.150).1, [first, second]);
    }

    /// Its pointer never moves, so how often it is read doesn't matter.
    struct NoClock;

    impl PointerClock for NoClock {
        fn begin(&self) {}

        fn wait(&self, time: Duration) {
            std::thread::sleep(time);
        }
    }

    #[test]
    fn nobody_reads_the_mouse_until_a_source_is_zoomed() {
        let reads = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let count = reads.clone();
        let screen = Arc::new(Pointer::new(
            (1920, 1080),
            Box::new(move |_| {
                count.fetch_add(1, Ordering::SeqCst);
                PointerReading {
                    sample: pointer(0.0, 0.5, 0.5),
                    clicked: None,
                }
            }),
            NoClock,
        ));
        let zooms = Zooms::default();
        let setup = r#"
            version = 1
            name = "t"
            canvas = { width = 1920, height = 1080, fps = 60 }
            [recording]
            folder = "f"
            program = { encoder = { codec = "h264" } }
            [[sources]]
            id = "screen"
            kind = "display"
        "#;
        zooms.follow(&Setup::from_toml(setup).unwrap());
        let source = zooms.source("screen");
        source.attach(screen.clone());
        // What a picture asks, and what a recording does all along.
        assert!(!source.live(at(1.0)));
        assert!(zooms.tracked(at(0.0)).is_empty());
        assert!(!lock(&screen.wanted).running);
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        zooms.switch("screen", at(2.0), None);
        assert!(source.live(at(2.0)) && zooms.tracked(at(0.0)).len() == 1);
        assert!(reads.load(Ordering::SeqCst) > 0);
    }

    #[test]
    fn a_press_holds_nothing_up_while_it_asks_where_the_pointer_is() {
        let zooms = Arc::new(Zooms::default());
        let free = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (looked, seen) = (zooms.clone(), free.clone());
        zooms.source("screen").attach(Arc::new(Pointer::new(
            (1920, 1080),
            Box::new(move |_| {
                seen.store(looked.0.try_lock().is_ok(), Ordering::SeqCst);
                PointerReading {
                    sample: pointer(0.0, 0.5, 0.5),
                    clicked: None,
                }
            }),
            NoClock,
        )));
        // Its thread reads on by itself: only the press's own reading counts.
        lock(&zooms.source("screen").state)
            .pointer
            .as_ref()
            .unwrap()
            .close();
        assert_eq!(zooms.switch("screen", at(1.0), None), (true, true));
        assert!(free.load(Ordering::SeqCst), "a recording would have waited");
    }

    #[test]
    fn presses_at_once_take_turns() {
        let zooms = Zooms::default();
        let press = || {
            (0..200)
                .filter(|_| zooms.switch("screen", at(1.0), None).0)
                .count()
        };
        let on = std::thread::scope(|scope| {
            let presses = [(); 4].map(|()| scope.spawn(press));
            presses
                .map(|p| p.join().unwrap())
                .into_iter()
                .sum::<usize>()
        });
        assert_eq!(on, 400);
        let source = zooms.source("screen");
        let state = lock(&source.state);
        let switches = &state.switches;
        assert_eq!(switches.len(), 800);
        assert!(switches.windows(2).all(|pair| pair[0].on != pair[1].on));
    }

    #[test]
    fn another_monitor_joins_in_where_the_program_is() {
        let zooms = Zooms::default();
        assert_eq!(zooms.switch("screen", at(0.0), None), (true, true));
        assert_eq!(zooms.switch("screen", at(0.1), Some(true)), (true, false));
        let source = zooms.source("screen");
        source.attach(Arc::new(Pointer::new(
            (1920, 1080),
            Box::new(|_| PointerReading {
                sample: pointer(0.2, 0.9, 0.9),
                clicked: None,
            }),
            NoClock,
        )));
        let same = |_: (u32, u32)| [[1.0; 2], [0.0; 2]];
        let (mut program, mut monitor) = (None, None);
        for frame in 0..10u64 {
            let now = at(0.0).add_ticks(frame, 60);
            source.frame(0, now, same).step(&mut program, now, WHOLE);
        }
        let now = at(0.0).add_ticks(9, 60);
        let joined = source.frame(0, now, same).step(&mut monitor, now, WHOLE);
        assert!(joined.is_some());
        assert_eq!(program, monitor);
    }

    #[test]
    fn a_take_says_when_it_was_zoomed() {
        let zooms = Zooms::default();
        for (seconds, on) in [(1.0, true), (4.0, false), (7.0, true)] {
            zooms.switch("screen", at(seconds), Some(on));
        }
        let spans = |from: f64, until: Time| {
            let since = at(from);
            let seconds = move |t: Time| t.saturating_since(since).as_secs_f64();
            let spans = zooms.spans(since, until, seconds);
            let times = spans.iter().map(|s| (s.start_seconds, s.end_seconds));
            times.collect::<Vec<_>>()
        };
        assert_eq!(spans(0.0, Time::MAX), [(1.0, Some(4.0)), (7.0, None)]);
        // A take that begins zoomed, and one that ends so.
        assert_eq!(spans(2.0, at(3.0)), [(0.0, None)]);
        assert_eq!(spans(4.0, at(7.0)), []);
        assert_eq!(zooms.on(), ["screen"]);
    }

    #[test]
    fn a_take_keeps_the_path_only_of_what_zooms_in_it() {
        let zooms = Zooms::default();
        zooms.source("screen").attach(Arc::new(Pointer::new(
            (1920, 1080),
            Box::new(|_| PointerReading {
                sample: pointer(0.0, 0.5, 0.5),
                clicked: None,
            }),
            NoClock,
        )));
        for (seconds, on) in [(1.0, true), (4.0, false), (7.0, true), (8.0, false)] {
            zooms.switch("screen", at(seconds), Some(on));
        }
        let since = |epoch: f64| {
            let tracked = zooms.tracked(at(epoch));
            tracked.first().map(|(.., from)| *from)
        };
        assert_eq!(since(0.0), Some(at(1.0)));
        assert_eq!(since(2.0), Some(at(2.0)), "it begins zoomed");
        assert_eq!(since(5.0), Some(at(7.0)));
        assert_eq!(since(8.0), None, "the zooms were in takes before it");
        lock(&zooms.source("screen").state).settings = Some(MouseZoom::default());
        assert_eq!(since(8.0), Some(at(8.0)), "set up to zoom");
    }

    #[test]
    fn covered_clicks_are_hidden_panic_clears_running_and_late_switch_applies() {
        let cover = Arc::new(Cover::default());
        let p = Pointer::new(
            (1920, 1080),
            Box::new(|_| PointerReading {
                sample: pointer(0.0, 0.5, 0.5),
                clicked: None,
            }),
            NoClock,
        );
        p.set_cover(cover.clone());
        cover.on(at(1.0), false);
        cover.off(at(1.2));
        {
            let mut track = lock(&p.track);
            track.clicks.push_back(Click {
                at: at(1.1),
                position: [0.3, 0.4],
            });
        }
        // 100 ms before Cover lifted, still inside RING (450 ms): suppressed.
        assert_eq!(p.click(at(1.25)), None);
        lock(&p.track).clicks.push_back(Click {
            at: at(1.2),
            position: [0.6, 0.7],
        });
        assert_eq!(p.click(at(1.25)).map(|c| c.at), Some(at(1.2)));
        cover.on(at(1.3), false);
        assert_eq!(p.click(at(1.35)), None);

        // A panicking reader clears `wanted.running` so tracking can restart.
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let count = calls.clone();
        let flaky = Arc::new(Pointer::new(
            (1920, 1080),
            Box::new(move |_| {
                if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("boom");
                }
                PointerReading {
                    sample: pointer(2.0, 0.5, 0.5),
                    clicked: None,
                }
            }),
            NoClock,
        ));
        {
            let mut wanted = lock(&flaky.wanted);
            wanted.until = Some(Instant::now() + Duration::from_secs(5));
            wanted.running = true;
        }
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| flaky.follow()));
        assert!(panicked.is_err());
        assert!(!lock(&flaky.wanted).running);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // A switch arriving with `switch.at <= motion.at` still takes effect.
        let settings = MouseZoom::default();
        let samples = [pointer(0.0, 0.8, 0.2)];
        let mut motion = Motion::new(at(1.0), WHOLE, &settings, &[], &samples);
        assert!(motion.zoom().is_none());
        motion.advance(at(1.5), WHOLE, &settings, &[on(0.99)], &samples);
        assert!(motion.zoom().is_some());
    }
}
