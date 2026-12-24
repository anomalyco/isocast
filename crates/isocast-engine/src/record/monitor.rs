//! Audio monitoring: sources heard through an output device while
//! recording, after gain, mute and balance, as soon as they are captured
//! (not 200 ms behind like the program mix).
//!
//! Each monitored source's audio waits in its own buffer and the device
//! takes from all of them at once. A source starts playing (and, after
//! running out, starts again) only once its buffer holds its largest chunk,
//! the device's buffer and a small margin, so sources that deliver in
//! bursts play without gaps; each gap it still hits adds to its margin.
//! Audio piling up beyond that (a device clock running slower than the
//! source's) is dropped, so the delay stays short.

use std::collections::BTreeMap;
use std::ptr;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use isocast_protocol::api::MonitorStatus;
use isocast_protocol::{AudioSettings, Monitoring, PanLaw};

use super::SessionControl;
use crate::audio_filter::{MAX_FILTERED_SAMPLE, clean_filtered_sample};
use crate::cover::{Cover, CoverOutput};
use crate::{Platform, SAMPLE_RATE, Time};

/// The margin a source starts with (5 ms), how much each gap adds, and the
/// most it can grow to (100 ms).
const FIRST_MARGIN: usize = SAMPLE_RATE as usize / 200;
const MARGIN_STEP: usize = SAMPLE_RATE as usize / 200;
const MAX_MARGIN: usize = SAMPLE_RATE as usize / 10;
/// Cap on the tracked chunk (50 ms) and callback request (100 ms) so one
/// oversized burst cannot pin monitoring latency high.
const MAX_CHUNK: usize = SAMPLE_RATE as usize / 20;
const MAX_REQUEST: usize = SAMPLE_RATE as usize / 10;
/// Steady underrun-free playback before `margin` steps back down (5 s).
const DECAY_FRAMES: usize = SAMPLE_RATE as usize * 5;
/// Callback frames a non-empty `waiting` buffer may stay unchanged before a
/// short sparse burst (e.g. an alert) is flushed without bumping `margin`.
const SPARSE_WAIT_FRAMES: usize = SAMPLE_RATE as usize / 20;
/// Crossfade length when trimming queued excess mid-playback (4 ms).
const TRIM_FADE: usize = SAMPLE_RATE as usize / 250;
/// How far past what it needs in hand a source's buffer may grow before
/// the oldest audio is dropped (50 ms).
const MAX_EXCESS: usize = SAMPLE_RATE as usize / 20;
/// A hard bound even if the output stops asking for audio (1.37 s at
/// 48 kHz). Ordinary latency is still set by the adaptive target below.
const CAPACITY: usize = 1 << 16;
/// Bounded spin budget when sampling render-epoch-guarded meter atomics.
const LEVEL_SPINS: usize = 64;
/// Backoff range for retrying a failed output-device open off-thread.
const OPEN_RETRY_MIN: Duration = Duration::from_secs(1);
const OPEN_RETRY_MAX: Duration = Duration::from_secs(30);
/// Grace period before closing an output device with no monitored sources.
const IDLE_CLOSE: Duration = Duration::from_secs(5);

/// What the session's monitoring device plays.
pub(super) struct Monitor {
    /// The output device, as the setup names it.
    device: String,
    state: Mutex<State>,
    /// The callback owns this, never the monitor or its playback handle.
    renderer: Arc<Renderer>,
}

struct Renderer {
    cover: Arc<Cover>,
    output: CoverOutput,
    inputs: AtomicPtr<Inputs>,
    /// Even when idle, odd while rendering. A completed callback advances
    /// it so control threads can reclaim old input lists, even if another
    /// callback has already started. All pointer/epoch operations are
    /// SeqCst: publishing a new list and observing an idle reader must
    /// precede any later reader's load of that list.
    epoch: AtomicU64,
    request: AtomicUsize,
    /// Left and right levels of what was played.
    meters: [Meter; 2],
    /// Sample frames played.
    frames: AtomicU64,
    underruns: AtomicU64,
    /// Play silence (`ISOCAST_MONITOR_SILENT` is set), still taking and
    /// metering everything as if it were heard.
    silent: bool,
}

struct State {
    /// The buffers of the sources being heard, by id.
    inputs: BTreeMap<String, Arc<Buffer>>,
    /// These own every list the callback could still be borrowing. Only
    /// control threads allocate or destroy lists and their input Arcs.
    snapshot: Option<Arc<Inputs>>,
    retired: Vec<(u64, Arc<Inputs>)>,
    /// Whether an open attempt has completed (so `status` reports a result
    /// rather than an empty in-flight placeholder).
    opened: bool,
    /// Whether an off-thread `play_audio` call is currently running.
    opening: bool,
    closed: bool,
    /// Earliest time to retry opening after a failure, and current backoff.
    retry_at: Option<Instant>,
    retry_delay: Duration,
    /// When `inputs` became empty while `playback` was open, and whether
    /// an idle-close timer thread is running.
    idle_since: Option<Instant>,
    idle_timer: bool,
    /// The device playing, and its name.
    playback: Option<Box<dyn Send>>,
    output: Option<String>,
    /// Why the device couldn't be opened.
    error: Option<String>,
    meter_power: [f64; 2],
    meter_frames: u64,
    last_levels: [(f64, f64); 2],
}

impl Default for State {
    fn default() -> Self {
        Self {
            inputs: BTreeMap::new(),
            snapshot: None,
            retired: Vec::new(),
            opened: false,
            opening: false,
            closed: false,
            retry_at: None,
            retry_delay: Duration::ZERO,
            idle_since: None,
            idle_timer: false,
            playback: None,
            output: None,
            error: None,
            meter_power: [0.0; 2],
            meter_frames: 0,
            last_levels: [(-120.0, -120.0); 2],
        }
    }
}

fn next_retry_delay(previous: Duration) -> Duration {
    if previous.is_zero() {
        OPEN_RETRY_MIN
    } else {
        previous.saturating_mul(2).min(OPEN_RETRY_MAX)
    }
}

struct Inputs {
    buffers: Vec<Arc<Buffer>>,
}

/// The peak is exchanged by status; power is a cumulative total written
/// only by the callback. Renderer::levels takes all channels under the
/// render epoch and retains exchanged peaks on retries, so a concurrent
/// reset cannot lose a peak or split a callback across meter intervals.
#[derive(Default)]
struct Meter {
    peak: AtomicU32,
    power: AtomicU64,
}

impl Meter {
    fn add_all(&self, samples: impl Iterator<Item = f32>) {
        let mut peak = 0.0_f32;
        let mut power = 0.0;
        for sample in samples {
            // One invalid source sample must not poison cumulative power
            // (and therefore all subsequent meter intervals) forever.
            if !sample.is_finite() {
                continue;
            }
            let abs = sample.abs().min(MAX_FILTERED_SAMPLE);
            peak = peak.max(abs);
            power += f64::from(abs) * f64::from(abs);
        }
        // Nonnegative float bits have the same order as their values.
        self.peak.fetch_max(peak.to_bits(), Ordering::Relaxed);
        let prev = f64::from_bits(self.power.load(Ordering::Relaxed));
        let total = prev + power;
        let total = if total.is_finite() { total } else { power };
        self.power.store(total.to_bits(), Ordering::SeqCst);
    }
}

/// One source's audio waiting to be played, in stereo after its gains.
struct Buffer {
    /// Only a microphone has a mute boundary. The producer may change
    /// this stamp only on an empty ring, after the consumer drained it.
    mute: Option<AtomicI64>,
    /// SPSC ring: pushes are serialized by Monitor::state, rendering by
    /// Renderer::epoch. Only the producer advances write; only the
    /// consumer advances read. Release/acquire keeps occupied slots from
    /// being overwritten until the consumer has finished reading them.
    frames: Box<[AtomicU64]>,
    read: AtomicUsize,
    write: AtomicUsize,
    /// Holding back until it has enough in hand.
    waiting: AtomicBool,
    /// Draining a short sparse burst that stalled below `target`.
    flushing: AtomicBool,
    /// `write` observed while waiting or flushing a sparse burst.
    wait_write: AtomicUsize,
    /// Callback frames elapsed with `write` unchanged while waiting.
    wait_frames: AtomicUsize,
    /// Steady underrun-free frames played since the last margin change.
    steady: AtomicUsize,
    /// Recent peak chunk size delivered by the source, capped and decaying.
    chunk: AtomicUsize,
    margin: AtomicUsize,
}

impl Buffer {
    fn new(microphone: bool) -> Self {
        Self {
            mute: microphone.then(|| AtomicI64::new(i64::MIN)),
            frames: (0..CAPACITY).map(|_| AtomicU64::new(0)).collect(),
            read: AtomicUsize::new(0),
            write: AtomicUsize::new(0),
            waiting: AtomicBool::new(true),
            flushing: AtomicBool::new(false),
            wait_write: AtomicUsize::new(0),
            wait_frames: AtomicUsize::new(0),
            steady: AtomicUsize::new(0),
            chunk: AtomicUsize::new(0),
            margin: AtomicUsize::new(FIRST_MARGIN),
        }
    }

    /// What it keeps in hand when the device asks for `request` frames at
    /// a time.
    fn target(&self, request: usize) -> usize {
        self.chunk
            .load(Ordering::Relaxed)
            .saturating_add(request)
            .saturating_add(self.margin.load(Ordering::Relaxed))
            .min(CAPACITY)
    }

    fn len(&self) -> usize {
        // Only called by a producer/status with the control lock held, so
        // write cannot change while read is sampled.
        let write = self.write.load(Ordering::Relaxed);
        write.wrapping_sub(self.read.load(Ordering::Acquire))
    }

    fn push(&self, samples: &[f32], channels: usize, gains: [f32; 2], mono: bool) {
        let chunk = samples.len() / channels;
        let capped = chunk.min(MAX_CHUNK);
        if capped > 0 {
            let prev = self.chunk.load(Ordering::Relaxed);
            let next = if capped >= prev {
                capped
            } else {
                prev - ((prev - capped) / 16).max(1)
            };
            self.chunk.store(next, Ordering::Relaxed);
        }
        let write = self.write.load(Ordering::Relaxed);
        let read = self.read.load(Ordering::Acquire);
        let available = CAPACITY - write.wrapping_sub(read);
        // If the device is stalled, never overwrite frames it might be
        // reading. Drop incoming overflow; render trims the queued excess
        // on its next call. A single oversized chunk keeps its tail.
        let samples = &samples[chunk.saturating_sub(CAPACITY) * channels..];
        let mut count = 0;
        for frame in samples.chunks_exact(channels).take(available) {
            let [left, right] = match frame {
                [mono] => [mono * gains[0], mono * gains[1]],
                [left, right, ..] if mono => {
                    let mono = (left + right) * 0.5;
                    [mono * gains[0], mono * gains[1]]
                }
                [left, right, ..] => [left * gains[0], right * gains[1]],
                [] => [0.0; 2],
            };
            let left = clean_filtered_sample(left);
            let right = clean_filtered_sample(right);
            let bits = u64::from(left.to_bits()) | (u64::from(right.to_bits()) << 32);
            self.frames[write.wrapping_add(count) % CAPACITY].store(bits, Ordering::Relaxed);
            count += 1;
        }
        self.write
            .store(write.wrapping_add(count), Ordering::Release);
    }

    /// Mix this input, returning `(underrun, mixed_mic)`.
    fn render(&self, out: &mut [f32], request: usize, cover: &Cover) -> (bool, bool) {
        let mut read = self.read.load(Ordering::Relaxed);
        let write = self.write.load(Ordering::Acquire);
        if let Some(mute) = &self.mute
            && (cover.is_muting() || mute.load(Ordering::Acquire) != cover.last_mute())
        {
            self.read.store(write, Ordering::Release);
            self.waiting.store(true, Ordering::Relaxed);
            self.flushing.store(false, Ordering::Relaxed);
            self.wait_frames.store(0, Ordering::Relaxed);
            self.steady.store(0, Ordering::Relaxed);
            return (false, false);
        }
        let mut available = write.wrapping_sub(read);
        let target = self.target(request);
        let count = out.len() / 2;
        let waiting = self.waiting.load(Ordering::Relaxed);
        let mut flushing = self.flushing.load(Ordering::Relaxed);
        if flushing && self.wait_write.load(Ordering::Relaxed) != write {
            flushing = false;
            self.flushing.store(false, Ordering::Relaxed);
        }
        if waiting && !flushing && available < target {
            if available == 0 {
                self.wait_frames.store(0, Ordering::Relaxed);
                return (false, false);
            }
            let waited = if self.wait_write.load(Ordering::Relaxed) == write {
                self.wait_frames
                    .load(Ordering::Relaxed)
                    .saturating_add(count)
            } else {
                self.wait_write.store(write, Ordering::Relaxed);
                count
            };
            if waited < SPARSE_WAIT_FRAMES {
                self.wait_frames.store(waited, Ordering::Relaxed);
                return (false, false);
            }
            self.wait_frames.store(0, Ordering::Relaxed);
            self.flushing.store(true, Ordering::Relaxed);
            flushing = true;
        } else {
            self.wait_frames.store(0, Ordering::Relaxed);
        }
        let limit = target
            .saturating_add(self.chunk.load(Ordering::Relaxed))
            .saturating_add(MAX_EXCESS);
        let mut crossfade = None;
        if (waiting && !flushing && available > target) || available > limit {
            let drop_frames = available - target;
            let old_read = read;
            read = read.wrapping_add(drop_frames);
            available = target;
            if !waiting {
                crossfade = Some((old_read, drop_frames.min(TRIM_FADE)));
            }
        }
        let played = available.min(count);
        let fade = crossfade.map(|(old_read, len)| (old_read, len.min(played)));
        for (i, frame) in out
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .take(played)
            .enumerate()
        {
            let bits = self.frames[read % CAPACITY].load(Ordering::Relaxed);
            let mut left = f32::from_bits(bits as u32);
            let mut right = f32::from_bits((bits >> 32) as u32);
            if let Some((old_read, len)) = fade
                && i < len
            {
                // `self.read` is still `old_read` until the release store
                // below, so the producer cannot overwrite these slots yet.
                let old = self.frames[old_read.wrapping_add(i) % CAPACITY].load(Ordering::Relaxed);
                let old_left = f32::from_bits(old as u32);
                let old_right = f32::from_bits((old >> 32) as u32);
                let t = (i + 1) as f32 / (len + 1) as f32;
                left = old_left + (left - old_left) * t;
                right = old_right + (right - old_right) * t;
            }
            frame[0] += left;
            frame[1] += right;
            read = read.wrapping_add(1);
        }
        self.read.store(read, Ordering::Release);
        let mixed_mic = self.mute.is_some() && played > 0;
        let short = played < count;
        if flushing {
            if short || available == played {
                self.flushing.store(false, Ordering::Relaxed);
                self.waiting.store(true, Ordering::Relaxed);
            }
            return (false, mixed_mic);
        }
        self.waiting.store(short, Ordering::Relaxed);
        if short {
            self.steady.store(0, Ordering::Relaxed);
            let margin = self.margin.load(Ordering::Relaxed);
            self.margin
                .store((margin + MARGIN_STEP).min(MAX_MARGIN), Ordering::Relaxed);
        } else {
            let steady = self.steady.load(Ordering::Relaxed).saturating_add(played);
            if steady >= DECAY_FRAMES {
                self.steady.store(0, Ordering::Relaxed);
                let margin = self.margin.load(Ordering::Relaxed);
                self.margin.store(
                    margin.saturating_sub(MARGIN_STEP).max(FIRST_MARGIN),
                    Ordering::Relaxed,
                );
            } else {
                self.steady.store(steady, Ordering::Relaxed);
            }
        }
        (short, mixed_mic)
    }
}

impl Monitor {
    /// A monitor playing through `device`, which opens once a source is
    /// heard.
    pub(super) fn new(device: &str, cover: Arc<Cover>) -> Self {
        Self {
            device: device.to_string(),
            state: Mutex::default(),
            renderer: Arc::new(Renderer {
                output: cover.output("the audio monitor", None),
                cover,
                inputs: AtomicPtr::new(ptr::null_mut()),
                epoch: AtomicU64::new(0),
                request: AtomicUsize::new(0),
                meters: Default::default(),
                frames: AtomicU64::new(0),
                underruns: AtomicU64::new(0),
                silent: std::env::var_os("ISOCAST_MONITOR_SILENT")
                    .is_some_and(|value| !value.is_empty() && value != "0"),
            }),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The output device, as the setup names it.
    pub(super) fn device(&self) -> &str {
        &self.device
    }

    fn record_open_error(state: &mut State, message: String) -> Option<String> {
        state.opening = false;
        if state.closed {
            return None;
        }
        state.opened = true;
        let changed = state.error.as_deref() != Some(message.as_str());
        state.error = Some(message.clone());
        let delay = next_retry_delay(state.retry_delay);
        state.retry_delay = delay;
        state.retry_at = Some(Instant::now() + delay);
        changed.then_some(message)
    }

    /// Start opening the device off the audio thread, retrying with bounded
    /// backoff after failures. Returns an error immediately only if the
    /// helper thread itself could not be spawned (and the error changed).
    pub(super) fn open<P: Platform>(self: &Arc<Self>, platform: &P) -> Option<String> {
        {
            let mut state = self.lock_state();
            if state.closed || state.opening || state.playback.is_some() {
                return None;
            }
            if state.retry_at.is_some_and(|at| Instant::now() < at) {
                return None;
            }
            state.opening = true;
        }
        // Hold `Arc<Monitor>` in the worker so `Monitor::drop` cannot free
        // `Inputs` before a late `Playback` handle has stopped and dropped.
        let monitor = Arc::clone(self);
        let on_panic = Arc::clone(self);
        let platform = platform.clone();
        let spawned = isocast_diagnostics::spawn(
            "audio monitor open",
            move || {
                // A fixed strong reference to render data, not a Weak<Monitor>
                // upgraded/dropped on each callback. It neither owns playback
                // nor can perform the monitor's final destruction on the IO
                // thread.
                let renderer = Arc::clone(&monitor.renderer);
                let render = Box::new(move |out: &mut [f32]| renderer.render(out));
                let opened = platform.play_audio(&monitor.device, render);
                let mut late = None;
                let mut warn = None;
                let mut schedule_idle = false;
                {
                    let mut state = monitor.lock_state();
                    if state.closed {
                        // `close` can race opening a device; dispose this late
                        // handle outside the lock rather than resurrecting it.
                        state.opening = false;
                        late = opened.ok();
                    } else {
                        match opened {
                            Ok((playback, name)) => {
                                state.opening = false;
                                state.opened = true;
                                state.playback = Some(Box::new(playback));
                                state.output = Some(name);
                                state.error = None;
                                state.retry_at = None;
                                state.retry_delay = Duration::ZERO;
                                if state.inputs.is_empty() {
                                    state.idle_since.get_or_insert_with(Instant::now);
                                    schedule_idle = !state.idle_timer;
                                    state.idle_timer |= schedule_idle;
                                }
                            }
                            Err(err) => {
                                warn = Self::record_open_error(&mut state, format!("{err:#}"));
                            }
                        }
                    }
                }
                drop(late);
                if schedule_idle {
                    monitor.spawn_idle_close();
                }
                if let Some(err) = warn {
                    isocast_diagnostics::diagnostic!("warn";
                        "isocastd: could not play monitored audio on {:?}: {err}",
                        monitor.device
                    );
                }
            },
            move |message| {
                let mut state = on_panic.lock_state();
                let _ = Self::record_open_error(&mut state, message);
            },
        );
        if let Err(err) = spawned {
            let mut state = self.lock_state();
            return Self::record_open_error(&mut state, format!("cannot start open thread: {err}"));
        }
        None
    }

    fn spawn_idle_close(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let on_panic = Arc::downgrade(self);
        let spawned = isocast_diagnostics::spawn(
            "audio monitor idle",
            move || {
                let mut wait = IDLE_CLOSE;
                loop {
                    std::thread::sleep(wait);
                    let Some(monitor) = weak.upgrade() else {
                        return;
                    };
                    let playback = {
                        let mut state = monitor.lock_state();
                        if state.closed || !state.inputs.is_empty() || state.playback.is_none() {
                            state.idle_timer = false;
                            return;
                        }
                        let Some(since) = state.idle_since else {
                            state.idle_timer = false;
                            return;
                        };
                        let elapsed = since.elapsed();
                        if elapsed < IDLE_CLOSE {
                            wait = IDLE_CLOSE - elapsed;
                            continue;
                        }
                        state.idle_timer = false;
                        state.idle_since = None;
                        state.opened = false;
                        state.output = None;
                        state.playback.take()
                    };
                    drop(playback);
                    return;
                }
            },
            move |_| {
                if let Some(monitor) = on_panic.upgrade() {
                    monitor.lock_state().idle_timer = false;
                }
            },
        );
        if spawned.is_err() {
            self.lock_state().idle_timer = false;
        }
    }

    /// Stop the device.
    fn close(&self) {
        let playback = {
            let mut state = self.lock_state();
            state.closed = true;
            state.idle_since = None;
            state.playback.take()
        };
        drop(playback);
    }

    /// Publish an immutable view and return any superseded lists safe to
    /// drop outside `Monitor::state`. The callback only borrows a list while
    /// its epoch is odd; it never clones/drops Arcs.
    fn publish(&self, state: &mut State) -> Vec<Arc<Inputs>> {
        let snapshot = Arc::new(Inputs {
            buffers: state.inputs.values().cloned().collect(),
        });
        self.renderer
            .inputs
            .store(Arc::as_ptr(&snapshot).cast_mut(), Ordering::SeqCst);
        let epoch = self.renderer.epoch.load(Ordering::SeqCst);
        let mut freed = Vec::new();
        if let Some(old) = state.snapshot.replace(snapshot) {
            if !epoch.is_multiple_of(2) {
                state.retired.push((epoch, old));
            } else {
                freed.push(old);
            }
        }
        freed.extend(self.reclaim(state));
        freed
    }

    fn reclaim(&self, state: &mut State) -> Vec<Arc<Inputs>> {
        if state.retired.is_empty() {
            return Vec::new();
        }
        let epoch = self.renderer.epoch.load(Ordering::SeqCst);
        let mut freed = Vec::new();
        let mut i = 0;
        while i < state.retired.len() {
            if !epoch.is_multiple_of(2) && state.retired[i].0 == epoch {
                i += 1;
            } else {
                freed.push(state.retired.swap_remove(i).1);
            }
        }
        freed
    }

    /// Queue `samples` of source `id` (interleaved, `channels` per frame),
    /// scaled by left and right `gains`.
    fn push(
        &self,
        id: &str,
        samples: &[f32],
        channels: usize,
        gains: [f32; 2],
        mono: bool,
        microphone: Option<Time>,
    ) {
        let channels = channels.max(1);
        let mut state = self.lock_state();
        if state.closed {
            return;
        }
        let mut unused = None;
        let mut freed = Vec::new();
        if !state.inputs.contains_key(id) {
            // Allocate the 512 KiB ring outside `Monitor::state`.
            drop(state);
            let fresh = Arc::new(Buffer::new(microphone.is_some()));
            state = self.lock_state();
            if state.closed {
                drop(state);
                drop(fresh);
                return;
            }
            if state.inputs.contains_key(id) {
                unused = Some(fresh);
            } else {
                state.inputs.insert(id.to_string(), fresh);
                freed = self.publish(&mut state);
            }
        }
        state.idle_since = None;
        let buffer = &state.inputs[id];
        let mut allow = true;
        if let (Some(mute), Some(at)) = (&buffer.mute, microphone) {
            let gate = &self.renderer.cover;
            let generation = gate.last_mute();
            if gate.mutes(at) {
                allow = false;
            } else if mute.load(Ordering::Relaxed) != generation {
                if buffer.len() != 0 {
                    allow = false; // Only the callback advances read.
                } else {
                    mute.store(generation, Ordering::Release);
                }
            }
        }
        if allow {
            buffer.push(samples, channels, gains, mono);
        }
        let more = self.reclaim(&mut state);
        drop(state);
        drop(freed);
        drop(more);
        drop(unused);
    }

    /// Stop playing source `id`, dropping removed buffers outside the lock.
    fn remove(&self, id: &str) -> bool {
        let (removed, freed, schedule_idle) = {
            let mut state = self.lock_state();
            let removed = state.inputs.remove(id);
            let freed = if removed.is_some() {
                self.publish(&mut state)
            } else {
                Vec::new()
            };
            let schedule_idle = if removed.is_some()
                && !state.closed
                && state.inputs.is_empty()
                && state.playback.is_some()
            {
                state.idle_since = Some(Instant::now());
                let start = !state.idle_timer;
                state.idle_timer = true;
                start
            } else {
                false
            };
            (removed, freed, schedule_idle)
        };
        drop(removed);
        drop(freed);
        schedule_idle
    }

    fn remove_source(self: &Arc<Self>, id: &str) {
        if self.remove(id) {
            self.spawn_idle_close();
        }
    }

    /// Live status, once a source has been heard; resets the levels.
    pub(super) fn status(&self) -> Option<MonitorStatus> {
        if !self.lock_state().opened {
            return None;
        }
        // Sample the seqlock-guarded meter atomics outside `Monitor::state`
        // so a busy render callback never blocks monitored audio producers.
        let sample = self.renderer.sample_levels();
        let (status, freed) = {
            let mut state = self.lock_state();
            let freed = self.reclaim(&mut state);
            if !state.opened {
                (None, freed)
            } else {
                let [left, right] = apply_levels(&mut state, sample);
                let buffered = state.inputs.values().map(|b| b.len()).max();
                let status = MonitorStatus {
                    device: self.device.clone(),
                    output: state.output.clone(),
                    error: state.error.clone(),
                    sources: state.inputs.keys().cloned().collect(),
                    peak_db: [left.0, right.0],
                    rms_db: [left.1, right.1],
                    frames: self.renderer.frames.load(Ordering::Relaxed),
                    underruns: self.renderer.underruns.load(Ordering::Relaxed),
                    buffered_ms: buffered.unwrap_or(0) as f64 * 1000.0 / f64::from(SAMPLE_RATE),
                    silent: self.renderer.silent,
                };
                (Some(status), freed)
            }
        };
        drop(freed);
        status
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        // The platform stops/joins callbacks when playback is dropped.
        // Do this before State frees any of the lists Renderer borrows, and
        // clear the published pointer and wait for an even epoch as a final
        // guard.
        self.close();
        self.renderer
            .inputs
            .store(ptr::null_mut(), Ordering::SeqCst);
        while !self.renderer.epoch.load(Ordering::SeqCst).is_multiple_of(2) {
            std::hint::spin_loop();
        }
    }
}

/// A stack-only read guard: on unwind as well as return, end the borrow.
/// No owning pointer or heap-backed value is released by the callback.
struct Rendering<'a>(&'a AtomicU64);

impl Drop for Rendering<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl Renderer {
    /// Fill `out` (interleaved stereo) with the sources being heard. Called
    /// by the device.
    fn render(&self, out: &mut [f32]) {
        out.fill(0.0);
        let epoch = self.epoch.load(Ordering::SeqCst);
        if !epoch.is_multiple_of(2)
            || self
                .epoch
                .compare_exchange(
                    epoch,
                    epoch.wrapping_add(1),
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_err()
        {
            // AudioRender is FnMut (one consumer), but keep this safe even
            // if called concurrently. Never wait on another callback.
            return;
        }
        let _rendering = Rendering(&self.epoch);
        let mute = self.cover.last_mute();
        let generation = self.cover.times();
        let Some(_write) = self.output.begin(generation) else {
            return;
        };
        let count = out.len() / 2;
        let capped = count.min(MAX_REQUEST);
        let request = if capped > 0 {
            let prev = self.request.load(Ordering::Relaxed);
            let next = if capped >= prev {
                capped
            } else {
                prev - ((prev - capped) / 64).max(1)
            };
            self.request.store(next, Ordering::Relaxed);
            next
        } else {
            self.request.load(Ordering::Relaxed)
        };
        let mut underruns = 0;
        let mut mixed_mic = false;
        let inputs = self.inputs.load(Ordering::SeqCst);
        if !inputs.is_null() {
            // SAFETY: Monitor publishes initialized, immutable lists. Its
            // control thread retains this list until our odd epoch ends;
            // Monitor::drop stops playback and waits for an even epoch
            // before destroying any lists. The epoch guard also serializes
            // the rings' single consumer.
            let inputs = unsafe { &*inputs };
            for buffer in &inputs.buffers {
                let (short, mic) = buffer.render(out, request, &self.cover);
                underruns += u64::from(short);
                mixed_mic |= mic;
            }
        }
        self.meters[0].add_all(out.iter().step_by(2).copied());
        self.meters[1].add_all(out.iter().skip(1).step_by(2).copied());
        self.frames.fetch_add(count as u64, Ordering::SeqCst);
        self.underruns.fetch_add(underruns, Ordering::Relaxed);
        if self.silent
            || self.cover.last_mute() != mute
            || self.cover.times() != generation
            || (mixed_mic && self.cover.is_muting())
        {
            out.fill(0.0);
        } else {
            for sample in out.iter_mut() {
                *sample = if sample.is_finite() {
                    sample.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
            }
        }
    }

    fn sample_levels(&self) -> Option<([f32; 2], [f64; 2], u64)> {
        let mut peak = [0.0_f32; 2];
        for _ in 0..LEVEL_SPINS {
            let before = self.epoch.load(Ordering::SeqCst);
            if !before.is_multiple_of(2) {
                std::hint::spin_loop();
                continue;
            }
            let power = self
                .meters
                .each_ref()
                .map(|m| f64::from_bits(m.power.load(Ordering::SeqCst)));
            let frames = self.frames.load(Ordering::SeqCst);
            // If a render races these exchanges, keep everything taken
            // and retry the whole snapshot. The callback uses fetch_max,
            // not load/store, so its peak cannot overwrite this reset.
            for (i, peak) in peak.iter_mut().enumerate() {
                *peak = peak.max(f32::from_bits(
                    self.meters[i].peak.swap(0, Ordering::SeqCst),
                ));
            }
            if before == self.epoch.load(Ordering::SeqCst) {
                return Some((peak, power, frames));
            }
            std::hint::spin_loop();
        }
        // Preserve any peaks already exchanged if a callback stayed busy
        // past the spin budget.
        for (i, peak) in peak.into_iter().enumerate() {
            if peak > 0.0 {
                self.meters[i]
                    .peak
                    .fetch_max(peak.to_bits(), Ordering::SeqCst);
            }
        }
        None
    }

    #[cfg(test)]
    fn levels(&self, state: &mut State) -> [(f64, f64); 2] {
        apply_levels(state, self.sample_levels())
    }
}

fn apply_levels(state: &mut State, sample: Option<([f32; 2], [f64; 2], u64)>) -> [(f64, f64); 2] {
    let Some((peak, power, frames)) = sample else {
        return state.last_levels;
    };
    let count = frames.saturating_sub(state.meter_frames);
    let levels = std::array::from_fn(|i| {
        let rms = if count == 0 {
            0.0
        } else {
            ((power[i] - state.meter_power[i]).max(0.0) / count as f64).sqrt()
        };
        let db = |level: f64| (20.0 * level.max(1e-6).log10()).max(-120.0);
        (db(f64::from(peak[i])), db(rms))
    });
    if frames >= state.meter_frames {
        state.meter_power = power;
        state.meter_frames = frames;
    }
    state.last_levels = levels;
    levels
}

/// Stops a monitor's device when dropped, on the session's own thread
/// (never the device's, which could otherwise hold the last reference).
pub(super) struct Closing(pub(super) Arc<Monitor>);

impl Drop for Closing {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// The monitor sources are heard through, which changes when the setup
/// picks another device. Uses a poison-recovering `std::sync::Mutex` to
/// avoid `parking_lot` priority inversion on audio threads.
pub(super) type MonitorSlot = super::Lock<Arc<Monitor>>;

/// Feeds one audio source to the monitor whenever its settings say it is
/// heard.
pub(super) struct Tap {
    monitor: Arc<MonitorSlot>,
    /// The monitor it last played through.
    playing: Option<Arc<Monitor>>,
    id: String,
    channels: usize,
    /// Its settings and the pan law; followed live when the session has a
    /// control.
    settings: AudioSettings,
    law: PanLaw,
    microphone: bool,
    scene_gain: Vec<f32>,
    scaled: Vec<f32>,
}

impl Tap {
    pub(super) fn new(
        monitor: Arc<MonitorSlot>,
        id: &str,
        channels: u32,
        settings: AudioSettings,
        law: PanLaw,
        microphone: bool,
    ) -> Self {
        Self {
            monitor,
            playing: None,
            id: id.to_string(),
            channels: channels as usize,
            settings,
            law,
            microphone,
            scene_gain: Vec::new(),
            scaled: Vec::new(),
        }
    }

    /// Pass on a chunk of the source's audio, if it is being heard.
    pub(super) fn play<P: Platform>(
        &mut self,
        platform: &P,
        control: Option<&SessionControl>,
        samples: &[f32],
        captured: Time,
        on_air: impl FnOnce(&mut [f32]) -> bool,
    ) {
        if let Some(control) = control
            && let Some(settings) = control.audio_settings(&self.id)
        {
            self.settings = settings;
        }
        let channels = self.channels.max(1);
        self.scene_gain.clear();
        let heard = self.settings.monitor != Monitoring::Off
            && !self.settings.muted
            && (!self.settings.follow_scene || {
                self.scene_gain.resize(samples.len() / channels, 0.0);
                on_air(&mut self.scene_gain)
            });
        if !heard {
            if let Some(old) = self.playing.take() {
                old.remove_source(&self.id);
            }
            return;
        }
        if let Some(control) = control {
            self.law = control.pan_law();
        }
        let monitor = self.monitor.lock().clone();
        // The setup changed the device: stop playing through the old one.
        if let Some(old) = self.playing.take_if(|old| !Arc::ptr_eq(old, &monitor)) {
            old.remove_source(&self.id);
        }
        let gains = self.settings.gains(self.law);
        // A capture chunk can straddle a switch. Scale a private
        // copy only during ramps; ISO and mixer inputs stay raw.
        let samples = if self.scene_gain.iter().any(|&gain| gain != 1.0) {
            self.scaled.clear();
            for (frame, gain) in samples.chunks_exact(channels).zip(&self.scene_gain) {
                self.scaled.extend(frame.iter().map(|sample| sample * gain));
            }
            &self.scaled[..]
        } else {
            samples
        };
        // Push before opening so `inputs` is non-empty and an idle-close
        // timer cannot close `playback` right after `open` sees it live.
        monitor.push(
            &self.id,
            samples,
            self.channels,
            gains,
            self.settings.mono,
            self.microphone.then_some(captured),
        );
        if let Some(err) = monitor.open(platform) {
            isocast_diagnostics::diagnostic!("warn";
                "isocastd: could not play monitored audio on {:?}: {err}",
                monitor.device
            );
        }
        self.playing = Some(monitor);
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        if let Some(monitor) = &self.playing {
            monitor.remove_source(&self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    // Thread-local, opt-in counters: other tests and producer/status
    // threads must not contaminate the real render path's measurements.
    thread_local! {
        static HEAP: Cell<Option<[usize; 3]>> = const { Cell::new(None) };
    }

    struct CountedHeap;

    fn heap_call(kind: usize) {
        let _ = HEAP.try_with(|heap| {
            if let Some(mut counts) = heap.get() {
                counts[kind] += 1;
                heap.set(Some(counts));
            }
        });
    }

    // SAFETY: all allocations and their original layouts/pointers are
    // passed unchanged to System; counters never allocate or touch them.
    unsafe impl GlobalAlloc for CountedHeap {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            heap_call(0);
            unsafe { System.alloc(layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            heap_call(1);
            unsafe { System.realloc(ptr, layout, size) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            heap_call(2);
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: CountedHeap = CountedHeap;

    #[test]
    fn cover_discards_buffered_mic_without_stopping_the_other_monitor() {
        let gate = Arc::new(Cover::default());
        let mut monitor = Monitor::new("default", gate.clone());
        Arc::get_mut(&mut monitor.renderer).unwrap().silent = false;
        let mut out = [0.0; 256];
        let push = |id, sample, mic| {
            for _ in 0..3 {
                monitor.push(id, &[sample; 480], 1, [1.; 2], false, mic);
            }
        };
        let at = Time::from_nanos;
        push("mic", 0.5, Some(at(1)));
        push("music", 0.25, None);
        monitor.renderer.render(&mut out);
        assert_eq!(out, [0.75; 256]);
        gate.on(at(2), true);
        let state = monitor.lock_state();
        HEAP.with(|h| h.set(Some([0; 3])));
        monitor.renderer.render(&mut out);
        assert_eq!(HEAP.with(|h| h.take()), Some([0; 3]));
        assert_eq!(out, [0.25; 256]);
        assert_eq!(state.inputs["mic"].len(), 0);
        drop(state);
        gate.off(at(5));
        push("mic", 0.75, Some(at(3)));
        assert_eq!(monitor.lock_state().inputs["mic"].len(), 0);
        push("mic", 0.5, Some(at(6)));
        gate.on(at(7), true);
        gate.off(at(8)); // No callback ran while muted.
        monitor.renderer.render(&mut out);
        assert_eq!(out, [0.25; 256]);
        push("mic", 0.5, Some(at(9)));
        monitor.renderer.render(&mut out);
        assert_eq!(out, [0.75; 256]);
    }

    #[test]
    fn sources_play_once_they_have_enough_and_wait_again_after_a_gap() {
        // Heard, even when the tests run with ISOCAST_MONITOR_SILENT set.
        let mut monitor = Monitor::new("default", Arc::default());
        Arc::get_mut(&mut monitor.renderer).unwrap().silent = false;
        let mut out = vec![0.0; 2 * 128];
        // The device asks for 128 frames at a time; the source delivers
        // 480-frame chunks (mono, at half gain on the right).
        monitor.renderer.render(&mut out);
        let target = 480 + 128 + FIRST_MARGIN;
        let chunk = vec![0.5; 480];
        monitor.push("m", &chunk, 1, [1.0, 0.5], false, None);
        monitor.renderer.render(&mut out);
        assert!(out.iter().all(|&s| s == 0.0), "not enough in hand yet");
        monitor.push("m", &chunk, 1, [1.0, 0.5], false, None);
        assert!(960 >= target);
        // This is the producer/status lock the old callback waited on.
        // Rendering and metering must finish even while it is held.
        let state = monitor.lock_state();
        HEAP.with(|heap| heap.set(Some([0; 3])));
        monitor.renderer.render(&mut out);
        let heap = HEAP.with(|heap| heap.take().unwrap());
        assert_eq!(
            heap, [0; 3],
            "render allocated, reallocated or freed memory"
        );
        assert!(out.chunks(2).all(|f| f == [0.5, 0.25]), "{:?}", &out[..4]);
        // It started with just its target in hand.
        let left = state.inputs["m"].len();
        assert_eq!(left, target - 128);
        drop(state);
        // Drain it: the last render runs short, counts a gap, and the
        // source waits for more, with a larger margin.
        for _ in 0..7 {
            monitor.renderer.render(&mut out);
        }
        assert_eq!(monitor.renderer.underruns.load(Ordering::Relaxed), 1);
        let state = monitor.lock_state();
        let buffer = &state.inputs["m"];
        assert!(buffer.waiting.load(Ordering::Relaxed) && buffer.len() == 0);
        assert_eq!(
            buffer.margin.load(Ordering::Relaxed),
            FIRST_MARGIN + MARGIN_STEP
        );
        drop(state);
        monitor.remove("m");
        // A stereo source explicitly downmixed: average before balancing,
        // so both the positive and negative channel contribute to playback.
        let stereo = [0.75, -0.25].repeat(480);
        monitor.push("stereo", &stereo, 2, [1.0, 0.5], true, None);
        monitor.push("stereo", &stereo, 2, [1.0, 0.5], true, None);
        // Start a fresh meter interval, then check atomic peak and RMS.
        monitor.renderer.levels(&mut monitor.lock_state());
        monitor.renderer.render(&mut out);
        assert!(
            out.as_chunks::<2>()
                .0
                .iter()
                .all(|frame| *frame == [0.25, 0.125])
        );
        let levels = monitor.renderer.levels(&mut monitor.lock_state());
        for (i, (peak, rms)) in levels.into_iter().enumerate() {
            let expected = 20.0 * [0.25_f64, 0.125][i].log10();
            assert!((peak - expected).abs() < 1e-6);
            assert!((rms - expected).abs() < 1e-6);
        }
        assert_eq!(
            monitor.renderer.levels(&mut monitor.lock_state()),
            [(-120.0, -120.0); 2]
        );

        // Removal cannot release an input while a render epoch borrows
        // its old list; the next control call, not the callback, frees it.
        let old = Arc::downgrade(&monitor.lock_state().inputs["stereo"]);
        monitor.renderer.epoch.fetch_add(1, Ordering::SeqCst);
        let reading = Rendering(&monitor.renderer.epoch);
        monitor.remove("stereo");
        assert!(old.upgrade().is_some());
        drop(reading);
        monitor.renderer.render(&mut out);
        assert!(out.iter().all(|&sample| sample == 0.0));
        assert!(
            old.upgrade().is_some(),
            "the callback must not reclaim inputs"
        );
        monitor.reclaim(&mut monitor.lock_state());
        assert!(old.upgrade().is_none());
    }

    #[test]
    fn audio_piling_up_is_dropped_down_to_what_is_needed() {
        // Heard, even when the tests run with ISOCAST_MONITOR_SILENT set.
        let mut monitor = Monitor::new("default", Arc::default());
        Arc::get_mut(&mut monitor.renderer).unwrap().silent = false;
        let mut out = vec![0.0; 2 * 512];
        monitor.renderer.render(&mut out);
        for _ in 0..1000 {
            monitor.push("m", &[0.1; 960], 2, [1.0, 1.0], false, None);
        }
        let state = monitor.lock_state();
        let buffer = &state.inputs["m"];
        assert_eq!(
            buffer.len(),
            CAPACITY,
            "the stalled device cannot grow the ring"
        );
        monitor.renderer.render(&mut out);
        assert_eq!(buffer.len(), buffer.target(512) - 512);
        assert!(out.iter().all(|&sample| sample == 0.1));
        drop(state);
        // Overflow must not wedge this source: once the consumer makes
        // room, newly delivered audio is admitted and heard again.
        for _ in 0..2 {
            monitor.push("m", &[0.2; 960], 2, [1.0, 1.0], false, None);
        }
        for _ in 0..3 {
            monitor.renderer.render(&mut out);
        }
        assert!(out.iter().all(|&sample| sample == 0.2));

        // Wrap both positions as well as the physical ring, with paired
        // channel values making torn frames visible. Push, render, status
        // and source churn run concurrently; none can lend an owning value
        // to the callback.
        monitor.remove("m");
        monitor.push("m", &[], 2, [1.0; 2], false, None);
        {
            let mut state = monitor.lock_state();
            state.opened = true;
            state.inputs["m"]
                .read
                .store(usize::MAX - 255, Ordering::Relaxed);
            state.inputs["m"]
                .write
                .store(usize::MAX - 255, Ordering::Relaxed);
        }
        let start = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut out = [0.0; 256];
                start.wait();
                HEAP.with(|heap| heap.set(Some([0; 3])));
                for _ in 0..4000 {
                    monitor.renderer.render(&mut out);
                    assert!(
                        out.as_chunks::<2>()
                            .0
                            .iter()
                            .all(|[left, right]| *left == -*right)
                    );
                    std::thread::yield_now();
                }
                let heap = HEAP.with(|heap| heap.take().unwrap());
                assert_eq!(heap, [0; 3], "4000 renders with concurrent source churn");
            });
            scope.spawn(|| {
                start.wait();
                for _ in 0..2000 {
                    let status = monitor.status().unwrap();
                    assert!(
                        status.buffered_ms <= CAPACITY as f64 * 1000.0 / f64::from(SAMPLE_RATE)
                    );
                    assert!(status.rms_db.iter().all(|db| db.is_finite()));
                    // Equal-and-opposite stereo has equal peaks and RMS;
                    // status must not reset one side in a later callback.
                    assert_eq!(status.peak_db[0], status.peak_db[1]);
                    assert_eq!(status.rms_db[0], status.rms_db[1]);
                    std::thread::yield_now();
                }
            });
            let mut samples = [0.25, -0.25].repeat(480);
            start.wait();
            for i in 0..2000 {
                let value = (i % 17) as f32 / 32.0;
                for frame in samples.as_chunks_mut::<2>().0 {
                    *frame = [value, -value];
                }
                monitor.push("m", &samples, 2, [1.0; 2], false, None);
                if i % 20 == 0 {
                    monitor.push("other", &samples, 2, [1.0; 2], false, None);
                    monitor.remove("other");
                }
                std::thread::yield_now();
            }
        });
        monitor.remove("m");
        monitor.reclaim(&mut monitor.lock_state());
        assert!(monitor.lock_state().retired.is_empty());
    }

    #[test]
    fn targets_cap_and_decay_sparse_bursts_flush_and_trims_taper() {
        let make = || {
            let mut m = Monitor::new("default", Arc::default());
            Arc::get_mut(&mut m.renderer).unwrap().silent = false;
            m
        };

        // Chunk target is capped at MAX_CHUNK and decays on smaller chunks.
        let monitor = make();
        monitor.push("big", &[0.1; 10_000], 1, [1.0; 2], false, None);
        assert_eq!(
            monitor.lock_state().inputs["big"]
                .chunk
                .load(Ordering::Relaxed),
            MAX_CHUNK
        );
        for _ in 0..20 {
            monitor.push("big", &[0.1; 480], 1, [1.0; 2], false, None);
        }
        assert!(
            monitor.lock_state().inputs["big"]
                .chunk
                .load(Ordering::Relaxed)
                < MAX_CHUNK
        );

        // A short sparse burst below target flushes without bumping margin.
        let monitor = make();
        let mut out = [0.0; 256];
        monitor.renderer.render(&mut out);
        monitor.push("alert", &[0.5; 200], 1, [1.0; 2], false, None);
        let mut heard = 0usize;
        for _ in 0..30 {
            monitor.renderer.render(&mut out);
            heard += out
                .as_chunks::<2>()
                .0
                .iter()
                .filter(|f| f[0] == 0.5)
                .count();
        }
        assert_eq!(heard, 200);
        assert_eq!(monitor.renderer.underruns.load(Ordering::Relaxed), 0);
        {
            let state = monitor.lock_state();
            let buf = &state.inputs["alert"];
            assert_eq!(buf.margin.load(Ordering::Relaxed), FIRST_MARGIN);
            assert_eq!(buf.len(), 0);
            assert!(buf.waiting.load(Ordering::Relaxed));
        }

        // Mid-playback excess trim crossfades instead of hard-stepping.
        let monitor = make();
        let mut out = vec![0.0; 2 * 512];
        monitor.renderer.render(&mut out);
        for _ in 0..3 {
            monitor.push("m", &[0.5; 480], 1, [1.0; 2], false, None);
        }
        monitor.renderer.render(&mut out);
        for _ in 0..10 {
            monitor.push("m", &[-0.5; 480], 1, [1.0; 2], false, None);
        }
        monitor.renderer.render(&mut out);
        let frames = out.as_chunks::<2>().0;
        assert!(frames[0][0] > 0.0 && frames[0][0] < 0.5, "{:?}", frames[0]);
        assert!(
            frames[TRIM_FADE - 1][0] > -0.5 && frames[TRIM_FADE - 1][0] < 0.0,
            "{:?}",
            frames[TRIM_FADE - 1]
        );
        assert_eq!(frames[TRIM_FADE], [-0.5, -0.5]);

        // Margin decays back toward FIRST_MARGIN after steady playback.
        monitor.lock_state().inputs["m"]
            .margin
            .store(FIRST_MARGIN + MARGIN_STEP, Ordering::Relaxed);
        let mut block = vec![0.0; 2 * 480];
        for _ in 0..=(DECAY_FRAMES / 480) {
            monitor.push("m", &[0.1; 480], 1, [1.0; 2], false, None);
            monitor.renderer.render(&mut block);
        }
        assert_eq!(
            monitor.lock_state().inputs["m"]
                .margin
                .load(Ordering::Relaxed),
            FIRST_MARGIN
        );

        // Output is clamped to [-1, 1] while metering sees the hot peak, and
        // a busy render epoch does not spin forever or drop peaks.
        let monitor = make();
        let mut out = [0.0; 256];
        for _ in 0..3 {
            monitor.push("hot", &[2.0; 480], 1, [1.0, -1.0], false, None);
        }
        monitor.renderer.render(&mut out);
        assert!(out.as_chunks::<2>().0.iter().all(|f| *f == [1.0, -1.0]));
        let levels = monitor.renderer.levels(&mut monitor.lock_state());
        assert!(levels[0].0 > 5.0 && levels[1].0 > 5.0, "{levels:?}");

        monitor.renderer.meters[0]
            .peak
            .store(0.5_f32.to_bits(), Ordering::SeqCst);
        monitor.renderer.epoch.fetch_add(1, Ordering::SeqCst);
        let reading = Rendering(&monitor.renderer.epoch);
        assert!(monitor.renderer.sample_levels().is_none());
        drop(reading);
        assert_eq!(monitor.renderer.sample_levels().unwrap().0[0], 0.5);
    }
}
