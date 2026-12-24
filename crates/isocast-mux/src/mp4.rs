//! Crash-safe MOV / MP4 for already-compressed, non-reordered packets.
//!
//! Like the macOS writer, this appends fragments behind a fragmented
//! `moov`. Each index starts as `free`: only after its `mdat` and `icmt`
//! commit trailer are complete is its four-byte kind published as `moof`.
//! The trailer binds the sequence, index offset and data end to SHA-256 of
//! the canonical `moof`, without hashing or rereading media payloads. When a
//! fragment is written with syncing enabled (`packet::Config::sync_every` or
//! `commit`), a write barrier runs after `mdat` (before `icmt`) and again after
//! `icmt` (before flipping `free` to `moof`). Unsynced fragments carry no
//! barrier and can still reorder `icmt`/`moof` ahead of `mdat` on power loss.
//! Finishing appends ordinary sample tables, syncs, then
//! patches just the 16 bytes after `ftyp` into one encompassing `mdat`.
//! The portable format has its own `isw2` brand: it never repairs the Mac
//! writer's files, and that writer never repairs these.
//!
//! Per-track `isct` version 1 stores the explicit edit skip and fragment
//! shift. A final `moov` ends in `isfn` version 1, containing its own size.
//! It also records the end of the last complete fragment, including its
//! commit trailer. That footer
//! locates a completed repair even behind a cut-short fragment
//! and a torn header patch. Neither is trusted until the complete index is
//! reproduced from the original fragments, byte for byte.
//! Before recovery appends an index behind an unverified tail, it seals
//! that tail with one `!` byte at its box-kind start. This marker always
//! overrides a commit: later append bytes cannot complete a torn trailer
//! and promote an abandoned fragment. No committed media is overwritten.
//!
//! Index limits are 64 tracks, 6 million samples across the take, 1 MiB
//! per sample description (4 MiB together), and 64 MiB per index box.
//! Producers must split before reaching either the sample or index-byte limit.
//! A fragment's index and data together must fit signed 32-bit `trun` offsets.

use std::ffi::OsStr;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use isocast_protocol::Container;
use sha2::{Digest, Sha256};

use crate::file::MediaFile;

pub const MOVIE_TIMESCALE: u32 = 48_000;
const PLACEHOLDER: usize = 16;
const FINAL_FOOTER: usize = 28;
const FRAGMENT_COMMIT: usize = 64;
const ABANDONED_KIND: u8 = b'!';
const MAX_TRACKS: usize = 64;
/// Across video and audio together. Adapters must split before this budget;
/// typical 500 ms fragments take ~4.5 bytes/sample (~27 MB at 6M samples), and
/// `write_fragment` and `scan` also enforce the actual 64 MiB `MAX_INDEX` cap
/// (matching `isocast_protocol::mp4_edits::MAX_MOOV`) for VFR/tiny-fragment takes.
pub const MAX_SAMPLES: usize = 6_000_000;
const MAX_INDEX: usize = 64 << 20;
const MAX_ENTRY: usize = 1 << 20;
const MAX_ENTRIES: usize = 4 << 20;
const MOOV_FIXED_OVERHEAD: usize = 256;
const TRACK_FIXED_OVERHEAD: usize = 1024;
/// Upper bound on a valid initial fragmented `moov`: up to 4 MiB of sample
/// descriptions, 64 tracks of empty sample tables, `mvhd`, and `mvex`/`trex`.
const MAX_INITIAL_MOOV: usize = MAX_ENTRIES + MAX_TRACKS * TRACK_FIXED_OVERHEAD + 4096;
const COMPARE_CHUNK: usize = 64 << 10;
/// Worst-case final `moov` growth for one extra sample: up to two `stts` runs
/// (16 B, splitting the prior tail plus the new sample), `stss` (4 B), `stsc`
/// (12 B), `stsz` (4 B), and `co64` (8 B).
const WORST_SAMPLE_INDEX_BYTES: usize = 44;
const MAX_CHILDREN: usize = 256;
const ISOCAST_BRAND: &[u8; 4] = b"isw2";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video { width: u16, height: u16 },
    Audio { channels: u16, sample_rate: u32 },
}

#[derive(Debug, Clone)]
pub struct Track {
    pub kind: TrackKind,
    pub timescale: u32,
    /// Complete `avc1`, `hvc1` or `mp4a` box, including its header.
    pub sample_entry: Vec<u8>,
    /// Encoder priming to remove in the finished edit, in track ticks.
    pub skip: u64,
    /// Added to packet DTS in `tfdt` only, in this track's ticks.
    /// The caller chooses a common padding interval across all tracks.
    pub fragment_shift: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub offset: u64,
    pub size: u32,
    /// Unshifted decode time. Presentation must equal decode time.
    pub time: u64,
    pub duration: u32,
    pub sync: bool,
}

pub struct FragmentTrack<'a> {
    /// `(byte length, DTS, duration, random access)`, in decode order.
    pub samples: &'a [(u32, u64, u32, bool)],
    /// Concatenated encoded samples, not pixels or PCM.
    pub data: &'a [u8],
}

/// Compact columnar/RLE per-track index (~4.5 B/sample for typical 500 ms
/// fragments instead of 32 B/sample for `Vec<Sample>`). Durations are kept
/// resolved against each following sample's DTS so `stts` matches a post-hoc
/// `fix_durations` pass byte for byte.
#[derive(Default)]
struct TrackIndex {
    sizes: Vec<u32>,
    /// Canonical RLE `(count, duration)` runs; adjacent durations always differ.
    stts: Vec<(u32, u32)>,
    /// 1-based sync sample numbers, populated lazily once a non-sync sample arrives.
    stss: Vec<u32>,
    has_non_sync: bool,
    chunk_offsets: Vec<u64>,
    /// `(first_chunk_1based, samples_per_chunk)` runs for closed chunks only;
    /// the current open chunk lives in `last_chunk_count`.
    stsc: Vec<(u32, u32)>,
    last_chunk_count: u32,
    wide_offsets: bool,
    first_time: u64,
    last_time: u64,
    last_duration: u32,
    last_end: u64,
}

#[derive(Clone, Copy, Default)]
struct TrackProjection {
    samples_len: usize,
    stts_len: usize,
    stss_len: usize,
    has_non_sync: bool,
    chunks_len: usize,
    stsc_len: usize,
    wide_offsets: bool,
    extra_sizes: usize,
    extra_stts: usize,
    extra_stss: usize,
    extra_chunks: usize,
    extra_stsc: usize,
}

impl TrackProjection {
    fn table_bytes(&self, video: bool) -> Result<usize> {
        let stss = if video && self.has_non_sync {
            self.stss_len
        } else {
            0
        };
        let offset_width = if self.wide_offsets { 8 } else { 4 };
        self.stts_len
            .checked_mul(8)
            .and_then(|n| n.checked_add(stss.checked_mul(4)?))
            .and_then(|n| n.checked_add(self.stsc_len.checked_mul(12)?))
            .and_then(|n| n.checked_add(self.samples_len.checked_mul(4)?))
            .and_then(|n| n.checked_add(self.chunks_len.checked_mul(offset_width)?))
            .context("index size overflow")
    }
}

pub struct Writer {
    file: MediaFile,
    container: Container,
    tracks: Vec<Track>,
    samples: Vec<TrackIndex>,
    len: u64,
    sequence: u32,
    moov_written: bool,
    failed: bool,
    created: u64,
}

impl Writer {
    pub fn create(path: &Path, container: Container, created: SystemTime) -> Result<Self> {
        Self::from_file(crate::file::create(path)?, container, movie_time(created))
    }

    #[cfg(windows)]
    pub(crate) fn reserve_sibling(&self, name: &OsStr) -> Result<Self> {
        Self::from_file(
            self.file.create_sibling(name)?,
            self.container,
            self.created,
        )
    }

    fn from_file(mut file: MediaFile, container: Container, created: u64) -> Result<Self> {
        let head = reservation_header(container);
        file.write_all(&head)?;
        Ok(Self {
            file,
            container,
            tracks: Vec::new(),
            samples: Vec::new(),
            len: head.len() as u64,
            sequence: 0,
            moov_written: false,
            failed: false,
            created,
        })
    }

    /// Install formats once, before writing anything but the file header.
    pub fn set_tracks(&mut self, tracks: Vec<Track>) -> Result<()> {
        ensure!(
            !self.failed,
            "the writer failed; abandon it and repair the file"
        );
        ensure!(
            !self.has_tracks() && !self.moov_written,
            "tracks are already set"
        );
        validate_tracks(&tracks)?;
        self.samples = (0..tracks.len()).map(|_| TrackIndex::default()).collect();
        self.tracks = tracks;
        Ok(())
    }

    pub fn has_tracks(&self) -> bool {
        !self.tracks.is_empty()
    }

    #[cfg(windows)]
    pub fn reservation_id(&self) -> Result<String> {
        self.file.reservation_id()
    }

    #[cfg(windows)]
    pub(crate) fn only_header(&self) -> Result<bool> {
        let header = reservation_header(self.container);
        Ok(self.file.metadata()?.len() == header.len() as u64
            && read_range(&self.file, 0, header.len() as u64)? == header)
    }

    pub(crate) fn container(&self) -> Container {
        self.container
    }

    /// Cancel only the initial, owned header. No published index or media is
    /// removed; identity is rechecked through the original directory lease.
    #[cfg(windows)]
    pub fn cancel_empty(self) -> Result<()> {
        ensure!(
            !self.moov_written && self.sequence == 0,
            "movie has fragments; retained instead of cancelling"
        );
        let mut expected = ftyp(self.container);
        expected.extend_from_slice(&placeholder());
        self.file.cancel_empty(&expected)
    }

    /// Empty tracks are omitted from this fragment, but keep their ids.
    /// Durations inside a fragment follow the next DTS, preserving gaps.
    /// A failed I/O poisons this writer; repair uses the surviving bytes.
    pub fn write_fragment(&mut self, parts: &[FragmentTrack<'_>]) -> Result<()> {
        self.write_fragment_ordered(parts, false)
    }

    /// Write one fragment. When `sync` is true, issue a write barrier after
    /// `mdat` (before `icmt`) and after `icmt` (before flipping `free` to
    /// `moof`) so neither commit marker can overtake unwritten payload sectors.
    pub(crate) fn write_fragment_ordered(
        &mut self,
        parts: &[FragmentTrack<'_>],
        sync: bool,
    ) -> Result<()> {
        ensure!(
            !self.failed,
            "the writer failed; abandon it and repair the file"
        );
        ensure!(self.has_tracks(), "tracks must be set before packets");
        ensure!(
            parts.len() == self.tracks.len(),
            "fragment track count changed"
        );
        let mut count = self.samples.iter().map(TrackIndex::len).sum::<usize>();
        let mut data_len = 0u64;
        for (i, part) in parts.iter().enumerate() {
            count = count
                .checked_add(part.samples.len())
                .context("sample count overflow")?;
            ensure!(
                count <= MAX_SAMPLES,
                "sample index exceeds {MAX_SAMPLES} samples; split the take"
            );
            let track = &self.tracks[i];
            let mut previous = self.samples[i].last_time();
            let mut bytes = 0u64;
            for &(size, time, duration, sync) in part.samples {
                validate_time(time, duration, track.fragment_shift)?;
                movie_ticks(
                    add(time, u64::from(duration))?.saturating_sub(track.skip),
                    track.timescale,
                )?;
                ensure!(size > 0, "track {i}: empty encoded sample");
                if let Some(last) = previous {
                    next_duration(last, time)?;
                }
                if matches!(track.kind, TrackKind::Audio { .. }) {
                    ensure!(sync, "track {i}: AAC packets must be random-access samples");
                }
                bytes = bytes
                    .checked_add(u64::from(size))
                    .context("sample bytes overflow")?;
                previous = Some(time);
            }
            ensure!(
                bytes == part.data.len() as u64,
                "track {i}: sample sizes do not match packet bytes"
            );
            data_len = data_len
                .checked_add(bytes)
                .context("fragment size overflow")?;
        }
        ensure!(
            data_len <= i32::MAX as u64,
            "fragment exceeds signed trun offsets; flush more often"
        );
        if parts.iter().all(|p| p.samples.is_empty()) {
            return Ok(());
        }
        let sequence = self
            .sequence
            .checked_add(1)
            .context("fragment count overflow")?;
        let initial = if self.moov_written {
            Vec::new()
        } else {
            moov(self.container, &self.tracks, None, self.created)?
        };
        let moof_offset = add(self.len, initial.len() as u64)?;
        let index_len = moof_len(&self.tracks, parts)?;
        let data_start = add(index_len as u64, 8)?;
        ensure!(
            add(data_start, data_len)? <= i32::MAX as u64,
            "fragment exceeds signed trun offsets"
        );
        let first_data = add(moof_offset, data_start)?;
        let data_end = add(first_data, data_len)?;
        let end = add(data_end, FRAGMENT_COMMIT as u64)?;
        let mut projections = Vec::with_capacity(self.tracks.len());
        let mut chunk_offset = first_data;
        for (saved, part) in self.samples.iter().zip(parts) {
            let mut projector = RunProjector::new(saved, chunk_offset);
            for &(_, time, duration, sync) in part.samples {
                projector.push(saved, time, duration, sync)?;
            }
            projections.push(projector.finish(saved));
            chunk_offset = add(chunk_offset, part.data.len() as u64)?;
        }
        ensure!(
            final_moov_bound(&self.tracks, &projections)? <= MAX_INDEX,
            "final index exceeds {MAX_INDEX} bytes; split the take"
        );
        let mut head = moof(sequence, &self.tracks, parts, data_start, index_len)?;
        let commit = fragment_commit(sequence, moof_offset, data_end, &head);
        head[4..8].copy_from_slice(b"free");
        head.extend_from_slice(&box_header(b"mdat", add(data_len, 8)?));
        for (saved, proj) in self.samples.iter_mut().zip(&projections) {
            saved.reserve(proj)?;
        }
        // Readers must not see a moof until its data and commit trailer
        // landed. A crash before publication leaves an unpublished index;
        // repair accepts it only with an intact matching commit trailer.
        // Positional publication does not move MediaFile's append cursor.
        self.failed = true;
        self.file.write_all(&initial)?;
        self.file.write_all(&head)?;
        for part in parts {
            self.file.write_all(part.data)?;
        }
        if sync {
            // scan() treats a valid icmt as committed even while the box kind
            // is still `free`, so order mdat (and initial moov / free) first.
            self.file.sync_barrier()?;
        }
        self.file.write_all(&commit)?;
        if sync {
            // Order mdat + icmt ahead of publishing `moof`, and flush `icmt`.
            self.file.sync_barrier()?;
        }
        self.file.write_all_at(b"moof", add(moof_offset, 4)?)?;
        let mut offset = first_data;
        for (saved, part) in self.samples.iter_mut().zip(parts) {
            for (j, &(size, time, duration, sync)) in part.samples.iter().enumerate() {
                let duration = match part.samples.get(j + 1) {
                    Some(next) => next_duration(time, next.1)?,
                    None => duration,
                };
                saved.push(offset, size, time, duration, sync)?;
                offset = add(offset, u64::from(size))?;
            }
        }
        self.len = end;
        self.sequence = sequence;
        self.moov_written = true;
        self.failed = false;
        Ok(())
    }

    /// See [`MediaFile::keep`].
    #[cfg(unix)]
    pub fn keep(
        &mut self,
        keeper: &mut crate::file::kept::Keeper,
        finishing: bool,
    ) -> std::io::Result<Option<crate::file::kept::Kept>> {
        self.file.keep(keeper, finishing)
    }

    /// True when the committed index plus `extra_samples` unflushed samples is
    /// guaranteed to fit in `MAX_INDEX`, even if future chunks cross 4 GiB or
    /// an all-sync video track later receives a non-sync picture.
    pub(crate) fn has_index_room(&self, extra_samples: usize) -> bool {
        let mut total = MOOV_FIXED_OVERHEAD;
        for (track, index) in self.tracks.iter().zip(&self.samples) {
            let video = matches!(track.kind, TrackKind::Video { .. });
            let mut proj = index.projection();
            proj.wide_offsets = true;
            if video && !proj.has_non_sync {
                proj.has_non_sync = true;
                proj.stss_len = proj.samples_len;
            }
            let Some(bytes) = proj
                .table_bytes(video)
                .ok()
                .and_then(|n| n.checked_add(TRACK_FIXED_OVERHEAD))
                .and_then(|n| n.checked_add(track.sample_entry.len()))
            else {
                return false;
            };
            let Some(next) = total.checked_add(bytes) else {
                return false;
            };
            total = next;
        }
        extra_samples
            .checked_mul(WORST_SAMPLE_INDEX_BYTES)
            .and_then(|n| total.checked_add(n))
            .is_some_and(|n| n <= MAX_INDEX)
    }

    /// Durability is the `MediaFile` platform's sync guarantee.
    pub fn sync(&self) -> Result<()> {
        self.file.sync_data().context("syncing media")
    }

    /// The longest actual track end determines movie duration. No caller's
    /// estimate may silently trim a longer complete track.
    pub fn finish(mut self) -> Result<()> {
        ensure!(
            !self.failed,
            "the writer failed; abandon it and repair the file"
        );
        ensure!(
            self.samples.iter().any(|s| !s.is_empty()),
            "no encoded sample reached the file"
        );
        let final_moov = moov(
            self.container,
            &self.tracks,
            Some(&self.samples),
            self.created,
        )?;
        let start = ftyp(self.container).len() as u64;
        finalize(&mut self.file, self.len, start, &final_moov)
    }

    pub fn abandon(self) {}
}

fn add(a: u64, b: u64) -> Result<u64> {
    a.checked_add(b)
        .filter(|n| *n <= i64::MAX as u64)
        .context("file offset or timestamp overflow")
}

fn validate_time(time: u64, duration: u32, shift: u64) -> Result<()> {
    ensure!(duration > 0, "sample duration must be positive");
    add(add(time, u64::from(duration))?, shift)?;
    Ok(())
}

fn next_duration(time: u64, next: u64) -> Result<u32> {
    let delta = next
        .checked_sub(time)
        .filter(|d| *d > 0)
        .context("sample DTS must strictly increase")?;
    u32::try_from(delta).context("sample DTS gap exceeds a 32-bit duration")
}

impl TrackIndex {
    fn len(&self) -> usize {
        self.sizes.len()
    }

    fn is_empty(&self) -> bool {
        self.sizes.is_empty()
    }

    fn last_time(&self) -> Option<u64> {
        (!self.is_empty()).then_some(self.last_time)
    }

    fn trailing_stsc(&self) -> Option<(u32, u32)> {
        if self.chunk_offsets.is_empty() {
            return None;
        }
        self.stsc
            .last()
            .is_none_or(|&(_, count)| count != self.last_chunk_count)
            .then_some((self.chunk_offsets.len() as u32, self.last_chunk_count))
    }

    fn projection(&self) -> TrackProjection {
        TrackProjection {
            samples_len: self.sizes.len(),
            stts_len: self.stts.len(),
            stss_len: self.stss.len(),
            has_non_sync: self.has_non_sync,
            chunks_len: self.chunk_offsets.len(),
            stsc_len: self.stsc.len() + usize::from(self.trailing_stsc().is_some()),
            wide_offsets: self.wide_offsets,
            ..TrackProjection::default()
        }
    }

    fn reserve(&mut self, proj: &TrackProjection) -> Result<()> {
        self.sizes
            .try_reserve(proj.extra_sizes)
            .context("reserving sample sizes")?;
        self.stts
            .try_reserve(proj.extra_stts)
            .context("reserving sample durations")?;
        self.stss
            .try_reserve(proj.extra_stss)
            .context("reserving sync sample table")?;
        self.chunk_offsets
            .try_reserve(proj.extra_chunks)
            .context("reserving chunk offsets")?;
        self.stsc
            .try_reserve(proj.extra_stsc)
            .context("reserving sample-to-chunk table")?;
        Ok(())
    }

    fn push_duration(&mut self, duration: u32) {
        match self.stts.last_mut() {
            Some((count, last)) if *last == duration => *count += 1,
            _ => self.stts.push((1, duration)),
        }
    }

    fn replace_last_duration(&mut self, duration: u32) {
        if let Some((count, last)) = self.stts.last_mut() {
            if *last == duration {
                return;
            }
            if *count > 1 {
                *count -= 1;
            } else {
                // Pop before re-pushing so a rewritten singleton merges back
                // into the preceding run when their durations now match.
                self.stts.pop();
            }
        }
        self.push_duration(duration);
    }

    fn push(&mut self, offset: u64, size: u32, time: u64, duration: u32, sync: bool) -> Result<()> {
        let end = add(offset, u64::from(size))?;
        let index = self.sizes.len();
        if index == 0 {
            self.first_time = time;
            self.push_duration(duration);
            self.chunk_offsets.push(offset);
            self.wide_offsets = offset > u64::from(u32::MAX);
            self.last_chunk_count = 1;
        } else {
            let fixed = next_duration(self.last_time, time)?;
            self.replace_last_duration(fixed);
            self.push_duration(duration);
            if offset == self.last_end {
                self.last_chunk_count += 1;
            } else {
                if let Some(run) = self.trailing_stsc() {
                    self.stsc.push(run);
                }
                self.chunk_offsets.push(offset);
                self.wide_offsets |= offset > u64::from(u32::MAX);
                self.last_chunk_count = 1;
            }
        }
        if sync {
            if self.has_non_sync {
                self.stss.push(index as u32 + 1);
            }
        } else if !self.has_non_sync {
            self.has_non_sync = true;
            self.stss.extend(1..=index as u32);
        }
        self.sizes.push(size);
        self.last_time = time;
        self.last_duration = duration;
        self.last_end = end;
        Ok(())
    }
}

/// Computes the exact post-append `TrackProjection` for one contiguous run of
/// samples without mutating or allocating into `TrackIndex`.
struct RunProjector {
    first_offset: u64,
    count: usize,
    stts_len: usize,
    tail_duration: Option<u32>,
    prev_time: u64,
    pending_duration: u32,
    sync_count: usize,
    has_non_sync: bool,
}

impl RunProjector {
    fn new(index: &TrackIndex, first_offset: u64) -> Self {
        Self {
            first_offset,
            count: 0,
            stts_len: index.stts.len(),
            tail_duration: None,
            prev_time: 0,
            pending_duration: 0,
            sync_count: 0,
            has_non_sync: index.has_non_sync,
        }
    }

    fn push(&mut self, index: &TrackIndex, time: u64, duration: u32, sync: bool) -> Result<()> {
        if self.count == 0 {
            if !index.is_empty() {
                let fixed = next_duration(index.last_time, time)?;
                let (last_count, last_dur) = index.stts[index.stts.len() - 1];
                if last_dur != fixed {
                    if last_count > 1 {
                        self.stts_len += 1;
                    } else if index.stts.len() >= 2 && index.stts[index.stts.len() - 2].1 == fixed {
                        self.stts_len -= 1;
                    }
                }
                self.tail_duration = Some(fixed);
            }
        } else {
            let fixed = next_duration(self.prev_time, time)?;
            if self.tail_duration != Some(fixed) {
                self.stts_len += 1;
                self.tail_duration = Some(fixed);
            }
        }
        self.prev_time = time;
        self.pending_duration = duration;
        self.count += 1;
        if sync {
            self.sync_count += 1;
        } else {
            self.has_non_sync = true;
        }
        Ok(())
    }

    fn finish(mut self, index: &TrackIndex) -> TrackProjection {
        if self.count == 0 {
            return index.projection();
        }
        if self.tail_duration != Some(self.pending_duration) {
            self.stts_len += 1;
        }
        let samples_len = index.sizes.len() + self.count;
        let stss_len = if !self.has_non_sync {
            0
        } else if index.has_non_sync {
            index.stss.len() + self.sync_count
        } else {
            index.sizes.len() + self.sync_count
        };
        let run_count = self.count as u32;
        let (chunks_len, stsc_len, wide_offsets, extra_chunks, extra_stsc) = if index.is_empty() {
            (1, 1, self.first_offset > u64::from(u32::MAX), 1, 0)
        } else if self.first_offset == index.last_end {
            let merged = index.last_chunk_count + run_count;
            let trailing = usize::from(index.stsc.last().is_none_or(|&(_, c)| c != merged));
            (
                index.chunk_offsets.len(),
                index.stsc.len() + trailing,
                index.wide_offsets,
                0,
                0,
            )
        } else {
            let closes_new = usize::from(index.trailing_stsc().is_some());
            let trailing = usize::from(index.last_chunk_count != run_count);
            (
                index.chunk_offsets.len() + 1,
                index.stsc.len() + closes_new + trailing,
                index.wide_offsets || self.first_offset > u64::from(u32::MAX),
                1,
                closes_new,
            )
        };
        TrackProjection {
            samples_len,
            stts_len: self.stts_len,
            stss_len,
            has_non_sync: self.has_non_sync,
            chunks_len,
            stsc_len,
            wide_offsets,
            extra_sizes: self.count,
            extra_stts: self.stts_len.saturating_sub(index.stts.len()),
            extra_stss: stss_len.saturating_sub(index.stss.len()),
            extra_chunks,
            extra_stsc,
        }
    }
}

fn final_moov_bound(tracks: &[Track], projections: &[TrackProjection]) -> Result<usize> {
    let mut total = MOOV_FIXED_OVERHEAD;
    for (track, proj) in tracks.iter().zip(projections) {
        if proj.samples_len == 0 {
            continue;
        }
        let video = matches!(track.kind, TrackKind::Video { .. });
        let track_bytes = TRACK_FIXED_OVERHEAD
            .checked_add(track.sample_entry.len())
            .and_then(|n| n.checked_add(proj.table_bytes(video).ok()?))
            .context("index size overflow")?;
        total = total
            .checked_add(track_bytes)
            .context("index size overflow")?;
    }
    Ok(total)
}

fn finalize(file: &mut MediaFile, len: u64, start: u64, moov: &[u8]) -> Result<()> {
    add(len, moov.len() as u64)?;
    let size = len
        .checked_sub(start)
        .filter(|n| *n >= PLACEHOLDER as u64)
        .context("invalid media extent")?;
    file.seek(SeekFrom::Start(len))?;
    file.write_all(moov)?;
    file.sync_data()?;
    file.write_all_at(&mdat_header(size), start)?;
    file.sync_data()?;
    file.sync_directory()?;
    Ok(())
}

fn mdat_header(size: u64) -> [u8; PLACEHOLDER] {
    let mut header = [0u8; PLACEHOLDER];
    header[..4].copy_from_slice(&1u32.to_be_bytes());
    header[4..8].copy_from_slice(b"mdat");
    header[8..].copy_from_slice(&size.to_be_bytes());
    header
}

/// A full `icmt` box, version 1, flags 0. Its hash covers only the complete
/// index, including its eight-byte header with the kind canonicalized to
/// `moof`. The sequence and both offsets are checked separately on read.
fn fragment_commit_prefix(sequence: u32, moof_offset: u64, data_end: u64) -> [u8; 32] {
    let mut prefix = [0u8; 32];
    prefix[..4].copy_from_slice(&(FRAGMENT_COMMIT as u32).to_be_bytes());
    prefix[4..8].copy_from_slice(b"icmt");
    prefix[8..12].copy_from_slice(&0x0100_0000u32.to_be_bytes());
    prefix[12..16].copy_from_slice(&sequence.to_be_bytes());
    prefix[16..24].copy_from_slice(&moof_offset.to_be_bytes());
    prefix[24..32].copy_from_slice(&data_end.to_be_bytes());
    prefix
}

fn fragment_commit(
    sequence: u32,
    moof_offset: u64,
    data_end: u64,
    canonical_moof: &[u8],
) -> [u8; FRAGMENT_COMMIT] {
    let mut commit = [0u8; FRAGMENT_COMMIT];
    commit[..32].copy_from_slice(&fragment_commit_prefix(sequence, moof_offset, data_end));
    commit[32..].copy_from_slice(&Sha256::digest(canonical_moof));
    commit
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecoveredTrack {
    pub video: bool,
    /// An empty track is explicitly omitted from the finished movie.
    pub samples: usize,
    /// True end on the movie timeline, including any initial empty edit.
    pub seconds: f64,
}

#[derive(Debug)]
pub struct Recovered {
    /// Complete, validated fragments, including for a patch-only repair.
    pub fragments: u32,
    pub tracks: Vec<RecoveredTrack>,
    /// False when only the 16-byte header needed repair. In `inspect`,
    /// describes what recovery would do, not a write performed by inspect.
    pub rebuilt: bool,
    /// Bytes outside the verified fragment prefix and canonical final
    /// index were left out. They may contain media or interrupted indexes;
    /// no sample count or duration is inferred from them. Also exposed by
    /// `Inspection::media`, including after a completed repair.
    pub unverified_tail: bool,
}

impl Recovered {
    pub fn pictures(&self) -> Option<u64> {
        Some(
            self.tracks
                .iter()
                .filter(|t| t.video)
                .map(|t| t.samples as u64)
                .sum(),
        )
    }

    pub fn shortest(&self) -> Option<f64> {
        self.tracks
            .iter()
            .filter(|t| t.samples > 0)
            .map(|t| t.seconds)
            .reduce(f64::min)
    }

    pub fn longest(&self) -> Option<f64> {
        self.tracks
            .iter()
            .filter(|t| t.samples > 0)
            .map(|t| t.seconds)
            .reduce(f64::max)
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        for track in &self.tracks {
            parts.push(match (track.video, track.samples) {
                (true, 0) => "left out: video (no picture)".to_string(),
                (false, 0) => "left out: audio (no packet)".to_string(),
                (true, n) => format!("video {n} pictures ({:.3} s)", track.seconds),
                (false, _) => format!("audio {:.3} s", track.seconds),
            });
        }
        if self.unverified_tail {
            parts.push("left out: unverified tail (may contain media)".to_string());
        }
        parts.join("; ")
    }
}

pub fn open_for_repair(folder: &Path, name: &OsStr) -> Result<MediaFile> {
    crate::file::open_for_repair(folder, name)
}

/// Read only; never opens a path or repairs anything. Counts come from
/// validated fragments, even in a finished file (not guessed from fps).
#[derive(Debug)]
pub struct Inspection {
    pub container: Container,
    pub created: u64,
    pub complete: bool,
    pub tracks: Vec<Track>,
    pub media: Recovered,
}

pub fn inspect(file: &MediaFile) -> Result<Option<Inspection>> {
    let Some(scan) = scan(file)? else {
        return Ok(None);
    };
    Ok(Some(Inspection {
        container: scan.container,
        created: scan.created,
        complete: scan.complete,
        tracks: scan.tracks,
        media: scan.report,
    }))
}

/// Only this format's exact `ftyp` is eligible. All reads and writes use
/// the same protected object. Validation finishes before the first write.
pub fn recover(file: &mut MediaFile) -> Result<Option<Recovered>> {
    Ok(recover_or_inspect(file)?.and_then(|(report, changed)| changed.then_some(report)))
}

/// Scan once on a repair handle: repair an incomplete `isw2` movie and return
/// `(report, true)`, or return `(report, false)` without writing when it is
/// already complete. Returns `Ok(None)` for non-`isw2` files.
pub fn recover_or_inspect(file: &mut MediaFile) -> Result<Option<(Recovered, bool)>> {
    let Some(scan) = scan(file)? else {
        return Ok(None);
    };
    if scan.complete {
        return Ok(Some((scan.report, false)));
    }
    ensure!(
        scan.report.tracks.iter().any(|t| t.samples > 0),
        "no complete fragment reached the file"
    );
    if let Some(at) = scan.final_at {
        // The completed index may not yet be durable (a process crash,
        // rather than a power loss). Sync it before publishing its header.
        file.sync_data()?;
        file.write_all_at(&mdat_header(at - scan.start), scan.start)?;
        file.sync_data()?;
    } else {
        if scan.len > scan.committed_end {
            // A torn trailer can be only one zero byte short of valid,
            // and the next moov append begins with zero. Permanently seal
            // the rejected tail BEFORE any append can complete it. A
            // one-byte positional write has only before/after kill states.
            let marker_at = add(scan.committed_end, 4)?;
            add(marker_at, 1)?;
            file.write_all_at(&[ABANDONED_KIND], marker_at)?;
            // Persist the seal before finalize() appends moov so a second
            // power loss cannot land moov's leading zero without the marker.
            file.sync_data()?;
        }
        // Sealing a header shorter than five bytes extends the file. Do
        // not overwrite that marker by seeking to the old scan length.
        let len = file.metadata()?.len();
        ensure!(len >= scan.len, "media file shrank during recovery");
        finalize(file, len, scan.start, &scan.final_moov)?;
    }
    Ok(Some((scan.report, true)))
}

struct Scan {
    container: Container,
    created: u64,
    tracks: Vec<Track>,
    report: Recovered,
    len: u64,
    committed_end: u64,
    start: u64,
    final_at: Option<u64>,
    final_moov: Vec<u8>,
    complete: bool,
}

/// Distinct from a missing, partial, damaged or foreign file. Only the exact
/// header written by `from_file`, without a single trailing byte, qualifies.
#[derive(Debug)]
pub(crate) struct EmptyReservation;
impl std::fmt::Display for EmptyReservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("movie contains only the reservation header; no complete fragment index reached the file")
    }
}
impl std::error::Error for EmptyReservation {}

fn scan(file: &MediaFile) -> Result<Option<Scan>> {
    let len = file.metadata()?.len();
    ensure!(
        len <= i64::MAX as u64,
        "media file exceeds supported offsets"
    );
    // Fixed, tiny reads: a foreign ftyp length cannot request an allocation.
    let mut format = None;
    for container in [Container::Mov, Container::Mp4] {
        let expected = ftyp(container);
        if len >= expected.len() as u64 {
            let actual = read_range(file, 0, expected.len() as u64)?;
            if actual == expected {
                format = Some((container, expected.len() as u64));
                break;
            }
        }
    }
    let Some((container, start)) = format else {
        return Ok(None);
    };
    let probe = add(start, PLACEHOLDER as u64)?;
    if len == probe && read_range(file, start, PLACEHOLDER as u64)? == placeholder() {
        return Err(EmptyReservation.into());
    }
    ensure!(
        len >= add(probe, 8)?,
        "no complete fragment index reached the file"
    );
    let mut placeholder = [0u8; PLACEHOLDER];
    file.read_exact_at(&mut placeholder, start)?;
    let (size, kind, header) = read_header(file, probe, len)?;
    ensure!(
        kind == *b"moov" && size >= header && size <= len - probe,
        "incomplete initial moov"
    );
    ensure!(header == 8, "initial moov does not match this format");
    ensure!(
        size <= MAX_INITIAL_MOOV as u64,
        "initial moov exceeds {MAX_INITIAL_MOOV} bytes"
    );
    let body = read_range(file, add(probe, header)?, size - header)?;
    let tracks = parse_tracks(&body)?;
    let created = parse_created(&body)?;
    let initial = moov(container, &tracks, None, created)?;
    ensure!(
        size == initial.len() as u64 && body == initial[8..],
        "initial moov does not match this format"
    );
    let first_fragment = add(probe, size)?;
    // A torn final footer can itself be extended by a later repair append.
    // Do not use any of its fields to bound the scan. Commit trailers alone
    // establish the prefix; only then can the canonical final index be
    // compared with the suffix of this file.
    let limit = len;
    let mut samples: Vec<TrackIndex> = (0..tracks.len()).map(|_| TrackIndex::default()).collect();
    let mut index = Vec::new();
    let mut projections = Vec::with_capacity(tracks.len());
    let mut fragments = 0u32;
    let mut total = 0usize;
    let mut pos = first_fragment;
    while limit.saturating_sub(pos) >= 8 {
        let mut header = [0u8; 8];
        file.read_exact_at(&mut header, pos)?;
        // This must precede ALL size, data and trailer interpretation.
        // Appended bytes can make an abandoned trailer appear whole, but
        // can never undo this single-byte boundary marker.
        if header[4] == ABANDONED_KIND {
            break;
        }
        // The commit, not the publication kind, is authoritative. This
        // also accepts suffix/sector tears such as fref, frof and foof.
        let size = u64::from(be32(&header, 0)?);
        if !(8..=MAX_INDEX as u64).contains(&size) {
            break;
        }
        if size > limit - pos {
            break;
        }
        let mdat = add(pos, size)?;
        if limit.saturating_sub(mdat) < 8 {
            break;
        }
        let mut data_header = [0u8; 8];
        file.read_exact_at(&mut data_header, mdat)?;
        let data_size = u64::from(be32(&data_header, 0)?);
        if &data_header[4..8] != b"mdat"
            || data_size < 8
            || size
                .checked_add(data_size)
                .is_none_or(|n| n > i32::MAX as u64)
        {
            break;
        }
        if data_size > limit - mdat {
            break;
        }
        let data_start = add(mdat, 8)?;
        let data_end = add(mdat, data_size)?;
        if limit - data_end < FRAGMENT_COMMIT as u64 {
            break;
        }
        let mut commit = [0u8; FRAGMENT_COMMIT];
        file.read_exact_at(&mut commit, data_end)?;
        let sequence = fragments
            .checked_add(1)
            .context("fragment count overflow")?;
        // Check the fixed trailer prefix before allocating or reading up to
        // MAX_INDEX bytes of an unverified or torn fragment index.
        if commit[..32] != fragment_commit_prefix(sequence, pos, data_end) {
            break;
        }
        let index_len = size as usize;
        if index_len > index.len() {
            index
                .try_reserve(index_len - index.len())
                .context("reserving fragment index buffer")?;
        }
        index.resize(index_len, 0);
        index[..4].copy_from_slice(&header[..4]);
        index[4..8].copy_from_slice(b"moof");
        file.read_exact_at(&mut index[8..], add(pos, 8)?)?;
        let digest = Sha256::digest(&index);
        if commit[32..] != digest[..] {
            break;
        }
        // All file reads are above this validation-only boundary, so an
        // I/O failure propagates instead of being mistaken for a bad tail.
        let span = FragmentSpan {
            moof_offset: pos,
            data_start,
            data_end,
            sequence,
        };
        let Ok((pending, added)) =
            parse_moof(&index[8..], span, &tracks, &samples, MAX_SAMPLES - total)
        else {
            break;
        };
        projections.clear();
        projections.extend(samples.iter().map(TrackIndex::projection));
        for traf in &pending {
            projections[traf.track] = traf.projection;
        }
        if !final_moov_bound(&tracks, &projections).is_ok_and(|n| n <= MAX_INDEX) {
            break;
        }
        // Reserve outside the validation break so allocation failure propagates.
        for traf in &pending {
            samples[traf.track].reserve(&traf.projection)?;
        }
        for traf in &pending {
            let saved = &mut samples[traf.track];
            let mut at = traf.first_offset;
            let mut time = traf.first_time;
            for i in 0..traf.count {
                let p = i * traf.stride;
                let duration = be32(traf.entries, p)?;
                let sample_size = be32(traf.entries, p + 4)?;
                let sync = !traf.video || be32(traf.entries, p + 8)? == 0x0200_0000;
                saved.push(at, sample_size, time, duration, sync)?;
                at = add(at, u64::from(sample_size))?;
                time = add(time, u64::from(duration))?;
            }
        }
        total += added; // parse_moof bounded it by the remaining budget.
        fragments = sequence;
        pos = add(data_end, FRAGMENT_COMMIT as u64)?;
    }
    drop(index);
    ensure!(
        fragments > 0,
        "no complete verified fragment reached the file"
    );
    let final_moov = moov(container, &tracks, Some(&samples), created)?;
    let final_at = final_moov_at(file, len, pos, &final_moov)?;
    let complete = final_at.is_some_and(|at| placeholder == mdat_header(at - start));
    let mut report = Vec::with_capacity(tracks.len());
    for (track, samples) in tracks.iter().zip(&samples) {
        let end = track_end(track, samples)?;
        report.push(RecoveredTrack {
            video: matches!(track.kind, TrackKind::Video { .. }),
            samples: samples.len(),
            seconds: end as f64 / f64::from(track.timescale),
        });
    }
    Ok(Some(Scan {
        container,
        created,
        tracks,
        len,
        committed_end: pos,
        start,
        final_at,
        final_moov,
        complete,
        report: Recovered {
            fragments,
            tracks: report,
            rebuilt: final_at.is_none(),
            unverified_tail: pos < final_at.unwrap_or(len),
        },
    }))
}

fn final_moov_at(file: &MediaFile, len: u64, minimum: u64, expected: &[u8]) -> Result<Option<u64>> {
    ensure!(
        expected.len() >= FINAL_FOOTER && expected.len() <= MAX_INDEX,
        "invalid canonical final index size"
    );
    let Some(at) = len
        .checked_sub(expected.len() as u64)
        .filter(|at| *at >= minimum)
    else {
        return Ok(None);
    };
    // This is a comparison against trusted, regenerated bytes, not a
    // parse of untrusted footer lengths. A footer missing its last byte
    // followed by another partial moov must remain an uncommitted tail,
    // even if their concatenation happens to look like a complete footer.
    let prefix_len = expected.len() - FINAL_FOOTER;
    let mut footer = [0u8; FINAL_FOOTER];
    file.read_exact_at(&mut footer, len - FINAL_FOOTER as u64)?;
    if footer != expected[prefix_len..] {
        return Ok(None);
    }
    // Stream-compare the prefix in bounded chunks so a large final index does
    // not double peak memory or read past the first differing chunk.
    let mut buf = vec![0u8; prefix_len.min(COMPARE_CHUNK)];
    let mut offset = 0usize;
    while offset < prefix_len {
        let chunk = (prefix_len - offset).min(buf.len());
        file.read_exact_at(&mut buf[..chunk], add(at, offset as u64)?)?;
        if buf[..chunk] != expected[offset..offset + chunk] {
            return Ok(None);
        }
        offset += chunk;
    }
    Ok(Some(at))
}

fn read_header(file: &MediaFile, pos: u64, len: u64) -> Result<(u64, [u8; 4], u64)> {
    ensure!(pos <= len && len - pos >= 8, "box header is cut short");
    let mut head = [0u8; 8];
    file.read_exact_at(&mut head, pos)?;
    let mut size = u64::from(be32(&head, 0)?);
    let kind = head[4..8].try_into().context("box kind")?;
    let mut header = 8;
    if size == 1 {
        if len - pos < 16 {
            return Ok((0, kind, 16));
        }
        let mut large = [0u8; 8];
        file.read_exact_at(&mut large, add(pos, 8)?)?;
        size = u64::from_be_bytes(large);
        header = 16;
    } else {
        ensure!(size != 0, "open-ended boxes are not part of this format");
    }
    Ok((size, kind, header))
}

fn read_range(file: &MediaFile, pos: u64, len: u64) -> Result<Vec<u8>> {
    ensure!(
        len <= MAX_INDEX as u64,
        "index box exceeds {MAX_INDEX} bytes"
    );
    add(pos, len)?;
    let mut data = vec![0u8; len as usize];
    file.read_exact_at(&mut data, pos)?;
    Ok(data)
}

/// Strict, bounded children: malformed tails are errors, not silently
/// missing boxes. Only fixed-depth callers recurse into container boxes.
fn children(body: &[u8]) -> Result<Vec<([u8; 4], &[u8])>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < body.len() {
        ensure!(out.len() < MAX_CHILDREN, "too many child boxes");
        ensure!(body.len() - pos >= 8, "child box header is cut short");
        let size = be32(body, pos)? as usize;
        // Our indexes never need extended or open-ended child boxes.
        ensure!(
            size >= 8 && size <= body.len() - pos,
            "invalid child box length"
        );
        let kind = body[pos + 4..pos + 8].try_into().context("child kind")?;
        out.push((kind, &body[pos + 8..pos + size]));
        pos += size;
    }
    Ok(out)
}

fn find_box<'a>(body: &'a [u8], kind: &[u8; 4]) -> Result<&'a [u8]> {
    let mut found = None;
    for (k, data) in children(body)? {
        if &k == kind {
            ensure!(
                found.is_none(),
                "duplicate {} box",
                String::from_utf8_lossy(kind)
            );
            found = Some(data);
        }
    }
    found.with_context(|| format!("missing {} box", String::from_utf8_lossy(kind)))
}

fn be16(data: &[u8], at: usize) -> Result<u16> {
    let end = at.checked_add(2).context("index offset overflow")?;
    Ok(u16::from_be_bytes(
        data.get(at..end).context("short u16 field")?.try_into()?,
    ))
}

fn be32(data: &[u8], at: usize) -> Result<u32> {
    let end = at.checked_add(4).context("index offset overflow")?;
    Ok(u32::from_be_bytes(
        data.get(at..end).context("short u32 field")?.try_into()?,
    ))
}

fn be64(data: &[u8], at: usize) -> Result<u64> {
    let end = at.checked_add(8).context("index offset overflow")?;
    Ok(u64::from_be_bytes(
        data.get(at..end).context("short u64 field")?.try_into()?,
    ))
}

fn parse_created(moov: &[u8]) -> Result<u64> {
    let mvhd = find_box(moov, b"mvhd")?;
    match be32(mvhd, 0)? {
        0 => Ok(u64::from(be32(mvhd, 4)?)),
        0x0100_0000 => be64(mvhd, 4),
        _ => bail!("unsupported mvhd version or flags"),
    }
}

fn parse_tracks(moov: &[u8]) -> Result<Vec<Track>> {
    let mut tracks = Vec::new();
    let mut entry_bytes = 0usize;
    for (kind, trak) in children(moov)? {
        if kind != *b"trak" {
            continue;
        }
        ensure!(tracks.len() < MAX_TRACKS, "too many tracks");
        let tkhd = find_box(trak, b"tkhd")?;
        let (id_at, size_at) = match be32(tkhd, 0)? {
            0x0000_000f => (12, 76),
            0x0100_000f => (20, 88),
            _ => bail!("unsupported tkhd version or flags"),
        };
        ensure!(
            be32(tkhd, id_at)? as usize == tracks.len() + 1,
            "fragment track ids must be 1..n in order"
        );
        let mdia = find_box(trak, b"mdia")?;
        let mdhd = find_box(mdia, b"mdhd")?;
        let timescale = match be32(mdhd, 0)? {
            0 => be32(mdhd, 12)?,
            0x0100_0000 => be32(mdhd, 20)?,
            _ => bail!("unsupported mdhd version or flags"),
        };
        let hdlr = find_box(mdia, b"hdlr")?;
        let handler = hdlr.get(8..12).context("short handler")?;
        let minf = find_box(mdia, b"minf")?;
        let stbl = find_box(minf, b"stbl")?;
        let stsd = find_box(stbl, b"stsd")?;
        ensure!(
            be32(stsd, 0)? == 0 && be32(stsd, 4)? == 1,
            "expected one sample description"
        );
        let entry = stsd.get(8..).context("missing sample entry")?;
        ensure!(entry.len() <= MAX_ENTRY, "sample entry too large");
        entry_bytes = entry_bytes
            .checked_add(entry.len())
            .context("sample entries overflow")?;
        ensure!(
            entry_bytes <= MAX_ENTRIES,
            "sample descriptions exceed budget"
        );
        let kind = match handler {
            b"vide" => TrackKind::Video {
                width: (be32(tkhd, size_at)? >> 16) as u16,
                height: (be32(tkhd, size_at + 4)? >> 16) as u16,
            },
            b"soun" => TrackKind::Audio {
                channels: be16(entry, 24)?,
                sample_rate: timescale,
            },
            _ => bail!("unsupported track handler"),
        };
        let timing = find_box(trak, b"isct")?;
        ensure!(
            timing.len() == 20 && be32(timing, 0)? == 0x0100_0000,
            "unsupported isct version, flags or size"
        );
        tracks.push(Track {
            kind,
            timescale,
            sample_entry: entry.to_vec(),
            skip: be64(timing, 4)?,
            fragment_shift: be64(timing, 12)?,
        });
    }
    validate_tracks(&tracks)?;
    Ok(tracks)
}

struct FragmentSpan {
    moof_offset: u64,
    data_start: u64,
    data_end: u64,
    sequence: u32,
}

struct ParsedTraf<'a> {
    track: usize,
    first_time: u64,
    first_offset: u64,
    count: usize,
    stride: usize,
    video: bool,
    entries: &'a [u8],
    projection: TrackProjection,
}

fn parse_moof<'a>(
    moof: &'a [u8],
    span: FragmentSpan,
    tracks: &[Track],
    samples: &[TrackIndex],
    budget: usize,
) -> Result<(Vec<ParsedTraf<'a>>, usize)> {
    let mfhd = find_box(moof, b"mfhd")?;
    ensure!(
        mfhd.len() == 8 && be32(mfhd, 0)? == 0 && be32(mfhd, 4)? == span.sequence,
        "invalid fragment sequence"
    );
    let mut out = Vec::new();
    let mut previous_track = None;
    let mut expected_offset = span.data_start;
    let mut seen = 0usize;
    for (kind, traf) in children(moof)? {
        if kind == *b"mfhd" {
            continue;
        }
        ensure!(kind == *b"traf", "unsupported moof child");
        let boxes = children(traf)?;
        ensure!(boxes.len() == 3, "expected tfhd, tfdt and one trun");
        let tfhd = find_box(traf, b"tfhd")?;
        ensure!(
            tfhd.len() == 12 && be32(tfhd, 0)? == 0x0002_0002 && be32(tfhd, 8)? == 1,
            "unsupported tfhd"
        );
        let track = (be32(tfhd, 4)? as usize)
            .checked_sub(1)
            .filter(|i| *i < tracks.len())
            .context("unknown fragment track")?;
        ensure!(
            previous_track.is_none_or(|p| p < track),
            "duplicate or unordered fragment track"
        );
        previous_track = Some(track);
        let tfdt = find_box(traf, b"tfdt")?;
        ensure!(
            tfdt.len() == 12 && be32(tfdt, 0)? == 0x0100_0000,
            "unsupported tfdt"
        );
        let first_time = be64(tfdt, 4)?
            .checked_sub(tracks[track].fragment_shift)
            .context("tfdt precedes track shift")?;
        let trun = find_box(traf, b"trun")?;
        let full_flags = be32(trun, 0)?;
        ensure!(full_flags >> 24 <= 1, "unsupported trun version");
        let flags = full_flags & 0x00ff_ffff;
        let video = matches!(tracks[track].kind, TrackKind::Video { .. });
        let expected_flags = if video { 0x701 } else { 0x301 };
        ensure!(
            flags == expected_flags || flags == (expected_flags | 0x800),
            "unsupported trun flags"
        );
        let composition = flags & 0x800 != 0;
        let count = be32(trun, 4)? as usize;
        ensure!(
            count > 0 && count <= budget.saturating_sub(seen),
            "fragment sample count exceeds index budget"
        );
        let stride = 8 + usize::from(video) * 4 + usize::from(composition) * 4;
        let bytes = count
            .checked_mul(stride)
            .and_then(|n| n.checked_add(12))
            .context("trun size overflow")?;
        ensure!(
            bytes == trun.len(),
            "trun count does not match its byte length"
        );
        let delta = be32(trun, 8)? as i32;
        let first_offset = span
            .moof_offset
            .checked_add_signed(i64::from(delta))
            .context("trun data offset overflow")?;
        let entries = &trun[12..];
        let mut at = first_offset;
        let mut time = first_time;
        let mut projector = RunProjector::new(&samples[track], first_offset);
        // Validate the entire fragment before retaining ANY sample.
        for i in 0..count {
            let p = i * stride;
            let duration = be32(entries, p)?;
            let size = be32(entries, p + 4)?;
            ensure!(size > 0, "empty encoded sample");
            let end = add(at, u64::from(size))?;
            ensure!(
                at == expected_offset && end <= span.data_end,
                "fragment sample is outside its mdat or overlaps another sample"
            );
            validate_time(time, duration, tracks[track].fragment_shift)?;
            movie_ticks(
                add(time, u64::from(duration))?.saturating_sub(tracks[track].skip),
                tracks[track].timescale,
            )?;
            let sync = if video {
                match be32(entries, p + 8)? {
                    0x0200_0000 => true,
                    0x0101_0000 => false,
                    _ => bail!("unsupported video sample flags"),
                }
            } else {
                true
            };
            if composition {
                ensure!(
                    be32(entries, p + stride - 4)? == 0,
                    "nonzero composition offsets are not supported"
                );
            }
            projector.push(&samples[track], time, duration, sync)?;
            at = end;
            expected_offset = end;
            time = add(time, u64::from(duration))?;
        }
        seen += count;
        out.push(ParsedTraf {
            track,
            first_time,
            first_offset,
            count,
            stride,
            video,
            entries,
            projection: projector.finish(&samples[track]),
        });
    }
    ensure!(!out.is_empty(), "empty fragment index");
    ensure!(
        expected_offset == span.data_end,
        "fragment sample sizes do not cover mdat"
    );
    Ok((out, seen))
}

fn validate_tracks(tracks: &[Track]) -> Result<()> {
    ensure!(
        !tracks.is_empty() && tracks.len() <= MAX_TRACKS,
        "track count must be 1..={MAX_TRACKS}"
    );
    let mut bytes = 0usize;
    for (i, track) in tracks.iter().enumerate() {
        ensure!(
            track.timescale > 0,
            "tracks[{i}].timescale must be positive"
        );
        ensure!(
            track.skip <= i64::MAX as u64 && track.fragment_shift <= i64::MAX as u64,
            "tracks[{i}] timing exceeds signed media time"
        );
        validate_entry(track).with_context(|| format!("tracks[{i}].sample_entry"))?;
        bytes = bytes
            .checked_add(track.sample_entry.len())
            .context("sample entry size overflow")?;
        ensure!(
            bytes <= MAX_ENTRIES,
            "sample entries exceed {MAX_ENTRIES} bytes"
        );
    }
    Ok(())
}

fn validate_entry(track: &Track) -> Result<()> {
    let entry = &track.sample_entry;
    ensure!(
        entry.len() >= 16 && entry.len() <= MAX_ENTRY,
        "invalid sample entry length"
    );
    ensure!(
        be32(entry, 0)? as usize == entry.len() && be16(entry, 14)? == 1,
        "invalid sample entry header or data reference"
    );
    match track.kind {
        TrackKind::Video { width, height } => {
            ensure!(width > 0 && height > 0, "video dimensions must be positive");
            ensure!(
                entry.len() >= 86 && be16(entry, 32)? == width && be16(entry, 34)? == height,
                "video sample entry dimensions disagree"
            );
            let (config, minimum, length_at) = match &entry[4..8] {
                b"avc1" => (b"avcC", 7, 4),
                b"hvc1" => (b"hvcC", 23, 21),
                _ => bail!("video sample entry must be avc1 or hvc1"),
            };
            let atoms = &entry[86..];
            let data = find_box(atoms, config)?;
            ensure!(
                data.len() >= minimum && data[0] == 1 && data[length_at] & 3 == 3,
                "codec configuration must be version 1 with four-byte NAL lengths"
            );
            let colour = find_box(atoms, b"colr")?;
            ensure!(colour == rec709(), "only Rec. 709 nclc colour is supported");
            // SPS/PPS/VPS contents remain the producer's codec contract;
            // this module does not decode or reinterpret compressed media.
        }
        TrackKind::Audio {
            channels,
            sample_rate,
        } => {
            ensure!(
                sample_rate == MOVIE_TIMESCALE
                    && track.timescale == sample_rate
                    && (1..=2).contains(&channels),
                "AAC LC requires 48000 Hz and one or two channels"
            );
            // This version uses a generated, two-byte AAC-LC ASC. Reject a
            // description which advertises a different codec/rate/layout.
            let expected = aac_sample_entry(Container::Mp4, channels, sample_rate)?;
            if entry != &expected {
                ensure!(
                    entry == &aac_sample_entry(Container::Mov, channels, sample_rate)?,
                    "unsupported AAC sample description"
                );
            }
        }
    }
    Ok(())
}

fn track_end(track: &Track, samples: &TrackIndex) -> Result<u64> {
    if samples.is_empty() {
        return Ok(0);
    }
    Ok(add(samples.last_time, u64::from(samples.last_duration))?.saturating_sub(track.skip))
}

/// Round once at movie precision. u128 avoids multiplying u64 timestamps
/// by the movie timescale before division.
fn movie_ticks(ticks: u64, timescale: u32) -> Result<u64> {
    ensure!(timescale > 0, "zero timescale");
    let value = (u128::from(ticks) * u128::from(MOVIE_TIMESCALE) + u128::from(timescale / 2))
        / u128::from(timescale);
    u64::try_from(value).context("movie duration overflow")
}

// Box builders. Index callers bound their counts and byte sizes before
// allocating; these boxes are all below MAX_INDEX, hence use 32-bit sizes.

fn box_header(kind: &[u8; 4], size: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    if size > u64::from(u32::MAX) {
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(&size.to_be_bytes());
    } else {
        out.extend_from_slice(&(size as u32).to_be_bytes());
        out.extend_from_slice(kind);
    }
    out
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = box_header(kind, body.len() as u64 + 8);
    out.extend_from_slice(body);
    out
}

fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut inner = Vec::with_capacity(body.len() + 4);
    inner.extend_from_slice(&((u32::from(version) << 24) | (flags & 0xff_ffff)).to_be_bytes());
    inner.extend_from_slice(body);
    boxed(kind, &inner)
}

fn begin_box(out: &mut Vec<u8>, kind: &[u8; 4]) -> usize {
    let at = out.len();
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(kind);
    at
}

fn begin_full(out: &mut Vec<u8>, kind: &[u8; 4], version: u8, flags: u32) -> usize {
    let at = begin_box(out, kind);
    out.extend_from_slice(&((u32::from(version) << 24) | (flags & 0xff_ffff)).to_be_bytes());
    at
}

fn end_box(out: &mut [u8], at: usize) {
    let size = u32::try_from(out.len() - at).expect("index box fits 32-bit size");
    out[at..at + 4].copy_from_slice(&size.to_be_bytes());
}

fn placeholder() -> [u8; PLACEHOLDER] {
    let mut out = [0u8; PLACEHOLDER];
    out[..4].copy_from_slice(&(PLACEHOLDER as u32).to_be_bytes());
    out[4..8].copy_from_slice(b"free");
    out
}

pub(crate) fn reservation_header(container: Container) -> Vec<u8> {
    let mut bytes = ftyp(container);
    bytes.extend_from_slice(&placeholder());
    bytes
}

fn ftyp(container: Container) -> Vec<u8> {
    let mut body = Vec::new();
    match container {
        Container::Mov => {
            body.extend_from_slice(b"qt  ");
            body.extend_from_slice(&0u32.to_be_bytes());
            body.extend_from_slice(b"qt  ");
        }
        Container::Mp4 => {
            body.extend_from_slice(b"mp42");
            body.extend_from_slice(&1u32.to_be_bytes());
            body.extend_from_slice(b"mp42mp41isomiso6");
        }
    }
    body.extend_from_slice(ISOCAST_BRAND);
    boxed(b"ftyp", &body)
}

fn moov(
    container: Container,
    tracks: &[Track],
    samples: Option<&[TrackIndex]>,
    created: u64,
) -> Result<Vec<u8>> {
    let mut duration = 0;
    let mut fragment_end = 0;
    let estimate = if let Some(samples) = samples {
        ensure!(
            samples.len() == tracks.len(),
            "sample table track count changed"
        );
        let count = samples
            .iter()
            .try_fold(0usize, |count, track| count.checked_add(track.len()))
            .context("sample count overflow")?;
        ensure!(count <= MAX_SAMPLES, "sample index exceeds budget");
        let projections: Vec<TrackProjection> =
            samples.iter().map(TrackIndex::projection).collect();
        let estimate = final_moov_bound(tracks, &projections)?;
        ensure!(estimate <= MAX_INDEX, "final index exceeds byte budget");
        for (track, index) in tracks.iter().zip(samples) {
            duration = duration.max(movie_ticks(track_end(track, index)?, track.timescale)?);
            if !index.is_empty() {
                fragment_end = fragment_end.max(index.last_end);
            }
        }
        if fragment_end > 0 {
            // Sample ranges cover each complete mdat exactly. The last
            // sample's end is followed by the fixed-size commit trailer,
            // which is part of the committed prefix, not media payload.
            fragment_end = add(fragment_end, FRAGMENT_COMMIT as u64)?;
        }
        estimate
    } else {
        let entries = tracks
            .iter()
            .try_fold(0usize, |sum, track| {
                sum.checked_add(track.sample_entry.len())
            })
            .context("sample entries overflow")?;
        let estimate = tracks
            .len()
            .checked_mul(TRACK_FIXED_OVERHEAD)
            .and_then(|n| n.checked_add(entries))
            .and_then(|n| n.checked_add(4096))
            .context("index size overflow")?;
        ensure!(
            estimate <= MAX_INITIAL_MOOV,
            "initial movie index exceeds byte budget"
        );
        estimate
    };
    let mut out = Vec::new();
    out.try_reserve_exact(estimate)
        .context("reserving movie index")?;
    let moov_at = begin_box(&mut out, b"moov");
    write_mvhd(&mut out, duration, tracks.len() as u32 + 1, created);
    for (i, track) in tracks.iter().enumerate() {
        let track_samples = samples.map(|s| &s[i]);
        if track_samples.is_some_and(TrackIndex::is_empty) {
            continue;
        }
        write_trak(
            &mut out,
            container,
            i as u32 + 1,
            track,
            track_samples,
            created,
        )?;
    }
    if samples.is_none() {
        let mvex = begin_box(&mut out, b"mvex");
        for i in 0..tracks.len() {
            let trex = begin_full(&mut out, b"trex", 0, 0);
            out.extend_from_slice(&(i as u32 + 1).to_be_bytes());
            out.extend_from_slice(&1u32.to_be_bytes());
            out.extend_from_slice(&[0u8; 12]);
            end_box(&mut out, trex);
        }
        end_box(&mut out, mvex);
    } else {
        let size = out.len() + FINAL_FOOTER;
        let isfn = begin_full(&mut out, b"isfn", 1, 0);
        out.extend_from_slice(&(size as u64).to_be_bytes());
        out.extend_from_slice(&fragment_end.to_be_bytes());
        end_box(&mut out, isfn);
        debug_assert_eq!(out.len(), size);
    }
    end_box(&mut out, moov_at);
    debug_assert!(out.len() <= estimate);
    ensure!(out.len() <= MAX_INDEX, "movie index exceeds byte budget");
    Ok(out)
}

const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

/// Seconds since the QuickTime/ISO epoch (1904-01-01).
pub fn movie_time(time: SystemTime) -> u64 {
    const UNIX_FROM_1904: u64 = 2_082_844_800;
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs().saturating_add(UNIX_FROM_1904))
}

fn wide(duration: u64, created: u64) -> bool {
    duration > u64::from(u32::MAX) || created > u64::from(u32::MAX)
}

fn times(body: &mut Vec<u8>, v1: bool, created: u64) {
    for _ in 0..2 {
        if v1 {
            body.extend_from_slice(&created.to_be_bytes());
        } else {
            body.extend_from_slice(&(created as u32).to_be_bytes());
        }
    }
}

fn write_mvhd(out: &mut Vec<u8>, duration: u64, next_track: u32, created: u64) {
    let v1 = wide(duration, created);
    let at = begin_full(out, b"mvhd", u8::from(v1), 0);
    times(out, v1, created);
    out.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
    if v1 {
        out.extend_from_slice(&duration.to_be_bytes());
    } else {
        out.extend_from_slice(&(duration as u32).to_be_bytes());
    }
    out.extend_from_slice(&0x1_0000u32.to_be_bytes());
    out.extend_from_slice(&0x100u16.to_be_bytes());
    out.extend_from_slice(&[0u8; 10]);
    for m in MATRIX {
        out.extend_from_slice(&m.to_be_bytes());
    }
    out.extend_from_slice(&[0u8; 24]);
    out.extend_from_slice(&next_track.to_be_bytes());
    end_box(out, at);
}

fn write_trak(
    out: &mut Vec<u8>,
    container: Container,
    id: u32,
    track: &Track,
    samples: Option<&TrackIndex>,
    created: u64,
) -> Result<()> {
    let mut media_duration = 0;
    let mut first = 0;
    let mut presented = 0;
    if let Some(samples) = samples {
        ensure!(!samples.is_empty(), "empty final track");
        first = samples.first_time;
        media_duration = add(samples.last_time, u64::from(samples.last_duration))?
            .checked_sub(first)
            .context("track time reversed")?;
        presented = movie_ticks(track_end(track, samples)?, track.timescale)?;
    }
    let trak_at = begin_box(out, b"trak");
    write_tkhd(out, id, track, presented, created);
    let isct = begin_full(out, b"isct", 1, 0);
    out.extend_from_slice(&track.skip.to_be_bytes());
    out.extend_from_slice(&track.fragment_shift.to_be_bytes());
    end_box(out, isct);
    if samples.is_some() {
        // stts always begins at zero. Keep a late first DTS as an empty
        // edit, then skip only priming that precedes the real media start.
        let leading = movie_ticks(first.saturating_sub(track.skip), track.timescale)?;
        let skip = track.skip.saturating_sub(first);
        let active = presented
            .checked_sub(leading)
            .context("invalid track edit extent")?;
        let v1 = presented > u64::from(u32::MAX) || skip > i32::MAX as u64;
        let edts = begin_box(out, b"edts");
        let elst = begin_full(out, b"elst", u8::from(v1), 0);
        out.extend_from_slice(&(if leading > 0 { 2u32 } else { 1u32 }).to_be_bytes());
        if leading > 0 {
            edit(out, v1, leading, -1);
        }
        edit(out, v1, active, skip as i64);
        end_box(out, elst);
        end_box(out, edts);
    }
    let mdia = begin_box(out, b"mdia");
    write_mdhd(out, track.timescale, media_duration, created);
    let (handler, name): (&[u8; 4], &str) = match track.kind {
        TrackKind::Video { .. } => (b"vide", "VideoHandler"),
        TrackKind::Audio { .. } => (b"soun", "SoundHandler"),
    };
    write_hdlr(out, container, handler, name);
    let minf = begin_box(out, b"minf");
    match track.kind {
        TrackKind::Video { .. } => {
            let vmhd = begin_full(out, b"vmhd", 0, 1);
            out.extend_from_slice(&[0u8; 8]);
            end_box(out, vmhd);
        }
        TrackKind::Audio { .. } => {
            let smhd = begin_full(out, b"smhd", 0, 0);
            out.extend_from_slice(&[0u8; 4]);
            end_box(out, smhd);
        }
    }
    if container == Container::Mov {
        write_hdlr(out, container, b"alis", "DataHandler");
    }
    let dinf = begin_box(out, b"dinf");
    let dref = begin_full(out, b"dref", 0, 0);
    out.extend_from_slice(&1u32.to_be_bytes());
    let entry_kind = match container {
        Container::Mov => b"alis",
        Container::Mp4 => b"url ",
    };
    let entry = begin_full(out, entry_kind, 0, 1);
    end_box(out, entry);
    end_box(out, dref);
    end_box(out, dinf);
    write_stbl(out, track, samples);
    end_box(out, minf);
    end_box(out, mdia);
    end_box(out, trak_at);
    Ok(())
}

fn edit(body: &mut Vec<u8>, v1: bool, duration: u64, time: i64) {
    if v1 {
        body.extend_from_slice(&duration.to_be_bytes());
        body.extend_from_slice(&time.to_be_bytes());
    } else {
        body.extend_from_slice(&(duration as u32).to_be_bytes());
        body.extend_from_slice(&(time as i32).to_be_bytes());
    }
    body.extend_from_slice(&0x1_0000u32.to_be_bytes());
}

fn write_tkhd(out: &mut Vec<u8>, id: u32, track: &Track, duration: u64, created: u64) {
    let v1 = wide(duration, created);
    let at = begin_full(out, b"tkhd", u8::from(v1), 0xf);
    times(out, v1, created);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&[0u8; 4]);
    if v1 {
        out.extend_from_slice(&duration.to_be_bytes());
    } else {
        out.extend_from_slice(&(duration as u32).to_be_bytes());
    }
    out.extend_from_slice(&[0u8; 8]);
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    let volume: u16 = match track.kind {
        TrackKind::Video { .. } => 0,
        TrackKind::Audio { .. } => 0x100,
    };
    out.extend_from_slice(&volume.to_be_bytes());
    out.extend_from_slice(&[0u8; 2]);
    for m in MATRIX {
        out.extend_from_slice(&m.to_be_bytes());
    }
    let (width, height) = match track.kind {
        TrackKind::Video { width, height } => (u32::from(width) << 16, u32::from(height) << 16),
        TrackKind::Audio { .. } => (0, 0),
    };
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    end_box(out, at);
}

fn write_mdhd(out: &mut Vec<u8>, timescale: u32, duration: u64, created: u64) {
    let v1 = wide(duration, created);
    let at = begin_full(out, b"mdhd", u8::from(v1), 0);
    times(out, v1, created);
    out.extend_from_slice(&timescale.to_be_bytes());
    if v1 {
        out.extend_from_slice(&duration.to_be_bytes());
    } else {
        out.extend_from_slice(&(duration as u32).to_be_bytes());
    }
    out.extend_from_slice(&0x55c4u16.to_be_bytes());
    out.extend_from_slice(&[0u8; 2]);
    end_box(out, at);
}

fn write_hdlr(out: &mut Vec<u8>, container: Container, handler: &[u8; 4], name: &str) {
    let at = begin_full(out, b"hdlr", 0, 0);
    match container {
        Container::Mov => {
            out.extend_from_slice(if handler == b"alis" { b"dhlr" } else { b"mhlr" });
            out.extend_from_slice(handler);
            out.extend_from_slice(b"appl");
            out.extend_from_slice(&[0u8; 8]);
            out.push(name.len() as u8);
            out.extend_from_slice(name.as_bytes());
        }
        Container::Mp4 => {
            out.extend_from_slice(&[0u8; 4]);
            out.extend_from_slice(handler);
            out.extend_from_slice(&[0u8; 12]);
            out.extend_from_slice(name.as_bytes());
            out.push(0);
        }
    }
    end_box(out, at);
}

fn write_stbl(out: &mut Vec<u8>, track: &Track, samples: Option<&TrackIndex>) {
    let stbl = begin_box(out, b"stbl");
    let stsd = begin_full(out, b"stsd", 0, 0);
    out.extend_from_slice(&1u32.to_be_bytes());
    out.extend_from_slice(&track.sample_entry);
    end_box(out, stsd);
    let empty = TrackIndex::default();
    let index = samples.unwrap_or(&empty);
    // AAC roll -1 lets readers decode the preceding packet at an edit.
    if matches!(track.kind, TrackKind::Audio { .. }) && track.skip > 0 && !index.is_empty() {
        let sgpd = begin_full(out, b"sgpd", 1, 0);
        out.extend_from_slice(b"roll");
        out.extend_from_slice(&2u32.to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&(-1i16).to_be_bytes());
        end_box(out, sgpd);
        let sbgp = begin_full(out, b"sbgp", 0, 0);
        out.extend_from_slice(b"roll");
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&(index.len() as u32).to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes());
        end_box(out, sbgp);
    }
    let stts = begin_full(out, b"stts", 0, 0);
    out.extend_from_slice(&(index.stts.len() as u32).to_be_bytes());
    for &(count, duration) in &index.stts {
        out.extend_from_slice(&count.to_be_bytes());
        out.extend_from_slice(&duration.to_be_bytes());
    }
    end_box(out, stts);
    if matches!(track.kind, TrackKind::Video { .. }) && index.has_non_sync {
        let stss = begin_full(out, b"stss", 0, 0);
        out.extend_from_slice(&(index.stss.len() as u32).to_be_bytes());
        for &sample in &index.stss {
            out.extend_from_slice(&sample.to_be_bytes());
        }
        end_box(out, stss);
    }
    let trailing = index.trailing_stsc();
    let stsc_len = index.stsc.len() + usize::from(trailing.is_some());
    let stsc = begin_full(out, b"stsc", 0, 0);
    out.extend_from_slice(&(stsc_len as u32).to_be_bytes());
    for &(first, count) in index.stsc.iter().chain(trailing.as_ref()) {
        out.extend_from_slice(&first.to_be_bytes());
        out.extend_from_slice(&count.to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes());
    }
    end_box(out, stsc);
    let stsz = begin_full(out, b"stsz", 0, 0);
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&(index.sizes.len() as u32).to_be_bytes());
    for &size in &index.sizes {
        out.extend_from_slice(&size.to_be_bytes());
    }
    end_box(out, stsz);
    if !index.wide_offsets {
        let stco = begin_full(out, b"stco", 0, 0);
        out.extend_from_slice(&(index.chunk_offsets.len() as u32).to_be_bytes());
        for &offset in &index.chunk_offsets {
            out.extend_from_slice(&(offset as u32).to_be_bytes());
        }
        end_box(out, stco);
    } else {
        let co64 = begin_full(out, b"co64", 0, 0);
        out.extend_from_slice(&(index.chunk_offsets.len() as u32).to_be_bytes());
        for &offset in &index.chunk_offsets {
            out.extend_from_slice(&offset.to_be_bytes());
        }
        end_box(out, co64);
    }
    end_box(out, stbl);
}

fn sample_flags(sync: bool) -> u32 {
    if sync { 0x0200_0000 } else { 0x0101_0000 }
}

/// Exact serialized byte length of `moof`: 8-byte header + 16-byte `mfhd` +
/// `68 + n * stride` per non-empty `traf` (`traf` 8 + `tfhd` 20 + `tfdt` 20 +
/// `trun` header 20).
fn moof_len(tracks: &[Track], parts: &[FragmentTrack<'_>]) -> Result<usize> {
    let mut len = 8usize + 16;
    for (track, part) in tracks.iter().zip(parts) {
        if part.samples.is_empty() {
            continue;
        }
        let stride = if matches!(track.kind, TrackKind::Video { .. }) {
            12
        } else {
            8
        };
        let traf = part
            .samples
            .len()
            .checked_mul(stride)
            .and_then(|n| n.checked_add(68))
            .context("fragment index size overflow")?;
        len = len
            .checked_add(traf)
            .context("fragment index size overflow")?;
    }
    ensure!(len <= MAX_INDEX, "fragment index exceeds byte budget");
    Ok(len)
}

fn moof(
    sequence: u32,
    tracks: &[Track],
    parts: &[FragmentTrack<'_>],
    data_start: u64,
    expected_len: usize,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    // Leave 8 bytes of spare capacity for the immediately appended mdat header.
    out.try_reserve_exact(expected_len + 8)
        .context("reserving fragment index")?;
    let moof_at = begin_box(&mut out, b"moof");
    let mfhd = begin_full(&mut out, b"mfhd", 0, 0);
    out.extend_from_slice(&sequence.to_be_bytes());
    end_box(&mut out, mfhd);
    let mut data_offset = data_start;
    for (i, part) in parts.iter().enumerate() {
        if part.samples.is_empty() {
            continue;
        }
        let track = &tracks[i];
        let video = matches!(track.kind, TrackKind::Video { .. });
        let traf = begin_box(&mut out, b"traf");
        let tfhd = begin_full(&mut out, b"tfhd", 0, 0x2_0002);
        out.extend_from_slice(&(i as u32 + 1).to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes());
        end_box(&mut out, tfhd);
        let first_time = add(part.samples[0].1, track.fragment_shift)?;
        let tfdt = begin_full(&mut out, b"tfdt", 1, 0);
        out.extend_from_slice(&first_time.to_be_bytes());
        end_box(&mut out, tfdt);
        let flags = if video { 0x701 } else { 0x301 };
        let trun = begin_full(&mut out, b"trun", 0, flags);
        out.extend_from_slice(&(part.samples.len() as u32).to_be_bytes());
        let offset = i32::try_from(data_offset).context("fragment data offset exceeds i32")?;
        out.extend_from_slice(&offset.to_be_bytes());
        for (j, &(size, time, duration, sync)) in part.samples.iter().enumerate() {
            let duration = match part.samples.get(j + 1) {
                Some(next) => next_duration(time, next.1)?,
                None => duration,
            };
            out.extend_from_slice(&duration.to_be_bytes());
            out.extend_from_slice(&size.to_be_bytes());
            if video {
                out.extend_from_slice(&sample_flags(sync).to_be_bytes());
            }
        }
        end_box(&mut out, trun);
        end_box(&mut out, traf);
        data_offset = add(data_offset, part.data.len() as u64)?;
    }
    end_box(&mut out, moof_at);
    ensure!(out.len() == expected_len, "fragment index length mismatch");
    Ok(out)
}

fn rec709() -> Vec<u8> {
    let mut colour = b"nclc".to_vec();
    for _ in 0..3 {
        colour.extend_from_slice(&1u16.to_be_bytes());
    }
    colour
}

/// Four-byte length-prefixed avc1/hvc1, with producer-supplied avcC/hvcC
/// and Rec. 709 tags. This does not convert Annex B or inspect pictures.
pub fn video_sample_entry(
    fourcc: [u8; 4],
    width: u16,
    height: u16,
    depth: u16,
    name: &str,
    atoms: &[([u8; 4], Vec<u8>)],
) -> Result<Vec<u8>> {
    ensure!(
        atoms.len() < MAX_CHILDREN,
        "too many video configuration atoms"
    );
    let mut bytes = 86usize;
    for (_, data) in atoms {
        bytes = bytes
            .checked_add(data.len())
            .and_then(|n| n.checked_add(8))
            .context("video entry overflow")?;
    }
    ensure!(
        bytes <= MAX_ENTRY - 18,
        "video sample entry exceeds byte budget"
    );
    let mut body = Vec::new();
    body.extend_from_slice(&[0u8; 6]);
    body.extend_from_slice(&1u16.to_be_bytes());
    body.extend_from_slice(&[0u8; 16]);
    body.extend_from_slice(&width.to_be_bytes());
    body.extend_from_slice(&height.to_be_bytes());
    body.extend_from_slice(&0x48_0000u32.to_be_bytes());
    body.extend_from_slice(&0x48_0000u32.to_be_bytes());
    body.extend_from_slice(&[0u8; 4]);
    body.extend_from_slice(&1u16.to_be_bytes());
    let mut compressor = [0u8; 32];
    let name = name.as_bytes();
    let n = name.len().min(31);
    compressor[0] = n as u8;
    compressor[1..1 + n].copy_from_slice(&name[..n]);
    body.extend_from_slice(&compressor);
    body.extend_from_slice(&depth.to_be_bytes());
    body.extend_from_slice(&0xffffu16.to_be_bytes());
    let mut has_colr = false;
    for (kind, data) in atoms {
        has_colr |= kind == b"colr";
        body.extend(boxed(kind, data));
    }
    if !has_colr {
        body.extend(boxed(b"colr", &rec709()));
    }
    let entry = boxed(&fourcc, &body);
    let track = Track {
        kind: TrackKind::Video { width, height },
        timescale: 1,
        sample_entry: entry,
        skip: 0,
        fragment_shift: 0,
    };
    validate_entry(&track)?;
    Ok(track.sample_entry)
}

/// AAC LC only: generated ASC for 48000 Hz, mono or stereo. The producer
/// supplies priming separately in Track; no Apple encoder delay is assumed.
pub fn aac_sample_entry(container: Container, channels: u16, sample_rate: u32) -> Result<Vec<u8>> {
    ensure!(
        sample_rate == 48_000 && (1..=2).contains(&channels),
        "AAC LC requires 48000 Hz and one or two channels"
    );
    let mut body = Vec::new();
    body.extend_from_slice(&[0u8; 6]);
    body.extend_from_slice(&1u16.to_be_bytes());
    let esds = esds(channels);
    match container {
        Container::Mov => {
            body.extend_from_slice(&1u16.to_be_bytes());
            body.extend_from_slice(&[0u8; 6]);
            body.extend_from_slice(&channels.to_be_bytes());
            body.extend_from_slice(&16u16.to_be_bytes());
            body.extend_from_slice(&0xfffeu16.to_be_bytes());
            body.extend_from_slice(&[0u8; 2]);
            body.extend_from_slice(&(sample_rate << 16).to_be_bytes());
            body.extend_from_slice(&1024u32.to_be_bytes());
            body.extend_from_slice(&0u32.to_be_bytes());
            body.extend_from_slice(&1u32.to_be_bytes());
            body.extend_from_slice(&2u32.to_be_bytes());
            let mut wave = boxed(b"frma", b"mp4a");
            wave.extend(boxed(b"mp4a", &[0u8; 4]));
            wave.extend(&esds);
            wave.extend_from_slice(&[0u8; 8]);
            body.extend(boxed(b"wave", &wave));
        }
        Container::Mp4 => {
            body.extend_from_slice(&[0u8; 8]);
            body.extend_from_slice(&channels.to_be_bytes());
            body.extend_from_slice(&16u16.to_be_bytes());
            body.extend_from_slice(&[0u8; 4]);
            body.extend_from_slice(&(sample_rate << 16).to_be_bytes());
            body.extend(&esds);
        }
    }
    Ok(boxed(b"mp4a", &body))
}

fn esds(channels: u16) -> Vec<u8> {
    // AudioSpecificConfig: AAC LC (2), 48000 Hz (3), channel layout.
    let config = ((2u16 << 11) | (3u16 << 7) | (channels << 3)).to_be_bytes();
    let descriptor = |tag: u8, body: &[u8]| {
        let mut out = vec![tag, 0x80, 0x80, 0x80, body.len() as u8];
        out.extend_from_slice(body);
        out
    };
    let specific = descriptor(0x05, &config);
    let mut decoder = vec![0x40, 0x15, 0, 0, 0];
    let bitrate: u32 = 128_000 * u32::from(channels);
    decoder.extend_from_slice(&bitrate.to_be_bytes());
    decoder.extend_from_slice(&bitrate.to_be_bytes());
    decoder.extend(specific);
    let decoder = descriptor(0x04, &decoder);
    let mut es = vec![0, 0, 0];
    es.extend(decoder);
    es.extend(descriptor(0x06, &[0x02]));
    full(b"esds", 0, 0, &descriptor(0x03, &es))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "isocast-mux-{label}-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    fn sample_avcc() -> Vec<u8> {
        vec![
            1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 2, 0x67, 0x64, 1, 0, 2, 0x68, 0xeb,
        ]
    }

    fn sample_tracks(container: Container) -> Vec<Track> {
        vec![
            Track {
                kind: TrackKind::Video {
                    width: 160,
                    height: 90,
                },
                timescale: 60_000,
                sample_entry: video_sample_entry(
                    *b"avc1",
                    160,
                    90,
                    24,
                    "H.264",
                    &[(*b"avcC", sample_avcc())],
                )
                .unwrap(),
                skip: 0,
                fragment_shift: 1280,
            },
            Track {
                kind: TrackKind::Audio {
                    channels: 2,
                    sample_rate: MOVIE_TIMESCALE,
                },
                timescale: MOVIE_TIMESCALE,
                sample_entry: aac_sample_entry(container, 2, MOVIE_TIMESCALE).unwrap(),
                skip: 1024,
                fragment_shift: 0,
            },
            Track {
                kind: TrackKind::Audio {
                    channels: 1,
                    sample_rate: MOVIE_TIMESCALE,
                },
                timescale: MOVIE_TIMESCALE,
                sample_entry: aac_sample_entry(container, 1, MOVIE_TIMESCALE).unwrap(),
                skip: 0,
                fragment_shift: 1024,
            },
        ]
    }

    fn reference_stbl(track: &Track, samples: &[Sample]) -> Vec<u8> {
        let mut body = Vec::new();
        let mut stsd = 1u32.to_be_bytes().to_vec();
        stsd.extend_from_slice(&track.sample_entry);
        body.extend(full(b"stsd", 0, 0, &stsd));
        if matches!(track.kind, TrackKind::Audio { .. }) && track.skip > 0 && !samples.is_empty() {
            let mut sgpd = b"roll".to_vec();
            sgpd.extend_from_slice(&2u32.to_be_bytes());
            sgpd.extend_from_slice(&1u32.to_be_bytes());
            sgpd.extend_from_slice(&(-1i16).to_be_bytes());
            body.extend(full(b"sgpd", 1, 0, &sgpd));
            let mut sbgp = b"roll".to_vec();
            sbgp.extend_from_slice(&1u32.to_be_bytes());
            sbgp.extend_from_slice(&(samples.len() as u32).to_be_bytes());
            sbgp.extend_from_slice(&1u32.to_be_bytes());
            body.extend(full(b"sbgp", 0, 0, &sbgp));
        }
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for s in samples {
            match runs.last_mut() {
                Some((count, dur)) if *dur == s.duration => *count += 1,
                _ => runs.push((1, s.duration)),
            }
        }
        let mut stts = (runs.len() as u32).to_be_bytes().to_vec();
        for (count, dur) in runs {
            stts.extend_from_slice(&count.to_be_bytes());
            stts.extend_from_slice(&dur.to_be_bytes());
        }
        body.extend(full(b"stts", 0, 0, &stts));
        if matches!(track.kind, TrackKind::Video { .. }) && samples.iter().any(|s| !s.sync) {
            let count = samples.iter().filter(|s| s.sync).count();
            let mut stss = (count as u32).to_be_bytes().to_vec();
            for (i, s) in samples.iter().enumerate() {
                if s.sync {
                    stss.extend_from_slice(&(i as u32 + 1).to_be_bytes());
                }
            }
            body.extend(full(b"stss", 0, 0, &stss));
        }
        let mut chunks: Vec<(u64, u32)> = Vec::new();
        let mut expected = None;
        for s in samples {
            if expected == Some(s.offset) {
                chunks.last_mut().unwrap().1 += 1;
            } else {
                chunks.push((s.offset, 1));
            }
            expected = Some(s.offset + u64::from(s.size));
        }
        let mut stsc_runs: Vec<(u32, u32)> = Vec::new();
        for (i, (_, count)) in chunks.iter().enumerate() {
            if stsc_runs.last().is_none_or(|(_, last)| last != count) {
                stsc_runs.push((i as u32 + 1, *count));
            }
        }
        let mut stsc = (stsc_runs.len() as u32).to_be_bytes().to_vec();
        for (first, count) in stsc_runs {
            stsc.extend_from_slice(&first.to_be_bytes());
            stsc.extend_from_slice(&count.to_be_bytes());
            stsc.extend_from_slice(&1u32.to_be_bytes());
        }
        body.extend(full(b"stsc", 0, 0, &stsc));
        let mut stsz = 0u32.to_be_bytes().to_vec();
        stsz.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        for s in samples {
            stsz.extend_from_slice(&s.size.to_be_bytes());
        }
        body.extend(full(b"stsz", 0, 0, &stsz));
        if chunks.iter().all(|(off, _)| *off <= u64::from(u32::MAX)) {
            let mut stco = (chunks.len() as u32).to_be_bytes().to_vec();
            for (off, _) in chunks {
                stco.extend_from_slice(&(off as u32).to_be_bytes());
            }
            body.extend(full(b"stco", 0, 0, &stco));
        } else {
            let mut co64 = (chunks.len() as u32).to_be_bytes().to_vec();
            for (off, _) in chunks {
                co64.extend_from_slice(&off.to_be_bytes());
            }
            body.extend(full(b"co64", 0, 0, &co64));
        }
        boxed(b"stbl", &body)
    }

    fn append_run(
        index: &mut TrackIndex,
        raw: &mut Vec<Sample>,
        first_offset: u64,
        run: &[(u32, u64, u32, bool)],
    ) {
        let mut projector = RunProjector::new(index, first_offset);
        for &(_, time, dur, sync) in run {
            projector.push(index, time, dur, sync).unwrap();
        }
        let proj = projector.finish(index);
        index.reserve(&proj).unwrap();
        let mut offset = first_offset;
        for (j, &(size, time, dur, sync)) in run.iter().enumerate() {
            let resolved = run.get(j + 1).map_or(dur, |next| (next.1 - time) as u32);
            index.push(offset, size, time, resolved, sync).unwrap();
            raw.push(Sample {
                offset,
                size,
                time,
                duration: resolved,
                sync,
            });
            offset += u64::from(size);
        }
        let actual = index.projection();
        assert_eq!(actual.samples_len, proj.samples_len);
        assert_eq!(actual.stts_len, proj.stts_len);
        assert_eq!(actual.stss_len, proj.stss_len);
        assert_eq!(actual.has_non_sync, proj.has_non_sync);
        assert_eq!(actual.chunks_len, proj.chunks_len);
        assert_eq!(actual.stsc_len, proj.stsc_len);
        assert_eq!(actual.wide_offsets, proj.wide_offsets);
    }

    fn reference_moov(
        container: Container,
        tracks: &[Track],
        raw: Option<&[Vec<Sample>]>,
        created: u64,
    ) -> Vec<u8> {
        let mut fixed: Option<Vec<Vec<Sample>>> = raw.map(<[Vec<Sample>]>::to_vec);
        let mut duration = 0u64;
        let mut fragment_end = 0u64;
        if let Some(list) = &mut fixed {
            for (track, samples) in tracks.iter().zip(list.iter_mut()) {
                for i in 0..samples.len().saturating_sub(1) {
                    samples[i].duration = (samples[i + 1].time - samples[i].time) as u32;
                }
                if let Some(last) = samples.last() {
                    let end = (last.time + u64::from(last.duration)).saturating_sub(track.skip);
                    duration = duration.max(movie_ticks(end, track.timescale).unwrap());
                    fragment_end = fragment_end.max(last.offset + u64::from(last.size));
                }
            }
            if fragment_end > 0 {
                fragment_end += FRAGMENT_COMMIT as u64;
            }
        }
        let mut body = Vec::new();
        write_mvhd(&mut body, duration, tracks.len() as u32 + 1, created);
        for (i, track) in tracks.iter().enumerate() {
            let samples = fixed.as_ref().map(|s| s[i].as_slice());
            if samples.is_some_and(<[Sample]>::is_empty) {
                continue;
            }
            let (mut media_dur, mut first, mut presented) = (0, 0, 0);
            if let Some(s) = samples {
                first = s[0].time;
                let last = s.last().unwrap();
                media_dur = last.time + u64::from(last.duration) - first;
                let end = (last.time + u64::from(last.duration)).saturating_sub(track.skip);
                presented = movie_ticks(end, track.timescale).unwrap();
            }
            let mut trak = Vec::new();
            write_tkhd(&mut trak, i as u32 + 1, track, presented, created);
            let mut timing = track.skip.to_be_bytes().to_vec();
            timing.extend_from_slice(&track.fragment_shift.to_be_bytes());
            trak.extend(full(b"isct", 1, 0, &timing));
            if samples.is_some() {
                let leading =
                    movie_ticks(first.saturating_sub(track.skip), track.timescale).unwrap();
                let skip = track.skip.saturating_sub(first);
                let active = presented - leading;
                let v1 = presented > u64::from(u32::MAX) || skip > i32::MAX as u64;
                let mut elst = (if leading > 0 { 2u32 } else { 1u32 })
                    .to_be_bytes()
                    .to_vec();
                if leading > 0 {
                    edit(&mut elst, v1, leading, -1);
                }
                edit(&mut elst, v1, active, skip as i64);
                trak.extend(boxed(b"edts", &full(b"elst", u8::from(v1), 0, &elst)));
            }
            let mut mdia = Vec::new();
            write_mdhd(&mut mdia, track.timescale, media_dur, created);
            let (handler, name): (&[u8; 4], &str) = match track.kind {
                TrackKind::Video { .. } => (b"vide", "VideoHandler"),
                TrackKind::Audio { .. } => (b"soun", "SoundHandler"),
            };
            write_hdlr(&mut mdia, container, handler, name);
            let mut minf = match track.kind {
                TrackKind::Video { .. } => full(b"vmhd", 0, 1, &[0u8; 8]),
                TrackKind::Audio { .. } => full(b"smhd", 0, 0, &[0u8; 4]),
            };
            if container == Container::Mov {
                write_hdlr(&mut minf, container, b"alis", "DataHandler");
            }
            let dref_entry = match container {
                Container::Mov => full(b"alis", 0, 1, &[]),
                Container::Mp4 => full(b"url ", 0, 1, &[]),
            };
            let mut dref = 1u32.to_be_bytes().to_vec();
            dref.extend(dref_entry);
            minf.extend(boxed(b"dinf", &full(b"dref", 0, 0, &dref)));
            minf.extend(reference_stbl(track, samples.unwrap_or(&[])));
            mdia.extend(boxed(b"minf", &minf));
            trak.extend(boxed(b"mdia", &mdia));
            body.extend(boxed(b"trak", &trak));
        }
        if fixed.is_none() {
            let mut mvex = Vec::new();
            for i in 0..tracks.len() {
                let mut trex = (i as u32 + 1).to_be_bytes().to_vec();
                trex.extend_from_slice(&1u32.to_be_bytes());
                trex.extend_from_slice(&[0u8; 12]);
                mvex.extend(full(b"trex", 0, 0, &trex));
            }
            body.extend(boxed(b"mvex", &mvex));
        } else {
            let size = body.len() + 8 + FINAL_FOOTER;
            let mut footer = (size as u64).to_be_bytes().to_vec();
            footer.extend_from_slice(&fragment_end.to_be_bytes());
            body.extend(full(b"isfn", 1, 0, &footer));
        }
        boxed(b"moov", &body)
    }

    #[test]
    fn columnar_moov_matches_reference_bytes() {
        for container in [Container::Mov, Container::Mp4] {
            let tracks = sample_tracks(container);
            for created in [123_456u64, u64::from(u32::MAX) + 7] {
                assert_eq!(
                    moov(container, &tracks, None, created).unwrap(),
                    reference_moov(container, &tracks, None, created)
                );
                for base in [1000u64, u64::from(u32::MAX) - 4] {
                    let mut idx = [
                        TrackIndex::default(),
                        TrackIndex::default(),
                        TrackIndex::default(),
                    ];
                    let mut raw = [Vec::new(), Vec::new(), Vec::new()];
                    // Late start (empty edit), all-sync first run, singleton
                    // tail (2500) that merges back into (1000) on the next run.
                    append_run(
                        &mut idx[0],
                        &mut raw[0],
                        base,
                        &[
                            (4, 1000, 1000, true),
                            (3, 2000, 1000, true),
                            (2, 3000, 2500, true),
                        ],
                    );
                    // All-sync so far: stss omitted.
                    assert_eq!(
                        moov(container, &tracks, Some(&idx), created).unwrap(),
                        reference_moov(container, &tracks, Some(&raw), created)
                    );
                    // Non-sync arrives late; also triggers 3-way stts merge
                    // (3000 -> 4000 = 1000) and splits a run on the 3rd chunk.
                    append_run(
                        &mut idx[0],
                        &mut raw[0],
                        base + 200,
                        &[
                            (5, 4000, 1000, false),
                            (6, 5000, 1000, true),
                            (7, 6000, 1000, false),
                        ],
                    );
                    assert_eq!(idx[0].stts, [(6, 1000)]);
                    append_run(
                        &mut idx[0],
                        &mut raw[0],
                        base + 500,
                        &[(4, 7500, 1000, false)],
                    );
                    assert_eq!(idx[0].stts, [(5, 1000), (1, 1500), (1, 1000)]);
                    // Contiguous extension of the previous chunk and audio with priming.
                    append_run(
                        &mut idx[0],
                        &mut raw[0],
                        base + 504,
                        &[(4, 8500, 1000, true), (4, 9500, 1000, false)],
                    );
                    append_run(
                        &mut idx[1],
                        &mut raw[1],
                        base + 800,
                        &[(2, 0, 1024, true), (3, 1024, 1024, true)],
                    );
                    append_run(
                        &mut idx[1],
                        &mut raw[1],
                        base + 900,
                        &[(2, 2048, 512, true)],
                    );
                    let built = moov(container, &tracks, Some(&idx), created).unwrap();
                    let expected = reference_moov(container, &tracks, Some(&raw), created);
                    assert_eq!(built, expected);
                    let projs: Vec<_> = idx.iter().map(TrackIndex::projection).collect();
                    assert!(built.len() <= final_moov_bound(&tracks, &projs).unwrap());
                }
            }
        }
        // All-non-sync video still emits an empty stss box, matching reference.
        let tracks = sample_tracks(Container::Mp4);
        let mut idx = TrackIndex::default();
        let mut raw = Vec::new();
        append_run(&mut idx, &mut raw, 64, &[(3, 0, 1000, false)]);
        let mut out = Vec::new();
        write_stbl(&mut out, &tracks[0], Some(&idx));
        assert_eq!(out, reference_stbl(&tracks[0], &raw));
    }

    fn write_two_fragments(writer: &mut Writer) -> u64 {
        let empty = FragmentTrack {
            samples: &[],
            data: &[],
        };
        writer
            .write_fragment(&[
                FragmentTrack {
                    samples: &[
                        (4, 0, 1000, true),
                        (3, 1000, 1000, false),
                        (2, 2000, 2500, false),
                    ],
                    data: &[1, 2, 3, 4, 5, 6, 7, 8, 9],
                },
                FragmentTrack {
                    samples: &[(2, 0, 1024, true), (2, 1024, 1024, true)],
                    data: &[10, 11, 12, 13],
                },
                FragmentTrack {
                    samples: &[],
                    data: &[],
                },
            ])
            .unwrap();
        writer
            .write_fragment(&[
                FragmentTrack {
                    samples: &[(5, 3000, 1000, true)],
                    data: &[20, 21, 22, 23, 24],
                },
                FragmentTrack {
                    samples: &[],
                    data: &[],
                },
                empty,
            ])
            .unwrap();
        writer.len
    }

    #[test]
    fn multi_fragment_roundtrip_and_torn_icmt() {
        let dir = temp_dir("roundtrip");
        let tracks = sample_tracks(Container::Mp4);
        let clean_path = dir.join("clean.mp4");
        let mut clean = Writer::create(&clean_path, Container::Mp4, UNIX_EPOCH).unwrap();
        clean.set_tracks(tracks.clone()).unwrap();
        let committed_end = write_two_fragments(&mut clean);
        clean.finish().unwrap();
        let clean_bytes = std::fs::read(&clean_path).unwrap();
        let expected_moov = &clean_bytes[committed_end as usize..];
        {
            let mut file = open_for_repair(&dir, OsStr::new("clean.mp4")).unwrap();
            let (report, changed) = recover_or_inspect(&mut file).unwrap().unwrap();
            assert!(!changed && !report.rebuilt && !report.unverified_tail);
            assert_eq!(report.fragments, 2);
            assert_eq!(report.pictures(), Some(4));
            assert!(recover(&mut file).unwrap().is_none());
        }
        assert_eq!(std::fs::read(&clean_path).unwrap(), clean_bytes);

        let crash_path = dir.join("crash.mp4");
        let mut crash = Writer::create(&crash_path, Container::Mp4, UNIX_EPOCH).unwrap();
        crash.set_tracks(tracks).unwrap();
        assert_eq!(write_two_fragments(&mut crash), committed_end);
        crash
            .write_fragment(&[
                FragmentTrack {
                    samples: &[(4, 4500, 1000, false)],
                    data: &[30, 31, 32, 33],
                },
                FragmentTrack {
                    samples: &[(2, 2048, 1024, true)],
                    data: &[34, 35],
                },
                FragmentTrack {
                    samples: &[],
                    data: &[],
                },
            ])
            .unwrap();
        crash.abandon();
        let raw = std::fs::read(&crash_path).unwrap();

        for (case, name) in [
            ("short", "short.mp4"),
            ("prefix", "prefix.mp4"),
            ("digest", "digest.mp4"),
        ] {
            let mut bytes = raw.clone();
            match case {
                "short" => bytes.truncate(raw.len() - 1),
                "prefix" => bytes[raw.len() - FRAGMENT_COMMIT + 12] ^= 1,
                _ => bytes[raw.len() - 1] ^= 1,
            }
            let path = dir.join(name);
            std::fs::write(&path, &bytes).unwrap();
            {
                let mut file = open_for_repair(&dir, OsStr::new(name)).unwrap();
                let (report, changed) = recover_or_inspect(&mut file).unwrap().unwrap();
                assert!(
                    changed && report.rebuilt && report.unverified_tail,
                    "{case}"
                );
                assert_eq!(report.fragments, 2, "{case}");
                assert_eq!(report.pictures(), Some(4), "{case}");
                assert_eq!(report.tracks[1].samples, 2, "{case}");
                assert_eq!(report.tracks[2].samples, 0, "{case}");
                let mut marker = [0u8; 1];
                file.read_exact_at(&mut marker, committed_end + 4).unwrap();
                assert_eq!(marker[0], ABANDONED_KIND, "{case}");
                let (again, changed_again) = recover_or_inspect(&mut file).unwrap().unwrap();
                assert!(!changed_again && !again.rebuilt && again.unverified_tail);
                assert_eq!(again.fragments, 2);
                assert!(recover(&mut file).unwrap().is_none());
            }
            let repaired = std::fs::read(&path).unwrap();
            assert!(repaired.ends_with(expected_moov), "{case}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn streaming_final_moov_compare_and_initial_moov_cap() {
        let dir = temp_dir("stream");
        let path = dir.join("large-moov.mp4");
        let mut writer = Writer::create(&path, Container::Mp4, UNIX_EPOCH).unwrap();
        writer
            .set_tracks(vec![Track {
                kind: TrackKind::Audio {
                    channels: 1,
                    sample_rate: MOVIE_TIMESCALE,
                },
                timescale: MOVIE_TIMESCALE,
                sample_entry: aac_sample_entry(Container::Mp4, 1, MOVIE_TIMESCALE).unwrap(),
                skip: 0,
                fragment_shift: 0,
            }])
            .unwrap();
        let count = 20_000usize;
        let samples: Vec<(u32, u64, u32, bool)> = (0..count)
            .map(|i| (1, i as u64 * 1024, 1024, true))
            .collect();
        let data = vec![0x21u8; count];
        writer
            .write_fragment(&[FragmentTrack {
                samples: &samples,
                data: &data,
            }])
            .unwrap();
        let moov_start = writer.len as usize;
        writer.finish().unwrap();

        let mut bytes = std::fs::read(&path).unwrap();
        assert!(bytes.len() - moov_start > COMPARE_CHUNK + FINAL_FOOTER + 32);
        {
            let file = crate::file::open_for_read(&dir, OsStr::new("large-moov.mp4")).unwrap();
            assert!(inspect(&file).unwrap().unwrap().complete);
        }
        // Flip one byte in the second 64 KiB chunk while keeping isfn intact.
        bytes[moov_start + COMPARE_CHUNK + 17] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        {
            let file = crate::file::open_for_read(&dir, OsStr::new("large-moov.mp4")).unwrap();
            let info = inspect(&file).unwrap().unwrap();
            assert!(!info.complete && info.media.rebuilt);
        }

        let huge_path = dir.join("huge-init.mp4");
        let mut head = reservation_header(Container::Mp4);
        let probe = head.len() as u64;
        let oversized = (MAX_INITIAL_MOOV + 1) as u32;
        head.extend_from_slice(&oversized.to_be_bytes());
        head.extend_from_slice(b"moov");
        {
            let mut raw = std::fs::File::create(&huge_path).unwrap();
            raw.write_all(&head).unwrap();
            raw.set_len(probe + u64::from(oversized)).unwrap();
        }
        {
            let file = crate::file::open_for_read(&dir, OsStr::new("huge-init.mp4")).unwrap();
            let err = inspect(&file).unwrap_err();
            assert!(
                format!("{err:#}").contains("initial moov exceeds"),
                "{err:#}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sample_and_index_byte_budgets() {
        assert_eq!(MAX_SAMPLES, 6_000_000);
        let tracks = sample_tracks(Container::Mp4);
        let cfr = TrackProjection {
            samples_len: MAX_SAMPLES,
            stts_len: 1,
            stss_len: 50_000,
            has_non_sync: true,
            chunks_len: 200_000,
            stsc_len: 2,
            wide_offsets: true,
            ..TrackProjection::default()
        };
        assert!(final_moov_bound(&tracks[..1], &[cfr]).unwrap() <= MAX_INDEX);
        let vfr = TrackProjection {
            stts_len: MAX_SAMPLES,
            ..cfr
        };
        assert!(final_moov_bound(&tracks[..1], &[vfr]).unwrap() > MAX_INDEX);

        let dir = temp_dir("budget");
        let mut writer = Writer::create(&dir.join("b.mp4"), Container::Mp4, UNIX_EPOCH).unwrap();
        writer.set_tracks(tracks).unwrap();
        assert!(writer.has_index_room(1));
        assert!(!writer.has_index_room(MAX_INDEX));
        drop(writer);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ordered_fragment_write_and_packet_commit() {
        use std::time::Duration;
        let dir = temp_dir("ordered");
        let path = dir.join("ordered.mp4");
        let mut writer = crate::Writer::create(
            &path,
            Container::Mp4,
            UNIX_EPOCH,
            crate::VideoConfig {
                codec: crate::VideoCodec::H264,
                width: 160,
                height: 90,
                timescale: 60_000,
                frame_duration: 1000,
                decoder_config: sample_avcc(),
            },
            &[],
            crate::Config {
                interval: Duration::from_millis(50),
                sync_every: Some(Duration::from_millis(1)),
            },
        )
        .unwrap();
        writer
            .video(crate::VideoPacket {
                data: vec![0, 0, 0, 2, 0x65, 0x88],
                pts: 0,
                dts: 0,
                sync: true,
                framing: crate::Framing::LengthPrefixed,
            })
            .unwrap();
        let mid = writer.commit().unwrap();
        assert_eq!(mid.video_frames, 1);
        writer
            .video(crate::VideoPacket {
                data: vec![0, 0, 0, 2, 0x41, 0x9a],
                pts: 1000,
                dts: 1000,
                sync: false,
                framing: crate::Framing::LengthPrefixed,
            })
            .unwrap();
        let done = writer.finish().unwrap();
        assert_eq!(done.video_frames, 2);
        {
            let file = crate::file::open_for_read(&dir, OsStr::new("ordered.mp4")).unwrap();
            let info = inspect(&file).unwrap().unwrap();
            assert!(info.complete);
            assert_eq!(info.media.fragments, 2);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
