//! The start of a QuickTime/MP4 file's first video and first audio track:
//! their edit lists. Windows' Media Foundation applies them on some builds
//! and ignores them on others (Windows 10 and Server 2022 label pictures
//! and sound from where the media starts, priming included), so its media
//! reader reads them itself.
//!
//! A small, bounded reader of untrusted bytes (fuzzed: `fuzz/` mp4_edits):
//! it walks at most `MAX_TOP_BOXES` top-level boxes and `MAX_CHILD_BOXES`
//! boxes inside `moov`, seeks past `minf`/`stbl` and other unneeded boxes,
//! reads at most `MAX_LEAF_BOX` (64 KiB) of each needed leaf header, never
//! recurses, and gives up (`None`) on anything malformed rather than guessing.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;

/// Legacy whole-`moov` size cap, kept for public API compatibility.
/// [`read_from`] and [`movie_duration`] now seek past `minf`/`stbl` instead
/// of buffering the entire `moov` box.
pub const MAX_MOOV: u64 = 64 << 20;

/// Top-level boxes looked at before the movie header (a real file has a
/// handful), so a file of tiny boxes can't keep the reader seeking.
pub const MAX_TOP_BOXES: usize = 1024;

/// Total child boxes inspected inside `moov` (across `moov`, `trak`, `mdia`
/// and `edts`), so a file of tiny `free` boxes can't cause a seek storm.
const MAX_CHILD_BOXES: usize = 4096;

/// Most bytes read from a single leaf box (`mvhd`, `mdhd`, `hdlr`, `elst`).
const MAX_LEAF_BOX: usize = 64 << 10;

/// Where a track's media starts showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Edit {
    /// Nothing shows for this long first (empty edits).
    pub delay: Duration,
    /// The media before this time isn't shown (an encoder's priming
    /// samples, a B-frame decoder's reorder delay).
    pub skip: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Edits {
    pub video: Edit,
    pub audio: Edit,
}

/// The edits of `path` if it is a QuickTime/MP4 file with a movie header,
/// else `None`. A track without an edit list starts at its media's start.
pub fn read(path: &Path) -> Option<Edits> {
    read_from(&mut File::open(path).ok()?)
}

/// The same, from any seekable bytes. Seeks past `minf`/`stbl` and reads
/// only `mvhd`, `mdhd`, `hdlr`, and `elst` headers (each capped at 64 KiB).
pub fn read_from<R: Read + Seek>(file: &mut R) -> Option<Edits> {
    let moov = find_moov(file)?;
    let mut budget = MAX_CHILD_BOXES;
    let mvhd = find_child(file, moov, b"mvhd", &mut budget).ok_box()?;
    let movie_scale = timescale(&read_leaf(file, mvhd, 32)?)?;
    let (mut video, mut audio) = (None, None);
    let (mut at, end) = moov;
    while at < end {
        budget = budget.checked_sub(1)?;
        let (kind, body_start, box_end) = read_box_header(file, at, end)?;
        at = box_end;
        if &kind != b"trak" {
            continue;
        }
        let trak = (body_start, box_end);
        let mdia = find_child(file, trak, b"mdia", &mut budget).ok_box()?;
        let hdlr = find_child(file, mdia, b"hdlr", &mut budget).ok_box()?;
        let hdlr_bytes = read_leaf(file, hdlr, 12)?;
        let slot = match hdlr_bytes.get(8..12)? {
            b"vide" if video.is_none() => &mut video,
            b"soun" if audio.is_none() => &mut audio,
            _ => continue,
        };
        let mdhd = find_child(file, mdia, b"mdhd", &mut budget).ok_box()?;
        let media_scale = timescale(&read_leaf(file, mdhd, 24)?)?;
        let track_edit = match find_child(file, trak, b"edts", &mut budget) {
            Found::Missing => Edit::default(),
            Found::Invalid => return None,
            Found::Box(s, e) => {
                let elst = find_child(file, (s, e), b"elst", &mut budget).ok_box()?;
                let elst_bytes = read_leaf(file, elst, MAX_LEAF_BOX)?;
                edit(&elst_bytes, movie_scale, media_scale)?
            }
        };
        *slot = Some(track_edit);
    }
    Some(Edits {
        video: video.unwrap_or_default(),
        audio: audio.unwrap_or_default(),
    })
}

/// Duration published in a finalized MOV/MP4 movie header. A fragment's
/// zero/unknown placeholder does not describe how much media made it to disk.
pub fn movie_duration(file: &mut (impl Read + Seek)) -> Option<Duration> {
    let moov = find_moov(file)?;
    let mut budget = MAX_CHILD_BOXES;
    let mvhd = find_child(file, moov, b"mvhd", &mut budget).ok_box()?;
    let header = read_leaf(file, mvhd, 32)?;
    let scale = timescale(&header)?;
    let ticks = match header[0] {
        0 => u64::from(be_u32(&header, 16).filter(|&n| n != u32::MAX)?),
        1 => be_u64(&header, 24).filter(|&n| n != u64::MAX)?,
        _ => return None,
    };
    if ticks == 0 {
        None
    } else {
        seconds(ticks, scale)
    }
}

enum Found {
    Box(u64, u64),
    Missing,
    Invalid,
}

impl Found {
    fn ok_box(self) -> Option<(u64, u64)> {
        match self {
            Self::Box(start, end) => Some((start, end)),
            Self::Missing | Self::Invalid => None,
        }
    }
}

/// Read one box header inside `[at, end)`, returning `(kind, body_start, box_end)`.
fn read_box_header(
    file: &mut (impl Read + Seek),
    at: u64,
    end: u64,
) -> Option<([u8; 4], u64, u64)> {
    if at.checked_add(8)? > end {
        return None;
    }
    file.seek(SeekFrom::Start(at)).ok()?;
    let mut header = [0u8; 16];
    file.read_exact(&mut header[..8]).ok()?;
    let kind: [u8; 4] = header[4..8].try_into().ok()?;
    let (size, header_len) = match u32::from_be_bytes(header[..4].try_into().ok()?) {
        0 => (end - at, 8),
        1 => {
            if at.checked_add(16)? > end {
                return None;
            }
            file.read_exact(&mut header[8..16]).ok()?;
            (u64::from_be_bytes(header[8..16].try_into().ok()?), 16)
        }
        size => (u64::from(size), 8),
    };
    let box_end = at.checked_add(size)?;
    if size < header_len || box_end > end {
        return None;
    }
    Some((kind, at + header_len, box_end))
}

fn find_moov(file: &mut (impl Read + Seek)) -> Option<(u64, u64)> {
    let length = file.seek(SeekFrom::End(0)).ok()?;
    let mut at = 0u64;
    for index in 0..MAX_TOP_BOXES {
        let (kind, body_start, box_end) = read_box_header(file, at, length)?;
        if index == 0
            && !matches!(
                &kind,
                b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"pnot"
            )
        {
            return None;
        }
        if &kind == b"moov" {
            return Some((body_start, box_end));
        }
        at = box_end;
    }
    None
}

fn find_child(
    file: &mut (impl Read + Seek),
    (mut at, end): (u64, u64),
    target: &[u8; 4],
    budget: &mut usize,
) -> Found {
    while at < end {
        let Some(next) = budget.checked_sub(1) else {
            return Found::Invalid;
        };
        *budget = next;
        let Some((kind, body_start, box_end)) = read_box_header(file, at, end) else {
            return Found::Invalid;
        };
        if &kind == target {
            return Found::Box(body_start, box_end);
        }
        at = box_end;
    }
    Found::Missing
}

fn read_leaf(
    file: &mut (impl Read + Seek),
    (start, end): (u64, u64),
    cap: usize,
) -> Option<Vec<u8>> {
    let len = end.checked_sub(start)?;
    let take = len.min(cap.min(MAX_LEAF_BOX) as u64) as usize;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; take];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// The children of a box body: (type, body).
fn boxes(mut data: &[u8]) -> impl Iterator<Item = Option<(&[u8], &[u8])>> {
    std::iter::from_fn(move || {
        if data.is_empty() {
            return None;
        }
        let parsed = (|| {
            let size = u32::from_be_bytes(data.get(..4)?.try_into().ok()?);
            let kind = data.get(4..8)?;
            let (size, header) = match size {
                0 => (data.len(), 8),
                1 => (
                    usize::try_from(u64::from_be_bytes(data.get(8..16)?.try_into().ok()?)).ok()?,
                    16,
                ),
                size => (size as usize, 8),
            };
            if size < header || size > data.len() {
                return None;
            }
            let body = &data[header..size];
            let rest = &data[size..];
            Some((kind, body, rest))
        })();
        match parsed {
            Some((kind, body, rest)) => {
                data = rest;
                Some(Some((kind, body)))
            }
            None => {
                data = &[];
                Some(None)
            }
        }
    })
}

fn child<'a>(data: &'a [u8], kind: &[u8]) -> Option<&'a [u8]> {
    for entry in boxes(data) {
        let (found, body) = entry?;
        if found == kind {
            return Some(body);
        }
    }
    None
}

fn be_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn be_u64(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

/// A full box's timescale: version 0 at byte 12, version 1 at 20.
fn timescale(body: &[u8]) -> Option<u32> {
    let scale = match body.first()? {
        0 => be_u32(body, 12)?,
        1 => be_u32(body, 20)?,
        _ => return None,
    };
    (scale > 0).then_some(scale)
}

fn seconds(value: u64, scale: u32) -> Option<Duration> {
    let nanos = u128::from(value) * 1_000_000_000 / u128::from(scale);
    Some(Duration::from_nanos(u64::try_from(nanos).ok()?))
}

/// The edits in a movie header's body (the `moov` box without its header).
pub fn parse_moov(moov: &[u8]) -> Option<Edits> {
    let movie_scale = timescale(child(moov, b"mvhd")?)?;
    let (mut video, mut audio) = (None, None);
    for entry in boxes(moov) {
        let (kind, trak) = entry?;
        if kind != b"trak" {
            continue;
        }
        let mdia = child(trak, b"mdia")?;
        let handler = child(mdia, b"hdlr")?.get(8..12)?;
        let slot = match handler {
            b"vide" if video.is_none() => &mut video,
            b"soun" if audio.is_none() => &mut audio,
            _ => continue,
        };
        let media_scale = timescale(child(mdia, b"mdhd")?)?;
        let edit = match child(trak, b"edts").map(|edts| child(edts, b"elst")) {
            None => Edit::default(),
            Some(elst) => edit(elst?, movie_scale, media_scale)?,
        };
        *slot = Some(edit);
    }
    Some(Edits {
        video: video.unwrap_or_default(),
        audio: audio.unwrap_or_default(),
    })
}

/// Leading empty edits (media time -1) delay the track; the first real
/// edit's media time is where its media starts showing.
fn edit(elst: &[u8], movie_scale: u32, media_scale: u32) -> Option<Edit> {
    let version = *elst.first()?;
    let count = be_u32(elst, 4)? as usize;
    let size = match version {
        0 => 12,
        1 => 20,
        _ => return None,
    };
    let mut result = Edit::default();
    for index in 0..count.min(64) {
        let at = 8 + index * size;
        let (duration, media_time) = match version {
            0 => (
                u64::from(be_u32(elst, at)?),
                i64::from(be_u32(elst, at + 4)? as i32),
            ),
            _ => (be_u64(elst, at)?, be_u64(elst, at + 8)? as i64),
        };
        if media_time == -1 {
            result.delay = result.delay.checked_add(seconds(duration, movie_scale)?)?;
            continue;
        }
        result.skip = seconds(u64::try_from(media_time).ok()?, media_scale)?;
        break;
    }
    Some(result)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    /// A version 0 mvhd/mdhd body with `scale` at byte 12.
    fn timed(scale: u32) -> Vec<u8> {
        let mut body = vec![0; 20];
        body[12..16].copy_from_slice(&scale.to_be_bytes());
        body
    }

    #[test]
    fn finalized_duration_uses_movie_timescale_for_both_header_versions() {
        let mut v0 = timed(600);
        v0[16..20].copy_from_slice(&900u32.to_be_bytes());
        let mut v1 = vec![0; 32];
        v1[0] = 1;
        v1[20..24].copy_from_slice(&1_000_000_000u32.to_be_bytes());
        v1[24..32].copy_from_slice(&6_500_000_001u64.to_be_bytes());
        for (header, expected) in [(v0, 1_500_000_000), (v1, 6_500_000_001)] {
            let mut bytes = bx(b"mdat", &[0; 32]);
            bytes.extend(bx(b"moov", &bx(b"mvhd", &header)));
            assert_eq!(
                movie_duration(&mut Cursor::new(&bytes)),
                Some(Duration::from_nanos(expected))
            );
            bytes.pop();
            assert_eq!(movie_duration(&mut Cursor::new(bytes)), None);
        }
    }

    #[test]
    fn duration_rejects_missing_zero_and_unknown_headers() {
        let probe =
            |header: Vec<u8>| movie_duration(&mut Cursor::new(bx(b"moov", &bx(b"mvhd", &header))));
        assert_eq!(probe(timed(600)), None);
        let mut header = timed(600);
        header[16..20].fill(0xff);
        assert_eq!(probe(header), None);
        assert_eq!(probe(vec![1; 16]), None);
        assert_eq!(
            movie_duration(&mut Cursor::new(bx(b"mdat", &[0; 16]))),
            None
        );
    }

    fn trak(handler: &[u8; 4], mdhd: Vec<u8>, elst: Option<Vec<u8>>) -> Vec<u8> {
        let mut hdlr = vec![0; 8];
        hdlr.extend_from_slice(handler);
        hdlr.extend_from_slice(&[0; 12]);
        let mdia = [bx(b"mdhd", &mdhd), bx(b"hdlr", &hdlr)].concat();
        let mut body = bx(b"tkhd", &[0; 84]);
        if let Some(elst) = elst {
            body.extend(bx(b"edts", &bx(b"elst", &elst)));
        }
        body.extend(bx(b"mdia", &mdia));
        bx(b"trak", &body)
    }

    /// A movie: video delayed 0.5 s by an empty edit, starting at media
    /// time 1024/15360 (v0 elst); sound skipping 1024/44100 (v1 mdhd and
    /// elst); then a second video track that must be ignored.
    pub(crate) fn sample() -> Vec<u8> {
        let mut video_elst = vec![0, 0, 0, 0, 0, 0, 0, 2];
        for (duration, media_time) in [(500u32, -1i32), (2000, 1024)] {
            video_elst.extend_from_slice(&duration.to_be_bytes());
            video_elst.extend_from_slice(&media_time.to_be_bytes());
            video_elst.extend_from_slice(&[0, 1, 0, 0]);
        }
        let mut audio_mdhd = vec![1, 0, 0, 0];
        audio_mdhd.extend_from_slice(&[0; 16]);
        audio_mdhd.extend_from_slice(&44_100u32.to_be_bytes());
        audio_mdhd.extend_from_slice(&[0; 8]);
        let mut audio_elst = vec![1, 0, 0, 0, 0, 0, 0, 1];
        audio_elst.extend_from_slice(&2000u64.to_be_bytes());
        audio_elst.extend_from_slice(&1024i64.to_be_bytes());
        audio_elst.extend_from_slice(&[0, 1, 0, 0]);
        let moov = [
            bx(b"mvhd", &timed(1000)),
            trak(b"vide", timed(15_360), Some(video_elst)),
            trak(b"soun", audio_mdhd, Some(audio_elst)),
            trak(b"vide", timed(90_000), None),
        ]
        .concat();
        [
            bx(b"ftyp", b"isom\0\0\0\0"),
            bx(b"mdat", &[7; 64]),
            bx(b"moov", &moov),
        ]
        .concat()
    }

    #[test]
    fn edits_of_each_first_track() {
        let edits = read_from(&mut Cursor::new(sample())).unwrap();
        assert_eq!(edits.video.delay, Duration::from_millis(500));
        assert_eq!(
            edits.video.skip,
            Duration::from_nanos(1024 * 1_000_000_000 / 15_360)
        );
        assert_eq!(edits.audio.delay, Duration::ZERO);
        assert_eq!(
            edits.audio.skip,
            Duration::from_nanos(1024 * 1_000_000_000 / 44_100)
        );
        // Not QuickTime, no movie header, or too many boxes before it.
        assert_eq!(
            read_from(&mut Cursor::new(b"RIFF\0\0\0\0WAVE".to_vec())),
            None
        );
        assert_eq!(read_from(&mut Cursor::new(bx(b"ftyp", b"isom"))), None);
        let mut tiny = bx(b"ftyp", b"isom");
        for _ in 0..MAX_TOP_BOXES {
            tiny.extend(bx(b"free", &[]));
        }
        tiny.extend(&sample()[16..]);
        assert_eq!(read_from(&mut Cursor::new(tiny)), None);
    }

    /// The fuzz target's checks on many truncated, mutated and random
    /// inputs, so they run in every `cargo test` (cargo-fuzz goes further).
    #[test]
    fn malformed_input_never_panics() {
        let seed = sample();
        // ftyp (16 bytes), mdat (72), then the movie header's own header.
        let seeds = [seed.clone(), seed[96..].to_vec()];
        assert!(parse_moov(&seeds[1]).is_some());
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for round in 0..20_000 {
            let mut bytes = seeds[round % 2].clone();
            if round % 5 == 0 {
                bytes.truncate((next() as usize) % (bytes.len() + 1));
            } else {
                for _ in 0..1 + next() % 6 {
                    let at = (next() as usize) % bytes.len().max(1);
                    match next() % 3 {
                        0 if !bytes.is_empty() => bytes[at] = next() as u8,
                        1 => bytes.truncate(at),
                        _ => bytes.insert(at.min(bytes.len()), next() as u8),
                    }
                }
            }
            check(&bytes);
        }
    }

    /// What the fuzz target asserts for any input: read as a movie header
    /// and as a whole file, nothing panics or runs away.
    pub fn check(bytes: &[u8]) {
        let _ = parse_moov(bytes);
        let _ = read_from(&mut Cursor::new(bytes));
    }

    #[test]
    fn seeks_past_large_minf_and_caps_child_boxes() {
        /// A virtual file of `head` followed by trailing zero bytes,
        /// counting total bytes actually read.
        struct Sparse {
            head: Vec<u8>,
            total: u64,
            pos: u64,
            bytes_read: u64,
        }
        impl Read for Sparse {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.pos >= self.total || buf.is_empty() {
                    return Ok(0);
                }
                let avail = (self.total - self.pos).min(buf.len() as u64) as usize;
                let head_len = self.head.len() as u64;
                if self.pos < head_len {
                    let n = avail.min((head_len - self.pos) as usize);
                    let start = self.pos as usize;
                    buf[..n].copy_from_slice(&self.head[start..start + n]);
                    self.pos += n as u64;
                    self.bytes_read += n as u64;
                    Ok(n)
                } else {
                    buf[..avail].fill(0);
                    self.pos += avail as u64;
                    self.bytes_read += avail as u64;
                    Ok(avail)
                }
            }
        }
        impl Seek for Sparse {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                let next = match pos {
                    SeekFrom::Start(n) => n,
                    SeekFrom::End(d) => self.total.checked_add_signed(d).unwrap(),
                    SeekFrom::Current(d) => self.pos.checked_add_signed(d).unwrap(),
                };
                self.pos = next;
                Ok(next)
            }
        }

        // Build a moov larger than MAX_MOOV (80 MiB minf/stbl) without allocating it.
        let stbl_body: u32 = 80 << 20;
        let minf_size = 8 + 8 + stbl_body;
        let mut mvhd_body = timed(1000);
        mvhd_body[16..20].copy_from_slice(&2500u32.to_be_bytes());
        let mvhd = bx(b"mvhd", &mvhd_body);
        let mdhd = bx(b"mdhd", &timed(1000));
        let mut hdlr_body = vec![0; 8];
        hdlr_body.extend_from_slice(b"vide");
        let hdlr = bx(b"hdlr", &hdlr_body);
        let mdia_size = 8 + mdhd.len() as u32 + hdlr.len() as u32 + minf_size;
        let trak_size = 8 + mdia_size;
        let moov_size = 8 + mvhd.len() as u32 + trak_size;
        let mut head = Vec::new();
        head.extend_from_slice(&moov_size.to_be_bytes());
        head.extend_from_slice(b"moov");
        head.extend_from_slice(&mvhd);
        head.extend_from_slice(&trak_size.to_be_bytes());
        head.extend_from_slice(b"trak");
        head.extend_from_slice(&mdia_size.to_be_bytes());
        head.extend_from_slice(b"mdia");
        head.extend_from_slice(&mdhd);
        head.extend_from_slice(&hdlr);
        head.extend_from_slice(&minf_size.to_be_bytes());
        head.extend_from_slice(b"minf");
        head.extend_from_slice(&(8 + stbl_body).to_be_bytes());
        head.extend_from_slice(b"stbl");
        assert_eq!(
            head.len() as u64 + u64::from(stbl_body),
            u64::from(moov_size)
        );
        assert!(u64::from(moov_size) > MAX_MOOV);

        let mut sparse = Sparse {
            head,
            total: u64::from(moov_size),
            pos: 0,
            bytes_read: 0,
        };
        assert_eq!(
            movie_duration(&mut sparse),
            Some(Duration::from_millis(2500))
        );
        assert_eq!(read_from(&mut sparse), Some(Edits::default()));
        assert!(sparse.bytes_read < 4096, "read {} bytes", sparse.bytes_read);

        // Child-box storm inside moov stops at MAX_CHILD_BOXES.
        let mut storm = bx(b"mvhd", &mvhd_body);
        for _ in 0..=MAX_CHILD_BOXES {
            storm.extend(bx(b"free", &[]));
        }
        assert_eq!(read_from(&mut Cursor::new(bx(b"moov", &storm))), None);
    }
}
