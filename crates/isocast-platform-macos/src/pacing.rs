//! Host-clock media deadlines, independent of launchd's timer slack.
//!
//! QoS alone does not override a daemon/background task's coalescing (a
//! 10 ms nanosleep can take 80/200 ms). A critical, absolute kqueue timer
//! with zero leeway avoids coalescing without spinning or raising thread
//! priority.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

use isocast_engine::Time;
use objc2_core_media::{CMClock, CMTime};

thread_local! {
    // A queue per pacing thread, reused each tick and closed on thread exit.
    static TIMER: Option<OwnedFd> = {
        // SAFETY: creates a new descriptor owned only by this thread.
        let fd = unsafe { libc::kqueue() };
        (fd >= 0).then(|| {
            // SAFETY: `fd` is a valid, newly created descriptor owned only by
            // this thread; close-on-exec keeps it out of spawned children.
            unsafe {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                OwnedFd::from_raw_fd(fd)
            }
        })
    };
}

pub(super) fn sleep_until(at: Time) {
    let now = super::host_time();
    if at <= now {
        return;
    }
    // SAFETY: a finite nonnegative host-clock time. CoreMedia converts back
    // to the same Mach absolute epoch used by NOTE_MACHTIME, including its
    // platform-specific timebase (not wall or continuous time). Round up by
    // one Mach tick (~41.7 ns at 24 MHz) so truncation never wakes early.
    let deadline = unsafe {
        CMClock::convert_host_time_to_system_units(CMTime::new(at.as_nanos().max(0), 1_000_000_000))
    }
    .saturating_add(1)
    .min(i64::MAX as u64) as i64;
    let ok = TIMER
        .try_with(|timer| {
            let Some(timer) = timer else { return false };
            // Omit NOTE_LEEWAY (ext[1] = 0): passing explicit dt/4 leeway lets
            // XNU delay a NOTE_CRITICAL 60 Hz wake by several milliseconds.
            let mut change = libc::kevent64_s {
                ident: 1,
                filter: libc::EVFILT_TIMER,
                flags: libc::EV_ADD | libc::EV_ONESHOT,
                fflags: libc::NOTE_ABSOLUTE | libc::NOTE_MACHTIME | libc::NOTE_CRITICAL,
                data: deadline,
                udata: 0,
                ext: [0, 0],
            };
            let mut early_retries = 0u8;
            loop {
                let mut event = change;
                // SAFETY: valid one-element input/output arrays, a thread-local
                // descriptor and no timeout. EV_ONESHOT removes the fired timer.
                let count = unsafe {
                    libc::kevent64(
                        timer.as_raw_fd(),
                        &change,
                        1,
                        &mut event,
                        1,
                        0,
                        std::ptr::null(),
                    )
                };
                if count == 1 {
                    if event.flags & libc::EV_ERROR != 0 {
                        return false;
                    }
                    if super::host_time() >= at {
                        return true;
                    }
                    // Step forward one tick on a sub-tick rounding edge, with
                    // a hard cap so we can never spin.
                    if early_retries >= 4 || change.data == i64::MAX {
                        return false;
                    }
                    early_retries += 1;
                    change.data = change.data.saturating_add(1);
                    continue;
                }
                if count >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                {
                    return false;
                }
                // A signal must not restart a relative sleep and move the frame
                // deadline; re-arm the same absolute deadline instead.
            }
        })
        .unwrap_or(false);
    if !ok {
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::Relaxed) {
            isocast_diagnostics::diagnostic!(
                "warn";
                "media deadline timer unavailable; falling back to coalescible sleeps"
            );
        }
        let remaining = at.saturating_since(super::host_time());
        if !remaining.is_zero() {
            std::thread::sleep(remaining);
        }
    }
}
