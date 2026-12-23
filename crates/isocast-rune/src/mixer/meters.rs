//! A source meter is one retained paint node. Only a change of at least
//! 0.1 dB invalidates it; neither the fader nor the row depends on its level.
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use isocast_protocol::Source;
use isocast_protocol::api::{AudioLevel, SourceRun};
use rune::{El, Live, LiveRev, Shape, Tx, WakeKey, col, el};

use super::State;
use crate::app::NEXT_REFRESH;
use crate::{App, kit};

const FLOOR: f32 = -60.;
const HOLD: f64 = 1.5;
const STALE: f64 = 1.5;
/// The longest step a bar takes at once, after the window was busy or away.
const STEP: f64 = 1. / 15.;
/// A rising bar is this many seconds behind the sound: two or three frames,
/// so it moves between the engine's packets instead of standing and jumping.
/// The peak's mark is where the sound was, at once.
const RISE: f32 = 0.018;
const PROGRAM: &str = "program";
const WAKE: WakeKey = WakeKey::new(u64::from_be_bytes(*b"isometer"));

#[derive(Default)]
pub(super) struct Bank {
    strips: RefCell<HashMap<String, Rc<Meter>>>,
    program: [Rc<Meter>; 2],
    arrived: HashMap<String, f64>,
    /// The window could not be seen: the bars stood still, and show the sound
    /// as it is at once when it can.
    away: Cell<bool>,
}

impl State {
    /// Called for both Levels and Status. An unchanging test tone is fresh
    /// on each packet, even when every sample is identical.
    pub fn received(&mut self, levels: &[AudioLevel], now: f64) {
        let times = &mut self.meters.arrived;
        times.retain(|_, at| now - *at < STALE);
        for level in levels {
            if let Some(at) = times.get_mut(&level.source) {
                *at = now;
            } else {
                times.insert(level.source.clone(), now);
            }
        }
    }
}

impl Bank {
    fn input<'a>(&self, s: &'a App, id: &str) -> Option<&'a AudioLevel> {
        if s.now >= self.arrived.get(id)? + STALE {
            return None;
        }
        s.session.levels.get(id)
    }

    fn sample(&self, s: &App, src: &Source, meter: &Meter) -> f64 {
        let level = self.input(s, &src.id).filter(|_| {
            s.session
                .running
                .get(&src.id)
                .is_none_or(|run| run.state == SourceRun::Running)
        });
        let gain = src.audio.gain_db;
        // Muting changes the colour, not what the source hears.
        let target = level.map(|l| (l.rms_db + gain, l.peak_db + gain));
        meter.step(s.now, target, self.away.get())
    }

    pub(super) fn for_source(&self, s: &App, src: &Source) -> Rc<Meter> {
        let mut strips = self.strips.borrow_mut();
        let meter = if let Some(meter) = strips.get(&src.id) {
            meter.clone()
        } else {
            let meter = Rc::new(Meter::default());
            strips.insert(src.id.clone(), meter.clone());
            meter
        };
        self.sample(s, src, &meter);
        meter
    }

    fn sample_master(&self, s: &App) -> f64 {
        let level = self.input(s, PROGRAM);
        let mut due = f64::INFINITY;
        for (i, bar) in self.program.iter().enumerate() {
            let target = level.map(|l| match &l.channels {
                Some(ch) => (ch[i].rms_db, ch[i].peak_db),
                None => (l.rms_db, l.peak_db),
            });
            due = due.min(bar.step(s.now, target, self.away.get()));
        }
        due
    }
}

/// Drive only falling bars and expiring peaks between packets. LiveRev
/// notifies the renderer; this never requests a view commit. In a window that
/// can't be seen nothing moves and nothing asks to; Rune polls once when it can.
pub fn poll(s: &App, tx: &mut Tx) {
    let bank = &s.mixer.meters;
    if !tx.window_visible() {
        bank.away.set(true);
        tx.cancel_wake(WAKE);
        return;
    }
    let mut due = f64::INFINITY;
    let mut strips = bank.strips.borrow_mut();
    // Paint closures retain the meters of mounted rows. No work for a
    // hidden dock, or for audio-only events on a projector window.
    strips.retain(|_, meter| Rc::strong_count(meter) > 1);
    if Rc::strong_count(&bank.program[0]) > 1 {
        due = bank.sample_master(s);
        if let Some(setup) = s.session.setup.as_deref() {
            for src in &setup.sources {
                if let Some(meter) = strips.get(&src.id) {
                    due = due.min(bank.sample(s, src, meter));
                }
            }
        }
        for at in bank.arrived.values() {
            if *at + STALE > s.now {
                due = due.min(*at + STALE);
            }
        }
    }
    bank.away.set(false);
    if due.is_finite() {
        tx.wake_at_key(WAKE, due);
    } else {
        tx.cancel_wake(WAKE);
    }
}

#[derive(Clone, Copy)]
struct Reading {
    rms: f32,
    peak: f32,
    hold: f32,
}

const SILENT: Reading = Reading {
    rms: FLOOR,
    peak: FLOOR,
    hold: FLOOR,
};

pub(super) struct Meter {
    current: Cell<Reading>,
    last: Cell<f64>,
    held_at: Cell<f64>,
    drawn: Cell<Reading>,
    rev: LiveRev,
    rms: Live<f32>,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            current: Cell::new(SILENT),
            last: Cell::default(),
            held_at: Cell::default(),
            drawn: Cell::new(SILENT),
            rev: LiveRev::new(),
            rms: Live::new(FLOOR),
        }
    }
}

impl Meter {
    /// Where the bar is now, and when it moves next. `snap`: at the sound, at once.
    fn step(&self, now: f64, target: Option<(f64, f64)>, snap: bool) -> f64 {
        let (rms, peak) = target.map_or((FLOOR, FLOOR), |(rms, peak)| {
            ((rms as f32).max(FLOOR), (peak as f32).max(FLOOR))
        });
        let mut value = self.current.get();
        // The last packet may be followed by a single wake at its expiry.
        // Don't spend that quiet interval falling before the signal stops.
        let dt = (now - self.last.replace(now)).clamp(0., STEP) as f32;
        let toward = |from: f32, to: f32, fall: f32| {
            if snap {
                to
            } else if to > from + 0.1 {
                to + (from - to) * (-dt / RISE).exp()
            } else {
                to.max(from - fall * dt)
            }
        };
        value.rms = toward(value.rms, rms, 24.);
        value.peak = toward(value.peak, peak, 32.);
        if snap || peak.max(value.peak) >= value.hold || now >= self.held_at.get() + HOLD {
            value.hold = peak.max(value.peak);
            self.held_at.set(now);
        }
        self.current.set(value);
        let old = self.drawn.get();
        let lit = Reading {
            rms: value.rms.min(0.),
            peak: value.peak.min(0.),
            hold: value.hold.min(0.),
        };
        let moved = |a: f32, b: f32| (a - b).abs() >= 0.1 || (a != b && (a == FLOOR || b == FLOOR));
        if moved(lit.rms, old.rms) || moved(lit.peak, old.peak) || moved(lit.hold, old.hold) {
            self.drawn.set(lit);
            // Whole decibels are what is read out; each new one costs a pass over the
            // window's accessible text.
            self.rms.set(lit.rms.round());
            self.rev.bump();
        }
        // The next refresh, while a bar is on its way.
        if value.rms != rms || value.peak != peak {
            now + NEXT_REFRESH
        } else if value.hold > value.peak {
            self.held_at.get() + HOLD
        } else {
            f64::INFINITY
        }
    }

    pub(super) fn bar(self: &Rc<Self>, name: impl Into<String>, muted: bool, height: f32) -> El {
        let meter = self.clone();
        el().role("progressbar")
            .label(name)
            .range_value(f64::from(FLOOR), f64::from(FLOOR), 0.)
            .live_range_value(&self.rms)
            .w_full()
            .h(height)
            .fill(kit::inset())
            .clip_rounded(1.)
            .shape_with_live(&self.rev, move |[width, height], _, shape| {
                paint(shape, meter.drawn.get(), muted, width, height)
            })
    }
}

/// Always seven boxes, hidden ones too: with their number fixed, Rune swaps a
/// bar's pixels in place instead of building the window's paint again.
fn paint(shape: Shape, now: Reading, muted: bool, width: f32, height: f32) -> Shape {
    let x = |db: f32| (db - FLOOR) / -FLOOR * width;
    let bar = |shape: Shape, left: f32, width: f32, color: rune::Color| {
        if width > 0. && height > 0. {
            shape.rect([left, 0., width, height], color)
        } else {
            shape.hidden()
        }
    };
    let mut shape = shape.with_fixed_arity();
    let mut mark = None;
    for (start, end, color) in [
        (FLOOR, -12., kit::onair()),
        (-12., -3., kit::accent()),
        (-3., 0., kit::danger_color()),
    ] {
        let color = if muted {
            rune::Color::srgb(0x555555)
        } else {
            color
        };
        let left = x(start);
        let rms = x(now.rms.clamp(start, end));
        let peak = x(now.peak.clamp(start, end)).max(rms);
        shape = bar(shape, left, rms - left, color);
        shape = bar(shape, rms, peak - rms, color.alpha(color.a * 0.5));
        if now.hold > FLOOR + 0.5 && now.hold > start && now.hold <= end {
            mark = Some(color);
        }
    }
    match mark {
        Some(color) => bar(shape, (x(now.hold) - 1.).max(0.), 1., color),
        None => shape.hidden(),
    }
}

pub(crate) fn master(s: &App, key: &'static str) -> El {
    let bank = &s.mixer.meters;
    bank.sample_master(s);
    rune::memo(key, (), || {
        col()
            .key(key)
            .role("group")
            .label("Program level")
            .help("Program level · left and right")
            .padding(4.)
            .gap(2.)
            .radius(5.)
            .fill(kit::inset())
            .border(1., kit::control())
            .child(
                bank.program[0]
                    .bar("Program left", false, 4.)
                    .fill(kit::line()),
            )
            .child(
                bank.program[1]
                    .bar("Program right", false, 4.)
                    .fill(kit::line()),
            )
    })
}

#[cfg(test)]
#[test]
fn a_bar_moves_every_refresh_until_it_is_where_the_sound_is() {
    let meter = Meter::default();
    let at = |frame: i32| f64::from(frame) / 60.;
    meter.step(0., None, false);
    // Up in a few frames, never past, with the peak's mark there at once.
    let mut last = FLOOR;
    for frame in 1..=8 {
        let next = meter.step(at(frame), Some((-20., -6.)), false);
        let drawn = meter.drawn.get();
        assert_eq!(drawn.hold, -6.);
        assert!(drawn.rms <= -20. && drawn.peak <= -6.);
        assert!(drawn.rms > last || last > -20.2, "stood at {last}");
        last = drawn.rms;
        assert!(next == at(frame) + NEXT_REFRESH || drawn.rms > -20.2);
    }
    assert!(last > -20.2, "still at {last} after 8 refreshes");
    // Down a little each refresh, not in steps of the engine's packets.
    for frame in 9..=60 {
        let next = meter.step(at(frame), Some((-60., -60.)), false);
        let now = meter.drawn.get().rms;
        assert!((last - now - 0.4).abs() < 0.25, "{last} to {now}");
        assert_eq!(next, at(frame) + NEXT_REFRESH);
        last = now;
    }
    // At rest it asks for nothing but the mark's end, then nothing at all.
    for frame in 61..=400 {
        meter.step(at(frame), None, false);
    }
    assert_eq!(meter.step(at(401), None, false), f64::INFINITY);
    // A steady sound is rest too, once its mark is where the bar is.
    for frame in 402..=600 {
        meter.step(at(frame), Some((-12., -12.)), false);
    }
    assert_eq!(
        meter.step(at(601), Some((-12., -12.)), false),
        f64::INFINITY
    );
    // Seen again after a minute: at the sound as it is now, mark and all.
    let next = meter.step(at(4200), Some((-40., -30.)), true);
    let drawn = meter.drawn.get();
    assert_eq!((drawn.rms, drawn.peak, drawn.hold), (-40., -30., -30.));
    assert_eq!(next, f64::INFINITY);
    // However many of its boxes show, a bar has as many: Rune draws it in place.
    let boxes = |rms, peak, hold| {
        paint(Shape::new(), Reading { rms, peak, hold }, false, 120., 6.)
            .ops
            .len()
    };
    assert_eq!(boxes(FLOOR, FLOOR, FLOOR), 7);
    assert_eq!(boxes(-30., -18., -18.), 7);
    assert_eq!(boxes(0., 0., 0.), 7);
}
