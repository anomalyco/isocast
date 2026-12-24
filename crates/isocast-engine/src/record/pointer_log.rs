//! The pointer's path over the screens that can zoom to the mouse, kept
//! with each take as `<name>.pointer.jsonl` so the zoom can be changed
//! afterwards.
//!
//! Lines are only ever appended, each whole and about half a second long
//! ([`PointerPath`]): a crash loses what the last one would have held, as it
//! does of the pictures, and never what came before. It can't fail or hold
//! up a recording: a file that can't be written is reported once and left.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use isocast_protocol::manifest::PointerPath;

use super::Take;
use super::pause::RecordingClock;
use crate::Time;
use crate::cover::Cover;
use crate::zoom::{Click, PointerSample, Zooms};

/// When the program was covered: from, and until if it is over.
type Span = (Time, Option<Time>);

/// How much of the path one line holds.
const EVERY: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(super) struct PointerLog {
    /// What was written of each source's path: up to when, and the last
    /// take that has it.
    written: BTreeMap<String, (Time, Option<Time>)>,
    /// Sources whose last written instant was still covered, so a `cover.off`
    /// landing on that exact boundary emits its resume point on the next batch.
    covered_end: BTreeSet<String>,
    /// The takes that keep a source's path: one set up to zoom later on
    /// doesn't reach back into a take that is over.
    kept: BTreeSet<(Time, String)>,
    next: Option<Time>,
    /// Open files keyed by take start, so a second source finishing an earlier
    /// take's tail after a split never creates a duplicate `(2).pointer.jsonl`.
    files: BTreeMap<Time, std::fs::File>,
    failed: bool,
}

impl PointerLog {
    /// Read the pointers of `zooms` a take keeps, and write what is due.
    /// Returns whether a take has a file it hadn't before.
    pub fn poll(
        &mut self,
        now: Time,
        zooms: &Zooms,
        cover: &Cover,
        takes: &mut [Take],
        clock: &RecordingClock,
    ) -> Result<bool> {
        if self.failed {
            return Ok(false);
        }
        if let Some(take) = takes.last() {
            for (source, pointer, clicks, _) in zooms.tracked(take.epoch) {
                pointer.want(clicks);
                self.kept.insert((take.epoch, source));
            }
        }
        if self.next.is_some_and(|next| now < next) {
            return Ok(false);
        }
        self.next = Some(now + EVERY);
        self.write(now, zooms, cover, takes, clock)
    }

    /// Write the paths up to `until`, or as far as they are known. Where the
    /// pointer went while the program was covered is left out.
    pub fn write(
        &mut self,
        until: Time,
        zooms: &Zooms,
        cover: &Cover,
        takes: &mut [Take],
        clock: &RecordingClock,
    ) -> Result<bool> {
        if self.failed {
            return Ok(false);
        }
        let mut began = false;
        let oldest = takes.first().map_or(until, |take| take.epoch);
        for (source, pointer, clicks, _) in zooms.tracked(oldest) {
            let first = Time::from_nanos(i64::MIN);
            let (from, mut has) = self.written.get(&source).copied().unwrap_or((first, None));
            let mut was_covered = self.covered_end.contains(&source);
            let until = until.min(pointer.known_until());
            if until <= from {
                continue;
            }
            let samples = pointer.since(from);
            let clicks = match clicks {
                true => pointer.clicks_since(from),
                false => Vec::new(),
            };
            for take in takes.iter_mut().filter(|take| take.epoch <= until) {
                let end = take
                    .end
                    .unwrap_or(Time::MAX)
                    .min(Time::from_nanos(until.as_nanos().saturating_add(1)));
                let new = has != Some(take.epoch);
                if end <= from || new && !self.kept.contains(&(take.epoch, source.clone())) {
                    continue;
                }
                let mut tracked = zooms.tracked(take.epoch).into_iter();
                let Some((.., kept)) = tracked.find(|(id, ..)| *id == source) else {
                    continue;
                };
                let from = if new { kept } else { from.max(kept) };
                if end <= from {
                    continue;
                }
                let covered = cover.spans(from, end);
                let resumed_at_from = !new && was_covered && !within(&covered, from);
                let mut clicks = clicks.clone();
                let cuts = clock.state.read();
                clicks.retain(|click| !within(&covered, click.at) && !cuts.paused(click.at));
                let visible = unpaused(uncovered(&samples, &covered), &covered, &cuts);
                let starting = (new || resumed_at_from) && !cuts.paused(from);
                let start = cuts.map(take.epoch);
                let seconds = |at| round(cuts.map(at).saturating_since(start).as_secs_f64());
                let line = path(&source, from, starting, end, &visible, &clicks, seconds);
                let last_at = Time::from_nanos(end.as_nanos().saturating_sub(1));
                was_covered = within(&covered, last_at);
                drop(cuts);
                has = Some(take.epoch);
                if !line.points.is_empty() || !line.clicks.is_empty() {
                    began |= self
                        .append(take, &line)
                        .inspect_err(|_| self.failed = true)?;
                }
            }
            if was_covered {
                self.covered_end.insert(source.clone());
            } else {
                self.covered_end.remove(&source);
            }
            self.written.insert(source, (until, has));
        }
        self.files.retain(|epoch, _| {
            takes.iter().any(|take| {
                take.epoch == *epoch
                    && (!take.finalized
                        || take
                            .end
                            .is_none_or(|end| self.written.values().any(|&(at, _)| at < end)))
            })
        });
        Ok(began)
    }

    /// Give the current take's path a file again: its folder was deleted and
    /// has been made again.
    pub fn put_back(&mut self, take: &mut Take) -> Result<()> {
        let Some(file) = self.files.get_mut(&take.epoch) else {
            return Ok(());
        };
        let there = take.pointer.as_ref();
        if there.is_none_or(|name| take.manifest_path.with_file_name(name).exists()) {
            return Ok(());
        }
        let mut lines = Vec::new();
        file.rewind()?;
        file.read_to_end(&mut lines)?;
        let (name, mut again) = create(&take.manifest_path)?;
        again.write_all(&lines)?;
        take.pointer = Some(name);
        *file = again;
        Ok(())
    }

    fn append(&mut self, take: &mut Take, line: &PointerPath) -> Result<bool> {
        let mut created = false;
        let file = match self.files.entry(take.epoch) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let file = if let Some(name) = &take.pointer {
                    std::fs::File::options()
                        .read(true)
                        .append(true)
                        .open(take.manifest_path.with_file_name(name))
                        .with_context(|| format!("could not reopen the pointer's path {name}"))?
                } else {
                    let (name, file) = create(&take.manifest_path)?;
                    take.pointer = Some(name);
                    created = true;
                    file
                };
                entry.insert(file)
            }
        };
        let mut line = serde_json::to_vec(line)?;
        line.push(b'\n');
        file.write_all(&line).with_context(|| {
            let name = take.pointer.as_deref().unwrap_or_default();
            format!("could not add to the pointer's path {name}")
        })?;
        Ok(created)
    }
}

/// A new file for the take whose manifest is at `manifest`; never one that
/// is there already.
fn create(manifest: &Path) -> Result<(String, std::fs::File)> {
    let name = manifest.file_name().unwrap_or_default().to_string_lossy();
    let stem = name.strip_suffix(".session.json").unwrap_or(&name);
    let mut n = 1;
    loop {
        let name = match n {
            1 => format!("{stem}.pointer.jsonl"),
            n => format!("{stem} ({n}).pointer.jsonl"),
        };
        let path = manifest.with_file_name(&name);
        match std::fs::File::options()
            .read(true)
            .append(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((name, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("could not create the pointer's path {name}"));
            }
        }
    }
}

/// `samples` as if the pointer had been on another display during the
/// `covered` spans, and back where it was when each ended.
fn uncovered(samples: &[PointerSample], covered: &[Span]) -> Vec<PointerSample> {
    let mut out = samples.to_vec();
    out.retain(|sample| !within(covered, sample.at));
    for &(start, end) in covered {
        out.push(PointerSample {
            at: start,
            position: None,
        });
        if let Some(end) = end
            && !within(covered, end)
            && let Some(last) = samples.iter().rev().find(|sample| sample.at <= end)
        {
            out.push(PointerSample { at: end, ..*last });
        }
    }
    out.sort_by_key(|sample| sample.at);
    out
}

/// Drop samples taken during an open pause; move those from a closed pause to
/// its resume instant (unless covered there) so only the post-pause position
/// is kept.
fn unpaused(
    samples: Vec<PointerSample>,
    covered: &[Span],
    cuts: &super::pause::Cuts,
) -> Vec<PointerSample> {
    let mut out = Vec::with_capacity(samples.len());
    for sample in samples {
        if !cuts.paused(sample.at) {
            out.push(sample);
            continue;
        }
        let resume = cuts.host_time(cuts.map(sample.at));
        if !cuts.paused(resume) && !within(covered, resume) {
            out.push(PointerSample {
                at: resume,
                ..sample
            });
        }
    }
    out.sort_by_key(|sample| sample.at);
    out
}

fn within(covered: &[Span], at: Time) -> bool {
    let mut spans = covered.iter();
    spans.any(|(start, end)| *start <= at && end.is_none_or(|end| at < end))
}

/// `source`'s path after `from` and before `end`, `starting` with where the
/// pointer was at `from`. A pause is one moment: only where the pointer was
/// at its end counts.
fn path(
    source: &str,
    from: Time,
    starting: bool,
    end: Time,
    samples: &[PointerSample],
    clicks: &[Click],
    seconds: impl Fn(Time) -> f64,
) -> PointerPath {
    let mut points: Vec<(f64, Option<f64>, Option<f64>)> = Vec::new();
    let mut add = |at: Time, position: Option<[f64; 2]>| {
        let [x, y] = position.map_or([None; 2], |p| p.map(|v| Some(round(v))));
        let point = (seconds(at), x, y);
        match points.last_mut() {
            Some(last) if last.0 == point.0 => *last = point,
            _ => points.push(point),
        }
    };
    if starting && let Some(sample) = samples.iter().rev().find(|sample| sample.at <= from) {
        add(from, sample.position);
    }
    for sample in samples.iter().filter(|s| s.at > from && s.at < end) {
        add(sample.at, sample.position);
    }
    PointerPath {
        source: source.to_owned(),
        points,
        clicks: clicks
            .iter()
            .filter(|click| click.at > from && click.at < end)
            .map(|click| {
                let [x, y] = click.position.map(round);
                (seconds(click.at), x, y)
            })
            .collect(),
    }
}

/// Millionths: a microsecond, and under a hundredth of a pixel at 5K.
pub(super) fn round(value: f64) -> f64 {
    (value * 1e6).round() / 1e6
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, Ordering};

    use chrono::Local;
    use isocast_protocol::Setup;

    use super::super::TakePlan;
    use super::*;
    use crate::zoom::{Pointer, PointerClock, PointerReading};

    fn setup() -> Setup {
        let setup = r#"
            version = 1
            name = "t"
            canvas = { width = 1920, height = 1080, fps = 60 }
            [recording]
            folder = "f"
            program = { encoder = { codec = "h264" } }
            [[sources]]
            id = "screen"
            kind = "display"
            mouse_zoom = { clicks = true }
        "#;
        Setup::from_toml(setup).unwrap()
    }

    #[test]
    fn the_path_is_whole_again_after_its_folder_was_deleted() {
        let folder =
            std::env::temp_dir().join(format!("isocast-pointer-back-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let plan = TakePlan {
            plans: Vec::new(),
            manifest_path: folder.join("take.session.json"),
        };
        let mut take = Take::begin(plan, Time::from_nanos(0), Local::now());
        let mut log = PointerLog::default();
        let line = path(
            "screen",
            Time::from_nanos(0),
            true,
            Time::from_nanos(0),
            &[],
            &[],
            |_| 0.,
        );
        log.append(&mut take, &line).unwrap();
        let file = folder.join(take.pointer.clone().unwrap());
        let one = std::fs::read(&file).unwrap();
        log.put_back(&mut take).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), one);

        std::fs::remove_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        log.put_back(&mut take).unwrap();
        log.append(&mut take, &line).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), [&one[..], &one[..]].concat());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_take_starts_where_the_pointer_is_and_a_pause_is_one_moment() {
        let at = |seconds: f64| Time::from_nanos((seconds * 1e9) as i64);
        let sample = |seconds: f64, position| PointerSample {
            at: at(seconds),
            position,
        };
        let samples = [
            sample(1.0, Some([0.1, 0.2])),
            sample(9.0, Some([0.3, 0.4])),
            sample(11.0, None),
            sample(12.5, Some([0.5, 0.5])),
            sample(13.0, Some([0.6, 0.6])),
            sample(15.0, Some([0.7, 0.123456789])),
            sample(20.0, Some([0.8, 0.8])),
        ];
        let clicks = [8.0, 14.5].map(|seconds| Click {
            at: at(seconds),
            position: [0.6, 0.6],
        });
        // The take starts at 10 s and pauses from 12 s to 14 s.
        let seconds = |t: Time| {
            let t = t.as_nanos() as f64 / 1e9 - 10.0;
            round(if t > 4.0 { t - 2.0 } else { t.min(2.0) })
        };
        let line = path(
            "screen",
            at(10.0),
            true,
            at(20.0),
            &samples,
            &clicks,
            seconds,
        );
        let expected = [
            (0.0, Some(0.3), Some(0.4)),
            (1.0, None, None),
            (2.0, Some(0.6), Some(0.6)),
            (3.0, Some(0.7), Some(0.123457)),
        ];
        assert_eq!(line.points, expected);
        assert_eq!(line.clicks, [(2.5, 0.6, 0.6)]);
        // What follows has no start of its own.
        let line = path("screen", at(20.5), false, at(21.0), &samples, &[], seconds);
        assert!(line.points.is_empty());
    }

    /// For a mouse whose readings the test moves on.
    struct Mouse;

    impl PointerClock for Mouse {
        fn begin(&self) {}

        fn wait(&self, _: Duration) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_take_keeps_only_its_own_zooms_and_nothing_while_covered() {
        let at = |ms: i64| Time::from_nanos(ms * 1_000_000);
        let now = Arc::new(AtomicI64::new(0));
        let read = now.clone();
        let pointer = Arc::new(Pointer::new(
            (1920, 1080),
            Box::new(move |_| {
                let ms = read.load(Ordering::SeqCst);
                PointerReading {
                    sample: PointerSample {
                        at: at(ms),
                        position: Some([ms as f64 / 1e4, 0.5]),
                    },
                    clicked: Some(at(ms)),
                }
            }),
            Mouse,
        ));
        let (zooms, cover) = (Zooms::default(), Cover::default());
        zooms.source("screen").attach(pointer.clone());
        let folder = std::env::temp_dir().join(format!("isocast-pointer-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let take = |n: usize, ms| {
            let manifest_path = folder.join(format!("{n}.session.json"));
            let plans = Vec::new();
            Take::begin(
                TakePlan {
                    plans,
                    manifest_path,
                },
                at(ms),
                Local::now(),
            )
        };
        let clock = RecordingClock::new(at(0), std::iter::once(60));
        let mut log = PointerLog::default();
        let mut takes = vec![take(1, 0)];
        // Every 100 ms: what happens then, and a reading before the next.
        for ms in (0..=6000).step_by(100) {
            now.store(ms, Ordering::SeqCst);
            match ms {
                1000 | 2500 => _ = zooms.switch("screen", at(ms), None),
                1500 => _ = cover.on(at(ms), false),
                2000 => _ = cover.off(at(ms)),
                3000 | 5000 => {
                    takes.last_mut().unwrap().end = Some(at(ms));
                    takes.push(take(takes.len() + 1, ms));
                    // Set up to zoom from here on, clicks too.
                    if ms == 5000 {
                        zooms.follow(&setup());
                    }
                }
                _ => {}
            }
            log.poll(at(ms), &zooms, &cover, &mut takes, &clock)
                .unwrap();
            let wanted = (1000..=3000).contains(&ms) || ms >= 5000;
            let given_up = std::time::Instant::now() + Duration::from_secs(5);
            while wanted && pointer.known_until() < at(ms) {
                assert!(std::time::Instant::now() < given_up, "never read at {ms}");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        log.write(at(6000), &zooms, &cover, &mut takes, &clock)
            .unwrap();
        let lines = |take: &Take| {
            let file = take.pointer.as_ref().map(|name| folder.join(name));
            let text = file.map_or(String::new(), |file| std::fs::read_to_string(file).unwrap());
            let lines = text.lines().map(|line| serde_json::from_str(line).unwrap());
            lines.collect::<Vec<PointerPath>>()
        };
        let points = |take| {
            let points = lines(take).into_iter().flat_map(|line| line.points);
            points.map(|(t, x, _)| (t, x)).collect::<Vec<_>>()
        };
        let first = points(&takes[0]);
        assert_eq!(first[0], (1.0, Some(0.1)), "from its first zoom");
        let covered = first.iter().filter(|(t, _)| (1.5..2.0).contains(t));
        assert_eq!(covered.collect::<Vec<_>>(), [&(1.5, None)]);
        assert!(first.contains(&(2.0, Some(0.2))), "{first:?}");
        assert_eq!(first.last(), Some(&(2.9, Some(0.29))), "to its end");
        assert_eq!(takes[1].pointer, None, "nothing zoomed in the second");
        assert_eq!(points(&takes[2]).last(), Some(&(1.0, Some(0.6))));
        let clicks = lines(&takes[2]).into_iter().flat_map(|line| line.clicks);
        assert!(clicks.count() > 5);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn adjacent_covers_boundary_uncover_pauses_and_split_files() {
        let at = |ms: i64| Time::from_nanos(ms * 1_000_000);
        let sample = |ms: i64, x: f64| PointerSample {
            at: at(ms),
            position: Some([x, 0.5]),
        };

        // Adjacent spans [100, 200) and [200, 300) must not emit a resume at 200.
        let samples = [sample(50, 0.1), sample(150, 0.2), sample(250, 0.3)];
        let spans = [(at(100), Some(at(200))), (at(200), Some(at(300)))];
        let out = uncovered(&samples, &spans);
        assert!(
            out.iter()
                .filter(|s| s.at == at(200))
                .all(|s| s.position.is_none()),
            "{out:?}"
        );
        assert!(out.contains(&sample(300, 0.3)), "{out:?}");

        // Open pause drops samples; closed pause moves them to the resume time.
        let clock = RecordingClock::new(at(0), std::iter::once(60));
        let pause_at = clock.change(true, at(100), None).unwrap();
        let during = pause_at + Duration::from_millis(50);
        let kept = unpaused(
            vec![PointerSample {
                at: during,
                position: Some([0.4, 0.5]),
            }],
            &[],
            &clock.state.read(),
        );
        assert!(kept.is_empty(), "{kept:?}");
        let resume_at = clock.change(false, at(500), None).unwrap();
        let kept = unpaused(
            vec![PointerSample {
                at: during,
                position: Some([0.4, 0.5]),
            }],
            &[],
            &clock.state.read(),
        );
        assert_eq!(
            kept,
            [PointerSample {
                at: resume_at,
                position: Some([0.4, 0.5]),
            }]
        );

        // Exact-boundary `cover.off(from)` between two batches emits resume at `from`,
        // and interleaved appends across two takes reuse each take's own file.
        let folder =
            std::env::temp_dir().join(format!("isocast-pointer-edge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let mk_take = |n: usize, ms: i64| {
            Take::begin(
                TakePlan {
                    plans: Vec::new(),
                    manifest_path: folder.join(format!("{n}.session.json")),
                },
                at(ms),
                Local::now(),
            )
        };
        let mut t1 = mk_take(1, 0);
        let mut t2 = mk_take(2, 1000);
        let mut log = PointerLog::default();
        let empty = path("a", at(0), false, at(0), &[], &[], |_| 0.0);
        assert!(log.append(&mut t1, &empty).unwrap());
        assert!(log.append(&mut t2, &empty).unwrap());
        assert!(!log.append(&mut t1, &empty).unwrap());
        assert_eq!(t1.pointer.as_deref(), Some("1.pointer.jsonl"));
        assert_eq!(t2.pointer.as_deref(), Some("2.pointer.jsonl"));

        let now = Arc::new(AtomicI64::new(2000));
        let read = now.clone();
        let pointer = Arc::new(Pointer::new(
            (1920, 1080),
            Box::new(move |_| PointerReading {
                sample: PointerSample {
                    at: at(read.load(Ordering::SeqCst)),
                    position: Some([0.25, 0.5]),
                },
                clicked: None,
            }),
            Mouse,
        ));
        let (zooms, cover) = (Zooms::default(), Cover::default());
        zooms.follow(&setup());
        zooms.source("screen").attach(pointer.clone());
        let plain_clock = RecordingClock::new(at(0), std::iter::once(60));
        let mut takes = vec![mk_take(3, 0)];
        let mut log = PointerLog::default();
        cover.on(at(1000), false);
        log.poll(at(0), &zooms, &cover, &mut takes, &plain_clock)
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while pointer.known_until() < at(2000) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        log.write(at(2000), &zooms, &cover, &mut takes, &plain_clock)
            .unwrap();
        cover.off(at(2000));
        pointer.want(true);
        now.store(2500, Ordering::SeqCst);
        while pointer.known_until() < at(2500) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        log.write(at(2500), &zooms, &cover, &mut takes, &plain_clock)
            .unwrap();
        pointer.close();
        let text =
            std::fs::read_to_string(folder.join(takes[0].pointer.as_ref().unwrap())).unwrap();
        let pts: Vec<_> = text
            .lines()
            .map(|l| serde_json::from_str::<PointerPath>(l).unwrap())
            .flat_map(|l| l.points)
            .collect();
        assert!(pts.contains(&(2.0, Some(0.25), Some(0.5))), "{pts:?}");
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
