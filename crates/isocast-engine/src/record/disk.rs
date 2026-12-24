//! How the disk holding a recording keeps up: the rate its files reach it,
//! and how long a small test write takes there now compared with when the
//! take started. Drop warnings use it to say when the disk is the cause.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use isocast_protocol::api::LiveDisk;

use super::FilePlan;
use crate::{Platform, Time};

/// Prefix for the unique scratch file test writes go to, in the recording's folder.
#[cfg(target_os = "macos")]
const PROBE_PREFIX: &str = ".isocast-disk-probe";
/// Test writes per measurement; the median counts, as single writes vary.
#[cfg(target_os = "macos")]
const PROBES: usize = 3;
/// The least time between measurements while frames are being dropped.
#[cfg(target_os = "macos")]
const PROBE_INTERVAL: Duration = Duration::from_secs(2);
/// How far back the files' write rate is measured.
const RATE_WINDOW: Duration = Duration::from_secs(5);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Test writes in the recording's folder, on a thread of their own (a slow
/// disk may take seconds to answer): one when the take starts, then more
/// only when asked, while frames are being dropped.
pub(super) struct DiskProbe {
    state: Arc<(Mutex<ProbeState>, Condvar)>,
}

#[derive(Default)]
struct ProbeState {
    at_start: Option<Duration>,
    latest: Option<Duration>,
    latest_at: Option<u64>,
    wanted: bool,
    done: bool,
}

impl DiskProbe {
    pub(super) fn start<P: Platform>(platform: &P, folder: &Path) -> Self {
        let state = Arc::new((Mutex::new(ProbeState::default()), Condvar::new()));
        #[cfg(target_os = "macos")]
        {
            let platform = platform.clone();
            let folder = folder.to_path_buf();
            let shared = state.clone();
            // Detached, so a write that never returns (a network share gone
            // away) can't hold up the end of the recording.
            let failed = state.clone();
            let _ = isocast_diagnostics::spawn(
                "disk probe",
                move || probe(&platform, &folder, &shared),
                move |_| {
                    *lock(&failed.0) = ProbeState {
                        done: true,
                        ..Default::default()
                    };
                    failed.1.notify_all();
                },
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            // Only macOS implements `Platform::write_latency`; skip spawning a
            // thread or touching a probe file where it is a no-op.
            let _ = (platform, folder);
            lock(&state.0).done = true;
        }
        Self { state }
    }

    /// Measure again (at most every two seconds).
    pub(super) fn want(&self) {
        let (state, wake) = &*self.state;
        let mut guard = lock(state);
        if !guard.done && !guard.wanted {
            guard.wanted = true;
            drop(guard);
            wake.notify_one();
        }
    }

    /// The test write times at the start and lately, in ms.
    fn latencies(&self) -> (Option<f64>, Option<f64>, Option<u64>) {
        let state = lock(&self.state.0);
        let ms = |d: Option<Duration>| d.map(|d| d.as_secs_f64() * 1000.0);
        (ms(state.at_start), ms(state.latest), state.latest_at)
    }
}

impl Drop for DiskProbe {
    fn drop(&mut self) {
        let (state, wake) = &*self.state;
        lock(state).done = true;
        wake.notify_one();
    }
}

#[cfg(target_os = "macos")]
struct OwnedProbe {
    path: std::path::PathBuf,
    _file: std::fs::File,
}

#[cfg(target_os = "macos")]
impl OwnedProbe {
    fn create(folder: &Path) -> Option<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        for _ in 0..8 {
            let path = crate::space::owned_temp_name(folder, PROBE_PREFIX);
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)
            {
                Ok(file) => return Some(Self { path, _file: file }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        None
    }
}

#[cfg(target_os = "macos")]
impl Drop for OwnedProbe {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(target_os = "macos")]
fn probe<P: Platform>(platform: &P, folder: &Path, shared: &(Mutex<ProbeState>, Condvar)) {
    let (state, wake) = shared;
    if lock(state).done {
        return;
    }
    let Some(owned) = OwnedProbe::create(folder) else {
        lock(state).done = true;
        return;
    };
    let measure = || {
        let mut times: Vec<Duration> = (0..PROBES)
            .filter_map(|_| platform.write_latency(&owned.path))
            .collect();
        times.sort();
        times.get(times.len() / 2).copied()
    };
    let initial = measure();
    lock(state).at_start = initial;
    loop {
        {
            let guard = lock(state);
            let mut guard = wake
                .wait_while(guard, |s| !s.wanted && !s.done)
                .unwrap_or_else(|e| e.into_inner());
            if guard.done {
                break;
            }
            guard.wanted = false;
        }
        let latest = measure();
        let mut guard = lock(state);
        guard.latest = latest;
        guard.latest_at = latest.map(|_| crate::governor::clock_ms());
        let (guard, _) = wake
            .wait_timeout_while(guard, PROBE_INTERVAL, |s| !s.done)
            .unwrap_or_else(|e| e.into_inner());
        if guard.done {
            break;
        }
    }
}

/// The take's files' sizes over the last [`RATE_WINDOW`].
#[derive(Default)]
pub(super) struct DiskMeter {
    samples: VecDeque<(Time, u64)>,
}

impl DiskMeter {
    /// How the disk is keeping up with `plans` at `now`.
    pub(super) fn sample(
        &mut self,
        plans: &[Arc<FilePlan>],
        probe: &DiskProbe,
        now: Time,
    ) -> LiveDisk {
        let bytes: u64 = plans
            .iter()
            .filter(|plan| plan.start.load(Ordering::Relaxed) != i64::MIN)
            .filter_map(|plan| std::fs::metadata(plan.path()).ok())
            .map(|meta| meta.len())
            .sum();
        // A new take's files start small: start over.
        if self.samples.back().is_some_and(|&(_, last)| bytes < last) {
            self.samples.clear();
        }
        self.samples.push_back((now, bytes));
        while self.samples.len() > 2 && now.saturating_since(self.samples[1].0) >= RATE_WINDOW {
            self.samples.pop_front();
        }
        let (then, before) = self.samples[0];
        let seconds = now.saturating_since(then).as_secs_f64();
        let (latency_at_start_ms, latency_ms, measured_at_ms) = probe.latencies();
        LiveDisk {
            write_bytes_per_second: if seconds > 0.0 {
                (bytes - before) as f64 / seconds
            } else {
                0.0
            },
            latency_at_start_ms,
            latency_ms,
            measured_at_ms,
        }
    }
}
