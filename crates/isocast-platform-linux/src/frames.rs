//! Bounded CPU frame pools, uploaded to Vulkan for compositing. Rendered
//! outputs keep their texture until the encoder reads them back.

use std::future::Future;
use std::pin::pin;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::task::{Context as TaskContext, Poll, Waker};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use isocast_engine::Time;
use isocast_engine::gpu::{FrameImporter, Gpu, GpuFrame, GpuPixels};
use isocast_engine::record::ProgramScaler;

use crate::LinuxPlatform;

const MAX_POOL_FRAMES: usize = 32;
/// Spare idle buffers kept in a pool after a burst; excess slots are trimmed
/// one per acquisition so normal jitter does not thrash allocations.
const IDLE_POOL_FRAMES: usize = 4;
const READBACK_TIMEOUT: Duration = Duration::from_secs(2);

/// The second field marks an estimated capture time on this delivery,
/// independent of any later reuse of the same storage by the pool.
#[derive(Clone)]
pub struct Frame(Arc<Storage>, bool);

impl Drop for Frame {
    fn drop(&mut self) {
        // When only the pool and this last handle remain, release any cached
        // CPU readback right away instead of keeping it while the slot is idle.
        if self.0.rendered && Arc::strong_count(&self.0) <= 2 {
            *self.0.readback.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
    }
}

struct CachedTexture {
    gpu: Gpu,
    texture: wgpu::Texture,
    uploaded: bool,
}

struct Storage {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    rendered: bool,
    /// Lock order: `readback` before `gpu`.
    readback: Mutex<Option<Arc<Vec<u8>>>>,
    gpu: Mutex<Option<CachedTexture>>,
    #[cfg(test)]
    uploads: AtomicU64,
    #[cfg(test)]
    readbacks: AtomicU64,
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut context = TaskContext::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        std::thread::yield_now();
    }
}

fn create_buffer_checked(gpu: &Gpu, desc: &wgpu::BufferDescriptor<'_>) -> Result<wgpu::Buffer> {
    let max = gpu.device.limits().max_buffer_size;
    ensure!(
        desc.size <= max,
        "GPU readback buffer size {} exceeds the GPU's limit of {max}",
        desc.size
    );
    let val_scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let oom_scope = gpu.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let buffer = gpu.device.create_buffer(desc);
    let oom = block_on(oom_scope.pop());
    let val = block_on(val_scope.pop());
    if let Some(err) = oom.or(val) {
        bail!(
            "GPU could not create {}-byte readback buffer: {err}",
            desc.size
        );
    }
    Ok(buffer)
}

fn pack_bgra(bytes: &[u8], stride: usize, row: usize, height: usize) -> Option<Arc<Vec<u8>>> {
    let len = row.checked_mul(height)?;
    let mut packed = Vec::new();
    packed.try_reserve_exact(len).ok()?;
    if stride == row {
        packed.extend_from_slice(&bytes[..len]);
    } else {
        for line in bytes.chunks_exact(stride).take(height) {
            packed.extend_from_slice(&line[..row]);
        }
    }
    Some(Arc::new(packed))
}

/// Owned by one synchronous reader. A failed mapping is never reused.
#[derive(Default)]
pub(crate) struct Readback(Option<Staging>);

struct Staging {
    device: wgpu::Device,
    buffer: wgpu::Buffer,
    send: mpsc::SyncSender<Result<(), wgpu::BufferAsyncError>>,
    receive: mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
}

/// Per output worker. Scale the canvas (or a CPU benchmark frame) before
/// readback so only the encoder's output size crosses back to the CPU.
pub(crate) struct EncoderInput {
    scaler: ProgramScaler<LinuxPlatform>,
    readback: Readback,
}

impl EncoderInput {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            scaler: ProgramScaler::new(LinuxPlatform, (width, height)),
            readback: Readback::default(),
        }
    }

    /// Matching frames are borrowed as-is. A full scaler pool is a drop;
    /// a failed draw, readback or color conversion is an encoder error.
    pub(crate) fn convert(
        &mut self,
        frame: &Frame,
        pts: Time,
        convert: impl FnOnce(&[u8], usize) -> Result<()>,
    ) -> Result<bool> {
        let Some(frame) = self.scaler.prepare(frame, pts)? else {
            return Ok(false);
        };
        frame.with_bgra(&mut self.readback, convert)??;
        Ok(true)
    }
}

impl Frame {
    pub(crate) fn mark_estimated_time(&mut self) {
        self.1 = true;
    }

    pub(crate) fn has_estimated_time(&self) -> bool {
        self.1
    }

    pub fn width(&self) -> u32 {
        self.0.width
    }

    pub fn height(&self) -> u32 {
        self.0.height
    }

    fn texture(&self, gpu: &Gpu, target: bool) -> Result<wgpu::Texture> {
        if target {
            // Re-rendering invalidates any cached CPU readback (lock order: readback before gpu).
            *self.0.readback.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
        let mut cached = self
            .0
            .gpu
            .lock()
            .map_err(|_| anyhow::anyhow!("Linux frame GPU lock poisoned"))?;
        if self.0.rendered && !target {
            ensure!(
                cached
                    .as_ref()
                    .is_some_and(|entry| entry.gpu.device == gpu.device),
                "rendered Linux frame belongs to an unavailable GPU; wait for a new picture"
            );
        }
        if cached
            .as_ref()
            .is_none_or(|entry| entry.gpu.device != gpu.device)
        {
            // Synthetic source pools outlive a lost device. Recreate their
            // textures for the replacement compositor, never submit a texture
            // from a different device to its queue.
            let texture = gpu.create_texture_checked(&wgpu::TextureDescriptor {
                label: Some("Linux BGRA frame"),
                size: wgpu::Extent3d {
                    width: self.width(),
                    height: self.height(),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Bgra8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })?;
            *cached = Some(CachedTexture {
                gpu: gpu.clone(),
                texture,
                uploaded: false,
            });
        }
        let entry = cached.as_mut().expect("created texture");
        if !self.0.rendered && !target && !entry.uploaded {
            // Storage::pixels is immutable while shared; upload once per draw
            // and device, under the lock so concurrent importers share it.
            gpu.queue.write_texture(
                entry.texture.as_image_copy(),
                &self.0.pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.width() * 4),
                    rows_per_image: Some(self.height()),
                },
                entry.texture.size(),
            );
            entry.uploaded = true;
            #[cfg(test)]
            self.0.uploads.fetch_add(1, Ordering::Relaxed);
        }
        Ok(entry.texture.clone())
    }

    /// Packed BGRA. A CPU source needs no GPU round trip. Render targets
    /// are handed here only after the engine's compositor fence completes.
    pub fn read_bgra(&self) -> Result<Vec<u8>> {
        let row = self.width() as usize * 4;
        self.with_bgra(&mut Readback::default(), |bytes, stride| {
            if stride == row {
                return bytes.to_vec();
            }
            let mut packed = Vec::with_capacity(row * self.height() as usize);
            for line in bytes.chunks_exact(stride) {
                packed.extend_from_slice(&line[..row]);
            }
            packed
        })
    }

    pub(crate) fn with_bgra<T>(
        &self,
        readback: &mut Readback,
        consume: impl FnOnce(&[u8], usize) -> T,
    ) -> Result<T> {
        let row = self.width() * 4;
        let row_usize = row as usize;
        if !self.0.rendered {
            return Ok(consume(&self.0.pixels, row_usize));
        }
        // Serialize readbacks of one rendered frame so concurrent outputs
        // (recording, stream, virtual camera, preview) share a single GPU copy.
        let mut cached_readback = self.0.readback.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(bytes) = cached_readback.clone() {
            drop(cached_readback);
            return Ok(consume(&bytes, row_usize));
        }
        let (gpu, texture) = self
            .0
            .gpu
            .lock()
            .map_err(|_| anyhow::anyhow!("Linux frame GPU lock poisoned"))?
            .as_ref()
            .map(|entry| (entry.gpu.clone(), entry.texture.clone()))
            .context("frame was never rendered")?;
        let padded =
            row.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let size = u64::from(padded) * u64::from(self.height());
        let staging = match readback
            .0
            .take()
            .filter(|s| s.device == gpu.device && s.buffer.size() == size)
        {
            Some(staging) => staging,
            None => {
                let buffer = create_buffer_checked(
                    &gpu,
                    &wgpu::BufferDescriptor {
                        label: Some("Linux BGRA readback"),
                        size,
                        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                        mapped_at_creation: false,
                    },
                )?;
                let (send, receive) = mpsc::sync_channel(1);
                Staging {
                    device: gpu.device.clone(),
                    buffer,
                    send,
                    receive,
                }
            }
        };
        let buffer = &staging.buffer;
        let mut commands = gpu.device.create_command_encoder(&Default::default());
        commands.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(self.height()),
                },
            },
            texture.size(),
        );
        let submission = gpu.queue.submit([commands.finish()]);
        let send = staging.send.clone();
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = send.send(result);
            });
        wait_for_map(&gpu.device, submission, &staging.receive)?;
        #[cfg(test)]
        self.0.readbacks.fetch_add(1, Ordering::Relaxed);
        let mapped = buffer
            .slice(..)
            .get_mapped_range()
            .context("mapping Linux frame readback")?;
        // Only pay for a cached CPU copy when another holder (beyond the pool
        // and this caller) may also read the same rendered frame back.
        if Arc::strong_count(&self.0) > 2
            && let Some(packed) =
                pack_bgra(&mapped, padded as usize, row_usize, self.height() as usize)
        {
            *cached_readback = Some(packed.clone());
            drop(mapped);
            buffer.unmap();
            readback.0 = Some(staging);
            drop(cached_readback);
            return Ok(consume(&packed, row_usize));
        }
        let result = consume(&mapped, padded as usize);
        drop(mapped);
        buffer.unmap();
        readback.0 = Some(staging);
        Ok(result)
    }
}

fn wait_for_map(
    device: &wgpu::Device,
    submission: wgpu::SubmissionIndex,
    receive: &mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
) -> Result<()> {
    let deadline = Instant::now() + READBACK_TIMEOUT;
    let mut wait_for = Some(submission);
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .context("Linux frame readback callback timed out")?;
        let polled = if let Some(index) = wait_for.take() {
            device.poll(wgpu::PollType::Wait {
                submission_index: Some(index),
                timeout: Some(remaining),
            })
        } else {
            device.poll(wgpu::PollType::Poll)
        };
        match polled {
            Ok(_) => {}
            Err(wgpu::PollError::Timeout) => bail!("Linux frame readback GPU wait timed out"),
            Err(err) => return Err(err).context("Linux frame readback GPU wait"),
        }
        match receive.try_recv() {
            Ok(mapped) => return Ok(mapped?),
            Err(mpsc::TryRecvError::Disconnected) => {
                bail!("Linux frame readback callback disconnected");
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        let pause = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(1));
        if pause.is_zero() {
            bail!("Linux frame readback callback timed out");
        }
        match receive.recv_timeout(pause) {
            Ok(mapped) => return Ok(mapped?),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!("Linux frame readback callback disconnected");
            }
        }
    }
}

pub struct FramePool {
    width: u32,
    height: u32,
    len: usize,
    buffers: Vec<Arc<Storage>>,
}

impl FramePool {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        ensure!(
            width > 0 && height > 0,
            "frame pool: dimensions must be positive"
        );
        // Matches the compositor's portable device limit and also bounds
        // every row-size conversion and allocation below.
        ensure!(
            width <= 8192 && height <= 8192,
            "frame pool: dimensions exceed 8192x8192"
        );
        Ok(Self {
            width,
            height,
            len: width as usize * height as usize * 4,
            buffers: Vec::new(),
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn free(&mut self) -> Result<Option<&mut Arc<Storage>>> {
        if let Some(index) = self
            .buffers
            .iter()
            .position(|frame| Arc::strong_count(frame) == 1)
        {
            let idle = self
                .buffers
                .iter()
                .filter(|frame| Arc::strong_count(frame) == 1)
                .count();
            if idle > IDLE_POOL_FRAMES + 1
                && let Some(extra) = self
                    .buffers
                    .iter()
                    .rposition(|frame| Arc::strong_count(frame) == 1)
                && extra != index
            {
                self.buffers.swap_remove(extra);
            }
            return Ok(Some(&mut self.buffers[index]));
        }
        if self.buffers.len() == MAX_POOL_FRAMES {
            return Ok(None);
        }
        self.buffers.push(Arc::new(Storage {
            width: self.width,
            height: self.height,
            pixels: Vec::new(),
            rendered: false,
            readback: Mutex::new(None),
            gpu: Mutex::new(None),
            #[cfg(test)]
            uploads: AtomicU64::new(0),
            #[cfg(test)]
            readbacks: AtomicU64::new(0),
        }));
        Ok(self.buffers.last_mut())
    }
}

impl isocast_engine::FramePool for FramePool {
    type Frame = Frame;

    fn draw(&mut self, draw: &mut dyn FnMut(&mut [u8], usize)) -> Result<Option<Frame>> {
        let len = self.len;
        let Some(buffer) = self.free()? else {
            return Ok(None);
        };
        let storage = Arc::get_mut(buffer).context("Linux frame pool: buffer is still shared")?;
        if storage.pixels.is_empty() {
            storage
                .pixels
                .try_reserve_exact(len)
                .context("allocating Linux CPU frame")?;
            storage.pixels.resize(len, 0);
        }
        storage.rendered = false;
        *storage
            .readback
            .get_mut()
            .unwrap_or_else(|p| p.into_inner()) = None;
        if let Some(cached) = storage.gpu.get_mut().unwrap_or_else(|p| p.into_inner()) {
            cached.uploaded = false;
        }
        draw(&mut storage.pixels, storage.width as usize * 4);
        Ok(Some(Frame(buffer.clone(), false)))
    }

    fn take(&mut self) -> Result<Option<Frame>> {
        let Some(buffer) = self.free()? else {
            return Ok(None);
        };
        let storage = Arc::get_mut(buffer).context("Linux frame pool: buffer is still shared")?;
        storage.pixels = Vec::new();
        storage.rendered = true;
        *storage
            .readback
            .get_mut()
            .unwrap_or_else(|p| p.into_inner()) = None;
        if let Some(cached) = storage.gpu.get_mut().unwrap_or_else(|p| p.into_inner()) {
            cached.uploaded = false;
        }
        Ok(Some(Frame(buffer.clone(), false)))
    }
}

pub struct Importer(pub Gpu);

impl FrameImporter for Importer {
    type Frame = Frame;

    fn import(&mut self, frame: &Frame) -> Result<GpuFrame> {
        let texture = frame.texture(&self.0, false)?;
        Ok(GpuFrame {
            width: frame.width(),
            height: frame.height(),
            pixels: if frame.0.rendered {
                GpuPixels::Premultiplied(texture)
            } else {
                GpuPixels::Rgb(texture)
            },
        })
    }

    fn target(&mut self, frame: &Frame) -> Result<wgpu::Texture> {
        ensure!(
            frame.0.rendered,
            "Linux frame target must come from FramePool::take"
        );
        frame.texture(&self.0, true)
    }

    fn import_cached(&mut self, frame: &Frame) -> Result<Option<GpuFrame>> {
        self.import(frame).map(Some)
    }

    fn target_cached(&mut self, frame: &Frame) -> Result<Option<wgpu::Texture>> {
        self.target(frame).map(Some)
    }

    fn ycbcr_target(&mut self, _frame: &Frame) -> Result<(wgpu::Texture, wgpu::Texture)> {
        bail!("Linux bootstrap uses BGRA targets; YCbCr GPU targets are not supported")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_engine::FramePool as _;

    #[test]
    fn pool_is_bounded_and_does_not_reuse_live_pixels() {
        let mut pool = FramePool::new(16, 16).unwrap();
        let frames: Vec<_> = (0..MAX_POOL_FRAMES)
            .map(|n| {
                pool.draw(&mut |pixels, _| pixels.fill(n as u8))
                    .unwrap()
                    .unwrap()
            })
            .collect();
        assert!(pool.take().unwrap().is_none());
        for (n, frame) in frames.iter().enumerate() {
            assert!(frame.read_bgra().unwrap().iter().all(|v| *v == n as u8));
        }
        drop(frames);
        assert!(pool.take().unwrap().is_some());
    }

    #[test]
    fn render_targets_do_not_keep_cpu_pixels() {
        let mut pool = FramePool::new(16, 16).unwrap();
        let target = pool.take().unwrap().unwrap();
        assert_eq!(target.0.pixels.capacity(), 0);
        drop(target);
        let source = pool
            .draw(&mut |pixels, _| pixels.fill(42))
            .unwrap()
            .unwrap();
        assert_eq!(source.read_bgra().unwrap(), vec![42; 16 * 16 * 4]);
        drop(source);
        let target = pool.take().unwrap().unwrap();
        assert_eq!(target.0.pixels.capacity(), 0);
    }

    #[test]
    fn vulkan_target_readback_preserves_bgra_and_row_padding() {
        let gpu = Gpu::new().unwrap();
        let mut importer = Importer(gpu.clone());
        let frame = FramePool::new(18, 10).unwrap().take().unwrap().unwrap();
        let texture = importer.target(&frame).unwrap();
        let view = texture.create_view(&Default::default());
        let mut commands = gpu.device.create_command_encoder(&Default::default());
        {
            let _pass = commands.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Linux readback test"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 1.0,
                            g: 0.0,
                            b: 0.0,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
        }
        gpu.queue.submit([commands.finish()]);
        let pixels = frame.read_bgra().unwrap();
        assert_eq!(pixels.len(), 18 * 10 * 4);
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [0, 0, 255, 255])
        );
        // The encoder gets the composited picture fitted into its own
        // target, with black bars rather than a stretched red square.
        let mut input = EncoderInput::new(16, 16);
        let converted = input
            .convert(&frame, Time::from_nanos(0), |bytes, stride| {
                let center = 8 * stride + 8 * 4;
                assert_eq!(&bytes[..4], &[0, 0, 0, 255]);
                assert_eq!(&bytes[center..center + 4], &[0, 0, 255, 255]);
                assert_eq!(&bytes[15 * stride..][..4], &[0, 0, 0, 255]);
                Ok(())
            })
            .unwrap();
        assert!(converted);
    }

    #[test]
    fn pool_shrinks_idle_buffers_after_burst() {
        let mut pool = FramePool::new(16, 16).unwrap();
        let frames: Vec<_> = (0..MAX_POOL_FRAMES)
            .map(|_| pool.take().unwrap().unwrap())
            .collect();
        assert_eq!(pool.buffers.len(), MAX_POOL_FRAMES);
        drop(frames);
        for _ in 0..MAX_POOL_FRAMES {
            let _frame = pool.take().unwrap().unwrap();
        }
        assert_eq!(pool.buffers.len(), IDLE_POOL_FRAMES + 1);
    }

    #[test]
    fn cpu_frame_uploads_once_and_shared_render_readback_is_cached() {
        let gpu = Gpu::new().unwrap();
        let mut a = Importer(gpu.clone());
        let mut b = Importer(gpu.clone());
        let mut pool = FramePool::new(18, 10).unwrap();
        let frame = pool.draw(&mut |pixels, _| pixels.fill(7)).unwrap().unwrap();
        a.import(&frame).unwrap();
        b.import(&frame).unwrap();
        b.import_cached(&frame).unwrap();
        assert_eq!(frame.0.uploads.load(Ordering::Relaxed), 1);
        drop(frame);
        let recycled = pool.draw(&mut |pixels, _| pixels.fill(9)).unwrap().unwrap();
        a.import(&recycled).unwrap();
        assert_eq!(recycled.0.uploads.load(Ordering::Relaxed), 2);
        drop(recycled);

        let rendered = pool.take().unwrap().unwrap();
        let shared = rendered.clone();
        let texture = a.target(&rendered).unwrap();
        let view = texture.create_view(&Default::default());
        let mut commands = gpu.device.create_command_encoder(&Default::default());
        {
            let _pass = commands.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Linux shared readback test"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::GREEN),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
        }
        gpu.queue.submit([commands.finish()]);
        let first = rendered.read_bgra().unwrap();
        let second = shared.read_bgra().unwrap();
        assert_eq!(first, second);
        assert_eq!(rendered.0.readbacks.load(Ordering::Relaxed), 1);
        drop((rendered, shared));
        let next = pool.take().unwrap().unwrap();
        assert!(next.0.readback.lock().unwrap().is_none());
        assert!(
            create_buffer_checked(
                &gpu,
                &wgpu::BufferDescriptor {
                    label: Some("oversized"),
                    size: gpu.device.limits().max_buffer_size.saturating_add(1),
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                },
            )
            .is_err()
        );
    }
}
