//! A QuickTime / MP4 file that stays readable while it is being written.
//!
//! The file grows as movie fragments (`moof` + `mdat`, ISO/IEC 14496-12
//! §8.8; the QuickTime File Format allows the same boxes), after a
//! fragmented `moov` whose `mvex` says so. Every fragment that reaches the
//! disk is playable by itself: a crash loses only what came after the last
//! one. When the file is finished, the complete sample tables are appended
//! as an ordinary `moov`, and one 16-byte header patch turns everything
//! between the `ftyp` and that `moov` into a single `mdat`, so the result
//! is the plain movie editors expect (the old fragment indexes are just
//! unused bytes inside it, which is also how AVAssetWriter finishes its
//! fragmented movies). A file interrupted before that patch is recognised
//! by the placeholder after its `ftyp` and finished from its fragments at
//! the next launch (`recover`).

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{IoSlice, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use isocast_mux::file::kept::{Keeper, Kept};
use isocast_protocol::Container;

/// Samples the encoder's priming delay hides at the start of an AAC
/// track (Apple's AAC encoder: 2112 at any rate), expressed in the audio
/// timescale. The edit list of a finished file skips them; while the file
/// is fragmented, the video is delayed by the same amount instead, as
/// AVAssetWriter does for its fragmented MP4 output.
pub const AAC_PRIMING: u64 = 2112;
/// The movie timescale: the audio rate, so audio edits are exact and the
/// frame grids of the usual rates (60, 30, 25, 24 fps) divide it.
pub const MOVIE_TIMESCALE: u32 = 48_000;
/// Where the `mdat` header is written at the end: right after `ftyp`.
const PLACEHOLDER: usize = 16;
/// First byte written over the type of an unaccepted trailing box before
/// recovery appends `moov`, so a second crash cannot make a torn `moof`/`mdat`
/// look complete (matches `isocast-mux`).
const ABANDONED_KIND: u8 = b'!';
/// Largest initial `moov` or single `moof` body read into memory at recovery.
/// Final `moov` boxes are checked by scanning child headers and are not capped.
const MAX_INDEX_BOX: u64 = 64 << 20;
/// Upper bound on tracks in a fragmented `moov`.
const MAX_TRACKS: usize = 64;
/// Upper bound on direct children scanned in a candidate `moov`.
const MAX_MOOV_CHILDREN: usize = 256;
/// Upper bound on total samples retained during recovery across all tracks
/// (~18 h at 60 fps + 4 AAC tracks with the compact index).
const MAX_RECOVER_SAMPLES: usize = 16_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video { width: u16, height: u16 },
    Audio { channels: u16, sample_rate: u32 },
}

/// What the `moov` needs to know about a track, besides its samples.
#[derive(Debug, Clone)]
pub struct Track {
    pub kind: TrackKind,
    pub timescale: u32,
    /// The complete sample entry box (`hvc1`, `mp4a`, ...), as stored in
    /// `stsd`.
    pub sample_entry: Vec<u8>,
    /// Media time the edit list of the finished file skips (AAC priming).
    pub skip: u64,
}

/// One sample: where it is in the file, how big, how long, and whether a
/// decoder can start at it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub offset: u64,
    pub size: u32,
    /// Decode time in the track's timescale.
    pub time: u64,
    pub duration: u32,
    pub sync: bool,
}

/// A track's samples for one fragment: their descriptions and their
/// bytes, in order.
pub struct FragmentTrack<'a> {
    pub samples: &'a [(u32, u64, u32, bool)],
    pub data: &'a [u8],
}

/// Compact per-track sample index for the final `moov` (~4.6 B/sample instead
/// of 32 B/sample for `Vec<Sample>`). Each sample's duration is stretched to
/// the next sample's decode time as samples arrive, so gaps from dropped
/// frames stay in place and Stop and recovery agree.
#[derive(Debug, Clone, Default)]
struct TrackIndex {
    sizes: Vec<u32>,
    /// Run-length-encoded durations for every sample except the newest one.
    durations: Vec<(u32, u32)>,
    /// Sum of durations in `durations` (excludes `last_duration`).
    durations_sum: u64,
    /// Contiguous runs of samples stored back to back: `(offset, count)`.
    chunks: Vec<(u64, u32)>,
    next_offset: Option<u64>,
    track_sync: bool,
    has_non_sync: bool,
    /// 1-based sync sample indices, populated once a non-sync sample appears.
    syncs: Vec<u32>,
    first_time: u64,
    last_time: u64,
    last_duration: u32,
}

impl TrackIndex {
    fn new(track_sync: bool) -> Self {
        Self {
            track_sync,
            ..Self::default()
        }
    }

    fn is_empty(&self) -> bool {
        self.sizes.is_empty()
    }

    fn len(&self) -> usize {
        self.sizes.len()
    }

    fn media_duration(&self) -> u64 {
        if self.is_empty() {
            0
        } else {
            self.durations_sum
                .saturating_add(u64::from(self.last_duration))
        }
    }

    fn end_time(&self) -> u64 {
        if self.is_empty() {
            0
        } else {
            self.first_time.saturating_add(self.media_duration())
        }
    }

    fn push(&mut self, sample: Sample) {
        if self.sizes.is_empty() {
            self.first_time = sample.time;
        } else {
            let prev = if sample.time > self.last_time {
                (sample.time - self.last_time).min(u64::from(u32::MAX)) as u32
            } else {
                self.last_duration
            };
            match self.durations.last_mut() {
                Some((count, duration)) if *duration == prev && *count < u32::MAX => *count += 1,
                _ => self.durations.push((1, prev)),
            }
            self.durations_sum = self.durations_sum.saturating_add(u64::from(prev));
        }
        self.last_time = sample.time;
        self.last_duration = sample.duration;

        let index = self.sizes.len() as u32;
        if self.track_sync {
            if !sample.sync {
                if !self.has_non_sync {
                    self.has_non_sync = true;
                    self.syncs.extend(1..=index);
                }
            } else if self.has_non_sync {
                self.syncs.push(index + 1);
            }
        }

        if self.next_offset == Some(sample.offset)
            && let Some(last) = self.chunks.last_mut()
            && last.1 < u32::MAX
        {
            last.1 += 1;
        } else {
            self.chunks.push((sample.offset, 1));
        }
        self.next_offset = sample.offset.checked_add(u64::from(sample.size));
        self.sizes.push(sample.size);
    }

    fn estimated_stbl_bytes(&self) -> usize {
        self.sizes
            .len()
            .saturating_mul(4)
            .saturating_add(self.durations.len().saturating_mul(8))
            .saturating_add(self.chunks.len().saturating_mul(20))
            .saturating_add(self.syncs.len().saturating_mul(4))
            .saturating_add(256)
    }

    fn write_stts(&self, out: &mut Vec<u8>) {
        if self.is_empty() {
            out.extend_from_slice(&0u32.to_be_bytes());
            return;
        }
        let merge_last = self
            .durations
            .last()
            .is_some_and(|&(count, d)| d == self.last_duration && count < u32::MAX);
        let entries = self.durations.len() + usize::from(!merge_last);
        out.extend_from_slice(&(entries as u32).to_be_bytes());
        let last_idx = self.durations.len().wrapping_sub(1);
        for (i, &(count, duration)) in self.durations.iter().enumerate() {
            let count = if merge_last && i == last_idx {
                count + 1
            } else {
                count
            };
            out.extend_from_slice(&count.to_be_bytes());
            out.extend_from_slice(&duration.to_be_bytes());
        }
        if !merge_last {
            out.extend_from_slice(&1u32.to_be_bytes());
            out.extend_from_slice(&self.last_duration.to_be_bytes());
        }
    }

    #[cfg(test)]
    fn sample_offset(&self, target: usize) -> u64 {
        let mut seen = 0usize;
        for &(chunk_offset, count) in &self.chunks {
            let count = count as usize;
            if target < seen + count {
                let mut at = chunk_offset;
                for &size in &self.sizes[seen..target] {
                    at += u64::from(size);
                }
                return at;
            }
            seen += count;
        }
        panic!("sample index {target} out of bounds ({seen})");
    }
}

/// The file being written.
pub struct Writer {
    file: File,
    container: Container,
    tracks: Vec<Track>,
    /// Compact index of every sample written so far, per track, for `moov`.
    samples: Vec<TrackIndex>,
    len: u64,
    sequence: u32,
    moov_written: bool,
    /// Whether every write so far has been flushed with `sync()` (`F_FULLFSYNC`).
    synced: AtomicBool,
    /// Creation and modification time of the movie and its tracks
    /// ([`movie_time`]).
    created: u64,
}

impl Writer {
    /// A new file at `path`, dated `created` (the take's start; it goes in
    /// the movie's and tracks' creation time, and recovery keeps it).
    pub fn create(path: &Path, container: Container, created: SystemTime) -> Result<Self> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("could not create {}", path.display()))?;
        // Advisory lock for as long as this writer holds the file: repair
        // (`open_for_repair`) refuses a file whose recorder is still alive,
        // wherever the file was moved meanwhile. It dies with the process.
        // Only a lock someone else holds stops the take: a file system that
        // refuses locks altogether (some SMB and NFS shares) records without
        // one: repair can't take the folder's lock there either, so it never
        // touches these files while they're written.
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => bail!(
                "{} is already being written by another recorder",
                path.display()
            ),
            Err(std::fs::TryLockError::Error(err)) => {
                isocast_diagnostics::diagnostic!("warn";
                    "isocastd: {} can't be locked ({err}); recording it without the lock",
                    path.display()
                );
            }
        }
        let mut head = ftyp(container, true);
        head.extend_from_slice(&placeholder());
        file.write_all(&head)?;
        Ok(Self {
            file,
            container,
            tracks: Vec::new(),
            samples: Vec::new(),
            len: head.len() as u64,
            sequence: 0,
            moov_written: false,
            synced: AtomicBool::new(false),
            created: movie_time(created),
        })
    }

    /// The tracks, once every format is known; before the first fragment.
    pub fn set_tracks(&mut self, tracks: Vec<Track>) {
        self.samples = tracks
            .iter()
            .map(|t| TrackIndex::new(matches!(t.kind, TrackKind::Video { .. })))
            .collect();
        self.tracks = tracks;
    }

    pub fn has_tracks(&self) -> bool {
        !self.tracks.is_empty()
    }

    /// Write one fragment with these tracks' new samples (`tracks[i]` is
    /// track `i`; empty tracks are left out of the `moof`). Video decode
    /// times are shifted by `video_shift` (its timescale) in the fragment
    /// index only.
    pub fn write_fragment(&mut self, tracks: &[FragmentTrack<'_>], video_shift: u64) -> Result<()> {
        if !self.moov_written {
            let moov = moov(self.container, &self.tracks, None, 0, self.created);
            self.synced.store(false, Ordering::Relaxed);
            self.file.write_all(&moov)?;
            self.len = self
                .len
                .checked_add(moov.len() as u64)
                .context("file length overflow")?;
            self.moov_written = true;
        }
        if tracks.iter().all(|t| t.samples.is_empty()) {
            return Ok(());
        }
        for (index, track) in tracks.iter().enumerate() {
            if self.samples[index]
                .len()
                .saturating_add(track.samples.len())
                > u32::MAX as usize
            {
                bail!(
                    "track {} exceeds the MP4 32-bit sample count limit",
                    index + 1
                );
            }
        }
        let next_sequence = self
            .sequence
            .checked_add(1)
            .context("fragment sequence overflow")?;
        let moof_offset = self.len;
        let mut data_len = 0u64;
        for track in tracks {
            data_len = data_len
                .checked_add(track.data.len() as u64)
                .context("fragment data length overflow")?;
        }
        let mdat_hdr_len: u64 = if data_len.saturating_add(8) > u64::from(u32::MAX) {
            16
        } else {
            8
        };
        let mdat_size = data_len
            .checked_add(mdat_hdr_len)
            .context("fragment mdat size overflow")?;
        let mut head = moof(
            next_sequence,
            &self.tracks,
            tracks,
            mdat_hdr_len,
            video_shift,
        )?;
        head.extend_from_slice(&box_header(b"mdat", mdat_size));
        let mut parts: Vec<&[u8]> = Vec::with_capacity(1 + tracks.len());
        parts.push(&head);
        for track in tracks {
            if !track.data.is_empty() {
                parts.push(track.data);
            }
        }
        self.synced.store(false, Ordering::Relaxed);
        write_all_vectored(&mut self.file, &mut parts)?;
        self.sequence = next_sequence;
        let mut offset = moof_offset
            .checked_add(head.len() as u64)
            .context("file length overflow")?;
        for (index, track) in tracks.iter().enumerate() {
            if !track.samples.is_empty() {
                let mut at = offset;
                for &(size, time, duration, sync) in track.samples {
                    self.samples[index].push(Sample {
                        offset: at,
                        size,
                        time,
                        duration,
                        sync,
                    });
                    at = at
                        .checked_add(u64::from(size))
                        .context("sample offset overflow")?;
                }
            }
            offset = offset
                .checked_add(track.data.len() as u64)
                .context("file length overflow")?;
        }
        self.len = offset;
        Ok(())
    }

    /// Flush the file through to the drive (`fcntl(F_FULLFSYNC)` via Rust's
    /// `sync_data` on Apple platforms). Skips redundant flushes when nothing
    /// has been written since the last successful `sync`.
    pub fn sync(&self) -> Result<()> {
        if self.synced.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.file.sync_data().context("fsync")?;
        self.synced.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Issue an `F_BARRIERFSYNC` ordering barrier (falling back to `sync_data`
    /// only on `ENOTSUP`, `EINVAL`, or `ENOTTY`). Skipped when already synced.
    pub fn barrier_sync(&self) -> Result<()> {
        if self.synced.load(Ordering::Relaxed) {
            return Ok(());
        }
        barrier_sync(&self.file).context("barrier fsync")
    }

    /// Append the final `moov` for a movie `duration` long (movie
    /// timescale) and make the file an ordinary movie. Uses one
    /// `F_BARRIERFSYNC` to order `moov` before the 16-byte `mdat` header
    /// patch, then one full `F_FULLFSYNC` afterwards. Borrows `&mut self` so
    /// the caller can still run [`Self::recover_in_place`] on failure.
    pub fn finish(&mut self, duration: u64) -> Result<()> {
        if !self.moov_written {
            let moov = moov(self.container, &self.tracks, None, 0, self.created);
            self.synced.store(false, Ordering::Relaxed);
            self.file.write_all(&moov)?;
            self.len = self
                .len
                .checked_add(moov.len() as u64)
                .context("file length overflow")?;
            self.moov_written = true;
        }
        let start = ftyp(self.container, true).len() as u64;
        let moov = moov(
            self.container,
            &self.tracks,
            Some(&self.samples),
            duration,
            self.created,
        );
        self.synced.store(false, Ordering::Relaxed);
        finalize(&mut self.file, self.len, start, &moov, false)?;
        self.sync()
    }

    /// See [`isocast_engine::FileWriter::keep`].
    pub fn keep(&mut self, keeper: &mut Keeper, finishing: bool) -> std::io::Result<Option<Kept>> {
        let kept = if finishing {
            keeper.settle(&mut self.file)?
        } else {
            keeper.check(&mut self.file)
        };
        if kept.as_ref().is_some_and(|k| k.back.is_some()) {
            self.synced.store(false, Ordering::Relaxed);
        }
        Ok(kept)
    }

    /// Finish the open file directly from its fragments while keeping its
    /// descriptor and advisory lock, so a file moved during recording is
    /// still repaired rather than reopening a stale path.
    pub(super) fn recover_in_place(&mut self) -> Result<Option<Recovered>> {
        recover(&mut self.file)
    }

    /// Remove `path` only if it still refers to this open file's `(dev, ino)`,
    /// so a replacement file put at `path` is never deleted.
    pub(super) fn remove_if_same(&self, path: &Path) {
        let (Ok(ours), Ok(entry)) = (self.file.metadata(), std::fs::symlink_metadata(path)) else {
            return;
        };
        if ours.dev() == entry.dev() && ours.ino() == entry.ino() {
            let _ = std::fs::remove_file(path);
        }
    }

    #[cfg(test)]
    fn sample_offset(&self, track: usize, index: usize) -> u64 {
        self.samples[track].sample_offset(index)
    }
}

/// Order earlier writes before later ones without forcing a whole-drive cache
/// flush (`F_FULLFSYNC`). Falls back to `sync_data` only when the filesystem
/// does not support `F_BARRIERFSYNC`, propagating real I/O errors.
fn barrier_sync(file: &File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: the borrowed `File` keeps its descriptor open for the call.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } != -1 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if matches!(
            err.raw_os_error(),
            Some(libc::ENOTSUP | libc::EINVAL | libc::ENOTTY)
        ) {
            return file.sync_data();
        }
        return Err(err);
    }
}

/// Write every slice in `parts` in order using bounded `write_vectored`
/// batches (well below macOS `IOV_MAX`), handling short writes and `EINTR`.
fn write_all_vectored(file: &mut File, parts: &mut [&[u8]]) -> std::io::Result<()> {
    const BATCH: usize = 16;
    let mut idx = 0;
    loop {
        while idx < parts.len() && parts[idx].is_empty() {
            idx += 1;
        }
        if idx == parts.len() {
            return Ok(());
        }
        let written = {
            let mut iov = [IoSlice::new(&[]); BATCH];
            let mut count = 0;
            for part in &parts[idx..] {
                if part.is_empty() {
                    continue;
                }
                iov[count] = IoSlice::new(part);
                count += 1;
                if count == BATCH {
                    break;
                }
            }
            file.write_vectored(&iov[..count])
        };
        let mut rem = match written {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole fragment",
                ));
            }
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        while rem > 0 && idx < parts.len() {
            if rem >= parts[idx].len() {
                rem -= parts[idx].len();
                idx += 1;
            } else {
                parts[idx] = &parts[idx][rem..];
                rem = 0;
            }
        }
    }
}

fn is_enospc(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.raw_os_error() == Some(libc::ENOSPC))
    })
}

/// Append the final `moov` at `len` (the end of the fragments) and patch
/// the placeholder into an `mdat` spanning everything in between.
fn finalize(file: &mut File, len: u64, start: u64, moov: &[u8], full_sync: bool) -> Result<()> {
    let mdat_size = len.checked_sub(start).context("mdat size underflow")?;
    file.seek(SeekFrom::Start(len))?;
    file.write_all(moov)?;
    // The data region and `moov` must be ordered on disk before the header
    // says it is one box. The patch is one 16-byte write; should it tear (a
    // crash in the middle of it), `recover` recognises any state of those
    // bytes. Normal `finish` uses `F_BARRIERFSYNC` here and one full
    // `F_FULLFSYNC` after; `recover` uses a full `sync_data` before patching.
    if full_sync {
        file.sync_data()?;
    } else {
        barrier_sync(file)?;
    }
    file.write_all_at(&mdat_header(mdat_size), start)?;
    Ok(())
}

fn mdat_header(size: u64) -> [u8; PLACEHOLDER] {
    let mut header = [0u8; PLACEHOLDER];
    header[0..4].copy_from_slice(&1u32.to_be_bytes());
    header[4..8].copy_from_slice(b"mdat");
    header[8..16].copy_from_slice(&size.to_be_bytes());
    header
}

/// One track of a movie rebuilt from fragments.
#[derive(Debug, Clone, PartialEq)]
pub struct RecoveredTrack {
    pub video: bool,
    /// Samples in the movie; a track with none is left out of it.
    pub samples: usize,
    /// Seconds the track presents (its media after the priming it skips).
    pub seconds: f64,
}

/// What `recover` found and finished.
#[derive(Debug)]
pub struct Recovered {
    pub fragments: u32,
    /// The tracks, in the file's order; empty when only the header patch
    /// was missing (`rebuilt` false: the writer's own counts stand).
    pub tracks: Vec<RecoveredTrack>,
    pub rebuilt: bool,
}

impl Recovered {
    /// Pictures in the rebuilt movie.
    pub fn pictures(&self) -> Option<u64> {
        self.rebuilt.then(|| {
            self.tracks
                .iter()
                .filter(|t| t.video)
                .map(|t| t.samples as u64)
                .sum()
        })
    }

    /// The shortest kept track's seconds.
    pub fn shortest(&self) -> Option<f64> {
        self.tracks
            .iter()
            .filter(|t| t.samples > 0)
            .map(|t| t.seconds)
            .reduce(f64::min)
    }

    /// What the movie holds, track by track: "video 61 pictures (2.033 s);
    /// audio 2.001 s, 2.001 s; left out: video (no picture)".
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        let kept_video: Vec<&RecoveredTrack> = self
            .tracks
            .iter()
            .filter(|t| t.video && t.samples > 0)
            .collect();
        if !kept_video.is_empty() {
            parts.push(format!(
                "video {} ({})",
                kept_video
                    .iter()
                    .map(|t| format!("{} pictures", t.samples))
                    .collect::<Vec<_>>()
                    .join(", "),
                kept_video
                    .iter()
                    .map(|t| format!("{:.3} s", t.seconds))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let kept_audio: Vec<String> = self
            .tracks
            .iter()
            .filter(|t| !t.video && t.samples > 0)
            .map(|t| format!("{:.3} s", t.seconds))
            .collect();
        if !kept_audio.is_empty() {
            parts.push(format!("audio {}", kept_audio.join(", ")));
        }
        let mut left_out = Vec::new();
        if self.tracks.iter().any(|t| t.video && t.samples == 0) {
            left_out.push("video (no picture)".to_string());
        }
        let silent = self
            .tracks
            .iter()
            .filter(|t| !t.video && t.samples == 0)
            .count();
        if silent > 0 {
            left_out.push(format!("{silent} audio track(s) without any packet"));
        }
        if !left_out.is_empty() {
            parts.push(format!("left out: {}", left_out.join(", ")));
        }
        parts.join("; ")
    }
}

/// Open `name` inside `folder` for repair, and nothing else: the entry
/// must be a regular file reached through the directory itself (no
/// symbolic link is followed, `openat` with `O_NOFOLLOW`), with no other
/// name for its inode (`st_nlink == 1` where the volume has hard links),
/// so a staged alias can never make
/// recovery write into a movie another engine is still writing through
/// another folder. The folder itself may be a link (a recording folder on
/// an external disk); its lock lives in the real folder either way.
pub fn open_for_repair(folder: &Path, name: &OsStr) -> Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || bytes.contains(&b'/')
        || bytes.contains(&0)
        || bytes == b"."
        || bytes == b".."
    {
        bail!("{} is not a plain file name", name.to_string_lossy());
    }
    let dir = File::open(folder)
        .with_context(|| format!("could not open the folder {}", folder.display()))?;
    if !dir.metadata()?.is_dir() {
        bail!("{} is not a folder", folder.display());
    }
    let cname = std::ffi::CString::new(bytes).expect("no NUL");
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            cname.as_ptr(),
            libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) {
            bail!(
                "{} is a symbolic link; recovery only repairs regular files in the folder it owns",
                name.to_string_lossy()
            );
        }
        return Err(err).with_context(|| format!("could not open {}", name.to_string_lossy()));
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("{} is not a regular file", name.to_string_lossy());
    }
    // Only where the volume can make hard links: elsewhere the count is
    // how the volume reports links, not a second name (#56).
    if meta.nlink() > 1 && crate::hard_links_possible_fd(&file) {
        bail!(
            "{} has {} names (hard links); recovery only repairs files no other folder can reach",
            name.to_string_lossy(),
            meta.nlink()
        );
    }
    // A recorder holds its movie locked while it writes (`Writer::create`):
    // a file still being written, even one renamed into this folder, is
    // left alone. The lock stays with this handle for the repair. A file
    // system that refuses locks (the caller already holds the folder's
    // lock, exclusively) is repaired without one, as it was recorded.
    // A helper being launched holds a copy of the lock until it has started,
    // so a lock is only a recorder's if it stays.
    let mut locked = file.try_lock();
    for _ in 0..5 {
        if !matches!(locked, Err(std::fs::TryLockError::WouldBlock)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        locked = file.try_lock();
    }
    match locked {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => bail!(
            "{} is still being written by a running recorder; it is left alone",
            name.to_string_lossy()
        ),
        Err(std::fs::TryLockError::Error(err)) => {
            isocast_diagnostics::diagnostic!("warn";
                "isocastd: {} can't be locked ({err}); repairing it without the lock",
                name.to_string_lossy()
            );
        }
    }
    Ok(file)
}

/// Finish an interrupted file from its fragments. Returns `None` when the
/// file isn't one of ours or is already finished.
///
/// The 16 bytes after `ftyp` are the placeholder (`free`) while recording
/// and the `mdat` header once finished; a crash in the middle of that
/// patch can leave any of the 17 mixtures (0 to 16 bytes of the new
/// header). So those bytes are never trusted, and never decide anything:
/// the file is one of ours if the fragmented `moov` (with `mvex`) sits
/// right behind them, where the first fragment put it; it is finished if
/// a complete final `moov` follows the fragments *and* the 16 bytes are
/// exactly the `mdat` header that ends on it; anything else is scanned and
/// patched (again). The caller opens the file (`open_for_repair`), so only
/// a regular file inside the folder it owns is ever modified.
pub fn recover(file: &mut File) -> Result<Option<Recovered>> {
    let len = file.metadata()?.len();
    if len > i64::MAX as u64 {
        bail!("media file exceeds supported offsets");
    }
    // Ours, byte for byte: fixed-size `ftyp` prefix reads so a foreign file's
    // `ftyp` size cannot request a large allocation or fail on >64 MiB.
    let mut matched = None;
    for container in [Container::Mov, Container::Mp4] {
        let expected = ftyp(container, true);
        let expected_len = expected.len() as u64;
        if len >= expected_len {
            let mut actual = vec![0u8; expected.len()];
            file.read_exact_at(&mut actual, 0)?;
            if actual == expected {
                matched = Some((container, expected_len));
                break;
            }
        }
    }
    let Some((container, ftyp_size)) = matched else {
        return Ok(None);
    };
    let probe = ftyp_size
        .checked_add(PLACEHOLDER as u64)
        .context("offset overflow")?;
    if len < probe {
        return Ok(None);
    }
    let mut placeholder = [0u8; PLACEHOLDER];
    file.read_exact_at(&mut placeholder, ftyp_size)?;
    if len == probe && placeholder == placeholder_bytes() {
        bail!(
            "no picture reached the file before the recording was interrupted (a take \
             shorter than two frames is not kept)"
        );
    }
    if len.saturating_sub(probe) < 8 {
        return Ok(None);
    }
    // Ours: the fragmented moov right behind the placeholder (checked via
    // direct child headers so already-finished files avoid loading bodies).
    let Some(first_shape) = inspect_moov(file, probe, len)?.filter(|s| s.has_mvex) else {
        if placeholder == placeholder_bytes() {
            let (_, first_kind, _) = read_header(file, probe, len)?;
            if &first_kind != b"moov" {
                bail!(
                    "no picture reached the file before the recording was interrupted (a take \
                     shorter than two frames is not kept)"
                );
            }
        }
        return Ok(None);
    };
    let first_fragment = probe
        .checked_add(first_shape.size)
        .context("offset overflow")?;
    // Fast path: check a complete final `moov` where the placeholder's length
    // field points without scanning every fragment or loading `stsz` into RAM.
    let pointed_len = u64::from_be_bytes([
        placeholder[8],
        placeholder[9],
        placeholder[10],
        placeholder[11],
        placeholder[12],
        placeholder[13],
        placeholder[14],
        placeholder[15],
    ]);
    if let Some(at) = ftyp_size.checked_add(pointed_len)
        && is_final_moov(file, at, first_fragment, len)?
    {
        return patch_final_moov(file, ftyp_size, &placeholder, at);
    }
    // Walk top-level headers behind the initial `moov` with no allocations to
    // find an unpatched trailing final `moov` (a crash during `finish`) and
    // bound the complete `moof`+`mdat` prefix.
    let mut pos = first_fragment;
    let mut scan_end = first_fragment;
    let mut moov_at = None;
    while len.saturating_sub(pos) >= 8 {
        let (size, kind, header) = read_header(file, pos, len)?;
        if kind[0] == ABANDONED_KIND || size < header || size > len - pos {
            break;
        }
        if &kind == b"moov" {
            if is_final_moov(file, pos, first_fragment, len)? {
                moov_at = Some(pos);
            }
            break;
        }
        if &kind != b"moof" {
            break;
        }
        let mdat_pos = pos + size;
        if len.saturating_sub(mdat_pos) < 8 {
            break;
        }
        let (mdat_size, mdat_kind, mdat_hdr) = read_header(file, mdat_pos, len)?;
        if &mdat_kind != b"mdat" || mdat_size < mdat_hdr || mdat_size > len - mdat_pos {
            break;
        }
        pos = mdat_pos + mdat_size;
        scan_end = pos;
    }
    if let Some(at) = moov_at {
        return patch_final_moov(file, ftyp_size, &placeholder, at);
    }
    let moov_body = read_range(
        file,
        probe + first_shape.header,
        first_shape.size - first_shape.header,
    )?;
    let tracks = parse_tracks(&moov_body)?;
    let created = parse_created(&moov_body);
    if tracks.is_empty() {
        bail!("the fragment index describes no tracks");
    }
    let has_audio = tracks
        .iter()
        .any(|t| matches!(t.kind, TrackKind::Audio { .. }));
    let mut samples: Vec<TrackIndex> = tracks
        .iter()
        .map(|t| TrackIndex::new(matches!(t.kind, TrackKind::Video { .. })))
        .collect();
    let mut fragments = 0u32;
    let mut total_samples = 0usize;
    let mut end = first_fragment;
    let mut pos = first_fragment;
    while pos < scan_end {
        let (size, kind, header) = read_header(file, pos, scan_end)?;
        if &kind != b"moof" || size < header || size > scan_end - pos {
            break;
        }
        let mdat_pos = pos + size;
        let (mdat_size, mdat_kind, mdat_hdr) = read_header(file, mdat_pos, scan_end)?;
        if &mdat_kind != b"mdat" || mdat_size < mdat_hdr || mdat_size > scan_end - mdat_pos {
            break;
        }
        let body_len = size - header;
        if body_len > MAX_INDEX_BOX {
            break;
        }
        // Keep I/O errors propagating; only malformed `moof` contents end the
        // accepted prefix so earlier valid fragments are still recovered.
        let body = read_range(file, pos + header, body_len)?;
        let data_start = mdat_pos + mdat_hdr;
        let data_end = mdat_pos + mdat_size;
        let budget = MAX_RECOVER_SAMPLES.saturating_sub(total_samples);
        let Ok(parsed) = parse_moof(&body, pos, &tracks, data_end - data_start, budget) else {
            break;
        };
        if parsed.is_empty() {
            break;
        }
        let shift_for = |track: usize| match tracks[track].kind {
            TrackKind::Video { .. } if has_audio => video_shift(tracks[track].timescale),
            _ => 0,
        };
        // Validate every sample in this `moof` before retaining any of them.
        let whole = parsed.iter().all(|&(track, sample)| {
            let Some(sample_end) = sample.offset.checked_add(u64::from(sample.size)) else {
                return false;
            };
            let time = sample.time.saturating_sub(shift_for(track));
            sample.offset >= data_start
                && sample_end <= data_end
                && time.checked_add(u64::from(sample.duration)).is_some()
        });
        if !whole {
            break;
        }
        for &(track, sample) in &parsed {
            samples[track].push(Sample {
                time: sample.time.saturating_sub(shift_for(track)),
                ..sample
            });
        }
        total_samples += parsed.len();
        fragments = fragments.saturating_add(1);
        end = data_end;
        pos = data_end;
    }
    if samples.iter().all(TrackIndex::is_empty) {
        bail!("no complete fragment reached the file before the recording was interrupted");
    }
    // Each kept track presents all the media it has (after the priming an
    // audio track skips); the movie is as long as the longest of them, so
    // sound recorded after the last saved picture, or with no picture at all,
    // stays presented.
    let report: Vec<RecoveredTrack> = tracks
        .iter()
        .zip(&samples)
        .map(|(t, s)| RecoveredTrack {
            video: matches!(t.kind, TrackKind::Video { .. }),
            samples: s.len(),
            seconds: s.end_time().saturating_sub(t.skip) as f64 / f64::from(t.timescale),
        })
        .collect();
    let duration = tracks
        .iter()
        .zip(&samples)
        .filter(|(_, s)| !s.is_empty())
        .map(|(t, s)| movie_ticks(s.end_time().saturating_sub(t.skip), t.timescale))
        .max()
        .unwrap_or(0);
    let moov = moov(container, &tracks, Some(&samples), duration, created);
    seal_and_finalize(file, len, end, ftyp_size, &moov)?;
    file.sync_data()?;
    Ok(Some(Recovered {
        fragments,
        tracks: report,
        rebuilt: true,
    }))
}

/// The video delay that stands in for the AAC edit list while the file is
/// fragmented, in a video timescale.
pub fn video_shift(timescale: u32) -> u64 {
    AAC_PRIMING * u64::from(timescale) / u64::from(MOVIE_TIMESCALE)
}

fn patch_final_moov(
    file: &mut File,
    ftyp_size: u64,
    placeholder: &[u8; PLACEHOLDER],
    at: u64,
) -> Result<Option<Recovered>> {
    let mdat_size = at.checked_sub(ftyp_size).context("mdat size underflow")?;
    let header = mdat_header(mdat_size);
    if *placeholder == header {
        return Ok(None);
    }
    // The prior process may have crashed between writing `moov` and syncing
    // it; make `moov` and media durable before publishing the header patch.
    file.sync_data()?;
    file.write_all_at(&header, ftyp_size)?;
    file.sync_data()?;
    Ok(Some(Recovered {
        fragments: 0,
        tracks: Vec::new(),
        rebuilt: false,
    }))
}

fn seal_and_finalize(
    file: &mut File,
    len: u64,
    end: u64,
    ftyp_size: u64,
    moov: &[u8],
) -> Result<()> {
    let mut append_at = len.max(end);
    let mut seal_err = None;
    if append_at > end {
        // Seal the first unaccepted trailing box with a single-byte marker
        // before appending `moov`, so a crash mid-repair can never let a
        // truncated `mdat` swallow the appended `moov` on the next launch.
        let marker_at = end.checked_add(4).context("offset overflow")?;
        let min_len = marker_at.checked_add(1).context("offset overflow")?;
        match file.write_all_at(&[ABANDONED_KIND], marker_at) {
            Ok(()) => {
                file.sync_data()?;
                // Sealing a tail shorter than 5 bytes extends the file; do
                // not overwrite the marker by seeking to the old length.
                let current = file.metadata()?.len();
                if current < append_at.max(min_len) {
                    bail!("media file shrank during recovery");
                }
                append_at = current;
            }
            Err(err) if err.raw_os_error() == Some(libc::ENOSPC) => {
                seal_err = Some(anyhow::Error::from(err));
            }
            Err(err) => return Err(err.into()),
        }
    }
    let result = match seal_err {
        Some(err) => Err(err),
        None => finalize(file, append_at, ftyp_size, moov, true),
    };
    if let Err(err) = result {
        if append_at > end && is_enospc(&err) {
            // Reclaim the rejected trailing bytes and retry directly at `end`.
            file.sync_data()?;
            file.set_len(end)?;
            file.sync_data()?;
            finalize(file, end, ftyp_size, moov, true)?;
        } else {
            return Err(err);
        }
    }
    Ok(())
}

struct MoovShape {
    header: u64,
    size: u64,
    has_mvhd: bool,
    has_trak: bool,
    has_mvex: bool,
    exact: bool,
}

/// Inspect a `moov` box by reading only its direct child headers.
fn inspect_moov(file: &File, at: u64, len: u64) -> Result<Option<MoovShape>> {
    if len.saturating_sub(at) < 8 {
        return Ok(None);
    }
    let (size, kind, header) = read_header(file, at, len)?;
    if &kind != b"moov" || size < header || size > len - at {
        return Ok(None);
    }
    let end = at + size;
    let mut pos = at + header;
    let mut count = 0usize;
    let mut has_mvhd = false;
    let mut has_trak = false;
    let mut has_mvex = false;
    let mut exact = true;
    while pos < end {
        if count >= MAX_MOOV_CHILDREN || end - pos < 8 {
            exact = false;
            break;
        }
        let (child_size, child_kind, child_header) = read_header(file, pos, end)?;
        if child_size < child_header || child_size > end - pos {
            exact = false;
            break;
        }
        match &child_kind {
            b"mvhd" => has_mvhd = true,
            b"trak" => has_trak = true,
            b"mvex" => has_mvex = true,
            _ => {}
        }
        pos += child_size;
        count += 1;
    }
    exact &= pos == end;
    Ok(Some(MoovShape {
        header,
        size,
        has_mvhd,
        has_trak,
        has_mvex,
        exact,
    }))
}

fn is_final_moov(file: &File, at: u64, first_fragment: u64, len: u64) -> Result<bool> {
    if at < first_fragment {
        return Ok(false);
    }
    let Some(shape) = inspect_moov(file, at, len)? else {
        return Ok(false);
    };
    Ok(at.checked_add(shape.size) == Some(len)
        && shape.exact
        && shape.has_mvhd
        && shape.has_trak
        && !shape.has_mvex)
}

fn movie_ticks(ticks: u64, timescale: u32) -> u64 {
    if timescale == 0 {
        return 0;
    }
    let scaled = u128::from(ticks) * u128::from(MOVIE_TIMESCALE) / u128::from(timescale);
    scaled.min(u128::from(u64::MAX)) as u64
}

fn read_header(file: &File, pos: u64, len: u64) -> Result<(u64, [u8; 4], u64)> {
    if len.saturating_sub(pos) < 8 {
        return Ok((0, [0; 4], 8));
    }
    let mut head = [0u8; 8];
    file.read_exact_at(&mut head, pos)?;
    let raw = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let kind = [head[4], head[5], head[6], head[7]];
    match raw {
        // This writer never emits size-0 (extend-to-EOF) boxes; rejecting them
        // prevents a zeroed/torn header from swallowing trailing bytes.
        0 => Ok((0, kind, 8)),
        1 => {
            if len.saturating_sub(pos) < 16 {
                return Ok((0, kind, 16));
            }
            let mut large = [0u8; 8];
            file.read_exact_at(&mut large, pos + 8)?;
            Ok((u64::from_be_bytes(large), kind, 16))
        }
        n => Ok((u64::from(n), kind, 8)),
    }
}

fn read_range(file: &File, pos: u64, len: u64) -> Result<Vec<u8>> {
    if len > MAX_INDEX_BOX {
        bail!("a {len}-byte index box is not plausible");
    }
    let n = usize::try_from(len).context("index box size overflow")?;
    let mut data = vec![0u8; n];
    file.read_exact_at(&mut data, pos)?;
    Ok(data)
}

/// Children of a box body: (kind, body slice, start offset).
fn children(body: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8], usize)> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        let head = body.get(pos..pos.checked_add(8)?)?;
        let raw = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
        let kind = [head[4], head[5], head[6], head[7]];
        let (size, header) = match raw {
            0 => return None,
            1 => {
                let ext = body.get(pos.checked_add(8)?..pos.checked_add(16)?)?;
                let large = u64::from_be_bytes(ext.try_into().ok()?);
                (usize::try_from(large).ok()?, 16usize)
            }
            n => (usize::try_from(n).ok()?, 8usize),
        };
        if size < header {
            return None;
        }
        let content_start = pos.checked_add(header)?;
        let end = pos.checked_add(size)?;
        let slice = body.get(content_start..end)?;
        let start = pos;
        pos = end;
        Some((kind, slice, start))
    })
}

fn find_box<'a>(body: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children(body).find(|(k, ..)| k == kind).map(|(_, b, _)| b)
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(at..at.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

fn be64(data: &[u8], at: usize) -> Option<u64> {
    let bytes: [u8; 8] = data.get(at..at.checked_add(8)?)?.try_into().ok()?;
    Some(u64::from_be_bytes(bytes))
}

fn be16(data: &[u8], at: usize) -> Option<u16> {
    let bytes: [u8; 2] = data.get(at..at.checked_add(2)?)?.try_into().ok()?;
    Some(u16::from_be_bytes(bytes))
}

/// The creation time a `moov`'s `mvhd` carries ([`movie_time`]), 0 if none.
fn parse_created(moov: &[u8]) -> u64 {
    let Some(mvhd) = find_box(moov, b"mvhd") else {
        return 0;
    };
    if mvhd.first().copied().unwrap_or(0) == 1 {
        be64(mvhd, 4).unwrap_or(0)
    } else {
        be32(mvhd, 4).map_or(0, u64::from)
    }
}

/// The tracks of a fragmented `moov`, in track id order (ids are 1-based
/// positions, as this writer assigns them).
fn parse_tracks(moov: &[u8]) -> Result<Vec<Track>> {
    let mut tracks = Vec::new();
    for (kind, trak, _) in children(moov) {
        if &kind != b"trak" {
            continue;
        }
        if tracks.len() >= MAX_TRACKS {
            bail!("too many tracks in fragment index");
        }
        let tkhd = find_box(trak, b"tkhd").context("a track without tkhd")?;
        let (id_at, size_at) = match tkhd.first().copied() {
            Some(0) => (12, 76),
            Some(1) => (20, 88),
            _ => bail!("unsupported tkhd version"),
        };
        let id = usize::try_from(be32(tkhd, id_at).context("tkhd")?).context("tkhd id")?;
        let mdia = find_box(trak, b"mdia").context("a track without mdia")?;
        let mdhd = find_box(mdia, b"mdhd").context("mdhd")?;
        let timescale = match mdhd.first().copied() {
            Some(0) => be32(mdhd, 12),
            Some(1) => be32(mdhd, 20),
            _ => bail!("unsupported mdhd version"),
        }
        .context("mdhd timescale")?;
        if timescale == 0 {
            bail!("mdhd timescale is zero");
        }
        let hdlr = find_box(mdia, b"hdlr").context("hdlr")?;
        let handler: [u8; 4] = hdlr
            .get(8..12)
            .and_then(|b| b.try_into().ok())
            .context("hdlr type")?;
        let minf = find_box(mdia, b"minf").context("minf")?;
        let stbl = find_box(minf, b"stbl").context("stbl")?;
        let stsd = find_box(stbl, b"stsd").context("stsd")?;
        let entry_len =
            usize::try_from(be32(stsd, 8).context("stsd entry")?).context("stsd entry size")?;
        if entry_len < 8 {
            bail!("stsd entry is shorter than its header");
        }
        let entry_end = 8usize
            .checked_add(entry_len)
            .context("stsd entry overflow")?;
        let sample_entry = stsd
            .get(8..entry_end)
            .context("stsd entry is cut short")?
            .to_vec();
        let kind = match &handler {
            b"vide" => TrackKind::Video {
                width: (be32(tkhd, size_at).context("tkhd width")? >> 16) as u16,
                height: (be32(tkhd, size_at + 4).context("tkhd height")? >> 16) as u16,
            },
            b"soun" => TrackKind::Audio {
                channels: be16(&sample_entry, 24).unwrap_or(2),
                sample_rate: timescale,
            },
            other => bail!(
                "unsupported track handler {:?}",
                String::from_utf8_lossy(other)
            ),
        };
        let skip = match kind {
            TrackKind::Audio { .. } if sample_entry.get(4..8) == Some(b"mp4a".as_slice()) => {
                AAC_PRIMING
            }
            _ => 0,
        };
        tracks.push((
            id,
            Track {
                kind,
                timescale,
                sample_entry,
                skip,
            },
        ));
    }
    tracks.sort_by_key(|(id, _)| *id);
    if tracks.iter().enumerate().any(|(i, (id, _))| *id != i + 1) {
        bail!("track ids are not 1..n");
    }
    Ok(tracks.into_iter().map(|(_, t)| t).collect())
}

/// The samples a `moof` at `moof_offset` describes, as (track index, sample).
fn parse_moof(
    moof: &[u8],
    moof_offset: u64,
    tracks: &[Track],
    data_len: u64,
    budget: usize,
) -> Result<Vec<(usize, Sample)>> {
    let mut out = Vec::new();
    let mut used_data = 0u64;
    for (kind, traf, _) in children(moof) {
        if &kind != b"traf" {
            continue;
        }
        let tfhd = find_box(traf, b"tfhd").context("tfhd")?;
        let flags = be32(tfhd, 0).context("tfhd")? & 0xff_ffff;
        let track_id =
            usize::try_from(be32(tfhd, 4).context("tfhd track")?).context("tfhd track")?;
        let track = track_id
            .checked_sub(1)
            .filter(|i| *i < tracks.len())
            .context("tfhd names an unknown track")?;
        let mut at = 8usize;
        let mut base = moof_offset;
        if flags & 0x1 != 0 {
            base = be64(tfhd, at).context("tfhd base")?;
            at += 8;
        }
        if flags & 0x2 != 0 {
            let _ = be32(tfhd, at).context("tfhd sample description")?;
            at += 4;
        }
        let mut default_duration = 0;
        if flags & 0x8 != 0 {
            default_duration = be32(tfhd, at).context("tfhd duration")?;
            at += 4;
        }
        let mut default_size = 0;
        if flags & 0x10 != 0 {
            default_size = be32(tfhd, at).context("tfhd size")?;
            at += 4;
        }
        let mut default_flags = 0;
        if flags & 0x20 != 0 {
            default_flags = be32(tfhd, at).context("tfhd flags")?;
        }
        let tfdt = find_box(traf, b"tfdt").context("tfdt")?;
        let mut time = match tfdt.first().copied() {
            Some(0) => u64::from(be32(tfdt, 4).context("tfdt")?),
            Some(1) => be64(tfdt, 4).context("tfdt")?,
            _ => bail!("unsupported tfdt version"),
        };
        for (kind, trun, _) in children(traf) {
            if &kind != b"trun" {
                continue;
            }
            let flags = be32(trun, 0).context("trun")? & 0xff_ffff;
            let count = be32(trun, 4).context("trun count")?;
            let mut at = 8usize;
            let mut offset = base;
            if flags & 0x1 != 0 {
                let data_offset = be32(trun, at).context("trun offset")? as i32;
                offset = base
                    .checked_add_signed(i64::from(data_offset))
                    .context("offset")?;
                at += 4;
            }
            let mut first_flags = None;
            if flags & 0x4 != 0 {
                first_flags = Some(be32(trun, at).context("trun first flags")?);
                at += 4;
            }
            let row_bytes = usize::from(flags & 0x100 != 0) * 4
                + usize::from(flags & 0x200 != 0) * 4
                + usize::from(flags & 0x400 != 0) * 4
                + usize::from(flags & 0x800 != 0) * 4;
            let count_usize = usize::try_from(count).context("trun count overflow")?;
            let remaining = trun.len().checked_sub(at).context("trun is cut short")?;
            if row_bytes > 0 {
                let needed = count_usize
                    .checked_mul(row_bytes)
                    .context("trun size overflow")?;
                if needed > remaining {
                    bail!("trun sample table is cut short");
                }
            } else if count > 0 {
                if default_size == 0 {
                    bail!("trun specifies zero-sized default samples");
                }
                let span = u64::from(count)
                    .checked_mul(u64::from(default_size))
                    .context("trun data overflow")?;
                if span > data_len.saturating_sub(used_data) {
                    bail!("trun default samples exceed mdat");
                }
            }
            if count_usize > budget.saturating_sub(out.len()) {
                bail!("fragment exceeds sample budget");
            }
            out.reserve(count_usize);
            for i in 0..count {
                let mut duration = default_duration;
                let mut size = default_size;
                let mut sample_flags = default_flags;
                if flags & 0x100 != 0 {
                    duration = be32(trun, at).context("trun duration")?;
                    at += 4;
                }
                if flags & 0x200 != 0 {
                    size = be32(trun, at).context("trun size")?;
                    at += 4;
                }
                if flags & 0x400 != 0 {
                    sample_flags = be32(trun, at).context("trun flags")?;
                    at += 4;
                }
                if flags & 0x800 != 0 {
                    let _ = be32(trun, at).context("trun composition offset")?;
                    at += 4;
                }
                if i == 0
                    && let Some(first) = first_flags
                {
                    sample_flags = first;
                }
                used_data = used_data
                    .checked_add(u64::from(size))
                    .context("trun data overflow")?;
                if used_data > data_len {
                    bail!("trun samples exceed mdat");
                }
                let next_offset = offset
                    .checked_add(u64::from(size))
                    .context("sample offset overflow")?;
                let next_time = time
                    .checked_add(u64::from(duration))
                    .context("sample time overflow")?;
                out.push((
                    track,
                    Sample {
                        offset,
                        size,
                        time,
                        duration,
                        sync: sample_flags & 0x1_0000 == 0,
                    },
                ));
                offset = next_offset;
                time = next_time;
            }
        }
    }
    Ok(out)
}

// Box builders.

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
    let body_len = body.len() as u64;
    let header_len = if body_len.saturating_add(8) > u64::from(u32::MAX) {
        16
    } else {
        8
    };
    let mut out = Vec::with_capacity(header_len + body.len());
    out.extend_from_slice(&box_header(kind, body_len + header_len as u64));
    out.extend_from_slice(body);
    out
}

fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 12);
    push_full(&mut out, kind, version, flags, |out| {
        out.extend_from_slice(body);
    });
    out
}

/// Append a box directly into `out`, patching its size in place so nested
/// `moov`/`moof` builders avoid repeated full-table copies.
fn push_box(out: &mut Vec<u8>, kind: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(kind);
    body(out);
    let size = out.len() - start;
    if let Ok(size32) = u32::try_from(size) {
        out[start..start + 4].copy_from_slice(&size32.to_be_bytes());
    } else {
        let total = size as u64 + 8;
        out[start..start + 4].copy_from_slice(&1u32.to_be_bytes());
        out.splice(start + 8..start + 8, total.to_be_bytes());
    }
}

fn push_full(
    out: &mut Vec<u8>,
    kind: &[u8; 4],
    version: u8,
    flags: u32,
    body: impl FnOnce(&mut Vec<u8>),
) {
    push_box(out, kind, |out| {
        out.extend_from_slice(&((u32::from(version) << 24) | (flags & 0xff_ffff)).to_be_bytes());
        body(out);
    });
}

fn placeholder() -> Vec<u8> {
    placeholder_bytes().to_vec()
}

fn placeholder_bytes() -> [u8; PLACEHOLDER] {
    let mut out = [0u8; PLACEHOLDER];
    out[..8].copy_from_slice(&box_header(b"free", PLACEHOLDER as u64));
    out
}

/// The compatible brand that marks a file as written by this writer: the
/// `ftyp` is written once at creation and never changes, so recovery can
/// require it byte for byte (an AVAssetWriter movie or any other file
/// with a similar layout is left alone). Readers ignore brands they don't
/// know.
const ISOCAST_BRAND: &[u8; 4] = b"isoc";

fn ftyp(container: Container, fragments: bool) -> Vec<u8> {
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
            body.extend_from_slice(b"mp42");
            body.extend_from_slice(b"mp41");
            body.extend_from_slice(b"isom");
            if fragments {
                body.extend_from_slice(b"iso6");
            }
        }
    }
    body.extend_from_slice(ISOCAST_BRAND);
    boxed(b"ftyp", &body)
}

/// A `moov`: fragmented (no samples, with `mvex`) or final. A final
/// `moov` leaves out a track that never got a sample (an edit over no
/// media made AVAssetReader fail the track in review).
fn moov(
    container: Container,
    tracks: &[Track],
    samples: Option<&[TrackIndex]>,
    duration: u64,
    created: u64,
) -> Vec<u8> {
    let mut timings = Vec::with_capacity(tracks.len());
    let mut mvhd_duration = duration;
    let mut cap = 256usize;
    for (index, track) in tracks.iter().enumerate() {
        let track_samples = samples.map(|s| &s[index]);
        let timing = if track_samples.is_some_and(TrackIndex::is_empty) {
            None
        } else {
            let t = track_timing(track, track_samples, duration);
            mvhd_duration = mvhd_duration.max(t.tkhd_duration);
            cap = cap
                .saturating_add(512)
                .saturating_add(track.sample_entry.len())
                .saturating_add(track_samples.map_or(0, TrackIndex::estimated_stbl_bytes));
            Some(t)
        };
        timings.push(timing);
    }
    let mut out = Vec::with_capacity(cap);
    push_box(&mut out, b"moov", |out| {
        out.extend_from_slice(&mvhd(mvhd_duration, tracks.len() as u32 + 1, created));
        for (index, track) in tracks.iter().enumerate() {
            let Some(timing) = timings[index] else {
                continue;
            };
            push_trak(
                out,
                container,
                index as u32 + 1,
                track,
                samples.map(|s| &s[index]),
                timing,
                created,
            );
        }
        if samples.is_none() {
            push_box(out, b"mvex", |out| {
                for index in 0..tracks.len() {
                    push_full(out, b"trex", 0, 0, |out| {
                        out.extend_from_slice(&(index as u32 + 1).to_be_bytes());
                        out.extend_from_slice(&1u32.to_be_bytes());
                        out.extend_from_slice(&[0u8; 12]);
                    });
                }
            });
        }
    });
    out
}

const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

/// Seconds from 1904-01-01 00:00 UTC (the QuickTime and ISO epoch) to
/// `time`, as `mvhd`, `tkhd` and `mdhd` date a movie.
pub fn movie_time(time: SystemTime) -> u64 {
    const UNIX_FROM_1904: u64 = 2_082_844_800;
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs().saturating_add(UNIX_FROM_1904))
}

/// Whether a header needs version 1 (64-bit times and duration).
fn wide(duration: u64, created: u64) -> bool {
    duration > u64::from(u32::MAX) || created > u64::from(u32::MAX)
}

/// The creation and modification times of a header (both `created`).
fn times(body: &mut Vec<u8>, v1: bool, created: u64) {
    for _ in 0..2 {
        if v1 {
            body.extend_from_slice(&created.to_be_bytes());
        } else {
            body.extend_from_slice(&(created as u32).to_be_bytes());
        }
    }
}

fn mvhd(duration: u64, next_track: u32, created: u64) -> Vec<u8> {
    let mut body = Vec::new();
    let v1 = wide(duration, created);
    times(&mut body, v1, created);
    if v1 {
        body.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
        body.extend_from_slice(&duration.to_be_bytes());
    } else {
        body.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
        body.extend_from_slice(&(duration as u32).to_be_bytes());
    }
    body.extend_from_slice(&0x1_0000u32.to_be_bytes());
    body.extend_from_slice(&0x100u16.to_be_bytes());
    body.extend_from_slice(&[0u8; 10]);
    for m in MATRIX {
        body.extend_from_slice(&m.to_be_bytes());
    }
    body.extend_from_slice(&[0u8; 24]);
    body.extend_from_slice(&next_track.to_be_bytes());
    full(b"mvhd", u8::from(v1), 0, &body)
}

#[derive(Clone, Copy)]
struct TrackTiming {
    media_duration: u64,
    tkhd_duration: u64,
    /// `Some((leading_empty, active, media_skip))` when a valid `elst` applies.
    edit: Option<(u64, u64, i64)>,
}

fn track_timing(track: &Track, samples: Option<&TrackIndex>, duration: u64) -> TrackTiming {
    let Some(samples) = samples else {
        return TrackTiming {
            media_duration: 0,
            tkhd_duration: 0,
            edit: None,
        };
    };
    let media_duration = samples.media_duration();
    let first = samples.first_time;
    let end = samples.end_time();
    // The edit presents the movie's duration, or as much of this track as its
    // media actually covers after the priming it skips. `stts` always starts
    // at zero, so a late first sample becomes a leading empty edit (-1).
    let available = movie_ticks(end.saturating_sub(track.skip), track.timescale);
    let presented = duration.min(available);
    let leading = movie_ticks(first.saturating_sub(track.skip), track.timescale);
    let skip = track.skip.saturating_sub(first);
    let media_active = movie_ticks(media_duration.saturating_sub(skip), track.timescale);
    let active = presented.saturating_sub(leading).min(media_active);
    if active > 0
        && skip < media_duration
        && let Ok(skip_i64) = i64::try_from(skip)
    {
        TrackTiming {
            media_duration,
            tkhd_duration: leading.saturating_add(active),
            edit: Some((leading, active, skip_i64)),
        }
    } else {
        // Omit invalid zero-duration or priming-only edit lists (whose
        // `media_time` would land at or past `mdhd.duration`), while keeping
        // the track's stored packets intact for early-crash recovery.
        TrackTiming {
            media_duration,
            tkhd_duration: movie_ticks(media_duration, track.timescale),
            edit: None,
        }
    }
}

fn push_edit(out: &mut Vec<u8>, v1: bool, duration: u64, media_time: i64) {
    if v1 {
        out.extend_from_slice(&duration.to_be_bytes());
        out.extend_from_slice(&media_time.to_be_bytes());
    } else {
        out.extend_from_slice(&(duration as u32).to_be_bytes());
        out.extend_from_slice(&(media_time as i32).to_be_bytes());
    }
    out.extend_from_slice(&0x1_0000u32.to_be_bytes());
}

fn push_trak(
    out: &mut Vec<u8>,
    container: Container,
    id: u32,
    track: &Track,
    samples: Option<&TrackIndex>,
    timing: TrackTiming,
    created: u64,
) {
    push_box(out, b"trak", |out| {
        out.extend_from_slice(&tkhd(id, track, timing.tkhd_duration, created));
        if let Some((leading, active, skip)) = timing.edit {
            let v1 = leading > u64::from(u32::MAX)
                || active > u64::from(u32::MAX)
                || skip > i64::from(i32::MAX);
            push_box(out, b"edts", |out| {
                push_full(out, b"elst", u8::from(v1), 0, |out| {
                    let entries: u32 = if leading > 0 { 2 } else { 1 };
                    out.extend_from_slice(&entries.to_be_bytes());
                    if leading > 0 {
                        push_edit(out, v1, leading, -1);
                    }
                    push_edit(out, v1, active, skip);
                });
            });
        }
        push_box(out, b"mdia", |out| {
            out.extend_from_slice(&mdhd(track.timescale, timing.media_duration, created));
            let (handler, name): (&[u8; 4], &str) = match track.kind {
                TrackKind::Video { .. } => (b"vide", "VideoHandler"),
                TrackKind::Audio { .. } => (b"soun", "SoundHandler"),
            };
            out.extend_from_slice(&hdlr(container, handler, name));
            push_box(out, b"minf", |out| {
                match track.kind {
                    TrackKind::Video { .. } => {
                        push_full(out, b"vmhd", 0, 1, |out| out.extend_from_slice(&[0u8; 8]));
                    }
                    TrackKind::Audio { .. } => {
                        push_full(out, b"smhd", 0, 0, |out| out.extend_from_slice(&[0u8; 4]));
                    }
                }
                if container == Container::Mov {
                    out.extend_from_slice(&hdlr(container, b"alis", "DataHandler"));
                }
                push_box(out, b"dinf", |out| {
                    push_full(out, b"dref", 0, 0, |out| {
                        out.extend_from_slice(&1u32.to_be_bytes());
                        let entry = match container {
                            Container::Mov => b"alis",
                            Container::Mp4 => b"url ",
                        };
                        push_full(out, entry, 0, 1, |_| {});
                    });
                });
                push_stbl(out, track, samples);
            });
        });
    });
}

fn tkhd(id: u32, track: &Track, duration: u64, created: u64) -> Vec<u8> {
    let mut body = Vec::new();
    let v1 = wide(duration, created);
    times(&mut body, v1, created);
    if v1 {
        body.extend_from_slice(&id.to_be_bytes());
        body.extend_from_slice(&[0u8; 4]);
        body.extend_from_slice(&duration.to_be_bytes());
    } else {
        body.extend_from_slice(&id.to_be_bytes());
        body.extend_from_slice(&[0u8; 4]);
        body.extend_from_slice(&(duration as u32).to_be_bytes());
    }
    body.extend_from_slice(&[0u8; 8]);
    body.extend_from_slice(&0u16.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes());
    let volume: u16 = match track.kind {
        TrackKind::Video { .. } => 0,
        TrackKind::Audio { .. } => 0x100,
    };
    body.extend_from_slice(&volume.to_be_bytes());
    body.extend_from_slice(&[0u8; 2]);
    for m in MATRIX {
        body.extend_from_slice(&m.to_be_bytes());
    }
    let (width, height) = match track.kind {
        TrackKind::Video { width, height } => (u32::from(width) << 16, u32::from(height) << 16),
        TrackKind::Audio { .. } => (0, 0),
    };
    body.extend_from_slice(&width.to_be_bytes());
    body.extend_from_slice(&height.to_be_bytes());
    full(b"tkhd", u8::from(v1), 0xf, &body)
}

fn mdhd(timescale: u32, duration: u64, created: u64) -> Vec<u8> {
    let mut body = Vec::new();
    let v1 = wide(duration, created);
    times(&mut body, v1, created);
    if v1 {
        body.extend_from_slice(&timescale.to_be_bytes());
        body.extend_from_slice(&duration.to_be_bytes());
    } else {
        body.extend_from_slice(&timescale.to_be_bytes());
        body.extend_from_slice(&(duration as u32).to_be_bytes());
    }
    // Language "und", then pre-defined.
    body.extend_from_slice(&0x55c4u16.to_be_bytes());
    body.extend_from_slice(&[0u8; 2]);
    full(b"mdhd", u8::from(v1), 0, &body)
}

fn hdlr(container: Container, handler: &[u8; 4], name: &str) -> Vec<u8> {
    let mut body = Vec::new();
    match container {
        Container::Mov => {
            body.extend_from_slice(if handler == b"alis" { b"dhlr" } else { b"mhlr" });
            body.extend_from_slice(handler);
            body.extend_from_slice(b"appl");
            body.extend_from_slice(&[0u8; 8]);
            body.push(name.len() as u8);
            body.extend_from_slice(name.as_bytes());
        }
        Container::Mp4 => {
            body.extend_from_slice(&[0u8; 4]);
            body.extend_from_slice(handler);
            body.extend_from_slice(&[0u8; 12]);
            body.extend_from_slice(name.as_bytes());
            body.push(0);
        }
    }
    full(b"hdlr", 0, 0, &body)
}

fn push_stbl(out: &mut Vec<u8>, track: &Track, samples: Option<&TrackIndex>) {
    push_box(out, b"stbl", |out| {
        push_full(out, b"stsd", 0, 0, |out| {
            out.extend_from_slice(&1u32.to_be_bytes());
            out.extend_from_slice(&track.sample_entry);
        });
        let count = samples.map_or(0, TrackIndex::len);
        // AAC: every packet is in a "roll" group with distance -1, so
        // AVFoundation decodes from the packet before the edit's start instead
        // of skipping to the first whole packet after it (what AVAssetWriter
        // writes; without it AVAssetReader began the audio 64 ms late).
        if track.skip > 0 && count > 0 {
            push_full(out, b"sgpd", 1, 0, |out| {
                out.extend_from_slice(b"roll");
                out.extend_from_slice(&2u32.to_be_bytes());
                out.extend_from_slice(&1u32.to_be_bytes());
                out.extend_from_slice(&(-1i16).to_be_bytes());
            });
            push_full(out, b"sbgp", 0, 0, |out| {
                out.extend_from_slice(b"roll");
                out.extend_from_slice(&1u32.to_be_bytes());
                out.extend_from_slice(&(count as u32).to_be_bytes());
                out.extend_from_slice(&1u32.to_be_bytes());
            });
        }
        push_full(out, b"stts", 0, 0, |out| match samples {
            Some(samples) => samples.write_stts(out),
            None => out.extend_from_slice(&0u32.to_be_bytes()),
        });
        if matches!(track.kind, TrackKind::Video { .. })
            && let Some(samples) = samples
            && samples.has_non_sync
        {
            push_full(out, b"stss", 0, 0, |out| {
                out.extend_from_slice(&(samples.syncs.len() as u32).to_be_bytes());
                for &s in &samples.syncs {
                    out.extend_from_slice(&s.to_be_bytes());
                }
            });
        }
        let chunks: &[(u64, u32)] = samples.map_or(&[], |s| s.chunks.as_slice());
        push_full(out, b"stsc", 0, 0, |out| {
            let count_pos = out.len();
            out.extend_from_slice(&0u32.to_be_bytes());
            let mut entries = 0u32;
            let mut prev = None;
            for (i, &(_, run)) in chunks.iter().enumerate() {
                if prev != Some(run) {
                    out.extend_from_slice(&(i as u32 + 1).to_be_bytes());
                    out.extend_from_slice(&run.to_be_bytes());
                    out.extend_from_slice(&1u32.to_be_bytes());
                    prev = Some(run);
                    entries += 1;
                }
            }
            out[count_pos..count_pos + 4].copy_from_slice(&entries.to_be_bytes());
        });
        push_full(out, b"stsz", 0, 0, |out| {
            out.extend_from_slice(&0u32.to_be_bytes());
            out.extend_from_slice(&(count as u32).to_be_bytes());
            if let Some(samples) = samples {
                for &size in &samples.sizes {
                    out.extend_from_slice(&size.to_be_bytes());
                }
            }
        });
        // 32-bit chunk offsets unless the file needs more: AVFoundation reads
        // the fragments of an unfinished movie only after an (empty) `stco`,
        // not a `co64` (one sample, then nothing, with `co64`), and small
        // finished files are then also what every reader expects.
        if chunks
            .iter()
            .all(|&(offset, _)| offset <= u64::from(u32::MAX))
        {
            push_full(out, b"stco", 0, 0, |out| {
                out.extend_from_slice(&(chunks.len() as u32).to_be_bytes());
                for &(offset, _) in chunks {
                    out.extend_from_slice(&(offset as u32).to_be_bytes());
                }
            });
        } else {
            push_full(out, b"co64", 0, 0, |out| {
                out.extend_from_slice(&(chunks.len() as u32).to_be_bytes());
                for &(offset, _) in chunks {
                    out.extend_from_slice(&offset.to_be_bytes());
                }
            });
        }
    });
}

/// Sample flags of a video sample in a `trun`.
fn sample_flags(sync: bool) -> u32 {
    if sync {
        // Depends on no other sample.
        0x0200_0000
    } else {
        // Depends on others, not a sync sample.
        0x0101_0000
    }
}

/// Build a `moof` in one pass, patching each `trun`'s `data_offset` once the
/// box's final size is known.
fn moof(
    sequence: u32,
    tracks: &[Track],
    fragment: &[FragmentTrack<'_>],
    mdat_hdr_len: u64,
    video_shift: u64,
) -> Result<Vec<u8>> {
    let mut cap = 64usize;
    for (index, part) in fragment.iter().enumerate() {
        if part.samples.is_empty() {
            continue;
        }
        let video = matches!(tracks[index].kind, TrackKind::Video { .. });
        let shift = if video { video_shift } else { 0 };
        part.samples[0]
            .1
            .checked_add(shift)
            .context("fragment decode time overflow")?;
        let row = if video { 12 } else { 8 };
        cap = cap
            .saturating_add(64)
            .saturating_add(part.samples.len().saturating_mul(row));
    }
    let mut out = Vec::with_capacity(cap.saturating_add(mdat_hdr_len as usize));
    let mut patches: Vec<(usize, u64)> = Vec::with_capacity(fragment.len());
    let mut rel_offset = 0u64;
    push_box(&mut out, b"moof", |out| {
        push_full(out, b"mfhd", 0, 0, |out| {
            out.extend_from_slice(&sequence.to_be_bytes());
        });
        for (index, part) in fragment.iter().enumerate() {
            if part.samples.is_empty() {
                rel_offset += part.data.len() as u64;
                continue;
            }
            let video = matches!(tracks[index].kind, TrackKind::Video { .. });
            let shift = if video { video_shift } else { 0 };
            let first_time = part.samples[0].1 + shift;
            let flags = if video { 0x701 } else { 0x301 };
            push_box(out, b"traf", |out| {
                // tfhd: default-base-is-moof, sample description 1.
                push_full(out, b"tfhd", 0, 0x2_0002, |out| {
                    out.extend_from_slice(&(index as u32 + 1).to_be_bytes());
                    out.extend_from_slice(&1u32.to_be_bytes());
                });
                push_full(out, b"tfdt", 1, 0, |out| {
                    out.extend_from_slice(&first_time.to_be_bytes());
                });
                // trun: data offset, per-sample duration and size (and flags for video).
                push_full(out, b"trun", 0, flags, |out| {
                    out.extend_from_slice(&(part.samples.len() as u32).to_be_bytes());
                    patches.push((out.len(), rel_offset));
                    out.extend_from_slice(&0u32.to_be_bytes());
                    for &(size, _, duration, sync) in part.samples {
                        out.extend_from_slice(&duration.to_be_bytes());
                        out.extend_from_slice(&size.to_be_bytes());
                        if video {
                            out.extend_from_slice(&sample_flags(sync).to_be_bytes());
                        }
                    }
                });
            });
            rel_offset += part.data.len() as u64;
        }
    });
    let data_start = (out.len() as u64)
        .checked_add(mdat_hdr_len)
        .context("fragment offset overflow")?;
    // Checking `i32::try_from` also guarantees `out.len() <= i32::MAX`, so no
    // 64-bit `largesize` splice occurred to shift any `patch_pos`.
    for (patch_pos, rel) in patches {
        let offset = data_start
            .checked_add(rel)
            .and_then(|v| i32::try_from(v).ok())
            .context("fragment trun data_offset exceeds i32::MAX")?;
        out[patch_pos..patch_pos + 4].copy_from_slice(&offset.to_be_bytes());
    }
    Ok(out)
}

// Sample entries.

/// A video sample entry for `fourcc` with the codec's own atoms (`avcC`,
/// `hvcC`, ...) and Rec. 709 colour tags.
pub fn video_sample_entry(
    fourcc: [u8; 4],
    width: u16,
    height: u16,
    depth: u16,
    name: &str,
    atoms: &[([u8; 4], Vec<u8>)],
) -> Vec<u8> {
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
        let mut colr = b"nclc".to_vec();
        colr.extend_from_slice(&1u16.to_be_bytes());
        colr.extend_from_slice(&1u16.to_be_bytes());
        colr.extend_from_slice(&1u16.to_be_bytes());
        body.extend(boxed(b"colr", &colr));
    }
    boxed(&fourcc, &body)
}

/// An AAC-LC sample entry: QuickTime's (version 1, with a `wave` atom) or
/// MP4's (version 0, `esds` directly).
pub fn aac_sample_entry(container: Container, channels: u16, sample_rate: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&[0u8; 6]);
    body.extend_from_slice(&1u16.to_be_bytes());
    let esds = esds(channels, sample_rate);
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
    boxed(b"mp4a", &body)
}

fn esds(channels: u16, sample_rate: u32) -> Vec<u8> {
    let rate_index = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
    ]
    .iter()
    .position(|r| *r == sample_rate)
    .unwrap_or(3) as u16;
    // AudioSpecificConfig: AAC LC (2), the rate index, the channel configuration.
    let config = ((2u16 << 11) | (rate_index << 7) | (channels.min(7) << 3)).to_be_bytes();
    let descriptor = |tag: u8, body: &[u8]| {
        let mut out = vec![tag, 0x80, 0x80, 0x80, body.len() as u8];
        out.extend_from_slice(body);
        out
    };
    let specific = descriptor(0x05, &config);
    let mut decoder = vec![0x40, 0x15, 0, 0, 0];
    let bitrate: u32 = 128_000 * u32::from(channels.clamp(1, 2));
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

    fn recover(path: &Path) -> Result<Option<Recovered>> {
        let mut file = open_for_repair(path.parent().unwrap(), path.file_name().unwrap())?;
        super::recover(&mut file)
    }

    fn tracks() -> Vec<Track> {
        vec![
            Track {
                kind: TrackKind::Video {
                    width: 64,
                    height: 48,
                },
                timescale: 60_000,
                sample_entry: video_sample_entry(
                    *b"hvc1",
                    64,
                    48,
                    24,
                    "HEVC",
                    &[(*b"hvcC", vec![1, 2, 3])],
                ),
                skip: 0,
            },
            Track {
                kind: TrackKind::Audio {
                    channels: 2,
                    sample_rate: 48_000,
                },
                timescale: 48_000,
                sample_entry: aac_sample_entry(Container::Mov, 2, 48_000),
                skip: AAC_PRIMING,
            },
        ]
    }

    /// Fragments survive a cut-short tail and come back as one movie whose
    /// sample tables point at the same bytes.
    #[test]
    fn interrupted_fragments_are_finished_at_recovery() {
        let dir = std::env::temp_dir().join(format!("isocast-mp4-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("take.mov");
        let started = SystemTime::now();
        let mut writer = Writer::create(&path, Container::Mov, started).unwrap();
        writer.set_tracks(tracks());
        let shift = video_shift(60_000);
        for fragment in 0..3u64 {
            // The third fragment starts 10 frames late (frames were
            // dropped at the boundary): the finished table must keep the
            // gap by stretching the picture before it.
            let gap = if fragment == 2 { 10_000 } else { 0 };
            let video: Vec<(u32, u64, u32, bool)> = (0..30)
                .map(|i| (4, (fragment * 30 + i) * 1000 + gap, 1000, i == 0))
                .collect();
            let audio: Vec<(u32, u64, u32, bool)> = (0..23)
                .map(|i| (3, (fragment * 23 + i) * 1024, 1024, true))
                .collect();
            let vdata = vec![fragment as u8; 30 * 4];
            let adata = vec![0xa0 | fragment as u8; 23 * 3];
            writer
                .write_fragment(
                    &[
                        FragmentTrack {
                            samples: &video,
                            data: &vdata,
                        },
                        FragmentTrack {
                            samples: &audio,
                            data: &adata,
                        },
                    ],
                    shift,
                )
                .unwrap();
        }
        let second_fragment_offset = writer.sample_offset(0, 30);
        drop(writer);
        // A fourth fragment the crash cut in half.
        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(&box_header(b"moof", 500)).unwrap();
            file.write_all(&[0u8; 100]).unwrap();
        }
        let recovered = recover(&path).unwrap().unwrap();
        assert_eq!(recovered.fragments, 3);
        assert_eq!(recovered.tracks[0].samples, 90);
        assert_eq!(recovered.tracks[1].samples, 69);
        // 90 frames plus the 10-frame gap.
        assert!((recovered.tracks[0].seconds - 100.0 / 60.0).abs() < 1e-9);
        assert_eq!(recovered.pictures(), Some(90));
        assert_eq!(
            recovered.summary(),
            "video 90 pictures (1.667 s); audio 1.428 s"
        );
        // Now an ordinary movie: ftyp, mdat, moov.
        let data = std::fs::read(&path).unwrap();
        let kinds: Vec<[u8; 4]> = children(&data).map(|(k, ..)| k).collect();
        assert_eq!(kinds, [*b"ftyp", *b"mdat", *b"moov"]);
        let moov = find_box(&data, b"moov").unwrap();
        assert!(find_box(moov, b"mvex").is_none());
        let recovered_tracks = parse_tracks(moov).unwrap();
        assert_eq!(recovered_tracks[0].kind, tracks()[0].kind);
        assert_eq!(recovered_tracks[1].skip, AAC_PRIMING);
        // The first sample of the second fragment is where the writer put it.
        let moov_offset = data.len() - (moov.len() + 8);
        let head = ftyp(Container::Mov, true).len();
        let mdat_len = u64::from_be_bytes(data[head + 8..head + 16].try_into().unwrap());
        assert_eq!(mdat_len, (moov_offset - head) as u64);
        let stbl_video = {
            let trak = find_box(moov, b"trak").unwrap();
            let mdia = find_box(trak, b"mdia").unwrap();
            let minf = find_box(mdia, b"minf").unwrap();
            find_box(minf, b"stbl").unwrap().to_vec()
        };
        let stco = find_box(&stbl_video, b"stco").unwrap();
        let second_chunk = u64::from(be32(stco, 12).unwrap());
        assert_eq!(second_chunk, second_fragment_offset);
        assert_eq!(data[second_chunk as usize], 1);
        // stts spans the gap: 59 frames of 1000, one of 11000, 30 of 1000.
        let stts = find_box(&stbl_video, b"stts").unwrap();
        let entries = be32(stts, 4).unwrap();
        let runs: Vec<(u32, u32)> = (0..entries)
            .map(|i| {
                (
                    be32(stts, 8 + 8 * i as usize).unwrap(),
                    be32(stts, 12 + 8 * i as usize).unwrap(),
                )
            })
            .collect();
        assert_eq!(runs, [(59, 1000), (1, 11_000), (30, 1000)]);
        let mdhd = {
            let trak = find_box(moov, b"trak").unwrap();
            let mdia = find_box(trak, b"mdia").unwrap();
            find_box(mdia, b"mdhd").unwrap().to_vec()
        };
        assert_eq!(be32(&mdhd, 16).unwrap(), 100_000);
        // The take's start survives as the movie's creation time.
        assert_eq!(parse_created(moov), movie_time(started));
        assert_eq!(be32(&mdhd, 4).map(u64::from), Some(movie_time(started)));
        // The audio edit presents only the sound that exists (69 packets
        // minus priming = 1.428 s), not the movie's 1.667 s.
        let audio_elst = {
            let traks: Vec<&[u8]> = children(moov)
                .filter(|(k, ..)| k == b"trak")
                .map(|(_, b, _)| b)
                .collect();
            let edts = find_box(traks[1], b"edts").unwrap();
            find_box(edts, b"elst").unwrap().to_vec()
        };
        let presented = be32(&audio_elst, 8).unwrap();
        assert_eq!(presented, (69 * 1024 - 2112) as u32);
        // Already finished: nothing to do.
        assert!(recover(&path).unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_torn_finish_only_needs_the_header_patch() {
        let dir = std::env::temp_dir().join(format!("isocast-mp4-torn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("take.mp4");
        let mut writer = Writer::create(&path, Container::Mp4, SystemTime::now()).unwrap();
        writer.set_tracks(tracks());
        let video = [(4u32, 0u64, 1000u32, true)];
        writer
            .write_fragment(
                &[
                    FragmentTrack {
                        samples: &video,
                        data: &[9; 4],
                    },
                    FragmentTrack {
                        samples: &[],
                        data: &[],
                    },
                ],
                0,
            )
            .unwrap();
        // The final moov lands, the patch doesn't.
        let len = writer.len;
        let moov = moov(
            Container::Mp4,
            &writer.tracks,
            Some(&writer.samples),
            800,
            writer.created,
        );
        writer.file.seek(SeekFrom::Start(len)).unwrap();
        writer.file.write_all(&moov).unwrap();
        drop(writer);
        let recovered = recover(&path).unwrap().unwrap();
        assert_eq!(recovered.fragments, 0);
        assert_eq!(recovered.pictures(), None);
        assert_eq!(recovered.summary(), "");
        let data = std::fs::read(&path).unwrap();
        let kinds: Vec<[u8; 4]> = children(&data).map(|(k, ..)| k).collect();
        assert_eq!(kinds, [*b"ftyp", *b"mdat", *b"moov"]);
        // The audio track had no samples: the movie has one track.
        let moov = find_box(&data, b"moov").unwrap();
        assert_eq!(children(moov).filter(|(k, ..)| k == b"trak").count(), 1);
        // A patch torn after any number of bytes, 0 to 16, is recognised
        // and completed: every one of the 17 states ends as the same file.
        let ftyp_len = ftyp(Container::Mp4, true).len();
        let header = mdat_header(moov_at(&data) as u64 - ftyp_len as u64);
        for written in 0..=16usize {
            let mut bytes = data.clone();
            bytes[ftyp_len..ftyp_len + 16].copy_from_slice(&placeholder());
            bytes[ftyp_len..ftyp_len + written].copy_from_slice(&header[..written]);
            std::fs::write(&path, &bytes).unwrap();
            let recovered = recover(&path).unwrap();
            if written == 16 {
                assert!(recovered.is_none(), "{written} bytes: already finished");
            } else {
                assert_eq!(recovered.unwrap().fragments, 0, "{written} bytes");
            }
            assert_eq!(std::fs::read(&path).unwrap(), data, "{written} bytes");
            assert!(recover(&path).unwrap().is_none());
        }
        // Garbage in the placeholder is recovered too (the file behind it
        // is ours), a foreign movie is left alone.
        let mut bytes = data.clone();
        bytes[ftyp_len..ftyp_len + 16].copy_from_slice(&[0xa5; 16]);
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(recover(&path).unwrap().unwrap().fragments, 0);
        assert_eq!(std::fs::read(&path).unwrap(), data);
        let foreign = dir.join("foreign.mp4");
        let mut other = ftyp(Container::Mp4, false);
        other.extend(boxed(b"wide", &[]));
        other.extend(boxed(b"mdat", &[7u8; 64]));
        other.extend(boxed(b"moov", &mvhd(0, 1, 0)));
        std::fs::write(&foreign, &other).unwrap();
        assert!(recover(&foreign).unwrap().is_none());
        assert_eq!(std::fs::read(&foreign).unwrap(), other);
        // A look-alike from elsewhere (another muxer's ftyp, then exactly
        // our layout: a 16-byte free box and a fragmented moov) is not ours
        // and stays byte for byte as it is.
        let shaped = dir.join("shaped.mp4");
        let mut body = b"isom".to_vec();
        body.extend_from_slice(&512u32.to_be_bytes());
        body.extend_from_slice(b"isomiso2avc1mp41");
        let mut lookalike = boxed(b"ftyp", &body);
        let own = ftyp(Container::Mp4, true).len();
        lookalike.extend_from_slice(&data[own..]);
        std::fs::write(&shaped, &lookalike).unwrap();
        assert!(recover(&shaped).unwrap().is_none());
        assert_eq!(std::fs::read(&shaped).unwrap(), lookalike);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A take whose video stalled after its first picture: audio
    /// fragments reached the disk, no picture did. The movie presents
    /// the audio for as long as it lasts, leaves the video track out, and
    /// says so.
    #[test]
    fn a_take_without_pictures_keeps_its_audio() {
        let dir = std::env::temp_dir().join(format!("isocast-mp4-audio-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("take.mov");
        let mut writer = Writer::create(&path, Container::Mov, SystemTime::now()).unwrap();
        writer.set_tracks(tracks());
        for fragment in 0..2u64 {
            let audio: Vec<(u32, u64, u32, bool)> = (0..23)
                .map(|i| (3, (fragment * 23 + i) * 1024, 1024, true))
                .collect();
            let adata = vec![0xa0 | fragment as u8; 23 * 3];
            writer
                .write_fragment(
                    &[
                        FragmentTrack {
                            samples: &[],
                            data: &[],
                        },
                        FragmentTrack {
                            samples: &audio,
                            data: &adata,
                        },
                    ],
                    video_shift(60_000),
                )
                .unwrap();
        }
        drop(writer);
        let recovered = recover(&path).unwrap().unwrap();
        assert_eq!(recovered.fragments, 2);
        assert_eq!(recovered.pictures(), Some(0));
        let audio_seconds = (46.0 * 1024.0 - 2112.0) / 48_000.0;
        assert!((recovered.shortest().unwrap() - audio_seconds).abs() < 1e-9);
        assert_eq!(
            recovered.summary(),
            "audio 0.937 s; left out: video (no picture)"
        );
        let data = std::fs::read(&path).unwrap();
        let moov = find_box(&data, b"moov").unwrap();
        let traks: Vec<&[u8]> = children(moov)
            .filter(|(k, ..)| k == b"trak")
            .map(|(_, b, _)| b)
            .collect();
        assert_eq!(traks.len(), 1);
        // The movie lasts as long as the audio; so does the audio's edit.
        let mvhd = find_box(moov, b"mvhd").unwrap();
        let expected = (audio_seconds * f64::from(MOVIE_TIMESCALE)).round() as u32;
        assert_eq!(be32(mvhd, 16).unwrap(), expected);
        let edts = find_box(traks[0], b"edts").unwrap();
        let elst = find_box(edts, b"elst").unwrap();
        assert_eq!(be32(elst, 8).unwrap(), expected);
        assert_eq!(be32(elst, 12).unwrap(), AAC_PRIMING as u32);
        assert!(recover(&path).unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A recorder keeps its movie locked: repair leaves it alone until the
    /// recorder is gone, wherever the file was moved meanwhile.
    #[test]
    fn repair_skips_a_file_its_recorder_still_holds() {
        let dir = std::env::temp_dir().join(format!("isocast-mp4-lock-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir_all(dir.join("b")).unwrap();
        let path = dir.join("a/take.mov");
        let writer = Writer::create(&path, Container::Mov, SystemTime::now()).unwrap();
        let original = std::fs::read(&path).unwrap();
        assert!(Writer::create(&path, Container::Mov, SystemTime::now()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        std::fs::rename(&path, dir.join("b/take.mov")).unwrap();
        let err = open_for_repair(&dir.join("b"), OsStr::new("take.mov")).unwrap_err();
        assert!(err.to_string().contains("still being written"), "{err:#}");
        drop(writer);
        assert!(open_for_repair(&dir.join("b"), OsStr::new("take.mov")).is_ok());
        let err = recover(&dir.join("b/take.mov")).unwrap_err();
        assert!(
            err.to_string().contains("shorter than two frames"),
            "{err:#}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Where the final `moov` of a finished file starts.
    fn moov_at(data: &[u8]) -> usize {
        children(data)
            .find(|(k, ..)| k == b"moov")
            .map(|(_, _, start)| start)
            .unwrap()
    }

    /// Repair opens only regular files inside the folder: a symbolic link
    /// (to a movie another engine may still be writing) and a hard link
    /// are refused before anything is read.
    #[test]
    fn repair_refuses_aliases() {
        let dir = std::env::temp_dir().join(format!("isocast-mp4-alias-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("owner")).unwrap();
        std::fs::create_dir_all(dir.join("other")).unwrap();
        let movie = dir.join("owner/take.mov");
        let mut writer = Writer::create(&movie, Container::Mov, SystemTime::now()).unwrap();
        writer.set_tracks(tracks());
        drop(writer);
        std::os::unix::fs::symlink(&movie, dir.join("other/link.mov")).unwrap();
        let original = std::fs::read(&movie).unwrap();
        assert!(
            Writer::create(
                &dir.join("other/link.mov"),
                Container::Mov,
                SystemTime::now()
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&movie).unwrap(), original);
        let err = open_for_repair(&dir.join("other"), OsStr::new("link.mov")).unwrap_err();
        assert!(err.to_string().contains("symbolic link"), "{err:#}");
        std::fs::hard_link(&movie, dir.join("other/hard.mov")).unwrap();
        assert!(
            Writer::create(
                &dir.join("other/hard.mov"),
                Container::Mov,
                SystemTime::now()
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&movie).unwrap(), original);
        let err = open_for_repair(&dir.join("other"), OsStr::new("hard.mov")).unwrap_err();
        assert!(err.to_string().contains("hard links"), "{err:#}");
        // And the owner's own entry now has two names: refused there too.
        let err = open_for_repair(&dir.join("owner"), OsStr::new("take.mov")).unwrap_err();
        assert!(err.to_string().contains("hard links"), "{err:#}");
        std::fs::remove_file(dir.join("other/hard.mov")).unwrap();
        assert!(open_for_repair(&dir.join("owner"), OsStr::new("take.mov")).is_ok());
        for bad in ["sub/take.mov", "..", "."] {
            assert!(open_for_repair(&dir.join("owner"), OsStr::new(bad)).is_err());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn write_one_video_fragment(path: &Path) -> u64 {
        let mut writer = Writer::create(path, Container::Mov, SystemTime::now()).unwrap();
        writer.set_tracks(tracks());
        let video = [(4u32, 0u64, 1000u32, true), (4, 1000, 1000, false)];
        writer
            .write_fragment(
                &[
                    FragmentTrack {
                        samples: &video,
                        data: &[0x11; 8],
                    },
                    FragmentTrack {
                        samples: &[],
                        data: &[],
                    },
                ],
                video_shift(60_000),
            )
            .unwrap();
        writer.len
    }

    #[test]
    fn double_crash_seals_truncated_mdat_and_short_tail() {
        let dir = std::env::temp_dir().join(format!("isocast-mp4-dcrash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("take.mov");
        let end = write_one_video_fragment(&path);
        // Append a second fragment whose `mdat` header claims 200 bytes of
        // payload while only 100 bytes landed (the appended `moov` is larger
        // than the missing 100 bytes).
        let ts = tracks();
        let video2 = [(200u32, 2000u64, 1000u32, true)];
        let dummy = [0x22u8; 200];
        let frag2 = moof(
            2,
            &ts,
            &[
                FragmentTrack {
                    samples: &video2,
                    data: &dummy,
                },
                FragmentTrack {
                    samples: &[],
                    data: &[],
                },
            ],
            8,
            video_shift(60_000),
        )
        .unwrap();
        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(&frag2).unwrap();
            file.write_all(&box_header(b"mdat", 208)).unwrap();
            file.write_all(&[0x22u8; 100]).unwrap();
        }
        let first = recover(&path).unwrap().unwrap();
        assert_eq!(first.fragments, 1);
        assert_eq!(first.pictures(), Some(2));
        let mut bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes[end as usize + 4], ABANDONED_KIND);
        // Simulate a crash right before the 16-byte header patch landed (with
        // the first recovery's `moov` already extending past the torn `mdat`).
        let ftyp_len = ftyp(Container::Mov, true).len();
        bytes[ftyp_len..ftyp_len + PLACEHOLDER].copy_from_slice(&placeholder_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let second = recover(&path).unwrap().unwrap();
        assert_eq!(second.fragments, 1);
        assert_eq!(second.pictures(), Some(2));
        assert!(recover(&path).unwrap().is_none());

        // A tail shorter than 5 bytes is also sealed without overwriting `!`.
        let short = dir.join("short.mov");
        let short_end = write_one_video_fragment(&short);
        {
            let mut file = OpenOptions::new().append(true).open(&short).unwrap();
            file.write_all(&[0x00, 0x00]).unwrap();
        }
        let rec = recover(&short).unwrap().unwrap();
        assert_eq!(rec.fragments, 1);
        let short_bytes = std::fs::read(&short).unwrap();
        assert_eq!(short_bytes[short_end as usize + 4], ABANDONED_KIND);
        let kinds: Vec<[u8; 4]> = children(&short_bytes).map(|(k, ..)| k).collect();
        assert_eq!(kinds, [*b"ftyp", *b"mdat", *b"moov"]);
        assert!(recover(&short).unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_or_oob_trailing_moof_keeps_prior_fragments_only() {
        let dir = std::env::temp_dir().join(format!("isocast-mp4-oob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ts = tracks();

        // Sample 0 fits in `mdat`, sample 1 runs past it: neither may be kept.
        let path = dir.join("oob.mov");
        write_one_video_fragment(&path);
        let video2 = [(4u32, 2000u64, 1000u32, true), (4, 3000, 1000, false)];
        let frag2 = moof(
            2,
            &ts,
            &[
                FragmentTrack {
                    samples: &video2,
                    data: &[0x33; 8],
                },
                FragmentTrack {
                    samples: &[],
                    data: &[],
                },
            ],
            8,
            video_shift(60_000),
        )
        .unwrap();
        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(&frag2).unwrap();
            file.write_all(&boxed(b"mdat", &[0x33; 4])).unwrap();
        }
        let rec = recover(&path).unwrap().unwrap();
        assert_eq!(rec.fragments, 1);
        assert_eq!(rec.pictures(), Some(2));

        // Malformed trailing `moof` (missing `tfhd`) stops the scan cleanly.
        let bad = dir.join("bad.mov");
        write_one_video_fragment(&bad);
        {
            let mut file = OpenOptions::new().append(true).open(&bad).unwrap();
            file.write_all(&boxed(b"moof", &boxed(b"traf", &[])))
                .unwrap();
            file.write_all(&boxed(b"mdat", &[0x44; 4])).unwrap();
        }
        let rec = recover(&bad).unwrap().unwrap();
        assert_eq!(rec.fragments, 1);
        assert_eq!(rec.pictures(), Some(2));

        // A `moov` without `trak` or not ending at EOF is not accepted as final.
        let fake = dir.join("fake.mov");
        write_one_video_fragment(&fake);
        {
            let mut file = OpenOptions::new().append(true).open(&fake).unwrap();
            file.write_all(&boxed(b"moov", &mvhd(800, 2, 0))).unwrap();
        }
        let rec = recover(&fake).unwrap().unwrap();
        assert!(rec.rebuilt);
        assert_eq!(rec.fragments, 1);

        // Two 4-byte samples whose total fits an 8-byte `mdat`, shifted by +4
        // so sample 0 is in-bounds and sample 1 overflows `data_end`.
        let shifted = dir.join("shifted.mov");
        write_one_video_fragment(&shifted);
        let mut shifted_moof = frag2;
        let orig_off = (shifted_moof.len() as u32 + 8).to_be_bytes();
        let pos = shifted_moof
            .windows(4)
            .position(|w| w == orig_off)
            .expect("trun data_offset");
        let new_off = (shifted_moof.len() as u32 + 12).to_be_bytes();
        shifted_moof[pos..pos + 4].copy_from_slice(&new_off);
        {
            let mut file = OpenOptions::new().append(true).open(&shifted).unwrap();
            file.write_all(&shifted_moof).unwrap();
            file.write_all(&boxed(b"mdat", &[0x55; 8])).unwrap();
        }
        let rec = recover(&shifted).unwrap().unwrap();
        assert_eq!(rec.fragments, 1);
        assert_eq!(rec.pictures(), Some(2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn malformed_isoc_inputs_do_not_panic_loop_or_oom() {
        // `children()` rejects wrapping 64-bit `largesize` and `size == 0`.
        let mut buf = boxed(b"free", &[]);
        buf.extend_from_slice(&1u32.to_be_bytes());
        buf.extend_from_slice(b"junk");
        buf.extend_from_slice(&u64::MAX.to_be_bytes());
        assert_eq!(children(&buf).count(), 1);
        assert_eq!(children(&[0, 0, 0, 0, b'f', b'r', b'e', b'e']).count(), 0);

        // `parse_tracks()` rejects zero timescale and short `stsd` entries.
        let mut ts = tracks();
        ts[0].timescale = 0;
        let m = moov(Container::Mov, &ts, None, 0, 0);
        assert!(parse_tracks(&m[8..]).is_err());
        let mut ts = tracks();
        ts[1].sample_entry = 4u32.to_be_bytes().to_vec();
        let m = moov(Container::Mov, &ts, None, 0, 0);
        assert!(parse_tracks(&m[8..]).is_err());

        // `parse_moof()` rejects `u32::MAX` zero-row `trun`, truncated `0x4` /
        // `0x800` fields, and `tfdt` overflow without allocating.
        let ts = tracks();
        let make_moof =
            |default_size: u32, tfdt: u64, trun_flags: u32, count: u32, extra: &[u8]| {
                let mut tfhd = 1u32.to_be_bytes().to_vec();
                tfhd.extend_from_slice(&default_size.to_be_bytes());
                let mut trun = count.to_be_bytes().to_vec();
                trun.extend_from_slice(extra);
                let mut traf = full(b"tfhd", 0, 0x10, &tfhd);
                traf.extend(full(b"tfdt", 1, 0, &tfdt.to_be_bytes()));
                traf.extend(full(b"trun", 0, trun_flags, &trun));
                boxed(b"traf", &traf)
            };
        assert!(parse_moof(&make_moof(0, 0, 0, u32::MAX, &[]), 0, &ts, 64, 1024).is_err());
        assert!(parse_moof(&make_moof(1, 0, 0, u32::MAX, &[]), 0, &ts, 64, 1024).is_err());
        assert!(parse_moof(&make_moof(4, 0, 0x800, 1, &[]), 0, &ts, 64, 1024).is_err());
        assert!(parse_moof(&make_moof(4, 0, 0x4, 0, &[]), 0, &ts, 64, 1024).is_err());
        assert!(
            parse_moof(
                &make_moof(4, u64::MAX - 1, 0x100, 1, &10u32.to_be_bytes()),
                0,
                &ts,
                64,
                1024,
            )
            .is_err()
        );

        // `recover()` handles wrapping `largesize`, `size == 0`, huge
        // placeholder offset, and a foreign `ftyp` claiming 128 MiB.
        let dir = std::env::temp_dir().join(format!("isocast-mp4-mal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wrap.mov");
        let end = write_one_video_fragment(&path);
        {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            let ftyp_len = ftyp(Container::Mov, true).len() as u64;
            file.write_all_at(&(u64::MAX - ftyp_len - 2).to_be_bytes(), ftyp_len + 8)
                .unwrap();
            file.seek(SeekFrom::End(0)).unwrap();
            file.write_all(&1u32.to_be_bytes()).unwrap();
            file.write_all(b"moof").unwrap();
            file.write_all(&(u64::MAX - end + 1).to_be_bytes()).unwrap();
        }
        assert_eq!(recover(&path).unwrap().unwrap().fragments, 1);

        let zero = dir.join("zero.mov");
        write_one_video_fragment(&zero);
        {
            let mut file = OpenOptions::new().append(true).open(&zero).unwrap();
            file.write_all(&[0, 0, 0, 0, b'm', b'o', b'o', b'f', 0, 0])
                .unwrap();
        }
        assert_eq!(recover(&zero).unwrap().unwrap().fragments, 1);

        let foreign = dir.join("huge-ftyp.mp4");
        let mut head = (128u32 << 20).to_be_bytes().to_vec();
        head.extend_from_slice(b"ftypisom\0\0\0\0isom");
        {
            let mut file = File::create(&foreign).unwrap();
            file.write_all(&head).unwrap();
            file.set_len((128u64 << 20) + 32).unwrap();
        }
        assert!(recover(&foreign).unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn late_first_frame_and_priming_only_audio_elst() {
        let dir = std::env::temp_dir().join(format!("isocast-mp4-elst-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("late.mov");
        let mut writer = Writer::create(&path, Container::Mov, SystemTime::now()).unwrap();
        writer.set_tracks(tracks());
        // Video starts 10 frames late (10_000 / 60_000 s = 8_000 movie ticks);
        // audio has only 1 priming packet (1024 < 2112).
        let video = [(4u32, 10_000u64, 1000u32, true), (4, 11_000, 1000, false)];
        let audio = [(3u32, 0u64, 1024u32, true)];
        writer
            .write_fragment(
                &[
                    FragmentTrack {
                        samples: &video,
                        data: &[1; 8],
                    },
                    FragmentTrack {
                        samples: &audio,
                        data: &[2; 3],
                    },
                ],
                video_shift(60_000),
            )
            .unwrap();
        drop(writer);

        let rec = recover(&path).unwrap().unwrap();
        assert_eq!(rec.tracks[0].samples, 2);
        assert_eq!(rec.tracks[1].samples, 1);
        let data = std::fs::read(&path).unwrap();
        let final_moov = find_box(&data, b"moov").unwrap();
        let traks: Vec<&[u8]> = children(final_moov)
            .filter(|(k, ..)| k == b"trak")
            .map(|(_, b, _)| b)
            .collect();
        assert_eq!(traks.len(), 2);
        // Video: mdhd.duration == sum(stts) == 2000; elst = [(8000, -1), (1600, 0)].
        let v_mdhd = find_box(find_box(traks[0], b"mdia").unwrap(), b"mdhd").unwrap();
        assert_eq!(be32(v_mdhd, 16), Some(2000));
        let v_elst = find_box(find_box(traks[0], b"edts").unwrap(), b"elst").unwrap();
        assert_eq!(be32(v_elst, 4), Some(2));
        assert_eq!(be32(v_elst, 8), Some(8000));
        assert_eq!(be32(v_elst, 12).map(|v| v as i32), Some(-1));
        assert_eq!(be32(v_elst, 20), Some(1600));
        assert_eq!(be32(v_elst, 24).map(|v| v as i32), Some(0));
        // Priming-only audio keeps its packet and omits the invalid `edts`/`elst`.
        assert!(find_box(traks[1], b"edts").is_none());

        // `skip > i32::MAX` promotes `elst` to version 1.
        let mut ts = tracks();
        let big_skip = i32::MAX as u64 + 1;
        ts[1].skip = big_skip;
        let mut idx = [TrackIndex::new(true), TrackIndex::new(false)];
        idx[1].push(Sample {
            offset: 0,
            size: 4,
            time: 0,
            duration: u32::MAX,
            sync: true,
        });
        let m = moov(Container::Mov, &ts, Some(&idx), u64::from(u32::MAX), 0);
        let trak = find_box(&m[8..], b"trak").unwrap();
        let elst = find_box(find_box(trak, b"edts").unwrap(), b"elst").unwrap();
        assert_eq!(elst[0], 1);
        assert_eq!(be64(elst, 16), Some(big_skip));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compact_index_sync_and_finished_fast_path() {
        let mut mixed = TrackIndex::new(true);
        for (i, sync) in [true, false, true].into_iter().enumerate() {
            mixed.push(Sample {
                offset: i as u64 * 4,
                size: 4,
                time: i as u64 * 1000,
                duration: 1000,
                sync,
            });
        }
        assert!(mixed.has_non_sync);
        assert_eq!(mixed.syncs, [1, 3]);
        assert_eq!(mixed.chunks, [(0, 3)]);

        let mut intra = TrackIndex::new(true);
        for i in 0..3u64 {
            intra.push(Sample {
                offset: i * 10,
                size: 4,
                time: i * 1000,
                duration: 1000,
                sync: true,
            });
        }
        assert!(!intra.has_non_sync);
        assert!(intra.syncs.is_empty());
        assert_eq!(intra.chunks.len(), 3);

        // A finished file with a >64 MiB sparse final `moov` passes the
        // header-only fast path without reading `moov` into memory.
        let dir = std::env::temp_dir().join(format!("isocast-mp4-fast-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.mov");
        let ftyp_bytes = ftyp(Container::Mov, true);
        let init_moov = moov(Container::Mov, &tracks(), None, 0, 0);
        let moov_pos = (ftyp_bytes.len() + PLACEHOLDER + init_moov.len()) as u64;
        let mvhd_bytes = mvhd(800, 2, 0);
        let trak_size = (65u64 << 20) - 8 - mvhd_bytes.len() as u64;
        let final_size = 65u64 << 20;
        {
            let mut file = File::create(&path).unwrap();
            file.write_all(&ftyp_bytes).unwrap();
            file.write_all(&mdat_header(moov_pos - ftyp_bytes.len() as u64))
                .unwrap();
            file.write_all(&init_moov).unwrap();
            file.write_all(&box_header(b"moov", final_size)).unwrap();
            file.write_all(&mvhd_bytes).unwrap();
            file.write_all(&box_header(b"trak", trak_size)).unwrap();
            file.set_len(moov_pos + final_size).unwrap();
        }
        assert!(recover(&path).unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recover_in_place_repairs_moved_file_and_remove_if_same_spares_replacement() {
        let dir = std::env::temp_dir().join(format!("isocast-mp4-moved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let orig = dir.join("take.mov");
        let moved = dir.join("renamed.mov");
        let mut writer = Writer::create(&orig, Container::Mov, SystemTime::now()).unwrap();
        writer.set_tracks(tracks());
        let video = [(4u32, 0u64, 1000u32, true)];
        writer
            .write_fragment(
                &[
                    FragmentTrack {
                        samples: &video,
                        data: &[0x77; 4],
                    },
                    FragmentTrack {
                        samples: &[],
                        data: &[],
                    },
                ],
                video_shift(60_000),
            )
            .unwrap();
        writer.barrier_sync().unwrap();
        std::fs::rename(&orig, &moved).unwrap();
        std::fs::write(&orig, b"replacement").unwrap();
        writer.remove_if_same(&orig);
        assert_eq!(std::fs::read(&orig).unwrap(), b"replacement");
        let rec = writer.recover_in_place().unwrap().unwrap();
        assert_eq!(rec.fragments, 1);
        assert_eq!(rec.pictures(), Some(1));
        drop(writer);
        assert!(recover(&moved).unwrap().is_none());

        let empty = dir.join("empty.mov");
        let empty_writer = Writer::create(&empty, Container::Mov, SystemTime::now()).unwrap();
        empty_writer.remove_if_same(&empty);
        assert!(!empty.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn split_drained_and_fragment_reuse_preserve_valid_media() {
        use std::collections::VecDeque;
        let mut queue: VecDeque<Result<(u32, bool)>> = VecDeque::from([
            Ok((1, true)),
            Ok((2, false)),
            Err(anyhow::anyhow!("boom")),
            Ok((3, false)),
            Ok((4, true)),
            Ok((5, false)),
        ]);
        let mut need_sync = false;
        let (ok, err) =
            super::super::encoder::split_drained(&mut queue, &mut need_sync, |&(_, sync)| sync);
        assert_eq!(ok, [(1, true), (2, false), (4, true), (5, false)]);
        assert!(err.unwrap().to_string().contains("boom"));
        assert!(!need_sync);

        // `need_sync` carries across drains until the next sync frame.
        queue.push_back(Err(anyhow::anyhow!("second")));
        let (ok, err) =
            super::super::encoder::split_drained(&mut queue, &mut need_sync, |&(_, sync)| sync);
        assert!(ok.is_empty() && err.is_some() && need_sync);
        queue.extend([Ok((6, false)), Ok((7, true))]);
        let (ok, err) =
            super::super::encoder::split_drained(&mut queue, &mut need_sync, |&(_, sync)| sync);
        assert_eq!(ok, [(7, true)]);
        assert!(err.is_none() && !need_sync);

        let mut frag = super::super::Fragment {
            video: vec![(7, 0, 1000, true)],
            video_data: b"writtenheld".to_vec(),
            video_len: 7,
            bytes: 7,
        };
        frag.video_data
            .reserve(super::super::FRAGMENT_RETAIN_BYTES + (4 << 20));
        frag.clear_written();
        assert!(frag.video.is_empty());
        assert_eq!(frag.video_len, 0);
        assert_eq!(frag.bytes, 0);
        assert_eq!(frag.video_data, b"held");
        assert!(frag.video_data.capacity() <= super::super::FRAGMENT_RETAIN_BYTES);
    }

    #[test]
    fn encoder_output_wakes_on_drop_and_surfaces_null_refcon_error() {
        use std::ffi::c_void;
        use std::ptr;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use isocast_engine::FramePool;
        use objc2_video_toolbox::VTEncodeInfoFlags;

        use super::super::encoder::{Output, encoded, split_drained};

        let output = Arc::new(Output::new(30, 60_000));
        output.in_flight.store(1, Ordering::Release);
        let refcon = Arc::as_ptr(&output) as *mut c_void;

        // Null frame refcon error is surfaced without decrementing in_flight.
        unsafe {
            encoded(
                refcon,
                ptr::null_mut(),
                -12903,
                VTEncodeInfoFlags(0),
                ptr::null_mut(),
            );
        }
        assert_eq!(output.in_flight.load(Ordering::Acquire), 1);
        let mut need_sync = false;
        let (ok, err) = {
            let mut guard = output.lock_frames();
            split_drained(&mut guard, &mut need_sync, |f| f.sync)
        };
        assert!(ok.is_empty());
        assert!(err.unwrap().to_string().contains("-12903"));

        // Non-null unknown cookie is ignored (already handled synchronously).
        unsafe {
            encoded(
                refcon,
                0xdeadusize as *mut c_void,
                -12903,
                VTEncodeInfoFlags(0),
                ptr::null_mut(),
            );
        }
        assert!(output.lock_frames().is_empty());
        assert_eq!(output.in_flight.load(Ordering::Acquire), 1);

        // A FrameDropped callback decrements in_flight under the lock and wakes
        // `wait_for_slot`.
        let mut pool = crate::frames::FramePool::new(64, 64).unwrap();
        let frame = pool.draw(&mut |pixels, _| pixels.fill(0)).unwrap().unwrap();
        let submitted = output.health.submit();
        let cookie = output.sources.insert(frame, submitted) as usize;
        let worker_out = Arc::clone(&output);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            unsafe {
                encoded(
                    Arc::as_ptr(&worker_out) as *mut c_void,
                    cookie as *mut c_void,
                    0,
                    VTEncodeInfoFlags::FrameDropped,
                    ptr::null_mut(),
                );
            }
        });
        let started = Instant::now();
        output.wait_for_slot(1, Duration::from_secs(5));
        handle.join().unwrap();
        assert_eq!(output.in_flight.load(Ordering::Acquire), 0);
        assert_eq!(output.dropped.load(Ordering::Relaxed), 1);
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
