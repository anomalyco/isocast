//! Snapshots: one frame of a video source or a scene, drawn by the GPU as a
//! PNG.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use isocast_protocol::{Filter, FilterKind, Scene, Setup, SourceKind};

use crate::Platform;
use crate::compiled::{NodeIds, compile};
use crate::content::{Contents, Sizer};
use crate::data::DataStore;
use crate::draw_list::DrawList;
use crate::filter::{Filters, MaskKey};
use crate::gpu::{FrameImporter, Gpu, GpuFrame};
use crate::layout::{Layouter, settings_size};
use crate::look;
use crate::render::{Affine, Layer, Renderer, read_png};
use crate::source::{self, Timeline};

/// How long to wait for a device's first frame. iPhone screens can take a
/// few seconds.
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(8);
/// How long to keep a device open after its first frame, so a camera's
/// exposure settles; the newest frame is used.
const SETTLE: Duration = Duration::from_millis(500);

/// The GPU, a renderer for PNGs, and the platform's frame importer, set up
/// once and reused.
pub struct Graphics<P: Platform> {
    gpu: Gpu,
    renderer: Renderer,
    importer: P::Importer,
    filters: Filters,
    /// For the time moving filters are drawn at.
    clock: P,
}

impl<P: Platform> Graphics<P> {
    pub fn new(platform: &P) -> Result<Self> {
        let gpu = Gpu::for_platform(platform)?;
        let renderer = Renderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm);
        let importer = platform.frame_importer(&gpu)?;
        let filters = Filters::new(&gpu, renderer.format(), false);
        Ok(Self {
            gpu,
            renderer,
            importer,
            filters,
            clock: platform.clone(),
        })
    }

    /// Whether its GPU device was lost: a cached `Graphics` cannot recover,
    /// so open a new one (which shares a fresh device).
    pub fn is_lost(&self) -> bool {
        self.gpu.is_lost()
    }

    /// Draw `frame` of source `id` as a PNG, through its `filters`, scaled
    /// down to at most `max_width` pixels wide. Returns the PNG and its
    /// size.
    pub fn png(
        &mut self,
        id: &str,
        frame: &P::Frame,
        filters: &[Filter],
        max_width: Option<u32>,
    ) -> Result<(Vec<u8>, u32, u32)> {
        let frame = self.importer.import(frame)?;
        // A source alone shows unmasked by other sources (#115).
        self.filters.use_masks(false);
        let frame = self.filters.apply(
            &self.gpu,
            &self.renderer,
            id,
            frame,
            filters,
            self.clock.now(),
        );
        let (width, height) = fit(frame.width, frame.height, max_width);
        let layer = Layer::full(&frame, width, height);
        let result = self.renderer.png(&self.gpu, &[layer], width, height);
        drop(frame);
        self.filters.reset_snapshot_state();
        self.filters.retain_assets(filters.iter());
        self.filters
            .retain_shader_state(|_| false, |file| has_enabled_shader(filters.iter(), file));
        Ok((result?, width, height))
    }

    /// Draw `setup`'s `scene` on a canvas-sized picture from its sources'
    /// `frames` (by source id, through their filters), scaled down to at
    /// most `max_width` pixels wide, as the program draws it (laid out with
    /// the pictures' sizes, the same compiled draw list, content drawn with
    /// `data`'s values). Items without a frame draw only their style.
    /// Returns the PNG and its size.
    pub fn scene_png(
        &mut self,
        setup: &Setup,
        scene: &Scene,
        frames: &[(String, P::Frame)],
        max_width: Option<u32>,
        data: &DataStore,
    ) -> Result<(Vec<u8>, u32, u32)> {
        let imported = self.import(frames)?;
        let result = {
            let mut drawing = self.drawing();
            drawing
                .scene(setup, scene, &imported, max_width, data)
                .and_then(|(encoder, target)| {
                    let png = read_png(drawing.gpu, encoder, &target)?;
                    Ok((png, target.width(), target.height()))
                })
        };
        self.prune_filters_for_setup(setup);
        result
    }

    /// What a viewer would trip over in `setup`'s `scene`, drawn from
    /// `frames` like [`Self::scene_png`]; nothing when it is fine. Without
    /// `draw`, only what can be told without drawing it.
    pub fn look(
        &mut self,
        setup: &Setup,
        scene: &Scene,
        frames: &[(String, P::Frame)],
        data: &DataStore,
        draw: bool,
    ) -> Result<Vec<look::Finding>> {
        let imported = self.import(frames)?;
        let result = look::look(&mut self.drawing(), setup, scene, &imported, data, draw);
        self.prune_filters_for_setup(setup);
        result
    }

    fn prune_filters_for_setup(&mut self, setup: &Setup) {
        self.filters.reset_snapshot_state();
        let all = || {
            setup
                .sources
                .iter()
                .flat_map(|source| source.filters.iter())
                .chain(setup.scenes.iter().flat_map(|scene| scene.filters.iter()))
        };
        self.filters.retain_assets(all());
        self.filters
            .retain_shader_state(|_| false, |file| has_enabled_shader(all(), file));
    }

    fn import(&mut self, frames: &[(String, P::Frame)]) -> Result<Vec<(String, GpuFrame)>> {
        frames
            .iter()
            .map(|(id, frame)| Ok((id.clone(), self.importer.import(frame)?)))
            .collect()
    }

    fn drawing(&mut self) -> Drawing<'_> {
        Drawing {
            now: self.clock.now(),
            gpu: &self.gpu,
            renderer: &self.renderer,
            filters: &mut self.filters,
        }
    }
}

/// What draws a scene, whatever the platform.
pub(crate) struct Drawing<'a> {
    pub(crate) gpu: &'a Gpu,
    pub(crate) renderer: &'a Renderer,
    pub(crate) filters: &'a mut Filters,
    pub(crate) now: crate::Time,
}

impl Drawing<'_> {
    /// `scene` drawn from `imported`, scaled down to at most `max_width`
    /// pixels wide, ready to be read back.
    pub(crate) fn scene(
        &mut self,
        setup: &Setup,
        scene: &Scene,
        imported: &[(String, GpuFrame)],
        max_width: Option<u32>,
        data: &DataStore,
    ) -> Result<(wgpu::CommandEncoder, wgpu::Texture)> {
        let canvas = (setup.canvas.width, setup.canvas.height);
        let (width, height) = fit(canvas.0, canvas.1, max_width);
        let scale = width as f32 / canvas.0 as f32;
        let filters_of = |id: &str| setup.source(id).map_or(&[][..], |s| &s.filters[..]);
        let size_of = |id: &str| picture_size(setup, imported, id);
        let mut ids = NodeIds::default();
        let mut scenes = setup.scenes.clone();
        let mut contents = Contents::default();
        contents.begin();
        Layouter::default().resolve(
            &mut scenes,
            canvas,
            &size_of,
            &mut Sizer::new(&mut contents, data),
            &mut ids,
            &mut Vec::new(),
        );
        let compiled = Arc::new(compile(
            scenes.into(),
            canvas,
            &mut ids,
            // Filter a full canvas before scaling the final picture.
            (!scene.filters.iter().any(|f| f.enabled)).then_some((
                &scene.id,
                Affine::scale(scale),
                (width, height),
            )),
            &setup.keyframes,
            &mut |item| contents.picture(item, data),
        ));
        let index = compiled
            .scene_index(Some(&scene.id))
            .with_context(|| format!("no scene {:?} in the setup", scene.id))?;
        // Animations as they are when the scene comes on air (each at the
        // start of its clock).
        let start = crate::Time::from_nanos(0);
        let mut list = DrawList::new(self.gpu, self.renderer, compiled.clone(), start);
        // Through their filters, what masks others (#115) before what it
        // masks; scenes that mask are drawn from the pictures before them.
        self.filters.reset_shader_frames();
        self.filters.use_masks(false);
        self.filters.use_masks(true);
        self.filters.adopt_scenes(&compiled.scenes, None);
        let ids: Vec<&str> = imported.iter().map(|(id, _)| id.as_str()).collect();
        let masking: Vec<&str> = ids
            .iter()
            .flat_map(|id| setup.masks_of(id))
            .filter_map(|mask| match mask {
                isocast_protocol::MaskRef::Source(id) => Some(id),
                isocast_protocol::MaskRef::Scene(_) => None,
            })
            .collect();
        let now = self.now;
        let mut drawn_mask_scenes: Vec<usize> = Vec::new();
        for id in mask_order(setup, &ids) {
            let Some((_, frame)) = imported.iter().find(|(source, _)| *source == id) else {
                continue;
            };
            for mask in setup.masks_of(id) {
                let isocast_protocol::MaskRef::Scene(scene) = mask else {
                    continue;
                };
                let Some(at) = compiled.scene_index(Some(scene)) else {
                    continue;
                };
                if drawn_mask_scenes.contains(&at) {
                    continue;
                }
                drawn_mask_scenes.push(at);
                list.animate(at, start, start, start);
                let mut encoder = self.gpu.device.create_command_encoder(&Default::default());
                list.upload(&mut encoder);
                let canvas = list.encode_canvas(
                    self.gpu,
                    self.renderer,
                    &mut encoder,
                    at,
                    self.filters,
                    now,
                );
                self.gpu.queue.submit([encoder.finish()]);
                if let Some(canvas) = canvas {
                    let key = MaskKey::Scene(scene.to_string());
                    self.filters.set_mask(
                        self.gpu,
                        self.renderer,
                        key,
                        &canvas,
                        Some((setup.canvas.width, setup.canvas.height)),
                        None,
                    );
                }
            }
            let frame = self.filters.apply(
                self.gpu,
                self.renderer,
                id,
                frame.clone(),
                filters_of(id),
                now,
            );
            if masking.contains(&id) {
                let key = MaskKey::Source(id.to_string());
                self.filters
                    .set_mask(self.gpu, self.renderer, key, &frame, None, None);
            }
            if let Some(source) = compiled.source_index(id) {
                let group = self.renderer.frame_group(self.gpu, &frame);
                list.set_picture(source, Some((&frame, group)));
            }
        }
        list.animate(index, start, start, start);
        let target = self.renderer.png_target(self.gpu, width, height)?;
        let view = target.create_view(&Default::default());
        let mut encoder = self.gpu.device.create_command_encoder(&Default::default());
        list.upload(&mut encoder);
        list.encode(
            self.gpu,
            self.renderer,
            &mut encoder,
            index,
            &view,
            self.filters,
            now,
        );
        self.filters.use_masks(false);
        self.filters.reset_shader_frames();
        Ok((encoder, target))
    }
}

fn has_enabled_shader<'a>(mut filters: impl Iterator<Item = &'a Filter>, file: &str) -> bool {
    filters.any(|f| f.enabled && matches!(&f.kind, FilterKind::Shader(s) if s.file == file))
}

/// The size of source `id`'s picture after its filters: its frame's, or what
/// its settings say. Layout uses it as the program does.
pub(crate) fn picture_size(
    setup: &Setup,
    imported: &[(String, GpuFrame)],
    id: &str,
) -> Option<(u32, u32)> {
    let source = setup.source(id)?;
    imported
        .iter()
        .find(|(source, _)| source == id)
        .map(|(_, frame)| (frame.width, frame.height))
        .or_else(|| settings_size(&source.kind, (setup.canvas.width, setup.canvas.height)))
        .map(|size| crate::filter::output_size(&source.filters, size))
}

/// `ids` in an order where what a source's masks show comes before it.
fn mask_order<'a>(setup: &'a Setup, ids: &[&'a str]) -> Vec<&'a str> {
    fn visit<'a>(
        setup: &'a Setup,
        ids: &[&'a str],
        id: &'a str,
        out: &mut Vec<&'a str>,
        depth: u32,
    ) {
        if out.contains(&id) || depth > isocast_protocol::MAX_MASK_DEPTH {
            return;
        }
        for need in setup.mask_needs(&[id]) {
            if ids.contains(&need) {
                visit(setup, ids, need, out, depth + 1);
            }
        }
        out.push(id);
    }
    let mut out = Vec::new();
    for &id in ids {
        visit(setup, ids, id, &mut out, 0);
    }
    out
}

/// `width`×`height` scaled down to at most `max_width` wide.
pub(crate) fn fit(width: u32, height: u32, max_width: Option<u32>) -> (u32, u32) {
    match max_width {
        Some(max) if max < width => {
            let scaled =
                (u64::from(height) * u64::from(max) + u64::from(width) / 2) / u64::from(width);
            (max.max(1), (scaled as u32).max(1))
        }
        _ => (width, height),
    }
}

/// Take a frame of each of the setup's video sources `ids` at once, ignoring
/// any source that fails to open or deliver a frame (so one broken source
/// never prevents rendering a contact sheet of the working ones).
pub fn take_frames_best_effort<P: Platform>(
    platform: &P,
    setup: &Setup,
    ids: &[String],
    data: &Arc<DataStore>,
) -> Vec<(String, P::Frame)> {
    take_frames_best_effort_with_notes(platform, setup, ids, data).0
}

/// Frames gathered by [`take_frames_best_effort_with_notes`] alongside
/// `(source_id, reason)` pairs for omitted video sources.
pub type BestEffortFrames<F> = (Vec<(String, F)>, Vec<(String, String)>);

/// Like [`take_frames_best_effort`], also returning `(source_id, reason)` for
/// every video source that could not deliver a frame (permission not asked,
/// capture failed, missing file, or timed out). Audio-only sources are skipped
/// silently.
pub fn take_frames_best_effort_with_notes<P: Platform>(
    platform: &P,
    setup: &Setup,
    ids: &[String],
    data: &Arc<DataStore>,
) -> BestEffortFrames<P::Frame> {
    std::thread::scope(|scope| {
        let threads: Vec<_> = ids
            .iter()
            .map(|id| {
                scope.spawn(move || (id.clone(), take_frame_optional(platform, setup, id, data)))
            })
            .collect();
        let mut frames = Vec::new();
        let mut skipped = Vec::new();
        for t in threads {
            match t.join() {
                Ok((id, Ok(Some(frame)))) => frames.push((id, frame)),
                Ok((_, Ok(None))) => {}
                Ok((id, Err(err))) => skipped.push((id, format!("{err:#}"))),
                Err(_) => skipped.push(("unknown".into(), "snapshot worker panicked".into())),
            }
        }
        (frames, skipped)
    })
}

/// Maximum scenes included in a single contact sheet; excess scenes are listed
/// by name in `ContactSheet.notes`.
pub const MAX_CONTACT_SHEET_SCENES: usize = 16;
/// Maximum height of a single contact sheet tile, in pixels (prevents tall
/// canvases like 360×8192 from producing huge tiles).
pub const MAX_CONTACT_SHEET_TILE_HEIGHT: u32 = 540;
/// Maximum width of a single contact sheet tile, in pixels.
pub const MAX_CONTACT_SHEET_TILE_WIDTH: u32 = 960;
/// Maximum total pixels in a composed contact sheet (16 MP = 64 MiB RGBA).
pub const MAX_CONTACT_SHEET_PIXELS: u64 = 16_000_000;

const SHEET_PAD: u32 = 12;
const SHEET_GAP: u32 = 12;
const SHEET_BORDER: u32 = 1;
const SHEET_LABEL_H: u32 = 34;

fn sheet_grid(count: usize) -> (u32, u32) {
    let cols: u32 = match count {
        0 | 1 => 1,
        2..=4 => 2,
        5..=9 => 3,
        _ => 4,
    };
    let rows = (count.max(1) as u32).div_ceil(cols);
    (cols, rows)
}

fn sheet_dimensions(cols: u32, rows: u32, tile_w: u32, tile_h: u32) -> (u32, u32) {
    let cell_w = tile_w.saturating_add(2 * SHEET_BORDER);
    let cell_h = SHEET_LABEL_H
        .saturating_add(tile_h)
        .saturating_add(2 * SHEET_BORDER);
    let sheet_w = SHEET_PAD * 2
        + cols.saturating_mul(cell_w)
        + cols.saturating_sub(1).saturating_mul(SHEET_GAP);
    let sheet_h = SHEET_PAD * 2
        + rows.saturating_mul(cell_h)
        + rows.saturating_sub(1).saturating_mul(SHEET_GAP);
    (sheet_w, sheet_h)
}

/// Choose the `max_width` to render each tile of a `canvas_w`×`canvas_h` scene
/// so every tile fits inside both the width and height bounds AND the final
/// `tile_count`-tile contact sheet stays within [`MAX_CONTACT_SHEET_PIXELS`].
pub fn contact_sheet_tile_max_width(canvas_w: u32, canvas_h: u32, tile_count: usize) -> u32 {
    let cw = canvas_w.max(1);
    let ch = canvas_h.max(1);
    let base_w: u32 = match tile_count {
        0 | 1 => MAX_CONTACT_SHEET_TILE_WIDTH,
        2..=4 => 640,
        5..=9 => 480,
        _ => 360,
    };
    // Cap width so the scaled height also respects `MAX_CONTACT_SHEET_TILE_HEIGHT`.
    let w_for_h =
        ((u64::from(cw) * u64::from(MAX_CONTACT_SHEET_TILE_HEIGHT)) / u64::from(ch)).max(1) as u32;
    let mut max_w = base_w.min(cw).min(w_for_h).max(1);

    let (cols, rows) = sheet_grid(tile_count);
    loop {
        let (tw, th) = fit(cw, ch, Some(max_w));
        let (sw, sh) = sheet_dimensions(cols, rows, tw, th);
        let pixels = u64::from(sw).saturating_mul(u64::from(sh));
        if pixels <= MAX_CONTACT_SHEET_PIXELS || max_w <= 16 {
            return max_w;
        }
        let scale = (MAX_CONTACT_SHEET_PIXELS as f64 / pixels as f64).sqrt() * 0.95;
        let next = ((f64::from(max_w) * scale).floor() as u32).max(16);
        max_w = if next >= max_w { max_w - 1 } else { next };
    }
}

/// Arrange labelled scene PNGs `(label, on_air, png_bytes)` into one grid
/// contact sheet PNG, downscaling tiles if needed so the composed sheet never
/// exceeds [`MAX_CONTACT_SHEET_PIXELS`]. Returns `(png_bytes, width, height)`.
pub fn compose_contact_sheet(tiles: &[(String, bool, Vec<u8>)]) -> Result<(Vec<u8>, u32, u32)> {
    use image::imageops::FilterType;
    use image::{ImageFormat, Rgba, RgbaImage};
    use isocast_protocol::{Color, TextAlign, TextSource};

    if tiles.is_empty() {
        bail!("contact sheet needs at least one scene tile");
    }
    let mut decoded: Vec<(&str, bool, RgbaImage)> = Vec::with_capacity(tiles.len());
    for (label, on_air, bytes) in tiles {
        let mut img = image::load_from_memory_with_format(bytes, ImageFormat::Png)
            .with_context(|| format!("could not decode scene PNG for {label:?}"))?
            .to_rgba8();
        if img.width() > MAX_CONTACT_SHEET_TILE_WIDTH
            || img.height() > MAX_CONTACT_SHEET_TILE_HEIGHT
        {
            let sx = f64::from(MAX_CONTACT_SHEET_TILE_WIDTH) / f64::from(img.width().max(1));
            let sy = f64::from(MAX_CONTACT_SHEET_TILE_HEIGHT) / f64::from(img.height().max(1));
            let s = sx.min(sy).min(1.0);
            let nw = ((f64::from(img.width()) * s).round() as u32).max(1);
            let nh = ((f64::from(img.height()) * s).round() as u32).max(1);
            img = image::imageops::resize(&img, nw, nh, FilterType::Triangle);
        }
        decoded.push((label.as_str(), *on_air, img));
    }
    let (cols, rows) = sheet_grid(decoded.len());
    const PAD: u32 = SHEET_PAD;
    const GAP: u32 = SHEET_GAP;
    const BORDER: u32 = SHEET_BORDER;
    const LABEL_H: u32 = SHEET_LABEL_H;

    // Enforce total contact sheet pixel budget before allocating the sheet buffer.
    let mut tile_w = decoded.iter().map(|(_, _, i)| i.width()).max().unwrap_or(1);
    let mut tile_h = decoded
        .iter()
        .map(|(_, _, i)| i.height())
        .max()
        .unwrap_or(1);
    let (mut sheet_w, mut sheet_h) = sheet_dimensions(cols, rows, tile_w, tile_h);
    let total_pixels = u64::from(sheet_w).saturating_mul(u64::from(sheet_h));
    if total_pixels > MAX_CONTACT_SHEET_PIXELS {
        let scale = (MAX_CONTACT_SHEET_PIXELS as f64 / total_pixels as f64).sqrt() * 0.92;
        for (_, _, img) in &mut decoded {
            let nw = ((f64::from(img.width()) * scale).floor() as u32).max(1);
            let nh = ((f64::from(img.height()) * scale).floor() as u32).max(1);
            *img = image::imageops::resize(img, nw, nh, FilterType::Triangle);
        }
        tile_w = decoded.iter().map(|(_, _, i)| i.width()).max().unwrap_or(1);
        tile_h = decoded
            .iter()
            .map(|(_, _, i)| i.height())
            .max()
            .unwrap_or(1);
        (sheet_w, sheet_h) = sheet_dimensions(cols, rows, tile_w, tile_h);
    }

    let cell_w = tile_w + 2 * BORDER;
    let cell_h = LABEL_H + tile_h + 2 * BORDER;

    let mut sheet = RgbaImage::from_pixel(sheet_w, sheet_h, Rgba([20, 22, 26, 255]));
    let border_col = Rgba([56, 62, 74, 255]);
    let border_on_air = Rgba([72, 152, 232, 255]);
    let header_bg = Rgba([30, 34, 43, 255]);
    let header_on_air = Rgba([28, 46, 68, 255]);

    for (idx, (label, on_air, img)) in decoded.iter().enumerate() {
        let col = (idx as u32) % cols;
        let row = (idx as u32) / cols;
        let cx = PAD + col * (cell_w + GAP);
        let cy = PAD + row * (cell_h + GAP);

        // Border box.
        let bcol = if *on_air { border_on_air } else { border_col };
        for x in cx..cx + cell_w {
            sheet.put_pixel(x, cy, bcol);
            sheet.put_pixel(x, cy + cell_h - 1, bcol);
        }
        for y in cy..cy + cell_h {
            sheet.put_pixel(cx, y, bcol);
            sheet.put_pixel(cx + cell_w - 1, y, bcol);
        }

        // Label header bar.
        let hbg = if *on_air { header_on_air } else { header_bg };
        for y in cy + BORDER..cy + BORDER + LABEL_H {
            for x in cx + BORDER..cx + BORDER + tile_w {
                sheet.put_pixel(x, y, hbg);
            }
        }

        // Render scene label text into header bar.
        let text_settings = TextSource {
            text: Some((*label).to_string()),
            file: None,
            data: None,
            font: if cfg!(target_os = "macos") {
                "Helvetica Neue".into()
            } else {
                "sans-serif".into()
            },
            size: 16.0,
            weight: 600,
            italic: false,
            color: Color("#f3f5f8".into()),
            outline: None,
            shadow: None,
            background: None,
            align: TextAlign::Left,
            countdown_seconds: None,
            wrap_width: None,
            padding: 0,
            line_height: 1.2,
            width: None,
            height: None,
        };
        let rendered = crate::text::render_checked(&text_settings, label).picture;
        let max_text_w = tile_w.saturating_sub(16);
        let copy_w = rendered.width.min(max_text_w);
        let copy_h = rendered.height.min(LABEL_H.saturating_sub(4));
        let tx = cx + BORDER + 10;
        let ty = cy + BORDER + (LABEL_H.saturating_sub(copy_h)) / 2;
        for y in 0..copy_h {
            for x in 0..copy_w {
                let off = ((y * rendered.width + x) * 4) as usize;
                let sr = rendered.rgba[off];
                let sg = rendered.rgba[off + 1];
                let sb = rendered.rgba[off + 2];
                let sa = rendered.rgba[off + 3];
                if sa == 0 {
                    continue;
                }
                let dst = sheet.get_pixel_mut(tx + x, ty + y);
                let a = u32::from(sa);
                let inv = 255 - a;
                dst[0] = ((u32::from(sr) * a + u32::from(dst[0]) * inv) / 255) as u8;
                dst[1] = ((u32::from(sg) * a + u32::from(dst[1]) * inv) / 255) as u8;
                dst[2] = ((u32::from(sb) * a + u32::from(dst[2]) * inv) / 255) as u8;
                dst[3] = 255;
            }
        }

        // Scene image centered in the tile body.
        let ox = cx + BORDER + (tile_w.saturating_sub(img.width())) / 2;
        let oy = cy + BORDER + LABEL_H + (tile_h.saturating_sub(img.height())) / 2;
        image::imageops::replace(&mut sheet, img, i64::from(ox), i64::from(oy));
    }

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, sheet_w, sheet_h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().context("contact sheet PNG header")?;
        writer
            .write_image_data(sheet.as_raw())
            .context("contact sheet PNG pixels")?;
    }
    Ok((out, sheet_w, sheet_h))
}

/// Take a frame of each of the setup's sources `ids` that has a picture,
/// ignoring audio-only sources (including media files with no video track).
pub fn take_frames<P: Platform>(
    platform: &P,
    setup: &Setup,
    ids: &[String],
    data: &Arc<DataStore>,
) -> Result<Vec<(String, P::Frame)>> {
    std::thread::scope(|scope| {
        let threads: Vec<_> = ids
            .iter()
            .map(|id| {
                scope.spawn(move || {
                    take_frame_optional(platform, setup, id, data)
                        .map(|frame| frame.map(|f| (id.clone(), f)))
                })
            })
            .collect();
        let mut out = Vec::with_capacity(threads.len());
        for thread in threads {
            if let Some(pair) = thread.join().expect("snapshot thread panicked")? {
                out.push(pair);
            }
        }
        Ok(out)
    })
}

/// Open the setup's video source `id` briefly and take one frame of it: a
/// camera's newest after half a second (so its exposure settles), else the
/// first. Text showing a data key shows `data`'s value.
pub fn take_frame<P: Platform>(
    platform: &P,
    setup: &Setup,
    id: &str,
    data: &Arc<DataStore>,
) -> Result<P::Frame> {
    if let Some(frame) = take_frame_optional(platform, setup, id, data)? {
        return Ok(frame);
    }
    let kind = setup.source(id).map_or("audio", |s| s.kind.label());
    bail!("{id:?} is a {kind} source, which has no picture");
}

/// Open source `id` briefly and take one frame if it produces a picture, or
/// `Ok(None)` for audio-only sources (including media files with no video).
fn take_frame_optional<P: Platform>(
    platform: &P,
    setup: &Setup,
    id: &str,
    data: &Arc<DataStore>,
) -> Result<Option<P::Frame>> {
    if let Some(source) = setup.source(id) {
        if !source.kind.has_video() {
            return Ok(None);
        }
        if source.kind.is_disabled() {
            bail!("camera is turned off (set sources[id={id}].enabled = true to turn it on)");
        }
    }
    // Generators start their timeline now.
    let timeline = Arc::new(Timeline::default());
    timeline.set_start(platform.now());
    let budget = source::begin_open(platform, setup, id);
    let opened = source::open(platform, setup, id, &timeline, data, budget)?;
    let Some(video) = &opened.video else {
        return Ok(None);
    };
    let deadline = Instant::now() + FIRST_FRAME_WAIT;
    while !video.slot.has_frame() {
        if let Some(reason) = video.slot.stopped() {
            bail!("the capture stopped: {reason}");
        }
        if Instant::now() >= deadline {
            bail!("no frame arrived within {} s", FIRST_FRAME_WAIT.as_secs());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let camera = setup
        .source(id)
        .is_some_and(|s| matches!(s.kind, SourceKind::Camera(_)));
    if camera {
        std::thread::sleep(SETTLE);
    }
    Ok(Some(video.slot.newest().context("no frame arrived")?))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use anyhow::{Result, bail};
    use isocast_protocol::api::Machine;
    use isocast_protocol::devices::{Devices, PermissionKind, PermissionsReport};
    use isocast_protocol::{Canvas, Setup, SourceKind};

    use super::*;
    use crate::{
        AudioEncoder, AudioRender, AudioSink, BrowserControl, BrowserPage, CameraRequest,
        CaptureFormat, FileWriter, Finished, FramePool, MediaInfo, MediaPart, MediaReader,
        Platform, Probe, ScreenTarget, Time, VideoEncoder, VideoSink, Volume, WriterSpec,
    };

    #[derive(Clone)]
    struct MockPlatform;

    struct MockPool;
    impl FramePool for MockPool {
        type Frame = ();
        fn draw(&mut self, _draw: &mut dyn FnMut(&mut [u8], usize)) -> Result<Option<()>> {
            Ok(Some(()))
        }
        fn take(&mut self) -> Result<Option<()>> {
            Ok(Some(()))
        }
    }

    struct MockMedia;
    impl MediaReader for MockMedia {
        type Frame = ();
        fn next_video(&mut self) -> Result<Option<((), Duration)>> {
            Ok(None)
        }
        fn next_audio(&mut self) -> Result<Option<(Vec<f32>, Duration)>> {
            Ok(None)
        }
    }

    enum Never {}
    impl FileWriter for Never {
        type Frame = ();
        fn start(&mut self, _at: Time) -> Result<()> {
            match *self {}
        }
        fn append_video(&mut self, _frame: &(), _pts: Time) -> Result<bool> {
            match *self {}
        }
        fn append_audio(&mut self, _track: usize, _samples: &[f32], _pts: Time) -> Result<bool> {
            match *self {}
        }
        fn finish(self, _end: Time) -> Result<Finished> {
            match self {}
        }
        fn cancel(self) {
            match self {}
        }
    }
    impl VideoEncoder for Never {
        type Frame = ();
        fn encode(&mut self, _frame: &(), _pts: Time, _keyframe: bool) -> Result<()> {
            match *self {}
        }
        fn receive(&mut self) -> Result<Option<crate::EncodedVideo>> {
            match *self {}
        }
        fn receive_timeout(&mut self, _timeout: Duration) -> Result<Option<crate::EncodedVideo>> {
            match *self {}
        }
        fn dropped(&self) -> u64 {
            match *self {}
        }
        fn set_rate(&mut self, _fps: u32, _bitrate_kbps: u32) -> Result<()> {
            match *self {}
        }
    }
    impl AudioEncoder for Never {
        fn encode(&mut self, _samples: &[f32]) -> Result<Vec<Vec<u8>>> {
            match *self {}
        }
        fn delay(&self) -> u32 {
            match *self {}
        }
    }
    impl FrameImporter for Never {
        type Frame = ();
        fn import(&mut self, _frame: &()) -> Result<GpuFrame> {
            match *self {}
        }
        fn target(&mut self, _frame: &()) -> Result<wgpu::Texture> {
            match *self {}
        }
        fn ycbcr_target(&mut self, _frame: &()) -> Result<(wgpu::Texture, wgpu::Texture)> {
            match *self {}
        }
    }

    impl Platform for MockPlatform {
        type Frame = ();
        type FramePool = MockPool;
        type Writer = Never;
        type Capture = ();
        type Importer = Never;
        type Media = MockMedia;
        type Playback = ();
        type VideoEncoder = Never;
        type AudioEncoder = Never;
        type SharedSurface = ();

        fn now(&self) -> Time {
            static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
            let nanos = ORIGIN.get_or_init(Instant::now).elapsed().as_nanos();
            Time::from_nanos(i64::try_from(nanos).unwrap_or(i64::MAX))
        }
        fn devices(&self) -> Result<Devices> {
            Ok(Devices::default())
        }
        fn permissions(&self) -> Result<PermissionsReport> {
            bail!("mock")
        }
        fn request_permissions(&self, _only: Option<PermissionKind>) -> Result<PermissionsReport> {
            bail!("mock")
        }
        fn open_permission_settings(&self, _permission: PermissionKind) -> Result<String> {
            bail!("mock")
        }
        fn media_info(&self, _path: &Path) -> Result<MediaInfo> {
            Ok(MediaInfo {
                video: None,
                audio: true,
                duration: Duration::from_secs(1),
            })
        }
        fn open_media(&self, _path: &Path, _part: MediaPart) -> Result<MockMedia> {
            Ok(MockMedia)
        }
        fn frame_importer(&self, _gpu: &Gpu) -> Result<Never> {
            bail!("mock")
        }
        fn machine(&self) -> Machine {
            Machine {
                chip: "mock".into(),
                memory_gb: 0.0,
                cores: 1,
                os: "mock".into(),
                hardware_encoders: Vec::new(),
            }
        }
        fn probe(
            &self,
            _id: &str,
            _source: &SourceKind,
            _canvas: &Canvas,
        ) -> Result<Option<Probe>> {
            Ok(None)
        }
        fn volume(&self, _path: &Path) -> Result<Volume> {
            bail!("mock")
        }
        fn frame_pool(&self, _width: u32, _height: u32) -> Result<MockPool> {
            Ok(MockPool)
        }
        fn ycbcr_frame_pool(&self, _width: u32, _height: u32) -> Result<MockPool> {
            Ok(MockPool)
        }
        fn frame_size(&self, _frame: &()) -> (u32, u32) {
            (64, 64)
        }
        fn frame_is_ycbcr(&self, _frame: &()) -> bool {
            false
        }
        fn shared_surface(&self, _gpu: &Gpu, _w: u32, _h: u32) -> Result<((), wgpu::Texture)> {
            bail!("mock")
        }
        fn encode_jpeg(&self, _f: &(), _w: Option<u32>, _q: f32) -> Result<(Vec<u8>, u32, u32)> {
            bail!("mock")
        }
        fn create_writer(&self, _spec: &WriterSpec) -> Result<Never> {
            bail!("mock")
        }
        fn capture_screen(
            &self,
            _t: ScreenTarget<'_>,
            _fps: u32,
            _ten_bit: bool,
            _cursor: bool,
            _sink: VideoSink<()>,
        ) -> Result<((), CaptureFormat)> {
            bail!("mock")
        }
        fn capture_camera(
            &self,
            _d: &str,
            _r: CameraRequest,
            _c: &Canvas,
            _s: VideoSink<()>,
        ) -> Result<((), CaptureFormat)> {
            bail!("mock")
        }
        fn capture_microphone(
            &self,
            _d: &str,
            _ch: Option<&[u32]>,
            _s: AudioSink,
        ) -> Result<((), u32)> {
            bail!("mock")
        }
        fn capture_system_audio(
            &self,
            _ex: &[String],
            _s: AudioSink,
            _own: bool,
        ) -> Result<((), u32)> {
            bail!("mock")
        }
        fn play_audio(&self, _d: &str, _r: AudioRender) -> Result<((), String)> {
            bail!("mock")
        }
        fn capture_browser(
            &self,
            _p: &BrowserPage<'_>,
            _v: VideoSink<()>,
            _a: Option<AudioSink>,
        ) -> Result<((), CaptureFormat, Arc<dyn BrowserControl>)> {
            bail!("mock")
        }
        fn capture_application_audio(&self, _app: &str, _s: AudioSink) -> Result<((), u32)> {
            bail!("mock")
        }
        fn create_video_encoder(&self, _spec: &crate::LiveVideoSpec) -> Result<Never> {
            bail!("mock")
        }
        fn create_audio_encoder(&self, _spec: &crate::LiveAudioSpec) -> Result<Never> {
            bail!("mock")
        }
        fn has_secret(&self, _service: &str, _account: &str) -> Result<bool> {
            bail!("mock")
        }
        fn secret(&self, _service: &str, _account: &str) -> Result<Option<String>> {
            bail!("mock")
        }
        fn set_secret(&self, _service: &str, _account: &str, _secret: &str) -> Result<()> {
            bail!("mock")
        }
        fn delete_secret(&self, _service: &str, _account: &str) -> Result<bool> {
            bail!("mock")
        }
    }

    /// Scene snapshots ignore audio-only media (and audio-only kinds), while
    /// snapshotting an audio-only media source by itself still fails with the
    /// explicit "which has no picture" error.
    #[test]
    fn scene_take_frames_ignores_audio_only_media_while_single_source_errors() {
        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
[canvas]
width = 64
height = 64
fps = 30
[[sources]]
id = "bg"
kind = "color"
color = "#112233"
[[sources]]
id = "music"
kind = "media"
files = ["music.wav"]
[[sources]]
id = "beep"
kind = "tone"
[[scenes]]
id = "main"
items = [
  { source = "bg", rect = { x = 0, y = 0, width = 64, height = 64 } },
  { source = "music", rect = { x = 0, y = 0, width = 64, height = 64 } },
  { source = "beep" },
]
[recording]
folder = "/nonexistent/isocast-snapshot-test"
[recording.program]
encoder = { codec = "h264", quality = 70 }
"##,
        )
        .unwrap();
        let data = Arc::new(DataStore::default());
        let ids = vec!["bg".into(), "music".into(), "beep".into()];
        let frames = take_frames(&MockPlatform, &setup, &ids, &data).unwrap();
        let got: Vec<&str> = frames.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(got, ["bg"]);

        let err = take_frame(&MockPlatform, &setup, "music", &data)
            .unwrap_err()
            .to_string();
        assert_eq!(err, r#""music" is a media source, which has no picture"#);
    }
}

#[cfg(test)]
mod contact_sheet_tests {
    use super::*;

    fn solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let mut raw = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            raw.extend_from_slice(&rgba);
        }
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&raw)
                .unwrap();
        }
        out
    }

    #[test]
    fn contact_sheet_renders_labelled_grid_for_multiple_scenes() {
        let colors = [
            [40, 80, 180, 255],
            [180, 50, 60, 255],
            [40, 150, 80, 255],
            [180, 140, 40, 255],
            [120, 60, 160, 255],
        ];
        let tiles: Vec<(String, bool, Vec<u8>)> = colors
            .iter()
            .enumerate()
            .map(|(i, rgba)| {
                let on_air = i == 0;
                let label = if on_air {
                    format!("Scene {} [ON AIR]", i + 1)
                } else {
                    format!("Scene {}", i + 1)
                };
                (label, on_air, solid_png(320, 180, *rgba))
            })
            .collect();

        let (png_bytes, width, height) = compose_contact_sheet(&tiles).unwrap();
        // 5 tiles -> 3 cols x 2 rows
        assert!(width > 3 * 320);
        assert!(height > 2 * 180);
        let decoded = image::load_from_memory_with_format(&png_bytes, image::ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (width, height));
        // Label header bar should contain bright white text pixels drawn on dark background.
        let mut bright_label_pixels = 0usize;
        for y in 13..47 {
            for x in 13..330 {
                let p = decoded.get_pixel(x, y);
                if p[0] > 180 && p[1] > 180 && p[2] > 180 {
                    bright_label_pixels += 1;
                }
            }
        }
        assert!(
            bright_label_pixels > 40,
            "expected readable label pixels in tile header, found {bright_label_pixels}"
        );
    }

    #[test]
    fn contact_sheet_bounds_tall_canvas_and_many_tiles_under_pixel_budget() {
        // A tall 360×8192 canvas must cap tile width so height stays <= MAX_CONTACT_SHEET_TILE_HEIGHT.
        let max_w = contact_sheet_tile_max_width(360, 8192, 16);
        let (tw, th) = fit(360, 8192, Some(max_w));
        assert!(th <= MAX_CONTACT_SHEET_TILE_HEIGHT, "tile {tw}×{th}");
        assert!(tw <= MAX_CONTACT_SHEET_TILE_WIDTH, "tile {tw}×{th}");

        // Even if huge tiles are passed straight to `compose_contact_sheet`, it
        // downscales them before allocating the sheet so total pixels stay bounded.
        let tall = solid_png(360, 2000, [40, 80, 120, 255]);
        let tiles: Vec<(String, bool, Vec<u8>)> = (0..25)
            .map(|i| (format!("Scene {i}"), i == 0, tall.clone()))
            .collect();
        let (png, sw, sh) = compose_contact_sheet(&tiles).unwrap();
        assert!(!png.is_empty());
        assert!(
            u64::from(sw) * u64::from(sh) <= MAX_CONTACT_SHEET_PIXELS,
            "sheet {sw}×{sh} exceeded pixel budget"
        );
    }
}
