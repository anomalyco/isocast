//! Text drawn into pictures, for text sources: shaped and rasterised with
//! cosmic-text, with an optional background, shadow and outline under it.

use std::f32::consts::TAU;
use std::io::Read;
use std::path::Path;
use std::sync::Mutex;

use cosmic_text::{
    Align, Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Style, SwashCache, SwashContent,
    Weight, Wrap,
};
use isocast_protocol::{Color, MAX_PICTURE_DIMENSION, MAX_TEXT_CHARS, TextAlign, TextSource};

use crate::picture::Picture;

/// Largest text file read into memory: enough UTF-8 bytes for MAX_TEXT_CHARS
/// four-byte scalar values plus one extra scalar to detect truncation.
const MAX_TEXT_FILE_BYTES: usize = MAX_TEXT_CHARS * 4 + 4;

/// Render pictures larger than 4M pixels in horizontal strips so an 8192x8192
/// picture needs ~64 MB of scratch float pixels instead of 1 GB, with identical
/// per-pixel math.
const STRIP_THRESHOLD_PIXELS: u64 = 4_194_304;
const STRIP_HEIGHT: u32 = 512;

/// Fonts are found once (it takes a moment) and kept.
static FONTS: Mutex<Option<(FontSystem, SwashCache)>> = Mutex::new(None);

/// A rendered text picture and any non-fatal warning (truncation, wrapping or
/// clipping to stay within the 8,192 px picture limit).
pub(crate) struct Rendered {
    pub(crate) picture: Picture,
    pub(crate) warning: Option<String>,
}

/// Truncate `text` to at most [`MAX_TEXT_CHARS`] Unicode scalar values.
/// Returns the kept prefix and, when truncated, the original character count.
pub(crate) fn truncate_text(text: &str) -> (&str, Option<usize>) {
    if text.len() <= MAX_TEXT_CHARS {
        return (text, None);
    }
    let mut chars = text.char_indices();
    if let Some((cut, _)) = chars.nth(MAX_TEXT_CHARS) {
        let total = MAX_TEXT_CHARS + 1 + chars.count();
        (&text[..cut], Some(total))
    } else {
        (text, None)
    }
}

/// Read at most [`MAX_TEXT_FILE_BYTES`] from a text file so a giant file cannot
/// exhaust memory. Returns the text and whether bytes past the cap were ignored.
pub(crate) fn read_file_bounded(path: &Path) -> std::io::Result<(String, bool)> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "text path is not a regular file",
        ));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "text path is not a regular file",
        ));
    }
    let mut buf = Vec::new();
    file.take((MAX_TEXT_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)?;
    let truncated = buf.len() > MAX_TEXT_FILE_BYTES;
    if truncated {
        buf.truncate(MAX_TEXT_FILE_BYTES);
    }
    // Trim a partial trailing UTF-8 sequence when the byte cap fell mid-codepoint.
    let valid_len = match std::str::from_utf8(&buf) {
        Ok(_) => buf.len(),
        Err(err) if truncated && err.error_len().is_none() => err.valid_up_to(),
        Err(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "stream did not contain valid UTF-8",
            ));
        }
    };
    buf.truncate(valid_len);
    let text = String::from_utf8(buf).expect("validated UTF-8 above");
    Ok((text, truncated))
}

/// The size [`render`] draws `text` at, as `settings` say: their fixed
/// size, or the text's own (wrapped at `wrap_width` if they give one),
/// capped at [`MAX_PICTURE_DIMENSION`] pixels a side.
pub(crate) fn size(settings: &TextSource, text: &str) -> (u32, u32) {
    if let Some((fw, fh)) = settings.width.zip(settings.height) {
        return (
            fw.clamp(1, MAX_PICTURE_DIMENSION),
            fh.clamp(1, MAX_PICTURE_DIMENSION),
        );
    }
    let mut fonts = FONTS.lock().unwrap_or_else(|err| err.into_inner());
    let (font_system, _) = fonts.get_or_insert_with(fonts_found);
    let shaped = shape(font_system, settings, text);
    (shaped.width, shaped.height)
}

/// The narrowest picture `text` fits in as `settings` say (wrapped at
/// every space): its widest word and the room around it, capped at
/// [`MAX_PICTURE_DIMENSION`].
pub(crate) fn least_width(settings: &TextSource, text: &str) -> u32 {
    let (text, _) = truncate_text(text);
    let mut fonts = FONTS.lock().unwrap_or_else(|err| err.into_inner());
    let (font_system, _) = fonts.get_or_insert_with(fonts_found);
    let mut buffer = buffer(font_system, settings, text, Some((1.0, Wrap::Word)));
    buffer.shape_until_scroll(font_system, false);
    let widest = buffer
        .layout_runs()
        .fold(0.0f32, |widest, run| widest.max(run.line_w));
    ((widest.ceil() + surround(settings).0).max(1.0) as u32).min(MAX_PICTURE_DIMENSION)
}

fn sanitized_bounds(settings: &TextSource) -> (f32, f32, f32, f32, f32) {
    let outline = settings.outline.as_ref().map_or(0.0, |o| {
        if o.width.is_finite() {
            o.width.clamp(0.0, 100.0)
        } else {
            0.0
        }
    });
    let (shadow_x, shadow_y) = settings.shadow.as_ref().map_or((0.0, 0.0), |s| {
        (
            if s.x.is_finite() {
                s.x.clamp(-1000.0, 1000.0)
            } else {
                0.0
            },
            if s.y.is_finite() {
                s.y.clamp(-1000.0, 1000.0)
            } else {
                0.0
            },
        )
    });
    let padding = settings.padding.min(2048) as f32;
    let margin = padding + outline.ceil();
    (outline, shadow_x, shadow_y, padding, margin)
}

/// The room `settings` keep around their text, across and down: padding
/// and outline on every side, and the shadow's offset on one.
pub(crate) fn surround(settings: &TextSource) -> (f32, f32) {
    let (_, shadow_x, shadow_y, _, margin) = sanitized_bounds(settings);
    (
        2.0 * margin + shadow_x.abs().ceil(),
        2.0 * margin + shadow_y.abs().ceil(),
    )
}

fn fonts_found() -> (FontSystem, SwashCache) {
    let mut font_system = FontSystem::new();
    #[cfg(target_os = "macos")]
    font_system.db_mut().set_sans_serif_family("Helvetica Neue");
    #[cfg(not(target_os = "macos"))]
    install_text_fonts(font_system.db_mut());
    (font_system, SwashCache::new())
}

#[cfg(not(target_os = "macos"))]
fn install_text_fonts(db: &mut cosmic_text::fontdb::Database) {
    use cosmic_text::fontdb::{Database, Language, Source};
    use std::sync::Arc;

    // A private lookup name keeps a different system copy of Mona Sans from
    // taking precedence over our faces. The font files themselves are unmodified.
    const BUNDLED: &str = "Isocast bundled sans";
    let mut bundled = Database::new();
    let files: &[&[u8]] = &[
        include_bytes!("../../../assets/fonts/MonaSans-Light.ttf"),
        include_bytes!("../../../assets/fonts/MonaSans-Regular.ttf"),
        include_bytes!("../../../assets/fonts/MonaSans-Medium.ttf"),
        include_bytes!("../../../assets/fonts/MonaSans-SemiBold.ttf"),
    ];
    for &bytes in files {
        bundled.load_font_source(Source::Binary(Arc::new(bytes)));
    }
    for mut face in bundled.faces().cloned() {
        face.families = vec![(BUNDLED.into(), Language::English_UnitedStates)];
        db.push_face_info(face);
    }
    db.set_sans_serif_family(BUNDLED);
}

#[cfg(not(target_os = "macos"))]
fn resolve_family<'a>(db: &cosmic_text::fontdb::Database, attrs: Attrs<'a>) -> Attrs<'a> {
    use cosmic_text::fontdb::Query;
    use cosmic_text::skrifa::{FontRef, MetadataProvider, Tag};

    let face = db
        .query(&Query {
            families: &[attrs.family, Family::SansSerif],
            weight: attrs.weight,
            style: attrs.style,
            stretch: attrs.stretch,
        })
        .and_then(|id| db.face(id))
        .expect("bundled sans faces registered");
    let family = if face
        .families
        .iter()
        .any(|(name, _)| name == db.family_name(&attrs.family))
    {
        attrs.family
    } else {
        Family::SansSerif
    };
    // cosmic-text skips a static family entirely if it lacks the requested
    // weight. Use the nearest face (e.g. Mona SemiBold for a 700 title),
    // but keep intermediate weights when the selected face has a weight axis.
    let weight = if family != Family::SansSerif && face.weight != attrs.weight {
        db.with_face_data(face.id, |bytes, index| {
            let axis = FontRef::from_index(bytes, index)
                .ok()?
                .axes()
                .get_by_tag(Tag::new(b"wght"))?;
            (axis.min_value()..=axis.max_value())
                .contains(&f32::from(attrs.weight.0))
                .then_some(attrs.weight)
        })
        .flatten()
        .unwrap_or(face.weight)
    } else {
        face.weight
    };
    attrs.family(family).weight(weight)
}

/// Text shaped for drawing, and the picture's size.
struct Shaped {
    buffer: Buffer,
    text_width: f32,
    margin: f32,
    shadow_x: f32,
    shadow_y: f32,
    fixed: Option<(u32, u32)>,
    wrapped_to_cap: bool,
    width: u32,
    height: u32,
    warning: Option<String>,
}

/// `text` drawn as `settings` say, at their fixed size or its own, capped at
/// [`MAX_PICTURE_DIMENSION`] px per side.
#[cfg(test)]
pub(crate) fn render(settings: &TextSource, text: &str) -> Picture {
    render_checked(settings, text).picture
}

/// Like [`render`], also returning any warning when the text had to be
/// truncated, wrapped or clipped to fit within the limits.
pub(crate) fn render_checked(settings: &TextSource, text: &str) -> Rendered {
    let mut fonts = FONTS.lock().unwrap_or_else(|err| err.into_inner());
    let (font_system, cache) = fonts.get_or_insert_with(fonts_found);
    let Shaped {
        mut buffer,
        text_width,
        margin,
        shadow_x,
        shadow_y,
        fixed,
        wrapped_to_cap,
        width,
        height,
        warning,
    } = shape(font_system, settings, text);
    // Align lines against the widest one, or across a fixed size's width
    // inside its padding (text wider than that keeps overflowing right).
    if settings.wrap_width.is_none() && !wrapped_to_cap && settings.align != TextAlign::Left {
        let surround_x = 2.0 * margin + shadow_x.abs().ceil();
        let inner = fixed.map_or(0.0, |_| width as f32 - surround_x);
        let align_width = text_width
            .ceil()
            .max(inner)
            .min((MAX_PICTURE_DIMENSION as f32 - surround_x).max(1.0));
        buffer.set_size(Some(align_width), None);
        buffer.shape_until_scroll(font_system, false);
    }
    let origin = (margin + (-shadow_x).max(0.0), margin + (-shadow_y).max(0.0));
    let bg = settings.background.as_ref().and_then(Color::rgba);
    let picture = if u64::from(width) * u64::from(height) <= STRIP_THRESHOLD_PIXELS {
        let mut canvas = Canvas::new(width, height, 0);
        if let Some(color) = bg {
            canvas.fill(color);
        }
        draw_text(&mut canvas, &buffer, font_system, cache, settings, origin);
        drop(fonts);
        canvas.into_picture()
    } else {
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        let mut canvas = Canvas::new(width, STRIP_HEIGHT.min(height), 0);
        let mut strip_y = 0u32;
        while strip_y < height {
            let strip_h = STRIP_HEIGHT.min(height - strip_y);
            canvas.reset(strip_h, strip_y as i32, bg);
            draw_text(&mut canvas, &buffer, font_system, cache, settings, origin);
            canvas.append_rgba(&mut rgba);
            strip_y += strip_h;
        }
        drop(fonts);
        Picture {
            width,
            height,
            rgba,
        }
    };
    Rendered { picture, warning }
}

/// A buffer with `text` set as `settings` say, wrapped at their
/// `wrap_width` or as `wrap` says, not yet shaped.
fn buffer(
    font_system: &mut FontSystem,
    settings: &TextSource,
    text: &str,
    wrap: Option<(f32, Wrap)>,
) -> Buffer {
    let size = if settings.size.is_finite() {
        settings.size.clamp(1.0, 1000.0)
    } else {
        72.0
    };
    let line_height = if settings.line_height.is_finite() {
        settings.line_height.clamp(0.5, 3.0)
    } else {
        1.2
    };
    let metrics = Metrics::new(size, size * line_height);
    let mut buffer = Buffer::new(font_system, metrics);
    let attrs = Attrs::new()
        .family(Family::Name(&settings.font))
        .weight(Weight(settings.weight))
        .style(if settings.italic {
            Style::Italic
        } else {
            Style::Normal
        });
    #[cfg(not(target_os = "macos"))]
    let attrs = resolve_family(font_system.db(), attrs);
    let align = match settings.align {
        TextAlign::Left => Align::Left,
        TextAlign::Center => Align::Center,
        TextAlign::Right => Align::Right,
    };
    let (_, shadow_x, _, _, margin) = sanitized_bounds(settings);
    let max_inner_w = (MAX_PICTURE_DIMENSION as f32 - 2.0 * margin - shadow_x.abs().ceil())
        .floor()
        .max(1.0);
    let wrap = wrap.or(settings
        .wrap_width
        .map(|width| ((width as f32).min(max_inner_w), Wrap::WordOrGlyph)));
    match wrap {
        Some((width, wrap)) => {
            buffer.set_wrap(wrap);
            buffer.set_size(Some(width), None);
        }
        None => buffer.set_wrap(Wrap::None),
    }
    buffer.set_text(text, &attrs, Shaping::Advanced, Some(align));
    buffer
}

fn combine_warnings(first: Option<String>, second: Option<String>) -> Option<String> {
    match (first, second) {
        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
        (a, b) => a.or(b),
    }
}

/// `text` shaped as `settings` say, and the size of its picture.
fn shape(font_system: &mut FontSystem, settings: &TextSource, text: &str) -> Shaped {
    let (text, truncated_chars) = truncate_text(text);
    let trunc_warning = truncated_chars.map(|total| {
        format!(
            "text was {total} characters, over the {MAX_TEXT_CHARS} character limit; truncated for \
             drawing"
        )
    });
    let (_, shadow_x, shadow_y, _, margin) = sanitized_bounds(settings);
    let surround_x = 2.0 * margin + shadow_x.abs().ceil();
    let surround_y = 2.0 * margin + shadow_y.abs().ceil();
    let max_inner_w = (MAX_PICTURE_DIMENSION as f32 - surround_x).floor().max(1.0);

    let mut buffer = buffer(font_system, settings, text, None);
    buffer.shape_until_scroll(font_system, false);
    let measure = |buffer: &Buffer| {
        buffer.layout_runs().fold((0.0f32, 0.0f32), |(w, h), run| {
            (w.max(run.line_w), h.max(run.line_top + run.line_height))
        })
    };
    let (mut text_width, text_height) = measure(&buffer);
    let mut wrap_clamped = false;
    if let Some(width) = settings.wrap_width {
        if width as f32 > max_inner_w {
            wrap_clamped = true;
            text_width = max_inner_w;
        } else {
            text_width = width as f32;
        }
    }

    let natural_w = (text_width.ceil() + surround_x).max(1.0);
    let natural_h = (text_height.ceil() + surround_y).max(1.0);
    let max_f = MAX_PICTURE_DIMENSION as f32;
    let fixed = settings.width.zip(settings.height);
    let mut wrapped_to_cap = false;
    let (width, height, dim_warning) = match fixed {
        Some((fw, fh)) => {
            let w = fw.clamp(1, MAX_PICTURE_DIMENSION);
            let h = fh.clamp(1, MAX_PICTURE_DIMENSION);
            let warn = (fw > MAX_PICTURE_DIMENSION || fh > MAX_PICTURE_DIMENSION).then(|| {
                format!("text size {fw}×{fh} px exceeds the 8,192 px limit; clamped to {w}×{h} px")
            });
            (w, h, warn)
        }
        None if natural_w <= max_f && natural_h <= max_f && !wrap_clamped => {
            (natural_w as u32, natural_h as u32, None)
        }
        None if natural_w > max_f && settings.wrap_width.is_none() => {
            let orig_w = natural_w.min(u32::MAX as f32) as u32;
            let orig_h = natural_h.min(u32::MAX as f32) as u32;
            buffer.set_wrap(Wrap::WordOrGlyph);
            buffer.set_size(Some(max_inner_w), None);
            buffer.shape_until_scroll(font_system, false);
            let (wrapped_w, wrapped_h) = measure(&buffer);
            text_width = wrapped_w;
            wrapped_to_cap = true;
            let inner_w = if settings.align == TextAlign::Left {
                wrapped_w.ceil()
            } else {
                max_inner_w
            };
            let w = (inner_w + surround_x).clamp(1.0, max_f) as u32;
            let new_h = (wrapped_h.ceil() + surround_y).max(1.0);
            let clipped_h = new_h > max_f;
            let h = new_h.min(max_f) as u32;
            let action = if clipped_h {
                "wrapped and clipped"
            } else {
                "wrapped"
            };
            (
                w,
                h,
                Some(format!(
                    "text was {orig_w}×{orig_h} px, over the 8,192 px limit; {action} to {w}×{h} \
                     px — set width and height or wrap_width on the source"
                )),
            )
        }
        None => {
            let orig_w = settings
                .wrap_width
                .filter(|_| wrap_clamped)
                .map_or(natural_w, |w| w as f32 + surround_x)
                .min(u32::MAX as f32) as u32;
            let orig_h = natural_h.min(u32::MAX as f32) as u32;
            let w = natural_w.min(max_f) as u32;
            let h = natural_h.min(max_f) as u32;
            (
                w,
                h,
                Some(format!(
                    "text was {orig_w}×{orig_h} px, over the 8,192 px limit; clipped to {w}×{h} \
                     px — set width and height or wrap_width on the source"
                )),
            )
        }
    };

    Shaped {
        buffer,
        text_width,
        margin,
        shadow_x,
        shadow_y,
        fixed,
        wrapped_to_cap,
        width,
        height,
        warning: combine_warnings(trunc_warning, dim_warning),
    }
}

/// Draw `buffer`'s text (shaped as `settings` say) on `canvas` at
/// `origin`, with its shadow and outline under it.
fn draw_text(
    canvas: &mut Canvas,
    buffer: &Buffer,
    font_system: &mut FontSystem,
    cache: &mut SwashCache,
    settings: &TextSource,
    origin: (f32, f32),
) {
    let font_size = if settings.size.is_finite() {
        settings.size.clamp(1.0, 1000.0)
    } else {
        72.0
    };
    let font_pad = font_size * 2.0;
    let strip_top = canvas.y_offset as f32;
    let strip_bottom = (canvas.y_offset + canvas.height as i32) as f32;
    let mut draw = |canvas: &mut Canvas, offset: (f32, f32), color: [f32; 4], silhouette: bool| {
        for run in buffer.layout_runs() {
            let top = offset.1 + run.line_top;
            if top > strip_bottom + font_pad {
                break;
            }
            if top + run.line_height < strip_top - font_pad {
                continue;
            }
            for glyph in run.glyphs {
                let physical = glyph.physical((offset.0, offset.1 + run.line_y), 1.0);
                if let Some(image) = cache.get_image(font_system, physical.cache_key) {
                    let x = physical.x + image.placement.left;
                    let y = physical.y - image.placement.top;
                    canvas.glyph(image, x, y, color, silhouette);
                }
            }
        }
    };
    let (outline_width, shadow_x, shadow_y, _, _) = sanitized_bounds(settings);
    if let Some(shadow) = &settings.shadow {
        let color = shadow.color.rgba().unwrap_or_default();
        draw(
            canvas,
            (origin.0 + shadow_x, origin.1 + shadow_y),
            color,
            true,
        );
    }
    if let Some(stroke) = settings.outline.as_ref().filter(|_| outline_width > 0.0) {
        // The text drawn around a circle (two rings for thick outlines).
        let color = stroke.color.rgba().unwrap_or_default();
        for radius in [outline_width, outline_width / 2.0] {
            let steps = (radius * 4.0).clamp(8.0, 32.0) as usize;
            for step in 0..steps {
                let angle = TAU * step as f32 / steps as f32;
                let offset = (
                    origin.0 + radius * angle.cos(),
                    origin.1 + radius * angle.sin(),
                );
                draw(canvas, offset, color, true);
            }
        }
    }
    let color = settings.color.rgba().unwrap_or([1.0; 4]);
    draw(canvas, origin, color, false);
}

/// Premultiplied RGBA pixels being drawn on (full image or one horizontal strip).
struct Canvas {
    width: u32,
    height: u32,
    y_offset: i32,
    pixels: Vec<[f32; 4]>,
}

impl Canvas {
    fn new(width: u32, height: u32, y_offset: i32) -> Self {
        Self {
            width,
            height,
            y_offset,
            pixels: vec![[0.0; 4]; (width * height) as usize],
        }
    }

    fn fill(&mut self, [r, g, b, a]: [f32; 4]) {
        self.pixels.fill([r * a, g * a, b * a, a]);
    }

    fn reset(&mut self, height: u32, y_offset: i32, bg: Option<[f32; 4]>) {
        self.height = height;
        self.y_offset = y_offset;
        let fill = bg.map_or([0.0; 4], |[r, g, b, a]| [r * a, g * a, b * a, a]);
        self.pixels.clear();
        self.pixels.resize((self.width * height) as usize, fill);
    }

    /// Draw a glyph image with its top left at (`x`, `y`), in `color`
    /// (straight alpha) for masks (and colour-glyph silhouettes such as
    /// shadows/outlines) or its own colours for colour glyphs.
    fn glyph(
        &mut self,
        image: &cosmic_text::SwashImage,
        x: i32,
        y: i32,
        color: [f32; 4],
        silhouette: bool,
    ) {
        if color[3] <= 0.0 {
            return;
        }
        let (w, h) = (image.placement.width as i32, image.placement.height as i32);
        let local_y = y - self.y_offset;
        if local_y + h <= 0 || local_y >= self.height as i32 || x + w <= 0 || x >= self.width as i32
        {
            return;
        }
        for row in 0..h {
            let ty = local_y + row;
            if ty < 0 || ty >= self.height as i32 {
                continue;
            }
            for col in 0..w {
                let tx = x + col;
                if tx < 0 || tx >= self.width as i32 {
                    continue;
                }
                let i = (row * w + col) as usize;
                let source = match image.content {
                    SwashContent::Mask => {
                        let a = f32::from(image.data[i]) / 255.0 * color[3];
                        [color[0] * a, color[1] * a, color[2] * a, a]
                    }
                    SwashContent::SubpixelMask => {
                        let a = f32::from(image.data[i * 3 + 1]) / 255.0 * color[3];
                        [color[0] * a, color[1] * a, color[2] * a, a]
                    }
                    SwashContent::Color => {
                        let p = &image.data[i * 4..i * 4 + 4];
                        let a = f32::from(p[3]) / 255.0 * color[3];
                        if silhouette {
                            [color[0] * a, color[1] * a, color[2] * a, a]
                        } else {
                            let c = |v: u8| f32::from(v) / 255.0 * a;
                            [c(p[0]), c(p[1]), c(p[2]), a]
                        }
                    }
                };
                if source[3] == 0.0 {
                    continue;
                }
                let pixel = &mut self.pixels[(ty as u32 * self.width + tx as u32) as usize];
                for (d, s) in pixel.iter_mut().zip(source) {
                    *d = s + *d * (1.0 - source[3]);
                }
            }
        }
    }

    fn append_rgba(&self, rgba: &mut Vec<u8>) {
        for &[r, g, b, a] in &self.pixels {
            let straight = |v: f32| {
                if a > 0.0 {
                    ((v / a).clamp(0.0, 1.0) * 255.0).round() as u8
                } else {
                    0
                }
            };
            rgba.extend([
                straight(r),
                straight(g),
                straight(b),
                (a.clamp(0.0, 1.0) * 255.0).round() as u8,
            ]);
        }
    }

    /// Straight-alpha RGBA bytes.
    fn into_picture(self) -> Picture {
        let mut rgba = Vec::with_capacity(self.pixels.len() * 4);
        let (width, height) = (self.width, self.height);
        self.append_rgba(&mut rgba);
        Picture {
            width,
            height,
            rgba,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(size: f32) -> TextSource {
        serde_json::from_str(&format!(r#"{{"text":"hi","size":{size}}}"#)).unwrap()
    }

    #[test]
    fn oversized_wide_and_tall_text_is_capped_visible_and_warns() {
        let s = settings(40.0);
        // Wide single line (~34,000 px unwrapped): wraps to <= 8192 px, visible pixels, warns.
        let wide = "So the plan for tonight is to finish the build, then answer chat. ".repeat(35);
        let rendered = render_checked(&s, &wide);
        assert!(rendered.picture.width <= MAX_PICTURE_DIMENSION);
        assert!(rendered.picture.height <= MAX_PICTURE_DIMENSION);
        assert!(
            rendered.picture.height > 80,
            "expected wrapped multiple lines, got {}x{}",
            rendered.picture.width,
            rendered.picture.height
        );
        assert!(
            rendered
                .picture
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[3] > 0),
            "wrapped text must not be blank"
        );
        let warn = rendered.warning.expect("expected warning on wrapped text");
        assert!(warn.contains("8,192"), "{warn}");
        assert!(warn.contains("width"), "{warn}");

        // Tall 700-line text (~33,600 px tall): clipped to <= 8192 px, visible pixels, warns.
        let tall: String = (0..700)
            .map(|i| format!("viewer{i}: hello there\n"))
            .collect();
        let rendered = render_checked(&s, &tall);
        assert!(rendered.picture.width <= MAX_PICTURE_DIMENSION);
        assert_eq!(rendered.picture.height, MAX_PICTURE_DIMENSION);
        assert!(
            rendered
                .picture
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[3] > 0)
        );
        let warn = rendered.warning.expect("expected warning on tall text");
        assert!(warn.contains("8,192"), "{warn}");

        // 1 MB string: truncated before shaping, bounded dimensions, warns.
        let huge = "W".repeat(1_000_000);
        let rendered = render_checked(&settings(72.0), &huge);
        assert!(rendered.picture.width <= MAX_PICTURE_DIMENSION);
        assert!(rendered.picture.height <= MAX_PICTURE_DIMENSION);
        assert!(
            rendered
                .picture
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[3] > 0)
        );
        let warn = rendered.warning.expect("expected warning on 1 MB text");
        assert!(warn.contains("truncated"), "{warn}");
    }

    #[test]
    fn normal_text_has_no_warning_and_matches_exact_dimensions() {
        let s = settings(48.0);
        let rendered = render_checked(&s, "Hello world");
        assert!(rendered.warning.is_none());
        assert_eq!(
            (rendered.picture.width, rendered.picture.height),
            size(&s, "Hello world")
        );
        assert!(rendered.picture.width < 1000 && rendered.picture.height < 200);
    }

    #[test]
    fn fixed_size_clamps_and_read_file_bounded_rejects_non_regular_files() {
        let mut s = settings(48.0);
        s.width = Some(0);
        s.height = Some(MAX_PICTURE_DIMENSION + 500);
        assert_eq!(size(&s, "ignored"), (1, MAX_PICTURE_DIMENSION));

        let dir = tempfile::tempdir().unwrap();
        assert!(read_file_bounded(dir.path()).is_err());
        #[cfg(unix)]
        assert!(read_file_bounded(Path::new("/dev/null")).is_err());

        let file = dir.path().join("ok.txt");
        std::fs::write(&file, "hello").unwrap();
        assert_eq!(
            read_file_bounded(&file).unwrap(),
            ("hello".to_string(), false)
        );

        // Right-aligned text wrapped to the 8,192 px cap keeps the full
        // alignment width instead of clipping glyphs off the right edge.
        let mut right = settings(40.0);
        right.align = TextAlign::Right;
        let wide = "word ".repeat(600);
        let (w, _) = size(&right, &wide);
        assert_eq!(w, MAX_PICTURE_DIMENSION);
    }
}

#[cfg(all(test, not(target_os = "macos")))]
#[test]
fn missing_text_families_shape_with_the_bundled_faces() {
    use cosmic_text::fontdb::Database;

    // Put an unrelated installed face first. A platform-dependent last-resort
    // match must not win, even when Mona lacks the exact weight requested.
    let mut db = Database::new();
    db.load_font_data(include_bytes!("../../../assets/fonts/HubotSans-Medium.ttf").to_vec());
    install_text_fonts(&mut db);
    let mut fs = FontSystem::new_with_locale_and_db("en-US".into(), db);
    let mut settings: TextSource = serde_json::from_str(r#"{"text":"Starting soon"}"#).unwrap();
    for (family, weight, expected) in [
        (settings.font.clone(), 400, "MonaSans-Regular"),
        ("Arial".into(), 600, "MonaSans-SemiBold"),
        ("Unknown".into(), 700, "MonaSans-SemiBold"),
        ("Unknown".into(), 100, "MonaSans-Light"),
        ("Hubot Sans".into(), 700, "HubotSans-Medium"),
    ] {
        settings.font = family;
        settings.weight = weight;
        let shaped = shape(&mut fs, &settings, "Starting soon");
        let mut glyphs = shaped
            .buffer
            .layout_runs()
            .flat_map(|run| run.glyphs)
            .peekable();
        assert!(glyphs.peek().is_some());
        for glyph in glyphs {
            assert_eq!(
                fs.db().face(glyph.font_id).unwrap().post_script_name,
                expected
            );
        }
    }
}
