//! The governor puts the program first: while an output takes it and it
//! misses ticks at a rate, previews give way a step a second down to
//! pausing, then come back a step per 30 s without losses. Its own test
//! binary: the governor's limits are process-wide, and other tests read
//! them; the tests here take turns.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use isocast_engine::governor::{self, Controller, Headroom, MemoryPressure, Sample};
use isocast_protocol::CanvasId;
use isocast_protocol::governor::GovernorSettings;

static TURN: Mutex<()> = Mutex::new(());

/// A replay buffer (the main program protected, no files) with two
/// previews open, on a hardware renderer, everything else healthy.
fn replay_with_previews() -> Sample {
    Sample {
        canvas_fps: 30,
        active: true,
        main_protected: true,
        has_monitors: true,
        progressed: true,
        gpu_headroom: true,
        disk_behind: Some(false),
        ..Default::default()
    }
}

/// The preview limit the governor reports (None: at the viewers' rate),
/// and what a viewer asking for 30 fps gets.
fn previews() -> (Option<u32>, u32) {
    (governor::status().preview_fps, governor::monitor_fps(30))
}

/// Ticks of one controller on a synthetic clock, in seconds from its start.
struct Run {
    controller: Controller,
    settings: GovernorSettings,
    t0: Instant,
}

impl Run {
    fn new() -> Self {
        Self {
            controller: Controller::default(),
            settings: GovernorSettings::default(),
            t0: Instant::now(),
        }
    }

    fn tick(&mut self, seconds: f64, sample: &Sample) {
        let at = self.t0 + Duration::from_secs_f64(seconds);
        self.controller.tick_at(&self.settings, sample, at);
    }

    /// A miss at `seconds`, seen by that tick.
    fn miss(&mut self, seconds: f64, sample: &Sample) {
        governor::program_missed(CanvasId::Main, 1);
        self.tick(seconds, sample);
    }

    /// Tick each of `steps` (seconds, with a miss or not) and check what
    /// previews get after it.
    fn expect(&mut self, sample: &Sample, steps: &[(f64, bool, Option<u32>, u32)]) {
        for &(seconds, missed, limit, rate) in steps {
            if missed {
                self.miss(seconds, sample);
            } else {
                self.tick(seconds, sample);
            }
            let what = if missed { "a miss" } else { "quiet" };
            assert_eq!(previews(), (limit, rate), "{what} at {seconds} s");
        }
    }
}

#[test]
fn previews_give_way_to_a_missing_program_and_come_back() {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let sample = replay_with_previews();
    let mut run = Run::new();
    run.expect(&sample, &[(0.0, false, None, 30)]);

    // One miss is a hiccup; a second within 5 s is a rate: a step, then a
    // step a second while it lasts.
    run.expect(
        &sample,
        &[
            (1.0, true, None, 30),
            (1.5, true, Some(15), 15),
            (2.0, true, Some(15), 15),
            (2.6, true, Some(5), 5),
            (3.7, true, Some(0), 0),
        ],
    );
    let status = governor::status();
    assert!(status.previews_paused, "{status:?}");
    assert_eq!(
        status.previews_paused_why(),
        Some("until the program keeps up")
    );

    // Back a step per 30 s without losses, counted from the first quiet
    // tick once fewer than two misses are left in the window (8 s).
    run.expect(
        &sample,
        &[
            (8.0, false, Some(0), 0),
            (37.9, false, Some(0), 0),
            (38.0, false, Some(5), 5),
        ],
    );
    assert!(!governor::status().previews_paused);

    // Missing again right after a restore: back down, and the next restore
    // waits 120 s from the first new miss (39 s), not 30.
    run.expect(
        &sample,
        &[
            (39.0, true, Some(5), 5),
            (39.5, true, Some(0), 0),
            (75.0, false, Some(0), 0),
            (158.9, false, Some(0), 0),
            (159.1, false, Some(5), 5),
            (189.0, false, Some(5), 5),
            (189.2, false, Some(15), 15),
            (219.0, false, Some(15), 15),
            (219.2, false, None, 30),
        ],
    );
}

#[test]
fn isolated_misses_and_an_output_opening_cost_previews_nothing() {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let sample = replay_with_previews();

    // A hiccup every 6 s never adds up to a rate (the controller ticks
    // every 100 ms in the daemon; a quiet tick after each).
    let mut run = Run::new();
    run.tick(0.0, &sample);
    for n in 1..=10 {
        let at = f64::from(n) * 6.0;
        run.expect(
            &sample,
            &[(at, true, None, 30), (at + 0.5, false, None, 30)],
        );
    }
    drop(run);

    // Misses while an output opens, before the program delivered its first
    // frame, don't count; once it delivers, a rate does.
    let mut run = Run::new();
    let opening = Sample {
        progressed: false,
        ..replay_with_previews()
    };
    run.expect(
        &opening,
        &[
            (0.0, true, None, 30),
            (0.2, true, None, 30),
            (0.4, true, None, 30),
            (1.4, true, None, 30),
            (1.6, false, None, 30),
        ],
    );
    run.expect(
        &sample,
        &[
            (2.0, true, None, 30),
            (2.5, true, None, 30),
            (3.0, true, Some(15), 15),
        ],
    );
}

#[test]
fn without_an_output_or_with_a_pinned_rate_misses_change_nothing() {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // With no output, previews are all the program feeds.
    let idle = Sample {
        active: false,
        main_protected: false,
        ..replay_with_previews()
    };
    let mut run = Run::new();
    for n in 0..6 {
        run.expect(&idle, &[(f64::from(n) * 0.5, true, None, 30)]);
    }
    drop(run);

    // Kept settings are kept: a pinned preview rate never gives way.
    let mut run = Run::new();
    run.settings = GovernorSettings {
        pins: vec!["preview.fps".into()],
        ..GovernorSettings::default()
    };
    let sample = replay_with_previews();
    for n in 0..6 {
        run.expect(&sample, &[(f64::from(n) * 0.5, true, None, 30)]);
    }
}

#[test]
fn single_two_frame_burst_steps_down_once() {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let sample = Sample {
        canvas_fps: 60,
        ..replay_with_previews()
    };
    let mut run = Run::new();
    run.tick(0.0, &sample);

    // One 2-frame burst must step 60 -> 30 once, not ratchet down to paused
    // while those same two misses remain in the 5 s window.
    governor::program_missed(CanvasId::Main, 2);
    run.tick(1.0, &sample);
    assert_eq!(
        (governor::status().preview_fps, governor::monitor_fps(60)),
        (Some(30), 30)
    );
    for half in 3u32..=12 {
        let at = f64::from(half) * 0.5;
        run.tick(at, &sample);
        assert_eq!(
            (governor::status().preview_fps, governor::monitor_fps(60)),
            (Some(30), 30),
            "quiet at {at} s"
        );
    }
    assert!(!governor::status().previews_paused);

    // Once the burst leaves the 5 s window, 30 quiet seconds restore 60 fps.
    run.tick(6.5, &sample);
    run.tick(36.0, &sample);
    assert_eq!(governor::status().preview_fps, Some(30));
    run.tick(36.5, &sample);
    assert_eq!(
        (governor::status().preview_fps, governor::monitor_fps(60)),
        (None, 60)
    );
}

#[test]
fn recovery_allows_busy_cpu_unless_late_or_software_prores_and_blocks_stale_headroom() {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let with_headroom = |age_ms, cpu_late, software_prores_files| Sample {
        cpu_late,
        software_prores_files,
        headroom: Some(Headroom {
            age_ms,
            ready: true,
            recovery_ratio: 0.2,
            cpu_percent: Some(95.0),
            thermal_state: 0,
            memory_pressure: Some(MemoryPressure::Normal),
            ..Default::default()
        }),
        ..replay_with_previews()
    };
    let mut run = Run::new();
    let base = replay_with_previews();
    run.tick(0.0, &base);
    governor::program_missed(CanvasId::Main, 2);
    run.tick(1.0, &base);
    assert_eq!(previews(), (Some(15), 15));

    // A stalled headroom sampler (> 500 ms old) must not read as healthy.
    let stale = with_headroom(800.0, false, 0);
    run.tick(7.0, &stale);
    run.tick(40.0, &stale);
    assert_eq!(previews(), (Some(15), 15));

    // High CPU still blocks recovery when program clocks are late or software
    // ProRes is running.
    let late = with_headroom(10.0, true, 0);
    run.tick(41.0, &late);
    run.tick(75.0, &late);
    assert_eq!(previews(), (Some(15), 15));

    let sw_prores = with_headroom(10.0, false, 1);
    run.tick(76.0, &sw_prores);
    run.tick(110.0, &sw_prores);
    assert_eq!(previews(), (Some(15), 15));

    // A busy background build with on-time clocks and hardware encoding recovers.
    let busy_ok = with_headroom(10.0, false, 0);
    run.tick(111.0, &busy_ok);
    run.tick(140.5, &busy_ok);
    assert_eq!(previews(), (Some(15), 15));
    run.tick(141.0, &busy_ok);
    assert_eq!(previews(), (None, 30));
}

#[test]
fn memory_warning_blocks_recovery_without_shedding() {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let with_memory = |level| Sample {
        headroom: Some(Headroom {
            age_ms: 10.0,
            ready: true,
            recovery_ratio: 0.1,
            memory_pressure: Some(level),
            ..Default::default()
        }),
        ..replay_with_previews()
    };
    let normal = with_memory(MemoryPressure::Normal);
    let warning = with_memory(MemoryPressure::Warning);
    let critical = with_memory(MemoryPressure::Critical);
    let mut run = Run::new();
    run.tick(0.0, &normal);

    for at in [1.0, 2.0, 3.0, 5.0, 10.0] {
        run.tick(at, &warning);
        assert_eq!(previews(), (None, 30), "warning at {at} s");
        assert_eq!(governor::status().bottleneck, None);
    }

    run.tick(11.0, &critical);
    run.tick(12.5, &critical);
    assert_eq!(previews(), (None, 30));
    run.tick(13.0, &critical);
    assert_eq!(previews(), (Some(15), 15));
    assert_eq!(governor::status().bottleneck.as_deref(), Some("memory"));

    for at in [14.0, 44.0, 50.0] {
        run.tick(at, &warning);
        assert_eq!(previews(), (Some(15), 15), "warning hold at {at} s");
    }

    run.tick(51.0, &normal);
    run.tick(80.5, &normal);
    assert_eq!(previews(), (Some(15), 15));
    run.tick(81.0, &normal);
    assert_eq!(previews(), (None, 30));
}

#[test]
fn gpu_late_requires_recent_loss_and_sustains_across_quiet_ticks() {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let quiet_gpu = Sample {
        gpu_late: true,
        gpu_headroom: false,
        ..replay_with_previews()
    };
    let loss_gpu = Sample {
        gpu_late: true,
        gpu_headroom: false,
        protected_loss: true,
        ..replay_with_previews()
    };
    let mut run = Run::new();
    run.tick(0.0, &replay_with_previews());

    // Async GPU latency above one frame without loss must not shed.
    for at in [1.0, 2.0, 3.0, 5.0] {
        run.tick(at, &quiet_gpu);
        assert_eq!(previews(), (None, 30));
        assert_eq!(governor::status().bottleneck, None);
    }

    // One protected loss every 300 ms keeps GPU pressure sustained across
    // quiet 100 ms ticks until the 2 s threshold fires.
    for step in 0u32..=20 {
        let at = 10.0 + f64::from(step) * 0.1;
        let sample = if step.is_multiple_of(3) {
            &loss_gpu
        } else {
            &quiet_gpu
        };
        run.tick(at, sample);
        assert_eq!(
            governor::status().bottleneck.as_deref(),
            Some("GPU"),
            "step {step}"
        );
        if step < 20 {
            assert_eq!(previews(), (None, 30), "step {step}");
        }
    }
    run.tick(12.1, &quiet_gpu);
    assert_eq!(previews(), (Some(15), 15));
}

#[test]
fn polls_until_delivering_and_keeps_loss_pause_reason_during_live_stream() {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut run = Run::new();
    let paused = Sample {
        paused: true,
        progressed: false,
        ..replay_with_previews()
    };
    run.tick(0.0, &paused);
    assert!(!run.controller.needs_poll());

    let opening = Sample {
        progressed: false,
        ..replay_with_previews()
    };
    run.tick(0.5, &opening);
    assert!(run.controller.needs_poll());

    let live = Sample {
        has_stream: true,
        live_stream: true,
        ..replay_with_previews()
    };
    run.tick(1.0, &live);
    assert!(!run.controller.needs_poll());

    // After skipping quiet ticks for an hour, the first real burst still counts.
    governor::program_missed(CanvasId::Main, 2);
    assert!(run.controller.needs_poll());
    run.tick(3600.0, &live);
    assert_eq!(previews(), (Some(15), 15));

    run.miss(3601.5, &live);
    assert_eq!(previews(), (Some(5), 5));
    run.miss(3603.0, &live);
    assert_eq!(previews(), (Some(0), 0));
    let status = governor::status();
    assert!(status.previews_paused, "{status:?}");
    assert_eq!(
        status.previews_paused_why(),
        Some("until the program keeps up")
    );
}
