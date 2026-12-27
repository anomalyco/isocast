//! Live audio alert monitor ("Mic watch") for `isocastd`.
//!
//! Runs only while a stream is live or a recording is running and not paused.
//! Driven by the engine's existing 20 Hz `EngineEvent::Levels` stream and
//! lifecycle events. Each batch carries the individual 50 ms microphone
//! readings since the last tick. Idle or disabled checks use an atomic flag.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use isocast_engine::Time;
use isocast_engine::cover::Cover;
use isocast_engine::record::MicFrame;
use isocast_protocol::api::{AudioLevel, Event, SourceRun, SourceStatus};
use isocast_protocol::hotkeys::Arguments;
use isocast_protocol::mic_watch::{
    AudioAlert, AudioAlertKind, AudioAlertProblem, AudioAlertState, AudioAlertsSettings,
    DIGITAL_SILENCE_DB, audio_alert_problems,
};
use isocast_protocol::stream::StreamState;
use isocast_protocol::{CanvasId, PROGRAM, Scene, Setup, SourceKind};
use parking_lot::Mutex;

use crate::{Daemon, State, streams::Output};

/// Trailing window examined for speech-like energy on a muted microphone.
const TALKING_WINDOW: Duration = Duration::from_secs(3);
/// Accumulated qualifying speech duration within [`TALKING_WINDOW`] needed to
/// raise `talking_while_muted`.
const TALKING_ACTIVE_REQUIRED: Duration = Duration::from_millis(1500);
/// Shorter speech duration on an unmuted companion microphone (within
/// [`TALKING_WINDOW`]) that counts as already capturing the speaker, so a
/// slightly delayed duplicate or main mic still suppresses a false
/// `talking_while_muted` alert on a muted spare mic.
const LIVE_MIC_SPEECH_REQUIRED: Duration = Duration::from_millis(500);
/// Minimum 50 ms frame RMS (dBFS) to count as talking.
const TALKING_RMS_DB: f64 = -40.0;
/// Speech must also sit this far above a steady background noise floor once
/// one has been observed.
const TALKING_ABOVE_FLOOR_DB: f64 = 6.0;
/// Maximum 50 ms frame crest factor (`peak_db - rms_db`) for speech; sharp
/// mechanical keyboard / mouse clicks sit higher and are rejected.
const MAX_SPEECH_CREST_DB: f64 = 15.0;
/// Minimum contiguous run length of qualifying frames to count as a spoken
/// syllable rather than an isolated click or tap.
const MIN_SYLLABLE_DURATION: Duration = Duration::from_millis(150);
/// Minimum 90th-minus-10th percentile RMS spread (dB) across qualifying frames
/// when speech occurs in a single unbroken run; rejects steady fans/hum even
/// right after they switch on.
const MIN_ACTIVE_MODULATION_DB: f64 = 3.5;
/// Trailing window used to estimate each microphone's ambient noise floor.
const NOISE_FLOOR_WINDOW: Duration = Duration::from_secs(6);
/// Minimum span of samples before applying the adaptive noise-floor lift.
const NOISE_FLOOR_MIN_SPAN: Duration = Duration::from_secs(4);

/// Peak level at or below this (in dBFS) counts as a silent program mix.
/// Catches digital silence (`-120 dBFS`), 16-bit dither (`-90 dBFS`) and
/// dead mixes without nagging on an unmuted microphone's quiet-room floor.
const SILENT_PROGRAM_PEAK_DB: f64 = -80.0;

/// Minimum quiet period before the same `(kind, source)` alert can repeat.
const ALERT_COOLDOWN: Duration = Duration::from_secs(60);

/// Time represented by one measured frame, even on a late meter tick.
const NOMINAL_TICK: Duration = MicFrame::DURATION;

/// Thread-safe daemon owner for Mic watch.
///
/// Lock order: daemon state, then engine snapshots, then Mic watch.
/// Both Mic watch locks are leaf locks: no engine calls or event publication
/// while holding either, even when the engine stops and clears source health.
#[derive(Default)]
pub(crate) struct MicWatch {
    /// True whenever an alert is active or live rolling state has been
    /// accumulated; keeps idle / preview-only `Levels` ticks lock-free.
    has_state: AtomicBool,
    /// Conservative hint that alerts are enabled and a recording session or
    /// running/starting stream may exist. Refreshed under `state` and set
    /// optimistically from lifecycle events so idle preview skips `state.read()`.
    may_be_active: AtomicBool,
    /// Mirrors `Detector::health_seeded` so live ticks lock `inner` once.
    health_seeded: AtomicBool,
    ptt_cache: Mutex<PttCache>,
    inner: Mutex<Detector>,
}

impl MicWatch {
    /// Currently active alerts for `status.audio_alerts`, in deterministic order.
    pub(crate) fn active_alerts(&self) -> Vec<AudioAlert> {
        if !self.has_state.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.inner.lock().active_alerts()
    }

    /// Observe one 20 Hz `levels` batch from the live engine.
    pub(crate) fn on_levels(
        &self,
        state: &State,
        levels: &[AudioLevel],
        mic_frames: &[(String, MicFrame)],
        gate: &Cover,
    ) -> Vec<Event> {
        self.may_be_active
            .store(may_watch(state), Ordering::Release);
        let (recording, active) = output_flags(state);
        if !active {
            if !self.has_state.load(Ordering::Acquire) {
                return Vec::new();
            }
            let mut detector = self.inner.lock();
            let events = detector.deactivate();
            self.has_state.store(false, Ordering::Release);
            return events;
        }
        let Some(setup) = state.setup.as_ref() else {
            if !self.has_state.load(Ordering::Acquire) {
                return Vec::new();
            }
            let mut detector = self.inner.lock();
            let events = detector.deactivate();
            self.has_state.store(false, Ordering::Release);
            return events;
        };
        if setup.audio.alerts.is_all_off() {
            if !self.has_state.load(Ordering::Acquire) {
                return Vec::new();
            }
            let mut detector = self.inner.lock();
            let events = detector.clear_all_no_cooldown();
            self.has_state.store(false, Ordering::Release);
            return events;
        }

        let seed_gen = if self.health_seeded.load(Ordering::Acquire) {
            None
        } else {
            let detector = self.inner.lock();
            (!detector.health_seeded).then_some(detector.engine_gen)
        };
        let health = state
            .engine
            .as_ref()
            .filter(|_| seed_gen.is_some())
            .map(|engine| engine.info().sources);
        let edge = (gate.times(), gate.is_on());
        let mut ctx = Context::from_state_with(state, setup, &self.ptt_cache, edge.1, recording);
        if ctx.settings.silent_program_seconds > 0
            && ctx.programs.iter().any(|canvas| !canvas.is_main())
            && let Some(engine) = &state.engine
        {
            ctx.extra_peaks = engine.take_extra_program_peaks();
        }
        let mut detector = self.inner.lock();
        if let (Some(expected_gen), Some(health)) = (seed_gen, health)
            && detector.engine_gen == expected_gen
            && !detector.health_seeded
        {
            for status in health {
                // A SourceChanged callback may have arrived during info().
                if !detector.source_health.contains_key(&status.source) {
                    detector.record_source_status(&status);
                }
            }
            detector.health_seeded = true;
            self.health_seeded.store(true, Ordering::Release);
        }
        // A Cover change can cross the engine snapshots above. Discard that
        // tick rather than applying the old scene's levels to the new one.
        let mut events = detector.follow_cover(gate);
        if detector.cover == edge && !gate.is_muting() {
            events.extend(detector.observe_levels(
                Instant::now(),
                Utc::now(),
                levels,
                mic_frames,
                &ctx,
            ));
        }
        self.has_state
            .store(detector.has_live_state(), Ordering::Release);
        events
    }

    /// Reconcile active alerts immediately after a setup, scene, pause, stop,
    /// stream, or hotkey-hold change (without waiting for the next `Levels` tick).
    pub(crate) fn sync_with_state(&self, state: &State, gate: &Cover) -> Vec<Event> {
        self.may_be_active
            .store(may_watch(state), Ordering::Release);
        if !self.has_state.load(Ordering::Acquire) {
            return Vec::new();
        }
        if !is_output_active(state) {
            let events = self.inner.lock().deactivate();
            self.has_state.store(false, Ordering::Release);
            return events;
        }
        let Some(setup) = state.setup.as_ref() else {
            let events = self.inner.lock().deactivate();
            self.has_state.store(false, Ordering::Release);
            return events;
        };
        if setup.audio.alerts.is_all_off() {
            let events = self.inner.lock().clear_all_no_cooldown();
            self.has_state.store(false, Ordering::Release);
            return events;
        }
        let edge = (gate.times(), gate.is_on());
        let ctx = Context::from_state(state, setup, &self.ptt_cache, edge.1);
        let mut detector = self.inner.lock();
        let mut events = detector.follow_cover(gate);
        if detector.cover == edge && !gate.is_muting() {
            events.extend(detector.reconcile(Instant::now(), &ctx));
        }
        self.has_state
            .store(detector.has_live_state(), Ordering::Release);
        events
    }

    /// Update cached source health on `Event::SourceChanged`. Never touches
    /// `Daemon::state`, so it is safe from any lock context.
    pub(crate) fn on_source_changed(&self, status: &SourceStatus) -> Vec<Event> {
        let mut detector = self.inner.lock();
        let events = detector.on_source_status(status, Instant::now());
        self.has_state
            .store(detector.has_live_state(), Ordering::Release);
        events
    }

    /// Cover is muting the microphones: drop rolling observations and active
    /// alerts without wiping cached source health or `health_seeded`.
    fn on_cover_muted(&self, gate: &Cover) -> Vec<Event> {
        if !self.has_state.load(Ordering::Acquire) {
            return Vec::new();
        }
        let mut detector = self.inner.lock();
        let mut events = detector.follow_cover(gate);
        events.extend(detector.deactivate());
        self.has_state.store(false, Ordering::Release);
        events
    }

    /// Clear all alerts and cached source health when the live engine stops.
    pub(crate) fn on_engine_stopped(&self) -> Vec<Event> {
        let mut detector = self.inner.lock();
        let events = detector.deactivate();
        detector.source_health.clear();
        detector.health_seeded = false;
        detector.engine_gen = detector.engine_gen.wrapping_add(1);
        self.health_seeded.store(false, Ordering::Release);
        self.has_state.store(false, Ordering::Release);
        events
    }
}

impl Daemon {
    /// Active audio alerts paired with their actionable fix text and JSON
    /// merge patch, ready for `overview.problems`.
    pub(crate) fn audio_alert_problems(&self) -> Vec<AudioAlertProblem> {
        let state = self.state.read();
        let alerts = self.mic_watch.active_alerts();
        audio_alert_problems(&alerts, state.setup.as_ref())
    }

    /// The cover silences the microphones on purpose: nothing to alert about.
    fn muted_by_cover(&self) -> bool {
        self.cover.gate.is_muting()
    }

    /// Feed a `Levels` batch into Mic watch and publish any resulting
    /// `audio_alert` events outside the state lock.
    pub(crate) fn mic_watch_on_levels(
        &self,
        levels: &[AudioLevel],
        mic_frames: &[(String, MicFrame)],
    ) {
        if self.muted_by_cover() {
            let alerts = self.mic_watch.on_cover_muted(&self.cover.gate);
            self.emit_audio_alerts(alerts);
            return;
        }
        if !self.mic_watch.has_state.load(Ordering::Acquire)
            && !self.mic_watch.may_be_active.load(Ordering::Acquire)
        {
            return;
        }
        let alerts = {
            let state = self.state.read();
            self.mic_watch
                .on_levels(&state, levels, mic_frames, &self.cover.gate)
        };
        self.emit_audio_alerts(alerts);
    }

    /// Sync Mic watch with the current daemon state (outside the state lock)
    /// and publish any cleared `audio_alert` events.
    pub(crate) fn mic_watch_sync(&self) {
        let alerts = if self.muted_by_cover() {
            self.mic_watch.on_cover_muted(&self.cover.gate)
        } else {
            let state = self.state.read();
            self.mic_watch.sync_with_state(&state, &self.cover.gate)
        };
        self.emit_audio_alerts(alerts);
    }

    /// React to a published daemon event without risking lock inversion.
    pub(crate) fn mic_watch_on_event(&self, event: &Event) {
        let alerts = match event {
            Event::CoverChanged { .. } => {
                let mut detector = self.mic_watch.inner.lock();
                let events = detector.follow_cover(&self.cover.gate);
                self.mic_watch
                    .has_state
                    .store(detector.has_live_state(), Ordering::Release);
                events
            }
            Event::SourceChanged { status } => self.mic_watch.on_source_changed(status),
            Event::EngineChanged { running: false } => self.mic_watch.on_engine_stopped(),
            Event::Started { .. } | Event::EngineChanged { running: true } => {
                self.mic_watch.may_be_active.store(true, Ordering::Release);
                if let Some(state) = self.state.try_read() {
                    self.mic_watch
                        .may_be_active
                        .store(may_watch(&state), Ordering::Release);
                }
                return;
            }
            Event::SetupChanged { .. }
            | Event::SceneChanged { .. }
            | Event::CanvasSceneChanged { .. }
            | Event::RecordingPaused { .. }
            | Event::Stopped { .. }
            | Event::HotkeyFired { .. }
            | Event::Stream { .. } => {
                if matches!(
                    event,
                    Event::SetupChanged { .. }
                        | Event::RecordingPaused { .. }
                        | Event::Stream { .. }
                ) {
                    self.mic_watch.may_be_active.store(true, Ordering::Release);
                }
                match self.state.try_read() {
                    Some(state) => self.mic_watch.sync_with_state(&state, &self.cover.gate),
                    None => Vec::new(),
                }
            }
            _ => return,
        };
        self.emit_audio_alerts(alerts);
    }

    pub(crate) fn emit_audio_alerts(&self, alerts: Vec<Event>) {
        for alert in alerts {
            crate::diagnostics::event(&alert);
            self.show_log.on_event(&alert);
            self.send_event(alert);
        }
    }
}

/// True while at least one stream is live or a recording is running and not
/// paused (and not finalizing).
pub(crate) fn is_output_active(state: &State) -> bool {
    output_flags(state).1
}

fn output_flags(state: &State) -> (bool, bool) {
    let recording = recording_active(state);
    let streaming = state.streams.iter().any(|(_, output)| {
        matches!(output, Output::Running(stream) if stream.governor_state() == StreamState::Live)
    });
    (recording, recording || streaming)
}

/// Conservative check for whether `mic_watch_on_levels` needs to inspect
/// `State` (includes `Connecting` streams so async `Connecting -> Live` is
/// never missed).
fn may_watch(state: &State) -> bool {
    let alerts_on = state
        .setup
        .as_ref()
        .is_some_and(|setup| !setup.audio.alerts.is_all_off());
    alerts_on
        && (state.session.is_some()
            || state.streams_starting > 0
            || state
                .streams
                .iter()
                .any(|(_, output)| matches!(output, Output::Running(_))))
}

fn recording_active(state: &State) -> bool {
    state.session.as_ref().is_some_and(|session| {
        if session.stop.load(Ordering::SeqCst) || session.files.lock().is_none() {
            return false;
        }
        let paused = state
            .control()
            .and_then(|control| control.pause_status(crate::now()))
            .map_or_else(
                || session.live.lock().as_ref().is_some_and(|l| l.paused),
                |p| p.paused,
            );
        !paused
    })
}

/// True when `warning` is the engine's existing mic-lateness warning
/// (`isocast-engine/src/record/engine.rs`: "its sound arrives N ms late, so it
/// is missing from the program mix…").
fn is_late_audio_warning(warning: Option<&str>) -> bool {
    warning.is_some_and(|w| w.contains("missing from the program mix"))
}

/// True when a scene's id or name clearly identifies a break / intermission
/// screen where a globally muted microphone is muted on purpose.
fn is_break_scene(scene: &Scene) -> bool {
    fn matches_label(raw: &str) -> bool {
        let mut norm = String::with_capacity(raw.len());
        let mut prev_space = true;
        for ch in raw.chars() {
            if ch.is_alphanumeric() {
                for lower in ch.to_lowercase() {
                    norm.push(lower);
                }
                prev_space = false;
            } else if !prev_space {
                norm.push(' ');
                prev_space = true;
            }
        }
        let norm = norm.trim();
        matches!(
            norm,
            "brb"
                | "be right back"
                | "starting soon"
                | "stream starting"
                | "ending"
                | "ending soon"
                | "stream ending"
                | "intermission"
                | "afk"
                | "break"
                | "technical difficulties"
        )
    }

    matches_label(&scene.id) || scene.name.as_deref().is_some_and(matches_label)
}

#[derive(Default)]
struct PttCache {
    revision: u64,
    populated: bool,
    sources: HashSet<String>,
}

impl PttCache {
    fn sources_for(&mut self, revision: u64, setup: &Setup) -> &HashSet<String> {
        if !self.populated || self.revision != revision {
            self.sources.clear();
            let (bindings, _) = setup.hotkeys.usable();
            for binding in bindings.values() {
                if binding.action == "audio.push_to_talk"
                    && let Ok(Arguments::Source(args)) = binding.arguments()
                {
                    self.sources.insert(args.source);
                }
            }
            self.revision = revision;
            self.populated = true;
        }
        &self.sources
    }
}

#[derive(Debug, Clone)]
struct SourceSnapshot {
    id: String,
    is_mic: bool,
    muted: bool,
    held_muted: bool,
    in_program_audio: bool,
    in_iso_audio: bool,
    routed: bool,
    on_air: bool,
    on_break_scene: bool,
    has_ptt: bool,
}

#[derive(Debug, Clone)]
struct Context {
    /// Capture clock when these eligibility conditions were observed.
    at: Time,
    settings: AudioAlertsSettings,
    programs: Vec<CanvasId>,
    extra_peaks: Vec<(CanvasId, Option<f64>)>,
    sources: Vec<SourceSnapshot>,
}

impl Context {
    fn from_state(
        state: &State,
        setup: &Setup,
        ptt_cache: &Mutex<PttCache>,
        covered: bool,
    ) -> Self {
        Self::from_state_with(state, setup, ptt_cache, covered, recording_active(state))
    }

    fn from_state_with(
        state: &State,
        setup: &Setup,
        ptt_cache: &Mutex<PttCache>,
        covered: bool,
        recording: bool,
    ) -> Self {
        let recorded = |canvas: CanvasId| {
            if canvas.is_main() {
                setup.recording.program.enabled
            } else {
                setup
                    .extra_canvas(canvas)
                    .and_then(|c| c.recording.as_ref())
                    .is_some_and(|r| r.enabled)
            }
        };
        let streaming = |canvas| {
            state.streams.iter().any(|(slot, output)| {
                crate::streams::slot_canvas(slot).0 == canvas
                    && matches!(output, Output::Running(s) if s.governor_state() == StreamState::Live)
            })
        };
        let programs = setup
            .canvas_ids()
            .into_iter()
            .filter(|&canvas| (recording && recorded(canvas)) || streaming(canvas))
            .collect();
        Self::for_programs_with(state, setup, ptt_cache, programs, covered, recording)
    }

    #[cfg(test)]
    fn for_programs(
        state: &State,
        setup: &Setup,
        ptt_cache: &Mutex<PttCache>,
        programs: Vec<CanvasId>,
        covered: bool,
    ) -> Self {
        Self::for_programs_with(
            state,
            setup,
            ptt_cache,
            programs,
            covered,
            recording_active(state),
        )
    }

    fn for_programs_with(
        state: &State,
        setup: &Setup,
        ptt_cache: &Mutex<PttCache>,
        programs: Vec<CanvasId>,
        covered: bool,
        recording: bool,
    ) -> Self {
        // A follow-scene mic can be on a break on one canvas and absent
        // from the live scene on another. Only its own placements count.
        let mut shown_on_break: HashMap<&str, bool> = HashMap::new();
        let mut all_on_break = !setup.scenes.is_empty();
        // ISO-only recordings have no program meter to check. Keep the
        // main scene's mic rules, but don't treat it as an active program.
        let canvases = if programs.is_empty() {
            &[CanvasId::Main][..]
        } else {
            &programs
        };
        for &canvas in canvases {
            let scene = state.visible_scene(setup, canvas, covered);
            let scene = if covered {
                scene
            } else {
                scene.or_else(|| setup.scenes.first())
            };
            let Some(scene) = scene else {
                // Black has no scene-bound sound. Global mics still count.
                all_on_break = false;
                continue;
            };
            let on_break = is_break_scene(scene);
            all_on_break &= on_break;
            for id in scene.shown_sources_on(&setup.scenes, canvas) {
                *shown_on_break.entry(id).or_insert(true) &= on_break;
            }
        }
        let held = if state.hotkey_holds.is_empty() {
            BTreeMap::new()
        } else {
            state.held_sources()
        };
        let mut ptt_cache = ptt_cache.lock();
        let ptt_sources = ptt_cache.sources_for(state.revision, setup);
        let sources = setup
            .sources
            .iter()
            .filter(|source| source.kind.has_audio())
            .map(|source| {
                let held_state = held.get(&source.id).copied();
                let muted = held_state.unwrap_or(source.audio.muted);
                let held_muted = held_state == Some(true);
                let sends_out = source.audio.in_program();
                let in_program_audio =
                    sends_out && setup.recording.program.audio.contains(&source.id);
                let in_iso_audio = recording
                    && setup.recording.iso.enabled
                    && setup.recording.iso.sources.iter().any(|video| {
                        setup
                            .recording
                            .iso
                            .source_audio
                            .get(video)
                            .or(setup.recording.iso.audio.as_ref())
                            .is_some_and(|list| list.contains(&source.id))
                    });
                let global = !source.audio.follow_scene || (!covered && setup.scenes.is_empty());
                let shown = shown_on_break.get(source.id.as_str());
                SourceSnapshot {
                    id: source.id.clone(),
                    is_mic: matches!(source.kind, SourceKind::Microphone(_)),
                    muted,
                    held_muted,
                    in_program_audio,
                    in_iso_audio: sends_out && in_iso_audio,
                    routed: sends_out && (in_program_audio || in_iso_audio),
                    on_air: global || shown.is_some(),
                    on_break_scene: if global {
                        all_on_break
                    } else {
                        shown == Some(&true)
                    },
                    has_ptt: ptt_sources.contains(&source.id),
                }
            })
            .collect();
        Self {
            at: crate::now(),
            settings: setup.audio.alerts,
            programs,
            extra_peaks: Vec::new(),
            sources,
        }
    }

    // A single show-wide alert: every active program must be silent.
    // Canvases without an independent mixer share the main program's PCM.
    fn program_peak(&self, main: Option<f64>) -> Option<f64> {
        let mut loudest: Option<f64> = None;
        let mut missing = false;
        for canvas in &self.programs {
            // An independent mixer without a new block cannot establish
            // silence, even if the main canvas is silent.
            let peak = self
                .extra_peaks
                .iter()
                .find(|(id, _)| id == canvas)
                .map_or(main, |(_, peak)| *peak);
            if let Some(peak) = peak {
                loudest = Some(loudest.map_or(peak, |prev| prev.max(peak)));
            } else {
                missing = true;
            }
        }
        loudest.filter(|&peak| !missing || peak > SILENT_PROGRAM_PEAK_DB)
    }

    fn watch_speech(&self, mic: &SourceSnapshot) -> bool {
        self.settings.talking_while_muted
            && mic.muted
            && !mic.held_muted
            && mic.routed
            && mic.on_air
            && !mic.has_ptt
            && !mic.on_break_scene
    }

    fn is_live_mic(&self, mic: &SourceSnapshot) -> bool {
        self.settings.talking_while_muted
            && mic.is_mic
            && !mic.muted
            && mic.routed
            && mic.on_air
            && !mic.on_break_scene
    }
}

#[derive(Debug, Clone, Copy)]
struct SourceHealth {
    run: SourceRun,
    late_warning: bool,
}

/// A poll without PCM neither extends the evidence for silence nor
/// establishes that an already silent input has recovered.
#[derive(Clone, Copy)]
struct Silence {
    since: Instant,
    paused: Option<Instant>,
}

impl Silence {
    fn elapsed(self, now: Instant) -> Duration {
        self.paused
            .unwrap_or(now)
            .saturating_duration_since(self.since)
    }

    fn observe(timer: &mut Option<Self>, now: Instant) -> Duration {
        let timer = timer.get_or_insert(Self {
            since: now,
            paused: None,
        });
        if let Some(paused) = timer.paused.take() {
            timer.since += now.saturating_duration_since(paused);
        }
        timer.elapsed(now)
    }

    fn pause(timer: &mut Option<Self>, now: Instant) {
        if let Some(timer) = timer {
            timer.paused.get_or_insert(now);
        }
    }
}

#[derive(Default)]
struct MicTracker {
    samples: VecDeque<MicFrame>,
    speech_since: Option<Time>,
    digital_silence_since: Option<Silence>,
}

impl MicTracker {
    fn push(&mut self, frame: MicFrame) {
        if self.samples.back().is_some_and(|last| frame.at <= last.at) {
            self.samples.clear();
        }
        while self
            .samples
            .front()
            .is_some_and(|first| frame.at.saturating_since(first.at) >= NOISE_FLOOR_WINDOW)
        {
            self.samples.pop_front();
        }
        self.samples.push_back(frame);
    }

    /// True when the trailing 3 s of muted audio looks like human speech
    /// (above -40 dBFS average, above the ambient floor, non-impulsive,
    /// syllable-length runs summing >= 1.5 s, and non-steady).
    fn is_talking_while_muted(&self) -> bool {
        self.has_speech(TALKING_ACTIVE_REQUIRED, None)
    }

    fn has_speech(&self, required: Duration, ref_now: Option<Time>) -> bool {
        let Some(last) = self.samples.back().map(|s| s.at) else {
            return false;
        };
        if ref_now.is_some_and(|at| at.saturating_since(last) >= TALKING_WINDOW) {
            return false;
        }
        let now = ref_now.map_or(last, |at| if at > last { at } else { last });
        let mut threshold = TALKING_RMS_DB;
        if let Some(oldest) = self.samples.front()
            && now.saturating_since(oldest.at) >= NOISE_FLOOR_MIN_SPAN
        {
            // Skip only isolated single-frame zero dropouts; keep multi-frame
            // zero runs so hard-gated pauses still define the floor instead of
            // letting speech lift the threshold above itself.
            let is_zero = |i: usize| self.samples[i].peak_db <= DIGITAL_SILENCE_DB;
            let len = self.samples.len();
            let mut rms_values: Vec<f64> = (0..len)
                .filter(|&i| {
                    !is_zero(i) || (i > 0 && is_zero(i - 1)) || (i + 1 < len && is_zero(i + 1))
                })
                .map(|i| self.samples[i].rms_db)
                .collect();
            if rms_values.len() >= 20 {
                let floor = percentile(&mut rms_values, 15);
                threshold = threshold.max(floor + TALKING_ABOVE_FLOOR_DB);
            }
        }

        let window: Vec<&MicFrame> = self
            .samples
            .iter()
            .filter(|s| now.saturating_since(s.at) < TALKING_WINDOW)
            .collect();

        let qualifies: Vec<bool> = window
            .iter()
            .map(|s| {
                let crest = s.peak_db - s.rms_db;
                s.rms_db >= threshold && crest <= MAX_SPEECH_CREST_DB
            })
            .collect();

        // A single zero block must not split a steady fan into syllables.
        let mut bridged = qualifies.clone();
        for i in 1..window.len().saturating_sub(1) {
            if !qualifies[i]
                && window[i].peak_db <= DIGITAL_SILENCE_DB
                && qualifies[i - 1]
                && qualifies[i + 1]
            {
                bridged[i] = true;
            }
        }

        let mut active_duration = Duration::ZERO;
        let mut total_observed = Duration::ZERO;
        let mut kept_runs = 0usize;
        let mut active_rms: Vec<f64> = Vec::new();

        let mut run_duration = Duration::ZERO;
        let mut run_rms: Vec<f64> = Vec::new();
        let mut flush_run = |run_duration: &mut Duration, run_rms: &mut Vec<f64>| {
            if *run_duration >= MIN_SYLLABLE_DURATION {
                active_duration += *run_duration;
                kept_runs += 1;
                active_rms.extend_from_slice(run_rms);
            }
            *run_duration = Duration::ZERO;
            run_rms.clear();
        };

        for (i, sample) in window.iter().enumerate() {
            if i > 0 && sample.at.saturating_since(window[i - 1].at) >= 2 * NOMINAL_TICK {
                flush_run(&mut run_duration, &mut run_rms);
            }
            total_observed += NOMINAL_TICK;
            if bridged[i] {
                run_duration += NOMINAL_TICK;
                if qualifies[i] {
                    run_rms.push(sample.rms_db);
                }
            } else if run_duration > Duration::ZERO {
                flush_run(&mut run_duration, &mut run_rms);
            }
        }
        if run_duration > Duration::ZERO {
            flush_run(&mut run_duration, &mut run_rms);
        }

        if active_duration < required {
            return false;
        }
        active_rms.sort_by(f64::total_cmp);
        let p90 = sorted_percentile(&active_rms, 90);
        let p10 = sorted_percentile(&active_rms, 10);
        if (p90 - p10) >= MIN_ACTIVE_MODULATION_DB {
            return true;
        }
        // Flat active levels only count as speech when broken by genuine
        // multi-frame pauses (real burst cadence, < 85% duty cycle across
        // the window), never an almost-continuous steady noise floor.
        let duty = active_duration.as_secs_f64() / total_observed.as_secs_f64().max(0.001);
        kept_runs >= 2 && duty < 0.85
    }
}

fn percentile(values: &mut [f64], pct: usize) -> f64 {
    values.sort_by(f64::total_cmp);
    sorted_percentile(values, pct)
}

fn sorted_percentile(values: &[f64], pct: usize) -> f64 {
    if values.is_empty() {
        return -120.0;
    }
    let idx = (values.len().saturating_sub(1) * pct) / 100;
    values[idx]
}

#[derive(Debug, Clone)]
struct ActiveAlert {
    since: String,
}

type AlertKey = (AudioAlertKind, String);

/// Pure deterministic Mic watch state machine (testable without threads or
/// wall-clock sleeps).
#[derive(Default)]
struct Detector {
    /// The engagement count also catches a whole break between meter ticks.
    cover: (u64, bool),
    source_health: HashMap<String, SourceHealth>,
    health_seeded: bool,
    engine_gen: u64,
    mics: HashMap<String, MicTracker>,
    /// Speech windows for unmuted routed mics, populated only while at least
    /// one muted mic is being watched (kept separate from `mics` so pre-mute
    /// speech never triggers `talking_while_muted` after muting).
    live_mics: HashMap<String, MicTracker>,
    program_silent_since: Option<Silence>,
    active: BTreeMap<AlertKey, ActiveAlert>,
    cooldown_until: HashMap<AlertKey, Instant>,
    ever_active: bool,
}

impl Detector {
    /// Use the live gate as CoverChanged can arrive after a slow save.
    /// Preserve source health across the cut, but no rolling observations.
    fn follow_cover(&mut self, gate: &Cover) -> Vec<Event> {
        let edge = (gate.times(), gate.is_on());
        if edge == self.cover {
            return Vec::new();
        }
        self.cover = edge;
        self.deactivate()
    }

    fn has_live_state(&self) -> bool {
        self.ever_active
            || !self.active.is_empty()
            || !self.mics.is_empty()
            || self.program_silent_since.is_some()
    }

    fn active_alerts(&self) -> Vec<AudioAlert> {
        let mut list: Vec<AudioAlert> = self
            .active
            .iter()
            .map(|((kind, source), entry)| AudioAlert {
                kind: *kind,
                source: source.clone(),
                since: entry.since.clone(),
            })
            .collect();
        list.sort_by(|a, b| {
            a.since
                .cmp(&b.since)
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| a.source.cmp(&b.source))
        });
        list
    }

    fn record_source_status(&mut self, status: &SourceStatus) {
        self.source_health.insert(
            status.source.clone(),
            SourceHealth {
                run: status.state,
                late_warning: is_late_audio_warning(status.warning.as_deref()),
            },
        );
    }

    fn on_source_status(&mut self, status: &SourceStatus, now: Instant) -> Vec<Event> {
        self.record_source_status(status);
        let mut events = Vec::new();
        if status.state != SourceRun::Running {
            self.mics.remove(&status.source);
            self.live_mics.remove(&status.source);
            self.clear_alert(
                AudioAlertKind::TalkingWhileMuted,
                &status.source,
                Some(now),
                &mut events,
            );
            self.clear_alert(
                AudioAlertKind::DeadMic,
                &status.source,
                Some(now),
                &mut events,
            );
        } else if is_late_audio_warning(status.warning.as_deref()) {
            // Existing mic lateness warning already tells the user this mic is
            // missing from the program mix; reset dead-mic silence timer.
            if let Some(tracker) = self.mics.get_mut(&status.source) {
                tracker.digital_silence_since = None;
            }
            self.clear_alert(
                AudioAlertKind::DeadMic,
                &status.source,
                Some(now),
                &mut events,
            );
        }
        events
    }

    /// Output stopped or paused: clear all alerts and reset all timers and
    /// cooldowns so the next recording/stream starts fresh.
    fn deactivate(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        let active = std::mem::take(&mut self.active);
        for ((kind, source), entry) in active {
            events.push(Event::AudioAlert {
                kind,
                source,
                state: AudioAlertState::Cleared,
                since: entry.since,
            });
        }
        self.mics.clear();
        self.live_mics.clear();
        self.program_silent_since = None;
        self.cooldown_until.clear();
        self.ever_active = false;
        events
    }

    /// All alert settings were turned off: clear alerts without setting
    /// cooldowns so re-enabling works immediately.
    fn clear_all_no_cooldown(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        let active = std::mem::take(&mut self.active);
        for ((kind, source), entry) in active {
            events.push(Event::AudioAlert {
                kind,
                source,
                state: AudioAlertState::Cleared,
                since: entry.since,
            });
        }
        self.mics.clear();
        self.live_mics.clear();
        self.program_silent_since = None;
        self.cooldown_until.clear();
        self.ever_active = false;
        events
    }

    /// Re-evaluate active alerts immediately after setup/scene/hotkey changes
    /// without waiting for a new `Levels` tick.
    fn reconcile(&mut self, now: Instant, ctx: &Context) -> Vec<Event> {
        let mut events = Vec::new();
        self.source_health
            .retain(|id, _| ctx.sources.iter().any(|s| s.id == *id));
        let known_mics: HashMap<&str, &SourceSnapshot> = ctx
            .sources
            .iter()
            .filter(|s| s.is_mic)
            .map(|s| (s.id.as_str(), s))
            .collect();

        // Discard speech at the eligibility edge, even if we leave and
        // return between two meter ticks. Never count the gap as speech.
        self.mics.retain(|id, tracker| {
            let Some(mic) = known_mics.get(id.as_str()) else {
                return false;
            };
            if ctx.watch_speech(mic) {
                tracker.speech_since.get_or_insert(ctx.at);
            } else {
                tracker.speech_since = None;
                tracker.samples.clear();
            }
            if !mic.on_air || mic.muted {
                tracker.digital_silence_since = None;
            }
            true
        });
        let any_watched = known_mics.values().any(|mic| ctx.watch_speech(mic));
        if any_watched {
            self.live_mics.retain(|id, _| {
                known_mics
                    .get(id.as_str())
                    .is_some_and(|mic| ctx.is_live_mic(mic))
            });
        } else {
            self.live_mics.clear();
        }

        let keys: Vec<AlertKey> = self.active.keys().cloned().collect();
        for (kind, source) in keys {
            match kind {
                AudioAlertKind::TalkingWhileMuted => {
                    if !ctx.settings.talking_while_muted {
                        self.clear_alert(kind, &source, None, &mut events);
                        continue;
                    }
                    let Some(mic) = known_mics.get(source.as_str()) else {
                        self.clear_alert(kind, &source, Some(now), &mut events);
                        continue;
                    };
                    if !self.mic_is_running(&source) || !ctx.watch_speech(mic) {
                        self.clear_alert(kind, &source, Some(now), &mut events);
                    }
                }
                AudioAlertKind::DeadMic => {
                    if ctx.settings.dead_mic_seconds == 0 {
                        self.clear_alert(kind, &source, None, &mut events);
                        continue;
                    }
                    let Some(mic) = known_mics.get(source.as_str()) else {
                        self.clear_alert(kind, &source, Some(now), &mut events);
                        continue;
                    };
                    let threshold = Duration::from_secs(u64::from(ctx.settings.dead_mic_seconds));
                    let silent_enough = self
                        .mics
                        .get(&source)
                        .and_then(|t| t.digital_silence_since)
                        .is_some_and(|timer| timer.elapsed(now) >= threshold);
                    if !self.mic_is_running(&source)
                        || self.mic_is_late(&source)
                        || mic.muted
                        || !mic.on_air
                    {
                        if let Some(t) = self.mics.get_mut(&source) {
                            t.digital_silence_since = None;
                        }
                        self.clear_alert(kind, &source, Some(now), &mut events);
                    } else if !silent_enough {
                        // Threshold was raised above the current silence span.
                        self.clear_alert(kind, &source, None, &mut events);
                    }
                }
                AudioAlertKind::SilentProgram => {
                    if ctx.settings.silent_program_seconds == 0 {
                        self.program_silent_since = None;
                        self.clear_alert(kind, &source, None, &mut events);
                        continue;
                    }
                    if !self.has_eligible_program_audio(ctx) {
                        self.program_silent_since = None;
                        self.clear_alert(kind, &source, Some(now), &mut events);
                        continue;
                    }
                    let threshold =
                        Duration::from_secs(u64::from(ctx.settings.silent_program_seconds));
                    let silent_enough = self
                        .program_silent_since
                        .is_some_and(|timer| timer.elapsed(now) >= threshold);
                    if !silent_enough {
                        self.clear_alert(kind, &source, None, &mut events);
                    }
                }
            }
        }
        events
    }

    fn observe_levels(
        &mut self,
        now: Instant,
        wall: DateTime<Utc>,
        levels: &[AudioLevel],
        mic_frames: &[(String, MicFrame)],
        ctx: &Context,
    ) -> Vec<Event> {
        self.ever_active = true;
        let mut events = self.reconcile(now, ctx);
        let level_map: HashMap<&str, &AudioLevel> =
            levels.iter().map(|l| (l.source.as_str(), l)).collect();

        // 0. Update unmuted companion microphones first (only when a muted mic
        //    is watched) so source order cannot let a muted duplicate/spare
        //    mic raise `talking_while_muted` while a live mic already hears
        //    the speaker.
        let any_watched = ctx.sources.iter().any(|s| s.is_mic && ctx.watch_speech(s));
        if any_watched {
            for src in ctx.sources.iter().filter(|s| ctx.is_live_mic(s)) {
                if !self.mic_is_running(&src.id) || self.mic_is_late(&src.id) {
                    self.live_mics.remove(&src.id);
                    continue;
                }
                let tracker = self.live_mics.entry(src.id.clone()).or_default();
                let since = *tracker.speech_since.get_or_insert(ctx.at);
                for (_, frame) in mic_frames.iter().filter(|(id, _)| id == &src.id) {
                    if frame.at.saturating_since(since) < NOMINAL_TICK {
                        continue;
                    }
                    tracker.push(*frame);
                }
            }
        }

        // 1. Per-microphone checks (desktop audio, app audio, media, browser
        //    and tone sources are never treated as mics).
        for src in ctx.sources.iter().filter(|s| s.is_mic) {
            let running = self.mic_is_running(&src.id);
            let late = self.mic_is_late(&src.id);
            if !running {
                self.mics.remove(&src.id);
                self.live_mics.remove(&src.id);
                self.clear_alert(
                    AudioAlertKind::TalkingWhileMuted,
                    &src.id,
                    Some(now),
                    &mut events,
                );
                self.clear_alert(AudioAlertKind::DeadMic, &src.id, Some(now), &mut events);
                continue;
            }
            // 1a. Record eligibility even on empty ticks. The first PCM
            // after a stall might contain several seconds of speech.
            let can_raise_speech =
                !self.is_active_or_cooling(AudioAlertKind::TalkingWhileMuted, &src.id, now);
            let tracker = if self.mics.contains_key(src.id.as_str()) {
                self.mics.get_mut(src.id.as_str()).expect("present")
            } else {
                self.mics.entry(src.id.clone()).or_default()
            };
            if ctx.watch_speech(src) {
                // Evaluate each window in capture order: a late delivery can
                // contain both the end of a syllable and a long pause.
                let since = *tracker.speech_since.get_or_insert(ctx.at);
                let mut talking = false;
                for (_, frame) in mic_frames.iter().filter(|(id, _)| id == &src.id) {
                    // A batch can span a mute, a break or a whole Cover cut.
                    if frame.at.saturating_since(since) < NOMINAL_TICK {
                        continue;
                    }
                    tracker.push(*frame);
                    if can_raise_speech && !talking {
                        talking = tracker.is_talking_while_muted();
                    }
                }
                let latest_at = tracker.samples.back().map(|s| s.at);
                let is_active = self
                    .active
                    .contains_key(&(AudioAlertKind::TalkingWhileMuted, src.id.clone()));
                let covered_by_live = (talking || is_active)
                    && ctx.sources.iter().any(|other| {
                        other.id != src.id
                            && ctx.is_live_mic(other)
                            && (!src.in_program_audio || other.in_program_audio)
                            && (!src.in_iso_audio || other.in_iso_audio)
                            && self.live_mics.get(&other.id).is_some_and(|live| {
                                live.has_speech(LIVE_MIC_SPEECH_REQUIRED, latest_at)
                            })
                    });
                if covered_by_live {
                    if is_active {
                        self.clear_alert(
                            AudioAlertKind::TalkingWhileMuted,
                            &src.id,
                            Some(now),
                            &mut events,
                        );
                    }
                } else if talking {
                    self.raise_alert(
                        AudioAlertKind::TalkingWhileMuted,
                        &src.id,
                        now,
                        wall,
                        &mut events,
                    );
                }
            }

            // 1b. dead_mic (unmuted, on-air, running mic sending digital zero)
            let Some(level) = level_map.get(src.id.as_str()).copied() else {
                if let Some(t) = self.mics.get_mut(&src.id) {
                    Silence::pause(&mut t.digital_silence_since, now);
                }
                continue;
            };
            if ctx.settings.dead_mic_seconds == 0 {
                if let Some(t) = self.mics.get_mut(&src.id) {
                    t.digital_silence_since = None;
                }
                self.clear_alert(AudioAlertKind::DeadMic, &src.id, None, &mut events);
            } else if src.muted || !src.on_air || late {
                if let Some(t) = self.mics.get_mut(&src.id) {
                    t.digital_silence_since = None;
                }
                self.clear_alert(AudioAlertKind::DeadMic, &src.id, Some(now), &mut events);
            } else if level.peak_db <= DIGITAL_SILENCE_DB {
                let threshold = Duration::from_secs(u64::from(ctx.settings.dead_mic_seconds));
                if self.mics.get_mut(&src.id).is_some_and(|t| {
                    Silence::observe(&mut t.digital_silence_since, now) >= threshold
                }) {
                    self.raise_alert(AudioAlertKind::DeadMic, &src.id, now, wall, &mut events);
                }
            } else {
                if let Some(t) = self.mics.get_mut(&src.id) {
                    t.digital_silence_since = None;
                }
                self.clear_alert(AudioAlertKind::DeadMic, &src.id, Some(now), &mut events);
            }
        }

        // 2. Program mix check (`silent_program`).
        if ctx.settings.silent_program_seconds == 0 {
            self.program_silent_since = None;
            self.clear_alert(AudioAlertKind::SilentProgram, PROGRAM, None, &mut events);
        } else if !self.has_eligible_program_audio(ctx) {
            self.program_silent_since = None;
            self.clear_alert(
                AudioAlertKind::SilentProgram,
                PROGRAM,
                Some(now),
                &mut events,
            );
        } else if let Some(peak) = ctx.program_peak(level_map.get(PROGRAM).map(|l| l.peak_db)) {
            if peak <= SILENT_PROGRAM_PEAK_DB {
                let threshold = Duration::from_secs(u64::from(ctx.settings.silent_program_seconds));
                if Silence::observe(&mut self.program_silent_since, now) >= threshold {
                    self.raise_alert(
                        AudioAlertKind::SilentProgram,
                        PROGRAM,
                        now,
                        wall,
                        &mut events,
                    );
                }
            } else {
                self.program_silent_since = None;
                self.clear_alert(
                    AudioAlertKind::SilentProgram,
                    PROGRAM,
                    Some(now),
                    &mut events,
                );
            }
        } else {
            Silence::pause(&mut self.program_silent_since, now);
        }

        events
    }

    fn mic_is_running(&self, id: &str) -> bool {
        // If we haven't seen a status event yet, treat as running only once a
        // level arrives; once a status event is known, require `Running`.
        self.source_health
            .get(id)
            .is_none_or(|health| health.run == SourceRun::Running)
    }

    fn mic_is_late(&self, id: &str) -> bool {
        self.source_health
            .get(id)
            .is_some_and(|health| health.late_warning)
    }

    /// True when at least one program audio source is on air, unmuted, running,
    /// and not already covered by the engine's mic lateness warning.
    fn has_eligible_program_audio(&self, ctx: &Context) -> bool {
        !ctx.programs.is_empty()
            && ctx.sources.iter().any(|s| {
                s.in_program_audio
                    && s.on_air
                    && !s.muted
                    && self.mic_is_running(&s.id)
                    && !self.mic_is_late(&s.id)
            })
    }

    fn raise_alert(
        &mut self,
        kind: AudioAlertKind,
        source: &str,
        now: Instant,
        wall: DateTime<Utc>,
        events: &mut Vec<Event>,
    ) {
        let key = (kind, source.to_string());
        if self.active.contains_key(&key) {
            return;
        }
        if self
            .cooldown_until
            .get(&key)
            .is_some_and(|until| now < *until)
        {
            return;
        }
        let since = wall.to_rfc3339_opts(SecondsFormat::Millis, true);
        self.active.insert(
            key,
            ActiveAlert {
                since: since.clone(),
            },
        );
        events.push(Event::AudioAlert {
            kind,
            source: source.to_string(),
            state: AudioAlertState::Raised,
            since,
        });
    }

    fn is_active_or_cooling(&self, kind: AudioAlertKind, source: &str, now: Instant) -> bool {
        self.active.keys().any(|(k, s)| *k == kind && s == source)
            || self
                .cooldown_until
                .iter()
                .any(|((k, s), until)| *k == kind && s == source && now < *until)
    }

    fn clear_alert(
        &mut self,
        kind: AudioAlertKind,
        source: &str,
        cooldown_from: Option<Instant>,
        events: &mut Vec<Event>,
    ) {
        if self.active.is_empty() && (cooldown_from.is_some() || self.cooldown_until.is_empty()) {
            return;
        }
        let key = (kind, source.to_string());
        if let Some(entry) = self.active.remove(&key) {
            if let Some(at) = cooldown_from {
                self.cooldown_until.insert(key, at + ALERT_COOLDOWN);
            } else {
                self.cooldown_until.remove(&key);
            }
            events.push(Event::AudioAlert {
                kind,
                source: source.to_string(),
                state: AudioAlertState::Cleared,
                since: entry.since,
            });
        } else if cooldown_from.is_none() {
            self.cooldown_until.remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_engine::gpu::{FrameImporter, Gpu, GpuFrame, Texture};
    use isocast_engine::record::{Engine, EngineEvent};
    use isocast_engine::{
        AudioRender, AudioSink, BrowserControl, BrowserPage, CameraRequest, CaptureFormat,
        EncodedVideo, Finished, LiveAudioSpec, LiveVideoSpec, MediaInfo, MediaPart, Platform,
        Probe, ScreenTarget, VideoSink, Volume, WriterSpec,
    };
    use isocast_protocol::Canvas;
    use isocast_protocol::api::{ChannelLevel, Machine};
    use isocast_protocol::devices::{Devices, PermissionKind, PermissionsReport};
    use isocast_protocol::hotkeys::Binding;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::AtomicI64;

    const SAMPLE_RATE: usize = 48_000;
    const FRAME_SAMPLES: usize = SAMPLE_RATE / 20; // 50 ms = 2400 samples

    fn level(source: &str, peak_db: f64, rms_db: f64) -> AudioLevel {
        AudioLevel {
            source: source.into(),
            peak_db,
            rms_db,
            channels: (source == PROGRAM).then_some([
                ChannelLevel { peak_db, rms_db },
                ChannelLevel { peak_db, rms_db },
            ]),
        }
    }

    /// Compute a 50 ms reading using the same formula as
    /// `isocast-engine/src/record/mix.rs::Meter`.
    fn meter_pcm(tick: usize, samples: &[f32]) -> MicFrame {
        let mut peak = 0.0f32;
        let mut power = 0.0f64;
        for &s in samples {
            peak = peak.max(s.abs());
            power += f64::from(s) * f64::from(s);
        }
        let rms = if samples.is_empty() {
            0.0
        } else {
            (power / samples.len() as f64).sqrt()
        };
        let db = |v: f64| {
            if v <= 1e-6 {
                -120.0
            } else {
                (20.0 * v.log10()).max(-120.0)
            }
        };
        MicFrame {
            at: Time::from_nanos(0).add_ticks(tick as u64 + 1, 20),
            peak_db: db(f64::from(peak)),
            rms_db: db(rms),
        }
    }

    /// Synthesize 50 ms of speech-like voiced syllables (250 ms burst at
    /// ~-20 dBFS, 150 ms pause at -65 dBFS room floor).
    fn synth_speech_bursts(tick: usize) -> Vec<f32> {
        let phase_in_cycle = tick % 8; // 8 * 50 ms = 400 ms cycle (5 on, 3 off)
        let active = phase_in_cycle < 5;
        let mut out = vec![0.0f32; FRAME_SAMPLES];
        let base_sample = tick * FRAME_SAMPLES;
        for (i, sample) in out.iter_mut().enumerate() {
            let t = (base_sample + i) as f64 / SAMPLE_RATE as f64;
            let room = 0.0005 * (2.0 * std::f64::consts::PI * 137.0 * t).sin();
            if active {
                // Multi-harmonic voice-like waveform with gentle syllable envelope.
                let env = 0.6 + 0.4 * (2.0 * std::f64::consts::PI * 3.0 * t).sin().abs();
                let voice = 0.12
                    * env
                    * (0.6 * (2.0 * std::f64::consts::PI * 165.0 * t).sin()
                        + 0.3 * (2.0 * std::f64::consts::PI * 330.0 * t).sin()
                        + 0.1 * (2.0 * std::f64::consts::PI * 660.0 * t).sin());
                *sample = (voice + room) as f32;
            } else {
                *sample = room as f32;
            }
        }
        out
    }

    /// Synthesize 50 ms of steady fan noise (~-30 dBFS continuous broadband noise).
    fn synth_steady_fan(tick: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; FRAME_SAMPLES];
        let mut seed: u64 =
            0x9e37_79b9_7f4a_7c15 ^ ((tick as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9));
        for sample in &mut out {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let u = ((seed >> 33) as f64 / (u32::MAX as f64)) * 2.0 - 1.0;
            // Uniform [-1, 1] has RMS 1/sqrt(3) ≈ 0.577; scale by 0.055 -> ~-30 dBFS RMS.
            *sample = (u * 0.055) as f32;
        }
        out
    }

    /// Synthesize 50 ms of loud mechanical keyboard typing (10 clicks/sec,
    /// sharp 4 ms exponentially decaying clicks peaking around -12 dBFS).
    fn synth_keyboard_clicks(tick: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; FRAME_SAMPLES];
        // Click every other 50 ms frame (10 keys/sec = ~120 WPM).
        let has_click = tick.is_multiple_of(2);
        let base_sample = tick * FRAME_SAMPLES;
        for (i, sample) in out.iter_mut().enumerate() {
            let t_frame = i as f64 / SAMPLE_RATE as f64;
            let t = (base_sample + i) as f64 / SAMPLE_RATE as f64;
            let room = 0.0005 * (2.0 * std::f64::consts::PI * 97.0 * t).sin();
            let click = if has_click && i < 400 {
                let env = (-t_frame / 0.0018).exp();
                0.28 * env * (2.0 * std::f64::consts::PI * 2400.0 * t_frame).sin()
            } else {
                0.0
            };
            *sample = (room + click) as f32;
        }
        out
    }

    /// Synthesize 50 ms of quiet-room mic noise (~-62 dBFS RMS, ~-56 dBFS peak).
    fn synth_room_silence(tick: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; FRAME_SAMPLES];
        let mut seed: u64 = 0x1234_5678_9abc_def0 ^ (tick as u64);
        for sample in &mut out {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let u = ((seed >> 33) as f64 / (u32::MAX as f64)) * 2.0 - 1.0;
            *sample = (u * 0.0014) as f32;
        }
        out
    }

    fn base_ctx(muted: bool) -> Context {
        Context {
            at: Time::from_nanos(0),
            settings: AudioAlertsSettings::default(),
            programs: vec![CanvasId::Main],
            extra_peaks: Vec::new(),
            sources: vec![SourceSnapshot {
                id: "mic".into(),
                is_mic: true,
                muted,
                held_muted: false,
                in_program_audio: true,
                in_iso_audio: false,
                routed: true,
                on_air: true,
                on_break_scene: false,
                has_ptt: false,
            }],
        }
    }

    fn assert_alert(event: &Event, kind: AudioAlertKind, source: &str, state: AudioAlertState) {
        match event {
            Event::AudioAlert {
                kind: k,
                source: s,
                state: st,
                since,
            } => {
                assert_eq!(*k, kind);
                assert_eq!(s, source);
                assert_eq!(*st, state);
                assert!(DateTime::parse_from_rfc3339(since).is_ok(), "{since}");
            }
            other => panic!("expected AudioAlert, got {other:?}"),
        }
    }

    #[test]
    fn talking_while_muted_raises_on_speech_bursts_and_clears_on_unmute_with_cooldown() {
        let mut detector = Detector::default();
        let t0 = Instant::now();
        let wall0 = Utc::now();
        let mut ctx = base_ctx(true);

        let mut raised_at = None;
        for tick in 0..80 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let wall = wall0 + chrono::Duration::milliseconds(50 * tick as i64);
            let frame = meter_pcm(tick, &synth_speech_bursts(tick));
            let events = detector.observe_levels(
                now,
                wall,
                &[
                    level("mic", frame.peak_db, frame.rms_db),
                    level(PROGRAM, -120.0, -120.0),
                ],
                &[("mic".into(), frame)],
                &ctx,
            );
            if !events.is_empty() {
                assert_eq!(events.len(), 1);
                assert_alert(
                    &events[0],
                    AudioAlertKind::TalkingWhileMuted,
                    "mic",
                    AudioAlertState::Raised,
                );
                raised_at = Some(now.duration_since(t0));
                break;
            }
        }
        let raised_at = raised_at.expect("talking_while_muted should have raised");
        assert!(
            raised_at >= Duration::from_millis(1450) && raised_at <= Duration::from_millis(3000),
            "unexpected detect time: {raised_at:?}"
        );
        assert_eq!(detector.active_alerts().len(), 1);

        // Unmuting clears immediately.
        ctx.sources[0].muted = false;
        let clear_t = t0 + raised_at + Duration::from_millis(200);
        let cleared = detector.reconcile(clear_t, &ctx);
        assert_eq!(cleared.len(), 1);
        assert_alert(
            &cleared[0],
            AudioAlertKind::TalkingWhileMuted,
            "mic",
            AudioAlertState::Cleared,
        );
        assert!(detector.active_alerts().is_empty());

        // Muting again and talking within 60 s must not repeat.
        ctx.sources[0].muted = true;
        for tick in 0..80 {
            let now = clear_t + Duration::from_secs(10) + NOMINAL_TICK * tick as u32;
            let frame = meter_pcm(tick, &synth_speech_bursts(tick));
            let events = detector.observe_levels(
                now,
                wall0,
                &[
                    level("mic", frame.peak_db, frame.rms_db),
                    level(PROGRAM, -120.0, -120.0),
                ],
                &[("mic".into(), frame)],
                &ctx,
            );
            assert!(events.is_empty(), "must not repeat within 60 s: {events:?}");
        }

        // After 60 s cooldown expires, talking while muted raises again.
        let mut repeated = false;
        for tick in 0..80 {
            let now = clear_t + Duration::from_secs(61) + NOMINAL_TICK * tick as u32;
            let frame = meter_pcm(tick, &synth_speech_bursts(tick));
            let events = detector.observe_levels(
                now,
                wall0,
                &[
                    level("mic", frame.peak_db, frame.rms_db),
                    level(PROGRAM, -120.0, -120.0),
                ],
                &[("mic".into(), frame)],
                &ctx,
            );
            if !events.is_empty() {
                assert_alert(
                    &events[0],
                    AudioAlertKind::TalkingWhileMuted,
                    "mic",
                    AudioAlertState::Raised,
                );
                repeated = true;
                break;
            }
        }
        assert!(repeated, "should raise again after 60 s cooldown");
    }

    #[test]
    fn false_alarms_steady_fan_keyboard_clicks_room_noise_and_digital_zero() {
        let t0 = Instant::now();
        let wall0 = Utc::now();
        let ctx = base_ctx(true);

        // 1. Steady fan running from start (10 s) AND steady fan starting mid-stream.
        let mut fan = Detector::default();
        for tick in 0..200 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let pcm = if tick < 40 {
                synth_room_silence(tick)
            } else {
                synth_steady_fan(tick)
            };
            let frame = meter_pcm(tick, &pcm);
            let events = fan.observe_levels(
                now,
                wall0,
                &[
                    level("mic", frame.peak_db, frame.rms_db),
                    level(PROGRAM, -120.0, -120.0),
                ],
                &[("mic".into(), frame)],
                &ctx,
            );
            assert!(
                events.is_empty(),
                "steady fan false alarm at tick {tick} ({frame:?}): {events:?}"
            );
        }

        // 2. Fast mechanical keyboard typing for 10 s.
        let mut kbd = Detector::default();
        for tick in 0..200 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let frame = meter_pcm(tick, &synth_keyboard_clicks(tick));
            let events = kbd.observe_levels(
                now,
                wall0,
                &[
                    level("mic", frame.peak_db, frame.rms_db),
                    level(PROGRAM, -120.0, -120.0),
                ],
                &[("mic".into(), frame)],
                &ctx,
            );
            assert!(
                events.is_empty(),
                "keyboard false alarm at tick {tick} ({frame:?}): {events:?}"
            );
        }

        // 3. Quiet room noise and digital zero while muted (no talking_while_muted,
        //    no dead_mic because muted, no silent_program because all program sources muted).
        let mut quiet = Detector::default();
        for tick in 0..800 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let frame = if tick < 400 {
                meter_pcm(tick, &synth_room_silence(tick))
            } else {
                meter_pcm(tick, &[0.0; FRAME_SAMPLES])
            };
            let events = quiet.observe_levels(
                now,
                wall0,
                &[
                    level("mic", frame.peak_db, frame.rms_db),
                    level(PROGRAM, -120.0, -120.0),
                ],
                &[("mic".into(), frame)],
                &ctx,
            );
            assert!(
                events.is_empty(),
                "quiet/muted false alarm at tick {tick}: {events:?}"
            );
        }
    }

    #[test]
    fn speech_over_steady_fan_still_triggers_talking_while_muted() {
        let mut detector = Detector::default();
        let t0 = Instant::now();
        let wall0 = Utc::now();
        let ctx = base_ctx(true);

        // 6 seconds of steady fan at -30 dBFS establishes the noise floor.
        for tick in 0..120 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let frame = meter_pcm(tick, &synth_steady_fan(tick));
            assert!(
                detector
                    .observe_levels(
                        now,
                        wall0,
                        &[
                            level("mic", frame.peak_db, frame.rms_db),
                            level(PROGRAM, -120.0, -120.0)
                        ],
                        &[("mic".into(), frame)],
                        &ctx
                    )
                    .is_empty()
            );
        }

        // Now speak loudly (-16 dBFS) over the fan.
        let mut raised = false;
        for tick in 120..200 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let fan = synth_steady_fan(tick);
            let speech = synth_speech_bursts(tick);
            let mixed: Vec<f32> = fan
                .iter()
                .zip(&speech)
                .map(|(f, s)| (f + s * 2.5).clamp(-1.0, 1.0))
                .collect();
            let frame = meter_pcm(tick, &mixed);
            let events = detector.observe_levels(
                now,
                wall0,
                &[
                    level("mic", frame.peak_db, frame.rms_db),
                    level(PROGRAM, -120.0, -120.0),
                ],
                &[("mic".into(), frame)],
                &ctx,
            );
            if !events.is_empty() {
                assert_alert(
                    &events[0],
                    AudioAlertKind::TalkingWhileMuted,
                    "mic",
                    AudioAlertState::Raised,
                );
                raised = true;
                break;
            }
        }
        assert!(raised, "loud speech over a steady fan should still trigger");
    }

    #[test]
    fn desktop_music_ptt_off_air_and_brb_sources_never_false_alarm() {
        let t0 = Instant::now();
        let wall0 = Utc::now();

        // Desktop audio + music muted with speech-like bursts -> never treated as a mic.
        let mut non_mic = Detector::default();
        let ctx_non_mic = Context {
            at: Time::from_nanos(0),
            settings: AudioAlertsSettings::default(),
            programs: vec![CanvasId::Main],
            extra_peaks: Vec::new(),
            sources: vec![
                SourceSnapshot {
                    id: "desktop".into(),
                    is_mic: false,
                    muted: true,
                    held_muted: false,
                    in_program_audio: true,
                    in_iso_audio: false,
                    routed: true,
                    on_air: true,
                    on_break_scene: false,
                    has_ptt: false,
                },
                SourceSnapshot {
                    id: "music".into(),
                    is_mic: false,
                    muted: false,
                    held_muted: false,
                    in_program_audio: true,
                    in_iso_audio: false,
                    routed: true,
                    on_air: true,
                    on_break_scene: false,
                    has_ptt: false,
                },
            ],
        };
        for tick in 0..300 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let frame = meter_pcm(tick, &synth_speech_bursts(tick));
            let events = non_mic.observe_levels(
                now,
                wall0,
                &[
                    level("desktop", frame.peak_db, frame.rms_db),
                    level("music", -120.0, -120.0),
                    level(PROGRAM, -20.0, -25.0),
                ],
                &[("desktop".into(), frame)],
                &ctx_non_mic,
            );
            assert!(events.is_empty(), "non-mic alert: {events:?}");
        }

        // PTT mic muted with speech -> skipped.
        let mut ptt = Detector::default();
        let mut ctx_ptt = base_ctx(true);
        ctx_ptt.sources[0].has_ptt = true;
        for tick in 0..100 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let frame = meter_pcm(tick, &synth_speech_bursts(tick));
            assert!(
                ptt.observe_levels(
                    now,
                    wall0,
                    &[
                        level("mic", frame.peak_db, frame.rms_db),
                        level(PROGRAM, -120.0, -120.0)
                    ],
                    &[("mic".into(), frame)],
                    &ctx_ptt
                )
                .is_empty()
            );
        }

        // follow_scene mic off air -> skipped (both talking_while_muted and dead_mic).
        let mut off_air = Detector::default();
        let mut ctx_off = base_ctx(true);
        ctx_off.sources[0].on_air = false;
        for tick in 0..300 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let frame = meter_pcm(tick, &synth_speech_bursts(tick));
            assert!(
                off_air
                    .observe_levels(
                        now,
                        wall0,
                        &[
                            level("mic", frame.peak_db, frame.rms_db),
                            level(PROGRAM, -120.0, -120.0)
                        ],
                        &[("mic".into(), frame)],
                        &ctx_off
                    )
                    .is_empty()
            );
        }

        // Global mic muted on purpose for a whole Be right back scene -> quiet.
        let mut brb = Detector::default();
        let mut ctx_brb = base_ctx(true);
        ctx_brb.sources[0].on_break_scene = true;
        for tick in 0..800 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let frame = meter_pcm(tick, &synth_speech_bursts(tick));
            assert!(
                brb.observe_levels(
                    now,
                    wall0,
                    &[
                        level("mic", frame.peak_db, frame.rms_db),
                        level(PROGRAM, -120.0, -120.0)
                    ],
                    &[("mic".into(), frame)],
                    &ctx_brb
                )
                .is_empty()
            );
        }
    }

    #[test]
    fn speech_during_a_break_does_not_follow_the_mic_back_on_air() {
        let t0 = Instant::now();
        for brb in [false, true] {
            let mut detector = Detector::default();
            let mut ctx = base_ctx(true);
            ctx.sources[0].on_break_scene = brb;
            ctx.sources[0].on_air = brb;
            for tick in 0..40 {
                let rms = if tick % 2 == 0 { -23.0 } else { -32.0 };
                let speech = level("mic", rms + 5.0, rms);
                assert!(
                    detector
                        .observe_levels(
                            t0 + NOMINAL_TICK * tick,
                            Utc::now(),
                            &[speech],
                            &[(
                                "mic".into(),
                                MicFrame {
                                    at: Time::from_nanos(0).add_ticks(u64::from(tick), 20),
                                    peak_db: rms + 5.0,
                                    rms_db: rms
                                }
                            )],
                            &ctx
                        )
                        .is_empty()
                );
            }
            let mut live = base_ctx(true);
            live.at = Time::from_nanos(2_000_000_000);
            // Housekeeping was stalled across the return: all this speech
            // was captured during the break even though it arrived after.
            let delayed = (0..40)
                .map(|tick| {
                    (
                        "mic".into(),
                        MicFrame {
                            at: Time::from_nanos(0).add_ticks(tick + 1, 20),
                            peak_db: -15.0,
                            rms_db: if tick % 2 == 0 { -20.0 } else { -29.0 },
                        },
                    )
                })
                .collect::<Vec<_>>();
            let events = detector.observe_levels(
                t0 + NOMINAL_TICK * 40,
                Utc::now(),
                &[level("mic", -15.0, -23.0)],
                &delayed,
                &live,
            );
            assert!(
                events.is_empty(),
                "speech from before the return: {events:?}"
            );

            // Conversely, all the speech captured after an eligible, empty
            // tick counts, even if the next delivery is two seconds late.
            let mut detector = Detector::default();
            let mut active = base_ctx(true);
            assert!(
                detector
                    .observe_levels(t0, Utc::now(), &[], &[], &active)
                    .is_empty()
            );
            active.at = live.at;
            let events = detector.observe_levels(
                t0 + NOMINAL_TICK * 40,
                Utc::now(),
                &[level("mic", -15.0, -23.0)],
                &delayed,
                &active,
            );
            assert_eq!(events.len(), 1);
            assert_alert(
                &events[0],
                AudioAlertKind::TalkingWhileMuted,
                "mic",
                AudioAlertState::Raised,
            );
        }

        // Both edges reset partial silence and speech windows, even with a
        // global mic that stays eligible, or an entire break between ticks.
        let gate = isocast_engine::cover::Cover::default();
        let mut detector = Detector::default();
        let mut ctx = base_ctx(false);
        ctx.settings.silent_program_seconds = 1;
        ctx.settings.dead_mic_seconds = 1;
        let silence = [level(PROGRAM, -120.0, -120.0), level("mic", -120.0, -120.0)];
        for tick in 0..4 {
            let now = t0 + Duration::from_millis(800 * tick);
            match tick {
                1 => {
                    gate.on(crate::now(), false);
                }
                2 => {
                    gate.off(crate::now());
                }
                3 => {
                    gate.on(crate::now(), false);
                    gate.off(crate::now());
                }
                _ => {}
            }
            assert!(detector.follow_cover(&gate).is_empty());
            assert!(
                detector
                    .observe_levels(now, Utc::now(), &silence, &[], &ctx)
                    .is_empty()
            );
        }
        let raised = detector.observe_levels(
            t0 + Duration::from_millis(3500),
            Utc::now(),
            &silence,
            &[],
            &ctx,
        );
        assert_eq!(raised.len(), 2);
        gate.on(crate::now(), false);
        assert_eq!(detector.follow_cover(&gate).len(), 2);

        let muted = base_ctx(true);
        for on in [false, true] {
            let mut raised = Vec::new();
            for tick in 0..80 {
                let frame = meter_pcm(tick, &synth_speech_bursts(tick));
                raised.extend(detector.observe_levels(
                    t0 + Duration::from_secs(if on { 9 } else { 4 }) + NOMINAL_TICK * tick as u32,
                    Utc::now(),
                    &[level("mic", frame.peak_db, frame.rms_db)],
                    &[("mic".into(), frame)],
                    &muted,
                ));
            }
            assert_eq!(raised.len(), 1);
            assert_alert(
                &raised[0],
                AudioAlertKind::TalkingWhileMuted,
                "mic",
                AudioAlertState::Raised,
            );
            if on {
                gate.on(crate::now(), false);
            } else {
                gate.off(crate::now());
            }
            let cleared = detector.follow_cover(&gate);
            assert_eq!(cleared.len(), 1);
            assert_alert(
                &cleared[0],
                AudioAlertKind::TalkingWhileMuted,
                "mic",
                AudioAlertState::Cleared,
            );
        }
    }

    #[test]
    fn silence_follows_the_active_mix_and_excludes_monitor_only_sources() {
        let mut setup = Setup::from_value(serde_json::json!({
            "version": 1, "name": "canvases",
            "canvas": {"width": 320, "height": 180, "fps": 30},
            "vertical": {"width": 180, "height": 320, "follow_main": false},
            "sources": [{"id":"mic","kind":"microphone","device":"default","audio":{"follow_scene":true}}],
            "scenes": [
                {"id":"live", "items":[{"scene":"nest"}]},
                {"id":"nest", "vertical":{"items":[{"source":"mic"}]}}
            ],
            "recording": {"folder":"/tmp/isocast-test","program":{"encoder":{"codec":"h264"},"audio":["mic"]}}
        })).unwrap();
        setup.audio.alerts.silent_program_seconds = 1;
        let state = State {
            scene: Some("live".into()),
            setup: Some(setup.clone()),
            ..State::default()
        };
        let cache = Mutex::default();
        let context =
            |setup: &Setup, programs| Context::for_programs(&state, setup, &cache, programs, false);
        assert!(!context(&setup, vec![CanvasId::Main]).sources[0].on_air);
        let mut ctx = context(&setup, vec![CanvasId::Vertical]);
        assert!(ctx.sources[0].on_air);
        let mut detector = Detector::default();
        let now = Instant::now();
        let silent = [level(PROGRAM, -120.0, -120.0)];
        ctx.extra_peaks.push((CanvasId::Vertical, None));
        assert_eq!(ctx.program_peak(Some(-120.0)), None);
        ctx.extra_peaks[0].1 = Some(-10.0);
        assert_eq!(ctx.program_peak(None), Some(-10.0));
        for tick in 0..30 {
            assert!(
                detector
                    .observe_levels(now + NOMINAL_TICK * tick, Utc::now(), &silent, &[], &ctx)
                    .is_empty()
            );
        }
        // An audible inactive main canvas can't hide a silent vertical one.
        ctx.extra_peaks[0].1 = Some(-120.0);
        let loud = [level(PROGRAM, -10.0, -15.0)];
        detector.observe_levels(now + NOMINAL_TICK * 30, Utc::now(), &loud, &[], &ctx);
        let raised = detector.observe_levels(now + NOMINAL_TICK * 50, Utc::now(), &loud, &[], &ctx);
        assert_alert(
            &raised[0],
            AudioAlertKind::SilentProgram,
            PROGRAM,
            AudioAlertState::Raised,
        );
        // Without new vertical audio we cannot claim recovery. An
        // audible main confirms it as soon as that canvas is live.
        ctx.extra_peaks[0].1 = None;
        for tick in 51..53 {
            assert!(
                detector
                    .observe_levels(now + NOMINAL_TICK * tick, Utc::now(), &loud, &[], &ctx)
                    .is_empty()
            );
        }
        ctx.programs.push(CanvasId::Main);
        let cleared =
            detector.observe_levels(now + NOMINAL_TICK * 53, Utc::now(), &loud, &[], &ctx);
        assert_alert(
            &cleared[0],
            AudioAlertKind::SilentProgram,
            PROGRAM,
            AudioAlertState::Cleared,
        );
        // Main is live without the mic. Vertical alone shows it, on BRB.
        let mut brb = setup.scenes[0].clone();
        brb.id = "brb".into();
        setup.scenes.push(brb);
        setup.sources[0].audio.muted = true;
        let mut split = State {
            scene: Some("live".into()),
            setup: Some(setup.clone()),
            ..State::default()
        };
        split.canvas_scenes.insert(CanvasId::Vertical, "brb".into());
        let both = vec![CanvasId::Main, CanvasId::Vertical];
        let brb = Context::for_programs(&split, &setup, &cache, both.clone(), false);
        assert!(brb.sources[0].on_air);
        assert!(!brb.watch_speech(&brb.sources[0]));
        let live = context(&setup, both);
        assert!(live.watch_speech(&live.sources[0]));

        // The break uses the nested vertical layout, while main has no
        // scene-bound audio. The live return remains unchanged throughout.
        setup.cover.scene = Some("brb".into());
        setup.cover.mute = false;
        let main = Context::for_programs(&state, &setup, &cache, vec![CanvasId::Main], true);
        assert!(!main.sources[0].on_air);
        let vertical =
            Context::for_programs(&state, &setup, &cache, vec![CanvasId::Vertical], true);
        assert!(vertical.sources[0].on_air);
        assert!(!vertical.watch_speech(&vertical.sources[0]));
        setup.cover.scene = None;
        let black = Context::for_programs(&state, &setup, &cache, vec![CanvasId::Vertical], true);
        assert!(!black.sources[0].on_air);
        setup.sources[0].audio.follow_scene = false;
        let global = Context::for_programs(&state, &setup, &cache, vec![CanvasId::Vertical], true);
        assert!(global.watch_speech(&global.sources[0]));
        setup.sources[0].audio.follow_scene = true;

        setup.sources[0].audio.muted = false;
        setup.sources[0].audio.monitor = isocast_protocol::Monitoring::MonitorOnly;
        let monitor = context(&setup, vec![CanvasId::Vertical]);
        let mut detector = Detector::default();
        for tick in 0..30 {
            assert!(
                detector
                    .observe_levels(
                        now + NOMINAL_TICK * tick,
                        Utc::now(),
                        &silent,
                        &[],
                        &monitor
                    )
                    .is_empty()
            );
        }
    }

    #[test]
    fn dead_mic_device_disappearing_lateness_setting_change_and_stop() {
        let mut detector = Detector::default();
        let start = Instant::now();
        let wall0 = Utc::now();
        let mut ctx = base_ctx(false);

        // Two measured zeros separated by missing capture are not
        // continuous silence on either the mic or the program.
        let zero = [level("mic", -120.0, -120.0), level(PROGRAM, -120.0, -120.0)];
        let t0 = start + Duration::from_secs(40);
        for (at, levels) in [
            (start, &zero[..]),
            (start + NOMINAL_TICK, &[][..]),
            (t0, &zero[..]),
        ] {
            assert!(
                detector
                    .observe_levels(at, wall0, levels, &[], &ctx)
                    .is_empty()
            );
        }

        // Quiet room floor (-62 dBFS) for 15 s must NOT raise dead_mic.
        for tick in 0..300 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let frame = meter_pcm(tick, &synth_room_silence(tick));
            assert!(
                detector
                    .observe_levels(
                        now,
                        wall0,
                        &[
                            level("mic", frame.peak_db, frame.rms_db),
                            level(PROGRAM, frame.peak_db, frame.rms_db)
                        ],
                        &[("mic".into(), frame)],
                        &ctx
                    )
                    .is_empty()
            );
        }

        // Digital silence for 10 s raises dead_mic.
        let t_dead_start = t0 + Duration::from_secs(15);
        let mut raised_at = None;
        for tick in 0..220 {
            let now = t_dead_start + NOMINAL_TICK * tick as u32;
            let events = detector.observe_levels(
                now,
                wall0,
                &[level("mic", -120.0, -120.0), level(PROGRAM, -20.0, -25.0)],
                &[],
                &ctx,
            );
            if !events.is_empty() {
                assert_alert(
                    &events[0],
                    AudioAlertKind::DeadMic,
                    "mic",
                    AudioAlertState::Raised,
                );
                raised_at = Some(now.duration_since(t_dead_start));
                break;
            }
        }
        assert_eq!(raised_at, Some(Duration::from_secs(10)));
        // Missing a packet cannot establish that the mic has recovered.
        for tick in 201..205 {
            let now = t_dead_start + NOMINAL_TICK * tick;
            assert!(
                detector
                    .observe_levels(now, wall0, &[], &[], &ctx)
                    .is_empty()
            );
        }

        // Mic device disappears (SourceRun::Failed) -> clears dead_mic so we don't report twice.
        let failed = SourceStatus {
            source: "mic".into(),
            state: SourceRun::Failed,
            detail: None,
            capture_mode: None,
            warning: None,
            error: Some("the capture stopped: device unplugged".into()),
            needs_pick: false,
            width: None,
            height: None,
            fps: None,
            received_fps: None,
            channels: Some(1),
        };
        let cleared = detector.on_source_status(&failed, t_dead_start + Duration::from_secs(11));
        assert_eq!(cleared.len(), 1);
        assert_alert(
            &cleared[0],
            AudioAlertKind::DeadMic,
            "mic",
            AudioAlertState::Cleared,
        );

        // While failed, neither dead_mic nor silent_program fires (already reported as source error).
        for tick in 0..700 {
            let now = t_dead_start + Duration::from_secs(12) + NOMINAL_TICK * tick as u32;
            assert!(
                detector
                    .observe_levels(
                        now,
                        wall0,
                        &[level("mic", -120.0, -120.0), level(PROGRAM, -120.0, -120.0)],
                        &[],
                        &ctx
                    )
                    .is_empty()
            );
        }

        // Mic comes back with the existing lateness warning -> no duplicate dead_mic or silent_program.
        let late_status = SourceStatus {
            state: SourceRun::Running,
            error: None,
            warning: Some(
                "its sound arrives 250 ms late, so it is missing from the program mix; turn \
                 the source off and on again, or reconnect the device"
                    .into(),
            ),
            ..failed.clone()
        };
        assert!(
            detector
                .on_source_status(&late_status, t_dead_start + Duration::from_secs(90))
                .is_empty()
        );
        for tick in 0..700 {
            let now = t_dead_start + Duration::from_secs(91) + NOMINAL_TICK * tick as u32;
            assert!(
                detector
                    .observe_levels(
                        now,
                        wall0,
                        &[level("mic", -120.0, -120.0), level(PROGRAM, -120.0, -120.0)],
                        &[],
                        &ctx
                    )
                    .is_empty()
            );
        }

        // Healthy mic again; test silent_program raising at 30 s, setting change clearing, and stop clearing.
        let healthy = SourceStatus {
            warning: None,
            ..late_status
        };
        detector.on_source_status(&healthy, t_dead_start + Duration::from_secs(140));
        let t_prog = t_dead_start + Duration::from_secs(141);
        let mut prog_raised = None;
        for tick in 0..620 {
            let now = t_prog + NOMINAL_TICK * tick as u32;
            let events = detector.observe_levels(
                now,
                wall0,
                &[level("mic", -45.0, -50.0), level(PROGRAM, -120.0, -120.0)],
                &[],
                &ctx,
            );
            if !events.is_empty() {
                assert_alert(
                    &events[0],
                    AudioAlertKind::SilentProgram,
                    PROGRAM,
                    AudioAlertState::Raised,
                );
                prog_raised = Some(now.duration_since(t_prog));
                break;
            }
        }
        assert_eq!(prog_raised, Some(Duration::from_secs(30)));

        // Setting silent_program_seconds to 0 while alert is up clears immediately.
        ctx.settings.silent_program_seconds = 0;
        let cleared = detector.reconcile(t_prog + Duration::from_secs(31), &ctx);
        assert_eq!(cleared.len(), 1);
        assert_alert(
            &cleared[0],
            AudioAlertKind::SilentProgram,
            PROGRAM,
            AudioAlertState::Cleared,
        );

        // Re-enable with 5 s threshold; raises, then output stop clears immediately.
        ctx.settings.silent_program_seconds = 5;
        let t_re = t_prog + Duration::from_secs(32);
        let mut re_raised = false;
        for tick in 0..120 {
            let now = t_re + NOMINAL_TICK * tick as u32;
            let events = detector.observe_levels(
                now,
                wall0,
                &[level("mic", -45.0, -50.0), level(PROGRAM, -120.0, -120.0)],
                &[],
                &ctx,
            );
            if !events.is_empty() {
                assert_alert(
                    &events[0],
                    AudioAlertKind::SilentProgram,
                    PROGRAM,
                    AudioAlertState::Raised,
                );
                re_raised = true;
                break;
            }
        }
        assert!(re_raised);
        let on_stop = detector.deactivate();
        assert_eq!(on_stop.len(), 1);
        assert_alert(
            &on_stop[0],
            AudioAlertKind::SilentProgram,
            PROGRAM,
            AudioAlertState::Cleared,
        );
    }

    #[test]
    fn context_respects_hotkey_holds_ptt_and_break_scenes() {
        let mut setup = Setup::from_value(serde_json::json!({
            "version": 1,
            "name": "ctx",
            "canvas": {"width": 1920, "height": 1080, "fps": 30},
            "sources": [
                {"id": "mic", "kind": "microphone", "device": "default", "audio": {"muted": true}},
                {"id": "desktop", "kind": "system_audio"},
                {"id": "music", "kind": "media", "files": ["/tmp/music.wav"], "loop": true},
                {"id": "beep", "kind": "tone"}
            ],
            "scenes": [
                {"id": "live", "name": "Live", "items": [{"source": "mic"}]},
                {"id": "be-right-back", "name": "Be right back", "items": []}
            ],
            "recording": {
                "folder": "/tmp/isocast-test",
                "program": {"encoder": {"codec": "h264"}, "audio": ["mic", "desktop"]}
            }
        }))
        .unwrap();

        let mut state = State {
            setup: Some(setup.clone()),
            revision: 1,
            scene: Some("live".into()),
            ..State::default()
        };

        // Hotkey hold unmuting `mic` must match `with_hotkey_holds`.
        state
            .hotkey_holds
            .insert("press:1".into(), ("mic".into(), false));
        let cache = Mutex::new(PttCache::default());
        let ctx = Context::from_state(&state, &setup, &cache, false);
        let mic = ctx.sources.iter().find(|s| s.id == "mic").unwrap();
        assert!(!mic.on_break_scene);
        assert!(mic.is_mic);
        assert!(!mic.muted, "hotkey hold should unmute mic");
        assert!(
            ctx.sources
                .iter()
                .filter(|s| s.id != "mic")
                .all(|s| !s.is_mic)
        );

        // Switching to Be right back sets `on_break_scene`.
        state.scene = Some("be-right-back".into());
        let ctx_brb = Context::from_state(&state, &setup, &cache, false);
        assert!(
            ctx_brb
                .sources
                .iter()
                .find(|s| s.id == "mic")
                .unwrap()
                .on_break_scene
        );

        // Adding a push-to-talk binding marks `mic.has_ptt`.
        let mut bindings = isocast_protocol::hotkeys::Bindings::new();
        bindings.insert(
            "ptt".into(),
            Binding {
                keys: "f13".into(),
                action: "audio.push_to_talk".into(),
                args: serde_json::json!({"source": "mic"}),
            },
        );
        setup.hotkeys = bindings.into();
        state.setup = Some(setup.clone());
        state.revision = 2;
        let ctx_ptt = Context::from_state(&state, &setup, &cache, false);
        assert!(
            ctx_ptt
                .sources
                .iter()
                .find(|s| s.id == "mic")
                .unwrap()
                .has_ptt
        );
    }

    // -----------------------------------------------------------------------
    // End-to-end integration test through the real `isocast-engine` Meter,
    // AudioRun, housekeeping loop, and `EngineEvent::Levels` using a fake
    // `Platform` that feeds synthetic PCM buffers as a real `MicrophoneSource`.
    // -----------------------------------------------------------------------

    #[derive(Clone)]
    struct FakeMicPlatform {
        opened: std::sync::mpsc::Sender<AudioSink>,
        now: Arc<AtomicI64>,
    }

    enum Never {}
    struct FakeCapture;

    impl isocast_engine::FramePool for Never {
        type Frame = ();
        fn draw(&mut self, _: &mut dyn FnMut(&mut [u8], usize)) -> anyhow::Result<Option<()>> {
            match *self {}
        }
        fn take(&mut self) -> anyhow::Result<Option<()>> {
            match *self {}
        }
    }
    impl isocast_engine::FileWriter for Never {
        type Frame = ();
        fn start(&mut self, _: Time) -> anyhow::Result<()> {
            match *self {}
        }
        fn append_video(&mut self, _: &(), _: Time) -> anyhow::Result<bool> {
            match *self {}
        }
        fn append_audio(&mut self, _: usize, _: &[f32], _: Time) -> anyhow::Result<bool> {
            match *self {}
        }
        fn finish(self, _: Time) -> anyhow::Result<Finished> {
            match self {}
        }
        fn cancel(self) {
            match self {}
        }
    }
    impl isocast_engine::VideoEncoder for Never {
        type Frame = ();
        fn encode(&mut self, _: &(), _: Time, _: bool) -> anyhow::Result<()> {
            match *self {}
        }
        fn receive(&mut self) -> anyhow::Result<Option<EncodedVideo>> {
            match *self {}
        }
        fn receive_timeout(&mut self, _: Duration) -> anyhow::Result<Option<EncodedVideo>> {
            match *self {}
        }
        fn dropped(&self) -> u64 {
            match *self {}
        }
        fn set_rate(&mut self, _: u32, _: u32) -> anyhow::Result<()> {
            match *self {}
        }
    }
    impl isocast_engine::AudioEncoder for Never {
        fn encode(&mut self, _: &[f32]) -> anyhow::Result<Vec<Vec<u8>>> {
            match *self {}
        }
        fn delay(&self) -> u32 {
            match *self {}
        }
    }
    impl isocast_engine::MediaReader for Never {
        type Frame = ();
        fn next_video(&mut self) -> anyhow::Result<Option<((), Duration)>> {
            match *self {}
        }
        fn next_audio(&mut self) -> anyhow::Result<Option<(Vec<f32>, Duration)>> {
            match *self {}
        }
    }
    impl FrameImporter for Never {
        type Frame = ();
        fn import(&mut self, _: &()) -> anyhow::Result<GpuFrame> {
            match *self {}
        }
        fn target(&mut self, _: &()) -> anyhow::Result<Texture> {
            match *self {}
        }
        fn ycbcr_target(&mut self, _: &()) -> anyhow::Result<(Texture, Texture)> {
            match *self {}
        }
    }

    impl Platform for FakeMicPlatform {
        type Frame = ();
        type FramePool = Never;
        type Writer = Never;
        type Capture = FakeCapture;
        type Importer = Never;
        type Media = Never;
        type Playback = Never;
        type VideoEncoder = Never;
        type AudioEncoder = Never;
        type SharedSurface = ();

        fn now(&self) -> Time {
            Time::from_nanos(self.now.load(Ordering::SeqCst))
        }
        fn devices(&self) -> anyhow::Result<Devices> {
            anyhow::bail!("fake")
        }
        fn permissions(&self) -> anyhow::Result<PermissionsReport> {
            anyhow::bail!("fake")
        }
        fn request_permissions(
            &self,
            _: Option<PermissionKind>,
        ) -> anyhow::Result<PermissionsReport> {
            anyhow::bail!("fake")
        }
        fn open_permission_settings(&self, _: PermissionKind) -> anyhow::Result<String> {
            anyhow::bail!("fake")
        }
        fn media_info(&self, _: &Path) -> anyhow::Result<MediaInfo> {
            anyhow::bail!("fake")
        }
        fn open_media(&self, _: &Path, _: MediaPart) -> anyhow::Result<Never> {
            anyhow::bail!("fake")
        }
        fn frame_importer(&self, _: &Gpu) -> anyhow::Result<Never> {
            anyhow::bail!("fake")
        }
        fn machine(&self) -> Machine {
            Machine {
                chip: "fake".into(),
                memory_gb: 0.0,
                cores: 1,
                os: "fake".into(),
                hardware_encoders: Vec::new(),
            }
        }
        fn probe(&self, _: &str, _: &SourceKind, _: &Canvas) -> anyhow::Result<Option<Probe>> {
            anyhow::bail!("fake")
        }
        fn volume(&self, _: &Path) -> anyhow::Result<Volume> {
            anyhow::bail!("fake")
        }
        fn frame_pool(&self, _: u32, _: u32) -> anyhow::Result<Never> {
            anyhow::bail!("fake")
        }
        fn ycbcr_frame_pool(&self, _: u32, _: u32) -> anyhow::Result<Never> {
            anyhow::bail!("fake")
        }
        fn frame_size(&self, _: &()) -> (u32, u32) {
            (0, 0)
        }
        fn frame_is_ycbcr(&self, _: &()) -> bool {
            false
        }
        fn shared_surface(&self, _: &Gpu, _: u32, _: u32) -> anyhow::Result<((), Texture)> {
            anyhow::bail!("fake")
        }
        fn encode_jpeg(
            &self,
            _: &(),
            _: Option<u32>,
            _: f32,
        ) -> anyhow::Result<(Vec<u8>, u32, u32)> {
            anyhow::bail!("fake")
        }
        fn create_writer(&self, _: &WriterSpec) -> anyhow::Result<Never> {
            anyhow::bail!("fake")
        }
        fn capture_screen(
            &self,
            _: ScreenTarget<'_>,
            _: u32,
            _: bool,
            _: bool,
            _: VideoSink<()>,
        ) -> anyhow::Result<(FakeCapture, CaptureFormat)> {
            anyhow::bail!("fake")
        }
        fn capture_camera(
            &self,
            _: &str,
            _: CameraRequest,
            _: &Canvas,
            _: VideoSink<()>,
        ) -> anyhow::Result<(FakeCapture, CaptureFormat)> {
            anyhow::bail!("fake")
        }
        fn capture_microphone(
            &self,
            _: &str,
            _: Option<&[u32]>,
            sink: AudioSink,
        ) -> anyhow::Result<(FakeCapture, u32)> {
            self.opened.send(sink).unwrap();
            Ok((FakeCapture, 1))
        }
        fn capture_system_audio(
            &self,
            _: &[String],
            _: AudioSink,
            _: bool,
        ) -> anyhow::Result<(FakeCapture, u32)> {
            anyhow::bail!("fake")
        }
        fn play_audio(&self, _: &str, _: AudioRender) -> anyhow::Result<(Never, String)> {
            anyhow::bail!("fake")
        }
        fn capture_browser(
            &self,
            _: &BrowserPage<'_>,
            _: VideoSink<()>,
            _: Option<AudioSink>,
        ) -> anyhow::Result<(FakeCapture, CaptureFormat, Arc<dyn BrowserControl>)> {
            anyhow::bail!("fake")
        }
        fn capture_application_audio(
            &self,
            _: &str,
            _: AudioSink,
        ) -> anyhow::Result<(FakeCapture, u32)> {
            anyhow::bail!("fake")
        }
        fn create_video_encoder(&self, _: &LiveVideoSpec) -> anyhow::Result<Never> {
            anyhow::bail!("fake")
        }
        fn create_audio_encoder(&self, _: &LiveAudioSpec) -> anyhow::Result<Never> {
            anyhow::bail!("fake")
        }
        fn has_secret(&self, _: &str, _: &str) -> anyhow::Result<bool> {
            anyhow::bail!("fake")
        }
        fn secret(&self, _: &str, _: &str) -> anyhow::Result<Option<String>> {
            anyhow::bail!("fake")
        }
        fn set_secret(&self, _: &str, _: &str, _: &str) -> anyhow::Result<()> {
            anyhow::bail!("fake")
        }
        fn delete_secret(&self, _: &str, _: &str) -> anyhow::Result<bool> {
            anyhow::bail!("fake")
        }
    }

    #[test]
    fn real_engine_levels_pipeline_raises_talking_and_dead_mic_and_ignores_fan_and_keyboard() {
        let (tx, opened) = std::sync::mpsc::channel();
        let platform = FakeMicPlatform {
            opened: tx,
            now: Arc::default(),
        };
        let setup = Setup::from_value(serde_json::json!({
            "version": 1,
            "name": "fake-mic",
            "canvas": {"width": 320, "height": 180, "fps": 30},
            "sources": [
                {"id": "mic", "kind": "microphone", "device": "default", "audio": {"muted": true}}
            ],
            "scenes": [{"id": "main", "items": []}],
            "audio": {
                "alerts": {
                    "talking_while_muted": true,
                    "dead_mic_seconds": 1,
                    "silent_program_seconds": 0
                }
            },
            "recording": {
                "folder": "/tmp/isocast-test",
                "program": {"encoder": {"codec": "h264"}, "audio": ["mic"]}
            }
        }))
        .unwrap();

        let mut detector = Detector::default();
        let mut ctx = base_ctx(true);
        ctx.settings = setup.audio.alerts;
        let (tx, events) = std::sync::mpsc::channel();
        let engine = Engine::start(
            &platform,
            &setup,
            Some(Arc::new(isocast_engine::record::SessionControl::default())),
            Some(Arc::new(move |event| {
                let _ = tx.send(event);
            })),
        )
        .expect("engine starts on fake mic platform");

        // Drive capture by acknowledgements from the real reader + meter.
        // Test deadlines guard a hung engine only. A slow runner still feeds
        // exactly the same audio, and cannot pass by skipping the quiet cases.
        let guard = Duration::from_secs(10);
        let sink = opened.recv_timeout(guard).unwrap();
        let mut collected = Vec::new();
        let start = Instant::now();
        let mut tick = 0;
        let mut send = |samples: Vec<f32>, muted, collected: &mut Vec<Event>| {
            ctx.sources[0].muted = muted;
            let at = platform.now();
            tick += (samples.len() / FRAME_SAMPLES) as u64;
            platform.now.store(
                Time::from_nanos(0).add_ticks(tick, 20).as_nanos(),
                Ordering::SeqCst,
            );
            (sink.samples)(&samples, at);
            ctx.at = platform.now();
            let now = start + NOMINAL_TICK * tick as u32;
            let deadline = Instant::now() + guard;
            loop {
                match events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                {
                    EngineEvent::Levels { levels, mic_frames } => {
                        collected.extend(detector.observe_levels(
                            now,
                            Utc::now(),
                            &levels,
                            &mic_frames,
                            &ctx,
                        ));
                        if levels.iter().any(|level| level.source == "mic") {
                            assert_eq!(mic_frames.len(), samples.len() / FRAME_SAMPLES);
                            assert_eq!(mic_frames.last().unwrap().1.at, platform.now());
                            break;
                        }
                    }
                    EngineEvent::Source(status) => {
                        collected.extend(detector.on_source_status(&status, now));
                    }
                    _ => {}
                }
            }
        };

        // 2.2 s each, with uneven deliveries. Even the long blocks of clicks
        // and steady noise must not count as speech.
        for wave in [synth_steady_fan, synth_keyboard_clicks] {
            for first in (0..44).step_by(8) {
                send(
                    (first..(first + 8).min(44)).flat_map(wave).collect(),
                    true,
                    &mut collected,
                );
                assert!(collected.is_empty(), "noise raised: {collected:?}");
            }
        }

        // One complete syllable and pause per housekeeping delivery. A
        // single peak/RMS for the whole batch erases every pause.
        for first in (0..80).step_by(8) {
            send(
                (first..first + 8).flat_map(synth_speech_bursts).collect(),
                true,
                &mut collected,
            );
            assert_eq!(
                collected.len(),
                usize::from(first >= 40),
                "expected talking_while_muted after six 250 ms syllables: {collected:?}"
            );
        }
        assert_alert(
            &collected[0],
            AudioAlertKind::TalkingWhileMuted,
            "mic",
            AudioAlertState::Raised,
        );

        // Unmuting clears immediately. Silence must last a full second from
        // the first zero reading before a dead microphone can be reported.
        for i in 0..=5 {
            send(vec![0.0; FRAME_SAMPLES * 4], false, &mut collected);
            assert_eq!(
                collected.len(),
                if i < 5 { 2 } else { 3 },
                "silence tick {i}: {collected:?}"
            );
        }
        assert_alert(
            &collected[1],
            AudioAlertKind::TalkingWhileMuted,
            "mic",
            AudioAlertState::Cleared,
        );
        assert_alert(
            &collected[2],
            AudioAlertKind::DeadMic,
            "mic",
            AudioAlertState::Raised,
        );

        (sink.stopped)("fake mic unplugged".into());
        let deadline = Instant::now() + guard;
        loop {
            if let EngineEvent::Source(status) = events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
                && status.state == SourceRun::Failed
            {
                collected
                    .extend(detector.on_source_status(&status, start + NOMINAL_TICK * tick as u32));
                break;
            }
        }
        assert_eq!(
            collected.len(),
            4,
            "expected clear on unplug: {collected:?}"
        );
        assert_alert(
            &collected[3],
            AudioAlertKind::DeadMic,
            "mic",
            AudioAlertState::Cleared,
        );
        engine.stop();
    }

    #[test]
    fn setting_changes_while_alert_is_up_clear_immediately_and_daemon_problems_include_fix() {
        let mut detector = Detector::default();
        let t0 = Instant::now();
        let wall0 = Utc::now();
        let mut ctx = base_ctx(true);

        // Raise talking_while_muted, then flip talking_while_muted = false while up.
        for tick in 0..80 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let frame = meter_pcm(tick, &synth_speech_bursts(tick));
            let evs = detector.observe_levels(
                now,
                wall0,
                &[
                    level("mic", frame.peak_db, frame.rms_db),
                    level(PROGRAM, -120.0, -120.0),
                ],
                &[("mic".into(), frame)],
                &ctx,
            );
            if !evs.is_empty() {
                assert_alert(
                    &evs[0],
                    AudioAlertKind::TalkingWhileMuted,
                    "mic",
                    AudioAlertState::Raised,
                );
                break;
            }
        }
        ctx.settings.talking_while_muted = false;
        let cleared = detector.reconcile(t0 + Duration::from_secs(4), &ctx);
        assert_eq!(cleared.len(), 1);
        assert_alert(
            &cleared[0],
            AudioAlertKind::TalkingWhileMuted,
            "mic",
            AudioAlertState::Cleared,
        );

        // Raise dead_mic at 10 s, then raise dead_mic_seconds to 30 while up -> clears immediately,
        // and re-raises once continuous silence reaches 30 s.
        ctx.sources[0].muted = false;
        let t_dead = t0 + Duration::from_secs(5);
        for tick in 0..210 {
            let now = t_dead + NOMINAL_TICK * tick as u32;
            let _ = detector.observe_levels(
                now,
                wall0,
                &[level("mic", -120.0, -120.0), level(PROGRAM, -20.0, -25.0)],
                &[],
                &ctx,
            );
        }
        assert_eq!(detector.active_alerts().len(), 1);
        ctx.settings.dead_mic_seconds = 30;
        let cleared_threshold = detector.reconcile(t_dead + Duration::from_secs(11), &ctx);
        assert_eq!(cleared_threshold.len(), 1);
        assert_alert(
            &cleared_threshold[0],
            AudioAlertKind::DeadMic,
            "mic",
            AudioAlertState::Cleared,
        );
        let mut reraised = false;
        for tick in 220..620 {
            let now = t_dead + NOMINAL_TICK * tick as u32;
            let evs = detector.observe_levels(
                now,
                wall0,
                &[level("mic", -120.0, -120.0), level(PROGRAM, -20.0, -25.0)],
                &[],
                &ctx,
            );
            if !evs.is_empty() {
                assert_alert(
                    &evs[0],
                    AudioAlertKind::DeadMic,
                    "mic",
                    AudioAlertState::Raised,
                );
                reraised = true;
                break;
            }
        }
        assert!(
            reraised,
            "dead_mic should re-raise once new 30 s threshold is met"
        );

        // Verify Daemon::audio_alert_problems returns empty when idle.
        let daemon = Daemon::default();
        assert!(daemon.audio_alert_problems().is_empty());
    }

    #[test]
    fn gated_mic_routing_holds_cover_health_and_idle_gate() {
        // D05-12(1): 1 s speech, 3 s hard-gated digital zero, then 2 s speech
        // must not lift the noise floor above the speech itself.
        let mut tracker = MicTracker::default();
        let mut triggered = false;
        for tick in 0..120usize {
            let at = Time::from_nanos(0).add_ticks(tick as u64 + 1, 20);
            let frame = if (20..80).contains(&tick) {
                MicFrame {
                    at,
                    peak_db: -120.0,
                    rms_db: -120.0,
                }
            } else {
                // Modulate between -22 and -16 dBFS (6 dB spread, 4 dB crest).
                let rms_db = if tick.is_multiple_of(2) { -22.0 } else { -16.0 };
                MicFrame {
                    at,
                    peak_db: rms_db + 4.0,
                    rms_db,
                }
            };
            tracker.push(frame);
            if tick >= 80 && tracker.is_talking_while_muted() {
                triggered = true;
            }
        }
        assert!(triggered, "hard-gated speech should still trigger");

        // D05-12(2,3): held push-to-mute, MonitorOnly, and unrouted mics are
        // suppressed; an ISO-only routed mic stays watched while recording.
        let mut setup = Setup::from_value(serde_json::json!({
            "version": 1, "name": "route",
            "canvas": {"width": 320, "height": 180, "fps": 30},
            "sources": [
                {"id": "cam", "kind": "test_pattern"},
                {"id": "mic", "kind": "microphone", "device": "default", "audio": {"muted": true}},
                {"id": "spare", "kind": "microphone", "device": "default", "audio": {"muted": true}}
            ],
            "scenes": [{"id": "live", "items": []}],
            "recording": {
                "folder": "/tmp/isocast-test",
                "program": {"encoder": {"codec": "h264"}, "audio": ["mic"]},
                "iso": {"enabled": true, "sources": ["cam"], "audio": ["spare"]}
            }
        }))
        .unwrap();
        let mut state = State {
            setup: Some(setup.clone()),
            scene: Some("live".into()),
            ..State::default()
        };
        let cache = Mutex::default();
        let stream_only =
            Context::for_programs_with(&state, &setup, &cache, vec![CanvasId::Main], false, false);
        assert!(stream_only.watch_speech(&stream_only.sources[0]));
        assert!(!stream_only.watch_speech(&stream_only.sources[1]));
        let iso_rec = Context::for_programs_with(&state, &setup, &cache, vec![], false, true);
        assert!(iso_rec.watch_speech(&iso_rec.sources[1]));

        state
            .hotkey_holds
            .insert("ptm".into(), ("mic".into(), true));
        let held =
            Context::for_programs_with(&state, &setup, &cache, vec![CanvasId::Main], false, false);
        assert!(!held.watch_speech(&held.sources[0]));
        state.hotkey_holds.clear();

        setup.sources[1].audio.monitor = isocast_protocol::Monitoring::MonitorOnly;
        let mon =
            Context::for_programs_with(&state, &setup, &cache, vec![CanvasId::Main], false, false);
        assert!(!mon.watch_speech(&mon.sources[0]));

        // D05-11: Cover preserves source_health and health_seeded; reconcile
        // prunes non-audio/removed sources; engine stop resets both.
        let daemon = Daemon::default();
        let status = |id: &str, run: SourceRun| SourceStatus {
            source: id.into(),
            state: run,
            detail: None,
            capture_mode: None,
            warning: None,
            error: None,
            needs_pick: false,
            width: None,
            height: None,
            fps: None,
            received_fps: None,
            channels: None,
        };
        daemon
            .mic_watch
            .on_source_changed(&status("mic", SourceRun::Failed));
        daemon
            .mic_watch
            .on_source_changed(&status("cam", SourceRun::Running));
        {
            let mut det = daemon.mic_watch.inner.lock();
            det.health_seeded = true;
            det.ever_active = true;
        }
        daemon
            .mic_watch
            .health_seeded
            .store(true, Ordering::Release);
        daemon.mic_watch.has_state.store(true, Ordering::Release);
        daemon.cover.gate.on(Time::from_nanos(1), true);
        daemon.mic_watch_on_levels(&[], &[]);
        {
            let mut det = daemon.mic_watch.inner.lock();
            assert!(det.health_seeded);
            assert!(!det.mic_is_running("mic"));
            det.reconcile(Instant::now(), &base_ctx(false));
            assert!(det.source_health.contains_key("mic"));
            assert!(!det.source_health.contains_key("cam"));
        }
        daemon.mic_watch.on_engine_stopped();
        assert!(!daemon.mic_watch.health_seeded.load(Ordering::Acquire));
        assert!(daemon.mic_watch.inner.lock().source_health.is_empty());

        // D05-14: idle gate stays false when idle, and sets conservatively when
        // state is locked during a lifecycle event.
        assert!(!daemon.mic_watch.may_be_active.load(Ordering::Acquire));
        {
            let _held = daemon.state.lock();
            daemon.mic_watch_on_event(&Event::EngineChanged { running: true });
            assert!(daemon.mic_watch.may_be_active.load(Ordering::Acquire));
        }
        daemon.cover.gate.off(Time::from_nanos(2));
        daemon.mic_watch_on_levels(&[], &[]);
        assert!(!daemon.mic_watch.may_be_active.load(Ordering::Acquire));
    }

    #[test]
    fn talking_while_muted_is_suppressed_when_another_live_mic_hears_speech() {
        let t0 = Instant::now();
        let wall0 = Utc::now();
        let make_ctx = |spare_iso: bool, live_muted: bool| Context {
            at: Time::from_nanos(0),
            settings: AudioAlertsSettings::default(),
            programs: vec![CanvasId::Main],
            extra_peaks: Vec::new(),
            // Put the muted mic first to verify source order doesn't matter.
            sources: vec![
                SourceSnapshot {
                    id: "spare".into(),
                    is_mic: true,
                    muted: true,
                    held_muted: false,
                    in_program_audio: !spare_iso,
                    in_iso_audio: spare_iso,
                    routed: true,
                    on_air: true,
                    on_break_scene: false,
                    has_ptt: false,
                },
                SourceSnapshot {
                    id: "mic".into(),
                    is_mic: true,
                    muted: live_muted,
                    held_muted: false,
                    in_program_audio: true,
                    in_iso_audio: false,
                    routed: true,
                    on_air: true,
                    on_break_scene: false,
                    has_ptt: false,
                },
            ],
        };

        // Both mics hear the same voice (even with the live mic 2 ticks behind):
        // no false alert on the muted duplicate.
        let mut det = Detector::default();
        let ctx = make_ctx(false, false);
        for tick in 0..80 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let wall = wall0 + chrono::Duration::milliseconds(50 * tick as i64);
            let spare_frame = meter_pcm(tick, &synth_speech_bursts(tick));
            let live_pcm = if tick >= 2 {
                synth_speech_bursts(tick - 2)
            } else {
                vec![0.0; FRAME_SAMPLES]
            };
            let live_frame = meter_pcm(tick, &live_pcm);
            let events = det.observe_levels(
                now,
                wall,
                &[
                    level("spare", spare_frame.peak_db, spare_frame.rms_db),
                    level("mic", live_frame.peak_db, live_frame.rms_db),
                    level(PROGRAM, live_frame.peak_db, live_frame.rms_db),
                ],
                &[("spare".into(), spare_frame), ("mic".into(), live_frame)],
                &ctx,
            );
            assert!(events.is_empty(), "tick {tick}: {events:?}");
        }

        // If the unmuted mic is silent, talking into the muted mic still alerts.
        let mut silent_live = Detector::default();
        let mut raised = false;
        for tick in 0..80 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let wall = wall0 + chrono::Duration::milliseconds(50 * tick as i64);
            let spare_frame = meter_pcm(tick, &synth_speech_bursts(tick));
            let quiet_frame = meter_pcm(tick, &[0.0; FRAME_SAMPLES]);
            let events = silent_live.observe_levels(
                now,
                wall,
                &[
                    level("spare", spare_frame.peak_db, spare_frame.rms_db),
                    level("mic", -60.0, -65.0),
                    level(PROGRAM, -60.0, -65.0),
                ],
                &[("spare".into(), spare_frame), ("mic".into(), quiet_frame)],
                &ctx,
            );
            if events.iter().any(|e| {
                matches!(
                    e,
                    Event::AudioAlert {
                        kind: AudioAlertKind::TalkingWhileMuted,
                        source,
                        state: AudioAlertState::Raised,
                        ..
                    } if source == "spare"
                )
            }) {
                raised = true;
                break;
            }
        }
        assert!(
            raised,
            "silent live mic must not suppress muted speech alert"
        );

        // An unmuted program-only mic does not suppress a muted ISO-only mic.
        let mut iso_det = Detector::default();
        let iso_ctx = make_ctx(true, false);
        let mut iso_raised = false;
        for tick in 0..80 {
            let now = t0 + NOMINAL_TICK * tick as u32;
            let wall = wall0 + chrono::Duration::milliseconds(50 * tick as i64);
            let frame = meter_pcm(tick, &synth_speech_bursts(tick));
            let events = iso_det.observe_levels(
                now,
                wall,
                &[
                    level("spare", frame.peak_db, frame.rms_db),
                    level("mic", frame.peak_db, frame.rms_db),
                    level(PROGRAM, frame.peak_db, frame.rms_db),
                ],
                &[("spare".into(), frame), ("mic".into(), frame)],
                &iso_ctx,
            );
            if events.iter().any(|e| {
                matches!(
                    e,
                    Event::AudioAlert {
                        kind: AudioAlertKind::TalkingWhileMuted,
                        source,
                        state: AudioAlertState::Raised,
                        ..
                    } if source == "spare"
                )
            }) {
                iso_raised = true;
                break;
            }
        }
        assert!(
            iso_raised,
            "program-only live mic must not hide muted ISO-only mic"
        );
    }
}
