//! Showing CoreVideo frames to the GPU without copying: each plane of a
//! frame's IOSurface becomes a Metal texture through a CVMetalTextureCache,
//! wrapped as a wgpu texture. The compositor's imports instead keep a
//! texture per surface (pools recycle a few), made of the IOSurface itself,
//! so a frame in a surface seen before costs no new objects.

use std::collections::HashMap;
use std::ptr::{NonNull, null_mut};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use isocast_engine::gpu::{FrameImporter, Gpu, GpuFrame, GpuPixels, Matrix, YCbCr};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString};
use objc2_core_video::{
    CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture, CVPixelBufferGetHeight,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferGetIOSurface, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetWidth, CVPixelBufferGetWidthOfPlane, kCVImageBufferYCbCrMatrix_ITU_R_601_4,
    kCVImageBufferYCbCrMatrix_ITU_R_2020, kCVImageBufferYCbCrMatrixKey, kCVMetalTextureUsage,
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange, kCVReturnSuccess,
};
use objc2_metal::{
    MTLDevice, MTLPixelFormat, MTLTexture, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage,
};
use wgpu::hal;

use crate::frames::PixelBuffer;

/// How long an unused surface's textures stay cached. A kept texture keeps
/// its surface's memory (12 MB for 4K 4:2:0) after its pool lets go of it, so
/// expired entries are swept on hits as well as misses with no minimum-count
/// floor. The active working set is larger than it looks: the flagship (two
/// video decoders and the program's frame pool) cycles through more than 32
/// surfaces, and a cap of 32 made every frame miss (5.0e, undone).
const SURFACE_TTL: Duration = Duration::from_secs(2);
/// Minimum interval between TTL sweeps triggered by cache hits.
const SWEEP_EVERY: Duration = Duration::from_millis(500);
/// Minimum interval between `CVMetalTextureCache::flush` calls in `bgra_target`.
const CACHE_FLUSH_EVERY: Duration = Duration::from_millis(250);
/// The most kept, however recently used.
const MAX_SURFACES: usize = 64;

pub struct MetalImporter {
    device: wgpu::Device,
    metal: Retained<ProtocolObject<dyn MTLDevice>>,
    cache: CFRetained<CVMetalTextureCache>,
    /// Textures made of frames' surfaces, by IOSurface id.
    surfaces: HashMap<u32, Surface>,
    last_sweep: Instant,
    last_cache_flush: Option<Instant>,
    ycbcr_10bit: bool,
}

impl Drop for MetalImporter {
    fn drop(&mut self) {
        self.surfaces.clear();
        self.cache.flush(0);
    }
}

/// How often a kept surface's Y'CbCr matrix is read from its frame again
/// (reading a frame's attachments costs more than the rest of an import).
const MATRIX_EVERY: u32 = 120;

/// The textures made of one IOSurface's planes.
struct Surface {
    /// What they were made for: the surface's size and pixel format, and
    /// whether the GPU draws into them.
    key: (usize, usize, u32, bool),
    planes: Vec<wgpu::Texture>,
    /// The Y'CbCr matrix its frames are tagged with.
    matrix: Matrix,
    /// Frames shown in it since its matrix was read.
    uses: u32,
    used: Instant,
}

// SAFETY: CVMetalTextureCache may be used from any thread; the importer is
// used by one thread at a time.
unsafe impl Send for MetalImporter {}

impl MetalImporter {
    pub fn new(gpu: &Gpu) -> Result<Self> {
        let metal = {
            let device = unsafe { gpu.device.as_hal::<hal::api::Metal>() }
                .context("the GPU is not a Metal device")?;
            device.raw_device().clone()
        };
        let mut cache = null_mut();
        let status = unsafe {
            CVMetalTextureCache::create(None, None, &metal, None, NonNull::from(&mut cache))
        };
        let Some(cache) = NonNull::new(cache).filter(|_| status == kCVReturnSuccess) else {
            bail!("could not create a Metal texture cache (CoreVideo error {status})");
        };
        Ok(Self {
            device: gpu.device.clone(),
            metal,
            cache: unsafe { CFRetained::from_raw(cache) },
            surfaces: HashMap::new(),
            last_sweep: Instant::now(),
            last_cache_flush: None,
            ycbcr_10bit: gpu.supports_ycbcr_10bit(),
        })
    }

    /// The textures of `frame`'s planes, made of its IOSurface the first
    /// time a frame comes in that surface and kept (render targets if
    /// `target`), with the frame's size, format and matrix. `None` if it
    /// has no IOSurface or isn't BGRA or 4:2:0 Y'CbCr.
    fn surface(&mut self, frame: &PixelBuffer, target: bool) -> Result<Option<&Surface>> {
        self.surface_at(frame, target, Instant::now())
    }

    fn surface_at(
        &mut self,
        frame: &PixelBuffer,
        target: bool,
        now: Instant,
    ) -> Result<Option<&Surface>> {
        let buffer = &frame.0;
        let Some(surface) = CVPixelBufferGetIOSurface(Some(buffer)) else {
            return Ok(None);
        };
        let id = surface.id();
        // Use the CVPixelBuffer's logical dimensions, not the backing
        // IOSurface's, so padded decoder surfaces aren't reported oversized.
        let key = (
            CVPixelBufferGetWidth(buffer),
            CVPixelBufferGetHeight(buffer),
            surface.pixel_format(),
            target,
        );
        // A render-target texture also has ShaderRead / TEXTURE_BINDING, so
        // reuse it for read-only imports instead of recreating it.
        let hit = self.surfaces.get(&id).is_some_and(|kept| {
            kept.key.0 == key.0
                && kept.key.1 == key.1
                && kept.key.2 == key.2
                && (kept.key.3 || !target)
        });
        if hit {
            // Touch before sweeping so the current hit survives even after an
            // idle gap longer than SURFACE_TTL.
            self.surfaces.get_mut(&id).expect("checked above").used = now;
            if now.saturating_duration_since(self.last_sweep) >= SWEEP_EVERY {
                self.forget_old(now, false);
            }
        } else {
            let bgra = [wgpu::TextureFormat::Bgra8Unorm];
            let ycbcr;
            let formats: &[wgpu::TextureFormat] = match key.2 {
                format if format == kCVPixelFormatType_32BGRA => &bgra,
                format => match ycbcr_format(format) {
                    Some((bits, _)) => {
                        ycbcr = plane_formats(bits);
                        &ycbcr
                    }
                    None => return Ok(None),
                },
            };
            self.surfaces.remove(&id);
            self.forget_old(now, true);
            let mut planes = Vec::with_capacity(formats.len());
            for (plane, &format) in formats.iter().enumerate() {
                let (width, height) = match formats.len() {
                    1 => (key.0, key.1),
                    _ => (
                        CVPixelBufferGetWidthOfPlane(buffer, plane),
                        CVPixelBufferGetHeightOfPlane(buffer, plane),
                    ),
                };
                self.check_dimensions(width, height)?;
                let descriptor = plane_descriptor(format, width, height, target)?;
                // Reads (and for a target, draws into) the surface's own
                // memory; keeps the surface alive, but not the frame in it.
                let raw = self
                    .metal
                    .newTextureWithDescriptor_iosurface_plane(&descriptor, &surface, plane)
                    .with_context(|| {
                        format!("Metal could not make a texture of plane {plane} of a frame")
                    })?;
                planes.push(self.wrap_metal(raw, format, width, height, target));
            }
            self.surfaces.insert(
                id,
                Surface {
                    key,
                    planes,
                    matrix: matrix(frame),
                    uses: 0,
                    used: now,
                },
            );
        }
        let kept = self.surfaces.get_mut(&id).expect("kept above");
        kept.used = now;
        kept.uses += 1;
        if kept.uses >= MATRIX_EVERY {
            kept.uses = 0;
            kept.matrix = matrix(frame);
        }
        Ok(Some(kept))
    }

    /// Let go of the textures of surfaces unused for [`SURFACE_TTL`] (a source
    /// closed, a pool shrank), and cap total entries at [`MAX_SURFACES`] (LRU).
    fn forget_old(&mut self, now: Instant, inserting: bool) {
        self.last_sweep = now;
        self.surfaces
            .retain(|_, kept| now.saturating_duration_since(kept.used) < SURFACE_TTL);
        let limit = MAX_SURFACES - usize::from(inserting);
        while self.surfaces.len() > limit {
            let oldest = self
                .surfaces
                .iter()
                .min_by_key(|(_, kept)| kept.used)
                .map(|(id, _)| *id)
                .expect("not empty");
            self.surfaces.remove(&oldest);
        }
    }

    fn flush_cache_now(&mut self) {
        self.cache.flush(0);
        self.last_cache_flush = Some(Instant::now());
    }

    fn maybe_flush_cache(&mut self) {
        let now = Instant::now();
        if self
            .last_cache_flush
            .is_none_or(|last| now.saturating_duration_since(last) >= CACHE_FLUSH_EVERY)
        {
            self.cache.flush(0);
            self.last_cache_flush = Some(now);
        }
    }

    /// A Metal texture of this device (of `format`, `width` × `height`) as
    /// a wgpu texture the GPU reads, and draws into if `target`.
    fn wrap_metal(
        &self,
        raw: Retained<ProtocolObject<dyn MTLTexture>>,
        format: wgpu::TextureFormat,
        width: usize,
        height: usize,
        target: bool,
    ) -> wgpu::Texture {
        let (width, height) = (width as u32, height as u32);
        let hal_texture = unsafe {
            hal::metal::Device::texture_from_raw(
                raw,
                format,
                MTLTextureType::Type2D,
                1,
                1,
                hal::CopyExtent {
                    width,
                    height,
                    depth: 1,
                },
                None,
            )
        };
        // SAFETY: `raw` is a texture of this device of `format` and size.
        unsafe { wrap(&self.device, hal_texture, format, width, height, target) }
    }

    /// Plane `plane` of `frame` as a wgpu texture that keeps the frame
    /// alive until the GPU is done with it; one the GPU can also draw into
    /// if `target`.
    fn check_dimensions(&self, width: usize, height: usize) -> Result<()> {
        let max = self.device.limits().max_texture_dimension_2d as usize;
        if width == 0 || height == 0 {
            bail!("frame size {width}×{height} must be at least 1×1");
        }
        if width > max || height > max {
            bail!("frame size {width}×{height} exceeds the GPU's texture limit of {max}×{max}");
        }
        Ok(())
    }

    fn plane(
        &self,
        frame: &PixelBuffer,
        plane: usize,
        format: wgpu::TextureFormat,
        width: usize,
        height: usize,
        target: bool,
    ) -> Result<wgpu::Texture> {
        self.check_dimensions(width, height)?;
        let metal_format = metal_format(format)?;
        let usage = if target {
            MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget
        } else {
            MTLTextureUsage::ShaderRead
        };
        let usage = CFNumber::new_isize(usage.0 as isize);
        let attributes = unsafe {
            CFDictionary::<CFString, CFNumber>::from_slices(&[kCVMetalTextureUsage], &[&*usage])
        };
        let mut texture = null_mut();
        let status = unsafe {
            CVMetalTextureCache::create_texture_from_image(
                None,
                &self.cache,
                &frame.0,
                Some(attributes.as_opaque()),
                metal_format,
                width,
                height,
                plane,
                NonNull::from(&mut texture),
            )
        };
        let Some(texture) = NonNull::new(texture).filter(|_| status == kCVReturnSuccess) else {
            bail!("could not show plane {plane} of a frame to the GPU (CoreVideo error {status})");
        };
        let texture: CFRetained<CVMetalTexture> = unsafe { CFRetained::from_raw(texture) };
        let raw = CVMetalTextureGetTexture(&texture).context("the frame has no Metal texture")?;
        let keep = Keep(texture, frame.clone(), self.cache.clone());
        let (width, height) = (width as u32, height as u32);
        let hal_texture = unsafe {
            hal::metal::Device::texture_from_raw(
                raw,
                format,
                MTLTextureType::Type2D,
                1,
                1,
                hal::CopyExtent {
                    width,
                    height,
                    depth: 1,
                },
                // Retirement can run on a polling thread with no native pool.
                Some(Box::new(move || autoreleasepool(|_| drop(keep)))),
            )
        };
        Ok(unsafe { wrap(&self.device, hal_texture, format, width, height, target) })
    }
}

/// What a texture of one plane of a frame's IOSurface is made with.
fn plane_descriptor(
    format: wgpu::TextureFormat,
    width: usize,
    height: usize,
    target: bool,
) -> Result<Retained<MTLTextureDescriptor>> {
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            metal_format(format)?,
            width,
            height,
            false,
        )
    };
    descriptor.setUsage(match target {
        true => MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget,
        false => MTLTextureUsage::ShaderRead,
    });
    Ok(descriptor)
}

/// The Metal pixel format of a wgpu texture format frames are shown as.
fn metal_format(format: wgpu::TextureFormat) -> Result<MTLPixelFormat> {
    Ok(match format {
        wgpu::TextureFormat::Bgra8Unorm => MTLPixelFormat::BGRA8Unorm,
        wgpu::TextureFormat::R8Unorm => MTLPixelFormat::R8Unorm,
        wgpu::TextureFormat::Rg8Unorm => MTLPixelFormat::RG8Unorm,
        wgpu::TextureFormat::R16Unorm => MTLPixelFormat::R16Unorm,
        wgpu::TextureFormat::Rg16Unorm => MTLPixelFormat::RG16Unorm,
        other => bail!("no Metal format for {other:?}"),
    })
}

/// `hal_texture` as a wgpu texture of `device`: one the GPU reads, and
/// draws into if `target`.
///
/// # Safety
///
/// `hal_texture` must be a texture of `device`'s Metal device, of `format`
/// and `width` × `height`.
unsafe fn wrap(
    device: &wgpu::Device,
    hal_texture: hal::metal::Texture,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
    target: bool,
) -> wgpu::Texture {
    unsafe {
        device.create_texture_from_hal::<hal::api::Metal>(
            hal_texture,
            &wgpu::TextureDescriptor {
                label: Some("frame"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: if target {
                    wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING
                } else {
                    wgpu::TextureUsages::TEXTURE_BINDING
                },
                view_formats: &[],
            },
            if target {
                wgpu::TextureUses::COLOR_TARGET
            } else {
                wgpu::TextureUses::RESOURCE
            },
        )
    }
}

/// An uncached texture owns its CoreVideo resources independently of the
/// importer. CoreVideo leaves the pixel buffer retained if its cache dies
/// before the CVMetalTexture. Drop the texture first and its cache last.
struct Keep(
    #[allow(dead_code)] CFRetained<CVMetalTexture>,
    #[allow(dead_code)] PixelBuffer,
    #[allow(dead_code)] CFRetained<CVMetalTextureCache>,
);

// SAFETY: these CoreVideo references are counted atomically and only released
// here (dropping `CVMetalTexture` returns it to `CVMetalTextureCache`'s
// internally synchronized pool). The final cache release cannot race a live
// importer's calls, because that importer owns a reference too.
unsafe impl Send for Keep {}
unsafe impl Sync for Keep {}

// The importer runs on long-lived engine threads (the compositor, the
// encoders) that have no autorelease pool of their own, and making a Metal
// texture for a frame autoreleases its texture descriptor and more: each
// call drains a pool of its own, or they would pile up until the engine
// stops.
impl FrameImporter for MetalImporter {
    type Frame = PixelBuffer;

    fn import(&mut self, frame: &PixelBuffer) -> Result<GpuFrame> {
        autoreleasepool(|_| self.import_frame(frame))
    }

    fn target(&mut self, frame: &PixelBuffer) -> Result<wgpu::Texture> {
        autoreleasepool(|_| self.bgra_target(frame))
    }

    fn target_cached(&mut self, frame: &PixelBuffer) -> Result<Option<wgpu::Texture>> {
        if CVPixelBufferGetPixelFormatType(&frame.0) != kCVPixelFormatType_32BGRA {
            return Ok(None);
        }
        autoreleasepool(|_| {
            Ok(self
                .surface(frame, true)?
                .filter(|surface| surface.key.2 == kCVPixelFormatType_32BGRA)
                .map(|surface| surface.planes[0].clone()))
        })
    }

    fn import_cached(&mut self, frame: &PixelBuffer) -> Result<Option<GpuFrame>> {
        autoreleasepool(|_| self.import_kept(frame))
    }

    fn ycbcr_target_cached(
        &mut self,
        frame: &PixelBuffer,
    ) -> Result<Option<(wgpu::Texture, wgpu::Texture)>> {
        autoreleasepool(|_| self.ycbcr_kept(frame))
    }

    fn ycbcr_target(&mut self, frame: &PixelBuffer) -> Result<(wgpu::Texture, wgpu::Texture)> {
        autoreleasepool(|_| self.ycbcr_planes(frame))
    }
}

impl MetalImporter {
    fn import_frame(&mut self, frame: &PixelBuffer) -> Result<GpuFrame> {
        // Let go of textures for frames nothing uses any more.
        self.flush_cache_now();
        if !self.surfaces.is_empty() {
            let now = Instant::now();
            if now.saturating_duration_since(self.last_sweep) >= SWEEP_EVERY {
                self.forget_old(now, false);
            }
        }
        let buffer = &frame.0;
        let width = CVPixelBufferGetWidth(buffer);
        let height = CVPixelBufferGetHeight(buffer);
        let pixel_format = CVPixelBufferGetPixelFormatType(buffer);
        let pixels = if pixel_format == kCVPixelFormatType_32BGRA {
            let format = wgpu::TextureFormat::Bgra8Unorm;
            GpuPixels::Rgb(self.plane(frame, 0, format, width, height, false)?)
        } else {
            let Some((bits, full_range)) = ycbcr_format(pixel_format) else {
                bail!(
                    "frames in pixel format {:?} can't be drawn yet",
                    String::from_utf8_lossy(&pixel_format.to_be_bytes())
                );
            };
            let [luma, chroma] = plane_formats(bits);
            let size = |plane| {
                (
                    CVPixelBufferGetWidthOfPlane(buffer, plane),
                    CVPixelBufferGetHeightOfPlane(buffer, plane),
                )
            };
            let ((lw, lh), (cw, ch)) = (size(0), size(1));
            GpuPixels::YCbCr {
                luma: self.plane(frame, 0, luma, lw, lh, false)?,
                chroma: self.plane(frame, 1, chroma, cw, ch, false)?,
                coding: YCbCr {
                    matrix: matrix(frame),
                    full_range,
                    bits,
                },
            }
        };
        Ok(GpuFrame {
            width: width as u32,
            height: height as u32,
            pixels,
        })
    }

    fn bgra_target(&mut self, frame: &PixelBuffer) -> Result<wgpu::Texture> {
        // Let go of textures for frames nothing uses any more (e.g. when a
        // caller only draws into BGRA targets with no `import` calls).
        self.maybe_flush_cache();
        let buffer = &frame.0;
        if CVPixelBufferGetPixelFormatType(buffer) != kCVPixelFormatType_32BGRA {
            bail!("the GPU only draws into BGRA frames");
        }
        let (width, height) = (
            CVPixelBufferGetWidth(buffer),
            CVPixelBufferGetHeight(buffer),
        );
        self.plane(
            frame,
            0,
            wgpu::TextureFormat::Bgra8Unorm,
            width,
            height,
            true,
        )
    }

    fn import_kept(&mut self, frame: &PixelBuffer) -> Result<Option<GpuFrame>> {
        let Some(kept) = self.surface(frame, false)? else {
            return Ok(None);
        };
        let (width, height, pixel_format, _) = kept.key;
        let pixels = match ycbcr_format(pixel_format) {
            None => GpuPixels::Rgb(kept.planes[0].clone()),
            Some((bits, full_range)) => GpuPixels::YCbCr {
                luma: kept.planes[0].clone(),
                chroma: kept.planes[1].clone(),
                coding: YCbCr {
                    matrix: kept.matrix,
                    full_range,
                    bits,
                },
            },
        };
        Ok(Some(GpuFrame {
            width: width as u32,
            height: height as u32,
            pixels,
        }))
    }

    fn ycbcr_target_formats(&self, pixel_format: u32) -> Result<[wgpu::TextureFormat; 2]> {
        if pixel_format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange {
            Ok(plane_formats(8))
        } else if pixel_format == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange {
            if !self.ycbcr_10bit {
                bail!("the GPU cannot render into 10-bit 4:2:0 video-range frames");
            }
            Ok(plane_formats(10))
        } else {
            bail!("the GPU only converts into 8- or 10-bit 4:2:0 video-range frames");
        }
    }

    fn ycbcr_kept(
        &mut self,
        frame: &PixelBuffer,
    ) -> Result<Option<(wgpu::Texture, wgpu::Texture)>> {
        let pixel_format = CVPixelBufferGetPixelFormatType(&frame.0);
        let _ = self.ycbcr_target_formats(pixel_format)?;
        Ok(self
            .surface(frame, true)?
            .filter(|kept| kept.key.2 == pixel_format)
            .map(|kept| (kept.planes[0].clone(), kept.planes[1].clone())))
    }

    fn ycbcr_planes(&mut self, frame: &PixelBuffer) -> Result<(wgpu::Texture, wgpu::Texture)> {
        // Let go of textures for frames nothing uses any more.
        self.flush_cache_now();
        let buffer = &frame.0;
        let [luma, chroma] = self.ycbcr_target_formats(CVPixelBufferGetPixelFormatType(buffer))?;
        let size = |plane| {
            (
                CVPixelBufferGetWidthOfPlane(buffer, plane),
                CVPixelBufferGetHeightOfPlane(buffer, plane),
            )
        };
        let ((lw, lh), (cw, ch)) = (size(0), size(1));
        Ok((
            self.plane(frame, 0, luma, lw, lh, true)?,
            self.plane(frame, 1, chroma, cw, ch, true)?,
        ))
    }
}

/// The bits per sample and whether full range of a 4:2:0 Y'CbCr pixel
/// format frames are drawn from; `None` for others.
fn ycbcr_format(pixel_format: u32) -> Option<(u32, bool)> {
    [
        (kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, 8, false),
        (kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, 8, true),
        (kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange, 10, false),
        (kCVPixelFormatType_420YpCbCr10BiPlanarFullRange, 10, true),
    ]
    .into_iter()
    .find(|known| known.0 == pixel_format)
    .map(|(_, bits, full_range)| (bits, full_range))
}

/// The texture formats of a 4:2:0 frame's luma and chroma planes.
fn plane_formats(bits: u32) -> [wgpu::TextureFormat; 2] {
    match bits {
        8 => [wgpu::TextureFormat::R8Unorm, wgpu::TextureFormat::Rg8Unorm],
        _ => [
            wgpu::TextureFormat::R16Unorm,
            wgpu::TextureFormat::Rg16Unorm,
        ],
    }
}

/// The Y'CbCr matrix a frame is tagged with; BT.709 if untagged.
fn matrix(frame: &PixelBuffer) -> Matrix {
    let key = unsafe { kCVImageBufferYCbCrMatrixKey };
    let Some(value) = (unsafe { frame.0.attachment(key, null_mut()) }) else {
        return Matrix::Bt709;
    };
    let Ok(value) = value.downcast::<CFString>() else {
        return Matrix::Bt709;
    };
    if *value == *unsafe { kCVImageBufferYCbCrMatrix_ITU_R_601_4 } {
        Matrix::Bt601
    } else if *value == *unsafe { kCVImageBufferYCbCrMatrix_ITU_R_2020 } {
        Matrix::Bt2020
    } else {
        Matrix::Bt709
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_foundation::CFBoolean;
    use objc2_core_video::{
        CVPixelBuffer, CVPixelBufferCreate, kCVPixelBufferIOSurfacePropertiesKey,
        kCVPixelBufferMetalCompatibilityKey,
    };

    #[test]
    fn oversized_frame_returns_error_instead_of_aborting_metal() {
        let gpu = Gpu::new().expect("Metal GPU");
        let mut importer = MetalImporter::new(&gpu).expect("MetalImporter");
        let max = gpu.max_texture_dimension_2d() as usize;

        // FramePool rejects oversized allocations cleanly.
        let pool_err = crate::frames::FramePool::new(40_000, 100)
            .err()
            .expect("40,000x100 pool must fail");
        assert!(format!("{pool_err:#}").contains("8192"), "{pool_err:#}");

        // Even if an oversized IOSurface CVPixelBuffer reaches MetalImporter
        // directly, both import and import_cached return Err without calling Metal.
        let io_surface = CFDictionary::<CFString, objc2_core_foundation::CFType>::empty();
        let metal = CFBoolean::new(true);
        let keys = unsafe {
            [
                kCVPixelBufferIOSurfacePropertiesKey,
                kCVPixelBufferMetalCompatibilityKey,
            ]
        };
        let values: [&objc2_core_foundation::CFType; 2] = [&io_surface, metal];
        let attrs = CFDictionary::from_slices(&keys, &values);
        let mut raw: *mut CVPixelBuffer = null_mut();
        let status = unsafe {
            CVPixelBufferCreate(
                None,
                max + 1024,
                16,
                kCVPixelFormatType_32BGRA,
                Some(attrs.as_opaque()),
                NonNull::from(&mut raw),
            )
        };
        assert_eq!(
            status, kCVReturnSuccess,
            "CVPixelBufferCreate failed: {status}"
        );
        let pb = PixelBuffer::from_raw_for_test(unsafe {
            CFRetained::from_raw(NonNull::new(raw).unwrap())
        });

        let err = importer
            .import(&pb)
            .err()
            .expect("import must refuse oversized frame");
        assert!(format!("{err:#}").contains(&max.to_string()), "{err:#}");
        let err = importer
            .import_cached(&pb)
            .err()
            .expect("import_cached must refuse oversized frame");
        assert!(format!("{err:#}").contains(&max.to_string()), "{err:#}");
    }

    #[test]
    fn stale_surfaces_evict_on_hit_without_floor_and_bgra_target_flushes() {
        use isocast_engine::FramePool as _;
        let gpu = Gpu::new().expect("Metal GPU");
        let mut importer = MetalImporter::new(&gpu).expect("MetalImporter");
        let mut bgra = crate::frames::FramePool::new(32, 32).unwrap();
        let mut ycbcr = crate::frames::FramePool::ycbcr(32, 32).unwrap();
        let a = bgra.take().unwrap().unwrap();
        let b = bgra.take().unwrap().unwrap();
        let y = ycbcr.take().unwrap().unwrap();
        let id_a = CVPixelBufferGetIOSurface(Some(&a.0)).unwrap().id();
        let id_b = CVPixelBufferGetIOSurface(Some(&b.0)).unwrap().id();

        // Non-BGRA target_cached returns None without populating the cache.
        assert!(importer.target_cached(&y).unwrap().is_none());
        assert!(importer.surfaces.is_empty());

        let t0 = Instant::now();
        autoreleasepool(|_| {
            assert!(importer.surface_at(&a, true, t0).unwrap().is_some());
            assert!(importer.surface_at(&b, false, t0).unwrap().is_some());
        });
        assert_eq!(importer.surfaces.len(), 2);

        // Read-only hit on `a` reuses its render-target texture and evicts
        // stale `b` even though only 2 (< 16) surfaces are cached.
        let t1 = t0 + SURFACE_TTL + Duration::from_millis(100);
        autoreleasepool(|_| {
            let kept = importer.surface_at(&a, false, t1).unwrap().unwrap();
            assert!(kept.key.3, "reused render-target texture for read");
            assert_eq!(kept.uses, 2);
        });
        assert!(importer.surfaces.contains_key(&id_a));
        assert!(!importer.surfaces.contains_key(&id_b));

        assert!(importer.last_cache_flush.is_none());
        let _ = importer.target(&a).unwrap();
        assert!(importer.last_cache_flush.is_some());
    }

    #[test]
    fn x420_ycbcr_targets_import_and_render_r16_and_rg16_planes() {
        use isocast_engine::FramePool as _;
        use objc2_core_video::{
            CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferLockBaseAddress,
            CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
        };

        let gpu = Gpu::new().expect("Metal GPU");
        assert!(gpu.supports_ycbcr_10bit());
        let mut importer = MetalImporter::new(&gpu).expect("MetalImporter");
        let mut pool = crate::frames::FramePool::ycbcr_10bit(32, 32).unwrap();
        let uncached_frame = pool.take().unwrap().unwrap();
        let cached_frame = pool.take().unwrap().unwrap();

        let uncached = importer.ycbcr_target(&uncached_frame).unwrap();
        let cached = importer
            .ycbcr_target_cached(&cached_frame)
            .unwrap()
            .unwrap();
        for (frame, (luma, chroma), y_code, cb_code, cr_code) in [
            (&uncached_frame, uncached, 940u16, 512u16, 512u16),
            (&cached_frame, cached, 64u16, 512u16, 960u16),
        ] {
            assert_eq!(luma.format(), wgpu::TextureFormat::R16Unorm);
            assert_eq!(chroma.format(), wgpu::TextureFormat::Rg16Unorm);
            assert_eq!((luma.width(), luma.height()), (32, 32));
            assert_eq!((chroma.width(), chroma.height()), (16, 16));

            let luma_view = luma.create_view(&Default::default());
            let chroma_view = chroma.create_view(&Default::default());
            let unorm = |code: u16| f64::from(code << 6) / 65535.0;
            let mut encoder = gpu.device.create_command_encoder(&Default::default());
            for (view, color) in [
                (
                    &luma_view,
                    wgpu::Color {
                        r: unorm(y_code),
                        g: 0.0,
                        b: 0.0,
                        a: 1.0,
                    },
                ),
                (
                    &chroma_view,
                    wgpu::Color {
                        r: unorm(cb_code),
                        g: unorm(cr_code),
                        b: 0.0,
                        a: 1.0,
                    },
                ),
            ] {
                let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(color),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
            }
            let submission = gpu.queue.submit([encoder.finish()]);
            gpu.device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: Some(Duration::from_secs(5)),
                })
                .expect("GPU clear finished");

            assert_eq!(
                unsafe { CVPixelBufferLockBaseAddress(&frame.0, CVPixelBufferLockFlags::ReadOnly) },
                kCVReturnSuccess
            );
            let y_ptr = CVPixelBufferGetBaseAddressOfPlane(&frame.0, 0).cast::<u8>();
            let c_ptr = CVPixelBufferGetBaseAddressOfPlane(&frame.0, 1).cast::<u8>();
            assert!(!y_ptr.is_null() && !c_ptr.is_null());
            let (got_y, got_cb, got_cr) = unsafe {
                let y = std::slice::from_raw_parts(y_ptr, 2);
                let c = std::slice::from_raw_parts(c_ptr, 4);
                (
                    u16::from_le_bytes([y[0], y[1]]),
                    u16::from_le_bytes([c[0], c[1]]),
                    u16::from_le_bytes([c[2], c[3]]),
                )
            };
            unsafe { CVPixelBufferUnlockBaseAddress(&frame.0, CVPixelBufferLockFlags::ReadOnly) };
            assert_eq!(got_y, y_code << 6);
            assert_eq!(got_cb, cb_code << 6);
            assert_eq!(got_cr, cr_code << 6);
        }

        let mut bgra = crate::frames::FramePool::new(32, 32).unwrap();
        let bgra_frame = bgra.take().unwrap().unwrap();
        assert!(importer.ycbcr_target(&bgra_frame).is_err());
        assert!(importer.ycbcr_target_cached(&bgra_frame).is_err());
    }
}
