//! Keeps a capture's audio continuous on the engine's clock.
//!
//! An audio device counts its samples with its own crystal, a few to a few
//! hundred ppm off the host clock its timestamps are on. Left alone, the
//! difference grows until a track fills or trims it (`AUDIO_JITTER`): 2 ms
//! of silence about every minute at 30 ppm. Here a block is stretched or
//! squeezed by one sample when the difference shows, far below hearing.

use crate::{SAMPLE_RATE, Time};

/// A timestamp further than this (2 ms) from where the audio is, is a real
/// gap or overlap: passed on as it is.
const JUMP: i64 = SAMPLE_RATE as i64 / 500;
/// The smoothed difference that is corrected (0.25 ms).
const DRIFT: f64 = 12.0;
/// How much one timestamp moves the smoothed difference.
const SMOOTHING: f64 = 0.1;
/// Shorter blocks are never resized.
const MIN_FRAMES: usize = 64;

#[derive(Default)]
pub(crate) struct AudioClock {
    /// Start of the current continuous run and frames emitted since it, so
    /// `origin.add_ticks(emitted, SAMPLE_RATE)` never accumulates
    /// sub-nanosecond rounding across blocks (e.g. 64/128/256/512 frames).
    run: Option<(Time, u64)>,
    /// Smoothed frames the timestamps are ahead of the audio.
    ahead: f64,
}

impl AudioClock {
    /// Where the block captured at `at` goes, and its samples if it was
    /// resized to follow the clock.
    pub(crate) fn follow(
        &mut self,
        samples: &[f32],
        channels: usize,
        at: Time,
    ) -> (Time, Option<Vec<f32>>) {
        let channels = channels.max(1);
        let frames = samples.len() / channels;
        let Some((origin, emitted, expected, off)) = self.run.and_then(|(origin, emitted)| {
            let expected = origin.add_ticks(emitted, SAMPLE_RATE);
            let off = at.ticks_since(expected, SAMPLE_RATE);
            (off.saturating_abs() <= JUMP).then_some((origin, emitted, expected, off))
        }) else {
            self.ahead = 0.0;
            self.run = Some((at, frames as u64));
            return (at, None);
        };
        self.ahead += (off as f64 - self.ahead) * SMOOTHING;
        let resized = if self.ahead.abs() >= DRIFT && frames >= MIN_FRAMES {
            let step = if self.ahead > 0.0 { 1 } else { -1 };
            self.ahead -= f64::from(step);
            Some(resize(
                samples,
                channels,
                frames,
                frames.saturating_add_signed(step as isize),
            ))
        } else {
            None
        };
        let sent = resized.as_ref().map_or(frames, |s| s.len() / channels);
        self.run = Some((origin, emitted.saturating_add(sent as u64)));
        (expected, resized)
    }
}

/// `from` frames spread evenly over `to`, first and last kept.
fn resize(samples: &[f32], channels: usize, from: usize, to: usize) -> Vec<f32> {
    let step = (from - 1) as f64 / (to - 1) as f64;
    let mut out = Vec::with_capacity(to * channels);
    for frame in 0..to {
        let at = frame as f64 * step;
        let first = (at as usize).min(from - 1);
        let second = (first + 1).min(from - 1);
        let part = (at - first as f64) as f32;
        for channel in 0..channels {
            let (a, b) = (
                samples[first * channels + channel],
                samples[second * channels + channel],
            );
            out.push(a + (b - a) * part);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: usize = 512;

    /// `seconds` of a 440 Hz tone from a device `ppm` slower than the host
    /// clock; returns the blocks as passed on.
    fn run(ppm: f64, seconds: usize) -> Vec<(Time, Vec<f32>)> {
        let mut clock = AudioClock::default();
        let period = 1e9 / f64::from(SAMPLE_RATE) * (1.0 + ppm / 1e6);
        (0..seconds * SAMPLE_RATE as usize / BLOCK)
            .map(|block| {
                let samples: Vec<f32> = (block * BLOCK..(block + 1) * BLOCK)
                    .flat_map(|n| {
                        let phase = n as f64 * 440.0 / f64::from(SAMPLE_RATE);
                        [(phase * std::f64::consts::TAU).sin() as f32 * 0.5; 2]
                    })
                    .collect();
                let at = Time::from_nanos(((block * BLOCK) as f64 * period) as i64);
                let (placed, resized) = clock.follow(&samples, 2, at);
                assert!(
                    placed.ticks_since(at, SAMPLE_RATE).abs() <= 24,
                    "block {block} is {} samples from its time",
                    placed.ticks_since(at, SAMPLE_RATE)
                );
                (placed, resized.unwrap_or(samples))
            })
            .collect()
    }

    #[test]
    fn a_drifting_device_stays_on_time_without_gaps_or_clicks() {
        // 26 ppm is a measured USB microphone; 300 is a poor crystal.
        for ppm in [26.0, -26.0, 300.0, -300.0] {
            let blocks = run(ppm, 1800);
            for pair in blocks.windows(2) {
                let end = pair[0].0.add_ticks(pair[0].1.len() as u64 / 2, SAMPLE_RATE);
                assert!(pair[1].0.ticks_since(end, SAMPLE_RATE).abs() <= 1);
                // A 440 Hz tone at half scale moves at most 0.029 a sample.
                let step = pair[1].1[0] - pair[0].1[pair[0].1.len() - 2];
                assert!(step.abs() < 0.06, "a click of {step} at {ppm} ppm");
            }
            assert!(blocks.iter().any(|(_, s)| s.len() != BLOCK * 2));
        }
    }

    #[test]
    fn exact_and_jittery_timestamps_leave_the_samples_alone() {
        assert!(run(0.0, 60).iter().all(|(_, s)| s.len() == BLOCK * 2));
        let mut clock = AudioClock::default();
        let samples = vec![0.25; BLOCK * 2];
        for block in 0..5000u64 {
            // Half a millisecond early and late in turn.
            let jitter = if block % 2 == 0 { 500_000 } else { -500_000 };
            let at = Time::from_nanos(1_000_000_000).add_ticks(block * BLOCK as u64, SAMPLE_RATE);
            let at = Time::from_nanos(at.as_nanos() + jitter);
            let resized = clock.follow(&samples, 2, at).1;
            // The first stamp's own jitter is worked off, nothing more.
            assert!(block < 200 || resized.is_none(), "resized at {block}");
        }
    }

    #[test]
    fn a_real_gap_keeps_its_time() {
        let mut clock = AudioClock::default();
        let samples = vec![0.25; BLOCK * 2];
        let start = Time::from_nanos(0);
        clock.follow(&samples, 2, start);
        let after = start.add_ticks(BLOCK as u64 + 480, SAMPLE_RATE);
        assert_eq!(clock.follow(&samples, 2, after), (after, None));
        let next = after.add_ticks(BLOCK as u64, SAMPLE_RATE);
        assert_eq!(clock.follow(&samples, 2, next).0, next);
    }

    #[test]
    fn non_divisible_block_sizes_do_not_drift_from_rounding() {
        // Past the ~1042 s (64/128) and ~4167 s (256/512) thresholds where
        // chaining `add_ticks` per block used to trigger a spurious resize.
        let origin = Time::from_nanos(1_000_000_000);
        for block in [64usize, 128, 256, 512] {
            let mut clock = AudioClock::default();
            let samples = vec![0.25; block * 2];
            let blocks = 5_000 * u64::from(SAMPLE_RATE) / block as u64;
            for i in 0..blocks {
                let at = origin.add_ticks(i * block as u64, SAMPLE_RATE);
                let (placed, resized) = clock.follow(&samples, 2, at);
                assert_eq!(placed, at, "block size {block}, index {i}");
                assert!(resized.is_none(), "block size {block}, index {i}");
            }
            // A jump resets the origin and stays exact afterwards.
            let jumped = origin.add_ticks(blocks * block as u64 + 480, SAMPLE_RATE);
            assert_eq!(clock.follow(&samples, 2, jumped), (jumped, None));
            let next = jumped.add_ticks(block as u64, SAMPLE_RATE);
            assert_eq!(clock.follow(&samples, 2, next), (next, None));
        }
    }
}
