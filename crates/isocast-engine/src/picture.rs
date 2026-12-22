//! Image files decoded to straight-alpha RGBA, for image and slide show
//! sources: PNG, JPEG (turned upright), GIF (every frame of an animation),
//! WebP, BMP, TGA and SVG.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use image::{AnimationDecoder, ImageDecoder, RgbaImage};
use isocast_protocol::MAX_PICTURE_DIMENSION;
use resvg::{tiny_skia, usvg};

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
            let data = std::fs::read(path).with_context(|| shown(&"could not read it"))?;
            let mut options = usvg::Options {
                resources_dir: path.parent().map(Into::into),
                ..Default::default()
            };
            options.fontdb_mut().load_system_fonts();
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
            let file = File::open(path).with_context(|| shown(&"could not open it"))?;
            let decoder = image::codecs::gif::GifDecoder::new(BufReader::new(file))
                .map_err(|e| anyhow::anyhow!(shown(&e)))?;
            let frames = decoder
                .into_frames()
                .collect_frames()
                .map_err(|e| anyhow::anyhow!(shown(&e)))?;
            if frames.is_empty() {
                bail!(shown(&"it has no frames"));
            }
            let mut warning = None;
            let decoded = frames
                .into_iter()
                .map(|frame| {
                    let (numerator, denominator) = frame.delay().numer_denom_ms();
                    // Browsers show very short GIF delays as 100 ms.
                    let ms = (numerator / denominator.max(1)).max(20);
                    let delay = if ms <= 10 { 100 } else { ms };
                    let buf = frame.into_buffer();
                    let (w, h) = (buf.width(), buf.height());
                    let picture = match scale_to_limit(w, h) {
                        Some((nw, nh)) => {
                            warning.get_or_insert_with(|| scale_warning(path, (w, h), (nw, nh)));
                            Picture::from_image(image::imageops::resize(
                                &buf,
                                nw,
                                nh,
                                image::imageops::FilterType::Triangle,
                            ))
                        }
                        None => Picture::from_image(buf),
                    };
                    (picture, Duration::from_millis(delay.into()))
                })
                .collect();
            Ok(Loaded {
                frames: decoded,
                warning,
            })
        }
        _ => {
            let reader = image::ImageReader::open(path)
                .with_context(|| shown(&"could not open it"))?
                .with_guessed_format()
                .with_context(|| shown(&"could not read it"))?;
            let mut decoder = reader
                .into_decoder()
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
}
