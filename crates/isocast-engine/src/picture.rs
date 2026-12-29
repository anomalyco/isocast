//! Image files decoded to straight-alpha RGBA, for image and slide show
//! sources: PNG, JPEG (turned upright), GIF (every frame of an animation),
//! WebP, BMP, TGA and SVG.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use image::{AnimationDecoder, ImageDecoder, ImageFormat, Limits, RgbaImage};
use isocast_protocol::MAX_PICTURE_DIMENSION;
use resvg::{tiny_skia, usvg};

/// Largest single side allowed before decoding and scaling down to
/// [`MAX_PICTURE_DIMENSION`], so wide strips (such as 40,000×100) still load.
const MAX_DECODE_DIMENSION: u32 = 65_536;

/// Largest decoded RGBA8 frame (and decoder allocation budget): 256 MiB,
/// matching an 8,192×8,192 RGBA8 picture (64 MiPixels).
const MAX_DECODE_RGBA_BYTES: u64 = 256 * 1024 * 1024;

/// Largest raster image file accepted before opening a decoder (some decoders,
/// such as JPEG, buffer the full input stream).
const MAX_RASTER_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Largest SVG file read into memory.
const MAX_SVG_BYTES: u64 = 16 * 1024 * 1024;

/// Most frames decoded from one animated GIF.
const MAX_GIF_FRAMES: usize = 512;

/// Total decoded (post-scale) RGBA8 byte budget across all frames of one GIF.
const MAX_GIF_BYTES: u64 = 256 * 1024 * 1024;

/// A picture in straight-alpha RGBA.
#[derive(Clone)]
pub(crate) struct Picture {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: Vec<u8>,
}

/// Decoded image frames and any non-fatal warning (e.g. scaled down to fit
/// within [`MAX_PICTURE_DIMENSION`] px per side).
pub(crate) struct Loaded {
    pub(crate) frames: Vec<(Picture, Duration)>,
    pub(crate) warning: Option<String>,
}

/// If `width`×`height` exceeds [`MAX_PICTURE_DIMENSION`] on either side, return
/// the proportional size that fits within the limit (each side at least 1 px).
pub(crate) fn scale_to_limit(width: u32, height: u32) -> Option<(u32, u32)> {
    let max = MAX_PICTURE_DIMENSION;
    if width <= max && height <= max {
        return None;
    }
    let scale =
        (f64::from(max) / f64::from(width.max(1))).min(f64::from(max) / f64::from(height.max(1)));
    let w = ((f64::from(width) * scale).round() as u32).clamp(1, max);
    let h = ((f64::from(height) * scale).round() as u32).clamp(1, max);
    Some((w, h))
}

fn scale_warning(path: &Path, from: (u32, u32), to: (u32, u32)) -> String {
    format!(
        "image {} was {}×{} px, over the 8,192 px limit; scaled down to {}×{} px",
        path.display(),
        from.0,
        from.1,
        to.0,
        to.1
    )
}

impl Picture {
    fn from_image(image: RgbaImage) -> Self {
        Self {
            width: image.width(),
            height: image.height(),
            rgba: image.into_raw(),
        }
    }

    /// Fitted inside `width`×`height` without changing its shape, centred,
    /// transparent around it.
    pub(crate) fn fit(&self, width: u32, height: u32) -> Picture {
        if (self.width, self.height) == (width, height) {
            return self.clone();
        }
        let scale = (width as f64 / self.width as f64).min(height as f64 / self.height as f64);
        let w = ((self.width as f64 * scale).round() as u32).clamp(1, width);
        let h = ((self.height as f64 * scale).round() as u32).clamp(1, height);
        let source = RgbaImage::from_raw(self.width, self.height, self.rgba.clone())
            .expect("sized to match");
        let resized = image::imageops::resize(&source, w, h, image::imageops::FilterType::Triangle);
        let mut out = RgbaImage::new(width, height);
        image::imageops::overlay(
            &mut out,
            &resized,
            i64::from((width - w) / 2),
            i64::from((height - h) / 2),
        );
        Picture::from_image(out)
    }

    /// `self` faded `t` (0 to 1) of the way to `other`, the same size.
    pub(crate) fn blend(&self, other: &Picture, t: f32) -> Picture {
        let rgba = self
            .rgba
            .iter()
            .zip(&other.rgba)
            .map(|(&a, &b)| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8)
            .collect();
        Picture {
            width: self.width,
            height: self.height,
            rgba,
        }
    }

    /// Copy into a BGRA frame with `stride` bytes per row.
    pub(crate) fn write_bgra(&self, out: &mut [u8], stride: usize) {
        let width = self.width as usize;
        for (y, row) in self.rgba.chunks_exact(width * 4).enumerate() {
            let line = &mut out[y * stride..y * stride + width * 4];
            for (to, from) in line
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(row.as_chunks::<4>().0)
            {
                *to = [from[2], from[1], from[0], from[3]];
            }
        }
    }
}

/// The frames of an image file, each with how long it shows: one for a
/// still image, several for an animated GIF. `size` is the size to draw an
/// SVG at. Images over [`MAX_PICTURE_DIMENSION`] px on either side are scaled
/// down proportionally with a warning.
pub(crate) fn load(path: &Path, size: Option<(u32, u32)>) -> Result<Loaded> {
    let shown = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("svg" | "svgz") => {
            let (file, len) = open_regular(path).with_context(|| shown(&"could not open it"))?;
            let data = read_bounded(file, len, MAX_SVG_BYTES)
                .with_context(|| shown(&"could not read it"))?;
            let default_data = usvg::ImageHrefResolver::default_data_resolver();
            let options = usvg::Options {
                // Keep SVGs self-contained: external `<image>` file hrefs would
                // bypass folder-root checks and could open FIFOs or devices.
                resources_dir: None,
                image_href_resolver: usvg::ImageHrefResolver {
                    resolve_data: Box::new(move |mime, bytes, opts| {
                        if bytes.len() as u64 > MAX_SVG_BYTES {
                            return None;
                        }
                        default_data(mime, bytes, opts)
                    }),
                    resolve_string: Box::new(|_, _| None),
                },
                fontdb: svg_fontdb(),
                ..Default::default()
            };
            let tree =
                usvg::Tree::from_data(&data, &options).map_err(|e| anyhow::anyhow!(shown(&e)))?;
            let natural = tree.size();
            if !natural.width().is_finite()
                || !natural.height().is_finite()
                || natural.width() <= 0.0
                || natural.height() <= 0.0
            {
                bail!(shown(&"it has no size"));
            }
            let (req_w, req_h) = size.unwrap_or((
                natural.width().ceil().min(u32::MAX as f32) as u32,
                natural.height().ceil().min(u32::MAX as f32) as u32,
            ));
            let (req_w, req_h) = (req_w.max(1), req_h.max(1));
            let (width, height, warning) = match scale_to_limit(req_w, req_h) {
                Some((w, h)) => (w, h, Some(scale_warning(path, (req_w, req_h), (w, h)))),
                None => (req_w, req_h, None),
            };
            let mut pixmap =
                tiny_skia::Pixmap::new(width, height).with_context(|| shown(&"it has no size"))?;
            let transform = tiny_skia::Transform::from_scale(
                width as f32 / natural.width(),
                height as f32 / natural.height(),
            );
            resvg::render(&tree, transform, &mut pixmap.as_mut());
            let picture = Picture {
                width: pixmap.width(),
                height: pixmap.height(),
                rgba: pixmap.take_demultiplied(),
            };
            Ok(Loaded {
                frames: vec![(picture, Duration::ZERO)],
                warning,
            })
        }
        Some("gif") => {
            let (file, len) = open_regular(path).with_context(|| shown(&"could not open it"))?;
            check_file_size(path, len, MAX_RASTER_FILE_BYTES)?;
            load_gif(path, file, MAX_GIF_FRAMES, MAX_GIF_BYTES)
        }
        _ => {
            let (file, len) = open_regular(path).with_context(|| shown(&"could not open it"))?;
            check_file_size(path, len, MAX_RASTER_FILE_BYTES)?;
            let mut reader = image::ImageReader::new(BufReader::new(file));
            if let Some(format) = path.extension().and_then(ImageFormat::from_extension) {
                reader.set_format(format);
            }
            reader.limits(decode_limits());
            let reader = reader
                .with_guessed_format()
                .with_context(|| shown(&"could not read it"))?;
            let mut decoder = reader
                .into_decoder()
                .map_err(|e| anyhow::anyhow!(shown(&e)))?;
            let (w, h) = decoder.dimensions();
            check_decode_dimensions(path, w, h)?;
            // `into_decoder()` + `DynamicImage::from_decoder()` skips the
            // output-buffer reservation that `ImageReader::decode()` performs.
            let mut limits = decode_limits();
            if limits.reserve(decoder.total_bytes()).is_err() {
                bail!(shown(&format!(
                    "{w}×{h} px is over the {} MiB decoded limit",
                    MAX_DECODE_RGBA_BYTES / (1024 * 1024)
                )));
            }
            decoder
                .set_limits(limits)
                .map_err(|e| anyhow::anyhow!(shown(&e)))?;
            let orientation = decoder
                .orientation()
                .map_err(|e| anyhow::anyhow!(shown(&e)))?;
            let mut image = image::DynamicImage::from_decoder(decoder)
                .map_err(|e| anyhow::anyhow!(shown(&e)))?;
            image.apply_orientation(orientation);
            let rgba = image.into_rgba8();
            let (orig_w, orig_h) = (rgba.width(), rgba.height());
            let (picture, warning) = match scale_to_limit(orig_w, orig_h) {
                Some((nw, nh)) => (
                    Picture::from_image(image::imageops::resize(
                        &rgba,
                        nw,
                        nh,
                        image::imageops::FilterType::Triangle,
                    )),
                    Some(scale_warning(path, (orig_w, orig_h), (nw, nh))),
                ),
                None => (Picture::from_image(rgba), None),
            };
            Ok(Loaded {
                frames: vec![(picture, Duration::ZERO)],
                warning,
            })
        }
    }
}

fn decode_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_RGBA_BYTES);
    limits
}

fn check_file_size(path: &Path, len: u64, max_bytes: u64) -> Result<()> {
    if len > max_bytes {
        bail!(
            "{}: file is {len} bytes, over the {} MiB limit",
            path.display(),
            max_bytes / (1024 * 1024)
        );
    }
    Ok(())
}

fn check_decode_dimensions(path: &Path, width: u32, height: u32) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("{}: it has no size", path.display());
    }
    if width > MAX_DECODE_DIMENSION || height > MAX_DECODE_DIMENSION {
        bail!(
            "{}: {width}×{height} px exceeds the {MAX_DECODE_DIMENSION} px decode limit",
            path.display()
        );
    }
    let rgba_bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(4));
    if rgba_bytes.is_none_or(|bytes| bytes > MAX_DECODE_RGBA_BYTES) {
        bail!(
            "{}: {width}×{height} px is over the {} MiB decoded limit",
            path.display(),
            MAX_DECODE_RGBA_BYTES / (1024 * 1024)
        );
    }
    Ok(())
}

/// Open a regular file without blocking on Unix FIFOs or reading special files
/// such as `/dev/zero`.
fn open_regular(path: &Path) -> Result<(File, u64)> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        bail!("not a regular file");
    }
    debug_picture_hold();
    Ok((file, metadata.len()))
}

/// Explicit isolated, developer-only fault injection (matching
/// `ISOCAST_DEBUG_SPLIT_STALL_MS`): while the flag file named by
/// `ISOCAST_DEBUG_PICTURE_HOLD` exists, pause regular-file image loads for up
/// to 10 s so tests can hold snapshot workers busy without using a FIFO.
fn debug_picture_hold() {
    const MAX_HOLD: Duration = Duration::from_secs(10);
    const POLL: Duration = Duration::from_millis(20);
    static HOLD: OnceLock<Option<PathBuf>> = OnceLock::new();
    let Some(flag) = HOLD
        .get_or_init(|| {
            isocast_protocol::api::path_env("ISOCAST_SOCKET")?;
            std::env::var_os("ISOCAST_DEBUG_PICTURE_HOLD")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .as_deref()
    else {
        return;
    };
    if !isocast_diagnostics::developer() {
        return;
    }
    let started = Instant::now();
    while flag.exists() && started.elapsed() < MAX_HOLD {
        std::thread::sleep(POLL);
    }
}

fn read_bounded(file: File, len: u64, max_bytes: u64) -> Result<Vec<u8>> {
    if len > max_bytes {
        bail!(
            "file is {len} bytes, over the {} MiB limit",
            max_bytes / (1024 * 1024)
        );
    }
    let mut data = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.take(max_bytes + 1).read_to_end(&mut data)?;
    if data.len() as u64 > max_bytes {
        bail!("file is over the {} MiB limit", max_bytes / (1024 * 1024));
    }
    Ok(data)
}

fn svg_fontdb() -> Arc<usvg::fontdb::Database> {
    static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    Arc::clone(FONTS.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        db.load_system_fonts();
        Arc::new(db)
    }))
}

fn load_gif(path: &Path, file: File, max_frames: usize, max_bytes: u64) -> Result<Loaded> {
    let shown = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let mut decoder = image::codecs::gif::GifDecoder::new(BufReader::new(file))
        .map_err(|e| anyhow::anyhow!(shown(&e)))?;
    let (gif_w, gif_h) = decoder.dimensions();
    check_decode_dimensions(path, gif_w, gif_h)?;
    decoder
        .set_limits(decode_limits())
        .map_err(|e| anyhow::anyhow!(shown(&e)))?;
    let mut warning = None;
    let mut decoded = Vec::new();
    let mut total_bytes = 0u64;
    for frame in decoder.into_frames() {
        let frame = frame.map_err(|e| anyhow::anyhow!(shown(&e)))?;
        if decoded.len() >= max_frames {
            bail!(shown(&format!(
                "GIF has more than the {max_frames}-frame limit"
            )));
        }
        let (numerator, denominator) = frame.delay().numer_denom_ms();
        // Browsers show very short GIF delays as 100 ms.
        let ms = numerator / denominator.max(1);
        let delay = if ms <= 10 { 100 } else { ms.max(20) };
        let buf = frame.into_buffer();
        let (w, h) = (buf.width(), buf.height());
        let (out_w, out_h) = scale_to_limit(w, h).unwrap_or((w, h));
        let frame_bytes = u64::from(out_w)
            .saturating_mul(u64::from(out_h))
            .saturating_mul(4);
        total_bytes = total_bytes.saturating_add(frame_bytes);
        if total_bytes > max_bytes {
            bail!(shown(&format!(
                "GIF exceeds the {} MiB decoded limit",
                max_bytes / (1024 * 1024)
            )));
        }
        let picture = if (out_w, out_h) != (w, h) {
            warning.get_or_insert_with(|| scale_warning(path, (w, h), (out_w, out_h)));
            Picture::from_image(image::imageops::resize(
                &buf,
                out_w,
                out_h,
                image::imageops::FilterType::Triangle,
            ))
        } else {
            Picture::from_image(buf)
        };
        decoded.push((picture, Duration::from_millis(delay.into())));
    }
    if decoded.is_empty() {
        bail!(shown(&"it has no frames"));
    }
    Ok(Loaded {
        frames: decoded,
        warning,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_png_and_svg_are_scaled_down_preserving_shape_with_warning() {
        let dir = tempfile::tempdir().unwrap();
        // 40,000 x 100 PNG -> 8,192 x 20.
        let png_path = dir.path().join("wide.png");
        let wide = RgbaImage::from_pixel(40_000, 100, image::Rgba([255, 0, 0, 255]));
        wide.save(&png_path).unwrap();
        let loaded = load(&png_path, None).unwrap();
        assert_eq!(loaded.frames.len(), 1);
        let pic = &loaded.frames[0].0;
        assert_eq!((pic.width, pic.height), (MAX_PICTURE_DIMENSION, 20));
        let warn = loaded.warning.expect("expected scaling warning");
        assert!(
            warn.contains("40000×100") && warn.contains("8,192"),
            "{warn}"
        );

        // 20,000 x 1,000 SVG -> 8,192 x 410 without allocating a 20,000 px pixmap.
        let svg_path = dir.path().join("wide.svg");
        std::fs::write(
            &svg_path,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="20000" height="1000"><rect width="20000" height="1000" fill="red"/></svg>"#,
        )
        .unwrap();
        let loaded = load(&svg_path, None).unwrap();
        let pic = &loaded.frames[0].0;
        assert_eq!((pic.width, pic.height), (MAX_PICTURE_DIMENSION, 410));
        let warn = loaded.warning.expect("expected SVG scaling warning");
        assert!(
            warn.contains("20000×1000") && warn.contains("8,192"),
            "{warn}"
        );

        // Normal image: unchanged, no warning.
        let normal_path = dir.path().join("ok.png");
        RgbaImage::from_pixel(320, 180, image::Rgba([0, 255, 0, 255]))
            .save(&normal_path)
            .unwrap();
        let loaded = load(&normal_path, None).unwrap();
        assert_eq!(
            (loaded.frames[0].0.width, loaded.frames[0].0.height),
            (320, 180)
        );
        assert!(loaded.warning.is_none());
    }

    fn write_gif(path: &Path, side: u32, delays_ms: &[u32]) {
        let mut bytes = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new_with_speed(&mut bytes, 30);
            for &ms in delays_ms {
                let img = RgbaImage::from_pixel(side, side, image::Rgba([255, 0, 0, 255]));
                let frame =
                    image::Frame::from_parts(img, 0, 0, image::Delay::from_numer_denom_ms(ms, 1));
                enc.encode_frame(frame).unwrap();
            }
        }
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn gif_delays_clamp_short_frames_to_100ms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("delays.gif");
        write_gif(&path, 2, &[0, 10, 20, 50]);
        let loaded = load(&path, None).unwrap();
        let got: Vec<u128> = loaded.frames.iter().map(|(_, d)| d.as_millis()).collect();
        assert_eq!(got, [100, 100, 20, 50]);
    }

    #[test]
    fn rejects_decompression_bombs_and_oversized_gifs_and_svgs() {
        let dir = tempfile::tempdir().unwrap();

        // Luma8 PNG headers whose raw size is under 512 MiB (and for 10k, under
        // 256 MiB) but whose RGBA8 expansion exceeds MAX_DECODE_RGBA_BYTES.
        for side in [10_000_u32, 22_000] {
            let mut bytes = Vec::new();
            {
                let mut enc = png::Encoder::new(&mut bytes, side, side);
                enc.set_color(png::ColorType::Grayscale);
                enc.set_depth(png::BitDepth::Eight);
                let mut writer = enc.write_header().unwrap();
                writer.write_chunk(png::chunk::IDAT, &[]).unwrap();
                drop(writer);
            }
            let path = dir.path().join(format!("bomb-{side}.png"));
            std::fs::write(&path, bytes).unwrap();
            let err = load(&path, None).err().expect("must reject huge Luma8 PNG");
            let msg = format!("{err:#}");
            assert!(msg.contains("decoded limit"), "{side}: {msg}");
        }

        // Valid 1x1 GIF89a with a 20,000 x 20,000 logical screen descriptor
        // (1.6 GB RGBA8) so `GifDecoder::new` reaches `HeaderEnd` without
        // allocating the screen buffer, and `check_decode_dimensions` rejects it.
        let huge_gif = dir.path().join("huge.gif");
        write_gif(&huge_gif, 1, &[20]);
        let mut huge_bytes = std::fs::read(&huge_gif).unwrap();
        assert_eq!(&huge_bytes[..6], b"GIF89a");
        huge_bytes[6..8].copy_from_slice(&20_000_u16.to_le_bytes());
        huge_bytes[8..10].copy_from_slice(&20_000_u16.to_le_bytes());
        std::fs::write(&huge_gif, huge_bytes).unwrap();
        let err = load(&huge_gif, None).err().expect("must reject huge GIF");
        assert!(format!("{err:#}").contains("decoded limit"), "{err:#}");

        // Frame-count cap: MAX_GIF_FRAMES succeeds, MAX_GIF_FRAMES + 1 fails.
        let at_cap = dir.path().join("cap.gif");
        write_gif(&at_cap, 1, &[20; MAX_GIF_FRAMES]);
        assert_eq!(load(&at_cap, None).unwrap().frames.len(), MAX_GIF_FRAMES);

        let over_cap = dir.path().join("over.gif");
        write_gif(&over_cap, 1, &[20; MAX_GIF_FRAMES + 1]);
        let err = load(&over_cap, None)
            .err()
            .expect("must reject GIF over frame cap");
        assert!(format!("{err:#}").contains("frame limit"), "{err:#}");

        // Total decoded-byte cap: 4 frames of 4x4 RGBA8 = 256 bytes.
        let small = dir.path().join("small.gif");
        write_gif(&small, 4, &[20, 20, 20, 20]);
        assert!(load_gif(&small, File::open(&small).unwrap(), MAX_GIF_FRAMES, 256).is_ok());
        let err = load_gif(&small, File::open(&small).unwrap(), MAX_GIF_FRAMES, 200)
            .err()
            .expect("must reject GIF over byte cap");
        assert!(format!("{err:#}").contains("decoded limit"), "{err:#}");

        // SVG file-size cap (sparse file, zero payload allocation).
        let huge_svg = dir.path().join("huge.svg");
        File::create(&huge_svg)
            .unwrap()
            .set_len(MAX_SVG_BYTES + 1)
            .unwrap();
        let err = load(&huge_svg, None).err().expect("must reject huge SVG");
        assert!(format!("{err:#}").contains("limit"), "{err:#}");
    }

    #[test]
    fn svg_blocks_external_images_allows_data_uris_and_caches_fontdb() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.svg");
        std::fs::write(
            &outside,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><rect width="4" height="4" fill="#ff0000"/></svg>"##,
        )
        .unwrap();
        let inner = dir.path().join("inner");
        std::fs::create_dir(&inner).unwrap();
        let ext_svg = inner.join("ext.svg");
        std::fs::write(
            &ext_svg,
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><image href="../outside.svg" width="4" height="4"/><image href="{}" width="4" height="4"/></svg>"#,
                outside.display()
            ),
        )
        .unwrap();
        let loaded = load(&ext_svg, None).unwrap();
        assert!(
            loaded.frames[0].0.rgba.iter().all(|&b| b == 0),
            "external SVG <image> must not be rendered"
        );

        let data_svg = inner.join("data.svg");
        std::fs::write(
            &data_svg,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><image href="data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHdpZHRoPSI0IiBoZWlnaHQ9IjQiPjxyZWN0IHdpZHRoPSI0IiBoZWlnaHQ9IjQiIGZpbGw9IiMwMGZmMDAiLz48L3N2Zz4=" width="4" height="4"/></svg>"#,
        )
        .unwrap();
        let loaded = load(&data_svg, None).unwrap();
        assert_eq!(&loaded.frames[0].0.rgba[..4], &[0, 255, 0, 255]);

        assert!(Arc::ptr_eq(&svg_fontdb(), &svg_fontdb()));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_fifos_and_special_files_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["pipe.svg", "pipe.gif", "pipe.png"] {
            let fifo = dir.path().join(name);
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap()
                    .success()
            );
            let err = load(&fifo, None).err().expect("must reject FIFO");
            assert!(
                format!("{err:#}").contains("not a regular file"),
                "{name}: {err:#}"
            );
        }

        let zero_svg = dir.path().join("zero.svg");
        std::os::unix::fs::symlink("/dev/zero", &zero_svg).unwrap();
        let err = load(&zero_svg, None).err().expect("must reject /dev/zero");
        assert!(format!("{err:#}").contains("not a regular file"), "{err:#}");

        let fifo = dir.path().join("pipe.svg");
        let svg_ref = dir.path().join("ref.svg");
        std::fs::write(
            &svg_ref,
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><image href="/dev/zero" width="4" height="4"/><image href="{}" width="4" height="4"/></svg>"#,
                fifo.display()
            ),
        )
        .unwrap();
        let loaded = load(&svg_ref, None).unwrap();
        assert!(loaded.frames[0].0.rgba.iter().all(|&b| b == 0));
    }
}
