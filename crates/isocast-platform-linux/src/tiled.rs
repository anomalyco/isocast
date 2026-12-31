//! Import single-plane, implicitly synchronized DRM-modifier images on the
//! *engine* Vulkan device. Only the staging buffer is visible to wgpu's
//! tracker; native commands acquire and release the foreign image in GENERAL.
use std::ffi::c_void;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use crate::pipewire_video::timed;
use anyhow::{Context, Result, ensure};
use isocast_engine::gpu::Gpu;
use pipewire::spa::{param::video::VideoFormat, pod::Pod};
use wgpu::hal::Device as _;
use wgpu::hal::api::Vulkan;

/// SPA_FORMAT_VIDEO_deviceId (newer than the minimum PipeWire headers).
pub(super) const DEVICE_ID: u32 = 0x20016;
/// VK_MAKE_API_VERSION(0, 1, 1, 0): required for `fp_v1_1()` and
/// `VK_EXT_queue_family_foreign`.
const VK_API_VERSION_1_1: u32 = (1 << 22) | (1 << 12);
const REQUIRED_EXTENSIONS: [&std::ffi::CStr; 2] = [
    c"VK_EXT_queue_family_foreign",
    c"VK_EXT_physical_device_drm",
];
const GPU_WAIT: Duration = Duration::from_secs(5);
static FAULTED: AtomicBool = AtomicBool::new(false);

pub(super) fn disable_after_fault() {
    FAULTED.store(true, Ordering::Release);
}

fn enabled() -> bool {
    !FAULTED.load(Ordering::Acquire)
        && std::env::var_os("ISOCAST_DISABLE_TILED_DMABUF").as_deref()
            != Some(std::ffi::OsStr::new("1"))
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Modifier {
    pub value: u64,
    pub width: u32,
    pub height: u32,
}

unsafe extern "C" {
    fn iso_tiled_available() -> i32;
    fn iso_tiled_render_node(
        phys: *const c_void,
        get: *const c_void,
        major: *mut u32,
        minor: *mut u32,
    ) -> i32;
    fn iso_tiled_modifiers(
        phys: *const c_void,
        formats: *const c_void,
        images: *const c_void,
        bgra: i32,
        out: *mut Modifier,
        cap: u32,
    ) -> u32;
    fn iso_tiled_copy(
        cmd: *const c_void,
        barriers: *const c_void,
        copy: *const c_void,
        family: u32,
        image: *const c_void,
        buffer: *const c_void,
        w: u32,
        h: u32,
    );
    fn iso_tiled_transfer_to_host(cmd: *const c_void, barriers: *const c_void);
}

pub(super) fn open_device(
    adapter: &wgpu::Adapter,
    desc: &wgpu::DeviceDescriptor<'_>,
) -> Option<(wgpu::Device, wgpu::Queue)> {
    let feature = wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF;
    // SAFETY: compile-time header check, no arguments.
    if !enabled() || unsafe { iso_tiled_available() } == 0 || !adapter.features().contains(feature)
    {
        return None;
    }
    let mut desc = desc.clone();
    desc.required_features |= feature;
    let opened = {
        // SAFETY: no ownership of the adapter is taken. Only add advertised
        // extensions; the underlying device is adopted by this same adapter.
        let hal = unsafe { adapter.as_hal::<Vulkan>() }?;
        if hal.shared_instance().instance_api_version() < VK_API_VERSION_1_1
            || hal.physical_device_capabilities().properties().api_version < VK_API_VERSION_1_1
        {
            return None;
        }
        if !REQUIRED_EXTENSIONS
            .iter()
            .all(|ext| hal.physical_device_capabilities().supports_extension(ext))
        {
            return None;
        }
        // SAFETY: only append extensions whose availability was checked on
        // this adapter; preserve the feature chain, queue setup and limits.
        unsafe {
            hal.open_with_callback(
                desc.required_features,
                &desc.required_limits,
                &desc.memory_hints,
                Some(Box::new(|args| {
                    for ext in REQUIRED_EXTENSIONS {
                        if !args.extensions.contains(&ext) {
                            args.extensions.push(ext);
                        }
                    }
                })),
            )
        }
        .ok()?
    };
    // SAFETY: `opened` came from this adapter with exactly desc's features
    // and limits. Ownership of that device and queue is transferred once.
    unsafe { adapter.create_device_from_hal::<Vulkan>(opened, &desc) }.ok()
}

pub(super) fn device_id(pod: &Pod) -> Result<Option<u64>> {
    use pipewire::spa::{sys, utils::Id};
    let Some(prop) = pod.as_object()?.find_prop(Id(DEVICE_ID)) else {
        return Ok(None);
    };
    let mut value = prop.value();
    // EnumFormat can carry bare Bytes, but spa_pod_filter wraps the same
    // value in Choice(None, Bytes) on the negotiated Format. Never use the
    // default of an unfixed choice as proof of the exporting device.
    if value.is_choice() {
        let (mut count, mut kind) = (0, 0);
        // SAFETY: is_choice checked the choice-body size. get_values writes
        // the number of complete elements and points inside the borrowed pod.
        let child = unsafe { sys::spa_pod_get_values(value.as_raw_ptr(), &mut count, &mut kind) };
        ensure!(
            kind == sys::SPA_CHOICE_None && count == 1,
            "PipeWire DRM device id is not fixed"
        );
        // SAFETY: one complete element is present in this live choice.
        value = unsafe { Pod::from_raw(child) };
    }
    let bytes = value
        .get_bytes()
        .context("PipeWire DRM device id is not Bytes")?;
    Ok(Some(u64::from_ne_bytes(
        bytes
            .try_into()
            .context("PipeWire DRM device id is not a Linux dev_t")?,
    )))
}

#[derive(Clone, Copy)]
pub(super) enum Identity {
    Single,
    Matched(u64),
}

fn offer_identity(
    sole: bool,
    advertised: &[u64],
    same_device: impl Fn(u64) -> bool,
) -> Option<Identity> {
    if let Some(&id) = advertised.iter().find(|&&id| same_device(id)) {
        Some(Identity::Matched(id))
    } else if advertised.is_empty() && sole {
        Some(Identity::Single)
    } else {
        None
    }
}

pub(super) struct Importer {
    gpu: Gpu,
    device_path: std::path::PathBuf,
    driver: String,
    bgra: Vec<Modifier>,
    rgba: Vec<Modifier>,
    staging: Option<wgpu::Buffer>,
    // The raw encoder does not track these resources. Keep both alive if a
    // submission panics or its fence times out; never destroy them in flight.
    pending: Option<(Arc<Imported>, wgpu::Buffer)>,
}

impl Importer {
    pub fn probe() -> Option<Self> {
        // SAFETY: compile-time header check, no arguments.
        if !enabled() || unsafe { iso_tiled_available() } == 0 {
            return None;
        }
        // A headless/test machine with no render node does not need a GPU
        // just to capture a MemFd or LINEAR stream.
        if !Path::new("/sys/class/drm")
            .read_dir()
            .ok()?
            .flatten()
            .any(|e| e.file_name().as_encoded_bytes().starts_with(b"renderD"))
        {
            return None;
        }
        let gpu = Gpu::for_platform(&crate::LinuxPlatform).ok()?;
        if !gpu
            .device
            .features()
            .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
        {
            return None;
        }
        // SAFETY: Vulkan guard and borrowed instance outlive the queries;
        // ash dispatchable handles are repr(transparent) native pointers.
        let hal = unsafe { gpu.device.as_hal::<Vulkan>() }?;
        let shared = hal.shared_instance();
        if shared.instance_api_version() < VK_API_VERSION_1_1 {
            return None;
        }
        let handle = hal.raw_physical_device();
        // SAFETY: `handle` belongs to `shared`'s live Vulkan 1.0+ instance;
        // check the device version before touching any `fp_v1_1()` symbol.
        let device_api_version = unsafe {
            shared
                .raw_instance()
                .get_physical_device_properties(handle)
                .api_version
        };
        if device_api_version < VK_API_VERSION_1_1 {
            return None;
        }
        let enabled_exts = hal.enabled_device_extensions();
        if !REQUIRED_EXTENSIONS
            .iter()
            .all(|ext| enabled_exts.contains(ext))
        {
            return None;
        }
        let phys = std::ptr::from_ref(&handle).cast();
        let fp = shared.raw_instance().fp_v1_1();
        let (mut major, mut minor) = (0, 0);
        if unsafe {
            iso_tiled_render_node(
                phys,
                fp.get_physical_device_properties2 as _,
                &mut major,
                &mut minor,
            )
        } == 0
        {
            return None;
        }
        let device = std::fs::canonicalize(format!("/sys/dev/char/{major}:{minor}/device")).ok()?;
        let driver = std::fs::canonicalize(device.join("driver"))
            .ok()?
            .file_name()?
            .to_str()?
            .to_owned();
        let mods = |bgra| {
            let mut out = vec![Modifier::default(); 64];
            // SAFETY: the C query writes at most cap initialized Modifier records.
            let count = unsafe {
                iso_tiled_modifiers(
                    phys,
                    fp.get_physical_device_format_properties2 as _,
                    fp.get_physical_device_image_format_properties2 as _,
                    bgra,
                    out.as_mut_ptr(),
                    out.len() as u32,
                )
            };
            out.truncate(count as usize);
            out
        };
        let (bgra, rgba) = (mods(1), mods(0));
        drop(hal);
        if bgra.is_empty() && rgba.is_empty() {
            return None;
        }
        Some(Self {
            gpu,
            device_path: device,
            driver,
            bgra,
            rgba,
            staging: None,
            pending: None,
        })
    }

    pub fn identity(&self, advertised: &[u64]) -> Option<Identity> {
        // A producer can name either the primary or render node. Compare
        // their physical sysfs devices; bind the offer to the producer's id.
        offer_identity(self.sole_gpu(), advertised, |id| self.same_device(id))
    }

    pub fn same_device(&self, id: u64) -> bool {
        let (major, minor) = (libc::major(id), libc::minor(id));
        let node = std::path::PathBuf::from(format!("/sys/dev/char/{major}:{minor}"));
        std::fs::canonicalize(node.join("subsystem"))
            .is_ok_and(|s| s == Path::new("/sys/class/drm"))
            && std::fs::canonicalize(node.join("device")).is_ok_and(|d| d == self.device_path)
    }

    fn sole_gpu(&self) -> bool {
        sole_render_gpu(Path::new("/sys/class/drm"), &self.device_path)
    }
    pub fn modifiers(&self, pixels: VideoFormat) -> &[Modifier] {
        match pixels {
            VideoFormat::BGRA | VideoFormat::BGRx => &self.bgra,
            VideoFormat::RGBA | VideoFormat::RGBx => &self.rgba,
            _ => &[],
        }
    }

    pub fn check_fd(&self, fd: BorrowedFd<'_>, identity: Identity) -> Result<()> {
        if let Identity::Matched(id) = identity {
            ensure!(
                self.same_device(id),
                "DMA-BUF exporter device {id} does not match the compositor GPU ({})",
                self.driver
            );
            return Ok(());
        }
        // exp_name is a driver name, NOT a physical-device identity. This
        // branch is only reachable when all DRM render nodes resolve to one GPU.
        ensure!(
            self.sole_gpu(),
            "DMA-BUF exporter could not be matched to a single compositor GPU ({})",
            self.driver
        );
        let fdinfo = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))
            .context("reading DMA-BUF /proc/self/fdinfo")?;
        let exporters: Vec<&str> = fdinfo
            .lines()
            .filter_map(|l| l.strip_prefix("exp_name:"))
            .map(str::trim)
            .collect();
        ensure!(
            exporters
                .iter()
                .any(|exporter| driver_matches_exporter(&self.driver, exporter)),
            "DMA-BUF exporter {exporters:?} does not match the compositor GPU driver {:?}",
            self.driver
        );
        Ok(())
    }

    pub fn import(
        &self,
        fd: BorrowedFd<'_>,
        plane: Plane,
        pixels: VideoFormat,
        (w, h): (u32, u32),
    ) -> Result<Imported> {
        self.gpu.check_texture_size(w, h)?;
        ensure!(
            self.modifiers(pixels)
                .iter()
                .any(|m| m.value == plane.modifier && w <= m.width && h <= m.height),
            "unoffered DRM format/modifier/extent"
        );
        ensure!(
            plane.stride >= u64::from(w) * 4,
            "invalid tiled DMA-BUF stride"
        );
        // SAFETY: SEEK_END is the exporter's size query. Enforce the
        // conservative pitched-plane lower bound against truncated buffers;
        // Vulkan validates the modifier-specific layout on import.
        let size = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
        ensure!(
            plane.fits(h, size),
            "tiled plane offset + stride × height exceeds the DMA-BUF"
        );
        let desc = wgpu::hal::TextureDescriptor {
            label: Some("portal DMA-BUF"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: match pixels {
                VideoFormat::BGRA | VideoFormat::BGRx => wgpu::TextureFormat::Bgra8Unorm,
                _ => wgpu::TextureFormat::Rgba8Unorm,
            },
            usage: wgpu::TextureUses::COPY_SRC,
            memory_flags: wgpu::hal::MemoryFlags::empty(),
            view_formats: vec![],
        };
        // SAFETY: validated against the exact supported single-plane pair;
        // Vulkan consumes only our duplicate, never PipeWire's descriptor.
        let hal = unsafe { self.gpu.device.as_hal::<Vulkan>() }.context("Vulkan device lost")?;
        let texture = unsafe {
            hal.texture_from_dmabuf_fd(
                fd.try_clone_to_owned()?,
                &desc,
                plane.modifier,
                plane.stride,
                plane.offset,
            )
        }
        .context("importing tiled screen DMA-BUF")?;
        // We retain the native image rather than putting it in the wgpu
        // tracker. Balance the raw texture accounting with destroy_texture.
        unsafe { hal.add_raw_texture(&texture) };
        Ok(Imported {
            device: self.gpu.device.clone(),
            texture: Some(texture),
            plane,
        })
    }

    pub fn read<T>(
        &mut self,
        image: &Arc<Imported>,
        (w, h): (u32, u32),
        waited: &mut Option<Duration>,
        consume: impl FnOnce(&[u8]) -> T,
    ) -> Result<T> {
        ensure!(
            !self.in_flight(),
            "previous tiled DMA-BUF readback is still in flight"
        );
        let size = u64::from(w) * u64::from(h) * 4;
        let device = &self.gpu.device;
        // Take the staging buffer so a failed wait, mapping or panic never
        // leaves an uncertain buffer behind to be reused.
        let buffer = match self.staging.take().filter(|b| b.size() == size) {
            Some(buffer) => buffer,
            None => {
                let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("tiled screen readback"),
                    size,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: true,
                });
                buffer.unmap(); // wgpu must not insert a deferred zero-fill after our native copy.
                // unmap() queues a staging upload on some memory types. Flush it
                // once, before handing this allocation to the raw command stream.
                let init = self.gpu.queue.submit([]);
                timed(waited, || {
                    device.poll(wgpu::PollType::Wait {
                        submission_index: Some(init),
                        timeout: Some(GPU_WAIT),
                    })
                })
                .context("waiting for tiled staging initialization")?;
                buffer
            }
        };
        // SAFETY: both resources are from this device. Only the specified
        // native image is transferred; wgpu owns encoding and submission.
        let commands = raw_commands(device, &buffer, |hal, dst, cmd| unsafe {
            let fp = hal.raw_device().fp_v1_0();
            let src = image.texture.as_ref().unwrap().raw_handle();
            iso_tiled_copy(
                std::ptr::from_ref(&cmd.raw_handle()).cast(),
                fp.cmd_pipeline_barrier as _,
                fp.cmd_copy_image_to_buffer as _,
                hal.queue_family_index(),
                std::ptr::from_ref(&src).cast(),
                std::ptr::from_ref(&dst.raw_handle()).cast(),
                w,
                h,
            );
        })?;
        self.pending = Some((Arc::clone(image), buffer.clone()));
        let submission = self.gpu.queue.submit([commands]);
        timed(waited, || {
            device.poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(GPU_WAIT),
            })
        })
        .context("waiting for tiled copy and release to the exporter")?;
        self.pending = None;
        // The buffer is untracked by wgpu for this copy. Do not request CPU
        // mapping (including cache invalidation) until the native write ends.
        let (tx, rx) = mpsc::sync_channel(1);
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        timed(waited, || wait_mapped(device, &rx, GPU_WAIT))?;
        let unmap = Unmap(&buffer);
        let result = {
            let mapped = buffer.slice(..).get_mapped_range()?;
            consume(&mapped)
        };
        drop(unmap);
        self.staging = Some(buffer);
        Ok(result)
    }

    pub fn in_flight(&self) -> bool {
        self.pending.is_some()
    }

    pub fn retire(&mut self) {
        if let Some(resources) = self.pending.take() {
            // On a lost/wedged device the callback may be discarded instead
            // of running. Pin this one uncertain submission rather than free
            // native memory that may still be accessed by the GPU.
            let keep = std::mem::ManuallyDrop::new(resources);
            self.gpu
                .queue
                .on_submitted_work_done(move || drop(std::mem::ManuallyDrop::into_inner(keep)));
        }
    }
}

impl Drop for Importer {
    fn drop(&mut self) {
        self.retire();
    }
}

struct Unmap<'a>(&'a wgpu::Buffer);

impl Drop for Unmap<'_> {
    fn drop(&mut self) {
        self.0.unmap();
    }
}

fn wait_mapped(
    device: &wgpu::Device,
    rx: &mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut backoff = Duration::from_micros(100);
    loop {
        device.poll(wgpu::PollType::Poll)?;
        match rx.try_recv() {
            Ok(result) => return result.map_err(Into::into),
            Err(mpsc::TryRecvError::Disconnected) => {
                anyhow::bail!("tiled readback map callback was dropped");
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "mapping completed tiled copy timed out"
        );
        // Another thread's submission on the shared queue may defer the map
        // callback past a single non-blocking poll; wait briefly and re-poll.
        match rx.recv_timeout(backoff.min(remaining)) {
            Ok(result) => return result.map_err(Into::into),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("tiled readback map callback was dropped");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                backoff = (backoff * 2).min(Duration::from_millis(2));
            }
        }
    }
}

fn sole_render_gpu(drm_dir: &Path, device_path: &Path) -> bool {
    let Ok(entries) = drm_dir.read_dir() else {
        return false;
    };
    let mut found = false;
    for entry in entries {
        let Ok(entry) = entry else { return false };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return false;
        };
        // Ignore render-less display-only cardN nodes (simpledrm, evdi, vkms,
        // BMC) that cannot export tiled GPU DMA-BUFs.
        let is_render = name.strip_prefix("renderD").is_some_and(|n| {
            !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u32>().is_ok()
        });
        if is_render {
            if !std::fs::canonicalize(entry.path().join("device")).is_ok_and(|d| d == device_path) {
                return false;
            }
            found = true;
        }
    }
    found
}

fn driver_matches_exporter(driver: &str, exporter: &str) -> bool {
    // On Linux 7.x, nvidia-drm exports PRIME DMA-BUFs with `exp_name: drm`
    // (from drm_gem_prime_export's module name) or `nvidia_drm` on some
    // builds; callers only reach this on a single-render-GPU host for a
    // non-linear modifier already advertised by the engine's Vulkan device.
    exporter == driver
        || matches!(
            (driver, exporter),
            ("nvidia", "nvidia-drm" | "nvidia_drm" | "NVIDIA" | "drm")
                | ("virtio-pci", "virtio_gpu")
        )
        || (driver.len() == exporter.len()
            && driver
                .bytes()
                .zip(exporter.bytes())
                .all(|(a, b)| a == b || (matches!(a, b'-' | b'_') && matches!(b, b'-' | b'_'))))
}

// wgpu-core forbids mixing its commands with raw Vulkan on one encoder.
fn raw_commands(
    device: &wgpu::Device,
    buffer: &wgpu::Buffer,
    record: impl FnOnce(
        &wgpu::hal::vulkan::Device,
        &wgpu::hal::vulkan::Buffer,
        &mut wgpu::hal::vulkan::CommandEncoder,
    ),
) -> Result<wgpu::CommandBuffer> {
    let mut encoder = device.create_command_encoder(&Default::default());
    // SAFETY: the handles are borrowed from the same device. `record` only
    // appends native commands to this active encoder; wgpu ends and submits it.
    unsafe {
        let hal = device.as_hal::<Vulkan>().context("not Vulkan")?;
        let dst = buffer.as_hal::<Vulkan>().context("not a Vulkan buffer")?;
        encoder.as_hal_mut::<Vulkan, _, _>(|cmd| -> Result<()> {
            let cmd = cmd.context("no Vulkan command encoder")?;
            record(&hal, &dst, cmd);
            iso_tiled_transfer_to_host(
                std::ptr::from_ref(&cmd.raw_handle()).cast(),
                hal.raw_device().fp_v1_0().cmd_pipeline_barrier as _,
            );
            Ok(())
        })?;
    }
    Ok(encoder.finish())
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Plane {
    pub fd: i32,
    pub modifier: u64,
    pub stride: u64,
    pub offset: u64,
}
impl Plane {
    fn fits(self, height: u32, size: i64) -> bool {
        size > 0
            && height > 0
            && self
                .stride
                .checked_mul(u64::from(height))
                .and_then(|n| self.offset.checked_add(n))
                .is_some_and(|end| end <= size as u64)
    }
}
pub(super) struct Imported {
    device: wgpu::Device,
    texture: Option<wgpu::hal::vulkan::Texture>,
    pub plane: Plane,
}
impl Drop for Imported {
    fn drop(&mut self) {
        // SAFETY: in-flight raw submissions retain an Arc to the image until
        // completion, including when the capture is torn down after a timeout.
        if let Some(texture) = self.texture.take()
            && let Some(hal) = unsafe { self.device.as_hal::<Vulkan>() }
        {
            unsafe {
                hal.destroy_texture(texture);
            }
        }
    }
}

pub(super) fn wait_writer(fd: BorrowedFd<'_>) -> Result<()> {
    #[repr(C)]
    struct Export {
        flags: u32,
        fd: i32,
    }
    let mut export = Export { flags: 1, fd: -1 }; // DMA_BUF_SYNC_READ: wait on the last writer
    // SAFETY: DMA_BUF_IOCTL_EXPORT_SYNC_FILE fills fd on success.
    if unsafe {
        libc::ioctl(
            fd.as_raw_fd(),
            libc::_IOWR::<Export>(b'b'.into(), 2),
            &mut export,
        )
    } < 0
    {
        return Err(std::io::Error::last_os_error()).context("export DMA-BUF acquire fence");
    }
    ensure!(
        export.fd >= 0,
        "DMA-BUF acquire fence returned an invalid fd"
    );
    // SAFETY: the successful ioctl returned a new non-negative owned sync-file
    // fd; the guard is its sole owner and closes it on every exit from this wait.
    let fence = unsafe { OwnedFd::from_raw_fd(export.fd) };
    let mut p = libc::pollfd {
        fd: fence.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as i32;
        // SAFETY: poll borrows one initialized pollfd and owns no descriptor.
        let rc = unsafe { libc::poll(&mut p, 1, ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted && ms > 0 {
                continue;
            }
            return Err(err.into());
        }
        ensure!(
            rc == 1 && p.revents == libc::POLLIN,
            "DMA-BUF writer fence failed or timed out"
        );
        return Ok(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn entire_pitched_plane_must_fit() {
        let mut p = Plane {
            fd: 3,
            modifier: 1,
            stride: 256,
            offset: 17,
        };
        assert!(p.fits(4, 1041));
        assert!(!p.fits(4, 1040));
        assert!(!p.fits(4, 273));
        p.stride = u64::MAX;
        assert!(!p.fits(2, i64::MAX));
        p.stride = 1;
        p.offset = u64::MAX;
        assert!(!p.fits(1, i64::MAX));
    }

    #[test]
    fn raw_encoder_submits_and_reads_back_first_and_reused_frames() -> Result<()> {
        // SAFETY: no-argument build capability query. Minimal builds have
        // neither the import path nor its native transfer-to-host barrier.
        if unsafe { iso_tiled_available() } == 0 {
            eprintln!(
                "skipping: native Vulkan import not built (install libvulkan-dev or vulkan-headers)"
            );
            return Ok(());
        }
        let gpu = Gpu::new()?;
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 1024,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: true,
        });
        buffer.unmap();
        let init = gpu.queue.submit([]);
        gpu.device.poll(wgpu::PollType::Wait {
            submission_index: Some(init),
            timeout: Some(GPU_WAIT),
        })?;
        for color in [0xff2255aau32, 0xff8833cc] {
            // SAFETY: this transfer-destination buffer is unmapped and large
            // enough for the fill. `raw_commands` ends the borrowed encoder.
            let cmd = raw_commands(&gpu.device, &buffer, |hal, dst, cmd| unsafe {
                hal.raw_device().cmd_fill_buffer(
                    cmd.raw_handle(),
                    dst.raw_handle(),
                    0,
                    1024,
                    color,
                );
            })?;
            let index = gpu.queue.submit([cmd]);
            gpu.device.poll(wgpu::PollType::Wait {
                submission_index: Some(index),
                timeout: Some(GPU_WAIT),
            })?;
            let (tx, rx) = mpsc::channel();
            buffer.map_async(wgpu::MapMode::Read, .., move |result| {
                let _ = tx.send(result);
            });
            wait_mapped(&gpu.device, &rx, GPU_WAIT)?;
            assert!(
                buffer
                    .slice(..)
                    .get_mapped_range()?
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|p| *p == color.to_ne_bytes())
            );
            buffer.unmap();
        }
        Ok(())
    }
    #[test]
    fn offers_only_for_a_verified_device_or_single_gpu() {
        assert!(matches!(
            offer_identity(true, &[], |id| id == 12),
            Some(Identity::Single)
        ));
        assert!(offer_identity(false, &[], |id| id == 12).is_none());
        assert!(offer_identity(true, &[99], |id| id == 12).is_none());
        assert!(matches!(
            offer_identity(false, &[99, 12], |id| id == 12),
            Some(Identity::Matched(12))
        ));
    }

    #[test]
    fn sole_render_gpu_ignores_display_only_cards() {
        let root = std::env::temp_dir().join(format!("isocast-tiled-drm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let drm = root.join("drm");
        let gpu0 = root.join("gpu0");
        let gpu1 = root.join("gpu1");
        let simple = root.join("simpledrm");
        for dir in [&gpu0, &gpu1, &simple] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let add = |node: &str, target: &Path| {
            let dir = drm.join(node);
            std::fs::create_dir_all(&dir).unwrap();
            std::os::unix::fs::symlink(target, dir.join("device")).unwrap();
        };
        add("card0", &gpu0);
        add("renderD128", &gpu0);
        add("card1", &simple);
        let gpu0_canon = std::fs::canonicalize(&gpu0).unwrap();
        assert!(sole_render_gpu(&drm, &gpu0_canon));
        add("renderD129", &gpu1);
        assert!(!sole_render_gpu(&drm, &gpu0_canon));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn driver_exporter_matching_handles_aliases() {
        assert!(driver_matches_exporter("amdgpu", "amdgpu"));
        assert!(driver_matches_exporter("nvidia", "nvidia-drm"));
        assert!(driver_matches_exporter("nvidia", "nvidia_drm"));
        assert!(driver_matches_exporter("nvidia", "NVIDIA"));
        assert!(driver_matches_exporter("nvidia", "drm"));
        assert!(driver_matches_exporter("virtio-pci", "virtio_gpu"));
        assert!(driver_matches_exporter("virtio-gpu", "virtio_gpu"));
        assert!(!driver_matches_exporter("amdgpu", "i915"));
        assert!(!driver_matches_exporter("amdgpu", "udmabuf"));
        assert!(!driver_matches_exporter("nvidia", "simpledrm"));
        assert!(!driver_matches_exporter("nvidia", "udmabuf"));
        assert!(!driver_matches_exporter("amdgpu", "drm"));
    }

    #[test]
    fn importer_rejects_reentry_while_in_flight_and_retires_on_drop() {
        let Ok(gpu) = Gpu::new() else {
            return;
        };
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 1024,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let image = Arc::new(Imported {
            device: gpu.device.clone(),
            texture: None,
            plane: Plane {
                fd: 3,
                modifier: 1,
                stride: 64,
                offset: 0,
            },
        });
        let mut importer = Importer {
            gpu: gpu.clone(),
            device_path: std::path::PathBuf::new(),
            driver: String::new(),
            bgra: Vec::new(),
            rgba: Vec::new(),
            staging: None,
            pending: Some((Arc::clone(&image), buffer)),
        };
        assert!(importer.in_flight());
        assert!(importer.read(&image, (16, 16), &mut None, |_| ()).is_err());
        assert!(importer.in_flight());
        drop(importer);
        let fence = gpu.queue.submit([]);
        let _ = gpu.device.poll(wgpu::PollType::Wait {
            submission_index: Some(fence),
            timeout: Some(GPU_WAIT),
        });
        assert_eq!(Arc::strong_count(&image), 1);
    }
}
