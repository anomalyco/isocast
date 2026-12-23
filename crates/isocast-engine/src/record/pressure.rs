//! Admission across the outputs sharing a process's hardware video
//! encoders: protected outputs (main program/stream, then vertical) publish
//! when they stall, and ISO files yield first. The protected side lives in
//! the platform's writers and stream encoder ([`EncoderPressure`]); ISO
//! admission happens here in the engine, before an ISO frame is drawn for
//! its file ([`IsoCredit`]), so a refused tick costs no GPU work (#29).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use isocast_protocol::CanvasId;

/// Protected outputs (each holds an [`EncoderPressure`]).
pub static PRIORITY_OUTPUTS: AtomicUsize = AtomicUsize::new(0);
/// Protected outputs that are stalled right now.
pub static PRIORITY_PRESSURE: AtomicUsize = AtomicUsize::new(0);
/// Fraction of ISO pictures admitted, in thousandths. Reduce promptly under
/// pressure, then probe for spare capacity slowly instead of sending bursts.
static ISO_SHARE: AtomicU32 = AtomicU32::new(1000);
static MAIN_OUTPUTS: AtomicUsize = AtomicUsize::new(0);
static MAIN_PRESSURE: AtomicUsize = AtomicUsize::new(0);
static VERTICAL_SHARE: AtomicU32 = AtomicU32::new(1000);
static STALL_EVENTS: AtomicU64 = AtomicU64::new(0);

pub fn snapshot() -> (usize, u32, u64) {
    (
        PRIORITY_PRESSURE.load(Ordering::Relaxed),
        if PRIORITY_OUTPUTS.load(Ordering::Relaxed) == 0 {
            100
        } else {
            ISO_SHARE.load(Ordering::Relaxed) / 10
        },
        STALL_EVENTS.load(Ordering::Relaxed),
    )
}

/// ISOs yield first. Only sustained main pressure, after the ISO share has
/// fallen to a tenth, may also hold vertical work. Main-only admission is unchanged.
pub fn vertical_held() -> bool {
    MAIN_PRESSURE.load(Ordering::Relaxed) > 0 && ISO_SHARE.load(Ordering::Relaxed) <= 100
}

/// One ISO file's share of the encoders. Ask before drawing a frame for it:
/// while a protected output is stalled nothing is admitted, otherwise the
/// current ISO share of the ticks. With no protected output, everything.
#[derive(Default)]
pub struct IsoCredit(u32);

impl IsoCredit {
    /// Whether the file may take this tick's frame.
    pub fn admit(&mut self, ceiling: u32) -> bool {
        // Stop adding low-priority work immediately while a protected
        // queue catches up. The reduced steady share avoids repeatedly
        // refilling every encoder at full rate when that pause ends.
        let protected = PRIORITY_OUTPUTS.load(Ordering::Relaxed) > 0;
        if protected && PRIORITY_PRESSURE.load(Ordering::Relaxed) > 0 {
            return false;
        }
        let native = if protected {
            ISO_SHARE.load(Ordering::Relaxed)
        } else {
            1000
        };
        self.0 += native.min(ceiling);
        if self.0 < 1000 {
            return false;
        }
        self.0 -= 1000;
        true
    }
}

/// Frame periods without a new submission before a drained protected output
/// clears stale pressure and advances idle share recovery.
pub const STALE_FRAMES: u32 = 3;

/// Admission feedback across the native sessions sharing this process's
/// hardware encoders. Only an output's worker mutates its guard. Capture and
/// the compositor never wait; low-priority writers return a counted refusal.
pub struct EncoderPressure {
    pub canvas: CanvasId,
    stalled: bool,
    adjusted: Instant,
    last_feed: Option<Instant>,
    credit: u32,
    refused: u64,
    governor_pin: Arc<AtomicBool>,
}

impl EncoderPressure {
    pub fn new(canvas: CanvasId) -> Self {
        if PRIORITY_OUTPUTS.fetch_add(1, Ordering::Relaxed) == 0 {
            ISO_SHARE.store(1000, Ordering::Relaxed);
        }
        if canvas.is_main() && MAIN_OUTPUTS.fetch_add(1, Ordering::Relaxed) == 0 {
            VERTICAL_SHARE.store(1000, Ordering::Relaxed);
        }
        Self {
            canvas,
            stalled: false,
            adjusted: Instant::now(),
            last_feed: None,
            credit: 0,
            refused: 0,
            governor_pin: crate::governor::secondary_pin(canvas),
        }
    }

    pub fn is_stalled(&self) -> bool {
        self.stalled
    }

    pub fn held(&self) -> bool {
        !self.canvas.is_main() && vertical_held()
    }

    /// Cumulative intentional refusals owned by this encoder. Attribute
    /// these at admission, not by reading a possibly restored ceiling later.
    pub fn refused(&self) -> u64 {
        self.refused
    }

    pub fn admit(&mut self) -> bool {
        self.admit_with_native(true)
    }

    /// ProRes has its own encoder resource: apply only the explicit governor
    /// ceiling, not the H.26x native secondary share. Main remains protected.
    pub fn admit_governor(&mut self) -> bool {
        self.admit_with_native(false)
    }

    fn admit_with_native(&mut self, shared_native: bool) -> bool {
        if self.canvas.is_main() {
            return true;
        }
        if shared_native && self.held() {
            self.refused += 1;
            return false;
        }
        let native = if !shared_native || MAIN_OUTPUTS.load(Ordering::Relaxed) == 0 {
            1000
        } else {
            VERTICAL_SHARE.load(Ordering::Relaxed)
        };
        self.credit += native.min(crate::governor::secondary_ceiling(&self.governor_pin));
        if self.credit < 1000 {
            self.refused += 1;
            return false;
        }
        self.credit -= 1000;
        true
    }

    pub fn set(&mut self, stalled: bool) {
        self.set_at(stalled, Instant::now());
    }

    pub fn set_at(&mut self, stalled: bool, now: Instant) {
        self.update(stalled, now);
        self.last_feed = Some(now);
    }

    /// Clear pressure without claiming a fresh feed, so an idle output remains
    /// eligible to advance share recovery in [`Self::release_if_stale`].
    pub fn clear(&mut self) {
        self.update(false, Instant::now());
    }

    pub fn stale(&self, fps: u32) -> bool {
        self.stale_at(Instant::now(), fps)
    }

    pub fn stale_at(&self, now: Instant, fps: u32) -> bool {
        let window = (Duration::from_secs(1) / fps.max(1)).saturating_mul(STALE_FRAMES);
        self.last_feed
            .is_some_and(|at| now.saturating_duration_since(at) >= window)
    }

    /// Clear stale pressure once an output has gone [`STALE_FRAMES`] without a
    /// submission and its encoder queue is drained, and keep probing share
    /// recovery while it remains idle. Returns true when leaving stalled state.
    pub fn release_if_stale(&mut self, fps: u32, drained: bool) -> bool {
        self.release_if_stale_at(Instant::now(), fps, drained)
    }

    pub fn release_if_stale_at(&mut self, now: Instant, fps: u32, drained: bool) -> bool {
        if !drained || !self.stale_at(now, fps) {
            return false;
        }
        if self.stalled {
            self.update(false, now);
            return true;
        }
        let recover_iso = PRIORITY_PRESSURE.load(Ordering::Relaxed) == 0
            && ISO_SHARE.load(Ordering::Relaxed) < 1000;
        let recover_vertical = self.canvas.is_main()
            && MAIN_PRESSURE.load(Ordering::Relaxed) == 0
            && VERTICAL_SHARE.load(Ordering::Relaxed) < 1000;
        if recover_iso || recover_vertical {
            self.update(false, now);
        }
        false
    }

    fn update(&mut self, stalled: bool, now: Instant) {
        if stalled
            && (!self.stalled
                || now.saturating_duration_since(self.adjusted) >= Duration::from_millis(100))
        {
            STALL_EVENTS.fetch_add(1, Ordering::Relaxed);
            if self.canvas.is_main() && ISO_SHARE.load(Ordering::Relaxed) <= 100 {
                let _ = VERTICAL_SHARE.try_update(Ordering::Relaxed, Ordering::Relaxed, |share| {
                    Some(share * 3 / 4)
                });
            }
            let _ = ISO_SHARE.try_update(Ordering::Relaxed, Ordering::Relaxed, |share| {
                Some(share * 3 / 4)
            });
            self.adjusted = now;
        } else if !stalled
            && PRIORITY_PRESSURE.load(Ordering::Relaxed) == 0
            && now.saturating_duration_since(self.adjusted) >= Duration::from_millis(500)
        {
            let _ = ISO_SHARE.try_update(Ordering::Relaxed, Ordering::Relaxed, |share| {
                Some((share + 10).min(1000))
            });
            if self.canvas.is_main() {
                let _ = VERTICAL_SHARE.try_update(Ordering::Relaxed, Ordering::Relaxed, |share| {
                    Some((share + 10).min(1000))
                });
            }
            self.adjusted = now;
        }
        if self.canvas.is_main()
            && !stalled
            && MAIN_PRESSURE.load(Ordering::Relaxed) == 0
            && now.saturating_duration_since(self.adjusted) >= Duration::from_millis(500)
        {
            let _ = VERTICAL_SHARE.try_update(Ordering::Relaxed, Ordering::Relaxed, |share| {
                Some((share + 10).min(1000))
            });
            self.adjusted = now;
        }
        if stalled != self.stalled {
            if stalled {
                PRIORITY_PRESSURE.fetch_add(1, Ordering::Relaxed);
                if self.canvas.is_main() {
                    MAIN_PRESSURE.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                PRIORITY_PRESSURE.fetch_sub(1, Ordering::Relaxed);
                if self.canvas.is_main() {
                    MAIN_PRESSURE.fetch_sub(1, Ordering::Relaxed);
                }
            }
            self.stalled = stalled;
        }
    }
}

impl Drop for EncoderPressure {
    fn drop(&mut self) {
        self.clear();
        PRIORITY_OUTPUTS.fetch_sub(1, Ordering::Relaxed);
        if self.canvas.is_main() {
            MAIN_OUTPUTS.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    static LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn stale_pressure_clears_after_idle_window_and_recovers_iso_and_vertical() {
        let _guard = LOCK.lock();
        let mut main = EncoderPressure::new(CanvasId::Main);
        let t0 = Instant::now();
        // Drive ISO share down to <= 100 and drop vertical share too.
        let mut t = t0;
        for _ in 0..12 {
            main.set_at(true, t);
            t += Duration::from_millis(100);
        }
        assert!(vertical_held());
        let last = t - Duration::from_millis(100);
        let iso_before = ISO_SHARE.load(Ordering::Relaxed);
        let vert_before = VERTICAL_SHARE.load(Ordering::Relaxed);
        assert!(iso_before <= 100 && vert_before < 1000);

        let window = (Duration::from_secs(1) / 60).saturating_mul(STALE_FRAMES);
        assert!(!main.release_if_stale_at(last + Duration::from_millis(16), 60, true));
        assert!(!main.release_if_stale_at(last + window, 60, false));
        assert_eq!(PRIORITY_PRESSURE.load(Ordering::Relaxed), 1);

        assert!(main.release_if_stale_at(last + window, 60, true));
        assert_eq!(PRIORITY_PRESSURE.load(Ordering::Relaxed), 0);
        assert!(!main.is_stalled());
        assert!(!vertical_held());

        // Subsequent idle polls advance both ISO and vertical share without a new feed.
        assert!(!main.release_if_stale_at(last + Duration::from_millis(600), 60, true));
        assert!(ISO_SHARE.load(Ordering::Relaxed) > iso_before);
        assert!(VERTICAL_SHARE.load(Ordering::Relaxed) > vert_before);

        // Even once ISO share is 1000, main idle polling keeps recovering vertical share.
        ISO_SHARE.store(1000, Ordering::Relaxed);
        let vert_mid = VERTICAL_SHARE.load(Ordering::Relaxed);
        assert!(!main.release_if_stale_at(last + Duration::from_millis(1200), 60, true));
        assert!(VERTICAL_SHARE.load(Ordering::Relaxed) > vert_mid);
    }
}
