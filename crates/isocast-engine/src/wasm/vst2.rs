//! Isolated effects share the installed-kind lookup, chain, latency
//! compensation and reports. Only a worker contacts the helper. The mixer
//! never spawns, waits for or reaps a process.

use super::{Entry, FilterStats, PluginFilterState, Reports};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub const FRAMES: usize = crate::source::AUDIO_CHUNK as usize;
pub type Samples = [f32; FRAMES * 2];
/// Each datagram is the little-endian block number and interleaved f32 stereo.
pub const HELLO: &[u8] = b"ISOCAST-VST2/1";
pub const PACKET: usize = size_of::<u64>() + size_of::<Samples>();
/// After filling an input block we allow another block for the reply.
/// Dry and wet have the same delay, including after EOF.
pub(super) const LATENCY: usize = FRAMES * 2;
const WORKERS: usize = 4;
const QUEUE: usize = 3;

/// Platform adapter, called only on a dedicated worker. Each exchange
/// needs a deadline. Non-consecutive numbers require fresh effect state.
pub trait Host {
    fn process(&mut self, number: u64, samples: &mut Samples) -> io::Result<()>;
}

type Open = fn(&Path, &str) -> io::Result<Box<dyn Host>>;

struct Slot {
    busy: Arc<AtomicBool>,
    dead: Arc<AtomicBool>,
    tx: SyncSender<Job>,
}

static SLOTS: OnceLock<Vec<Slot>> = OnceLock::new();

/// Called at daemon startup only when the operator has approved effects.
/// Admission is bounded across sources, chains and independent monitors.
pub fn install_host(open: Open) {
    SLOTS.get_or_init(|| {
        let mut slots = Vec::new();
        for _ in 0..WORKERS {
            let (tx, rx) = mpsc::sync_channel::<Job>(1);
            let busy = Arc::new(AtomicBool::new(false));
            let dead = Arc::new(AtomicBool::new(false));
            let worker_dead = dead.clone();
            if std::thread::Builder::new()
                .name("VST2 audio".into())
                .spawn(move || {
                    struct MarkDead(Arc<AtomicBool>);
                    impl Drop for MarkDead {
                        fn drop(&mut self) {
                            self.0.store(true, Ordering::Release);
                        }
                    }
                    let _guard = MarkDead(worker_dead);
                    for job in rx {
                        let stats = job.stats.clone();
                        let reports = job.reports.clone();
                        let kind = job.entry.plugin.kind.clone();
                        let permit = Arc::downgrade(&job.permit);
                        if let Err(reason) =
                            isocast_diagnostics::contain("VST2 audio", || job.run(open))
                            && permit.strong_count() > 0
                        {
                            stats.failure(&reason);
                            stats.state(PluginFilterState::Off, Some(reason.clone()));
                            reports.warn(format!(
                                "{} ({kind}): {reason}; passing dry audio",
                                stats.path
                            ));
                        }
                    }
                })
                .is_ok()
            {
                slots.push(Slot { busy, dead, tx });
            }
        }
        slots
    });
}

pub(super) struct Block {
    number: u64,
    pub(super) samples: Samples,
}

// A failed filter retains its dry delay until removed. Keep its slot
// until BOTH halves are gone, bounding total latency even during churn.
struct Permit(Arc<AtomicBool>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct Job {
    entry: Arc<Entry>,
    stats: Arc<FilterStats>,
    reports: Arc<Reports>,
    permit: Arc<Permit>,
    input: Receiver<Block>,
    output: SyncSender<Block>,
}

impl Job {
    fn alive(&self) -> bool {
        Arc::strong_count(&self.permit) > 1
    }

    fn run(self, open: Open) {
        let plugin = &self.entry.plugin;
        let Some(digest) = &plugin.vst2_sha256 else {
            return;
        };
        let result = (|| -> io::Result<()> {
            while let Ok(mut block) = self.input.recv() {
                if !self.alive() {
                    break;
                }
                self.stats.state(
                    PluginFilterState::Restarting,
                    Some("starting VST2 helper".into()),
                );
                let mut host = open(&plugin.component, digest)?;
                if !self.alive() {
                    break;
                }
                // Drop blocks that went stale while the helper was opening.
                while let Ok(newer) = self.input.try_recv() {
                    block = newer;
                }
                self.stats.state(PluginFilterState::Running, None);
                let mut slow = 0;
                while self.alive() {
                    let start = Instant::now();
                    host.process(block.number, &mut block.samples)?;
                    let elapsed = start.elapsed();
                    if !block
                        .samples
                        .iter()
                        .all(|s| s.is_finite() && s.abs() <= 16.0)
                    {
                        return Err(io::Error::other("invalid VST2 output"));
                    }
                    // The dry delay line and the helper's own I/O deadline
                    // absorb brief scheduler jitter; kill only on sustained
                    // overrun.
                    if elapsed >= Duration::from_millis(10) {
                        slow += 1;
                        if slow >= 10 {
                            return Err(io::Error::other("ten slow VST2 blocks in a row"));
                        }
                    } else {
                        slow = 0;
                    }
                    self.stats.call(elapsed, 0);
                    let _ = self.output.try_send(block);
                    // Do not leave native code running on a muted source.
                    let Ok(next) = self.input.recv_timeout(Duration::from_secs(2)) else {
                        break;
                    };
                    block = next;
                }
            }
            Ok(())
        })();
        if let Err(err) = result
            && self.alive()
        {
            let reason = format!("VST2 helper failed: {err}");
            self.stats.failure(&reason);
            self.stats
                .state(PluginFilterState::Off, Some(reason.clone()));
            self.reports.warn(format!(
                "{} ({}): {reason}; passing dry audio",
                self.stats.path, plugin.kind
            ));
        }
    }
}

pub(super) struct Filter {
    input: SyncSender<Block>,
    output: Receiver<Block>,
    permit: Arc<Permit>,
    early: Option<Block>,
    // The slot overwritten by the incoming block holds the one due now.
    delay: [Samples; 2],
    number: u64,
    offset: usize,
}

impl Filter {
    pub(super) fn open(
        entry: Arc<Entry>,
        stats: Arc<FilterStats>,
        reports: Arc<Reports>,
    ) -> Result<Box<Self>, &'static str> {
        let slots = SLOTS.get().ok_or("no local VST2 host")?;
        let mut saw_busy = false;
        for slot in slots {
            if slot.dead.load(Ordering::Acquire) {
                continue;
            }
            if slot
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                saw_busy = true;
                continue;
            }
            let (filter, input, output) = Self::connect(slot.busy.clone());
            stats.state(
                PluginFilterState::Restarting,
                Some("starting VST2 helper".into()),
            );
            let job = Job {
                entry: entry.clone(),
                stats: stats.clone(),
                reports: reports.clone(),
                permit: filter.permit.clone(),
                input,
                output,
            };
            match slot.tx.try_send(job) {
                Ok(()) => return Ok(filter),
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    slot.dead.store(true, Ordering::Release);
                }
                Err(mpsc::TrySendError::Full(_)) => {
                    saw_busy = true;
                }
            }
        }
        Err(if saw_busy {
            "all VST2 workers are busy"
        } else {
            "VST2 worker unavailable"
        })
    }

    pub(super) fn connect(
        busy: Arc<AtomicBool>,
    ) -> (Box<Self>, Receiver<Block>, SyncSender<Block>) {
        let (input, rx) = mpsc::sync_channel(QUEUE);
        let (tx, output) = mpsc::sync_channel(QUEUE);
        (
            Box::new(Self {
                input,
                output,
                permit: Arc::new(Permit(busy)),
                early: None,
                delay: [[0.0; FRAMES * 2]; 2],
                number: 0,
                offset: 0,
            }),
            rx,
            tx,
        )
    }

    pub(super) fn is_new(&self) -> bool {
        self.number == 0 && self.offset == 0
    }

    pub(super) fn reset(&mut self) {
        self.delay.fill([0.0; FRAMES * 2]);
        self.early = None;
        // Discard even in-flight replies from before the gap. The helper
        // also sees a discontinuity and resets its DSP.
        self.number += 3;
        self.offset = 0;
    }

    fn receive(&mut self, slot: usize) {
        let Some(due) = self.number.checked_sub(2) else {
            return;
        };
        for _ in 0..=QUEUE {
            let Some(block) = self.early.take().or_else(|| self.output.try_recv().ok()) else {
                break;
            };
            if block.number == due {
                self.delay[slot] = block.samples;
                break;
            }
            if block.number > due {
                self.early = Some(block);
                break;
            }
            // A late block can never displace another block's dry copy.
        }
    }

    pub(super) fn process(&mut self, samples: &mut [f32], channels: usize) {
        for frame in samples.chunks_exact_mut(channels) {
            let slot = self.number as usize % 2;
            if self.offset == 0 {
                self.receive(slot);
            }
            let i = self.offset * 2;
            let stereo = [frame[0], frame[channels - 1]];
            let buffer = &mut self.delay[slot][i..i + 2];
            if channels == 1 {
                frame[0] = 0.5 * (buffer[0] + buffer[1]);
            } else {
                frame.copy_from_slice(buffer);
            }
            buffer.copy_from_slice(&stereo);
            self.offset += 1;
            if self.offset == FRAMES {
                let _ = self.input.try_send(Block {
                    number: self.number,
                    samples: self.delay[slot],
                });
                self.number += 1;
                self.offset = 0;
            }
        }
    }
}
