//! Decoding video and audio files with AVAssetReader: hardware-decoded
//! IOSurface frames (BGRA for video with alpha), and stereo float audio at
//! the session sample rate. Matroska and WebM files, which AVFoundation
//! can't open, go to `webm.rs` instead (recognised by their first bytes).

use std::mem::ManuallyDrop;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use isocast_engine::{MediaInfo, MediaPart, SAMPLE_RATE};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2::{AllocAnyThread, class, msg_send};
use objc2_av_foundation::{
    AVAssetReader, AVAssetReaderOutput, AVAssetReaderStatus, AVAssetReaderTrackOutput,
    AVAssetTrack, AVMediaTypeAudio, AVMediaTypeVideo, AVURLAsset,
    AVURLAssetPreferPreciseDurationAndTimingKey,
};
use objc2_core_foundation::{CFBoolean, CFNumber, CFString, CGAffineTransform, CGSize};
use objc2_core_media::{
    CMFormatDescription, CMTime, CMTimeFlags, CMTimeRange,
    kCMFormatDescriptionExtension_ContainsAlphaChannel, kCMFormatDescriptionExtension_Depth,
};
use objc2_core_video::{
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSURL};

use crate::audio::{interleaved_f32, pcm_settings};
use crate::frames::PixelBuffer;
use crate::writer::catch;

/// A file being decoded: by AVFoundation, or (Matroska and WebM) by our
/// demuxer and VideoToolbox.
pub enum MediaReader {
    AvFoundation(AvReader),
    Matroska(crate::webm::Reader),
}

const MAX_DURATION_SECS: f64 = crate::matroska::MAX_DURATION_NS as f64 / 1_000_000_000.0;

pub struct AvReader {
    // Released in `drop`, inside its autorelease pool.
    reader: ManuallyDrop<Retained<AVAssetReader>>,
    output: ManuallyDrop<Retained<AVAssetReaderOutput>>,
    path: String,
    frames: std::sync::Arc<crate::frames::Budget>,
}

// SAFETY: the reader and its output are used by one thread at a time.
unsafe impl Send for AvReader {}

fn ensure_regular_file(path: &Path) -> Result<()> {
    match crate::matroska::open_regular(path) {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!("{} does not exist", path.display())
        }
        Err(err) => bail!("could not open {}: {err}", path.display()),
    }
}

fn asset(path: &Path) -> Retained<AVURLAsset> {
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    let precise = NSNumber::new_bool(true);
    let keys = [unsafe { AVURLAssetPreferPreciseDurationAndTimingKey }];
    let values: [&AnyObject; 1] = [&precise];
    let options = NSDictionary::from_slices(&keys, &values);
    unsafe { AVURLAsset::URLAssetWithURL_options(&url, Some(&options)) }
}

/// The asset's first enabled track of `part` (falling back to the first
/// track if none is marked enabled).
#[allow(deprecated)] // The synchronous track list is fine off the main thread.
fn track(asset: &AVURLAsset, part: MediaPart) -> Option<Retained<AVAssetTrack>> {
    let media_type = unsafe {
        match part {
            MediaPart::Video => AVMediaTypeVideo,
            MediaPart::Audio => AVMediaTypeAudio,
        }
    }?;
    let tracks: Retained<NSArray<AVAssetTrack>> = unsafe { asset.tracksWithMediaType(media_type) };
    tracks
        .iter()
        .find(|track| -> bool { unsafe { msg_send![&**track, isEnabled] } })
        .or_else(|| tracks.firstObject())
}

/// Whether a video `track` has an alpha channel, like ProRes 4444 with
/// alpha or HEVC with alpha: its format says so, or has 32 bits a pixel.
fn has_alpha(track: &AVAssetTrack) -> bool {
    let descriptions = unsafe { track.formatDescriptions() };
    descriptions.iter().any(|description| {
        // SAFETY: a track's format descriptions are CMFormatDescriptions.
        let description =
            unsafe { &*(Retained::as_ptr(&description) as *const CMFormatDescription) };
        let number = |key: &CFString| {
            let value = unsafe { description.extension(key) }?;
            value
                .downcast_ref::<CFBoolean>()
                .map(|b| i64::from(b.as_bool()))
                .or_else(|| value.downcast_ref::<CFNumber>().and_then(CFNumber::as_i64))
        };
        unsafe {
            number(kCMFormatDescriptionExtension_ContainsAlphaChannel) == Some(1)
                || number(kCMFormatDescriptionExtension_Depth) == Some(32)
        }
    })
}

fn numeric_seconds(time: CMTime) -> Option<f64> {
    if time.timescale <= 0
        || !time.flags.contains(CMTimeFlags::Valid)
        || time.flags.intersects(CMTimeFlags::ImpliedValueFlagsMask)
    {
        return None;
    }
    let secs = time.value as f64 / f64::from(time.timescale);
    secs.is_finite().then_some(secs)
}

/// Display size and origin-normalised transform for a video track whose
/// `preferredTransform` isn't identity (e.g. rotated portrait phone clips).
fn display_transform(
    size: CGSize,
    mut t: CGAffineTransform,
) -> Option<((u32, u32), CGAffineTransform)> {
    let values = [size.width, size.height, t.a, t.b, t.c, t.d, t.tx, t.ty];
    if !values.iter().all(|v| v.is_finite()) || size.width <= 0.0 || size.height <= 0.0 {
        return None;
    }
    let identity = (t.a - 1.0).abs() < 1e-6
        && t.b.abs() < 1e-6
        && t.c.abs() < 1e-6
        && (t.d - 1.0).abs() < 1e-6;
    if identity {
        return None;
    }
    let corners = [
        (0.0, 0.0),
        (size.width, 0.0),
        (0.0, size.height),
        (size.width, size.height),
    ];
    let (mut min_x, mut max_x) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut min_y, mut max_y) = (f64::INFINITY, f64::NEG_INFINITY);
    for (x, y) in corners {
        let px = t.a * x + t.c * y + t.tx;
        let py = t.b * x + t.d * y + t.ty;
        min_x = min_x.min(px);
        max_x = max_x.max(px);
        min_y = min_y.min(py);
        max_y = max_y.max(py);
    }
    let (w, h) = ((max_x - min_x).round(), (max_y - min_y).round());
    let max = f64::from(isocast_protocol::MAX_PICTURE_DIMENSION);
    if !w.is_finite() || !h.is_finite() || !(1.0..=max).contains(&w) || !(1.0..=max).contains(&h) {
        return None;
    }
    t.tx -= min_x;
    t.ty -= min_y;
    Some(((w as u32, h as u32), t))
}

fn video_geometry(track: &AVAssetTrack) -> ((u32, u32), Option<CGAffineTransform>) {
    let size = unsafe { track.naturalSize() };
    let transform: CGAffineTransform = unsafe { msg_send![track, preferredTransform] };
    if let Some((rotated, normalized)) = display_transform(size, transform) {
        return (rotated, Some(normalized));
    }
    let clamp = |v: f64| {
        if v.is_finite() && v > 0.0 {
            v.round() as u32
        } else {
            0
        }
    };
    ((clamp(size.width), clamp(size.height)), None)
}

fn track_duration_secs(track: &AVAssetTrack) -> Option<f64> {
    let range: CMTimeRange = unsafe { msg_send![track, timeRange] };
    numeric_seconds(range.duration).filter(|&s| s > 0.0)
}

pub fn media_info(path: &Path) -> Result<MediaInfo> {
    if crate::matroska::sniff(path) {
        return autoreleasepool(|_| crate::webm::media_info(path));
    }
    // The engine's threads have no autorelease pool of their own; without
    // one, what AVFoundation autoreleases here would stay until the thread
    // ends.
    autoreleasepool(|_| read_media_info(path))
}

fn read_media_info(path: &Path) -> Result<MediaInfo> {
    ensure_regular_file(path)?;
    let asset = asset(path);
    let video_track = track(&asset, MediaPart::Video);
    let audio_track = track(&asset, MediaPart::Audio);
    let video = video_track.as_deref().map(|t| video_geometry(t).0);
    let audio = audio_track.is_some();
    if video.is_none() && !audio {
        bail!("{} has no video or audio macOS can play", path.display());
    }
    let duration = numeric_seconds(unsafe { asset.duration() })
        .filter(|&s| s > 0.0)
        .or_else(|| {
            [
                video_track.as_deref().and_then(track_duration_secs),
                audio_track.as_deref().and_then(track_duration_secs),
            ]
            .into_iter()
            .flatten()
            .reduce(f64::max)
        });
    let Some(duration) = duration else {
        bail!("{}: duration unknown or zero", path.display());
    };
    Ok(MediaInfo {
        video,
        audio,
        duration: Duration::from_secs_f64(duration.min(MAX_DURATION_SECS)),
    })
}

/// Open `path` to read `part`. Media threads live as long as their
/// source and have no autorelease pool, so each call drains one of its
/// own: otherwise every reader opened (one per play) would stay alive, with
/// its decoding threads, until the source closes.
pub fn open_media(path: &Path, part: MediaPart) -> Result<MediaReader> {
    if crate::matroska::sniff(path) {
        return autoreleasepool(|_| crate::webm::open(path, part)).map(MediaReader::Matroska);
    }
    autoreleasepool(|_| open_reader(path, part)).map(MediaReader::AvFoundation)
}

fn open_reader(path: &Path, part: MediaPart) -> Result<AvReader> {
    let shown = path.display().to_string();
    // A missing or special file would otherwise read as empty or block.
    ensure_regular_file(path)?;
    let asset = asset(path);
    let track = track(&asset, part).with_context(|| {
        format!(
            "{shown} has no {}",
            if part == MediaPart::Video {
                "video"
            } else {
                "audio"
            }
        )
    })?;
    let mut budget_size = (0, 0);
    let mut budget_format = 0;
    let mut transform = None;
    let settings: Retained<NSDictionary<NSString, AnyObject>> = match part {
        MediaPart::Video => {
            // 4:2:0 in IOSurfaces the GPU can read, like capture frames;
            // BGRA if the video has alpha, to keep it.
            // SAFETY: CFString is toll-free bridged with NSString.
            let key = |key: &'static CFString| -> &'static NSString {
                unsafe { &*(key as *const CFString as *const NSString) }
            };
            let keys = unsafe {
                [
                    key(kCVPixelBufferPixelFormatTypeKey),
                    key(kCVPixelBufferIOSurfacePropertiesKey),
                    key(kCVPixelBufferMetalCompatibilityKey),
                ]
            };
            let pixel_format = if has_alpha(&track) {
                kCVPixelFormatType_32BGRA
            } else {
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            };
            let (size, rotated) = video_geometry(&track);
            budget_size = size;
            budget_format = pixel_format;
            transform = rotated;
            let format = NSNumber::new_u32(pixel_format);
            let io_surface = NSDictionary::<NSString, AnyObject>::new();
            let metal = NSNumber::new_bool(true);
            let values: [&AnyObject; 3] = [&format, &io_surface, &metal];
            NSDictionary::from_slices(&keys, &values)
        }
        MediaPart::Audio => pcm_settings(2),
    };
    let output: Retained<AVAssetReaderOutput> = match transform {
        Some(transform) => rotated_output(&asset, &track, &settings, budget_size, transform)?,
        None => catch(|| unsafe {
            AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(
                &track,
                Some(&settings),
            )
            .into_super()
        })?,
    };
    unsafe { output.setAlwaysCopiesSampleData(false) };
    let reader = unsafe { AVAssetReader::initWithAsset_error(AVAssetReader::alloc(), &asset) }
        .map_err(|err| anyhow!("could not read {shown}: {}", err.localizedDescription()))?;
    let started = catch(|| unsafe {
        reader.addOutput(&output);
        reader.startReading()
    })?;
    if !started {
        let reason = unsafe { reader.error() }.map_or_else(
            || "unknown reason".into(),
            |e| e.localizedDescription().to_string(),
        );
        bail!("could not read {shown}: {reason}");
    }
    Ok(AvReader {
        reader: ManuallyDrop::new(reader),
        output: ManuallyDrop::new(output),
        path: shown,
        frames: crate::frames::Budget::new("decoder", budget_size, budget_format),
    })
}

/// Build an `AVAssetReaderVideoCompositionOutput` applying `transform` for a
/// single rotated/flipped video track (`AVVideoComposition` is not enabled in
/// `objc2-av-foundation` features, so call it through Objective-C messaging).
fn rotated_output(
    asset: &AVURLAsset,
    track: &AVAssetTrack,
    settings: &NSDictionary<NSString, AnyObject>,
    (width, height): (u32, u32),
    transform: CGAffineTransform,
) -> Result<Retained<AVAssetReaderOutput>> {
    catch(|| -> Result<Retained<AVAssetReaderOutput>> {
        unsafe {
            let track_range: CMTimeRange = msg_send![track, timeRange];
            let start = if numeric_seconds(track_range.start).is_some_and(|s| s < 0.0) {
                track_range.start
            } else {
                CMTime::new(0, 1)
            };
            let start_s = numeric_seconds(start).unwrap_or(0.0);
            let track_end_s = numeric_seconds(track_range.start).unwrap_or(0.0)
                + numeric_seconds(track_range.duration)
                    .unwrap_or(0.0)
                    .max(0.0);
            let asset_end_s = numeric_seconds(asset.duration()).unwrap_or(0.0).max(0.0);
            let span_s =
                (track_end_s.max(asset_end_s) - start_s).clamp(1.0 / 240.0, MAX_DURATION_SECS);
            let range = CMTimeRange {
                start,
                duration: CMTime::new((span_s * 1_000_000_000.0).ceil() as i64, 1_000_000_000),
            };
            let fps: f32 = msg_send![track, nominalFrameRate];
            let frame_duration = if fps.is_finite() && (1.0..=1_000.0).contains(&fps) {
                CMTime::new(1_000, (fps * 1_000.0).round() as i32)
            } else {
                CMTime::new(1, 30)
            };
            let layer: Option<Retained<AnyObject>> = msg_send![
                class!(AVMutableVideoCompositionLayerInstruction),
                videoCompositionLayerInstructionWithAssetTrack: track
            ];
            let layer = layer.context("could not build video layer instruction")?;
            let _: () = msg_send![&*layer, setTransform: transform, atTime: start];
            let instruction: Option<Retained<AnyObject>> = msg_send![
                class!(AVMutableVideoCompositionInstruction),
                videoCompositionInstruction
            ];
            let instruction =
                instruction.context("could not build video composition instruction")?;
            let _: () = msg_send![&*instruction, setTimeRange: range];
            let layers = NSArray::from_slice(&[&*layer]);
            let _: () = msg_send![&*instruction, setLayerInstructions: &*layers];
            let composition: Option<Retained<AnyObject>> =
                msg_send![class!(AVMutableVideoComposition), videoComposition];
            let composition = composition.context("could not build video composition")?;
            let render_size = CGSize::new(f64::from(width), f64::from(height));
            let _: () = msg_send![&*composition, setRenderSize: render_size];
            let _: () = msg_send![&*composition, setFrameDuration: frame_duration];
            let track_id: i32 = msg_send![track, trackID];
            if track_id != 0 {
                let _: () = msg_send![&*composition, setSourceTrackIDForFrameTiming: track_id];
            }
            let instructions = NSArray::from_slice(&[&*instruction]);
            let _: () = msg_send![&*composition, setInstructions: &*instructions];
            let tracks = NSArray::from_slice(&[track]);
            let output: Option<Retained<AVAssetReaderOutput>> = msg_send![
                class!(AVAssetReaderVideoCompositionOutput),
                assetReaderVideoCompositionOutputWithVideoTracks: &*tracks,
                videoSettings: settings
            ];
            let output = output.context("could not build rotated video reader output")?;
            let _: () = msg_send![&*output, setVideoComposition: &*composition];
            Ok(output)
        }
    })?
}

impl AvReader {
    /// The next sample buffer, `None` at the end.
    fn next(&mut self) -> Result<Option<Retained<objc2_core_media::CMSampleBuffer>>> {
        autoreleasepool(|_| self.read_next())
    }

    fn read_next(&mut self) -> Result<Option<Retained<objc2_core_media::CMSampleBuffer>>> {
        let sample = catch(|| unsafe { self.output.copyNextSampleBuffer() })?;
        if sample.is_none() && unsafe { self.reader.status() } == AVAssetReaderStatus::Failed {
            let reason = unsafe { self.reader.error() }.map_or_else(
                || "unknown reason".into(),
                |e| e.localizedDescription().to_string(),
            );
            bail!("could not read {}: {reason}", self.path);
        }
        Ok(sample)
    }
}

impl Drop for AvReader {
    fn drop(&mut self) {
        // A reader dropped part way (its source went off air) stops its
        // decoding now rather than whenever it is deallocated. Releasing
        // the reader and its output autoreleases AVFoundation objects (an
        // NSError, notification listeners) on this long-lived media
        // thread, so they are released in the pool too: otherwise each
        // loop of a looping source kept them until the source closed.
        // SAFETY: the reader and output are not used after this.
        autoreleasepool(|_| unsafe {
            self.reader.cancelReading();
            ManuallyDrop::drop(&mut self.output);
            ManuallyDrop::drop(&mut self.reader);
        });
    }
}

impl isocast_engine::MediaReader for MediaReader {
    type Frame = PixelBuffer;

    fn next_video(&mut self) -> Result<Option<(PixelBuffer, Duration)>> {
        match self {
            MediaReader::AvFoundation(reader) => reader.next_video(),
            // Its decoders autorelease too, on this long-lived thread.
            MediaReader::Matroska(reader) => {
                autoreleasepool(|_| isocast_engine::MediaReader::next_video(reader))
            }
        }
    }

    fn next_audio(&mut self) -> Result<Option<(Vec<f32>, Duration)>> {
        match self {
            MediaReader::AvFoundation(reader) => reader.next_audio(),
            MediaReader::Matroska(reader) => {
                autoreleasepool(|_| isocast_engine::MediaReader::next_audio(reader))
            }
        }
    }
}

impl AvReader {
    fn next_video(&mut self) -> Result<Option<(PixelBuffer, Duration)>> {
        while let Some(sample) = self.next()? {
            let Some(image) = (unsafe { sample.image_buffer() }) else {
                continue;
            };
            let at = numeric_seconds(unsafe { sample.presentation_time_stamp() }).unwrap_or(0.0);
            if at < 0.0
                && let Some(dur) = numeric_seconds(unsafe { sample.duration() })
                && dur > 0.0
                && at + dur <= 0.0
            {
                continue;
            }
            return Ok(Some((
                self.frames.wrap(image)?,
                Duration::from_secs_f64(at.clamp(0.0, MAX_DURATION_SECS)),
            )));
        }
        Ok(None)
    }

    fn next_audio(&mut self) -> Result<Option<(Vec<f32>, Duration)>> {
        while let Some(sample) = self.next()? {
            let Some(mut samples) = interleaved_f32(&sample, 2)? else {
                continue;
            };
            let at = numeric_seconds(unsafe { sample.presentation_time_stamp() }).unwrap_or(0.0);
            if at < 0.0 {
                let drop_frames = ((-at) * f64::from(SAMPLE_RATE)).round();
                let total_frames = samples.len() / 2;
                if !drop_frames.is_finite() || drop_frames >= total_frames as f64 {
                    continue;
                }
                samples.drain(..(drop_frames as usize) * 2);
                if samples.is_empty() {
                    continue;
                }
                return Ok(Some((samples, Duration::ZERO)));
            }
            return Ok(Some((
                samples,
                Duration::from_secs_f64(at.min(MAX_DURATION_SECS)),
            )));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_engine::MediaReader as _;

    /// 80-bit IEEE 754 extended float for 48_000.0 Hz.
    const RATE_48K_EXTENDED: [u8; 10] = [0x40, 0x0e, 0xbb, 0x80, 0, 0, 0, 0, 0, 0];

    fn write_aiff(path: &Path, bits: i16, pcm: &[u8], frames: u32, aifc_codec: Option<&[u8; 4]>) {
        let mut comm = Vec::new();
        comm.extend_from_slice(&2_i16.to_be_bytes());
        comm.extend_from_slice(&frames.to_be_bytes());
        comm.extend_from_slice(&bits.to_be_bytes());
        comm.extend_from_slice(&RATE_48K_EXTENDED);
        if let Some(codec) = aifc_codec {
            comm.extend_from_slice(codec);
            comm.push(0); // empty pstring + pad to even
            comm.push(0);
        }
        let mut ssnd = Vec::with_capacity(8 + pcm.len());
        ssnd.extend_from_slice(&0_u32.to_be_bytes());
        ssnd.extend_from_slice(&0_u32.to_be_bytes());
        ssnd.extend_from_slice(pcm);
        if ssnd.len() % 2 != 0 {
            ssnd.push(0);
        }
        let mut body = Vec::new();
        if aifc_codec.is_some() {
            body.extend_from_slice(b"AIFC");
            body.extend_from_slice(b"FVER");
            body.extend_from_slice(&4_u32.to_be_bytes());
            body.extend_from_slice(&0xa280_5140_u32.to_be_bytes());
        } else {
            body.extend_from_slice(b"AIFF");
        }
        body.extend_from_slice(b"COMM");
        body.extend_from_slice(&(comm.len() as u32).to_be_bytes());
        body.extend_from_slice(&comm);
        body.extend_from_slice(b"SSND");
        body.extend_from_slice(&(ssnd.len() as u32).to_be_bytes());
        body.extend_from_slice(&ssnd);

        let mut file = Vec::with_capacity(8 + body.len());
        file.extend_from_slice(b"FORM");
        file.extend_from_slice(&(body.len() as u32).to_be_bytes());
        file.extend_from_slice(&body);
        std::fs::write(path, file).unwrap();
    }

    fn decode_all(path: &Path) -> Vec<f32> {
        let mut reader = open_media(path, MediaPart::Audio).unwrap();
        let mut all = Vec::new();
        while let Some((chunk, _)) = reader.next_audio().unwrap() {
            all.extend_from_slice(&chunk);
        }
        all
    }

    #[test]
    fn big_endian_aiff_and_aifc_decode_to_native_float_levels() {
        let dir = std::env::temp_dir().join(format!("isocast-media-be-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let frames = 4_800_u32; // 100 ms at 48 kHz
        let amp = 0.25_f64; // -12.04 dBFS

        // 24-bit big-endian signed int AIFF (same format as /System/Library/Sounds/*.aiff).
        let mut pcm24 = Vec::with_capacity(frames as usize * 6);
        let mut pcm16 = Vec::with_capacity(frames as usize * 4);
        let mut pcmf32 = Vec::with_capacity(frames as usize * 8);
        for i in 0..frames {
            let t = f64::from(i) / 48_000.0;
            let s = amp * (2.0 * std::f64::consts::PI * 440.0 * t).sin();
            for _ in 0..2 {
                let i24 = (s * 8_388_607.0).round() as i32;
                let b24 = i24.to_be_bytes();
                pcm24.extend_from_slice(&b24[1..4]);
                let i16 = (s * 32_767.0).round() as i16;
                pcm16.extend_from_slice(&i16.to_be_bytes());
                pcmf32.extend_from_slice(&(s as f32).to_be_bytes());
            }
        }

        let cases = [
            ("s24be.aiff", 24_i16, pcm24.as_slice(), None),
            ("s16be.aiff", 16_i16, pcm16.as_slice(), None),
            ("f32be.aifc", 32_i16, pcmf32.as_slice(), Some(b"fl32")),
        ];
        for (name, bits, pcm, codec) in cases {
            let path = dir.join(name);
            write_aiff(&path, bits, pcm, frames, codec);
            let samples = decode_all(&path);
            let _ = std::fs::remove_file(&path);
            assert!(
                samples.len() >= (frames as usize) * 2 - 16,
                "{name}: too few decoded samples ({})",
                samples.len()
            );
            assert!(
                samples.iter().all(|s| s.is_finite()),
                "{name}: non-finite sample decoded"
            );
            let peak = samples.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
            assert!(
                (peak - amp as f32).abs() < 0.02,
                "{name}: expected peak near {amp}, got {peak}"
            );
        }
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn matroska_lacing_rejects_overflow_and_handles_edge_counts() {
        use crate::matroska::laced;
        // count == 1 yields exactly one frame for every lacing mode.
        for mode in 1..=3 {
            assert_eq!(
                laced(&[0, 0xaa, 0xbb], mode).unwrap(),
                vec![&[0xaa, 0xbb][..]]
            );
        }
        // Fixed-size lacing requires an exact multiple.
        assert!(laced(&[1, 1, 2, 3], 2).is_err());
        assert_eq!(
            laced(&[1, 1, 2, 3, 4], 2).unwrap(),
            vec![&[1, 2][..], &[3, 4][..]]
        );
        // 31 explicit EBML sizes summing to exactly 2^64 (wraps to 0 unchecked).
        let push_vint8 = |out: &mut Vec<u8>, raw: u64| {
            let mut bytes = raw.to_be_bytes();
            bytes[0] = 0x01;
            out.extend_from_slice(&bytes);
        };
        let bias = (1u64 << 55) - 1;
        let mut crafted = vec![31u8]; // count = 32
        push_vint8(&mut crafted, (1u64 << 56) - 1);
        for i in 0..30 {
            let delta = match i {
                16 => 0u64,
                29 => 31u64,
                _ => 1u64 << 55,
            };
            push_vint8(&mut crafted, bias + delta);
        }
        assert!(laced(&crafted, 3).is_err());
        // Negative running size in EBML lacing is rejected.
        assert!(laced(&[2, 0x81, 0x80, 0xff], 3).is_err());
    }

    #[test]
    fn matroska_and_media_reject_non_regular_files_without_blocking() {
        let dir = std::env::temp_dir().join(format!("isocast-media-fifo-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        assert!(!crate::matroska::sniff(&dir));
        assert!(media_info(&dir).is_err());
        let fifo = dir.join("pipe.webm");
        let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: valid NUL-terminated path inside our temp directory.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert!(!crate::matroska::sniff(&fifo));
        assert!(media_info(&fifo).is_err());
        assert!(open_media(&fifo, MediaPart::Video).is_err());
        let _ = std::fs::remove_file(&fifo);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn webm_and_vp8_bounds_and_transform_helpers() {
        use crate::webm::{AAC_SBR_RATES, AacConfig, choose_duration, delay_frames, opus_samples};
        assert_eq!(opus_samples(&[]), None);
        assert_eq!(opus_samples(&[0x03]), None); // code 3 missing count byte
        assert_eq!(opus_samples(&[0x03, 0x00]), None); // 0 frames
        assert_eq!(opus_samples(&[(3 << 3) | 3, 63]), None); // 63 * 60 ms > 120 ms
        assert_eq!(opus_samples(&[0xf8, 0xff, 0xfe]), Some(960)); // 20 ms
        assert_eq!(delay_frames(u64::MAX, 48_000), 480_000);
        assert_eq!(choose_duration(Some(50_000_000), 0), 50_000_000);
        assert_eq!(
            choose_duration(Some(1_050_000_000), 1_000_000_000),
            1_000_000_000
        );
        assert_eq!(
            choose_duration(Some(1_200_000_000), 1_000_000_000),
            1_200_000_000
        );
        // Explicit SBR (aot=5), core 24 kHz (idx 6), ch=1, ext rate idx=15 -> 0 Hz, core aot=2.
        // Bits: 00101 0110 0001 1111 000000000000000000000000 00010 00
        let asc = [0b0010_1011, 0b0000_1111, 0b1000_0000, 0, 0, 0b0000_1000];
        let parsed = AacConfig::parse(&asc).unwrap();
        assert_eq!(parsed.sbr_rate, Some(0));
        assert!(!AAC_SBR_RATES.contains(&parsed.sbr_rate.unwrap()));

        // Oversized 16383x16383 VP8 keyframe is refused before libvpx allocates.
        let mut vp8 = isocast_vp8::Decoder::new(1).unwrap();
        let huge = [0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0xff, 0x3f, 0xff, 0x3f];
        assert!(vp8.decode(&huge).is_err());

        // 90-degree rotated 1920x1080 normalises to 1080x1920 at origin (0, 0).
        let size = CGSize::new(1920.0, 1080.0);
        let rot90 = CGAffineTransform {
            a: 0.0,
            b: 1.0,
            c: -1.0,
            d: 0.0,
            tx: 0.0,
            ty: 0.0,
        };
        let (dims, norm) = display_transform(size, rot90).unwrap();
        assert_eq!(dims, (1080, 1920));
        assert_eq!((norm.tx, norm.ty), (1080.0, 0.0));
        let shift = CGAffineTransform {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            tx: 12.0,
            ty: 4.0,
        };
        assert!(display_transform(size, shift).is_none());

        let invalid = CMTime {
            value: 10,
            timescale: 0,
            flags: CMTimeFlags::empty(),
            epoch: 0,
        };
        assert_eq!(numeric_seconds(invalid), None);
        let ok = unsafe { CMTime::new(3, 2) };
        assert_eq!(numeric_seconds(ok), Some(1.5));
    }
}
