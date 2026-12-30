//! The program mix: audio sources summed into one stereo track with each
//! source's audio filters, gain, mute and balance (leaving out those
//! monitored only, and those only heard as sidechains), plus level meters.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

use isocast_protocol::{AudioSettings, PanLaw, Setup};

use super::engine::Routes;
use super::{AUDIO_CHUNK, AUDIO_JITTER, Packet, SessionControl, Shared};
use crate::audio_filter::{
    AudioChain, LiveAudioFilters, MAX_FILTERED_SAMPLE as MAX_METER_LINEAR, clean_filtered_sample,
};
use crate::cover::Cover;
use crate::transition::stinger_id;
use crate::{Platform, SAMPLE_RATE, Time};

/// Live jitter budget, retained even when all input has already arrived.
/// Only a stopping recording or an ending mixer can drain complete blocks
/// early; missing input still gets this allowance while draining.
pub(crate) const MIX_DELAY: Duration = Duration::from_millis(200);
/// Drop incoming audio stamped further ahead of `now` than this (above the
/// +2000 ms maximum `offset_ms`) so a corrupt timestamp cannot anchor an
/// input's buffer in the future and discard subsequent audio.
const MAX_FUTURE_PTS: Duration = Duration::from_millis(2500);
/// Hard cap on buffered frames and silence-gap insertion per input (~4 s at
/// 48 kHz; covers +2000 ms `offset_ms`, `MIX_DELAY` and 1 s lookahead).
const MAX_INPUT_FRAMES: usize = SAMPLE_RATE as usize * 4;
/// Bound on retained `MixPlan`s if a mixer is stalled or absent.
const MAX_PLANS: usize = 64;
/// Maximum wait while active so `Shared::stop_at` and `mix_drain_until`
/// remain responsive even if a caller did not register a packet nudge.
const ACTIVE_WAIT_CAP: Duration = Duration::from_millis(10);
/// Poll interval while draining and waiting on a stinger chunk (which
/// arrives through `StingerAudio`, not `packets`).
const STINGER_DRAIN_WAIT: Duration = Duration::from_millis(5);

type Nudge = Arc<dyn Fn() + Send + Sync>;

/// Leaf wake signal for `Mixer::run`: parks idle mixers on a `Condvar` with
/// zero periodic wakeups and nudges an active mixer out of
/// `packets.recv_timeout` on stop, drain, route add, publish, edit, or stinger
/// switch.
#[derive(Default)]
pub(super) struct MixWake {
    seq: Mutex<u64>,
    cv: Condvar,
    in_recv: AtomicBool,
    nudge: Mutex<(u64, Option<Nudge>)>,
}

impl MixWake {
    fn snapshot(&self) -> u64 {
        *self.seq.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn notify(&self) {
        {
            let mut seq = self.seq.lock().unwrap_or_else(|e| e.into_inner());
            *seq = seq.wrapping_add(1);
        }
        self.cv.notify_all();
        if self.in_recv.load(Ordering::SeqCst) {
            let nudge = self
                .nudge
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .1
                .clone();
            if let Some(nudge) = nudge {
                nudge();
            }
        }
    }

    fn wait_since(&self, seen: u64) {
        let mut seq = self.seq.lock().unwrap_or_else(|e| e.into_inner());
        while *seq == seen {
            seq = self.cv.wait(seq).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn wait_timeout_since(&self, seen: u64, timeout: Duration) {
        let seq = self.seq.lock().unwrap_or_else(|e| e.into_inner());
        drop(self.cv.wait_timeout_while(seq, timeout, |cur| *cur == seen));
    }

    fn set_nudge(&self, nudge: Nudge) -> u64 {
        let mut slot = self.nudge.lock().unwrap_or_else(|e| e.into_inner());
        slot.0 = slot.0.wrapping_add(1);
        slot.1 = Some(nudge);
        slot.0
    }

    fn clear_nudge(&self, token: u64) {
        let mut slot = self.nudge.lock().unwrap_or_else(|e| e.into_inner());
        if slot.0 == token {
            slot.1 = None;
        }
    }
}

/// Weak subscriber list of [`MixWake`] handles. Always a leaf lock; never held
/// while calling [`MixWake::notify`].
#[derive(Default)]
pub(super) struct MixWakers(super::Lock<Vec<Weak<MixWake>>>);

impl MixWakers {
    pub(super) fn watch(&self, wake: &Arc<MixWake>) {
        let weak = Arc::downgrade(wake);
        let mut list = self.0.lock();
        list.retain(|entry| entry.strong_count() > 0);
        if !list.iter().any(|entry| entry.ptr_eq(&weak)) {
            list.push(weak);
        }
    }

    pub(super) fn notify(&self) {
        let targets: Vec<Arc<MixWake>> = {
            let mut list = self.0.lock();
            if list.is_empty() {
                return;
            }
            list.retain(|entry| entry.strong_count() > 0);
            list.iter().filter_map(Weak::upgrade).collect()
        };
        for wake in targets {
            wake.notify();
        }
    }
}

fn try_recv_as_timeout<T>(rx: &Receiver<T>) -> Result<T, RecvTimeoutError> {
    match rx.try_recv() {
        Ok(item) => Ok(item),
        Err(TryRecvError::Empty) => Err(RecvTimeoutError::Timeout),
        Err(TryRecvError::Disconnected) => Err(RecvTimeoutError::Disconnected),
    }
}

/// The transition is part of the program, never a source or a sidechain.
/// Keep its timed PCM across mixer restarts and the live mix's jitter delay:
/// by the time we mix a block the next switch may already have happened.
#[derive(Default)]
pub(crate) struct StingerAudio {
    playing: Option<(String, Time, Time)>,
    /// `(began, pts, stereo_samples)` so Cover cancels only transitions
    /// that began before the cover was lifted.
    chunks: VecDeque<(Time, Time, Vec<f32>)>,
}

impl StingerAudio {
    /// Stop the old play at the exact switch sample, including any audio
    /// the decoder already queued ahead of the switch.
    pub(super) fn switch(&mut self, at: Time, next: Option<(&str, Duration)>) {
        while self.chunks.back().is_some_and(|(_, pts, _)| *pts >= at) {
            self.chunks.pop_back();
        }
        if let Some((_, pts, samples)) = self.chunks.back_mut() {
            samples.truncate(at.ticks_since(*pts, SAMPLE_RATE).max(0) as usize * 2);
        }
        self.playing = next.map(|(file, length)| (stinger_id(file), at, at + length));
    }

    /// Cancel only plays that began before `not_before` (leaving a
    /// transition started after `Cover::off` intact).
    fn cancel_before(&mut self, not_before: Time) {
        if not_before.as_nanos() == i64::MIN {
            return;
        }
        self.chunks.retain(|(began, _, _)| *began >= not_before);
        if self
            .playing
            .as_ref()
            .is_some_and(|(_, began, _)| *began < not_before)
        {
            self.playing = None;
        }
    }

    fn is_active(&self) -> bool {
        self.playing.is_some() || !self.chunks.is_empty()
    }

    fn earliest_start(&self) -> Option<Time> {
        let playing = self.playing.as_ref().map(|(_, began, _)| *began);
        let chunk = self.chunks.front().map(|(_, pts, _)| *pts);
        match (playing, chunk) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub(crate) fn since(&self, id: &str) -> Option<Time> {
        let (playing, began, _) = self.playing.as_ref()?;
        (playing == id).then_some(*began)
    }

    /// Only the cued play may write, even if a read from an old play
    /// finished late. Clip the last packet to the transition's duration.
    pub(crate) fn push(&mut self, id: &str, began: Time, mut pts: Time, samples: &[f32]) -> bool {
        let Some((playing, start, end)) = &self.playing else {
            return false;
        };
        if playing != id || *start != began || pts < began || pts >= *end {
            return false;
        }
        // As with source inputs, don't turn rounded container timestamps
        // (e.g. WebM milliseconds) into tiny gaps or repeated samples.
        if let Some((_, at, previous)) = self.chunks.back()
            && *at >= began
        {
            let next = at.add_ticks((previous.len() / 2) as u64, SAMPLE_RATE);
            if pts.ticks_since(next, SAMPLE_RATE).abs() <= AUDIO_JITTER {
                pts = next;
            }
        }
        let count = (end.ticks_since(pts, SAMPLE_RATE).max(0) as usize * 2).min(samples.len());
        // A media reader can deliver slightly overlapping packet stamps.
        // Never add the same sample twice.
        let skip = self.chunks.back().map_or(0, |(_, at, previous)| {
            (previous.len() as i64 / 2 - pts.ticks_since(*at, SAMPLE_RATE)).max(0) as usize * 2
        });
        if skip < count {
            // Chunks are at most 10 ms. Bound the queue even if the mixer stalls.
            if self.chunks.len() == super::MIX_QUEUE_DEPTH {
                self.chunks.pop_front();
            }
            self.chunks.push_back((
                began,
                pts.add_ticks((skip / 2) as u64, SAMPLE_RATE),
                samples[skip..count]
                    .iter()
                    .map(|&s| clean_source_sample(s))
                    .collect(),
            ));
        }
        count == samples.len()
    }

    fn ready(&self, from: Time, until: Time, not_before: Time) -> bool {
        let Some((_, began, end)) = self.playing else {
            return true;
        };
        began < not_before
            || until <= began
            || from >= end
            || self
                .chunks
                .back()
                .is_some_and(|(chunk_began, pts, samples)| {
                    *chunk_began == began
                        && until.min(end).ticks_since(*pts, SAMPLE_RATE) <= samples.len() as i64 / 2
                })
    }

    /// The monitor and following canvases may read the same PCM in any
    /// order. Retain a bounded tail for slower mixers after the owner reads
    /// it, and ignore plays that began before `not_before`.
    fn mix_since(&mut self, pts: Time, out: &mut [f32], consume: bool, not_before: Time) {
        if consume {
            self.cancel_before(not_before);
        }
        let mut finished = 0;
        let mut leading = true;
        for (began, at, samples) in &self.chunks {
            let offset = at.ticks_since(pts, SAMPLE_RATE).saturating_mul(2);
            if offset >= out.len() as i64 {
                break;
            }
            if *began >= not_before {
                let skip = usize::try_from(offset.saturating_neg().max(0)).unwrap_or(usize::MAX);
                if skip < samples.len() {
                    for (dst, src) in out[offset.max(0) as usize..]
                        .iter_mut()
                        .zip(&samples[skip..])
                    {
                        *dst += src;
                    }
                }
            }
            if leading && offset.saturating_add(samples.len() as i64) <= -2 * i64::from(SAMPLE_RATE)
            {
                finished += 1;
            } else {
                leading = false;
            }
        }
        if consume {
            self.chunks.drain(..finished);
            if self.playing.as_ref().is_some_and(|(_, _, end)| {
                end.ticks_since(pts, SAMPLE_RATE) <= out.len() as i64 / 2
            }) {
                self.playing = None;
            }
        }
    }

    #[cfg(test)]
    fn mix(&mut self, pts: Time, out: &mut [f32], consume: bool) {
        self.mix_since(pts, out, consume, Time::from_nanos(i64::MIN));
    }
}

/// Monitoring must not inherit the recording jitter budget: late input is
/// omitted from the monitor rather than holding every audible source back.
pub(super) const MONITOR_DELAY: Duration = Duration::from_millis(40);
const MONITOR_DELAY_SAMPLES: i64 = MONITOR_DELAY.as_millis() as i64 * SAMPLE_RATE as i64 / 1000;

/// The most blocks one pass of the monitor mix ([`Mixer::run_monitor`])
/// sends at once: twice the capture allowance (one more for rounding).
/// Filter lookahead can retain older blocks, but never grows a catch-up
/// batch or its channel; the next pass handles the rest.
pub(super) const MONITOR_BURST: usize =
    (2 * MONITOR_DELAY_SAMPLES / AUDIO_CHUNK as i64) as usize + 1;

/// Above +24 dBFS (`10^(24/20) ≈ 15.85`) is far beyond valid source audio
/// and indicates corrupt samples; sources entering the mix replace such
/// samples (and any NaN/Inf) with silence.
pub(super) const MAX_SOURCE_SAMPLE: f32 = 15.848_932;

/// Reported meter floor and ceiling in dBFS.
pub(super) const MIN_METER_DB: f64 = -120.0;
pub(super) const MAX_METER_DB: f64 = 36.0;

/// Whether a raw source sample is finite and within `+24 dBFS`.
#[inline]
pub(super) fn sample_valid(sample: f32) -> bool {
    // `NaN <= x` and `Inf <= x` are both false, so one comparison catches all.
    sample.abs() <= MAX_SOURCE_SAMPLE
}

#[inline]
fn clean_source_sample(sample: f32) -> f32 {
    if sample_valid(sample) { sample } else { 0.0 }
}

/// Clamp mixed output PCM to `[-1.0, 1.0]` (zeroing non-finite values)
/// after metering so encoders and monitors never receive out-of-range PCM.
fn clamp_output(samples: &mut [f32]) {
    for sample in samples {
        *sample = if sample.is_finite() {
            sample.clamp(-1.0, 1.0)
        } else {
            0.0
        };
    }
}

/// Replace non-finite or above-+24 dBFS samples in `samples` with silence.
/// Zero allocations on the normal (clean) path, and in-place with zero
/// allocations whenever `samples` is uniquely owned. Returns true if any
/// sample was replaced.
pub(super) fn sanitize_source_samples(samples: &mut Arc<[f32]>) -> bool {
    if samples.iter().all(|&sample| sample_valid(sample)) {
        return false;
    }
    if let Some(slice) = Arc::get_mut(samples) {
        for sample in slice {
            if !sample_valid(*sample) {
                *sample = 0.0;
            }
        }
        return true;
    }
    let mut clean = samples.to_vec();
    for sample in &mut clean {
        if !sample_valid(*sample) {
            *sample = 0.0;
        }
    }
    *samples = clean.into();
    true
}

/// Captured microphone energy over exactly 50 ms, independent of when
/// housekeeping gets to run. The timestamp marks the end of the window
/// on the capture clock, before any sync offset or mix processing.
#[derive(Clone, Copy, Debug)]
pub struct MicFrame {
    pub at: Time,
    pub peak_db: f64,
    pub rms_db: f64,
}

impl MicFrame {
    const PER_SECOND: usize = 20;
    pub const DURATION: Duration = Duration::from_millis(1000 / Self::PER_SECOND as u64);
}

/// Peak and power of the samples since it was last read.
#[derive(Default)]
pub(super) struct Meter {
    peak: f32,
    power: f64,
    count: u64,
}

impl Meter {
    fn add(&mut self, samples: &[f32]) {
        for &sample in samples {
            if sample.is_finite() {
                let abs = sample.abs().min(MAX_METER_LINEAR);
                self.peak = self.peak.max(abs);
                self.power += f64::from(abs) * f64::from(abs);
            }
        }
        self.count += samples.len() as u64;
    }

    /// No capture arrived in an empty window; only actual zeros are silence.
    pub(super) fn take(&mut self) -> Option<(f64, f64, u64)> {
        let Self { peak, power, count } = std::mem::take(self);
        (count > 0).then(|| {
            let rms = (power / count as f64).sqrt();
            (decibels(f64::from(peak)), decibels(rms), count)
        })
    }
}

#[derive(Default)]
pub(super) struct SourceMeter {
    pub(super) level: Meter,
    partial: Meter,
    next: Option<Time>,
    pub(super) frames: VecDeque<MicFrame>,
}

impl SourceMeter {
    pub(super) fn add(&mut self, mut samples: &[f32], mic: Option<(Time, usize)>) {
        let Some((mut at, channels)) = mic else {
            self.level.add(samples);
            return;
        };
        // A capture gap can't complete a syllable from before the gap.
        if self
            .next
            .is_some_and(|t| at.ticks_since(t, SAMPLE_RATE).abs() > AUDIO_JITTER)
        {
            self.partial = Meter::default();
        }
        let size = SAMPLE_RATE as usize / MicFrame::PER_SECOND * channels;
        while !samples.is_empty() {
            let n = (size - self.partial.count as usize).min(samples.len());
            let mut part = Meter::default();
            part.add(&samples[..n]);
            // Measure once. The public meter still covers everything since
            // the last poll, including fractions of a speech frame.
            for meter in [&mut self.level, &mut self.partial] {
                meter.peak = meter.peak.max(part.peak);
                meter.power += part.power;
                meter.count += part.count;
            }
            at = at.add_ticks((n / channels) as u64, SAMPLE_RATE);
            samples = &samples[n..];
            if self.partial.count == size as u64 {
                let (peak_db, rms_db, _) = self.partial.take().unwrap();
                // Bound a stalled reader's backlog to the detector's six
                // seconds of history. Never retain the PCM itself.
                if self.frames.len() == 6 * MicFrame::PER_SECOND {
                    self.frames.pop_front();
                }
                self.frames.push_back(MicFrame {
                    at,
                    peak_db,
                    rms_db,
                });
            }
        }
        self.next = Some(at);
    }
}

/// The program mix's meter: interleaved stereo, each channel on its own
/// as well as both together (as `Meter` measures them).
#[derive(Default)]
pub(super) struct StereoMeter {
    channels: Mutex<([f32; 2], [f64; 2], u64)>,
    /// Independent canvases need only a peak for Mic watch. The mixer
    /// never waits for the observer, even while it resets the peak.
    peak_only: Option<AtomicU32>,
}

type StereoLevels = ((f64, f64), [(f64, f64); 2]);

impl StereoMeter {
    pub(super) fn peak_only() -> Self {
        Self {
            peak_only: Some(AtomicU32::new(0)),
            ..Self::default()
        }
    }

    pub(super) fn take_peak(&self) -> Option<f64> {
        let peak = self.peak_only.as_ref()?.swap(0, Ordering::Relaxed);
        Some(decibels(f64::from(f32::from_bits(peak.checked_sub(1)?))))
    }

    /// Add interleaved stereo frames (left, right, left, right…).
    pub(super) fn add(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        if let Some(peak) = &self.peak_only {
            let loudest = samples
                .iter()
                .copied()
                .filter(|v| v.is_finite())
                .map(|v| v.abs().min(MAX_METER_LINEAR))
                .fold(0.0, f32::max);
            // Non-negative finite floats have the same ordering as their bits.
            // Reserve zero for no samples, one for measured digital zero.
            peak.fetch_max(loudest.to_bits() + 1, Ordering::Relaxed);
            return;
        }
        // Sum before locking so the audio thread holds the mutex briefly.
        let mut peak = [0.0_f32; 2];
        let mut power = [0.0_f64; 2];
        let mut frames = 0_u64;
        for frame in samples.as_chunks::<2>().0 {
            for (channel, sample) in frame.iter().enumerate() {
                if !sample.is_finite() {
                    continue;
                }
                let abs = sample.abs().min(MAX_METER_LINEAR);
                peak[channel] = peak[channel].max(abs);
                power[channel] += f64::from(abs) * f64::from(abs);
            }
            frames += 1;
        }
        let mut state = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        for c in 0..2 {
            state.0[c] = state.0[c].max(peak[c]);
            state.1[c] += power[c];
        }
        state.2 += frames;
    }

    /// Peak and RMS in dBFS since the last call, both channels together
    /// and each (left, right), and reset.
    pub(super) fn take(&self) -> Option<StereoLevels> {
        let (peak, power, frames) =
            std::mem::take(&mut *self.channels.lock().unwrap_or_else(|e| e.into_inner()));
        if frames == 0 {
            return None;
        }
        let rms = |power: f64, count: u64| (power / count as f64).sqrt();
        let both = (
            decibels(f64::from(peak[0].max(peak[1]))),
            decibels(rms(power[0] + power[1], frames * 2)),
        );
        let each = [0, 1].map(|c| {
            (
                decibels(f64::from(peak[c])),
                decibels(rms(power[c], frames)),
            )
        });
        Some((both, each))
    }
}

fn decibels(level: f64) -> f64 {
    if !level.is_finite() || level <= 1e-6 {
        MIN_METER_DB
    } else {
        (20.0 * level.log10()).clamp(MIN_METER_DB, MAX_METER_DB)
    }
}

/// Compile membership on setup publication, never by walking a scene on
/// the audio thread. The clock may be another canvas's (follow_main).
struct SceneAudio {
    clock: Arc<SessionControl>,
    scoped: HashSet<String>,
    first: Option<String>,
    /// The scene heard while covered, if it isn't black.
    cover: Option<String>,
    shown: HashMap<String, HashSet<String>>,
}

impl SceneAudio {
    fn new(setup: &Setup, clock: Arc<SessionControl>) -> Option<Self> {
        let scoped: HashSet<_> = setup
            .sources
            .iter()
            .filter(|s| s.audio.follow_scene)
            .map(|s| s.id.clone())
            .collect();
        if scoped.is_empty() {
            return None;
        }
        let shown = setup
            .scenes
            .iter()
            .map(|scene| {
                let sources = scene
                    .shown_sources(&setup.scenes)
                    .into_iter()
                    .filter(|id| scoped.contains(*id))
                    .map(str::to_owned)
                    .collect();
                (scene.id.clone(), sources)
            })
            .collect();
        Some(Self {
            clock,
            scoped,
            first: setup.scenes.first().map(|scene| scene.id.clone()),
            cover: setup.cover_scene().map(|scene| scene.id.clone()),
            shown,
        })
    }

    /// Resolve at capture time, not at delivery (200 ms later). Walk back
    /// only through overlapping switches, then ramp each source once from
    /// its actual gain at each switch. A shared source stays at unity.
    fn gains(&self, id: &str, at: Time, out: &mut [f32]) -> bool {
        if !self.scoped.contains(id) {
            out.fill(1.0);
            return true;
        }
        let shown = |scene: &str| self.shown.get(scene).is_some_and(|s| s.contains(id));
        let until = self.clock.cover.until();
        if at < until {
            let heard = self.cover.as_deref().is_some_and(shown);
            out.fill(f32::from(u8::from(heard)));
            return heard;
        }
        let state = self.clock.state.lock();
        // A cut has no picture overlap. Taper the last few milliseconds
        // before it and the first few after it, on each source's own
        // side of the cut. Never extend a microphone past its scene.
        let end = at.add_ticks((out.len() + FADE_SAMPLES) as u64, SAMPLE_RATE);
        let duration = |change: &isocast_protocol::Transition| {
            if change.is_cut() {
                FADE_SAMPLES as i64
            } else {
                i64::from(change.duration_ms) * i64::from(SAMPLE_RATE) / 1000
            }
        };
        let changes = &state.scenes[..state.scenes.partition_point(|(t, ..)| *t < end)];
        let mut first = changes.len().saturating_sub(1);
        let mut limit = at;
        while first > 0 {
            let (began, _, change) = &changes[first];
            if *began <= limit
                && (*began < until || limit.ticks_since(*began, SAMPLE_RATE) >= duration(change))
            {
                break;
            }
            limit = limit.min(*began);
            first -= 1;
        }
        let initial = changes
            .get(first)
            .filter(|(t, ..)| *t <= at)
            .map(|(_, scene, _)| scene.as_ref())
            .or(self.first.as_deref());
        let mut level = f32::from(u8::from(initial.is_some_and(shown)));
        out.fill(level);
        if changes.len() <= first + 1 && changes.last().is_none_or(|(t, ..)| *t <= at) {
            return level > 0.0;
        }
        for (i, (began, scene, change)) in changes.iter().enumerate().skip(first) {
            let start = began.ticks_since(at, SAMPLE_RATE);
            let next = changes.get(i + 1);
            let stop = next.map_or(out.len() as i64, |(t, ..)| t.ticks_since(at, SAMPLE_RATE));
            let leaving = next.is_some_and(|(_, scene, change)| change.is_cut() && !shown(scene));
            let target = f32::from(u8::from(shown(scene)));
            let length = duration(change);
            if i == first || *began < until || (change.is_cut() && target == 0.0) || length == 0 {
                level = target;
            }
            let gain = |sample: i64| {
                let p = sample.saturating_sub(start).clamp(0, length) as f32 / length.max(1) as f32;
                level + p * (target - level)
            };
            for sample in start.max(0)..stop.min(out.len() as i64) {
                let mut value = gain(sample);
                if leaving {
                    value *= (stop - sample).min(FADE_SAMPLES as i64) as f32 / FADE_SAMPLES as f32;
                }
                out[sample as usize] = value;
            }
            level = gain(stop);
        }
        out.iter().any(|&s| s > 0.0)
    }

    /// Whether `id` has nonzero gain anywhere in `[from, until)`, scanning
    /// scene switches in `O(switches)` instead of stepping per audio block.
    fn any_on_air(&self, id: &str, mut from: Time, until: Time) -> bool {
        if from >= until {
            return false;
        }
        if !self.scoped.contains(id) {
            return true;
        }
        let shown = |scene: &str| self.shown.get(scene).is_some_and(|s| s.contains(id));
        let cover_until = self.clock.cover.until();
        if from < cover_until {
            if self.cover.as_deref().is_some_and(shown) {
                return true;
            }
            from = cover_until;
            if from >= until {
                return false;
            }
        }
        let total = until.ticks_since(from, SAMPLE_RATE);
        if total <= 0 {
            return false;
        }
        let state = self.clock.state.lock();
        let duration = |change: &isocast_protocol::Transition| {
            if change.is_cut() {
                FADE_SAMPLES as i64
            } else {
                i64::from(change.duration_ms) * i64::from(SAMPLE_RATE) / 1000
            }
        };
        let changes = &state.scenes[..state.scenes.partition_point(|(t, ..)| *t < until)];
        let mut first = changes
            .partition_point(|(t, ..)| *t <= from)
            .saturating_sub(1);
        let mut limit = from;
        while first > 0 {
            let (began, _, change) = &changes[first];
            if *began <= limit
                && (*began < cover_until
                    || limit.ticks_since(*began, SAMPLE_RATE) >= duration(change))
            {
                break;
            }
            limit = limit.min(*began);
            first -= 1;
        }
        let initial = changes
            .get(first)
            .filter(|(t, ..)| *t <= from)
            .map(|(_, scene, _)| scene.as_ref())
            .or(self.first.as_deref());
        let mut level = f32::from(u8::from(initial.is_some_and(shown)));
        let first_start = changes
            .get(first)
            .map_or(total, |(t, ..)| t.ticks_since(from, SAMPLE_RATE));
        if first_start > 0 && level > 0.0 {
            return true;
        }
        for (i, (began, scene, change)) in changes.iter().enumerate().skip(first) {
            let start = began.ticks_since(from, SAMPLE_RATE);
            let stop = changes
                .get(i + 1)
                .map_or(total, |(t, ..)| t.ticks_since(from, SAMPLE_RATE));
            let target = f32::from(u8::from(shown(scene)));
            let length = duration(change);
            if i == first
                || *began < cover_until
                || (change.is_cut() && target == 0.0)
                || length == 0
            {
                level = target;
            }
            let gain = |sample: i64| {
                let p = sample.saturating_sub(start).clamp(0, length) as f32 / length.max(1) as f32;
                level + p * (target - level)
            };
            let lo = start.max(0);
            let hi = stop.min(total);
            // `gain` is monotonic on `[lo, hi)`, and any pre-cut taper stays
            // strictly positive for every sample `< stop`.
            if lo < hi && (gain(lo) > 0.0 || gain(hi - 1) > 0.0) {
                return true;
            }
            level = gain(stop);
        }
        false
    }
}

struct MixPlan<F> {
    from: Time,
    scenes: Option<SceneAudio>,
    /// Sources that may legitimately stop delivering PCM (media/browser).
    sparse: HashSet<String>,
    cover: Arc<Cover>,
    /// Matches `SessionControl::stinger_audio` in `record/mod.rs`.
    stinger: Arc<super::Lock<StingerAudio>>,
    outputs: Vec<Arc<Routes<F>>>,
}

/// Each canvas owns stable routes even if a live edit means it can no
/// longer share the main mix. Keep recent plans through the mixer's cursor
/// so a visibility edit can't unmute already captured, off-air samples.
pub(super) struct ProgramAudio<F> {
    pub(super) routes: Arc<Routes<F>>,
    plans: Mutex<VecDeque<Arc<MixPlan<F>>>>,
    /// Next unmixed block timestamp (nanos) reported by `Mixer::run`, or
    /// `i64::MIN` before a mixer has started.
    mixed_until: AtomicI64,
    wake: Arc<MixWake>,
}

impl<F> Default for ProgramAudio<F> {
    fn default() -> Self {
        let wake = Arc::new(MixWake::default());
        let routes = Arc::new(Routes::default());
        routes.watch_add(&wake);
        // The first publication replaces this placeholder.
        let plan = MixPlan {
            from: Time::MAX,
            scenes: None,
            sparse: HashSet::new(),
            cover: Arc::default(),
            stinger: Arc::default(),
            outputs: vec![routes.clone()],
        };
        Self {
            routes,
            plans: Mutex::new(VecDeque::from([Arc::new(plan)])),
            mixed_until: AtomicI64::new(i64::MIN),
            wake,
        }
    }
}

impl<F: Clone> ProgramAudio<F> {
    pub(super) fn publish(
        &self,
        setup: &Setup,
        clock: Arc<SessionControl>,
        mut shared: Vec<Arc<Routes<F>>>,
        at: Time,
    ) {
        shared.push(self.routes.clone());
        for routes in &shared {
            routes.watch_add(&self.wake);
        }
        clock.watch_mix(&self.wake);
        let sparse = setup
            .sources
            .iter()
            .filter(|s| super::file::AudioTiming::new(Some(s)).sparse)
            .map(|s| s.id.clone())
            .collect();
        let plan = Arc::new(MixPlan {
            from: at,
            stinger: clock.stinger_audio.clone(),
            cover: clock.cover.clone(),
            scenes: SceneAudio::new(setup, clock),
            sparse,
            outputs: shared,
        });
        let mut plans = self.plans.lock().unwrap_or_else(|e| e.into_inner());
        while plans.back().is_some_and(|last| last.from >= at) {
            plans.pop_back();
        }
        plans.push_back(plan);
        let window = (MIX_DELAY + Duration::from_millis(20)).as_nanos() as i64;
        let fallback = Time::from_nanos(at.as_nanos().saturating_sub(window));
        let cursor = self.mixed_until.load(Ordering::Acquire);
        let cutoff = if cursor == i64::MIN {
            fallback
        } else {
            Time::from_nanos(cursor).min(fallback)
        };
        while plans.len() > 1 && (plans[1].from <= cutoff || plans.len() > MAX_PLANS) {
            plans.pop_front();
        }
        drop(plans);
        self.wake.notify();
    }

    pub(super) fn wake(&self) {
        self.wake.notify();
    }

    fn earliest_output_from(&self) -> Option<Time> {
        let plans: Vec<Arc<MixPlan<F>>> = self
            .plans
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        plans
            .iter()
            .flat_map(|plan| &plan.outputs)
            .filter_map(|routes| routes.earliest_from())
            .min()
    }

    fn earliest_stinger_start(&self) -> Option<Time> {
        self.latest().stinger.lock().earliest_start()
    }

    fn advance(&self, pts: Time) {
        self.mixed_until.store(pts.as_nanos(), Ordering::Release);
    }

    fn at(&self, pts: Time) -> Arc<MixPlan<F>> {
        let plans = self.plans.lock().unwrap_or_else(|e| e.into_inner());
        plans
            .iter()
            .rev()
            .find(|plan| plan.from <= pts)
            .unwrap_or(&plans[0])
            .clone()
    }

    fn latest(&self) -> Arc<MixPlan<F>> {
        let plans = self.plans.lock().unwrap_or_else(|e| e.into_inner());
        plans.back().expect("at least one plan").clone()
    }

    fn outputs_empty(&self) -> bool {
        let (single, many) = {
            let plans = self.plans.lock().unwrap_or_else(|e| e.into_inner());
            if plans.len() == 1 {
                (Some(plans[0].clone()), Vec::new())
            } else {
                (None, plans.iter().cloned().collect())
            }
        };
        if let Some(plan) = single {
            return plan.outputs.iter().all(|routes| routes.is_empty());
        }
        many.iter()
            .all(|plan| plan.outputs.iter().all(|routes| routes.is_empty()))
    }

    fn stinger_active(&self, pts: Time) -> bool {
        let current = self.at(pts);
        if current.stinger.lock().is_active() {
            return true;
        }
        let latest = self.latest();
        !Arc::ptr_eq(&current.stinger, &latest.stinger) && latest.stinger.lock().is_active()
    }

    /// Local monitoring gets capture chunks of varying sizes. Keep the
    /// on-air part even when the first sample of a ramp is silent.
    pub(super) fn monitor_gains(&self, id: &str, pts: Time, gains: &mut [f32]) -> bool {
        if let Some(scenes) = &self.at(pts).scenes {
            scenes.gains(id, pts, gains)
        } else {
            gains.fill(1.0);
            true
        }
    }

    pub(super) fn source_gap(&self, id: &str, until: Time, duration: Duration) {
        // A loss can span several blocks, even a whole scene. Forward
        // the original marker once if any missing sample was on air.
        let span = duration.as_nanos().min(i64::MAX as u128) as i64;
        let from = Time::from_nanos(until.as_nanos().saturating_sub(span));
        if until.ticks_since(from, SAMPLE_RATE) <= 0 {
            return;
        }
        let segments: Vec<(Arc<MixPlan<F>>, Time, Time)> = {
            let plans = self.plans.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for (i, plan) in plans.iter().enumerate() {
                let seg_from = if i == 0 { from } else { plan.from.max(from) };
                let seg_until = plans.get(i + 1).map_or(until, |next| next.from.min(until));
                if seg_from < seg_until {
                    out.push((plan.clone(), seg_from, seg_until));
                }
            }
            out
        };
        for (plan, seg_from, seg_until) in segments {
            if plan
                .scenes
                .as_ref()
                .is_none_or(|scenes| scenes.any_on_air(id, seg_from, seg_until))
            {
                for routes in &plan.outputs {
                    routes.source_gap(until, duration);
                }
                break;
            }
        }
    }
}

/// One topology edit, sent only when readers change. Track numbers are
/// stable across edits, even when the summation order changes.
pub(super) struct MixEdit {
    pub at: i64,
    /// Track, source, channel count and whether to mix it (vs sidechain).
    pub inputs: Vec<(usize, String, u32, bool)>,
}

const FADE_SAMPLES: usize = SAMPLE_RATE as usize / 200; // 5 ms

/// One source feeding the mix: its audio as stereo frames from sample
/// `start` of the session timeline.
struct Input {
    /// None while playing the buffered tail of a disconnected reader.
    track: Option<usize>,
    from: i64,
    fade_in: usize,
    id: String,
    channels: usize,
    settings: AudioSettings,
    /// Stamp shared by the queued PCM and filter state. Only microphones
    /// have a stamp, including before the first mute.
    mic_cut: Option<i64>,
    off_air: bool,
    scene_gain: Vec<f32>,
    frames: VecDeque<[f32; 2]>,
    start: i64,
    /// Its audio filters, run on its frames just before they are mixed.
    chain: AudioChain,
    /// Last observed `chain.latency()`, so off-thread plugin restarts that
    /// change latency reset `fed` even without a setup revision bump.
    last_latency: usize,
    /// The next session sample its filters take, ahead of the block being
    /// mixed by their latency; `None` to start afresh.
    fed: Option<i64>,
    /// Exclusive end of session samples in `frames` that have already been
    /// filtered in place (may run ahead of the current mix block when another
    /// input's latency-bearing filter reads this input as a sidechain).
    filtered_until: Option<i64>,
    /// When a packet last arrived (or when this input joined), used to
    /// skip idle sparse inputs during stop drain.
    last_seen: Option<Time>,
    /// Heard in the mix; otherwise only by other inputs' sidechains.
    mixed: bool,
}

impl Input {
    fn new(track: usize, id: String, channels: u32, settings: AudioSettings, mixed: bool) -> Self {
        Self {
            track: Some(track),
            from: i64::MIN,
            fade_in: 0,
            id,
            channels: channels as usize,
            settings,
            mic_cut: None,
            off_air: false,
            scene_gain: Vec::new(),
            frames: VecDeque::new(),
            start: 0,
            chain: AudioChain::new((channels as usize).clamp(1, 2)),
            last_latency: 0,
            fed: None,
            filtered_until: None,
            last_seen: None,
            mixed,
        }
    }

    /// The frame at session sample `at`, if it has one.
    fn frame(&self, at: i64) -> Option<&[f32; 2]> {
        let index = usize::try_from(at.checked_sub(self.start)?).ok()?;
        self.frames.get(index)
    }

    fn frame_mut(&mut self, at: i64) -> Option<&mut [f32; 2]> {
        let index = usize::try_from(at.checked_sub(self.start)?).ok()?;
        self.frames.get_mut(index)
    }

    /// Its `count` frames from `at` as stereo samples, as a sidechain
    /// hears it (silence where it has none): `None` while it is muted.
    fn sound(&self, at: i64, count: usize) -> Option<Vec<f32>> {
        if self.off_air || self.settings.muted {
            return None;
        }
        let mut sound = Vec::with_capacity(count * 2);
        for t in at..at + count as i64 {
            sound.extend_from_slice(self.frame(t).unwrap_or(&[0.0, 0.0]));
        }
        Some(sound)
    }

    /// Run its filters, in place, over session samples `at..target_end`
    /// (skipping any prefix already filtered ahead for a downstream
    /// sidechain). A chain that delays the sound (noise suppression, VST3) is
    /// fed that much further ahead, so what comes out lands where it was
    /// captured, and each sidechain link receives `key(id, from - prefix, len)`
    /// aligned to the exact frames entering that link. A muted input is
    /// skipped and starts afresh when unmuted.
    fn filter_until(&mut self, at: i64, target_end: i64, key: &SidechainKey<'_>) {
        if self.chain.is_empty() || self.off_air || self.settings.muted {
            self.fed = None;
            return;
        }
        let start = self.filtered_until.map_or(at, |until| until.max(at));
        if target_end <= start {
            return;
        }
        self.chain.poll();
        let current_latency = self.chain.latency();
        if current_latency != self.last_latency {
            self.last_latency = current_latency;
            self.fed = None;
        }
        let latency = current_latency as i64;
        let end = target_end + latency;
        let fed = self.fed.filter(|fed| (start..=end).contains(fed));
        if fed.is_none() {
            // Starting afresh (first, after a gap or a mute).
            self.chain.reset();
        }
        let from = fed.unwrap_or(start);
        let len = (end - from) as usize;
        let channels = self.channels.clamp(1, 2);
        let mut samples = vec![0.0; len * channels];
        for (k, frame) in samples.chunks_exact_mut(channels).enumerate() {
            if let Some(stereo) = self.frame(from + k as i64) {
                frame.copy_from_slice(&stereo[..channels]);
            }
        }
        self.chain.process_aligned(&mut samples, &|id, prefix| {
            key(id, from - prefix as i64, len)
        });
        for (k, frame) in samples.chunks_exact(channels).enumerate() {
            let t = from + k as i64 - latency;
            if t >= start
                && let Some(stereo) = self.frame_mut(t)
            {
                *stereo = [
                    clean_filtered_sample(frame[0]),
                    clean_filtered_sample(frame[channels - 1]),
                ];
            }
        }
        self.filtered_until = Some(target_end);
        let after_latency = self.chain.latency();
        if after_latency != current_latency {
            self.last_latency = after_latency;
            self.fed = None;
        } else {
            self.fed = Some(end);
        }
    }

    /// Discard queued speech before adding new PCM: an earlier positive
    /// offset can otherwise also make fresh samples look like overlaps.
    fn sync_cut(&mut self, cut: Option<i64>) {
        if self.mic_cut != cut {
            if self.mic_cut.is_some() {
                self.frames.clear();
                self.fed = None;
                self.filtered_until = None;
                self.chain.clear_history();
            }
            self.mic_cut = cut;
        }
    }

    fn push_raw(&mut self, samples: &[f32], at: i64, cut: Option<i64>) {
        // A stale packet can still be waiting in the reader channel.
        if let (Some(old), Some(current)) = (cut, self.mic_cut)
            && old < current
        {
            return;
        }
        self.sync_cut(cut);
        self.push(samples, at);
    }

    /// Add a chunk captured at session sample `at`, keeping the input
    /// continuous: small timestamp jitter is ignored, gaps become silence
    /// (capped at [`MAX_INPUT_FRAMES`]), overlaps are trimmed.
    fn push(&mut self, samples: &[f32], at: i64) {
        let channels = self.channels.max(1);
        // A file or synthetic source may deliver a packet from before it
        // joined or before an already-released block. Never add that
        // pre-roll to the delayed mix or rewind `start`.
        let skip = usize::try_from(self.from.saturating_sub(at).max(0)).unwrap_or(usize::MAX);
        let total = samples.len() / channels;
        if skip >= total {
            return;
        }
        let mut samples = &samples[skip * channels..total * channels];
        let mut at = at.saturating_add(skip as i64);
        let mut count = samples.len() / channels;
        if count > MAX_INPUT_FRAMES {
            let trim = count - MAX_INPUT_FRAMES;
            samples = &samples[trim * channels..];
            at = at.saturating_add(trim as i64);
            count = MAX_INPUT_FRAMES;
        }
        let stereo = samples.chunks_exact(channels).map(|frame| match frame {
            [mono] => {
                let s = clean_source_sample(*mono);
                [s, s]
            }
            [left, right, ..] => [clean_source_sample(*left), clean_source_sample(*right)],
            [] => [0.0, 0.0],
        });
        let next = self.start.saturating_add(self.frames.len() as i64);
        if self.frames.is_empty() {
            if self.filtered_until.is_some_and(|until| at < until) {
                self.filtered_until = Some(at);
                self.fed = None;
            }
            self.start = at;
            self.frames.extend(stereo);
            return;
        }
        // If a late packet fills slots that were still absent during an
        // earlier sidechain lookahead filter pass, filter those new frames
        // when their block is mixed instead of leaving them raw.
        if self.filtered_until.is_some_and(|until| next < until) {
            self.filtered_until = Some(next);
            self.fed = None;
        }
        let diff = at.saturating_sub(next);
        if diff > AUDIO_JITTER {
            let gap = usize::try_from(diff).unwrap_or(usize::MAX);
            if gap.saturating_add(count) >= MAX_INPUT_FRAMES {
                self.frames.clear();
                self.start = at;
                self.fed = None;
                self.filtered_until = None;
                self.frames.extend(stereo);
                return;
            }
            let room = MAX_INPUT_FRAMES - gap - count;
            if self.frames.len() > room {
                let excess = self.frames.len() - room;
                self.frames.drain(..excess);
                self.start = self.start.saturating_add(excess as i64);
            }
            self.frames.extend(std::iter::repeat_n([0.0, 0.0], gap));
            self.frames.extend(stereo);
        } else if diff < -AUDIO_JITTER {
            let overlap = usize::try_from(next.saturating_sub(at)).unwrap_or(usize::MAX);
            self.frames.extend(stereo.skip(overlap));
        } else {
            self.frames.extend(stereo);
        }
        if self.frames.len() > MAX_INPUT_FRAMES {
            let excess = self.frames.len() - MAX_INPUT_FRAMES;
            self.frames.drain(..excess);
            self.start = self.start.saturating_add(excess as i64);
        }
        if self.fed.is_some_and(|fed| fed < self.start) {
            self.fed = None;
        }
        if self.filtered_until.is_some_and(|until| until < self.start) {
            self.filtered_until = None;
        }
    }

    /// Drop frames before session sample `at` and prevent later backward
    /// timestamps from rewinding `start`.
    fn release(&mut self, at: i64) {
        self.from = self.from.max(at);
        let old = at
            .saturating_sub(self.start)
            .clamp(0, self.frames.len() as i64) as usize;
        self.frames.drain(..old);
        self.start = self.start.saturating_add(old as i64);
        if self.frames.is_empty() {
            self.start = self.start.max(at);
        }
        if self.frames.capacity() > MAX_INPUT_FRAMES / 2
            && self.frames.len() <= MAX_INPUT_FRAMES / 8
        {
            self.frames.shrink_to(SAMPLE_RATE as usize);
        }
    }
}

/// Which inputs the monitor mix must wait for: those its output depends
/// on. That's every unmuted input heard in the program, and every unmuted
/// input one of those (or of these, in turn) hears through a sidechain of
/// its filters. A muted input is neither mixed, filtered nor heard by a
/// sidechain, and the rest only feed sound that is thrown away.
fn monitor_waits_for(inputs: &[Input]) -> Vec<bool> {
    let mut waits: Vec<bool> = inputs
        .iter()
        .map(|input| {
            !input.off_air && !input.settings.muted && input.mixed && input.settings.in_program()
        })
        .collect();
    let mut changed = true;
    while changed {
        changed = false;
        for (i, input) in inputs.iter().enumerate() {
            if !waits[i] {
                continue;
            }
            for id in input.chain.sidechains() {
                for (j, key) in inputs.iter().enumerate() {
                    if key.id == id && !key.off_air && !key.settings.muted && !waits[j] {
                        waits[j] = true;
                        changed = true;
                    }
                }
            }
        }
    }
    waits
}

/// Lookup for a sidechain source's stereo frames `(id, from_sample, len)`.
type SidechainKey<'a> = dyn Fn(&str, i64, usize) -> Option<Vec<f32>> + 'a;

/// Maximum extra lookahead propagated to a sidechain source (1 s at 48 kHz),
/// keeping total buffered audio well within [`MAX_INPUT_FRAMES`].
const MAX_SIDECHAIN_AHEAD: usize = SAMPLE_RATE as usize;

/// Resolve a sidechain source id to its input index, preferring a live
/// (`track.is_some()`) input over a draining copy being removed.
fn sidechain_index(inputs: &[Input], id: &str) -> Option<usize> {
    inputs
        .iter()
        .position(|other| other.track.is_some() && other.id == id)
        .or_else(|| inputs.iter().position(|other| other.id == id))
}

/// Topological filter order (sidechain sources before listeners; cycles broken
/// deterministically) and, for each input, how many frames past `at + count`
/// it must be filtered ahead so downstream latency-bearing sidechain filters
/// receive post-filter, time-aligned key audio.
fn filter_order_and_ahead(inputs: &[Input]) -> (Vec<usize>, Vec<usize>) {
    let n = inputs.len();
    let mut done = vec![false; n];
    let mut order = Vec::with_capacity(n);
    let mut pos = vec![0usize; n];
    while let Some(i) = (0..n)
        .find(|&i| {
            !done[i]
                && inputs[i]
                    .chain
                    .sidechains()
                    .all(|id| sidechain_index(inputs, id).is_none_or(|j| done[j] || j == i))
        })
        .or_else(|| done.iter().position(|done| !done))
    {
        done[i] = true;
        pos[i] = order.len();
        order.push(i);
    }
    let mut ahead = vec![0usize; n];
    for &i in order.iter().rev() {
        let input = &inputs[i];
        if input.off_air || input.settings.muted || input.chain.is_empty() {
            continue;
        }
        for (id, link_ahead) in input.chain.sidechain_ahead() {
            if let Some(j) = sidechain_index(inputs, id)
                && j != i
                && pos[j] < pos[i]
            {
                let want = ahead[i].saturating_add(link_ahead).min(MAX_SIDECHAIN_AHEAD);
                ahead[j] = ahead[j].max(want);
            }
        }
    }
    (order, ahead)
}

/// Total raw frames past `until` each input needs before a block ending at
/// `until` can be filtered (its own chain latency plus any downstream
/// sidechain lookahead).
fn input_needed_ahead(inputs: &[Input]) -> Vec<i64> {
    let (_, ahead) = filter_order_and_ahead(inputs);
    inputs
        .iter()
        .zip(ahead)
        .map(|(input, extra)| extra.saturating_add(input.chain.latency()) as i64)
        .collect()
}

/// A block mixed ahead of live delivery while draining a stopping recording,
/// held until `due` for concurrent live taps (streams/replay).
struct PendingBlock<F> {
    due: Time,
    pts: Time,
    cover: u64,
    mute_stamp: i64,
    /// True when `gate` already excluded every microphone from `samples`,
    /// so a still-active cover must not silence non-mic audio (e.g. BRB
    /// music).
    mics_muted: bool,
    samples: Arc<[f32]>,
    vod: Option<Arc<[f32]>>,
    outputs: Arc<Routes<F>>,
}

fn deliver_pending<F: Clone>(
    pending: &mut VecDeque<PendingBlock<F>>,
    now: Time,
    control: Option<&SessionControl>,
) {
    // Mixed ahead of its delivery, so a cover may have muted the
    // microphones since (including across a quick on/off). They can't be
    // taken out of a mix again, while blocks already mixed with mics
    // excluded keep their non-mic audio.
    while pending.front().is_some_and(|block| block.due <= now) {
        let mut block = pending.pop_front().expect("checked");
        if !block.mics_muted
            && control.is_some_and(|control| {
                control.cover.last_mute() != block.mute_stamp || control.cover.mutes(block.pts)
            })
        {
            block.samples = vec![0.0; block.samples.len()].into();
            block.vod = block.vod.map(|_| block.samples.clone());
        }
        block.outputs.audio_to(
            &block.samples,
            block.vod.as_ref(),
            block.pts,
            Some(false),
            block.cover,
            None,
        );
    }
}

pub(super) struct Mixer<F> {
    inputs: Vec<Input>,
    program: Arc<ProgramAudio<F>>,
    /// How balance pans the inputs.
    law: PanLaw,
    /// Audio from the inputs, tagged with the reader's track.
    packets: Receiver<Packet<F>>,
    meter: Arc<StereoMeter>,
    /// Every source's audio filters, and the revision the inputs have.
    filters: Option<(Arc<LiveAudioFilters>, Option<u64>)>,
    /// Role reported to plugin filters (`"mix"` or `"monitor"`).
    runs_in: &'static str,
    /// `true` for the main program mixer (shares primary VST3 helpers that
    /// own native editor windows and parameter RPCs).
    primary: bool,
    /// Optional non-blocking wake into `packets` for active `recv_timeout`.
    nudge: Option<Nudge>,
}

impl<F: Clone> Mixer<F> {
    /// A mix of the sources `inputs` (id, channels, settings), panned by
    /// `law`, receiving their audio on `packets`.
    pub(super) fn new(
        inputs: Vec<(String, u32, AudioSettings)>,
        law: PanLaw,
        packets: Receiver<Packet<F>>,
        meter: Arc<StereoMeter>,
        program: Arc<ProgramAudio<F>>,
    ) -> Self {
        Self {
            program,
            inputs: inputs
                .into_iter()
                .enumerate()
                .map(|(track, (id, channels, settings))| {
                    Input::new(track, id, channels, settings, true)
                })
                .collect(),
            law,
            packets,
            meter,
            filters: None,
            runs_in: "mix",
            primary: true,
            nudge: None,
        }
    }

    /// Mark whether this mixer is the main program canvas (call before
    /// [`Mixer::set_filters`] so extra canvases and monitors open separate
    /// headless VST3 helpers instead of contending for the primary one).
    pub(super) fn set_primary(&mut self, primary: bool) {
        self.primary = primary;
    }

    /// Register a non-blocking wake sender so `stop_at` and `mix_drain_until`
    /// interrupt an active `packets.recv_timeout` immediately.
    pub(super) fn set_nudge(&mut self, tx: SyncSender<Packet<F>>)
    where
        F: Send + 'static,
    {
        self.nudge = Some(Arc::new(move || {
            let _ = tx.try_send(Packet::Skipped { pts: Time::MAX });
        }));
    }

    /// Also take source `id`'s audio, only for other inputs' sidechains
    /// (it isn't mixed). Returns its track.
    pub(super) fn add_key(&mut self, id: String, channels: u32, settings: AudioSettings) -> usize {
        self.inputs
            .push(Input::new(self.inputs.len(), id, channels, settings, false));
        self.inputs.len() - 1
    }

    /// Keep the same jitter buffers, DSP history and sample cursor for
    /// continuing readers. Only the retiring reader loses its route.
    fn edit_inputs(&mut self, edit: MixEdit, now: Option<Time>) {
        let mut old = std::mem::take(&mut self.inputs);
        for (track, id, channels, mixed) in edit.inputs {
            let input = if let Some(i) = old.iter().position(|input| input.track == Some(track)) {
                old.swap_remove(i)
            } else {
                let mut input = Input::new(track, id, channels, AudioSettings::default(), mixed);
                input.from = edit.at;
                input.fade_in = FADE_SAMPLES;
                input.last_seen = now;
                input
            };
            self.inputs.push(input);
        }
        for mut input in old {
            input.track = None;
            input
                .frames
                .truncate(edit.at.saturating_sub(input.start).max(0) as usize);
            if input.mixed && !input.frames.is_empty() {
                self.inputs.push(input);
            }
        }
        if let Some((_, revision)) = &mut self.filters {
            *revision = None; // New inputs also need the current filter definitions.
        }
    }

    /// Run the inputs' audio filters, taken from `filters` whenever they
    /// change.
    pub(super) fn set_filters(&mut self, filters: Arc<LiveAudioFilters>) {
        self.filters = Some((filters, None));
        self.update_filters();
    }

    fn update_filters(&mut self) {
        let Some((live, revision)) = &mut self.filters else {
            return;
        };
        let current = live.revision();
        if *revision == Some(current) {
            return;
        }
        *revision = Some(current);
        for input in self.inputs.iter_mut().filter(|input| input.track.is_some()) {
            let latency = input.chain.latency();
            input
                .chain
                .set_place(live.place(&input.id, self.runs_in, self.primary));
            let prime = input.chain.update(&live.of(&input.id));
            let next = input.chain.latency();
            input.last_latency = next;
            if prime || next != latency {
                input.fed = None;
            }
        }
    }

    /// Extra canvases use a `peak_only` meter; when following main they
    /// share `control.stinger_audio` and must not consume or cancel it.
    fn owns_stinger(&self, plan: &MixPlan<F>, control: Option<&SessionControl>) -> bool {
        self.meter.peak_only.is_none()
            || control.is_none_or(|control| !Arc::ptr_eq(&plan.stinger, &control.stinger_audio))
    }

    fn refresh_off_air(&mut self, plan: &MixPlan<F>, pts: Time, mutes_pts: bool) {
        for input in &mut self.inputs {
            input.scene_gain.clear();
            let heard = plan.scenes.as_ref().is_none_or(|scenes| {
                input.scene_gain.resize(AUDIO_CHUNK as usize, 0.0);
                scenes.gains(&input.id, pts, &mut input.scene_gain)
            });
            input.off_air = !heard || (input.mic_cut.is_some() && mutes_pts);
        }
    }

    /// Returns `(cover_generation, mute_stamp, mics_muted)`.
    fn gate(&mut self, pts: Time, consume_stinger: bool) -> (u64, i64, bool) {
        let plan = self.program.at(pts);
        // Stamp before any gate read: a racing Cover invalidates this block.
        let generation = plan.cover.times();
        // Check the original capture stamp even after a complete On/Off
        // between blocks. Offsets can change after capture.
        let cut = plan.cover.last_mute();
        let mutes_pts = plan.cover.mutes(pts);
        for input in &mut self.inputs {
            if input.mic_cut.is_some() {
                input.sync_cut(Some(cut));
            }
        }
        self.refresh_off_air(&plan, pts, mutes_pts);
        if consume_stinger && plan.cover.covers(pts) {
            // Cancel only transitions that began before the cover was
            // lifted; a post-cover stinger queued ahead stays intact.
            plan.stinger.lock().cancel_before(plan.cover.until());
        }
        (generation, cut, mutes_pts)
    }

    fn skip_to(&mut self, epoch: Time, out: &mut i64, target: i64, block: i64) {
        if target < out.saturating_add(block) {
            return;
        }
        // Keep the `from mod AUDIO_CHUNK` phase that extra canvases align to.
        *out += (target - *out) / block * block;
        for input in &mut self.inputs {
            input.release(*out);
            input.fed = None;
        }
        self.inputs
            .retain(|input| input.track.is_some() || !input.frames.is_empty());
        self.program
            .advance(epoch.add_ticks(*out as u64, SAMPLE_RATE));
    }
    /// Mix from session sample `from` until the session ends.
    pub(super) fn run<P: Platform>(
        &mut self,
        platform: &P,
        shared: &Shared,
        from: i64,
        control: Option<&SessionControl>,
        edits: Receiver<MixEdit>,
    ) {
        struct ClearNudge<'a>(&'a MixWake, Option<u64>);
        impl Drop for ClearNudge<'_> {
            fn drop(&mut self) {
                if let Some(token) = self.1 {
                    self.0.clear_nudge(token);
                }
            }
        }
        let wake = self.program.wake.clone();
        let _clear_nudge = ClearNudge(&wake, self.nudge.clone().map(|n| wake.set_nudge(n)));
        shared.watch_mix(&wake);
        if let Some(control) = control {
            control.watch_mix(&wake);
        }
        let epoch = shared.epoch;
        let block = AUDIO_CHUNK as i64;
        // The next session sample to mix.
        let mut out: i64 = from;
        self.program
            .advance(epoch.add_ticks(out as u64, SAMPLE_RATE));
        // Stop may compute at most MIX_DELAY of audio ahead of live delivery.
        // Only recordings get that tail early; a concurrent stream must not
        // receive a burst when another output stops. Keep the same PTS/order.
        let mut pending: VecDeque<PendingBlock<F>> = VecDeque::new();
        let mut was_idle = false;
        let mut lookahead_wait_until: Option<Time> = None;
        let is_draining = |end: Time, out: i64| {
            end != Time::MAX
                || control.is_some_and(|control| {
                    // Include the block straddling the final video boundary;
                    // the writer trims its excess samples.
                    epoch.add_ticks(out as u64, SAMPLE_RATE).as_nanos()
                        < control.mix_drain_until.load(Ordering::Acquire)
                })
        };
        let ready_sample = |now: Time, last: i64| {
            let ready_until =
                Time::from_nanos(now.as_nanos().saturating_sub(MIX_DELAY.as_nanos() as i64));
            ready_until.ticks_since(epoch, SAMPLE_RATE).min(last)
        };
        loop {
            let wake_seq = wake.snapshot();
            let end = shared.end();
            let last = if end == Time::MAX {
                i64::MAX
            } else {
                end.ticks_since(epoch, SAMPLE_RATE)
            };
            let before = platform.now();
            if !pending.is_empty() {
                deliver_pending(&mut pending, before, control);
            }
            while let Ok(edit) = edits.try_recv() {
                self.edit_inputs(edit, Some(before));
            }
            let outputs_empty = self.program.outputs_empty();
            let pending_empty = pending.iter().all(|b| b.outputs.is_empty());
            if pending_empty && (out >= last || (end != Time::MAX && outputs_empty)) {
                break;
            }
            let out_pts = epoch.add_ticks(out as u64, SAMPLE_RATE);
            let stinger_active = self.program.stinger_active(out_pts);
            let idle = self.inputs.is_empty()
                && pending.is_empty()
                && outputs_empty
                && !stinger_active
                && end == Time::MAX;
            let mut slept_idle = false;
            let received = if idle {
                self.skip_to(epoch, &mut out, ready_sample(before, last), block);
                if !was_idle {
                    // Clear any stale non-silent program meter reading once.
                    self.meter.add(&[0.0; 2]);
                    was_idle = true;
                }
                match self.packets.try_recv() {
                    Ok(packet) => Ok(packet),
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => {
                        wake.wait_since(wake_seq);
                        slept_idle = true;
                        Err(RecvTimeoutError::Timeout)
                    }
                }
            } else {
                was_idle = false;
                let mut wait = ACTIVE_WAIT_CAP;
                if out < last {
                    let count = block.min(last - out);
                    let due = epoch.add_ticks((out + count) as u64, SAMPLE_RATE);
                    let draining = is_draining(end, out);
                    let deadline = if draining && before < due {
                        due
                    } else {
                        let base = due + MIX_DELAY;
                        lookahead_wait_until.map_or(base, |extra| base.max(extra))
                    };
                    wait = wait.min(deadline.saturating_since(before));
                    if draining && before >= due && stinger_active {
                        wait = wait.min(STINGER_DRAIN_WAIT);
                    }
                }
                if let Some(front) = pending.front() {
                    wait = wait.min(front.due.saturating_since(before));
                }
                if wait.is_zero() {
                    try_recv_as_timeout(&self.packets)
                } else {
                    wake.in_recv.store(true, Ordering::SeqCst);
                    let res = if wake.snapshot() != wake_seq {
                        try_recv_as_timeout(&self.packets)
                    } else {
                        self.packets.recv_timeout(wait)
                    };
                    wake.in_recv.store(false, Ordering::SeqCst);
                    if matches!(res, Err(RecvTimeoutError::Disconnected)) {
                        // Every source has stopped: wait until the next deadline or wake.
                        wake.wait_timeout_since(wake_seq, wait);
                    }
                    res
                }
            };
            // After a stall, several blocks can already be due. Collect the
            // queued PCM before rendering any of them, or the second block
            // onward can be silence even though its samples arrived in time.
            // Bound the drain and only catch up to this instant: new arrivals
            // get another turn before we render later blocks.
            let now = platform.now();
            let mut first = received.ok();
            let mut earliest_edit: Option<i64> = None;
            for _ in 0..super::MIX_QUEUE_DEPTH {
                let packet = first.take().or_else(|| self.packets.try_recv().ok());
                // A new reader is connected only after its edit was sent.
                // Check after each receive so its first packet finds its track.
                while let Ok(edit) = edits.try_recv() {
                    earliest_edit = Some(earliest_edit.map_or(edit.at, |cur| cur.min(edit.at)));
                    self.edit_inputs(edit, Some(now));
                }
                let Some(packet) = packet else { break };
                if let Packet::Audio {
                    track,
                    samples,
                    pts,
                    mic_cut,
                    ..
                } = packet
                    && pts.saturating_since(now) <= MAX_FUTURE_PTS
                    && let Some(input) = self.inputs.iter_mut().find(|i| i.track == Some(track))
                {
                    input.push_raw(&samples, pts.ticks_since(epoch, SAMPLE_RATE), mic_cut);
                    input.last_seen = Some(now);
                }
            }
            let end = shared.end();
            let last = if end == Time::MAX {
                i64::MAX
            } else {
                end.ticks_since(epoch, SAMPLE_RATE)
            };
            let outputs_empty = self.program.outputs_empty();
            if outputs_empty && pending.is_empty() {
                if end != Time::MAX {
                    break;
                }
                let target = ready_sample(now, last);
                let out_pts = epoch.add_ticks(out as u64, SAMPLE_RATE);
                if self.inputs.is_empty() && !self.program.stinger_active(out_pts) {
                    self.skip_to(epoch, &mut out, target, block);
                    continue;
                }
                if !slept_idle && target.saturating_sub(out) > MAX_INPUT_FRAMES as i64 {
                    self.skip_to(epoch, &mut out, target, block);
                }
            }
            if slept_idle {
                // Jump past an arbitrarily long idle park in O(1) instead of
                // synthesizing silent blocks for the whole idle span, while
                // preserving up to MAX_INPUT_FRAMES if wakeup was delayed past
                // a newly attached output, edit, input packet, or stinger.
                let latest = ready_sample(now, last);
                let floor = latest.saturating_sub(MAX_INPUT_FRAMES as i64);
                let mut target = latest;
                if let Some(at) = earliest_edit {
                    target = target.min(at.max(floor));
                }
                for input in &self.inputs {
                    if !input.frames.is_empty() {
                        target = target.min(input.start.max(floor));
                    }
                }
                if let Some(from) = self.program.earliest_output_from() {
                    target = target.min(from.ticks_since(epoch, SAMPLE_RATE).max(floor));
                }
                if let Some(began) = self.program.earliest_stinger_start() {
                    target = target.min(began.ticks_since(epoch, SAMPLE_RATE).max(floor));
                }
                self.skip_to(epoch, &mut out, target, block);
            }
            if let Some(control) = control {
                self.law = control.pan_law();
                for input in self.inputs.iter_mut().filter(|input| input.track.is_some()) {
                    if let Some(settings) = control.audio_settings(&input.id) {
                        input.settings = settings;
                    }
                }
            }
            self.update_filters();
            for input in &mut self.inputs {
                if !input.chain.is_empty() && !input.settings.muted {
                    input.chain.poll();
                }
            }
            lookahead_wait_until = None;
            let mut advanced = false;
            while out < last {
                let count = block.min(last - out) as usize;
                let until = out + count as i64;
                let due = epoch.add_ticks(until as u64, SAMPLE_RATE);
                let pts = epoch.add_ticks(out as u64, SAMPLE_RATE);
                let plan = self.program.at(pts);
                // Flush older live blocks before publishing any newer one,
                // including after a scheduler stall while receiving input.
                deliver_pending(&mut pending, now, control);
                if now < due + MIX_DELAY {
                    let draining = is_draining(end, out);
                    // Never generate future audio or discard missing input
                    // to finish sooner. Skip unheard, muted, and idle sparse
                    // inputs, and allow empty (stinger-only) mixes through.
                    let ready = draining && now >= due && {
                        self.refresh_off_air(&plan, pts, plan.cover.mutes(pts));
                        let waits = monitor_waits_for(&self.inputs);
                        let needed_ahead = input_needed_ahead(&self.inputs);
                        self.inputs.iter().zip(&waits).zip(&needed_ahead).all(
                            |((input, &wait), &ahead)| {
                                let needed = until.saturating_add(ahead).min(last);
                                !wait
                                    || input.track.is_none()
                                    || input.start.saturating_add(input.frames.len() as i64)
                                        >= needed
                                    || (plan.sparse.contains(&input.id)
                                        && input.frames.is_empty()
                                        && input.last_seen.is_none_or(|seen| {
                                            now.saturating_since(seen) > MIX_DELAY
                                        }))
                            },
                        ) && plan.stinger.lock().ready(pts, due, plan.cover.until())
                    };
                    if !ready {
                        break;
                    }
                } else if self.inputs.iter().any(|input| input.chain.latency() > 0) {
                    // High-latency filters (for example, a linear-phase VST3
                    // plugin above ~160 ms) need future samples that are not
                    // captured yet at `due + MIX_DELAY`. Wait for those
                    // samples (plus `MONITOR_DELAY` capture slack) without
                    // delaying normal chains whose lookahead already fits in
                    // `MIX_DELAY`, and never wait past `last` when stopping.
                    self.refresh_off_air(&plan, pts, plan.cover.mutes(pts));
                    let waits = monitor_waits_for(&self.inputs);
                    let needed_ahead = input_needed_ahead(&self.inputs);
                    let mut hold_until: Option<Time> = None;
                    for ((input, &wait), &ahead) in
                        self.inputs.iter().zip(&waits).zip(&needed_ahead)
                    {
                        if !wait || input.track.is_none() || ahead == 0 {
                            continue;
                        }
                        if plan.sparse.contains(&input.id)
                            && input.frames.is_empty()
                            && input
                                .last_seen
                                .is_none_or(|seen| now.saturating_since(seen) > MIX_DELAY)
                        {
                            continue;
                        }
                        let needed = until.saturating_add(ahead).min(last);
                        if input.start.saturating_add(input.frames.len() as i64) >= needed {
                            continue;
                        }
                        let limit =
                            epoch.add_ticks(needed.max(0) as u64, SAMPLE_RATE) + MONITOR_DELAY;
                        if now < limit {
                            hold_until = Some(hold_until.map_or(limit, |cur| cur.min(limit)));
                        }
                    }
                    if let Some(limit) = hold_until {
                        lookahead_wait_until = Some(limit);
                        break;
                    }
                }
                let consume = self.owns_stinger(&plan, control);
                let (cover, mute_stamp, mics_muted) = self.gate(pts, consume);
                let want_vod = control.is_some_and(|c| c.vod_outputs.load(Ordering::Acquire) != 0);
                let (mut samples, mut vod) = self.mix_tracks(out, count, want_vod);
                let not_before = plan.cover.until();
                {
                    let mut stinger = plan.stinger.lock();
                    if let Some(vod) = &mut vod {
                        stinger.mix_since(pts, vod, false, not_before);
                    }
                    stinger.mix_since(pts, &mut samples, consume, not_before);
                }
                // Meter before clamping so clipping above 0 dBFS stays visible.
                self.meter.add(&samples);
                clamp_output(&mut samples);
                if let Some(vod) = &mut vod {
                    clamp_output(vod);
                }
                let samples: Arc<[f32]> = samples.into();
                // Only a mixer that evaluated exclusions can declare these
                // identical. A late subscriber must never reuse queued live
                // PCM from before it requested an alternate mix.
                let vod = want_vod.then(|| vod.map_or_else(|| samples.clone(), Arc::from));
                for outputs in &plan.outputs {
                    if now < due + MIX_DELAY {
                        if outputs.audio_recordings(&samples, pts) {
                            pending.push_back(PendingBlock {
                                due: due + MIX_DELAY,
                                pts,
                                cover,
                                mute_stamp,
                                mics_muted,
                                samples: samples.clone(),
                                vod: vod.clone(),
                                outputs: outputs.clone(),
                            });
                        }
                    } else {
                        outputs.audio_to(&samples, vod.as_ref(), pts, None, cover, None);
                    }
                }
                out += count as i64;
                advanced = true;
            }
            if advanced {
                self.program
                    .advance(epoch.add_ticks(out as u64, SAMPLE_RATE));
            }
        }
    }

    /// Mix a low-latency copy of the program for live monitoring (WHEP)
    /// from session sample `from`, sending each 10 ms block to `output` as
    /// track 0's audio, until `alive` says to stop or `output` is closed.
    /// A full output skips only this monitor's block. Never used for recordings:
    /// run it on its own `Mixer`, with
    /// its own inputs, filters and meter, so it can't change their mix.
    ///
    /// A block goes out as soon as it is due and every input it depends on
    /// (sidechains and filter lookahead included) has arrived; a late one
    /// gets [`MONITOR_DELAY`] of capture slack in addition to that input's
    /// filter lookahead before missing input becomes silence.
    /// The recording mix retains its separate [`MIX_DELAY`]. Never waits on `output`.
    pub(super) fn run_monitor<P: Platform>(
        &mut self,
        platform: &P,
        epoch: Time,
        from: i64,
        control: &SessionControl,
        output: SyncSender<Packet<F>>,
        mut alive: impl FnMut() -> bool,
    ) {
        if self.runs_in != "monitor" || self.primary {
            self.runs_in = "monitor";
            self.primary = false;
            if let Some((_, revision)) = &mut self.filters {
                *revision = None;
            }
            self.update_filters();
        }
        // The next session sample to mix.
        let mut out = from;
        while alive() {
            let received = self.packets.recv_timeout(Duration::from_millis(5));
            if matches!(received, Err(RecvTimeoutError::Disconnected)) {
                // Every source has stopped: mix silence until told to stop.
                std::thread::sleep(Duration::from_millis(5));
            }
            let now = platform.now();
            self.drain_monitor_packets(received.ok(), epoch, now);
            self.law = control.pan_law();
            for input in &mut self.inputs {
                if let Some(settings) = control.audio_settings(&input.id) {
                    input.settings = settings;
                }
            }
            self.update_filters();
            if !self.monitor_due(now, epoch, &mut out, &output) {
                break;
            }
        }
    }

    fn drain_monitor_packets(&mut self, mut first: Option<Packet<F>>, epoch: Time, now: Time) {
        for _ in 0..super::MIX_QUEUE_DEPTH {
            let Some(packet) = first.take().or_else(|| self.packets.try_recv().ok()) else {
                break;
            };
            if let Packet::Audio {
                track,
                samples,
                pts,
                mic_cut,
                ..
            } = packet
                && pts.saturating_since(now) <= MAX_FUTURE_PTS
                && let Some(input) = self.inputs.iter_mut().find(|i| i.track == Some(track))
            {
                input.push_raw(&samples, pts.ticks_since(epoch, SAMPLE_RATE), mic_cut);
                input.last_seen = Some(now);
            }
        }
    }

    /// Mix and send the monitor's blocks from session sample `out` that
    /// are ready at `now` (see [`Mixer::run_monitor`]), advancing `out`.
    /// False once `output` is closed; full queues lose monitor audio only.
    fn monitor_due(
        &mut self,
        now: Time,
        epoch: Time,
        out: &mut i64,
        output: &SyncSender<Packet<F>>,
    ) -> bool {
        let block = AUDIO_CHUNK as i64;
        let first = *out;
        let mut cover = self
            .gate(epoch.add_ticks(first as u64, SAMPLE_RATE), false)
            .0;
        for input in &mut self.inputs {
            if !input.chain.is_empty() && !input.settings.muted {
                input.chain.poll();
            }
        }
        let mut waits = monitor_waits_for(&self.inputs);
        let mut needed_ahead = input_needed_ahead(&self.inputs);
        let lookahead = needed_ahead
            .iter()
            .zip(&waits)
            .filter(|(_, waits)| **waits)
            .map(|(&ahead, _)| ahead)
            .max()
            .unwrap_or(0);
        // After a stall of more than MONITOR_DELAY past the late-input
        // allowance AND required lookahead, skip ahead. Normal filter latency
        // is not a stall and must not discard otherwise timely capture.
        let behind = now.ticks_since(epoch, SAMPLE_RATE) - MONITOR_DELAY_SAMPLES - lookahead;
        if *out < behind - MONITOR_DELAY_SAMPLES {
            *out += (behind - *out) / block * block;
            for input in &mut self.inputs {
                input.release(*out);
            }
        }
        for _ in 0..MONITOR_BURST {
            let until = *out + block;
            let due = epoch.add_ticks(until as u64, SAMPLE_RATE);
            // Never mix ahead of the clock.
            if now < due {
                return true;
            }
            if *out != first {
                cover = self
                    .gate(epoch.add_ticks(*out as u64, SAMPLE_RATE), false)
                    .0;
                waits = monitor_waits_for(&self.inputs);
                needed_ahead = input_needed_ahead(&self.inputs);
            }
            if self
                .inputs
                .iter()
                .zip(&waits)
                .zip(&needed_ahead)
                .any(|((input, waits), &ahead)| {
                    let needed = until.saturating_add(ahead);
                    *waits
                        && input.start.saturating_add(input.frames.len() as i64) < needed
                        && now < epoch.add_ticks(needed as u64, SAMPLE_RATE) + MONITOR_DELAY
                })
            {
                return true;
            }
            let pts = epoch.add_ticks(*out as u64, SAMPLE_RATE);
            let plan = self.program.at(pts);
            let not_before = plan.cover.until();
            if now < due + MONITOR_DELAY && !plan.stinger.lock().ready(pts, due, not_before) {
                return true;
            }
            let mut samples = self.mix(*out, block as usize);
            plan.stinger
                .lock()
                .mix_since(pts, &mut samples, false, not_before);
            clamp_output(&mut samples);
            let packet = Packet::Audio {
                cover,
                mic_cut: None,
                track: 0,
                samples: samples.into(),
                vod: None,
                pts,
            };
            *out = until;
            match output.try_send(packet) {
                Ok(()) | Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        true
    }

    /// `count` stereo frames of the mix from session sample `at`.
    fn mix(&mut self, at: i64, count: usize) -> Vec<f32> {
        self.mix_tracks(at, count, false).0
    }

    /// Run DSP and sidechains once. Fork at the first audible exclusion,
    /// preserving summation order (and avoiding cancellation by subtraction).
    /// No alternate buffer means the two mixes are identical.
    fn mix_tracks(
        &mut self,
        at: i64,
        count: usize,
        want_vod: bool,
    ) -> (Vec<f32>, Option<Vec<f32>>) {
        self.filter(at, count);
        let mut mixed = vec![0.0f32; count * 2];
        let mut vod = None;
        for input in &mut self.inputs {
            // Sources monitored only, or only heard as sidechains, are not
            // mixed.
            let gains = match input.mixed && !input.off_air && input.settings.in_program() {
                true => input.settings.gains(self.law),
                false => [0.0; 2],
            };
            if gains != [0.0; 2] {
                let archive = if want_vod && input.settings.leave_out_of_vod {
                    vod.get_or_insert_with(|| mixed.clone());
                    None
                } else {
                    vod.as_deref_mut()
                };
                let mut archive = archive.map(|samples| samples.as_chunks_mut::<2>().0);
                for (i, frame) in mixed.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    let index = (at + i as i64)
                        .checked_sub(input.start)
                        .and_then(|index| usize::try_from(index).ok());
                    if let Some((index, [left, right])) =
                        index.and_then(|index| Some((index, input.frames.get(index)?)))
                    {
                        let (left, right) = if input.settings.mono {
                            let mono = (left + right) * 0.5;
                            (mono, mono)
                        } else {
                            (*left, *right)
                        };
                        // Ramp only real samples of this reader, after DSP.
                        // A late join must not spend its fade on missing PCM.
                        let mut ramp = input.scene_gain.get(i).copied().unwrap_or(1.0);
                        if input.fade_in > 0 {
                            ramp *= 1.0 - input.fade_in as f32 / FADE_SAMPLES as f32;
                            input.fade_in -= 1;
                        }
                        if input.track.is_none() {
                            let remaining = input.frames.len() - index - 1;
                            ramp *= remaining.min(FADE_SAMPLES) as f32 / FADE_SAMPLES as f32;
                        }
                        let (left, right) = (left * gains[0] * ramp, right * gains[1] * ramp);
                        frame[0] += left;
                        frame[1] += right;
                        if let Some(other) = &mut archive {
                            other[i][0] += left;
                            other[i][1] += right;
                        }
                    }
                }
            }
            input.release(at + count as i64);
        }
        self.inputs
            .retain(|input| input.track.is_some() || !input.frames.is_empty());
        (mixed, vod)
    }

    /// Run every input's filters on its `count` frames from session sample
    /// `at` (see [`Input::filter_until`]). Sidechains hear their source after
    /// its own filters and aligned to the exact frames entering each link,
    /// so key sources run first (and ahead by any downstream sidechain
    /// latency); where sidechains form a loop, the back-edge hears its source
    /// unfiltered.
    fn filter(&mut self, at: i64, count: usize) {
        if self.inputs.iter().all(|input| input.chain.is_empty()) {
            return;
        }
        for input in &mut self.inputs {
            if !input.chain.is_empty() && !input.off_air && !input.settings.muted {
                input.chain.poll();
            }
        }
        let (order, ahead) = filter_order_and_ahead(&self.inputs);
        let base_end = at + count as i64;
        for i in order {
            let target_end = base_end + ahead[i] as i64;
            let (left, rest) = self.inputs.split_at_mut(i);
            let (target, right) = rest.split_first_mut().expect("index in bounds");
            let key = |id: &str, key_from: i64, key_len: usize| {
                let find = |live_only: bool| {
                    left.iter()
                        .chain(right.iter())
                        .find(|other| (!live_only || other.track.is_some()) && other.id == id)
                };
                find(true)
                    .or_else(|| find(false))
                    .and_then(|other| other.sound(key_from, key_len))
            };
            target.filter_until(at, target_end, &key);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::sync_channel;

    use isocast_protocol::Transition;

    use super::*;

    fn mixer(inputs: Vec<(String, u32, AudioSettings)>) -> Mixer<()> {
        let (_, rx) = sync_channel(1);
        Mixer::new(
            inputs,
            PanLaw::default(),
            rx,
            Arc::default(),
            Arc::default(),
        )
    }

    #[test]
    fn a_late_join_and_removal_keep_the_other_reader_sample_exact() {
        let music: Vec<f32> = (0..2400).map(|i| (i % 97) as f32 / 512.0).collect();
        let mut mix = mixer(vec![("music".into(), 1, AudioSettings::default())]);
        mix.inputs[0].push(&music, 0);
        // Change summation order while the old mix is still buffered.
        mix.edit_inputs(
            MixEdit {
                at: 480,
                inputs: vec![(1, "new".into(), 1, true), (0, "music".into(), 1, true)],
            },
            None,
        );
        mix.inputs[0].settings.leave_out_of_vod = true;
        mix.inputs[0].push(&[0.5; 480], 0); // stale pre-roll
        let mut live = mix.mix(0, 960);
        mix.inputs[0].push(&[0.5; 1200], 1050);
        let (joined, archive) = mix.mix_tracks(960, 480, true);
        assert_eq!(
            archive.unwrap()[..],
            music[960..1440]
                .iter()
                .flat_map(|&s| [s, s])
                .collect::<Vec<_>>()
        );
        live.extend(joined);
        mix.edit_inputs(
            MixEdit {
                at: 1920,
                inputs: vec![(0, "music".into(), 1, true)],
            },
            None,
        );
        live.extend(mix.mix(1440, 960));
        assert_eq!(live.len(), 2 * music.len());
        for (at, (&sample, frame)) in music.iter().zip(live.as_chunks::<2>().0).enumerate() {
            let fade = at
                .saturating_sub(1050)
                .min(1919usize.saturating_sub(at))
                .min(FADE_SAMPLES);
            let expected = sample + 0.5 * (fade as f32 / FADE_SAMPLES as f32);
            assert!(
                (frame[0] - expected).abs() < 1e-7 && frame[0] == frame[1],
                "sample {at}: {frame:?} vs {expected}"
            );
        }
    }

    #[test]
    fn inputs_are_mixed_with_gain_and_mute_mono_in_both_channels() {
        let half = AudioSettings {
            gain_db: -6.0,
            ..AudioSettings::default()
        };
        let muted = AudioSettings {
            muted: true,
            ..AudioSettings::default()
        };
        let mut mixer = mixer(vec![
            ("mono".into(), 1, half),
            ("stereo".into(), 2, AudioSettings::default()),
            ("off".into(), 2, muted),
        ]);
        mixer.inputs[0].push(&[1.0; 480], 0);
        mixer.inputs[1].push(&[0.25, -0.25].repeat(480), 0);
        mixer.inputs[2].push(&[1.0; 960], 0);
        let mixed = mixer.mix(0, 480);
        let gain = half.factor();
        assert!((gain - 0.501).abs() < 0.001);
        for frame in mixed.chunks(2) {
            assert!((frame[0] - (gain + 0.25)).abs() < 1e-6, "{frame:?}");
            assert!((frame[1] - (gain - 0.25)).abs() < 1e-6, "{frame:?}");
        }
    }

    #[test]
    fn balance_lowers_the_far_side_under_the_pan_law() {
        let at = |balance| AudioSettings {
            balance,
            ..AudioSettings::default()
        };
        let mut mixer = mixer(vec![
            ("right".into(), 1, at(0.5)),
            ("left".into(), 2, at(-1.0)),
        ]);
        mixer.law = PanLaw::Linear;
        mixer.inputs[0].push(&[0.5; 480], 0);
        mixer.inputs[1].push(&[0.0, 0.25].repeat(480), 0);
        // The mono source at half right: left at half (linear), right as
        // is; the stereo one fully left: its right side gone.
        for frame in mixer.mix(0, 480).chunks(2) {
            assert_eq!(frame, [0.25, 0.5]);
        }
    }

    #[test]
    fn gaps_are_silent_and_mixed_audio_is_released() {
        let mut mixer = mixer(vec![("m".into(), 1, AudioSettings::default())]);
        mixer.inputs[0].push(&[1.0; 480], 0);
        mixer.inputs[0].push(&[1.0; 480], 960);
        assert_eq!(mixer.mix(0, 480), vec![1.0; 960]);
        assert_eq!(mixer.mix(480, 480), vec![0.0; 960]);
        assert_eq!(mixer.mix(960, 480), vec![1.0; 960]);
        assert!(mixer.inputs[0].frames.is_empty());
        // Audio for a block already mixed is too late and is dropped.
        mixer.inputs[0].push(&[1.0; 480], 0);
        assert_eq!(mixer.mix(1440, 480), vec![0.0; 960]);
    }

    #[test]
    fn filters_run_before_mixing_and_sidechains_duck_without_being_mixed() {
        let setup = isocast_protocol::Setup::from_json(
            r#"{"version": 1, "name": "t", "canvas": {"width": 8, "height": 8, "fps": 30},
                "sources": [
                  {"id": "music", "kind": "tone", "audio_filters": [
                    {"kind": "gain", "gain_db": -6},
                    {"kind": "compressor", "ratio": 32, "threshold_db": -36, "attack_ms": 1,
                     "release_ms": 1, "sidechain_source": "voice"}]},
                  {"id": "voice", "kind": "tone"}],
                "recording": {"folder": ".", "program": {"encoder": {"codec": "hevc"}}}}"#,
        )
        .unwrap();
        let live = Arc::new(LiveAudioFilters::default());
        live.set(&setup);
        let mut mixer = mixer(vec![("music".into(), 1, AudioSettings::default())]);
        let voice = mixer.add_key("voice".into(), 2, AudioSettings::default());
        mixer.set_filters(live);
        // Half a second of steady music, the voice speaking in the second
        // quarter only.
        mixer.inputs[0].push(&[0.5; 24_000], 0);
        let speaking = |i: usize| (6_000..12_000).contains(&(i / 2));
        let voice_samples: Vec<f32> = (0..48_000)
            .map(|i| if speaking(i) { 0.25 } else { 0.0 })
            .collect();
        mixer.inputs[voice].push(&voice_samples, 0);
        let mixed: Vec<f32> = (0..50).flat_map(|n| mixer.mix(n * 480, 480)).collect();
        let music = 0.5 * 10f32.powf(-6.0 / 20.0);
        // The voice isn't heard; while it speaks (0.25, about 24 dB over
        // the threshold) the music goes down by the excess times 31/32.
        let excess = 20.0 * 0.25f32.log10() + 36.0;
        let ducked = music * 10f32.powf(-excess * 31.0 / 32.0 / 20.0);
        for (at, expected) in [(5_000, music), (11_000, ducked), (23_000, music)] {
            let [left, right] = [mixed[at * 2], mixed[at * 2 + 1]];
            assert!(
                (left - expected).abs() < 1e-4,
                "{at}: {left} not {expected}"
            );
            assert_eq!(left, right);
        }
    }

    #[test]
    fn sidechain_key_is_filtered_ahead_once_and_waited_for_downstream_latency() {
        // `compressor` sits BEFORE `noise_suppression` (960 frames of latency),
        // so it reads `voice` 960 frames ahead of `music`'s output. `voice`
        // itself has a -6 dB gain filter and is mixed, so filtering it ahead
        // must never apply the -6 dB gain twice.
        let live = live_filters(
            r#"[{"id": "music", "kind": "tone", "audio_filters": [
                  {"kind": "compressor", "ratio": 32, "threshold_db": -36,
                   "attack_ms": 1, "release_ms": 1, "sidechain_source": "voice"},
                  {"kind": "noise_suppression"}]},
                {"id": "voice", "kind": "tone", "audio_filters": [
                  {"kind": "gain", "gain_db": -6}]}]"#,
        );
        let mut mixer = mixer(vec![
            ("music".into(), 1, AudioSettings::default()),
            ("voice".into(), 1, AudioSettings::default()),
        ]);
        mixer.set_filters(live);
        let (order, ahead) = filter_order_and_ahead(&mixer.inputs);
        assert_eq!(order, vec![1, 0]);
        assert_eq!(ahead, vec![0, 960]);
        assert_eq!(input_needed_ahead(&mixer.inputs), vec![960, 960]);

        // Monitor waits until `voice` also has the 960-frame lookahead.
        let (tx, rx) = sync_channel(MONITOR_BURST);
        let mut out = 0;
        mixer.inputs[0].push(&[0.0; 1440], 0);
        mixer.inputs[1].push(&[0.5; 480], 0);
        assert!(mixer.monitor_due(at_ms(10), EPOCH, &mut out, &tx));
        assert!(
            sent(&rx).is_empty(),
            "waits for voice's 960-frame lookahead"
        );
        mixer.inputs[1].push(&[0.5; 1920], 480);
        mixer.inputs[0].push(&[0.0; 960], 1440);
        assert!(mixer.monitor_due(at_ms(10), EPOCH, &mut out, &tx));
        let first = sent(&rx);
        assert_eq!(first.len(), 1);
        assert!(mixer.monitor_due(at_ms(20), EPOCH, &mut out, &tx));
        let second = sent(&rx);
        assert_eq!(second.len(), 1);
        // `voice` (0.5) with -6 dB gain once (never twice, which would be ~0.125).
        let want = 0.5 * 10f32.powf(-6.0 / 20.0);
        for block in [first[0].1.as_slice(), second[0].1.as_slice()] {
            assert!(
                (block[0] - want).abs() < 1e-4,
                "got {}, want {want}",
                block[0]
            );
            assert!(
                (block[958] - want).abs() < 1e-4,
                "got {}, want {want}",
                block[958]
            );
        }
    }

    #[test]
    fn vod_uses_the_same_filtered_samples_and_keeps_excluded_sidechains_live() {
        let marked = AudioSettings {
            leave_out_of_vod: true,
            ..Default::default()
        };
        let mut mix = mixer(vec![
            ("music".into(), 1, marked),
            (
                "game".into(),
                1,
                AudioSettings {
                    gain_db: -6.,
                    ..Default::default()
                },
            ),
            ("mic".into(), 1, marked),
        ]);
        let key = mix.add_key("key".into(), 1, marked);
        mix.set_filters(live_filters(
            r#"[
            {"id":"music", "kind":"tone"},
            {"id":"game", "kind":"tone", "audio_filters":[
                {"kind":"compressor", "ratio":32, "threshold_db":-36,
                 "attack_ms":1, "release_ms":1, "sidechain_source":"key"}]},
            {"id":"mic", "kind":"tone"}, {"id":"key", "kind":"tone"}
        ]"#,
        ));
        for (input, level) in mix.inputs.iter_mut().zip([0.25, 0.5, 0.125, 0.5]) {
            input.push(&[level; 4800], 0);
        }
        assert!(!mix.inputs[key].mixed);
        for block in 0..10 {
            // Off-air inputs don't leak. Switching the last mark off
            // reuses the live PCM; switching it on needs no DSP restart.
            mix.inputs[0].settings.leave_out_of_vod = block != 7;
            mix.inputs[2].off_air = block >= 6;
            let (live, vod) = mix.mix_tracks(block * 480, 480, true);
            if block == 7 {
                assert!(vod.is_none());
                assert!((0.25..0.27).contains(&live[959]));
                continue;
            }
            let vod = vod.unwrap();
            assert_eq!(live.len(), vod.len());
            let excluded = if block >= 6 { 0.25 } else { 0.375 };
            for (a, b) in live.iter().zip(&vod) {
                assert!((a - b - excluded).abs() < 1e-6);
            }
            // Without the sidechain the game would be about 0.25.
            if block >= 4 {
                assert!((0.001..0.02).contains(&vod[959]));
            }
        }
    }

    /// Every source's audio filters from `sources` (setup JSON).
    fn live_filters(sources: &str) -> Arc<LiveAudioFilters> {
        let setup = isocast_protocol::Setup::from_json(&format!(
            r#"{{"version": 1, "name": "t", "canvas": {{"width": 8, "height": 8, "fps": 30}},
                "sources": {sources},
                "recording": {{"folder": ".", "program": {{"encoder": {{"codec": "hevc"}}}}}}}}"#
        ))
        .unwrap();
        let live = Arc::new(LiveAudioFilters::default());
        live.set(&setup);
        live
    }

    const EPOCH: Time = Time::from_nanos(1_000_000_000);

    fn at_ms(ms: u64) -> Time {
        EPOCH + Duration::from_millis(ms)
    }

    #[test]
    fn stinger_retriggers_and_cuts_on_the_switch_sample_before_the_delayed_mix() {
        let control = SessionControl::default();
        let mut sting: isocast_protocol::Transition =
            serde_json::from_str(r#"{"kind":"stinger","file":"sting.mov"}"#).unwrap();
        let loaded = |audio| [("sting.mov".into(), (Duration::from_millis(12), audio))].into();
        control.set_stingers(loaded(true), EPOCH);
        control.prepare(&mut sting).unwrap();
        let id = stinger_id("sting.mov");
        let switch = |ms, transition| {
            control
                .switch_scene(at_ms(ms), "scene".into(), transition)
                .unwrap();
        };
        switch(0, Default::default());
        switch(2, sting.clone());
        control.set_stingers(loaded(true), at_ms(3));
        // A one millisecond audio lead-in, then a packet across the retrigger.
        let sound = &control.stinger_audio;
        assert!(sound.lock().push(&id, at_ms(2), at_ms(3), &[0.25; 960]));
        switch(7, sting.clone());
        assert!(!sound.lock().push(&id, at_ms(2), at_ms(13), &[1.0; 960]));
        assert!(sound.lock().push(&id, at_ms(7), at_ms(7), &[0.5; 960]));
        // Last chunk extends beyond the video's 12 ms duration.
        assert!(!sound.lock().push(&id, at_ms(7), at_ms(17), &[0.5; 960]));
        let mut monitor = vec![0.125; 20 * 96];
        let mut program = monitor.clone();
        sound.lock().mix(EPOCH, &mut monitor, false);
        sound.lock().mix(EPOCH, &mut program, true);
        assert_eq!(monitor, program);
        for (ms, samples) in program.as_chunks::<96>().0.iter().enumerate() {
            let level = match ms {
                3..7 => 0.375,
                7..19 => 0.625,
                _ => 0.125,
            };
            assert_eq!(samples, &[level; 96]);
        }
        assert_eq!(sound.lock().since(&id), None);

        switch(20, sting.clone());
        assert!(sound.lock().push(&id, at_ms(20), at_ms(20), &[0.5; 960]));
        switch(21, Default::default());
        let mut out = [0.0; 960];
        sound.lock().mix(at_ms(20), &mut out, true);
        assert_eq!(out[..96], [0.5; 96]);
        assert_eq!(out[96..], [0.0; 864]);

        switch(30, sting.clone());
        control.set_stingers(Default::default(), at_ms(31));
        assert_eq!(sound.lock().since(&id), None);
        control.set_stingers(loaded(false), at_ms(32));
        switch(33, sting);
        assert_eq!(sound.lock().since(&id), None);
        assert!(
            sound
                .lock()
                .ready(at_ms(33), at_ms(43), Time::from_nanos(i64::MIN))
        );
    }

    /// The monitor's blocks sent so far, as (pts, samples).
    fn sent(rx: &Receiver<Packet<()>>) -> Vec<(Time, Vec<f32>)> {
        rx.try_iter()
            .map(|packet| match packet {
                Packet::Audio {
                    track,
                    samples,
                    pts,
                    ..
                } => {
                    assert_eq!(track, 0);
                    (pts, samples.to_vec())
                }
                _ => panic!("the monitor sends only audio"),
            })
            .collect()
    }

    #[test]
    fn a_cover_mutes_microphones_by_when_they_heard_it_and_nothing_else() {
        let setup = Setup::from_json(
            r#"{
            "version": 1, "name": "t", "canvas": {"width": 64, "height": 64, "fps": 30},
            "sources": [
                {"id": "mic", "kind": "microphone"},
                {"id": "late", "kind": "microphone", "audio": {"offset_ms": 20}},
                {"id": "desktop", "kind": "system_audio"},
                {"id": "clip", "kind": "system_audio", "audio": {"follow_scene": true}},
                {"id": "jingle", "kind": "system_audio", "audio": {"follow_scene": true}}
            ],
            "scenes": [
                {"id": "live", "items": [{"source": "clip"}]},
                {"id": "brb", "items": [{"source": "jingle"}]}
            ],
            "cover": {"scene": "brb"},
            "recording": {"folder": ".", "program": {"encoder": {"codec": "hevc"},
                "audio": ["mic", "late", "desktop", "clip", "jingle"]}}
        }"#,
        )
        .unwrap();
        let mut mixer = mixer(
            setup
                .sources
                .iter()
                .map(|s| (s.id.clone(), 1, s.audio))
                .collect(),
        );
        let cover = Arc::new(Cover::default());
        let clock = Arc::new(SessionControl::default().with_cover(cover.clone()));
        clock.set_audio(&setup);
        let old = Some(cover.last_mute());
        for (i, value) in [0.03125, 0.0625, 0.125, 0.25, 0.5].into_iter().enumerate() {
            mixer.inputs[i].push_raw(&[value; 8 * 480], 0, if i < 2 { old } else { None });
        }
        clock
            .switch_scene(EPOCH, "live".into(), Transition::default())
            .unwrap();
        mixer
            .program
            .publish(&setup, clock.clone(), Vec::new(), EPOCH);
        // Covered from 20 to 40 ms, all of it mixed only later.
        cover.on(at_ms(20), true);
        assert!(clock.audio_settings("mic").unwrap().muted);
        assert!(!clock.audio_settings("desktop").unwrap().muted);
        let (tx, rx) = sync_channel(8);
        let mut out = 0;
        assert!(mixer.monitor_due(at_ms(20), EPOCH, &mut out, &tx));
        cover.off(at_ms(40));
        let new = Some(cover.last_mute());
        mixer.inputs[0].push_raw(&[0.03125; 4 * 480], 4 * 480, new);
        mixer.inputs[1].push_raw(&[0.0625; 2 * 480], 6 * 480, new);
        // A pre-cut packet delivered after Off must neither play nor evict
        // the fresh audio. Changing the live offset cannot redate either.
        mixer.inputs[1].settings.offset_ms = 0;
        mixer.inputs[1].push_raw(&[0.1875; 4 * 480], 4 * 480, old);
        assert!(mixer.monitor_due(at_ms(80), EPOCH, &mut out, &tx));
        let levels: Vec<f32> = sent(&rx).iter().map(|(_, samples)| samples[0]).collect();
        // Blocks from before the call, mixed after it, are covered too. Off
        // at 40 ms: the microphone is back at once, and the one placed 20 ms
        // later 20 ms later, for it heard the blocks between while covered.
        assert_eq!(
            levels,
            [
                0.625, 0.625, 0.625, 0.625, 0.40625, 0.40625, 0.46875, 0.46875
            ],
            "desktop and the cover's sound, then the scene's, the mic, the late mic"
        );
    }

    #[test]
    fn a_mute_between_blocks_discards_microphone_filter_history() {
        for kind in ["equalizer", "noise_suppression"] {
            let mut mixer = mixer(vec![("mic".into(), 1, AudioSettings::default())]);
            mixer.set_filters(live_filters(&format!(
                r#"[{{"id":"mic","kind":"tone","audio_filters":[{{"kind":"{kind}"}}]}}]"#
            )));
            let cover = mixer.program.at(EPOCH).cover.clone();
            let old = Some(cover.last_mute());
            mixer.inputs[0].push_raw(&[0.5; 4800], 0, old);
            mixer.gate(EPOCH, true);
            mixer.mix(0, 480);
            cover.on(at_ms(10), true);
            cover.off(at_ms(11));
            // The next input arrives before the next mix. It overlaps
            // pre-cut sound already fed to the filter's lookahead.
            mixer.inputs[0].push_raw(&[0.0; 2400], 960, Some(cover.last_mute()));
            mixer.gate(at_ms(20), true);
            let block = mixer.mix(960, 480);
            assert!(block.iter().all(|s| *s == 0.0), "{kind}");
        }
    }

    #[test]
    fn scene_audio_uses_block_time_for_switches_transitions_and_edits() {
        let mut setup = Setup::from_json(
            r#"{
            "version": 1, "name": "t", "canvas": {"width": 64, "height": 64, "fps": 30},
            "sources": [
                {"id": "global", "kind": "tone"},
                {"id": "voice", "kind": "tone", "audio": {"follow_scene": true}},
                {"id": "music", "kind": "tone", "audio": {"follow_scene": true, "monitor": "monitor_and_output"}}
            ],
            "scenes": [
                {"id": "one", "items": [{"source": "voice"}, {"source": "voice", "id": "copy"}]},
                {"id": "two", "items": [{"source": "voice"}, {"source": "music"}]},
                {"id": "blank"}
            ],
            "recording": {"folder": ".", "program": {"encoder": {"codec": "hevc"},
                "audio": ["global", "voice", "music"]}}
        }"#,
        )
        .unwrap();
        let mut mixer = mixer(
            setup
                .sources
                .iter()
                .map(|s| (s.id.clone(), 1, s.audio))
                .collect(),
        );
        for (input, value) in mixer.inputs.iter_mut().zip([0.125, 0.25, 0.5]) {
            input.push(&[value; 8 * 480], 0);
        }
        let clock = Arc::new(SessionControl::default());
        clock
            .switch_scene(EPOCH, "one".into(), Transition::default())
            .unwrap();
        clock
            .switch_scene(at_ms(10), "two".into(), Transition::fade(10))
            .unwrap();
        clock
            .switch_scene(at_ms(30), "blank".into(), Transition::fade(10))
            .unwrap();
        clock
            .switch_scene(at_ms(50), "two".into(), Transition::fade(20))
            .unwrap();
        clock
            .switch_scene(at_ms(55), "one".into(), Transition::fade(10))
            .unwrap();
        clock
            .switch_scene(at_ms(75), "two".into(), Transition::default())
            .unwrap();
        mixer
            .program
            .publish(&setup, clock.clone(), Vec::new(), EPOCH);
        setup.scenes[1].items[0].visible = false;
        mixer.program.publish(&setup, clock, Vec::new(), at_ms(20));
        // The monitor keeps the first chunk of a fade or cut, but
        // must not play a chunk's off-air prefix.
        let mut gains = [0.0; 480];
        assert!(!mixer.program.monitor_gains("music", EPOCH, &mut gains));
        assert!(mixer.program.monitor_gains("music", at_ms(10), &mut gains));
        assert_eq!(gains[0], 0.0);
        assert_eq!(gains[240], 0.5);
        assert!(!mixer.program.monitor_gains("music", at_ms(40), &mut gains));
        assert!(mixer.program.monitor_gains("music", at_ms(75), &mut gains));
        assert_eq!(gains[0], 0.0);
        assert_eq!(gains[240], 1.0);
        assert!(mixer.program.monitor_gains("music", at_ms(70), &mut gains));
        assert!(gains[..=240].iter().all(|&g| g == 0.0));
        assert!(gains[241] > 0.0);
        let (tx, rx) = sync_channel(5);
        let mut out = 0;
        assert!(mixer.monitor_due(at_ms(50), EPOCH, &mut out, &tx));
        // Two placements and both sides of a fade still mix voice once.
        // Only music ramps, sample by sample. The edit at 20 ms takes
        // voice off air; the blank scene keeps just the global audio.
        let blocks = sent(&rx);
        assert_eq!(blocks.len(), 5);
        for (block, (_, samples)) in blocks.iter().enumerate() {
            for (i, frame) in samples.as_chunks::<2>().0.iter().enumerate() {
                let p = i as f32 / 480.0;
                let expected = [0.375, 0.375 + 0.5 * p, 0.625, 0.625 - 0.5 * p, 0.125][block];
                assert!(
                    frame.iter().all(|s| (s - expected).abs() < 1e-6),
                    "block {block}, frame {i}: {frame:?}, expected {expected}"
                );
            }
        }
        // Interrupt the music a quarter of the way in, mid-block. Fade
        // from that level to voice without ever jumping to full music.
        assert!(mixer.monitor_due(at_ms(70), EPOCH, &mut out, &tx));
        let blocks = sent(&rx);
        assert_eq!(blocks.len(), 2);
        for (i, frame) in blocks
            .iter()
            .flat_map(|(_, b)| b.as_chunks::<2>().0)
            .enumerate()
        {
            let t = i as f32 / 480.0;
            let expected = 0.125 + 0.25 * t.min(0.5) + 0.125 * (t - 0.5).clamp(0.0, 1.0);
            assert!(
                frame.iter().all(|s| (s - expected).abs() < 1e-6),
                "retarget frame {i}: {frame:?}, expected {expected}"
            );
        }
        // A cut between nonzero samples must not click. Voice must be
        // gone and new music still at zero on the cut sample.
        assert!(mixer.monitor_due(at_ms(80), EPOCH, &mut out, &tx));
        let blocks = sent(&rx);
        let cut = &blocks[0].1;
        assert_eq!(cut[0], 0.375);
        assert_eq!(cut[240 * 2], 0.125);
        assert!((cut[479 * 2] - 0.625).abs() < 0.005);
        assert!(cut.windows(3).all(|w| (w[2] - w[0]).abs() < 0.005));
    }

    #[test]
    fn monitor_sends_a_block_once_it_is_due_and_every_input_has_it() {
        let mut mixer = mixer(vec![
            ("a".into(), 1, AudioSettings::default()),
            ("b".into(), 1, AudioSettings::default()),
        ]);
        let (tx, rx) = sync_channel(MONITOR_BURST);
        let mut out = 0;
        mixer.inputs[0].push(&[0.25; 960], 0);
        // Due, but "b" hasn't arrived: it waits.
        assert!(mixer.monitor_due(at_ms(10), EPOCH, &mut out, &tx));
        assert!(sent(&rx).is_empty());
        assert_eq!(out, 0);
        mixer.inputs[1].push(&[0.5; 960], 0);
        // Both have 20 ms, but at 15 ms only the first block is due: the
        // monitor never mixes ahead of the clock.
        assert!(mixer.monitor_due(at_ms(15), EPOCH, &mut out, &tx));
        let blocks = sent(&rx);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].0, EPOCH);
        assert_eq!(blocks[0].1, vec![0.75; 960]);
        assert_eq!(out, 480);
        assert!(mixer.monitor_due(at_ms(20), EPOCH, &mut out, &tx));
        let blocks = sent(&rx);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].0, at_ms(10));
        assert_eq!(out, 960);
    }

    #[test]
    fn monitor_drops_late_input_after_its_own_short_allowance() {
        let mut mixer = mixer(vec![
            ("on time".into(), 1, AudioSettings::default()),
            ("late".into(), 1, AudioSettings::default()),
        ]);
        let (tx, rx) = sync_channel(MONITOR_BURST);
        let mut out = 0;
        mixer.inputs[0].push(&[0.25; 960], 0);
        let deadline = at_ms(10) + MONITOR_DELAY;
        assert!(mixer.monitor_due(deadline - Duration::from_nanos(1), EPOCH, &mut out, &tx));
        assert!(sent(&rx).is_empty());
        assert!(mixer.monitor_due(deadline, EPOCH, &mut out, &tx));
        let blocks = sent(&rx);
        // Only the first block's allowance is over.
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].1, vec![0.25; 960]);
        // What arrives for it afterwards is too late; the next block mixes
        // as soon as it has everything.
        mixer.inputs[1].push(&[0.5; 960], 0);
        assert!(mixer.monitor_due(deadline, EPOCH, &mut out, &tx));
        let blocks = sent(&rx);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].0, at_ms(10));
        assert_eq!(blocks[0].1, vec![0.75; 960]);
    }

    #[test]
    fn monitor_does_not_wait_for_sources_it_does_not_hear() {
        let muted = AudioSettings {
            muted: true,
            ..AudioSettings::default()
        };
        let monitored = AudioSettings {
            monitor: isocast_protocol::Monitoring::MonitorOnly,
            ..AudioSettings::default()
        };
        let mut mixer = mixer(vec![
            ("heard".into(), 1, AudioSettings::default()),
            ("muted".into(), 1, muted),
            ("monitored".into(), 1, monitored),
        ]);
        let (tx, rx) = sync_channel(MONITOR_BURST);
        let mut out = 0;
        mixer.inputs[0].push(&[0.25; 480], 0);
        assert!(mixer.monitor_due(at_ms(10), EPOCH, &mut out, &tx));
        assert_eq!(sent(&rx), vec![(EPOCH, vec![0.25; 960])]);
    }

    #[test]
    fn monitor_waits_for_filter_lookahead_and_sidechain_keys() {
        // Noise suppression works 20 ms (960 samples) behind.
        let live = live_filters(
            r#"[{"id": "mic", "kind": "tone", "audio_filters": [{"kind": "noise_suppression"}]},
                {"id": "music", "kind": "tone", "audio_filters": [
                  {"kind": "compressor", "sidechain_source": "voice"}]},
                {"id": "voice", "kind": "tone"}]"#,
        );
        let mut mixer = mixer(vec![
            ("mic".into(), 1, AudioSettings::default()),
            ("music".into(), 1, AudioSettings::default()),
        ]);
        let voice = mixer.add_key("voice".into(), 1, AudioSettings::default());
        mixer.set_filters(live);
        assert_eq!(mixer.inputs[0].chain.latency(), 960);
        let (tx, rx) = sync_channel(MONITOR_BURST);
        let mut out = 0;
        let now = at_ms(10);
        mixer.inputs[0].push(&[0.1; 480], 0);
        mixer.inputs[1].push(&[0.1; 480], 0);
        assert!(mixer.monitor_due(now, EPOCH, &mut out, &tx));
        assert!(sent(&rx).is_empty(), "waits for the mic's lookahead");
        mixer.inputs[0].push(&[0.1; 960], 480);
        assert!(mixer.monitor_due(now, EPOCH, &mut out, &tx));
        assert!(sent(&rx).is_empty(), "waits for the music's sidechain");
        mixer.inputs[voice].push(&[0.1; 480], 0);
        assert!(mixer.monitor_due(now, EPOCH, &mut out, &tx));
        assert_eq!(sent(&rx).len(), 1);
        // A muted key isn't heard, so it isn't waited for.
        mixer.inputs[voice].settings.muted = true;
        mixer.inputs[0].push(&[0.1; 480], 1440);
        mixer.inputs[1].push(&[0.1; 480], 480);
        assert!(mixer.monitor_due(at_ms(20), EPOCH, &mut out, &tx));
        assert_eq!(sent(&rx).len(), 1);
    }

    #[test]
    fn monitor_keeps_lookahead_audio_with_thirty_ms_capture_delay() {
        // One denoiser needs 20 ms; three also exercise lookahead longer
        // than the monitor's 40 ms capture budget / original stall window.
        for count in [1, 3] {
            let filters = vec![r#"{"kind":"noise_suppression"}"#; count].join(",");
            let live = live_filters(&format!(
                r#"[{{"id":"mic","kind":"tone","audio_filters":[{filters}]}}]"#
            ));
            let make = || {
                let mut mix = mixer(vec![("mic".into(), 1, AudioSettings::default())]);
                mix.set_filters(live.clone());
                mix
            };
            let (mut monitor, mut reference) = (make(), make());
            let latency = monitor.inputs[0].chain.latency();
            assert_eq!(latency, count * 960);
            let mut seed = 17_u32;
            let samples: Vec<_> = (0..57_600)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 8) as f32 / (1 << 24) as f32 - 0.5
                })
                .collect();
            reference.inputs[0].push(&samples, 0);
            let (tx, rx) = sync_channel(MONITOR_BURST);
            let (mut out, mut next, mut blocks, mut audible) = (0, 0, 0, false);
            for ms in (0..=1000).step_by(5) {
                while (next + 480) / 48 + 30 <= ms {
                    monitor.inputs[0].push(&samples[next..next + 480], next as i64);
                    next += 480;
                }
                assert!(monitor.monitor_due(at_ms(ms as u64), EPOCH, &mut out, &tx));
                for (pts, actual) in sent(&rx) {
                    let at = pts.ticks_since(EPOCH, SAMPLE_RATE);
                    assert_eq!(at, blocks * 480, "no valid capture blocks skipped");
                    assert!(
                        at_ms(ms as u64)
                            >= pts.add_ticks((480 + latency) as u64, SAMPLE_RATE)
                                + Duration::from_millis(30),
                        "lookahead was committed before capture arrived"
                    );
                    let expected = reference.mix(at, 480);
                    assert_eq!(
                        actual.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                        expected.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
                    );
                    audible |= actual.iter().any(|v| v.abs() > 1e-8);
                    blocks += 1;
                }
            }
            assert!(
                blocks >= 90 && audible,
                "the comparison must include real filtered audio"
            );
            // Longer lookahead must not overflow the fixed output queue
            // when a worker catches up: leave remaining blocks for next pass.
            let mut stalled = make();
            stalled.inputs[0].push(&samples, 0);
            let mut out = 0;
            assert!(stalled.monitor_due(at_ms(200), EPOCH, &mut out, &tx));
            let batch = sent(&rx);
            assert!(!batch.is_empty() && batch.len() <= MONITOR_BURST);
            assert_eq!(
                out,
                batch.last().unwrap().0.ticks_since(EPOCH, SAMPLE_RATE) + 480
            );
        }
    }

    #[test]
    fn monitor_does_not_extend_plain_capture_for_another_chains_lookahead() {
        let mut monitor = mixer(vec![
            ("mic".into(), 1, AudioSettings::default()),
            ("late".into(), 1, AudioSettings::default()),
        ]);
        monitor.set_filters(live_filters(
            r#"[{"id":"mic","kind":"tone","audio_filters":[{"kind":"noise_suppression"}]}]"#,
        ));
        monitor.inputs[0].push(&[0.25; 4800], 0);
        let (tx, rx) = sync_channel(MONITOR_BURST);
        let mut out = 0;
        assert!(monitor.monitor_due(at_ms(50), EPOCH, &mut out, &tx));
        let batch = sent(&rx);
        assert_eq!(batch.len(), 1, "unfiltered input still expires after 40 ms");
        assert_eq!(batch[0].0, EPOCH);
    }

    #[test]
    fn monitor_skips_ahead_after_a_stall_instead_of_bursting() {
        let mut mixer = mixer(vec![("m".into(), 1, AudioSettings::default())]);
        let (tx, rx) = sync_channel(MONITOR_BURST);
        let mut out = 0;
        mixer.inputs[0].push(&[0.25; 48_000], 0);
        // A second without running: what is more than MONITOR_DELAY behind
        // its own allowance is dropped, and what's left fits the channel.
        assert!(mixer.monitor_due(at_ms(1000), EPOCH, &mut out, &tx));
        let blocks = sent(&rx);
        assert!(
            !blocks.is_empty() && blocks.len() <= MONITOR_BURST,
            "{}",
            blocks.len()
        );
        assert!(blocks[0].0 >= at_ms(1000) - MONITOR_DELAY - Duration::from_millis(10));
        assert_eq!(out, 48_000);
        assert!(
            blocks
                .iter()
                .all(|(_, samples)| *samples == vec![0.25; 960])
        );
        // The longest hold within the allowance fits as well.
        let mut mixer = self::mixer(vec![("m".into(), 1, AudioSettings::default())]);
        let mut out = 0;
        mixer.inputs[0].push(&[0.25; 48_000], 0);
        assert!(mixer.monitor_due(at_ms(80), EPOCH, &mut out, &tx));
        assert_eq!(sent(&rx).len(), MONITOR_BURST - 1);
    }

    #[test]
    fn monitor_skips_full_output_but_stops_when_closed() {
        let mut mixer = mixer(vec![("m".into(), 1, AudioSettings::default())]);
        mixer.inputs[0].push(&[0.25; 4800], 0);
        let (tx, rx) = sync_channel(1);
        let mut out = 0;
        assert!(mixer.monitor_due(at_ms(20), EPOCH, &mut out, &tx));
        assert_eq!(sent(&rx).len(), 1);
        assert!(mixer.monitor_due(at_ms(30), EPOCH, &mut out, &tx));
        assert_eq!(sent(&rx)[0].0, at_ms(20));
        drop(rx);
        assert!(!mixer.monitor_due(at_ms(40), EPOCH, &mut out, &tx));
    }

    /// The program mix of a session with filters (lookahead, sidechain),
    /// late and out-of-order capture and a gain change, mixed as the
    /// recording mixer does (each block at its deadline), keeps every
    /// sample bit for bit while an early monitor mix of the same capture
    /// runs beside it. They share filter definitions, not filter instances
    /// or input buffers; feeding the same immutable capture trace catches
    /// hidden global DSP state that could otherwise couple their output.
    #[test]
    fn an_early_monitor_mix_leaves_the_program_mix_bit_for_bit() {
        let live = live_filters(
            r#"[{"id": "mic", "kind": "tone", "audio_filters": [
                  {"kind": "gain", "gain_db": -3}, {"kind": "noise_suppression"}]},
                {"id": "music", "kind": "tone", "audio_filters": [
                  {"kind": "compressor", "ratio": 8, "threshold_db": -30, "attack_ms": 1,
                   "release_ms": 20, "sidechain_source": "voice"}]},
                {"id": "voice", "kind": "tone"}]"#,
        );
        let make = |meter: Arc<StereoMeter>| {
            let (_, rx) = sync_channel(1);
            let mut mixer: Mixer<()> = Mixer::new(
                vec![
                    ("mic".into(), 1, AudioSettings::default()),
                    ("music".into(), 2, AudioSettings::default()),
                ],
                PanLaw::default(),
                rx,
                meter,
                Arc::default(),
            );
            mixer.add_key("voice".into(), 2, AudioSettings::default());
            mixer.set_filters(live.clone());
            mixer
        };
        let (reference_meter, program_meter) = (Arc::default(), Arc::default());
        let mut reference = make(Arc::clone(&reference_meter));
        let mut program = make(Arc::clone(&program_meter));
        let mut monitor = make(Arc::default());
        // Deterministic noise, shared as capture is.
        let mut seed = 0x2545_f491_u32;
        let mut noise = |n: usize| -> Arc<[f32]> {
            (0..n)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 8) as f32 / (1 << 24) as f32 - 0.5
                })
                .collect()
        };
        // (input, session sample, samples, delivered at session sample):
        // the mic in odd-sized chunks, the voice 30 ms late with a stretch
        // 300 ms late (past the allowance), the music on time.
        let mut capture = Vec::new();
        for j in 0..150 {
            let at = j * 336;
            capture.push((0, at, noise(336), at + 336));
        }
        for j in 0..100 {
            let at = j * 480;
            let late = if (40..60).contains(&j) { 14_400 } else { 1440 };
            capture.push((2, at, noise(960), at + 480 + late));
            capture.push((1, at, noise(960), at + 480));
        }
        capture.sort_by_key(|(_, _, _, delivered)| *delivered);
        let (tx, rx) = sync_channel(10_000);
        let (mut out, mut mixed, mut early) = (0, 0, 0);
        let (mut reference_blocks, mut program_blocks) = (Vec::new(), Vec::new());
        let mut next = 0;
        for now in (0..60_000).step_by(96) {
            while capture
                .get(next)
                .is_some_and(|(_, _, _, delivered)| *delivered <= now)
            {
                let (input, at, samples, _) = &capture[next];
                for mixer in [&mut reference, &mut program, &mut monitor] {
                    mixer.inputs[*input].push(samples, *at);
                }
                next += 1;
            }
            if now == 24_000 {
                for mixer in [&mut reference, &mut program, &mut monitor] {
                    mixer.inputs[0].settings.gain_db = -10.0;
                    mixer.law = PanLaw::Linear;
                }
            }
            let time = EPOCH.add_ticks(now as u64, SAMPLE_RATE);
            assert!(monitor.monitor_due(time, EPOCH, &mut out, &tx));
            for (pts, _) in sent(&rx) {
                let due = pts.add_ticks(480, SAMPLE_RATE) + MIX_DELAY;
                early += usize::from(time < due);
            }
            // The recording mixer's schedule: each block at its deadline.
            while EPOCH.add_ticks(mixed as u64 + 480, SAMPLE_RATE) + MIX_DELAY <= time {
                reference_blocks.push(reference.mix(mixed, 480));
                program_blocks.push(program.mix(mixed, 480));
                program.meter.add(program_blocks.last().unwrap());
                reference.meter.add(reference_blocks.last().unwrap());
                mixed += 480;
            }
        }
        assert!(program_blocks.len() > 100, "{}", program_blocks.len());
        assert!(early > 50, "the monitor mixed early only {early} times");
        let bits = |blocks: &[Vec<f32>]| -> Vec<u32> {
            blocks
                .iter()
                .flatten()
                .map(|sample| sample.to_bits())
                .collect()
        };
        assert_eq!(bits(&program_blocks), bits(&reference_blocks));
        assert!(bits(&program_blocks).iter().any(|&b| b != 0));
        let ((peak, rms), each) = program_meter.take().unwrap();
        let ((ref_peak, ref_rms), ref_each) = reference_meter.take().unwrap();
        assert_eq!(
            [peak, rms, each[0].0, each[0].1, each[1].0, each[1].1].map(f64::to_bits),
            [
                ref_peak,
                ref_rms,
                ref_each[0].0,
                ref_each[0].1,
                ref_each[1].0,
                ref_each[1].1
            ]
            .map(f64::to_bits)
        );
        for (program, reference) in program.inputs.iter().zip(&reference.inputs) {
            assert_eq!(
                (program.start, program.fed),
                (reference.start, reference.fed)
            );
            let frames = |input: &Input| -> Vec<u32> {
                input.frames.iter().flatten().map(|s| s.to_bits()).collect()
            };
            assert_eq!(frames(program), frames(reference));
        }
    }

    #[test]
    fn meters_report_peak_and_rms_in_dbfs() {
        let mut meter = Meter::default();
        assert_eq!(meter.take(), None);
        meter.add(&[0.5, -0.5, 0.5, -0.5]);
        let (peak, rms, count) = meter.take().unwrap();
        assert_eq!(count, 4);
        assert!(
            (peak + 6.02).abs() < 0.01 && (rms + 6.02).abs() < 0.01,
            "{peak} {rms}"
        );
        assert_eq!(meter.take(), None);
        meter.add(&[0.0; 480]);
        assert_eq!(meter.take(), Some((-120.0, -120.0, 480)));

        // Two channels, 10 ms of a loud frame before the poll and the
        // remaining 40 ms plus a quiet frame in the next callback.
        let mut source = SourceMeter::default();
        let start = Time::from_nanos(0);
        source.add(&[0.5; 960], Some((start, 2)));
        assert_eq!(source.level.take().unwrap().2, 960);
        assert!(source.frames.is_empty());
        let mut next = vec![0.5; 3840];
        next.extend([0.0; 4800]);
        source.add(&next, Some((start + Duration::from_millis(10), 2)));
        let (peak, rms, count) = source.level.take().unwrap();
        assert_eq!(count, 8640);
        assert!((peak + 6.02).abs() < 0.01 && (rms + 9.54).abs() < 0.01);
        assert_eq!(source.frames.len(), 2);
        assert_eq!(source.frames[0].at, start + MicFrame::DURATION);
        assert!((source.frames[0].rms_db + 6.02).abs() < 0.01);
        assert_eq!(source.frames[1].peak_db, -120.0);

        // A gap discards an incomplete window, even across meter polls.
        source.frames.clear();
        source.add(&[0.5; 960], Some((start + Duration::from_millis(100), 2)));
        source.add(&[0.0; 3840], Some((start + Duration::from_millis(200), 2)));
        assert!(source.frames.is_empty());
    }

    #[test]
    fn stereo_meter_reports_each_channel_and_both() {
        let meter = StereoMeter::default();
        meter.add(&[0.5, 0.0, -0.5, 0.0]);
        let ((peak, rms), [left, right]) = meter.take().unwrap();
        assert!((peak - -6.02).abs() < 0.01);
        assert!((rms - -9.03).abs() < 0.01);
        assert!((left.0 - -6.02).abs() < 0.01 && (left.1 - -6.02).abs() < 0.01);
        assert_eq!(right, (-120.0, -120.0));
        assert_eq!(meter.take(), None);
        let extra = StereoMeter::peak_only();
        assert_eq!(extra.take_peak(), None);
        extra.add(&[0.0; 2]);
        assert_eq!(extra.take_peak(), Some(-120.0));
        assert_eq!(extra.take_peak(), None);
    }

    #[test]
    fn meters_never_report_non_finite_or_impossible_levels() {
        let mut meter = Meter::default();
        meter.add(&[f32::NAN, f32::INFINITY, f32::NEG_INFINITY]);
        let (peak, rms, _) = meter.take().unwrap();
        assert_eq!((peak, rms), (MIN_METER_DB, MIN_METER_DB));

        // Non-finite samples must not poison valid samples in the same window.
        meter.add(&[0.5, f32::NAN, -0.5, f32::INFINITY]);
        let (peak, rms, _) = meter.take().unwrap();
        assert!(peak.is_finite() && rms.is_finite(), "{peak} {rms}");
        assert!((peak - -6.02).abs() < 0.01, "{peak}");
        assert!(rms <= peak && rms > -12.0, "{rms}");

        // Absurd magnitudes are clamped to a finite ceiling, never +739 dB.
        meter.add(&[9.16e36, -f32::MAX]);
        let (peak, rms, _) = meter.take().unwrap();
        assert!(peak.is_finite() && peak <= MAX_METER_DB, "{peak}");
        assert!(rms.is_finite() && rms <= MAX_METER_DB, "{rms}");

        let stereo = StereoMeter::default();
        stereo.add(&[f32::NAN, f32::INFINITY, 9.16e36, -9.16e36]);
        let ((both_p, both_r), [l, r]) = stereo.take().unwrap();
        for db in [both_p, both_r, l.0, l.1, r.0, r.1] {
            assert!(
                db.is_finite() && (MIN_METER_DB..=MAX_METER_DB).contains(&db),
                "out-of-bounds meter value: {db}"
            );
        }
    }

    #[test]
    fn mix_silences_non_finite_and_absurd_samples_without_touching_clean_audio() {
        let mut mixer = mixer(vec![("src".into(), 2, AudioSettings::default())]);
        let mut chunk = vec![0.25_f32, -0.25_f32];
        chunk.extend_from_slice(&[f32::NAN, f32::INFINITY]);
        chunk.extend_from_slice(&[9.16e36, -20.0]);
        chunk.extend_from_slice(&[10.0, -10.0]); // +20 dBFS, below +24 dBFS limit
        mixer.inputs[0].push(&chunk, 0);
        let mixed = mixer.mix(0, 4);
        assert_eq!(mixed, [0.25, -0.25, 0.0, 0.0, 0.0, 0.0, 10.0, -10.0]);

        // Uniquely owned Arc<[f32]> is sanitized in place without reallocating.
        let mut buf: Arc<[f32]> = Arc::from([0.5, f32::NAN, 1e37, -0.5]);
        let ptr_before = buf.as_ptr();
        assert!(sanitize_source_samples(&mut buf));
        assert_eq!(buf.as_ptr(), ptr_before);
        assert_eq!(&*buf, &[0.5, 0.0, 0.0, -0.5]);

        // Clean buffer is untouched and reports false.
        let mut clean: Arc<[f32]> = Arc::from([0.25, -0.25, 15.0, -15.0]);
        assert!(!sanitize_source_samples(&mut clean));
    }

    #[test]
    fn release_blocks_backward_pts_and_push_caps_gaps_and_future_pts() {
        let mut input = Input::new(0, "m".into(), 1, AudioSettings::default(), true);
        input.push(&[0.5; 480], 0);
        input.release(48_000);
        // Backward PTS after draining must not rewind `start`.
        input.push(&[0.5; 480], 0);
        assert!(input.frames.is_empty());
        assert_eq!(input.start, 48_000);
        input.push(&[0.25; 480], 48_000);
        assert_eq!(input.frames.len(), 480);
        // Huge forward gap resets to the new chunk instead of allocating GBs.
        let far = 48_000 + 10_000_000;
        input.push(&[0.75; 480], far);
        assert_eq!(input.frames.len(), 480);
        assert_eq!(input.start, far);
        // Near-cap gap still keeps total buffered frames within the cap.
        input.push(&[0.5; 480], far + 480 + MAX_INPUT_FRAMES as i64 - 600);
        assert!(input.frames.len() <= MAX_INPUT_FRAMES);

        // Monitor packet drain takes a whole burst and drops far-future PTS.
        let (in_tx, in_rx) = sync_channel(8);
        let mut mon: Mixer<()> = Mixer::new(
            vec![("m".into(), 1, AudioSettings::default())],
            PanLaw::default(),
            in_rx,
            Arc::default(),
            Arc::default(),
        );
        let pkt = |pts, val: f32| Packet::Audio {
            cover: 0,
            mic_cut: None,
            track: 0,
            samples: vec![val; 480].into(),
            vod: None,
            pts,
        };
        in_tx.try_send(pkt(at_ms(5_000), 0.9)).unwrap();
        in_tx.try_send(pkt(EPOCH, 2.0)).unwrap();
        in_tx.try_send(pkt(at_ms(10), 0.25)).unwrap();
        let first = mon.packets.try_recv().ok();
        mon.drain_monitor_packets(first, EPOCH, at_ms(20));
        assert_eq!(mon.inputs[0].start, 0);
        assert_eq!(mon.inputs[0].frames.len(), 960);
        let (out_tx, out_rx) = sync_channel(4);
        let mut out = 0;
        assert!(mon.monitor_due(at_ms(20), EPOCH, &mut out, &out_tx));
        let blocks = sent(&out_rx);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].1[0], 1.0); // clamped to [-1, 1]
        assert_eq!(blocks[1].1[0], 0.25);
        let mut raw = [-2.0, 2.0, f32::NAN, 0.5];
        clamp_output(&mut raw);
        assert_eq!(raw, [-1.0, 1.0, 0.0, 0.5]);
    }

    #[test]
    fn cover_gate_keeps_post_cover_stinger_and_plans_follow_cursor() {
        let setup = Setup::from_json(
            r#"{"version": 1, "name": "t", "canvas": {"width": 8, "height": 8, "fps": 30},
                "sources": [{"id": "web", "kind": "tone", "audio": {"follow_scene": true}}],
                "scenes": [{"id": "blank"}, {"id": "show", "items": [{"source": "web"}]}],
                "recording": {"folder": ".", "program": {"encoder": {"codec": "hevc"}}}}"#,
        )
        .unwrap();
        let cover = Arc::new(Cover::default());
        let clock = Arc::new(SessionControl::default().with_cover(cover.clone()));
        clock
            .switch_scene(EPOCH, "blank".into(), Transition::default())
            .unwrap();
        let program = Arc::<ProgramAudio<()>>::default();
        program.publish(&setup, clock.clone(), Vec::new(), EPOCH);
        let mut main: Mixer<()> = Mixer::new(
            Vec::new(),
            PanLaw::default(),
            sync_channel(1).1,
            Arc::default(),
            program.clone(),
        );
        let follower: Mixer<()> = Mixer::new(
            Vec::new(),
            PanLaw::default(),
            sync_channel(1).1,
            Arc::new(StereoMeter::peak_only()),
            program.clone(),
        );
        let plan = program.at(EPOCH);
        assert!(main.owns_stinger(&plan, Some(&clock)));
        assert!(!follower.owns_stinger(&plan, Some(&clock)));

        let id = stinger_id("sting.mov");
        {
            let mut s = clock.stinger_audio.lock();
            s.switch(at_ms(10), Some(("sting.mov", Duration::from_millis(500))));
            assert!(s.push(&id, at_ms(10), at_ms(10), &[0.25; 960]));
            assert!(s.push(&id, at_ms(10), at_ms(110), &[0.25; 960]));
        }
        cover.on(at_ms(50), true);
        cover.off(at_ms(100));
        {
            let mut s = clock.stinger_audio.lock();
            s.switch(at_ms(120), Some(("sting.mov", Duration::from_millis(200))));
            assert!(s.push(&id, at_ms(120), at_ms(120), &[0.5; 960]));
        }
        main.gate(at_ms(50), false);
        main.gate(at_ms(50), true);
        assert_eq!(clock.stinger_audio.lock().since(&id), Some(at_ms(120)));
        let mut buf = [0.0; 960];
        clock
            .stinger_audio
            .lock()
            .mix_since(at_ms(110), &mut buf, true, cover.until());
        assert_eq!(buf, [0.0; 960]);
        clock
            .stinger_audio
            .lock()
            .mix_since(at_ms(120), &mut buf, true, cover.until());
        assert_eq!(buf, [0.5; 960]);

        // Huge off-air source_gap scans switches in O(switches).
        let scenes = plan.scenes.as_ref().unwrap();
        let day = EPOCH + Duration::from_secs(86_400);
        assert!(!scenes.any_on_air("web", EPOCH, day));
        let mid = EPOCH + Duration::from_secs(43_200);
        clock
            .switch_scene(mid, "show".into(), Transition::default())
            .unwrap();
        clock
            .switch_scene(
                mid + Duration::from_millis(5),
                "blank".into(),
                Transition::default(),
            )
            .unwrap();
        assert!(scenes.any_on_air("web", EPOCH, day));
        program.source_gap("web", day, Duration::from_secs(86_400));

        // Plans stay retained until the mixer cursor passes them.
        program.advance(at_ms(10));
        program.publish(&setup, clock.clone(), Vec::new(), at_ms(50));
        program.publish(&setup, clock.clone(), Vec::new(), at_ms(500));
        assert_eq!(program.at(at_ms(10)).from, EPOCH);
        program.advance(at_ms(60));
        program.publish(&setup, clock, Vec::new(), at_ms(510));
        assert_eq!(program.at(at_ms(10)).from, at_ms(50));
    }

    #[test]
    fn deliver_pending_silences_quick_cover_but_keeps_covered_non_mic_audio() {
        let cover = Arc::new(Cover::default());
        let control = SessionControl::default().with_cover(cover.clone());
        let routes = Arc::new(Routes::<()>::default());
        let (tx, rx) = sync_channel(4);
        routes.add(tx, 0, EPOCH, None);
        let make = |pts, mute_stamp, mics_muted, val: f32| PendingBlock {
            due: pts + MIX_DELAY,
            pts,
            cover: cover.times(),
            mute_stamp,
            mics_muted,
            samples: vec![val; 4].into(),
            vod: Some(vec![val; 4].into()),
            outputs: routes.clone(),
        };
        let mut pending = VecDeque::new();
        // Mixed before cover, then a quick on/off before delivery.
        pending.push_back(make(at_ms(100), cover.last_mute(), false, 0.5));
        cover.on(at_ms(150), true);
        // Mixed while covered (mics already excluded; BRB music only).
        pending.push_back(make(at_ms(160), cover.last_mute(), true, 0.25));
        cover.off(at_ms(170));
        // Mixed after cover lifted.
        pending.push_back(make(at_ms(200), cover.last_mute(), false, 0.75));
        deliver_pending(&mut pending, at_ms(500), Some(&control));
        let got: Vec<f32> = sent(&rx).into_iter().map(|(_, s)| s[0]).collect();
        assert_eq!(got, [0.0, 0.25, 0.75]);

        // Still covered at delivery: already-muted block keeps BRB music.
        cover.on(at_ms(600), true);
        pending.push_back(make(at_ms(610), cover.last_mute(), true, 0.25));
        deliver_pending(&mut pending, at_ms(900), Some(&control));
        assert_eq!(sent(&rx)[0].1, [0.25; 4]);
    }
}
