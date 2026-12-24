//! An output's raw packets in delivery order. Pictures and sound have
//! independent budgets: a stalled video encoder must leave room for audio.
//! Live taps evict old pictures, files keep the ones already accepted.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use super::Packet;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Raw pictures retained by a live tap, independent of its audio capacity.
/// The platform's auxiliary reserve also covers the dequeued picture and
/// native submissions, shared with every other auxiliary consumer.
pub(crate) const VIDEO_DEPTH: usize = 8;

pub(super) enum Output<F> {
    Direct(SyncSender<Packet<F>>),
    Queued(Sender<F>),
}

impl<F> From<SyncSender<Packet<F>>> for Output<F> {
    fn from(tx: SyncSender<Packet<F>>) -> Self {
        Self::Direct(tx)
    }
}

impl<F> From<Sender<F>> for Output<F> {
    fn from(tx: Sender<F>) -> Self {
        Self::Queued(tx)
    }
}

impl<F> Output<F> {
    pub(super) fn is_recording(&self) -> bool {
        !matches!(self, Self::Queued(tx) if tx.0.live_misses.is_some())
    }

    pub(super) fn video(
        &self,
        frame: &F,
        pts: crate::Time,
        cover: u64,
        retain: fn(&F, crate::FrameUse) -> Option<F>,
    ) -> Result<(), TrySendError<Packet<F>>> {
        if let Self::Queued(tx) = self {
            let state = lock(&tx.0.state);
            if !state.receiving {
                return Err(TrySendError::Disconnected(Packet::Skipped { pts }));
            }
            if state.video == tx.0.video_depth && tx.0.live_misses.is_none() {
                return Err(TrySendError::Full(Packet::Skipped { pts }));
            }
        }
        let usage = if self.is_recording() {
            crate::FrameUse::Recording
        } else {
            crate::FrameUse::Auxiliary
        };
        let mut kept = retain(frame, usage);
        if kept.is_none()
            && let Self::Queued(tx) = self
            && let Some(missed) = &tx.0.live_misses
        {
            tx.evict_video(missed);
            kept = retain(frame, usage);
        }
        match kept {
            Some(frame) => self.try_send(Packet::Video { frame, pts, cover }),
            None => Err(TrySendError::Full(Packet::Skipped { pts })),
        }
    }

    pub(super) fn try_send(&self, packet: Packet<F>) -> Result<(), TrySendError<Packet<F>>> {
        match self {
            Self::Direct(tx) => tx.try_send(packet),
            Self::Queued(tx) => tx.try_send(packet),
        }
    }
}

struct State<F> {
    packets: VecDeque<Packet<F>>,
    video: usize,
    audio: usize,
    waiters: usize,
    receiving: bool,
}

struct Queue<F> {
    state: Mutex<State<F>>,
    ready: Condvar,
    senders: AtomicUsize,
    video_depth: usize,
    audio_depth: usize,
    // Only live taps can replace an older picture with a newer one.
    live_misses: Option<Arc<AtomicU64>>,
}

/// The bounded packets of an output, oldest first.
pub struct Packets<F>(Arc<Queue<F>>);

pub(super) struct Sender<F>(Arc<Queue<F>>);

pub(super) fn channel<F>(
    audio_depth: usize,
    missed_video: Arc<AtomicU64>,
) -> (Sender<F>, Packets<F>) {
    queue(audio_depth, Some(missed_video))
}

pub(super) fn recording<F>(tracks: usize) -> (Sender<F>, Packets<F>) {
    // At 30 fps, 64 shared slots used to run out after 490 ms with
    // one 10 ms mix track. Reserve one second of those blocks per track.
    let blocks = super::SAMPLE_RATE as usize / super::AUDIO_CHUNK as usize;
    queue(blocks * tracks, None)
}

fn queue<F>(audio_depth: usize, live_misses: Option<Arc<AtomicU64>>) -> (Sender<F>, Packets<F>) {
    let video_depth = if live_misses.is_some() {
        VIDEO_DEPTH
    } else {
        super::QUEUE_DEPTH
    };
    let queue = Arc::new(Queue {
        state: Mutex::new(State {
            packets: VecDeque::with_capacity(audio_depth.saturating_add(video_depth)),
            video: 0,
            audio: 0,
            waiters: 0,
            receiving: true,
        }),
        ready: Condvar::new(),
        senders: AtomicUsize::new(1),
        video_depth,
        audio_depth,
        live_misses,
    });
    (Sender(queue.clone()), Packets(queue))
}

impl<F> Clone for Sender<F> {
    fn clone(&self) -> Self {
        self.0.senders.fetch_add(1, Ordering::Relaxed);
        Self(self.0.clone())
    }
}

impl<F> Sender<F> {
    fn evict_video(&self, missed: &AtomicU64) {
        let mut state = lock(&self.0.state);
        let evicted = state
            .packets
            .iter()
            .position(|p| matches!(p, Packet::Video { .. }))
            .and_then(|index| state.packets.remove(index));
        if evicted.is_some() {
            state.video -= 1;
            missed.fetch_add(1, Ordering::Relaxed);
        }
        drop(state);
        drop(evicted);
    }

    pub(super) fn try_send(&self, packet: Packet<F>) -> Result<(), TrySendError<Packet<F>>> {
        let mut state = lock(&self.0.state);
        if !state.receiving {
            return Err(TrySendError::Disconnected(packet));
        }
        let mut evicted = None;
        match &packet {
            Packet::Skipped { .. } | Packet::AudioGap { .. } if self.0.live_misses.is_some() => {
                return Ok(());
            }
            Packet::Video { .. } | Packet::Skipped { .. } => {
                if state.video == self.0.video_depth {
                    let Some(missed) = &self.0.live_misses else {
                        return Err(TrySendError::Full(packet));
                    };
                    let index = state
                        .packets
                        .iter()
                        .position(|p| matches!(p, Packet::Video { .. }))
                        .expect("the counted video packet is queued");
                    evicted = state.packets.remove(index);
                    state.video -= 1;
                    missed.fetch_add(1, Ordering::Relaxed);
                }
                state.video += 1;
            }
            Packet::Audio { .. } | Packet::AudioGap { .. } => {
                if state.audio == self.0.audio_depth {
                    return Err(TrySendError::Full(packet));
                }
                state.audio += 1;
            }
        }
        state.packets.push_back(packet);
        let wake = state.waiters > 0;
        drop(state);
        if wake {
            self.0.ready.notify_one();
        }
        // CoreVideo releases can enter the kernel; never keep the queue
        // locked while releasing the evicted picture.
        drop(evicted);
        Ok(())
    }
}

impl<F> Drop for Sender<F> {
    fn drop(&mut self) {
        if self.0.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            // Synchronize with `recv_timeout` entering `wait_timeout_while`.
            let wake = lock(&self.0.state).waiters > 0;
            if wake {
                self.0.ready.notify_all();
            }
        }
    }
}

impl<F> Packets<F> {
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Packet<F>, RecvTimeoutError> {
        let mut state = lock(&self.0.state);
        if state.packets.is_empty() && self.0.senders.load(Ordering::Acquire) != 0 {
            state.waiters += 1;
            let (guard, _) = self
                .0
                .ready
                .wait_timeout_while(state, timeout, |s| {
                    s.packets.is_empty() && self.0.senders.load(Ordering::Acquire) != 0
                })
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            state.waiters -= 1;
        }
        if let Some(packet) = state.packets.pop_front() {
            match &packet {
                Packet::Video { .. } | Packet::Skipped { .. } => state.video -= 1,
                Packet::Audio { .. } | Packet::AudioGap { .. } => state.audio -= 1,
            }
            Ok(packet)
        } else if self.0.senders.load(Ordering::Acquire) == 0 {
            Err(RecvTimeoutError::Disconnected)
        } else {
            Err(RecvTimeoutError::Timeout)
        }
    }
}

impl<F> Drop for Packets<F> {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.receiving = false;
        state.video = 0;
        state.audio = 0;
        let packets = std::mem::take(&mut state.packets);
        drop(state);
        drop(packets);
    }
}
