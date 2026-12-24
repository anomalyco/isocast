//! The queue between the encoders and the connection, and what it drops
//! when the connection can't keep up.
//!
//! Sending must never fall far behind live: once the queue spans more than
//! [`DROP_AFTER`], every queued video frame that isn't a keyframe is
//! dropped, and so is new video until the next keyframe (H.264 frames
//! reference the ones before them, so nothing in between would decode).
//! Keyframes and audio stay. If even those pile up past [`HARD_LIMIT`], the
//! oldest go.
//!
//! Nothing is due before the first connection's keyframe. After that, a
//! lost connection discards video and audio until the next keyframe.
//! The outage accounts for both.
//!
//! When the program is covered, what is queued is what the cover hides: it
//! was drawn and never sent, so it never is. Video starts again at a
//! keyframe of the first covered frame, so nothing of the picture before is
//! left in it either; viewers keep the last picture sent for that moment.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use crate::Time;
use crate::cover::Cover;

/// How far behind sending may fall before video is dropped.
pub(crate) const DROP_AFTER: Duration = Duration::from_millis(1000);
/// How much the queue may hold at all, keyframes and audio included.
const HARD_LIMIT: Duration = Duration::from_secs(5);
/// Hard memory ceiling on queued encoded payloads, regardless of time span.
const MAX_QUEUE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    Video { keyframe: bool },
    Audio,
}

/// Paired raw AAC for Twitch track 1 on an audio frame.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum VodAudio {
    /// No archive mix was produced for this frame (video, or audio mixed
    /// before a Twitch VOD subscriber joined).
    #[default]
    NotReady,
    /// Encoded archive AAC paired with [`Media::data`].
    Frame(Arc<[u8]>),
    /// The archive AAC encoder failed to start or encode this frame.
    Failed,
}

/// One encoded frame, ready to send.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Media {
    /// Generation sampled before drawing or mixing, never at dequeue.
    pub cover: u64,
    /// Its decode time on the master clock.
    pub ts: Time,
    pub kind: Kind,
    /// H.264 NAL units with 4-byte lengths, or one raw AAC frame.
    pub data: Vec<u8>,
    /// Raw AAC for Twitch track 1, paired with the live frame.
    pub vod: VodAudio,
    /// For a keyframe, the AVC decoder configuration record it needs.
    pub config: Option<Arc<Vec<u8>>>,
}

impl Media {
    fn is_inter_frame(&self) -> bool {
        self.kind == Kind::Video { keyframe: false }
    }

    fn is_video(&self) -> bool {
        matches!(self.kind, Kind::Video { .. })
    }

    fn bytes(&self) -> usize {
        let vod = match &self.vod {
            VodAudio::Frame(bytes) => bytes.len(),
            VodAudio::NotReady | VodAudio::Failed => 0,
        };
        self.data.len().saturating_add(vod)
    }
}

#[derive(Debug, Default)]
enum Gate {
    /// Other destinations can request keyframes on the shared encoder
    /// while this one has no connection. Ignore those requests.
    #[default]
    Disconnected,
    Waiting,
    /// A keyframe already in the encoder when we connected can't start us.
    From(Time),
    Open,
}

#[derive(Debug, Default)]
pub(crate) struct SendQueue {
    items: VecDeque<Media>,
    /// Total payload bytes across `items`.
    bytes: usize,
    /// Drop video until the next keyframe.
    skip_video: bool,
    gate: Gate,
    /// The newest video queued was a keyframe.
    keyframe_last: bool,
    /// A connection has started sending (its first keyframe was queued).
    has_started: bool,
    /// Video frames dropped so far.
    pub(crate) dropped_frames: u64,
    pub(crate) outage_frames: u64,
    pub(crate) audio_dropouts: u64,
    /// The worst congestion since it was last taken.
    peak: f64,
    cover: Option<Arc<Cover>>,
    /// `Cover::times` when what was queued was last thrown away.
    covers: u64,
    hidden: bool,
    /// Video frames never sent because the program was covered.
    pub(crate) hidden_frames: u64,
}

impl SendQueue {
    pub(crate) fn covered_by(cover: Arc<Cover>) -> Self {
        Self {
            covers: cover.times(),
            // Joining while covered: a frame from just before could still
            // be in the shared encoder.
            hidden: cover.is_on(),
            cover: Some(cover),
            ..Self::default()
        }
    }

    /// Throw away what a cover turned on since the last call hides.
    fn follow_cover(&mut self) {
        let Some(cover) = &self.cover else {
            return;
        };
        let times = cover.times();
        if times == self.covers {
            return;
        }
        self.covers = times;
        self.hidden = true;
        self.hidden_frames += self.items.iter().filter(|item| item.is_video()).count() as u64;
        self.items.clear();
        self.bytes = 0;
        self.skip_video = false;
        self.keyframe_last = false;
    }

    /// An old frame can still arrive from the encoder or interleaver.
    /// Only a keyframe drawn in this generation can reopen the gate.
    fn hides(&mut self, item: &Media) -> bool {
        if item.cover == self.covers {
            match item.kind {
                Kind::Audio => return false,
                Kind::Video { keyframe: true } => self.hidden = false,
                Kind::Video { .. } => {}
            }
            if !self.hidden {
                return false;
            }
        }
        self.hidden_frames += u64::from(item.is_video());
        true
    }

    pub(crate) fn push(&mut self, item: &Media) {
        self.follow_cover();
        if self.hides(item) {
            return;
        }
        if !matches!(self.gate, Gate::Open) {
            let started = matches!(self.gate, Gate::From(start) if item.ts >= start);
            match item.kind {
                Kind::Video { keyframe: true } if started => {
                    self.gate = Gate::Open;
                    self.has_started = true;
                }
                Kind::Video { .. } => {
                    if self.has_started {
                        self.outage_frames += 1;
                    }
                    return;
                }
                // Until the new keyframe, sound is missing for the same
                // interval as video. The outage already accounts for it.
                Kind::Audio => return,
            }
        }
        if let Kind::Video { keyframe } = item.kind {
            if self.skip_video && !keyframe {
                self.dropped(1);
                return;
            }
            self.skip_video &= !keyframe;
            self.keyframe_last = keyframe;
        }
        self.bytes += item.bytes();
        self.items.push_back(item.clone());
        // Sample before shedding so drops never collapse reported congestion.
        self.peak = self.peak.max(self.congestion());
        if self.span() > DROP_AFTER || self.bytes > MAX_QUEUE_BYTES {
            self.peak = 1.0;
            let before = self.items.len();
            let mut removed = 0usize;
            self.items.retain(|item| {
                if item.is_inter_frame() {
                    removed += item.bytes();
                    false
                } else {
                    true
                }
            });
            self.bytes -= removed;
            self.dropped((before - self.items.len()) as u64);
            // Frames after the newest keyframe queued still decode.
            self.skip_video = !self.keyframe_last;
        }
        let mut evicted_video = false;
        while self.span() > HARD_LIMIT || self.bytes > MAX_QUEUE_BYTES {
            let oldest = self.items.pop_front().expect("a limit needs items");
            self.bytes -= oldest.bytes();
            if oldest.is_video() {
                self.dropped(1);
                evicted_video = true;
            } else {
                self.audio_dropouts += 1;
            }
        }
        if evicted_video && !self.items.iter().any(Media::is_video) {
            // Every queued keyframe was evicted unsent; skip P-frames until
            // a fresh keyframe arrives so none is sent orphaned.
            self.skip_video = true;
            self.keyframe_last = false;
        }
    }

    pub(crate) fn pop(&mut self) -> Option<Media> {
        self.follow_cover();
        let item = self.items.pop_front()?;
        self.bytes -= item.bytes();
        Some(item)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The time between the oldest and newest frames queued.
    fn span(&self) -> Duration {
        match (self.items.front(), self.items.back()) {
            (Some(first), Some(last)) => last.ts.saturating_since(first.ts),
            _ => Duration::ZERO,
        }
    }

    /// How close sending is to dropping video: 0 to 1.
    pub(crate) fn congestion(&self) -> f64 {
        (self.span().as_secs_f64() / DROP_AFTER.as_secs_f64()).min(1.0)
    }

    /// The worst congestion since the last call.
    pub(crate) fn take_peak(&mut self) -> f64 {
        let now = self.congestion();
        std::mem::replace(&mut self.peak, now)
    }

    /// Drop queued media without erasing the final counters on failure.
    pub(crate) fn clear(&mut self) {
        self.items.clear();
        self.bytes = 0;
        self.gate = Gate::Disconnected;
        self.skip_video = false;
        self.keyframe_last = false;
        self.peak = 0.0;
    }

    /// A new connection can't use anything from the old one.
    pub(crate) fn disconnect(&mut self) {
        let video = self.items.iter().filter(|item| item.is_video()).count();
        self.outage_frames += video as u64;
        self.clear();
    }

    /// Start the new connection with a fresh keyframe.
    pub(crate) fn restart(&mut self) {
        self.disconnect();
        self.gate = Gate::Waiting;
    }

    /// The new connection's first keyframe was asked of the frame at `ts`:
    /// it starts at the first keyframe from then on.
    pub(crate) fn start_at(&mut self, ts: Time, cover: u64) {
        self.follow_cover();
        if cover == self.covers && matches!(self.gate, Gate::Waiting) {
            self.gate = Gate::From(ts);
        }
    }

    /// Count `frames` video frames as dropped, once sending has started.
    pub(crate) fn dropped(&mut self, frames: u64) {
        if self.has_started {
            self.dropped_frames += frames;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(ms: i64, keyframe: bool) -> Media {
        Media {
            cover: 0,
            ts: Time::from_nanos(ms * 1_000_000),
            kind: Kind::Video { keyframe },
            data: Vec::new(),
            vod: VodAudio::NotReady,
            config: None,
        }
    }

    fn audio(ms: i64) -> Media {
        Media {
            kind: Kind::Audio,
            ..video(ms, false)
        }
    }

    fn kinds(queue: &mut SendQueue) -> Vec<(i64, &'static str)> {
        std::iter::from_fn(|| queue.pop())
            .map(|m| {
                let kind = match m.kind {
                    Kind::Video { keyframe: true } => "K",
                    Kind::Video { keyframe: false } => "P",
                    Kind::Audio => "a",
                };
                (m.ts.as_nanos() / 1_000_000, kind)
            })
            .collect()
    }

    #[test]
    fn a_backlog_drops_inter_frames_then_video_until_a_keyframe() {
        let mut queue = SendQueue::default();
        queue.restart();
        queue.start_at(Time::from_nanos(0), 0);
        // Nothing is sent: 30 ms video with keyframes at 0 and 1020 ms, and
        // audio every 20 ms.
        for ms in (0..=1100).step_by(10) {
            if ms % 30 == 0 {
                queue.push(&video(ms, ms == 0 || ms == 1020));
            }
            if ms % 20 == 0 {
                queue.push(&audio(ms));
            }
        }
        // Past a second behind, every inter frame went and later ones
        // keep going; keyframes and audio stay.
        let left = kinds(&mut queue);
        let frames: Vec<_> = left.iter().filter(|(_, k)| *k != "a").collect();
        assert_eq!(frames, [&(0, "K"), &(1020, "K")]);
        assert_eq!(left.iter().filter(|(_, k)| *k == "a").count(), 56);
        assert_eq!(queue.dropped_frames, 35);
        // Once caught up, inter frames wait for the next keyframe.
        queue.push(&video(1110, false));
        queue.push(&video(2040, true));
        queue.push(&video(2070, false));
        assert_eq!(kinds(&mut queue), [(2040, "K"), (2070, "P")]);
        assert_eq!(queue.dropped_frames, 36);
    }

    #[test]
    fn a_new_connection_starts_at_a_keyframe() {
        let mut queue = SendQueue::default();
        // Made while the first connection was being made: not drops.
        queue.push(&video(0, true));
        queue.push(&video(33, false));
        queue.restart();
        queue.push(&audio(40));
        queue.push(&video(66, false));
        // A keyframe made before the encoder took the connection's request
        // doesn't start it, nor does one before the requested frame.
        queue.push(&video(80, true));
        queue.start_at(Time::from_nanos(100_000_000), 0);
        queue.push(&video(90, true));
        queue.push(&video(100, true));
        queue.push(&audio(110));
        assert_eq!(kinds(&mut queue), [(100, "K"), (110, "a")]);
        assert_eq!(queue.dropped_frames, 0);
        assert_eq!(queue.outage_frames, 0);
        // A reconnect loses what was queued and what comes before its
        // keyframe. A second destination requesting a keyframe meanwhile
        // cannot let this one accumulate a backlog.
        queue.push(&video(133, false));
        queue.push(&audio(140));
        queue.disconnect();
        queue.start_at(Time::from_nanos(150_000_000), 0);
        queue.push(&video(150, true));
        queue.push(&audio(155));
        assert!(queue.is_empty());
        assert_eq!(queue.outage_frames, 2);
        assert_eq!(queue.audio_dropouts, 0);
        queue.disconnect();
        queue.restart();
        queue.push(&video(166, false));
        queue.start_at(Time::from_nanos(200_000_000), 0);
        queue.push(&audio(190));
        queue.push(&video(200, true));
        queue.push(&audio(215));
        assert_eq!(kinds(&mut queue), [(200, "K"), (215, "a")]);
        assert_eq!(queue.audio_dropouts, 0);
        assert_eq!(queue.outage_frames, 3);
        assert_eq!(queue.dropped_frames, 0);
        queue.dropped(2);
        queue.clear();
        assert_eq!((queue.dropped_frames, queue.outage_frames), (2, 3));
    }

    #[test]
    fn a_cover_drops_what_was_not_sent_and_starts_at_its_own_keyframe() {
        let ms = |ms: i64| Time::from_nanos(ms * 1_000_000);
        let cover = Arc::new(Cover::default());
        let mut queue = SendQueue::covered_by(cover.clone());
        queue.restart();
        queue.start_at(ms(0), 0);
        // Behind: a second is queued, the mix 200 ms behind the picture.
        for at in (0..=990).step_by(30) {
            queue.push(&video(at, at == 0));
        }
        for at in (0..=780).step_by(20) {
            queue.push(&audio(at));
        }
        assert_eq!(queue.pop().unwrap().ts, ms(0));
        cover.on(ms(1000), true);
        // The very next thing sent is from after the call: no picture, and
        // no sound a muted microphone could be in.
        assert_eq!(queue.pop(), None);
        assert_eq!(queue.hidden_frames, 33);
        // Still coming out of the encoder: frames from before, one a
        // keyframe on the grid, and one another destination asked for.
        queue.push(&video(1020, false));
        queue.push(&video(1050, true));
        queue.push(&audio(790));
        queue.push(&Media {
            cover: 1,
            ..audio(800)
        });
        queue.push(&video(1050, true));
        queue.push(&Media {
            cover: 1,
            ..video(1080, true)
        });
        queue.push(&Media {
            cover: 1,
            ..video(1110, false)
        });
        assert_eq!(kinds(&mut queue), [(800, "a"), (1080, "K"), (1110, "P")]);
        // Hidden on purpose, not lost: no drops, no outage.
        assert_eq!((queue.dropped_frames, queue.outage_frames), (0, 0));
        // Uncovering drops nothing.
        cover.off(ms(2000));
        queue.push(&Media {
            cover: 1,
            ..video(1140, false)
        });
        queue.push(&Media {
            cover: 1,
            ..audio(1140)
        });
        assert_eq!(kinds(&mut queue), [(1140, "P"), (1140, "a")]);
    }

    #[test]
    fn a_reconnect_cannot_authorize_the_previous_generations_keyframe() {
        let cover = Arc::new(Cover::default());
        let mut queue = SendQueue::covered_by(cover.clone());
        queue.restart();
        let before = video(10, true);
        cover.on(before.ts, false);
        // The request was already out when the operator pressed Cover.
        queue.start_at(before.ts, before.cover);
        queue.push(&before);
        queue.push(&audio(11));
        queue.push(&Media {
            cover: 1,
            ..video(12, false)
        });
        assert_eq!(queue.pop(), None);
        let safe = Media {
            cover: 1,
            ..video(20, true)
        };
        queue.start_at(safe.ts, safe.cover);
        queue.push(&safe);
        queue.push(&before);
        assert_eq!(kinds(&mut queue), [(20, "K")]);
    }

    #[test]
    fn a_cover_undone_before_a_frame_lets_the_stream_go_on() {
        let ms = |ms: i64| Time::from_nanos(ms * 1_000_000);
        let cover = Arc::new(Cover::default());
        let mut queue = SendQueue::covered_by(cover.clone());
        queue.restart();
        queue.start_at(ms(0), 0);
        queue.push(&video(0, true));
        cover.on(ms(10), false);
        cover.off(ms(11));
        queue.push(&video(30, false));
        assert_eq!(kinds(&mut queue), []);
        // The encoder still owes a keyframe, now of what is on air.
        queue.push(&Media {
            cover: 1,
            ..audio(20)
        });
        queue.push(&Media {
            cover: 1,
            ..video(60, true)
        });
        assert_eq!(kinds(&mut queue), [(20, "a"), (60, "K")]);
    }

    #[test]
    fn the_queue_never_holds_more_than_its_limit() {
        let mut queue = SendQueue::default();
        queue.restart();
        queue.start_at(Time::from_nanos(0), 0);
        queue.push(&video(0, true));
        for ms in (0..10_000).step_by(20) {
            queue.push(&audio(ms));
        }
        assert!(queue.span() <= HARD_LIMIT);
        assert_eq!(queue.congestion(), 1.0);
        assert_eq!(queue.dropped_frames, 1);
        assert_eq!(queue.audio_dropouts, 249);
    }

    #[test]
    fn hard_limit_evicting_sole_keyframe_skips_orphan_inter_frames() {
        let mut queue = SendQueue::default();
        queue.restart();
        queue.start_at(Time::from_nanos(0), 0);
        queue.push(&video(0, true));
        for ms in (100..=5_100).step_by(100) {
            queue.push(&audio(ms));
        }
        assert_eq!(queue.dropped_frames, 1);
        let _ = kinds(&mut queue);
        queue.push(&video(5_200, false));
        queue.push(&video(5_300, true));
        queue.push(&video(5_333, false));
        assert_eq!(kinds(&mut queue), [(5_300, "K"), (5_333, "P")]);
        assert_eq!(queue.dropped_frames, 2);
    }

    #[test]
    fn peak_is_sampled_before_drop_and_restart_clears_empty_queue() {
        let mut queue = SendQueue::default();
        queue.restart();
        queue.start_at(Time::from_nanos(0), 0);
        queue.push(&video(0, true));
        queue.push(&video(500, false));
        queue.push(&video(1_100, false));
        assert_eq!(queue.congestion(), 0.0);
        assert_eq!(queue.take_peak(), 1.0);
        // Drain so the queue is empty while `skip_video` and `peak` are set.
        queue.push(&video(1_200, true));
        queue.push(&video(1_800, false));
        let _ = kinds(&mut queue);
        assert!(queue.is_empty());
        queue.skip_video = true;
        queue.restart();
        assert!(!queue.skip_video);
        assert!(!queue.keyframe_last);
        assert_eq!(queue.take_peak(), 0.0);
    }

    #[test]
    fn byte_cap_sheds_inter_frames_then_oldest_keyframes() {
        let big = |ms: i64, keyframe: bool| Media {
            data: vec![0u8; 24 * 1024 * 1024],
            ..video(ms, keyframe)
        };
        let mut queue = SendQueue::default();
        queue.restart();
        queue.start_at(Time::from_nanos(0), 0);
        queue.push(&big(0, true));
        queue.push(&big(10, false));
        queue.push(&big(20, false));
        assert_eq!(queue.bytes, 24 * 1024 * 1024);
        assert_eq!(queue.dropped_frames, 2);
        assert_eq!(queue.take_peak(), 1.0);
        queue.push(&video(30, false));
        assert_eq!(queue.dropped_frames, 3);
        queue.push(&big(40, true));
        queue.push(&big(50, true));
        assert!(queue.bytes <= MAX_QUEUE_BYTES);
        assert_eq!(queue.bytes, 48 * 1024 * 1024);
        assert_eq!(kinds(&mut queue), [(40, "K"), (50, "K")]);
        assert_eq!(queue.bytes, 0);
    }
}
