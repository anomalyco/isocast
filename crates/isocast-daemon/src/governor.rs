//! One sampler/decision owner, outside media callbacks and without disk I/O.
use crate::{Daemon, streams::Output};
use isocast_engine::Platform;
use isocast_engine::governor::{Controller, MemoryPressure, Sample, canvas_slot};
use isocast_protocol::{
    CanvasId, PROGRAM,
    api::{Event, LiveStatus},
    governor::GovernorSettings,
    stream::StreamState,
};
use std::collections::HashMap;
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};

const ACTIVE_INTERVAL: Duration = Duration::from_millis(100);
const IDLE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Previous {
    session: Option<u64>,
    record_frames: u64,
    main: (bool, u64, u64),
    /// Every other canvas's (protected, drawn, missed), by canvas.
    canvases: HashMap<CanvasId, (bool, u64, u64)>,
    streams: HashMap<String, (Option<String>, u64)>,
    stalls: u64,
    progressed: Option<Instant>,
    cpu_late: bool,
}

/// Cheap lifecycle/pressure probe. No setup, status strings, engine stats or
/// file lists are cloned until something changes or there is actual pressure.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Activity {
    revision: u64,
    enabled: bool,
    session: Option<u64>,
    recording: bool,
    paused: bool,
    streams: [[u32; 3]; 2],
    replay: [bool; 2],
}

impl Activity {
    fn active(self) -> bool {
        self.recording
            || self.streams.iter().flatten().any(|count| *count > 0)
            || self.replay.iter().any(|running| *running)
    }
}

fn activity(daemon: &Daemon) -> (Activity, bool) {
    let state = daemon.state.read();
    let mut activity = Activity {
        revision: state.revision,
        enabled: state
            .setup
            .as_ref()
            .is_none_or(|setup| setup.governor.enabled),
        session: state.session.as_ref().map(|session| session.id),
        recording: state
            .session
            .as_ref()
            .is_some_and(|session| session.files.lock().is_some()),
        paused: false,
        streams: [[0; 3]; 2],
        replay: [state.replay.active_on(CanvasId::Main), extra_replay(&state)],
    };
    let mut pressure = false;
    if let Some(session) = &state.session
        && let Some(live) = session.live.lock().as_ref()
    {
        activity.paused = live.paused;
        pressure = live.disk.as_ref().is_some_and(|disk| disk.behind());
    }
    for (id, output) in &state.streams {
        let Output::Running(stream) = output else {
            continue;
        };
        let stream_state = stream.governor_state();
        let index = match stream_state {
            StreamState::Connecting => 0,
            StreamState::Live => 1,
            StreamState::Reconnecting => 2,
            _ => continue,
        };
        let main = crate::streams::slot_canvas(id).0.is_main();
        activity.streams[usize::from(!main)][index] += 1;
        if activity.enabled && stream_state == StreamState::Live {
            pressure |= stream.governor_congestion() >= 0.25;
        }
    }
    (activity, pressure)
}

/// A replay buffer of a canvas besides main runs.
fn extra_replay(state: &crate::State) -> bool {
    if !state.replay.active() {
        return false;
    }
    let Some(setup) = state.setup.as_ref() else {
        return false;
    };
    (setup.vertical.is_some() && state.replay.active_on(CanvasId::Vertical))
        || setup.canvases.iter().any(|canvas| {
            canvas
                .id
                .as_deref()
                .and_then(|id| CanvasId::parse(id).ok())
                .is_some_and(|id| state.replay.active_on(id))
        })
}

pub(super) fn start(daemon: &Arc<Daemon>) {
    let weak = Arc::downgrade(daemon);
    let failed = weak.clone();
    if let Err(error) = isocast_diagnostics::spawn(
        "output headroom",
        move || {
            #[cfg(target_os = "macos")]
            let mut monitor = isocast_platform_macos::pressure::LoadMonitor::default();
            let mut controller = Controller::default();
            let mut previous = Previous::default();
            let mut last_activity: Option<Activity> = None;
            loop {
                let Some(daemon) = weak.upgrade() else { break };
                if daemon.shutting_down.load(Ordering::SeqCst) {
                    break;
                }
                let (activity, mut pressure) = activity(&daemon);
                let active = activity.active();
                if active {
                    controller.observe_monitors();
                    // Keep #90 alive even with automatic policy disabled.
                    #[cfg(target_os = "macos")]
                    {
                        if let Some(warning) = monitor.poll() {
                            daemon.publish(Event::Warning {
                                message: warning.message,
                            });
                        }
                    }
                    // A busy background build with zero drops and on-time
                    // clocks must not wake 10 Hz engine.info() sampling.
                    // MemoryPressure::Warning only blocks recovery, when
                    // controller.needs_poll() is already true.
                    let cpu_sensitive = controller.has_recent_loss() || previous.cpu_late;
                    pressure |= isocast_engine::governor::is_software_renderer()
                        || crate::platform::native()
                            .governor_headroom()
                            .is_some_and(|sample| {
                                sample.encoder_threatened
                                    || sample.memory_pressure == Some(MemoryPressure::Critical)
                                    || sample.thermal_state >= 2
                                    || (cpu_sensitive
                                        && sample.cpu_percent.is_some_and(|cpu| cpu >= 90.0))
                            });
                } else if last_activity.is_some_and(Activity::active) {
                    // Clear stale native warning/health once, not on idle ticks.
                    #[cfg(target_os = "macos")]
                    {
                        monitor = Default::default();
                    }
                }
                let native = isocast_engine::record::pressure::snapshot();
                if active {
                    pressure |= native.0 > 0 || native.2 != previous.stalls;
                } else {
                    previous.stalls = native.2;
                    previous.progressed = None;
                    previous.cpu_late = false;
                }
                if last_activity != Some(activity)
                    || controller.needs_poll()
                    || active && activity.enabled && pressure
                {
                    let (settings, sample) = sample(&daemon, &mut previous);
                    if let Some(governor) = controller.tick(&settings, &sample) {
                        daemon.publish(Event::GovernorChanged { governor });
                    }
                }
                last_activity = Some(activity);
                drop(daemon);
                if active || activity.session.is_some() || controller.needs_poll() {
                    std::thread::sleep(ACTIVE_INTERVAL);
                } else {
                    controller.wait_idle(IDLE_INTERVAL);
                }
            }
        },
        move |_| {
            if let Some(daemon) = failed.upgrade() {
                daemon.publish(Event::Warning { message: "Automatic quality monitoring stopped; native overload protection remains active. Restart the engine after recording".into() });
            }
        },
    ) {
        daemon.publish(Event::Warning {
            message: format!("output headroom monitoring unavailable: {error}"),
        });
    }
}

struct SetupSnapshot {
    settings: GovernorSettings,
    canvas_fps: u32,
    recent_seconds: f64,
    program_enabled: bool,
    iso_enabled: bool,
    /// Every canvas besides main (#84): `(id, program file name, recording enabled)`.
    extras: Vec<(CanvasId, String, bool)>,
}

impl SetupSnapshot {
    fn from_setup(setup: Option<&isocast_protocol::Setup>) -> Self {
        let Some(setup) = setup else {
            return Self {
                settings: GovernorSettings::default(),
                canvas_fps: 30,
                recent_seconds: 1.0,
                program_enabled: false,
                iso_enabled: false,
                extras: Vec::new(),
            };
        };
        let extras = setup
            .extra_canvas_ids()
            .into_iter()
            .map(|canvas| {
                let enabled = setup
                    .extra_canvas(canvas)
                    .and_then(|v| v.recording.as_ref())
                    .is_some_and(|p| p.enabled);
                (canvas, canvas.program(), enabled)
            })
            .collect();
        Self {
            settings: setup.governor.clone(),
            canvas_fps: setup.canvas.fps,
            recent_seconds: (3.0 / f64::from(setup.canvas.fps.max(1))).max(1.5),
            program_enabled: setup.recording.program.enabled,
            iso_enabled: setup.recording.iso.enabled && !setup.recording.iso.sources.is_empty(),
            extras,
        }
    }
}

struct LiveSnapshot {
    has_program: bool,
    has_iso: bool,
    recorded_extras: Vec<CanvasId>,
    prores_files: u32,
    software_prores_files: u32,
    frames: u64,
    disk: Option<(Option<u64>, bool)>,
}

impl LiveSnapshot {
    fn from_live(live: &LiveStatus, extras: &[(CanvasId, String, bool)]) -> Self {
        let mut has_program = false;
        let mut has_iso = false;
        let mut recorded_extras = Vec::new();
        let mut prores_files = 0;
        let mut software_prores_files = 0;
        let mut frames = 0u64;
        for file in &live.files {
            if file.source == PROGRAM {
                has_program = true;
            } else if let Some((canvas, _, _)) =
                extras.iter().find(|(_, name, _)| *name == file.source)
            {
                if !recorded_extras.contains(canvas) {
                    recorded_extras.push(*canvas);
                }
            } else {
                has_iso = true;
            }
            if file.codec.is_some_and(|codec| {
                !matches!(
                    codec,
                    isocast_protocol::Codec::H264 | isocast_protocol::Codec::Hevc
                )
            }) {
                prores_files += 1;
                software_prores_files += u32::from(file.hardware_accelerated == Some(false));
            }
            frames += file.frames;
        }
        Self {
            has_program,
            has_iso,
            recorded_extras,
            prores_files,
            software_prores_files,
            frames,
            disk: live
                .disk
                .as_ref()
                .map(|disk| (disk.measured_at_ms, disk.behind())),
        }
    }
}

fn sample(daemon: &Daemon, previous: &mut Previous) -> (GovernorSettings, Sample) {
    let (setup, engine, session, ready, live, streams, replay, secondary_replay, monitors) = {
        let state = daemon.state.read();
        let setup = SetupSnapshot::from_setup(state.setup.as_ref());
        let streams = state
            .streams
            .iter()
            .filter_map(|(id, output)| {
                let Output::Running(stream) = output else {
                    return None;
                };
                let status = stream.status();
                status
                    .is_active()
                    .then(|| (id.clone(), status, stream.governor_congestion()))
            })
            .collect::<Vec<_>>();
        let secondary_replay = if state.replay.active() {
            setup
                .extras
                .iter()
                .filter_map(|(canvas, _, _)| state.replay.active_on(*canvas).then_some(*canvas))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let replay = [
            state.replay.active_on(CanvasId::Main),
            !secondary_replay.is_empty(),
        ];
        let live = state.session.as_ref().and_then(|s| {
            s.live
                .lock()
                .as_ref()
                .map(|live| LiveSnapshot::from_live(live, &setup.extras))
        });
        (
            setup,
            state.engine.clone(),
            state.session.as_ref().map(|s| s.id),
            state
                .session
                .as_ref()
                .is_some_and(|s| s.files.lock().is_some()),
            live,
            streams,
            replay,
            secondary_replay,
            state
                .wanted_at
                .is_some_and(|at| at.elapsed() < Duration::from_secs(3)),
        )
    };
    let mut sample = Sample {
        canvas_fps: setup.canvas_fps,
        has_monitors: monitors,
        ..Default::default()
    };
    let (pressure, iso, stalls) = isocast_engine::record::pressure::snapshot();
    sample.headroom = crate::platform::native().governor_headroom();
    let pause = engine
        .as_ref()
        .and_then(|engine| engine.control().pause_status(crate::now()));
    let paused = pause.is_some_and(|p| p.paused);
    let recording = ready && !paused;
    // A take keeps its original files when the editable setup changes.
    // Use those files, not a newly disabled program/ISO checkbox.
    sample.main_protected = recording
        && live
            .as_ref()
            .map_or(setup.program_enabled, |live| live.has_program);
    sample.secondary_canvases = if !recording {
        Vec::new()
    } else if let Some(live) = &live {
        live.recorded_extras.clone()
    } else {
        setup
            .extras
            .iter()
            .filter_map(|(canvas, _, enabled)| enabled.then_some(*canvas))
            .collect()
    };
    sample.vertical_protected = !sample.secondary_canvases.is_empty();
    sample.has_isos = recording && live.as_ref().map_or(setup.iso_enabled, |live| live.has_iso);
    let mut progressed = false;
    sample.has_stream = !streams.is_empty();
    let mut live_stream = false;
    previous
        .streams
        .retain(|id, _| streams.iter().any(|(key, ..)| key == id));
    for (id, status, congestion) in &streams {
        // One bit per canvas (#84): an extra canvas's congestion retunes
        // only that canvas's encoders, never main's.
        let canvas = crate::streams::slot_canvas(id).0;
        let vertical = !canvas.is_main();
        let canvas_bit = 1u32 << canvas_slot(canvas);
        sample.stream_canvases |= canvas_bit;
        // Connecting is not upload saturation; don't reduce a normal cold start.
        if status.state == StreamState::Live {
            live_stream = true;
            sample.upload_congestion = sample.upload_congestion.max(*congestion);
            if *congestion >= 0.25 {
                sample.congested_canvases |= canvas_bit;
            }
            if vertical {
                sample.vertical_protected = true;
                if !sample.secondary_canvases.contains(&canvas) {
                    sample.secondary_canvases.push(canvas);
                }
            } else {
                sample.main_protected = true;
            }
        }
        if let Some((since, frames)) = previous.streams.get(id)
            && *since == status.since
        {
            progressed |= status.frames_sent > *frames;
        }
        previous
            .streams
            .insert(id.clone(), (status.since.clone(), status.frames_sent));
    }
    // Replay shares a protected main encoder. Its own sink reports native
    // loss through the shared encoder worker's immediate loss hook.
    sample.main_protected |= replay[0];
    sample.vertical_protected |= replay[1];
    for canvas in secondary_replay {
        if !sample.secondary_canvases.contains(&canvas) {
            sample.secondary_canvases.push(canvas);
        }
    }
    let replay_active = replay.iter().any(|on| *on);
    sample.active = ready || sample.has_stream || replay_active;
    sample.live_stream = live_stream;
    sample.paused = (!ready || paused) && !live_stream && !replay_active;
    sample.has_vertical = sample.vertical_protected;
    let active_session = session.filter(|_| ready);
    let new_session = active_session.is_some()
        && active_session != previous.session
        && !live_stream
        && !replay_active;
    if !sample.active || new_session {
        previous.stalls = stalls;
        previous.progressed = None;
        previous.cpu_late = false;
        previous.main.0 = false;
        previous.canvases.clear();
        progressed = false;
    }
    sample.encoder_pressure = pressure > 0 || stalls != previous.stalls;
    sample.native_iso_percent = iso;
    previous.stalls = stalls;
    if let Some(live) = &live {
        sample.prores_files = live.prores_files;
        sample.software_prores_files = live.software_prores_files;
        if active_session.is_some() && previous.session == active_session && !paused {
            progressed |= live.frames > previous.record_frames;
        }
        previous.record_frames = live.frames;
        // Live dropped-frame totals include delayed, deliberately refused
        // vertical pictures. Never reinterpret those totals as new loss on
        // restoration/pinning or a take reset. File/encoder/route producers
        // publish new unintended losses with owner-local admission provenance.
        sample.disk_behind = live.disk.and_then(|(measured_at_ms, behind)| {
            measured_at_ms
                .filter(|at| isocast_engine::governor::clock_ms().saturating_sub(*at) < 5000)
                .map(|_| behind)
        });
    } else {
        sample.disk_behind = Some(false);
        previous.record_frames = 0;
    }
    previous.session = active_session;
    if let Some(engine) = engine.filter(|_| sample.active) {
        let info = engine.info();
        let main = (
            sample.main_protected,
            info.program_frames,
            info.missed_frames,
        );
        if main.0 && previous.main.0 {
            sample.protected_loss |= main.2 > previous.main.2;
            progressed |= main.1 > previous.main.1;
        }
        previous.main = main;
        // Every other canvas's program (`info.canvases`, the vertical one
        // included).
        previous
            .canvases
            .retain(|id, _| info.canvases.iter().any(|c| c.id == *id));
        for canvas in &info.canvases {
            let current = (
                sample.secondary_canvases.contains(&canvas.id),
                canvas.program_frames,
                canvas.missed_frames,
            );
            if let Some(last) = previous.canvases.get(&canvas.id)
                && current.0
                && last.0
            {
                sample.protected_loss |= current.2 > last.2;
                progressed |= current.1 > last.1;
            }
            previous.canvases.insert(canvas.id, current);
        }
        let budget = 1_000_000.0 / f64::from(info.canvas.fps.max(1));
        sample.gpu_late = info.compositor.gpu_wait_us.p99 > budget;
        sample.cpu_late = info.clocks.iter().any(|c| {
            c.wake_lateness_us.p99 > c.period_ms * 1500.0
                && ((c.id == PROGRAM && sample.main_protected)
                    || sample
                        .secondary_canvases
                        .iter()
                        .any(|canvas| c.id == canvas.program()))
        });
        previous.cpu_late = sample.cpu_late;
        // Async GPU latency may exceed one frame while throughput still fits.
        sample.gpu_headroom = info.compositor.gpu_wait_us.p99 < budget * 1.4;
    } else {
        sample.gpu_headroom = true;
        previous.main.0 = false;
        previous.canvases.clear();
        previous.cpu_late = false;
    }
    if !sample.active || sample.paused {
        previous.progressed = None;
    } else if progressed {
        previous.progressed = Some(Instant::now());
    }
    sample.progressed = previous
        .progressed
        .is_some_and(|at| at.elapsed().as_secs_f64() < setup.recent_seconds);
    (setup.settings, sample)
}
