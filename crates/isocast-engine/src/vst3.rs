//! Native VST3 audio filter stage in the engine.
//!
//! Like [`crate::wasm::vst2`], the mixer thread never spawns, waits on, or
//! reaps a helper process. Each active `kind = "vst3"` filter sends 10 ms
//! (`480`-frame) interleaved stereo blocks (plus an optional time-aligned
//! stereo sidechain block) to a dedicated worker thread, which talks to the
//! daemon-managed `isocast-vst3` helper through [`Provider`] / [`Host`].
//!
//! Total latency is `IPC_LATENCY` (2 blocks = 960 frames = 20 ms) plus the
//! plugin's own reported `latency_samples` (capped at 1 s). A matching dry
//! ring buffer of length `IPC_LATENCY + plugin_latency` keeps fallback audio
//! sample-aligned whenever a reply is late, bypassed (during `setState` /
//! `getState`), or absent after a helper crash.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use isocast_protocol::Vst3Filter;
use isocast_protocol::api::PluginFilterState;

use crate::SAMPLE_RATE;
use crate::audio_filter::clean_filtered_sample;
use crate::wasm::{FilterStats, Place, Reports};

/// Frames per IPC block (10 ms at 48 kHz).
pub const FRAMES: usize = crate::source::AUDIO_CHUNK as usize;
/// Interleaved stereo `f32` samples per IPC block.
pub const STEREO_SAMPLES: usize = FRAMES * 2;
/// One interleaved stereo block (`[L0, R0, L1, R1, ...]`).
pub type Samples = [f32; STEREO_SAMPLES];
/// Blocks of buffering between filling an input block and reading its reply.
pub const IPC_BLOCKS: usize = 2;
/// Fixed IPC round-trip latency in frames (20 ms at 48 kHz).
pub const IPC_LATENCY: usize = FRAMES * IPC_BLOCKS;
/// Maximum plugin-reported internal latency in samples (1 s at 48 kHz).
pub const MAX_PLUGIN_LATENCY: u32 = SAMPLE_RATE;

/// Upper bound on concurrent VST3 audio worker threads across all chains.
const MAX_WORKERS: usize = 16;
/// Large enough to hold a full lookahead prime for a 1 s plugin without
/// dropping blocks; elements are boxed so the empty ring is under 1 KiB.
const QUEUE: usize = (MAX_PLUGIN_LATENCY as usize / FRAMES) + IPC_BLOCKS + 8;
/// Short linear ramp (~1.3 ms) when returning from dry fallback to wet audio.
const CROSSFADE_FRAMES: usize = 64;
/// One 480-frame block at 48 kHz is 10 ms of real time.
const SLOW_BLOCK: Duration = Duration::from_millis(10);
/// Consecutive slow blocks before retiring a helper to protect CPU headroom.
const MAX_SLOW_BLOCKS: usize = 25;

/// Configuration handed to the daemon's [`Provider`] for one VST3 filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub source_id: String,
    pub filter_key: String,
    pub plugin: String,
    pub class_id: Option<String>,
    pub plugin_name: Option<String>,
    pub sidechain_enabled: bool,
    pub state: Option<String>,
    pub controller_state: Option<String>,
    /// `true` for the main program mixer, which shares the primary helper
    /// (the one owning the native editor window and `vst3_params` /
    /// `vst3_set_param`). Extra canvases, WHEP monitors, and filtered ISOs
    /// pass `false` so their audio streams never interleave.
    pub primary: bool,
}

/// Metadata returned for one processed audio block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reply {
    pub latency_samples: u32,
    pub bypassed: bool,
}

/// One audio-channel lease to an isolated `isocast-vst3` helper, called only
/// on the engine's dedicated VST3 worker thread.
pub trait Host: Send {
    /// Plugin-reported internal latency in samples right after opening.
    fn initial_latency(&self) -> u32;

    /// Process one 480-frame interleaved stereo block in place, with optional
    /// time-aligned interleaved stereo sidechain and optional DSP reset.
    fn process(
        &mut self,
        number: u64,
        reset: bool,
        samples: &mut Samples,
        sidechain: Option<&Samples>,
    ) -> io::Result<Reply>;

    /// Apply updated `sidechain_enabled`, `state`, or `controller_state` for
    /// the same `(plugin, class_id)`. Implementations skip values that already
    /// match what the helper holds.
    fn update(&mut self, spec: &Spec) -> io::Result<()>;
}

/// Installed by `isocastd` at startup to open `isocast-vst3` audio leases.
pub trait Provider: Send + Sync + 'static {
    fn open(&self, spec: &Spec) -> io::Result<Box<dyn Host>>;
}

static PROVIDER: OnceLock<Arc<dyn Provider>> = OnceLock::new();
static ACTIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);

/// Register the daemon's VST3 helper provider. Subsequent calls are ignored.
pub fn install_provider(provider: Arc<dyn Provider>) {
    let _ = PROVIDER.set(provider);
}

struct Permit;

impl Permit {
    fn acquire() -> Option<Self> {
        let mut cur = ACTIVE_WORKERS.load(Ordering::Acquire);
        loop {
            if cur >= MAX_WORKERS {
                return None;
            }
            match ACTIVE_WORKERS.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        ACTIVE_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct InBlock {
    pub(crate) number: u64,
    pub(crate) reset: bool,
    pub(crate) main: Samples,
    pub(crate) has_sidechain: bool,
    pub(crate) sidechain: Samples,
}

pub(crate) struct OutBlock {
    pub(crate) number: u64,
    pub(crate) bypassed: bool,
    pub(crate) samples: Samples,
}

struct Connected {
    running: Box<Running>,
    rx: Receiver<Box<InBlock>>,
    tx: SyncSender<Box<OutBlock>>,
    reported_latency: Arc<AtomicU32>,
}

struct WorkerCtx {
    provider: Arc<dyn Provider>,
    initial: Spec,
    pending_spec: Arc<Mutex<Option<Spec>>>,
    reported_latency: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    stats: Arc<FilterStats>,
    reports: Arc<Reports>,
    _permit: Arc<Permit>,
    input: Receiver<Box<InBlock>>,
    output: SyncSender<Box<OutBlock>>,
}

impl WorkerCtx {
    fn alive(&self) -> bool {
        !self.stop.load(Ordering::Acquire)
    }

    fn label(&self) -> &str {
        self.initial
            .plugin_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("vst3")
    }

    fn run(self) {
        let result = self.run_inner();
        if let Err(err) = result
            && self.alive()
        {
            let reason = format!("VST3 helper failed: {err}");
            self.stats.failure(&reason);
            self.stats
                .state(PluginFilterState::Off, Some(reason.clone()));
            self.reports.warn(format!(
                "{} ({}): {reason}; passing dry audio",
                self.stats.path,
                self.label()
            ));
        }
    }

    fn run_inner(&self) -> io::Result<()> {
        if !self.alive() {
            return Ok(());
        }
        let mut host = self.provider.open(&self.initial)?;
        if !self.alive() {
            return Ok(());
        }
        let newer = self
            .pending_spec
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(newer) = newer {
            host.update(&newer)?;
        }
        let mut latency = host.initial_latency().min(MAX_PLUGIN_LATENCY);
        self.reported_latency.store(latency, Ordering::Release);
        self.stats.state(PluginFilterState::Running, None);

        let mut last_number: Option<u64> = None;
        let mut slow = 0usize;
        let mut warned_nan = false;
        let mut batch: VecDeque<Box<InBlock>> = VecDeque::new();

        while self.alive() {
            if batch.is_empty() {
                let Ok(first) = self.input.recv() else {
                    break;
                };
                batch.push_back(first);
            }
            while let Ok(more) = self.input.try_recv() {
                batch.push_back(more);
            }
            if !self.alive() {
                break;
            }
            let newer = self
                .pending_spec
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(newer) = newer {
                host.update(&newer)?;
            }
            // If blocks piled up while opening or applying state, drop only
            // ones older than the plugin's own prime window so high-latency
            // plugins still fill their internal delay line.
            let keep = IPC_BLOCKS + (latency as usize).div_ceil(FRAMES) + 4;
            let mut dropped_any = false;
            while batch.len() > keep {
                batch.pop_front();
                dropped_any = true;
            }
            let Some(mut block) = batch.pop_front() else {
                continue;
            };
            let discontinuous =
                dropped_any || last_number.is_some_and(|prev| block.number != prev + 1);
            let reset = block.reset || discontinuous;
            let sc = block.has_sidechain.then_some(&block.sidechain);
            let start = Instant::now();
            let reply = host.process(block.number, reset, &mut block.main, sc)?;
            let elapsed = start.elapsed();
            last_number = Some(block.number);

            let next_latency = reply.latency_samples.min(MAX_PLUGIN_LATENCY);
            if next_latency != latency {
                latency = next_latency;
                self.reported_latency.store(latency, Ordering::Release);
            }

            if !reply.bypassed {
                let mut saw_non_finite = false;
                for sample in &mut block.main {
                    if !sample.is_finite() {
                        saw_non_finite = true;
                    }
                    *sample = clean_filtered_sample(*sample);
                }
                if saw_non_finite && !warned_nan {
                    warned_nan = true;
                    self.reports.warn(format!(
                        "{} ({}): VST3 plugin emitted non-finite samples; replaced with silence",
                        self.stats.path,
                        self.label()
                    ));
                }
                if elapsed >= SLOW_BLOCK {
                    slow += 1;
                    if slow >= MAX_SLOW_BLOCKS {
                        return Err(io::Error::other(format!(
                            "{MAX_SLOW_BLOCKS} slow VST3 blocks in a row"
                        )));
                    }
                } else {
                    slow = 0;
                }
                self.stats.call(elapsed, 0);
            }

            let _ = self.output.try_send(Box::new(OutBlock {
                number: block.number,
                bypassed: reply.bypassed,
                samples: block.main,
            }));
        }
        Ok(())
    }
}

pub(crate) struct Running {
    input: SyncSender<Box<InBlock>>,
    output: Receiver<Box<OutBlock>>,
    pending_spec: Arc<Mutex<Option<Spec>>>,
    reported_latency: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    _permit: Option<Arc<Permit>>,
    plugin_latency: usize,
    dry_ring: VecDeque<[f32; 2]>,
    in_main: Samples,
    in_sc: Samples,
    in_has_sc: bool,
    pending_reset: bool,
    early: Option<Box<OutBlock>>,
    current_wet: Option<Box<Samples>>,
    prev_wet: Option<bool>,
    was_wet: Option<bool>,
    epoch_start: u64,
    number: u64,
    offset: usize,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Running {
    fn open(
        spec: Spec,
        stats: Arc<FilterStats>,
        reports: Arc<Reports>,
    ) -> Result<Box<Self>, &'static str> {
        let provider = PROVIDER.get().ok_or("no local VST3 host")?.clone();
        let permit = Arc::new(Permit::acquire().ok_or("all VST3 workers are busy")?);
        let Connected {
            running,
            rx,
            tx,
            reported_latency,
        } = Self::connect(Some(permit.clone()));
        let pending_spec = running.pending_spec.clone();
        let stop = running.stop.clone();
        stats.state(
            PluginFilterState::Restarting,
            Some("starting VST3 helper".into()),
        );
        let panic_stats = stats.clone();
        let panic_reports = reports.clone();
        let panic_stop = stop.clone();
        let ctx = WorkerCtx {
            provider,
            initial: spec,
            pending_spec,
            reported_latency,
            stop,
            stats,
            reports,
            _permit: permit,
            input: rx,
            output: tx,
        };
        std::thread::Builder::new()
            .name("VST3 audio".into())
            .spawn(move || {
                if let Err(reason) = isocast_diagnostics::contain("VST3 audio", || ctx.run())
                    && !panic_stop.load(Ordering::Acquire)
                {
                    panic_stats.failure(&reason);
                    panic_stats.state(PluginFilterState::Off, Some(reason.clone()));
                    panic_reports.warn(format!(
                        "{} (vst3): {reason}; passing dry audio",
                        panic_stats.path
                    ));
                }
            })
            .map_err(|_| "could not start VST3 worker thread")?;
        Ok(running)
    }

    fn connect(permit: Option<Arc<Permit>>) -> Connected {
        let (input, rx) = mpsc::sync_channel(QUEUE);
        let (tx, output) = mpsc::sync_channel(QUEUE);
        let reported_latency = Arc::new(AtomicU32::new(0));
        let mut dry_ring = VecDeque::with_capacity(IPC_LATENCY);
        dry_ring.resize(IPC_LATENCY, [0.0; 2]);
        let running = Box::new(Self {
            input,
            output,
            pending_spec: Arc::new(Mutex::new(None)),
            reported_latency: reported_latency.clone(),
            stop: Arc::new(AtomicBool::new(false)),
            _permit: permit,
            plugin_latency: 0,
            dry_ring,
            in_main: [0.0; STEREO_SAMPLES],
            in_sc: [0.0; STEREO_SAMPLES],
            in_has_sc: false,
            pending_reset: false,
            early: None,
            current_wet: None,
            prev_wet: None,
            was_wet: None,
            epoch_start: 0,
            number: 0,
            offset: 0,
        });
        Connected {
            running,
            rx,
            tx,
            reported_latency,
        }
    }

    fn is_new(&self) -> bool {
        self.epoch_start == 0 && self.number == 0 && self.offset == 0
    }

    fn latency(&self) -> usize {
        IPC_LATENCY + self.plugin_latency
    }

    fn update_spec(&self, spec: Spec) {
        *self.pending_spec.lock().unwrap_or_else(|e| e.into_inner()) = Some(spec);
    }

    fn poll(&mut self) {
        let next = self
            .reported_latency
            .load(Ordering::Acquire)
            .min(MAX_PLUGIN_LATENCY) as usize;
        if next != self.plugin_latency {
            self.plugin_latency = next;
            self.reset();
        }
    }

    fn reset(&mut self) {
        let len = IPC_LATENCY + self.plugin_latency;
        self.dry_ring.clear();
        self.dry_ring.resize(len, [0.0; 2]);
        self.in_main.fill(0.0);
        self.in_sc.fill(0.0);
        self.in_has_sc = false;
        self.pending_reset = true;
        self.early = None;
        self.current_wet = None;
        self.prev_wet = None;
        self.was_wet = None;
        // Skip past any in-flight replies from before the gap or privacy cut.
        self.number = self.number.saturating_add(QUEUE as u64 + 4);
        self.epoch_start = self.number;
        self.offset = 0;
    }

    fn receive(&mut self) {
        if self.number < self.epoch_start + IPC_BLOCKS as u64 {
            self.current_wet = None;
            self.prev_wet = None;
            self.was_wet = None;
            return;
        }
        let due = self.number - IPC_BLOCKS as u64;
        let mut got = None;
        for _ in 0..=QUEUE {
            let Some(block) = self.early.take().or_else(|| self.output.try_recv().ok()) else {
                break;
            };
            if block.number == due {
                if !block.bypassed {
                    got = Some(Box::new(block.samples));
                }
                break;
            }
            if block.number > due {
                self.early = Some(block);
                break;
            }
        }
        self.prev_wet = self.was_wet;
        self.was_wet = Some(got.is_some());
        self.current_wet = got;
    }

    fn process(&mut self, samples: &mut [f32], channels: usize, key: Option<&[f32]>) {
        for (k, frame) in samples.chunks_exact_mut(channels).enumerate() {
            if self.offset == 0 {
                self.receive();
            }
            let stereo = [frame[0], frame[channels - 1]];
            let dry = self.dry_ring.pop_front().unwrap_or([0.0; 2]);
            self.dry_ring.push_back(stereo);

            let i = self.offset * 2;
            self.in_main[i] = stereo[0];
            self.in_main[i + 1] = stereo[1];
            if let Some(sc) = key {
                self.in_sc[i] = sc
                    .get(k * 2)
                    .copied()
                    .map(clean_filtered_sample)
                    .unwrap_or(0.0);
                self.in_sc[i + 1] = sc
                    .get(k * 2 + 1)
                    .copied()
                    .map(clean_filtered_sample)
                    .unwrap_or(0.0);
                self.in_has_sc = true;
            } else {
                self.in_sc[i] = 0.0;
                self.in_sc[i + 1] = 0.0;
            }

            let out = if let Some(wet) = &self.current_wet {
                let w = [wet[i], wet[i + 1]];
                if self.prev_wet == Some(false) && self.offset < CROSSFADE_FRAMES {
                    let t = (self.offset + 1) as f32 / CROSSFADE_FRAMES as f32;
                    [dry[0] + (w[0] - dry[0]) * t, dry[1] + (w[1] - dry[1]) * t]
                } else {
                    w
                }
            } else {
                dry
            };

            if channels == 1 {
                frame[0] = 0.5 * (out[0] + out[1]);
            } else {
                frame[0] = out[0];
                frame[1] = out[1];
            }

            self.offset += 1;
            if self.offset == FRAMES {
                let block = Box::new(InBlock {
                    number: self.number,
                    reset: std::mem::take(&mut self.pending_reset),
                    main: self.in_main,
                    has_sidechain: std::mem::take(&mut self.in_has_sc),
                    sidechain: self.in_sc,
                });
                let _ = self.input.try_send(block);
                self.number += 1;
                self.offset = 0;
            }
        }
    }
}

/// One `kind = "vst3"` link in an [`crate::audio_filter::AudioChain`].
pub(crate) struct Vst3Processor {
    source_id: String,
    filter_key: String,
    channels: usize,
    runs_in: &'static str,
    primary: bool,
    identity: Option<(String, Option<String>)>,
    last_spec: Option<Spec>,
    sidechain: Option<String>,
    running: Option<Box<Running>>,
    stats: Arc<FilterStats>,
    reports: Arc<Reports>,
}

impl Vst3Processor {
    pub(crate) fn new(
        settings: &Vst3Filter,
        filter_key: &str,
        channels: usize,
        place: &Place,
        index: usize,
    ) -> Self {
        let stats = Arc::new(FilterStats::new(
            place.path(index),
            "vst3".to_string(),
            place.runs_in,
        ));
        place.reports.register(&stats);
        let mut proc = Self {
            source_id: place.source_id.clone(),
            filter_key: filter_key.to_string(),
            channels,
            runs_in: place.runs_in,
            primary: place.primary,
            identity: None,
            last_spec: None,
            sidechain: None,
            running: None,
            stats,
            reports: place.reports.clone(),
        };
        proc.set(settings);
        proc
    }

    pub(crate) fn set(&mut self, settings: &Vst3Filter) {
        // Filtered ISO stages have no access to other sources' audio.
        let sidechain = if self.runs_in == "iso" {
            None
        } else {
            settings.sidechain_source.clone()
        };
        self.sidechain = sidechain;
        let Some(plugin) = settings.plugin.as_deref().filter(|p| !p.trim().is_empty()) else {
            self.identity = None;
            self.last_spec = None;
            self.running = None;
            self.stats
                .state(PluginFilterState::Off, Some("no plugin selected".into()));
            return;
        };
        let class_id = settings.class_id.as_ref().map(|c| c.to_ascii_uppercase());
        let identity = (plugin.to_string(), class_id.clone());
        let spec = Spec {
            source_id: self.source_id.clone(),
            filter_key: self.filter_key.clone(),
            plugin: plugin.to_string(),
            class_id,
            plugin_name: settings.plugin_name.clone(),
            sidechain_enabled: self.sidechain.is_some(),
            state: settings.state.clone(),
            controller_state: settings.controller_state.clone(),
            primary: self.primary,
        };
        if self.identity.as_ref() == Some(&identity) {
            if self.last_spec.as_ref() != Some(&spec) {
                self.last_spec = Some(spec.clone());
                if let Some(running) = &self.running {
                    running.update_spec(spec);
                }
            }
            return;
        }
        self.identity = Some(identity);
        self.last_spec = Some(spec.clone());
        self.running = None;
        if !(1..=2).contains(&self.channels) {
            let reason = "VST3 filters support mono and stereo sources only".to_string();
            self.stats
                .state(PluginFilterState::Off, Some(reason.clone()));
            self.reports.warn(format!(
                "{} (vst3): {reason}; passing dry audio",
                self.stats.path
            ));
            return;
        }
        match Running::open(spec, self.stats.clone(), self.reports.clone()) {
            Ok(running) => self.running = Some(running),
            Err(why) => {
                self.stats
                    .state(PluginFilterState::Off, Some(why.to_string()));
                self.reports.warn(format!(
                    "{} (vst3): {why}; passing dry audio",
                    self.stats.path
                ));
            }
        }
    }

    pub(crate) fn latency(&self) -> usize {
        self.running.as_ref().map_or(0, |r| r.latency())
    }

    pub(crate) fn needs_lookahead(&self) -> bool {
        self.running.as_ref().is_some_and(|r| r.is_new())
    }

    pub(crate) fn sidechain(&self) -> Option<&str> {
        self.running.as_ref()?;
        self.sidechain.as_deref()
    }

    pub(crate) fn poll(&mut self) {
        if let Some(running) = &mut self.running {
            running.poll();
        }
    }

    pub(crate) fn reset(&mut self) {
        if let Some(running) = &mut self.running {
            running.reset();
        }
    }

    pub(crate) fn process(&mut self, samples: &mut [f32], channels: usize, key: Option<&[f32]>) {
        if let Some(running) = &mut self.running {
            running.process(samples, channels, key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wet_and_dry_fallback_align_with_plugin_latency_and_sidechain() {
        let Connected {
            mut running,
            rx: req_rx,
            tx: rep_tx,
            reported_latency: reported,
        } = Running::connect(None);
        let plugin_lat = 300usize;
        reported.store(plugin_lat as u32, Ordering::Release);
        running.poll();
        assert_eq!(running.latency(), IPC_LATENCY + plugin_lat);

        // Simulated plugin with 300-sample internal delay that adds sidechain
        // to main (scaled by 2) so we can verify exact sample alignment.
        let mut plugin_delay: VecDeque<[f32; 2]> = VecDeque::from(vec![[0.0; 2]; plugin_lat]);
        let total_blocks = 6usize;
        let mut out_all = Vec::new();
        for b in 0..total_blocks {
            let mut main = vec![0.0f32; STEREO_SAMPLES];
            let mut sc = vec![0.0f32; STEREO_SAMPLES];
            for k in 0..FRAMES {
                let t = b * FRAMES + k;
                let v = (t + 1) as f32 * 0.0001;
                main[k * 2] = v;
                main[k * 2 + 1] = v;
                sc[k * 2] = if t == 100 { 0.5 } else { 0.0 };
                sc[k * 2 + 1] = sc[k * 2];
            }
            running.process(&mut main, 2, Some(&sc));
            out_all.extend_from_slice(&main);

            let req = req_rx.try_recv().expect("block queued");
            assert!(req.has_sidechain);
            let mut y = [0.0f32; STEREO_SAMPLES];
            for k in 0..FRAMES {
                let d = plugin_delay.pop_front().unwrap();
                y[k * 2] = d[0];
                y[k * 2 + 1] = d[1];
                let m = req.main[k * 2];
                let s = req.sidechain[k * 2];
                plugin_delay.push_back([m + s, m + s]);
            }
            // Bypass block 2 (emitted during b == 4) to verify dry alignment.
            let bypassed = b == 2;
            rep_tx
                .try_send(Box::new(OutBlock {
                    number: req.number,
                    bypassed,
                    samples: y,
                }))
                .unwrap();
        }

        let total_lat = IPC_LATENCY + plugin_lat;
        // Input frame t = 100 (with sidechain impulse 0.5) lands at 100 + total_lat.
        let got_100 = out_all[(100 + total_lat) * 2];
        let want_100 = 101.0 * 0.0001 + 0.5;
        assert!(
            (got_100 - want_100).abs() < 1e-6,
            "got {got_100}, want {want_100}"
        );

        // During b == 4 (output indices 1920..2400), block 2 was bypassed so
        // dry fallback must equal input at (idx - total_lat).
        let idx = 2000usize;
        let t = idx - total_lat;
        let got_dry = out_all[idx * 2];
        let want_dry = (t + 1) as f32 * 0.0001;
        assert!(
            (got_dry - want_dry).abs() < 1e-6,
            "got {got_dry}, want {want_dry}"
        );

        // Reset discards queued history and marks the next request with reset.
        running.reset();
        let mut silence = vec![0.0f32; STEREO_SAMPLES];
        running.process(&mut silence, 2, None);
        assert!(silence.iter().all(|&s| s == 0.0));
        let req = req_rx.try_recv().expect("post-reset block");
        assert!(req.reset);
        assert!(!req.has_sidechain);
    }
}
