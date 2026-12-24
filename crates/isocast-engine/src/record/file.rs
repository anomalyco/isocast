//! Writing files: one per ISO source per take, with every audio track kept
//! aligned to the video on the session clock.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SendError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result, anyhow};
use isocast_protocol::manifest::VideoFaultKind;
use isocast_protocol::{Source, SourceKind};

use super::pause::RecordingClock;
use super::{
    AUDIO_CHUNK, AUDIO_JITTER, COMMIT_WAIT, FilePlan, MAX_PENDING_AUDIO, Packet, SPLIT_AUDIO_WAIT,
    SPLIT_FINISH_DELAY, Shared,
};
use crate::record::FileReport;
use crate::source::FrameSlot;
use crate::{FileWriter, RepairedFile, SAMPLE_RATE, Time};

#[derive(Clone, Copy)]
pub(super) struct AudioTiming {
    /// Media/browser output may legitimately stop, including while on air.
    pub sparse: bool,
    /// Allow late capture/decoding and negative sync offsets before padding.
    wait: std::time::Duration,
}

impl AudioTiming {
    pub(super) fn new(source: Option<&Source>) -> Self {
        Self {
            sparse: source
                .is_some_and(|s| matches!(s.kind, SourceKind::Media(_) | SourceKind::Browser(_))),
            // Count lateness from when the track can deliver. The program
            // mix has no source of its own and intentionally trails video.
            wait: SPLIT_AUDIO_WAIT
                + match source {
                    None => super::mix::MIX_DELAY,
                    Some(s) => std::time::Duration::from_millis(
                        (-i64::from(s.audio.offset_ms)).max(0) as u64,
                    ),
                },
        }
    }
}

/// How long a file whose capture stopped waits, beyond three frames, for
/// the frames the capture delivered before it stopped.
const DRAIN_AFTER_STOP: std::time::Duration = std::time::Duration::from_millis(50);

/// Switch a writer thread to a new take's file at `at`.
pub(super) struct Split<W> {
    pub at: Time,
    pub take: usize,
    pub writer: W,
    pub plan: Arc<FilePlan>,
}

/// A writer thread's splits. Sending and closing take the same lock, so a
/// split is either received (and answered with a `Done`) or refused at
/// once, never lost with the channel.
pub(super) fn split_channel<W>() -> (SplitSender<W>, SplitReceiver<W>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let closed = Arc::new(Mutex::new(false));
    (
        SplitSender {
            tx,
            closed: closed.clone(),
        },
        SplitReceiver { rx, closed },
    )
}

pub(super) struct SplitSender<W> {
    tx: Sender<Split<W>>,
    closed: Arc<Mutex<bool>>,
}

impl<W> SplitSender<W> {
    /// Hands `split` to the writer thread, or gives it back once that
    /// thread no longer takes splits.
    pub(super) fn send(&self, split: Split<W>) -> Result<(), SendError<Split<W>>> {
        let closed = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        if *closed {
            return Err(SendError(split));
        }
        self.tx.send(split)
    }
}

pub(super) struct SplitReceiver<W> {
    rx: Receiver<Split<W>>,
    closed: Arc<Mutex<bool>>,
}

impl<W> SplitReceiver<W> {
    fn try_recv(&self) -> Option<Split<W>> {
        self.rx.try_recv().ok()
    }

    /// Refuses further splits and returns those not yet received.
    fn close(self) -> Vec<Split<W>> {
        let mut closed = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        *closed = true;
        self.rx.try_iter().collect()
    }
}

/// A finished (or failed) file of take `take`, file `index`.
pub(super) struct Done {
    pub take: usize,
    pub index: usize,
    pub result: Result<FileReport>,
}

#[derive(Clone)]
pub(super) enum IsoFault {
    EmptyDraws,
    Conversion(String),
}

/// A run of failed attempts in saved time. Successful and deliberately
/// skipped ticks both break the run. A suspension isn't ten seconds of
/// attempts either.
#[derive(Default)]
pub(super) struct IsoStallTimer {
    since: Option<Time>,
    last: Option<Time>,
}

impl IsoStallTimer {
    pub(super) fn update(&mut self, missed: Option<Time>) -> bool {
        let Some(at) = missed else {
            *self = Self::default();
            return false;
        };
        if self
            .last
            .replace(at)
            .is_some_and(|last| at.saturating_since(last) > super::ISO_STALL_TIMEOUT)
        {
            self.since = None;
        }
        at >= *self.since.get_or_insert(at) + super::ISO_STALL_TIMEOUT
    }
}

/// From which frame time an ISO file's frame clock must send every picture,
/// whatever admission says (see `IsoOutput`): a file starts on a picture,
/// and so does the next take's at a split. Nanoseconds, the earlier of two
/// demands, so neither side's update can erase the other's.
pub(super) struct IsoDemand {
    /// The writer thread's: every picture until its file starts (`MIN`),
    /// from a split it has received until the next take's file starts, and
    /// none otherwise (`MAX`).
    writer: AtomicI64,
    /// A split sent to the writer thread whose take hasn't started yet,
    /// published by the recording before the thread can receive it, so a
    /// backlogged thread can't leave the split's ticks to admission (#29).
    /// `MAX` if none.
    split: AtomicI64,
    /// Keep the cut visible to a failed clock even after the writer
    /// settled the handoff without a picture.
    last_split: AtomicI64,
    /// Host time of the last tick lost to a full queue or writer wake
    /// after suspension. Neither is an input that can satisfy a commit.
    heartbeat: AtomicI64,
}

impl Default for IsoDemand {
    fn default() -> Self {
        Self {
            writer: AtomicI64::new(i64::MIN),
            split: AtomicI64::new(i64::MAX),
            last_split: AtomicI64::new(i64::MIN),
            heartbeat: AtomicI64::new(i64::MIN),
        }
    }
}

impl IsoDemand {
    pub(super) fn deliver<F>(&self, tx: &super::tap::Sender<F>, packet: Packet<F>, tick: Time) {
        if let Err(std::sync::mpsc::TrySendError::Full(_)) = tx.try_send(packet) {
            self.heartbeat.fetch_max(tick.as_nanos(), Ordering::Relaxed);
        }
    }

    fn writer_pass(&self, previous: &mut Time, now: Time) {
        if now.saturating_since(*previous) > super::ISO_STALL_TIMEOUT {
            // Several audio packets can precede the first post-wake picture.
            // Start a fresh interval; skipping just one check is insufficient.
            self.heartbeat.fetch_max(now.as_nanos(), Ordering::Relaxed);
        }
        *previous = now;
    }

    pub(super) fn from(&self) -> i64 {
        self.writer
            .load(Ordering::Acquire)
            .min(self.split.load(Ordering::Acquire))
    }

    /// A split at `at` is about to be sent: call before sending it. A
    /// later split replaces an earlier one still unstarted, which can only
    /// be sent once that one's time is a take's length past.
    pub(super) fn split_sent(&self, at: Time) {
        self.split.store(at.as_nanos(), Ordering::Release);
        self.last_split.store(at.as_nanos(), Ordering::Release);
    }

    pub(super) fn restart_due(&self, failed: Time, tick: Time) -> bool {
        let at = Time::from_nanos(self.last_split.load(Ordering::Acquire));
        failed < at && at <= tick
    }

    /// The split at `at` started its take, or never will: stop asking for
    /// every picture for it, unless a later split has replaced it.
    pub(super) fn split_settled(&self, at: Time) {
        let _ = self.split.compare_exchange(
            at.as_nanos(),
            i64::MAX,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
    }
}

/// Write file `index` of each take from the packets its sources send, until
/// they stop. At a split, the current file ends exactly at the split time
/// and the next take's file continues from there; the sources never stop.
/// `wanted` says from which frame time on an ISO file's frame clock must
/// send every picture, whatever admission says (see `IsoDemand`).
#[allow(clippy::too_many_arguments)]
pub(super) fn write_files<W: FileWriter>(
    writer: W,
    plan: Arc<FilePlan>,
    index: usize,
    packets: super::tap::Packets<W::Frame>,
    splits: SplitReceiver<W>,
    done: Sender<Done>,
    shared: &Shared,
    clock: Arc<RecordingClock>,
    missed_audio: Arc<AtomicU64>,
    source: Option<Arc<FrameSlot<W::Frame>>>,
    wanted: Arc<IsoDemand>,
    now: impl Fn() -> Time,
    faults: Receiver<(Time, IsoFault)>,
    warn: impl Fn(String),
    tell: impl Fn(String),
) where
    W::Frame: Clone,
{
    // Explicit isolated, developer-only fault injection: an ISO file's writer thread stalls this
    // long as it receives a split, as one backlogged past the split's lead.
    let split_stall = (!super::is_program(&plan)
        && isocast_diagnostics::developer()
        && std::env::var_os("ISOCAST_SOCKET").is_some())
    .then(|| {
        std::env::var("ISOCAST_DEBUG_SPLIT_STALL_MS")
            .ok()?
            .parse::<u64>()
            .ok()
    })
    .flatten()
    .map(std::time::Duration::from_millis);
    thread::scope(|scope| {
        // Finishing a file can take a while (writing its final movie
        // header), so it happens on its own thread while the next take's
        // file keeps receiving packets.
        let finish = |file: OpenFile<W>, end: Time, take: usize, failure: Result<()>| {
            let done = done.clone();
            scope.spawn(move || {
                let result =
                    isocast_diagnostics::contain("file finalizer", || file.finish(end, failure))
                        .map_err(anyhow::Error::msg)
                        .and_then(|r| r);
                let _ = done.send(Done {
                    take,
                    index,
                    result,
                });
            });
        };
        // Both a picture and a failure can cross the cut. In either case
        // commit the old file before its last audio arrives, and bound its
        // recovery incident before the next file can fail.
        let close_at_split = |mut old: OpenFile<W>, at, take, mut failure: Result<()>| {
            if failure.is_ok() && old.crash_safe {
                let committed = old.writer.commit().map(|_| ());
                old.publish_committed();
                failure = committed
                    .with_context(|| {
                        format!(
                            "{}: could not commit the take's files at the split",
                            old.plan.spec.path.display()
                        )
                    })
                    .map_err(|e| old.stopped(&warn, VideoFaultKind::WriterFailed, e));
            }
            clock.recovery.output_split(&old.plan.source, at);
            Closing {
                at,
                take,
                file: old,
                failure,
            }
        };
        let mut take = 0;
        let fps = plan.spec.video.fps;
        let iso = !super::is_program(&plan);
        // None while the failed movie is being finalized. The packet
        // worker stays subscribed for the next take, without holding the
        // old encoder or depending on another picture to make progress.
        let mut active = Some(OpenFile::new(writer, plan, clock.clone()));
        let mut next: Option<(Time, usize, OpenFile<W>)> = None;
        // The file a split ended, kept open for its audio up to the split,
        // which can arrive after the next take's first frame.
        let mut closing: Option<Closing<W>> = None;
        let mut failure = Ok(());
        let mut fault = None;
        let mut from = shared.epoch;
        let written = isocast_diagnostics::contain("file writer", || {
            // Once the capture has stopped: until when its last frames may
            // still arrive (queued here, or on their way from its frame
            // clock, which delivers each frame a frame after it is due).
            let mut draining: Option<std::time::Instant> = None;
            let mut previous_pass = shared.epoch;
            let mut looked = std::time::Instant::now();
            loop {
                // No audio is required: a dead clock must still hear about
                // a split, and a closing file must finish on a quiet queue.
                let wait = draining.map_or(std::time::Duration::from_millis(40), |until| {
                    until.saturating_duration_since(std::time::Instant::now())
                });
                let received = packets.recv_timeout(wait);
                let disconnected = matches!(
                    received,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
                ) || (draining.is_some() && received.is_err());
                let packet = received.ok();
                // Audio can keep this receiver alive after its video capture
                // has stopped. Close that file instead of accepting splits
                // whose first video frame can never arrive, once it holds
                // the frames the capture delivered: it ends on the last one
                // (the failure is set after the loop).
                if draining.is_none()
                    && source.as_ref().is_some_and(|slot| slot.stopped().is_some())
                {
                    draining = Some(
                        std::time::Instant::now()
                            + DRAIN_AFTER_STOP
                            + std::time::Duration::from_secs(3) / fps,
                    );
                }
                let lost = missed_audio.swap(0, Ordering::Relaxed);
                if let Some(file) = &mut active {
                    file.lost_packets += lost;
                }
                if next.is_none()
                    && draining.is_none()
                    && let Some(split) = splits.try_recv()
                {
                    if let Some(stall) = split_stall {
                        thread::sleep(stall);
                    }
                    let _ = split.plan.epoch.compare_exchange(
                        i64::MIN,
                        split.at.as_nanos(),
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    );
                    next = Some((
                        split.at,
                        split.take,
                        OpenFile::new(split.writer, split.plan, clock.clone()),
                    ));
                }
                let end = shared.end();
                // An ISO error travels separately so even a full packet
                // queue cannot lose it. Keep the packets preceding that tick.
                if fault.is_none() {
                    fault = faults.try_recv().ok();
                }
                let wall = now();
                if looked.elapsed() >= super::SPACE_CHECK_INTERVAL {
                    looked = std::time::Instant::now();
                    if let Some(message) = active.as_mut().and_then(OpenFile::look) {
                        tell(message);
                    }
                }
                if iso {
                    wanted.writer_pass(&mut previous_pass, wall);
                }
                let progress = match &packet {
                    Some(Packet::AudioGap { until, .. }) => *until,
                    Some(
                        Packet::Audio { pts, .. }
                        | Packet::Video { pts, .. }
                        | Packet::Skipped { pts },
                    ) => *pts,
                    None => wall,
                };
                if let Some((tick, reason)) = fault.take_if(|(tick, _)| {
                    *tick <= progress && next.as_ref().is_none_or(|(at, ..)| *tick < *at)
                }) && let Some(file) = &active
                    && failure.is_ok()
                    && tick >= from
                {
                    let error = match reason {
                        IsoFault::EmptyDraws => {
                            file.stall("ISO conversion stopped producing pictures")
                        }
                        IsoFault::Conversion(message) => anyhow!(message),
                    };
                    failure = Err(file.stopped(&warn, VideoFaultKind::CompositorFailed, error));
                }
                // An ISO clock can go quiet without returning an error.
                // Check both packet time and wall time: queued pictures
                // behind a slow write must still get their turn. A live
                // skip is a heartbeat, including during a governor hold.
                let limit = next.as_ref().map_or(end, |(at, ..)| end.min(*at));
                if iso
                    && failure.is_ok()
                    && fault.is_none()
                    && draining.is_none()
                    && !matches!(packet, Some(Packet::Video { .. } | Packet::Skipped { .. }))
                    && let Some(file) = &active
                    && file.clock_stalled(progress.min(limit), wall, &wanted, source.as_deref())
                {
                    failure = Err(file.stopped(
                        &warn,
                        VideoFaultKind::CompositorFailed,
                        file.stall("ISO clock stopped delivering pictures"),
                    ));
                }
                if iso
                    && failure.is_err()
                    && let Some(file) = active.take()
                {
                    finish(file, limit, take, std::mem::replace(&mut failure, Ok(())));
                }
                // A failed file can never supply the picture that normally
                // switches writers. Nor can a clock that fails on the first
                // tick of the next take. Bound silent stalls too, but don't
                // discard a slow writer's queued pictures on wall time alone.
                if let Some((at, ..)) = next
                    && at < end
                    && progress >= at
                    && (active.is_none()
                        || failure.is_err()
                        || fault.is_some()
                        || (!matches!(packet, Some(Packet::Video { .. }))
                            && ((iso
                                && active
                                    .as_ref()
                                    .and_then(|f| f.newest_input)
                                    .is_some_and(|last| last < at - super::STALL_AFTER)
                                && wall >= at)
                                || (progress >= at + super::STALL_AFTER
                                    && wall >= at + super::STALL_AFTER))))
                {
                    let (_, next_take, new) = next.take().expect("checked");
                    if let Some(old) = active.take() {
                        // A split ends this movie normally even during the
                        // ISO grace period. Account for its missing tail.
                        if (!iso || old.start.is_none())
                            && failure.is_ok()
                            && fault.is_none()
                            && old
                                .newest_input
                                .is_none_or(|last| last < at - super::STALL_AFTER)
                        {
                            failure = Err(old.stopped(
                                &warn,
                                VideoFaultKind::CompositorFailed,
                                anyhow!("video stalled before the split"),
                            ));
                        }
                        let ended =
                            close_at_split(old, at, take, std::mem::replace(&mut failure, Ok(())));
                        if let Some(c) = closing.replace(ended) {
                            finish(c.file, c.at, c.take, c.failure);
                        }
                    } else {
                        clock.recovery.output_split(&new.plan.source, at);
                    }
                    active = Some(new);
                    take = next_take;
                    from = at;
                    wanted.writer.store(i64::MIN, Ordering::Release);
                    wanted.split_settled(at);
                }
                // A failed successor must still let its predecessor drain
                // late audio and finish, even if the queue goes silent.
                if let Some(c) = &mut closing {
                    if let Some(Packet::Audio {
                        track,
                        samples,
                        pts,
                        ..
                    }) = &packet
                        && c.failure.is_ok()
                        && *pts < c.at
                    {
                        c.failure = c.file.audio(*track, samples, *pts, c.at.min(end));
                    }
                    let audio_wait = c
                        .file
                        .tracks
                        .iter()
                        .map(|t| t.timing.wait)
                        .max()
                        .unwrap_or(SPLIT_AUDIO_WAIT);
                    if c.failure.is_err()
                        || (progress >= c.at + SPLIT_FINISH_DELAY
                            && (c.file.audio_complete(c.at) || progress >= c.at + audio_wait))
                    {
                        let c = closing.take().expect("checked");
                        finish(c.file, c.at, c.take, c.failure);
                    }
                }
                if disconnected {
                    break;
                }
                let Some(file) = &mut active else {
                    if end != Time::MAX
                        && now() >= end
                        && next.as_ref().is_none_or(|(at, ..)| *at >= end)
                    {
                        break;
                    }
                    continue;
                };
                // Silent program/vertical writers still poll so stale encoder
                // pressure releases even when `monitors_device()` stays false.
                if failure.is_err()
                    || (packet.is_none()
                        && iso
                        && !file.writer.monitors_device()
                        && !file.crash_safe)
                {
                    continue;
                }
                if let Err(err) = file.writer.poll_device() {
                    failure = Err(file.stopped(&warn, VideoFaultKind::WriterFailed, err));
                    continue;
                }
                let (result, newest) = match packet {
                    // No audio track may be present to advance the usual
                    // pause commit deadline during a gap in pictures.
                    None if iso && file.crash_safe => (Ok(()), wall),
                    None => continue,
                    Some(Packet::Video { pts, .. } | Packet::Skipped { pts }) if pts < from => {
                        continue;
                    }
                    Some(Packet::AudioGap { track, from, until }) => {
                        if let Some(c) = &mut closing {
                            c.file.source_gap(track, from, until.min(c.at).min(end));
                        }
                        let split = next.as_ref().map_or(end, |(at, ..)| end.min(*at));
                        file.source_gap(track, from, until.min(split));
                        if let Some((at, _, new)) = &mut next {
                            new.source_gap(track, from.max(*at), until.min(end));
                        }
                        (Ok(()), until)
                    }
                    Some(Packet::Video { frame, pts, .. }) => {
                        // A split the session ends before stays pending, and is
                        // cancelled below.
                        if let Some((at, ..)) = next
                            && pts >= at
                            && at < end
                        {
                            let (at, next_take, new) = next.take().expect("checked");
                            // Keep asking for every picture until the new file
                            // accepts one; `from` below updates `writer`.
                            wanted.writer.store(i64::MIN, Ordering::Release);
                            wanted.split_settled(at);
                            let old = std::mem::replace(file, new);
                            let ended = close_at_split(old, at, take, Ok(()));
                            // A split within the previous one's closing window
                            // finishes that file now (its sessions then end as
                            // this take's start; see `SPLIT_FINISH_DELAY`).
                            if let Some(c) = closing.replace(ended) {
                                finish(c.file, c.at, c.take, c.failure);
                            }
                            take = next_take;
                            from = at;
                        }
                        (file.video(Some(&frame), pts, end.min(shared.end())), pts)
                    }
                    // A tick ISO admission left out before drawing it: kept
                    // like a frame the encoder refused. A pending take starts
                    // on a picture, never on a skipped tick (from the split
                    // on, `wanted` asks for every picture).
                    Some(Packet::Skipped { pts }) => {
                        let switching = next
                            .as_ref()
                            .is_some_and(|(at, ..)| pts >= *at && *at < end);
                        let result = if switching {
                            Ok(())
                        } else {
                            file.video(None, pts, end)
                        };
                        (result, pts)
                    }
                    Some(Packet::Audio {
                        track,
                        samples,
                        pts,
                        ..
                    }) => {
                        // Audio before a split goes to the current file; the next
                        // file holds what it gets until its first frame and trims
                        // it.
                        let until = next.as_ref().map_or(end, |(at, ..)| end.min(*at));
                        let result = file.audio(track, &samples, pts, until);
                        let result = if let Some((.., new)) = &mut next {
                            result.and_then(|()| new.audio(track, &samples, pts, end))
                        } else {
                            result
                        };
                        (result, pts)
                    }
                };
                // From when ISO admission must hand over every picture: a
                // file starts on its first accepted picture, so keep asking
                // even if frame 0 set `start` and `append_video` returned false,
                // and from a pending split's time until the next take's has.
                let from = file.demand_from(next.as_ref().map(|(at, ..)| *at));
                wanted.writer.store(from, Ordering::Release);
                file.plan.audio_dropouts.store(
                    file.lost_packets + file.tracks.iter().map(|t| t.dropouts).sum::<u64>(),
                    Ordering::Relaxed,
                );
                // A crash-safe writer says how much of the file is on disk,
                // and commits the rest when a pause asks it to, once the
                // samples up to the cut are in (or soon after, if a track
                // stalls): the pause reply then reports a fact.
                let result = if file.crash_safe {
                    file.publish_committed();
                    let requested = file.plan.commit_requested.load(Ordering::Acquire);
                    if requested > file.plan.commit_done.load(Ordering::Relaxed) {
                        let at = Time::from_nanos(file.plan.commit_at.load(Ordering::Relaxed));
                        let covered =
                            file.newest_input.is_some_and(|n| n >= at) && file.audio_complete(at);
                        if result.is_ok() && (covered || newest >= at + COMMIT_WAIT) {
                            match file.writer.commit() {
                                Ok(_) => {
                                    // Only a commit that returned is a
                                    // durable watermark.
                                    file.publish_committed();
                                    file.plan.commit_done.store(requested, Ordering::Release);
                                    result
                                }
                                Err(err) => {
                                    let err = err.context(format!(
                                        "{}: could not commit the file at the pause",
                                        file.plan.spec.path.display()
                                    ));
                                    result.and(Err(err))
                                }
                            }
                        } else {
                            result
                        }
                    } else {
                        result
                    }
                } else {
                    result
                };
                if let Err(err) = result {
                    // The failed operation may have accepted an input before
                    // returning its error. Do not guess its fate. No later
                    // original can enter this file: report that known tail.
                    failure = Err(file.stopped(&warn, VideoFaultKind::WriterFailed, err));
                    continue;
                }
                // The end is immutable once reached. Finish as soon as the last
                // video frame and every audio track are present; retaining the
                // route for the capture timeout only delays finalization. Stalled
                // or missing inputs still use the session's bounded tail wait.
                if end != Time::MAX
                    && let Some(start) = file.start
                    && {
                        let cuts = clock.state.read();
                        let mapped_end = cuts.map(end);
                        // An open pause collapses a future scheduled `end` to
                        // the pause start; do not finish early before `end`.
                        (!cuts.paused(end) || now() >= end)
                            && file.last_video.is_some_and(|pts| {
                                // Frame intervals aren't whole nanoseconds at 60 fps:
                                // adding one to the last PTS can be 1 ns short of the
                                // same boundary computed from the file's start.
                                pts.ticks_since(start, file.fps()) + 1
                                    >= file_end(start, mapped_end, file.fps())
                                        .ticks_since(start, file.fps())
                            })
                            && file.audio_complete_mapped(mapped_end)
                    }
                {
                    break;
                }
            }
        });
        if let Err(message) = written {
            failure = Err(anyhow!(message));
        }
        if let Some(file) = &active
            && failure.is_ok()
            && let Some(reason) = source.as_ref().and_then(|slot| slot.stopped())
        {
            if super::is_program(&file.plan) {
                file.note_output_end(
                    isocast_protocol::manifest::VideoFaultKind::CompositorFailed,
                    &reason,
                );
            }
            let message = format!("the capture stopped: {reason}");
            file.plan.output_active.store(0, Ordering::Release);
            let _ = file
                .plan
                .stopped
                .set(format!("{}: {message}", file.plan.source));
            failure = Err(anyhow!(message));
        }
        if let Some(c) = closing {
            finish(c.file, c.at.min(shared.end()), c.take, c.failure);
        }
        // Splits that never began, whether or not a packet came after them.
        // Closing refuses further handoffs while the native finalizers are
        // still closing, so none can enter a receiver never read again.
        let never: Vec<_> = next
            .map(|(at, take, file)| (at, take, file.writer))
            .into_iter()
            .chain(
                splits
                    .close()
                    .into_iter()
                    .map(|split| (split.at, split.take, split.writer)),
            )
            .collect();
        for (at, take, writer) in never {
            wanted.split_settled(at);
            writer.cancel();
            let _ = done.send(Done {
                take,
                index,
                result: Err(anyhow!("the recording ended before this take started")),
            });
        }
        let Some(mut file) = active else { return };
        file.lost_packets += missed_audio.swap(0, Ordering::Relaxed);
        if let Some(edge) = source.as_ref().and_then(|slot| slot.screen_edge.get()) {
            let edge = edge.lock();
            if edge.detected < shared.end() && edge.first.is_none_or(|at| at >= shared.end()) {
                file.writer.end_at_last_picture();
            }
        }
        finish(file, shared.end(), take, failure);
    });
}

/// A file that a split ended at `at`, waiting for the rest of its audio.
struct Closing<W: FileWriter> {
    at: Time,
    take: usize,
    file: OpenFile<W>,
    /// Its audio failed; it is finished with this error.
    failure: Result<()>,
}

/// One file being written.
struct OpenFile<W: FileWriter> {
    writer: W,
    plan: Arc<FilePlan>,
    tracks: Vec<AudioTrack>,
    /// The time of the first frame, which starts the file's timeline.
    start: Option<Time>,
    /// Audio that arrived before the first frame.
    pending_audio: Vec<(usize, Arc<[f32]>, Time)>,
    frames: u64,
    /// Whether the writer has actually accepted at least one video frame.
    accepted_video: bool,
    /// Times of the latest frames written, to uncount any that the final end
    /// time (set a moment after they arrived) cuts off.
    recent: VecDeque<Time>,
    /// Latest video delivery, including a frame the encoder refused. Once
    /// the final slot was handled, waiting cannot recover that dropped slot.
    last_video: Option<Time>,
    clock: Arc<RecordingClock>,
    /// Sparse-source packets actually refused by this file's input queue.
    lost_packets: u64,
    /// The writer commits on demand (see `FileWriter::crash_safe`).
    crash_safe: bool,
    /// Latest video delivery on the uncut clock, paused or not.
    newest_input: Option<Time>,
    refusals: IsoStallTimer,
    /// Developer mode's timing trace (see trace.rs), and the age of the
    /// frame being appended.
    trace: Arc<crate::trace::OutputTrace>,
    trace_age: Option<std::time::Duration>,
}

impl<W: FileWriter> OpenFile<W> {
    fn new(mut writer: W, plan: Arc<FilePlan>, clock: Arc<RecordingClock>) -> Self {
        writer.set_recovery(super::recovery::OutputRecovery {
            clock: clock.clone(),
            plan: plan.clone(),
        });
        plan.output_active.store(0, Ordering::Release);
        let active = plan.clone();
        if !writer.on_first_video_packet(Box::new(move || {
            active.output_active.store(1, Ordering::Release);
        })) {
            plan.output_active.store(-1, Ordering::Release);
        }
        let crash_safe = writer.crash_safe();
        plan.crash_safe.store(crash_safe, Ordering::Release);
        let tracks = plan
            .spec
            .audio
            .iter()
            .zip(&plan.audio_timing)
            .map(|(t, timing)| AudioTrack {
                channels: t.channels as usize,
                timing: *timing,
                written: 0,
                received: 0,
                dropouts: 0,
                marked_gaps: Vec::new(),
            })
            .collect();
        let trace =
            crate::trace::OutputTrace::register(&plan.source, plan.take, plan.spec.video.fps);
        Self {
            trace,
            trace_age: None,
            writer,
            plan,
            tracks,
            start: None,
            pending_audio: Vec::new(),
            frames: 0,
            accepted_video: false,
            recent: VecDeque::new(),
            last_video: None,
            clock,
            lost_packets: 0,
            crash_safe,
            newest_input: None,
            refusals: IsoStallTimer::default(),
        }
    }

    fn fps(&self) -> u32 {
        self.plan.spec.video.fps
    }

    fn demand_from(&self, next_split: Option<Time>) -> i64 {
        if self.start.is_none() || !self.accepted_video {
            i64::MIN
        } else if let Some(at) = next_split {
            at.as_nanos()
        } else {
            i64::MAX
        }
    }

    fn clock_stalled(
        &self,
        progress: Time,
        now: Time,
        wanted: &IsoDemand,
        source: Option<&FrameSlot<W::Frame>>,
    ) -> bool {
        let Some(last) = self.newest_input else {
            return false;
        };
        let last = last.max(Time::from_nanos(wanted.heartbeat.load(Ordering::Relaxed)));
        let timeout = super::ISO_STALL_TIMEOUT.max(std::time::Duration::from_secs(3) / self.fps());
        if progress < last + timeout || self.writer.monitors_device() {
            return false;
        }
        // Screen capture and native device recovery have their own
        // deadlines. Let them reopen without retiring this output.
        if let Some(edge) = source.and_then(|s| s.screen_edge.get())
            && edge.lock().first.is_none()
        {
            return false;
        }
        let cuts = self.clock.state.read();
        cuts.map(now.min(progress)) >= cuts.map(last) + timeout
    }

    /// Whether the file is still where it belongs; puts it back if it was
    /// deleted. What to say about it, if anything.
    fn look(&mut self) -> Option<String> {
        let kept = self.writer.keep(false).ok()??;
        self.kept(kept.back);
        Some(kept.message)
    }

    fn kept(&self, back: Option<std::path::PathBuf>) {
        if back.is_some() {
            let mut last = self.plan.back.lock();
            *last = (last.0 + 1, back);
        }
    }

    fn stall(&self, reason: &'static str) -> anyhow::Error {
        self.plan.stalled.store(true, Ordering::Relaxed);
        anyhow!(reason)
    }

    /// Retire just this file. It cannot promise a later pause commit, but
    /// its packet worker can take a fresh writer at the next split.
    fn stopped(
        &self,
        warn: &impl Fn(String),
        kind: VideoFaultKind,
        err: anyhow::Error,
    ) -> anyhow::Error {
        let message = format!("{}: recording output stopped: {err:#}", self.plan.source);
        self.note_output_end(kind, &message);
        self.plan.output_active.store(0, Ordering::Release);
        let _ = self.plan.stopped.set(message.clone());
        warn(message.clone());
        anyhow!(message)
    }

    fn note_output_end(&self, kind: VideoFaultKind, reason: &str) {
        // On sustained refusals the first missing picture predates the
        // warning. The encoder sees saved time; the ledger takes host time.
        let from = match self.refusals.since {
            Some(at) => self.clock.state.read().host_time(at),
            None => self.newest_input.map_or_else(
                || Time::from_nanos(self.plan.epoch.load(Ordering::Acquire)),
                |at| at.add_ticks(1, self.fps()),
            ),
        };
        let recovery = &self.clock.recovery;
        if let Some(id) = recovery.interrupted(
            (
                isocast_protocol::manifest::VideoRecoveryScope::Output,
                &self.plan.source,
            ),
            self.fps(),
            from,
            from,
            kind,
            reason,
        ) {
            recovery.ended_early(id, from);
        }
    }

    fn publish_committed(&self) {
        if let Some(committed) = self.writer.committed() {
            self.plan.committed.store(
                committed.as_nanos().min(i64::MAX as u128) as i64,
                Ordering::Relaxed,
            );
        }
    }

    /// Append a frame; frames at or after `end`, or before the file's start,
    /// are left out. `None`: admission skipped the tick, which counts as a
    /// refused frame (a file starts only on a picture).
    fn video(&mut self, frame: Option<&W::Frame>, pts: Time, end: Time) -> Result<()> {
        self.newest_input = Some(pts);
        if crate::trace::on() {
            self.trace_age = crate::trace::OutputTrace::age(pts);
        }
        let clock = self.clock.clone();
        let cuts = clock.state.read();
        clock.inspected(pts.add_ticks(1, self.fps()));
        if cuts.paused(pts) {
            if frame.is_none() {
                self.refusals.update(None);
            }
            return Ok(());
        }
        let (pts, end) = (cuts.map(pts), cuts.map(end));
        drop(cuts);
        self.video_mapped(frame, pts, end)
    }

    fn video_mapped(&mut self, frame: Option<&W::Frame>, pts: Time, end: Time) -> Result<()> {
        self.last_video = Some(pts);
        // Once the file has started it ends on a frame boundary of its own
        // (`file_end`), which can lie up to 1 ns before `end`: a picture at
        // or after that boundary is past the file, so it is refused here
        // rather than written and then cut off by `finish` (which a writer
        // already holding it may refuse).
        let limit = self
            .start
            .map_or(end, |start| file_end(start, end, self.fps()));
        if pts >= limit || self.start.is_some_and(|start| pts < start) {
            return Ok(());
        }
        if self.start.is_none() {
            if frame.is_none() {
                return Ok(());
            }
            self.writer.start(pts)?;
            if crate::trace::on() {
                self.trace.started(pts);
            }
            self.start = Some(pts);
            self.plan.start.store(pts.as_nanos(), Ordering::SeqCst);
            let end = file_end(pts, end, self.fps());
            for (track, samples, at) in std::mem::take(&mut self.pending_audio) {
                self.tracks[track].append(&mut self.writer, track, &samples, at, pts, end)?;
            }
        }
        let submit = crate::trace::on().then(std::time::Instant::now);
        let intentional_before = self.writer.intentional_video_drops();
        let appended = match frame {
            Some(frame) => self.writer.append_video(frame, pts),
            None => self.writer.skip_video(pts).map(|()| false),
        };
        if let Some(at) = submit {
            self.trace.frame(
                self.trace_age.take(),
                at.elapsed(),
                matches!(appended, Ok(true)),
                self.writer.queue_depth(),
            );
        }
        if let Ok(true) = appended {
            self.frames += 1;
            self.accepted_video = true;
            if self.recent.len() == 8 {
                self.recent.pop_front();
            }
            self.recent.push_back(pts);
        }
        // Pictures the encoder took and then discarded on its own are not
        // in the file: they count as dropped, not written.
        let lost = self.writer.lost_frames();
        // Every canvas's program file (`program`, `<id>-program`, #84).
        if let Some(canvas) = super::program_canvas(&self.plan) {
            let missing = lost + u64::from(matches!(appended, Ok(false)));
            let intentional = self
                .writer
                .intentional_video_drops()
                .saturating_sub(intentional_before);
            // Recovery abandons both the current tick and sometimes accepted
            // pictures. These are real file losses but not encoder overload.
            crate::governor::protected_loss(canvas, missing.saturating_sub(intentional));
        }
        if lost > 0 {
            self.frames = self.frames.saturating_sub(lost);
        }
        if let Ok(true) = appended {
            self.plan.frames.store(self.frames, Ordering::SeqCst);
        } else if lost > 0 {
            self.plan.frames.store(self.frames, Ordering::SeqCst);
        }
        // Published after the count, so live status never sees a frame
        // that is still being appended as dropped.
        self.plan.newest.store(pts.as_nanos(), Ordering::Release);
        let refused = !appended? && frame.is_some();
        if !super::is_program(&self.plan)
            && !self.writer.monitors_device()
            && self.refusals.update(refused.then_some(pts))
        {
            return Err(self.stall("ISO writer stopped accepting pictures"));
        }
        // A silent/off-air source still has a clocked ISO picture. Fill behind
        // that clock instead of bursting minutes of silence into the bounded
        // encoder queue on reactivation or Stop. Work on the pause-mapped
        // timeline and retain the input's late-arrival/sync-offset allowance.
        let start = self.start.expect("started");
        for (i, track) in self.tracks.iter_mut().enumerate() {
            track.pad_to(&mut self.writer, i, start, pts - track.timing.wait)?;
        }
        Ok(())
    }

    /// Count a source-reported interval only if this take retained any of it.
    fn source_gap(&mut self, track: usize, from: Time, until: Time) {
        let epoch = Time::from_nanos(self.plan.epoch.load(Ordering::Acquire));
        let cuts = self.clock.state.read();
        let start = cuts.map(from.max(epoch));
        let until = cuts.map(until);
        if self.start.map_or(start, |picture| start.max(picture)) < until {
            self.lost_packets += 1;
            // The mix forwards input losses, not gaps in its own output clock.
            // Sparse tracks don't infer losses from timestamps at all.
            if self.plan.audio[track] != isocast_protocol::PROGRAM
                && !self.tracks[track].timing.sparse
            {
                self.tracks[track].marked_gaps.push((start, until));
            }
        }
    }

    /// Append audio to `track`, up to `end`.
    fn audio(&mut self, track: usize, samples: &Arc<[f32]>, pts: Time, end: Time) -> Result<()> {
        let clock = self.clock.clone();
        let cuts = clock.state.read();
        let channels = self.tracks[track].channels;
        let frames = (samples.len() / channels) as u64;
        clock.inspected(pts.add_ticks(frames, SAMPLE_RATE));
        let end = cuts.map(end);
        if let Some(pts) = cuts.audio_passthrough(pts, frames) {
            drop(cuts);
            return self.audio_mapped(track, samples, pts, end);
        }
        let mut parts = Vec::new();
        cuts.audio(samples, channels, pts, |samples, pts, cut_end| {
            parts.push((samples.to_vec(), pts, end.min(cut_end)));
            Ok::<_, std::convert::Infallible>(())
        })
        .expect("staging audio cannot fail");
        drop(cuts);
        for (samples, pts, end) in parts {
            self.audio_mapped(track, &samples, pts, end)?;
        }
        Ok(())
    }

    fn audio_mapped(&mut self, track: usize, samples: &[f32], pts: Time, end: Time) -> Result<()> {
        let Some(start) = self.start else {
            if self.pending_audio.len() == MAX_PENDING_AUDIO {
                self.pending_audio.remove(0);
            }
            self.pending_audio.push((track, samples.into(), pts));
            return Ok(());
        };
        let end = file_end(start, end, self.fps());
        self.tracks[track].append(&mut self.writer, track, samples, pts, start, end)?;
        Ok(())
    }

    /// Finish the file at `end` (rounded up to a frame boundary); with
    /// `Time::MAX`, after its last frame. `failure` is an earlier error,
    /// reported after finishing so that what was written stays playable.
    fn finish(mut self, end: Time, failure: Result<()>) -> Result<FileReport> {
        let end = self.clock.state.read().map(end);
        // Closing it is the end of a file that has no place on disk.
        let kept = match self.start {
            Some(_) => self.writer.keep(true),
            None => Ok(None),
        };
        if let Ok(Some(kept)) = &kept {
            self.kept(kept.back.clone());
        }
        let path = self.plan.path();
        let fps = self.fps();
        let Some(start) = self.start else {
            self.writer.cancel();
            failure?;
            // Stopped before the take's first frame was due: the source
            // wasn't at fault.
            let epoch = self.plan.epoch.load(Ordering::SeqCst);
            if epoch != i64::MIN
                && end
                    <= self
                        .clock
                        .state
                        .read()
                        .map(Time::from_nanos(epoch))
                        .add_ticks(1, fps)
            {
                return Err(anyhow!(
                    "{}: the recording stopped before its first frame, so nothing was written",
                    path.display()
                ));
            }
            return Err(anyhow!(
                "{}: source {:?} delivered no frames, so nothing was written",
                path.display(),
                self.plan.source
            ));
        };
        // A timed take's planned end is not the end of a failed source.
        // Keep everything already accepted (including audio ahead of video),
        // but never stretch its last picture to a future scheduled stop.
        let video = self
            .recent
            .back()
            .map_or(start, |last| last.add_ticks(1, fps));
        let end = if failure.is_err() || end == Time::MAX {
            let audio = self
                .tracks
                .iter()
                .map(|t| start.add_ticks(t.written, SAMPLE_RATE))
                .max()
                .unwrap_or(start);
            end.min(video.max(audio))
        } else {
            end
        };
        // Never shorten past an already-accepted picture if `shared.end()` was
        // published retroactively from a slightly older clock sample.
        let end = file_end(start, end.max(video), fps);
        let trimmed = self.recent.iter().filter(|&&pts| pts >= end).count() as u64;
        self.frames = self.frames.saturating_sub(trimmed);
        // Source failure doesn't mean the writer failed. Finish its short
        // audio tail too, preserving the original failure if padding fails.
        let pad_result: Result<()> = (|| {
            for (i, track) in self.tracks.iter_mut().enumerate() {
                track.pad_to(&mut self.writer, i, start, end)?;
            }
            Ok(())
        })();
        let padded = failure.and(pad_result);
        let mut dropouts = self.lost_packets + self.tracks.iter().map(|t| t.dropouts).sum::<u64>();
        // A failed file isn't in the report, so its error says what it holds
        // and what it lost: every frame due up to the end that it lacks. A
        // writer that repaired its file after failing says what the movie
        // holds; the counters then describe that movie, not what was accepted.
        let raw_epoch = self.plan.epoch.load(Ordering::SeqCst);
        let (epoch, head) = if raw_epoch == i64::MIN {
            (start, 0)
        } else {
            let epoch = self.clock.state.read().map(Time::from_nanos(raw_epoch));
            // A program that began after its take also lost the slots before
            // its first picture (#150).
            (epoch, super::head_dropped(&self.plan, epoch, start))
        };
        let expected = end.ticks_since(start, fps).max(0) as u64 + head;
        let seconds = end.saturating_since(start).as_secs_f64();
        let finished = match self.writer.finish(end) {
            Ok(finished) => {
                kept.with_context(|| {
                    format!(
                        "{} was deleted while recording and couldn’t be put back",
                        path.display()
                    )
                })?;
                finished
            }
            Err(err) => {
                let repaired = err.downcast_ref::<RepairedFile>().cloned();
                if let Some(frames) = repaired.as_ref().and_then(|r| r.frames) {
                    self.frames = frames;
                    self.plan.frames.store(frames, Ordering::SeqCst);
                }
                let frames = self.frames;
                let dropped = expected.saturating_sub(frames);
                let holds = match &repaired {
                    Some(RepairedFile {
                        frames: Some(_), ..
                    }) => {
                        format!("the repaired movie holds {frames} of {expected} frames due")
                    }
                    _ => format!("{frames} of {expected} frames were accepted"),
                };
                return Err(err.context(format!(
                    "could not finish {} ({holds} over {seconds:.1} s, {dropped} dropped)",
                    path.display()
                )));
            }
        };
        self.frames = self.frames.saturating_sub(finished.lost_frames);
        self.plan.frames.store(self.frames, Ordering::SeqCst);
        dropouts += finished.lost_audio_tracks;
        let repeated = finished.repeated;
        let report = FileReport {
            path,
            take: self.plan.take,
            source: self.plan.source.clone(),
            audio: self.plan.audio.clone(),
            start_offset_seconds: start.saturating_since(epoch).as_secs_f64(),
            duration_seconds: end.saturating_since(start).as_secs_f64(),
            frames: self.frames + repeated,
            repeated_frames: repeated,
            dropped_frames: expected.saturating_sub(self.frames),
            audio_dropouts: dropouts,
            audio_stops: Vec::new(),
        };
        if let Err(error) = padded {
            *self.plan.failed_report.lock() = Some(report);
            return Err(error).with_context(|| {
                format!("recording {} stopped early", self.plan.spec.path.display())
            });
        }
        Ok(report)
    }

    /// Every audio track has reached `end` (rounded up to a frame
    /// boundary).
    fn audio_complete(&self, end: Time) -> bool {
        self.audio_complete_mapped(self.clock.state.read().map(end))
    }

    fn audio_complete_mapped(&self, end: Time) -> bool {
        let Some(start) = self.start else {
            return false;
        };
        let limit = file_end(start, end, self.fps()).ticks_since(start, SAMPLE_RATE);
        self.tracks.iter().all(|t| t.written as i64 >= limit)
    }
}

/// Where a file starting at `start` ends when its take ends at `end`: on
/// the next frame boundary, so its last frame lasts a whole frame.
///
/// `add_ticks` truncates to whole nanoseconds, so a boundary reached from a
/// start that is itself a tick after the epoch can land up to 1 ns before
/// the same boundary computed from the epoch. That is the same boundary, not
/// a take that ends just after one: without the allowance a program that
/// started late (on an epoch tick) would run one frame into the next take.
///
/// The bound rests on one premise: `start` and a split's `end` are both
/// whole ticks from the same epoch (pictures and splits are clocked on the
/// canvas's ticks; pause cuts map them exactly), so floor(a + b) − floor(a)
/// − floor(b) ≤ 1 ns. A stop at an arbitrary host time can therefore end the
/// file up to 1 ns before it: pictures are admitted against this boundary
/// (`video_mapped`), never against the raw end, and writers that recompute
/// the end from their start must round the same way.
pub(super) fn file_end(start: Time, end: Time, fps: u32) -> Time {
    if end == Time::MAX {
        return end;
    }
    let mut frames = end.ticks_since(start, fps).max(0) as u64;
    if start.add_ticks(frames, fps).as_nanos() + TICK_ROUNDING_NS < end.as_nanos() {
        frames += 1;
    }
    start.add_ticks(frames, fps)
}

/// The most two truncated `add_ticks` steps can fall short of one.
pub(super) const TICK_ROUNDING_NS: i64 = 1;

/// One audio track of a file, kept continuous and aligned with the video.
struct AudioTrack {
    channels: usize,
    timing: AudioTiming,
    /// Sample frames written since the file's start.
    written: u64,
    /// End of received audio, separate from clock-driven silence.
    received: u64,
    /// Missing continuous input, late sparse input and encoder refusals.
    dropouts: u64,
    /// Already counted capture holes, on the same pause-mapped clock as audio.
    marked_gaps: Vec<(Time, Time)>,
}

impl AudioTrack {
    fn append<W: FileWriter>(
        &mut self,
        writer: &mut W,
        track: usize,
        samples: &[f32],
        pts: Time,
        start: Time,
        end: Time,
    ) -> Result<()> {
        let frames = samples.len() / self.channels;
        let at = pts.ticks_since(start, SAMPLE_RATE);
        let limit = if end == Time::MAX {
            i64::MAX
        } else {
            end.ticks_since(start, SAMPLE_RATE).max(0)
        };
        // Audio from after the end (like the rest of a chunk that straddled
        // it) is left out; finishing pads up to the end if needed.
        if at >= limit {
            return Ok(());
        }
        let written = self.written as i64;
        // The first audio is placed exactly; after that, small timestamp
        // jitter is ignored to keep the track continuous.
        let tolerance = if written == 0 { 0 } else { AUDIO_JITTER };
        // Clock-driven padding must not hide an actual gap in a capture
        // or program track. Media/browser silence is expected instead.
        if !self.timing.sparse && self.received > 0 && at > self.received as i64 + tolerance {
            let covered = self.marked_gaps.iter().any(|&(from, until)| {
                from.ticks_since(start, SAMPLE_RATE) <= self.received as i64 + tolerance
                    && until.ticks_since(start, SAMPLE_RATE) >= at - tolerance
            });
            if !covered {
                self.dropouts += 1;
            }
        } else if at < written - tolerance
            && (at + frames as i64).min(written) > at.max(self.received as i64)
        {
            // Samples delivered after their silence was committed really were
            // lost; don't relabel those (or refused packets) as normal silence.
            self.dropouts += 1;
        }
        self.marked_gaps.retain(|&(_, until)| until > pts);
        let mut skip = 0;
        if at > written + tolerance {
            self.write_silence(writer, track, start, (at - written) as u64)?;
        } else if at < written - tolerance {
            skip = ((written - at) as usize).min(frames);
        }
        let take =
            ((frames - skip) as u64).min((limit as u64).saturating_sub(self.written)) as usize;
        if take > 0 {
            let ch = self.channels;
            let pts = start.add_ticks(self.written, SAMPLE_RATE);
            if !writer.append_audio(track, &samples[skip * ch..(skip + take) * ch], pts)? {
                self.dropouts += 1;
            }
            self.written += take as u64;
        }
        self.received = self.received.max(if take > 0 {
            self.written
        } else {
            (at + frames as i64).clamp(0, limit) as u64
        });
        Ok(())
    }

    /// Fill the track with silence up to `end`, so every track in the file
    /// lasts as long as the video.
    fn pad_to<W: FileWriter>(
        &mut self,
        writer: &mut W,
        track: usize,
        start: Time,
        end: Time,
    ) -> Result<()> {
        let target = end.ticks_since(start, SAMPLE_RATE).max(0) as u64;
        if target > self.written {
            self.write_silence(writer, track, start, target - self.written)?;
        }
        Ok(())
    }

    fn write_silence<W: FileWriter>(
        &mut self,
        writer: &mut W,
        track: usize,
        start: Time,
        frames: u64,
    ) -> Result<()> {
        let chunk = vec![0.0; AUDIO_CHUNK as usize * self.channels];
        let mut left = frames;
        while left > 0 {
            let n = left.min(AUDIO_CHUNK) as usize;
            let pts = start.add_ticks(self.written, SAMPLE_RATE);
            if !writer.append_audio(track, &chunk[..n * self.channels], pts)? {
                self.dropouts += 1;
            }
            self.written += n as u64;
            left -= n as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A writer that remembers how many audio frames it was given.
    #[derive(Default)]
    struct Count(u64);

    impl FileWriter for Count {
        type Frame = ();

        fn start(&mut self, _: Time) -> Result<()> {
            Ok(())
        }

        fn append_video(&mut self, _: &(), _: Time) -> Result<bool> {
            Ok(true)
        }

        fn append_audio(&mut self, _: usize, samples: &[f32], _: Time) -> Result<bool> {
            self.0 += samples.len() as u64;
            Ok(true)
        }

        fn finish(self, _: Time) -> Result<crate::Finished> {
            Ok(crate::Finished::default())
        }

        fn cancel(self) {}
    }

    /// A writer that, like the Windows one, refuses to end before a picture
    /// it accepted.
    #[derive(Default)]
    struct Strict {
        last: Option<Time>,
        refusing: bool,
    }

    impl FileWriter for Strict {
        type Frame = ();

        fn start(&mut self, _: Time) -> Result<()> {
            Ok(())
        }

        fn append_video(&mut self, _: &(), pts: Time) -> Result<bool> {
            if self.refusing {
                return Ok(false);
            }
            self.last = Some(pts);
            Ok(true)
        }

        fn append_audio(&mut self, _: usize, _: &[f32], _: Time) -> Result<bool> {
            Ok(true)
        }

        fn finish(self, end: Time) -> Result<crate::Finished> {
            if self.last.is_some_and(|last| end <= last) {
                return Err(anyhow!("video.end: must be after every accepted picture"));
            }
            Ok(crate::Finished::default())
        }

        fn cancel(self) {}
    }

    /// A 30 fps file of `kind` in a take starting at `epoch`, without audio.
    fn plan(kind: &'static str, epoch: Time) -> Arc<FilePlan> {
        use std::sync::atomic::AtomicBool;
        Arc::new(FilePlan {
            parts: Default::default(),
            recording: 1,
            take: 1,
            epoch: AtomicI64::new(epoch.as_nanos()),
            source: kind.to_string(),
            kind,
            start: AtomicI64::new(i64::MIN),
            frames: AtomicU64::new(0),
            newest: AtomicI64::new(i64::MIN),
            audio_dropouts: AtomicU64::new(0),
            hardware_accelerated: AtomicI64::new(-1),
            output_active: AtomicI64::new(-1),
            crash_safe: AtomicBool::new(false),
            committed: AtomicI64::new(-1),
            commit_requested: AtomicU64::new(0),
            commit_at: AtomicI64::new(i64::MIN),
            commit_done: AtomicU64::new(0),
            stopped: Default::default(),
            stalled: AtomicBool::new(false),
            failed_report: parking_lot::Mutex::new(None),
            encoder: parking_lot::Mutex::new(None),
            back: Default::default(),
            audio: Vec::new(),
            audio_timing: Vec::new(),
            spec: crate::WriterSpec {
                path: format!("/nonexistent/{kind}.mov").into(),
                container: Default::default(),
                video: crate::VideoTrackSpec {
                    width: 1280,
                    height: 720,
                    fps: 30,
                    encoder: Default::default(),
                },
                audio: Vec::new(),
                created: std::time::SystemTime::UNIX_EPOCH,
            },
        })
    }

    #[test]
    fn sustained_writer_refusals_stop_only_the_iso_and_one_acceptance_resets_the_timer() {
        let at = |seconds: i64| Time::from_nanos(seconds * 1_000_000_000);
        for kind in ["bars", "program"] {
            let clock = Arc::new(RecordingClock::new(at(10), [30].into_iter()));
            let mut file = OpenFile::new(Strict::default(), plan(kind, at(10)), clock);
            // One acceptance after five seconds, then a governor skip
            // between refusals ten seconds apart. Both reset the timer.
            for t in 10..=36 {
                file.writer.refusing = t != 10 && t != 16;
                file.video((t != 26).then_some(&()), at(t), Time::MAX)
                    .unwrap();
            }
            let result = file.video(Some(&()), at(37), Time::MAX);
            if kind == "bars" {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("stopped accepting")
                );
            } else {
                result.unwrap();
            }
            assert_eq!(file.frames, 2);
            assert_eq!(file.plan.stalled.load(Ordering::Relaxed), kind == "bars");
        }
    }

    #[test]
    fn iso_silence_excludes_pauses_skipped_ticks_and_a_backlogged_queue() {
        let at = |seconds: i64| Time::from_nanos(seconds * 1_000_000_000);
        let clock = Arc::new(RecordingClock::new(at(10), [30].into_iter()));
        let mut file = OpenFile::new(Strict::default(), plan("bars", at(10)), clock.clone());
        let demand = IsoDemand::default();
        file.video(Some(&()), at(10), Time::MAX).unwrap();
        clock.change(true, at(11), None).unwrap();
        assert!(!file.clock_stalled(at(25), at(25), &demand, None));
        clock.change(false, at(25), None).unwrap();
        // Admission can deliberately leave out every picture while the
        // program catches up. The ISO clock is still delivering ticks.
        for t in 26..=32 {
            file.video(None, at(t), Time::MAX).unwrap();
            assert!(!file.clock_stalled(at(t), at(t), &demand, None));
        }
        assert!(!file.clock_stalled(at(41), at(50), &demand, None));
        assert!(!file.clock_stalled(at(50), at(41), &demand, None));
        assert!(file.clock_stalled(at(42), at(42), &demand, None));

        // Full video queue, then audio overtakes the undeliverable tick.
        let (tx, _rx) = super::super::tap::recording::<()>(1);
        for _ in 0..super::super::QUEUE_DEPTH {
            tx.try_send(Packet::Skipped { pts: at(32) }).unwrap();
        }
        demand.deliver(
            &tx,
            Packet::Video {
                frame: (),
                pts: at(43),
                cover: 0,
            },
            at(43),
        );
        assert!(!file.clock_stalled(at(44), at(44), &demand, None));
        assert!(file.clock_stalled(at(53), at(53), &demand, None));

        // Resume into several audio packets. Only ten more seconds of
        // silence should retire the ISO.
        let mut previous = at(44);
        for t in 60..=70 {
            demand.writer_pass(&mut previous, at(t));
            assert_eq!(file.clock_stalled(at(t), at(t), &demand, None), t == 70);
        }

        // The conversion clock uses the same saved-time rule: one
        // governor skip breaks a run of empty draws, as does suspension.
        let mut empty_draws = IsoStallTimer::default();
        for t in 0..20 {
            assert!(!empty_draws.update((t != 9).then(|| at(t))));
        }
        assert!(!empty_draws.update(Some(at(40))));
        assert!(empty_draws.update(Some(at(50))));
    }

    #[test]
    fn reserve_part_after_a_closed_pause_uses_saved_pts_and_retracts_before_admission() {
        use isocast_protocol::manifest::RolloverState;
        use std::time::Duration;
        // Use a nonzero epoch and a take that starts after an earlier pause;
        // raw host epoch, raw host cut, or mapping the saved PTS twice are all wrong.
        let at = |seconds: i64| Time::from_nanos(seconds * 1_000_000_000);
        for outcome in ["commit", "first_write_error", "timeout", "stop"] {
            let clock = Arc::new(RecordingClock::new(at(10), [30].into_iter()));
            clock.change(true, at(11), None).unwrap();
            clock.change(false, at(13), None).unwrap();
            let epoch = at(14);
            let context = super::super::recovery::OutputRecovery {
                clock: clock.clone(),
                plan: plan("program", epoch),
            };
            context
                .plan
                .start
                .store(at(12).as_nanos(), Ordering::Release);
            clock.change(true, at(15), None).unwrap();
            clock.change(false, at(18), None).unwrap();
            let id = context.interrupted(at(14), at(19), "codec failed").unwrap();
            let ticket = context.attempt(id, at(19)).unwrap();
            let cut = clock.state.read().map(at(20));
            let mut pending = context
                .reserve_part(
                    ticket,
                    super::super::recovery::ReservedMovie {
                        path: "program.part002.mov".into(),
                        identity: "owned".into(),
                    },
                    cut,
                    at(20),
                    "native".into(),
                    None,
                )
                .unwrap();
            let (_, ack) = clock.recovery.part_commits.lock().pop().unwrap();
            assert_eq!(context.plan.parts.lock()[1].offset, 3.0);
            if outcome != "commit" {
                pending.refused_picture(cut.add_ticks(1, 30));
            }
            // Two whole seconds of PCM callbacks can come and go while the
            // coordinator still owns the sender. No callback waits for it.
            for ms in (0..2000).step_by(10) {
                assert!(
                    !pending
                        .poll_ack(2, at(20) + Duration::from_millis(ms), None)
                        .unwrap()
                );
            }
            let now = if outcome == "timeout" {
                ticket.deadline
            } else {
                ack.send(Ok(())).unwrap();
                at(22)
            };
            if outcome == "stop" {
                clock.recovery.stop_at(now);
            }
            let result = pending.poll_ack(2, now, None);
            if outcome == "commit" {
                assert!(result.as_ref().is_ok_and(|r| *r));
                pending.writing();
                drop(pending);
                context.resumed(ticket, cut, now, "native", false);
                context.prior_finish_failed(ticket, 1, "disk flush refused");
            } else if outcome == "first_write_error" {
                pending.writing();
                pending.retract_empty();
            } else {
                drop(pending);
            }
            let snapshot = clock.recovery.snapshot(&clock.state.read(), epoch, now);
            assert_eq!(snapshot.incidents.len(), 1); // no extra loss on a cancelled handoff or an immediate commit
            let r = snapshot.incidents[0].rollover.as_ref().unwrap();
            assert_eq!(r.take_offset_ns, 3_000_000_000);
            if outcome == "commit" {
                assert_eq!(r.state, RolloverState::Committed);
                assert_eq!(context.plan.output_active.load(Ordering::Acquire), 1);
                let parts = context.plan.parts.lock();
                assert!(
                    parts[0]
                        .finish_error
                        .as_ref()
                        .unwrap()
                        .contains("disk flush refused")
                );
                assert!(parts[1].finish_error.is_none());
                assert!(
                    snapshot.incidents[0]
                        .reason
                        .contains("part 1 finalization failed")
                );
            } else {
                assert_eq!(result.is_ok(), outcome == "first_write_error");
                assert_eq!(r.state, RolloverState::ReservedNoMedia);
                assert!(context.plan.parts.lock().is_empty()); // plain single-file manifest/Stop path
                if outcome == "timeout" {
                    assert!(ack.send(Ok(())).is_err());
                }
            }
        }
    }

    #[test]
    fn rollover_refusals_are_a_separate_interval_on_the_saved_picture_grid() {
        check_rollover_refusal_interval(false);
    }

    #[test]
    fn skipped_ticks_bound_both_ends_of_the_rollover_wait() {
        check_rollover_refusal_interval(true);
    }

    fn check_rollover_refusal_interval(skipped_edges: bool) {
        use super::super::recovery::{OutputRecovery, ReservedMovie};
        use isocast_protocol::manifest::VideoFaultKind;
        let epoch = Time::from_nanos(123_456_789);
        let at = |n| epoch.add_ticks(n, 30);
        let clock = Arc::new(RecordingClock::new(epoch, [30].into_iter()));
        let ctx = OutputRecovery {
            clock: clock.clone(),
            plan: plan("bars", epoch),
        };
        ctx.plan.start.store(epoch.as_nanos(), Ordering::Release);
        clock.change(true, at(15), None).unwrap();
        clock.change(false, at(45), None).unwrap();
        let id = ctx.interrupted(at(39), at(70), "codec failed").unwrap();
        let ticket = ctx.attempt(id, at(70)).unwrap();
        let mut part = ctx
            .reserve_part(
                ticket,
                ReservedMovie {
                    path: "bars.part002.mov".into(),
                    identity: "owned".into(),
                },
                at(41),
                at(71),
                "native".into(),
                None,
            )
            .unwrap();
        // 41 is the retained IDR. 42 was in the encoder FIFO already.
        if skipped_edges {
            assert!(!part.poll_ack(2, at(73), Some(at(43))).unwrap());
        }
        for slot in if skipped_edges { 44..66 } else { 43..67 } {
            part.refused_picture(at(slot));
        }
        let (_, reply) = clock.recovery.part_commits.lock().pop().unwrap();
        reply.send(Ok(())).unwrap();
        // The last skipped tick can be the very callback that consumes the ack.
        assert!(
            part.poll_ack(2, at(97), skipped_edges.then(|| at(66)))
                .unwrap()
        );
        part.writing();
        ctx.resumed(ticket, at(41), at(97), "native", false);
        part.committed();
        let snap = clock.recovery.snapshot(&clock.state.read(), epoch, at(120));
        let [codec, wait] = snap.incidents.as_slice() else {
            panic!("expected two disjoint intervals")
        };
        assert_eq!(
            (
                codec.first_lost_slot,
                codec.end_slot_exclusive,
                codec.lost_slots
            ),
            (39, 41, 2)
        );
        assert_eq!(
            (
                wait.first_lost_slot,
                wait.end_slot_exclusive,
                wait.lost_slots
            ),
            (43, 67, 24)
        );
        assert_eq!(wait.fault_kind, VideoFaultKind::RolloverAckWait);
        assert!(wait.rollover.is_none() && wait.attempts_started == 0);
        assert_ne!(
            ctx.interrupted(at(68), at(99), "new fault"),
            Some(wait.incident_id)
        );
    }

    #[test]
    fn an_output_recovers_at_the_idr_pts_not_at_native_delivery_time() {
        let epoch = Time::from_nanos(0);
        let at = |n| epoch.add_ticks(n, 30);
        let clock = Arc::new(RecordingClock::new(epoch, [30].into_iter()));
        let context = super::super::recovery::OutputRecovery {
            clock: clock.clone(),
            plan: plan("bars", epoch),
        };
        clock.change(true, at(20), None).unwrap();
        clock.change(false, at(50), None).unwrap();
        let id = context
            .interrupted(at(31), at(63), "submit failed")
            .unwrap();
        let old = context.attempt(id, at(64)).unwrap();
        context.failed_attempt(old, at(65));
        let new = context.attempt(id, at(80)).unwrap();
        assert!(!context.can_resume(old, at(51), at(84)));
        assert!(!context.can_resume(new, at(29), at(84)));
        assert!(context.can_resume(new, at(51), at(84)));
        context.resumed(new, at(51), at(84), "native", true);
        let snapshot = clock.recovery.snapshot(&clock.state.read(), epoch, at(95));
        let [e] = snapshot.incidents.as_slice() else {
            panic!("expected one incident")
        };
        assert_eq!(
            (
                e.first_lost_slot,
                e.end_slot_exclusive,
                e.lost_slots,
                e.attempts_started
            ),
            (31, 51, 20, 2)
        );
        assert_eq!(
            e.state,
            isocast_protocol::manifest::VideoRecoveryState::Resumed
        );
        assert_eq!(context.plan.output_active.load(Ordering::Acquire), 1);
    }

    /// #149 review: a stop at a host time in (B, B + 1 ns], B a picture's
    /// tick, ends the file at B. That picture is refused when it arrives,
    /// not accepted and then cut off where a strict writer can't drop it.
    #[test]
    fn a_stop_just_past_a_picture_refuses_that_picture() {
        let epoch = Time::from_nanos(1_271_969_827_375);
        for late in [0, 4] {
            let start = epoch.add_ticks(late, 30);
            let clock = Arc::new(RecordingClock::new(epoch, [30].into_iter()));
            let mut file = OpenFile::new(Strict::default(), plan("program", epoch), clock);
            let boundary = file_end(start, epoch.add_ticks(60, 30), 30);
            let stop = boundary + std::time::Duration::from_nanos(1);
            for tick in late..=60 {
                file.video(Some(&()), epoch.add_ticks(tick, 30), stop)
                    .unwrap();
            }
            let report = file
                .finish(stop, Ok(()))
                .expect("the writer holds nothing past its end");
            assert_eq!(
                (report.frames, report.dropped_frames),
                // A late program's skipped head counts as dropped (#150).
                (60 - late, late),
                "{late} late"
            );
            assert!((report.duration_seconds - (60 - late) as f64 / 30.0).abs() < 1e-6);
        }
    }

    const CHUNK: usize = 480;

    #[test]
    fn a_capture_gap_counts_once_on_its_own_track() {
        for (markers, next, expected) in [
            (vec![(0, 480, 960)], 480, 1),   // marker alone
            (vec![], 960, 1),                // unmarked PTS jump
            (vec![(0, 480, 960)], 960, 1),   // both describe the same hole
            (vec![(1, 480, 960)], 960, 2),   // other track's marker
            (vec![(0, 1440, 1920)], 960, 2), // same track, unrelated marker
        ] {
            let mut plan = plan("camera", ZERO);
            let p = Arc::get_mut(&mut plan).unwrap();
            for id in ["mic", "desktop"] {
                p.audio.push(id.into());
                p.audio_timing.push(AudioTiming::new(None));
                p.spec.audio.push(crate::AudioTrackSpec { channels: 1 });
            }
            let clock = Arc::new(RecordingClock::new(ZERO, [30].into_iter()));
            let mut file = OpenFile::new(Count::default(), plan, clock);
            let end = at(3200);
            let samples = Arc::from([0.1; CHUNK]);
            file.audio(0, &samples, ZERO, end).unwrap();
            for &(track, from, until) in &markers {
                file.source_gap(track, at(from), at(until));
            }
            file.audio(0, &samples, at(next), end).unwrap();
            // Audio and markers can already be queued before the first picture.
            file.video(Some(&()), ZERO, end).unwrap();
            let report = file.finish(end, Ok(())).unwrap();
            assert_eq!(report.audio_dropouts, expected, "{markers:?}, {next}");
        }
    }

    #[test]
    fn program_padding_accounts_for_the_mixers_delivery_delay() {
        let mut plan = plan("program", ZERO);
        let p = Arc::get_mut(&mut plan).unwrap();
        p.audio.push("program".into());
        p.audio_timing.push(AudioTiming::new(None));
        p.spec.audio.push(crate::AudioTrackSpec { channels: 2 });
        let clock = Arc::new(RecordingClock::new(ZERO, [30].into_iter()));
        let mut file = OpenFile::new(Count::default(), plan, clock);
        let end = ZERO.add_ticks(30, 30);
        file.video(Some(&()), ZERO, end).unwrap();
        // At 600 ms the first block, due after mixing, is only 390 ms
        // late. Committing silence now would irreversibly lose it.
        file.video(Some(&()), ZERO.add_ticks(18, 30), end).unwrap();
        let samples: Arc<[f32]> = vec![0.25; 960].into();
        file.audio(0, &samples, ZERO, end).unwrap();
        assert_eq!(file.writer.0, 960);
        assert_eq!(file.tracks[0].dropouts, 0);
        // A genuinely late block still loses to bounded padding and counts.
        file.video(Some(&()), ZERO.add_ticks(24, 30), end).unwrap();
        file.audio(0, &samples, at(480), end).unwrap();
        assert_eq!(file.finish(end, Ok(())).unwrap().audio_dropouts, 1);
    }

    #[test]
    fn explicit_loss_counts_on_sparse_and_mixed_files_only_inside_the_take() {
        use super::super::engine::Routes;
        use isocast_protocol::{Setup, Transition};
        use std::sync::mpsc::sync_channel;
        use std::time::Duration;
        let at_ms = |ms| ZERO + Duration::from_millis(ms);
        let epoch = at_ms(20);
        let web = Arc::<Routes<()>>::default();
        let program = Arc::<super::super::mix::ProgramAudio<()>>::default();
        let (tx, _rx) = sync_channel(1);
        let setup = Setup::from_json(
            r#"{
                "version": 1, "name": "t", "canvas": {"width": 64, "height": 64, "fps": 30},
                "sources": [{"id": "web", "kind": "browser", "file": "page.html", "control_audio": true,
                             "audio": {"follow_scene": true}}],
                "scenes": [{"id": "blank"}, {"id": "show", "items": [
                    {"source": "web", "rect": {"x": 0, "y": 0, "width": 64, "height": 64}}
                ]}],
                "recording": {"folder": ".", "program": {"encoder": {"codec": "hevc"}, "audio": ["web"]}}
            }"#,
        )
        .unwrap();
        assert_eq!(setup.validate(), Vec::new());
        let control = Arc::new(super::super::SessionControl::default());
        control.set_audio(&setup);
        control
            .switch_scene(ZERO, "blank".into(), Transition::default())
            .unwrap();
        // After 600 ms of queued packets, a 150 ms loss starts on the
        // fade's zero sample. Both program and ISO must count it.
        control
            .switch_scene(at_ms(620), "show".into(), Transition::fade(300))
            .unwrap();
        // Then the source is off air except for 805..810 ms, entirely
        // inside a later loss whose first and last blocks are silent.
        for (ms, scene) in [(770, "blank"), (805, "show"), (810, "blank")] {
            control
                .switch_scene(at_ms(ms), scene.into(), Transition::default())
                .unwrap();
        }
        program.publish(&setup, control.clone(), Vec::new(), ZERO);
        web.add_mix_input(tx, 0, true, "web", control, program.clone());
        let mut files = Vec::new();
        for (kind, route) in [("browser", &web), ("program", &program.routes)] {
            let mut plan = plan(kind, epoch);
            let p = Arc::get_mut(&mut plan).unwrap();
            p.audio.push(kind.into());
            p.audio_timing.push(AudioTiming {
                sparse: kind == "browser",
                ..AudioTiming::new(None)
            });
            p.spec.audio.push(crate::AudioTrackSpec { channels: 2 });
            let (tx, rx) = super::super::tap::recording(1);
            let pictures = Routes::default();
            pictures.add(tx.clone(), 0, epoch, None);
            route.add_file_audio(tx, 0, epoch, None, Arc::default(), &plan);
            // Hold the writer for 600 ms at 30 fps. Its 18 pictures and
            // 60 audio blocks must leave room for the loss markers.
            let samples: Arc<[f32]> = vec![0.25; 960].into();
            for i in 0..60 {
                if i * 3 % 10 < 3 {
                    pictures.video(&(), epoch.add_ticks(i * 3 / 10, 30), None);
                }
                route.audio(&samples, epoch.add_ticks(i, 100), None);
            }
            let clock = Arc::new(RecordingClock::new(epoch, [30].into_iter()));
            files.push((OpenFile::new(Count::default(), plan, clock), rx));
        }
        for (from, until) in [(10, 20), (620, 770), (770, 785), (785, 820)] {
            web.source_gap(at_ms(until), Duration::from_millis(until - from));
        }
        for (mut file, rx) in files {
            let end = epoch.add_ticks(24, 30);
            let mut audio = 0;
            let mut losses = Vec::new();
            while let Ok(packet) = rx.recv_timeout(Duration::ZERO) {
                match packet {
                    Packet::AudioGap { track, from, until } => {
                        losses.push(until.ticks_since(ZERO, 1000));
                        file.source_gap(track, from, until);
                    }
                    Packet::Audio {
                        track,
                        samples,
                        pts,
                        ..
                    } => {
                        file.audio(track, &samples, pts, end).unwrap();
                        audio += 1;
                    }
                    Packet::Video { frame, pts, .. } => file.video(Some(&frame), pts, end).unwrap(),
                    Packet::Skipped { .. } => panic!("no skipped pictures"),
                }
            }
            assert_eq!((file.frames, audio), (18, 60));
            if file.tracks[0].timing.sparse {
                assert_eq!(losses, [770, 785, 820]);
            } else {
                assert_eq!(losses, [770, 820]);
            }
            assert_eq!(
                file.finish(end, Ok(())).unwrap().audio_dropouts,
                losses.len() as u64
            );
        }
    }
    const ZERO: Time = Time::from_nanos(0);

    fn at(sample: u64) -> Time {
        ZERO.add_ticks(sample, SAMPLE_RATE)
    }

    /// Mono chunks appended at `starts` (in samples) to a track ending at
    /// `end`: the samples written and the dropouts counted.
    fn track(starts: &[u64], end: Time) -> (u64, u64) {
        let mut writer = Count::default();
        let mut track = AudioTrack {
            channels: 1,
            timing: AudioTiming::new(None),
            written: 0,
            received: 0,
            dropouts: 0,
            marked_gaps: Vec::new(),
        };
        for &start in starts {
            track
                .append(&mut writer, 0, &[0.1; CHUNK], at(start), ZERO, end)
                .unwrap();
        }
        assert_eq!(writer.0, track.written);
        (track.written, track.dropouts)
    }

    #[test]
    fn contiguous_and_slightly_jittery_audio_is_kept_as_is() {
        assert_eq!(track(&[0, 480, 960], Time::MAX), (1440, 0));
        // 1 ms late is within the jitter allowance.
        assert_eq!(track(&[0, 480 + 48], Time::MAX), (960, 0));
    }

    #[test]
    fn gaps_become_silence_and_overlaps_are_trimmed() {
        assert_eq!(track(&[0, 960], Time::MAX), (1440, 1));
        assert_eq!(track(&[0, 280], Time::MAX), (760, 0));
    }

    #[test]
    fn nothing_is_written_past_the_end() {
        let end = at(600);
        assert_eq!(track(&[0, 480], end), (600, 0));
        // A chunk after a gap beyond the end adds no silence past it.
        assert_eq!(track(&[0, 960], end), (480, 0));
    }

    #[test]
    fn file_ends_fall_on_frame_boundaries() {
        let start = at(0);
        assert_eq!(
            file_end(start, ZERO.add_ticks(10, 60), 60),
            ZERO.add_ticks(10, 60)
        );
        let end = file_end(
            start,
            ZERO.add_ticks(10, 60) + std::time::Duration::from_micros(1),
            60,
        );
        assert_eq!(end, ZERO.add_ticks(11, 60));
    }

    /// #150: a file whose first picture came 4 ticks into a 60-tick take.
    fn late_by_four(kind: &'static str) -> FileReport {
        let epoch = Time::from_nanos(1_271_969_827_375);
        let plan = plan(kind, epoch);
        let clock = Arc::new(RecordingClock::new(epoch, [30].into_iter()));
        let mut file = OpenFile::new(Count::default(), plan, clock);
        let end = epoch.add_ticks(60, 30);
        for tick in 4..60 {
            file.video(Some(&()), epoch.add_ticks(tick, 30), end)
                .unwrap();
        }
        file.finish(end, Ok(())).unwrap()
    }

    #[test]
    fn a_late_programs_skipped_head_counts_as_dropped() {
        let report = late_by_four(isocast_protocol::PROGRAM);
        assert_eq!((report.frames, report.repeated_frames), (56, 0));
        assert_eq!(report.dropped_frames, 4);
        assert!((report.start_offset_seconds - 4.0 / 30.0).abs() < 1e-6);
        assert!((report.duration_seconds - 56.0 / 30.0).abs() < 1e-6);
    }

    /// QA on #151: a 30 fps extra canvas ticks on the engine's 30 fps grid
    /// while the take's epoch is a 60 fps tick of the main canvas. On an odd
    /// one its first picture comes half a slot late, with nothing lost.
    #[test]
    fn only_whole_slots_before_the_first_picture_are_dropped() {
        let engine = Time::from_nanos(1_271_969_827_375);
        // A take on an odd 60 fps tick; the 30 fps canvas's ticks fall
        // half a slot after it.
        let odd = engine.add_ticks(61, 60);
        let program = plan(isocast_protocol::PROGRAM, odd);
        let head = |start| super::super::head_dropped(&program, odd, start);
        assert_eq!(head(odd), 0, "on time");
        assert_eq!(head(engine.add_ticks(31, 30)), 0, "half a slot late");
        assert_eq!(
            head(engine.add_ticks(33, 30)),
            2,
            "two and a half slots late"
        );
        // On the canvas's own grid, every slot before the picture counts.
        let program = plan(isocast_protocol::PROGRAM, engine);
        assert_eq!(
            super::super::head_dropped(&program, engine, engine.add_ticks(4, 30)),
            4
        );
    }

    #[test]
    fn a_late_start_after_a_pause_keeps_live_and_saved_timing_in_sync() {
        use super::super::{STALL_AFTER, live_status};
        use std::time::Duration;

        let shared = Shared {
            epoch: Time::from_nanos(1_271_969_827_375),
            end: AtomicI64::new(i64::MAX),
        };
        let at = |seconds| shared.epoch.add_ticks(seconds, 1);
        // Split after a two-second pause. The first picture is 4½ slots
        // into this take, as on a 30 fps canvas with a 60 fps main grid.
        let epoch = at(4);
        let first = epoch + Duration::from_millis(150);
        let end = first.add_ticks(30, 30);
        for (kind, expected) in [(isocast_protocol::PROGRAM, 4), ("camera", 0)] {
            let clock = Arc::new(RecordingClock::new(shared.epoch, [30].into_iter()));
            clock.change(true, at(1), None).unwrap();
            clock.change(false, at(3), None).unwrap();
            let plans = [plan(kind, epoch)];
            let mut file = OpenFile::new(Count::default(), plans[0].clone(), clock.clone());
            let drops =
                |now| live_status(&plans, vec![], &shared, now, &clock).files[0].dropped_frames;
            assert_eq!(drops(first + STALL_AFTER), expected);
            for i in 0..30 {
                file.video(Some(&()), first.add_ticks(i, 30), end).unwrap();
            }
            assert_eq!(drops(end), expected);
            // One second committed from the file's start, not the take's.
            plans[0].committed.store(1_000_000_000, Ordering::Relaxed);
            assert_eq!(plans[0].recoverable(epoch, &clock.state.read()), Some(1.15));
            let report = file.finish(end, Ok(())).unwrap();
            assert_eq!(report.start_offset_seconds, 0.15);
            assert_eq!(report.dropped_frames, expected);
        }
    }

    #[test]
    fn a_late_iso_keeps_its_start_offset_without_drops() {
        let report = late_by_four("media");
        assert_eq!((report.frames, report.dropped_frames), (56, 0));
        assert!((report.start_offset_seconds - 4.0 / 30.0).abs() < 1e-6);
    }

    /// CI run 40161187404: a 30 fps program that began 4 ticks into a take
    /// split exactly 2 s after its epoch ended 61 ticks after the epoch, its
    /// last picture a repeat lying in the next take. It ends on the split.
    #[test]
    fn a_late_file_ends_on_its_takes_boundary() {
        let epoch = Time::from_nanos(1_271_969_827_375);
        let split = epoch.add_ticks(60, 30);
        assert_eq!(split.as_nanos() - epoch.as_nanos(), 2_000_000_000);
        for late in 0..30 {
            let start = epoch.add_ticks(late, 30);
            let end = file_end(start, split, 30);
            assert_eq!(end.ticks_since(start, 30), 60 - late as i64, "{late} late");
            assert!(
                end <= split && split.as_nanos() - end.as_nanos() <= 1,
                "{late} late"
            );
        }
        // Every rate the engine records, from any epoch tick.
        for fps in [24, 25, 30, 48, 50, 60, 120] {
            for late in 0..fps as u64 {
                let start = epoch.add_ticks(late, fps);
                let split = epoch.add_ticks(3 * fps as u64, fps);
                assert_eq!(
                    file_end(start, split, fps).ticks_since(start, fps),
                    3 * fps as i64 - late as i64,
                    "{late} late at {fps}"
                );
            }
        }
        // Take 2 of a split: its epoch is the split, itself a tick of take
        // 1's epoch; a file starting late in it ends on take 2's next split.
        let second = epoch.add_ticks(60, 30);
        for late in 0..30 {
            let start = second.add_ticks(late, 30);
            let end = file_end(start, second.add_ticks(45, 30), 30);
            assert_eq!(
                end.ticks_since(start, 30),
                45 - late as i64,
                "take 2, {late} late"
            );
        }
        // An end a microsecond past a boundary still completes its frame.
        assert_eq!(
            file_end(epoch, split + std::time::Duration::from_micros(1), 30),
            epoch.add_ticks(61, 30)
        );
    }

    #[test]
    fn refused_first_picture_keeps_iso_demand_until_one_is_accepted() {
        let epoch = Time::from_nanos(1_000_000_000);
        let clock = Arc::new(RecordingClock::new(epoch, std::iter::once(30)));
        let mut file = OpenFile::new(
            Strict {
                last: None,
                refusing: true,
            },
            plan("bars", epoch),
            clock,
        );
        assert_eq!(file.demand_from(None), i64::MIN);
        file.video(Some(&()), epoch, Time::MAX).unwrap();
        assert!(file.start.is_some());
        assert_eq!(file.frames, 0);
        assert_eq!(file.demand_from(None), i64::MIN);

        file.writer.refusing = false;
        file.video(Some(&()), epoch.add_ticks(1, 30), Time::MAX)
            .unwrap();
        assert_eq!(file.frames, 1);
        assert_eq!(file.demand_from(None), i64::MAX);
        let split = epoch.add_ticks(30, 30);
        assert_eq!(file.demand_from(Some(split)), split.as_nanos());
    }

    #[test]
    fn retroactive_end_clamps_and_finish_preserves_root_failure() {
        #[derive(Default)]
        struct Probe {
            last: Option<Time>,
            lost: u64,
            fail_audio: bool,
        }
        impl FileWriter for Probe {
            type Frame = ();
            fn start(&mut self, _: Time) -> Result<()> {
                Ok(())
            }
            fn append_video(&mut self, _: &(), pts: Time) -> Result<bool> {
                self.last = Some(pts);
                Ok(true)
            }
            fn append_audio(&mut self, _: usize, _: &[f32], _: Time) -> Result<bool> {
                if self.fail_audio {
                    return Err(anyhow!("pad error"));
                }
                Ok(true)
            }
            fn lost_frames(&mut self) -> u64 {
                std::mem::take(&mut self.lost)
            }
            fn finish(self, end: Time) -> Result<crate::Finished> {
                if self.last.is_some_and(|last| end <= last) {
                    return Err(anyhow!("video.end: would shorten last accepted picture"));
                }
                Ok(crate::Finished::default())
            }
            fn cancel(self) {}
        }

        let sec = |s: i64| Time::from_nanos(s * 1_000_000_000);
        let clock = Arc::new(RecordingClock::new(sec(10), [30].into_iter()));
        let p = plan("program", sec(10));
        p.epoch.store(i64::MIN, Ordering::SeqCst);
        let mut file = OpenFile::new(
            Probe {
                lost: 1,
                ..Default::default()
            },
            p,
            clock.clone(),
        );
        file.video(Some(&()), sec(10), Time::MAX).unwrap();
        let report = file.finish(sec(9), Ok(())).expect("clamped past last");
        assert_eq!(report.frames, 0);
        assert_eq!(report.start_offset_seconds, 0.0);

        let mut p = plan("bars", sec(10));
        let inner = Arc::get_mut(&mut p).unwrap();
        inner.audio.push("mic".into());
        inner.audio_timing.push(AudioTiming::new(None));
        inner.spec.audio.push(crate::AudioTrackSpec { channels: 1 });
        let mut file = OpenFile::new(
            Probe {
                fail_audio: true,
                ..Default::default()
            },
            p,
            clock,
        );
        file.video(Some(&()), sec(10), Time::MAX).unwrap();
        let err = file
            .finish(sec(11), Err(anyhow!("orig failure")))
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("orig failure"), "{msg}");
        assert!(!msg.contains("pad error"), "{msg}");
    }

    #[test]
    fn idle_program_writer_polls_device_and_tap_guards_retain() {
        use std::sync::mpsc::TrySendError;

        struct PollWriter(Arc<AtomicU64>);
        impl FileWriter for PollWriter {
            type Frame = ();
            fn start(&mut self, _: Time) -> Result<()> {
                Ok(())
            }
            fn append_video(&mut self, _: &(), _: Time) -> Result<bool> {
                Ok(true)
            }
            fn append_audio(&mut self, _: usize, _: &[f32], _: Time) -> Result<bool> {
                Ok(true)
            }
            fn poll_device(&mut self) -> Result<()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn finish(self, _: Time) -> Result<crate::Finished> {
                Ok(crate::Finished::default())
            }
            fn cancel(self) {}
        }

        let epoch = Time::from_nanos(0);
        let polls = Arc::new(AtomicU64::new(0));
        let (tx, rx) = super::super::tap::recording::<()>(0);
        let (_split_tx, split_rx) = split_channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (_fault_tx, fault_rx) = std::sync::mpsc::channel();
        let shared = Shared {
            epoch,
            end: AtomicI64::new(Time::MAX.as_nanos()),
        };
        let clock = Arc::new(RecordingClock::new(epoch, [30].into_iter()));
        let handle = {
            let polls = polls.clone();
            thread::spawn(move || {
                write_files(
                    PollWriter(polls),
                    plan("program", epoch),
                    0,
                    rx,
                    split_rx,
                    done_tx,
                    &shared,
                    clock,
                    Arc::new(AtomicU64::new(0)),
                    None,
                    Arc::new(IsoDemand::default()),
                    || epoch,
                    fault_rx,
                    |_| {},
                    |_| {},
                );
            })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while polls.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "never polled idle program writer"
            );
            thread::sleep(std::time::Duration::from_millis(10));
        }
        drop(tx);
        handle.join().unwrap();
        assert!(done_rx.recv().is_ok());

        fn never_retain(_: &(), _: crate::FrameUse) -> Option<()> {
            panic!("retain must not run on a full or disconnected tap");
        }
        let (tx, rx) = super::super::tap::recording::<()>(0);
        for _ in 0..super::super::QUEUE_DEPTH {
            tx.try_send(Packet::Skipped { pts: epoch }).unwrap();
        }
        let out = super::super::tap::Output::from(tx);
        assert!(matches!(
            out.video(&(), epoch, 0, never_retain),
            Err(TrySendError::Full(_))
        ));
        drop(rx);
        assert!(matches!(
            out.video(&(), epoch, 0, never_retain),
            Err(TrySendError::Disconnected(_))
        ));
    }
}
