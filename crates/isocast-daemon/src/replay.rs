//! The replay buffer's methods (G.2): `replay_start`, `replay_stop`,
//! `replay_save` and `replay_status`. The buffer itself is in
//! `isocast_engine::replay`. Each canvas has its own buffer (#96): the
//! main one's unless the params say `canvas: vertical`.

use super::*;
use isocast_engine::replay::{OnChange as OnReplayChange, ReplayBuffer};
use isocast_protocol::counted;
use isocast_protocol::replay::{ReplaySaved, ReplayState, ReplayStatus};
use std::collections::BTreeMap;

fn wrong(message: impl Into<String>) -> RpcError {
    RpcError {
        code: RpcError::WRONG_STATE,
        message: message.into(),
    }
}

/// How messages name `canvas`'s buffer.
fn what(canvas: CanvasId) -> String {
    match canvas {
        CanvasId::Main => "the replay buffer".into(),
        CanvasId::Vertical => "the vertical replay buffer".into(),
        other => format!("canvas {other:?}'s replay buffer"),
    }
}

/// The CLI flag that picks `canvas`, and MCP's argument.
fn flag(canvas: CanvasId) -> String {
    match canvas {
        CanvasId::Main => String::new(),
        other => format!(" --canvas {other}"),
    }
}

fn mcp_arg(canvas: CanvasId) -> String {
    match canvas {
        CanvasId::Main => String::new(),
        other => format!(" with canvas \"{other}\""),
    }
}

/// Why `canvas`'s buffer can't start: the live setup doesn't have it.
fn no_canvas(setup: &Setup, canvas: CanvasId) -> String {
    match canvas {
        CanvasId::Vertical => "canvas: the live setup has no vertical canvas; add one with the \
             patch {\"vertical\": {}} (`isocast apply --patch`, or MCP's apply_change), then \
             start its replay buffer"
            .into(),
        other => setup.unknown_canvas("canvas", other),
    }
}

/// An empty slot, for canvases whose buffer never ran.
static NO_SLOT: ReplaySlot = ReplaySlot {
    generation: 0,
    start_gen: 0,
    stop_gen: 0,
    buffer: None,
    starting: false,
    drops_reported: crate::diagnostics::DropWarnGate::new(),
    program_misses_reported: crate::diagnostics::DropWarnGate::new(),
};

/// One canvas's replay buffer: the running one, or the last (kept for its
/// final status).
#[derive(Default)]
pub(super) struct ReplaySlot {
    /// Buffers actually installed, so failed or cancelled starts never orphan
    /// waiting replay cues.
    generation: u64,
    /// Identifies the in-flight `replay_start` attempt owning `starting`.
    start_gen: u64,
    /// Bumped by `replay_stop` / `replay_stop_all` to cancel an in-flight start.
    stop_gen: u64,
    pub(super) buffer: Option<Arc<ReplayBuffer>>,
    /// A start is getting the engine or encoder ready (outside the state lock).
    pub(super) starting: bool,
    /// Losses already warned about.
    pub(super) drops_reported: crate::diagnostics::DropWarnGate,
    /// Missed program ticks already warned about.
    pub(super) program_misses_reported: crate::diagnostics::DropWarnGate,
}

impl ReplaySlot {
    fn active(&self) -> bool {
        self.starting || self.buffer.as_ref().is_some_and(|b| b.is_running())
    }
}

/// The daemon's replay buffers, one per canvas.
#[derive(Default)]
pub(super) struct ReplayOutput {
    main: ReplaySlot,
    /// The other canvases' (`[vertical]`, `[[canvases]]`), by canvas.
    extras: BTreeMap<CanvasId, ReplaySlot>,
}

impl ReplayOutput {
    fn slot(&self, canvas: CanvasId) -> &ReplaySlot {
        match canvas {
            CanvasId::Main => &self.main,
            other => self.extras.get(&other).unwrap_or(&NO_SLOT),
        }
    }

    fn slot_mut(&mut self, canvas: CanvasId) -> &mut ReplaySlot {
        match canvas {
            CanvasId::Main => &mut self.main,
            other => self.extras.entry(other).or_default(),
        }
    }

    fn existing_slot_mut(&mut self, canvas: CanvasId) -> Option<&mut ReplaySlot> {
        match canvas {
            CanvasId::Main => Some(&mut self.main),
            other => self.extras.get_mut(&other),
        }
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = (CanvasId, &mut ReplaySlot)> {
        std::iter::once((CanvasId::Main, &mut self.main))
            .chain(self.extras.iter_mut().map(|(&canvas, slot)| (canvas, slot)))
    }

    /// A buffer (of any canvas) keeps its program now (or is about to),
    /// so the engine is needed.
    pub(super) fn active(&self) -> bool {
        self.main.active() || self.extras.values().any(ReplaySlot::active)
    }

    /// `canvas`'s buffer keeps its program now (or is about to).
    pub(super) fn active_on(&self, canvas: CanvasId) -> bool {
        self.slot(canvas).active()
    }

    /// A save/stop planned while idle (or starting) belongs to the next
    /// running buffer only.
    pub(super) fn cue_generation(&self, canvas: CanvasId) -> u64 {
        let slot = self.slot(canvas);
        let running = slot.buffer.as_ref().is_some_and(|b| b.is_running());
        slot.generation + u64::from(!running)
    }

    /// How to stop the running buffers, for messages refusing something
    /// while they run.
    pub(super) fn stop_hint(&self) -> String {
        let running: Vec<_> = std::iter::once(CanvasId::Main)
            .chain(self.extras.keys().copied())
            .filter(|&canvas| self.active_on(canvas))
            .collect();
        let cli: Vec<_> = running
            .iter()
            .map(|&canvas| format!("`isocast replay stop{}`", flag(canvas)))
            .collect();
        let mcp: Vec<_> = running
            .iter()
            .map(|&canvas| format!("MCP's stop_replay{}", mcp_arg(canvas)))
            .collect();
        format!("{}, or {}", cli.join(" and "), mcp.join(" and "))
    }

    /// The main canvas's buffer's status.
    pub(super) fn status_for(&self, setup: Option<&Setup>) -> ReplayStatus {
        self.status_on(CanvasId::Main, setup)
    }

    pub(super) fn status_on(&self, canvas: CanvasId, setup: Option<&Setup>) -> ReplayStatus {
        match &self.slot(canvas).buffer {
            Some(buffer) => buffer.status(),
            None => ReplayStatus {
                canvas,
                state: ReplayState::Off,
                seconds: setup.map_or(30, |setup| setup.recording.replay.seconds),
                max_memory_bytes: setup.map_or(0, |setup| {
                    u64::from(setup.recording.replay.max_memory_mb) << 20
                }),
                ..Default::default()
            },
        }
    }

    /// The vertical canvas's buffer's status, while the setup has that
    /// canvas or its buffer ran.
    pub(super) fn vertical_status(&self, setup: Option<&Setup>) -> Option<ReplayStatus> {
        self.canvas_status(CanvasId::Vertical, setup)
    }

    /// Extra canvas `canvas`'s buffer's status, while the setup has that
    /// canvas or its buffer ran.
    pub(super) fn canvas_status(
        &self,
        canvas: CanvasId,
        setup: Option<&Setup>,
    ) -> Option<ReplayStatus> {
        let has = setup.is_some_and(|setup| setup.has_canvas(canvas));
        (has || self.slot(canvas).buffer.is_some()).then(|| self.status_on(canvas, setup))
    }
}

fn same_engine(state: &State, engine: &Arc<dyn LiveEngine>) -> bool {
    state.engine.as_ref().is_some_and(|current| {
        std::ptr::eq(
            Arc::as_ptr(current).cast::<()>(),
            Arc::as_ptr(engine).cast::<()>(),
        )
    })
}

fn canvas_stopped_error(canvas: CanvasId, reason: &str) -> RpcError {
    let recovery = if canvas.is_main()
        || reason.contains("scene state is broken")
        || reason.contains("scene worker has broken state")
    {
        "restart the engine once recording and streaming stop"
    } else {
        "after recording stops, turn the canvas off and on again \
         (Settings › Video), or restart the engine"
    };
    let whose = match canvas {
        CanvasId::Main => "the main canvas".to_string(),
        CanvasId::Vertical => "the vertical canvas".to_string(),
        other => format!("canvas {other:?}"),
    };
    wrong(format!(
        "{whose} stopped ({reason}), so its replay buffer can't start; {recovery}"
    ))
}

struct ReplayStartGuard<'a> {
    daemon: &'a Daemon,
    canvas: CanvasId,
    start_gen: u64,
    active: bool,
}

impl ReplayStartGuard<'_> {
    fn finish(&mut self, state: &mut State) {
        if self.active {
            self.active = false;
            if let Some(slot) = state.replay.existing_slot_mut(self.canvas)
                && slot.start_gen == self.start_gen
            {
                slot.starting = false;
            }
        }
    }
}

impl Drop for ReplayStartGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.daemon.state.lock();
            self.finish(&mut state);
        }
    }
}

#[test]
fn live_gpu_client_names_a_starting_replay() {
    let mut state = State::default();
    state.replay.slot_mut(CanvasId::Vertical).starting = true;
    assert_eq!(state.live_gpu_client(), Some("stop the replay buffer"));
}

#[test]
fn warn_and_stop_all_skip_missing_vertical_and_cancel_extra_starts() {
    let daemon = Daemon::default();
    daemon.warn_replay_drops();
    daemon.replay_stop_all();
    assert!(daemon.state.read().replay.extras.is_empty());

    let extra = CanvasId::parse("square").unwrap();
    {
        let mut state = daemon.state.lock();
        state.replay.main.starting = true;
        state.replay.slot_mut(extra).starting = true;
    }
    daemon.replay_stop_all();
    let state = daemon.state.read();
    assert_eq!(state.replay.main.stop_gen, 1);
    assert_eq!(state.replay.slot(extra).stop_gen, 1);
    assert!(!state.replay.extras.contains_key(&CanvasId::Vertical));
}

impl Daemon {
    pub(super) fn replay_status(&self, canvas: CanvasId) -> ReplayStatus {
        let state = self.state.read();
        state.replay.status_on(canvas, state.setup.as_ref())
    }

    fn replay_start_block(
        &self,
        state: &State,
        canvas: CanvasId,
        stop_gen: u64,
        engine: &Arc<dyn LiveEngine>,
    ) -> Option<RpcError> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Some(wrong("the daemon is shutting down"));
        }
        if state.replay.slot(canvas).stop_gen != stop_gen {
            return Some(wrong(format!(
                "{} was stopped before it started",
                what(canvas)
            )));
        }
        if state.tuning {
            return Some(wrong("wait for tune to finish"));
        }
        if native().retiring_video() {
            return Some(wrong("wait for GPU recovery before starting replay"));
        }
        if !same_engine(state, engine) {
            return Some(wrong("the live engine stopped before replay could start"));
        }
        match state.setup.as_ref() {
            None => return Some(state.no_setup("no program to keep")),
            Some(setup) if !setup.has_canvas(canvas) => {
                return Some(wrong(no_canvas(setup, canvas)));
            }
            Some(_) => {}
        }
        engine
            .canvas_stopped(canvas)
            .map(|reason| canvas_stopped_error(canvas, &reason))
    }

    pub(super) fn replay_start(
        self: &Arc<Self>,
        canvas: CanvasId,
    ) -> Result<ReplayStatus, RpcError> {
        let (start_gen, stop_gen) = {
            let mut state = self.state.lock();
            if self.shutting_down.load(Ordering::SeqCst) {
                return Err(wrong("the daemon is shutting down"));
            }
            if state.replay.active_on(canvas) {
                return Err(wrong(format!(
                    "{} is already running; save it (`isocast replay save{}`, or MCP's \
                     save_replay{}) or stop it first",
                    what(canvas),
                    flag(canvas),
                    mcp_arg(canvas)
                )));
            }
            match state.setup.as_ref() {
                None => return Err(state.no_setup("no program to keep")),
                Some(setup) if !setup.has_canvas(canvas) => {
                    return Err(wrong(no_canvas(setup, canvas)));
                }
                Some(_) => {}
            }
            if state.tuning {
                return Err(wrong("wait for tune to finish"));
            }
            if native().retiring_video() {
                return Err(wrong("wait for GPU recovery before starting replay"));
            }
            self.check_cue(&state, false)?;
            // Until the buffer is in the state, this keeps the engine from
            // idling out and a second start out.
            let slot = state.replay.slot_mut(canvas);
            slot.start_gen += 1;
            slot.starting = true;
            (slot.start_gen, slot.stop_gen)
        };
        let mut guard = ReplayStartGuard {
            daemon: self,
            canvas,
            start_gen,
            active: true,
        };
        let engine = self.ensure_engine();
        let (engine, replay_settings, stream_settings) = {
            let mut state = self.state.lock();
            if self.shutting_down.load(Ordering::SeqCst) {
                guard.finish(&mut state);
                return Err(wrong("the daemon is shutting down"));
            }
            if state.replay.slot(canvas).stop_gen != stop_gen {
                guard.finish(&mut state);
                return Err(wrong(format!(
                    "{} was stopped before it started",
                    what(canvas)
                )));
            }
            if let Err(err) = self.claim_cue(&state) {
                guard.finish(&mut state);
                return Err(err);
            }
            let engine = match engine {
                Ok(engine) => engine,
                Err(err) => {
                    guard.finish(&mut state);
                    return Err(err);
                }
            };
            if let Some(err) = self.replay_start_block(&state, canvas, stop_gen, &engine) {
                guard.finish(&mut state);
                return Err(err);
            }
            let Some(setup) = state.setup.as_ref() else {
                guard.finish(&mut state);
                return Err(state.no_setup("no program to keep"));
            };
            let stream = match canvas {
                CanvasId::Main => setup.stream.clone(),
                other => match setup.extra_canvas(other) {
                    Some(extra) => extra.stream.clone(),
                    None => {
                        let message = no_canvas(setup, other);
                        guard.finish(&mut state);
                        return Err(wrong(message));
                    }
                },
            };
            (engine, setup.recording.replay.clone(), stream)
        };
        let daemon = Arc::downgrade(self);
        let on_change: OnReplayChange = Arc::new(move |replay| {
            if let Some(daemon) = daemon.upgrade() {
                daemon.publish(Event::Replay {
                    replay: replay.clone(),
                });
            }
        });
        // Encoder creation runs outside `state` so a slow or hung hardware
        // encoder cannot stall `request_stop`; the engine's encoder hub lock
        // still shares one encoder with a concurrent stream.
        let buffer = Arc::new(
            engine
                .replay(
                    canvas,
                    &replay_settings,
                    stream_settings.as_ref(),
                    on_change,
                )
                .map_err(failed)?,
        );
        let previous = {
            let mut state = self.state.lock();
            guard.finish(&mut state);
            if let Some(err) = self.replay_start_block(&state, canvas, stop_gen, &engine) {
                drop(state);
                let stopped = buffer.stop();
                self.publish(Event::Replay { replay: stopped });
                drop(buffer);
                return Err(err);
            }
            let slot = state.replay.slot_mut(canvas);
            slot.generation += 1;
            let previous = slot.buffer.replace(buffer.clone());
            slot.drops_reported = crate::diagnostics::DropWarnGate::new();
            slot.program_misses_reported = crate::diagnostics::DropWarnGate::new();
            previous
        };
        // Dropping an ended buffer may join its encoder thread; keep it unlocked.
        drop(previous);
        Ok(buffer.status())
    }

    pub(super) fn replay_stop(&self, canvas: CanvasId) -> Result<ReplayStatus, RpcError> {
        let buffer = {
            let mut state = self.state.lock();
            self.claim_cue(&state)?;
            if let Some(buffer) = &state.replay.slot(canvas).buffer
                && buffer.is_running()
            {
                buffer.clone()
            } else if state.replay.slot(canvas).starting {
                if let Some(slot) = state.replay.existing_slot_mut(canvas) {
                    slot.stop_gen += 1;
                }
                return Ok(state.replay.status_on(canvas, state.setup.as_ref()));
            } else {
                match &state.replay.slot(canvas).buffer {
                    Some(buffer) => {
                        let status = buffer.status();
                        return Err(wrong(match status.last_error {
                            Some(error) => {
                                format!("{} isn't running: it stopped ({error})", what(canvas))
                            }
                            None => format!("{} isn't running", what(canvas)),
                        }));
                    }
                    None => return Err(wrong(format!("{} isn't running", what(canvas)))),
                }
            }
        };
        // Stopped outside the lock: the last output waits for the encoder.
        let status = buffer.stop();
        self.publish(Event::Replay {
            replay: status.clone(),
        });
        Ok(status)
    }

    /// Stop every canvas's buffer that runs (the engine is stopping).
    pub(super) fn replay_stop_all(&self) {
        let running = {
            let mut state = self.state.lock();
            let mut running = Vec::new();
            for (_, slot) in state.replay.iter_mut() {
                if slot.starting {
                    slot.stop_gen += 1;
                }
                if let Some(buffer) = &slot.buffer
                    && buffer.is_running()
                {
                    running.push(buffer.clone());
                }
            }
            running
        };
        for buffer in running {
            let status = buffer.stop();
            self.publish(Event::Replay { replay: status });
        }
    }

    /// End `canvas`'s buffer with a failure, for example when only that
    /// canvas's compositor failed (#96).
    pub(super) fn fail_canvas_replay(&self, canvas: CanvasId, why: &str) {
        let buffer = self.state.read().replay.slot(canvas).buffer.clone();
        if let Some(buffer) = buffer {
            buffer.fail(why.to_string());
        }
    }

    pub(super) fn replay_save(&self, canvas: CanvasId) -> Result<ReplaySaved, RpcError> {
        let (buffer, folder, container, keep_free) = {
            let state = self.state.read();
            self.claim_cue(&state)?;
            let buffer = match &state.replay.slot(canvas).buffer {
                Some(buffer) if buffer.is_running() => buffer.clone(),
                _ => {
                    return Err(wrong(format!(
                        "{} isn't running; start it first (`isocast replay start{}`, or MCP's \
                         start_replay{}), then save",
                        what(canvas),
                        flag(canvas),
                        mcp_arg(canvas)
                    )));
                }
            };
            let setup = state
                .setup
                .as_ref()
                .ok_or_else(|| state.no_setup("nowhere to save"))?;
            // Into the running recording's project, as OBS saves replays
            // beside recordings; else the recordings folder.
            let folder = state
                .session
                .as_ref()
                .and_then(|session| session.project.as_ref())
                .map(|project| project.folder.clone())
                .unwrap_or_else(|| expand_home(&setup.recording.folder));
            (
                buffer,
                folder,
                setup.recording.program.encoder.container,
                (setup.recording.keep_free_gb * 1e9) as u64,
            )
        };
        if let Some(problem) = relative_folder(&folder.to_string_lossy()) {
            return Err(wrong(format!("recording.folder: {problem}")));
        }
        // For a network caller, where it saves (the running recording's
        // project, or the recordings folder) is inside the folder roots,
        // checked right before writing and used as checked (decision 26).
        let folder = self.checked_path(
            "folder",
            &folder.to_string_lossy(),
            crate::roots::Access::Write,
        )?;
        // The vertical canvas's replays end in "vertical", as its
        // recordings do.
        let name = format!(
            "Replay {}{}",
            chrono::Local::now().format("%Y-%m-%d %H-%M-%S"),
            match canvas {
                CanvasId::Main => String::new(),
                other => format!(" {other}"),
            }
        );
        let room = |bytes: u64| -> Result<()> {
            if let Some(free) = free_bytes(&folder)
                && free < bytes.saturating_add(keep_free)
            {
                bail!(
                    "not enough free space in {} for the replay ({:.0} MB, keeping \
                     recording.keep_free_gb free)",
                    folder.display(),
                    bytes as f64 / 1e6
                );
            }
            Ok(())
        };
        let saved = buffer
            .save(&folder, &name, container, &room)
            .map_err(failed)?;
        self.publish(Event::ReplaySaved {
            saved: saved.clone(),
        });
        Ok(saved)
    }

    /// Warn once per new loss, like the stream's, for each canvas's buffer:
    /// frames it never got, and program ticks the compositor missed while
    /// it ran (saved replays show those too).
    pub(super) fn warn_replay_drops(&self) {
        let mut losses = Vec::new();
        {
            let mut state = self.state.lock();
            for (canvas, slot) in state.replay.iter_mut() {
                let Some(status) = slot.buffer.as_ref().map(|b| b.status()) else {
                    continue;
                };
                if status.state != ReplayState::Running {
                    continue;
                }
                let now = std::time::Instant::now();
                let (drop_delta, drop_warn) =
                    slot.drops_reported
                        .observe(status.dropped_frames, now, false);
                let (miss_delta, miss_warn) =
                    slot.program_misses_reported
                        .observe(status.program_missed_frames, now, false);
                if drop_warn.is_none() && drop_delta > 0 {
                    isocast_diagnostics::diagnostic!(
                        "warn";
                        "{} missed {} ({} so far)",
                        what(canvas),
                        counted(drop_delta, "frame"),
                        status.dropped_frames
                    );
                }
                if miss_warn.is_none() && miss_delta > 0 {
                    isocast_diagnostics::diagnostic!(
                        "warn";
                        "{} program missed {} ({} so far)",
                        what(canvas),
                        counted(miss_delta, "frame"),
                        status.program_missed_frames
                    );
                }
                let dropped = drop_warn.unwrap_or(0);
                let missed = miss_warn.unwrap_or(0);
                if dropped > 0 || missed > 0 {
                    losses.push((
                        canvas,
                        dropped,
                        status.dropped_frames,
                        missed,
                        status.program_missed_frames,
                    ));
                }
            }
        }
        for (canvas, dropped, total_dropped, missed, total_missed) in losses {
            if dropped > 0 {
                let unaffected = match canvas {
                    CanvasId::Main => "The program, recordings and stream are unaffected",
                    _ => "The programs, recordings and streams are unaffected",
                };
                self.publish(Event::Warning {
                    message: format!(
                        "{} missed {} ({total_dropped} so far); saved replays show the picture \
                         before longer there. {unaffected}",
                        what(canvas),
                        counted(dropped, "frame"),
                    ),
                });
            }
            if missed > 0 {
                let program = match canvas {
                    CanvasId::Main => "The program".to_string(),
                    CanvasId::Vertical => "The vertical program".to_string(),
                    other => format!("Canvas {other:?}'s program"),
                };
                // Only when automatic quality is limiting them (not when
                // previews are pinned, closed or it is off).
                let previews = if isocast_engine::governor::status().preview_fps.is_some() {
                    " Previews give way until it keeps up."
                } else {
                    ""
                };
                self.publish(Event::Warning {
                    message: format!(
                        "{program} missed {} while {} ran ({total_missed} since it started: the \
                         compositor was too busy to draw them); saved replays show the picture \
                         before longer there.{previews}",
                        counted(missed, "frame"),
                        what(canvas),
                    ),
                });
            }
        }
    }
}
