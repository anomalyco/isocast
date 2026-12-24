//! D3D11 textures sampled or drawn in place by wgpu/DX12. No pixel upload or
//! readback: opening the NT handle maps the same allocation on the same GPU.
//! D3D11's capture/upload fence gates the actual wgpu rendering queue. GPU
//! output is published only after the producer's `GpuCompletion` has finished.

use std::collections::HashMap;
use std::sync::Weak;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use isocast_engine::gpu::{FrameImporter, Gpu, GpuFrame, GpuPixels, Matrix, YCbCr};
use wgpu::hal;
use windows::Win32::Graphics::Direct3D11::{ID3D11Fence, ID3D11Texture2D};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R10G10B10A2_UNORM,
};
use windows::core::{GUID, IUnknown, Interface, implement};

use crate::Frame;
use crate::frames::PixelFormat;
use crate::native::SharedHandle;

const MAX_SURFACES: usize = 64;
const SURFACE_TTL: Duration = Duration::from_secs(2);
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);
const FRAME_LEASE: GUID = GUID::from_u128(0x5c2880e7_2659_47f3_9296_a7990b7861e1);

/// An uncached import or target owns a frame lease until wgpu releases its
/// native resource after GPU completion. Private data belongs to this particular
/// OpenSharedHandle result, not to the D3D11 texture or other DX12 opens;
/// retaining it therefore cannot create a cycle back to the pool's slot.
#[implement()]
struct FrameLease {
    _frame: Frame,
}

pub struct Dx12Importer {
    raw: ID3D12Device,
    queue: ID3D12CommandQueue,
    luid: (u32, i32),
    // A process normally shares one D3D11 device. Keep only the most recent
    // fence pair, so repeated device replacements cannot grow this cache.
    fence: Option<CachedFence>,
    surfaces: HashMap<usize, Surface>,
    last_sweep: Instant,
    // Drop raw COM references BEFORE the wgpu owner of the DX12 DLLs. An
    // importer can be the last owner after the renderer cache is evicted.
    device: wgpu::Device,
    generation: isocast_surfaces::generation::Owner,
}

struct CachedFence {
    source: ID3D11Fence,
    target: ID3D12Fence,
    last_waited: u64,
}

struct Surface {
    // A native reference prevents pointer reuse (the cache key), but is NOT
    // a frame lease: the pool can reuse the slot once its consumers finish.
    // A texture's size and format are immutable, including across pool reuse.
    _source: ID3D11Texture2D,
    // Tracks the shared NT handle (never `Slot`), so dropped pools/broker
    // surfaces are evicted without blocking `Arc::get_mut` in `Frame::render`.
    shared: Weak<SharedHandle>,
    texture: wgpu::Texture,
    used: Instant,
}

fn surface_alive<T>(shared: &Weak<T>, used: Instant, now: Instant) -> bool {
    shared.strong_count() > 0 && now.saturating_duration_since(used) < SURFACE_TTL
}

fn needs_fence_wait(ready: u64, last_waited: u64) -> bool {
    ready != 0 && ready > last_waited
}

impl Dx12Importer {
    pub fn new(gpu: &Gpu) -> Result<Self> {
        gpu.generation().check()?;
        let raw = unsafe { gpu.device.as_hal::<hal::api::Dx12>() }
            .context("Windows frame import requires a wgpu DX12 device")?
            .raw_device()
            .clone();
        // Device::raw_queue is the separate PRESENTATION queue. Waiting on
        // it does not gate the compositor's work; use Queue::as_raw instead.
        let queue = unsafe { gpu.queue.as_hal::<hal::api::Dx12>() }
            .context("Windows frame import requires a wgpu DX12 queue")?
            .as_raw()
            .clone();
        let luid = unsafe { raw.GetAdapterLuid() };
        Ok(Self {
            device: gpu.device.clone(),
            raw,
            queue,
            luid: (luid.LowPart, luid.HighPart),
            fence: None,
            surfaces: HashMap::new(),
            last_sweep: Instant::now(),
            generation: gpu.generation().child("DX12 importer"),
        })
    }

    fn check_adapter(&self, frame: &Frame) -> Result<()> {
        self.generation.check_peer(frame.generation())?;
        if frame.adapter_luid() != self.luid {
            bail!(
                "Windows frame adapter {:?} differs from compositor adapter {:?}; open capture and wgpu on the same GPU",
                frame.adapter_luid(),
                self.luid
            );
        }
        Ok(())
    }

    fn wait(&mut self, frame: &Frame) -> Result<()> {
        let ready = frame.ready_value();
        if ready == 0 {
            return Ok(());
        }
        if self
            .fence
            .as_ref()
            .is_none_or(|cached| cached.source.as_raw() != frame.fence().as_raw())
        {
            let mut target = None;
            unsafe { self.raw.OpenSharedHandle(frame.shared_fence(), &mut target) }
                .context("could not open the capture fence on DX12")?;
            self.fence = Some(CachedFence {
                source: frame.fence().clone(),
                target: target.context("DX12 returned no capture fence")?,
                last_waited: 0,
            });
        }
        let cached = self.fence.as_mut().expect("opened above");
        if !needs_fence_wait(ready, cached.last_waited) {
            return Ok(());
        }
        // GPU-side wait only. D3D12 queue operations are thread-safe/FIFO:
        // any future wgpu submission using the returned texture follows this
        // wait, even when another producer submits between import and draw.
        unsafe { self.queue.Wait(&cached.target, ready) }
            .context("could not wait for the captured texture on DX12")?;
        cached.last_waited = ready;
        Ok(())
    }

    fn check_target(&self, frame: &Frame) -> Result<()> {
        if !frame.is_output() || frame.pixel_format() != PixelFormat::Bgra8 {
            bail!(
                "Windows render targets require an OutputPool BGRA8 frame; captured frames are read-only"
            );
        }
        Ok(())
    }

    fn texture(&self, frame: &Frame, retain: bool) -> Result<wgpu::Texture> {
        let max = self.device.limits().max_texture_dimension_2d;
        if frame.width() == 0 || frame.height() == 0 || frame.width() > max || frame.height() > max
        {
            bail!(
                "frame size {}×{} exceeds the GPU's texture limit of {max}×{max}",
                frame.width(),
                frame.height()
            );
        }
        let (native_format, format) = match frame.pixel_format() {
            PixelFormat::Bgra8 => (DXGI_FORMAT_B8G8R8A8_UNORM, wgpu::TextureFormat::Bgra8Unorm),
            PixelFormat::Rgba10 => (
                DXGI_FORMAT_R10G10B10A2_UNORM,
                wgpu::TextureFormat::Rgb10a2Unorm,
            ),
            PixelFormat::Nv12 => {
                if !self
                    .device
                    .features()
                    .contains(wgpu::Features::TEXTURE_FORMAT_NV12)
                {
                    bail!("Windows camera import requires GPU TEXTURE_FORMAT_NV12 support");
                }
                (DXGI_FORMAT_NV12, wgpu::TextureFormat::NV12)
            }
        };
        let mut resource: Option<ID3D12Resource> = None;
        unsafe {
            self.raw
                .OpenSharedHandle(frame.shared_texture(), &mut resource)
        }
        .context("could not open the captured texture on DX12")?;
        let resource = resource.context("DX12 returned no capture texture")?;
        unsafe {
            resource.SetPrivateDataInterface(
                &isocast_surfaces::generation::RECEIPT_ID,
                &self
                    .generation
                    .child("DX12 imported texture")
                    .native_receipt(),
            )
        }?;
        let desc = unsafe { resource.GetDesc() };
        if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || desc.Width != u64::from(frame.width())
            || desc.Height != frame.height()
            || desc.DepthOrArraySize != 1
            || desc.MipLevels != 1
            || desc.SampleDesc.Count != 1
            || desc.SampleDesc.Quality != 0
            || desc.Format != native_format
            || !desc
                .Flags
                .contains(D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS)
        {
            bail!(
                "DX12 capture texture must be a {native_format:?} simultaneous-access texture matching the frame"
            );
        }
        // Output surfaces use the same descriptor whether first opened as
        // an import or a target, so either cached path can reuse this texture.
        let usage = if frame.is_output() {
            if !desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET) {
                bail!("DX12 output texture must allow render-target access");
            }
            wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
        } else {
            wgpu::TextureUsages::TEXTURE_BINDING
        };
        if retain {
            let lease: IUnknown = FrameLease {
                _frame: frame.clone(),
            }
            .into();
            unsafe { resource.SetPrivateDataInterface(&FRAME_LEASE, &lease) }?;
        }
        let size = wgpu::Extent3d {
            width: frame.width(),
            height: frame.height(),
            depth_or_array_layers: 1,
        };
        let texture = unsafe {
            hal::dx12::Device::texture_from_raw(
                resource,
                format,
                wgpu::TextureDimension::D2,
                size,
                1,
                1,
            )
        };
        // SAFETY: the opened resource belongs to this DX12 device and has
        // exactly this layout. D3D11 sharing hands it over in COMMON, with
        // contents preserved (PRESENT maps to COMMON, not UNINITIALIZED).
        // Simultaneous-access textures promote from COMMON to read OR render
        // states and decay to COMMON after ExecuteCommandLists, even after
        // explicit barriers. On reuse DX12 permits a prior promotable state
        // as StateBefore. Output must await its producer's GpuCompletion
        // before D3D11/native consumption. The frame lease (or cached caller)
        // prevents pool reuse until all GPU users finish; no external write
        // overlaps a reader, including NVENC's unchanged private-copy path.
        Ok(unsafe {
            self.device.create_texture_from_hal::<hal::api::Dx12>(
                texture,
                &wgpu::TextureDescriptor {
                    label: Some("shared D3D11 texture"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage,
                    view_formats: &[],
                },
                wgpu::TextureUses::PRESENT,
            )
        })
    }

    fn cached_texture(&mut self, frame: &Frame) -> Result<wgpu::Texture> {
        self.check_adapter(frame)?;
        let key = frame.texture().as_raw() as usize;
        let now = Instant::now();
        let texture = if let Some(surface) = self.surfaces.get_mut(&key) {
            surface.used = now;
            if surface.shared.strong_count() == 0 {
                surface.shared = frame.shared_handle_weak();
            }
            let texture = surface.texture.clone();
            if now.saturating_duration_since(self.last_sweep) >= SWEEP_INTERVAL {
                self.sweep(now);
            }
            texture
        } else {
            let texture = self.texture(frame, false)?;
            self.forget_old(now);
            self.surfaces.insert(
                key,
                Surface {
                    _source: frame.texture().clone(),
                    shared: frame.shared_handle_weak(),
                    texture: texture.clone(),
                    used: now,
                },
            );
            texture
        };
        self.wait(frame)?;
        Ok(texture)
    }

    fn sweep(&mut self, now: Instant) {
        self.last_sweep = now;
        self.surfaces
            .retain(|_, surface| surface_alive(&surface.shared, surface.used, now));
    }

    fn forget_old(&mut self, now: Instant) {
        self.sweep(now);
        while self.surfaces.len() >= MAX_SURFACES {
            let oldest = *self
                .surfaces
                .iter()
                .min_by_key(|(_, surface)| surface.used)
                .expect("not empty")
                .0;
            self.surfaces.remove(&oldest);
        }
    }
}

impl FrameImporter for Dx12Importer {
    type Frame = Frame;

    fn import(&mut self, frame: &Frame) -> Result<GpuFrame> {
        self.check_adapter(frame)?;
        let texture = self.texture(frame, true)?;
        self.wait(frame)?;
        Ok(GpuFrame {
            width: frame.width(),
            height: frame.height(),
            pixels: pixels(frame, texture),
        })
    }

    fn import_cached(&mut self, frame: &Frame) -> Result<Option<GpuFrame>> {
        let texture = self.cached_texture(frame)?;
        Ok(Some(GpuFrame {
            width: frame.width(),
            height: frame.height(),
            pixels: pixels(frame, texture),
        }))
    }

    fn target(&mut self, frame: &Frame) -> Result<wgpu::Texture> {
        self.check_target(frame)?;
        self.check_adapter(frame)?;
        let texture = self.texture(frame, true)?;
        self.wait(frame)?;
        Ok(texture)
    }

    fn target_cached(&mut self, frame: &Frame) -> Result<Option<wgpu::Texture>> {
        self.check_target(frame)?;
        self.cached_texture(frame).map(Some)
    }

    fn ycbcr_target(&mut self, _frame: &Frame) -> Result<(wgpu::Texture, wgpu::Texture)> {
        bail!("Windows Y'CbCr output pools are not implemented yet")
    }
}

fn pixels(frame: &Frame, texture: wgpu::Texture) -> GpuPixels {
    match frame.pixel_format() {
        PixelFormat::Nv12 => GpuPixels::YCbCrBiPlanar {
            texture,
            coding: YCbCr {
                matrix: Matrix::Bt709,
                full_range: false,
                bits: 8,
            },
        },
        PixelFormat::Bgra8 | PixelFormat::Rgba10 => GpuPixels::Rgb(texture),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GraphicsDevice, OutputPool};
    use isocast_engine::FramePool;

    #[test]
    #[ignore = "requires an isolated Windows WARP/MF run"]
    fn idle_retirement_counts_native_com_and_actual_mf_inputs() -> Result<()> {
        let registry = isocast_surfaces::generation::Registry::default();
        let d = GraphicsDevice::open(
            isocast_surfaces::capture_adapter_luid()?,
            registry.register("device")?,
        )?;
        let raw = d.raw().clone(); // deliberately outlives every Rust device wrapper
        let mut pool = OutputPool::new(d.clone(), 160, 90)?;
        let frame = pool.draw(&mut |b, _| b.fill(128))?.context("no frame")?;
        let spec = isocast_engine::LiveVideoSpec {
            profile: isocast_protocol::api::H264Profile::High,
            width: 160,
            height: 90,
            fps: 10,
            bitrate_kbps: 500,
            constant_bitrate: false,
            keyframe_interval: 20,
            low_latency: true,
        };
        let mut mf = crate::MfEncoder::new(&d, &spec, crate::MfMode::Software)?;
        assert!(mf.try_encode(&frame, crate::now(), true)?);
        let (generation, owners) = registry.owners();
        assert_eq!(frame.generation().number(), generation);
        for kind in [
            "MF encoder worker",
            "MF converter",
            "MF in-flight sample",
            "output pool",
            "pooled texture",
        ] {
            assert!(owners.contains_key(kind), "{kind} missing: {owners:?}");
        }
        mf.finish()?;
        drop(mf);
        let error = registry
            .replace(Duration::ZERO, || Ok(()), |_| Ok(()), |_| unreachable!())
            .unwrap_err();
        assert!(error.to_string().contains("pooled texture"));
        assert!(frame.wait_ready(Duration::ZERO).is_err()); // refuse before touching its fence
        assert!(pool.take().is_err());
        drop((frame, pool, d));
        assert_eq!(
            registry.owners().1.into_keys().collect::<Vec<_>>(),
            ["D3D11 native device"]
        );
        drop(raw);
        assert_eq!(
            registry.replace(
                Duration::from_secs(2),
                || Ok(()),
                |_| Ok(()),
                |c| Ok(c.publish(|| {}))
            )?,
            generation + 1
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires a native DX12 GPU; run under gpu.lock"]
    fn pooled_monitor_imports_reuse_texture_wrappers_without_pinning_frames() -> Result<()> {
        let gpu = Gpu::new()?;
        let mut importer = Dx12Importer::new(&gpu)?;
        let mut pool = OutputPool::new(GraphicsDevice::new()?, 64, 64)?;
        let frames = (0..4)
            .map(|_| pool.take().map(|frame| frame.expect("four free slots")))
            .collect::<Result<Vec<_>>>()?;
        let mut textures = Vec::new();
        for _ in 0..32 {
            for frame in &frames {
                let imported = importer.import_cached(frame)?.expect("DX12 caches imports");
                let GpuPixels::Rgb(texture) = imported.pixels else {
                    panic!("BGRA pool must import as RGB")
                };
                if !textures.contains(&texture) {
                    textures.push(texture);
                }
            }
        }
        // 128 imports, but only four native/wgpu texture wrappers. A hit
        // waits on the producer fence whenever `ready_value` advances.
        assert_eq!(textures.len(), 4);
        assert_eq!(importer.surfaces.len(), 4);
        let first = frames[0].texture().as_raw();
        drop(frames);
        let reused = pool.take()?.expect("cache must not hold a frame lease");
        assert_eq!(reused.texture().as_raw(), first);
        Ok(())
    }

    #[test]
    fn surface_liveness_and_fence_wait_skip_redundant_work() {
        let handle = std::sync::Arc::new(());
        let weak = std::sync::Arc::downgrade(&handle);
        let t0 = Instant::now();
        assert!(surface_alive(&weak, t0, t0 + Duration::from_secs(1)));
        assert!(!surface_alive(&weak, t0, t0 + SURFACE_TTL));
        drop(handle);
        assert!(!surface_alive(&weak, t0, t0));

        assert!(!needs_fence_wait(0, 0));
        assert!(needs_fence_wait(1, 0));
        assert!(!needs_fence_wait(5, 5));
        assert!(!needs_fence_wait(3, 5));
        assert!(needs_fence_wait(6, 5));
    }

    #[test]
    fn pool_trim_keeps_warm_floor_busy_slots_and_video_support_fallback_codes() {
        use crate::frames::{
            IDLE_POOL_TTL, MAX_POOL_FRAMES, WARM_POOL_FRAMES, retry_without_video_support,
            trim_idle_pool,
        };
        use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_OUTOFMEMORY};
        use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_UNSUPPORTED};

        assert_eq!(MAX_POOL_FRAMES, 32);
        let t0 = Instant::now();
        let now = t0 + IDLE_POOL_TTL + Duration::from_secs(1);
        let mut entries: Vec<(usize, bool, Instant)> = (0..6)
            .map(|i| (i, true, t0 + Duration::from_millis(i as u64)))
            .collect();
        trim_idle_pool(&mut entries, now, |e| e.1, |e| e.2);
        assert_eq!(entries.len(), WARM_POOL_FRAMES);
        assert_eq!(
            entries.iter().map(|e| e.0).collect::<Vec<_>>(),
            [2, 3, 4, 5]
        );

        let mut mixed: Vec<(usize, bool, Instant)> = (0..7).map(|i| (i, i >= 5, t0)).collect();
        trim_idle_pool(&mut mixed, now, |e| e.1, |e| e.2);
        assert_eq!(
            mixed.iter().map(|e| e.0).collect::<Vec<_>>(),
            [0, 1, 2, 3, 4]
        );

        let mut fresh: Vec<(usize, bool, Instant)> = (0..6).map(|i| (i, true, now)).collect();
        trim_idle_pool(&mut fresh, now, |e| e.1, |e| e.2);
        assert_eq!(fresh.len(), 6);

        assert!(retry_without_video_support(E_INVALIDARG));
        assert!(retry_without_video_support(DXGI_ERROR_UNSUPPORTED));
        assert!(retry_without_video_support(E_FAIL));
        assert!(!retry_without_video_support(DXGI_ERROR_DEVICE_REMOVED));
        assert!(!retry_without_video_support(E_OUTOFMEMORY));
    }

    #[test]
    fn media_cpu_only_filters_transient_errors_and_evicts_oldest() {
        use std::collections::VecDeque;
        use std::path::PathBuf;

        use crate::media::{MAX_CPU_ONLY, record_cpu_only, should_decode_on_cpu};
        use windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED;
        use windows::Win32::Media::MediaFoundation::{
            MF_E_INVALIDMEDIATYPE, MF_E_SAMPLEALLOCATOR_EMPTY,
        };

        assert!(should_decode_on_cpu(
            &windows::core::Error::from_hresult(MF_E_INVALIDMEDIATYPE).into()
        ));
        assert!(!should_decode_on_cpu(
            &windows::core::Error::from_hresult(MF_E_SAMPLEALLOCATOR_EMPTY).into()
        ));
        assert!(!should_decode_on_cpu(
            &windows::core::Error::from_hresult(DXGI_ERROR_DEVICE_REMOVED).into()
        ));
        assert!(!should_decode_on_cpu(&anyhow::anyhow!(
            "media.frame: pool wait timed out"
        )));

        let mut cache = VecDeque::new();
        for i in 0..=MAX_CPU_ONLY {
            record_cpu_only(&mut cache, (PathBuf::from(format!("{i}.mp4")), 10, None, 1));
        }
        assert_eq!(cache.len(), MAX_CPU_ONLY);
        assert!(!cache.contains(&(PathBuf::from("0.mp4"), 10, None, 1)));
        assert!(cache.contains(&(PathBuf::from(format!("{MAX_CPU_ONLY}.mp4")), 10, None, 1)));
        assert!(!cache.contains(&(PathBuf::from("1.mp4"), 10, None, 2)));
        record_cpu_only(&mut cache, (PathBuf::from("1.mp4"), 10, None, 1));
        assert_eq!(cache.len(), MAX_CPU_ONLY);
        assert_eq!(cache.back().unwrap().0, PathBuf::from("1.mp4"));
    }

    #[test]
    fn vcam_feed_state_keeps_sequence_across_clear_and_enforces_order() {
        use crate::virtual_camera::FeedState;
        use isocast_engine::Time;
        use isocast_vcam_wire::{Header, Mode};

        let mode = Mode::new(640, 360, 30).unwrap();
        let mut state = FeedState::new();
        let (s1, p1) = state
            .advance(Time::from_nanos(100), Time::from_nanos(50))
            .unwrap();
        assert_eq!((s1, p1), (1, Time::from_nanos(100)));
        assert!(
            state
                .advance(Time::from_nanos(99), Time::from_nanos(200))
                .is_none()
        );
        assert!(state.clear().is_none());
        let (s2, p2) = state
            .advance(Time::from_nanos(100), Time::from_nanos(100))
            .unwrap();
        assert_eq!((s2, p2), (2, Time::from_nanos(101)));

        let h1 = Header {
            mode,
            repeated: false,
            sequence: s1,
            source_ns: 100,
            delivery_ns: p1.as_nanos(),
        };
        let h2 = Header {
            mode,
            repeated: true,
            sequence: s2,
            source_ns: 100,
            delivery_ns: p2.as_nanos(),
        };
        assert_eq!(Header::decode(&h1.encode(), None).unwrap(), h1);
        assert_eq!(Header::decode(&h2.encode(), Some(h1)).unwrap(), h2);
    }
}
