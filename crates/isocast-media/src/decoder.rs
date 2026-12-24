//! Video and audio files decoded by the system's GStreamer: whatever
//! decoders the distro's plugins provide (VA-API hardware ones when the
//! system has them and ranks them first), converted to the engine's BGRA
//! frames and 48 kHz interleaved stereo float. Nothing is bundled; a
//! missing codec names the file's codec and the package that adds it.

use std::io::{self, IoSlice, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSink;
use gstreamer_video::prelude::*;
use isocast_media_protocol::{MediaInfo, MediaPart, MediaReader, SAMPLE_RATE};
use isocast_protocol::api::{Check, CheckStatus};

type Frame = (u32, u32, Vec<u8>);

/// How long a file may take to show its streams (within the engine's own
/// 8 s bound on opening a source, so its reason reaches the person), and a
/// decoder to hand over its next sample, before it counts as stuck.
const PREROLL: Duration = Duration::from_secs(5);
const STALL: Duration = Duration::from_secs(10);
/// How long a file without a known length gets, playing, to report one
/// before it is refused.
const DURATION_WAIT: Duration = Duration::from_secs(1);
/// Includes starting the demuxer. Together with PREROLL this must fit
/// inside the parent's 7.5 s file-open deadline.
const SCAN: Duration = Duration::from_secs(2);
/// At most this many threads convert one file's pictures.
const CONVERT_THREADS: u32 = 4;
/// Sound within this of where the last chunk ended continues it exactly:
/// it covers containers' rounding (Matroska's 1 ms). Anything further is
/// a real jump and keeps its own time, so an offset never outlives it.
const ALIGNMENT: Duration = Duration::from_millis(5);
/// Largest `AF32` PCM payload accepted by `isocast-media-protocol` (16 MiB,
/// a multiple of one 8-byte interleaved stereo f32 frame).
const MAX_AUDIO_BYTES: usize = 16 * 1024 * 1024;

pub(super) fn init() -> Result<()> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    INIT.get_or_init(|| gst::init().map_err(|err| err.to_string()))
        .clone()
        .map_err(|err| {
            anyhow!(
                "GStreamer could not start ({err}); install libgstreamer1.0-0 and \
                 gstreamer1.0-plugins-base (Debian/Ubuntu), gstreamer1 (Fedora) or gstreamer (Arch)"
            )
        })
}

/// The distro packages that add a decoder for `caps` (a caps name like
/// `video/x-h264`): Debian/Ubuntu, Fedora and Arch.
fn package_for(caps: &str) -> (&'static str, &'static str, &'static str) {
    const LIBAV: (&str, &str, &str) =
        ("gstreamer1.0-libav", "gstreamer1-plugin-libav", "gst-libav");
    const GOOD: (&str, &str, &str) = (
        "gstreamer1.0-plugins-good",
        "gstreamer1-plugins-good",
        "gst-plugins-good",
    );
    const BASE: (&str, &str, &str) = (
        "gstreamer1.0-plugins-base",
        "gstreamer1-plugins-base",
        "gst-plugins-base",
    );
    const BAD: (&str, &str, &str) = (
        "gstreamer1.0-plugins-bad",
        "gstreamer1-plugins-bad-free",
        "gst-plugins-bad",
    );
    let name = caps.split([',', ' ']).next().unwrap_or(caps);
    match name {
        "video/x-vp8" | "video/x-vp9" | "audio/x-flac" | "video/quicktime" | "video/x-matroska"
        | "video/webm" | "audio/x-wav" | "video/x-msvideo" | "application/x-id3" => GOOD,
        "audio/x-opus" | "audio/x-vorbis" | "video/x-theora" | "application/ogg"
        | "audio/x-raw" | "video/x-raw" => BASE,
        "video/x-av1" | "video/mpegts" => BAD,
        _ => LIBAV,
    }
}

/// A decoder (or demuxer) GStreamer said it lacks for a file.
struct Missing {
    description: String,
    caps: String,
}

impl Missing {
    fn from_message(message: &gst::MessageRef) -> Option<Self> {
        let missing = gstreamer_pbutils::MissingPluginMessage::parse(message).ok()?;
        // "gstreamer|1.0|app|description|decoder-video/x-h264, ..."
        let detail = missing.installer_detail().to_string();
        let what = detail.rsplit('|').next().unwrap_or_default();
        let caps = what
            .strip_prefix("decoder-")
            .or_else(|| what.strip_prefix("element-"))
            .unwrap_or(what);
        Some(Self {
            description: missing.description().to_string(),
            caps: caps.to_string(),
        })
    }

    /// For a picture or sound stream, not subtitles or data.
    fn is_media(&self) -> bool {
        self.caps.starts_with("video/") || self.caps.starts_with("audio/")
    }

    fn explain(&self, path: &str) -> String {
        let name = self.caps.split([',', ' ']).next().unwrap_or(&self.caps);
        let decodable = name
            .parse::<gst::Caps>()
            .is_ok_and(|caps| has_decoder(&caps));
        self.explain_with(path, decodable)
    }

    /// `decodable`: a decoder for the codec is installed, so what's missing
    /// is the parser that prepares the stream for it (an elementary or
    /// MPEG-TS stream); the parsers are in the "bad" plugins.
    fn explain_with(&self, path: &str, decodable: bool) -> String {
        let name = self.caps.split([',', ' ']).next().unwrap_or(&self.caps);
        if decodable {
            // The "bad" plugins hold the stream parsers (h264parse and kin).
            let (debian, fedora, arch) = package_for("video/x-av1");
            return format!(
                "{path}: GStreamer can't prepare this {name} stream for its decoder (no parser); \
                 install {debian} (Debian/Ubuntu), {fedora} (Fedora) or {arch} (Arch), or use \
                 an MP4, MOV, MKV or WebM file"
            );
        }
        let (debian, fedora, arch) = package_for(name);
        format!(
            "{path}: no GStreamer decoder for {} ({name}); install {debian} \
             (Debian/Ubuntu), {fedora} (Fedora) or {arch} (Arch), then reopen the source",
            self.description
        )
    }
}

/// Whether an autoplugged decoder accepts `caps` (any of its forms).
fn has_decoder(caps: &gst::CapsRef) -> bool {
    gst::ElementFactory::factories_with_type(gst::ElementFactoryType::DECODER, gst::Rank::MARGINAL)
        .into_iter()
        .any(|factory| factory.can_sink_any_caps(caps))
}

/// What a file pipeline is for.
#[derive(Clone, Copy, PartialEq)]
enum Want {
    Info,
    Part(MediaPart),
    /// Demux Matroska to EOS, leaving every stream encoded, by this deadline.
    Scan(Instant),
}

/// What the file showed while its pipeline prerolled.
#[derive(Default)]
struct Found {
    video: Option<(u32, u32)>,
    audio: bool,
    sink: Option<AppSink>,
    /// Set once preroll finishes so late pads (chained Ogg, MPEG-TS) are
    /// routed to `discard()` instead of receiving an orphaned `AppSink`.
    sealed: bool,
}

struct Opened {
    pipeline: gst::Pipeline,
    found: Found,
    missing: Vec<Missing>,
    /// The length changed while prerolling: it was provisional.
    duration_changed: bool,
}

impl Opened {
    fn duration(&self) -> Option<Duration> {
        self.pipeline
            .query_duration::<gst::ClockTime>()
            .filter(|d| *d > gst::ClockTime::ZERO)
            .map(|d| Duration::from_nanos(d.nseconds()))
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Whether a decoder of the part we don't want accepts `caps`: that
/// stream is then left encoded (and discarded), never decoded.
fn other_part(caps: &gst::CapsRef, want: MediaPart) -> bool {
    static DECODERS: OnceLock<(Vec<gst::ElementFactory>, Vec<gst::ElementFactory>)> =
        OnceLock::new();
    let (video, audio) = DECODERS.get_or_init(|| {
        let list = |kind| {
            gst::ElementFactory::factories_with_type(
                gst::ElementFactoryType::DECODER | kind,
                gst::Rank::MARGINAL,
            )
            .into_iter()
            .collect::<Vec<_>>()
        };
        (
            list(gst::ElementFactoryType::MEDIA_VIDEO),
            list(gst::ElementFactoryType::MEDIA_AUDIO),
        )
    });
    let others = match want {
        MediaPart::Video => audio,
        MediaPart::Audio => video,
    };
    others.iter().any(|factory| factory.can_sink_any_caps(caps))
}

fn make(name: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(name).build().with_context(|| {
        let (debian, _, _) = package_for(match name {
            "videoconvert" | "audioconvert" | "audioresample" | "decodebin" | "appsink" => {
                "video/x-raw"
            }
            _ => "",
        });
        format!("GStreamer element {name} is missing; install {debian}")
    })
}

/// Link `pad` to a new chain of `names` ending in `sink`, all added to
/// `pipeline` and started.
fn link_chain(pipeline: &gst::Pipeline, pad: &gst::Pad, elements: Vec<gst::Element>) -> Result<()> {
    let mut added = 0usize;
    let result = (|| -> Result<()> {
        for element in &elements {
            pipeline.add(element)?;
            added += 1;
        }
        gst::Element::link_many(elements.iter())?;
        // Sync downstream-to-upstream before linking the source pad so
        // buffers cannot arrive at a Null element.
        for element in elements.iter().rev() {
            element.sync_state_with_parent()?;
        }
        let first = elements.first().context("empty chain")?;
        let sink = first.static_pad("sink").context("chain has no sink pad")?;
        pad.link(&sink).map_err(|err| anyhow!("{err:?}"))?;
        Ok(())
    })();
    if result.is_err() {
        for element in elements[..added].iter().rev() {
            let _ = element.set_state(gst::State::Null);
            let _ = pipeline.remove(element);
        }
    }
    result
}

fn discard() -> Result<gst::Element> {
    let sink = make("fakesink")?;
    sink.set_property("sync", false);
    sink.set_property("async", false);
    Ok(sink)
}

/// Preroll decodebin for the file's streams or a part's first sample.
/// A duration scan instead goes straight to the demuxer and waits for EOS.
fn open(path: &Path, want: Want) -> Result<Opened> {
    let (state, deadline) = match want {
        Want::Scan(until) => (gst::State::Playing, until),
        _ => (gst::State::Paused, Instant::now() + PREROLL),
    };
    let scanning = matches!(want, Want::Scan(_));
    init()?;
    let shown = path.display().to_string();
    if !path.exists() {
        bail!("{shown} does not exist");
    }
    let pipeline = gst::Pipeline::new();
    let source = make("filesrc")?;
    source.set_property("location", path.to_string_lossy().as_ref());
    let decode = make(if scanning {
        "matroskademux"
    } else {
        "decodebin"
    })?;
    pipeline.add_many([&source, &decode])?;
    source.link(&decode)?;

    // Left encoded: reading the sound never decodes the picture.
    if let Want::Part(part) = want {
        decode.connect("autoplug-continue", false, move |values| {
            let caps = values.get(2).and_then(|v| v.get::<gst::Caps>().ok());
            let expose = caps.is_some_and(|caps| other_part(&caps, part));
            Some((!expose).to_value())
        });
    }
    let found = Arc::new(Mutex::new(Found::default()));
    let failed = Arc::new(Mutex::new(None::<String>));
    {
        let (found, failed) = (found.clone(), failed.clone());
        let pipeline = pipeline.downgrade();
        decode.connect_pad_added(move |_, pad| {
            let Some(pipeline) = pipeline.upgrade() else {
                return;
            };
            // Never panic in a GStreamer callback: unwinding across its C
            // frames aborts the engine.
            let linked = (|| -> Result<()> {
                if scanning {
                    return link_chain(&pipeline, pad, vec![discard()?]);
                }
                let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
                let Some(structure) = caps.structure(0) else {
                    return Ok(());
                };
                let name = structure.name().as_str();
                enum Claim {
                    Video,
                    Audio,
                    Discard,
                }
                let claim = {
                    let mut state = found.lock().unwrap_or_else(|p| p.into_inner());
                    if state.sealed {
                        Claim::Discard
                    } else if name == "video/x-raw" && state.video.is_none() {
                        let info = gstreamer_video::VideoInfo::from_caps(&caps)?;
                        state.video = Some((info.width(), info.height()));
                        if want == Want::Part(MediaPart::Video) {
                            Claim::Video
                        } else {
                            Claim::Discard
                        }
                    } else if name == "audio/x-raw" && !state.audio {
                        state.audio = true;
                        if want == Want::Part(MediaPart::Audio) {
                            Claim::Audio
                        } else {
                            Claim::Discard
                        }
                    } else {
                        Claim::Discard
                    }
                };
                // Build and link without holding `found`, so state changes
                // cannot deadlock against `open()` or another pad callback.
                let (sink, chain) = match claim {
                    Claim::Video => {
                        let convert = make("videoconvert")?;
                        // Large pictures convert on several cores, bounded.
                        let cores =
                            std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
                        convert.set_property("n-threads", cores.min(CONVERT_THREADS));
                        let sink = AppSink::builder()
                            .caps(
                                &gst::Caps::builder("video/x-raw")
                                    .field("format", "BGRA")
                                    .build(),
                            )
                            .sync(false)
                            .max_buffers(2)
                            .drop(false)
                            .build();
                        (sink.clone(), vec![convert, sink.upcast()])
                    }
                    Claim::Audio => {
                        let sink = AppSink::builder()
                            .caps(
                                &gst::Caps::builder("audio/x-raw")
                                    .field("format", "F32LE")
                                    .field("layout", "interleaved")
                                    .field("rate", SAMPLE_RATE as i32)
                                    .field("channels", 2i32)
                                    .build(),
                            )
                            .sync(false)
                            .max_buffers(8)
                            .drop(false)
                            .build();
                        let chain = vec![
                            make("audioconvert")?,
                            make("audioresample")?,
                            sink.clone().upcast(),
                        ];
                        (sink, chain)
                    }
                    // Every other (or late) stream is consumed, so the demuxer
                    // keeps going; only the first video and audio count.
                    Claim::Discard => return link_chain(&pipeline, pad, vec![discard()?]),
                };
                {
                    let mut state = found.lock().unwrap_or_else(|p| p.into_inner());
                    if state.sealed {
                        drop(state);
                        return link_chain(&pipeline, pad, vec![discard()?]);
                    }
                    state.sink = Some(sink);
                }
                if let Err(err) = link_chain(&pipeline, pad, chain) {
                    found.lock().unwrap_or_else(|p| p.into_inner()).sink = None;
                    return Err(err);
                }
                Ok(())
            })();
            if let Err(err) = linked {
                failed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get_or_insert(format!("{err:#}"));
            }
        });
    }

    let bus = pipeline.bus().context("GStreamer pipeline without a bus")?;
    let mut opened = Opened {
        pipeline,
        found: Found::default(),
        missing: Vec::new(),
        duration_changed: false,
    };
    let mut error = None;
    if Instant::now() < deadline && opened.pipeline.set_state(state).is_err() {
        error = Some("the pipeline would not start".to_string());
    }
    while error.is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            error = Some(if scanning {
                "timed out scanning the whole file".to_string()
            } else {
                format!("no picture or sound within {PREROLL:?}")
            });
            break;
        }
        let Some(message) = bus.timed_pop(gst::ClockTime::from_nseconds(left.as_nanos() as u64))
        else {
            continue;
        };
        match message.view() {
            gst::MessageView::AsyncDone(_) if !scanning => break,
            gst::MessageView::Eos(_) if scanning => break,
            gst::MessageView::DurationChanged(_) => opened.duration_changed = true,
            gst::MessageView::Error(err) => error = Some(err.error().to_string()),
            gst::MessageView::Element(_) => {
                if let Some(missing) = Missing::from_message(&message) {
                    opened.missing.push(missing);
                }
            }
            _ => {}
        }
    }
    // Seal instead of `mem::take`: `pad-added` stays attached, and resetting
    // `Found` would let a late pad create an orphaned, blocking `AppSink`.
    opened.found = {
        let mut state = found.lock().unwrap_or_else(|p| p.into_inner());
        state.sealed = true;
        Found {
            video: state.video,
            audio: state.audio,
            sink: state.sink.take(),
            sealed: true,
        }
    };
    if let Some(err) = failed.lock().unwrap_or_else(|p| p.into_inner()).take() {
        error.get_or_insert(err);
    }
    // A decoder missing for a picture or sound fails the file, even when
    // its other part plays: a silent or blank file would be a surprise.
    if let Some(missing) = opened.missing.iter().find(|m| m.is_media()) {
        bail!(missing.explain(&shown));
    }
    if let Some(err) = error {
        bail!("could not read {shown}: {err}");
    }
    if let Want::Part(part) = want {
        if opened.found.sink.is_none() {
            bail!(
                "{shown} has no {}",
                if part == MediaPart::Video {
                    "video"
                } else {
                    "audio"
                }
            );
        }
        opened
            .pipeline
            .set_state(gst::State::Playing)
            .with_context(|| format!("could not play {shown}"))?;
    } else if want == Want::Info && opened.found.video.is_none() && !opened.found.audio {
        bail!("{shown} has no video or audio GStreamer can play");
    }
    Ok(opened)
}

pub fn media_info(path: &Path) -> Result<MediaInfo> {
    let opened = open(path, Want::Info)?;
    let duration = if contains(&opened.pipeline, "matroskademux") {
        matroska_duration(path, &opened, SCAN)?
    } else {
        // Parsers of streams without an index (plain MP3, ADTS AAC) estimate
        // the length from the bitrate once data flows: ask again playing.
        let mut duration = opened.duration();
        if duration.is_none() && opened.pipeline.set_state(gst::State::Playing).is_ok() {
            let deadline = Instant::now() + DURATION_WAIT;
            while duration.is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
                duration = opened.duration();
            }
        }
        duration.with_context(|| {
            format!(
                "{}: duration unknown; media sources need a seekable file with a known length",
                path.display()
            )
        })?
    };
    Ok(MediaInfo {
        video: opened.found.video,
        audio: opened.found.audio,
        duration,
    })
}

/// Without a stored length, matroskademux can report just the part read
/// so far (121 ms of a 1 s WebM), even without a DURATION_CHANGED message.
/// Only a confirmed length may survive a failed scan. Both playlist parts
/// and stingers need the same end time, never a preroll estimate.
fn matroska_duration(path: &Path, opened: &Opened, bound: Duration) -> Result<Duration> {
    let stored = opened.duration().filter(|_| matroska_has_duration(path));
    if let Some(length) = stored
        && !opened.duration_changed
    {
        return Ok(length);
    }
    let deadline = Instant::now() + bound;
    let _ = opened.pipeline.set_state(gst::State::Null);
    let scanned = open(path, Want::Scan(deadline))
        .and_then(|scan| scan.duration().context("duration unknown at end of file"));
    match (scanned, stored) {
        (Ok(length), _) => Ok(length.max(stored.unwrap_or_default())),
        (Err(_), Some(length)) => Ok(length),
        (Err(err), None) => Err(err).with_context(|| format!(
            "{}: no reliable stored duration; remux it to store the length, e.g. `ffmpeg -i IN -c copy OUT.mkv`",
            path.display()
        )),
    }
}

/// Only a positive, finite Duration in Segment Info confirms a stored
/// length. Missing or inconclusive headers both need a scan.
fn matroska_has_duration(path: &Path) -> bool {
    use std::io::Read;
    let mut head = Vec::new();
    let read =
        std::fs::File::open(path).and_then(|file| file.take(256 * 1024).read_to_end(&mut head));
    read.is_ok() && ebml_info_has_duration(&head) == Some(true)
}

/// An EBML variable-length number at `at`: (value, length). Element IDs
/// keep their length marker; sizes don't.
fn vint(data: &[u8], at: usize, keep_marker: bool) -> Option<(u64, usize)> {
    let first = *data.get(at)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let mut value = if keep_marker {
        u64::from(first)
    } else {
        u64::from(first) & (0xFF >> len)
    };
    for i in 1..len {
        value = value << 8 | u64::from(*data.get(at + i)?);
    }
    Some((value, len))
}

/// Walk the elements, never search for IDs: a SeekHead holds Info's ID
/// as data. None if Info isn't in the bounded prefix or cannot be parsed.
fn ebml_info_has_duration(data: &[u8]) -> Option<bool> {
    const EBML: u64 = 0x1A45_DFA3;
    const SEGMENT: u64 = 0x1853_8067;
    const INFO: u64 = 0x1549_A966;
    const DURATION: u64 = 0x4489;
    // Keep the declared end: a truncated 8-byte float isn't a 4-byte one.
    let element = |at: usize| -> Option<(u64, usize, usize)> {
        let (id, id_len) = vint(data, at, true)?;
        let (size, size_len) = vint(data, at + id_len, false)?;
        let body = at + id_len + size_len;
        let end = if id == SEGMENT && size == (1 << (7 * size_len)) - 1 {
            data.len() // Unknown-size Segment (live recording).
        } else {
            body.saturating_add(usize::try_from(size).unwrap_or(usize::MAX))
        };
        Some((id, body, end))
    };
    let (id, _, header_end) = element(0)?;
    if id != EBML {
        return None;
    }
    let (id, mut at, segment_end) = element(header_end)?;
    if id != SEGMENT {
        return None;
    }
    while at < segment_end {
        let (id, body, end) = element(at)?;
        if id == INFO {
            let mut child = body;
            while child < end {
                let (id, start, next) = element(child)?;
                if next > end || next > segment_end {
                    return None;
                }
                if id == DURATION {
                    let bytes = data.get(start..next)?;
                    let ticks = match bytes.len() {
                        4 => f64::from(f32::from_be_bytes(bytes.try_into().ok()?)),
                        8 => f64::from_be_bytes(bytes.try_into().ok()?),
                        _ => return Some(false),
                    };
                    return Some(ticks.is_finite() && ticks > 0.0);
                }
                child = next;
            }
            return Some(false);
        }
        at = end;
    }
    None
}

/// Whether `pipeline` holds an element made by `factory`.
fn contains(pipeline: &gst::Pipeline, factory: &str) -> bool {
    pipeline
        .iterate_recurse()
        .into_iter()
        .any(|element| element.is_ok_and(|e| e.factory().is_some_and(|f| f.name() == factory)))
}

/// A buffer's running time and any nanoseconds clipped at segment edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SampleTime {
    at: Option<Duration>,
    trim_start_ns: u64,
    trim_end_ns: u64,
}

/// Map `(pts, duration)` through `segment` onto running time (preserving
/// `segment.base`). Returns `None` when the buffer lies outside the segment.
fn clip_sample_time(
    pts: Option<gst::ClockTime>,
    duration: Option<gst::ClockTime>,
    segment: Option<&gst::FormattedSegment<gst::ClockTime>>,
) -> Option<SampleTime> {
    let Some(pts) = pts else {
        return Some(SampleTime {
            at: None,
            trim_start_ns: 0,
            trim_end_ns: 0,
        });
    };
    let Some(segment) = segment else {
        return Some(SampleTime {
            at: Some(Duration::from_nanos(pts.nseconds())),
            trim_start_ns: 0,
            trim_end_ns: 0,
        });
    };
    match duration {
        Some(dur) if !dur.is_zero() => {
            let end = pts.saturating_add(dur);
            let (cstart, cstop) = segment.clip(pts, end)?;
            let cstart = cstart.unwrap_or(pts);
            let cstop = cstop.unwrap_or(end);
            if cstop <= cstart {
                return None;
            }
            let at = segment.to_running_time(cstart)?;
            Some(SampleTime {
                at: Some(Duration::from_nanos(at.nseconds())),
                trim_start_ns: cstart.saturating_sub(pts).nseconds(),
                trim_end_ns: end.saturating_sub(cstop).nseconds(),
            })
        }
        // Do not call `segment.clip(pts, pts)`: `gst_segment_clip` returns
        // FALSE when `stop <= segment.start`, which drops frame 0.
        _ => {
            if segment.stop().is_some_and(|stop| pts >= stop) {
                return None;
            }
            let at = segment.to_running_time(pts)?;
            Some(SampleTime {
                at: Some(Duration::from_nanos(at.nseconds())),
                trim_start_ns: 0,
                trim_end_ns: 0,
            })
        }
    }
}

/// Keep whole 8-byte interleaved stereo f32 frames and trim any portion that
/// straddled a segment boundary at [`SAMPLE_RATE`].
fn trim_pcm(bytes: &[u8], trim_start_ns: u64, trim_end_ns: u64) -> &[u8] {
    let total = bytes.as_chunks::<8>().0.len();
    let ns_to_frames = |ns: u64| -> usize {
        let n = (u128::from(ns) * u128::from(SAMPLE_RATE) + 500_000_000) / 1_000_000_000;
        usize::try_from(n).unwrap_or(usize::MAX)
    };
    let start = ns_to_frames(trim_start_ns).min(total);
    let drop_end = ns_to_frames(trim_end_ns).min(total - start);
    &bytes[start * 8..(total - drop_end) * 8]
}

fn frames_duration(frames: usize) -> Duration {
    Duration::from_secs_f64(frames as f64 / f64::from(SAMPLE_RATE))
}

/// Write a record header and payload with vectored I/O (handling short writes
/// and `Interrupted`) without copying the payload.
fn write_framed(out: &mut impl Write, mut head: &[u8], mut body: &[u8]) -> io::Result<()> {
    while !head.is_empty() || !body.is_empty() {
        let written = if !head.is_empty() && !body.is_empty() {
            out.write_vectored(&[IoSlice::new(head), IoSlice::new(body)])
        } else if !head.is_empty() {
            out.write(head)
        } else {
            out.write(body)
        };
        match written {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write media record",
                ));
            }
            Ok(n) => {
                let from_head = n.min(head.len());
                head = &head[from_head..];
                body = &body[n - from_head..];
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    out.flush()
}

/// Write a `VBGR` record matching `isocast-media-protocol` with one 24-byte
/// header (tag, payload len, ns, width, height) followed directly by `pixels`.
fn write_video_record(
    out: &mut impl Write,
    width: u32,
    height: u32,
    pixels: &[u8],
    at: Duration,
) -> Result<()> {
    let ns = u64::try_from(at.as_nanos())?;
    let payload = pixels
        .len()
        .checked_add(16)
        .and_then(|n| u32::try_from(n).ok())
        .context("video record exceeds u32::MAX")?;
    let mut head = [0u8; 24];
    head[0..4].copy_from_slice(b"VBGR");
    head[4..8].copy_from_slice(&payload.to_le_bytes());
    head[8..16].copy_from_slice(&ns.to_le_bytes());
    head[16..20].copy_from_slice(&width.to_le_bytes());
    head[20..24].copy_from_slice(&height.to_le_bytes());
    Ok(write_framed(out, &head, pixels)?)
}

/// Write an `AF32` record matching `isocast-media-protocol` with one 16-byte
/// header (tag, payload len, ns) followed directly by raw `F32LE` PCM bytes.
fn write_audio_record(out: &mut impl Write, pcm: &[u8], at: Duration) -> Result<()> {
    let ns = u64::try_from(at.as_nanos())?;
    let payload = pcm
        .len()
        .checked_add(8)
        .and_then(|n| u32::try_from(n).ok())
        .context("audio record exceeds u32::MAX")?;
    let mut head = [0u8; 16];
    head[0..4].copy_from_slice(b"AF32");
    head[4..8].copy_from_slice(&payload.to_le_bytes());
    head[8..16].copy_from_slice(&ns.to_le_bytes());
    Ok(write_framed(out, &head, pcm)?)
}

struct PendingAudio {
    bytes: Vec<u8>,
    offset: usize,
    at: Duration,
}

pub fn open_media(path: &Path, part: MediaPart) -> Result<Reader> {
    let opened = open(path, Want::Part(part))?;
    let sink = opened.found.sink.clone().context("opened without a sink")?;
    Ok(Reader {
        opened,
        sink,
        path: path.display().to_string(),
        next: Duration::ZERO,
        started: false,
        ended: false,
        video_scratch: Vec::new(),
        pending_audio: None,
    })
}

/// One part of a file being decoded, as fast as it is read.
pub struct Reader {
    opened: Opened,
    sink: AppSink,
    path: String,
    /// Where the next sample would start if it carried no time.
    next: Duration,
    /// Whether a sample has been read, so `next` is known.
    started: bool,
    ended: bool,
    /// Reused packing buffer for video frames whose `stride != row`.
    video_scratch: Vec<u8>,
    /// Remainder of an audio buffer larger than [`MAX_AUDIO_BYTES`], emitted
    /// one `AF32` per `NEXT`.
    pending_audio: Option<PendingAudio>,
}

impl Reader {
    /// Drain the pipeline bus (discarding non-error messages so it cannot
    /// grow unboundedly) and return the first `Error` message, if any.
    fn drain_bus(&mut self) -> Result<()> {
        if let Some(bus) = self.opened.pipeline.bus() {
            while let Some(message) = bus.pop_filtered(&[gst::MessageType::Error]) {
                if let gst::MessageView::Error(err) = message.view() {
                    self.ended = true;
                    bail!("could not read {}: {}", self.path, err.error());
                }
            }
        }
        Ok(())
    }

    /// The next decoded sample and its clipped running time; `None` at EOS.
    fn pull(&mut self) -> Result<Option<(gst::Sample, SampleTime)>> {
        if self.ended {
            return Ok(None);
        }
        let mut started = Instant::now();
        loop {
            if let Some(sample) = self
                .sink
                .try_pull_sample(gst::ClockTime::from_mseconds(100))
            {
                self.drain_bus()?;
                started = Instant::now();
                let buffer = sample.buffer();
                let segment = sample
                    .segment()
                    .and_then(|s| s.downcast_ref::<gst::ClockTime>());
                let Some(time) = clip_sample_time(
                    buffer.and_then(|b| b.pts()),
                    buffer.and_then(|b| b.duration()),
                    segment,
                ) else {
                    continue;
                };
                return Ok(Some((sample, time)));
            }
            // Check bus errors before `is_eos()` so error+EOS is never masked
            // as a clean `END!`.
            self.drain_bus()?;
            if self.sink.is_eos() {
                self.ended = true;
                return Ok(None);
            }
            if started.elapsed() > STALL {
                bail!("could not read {}: the decoder stalled", self.path);
            }
        }
    }

    fn with_next_video<R>(
        &mut self,
        emit: impl FnOnce(u32, u32, &[u8], Duration) -> Result<R>,
    ) -> Result<Option<R>> {
        let Some((sample, time)) = self.pull()? else {
            return Ok(None);
        };
        let at = time.at.unwrap_or(self.next);
        let caps = sample.caps().context("decoded picture without caps")?;
        let info = gstreamer_video::VideoInfo::from_caps(caps)?;
        let buffer = sample.buffer().context("decoded picture without data")?;
        let picture = gstreamer_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
            .map_err(|_| anyhow!("could not map a decoded picture of {}", self.path))?;
        let (width, height) = (info.width(), info.height());
        let stride = usize::try_from(picture.plane_stride()[0])
            .context("invalid decoded BGRA stride or length")?;
        let data = picture.plane_data(0)?;
        anyhow::ensure!(
            (1..=8192).contains(&width) && (1..=8192).contains(&height),
            "media dimensions exceed frame limits"
        );
        let row = width as usize * 4;
        anyhow::ensure!(
            stride >= row
                && (height as usize - 1)
                    .checked_mul(stride)
                    .and_then(|n| n.checked_add(row))
                    .is_some_and(|end| end <= data.len()),
            "invalid decoded BGRA stride or length"
        );
        let len = row * height as usize;
        let pixels = if stride == row {
            &data[..len]
        } else {
            self.video_scratch.clear();
            self.video_scratch.reserve(len);
            for line in data.chunks(stride).take(height as usize) {
                self.video_scratch.extend_from_slice(&line[..row]);
            }
            &self.video_scratch[..]
        };
        let result = emit(width, height, pixels, at)?;
        let trimmed = Duration::from_nanos(time.trim_start_ns.saturating_add(time.trim_end_ns));
        let length = buffer
            .duration()
            .map_or(Duration::ZERO, |d| Duration::from_nanos(d.nseconds()))
            .saturating_sub(trimmed);
        self.next = at.saturating_add(length);
        Ok(Some(result))
    }

    /// Pull the next video frame and write it directly as a `VBGR` record
    /// without allocating a per-frame copy when `stride == row`.
    pub(super) fn write_next_video(
        &mut self,
        out: &mut impl Write,
        before_write: impl FnOnce(),
    ) -> Result<bool> {
        Ok(self
            .with_next_video(|w, h, pixels, at| {
                before_write();
                write_video_record(out, w, h, pixels, at)
            })?
            .is_some())
    }

    /// Yield one non-empty, 8-byte-aligned `F32LE` stereo PCM chunk of at
    /// most `max_bytes` (must be a non-zero multiple of 8), skipping empty or
    /// fully trimmed buffers and buffering any remainder across `NEXT` calls.
    fn with_next_audio<R>(
        &mut self,
        max_bytes: usize,
        emit: impl FnOnce(&[u8], Duration) -> Result<R>,
    ) -> Result<Option<R>> {
        debug_assert!(max_bytes >= 8 && max_bytes.is_multiple_of(8));
        if let Some(pending) = self.pending_audio.as_mut() {
            let rest = &pending.bytes[pending.offset..];
            let take = rest.len().min(max_bytes);
            let at = pending.at;
            let next_at = at.saturating_add(frames_duration(take / 8));
            let result = emit(&rest[..take], at)?;
            pending.offset += take;
            pending.at = next_at;
            let done = pending.offset >= pending.bytes.len();
            if done {
                self.pending_audio = None;
            }
            self.next = next_at;
            return Ok(Some(result));
        }
        loop {
            let Some((sample, time)) = self.pull()? else {
                return Ok(None);
            };
            let buffer = sample.buffer().context("decoded audio without data")?;
            let map = buffer.map_readable()?;
            let pcm = trim_pcm(map.as_slice(), time.trim_start_ns, time.trim_end_ns);
            if pcm.is_empty() {
                continue;
            }
            // Containers round times (Matroska to the millisecond): sound
            // that nearly continues the last chunk continues it exactly, as
            // GStreamer's own audio sinks align it; a real jump is kept.
            let at = match time.at {
                Some(at) if self.started && at.abs_diff(self.next) < ALIGNMENT => self.next,
                Some(at) => at,
                None => self.next,
            };
            self.started = true;
            let take = pcm.len().min(max_bytes);
            let (head, tail) = pcm.split_at(take);
            let next_at = at.saturating_add(frames_duration(take / 8));
            let result = emit(head, at)?;
            self.next = next_at;
            if !tail.is_empty() {
                self.pending_audio = Some(PendingAudio {
                    bytes: tail.to_vec(),
                    offset: 0,
                    at: next_at,
                });
            }
            return Ok(Some(result));
        }
    }

    /// Pull the next audio chunk and write its mapped `F32LE` bytes directly
    /// as one `AF32` record (`<= MAX_AUDIO_BYTES`).
    pub(super) fn write_next_audio(&mut self, out: &mut impl Write) -> Result<bool> {
        Ok(self
            .with_next_audio(MAX_AUDIO_BYTES, |pcm, at| write_audio_record(out, pcm, at))?
            .is_some())
    }
}

impl MediaReader for Reader {
    type Frame = Frame;

    fn next_video(&mut self) -> Result<Option<(Frame, Duration)>> {
        self.with_next_video(|w, h, pixels, at| Ok(((w, h, pixels.to_vec()), at)))
    }

    fn next_audio(&mut self) -> Result<Option<(Vec<f32>, Duration)>> {
        self.with_next_audio(MAX_AUDIO_BYTES, |pcm, at| {
            let samples = pcm
                .as_chunks::<4>()
                .0
                .iter()
                .map(|bytes| f32::from_le_bytes(*bytes))
                .collect();
            Ok((samples, at))
        })
    }
}

/// Codecs a media source commonly holds, with the caps their decoders take.
const CODECS: &[(&str, &str)] = &[
    ("H.264", "video/x-h264"),
    ("HEVC", "video/x-h265"),
    ("VP8", "video/x-vp8"),
    ("VP9", "video/x-vp9"),
    ("AV1", "video/x-av1"),
    ("ProRes", "video/x-prores"),
    ("AAC", "audio/mpeg, mpegversion=(int)4"),
    ("MP3", "audio/mpeg, mpegversion=(int)1, layer=(int)3"),
    ("Opus", "audio/x-opus"),
    ("Vorbis", "audio/x-vorbis"),
    ("FLAC", "audio/x-flac"),
];

/// `doctor`'s check of the decoders media sources can use.
pub fn decoders_check() -> Check {
    let name = "media decoders (GStreamer)".to_string();
    if let Err(err) = init() {
        return Check {
            name,
            status: CheckStatus::Warning,
            detail: format!("{err:#}; media file sources can't play"),
            fix: Some("install GStreamer and its plugins from your distribution".into()),
        };
    }
    let decoders: Vec<gst::ElementFactory> = gst::ElementFactory::factories_with_type(
        gst::ElementFactoryType::DECODER,
        gst::Rank::MARGINAL,
    )
    .into_iter()
    .collect();
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for (label, caps) in CODECS {
        let Ok(caps) = caps.parse::<gst::Caps>() else {
            continue;
        };
        let names: Vec<String> = decoders
            .iter()
            .filter(|factory| factory.can_sink_any_caps(&caps))
            .map(|factory| {
                let hardware = factory.klass().contains("Hardware");
                format!(
                    "{}{}",
                    factory.name(),
                    if hardware { " (hardware)" } else { "" }
                )
            })
            .collect();
        if names.is_empty() {
            let (debian, _, _) = package_for(caps.structure(0).map_or("", |s| s.name()));
            missing.push((label.to_string(), debian));
        } else {
            found.push(format!("{label}: {}", names.join(", ")));
        }
    }
    let (major, minor, micro, _) = gst::version();
    let mut detail = format!("GStreamer {major}.{minor}.{micro}; {}", found.join("; "));
    let fix = (!missing.is_empty()).then(|| {
        let mut packages: Vec<&str> = missing.iter().map(|(_, p)| *p).collect();
        packages.sort_unstable();
        packages.dedup();
        format!("install {} for the missing decoders", packages.join(" "))
    });
    if !missing.is_empty() {
        let labels: Vec<&str> = missing.iter().map(|(l, _)| l.as_str()).collect();
        detail.push_str(&format!("; missing: {}", labels.join(", ")));
    }
    let common = ["H.264", "AAC"]
        .iter()
        .all(|codec| !missing.iter().any(|(l, _)| l == codec));
    Check {
        name,
        status: if common {
            CheckStatus::Ok
        } else {
            CheckStatus::Warning
        },
        detail,
        fix,
    }
}

#[cfg(test)]
mod tests;
