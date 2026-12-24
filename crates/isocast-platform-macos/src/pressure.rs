//! Early warning for a loss of encoding headroom while our workload is stable.
//! macOS does not expose other applications' encoder sessions. A latency step
//! is evidence of contention, not proof of which process caused it.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use isocast_protocol::api::LoadWarning;
use objc2::rc::autoreleasepool;
use objc2_foundation::NSProcessInfo;

static ENCODERS: Mutex<Vec<Weak<EncodeHealth>>> = Mutex::new(Vec::new());
static WARNING: Mutex<Option<LoadWarning>> = Mutex::new(None);
static FAILURES: AtomicU64 = AtomicU64::new(0);
static HEADROOM: Mutex<Option<(Instant, isocast_engine::governor::Headroom)>> = Mutex::new(None);

pub fn headroom() -> Option<isocast_engine::governor::Headroom> {
    let value = HEADROOM.lock().unwrap_or_else(|e| e.into_inner());
    value.as_ref().map(|(at, sample)| {
        let mut sample = sample.clone();
        sample.age_ms = at.elapsed().as_secs_f64() * 1000.0;
        sample
    })
}

pub fn warning() -> Option<LoadWarning> {
    WARNING.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Non-consuming host CPU observation for bounded calibration cells. Native
/// ProRes software encoding can run in a service outside isocastd; process
/// CPU alone must not be called its full cost.
pub(crate) fn system_cpu_seconds() -> Option<f64> {
    unsafe extern "C" {
        fn mach_host_self() -> u32;
        fn host_processor_info(
            host: u32,
            flavor: i32,
            processors: *mut u32,
            info: *mut *mut i32,
            count: *mut u32,
        ) -> i32;
        fn vm_deallocate(task: u32, address: usize, size: usize) -> i32;
        static mach_task_self_: u32;
    }
    static HOST: OnceLock<u32> = OnceLock::new();
    let host = *HOST.get_or_init(|| unsafe { mach_host_self() });
    let mut ticks: *mut i32 = std::ptr::null_mut();
    let mut count = 0u32;
    let mut processors = 0u32;
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    // host_statistics(HOST_CPU_LOAD_INFO) is cached for about a second on
    // these Macs: a full 0.6s active cell can read zero CPU. Per-CPU counters
    // are fresh; their returned Mach allocation must be released every time.
    if hz <= 0
        || unsafe { host_processor_info(host, 2, &mut processors, &mut ticks, &mut count) } != 0
        || ticks.is_null()
    {
        return None;
    }
    let valid = processors > 0 && processors <= 4096 && processors.checked_mul(4) == Some(count);
    let seconds = valid.then(|| {
        // SAFETY: the successful native call returned count integer entries,
        // checked against four CPU-state counters per processor above.
        let ticks = unsafe { std::slice::from_raw_parts(ticks.cast::<u32>(), count as usize) };
        ticks
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u64::from(c[0]) + u64::from(c[1]) + u64::from(c[3]))
            .sum::<u64>() as f64
            / hz as f64
    });
    // SAFETY: exactly the allocation and byte count returned by Mach; no
    // references to its counters survive the calculation above.
    unsafe {
        vm_deallocate(
            mach_task_self_,
            ticks as usize,
            count as usize * std::mem::size_of::<i32>(),
        )
    };
    seconds
}

pub(crate) fn session_failed(status: i32) {
    // -12908 also means descriptor exhaustion; callers exclude that first.
    if status == -12908 {
        FAILURES.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn monotonic_ns() -> u64 {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::zeroed();
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, time.as_mut_ptr()) } != 0 {
        return 0;
    }
    let time = unsafe { time.assume_init() };
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

/// Callback-side counters only: no locks, allocations, or system sampling on
/// the encoder threads. The daemon samples them every 100 ms.
pub(crate) struct EncodeHealth {
    protected: AtomicBool,
    pending: AtomicU64,
    began: AtomicU64,
    completed: AtomicU64,
    peak_ns: AtomicU64,
    frame_ns: u64,
}

impl EncodeHealth {
    pub(crate) fn new(fps: u32, protected: bool) -> Arc<Self> {
        let health = Arc::new(Self {
            protected: AtomicBool::new(protected),
            pending: AtomicU64::new(0),
            began: AtomicU64::new(0),
            completed: AtomicU64::new(0),
            peak_ns: AtomicU64::new(0),
            frame_ns: 1_000_000_000 / u64::from(fps.max(1)),
        });
        let mut encoders = ENCODERS.lock().unwrap_or_else(|e| e.into_inner());
        encoders.retain(|e| e.strong_count() > 0);
        encoders.push(Arc::downgrade(&health));
        health
    }

    pub(crate) fn protect(&self, protected: bool) {
        self.protected.store(protected, Ordering::Relaxed);
    }

    pub(crate) fn submit(&self) -> u64 {
        let now = monotonic_ns();
        if self.pending.load(Ordering::Relaxed) == 0 {
            self.began.store(now, Ordering::Relaxed);
        }
        // Publish the timestamp before the pending picture. Otherwise a poll
        // at a parked encoder's first submission could see the old idle gap.
        self.pending.fetch_add(1, Ordering::Release);
        now
    }

    pub(crate) fn complete(&self, submitted: u64) {
        let now = monotonic_ns();
        self.completed.store(now, Ordering::Relaxed);
        if submitted != 0 {
            self.peak_ns
                .fetch_max(now.saturating_sub(submitted), Ordering::Relaxed);
        }
        self.pending.fetch_sub(1, Ordering::Release);
    }
}

struct Baseline {
    encoder: Weak<EncodeHealth>,
    started: bool,
    changed: Instant,
    latency_ns: u64,
}

struct EncoderSample {
    ready: bool,
    cpu_ready: bool,
    threatened: bool,
    latency_ns: u64,
    pending: u64,
    active: bool,
    recovery_ratio: f64,
}

/// How long to retain the last non-zero-delta `HOST_CPU_LOAD_INFO` sample
/// while the kernel's ~1 s cache returns unchanged ticks to a 10 Hz poller.
const CPU_HOLD: Duration = Duration::from_secs(2);
/// Upper bound on the learned CPU baseline so starting or splitting on an
/// already-loaded Mac (>= 85% CPU) cannot push `cpu_baseline + 15.0` past 100%.
const MAX_CPU_BASELINE: f64 = 75.0;
/// Settle window per protected encoder before its learned baseline is used.
const SETTLE_WINDOW: Duration = Duration::from_secs(5);
/// Warm-up skipped before recording a protected encoder's baseline latency.
const BASELINE_WARMUP: Duration = Duration::from_secs(1);
/// Cap on a learned per-encoder latency baseline (in frame periods) so a
/// startup stall cannot mask later contention while keeping headroom above the
/// 8-frame `limit` floor.
const MAX_BASELINE_FRAMES: u64 = 8;

fn cause_rank(cause: &str) -> u8 {
    match cause {
        "thermal" => 3,
        "system_load" => 2,
        "encoder_contention" => 1,
        _ => 0,
    }
}

fn should_escalate(current: Option<&str>, next: &str) -> bool {
    current.is_none_or(|c| cause_rank(next) > cause_rank(c))
}

/// Called by the daemon's diagnostics worker, never from a capture thread.
pub struct LoadMonitor {
    encoders: Vec<Baseline>,
    changed: Instant,
    cpu_ticks: Option<[u32; 4]>,
    last_cpu: Option<(Instant, f64)>,
    cpu_baseline: f64,
    failures: u64,
    threatened_since: Option<Instant>,
    quiet_since: Instant,
    last_announced: HashMap<&'static str, Instant>,
}

impl Default for LoadMonitor {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            encoders: Vec::new(),
            changed: now,
            cpu_ticks: None,
            last_cpu: None,
            cpu_baseline: 0.0,
            failures: 0,
            threatened_since: None,
            quiet_since: now,
            last_announced: HashMap::new(),
        }
    }
}

impl Drop for LoadMonitor {
    fn drop(&mut self) {
        *WARNING.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *HEADROOM.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl LoadMonitor {
    /// Returns a warning on an episode's rising edge, at most once per cause
    /// every three minutes. Status follows every episode, including a muted
    /// one, until five quiet seconds have elapsed. Splits reset neither limit.
    pub fn poll(&mut self) -> Option<LoadWarning> {
        let now = Instant::now();
        let clock = monotonic_ns();
        let encoders = {
            let mut registered = ENCODERS.lock().unwrap_or_else(|e| e.into_inner());
            registered.retain(|e| e.strong_count() > 0);
            registered
                .iter()
                .filter_map(Weak::upgrade)
                .collect::<Vec<_>>()
        };
        let cpu = self.cpu(now);
        let EncoderSample {
            ready,
            cpu_ready,
            threatened,
            latency_ns,
            pending,
            active,
            recovery_ratio,
        } = self.sample_encoders(now, clock, &encoders, cpu);
        let thermal = autoreleasepool(|_| NSProcessInfo::processInfo().thermalState().0);
        let failures = FAILURES.load(Ordering::Relaxed);
        let failed = failures != self.failures;
        self.failures = failures;
        let sustained = if threatened {
            now.duration_since(*self.threatened_since.get_or_insert(now))
                >= Duration::from_millis(150)
        } else {
            self.threatened_since = None;
            false
        };
        let cause = if active && thermal >= 2 {
            Some((
                "thermal",
                "The Mac is hot; recording and streaming may lose frames",
            ))
        } else if active
            && cpu_ready
            && cpu.is_some_and(|c| c >= 90.0 && c > self.cpu_baseline + 15.0)
        {
            Some((
                "system_load",
                "The Mac is under heavy load; recording and streaming may lose frames",
            ))
        } else if active && (sustained || failed) {
            Some((
                "encoder_contention",
                "Video encoders slowed down; another app may be using them",
            ))
        } else {
            None
        };
        *HEADROOM.lock().unwrap_or_else(|e| e.into_inner()) = Some((
            now,
            isocast_engine::governor::Headroom {
                age_ms: 0.0,
                ready,
                // Allocation failures remain warnings. Thinning existing
                // files does not release an encoder session slot.
                encoder_threatened: sustained,
                pending_frames: pending,
                recovery_ratio,
                cpu_percent: cpu,
                thermal_state: thermal as u32,
                memory_pressure: memory_pressure(),
            },
        ));
        let mut warning = WARNING.lock().unwrap_or_else(|e| e.into_inner());
        let mut event = None;
        if let Some((cause, message)) = cause {
            self.quiet_since = now;
            if should_escalate(warning.as_ref().map(|w| w.cause.as_str()), cause) {
                let next = LoadWarning {
                    cause: cause.into(),
                    message: message.into(),
                    encode_latency_ms: latency_ns as f64 / 1e6,
                    pending_frames: pending,
                    system_cpu_percent: cpu,
                    thermal_state: thermal as u32,
                };
                *warning = Some(next.clone());
                // A five-second quiet gap ends the status episode, but must
                // not turn a flapping load into a stream of warning toasts.
                if self
                    .last_announced
                    .get(cause)
                    .is_none_or(|at| now.duration_since(*at) >= Duration::from_secs(180))
                {
                    self.last_announced.insert(cause, now);
                    event = Some(next);
                }
            }
        } else if !active || now.duration_since(self.quiet_since) >= Duration::from_secs(5) {
            *warning = None;
        }
        event
    }

    fn sample_encoders(
        &mut self,
        now: Instant,
        clock: u64,
        encoders: &[Arc<EncodeHealth>],
        cpu: Option<f64>,
    ) -> EncoderSample {
        let mut protected = Vec::with_capacity(encoders.len());
        for encoder in encoders {
            if encoder.protected.load(Ordering::Relaxed) {
                protected.push(encoder);
            } else {
                // Ignore unprotected monitor encoders so opening or closing a
                // monitor never resets protected settle windows or baselines;
                // clear peaks so stale monitor latency cannot leak on promotion.
                encoder.peak_ns.store(0, Ordering::Relaxed);
            }
        }
        let mut protected_changed = self.encoders.len() != protected.len();
        let mut next = Vec::with_capacity(protected.len());
        for &encoder in &protected {
            let started = encoder.began.load(Ordering::Relaxed) != 0;
            if let Some(existing) = self.encoders.iter().find(|b| {
                std::ptr::eq(b.encoder.as_ptr(), Arc::as_ptr(encoder)) && b.started == started
            }) {
                next.push(Baseline {
                    encoder: existing.encoder.clone(),
                    started,
                    changed: existing.changed,
                    latency_ns: existing.latency_ns,
                });
            } else {
                protected_changed = true;
                next.push(Baseline {
                    encoder: Arc::downgrade(encoder),
                    started,
                    changed: now,
                    latency_ns: encoder.frame_ns.saturating_mul(2),
                });
            }
        }
        self.encoders = next;
        if protected_changed {
            self.changed = now;
            self.cpu_baseline = 0.0;
        }
        let cpu_ready = now.saturating_duration_since(self.changed) >= SETTLE_WINDOW;
        if !cpu_ready && let Some(cpu) = cpu {
            self.cpu_baseline = self.cpu_baseline.max(cpu.min(MAX_CPU_BASELINE));
        }
        let mut all_ready = true;
        let mut threatened = false;
        let mut latency_ns = 0;
        let mut pending = 0;
        let mut active = false;
        let mut recovery_ratio = 0.0f64;
        for (baseline, encoder) in self.encoders.iter_mut().zip(&protected) {
            let peak = encoder.peak_ns.swap(0, Ordering::Relaxed);
            let queued = encoder.pending.load(Ordering::Acquire);
            let completed = encoder.completed.load(Ordering::Relaxed);
            // A parked stream has no pending picture and no recent callback.
            active |= queued > 0
                || (completed != 0
                    && clock.saturating_sub(completed)
                        < encoder.frame_ns.saturating_mul(3).max(500_000_000));
            let stalled = if queued > 0 {
                clock.saturating_sub(completed.max(encoder.began.load(Ordering::Relaxed)))
            } else {
                0
            };
            let latency = peak.max(stalled);
            let settled = now.saturating_duration_since(baseline.changed);
            let encoder_ready = settled >= SETTLE_WINDOW;
            all_ready &= encoder_ready;
            if !encoder_ready && settled >= BASELINE_WARMUP {
                let cap = encoder.frame_ns.saturating_mul(MAX_BASELINE_FRAMES);
                baseline.latency_ns = baseline.latency_ns.max(latency).min(cap);
            }
            // Both native encoders admit eight pictures. Normal ISO recovery
            // can fill that window even with unchanged work; a fast startup
            // baseline must not label this as another app's load (#90).
            let limit = (baseline.latency_ns.saturating_mul(3) / 2)
                .max(
                    baseline
                        .latency_ns
                        .saturating_add(encoder.frame_ns.saturating_mul(2)),
                )
                .max(encoder.frame_ns.saturating_mul(8));
            recovery_ratio = recovery_ratio.max(latency as f64 / limit.max(1) as f64);
            threatened |= encoder_ready && latency > limit;
            latency_ns = latency_ns.max(latency);
            pending = pending.max(queued);
        }
        let ready = if self.encoders.is_empty() {
            cpu_ready
        } else {
            all_ready
        };
        EncoderSample {
            ready,
            cpu_ready,
            threatened,
            latency_ns,
            pending,
            active,
            recovery_ratio,
        }
    }

    fn cpu(&mut self, now: Instant) -> Option<f64> {
        // Public Mach HOST_CPU_LOAD_INFO: user, system, idle, nice ticks.
        unsafe extern "C" {
            fn mach_host_self() -> u32;
            fn host_statistics(host: u32, flavor: i32, info: *mut i32, count: *mut u32) -> i32;
        }
        let mut ticks = [0u32; 4];
        let mut count = 4;
        // Keep one host-port send right for the process, not one per sample.
        static HOST: OnceLock<u32> = OnceLock::new();
        let host = *HOST.get_or_init(|| unsafe { mach_host_self() });
        if unsafe { host_statistics(host, 3, ticks.as_mut_ptr().cast(), &mut count) } != 0
            || count != 4
        {
            self.cpu_ticks = None;
            self.last_cpu = None;
            return None;
        }
        self.record_cpu_ticks(now, ticks)
    }

    fn record_cpu_ticks(&mut self, now: Instant, ticks: [u32; 4]) -> Option<f64> {
        let previous = self.cpu_ticks.replace(ticks)?;
        let delta: [u64; 4] =
            std::array::from_fn(|i| u64::from(ticks[i].wrapping_sub(previous[i])));
        let total = delta.iter().sum::<u64>();
        if total > 0 {
            let percent = 100.0 * (total - delta[2]) as f64 / total as f64;
            self.last_cpu = Some((now, percent));
            return Some(percent);
        }
        self.last_cpu
            .filter(|(at, _)| now.saturating_duration_since(*at) < CPU_HOLD)
            .map(|(_, percent)| percent)
    }
}

/// The kernel's VM pressure level, the state behind
/// DISPATCH_SOURCE_TYPE_MEMORYPRESSURE and `memory_pressure(1)`, not a
/// free-memory guess. A sysctl read (not a dispatch source) also reports the
/// level that was already current before we looked. Its values are the
/// DISPATCH_MEMORYPRESSURE_* bits; anything else, or a failed read, is
/// unknown. One syscall from the 100 ms sampler while outputs run.
fn memory_pressure() -> Option<isocast_engine::governor::MemoryPressure> {
    use isocast_engine::governor::MemoryPressure;
    // Resolve the name once, not on every sample.
    static MIB: OnceLock<Option<([libc::c_int; 4], usize)>> = OnceLock::new();
    let (mut mib, len) = (*MIB.get_or_init(|| {
        let mut mib = [0; 4];
        let mut len = mib.len();
        (unsafe {
            libc::sysctlnametomib(
                c"kern.memorystatus_vm_pressure_level".as_ptr(),
                mib.as_mut_ptr(),
                &mut len,
            )
        } == 0)
            .then_some((mib, len))
    }))?;
    let mut level: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            len as libc::c_uint,
            (&raw mut level).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || size != std::mem::size_of::<libc::c_int>()
    {
        return None;
    }
    match level {
        1 => Some(MemoryPressure::Normal),
        2 => Some(MemoryPressure::Warning),
        4 => Some(MemoryPressure::Critical),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_holds_last_reading_across_cached_ticks_under_two_seconds() {
        let mut monitor = LoadMonitor::default();
        let t0 = Instant::now();
        assert_eq!(monitor.record_cpu_ticks(t0, [100, 0, 100, 0]), None);
        assert_eq!(
            monitor.record_cpu_ticks(t0 + Duration::from_millis(100), [100, 0, 100, 0]),
            None
        );
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(monitor.record_cpu_ticks(t1, [170, 20, 110, 0]), Some(90.0));
        assert_eq!(
            monitor.record_cpu_ticks(t1 + Duration::from_millis(100), [170, 20, 110, 0]),
            Some(90.0)
        );
        assert_eq!(
            monitor.record_cpu_ticks(t1 + Duration::from_millis(1999), [170, 20, 110, 0]),
            Some(90.0)
        );
        assert_eq!(
            monitor.record_cpu_ticks(t1 + Duration::from_secs(2), [170, 20, 110, 0]),
            None
        );
        assert_eq!(
            monitor.record_cpu_ticks(t1 + Duration::from_millis(2100), [195, 20, 185, 0]),
            Some(25.0)
        );
    }

    #[test]
    fn cpu_baseline_cap_and_warning_escalation() {
        let mut baseline = 0.0_f64;
        for sample in [90.0_f64, 99.0] {
            baseline = baseline.max(sample.min(MAX_CPU_BASELINE));
        }
        assert_eq!(baseline, MAX_CPU_BASELINE);
        assert!(95.0 > baseline + 15.0);

        assert!(should_escalate(None, "encoder_contention"));
        assert!(should_escalate(Some("encoder_contention"), "system_load"));
        assert!(should_escalate(Some("encoder_contention"), "thermal"));
        assert!(should_escalate(Some("system_load"), "thermal"));
        assert!(!should_escalate(Some("thermal"), "thermal"));
        assert!(!should_escalate(Some("thermal"), "system_load"));
        assert!(!should_escalate(Some("thermal"), "encoder_contention"));
    }

    fn fake_health(fps: u32, protected: bool, started: bool) -> Arc<EncodeHealth> {
        Arc::new(EncodeHealth {
            protected: AtomicBool::new(protected),
            pending: AtomicU64::new(0),
            began: AtomicU64::new(u64::from(started)),
            completed: AtomicU64::new(if started { 1_000_000 } else { 0 }),
            peak_ns: AtomicU64::new(0),
            frame_ns: 1_000_000_000 / u64::from(fps.max(1)),
        })
    }

    #[test]
    fn settles_per_protected_encoder_and_ignores_monitors() {
        let mut monitor = LoadMonitor::default();
        let t0 = Instant::now();
        let clock = 2_000_000;
        let main = fake_health(50, true, true); // 20 ms frame_ns
        let preview = fake_health(50, false, true);

        let s0 = monitor.sample_encoders(t0, clock, std::slice::from_ref(&main), Some(30.0));
        assert!(!s0.ready);
        // Learn a 6-frame baseline during [1 s, 5 s).
        main.peak_ns.store(main.frame_ns * 6, Ordering::Relaxed);
        let s1 = monitor.sample_encoders(
            t0 + Duration::from_secs(2),
            clock,
            std::slice::from_ref(&main),
            Some(35.0),
        );
        assert!(!s1.ready);
        assert_eq!(monitor.encoders[0].latency_ns, main.frame_ns * 6);

        // Once settled, opening and removing an unprotected monitor keeps ready
        // and both CPU and latency baselines untouched.
        let t5 = t0 + Duration::from_secs(5);
        preview
            .peak_ns
            .store(preview.frame_ns * 100, Ordering::Relaxed);
        let s2 = monitor.sample_encoders(t5, clock, &[main.clone(), preview.clone()], Some(60.0));
        assert!(s2.ready && s2.cpu_ready && !s2.threatened);
        assert_eq!(monitor.cpu_baseline, 35.0);
        assert_eq!(monitor.encoders[0].latency_ns, main.frame_ns * 6);
        assert_eq!(preview.peak_ns.load(Ordering::Relaxed), 0);

        // Adding a second protected encoder keeps `main`'s baseline and
        // contention check active while `second` settles on its own.
        let second = fake_health(50, true, true);
        second
            .peak_ns
            .store(second.frame_ns * 50, Ordering::Relaxed);
        let s3 = monitor.sample_encoders(
            t5 + Duration::from_secs(1),
            clock,
            &[main.clone(), second.clone()],
            Some(40.0),
        );
        assert!(!s3.ready && !s3.threatened);
        assert_eq!(monitor.encoders[0].latency_ns, main.frame_ns * 6);

        main.peak_ns.store(main.frame_ns * 10, Ordering::Relaxed); // > 6 * 3/2 = 9
        let s4 = monitor.sample_encoders(
            t5 + Duration::from_secs(2),
            clock,
            &[main.clone(), second],
            Some(40.0),
        );
        assert!(s4.threatened);

        // Removing `second` leaves `main` immediately ready.
        let s5 = monitor.sample_encoders(
            t5 + Duration::from_secs(3),
            clock,
            std::slice::from_ref(&main),
            Some(30.0),
        );
        assert!(s5.ready);
    }

    #[test]
    fn baseline_latency_caps_at_eight_frames_and_new_prunes_dead_weaks() {
        let mut monitor = LoadMonitor::default();
        let t0 = Instant::now();
        let clock = 2_000_000;
        let enc = fake_health(50, true, true); // 20 ms frame_ns
        monitor.sample_encoders(t0, clock, std::slice::from_ref(&enc), None);
        enc.peak_ns.store(5_000_000_000, Ordering::Relaxed);
        monitor.sample_encoders(
            t0 + Duration::from_secs(2),
            clock,
            std::slice::from_ref(&enc),
            None,
        );
        assert_eq!(monitor.encoders[0].latency_ns, enc.frame_ns * 8);

        // Limit is 8 * 3 / 2 = 12 frames.
        enc.peak_ns.store(enc.frame_ns * 11, Ordering::Relaxed);
        assert!(
            !monitor
                .sample_encoders(
                    t0 + Duration::from_secs(5),
                    clock,
                    std::slice::from_ref(&enc),
                    None,
                )
                .threatened
        );
        enc.peak_ns.store(enc.frame_ns * 13, Ordering::Relaxed);
        assert!(
            monitor
                .sample_encoders(
                    t0 + Duration::from_secs(6),
                    clock,
                    std::slice::from_ref(&enc),
                    None,
                )
                .threatened
        );

        // Keep `dead_weak` alive so its allocation address cannot be reused by
        // concurrent tests while checking that `EncodeHealth::new` pruned it.
        let dead = EncodeHealth::new(30, false);
        let dead_weak = Arc::downgrade(&dead);
        drop(dead);
        let _live = EncodeHealth::new(30, false);
        let still_listed = ENCODERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|w| std::ptr::eq(w.as_ptr(), dead_weak.as_ptr()));
        assert!(!still_listed);
    }
}
