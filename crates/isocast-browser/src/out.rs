//! Non-blocking, prioritized record writer shared by the Linux and Windows
//! browser helpers.
//!
//! Video, audio, page messages, beats and `FAIL` stay in separate slots so
//! small control/audio records are never blocked behind queued multi-megabyte
//! pictures and never cause a picture to be dropped. Video is a single
//! drop-oldest slot: the newest picture (such as a deleted chat message or an
//! `unload` blank frame) always replaces an older unsent one instead of being
//! lost, and `FRMT`'s `age_us` is patched immediately before writing so queue
//! wait is included.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MAX_AUDIO_RECORDS: usize = 128;
const MAX_AUDIO_BYTES: usize = 4 << 20;
const MAX_PAGE_RECORDS: usize = 64;
const MAX_SPARE: usize = 2;
const FAIL_ACK_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_FRAME_AGE_US: u64 = 500_000;
const READY_RECORD: [u8; 8] = *b"REDY\0\0\0\0";

/// When a `FRMT` picture was captured, for patching `age_us` right before
/// writing it to the pipe.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameTiming {
    pub(crate) captured: Instant,
    pub(crate) base_age_us: u64,
}

/// Outcome of placing a picture into the 1-slot latest-frame queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameOutcome {
    /// Placed into an empty slot.
    Queued,
    /// Replaced an older unsent picture (whose buffer was recycled).
    Replaced,
    /// The writer is failing or closed (the buffer was recycled).
    Closed,
}

struct QueuedFrame {
    record: Vec<u8>,
    timing: Option<FrameTiming>,
}

#[derive(Default)]
struct Queue {
    fail: Option<Vec<u8>>,
    failing: bool,
    fail_written: bool,
    beat_pending: bool,
    audio: VecDeque<Vec<u8>>,
    audio_bytes: usize,
    page: VecDeque<Vec<u8>>,
    frame: Option<QueuedFrame>,
    spare: Vec<Vec<u8>>,
    closed: bool,
    shutdown: bool,
}

impl Queue {
    fn recycle(&mut self, buf: Vec<u8>) {
        if self.spare.len() < MAX_SPARE {
            self.spare.push(buf);
        }
    }
}

struct Inner {
    state: Mutex<Queue>,
    ready: Condvar,
    ack: Condvar,
    closed: AtomicBool,
}

struct Handle {
    inner: Arc<Inner>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        self.inner.ready.notify_all();
    }
}

enum Item {
    Fail(Vec<u8>),
    Beat,
    Control(Vec<u8>),
    Frame(QueuedFrame),
}

/// Empty `AUDI` record (`AUDI` + len 4 + u32 rate) marking a new document's
/// audio timeline (`48000:`).
fn is_audio_reset(record: &[u8]) -> bool {
    record.len() == 12 && record.starts_with(b"AUDI")
}

/// Writes records to the helper's private output pipe from a dedicated thread.
#[derive(Clone)]
pub(crate) struct Out(Arc<Handle>);

impl Out {
    pub(crate) fn start<W, F>(mut sink: W, on_closed: F) -> Self
    where
        W: Write + Send + 'static,
        F: FnOnce() + Send + 'static,
    {
        let inner = Arc::new(Inner {
            state: Mutex::new(Queue::default()),
            ready: Condvar::new(),
            ack: Condvar::new(),
            closed: AtomicBool::new(false),
        });
        let worker = inner.clone();
        std::thread::Builder::new()
            .name("isocast-browser-out".into())
            .spawn(move || {
                loop {
                    let item = {
                        let mut state = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(record) = state.fail.take() {
                                break Item::Fail(record);
                            }
                            if state.beat_pending {
                                state.beat_pending = false;
                                break Item::Beat;
                            }
                            if let Some(record) = state.audio.pop_front() {
                                state.audio_bytes -= record.len();
                                break Item::Control(record);
                            }
                            if let Some(record) = state.page.pop_front() {
                                break Item::Control(record);
                            }
                            if let Some(frame) = state.frame.take() {
                                break Item::Frame(frame);
                            }
                            if state.shutdown {
                                return;
                            }
                            state = worker.ready.wait(state).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let (wrote, recycle, was_fail) = match item {
                        Item::Fail(record) => (
                            sink.write_all(&record).and_then(|_| sink.flush()),
                            None,
                            true,
                        ),
                        Item::Beat => (
                            sink.write_all(&READY_RECORD).and_then(|_| sink.flush()),
                            None,
                            false,
                        ),
                        Item::Control(record) => (
                            sink.write_all(&record).and_then(|_| sink.flush()),
                            None,
                            false,
                        ),
                        Item::Frame(mut frame) => {
                            if let Some(timing) = frame.timing
                                && frame.record.len() >= 20
                                && frame.record.starts_with(b"FRMT")
                            {
                                let elapsed_us =
                                    u64::try_from(timing.captured.elapsed().as_micros())
                                        .unwrap_or(u64::MAX);
                                let age_us = timing
                                    .base_age_us
                                    .saturating_add(elapsed_us)
                                    .min(MAX_FRAME_AGE_US)
                                    as u32;
                                frame.record[16..20].copy_from_slice(&age_us.to_le_bytes());
                            }
                            let res = sink.write_all(&frame.record).and_then(|_| sink.flush());
                            (res, Some(frame.record), false)
                        }
                    };
                    if wrote.is_err() {
                        let was_shutdown = {
                            let mut state = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                            state.closed = true;
                            worker.closed.store(true, Ordering::Release);
                            worker.ack.notify_all();
                            state.shutdown
                        };
                        if !was_shutdown {
                            on_closed();
                        }
                        return;
                    }
                    if was_fail {
                        let mut state = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                        state.fail_written = true;
                        state.closed = true;
                        worker.closed.store(true, Ordering::Release);
                        worker.ack.notify_all();
                        return;
                    }
                    if let Some(buf) = recycle {
                        let mut state = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                        state.recycle(buf);
                    }
                }
            })
            .expect("the output thread starts");
        Self(Arc::new(Handle { inner }))
    }

    /// A buffer for a picture record, reused when one is free.
    pub(crate) fn buffer(&self) -> Vec<u8> {
        self.0
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .spare
            .pop()
            .unwrap_or_default()
    }

    /// Queue the latest picture, replacing any older unsent picture.
    pub(crate) fn send_frame(&self, record: Vec<u8>, timing: Option<FrameTiming>) -> FrameOutcome {
        let inner = &self.0.inner;
        let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed || state.failing {
            state.recycle(record);
            return FrameOutcome::Closed;
        }
        let evicted = state.frame.replace(QueuedFrame { record, timing });
        inner.ready.notify_one();
        if let Some(old) = evicted {
            state.recycle(old.record);
            FrameOutcome::Replaced
        } else {
            FrameOutcome::Queued
        }
    }

    /// Queue an `AUDI` or `AUDT` record in FIFO order without blocking.
    pub(crate) fn send_audio(&self, record: Vec<u8>) {
        let inner = &self.0.inner;
        let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed || state.failing {
            return;
        }
        let len = record.len();
        while !state.audio.is_empty()
            && (state.audio.len() >= MAX_AUDIO_RECORDS
                || state.audio_bytes.saturating_add(len) > MAX_AUDIO_BYTES)
        {
            // Evict the oldest sample chunk first so empty `48000:` reset
            // markers remain ordered ahead of their document's samples.
            let drop_at = state
                .audio
                .iter()
                .position(|r| !is_audio_reset(r))
                .unwrap_or(0);
            if let Some(dropped) = state.audio.remove(drop_at) {
                state.audio_bytes -= dropped.len();
            }
        }
        state.audio_bytes += len;
        state.audio.push_back(record);
        inner.ready.notify_one();
    }

    /// Queue a `PAGE` record in FIFO order without blocking.
    pub(crate) fn send_page(&self, record: Vec<u8>) {
        let inner = &self.0.inner;
        let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed || state.failing {
            return;
        }
        if state.page.len() >= MAX_PAGE_RECORDS {
            state.page.pop_front();
        }
        state.page.push_back(record);
        inner.ready.notify_one();
    }

    /// Request a `REDY` record (initial ready signal or liveness beat).
    pub(crate) fn send_beat(&self) {
        let inner = &self.0.inner;
        let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.closed && !state.failing && !state.beat_pending {
            state.beat_pending = true;
            inner.ready.notify_one();
        }
    }

    /// Queue a `FAIL` record ahead of everything else, dropping any unsent
    /// picture, and wait up to a second for the writer to flush it.
    pub(crate) fn fail(&self, record: Vec<u8>) {
        let inner = &self.0.inner;
        let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.closed && !state.failing {
            state.failing = true;
            state.frame = None;
            state.fail = Some(record);
            inner.ready.notify_one();
        }
        let deadline = Instant::now() + FAIL_ACK_TIMEOUT;
        while !state.fail_written && !state.closed {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            state = inner
                .ack
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Whether the output pipe has closed or `FAIL` has finished writing.
    pub(crate) fn is_closed(&self) -> bool {
        self.0.inner.closed.load(Ordering::Acquire)
    }
}
