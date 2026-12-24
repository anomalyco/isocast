//! An ISO file's frames on their way to its encoder, when they can't go as
//! captured: run through the source's filters (when the setup asks for
//! `recording.iso.filtered`), or not in 4:2:0 Y'CbCr. Both are drawn into
//! 8-bit (or 10-bit `x420` / P010 when requested and supported) 4:2:0 frames
//! of the file's size on the GPU, or into 8-bit BGRA
//! frames where the platform's encoders take BGRA
//! ([`crate::EncoderFrameFormat::Bgra`]).
//!
//! The macOS H.264 and HEVC path supplies Y'CbCr. Handed BGRA (test patterns,
//! colours, text, images), VideoToolbox converts each frame itself inside
//! its encoder service, and with 16 or more such files at once that
//! conversion deadlocked every file of the recording (S.2 stress,
//! 2026-10-13). Converted here, the encoders get what the program's do.

use std::{borrow::Cow, sync::Arc};

use anyhow::Result;
use isocast_protocol::{Filter, FilterKind, Fit, ScaleFilter};

use super::SourceFilters;
use crate::filter::Filters;
use crate::gpu::{FrameImporter, Gpu, GpuPixels, InFlight, PendingFrame};
use crate::render::{Layer, Renderer};
use crate::ycbcr::ToYCbCr;
use crate::{EncoderFrameFormat, FramePool, Platform, Time};

pub(super) struct IsoFrames<P: Platform> {
    id: String,
    gpu: Gpu,
    importer: P::Importer,
    /// The conversion to Y'CbCr; `None` where the encoders take BGRA,
    /// which is then drawn straight into the writer's frames.
    to_ycbcr: Option<ToYCbCr>,
    /// Whether `pool` holds 10-bit `R16Unorm` / `Rg16Unorm` Y'CbCr frames.
    ten_bit: bool,
    /// Frames of the file's size, handed to its writer. The pool is
    /// bounded, so a stalled encoder drops frames here instead of holding
    /// ever more memory.
    pool: P::FramePool,
    size: (u32, u32),
    scale_filter: ScaleFilter,
    fit: Fit,
    /// Monitor and scaler imports can borrow cached texture wrappers.
    /// Recording stages retain their existing per-import resource leases.
    cache_imports: bool,
    /// Every source's filters (which can change while recording), if the
    /// file records its source filtered.
    source_filters: Option<SourceFilters>,
    /// What filtered or rescaled frames are drawn with, made on first use.
    drawing: Option<Drawing>,
    /// When the engine's clock started (mask animations on `clock`).
    epoch: Time,
    in_flight: InFlight,
}

impl<P: Platform> Drop for IsoFrames<P> {
    fn drop(&mut self) {
        let _ = self.in_flight.drain();
    }
}

/// Filters and, only for Y'CbCr conversion, an intermediate picture.
struct Drawing {
    renderer: Renderer,
    /// Built lazily on the first frame with an enabled filter, so unfiltered
    /// scalers and monitors skip compiling the 13 filter pipelines.
    filters: Option<Filters>,
    last_filters: Option<Arc<[Filter]>>,
    /// The picture and binding the conversion reads. BGRA draws directly
    /// into the writer's frame, with no intermediate allocation.
    picture: Option<(wgpu::Texture, wgpu::BindGroup)>,
}

impl Drawing {
    /// Made for frames of `size`, with what `to_ycbcr` reads its picture
    /// through if there is a conversion.
    fn new(gpu: &Gpu, to_ycbcr: Option<&ToYCbCr>, size: (u32, u32)) -> Result<Self> {
        let renderer = Renderer::new(gpu, wgpu::TextureFormat::Bgra8Unorm);
        let picture = match to_ycbcr {
            Some(to_ycbcr) => {
                let picture = crate::scene::canvas_texture(gpu, renderer.format(), size)?;
                let bound = to_ycbcr.bind(gpu, &picture);
                Some((picture, bound))
            }
            None => None,
        };
        Ok(Drawing {
            renderer,
            filters: None,
            last_filters: None,
            picture,
        })
    }

    fn apply_filters(
        &mut self,
        gpu: &Gpu,
        id: &str,
        epoch: Time,
        frame: crate::gpu::GpuFrame,
        filters: &Arc<[Filter]>,
        at: Time,
    ) -> crate::gpu::GpuFrame {
        let format = self.renderer.format();
        let stage = self.filters.get_or_insert_with(|| {
            let mut stage = Filters::new(gpu, format, true);
            stage.set_epoch(epoch);
            stage
        });
        if self
            .last_filters
            .as_ref()
            .is_none_or(|prev| !Arc::ptr_eq(prev, filters))
        {
            stage.retain_assets(filters.iter());
            stage.retain_shader_state(
                |src| src == id,
                |file| {
                    filters.iter().any(|f| {
                        f.enabled && matches!(&f.kind, FilterKind::Shader(s) if s.file == file)
                    })
                },
            );
            self.last_filters = Some(filters.clone());
        }
        stage.apply(gpu, &self.renderer, id, frame, filters, at)
    }

    fn clear_filters(&mut self) {
        if self.last_filters.take().is_some()
            && let Some(stage) = &mut self.filters
        {
            stage.retain_sources(|_| false, |_, _| false);
            stage.retain_assets(std::iter::empty());
            stage.retain_shader_state(|_| false, |_| false);
        }
    }
}

impl<P: Platform> IsoFrames<P> {
    pub(super) fn device_lost(&self) -> bool {
        self.gpu.is_lost()
    }

    /// Frames of source `id` drawn at `size` with `gpu`, through its
    /// filters if `source_filters` is given. Recording callers retain the
    /// historical `Bilinear` sampling; monitors can choose a downscale filter.
    pub(super) fn new(
        platform: &P,
        gpu: Gpu,
        id: &str,
        size: (u32, u32),
        source_filters: Option<SourceFilters>,
        epoch: Time,
        scale_filter: ScaleFilter,
    ) -> Result<Self> {
        Self::build(
            platform,
            gpu,
            id,
            size,
            source_filters,
            epoch,
            scale_filter,
            false,
        )
    }

    /// Like [`IsoFrames::new`], preferring a 10-bit Y'CbCr pool (`x420` /
    /// P010) for 10-bit encoders and falling back to 8-bit when unsupported.
    pub(super) fn new_ten_bit(
        platform: &P,
        gpu: Gpu,
        id: &str,
        size: (u32, u32),
        source_filters: Option<SourceFilters>,
        epoch: Time,
        scale_filter: ScaleFilter,
    ) -> Result<Self> {
        Self::build(
            platform,
            gpu,
            id,
            size,
            source_filters,
            epoch,
            scale_filter,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        platform: &P,
        gpu: Gpu,
        id: &str,
        size: (u32, u32),
        source_filters: Option<SourceFilters>,
        epoch: Time,
        scale_filter: ScaleFilter,
        want_ten_bit: bool,
    ) -> Result<Self> {
        let importer = platform.frame_importer(&gpu)?;
        let (pool, to_ycbcr, ten_bit) = match platform.encoder_frame_format() {
            EncoderFrameFormat::Ycbcr => {
                let to_ycbcr = ToYCbCr::new(&gpu);
                let pool_10 = if want_ten_bit && gpu.supports_ycbcr_10bit() {
                    match platform.ycbcr_frame_pool_10bit(size.0, size.1) {
                        Ok(pool) => pool,
                        Err(err) => {
                            isocast_diagnostics::diagnostic!(
                                "warn";
                                "{id}: 10-bit Y'CbCr pool unavailable ({}×{}), falling back to 8-bit: {err:#}",
                                size.0,
                                size.1
                            );
                            None
                        }
                    }
                } else {
                    None
                };
                match pool_10 {
                    Some(pool) => {
                        to_ycbcr.warm_10bit(&gpu);
                        (pool, Some(to_ycbcr), true)
                    }
                    None => (
                        platform.ycbcr_frame_pool(size.0, size.1)?,
                        Some(to_ycbcr),
                        false,
                    ),
                }
            }
            EncoderFrameFormat::Bgra => (platform.frame_pool(size.0, size.1)?, None, false),
        };
        Ok(Self {
            id: id.to_string(),
            gpu,
            importer,
            to_ycbcr,
            ten_bit,
            pool,
            size,
            scale_filter,
            fit: Fit::Stretch,
            cache_imports: false,
            source_filters,
            drawing: None,
            epoch,
            in_flight: InFlight::default(),
        })
    }

    pub(super) fn with_cached_imports(mut self) -> Self {
        self.cache_imports = true;
        self
    }

    /// `frame`, taken for `at`, through the source's filters if the file
    /// records them, at the file's size, as 4:2:0 Y'CbCr. `None` if every
    /// frame is still in use downstream.
    pub(super) fn draw(
        &mut self,
        frame: &P::Frame,
        at: Time,
    ) -> Result<Option<PendingFrame<P::Frame>>> {
        if !self.in_flight.available()? {
            return Ok(None);
        }
        let Some(to_ycbcr) = &self.to_ycbcr else {
            let filters = (self.source_filters.as_ref())
                .map(|all| all.lock().get(&self.id).cloned().unwrap_or_default());
            return self.draw_bgra(frame, filters, at);
        };
        let Some(out) = self.pool.take()? else {
            return Ok(None);
        };
        let (luma, chroma, cached_target) = if self.cache_imports
            && let Some((luma, chroma)) = self.importer.ycbcr_target_cached(&out)?
        {
            (luma, chroma, true)
        } else {
            let (luma, chroma) = self.importer.ycbcr_target(&out)?;
            (luma, chroma, false)
        };
        let (imported, cached_input) = if self.cache_imports
            && let Some(imported) = self.importer.import_cached(frame)?
        {
            (imported, true)
        } else {
            (self.importer.import(frame)?, false)
        };
        let active_filters = self
            .source_filters
            .as_ref()
            .and_then(|all| all.lock().get(&self.id).cloned())
            .filter(|list| list.iter().any(|f| f.enabled));
        if active_filters.is_none()
            && let Some(drawing) = &mut self.drawing
        {
            drawing.clear_filters();
        }
        let direct = match &imported.pixels {
            GpuPixels::Rgb(texture)
                if active_filters.is_none() && (imported.width, imported.height) == self.size =>
            {
                Some(to_ycbcr.bind(&self.gpu, texture))
            }
            _ => None,
        };
        let mut encoder = self.gpu.device.create_command_encoder(&Default::default());
        let bound = match direct {
            Some(bound) => bound,
            None => {
                let (gpu, size) = (&self.gpu, self.size);
                let epoch = self.epoch;
                if self.drawing.is_none() {
                    self.drawing = Some(Drawing::new(gpu, Some(to_ycbcr), size)?);
                }
                let drawing = self.drawing.as_mut().expect("initialized above");
                let filtered = match &active_filters {
                    Some(filters) => {
                        drawing.apply_filters(gpu, &self.id, epoch, imported, filters, at)
                    }
                    None => imported,
                };
                let mut layer = Layer::full(&filtered, size.0, size.1);
                layer.scale_filter = self.scale_filter;
                layer.fit = self.fit;
                let (picture, bound) = drawing.picture.as_ref().expect("made with a conversion");
                // Share one command buffer and submission with `to_ycbcr.encode`
                // below (active filters already submitted their own encoder).
                drawing.renderer.encode(
                    gpu,
                    &mut encoder,
                    picture,
                    &[layer],
                    size,
                    wgpu::Color::BLACK,
                );
                bound.clone()
            }
        };
        let view = |texture: &wgpu::Texture| texture.create_view(&Default::default());
        if self.ten_bit {
            to_ycbcr.encode_10bit(
                &self.gpu,
                &mut encoder,
                &bound,
                &view(&luma),
                &view(&chroma),
            );
        } else {
            to_ycbcr.encode(&mut encoder, &bound, &view(&luma), &view(&chroma));
        }
        let done = self.in_flight.submit(&self.gpu, encoder.finish());
        if cached_input || cached_target {
            // Cached imports do not retain their native buffers; keep both
            // alive until the GPU finishes reading `frame` and writing `out`.
            let input = frame.clone();
            let output = out.clone();
            done.then(move |_| drop((input, output)));
        }
        Ok(Some(PendingFrame::new(out, done)))
    }

    /// [`IsoFrames::draw`] where the encoders take BGRA: `frame` as it is
    /// if it needs no filters or scaling, else drawn (through its filters)
    /// straight into one of the writer's BGRA frames. The final draw/scaling
    /// uses one submission; active filters may submit earlier work.
    fn draw_bgra(
        &mut self,
        frame: &P::Frame,
        filters: Option<Arc<[Filter]>>,
        at: Time,
    ) -> Result<Option<PendingFrame<P::Frame>>> {
        let active_filters = filters.filter(|list| list.iter().any(|f| f.enabled));
        if active_filters.is_none()
            && let Some(drawing) = &mut self.drawing
        {
            drawing.clear_filters();
        }
        // The completion below retains the source frame through the GPU read.
        // Reusing the native pooled surface must not reopen its shared handle
        // and rebuild the wgpu texture wrapper on every monitor picture.
        let cached = if self.cache_imports {
            self.importer.import_cached(frame)?
        } else {
            None
        };
        let mut cache_draw = cached.is_some();
        let imported = match cached {
            Some(imported) => imported,
            None => self.importer.import(frame)?,
        };
        if active_filters.is_none()
            && matches!(
                &imported.pixels,
                GpuPixels::Rgb(texture) if texture.format() == wgpu::TextureFormat::Bgra8Unorm
            )
            && (imported.width, imported.height) == self.size
        {
            return Ok(Some(PendingFrame::ready(frame.clone())));
        }
        let Some(out) = self.pool.take()? else {
            return Ok(None);
        };
        let target = match self.importer.target_cached(&out)? {
            Some(target) => target,
            None => {
                cache_draw = false;
                self.importer.target(&out)?
            }
        };
        let (gpu, size) = (&self.gpu, self.size);
        let epoch = self.epoch;
        if self.drawing.is_none() {
            self.drawing = Some(Drawing::new(gpu, None, size)?);
        }
        let drawing = self.drawing.as_mut().expect("initialized above");
        // Fallback imports may carry frame leases, so never retain their
        // bindings. Monitors have no source filters or intermediate pictures.
        drawing
            .renderer
            .cache_pooled_frames(cache_draw && active_filters.is_none());
        let filtered = match &active_filters {
            Some(filters) => drawing.apply_filters(gpu, &self.id, epoch, imported, filters, at),
            None => imported,
        };
        let mut layer = Layer::full(&filtered, size.0, size.1);
        layer.scale_filter = self.scale_filter;
        layer.fit = self.fit;
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        drawing.renderer.encode(
            gpu,
            &mut encoder,
            &target,
            &[layer],
            size,
            wgpu::Color::BLACK,
        );
        let done = self.in_flight.submit(gpu, encoder.finish());
        // Keep both frames alive until the GPU finishes reading and writing.
        let input = frame.clone();
        let output = out.clone();
        done.then(move |_| drop((input, output)));
        Ok(Some(PendingFrame::new(out, done)))
    }

    pub(super) fn drain(&mut self) -> Result<()> {
        self.in_flight.drain()
    }
}

/// For native encoders that require exact-size input. The canvas producer
/// only enqueues its original picture; each file or stream worker scales
/// independently, using the monitor draw's bounded pool and GPU leases.
pub struct ProgramScaler<P: Platform> {
    platform: P,
    size: (u32, u32),
    stage: Option<Box<IsoFrames<P>>>,
}

impl<P: Platform> ProgramScaler<P> {
    pub fn new(platform: P, size: (u32, u32)) -> Self {
        Self {
            platform,
            size,
            stage: None,
        }
    }

    /// Call only on the output worker. No allocation or GPU work for a
    /// matching canvas. `None` is backpressure, never an unfinished frame.
    pub fn prepare<'a>(
        &mut self,
        frame: &'a P::Frame,
        pts: Time,
    ) -> Result<Option<Cow<'a, P::Frame>>> {
        if self.platform.frame_size(frame) == self.size {
            return Ok(Some(Cow::Borrowed(frame)));
        }
        if self.stage.is_none() {
            let mut stage = IsoFrames::new(
                &self.platform,
                Gpu::for_platform(&self.platform)?,
                "program",
                self.size,
                None,
                pts,
                ScaleFilter::Area,
            )?
            .with_cached_imports();
            stage.fit = Fit::Contain;
            self.stage = Some(Box::new(stage));
        }
        let Some(pending) = self
            .stage
            .as_mut()
            .expect("initialized above")
            .draw(frame, pts)?
        else {
            return Ok(None);
        };
        Ok(Some(Cow::Owned(pending.into_completed()?)))
    }
}
