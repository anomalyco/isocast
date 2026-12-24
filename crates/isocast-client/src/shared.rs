//! Watching a target's picture without copying it (`shared_frames`): the
//! daemon's GPU draws each frame into a surface shared with this process,
//! and [`SharedFrames::next`] hands it over, ready for this process's GPU.
//!
#![cfg_attr(feature = "wgpu", doc = " ```no_run")]
#![cfg_attr(not(feature = "wgpu"), doc = " ```ignore")]
//! # fn show(_: &wgpu::Texture, _: Option<u64>) {}
//! # fn main() -> anyhow::Result<()> {
//! # let device: wgpu::Device = todo!();
//! # let queue: wgpu::Queue = todo!();
//! use isocast_client::Client;
//! use isocast_protocol::api::SharedFramesParams;
//!
//! isocast_client::shared::register_gpu(&device, &queue)?;
//! let mut frames = Client::connect_or_launch()?.shared_frames(SharedFramesParams {
//!     target: "program".into(),
//!     max_width: Some(1600),
//!     max_height: Some(900),
//!     fps: Some(60),
//!     slots: None,
//!     filtered: false,
//! })?;
//! // Keep the frame on screen until the next one has been drawn, then drop
//! // it: dropping hands its slot back to the daemon.
//! let mut showing = None;
//! while let Some(frame) = frames.next(None)? {
//!     let texture = frame.texture(&device)?; // cached per slot
//!     show(&texture, frame.revision);
//!     showing = Some(frame);
//! }
//! # Ok(()) }
//! ```

use isocast_ipc::Stream as UnixStream;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use isocast_protocol::api::shared::{Control, Event};
use isocast_protocol::api::{Method, SharedFrameStream, SharedFramesParams};
use isocast_protocol::zoom::ZoomedItem;
use isocast_surfaces::Token;
#[cfg(all(windows, feature = "wgpu"))]
pub use isocast_surfaces::dx12_instance;
pub use isocast_surfaces::{Surface, host_now};

use crate::Client;

/// How long fetching a ring's surfaces from the daemon may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(all(windows, feature = "wgpu"))]
type RenderingGpu = Mutex<Option<(wgpu::Device, wgpu::Queue)>>;
#[cfg(all(windows, feature = "wgpu"))]
static RENDERING_GPU: std::sync::OnceLock<RenderingGpu> = std::sync::OnceLock::new();
#[cfg(all(windows, feature = "wgpu"))]
static LIVE_RINGS: Mutex<Vec<std::sync::Weak<Ring>>> = Mutex::new(Vec::new());

#[cfg(all(windows, feature = "wgpu"))]
fn track_ring(ring: &Arc<Ring>) {
    let mut live = LIVE_RINGS.lock().unwrap_or_else(|p| p.into_inner());
    live.retain(|weak| weak.strong_count() > 0);
    live.push(Arc::downgrade(ring));
}

#[cfg(all(windows, feature = "wgpu"))]
fn clear_cached_textures() {
    let rings: Vec<Arc<Ring>> = {
        let mut live = LIVE_RINGS.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = Vec::with_capacity(live.len());
        live.retain(|weak| match weak.upgrade() {
            Some(ring) => {
                out.push(ring);
                true
            }
            None => false,
        });
        out
    };
    let mut dropped = Vec::new();
    for ring in rings {
        let mut textures = ring.textures.lock().unwrap_or_else(|p| p.into_inner());
        for slot in textures.iter_mut() {
            if let Some(entry) = slot.take() {
                dropped.push(entry);
            }
        }
    }
    drop(dropped);
}

/// Select and pin the daemon's actual adapter before constructing a Windows
/// renderer (including engine::Gpu in the CLI). Only an older/unsupported
/// engine may use local selection so its UI can still open without previews.
#[cfg(all(windows, feature = "wgpu"))]
pub fn adapter(client: &mut Client, instance: &wgpu::Instance) -> Result<wgpu::Adapter> {
    use isocast_protocol::api::RpcError;

    let luid = match client.call::<Option<(u32, i32)>>(Method::GpuAdapter) {
        Ok(luid) => {
            Some(luid.context("the daemon did not provide a Windows graphics adapter LUID")?)
        }
        Err(error)
            if error
                .downcast_ref::<crate::DaemonError>()
                .is_some_and(|error| {
                    matches!(
                        error.code(),
                        RpcError::METHOD_NOT_FOUND | RpcError::UNSUPPORTED
                    )
                }) =>
        {
            None
        }
        Err(error) => return Err(error),
    };
    isocast_surfaces::dx12_adapter(instance, luid)
}

/// The renderer's adapter for a window on another machine's engine: that
/// engine's adapter means nothing here (shared surfaces never cross
/// machines), so this machine's own DX12 choice.
#[cfg(all(windows, feature = "wgpu"))]
pub fn local_adapter(instance: &wgpu::Instance) -> Result<wgpu::Adapter> {
    isocast_surfaces::dx12_adapter(instance, None)
}

/// Select the DX12 adapter matching a LUID already queried from the daemon.
#[cfg(all(windows, feature = "wgpu"))]
pub fn adapter_for_luid(instance: &wgpu::Instance, luid: (u32, i32)) -> Result<wgpu::Adapter> {
    isocast_surfaces::dx12_adapter(instance, Some(luid))
}

/// Register the actual rendering queue before receiving Windows previews.
/// The app's renderer must submit through this same queue. A frame must
/// remain alive until no future render will reference its image; its drop
/// then fences already-submitted reads before handing the slot back.
#[cfg(feature = "wgpu")]
pub fn register_gpu(device: &wgpu::Device, queue: &wgpu::Queue) -> Result<()> {
    #[cfg(windows)]
    {
        isocast_surfaces::check_render_queue(device, queue)?;
        let mut gpu = RENDERING_GPU
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap();
        if let Some((existing, existing_queue)) = gpu.as_ref() {
            if existing != device || existing_queue != queue {
                bail!("shared previews require one rendering device/queue per client process");
            }
        } else {
            *gpu = Some((device.clone(), queue.clone()));
        }
    }
    #[cfg(not(windows))]
    let _ = (device, queue);
    Ok(())
}

/// Drop the rendering device and queue registered by [`register_gpu`], along
/// with cached slot textures on live rings, so a removed GPU (such as after a
/// Windows TDR) is not kept alive and a replacement may be registered.
#[cfg(feature = "wgpu")]
pub fn release_gpu() {
    #[cfg(windows)]
    {
        let old = RENDERING_GPU
            .get()
            .and_then(|gpu| gpu.lock().unwrap_or_else(|p| p.into_inner()).take());
        drop(old);
        clear_cached_textures();
    }
}

/// The rendering device and queue [`register_gpu`] registered, if any: a
/// [`LocalRing`]'s surfaces are made on that device, and its frames
/// retired on that queue.
#[cfg(all(windows, feature = "wgpu"))]
pub fn rendering_gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
    RENDERING_GPU.get()?.lock().unwrap().clone()
}

impl Client {
    /// Watch a target's picture through surfaces shared with the daemon
    /// (`shared_frames`). Dropping the result stops watching.
    pub fn shared_frames(mut self, params: SharedFramesParams) -> Result<SharedFrames> {
        #[cfg(all(windows, feature = "wgpu"))]
        if isocast_surfaces::retirement_failed() {
            bail!("GPU previews failed; restart the client before opening another viewer");
        }
        let info: SharedFrameStream = self.call(Method::SharedFrames(params))?;
        if info.transport != isocast_surfaces::TRANSPORT {
            bail!(
                "isocastd hands surfaces over by {:?}, which this client can't take",
                info.transport
            );
        }
        self.writer
            .set_write_timeout(Some(Duration::from_millis(250)))?;
        Ok(SharedFrames {
            info,
            writer: Arc::new(Mutex::new(self.writer)),
            reader: self.reader,
            line: Vec::new(),
            ring: None,
            read_timeout: None,
        })
    }
}

/// A viewer's stream of shared frames.
pub struct SharedFrames {
    info: SharedFrameStream,
    reader: BufReader<UnixStream>,
    /// Shared with frames, which release their slots through it.
    writer: Arc<Mutex<UnixStream>>,
    /// A line read in part before a timeout.
    line: Vec<u8>,
    ring: Option<Arc<Ring>>,
    /// Last `SO_RCVTIMEO` / pipe read timeout installed on `reader`.
    read_timeout: Option<Option<Duration>>,
}

/// One ring of surfaces, and the textures made of them.
struct Ring {
    /// Process-local identity; wire generations restart on every stream.
    identity: u64,
    generation: u64,
    surfaces: Vec<Surface>,
    #[cfg(feature = "wgpu")]
    textures: Mutex<Vec<Option<(wgpu::Device, wgpu::Texture)>>>,
    /// What else the surfaces' pixels need kept (a decoder's buffer).
    _keep: Option<Box<dyn std::any::Any + Send + Sync>>,
}

impl SharedFrames {
    /// The daemon's reply: target, rate, ring size, transport.
    pub fn info(&self) -> &SharedFrameStream {
        &self.info
    }

    /// The next frame, waiting up to `timeout` (for ever if `None`, not at
    /// all if zero): `Ok(None)` if none came in time. A stream the daemon
    /// ended is an error saying why.
    pub fn next(&mut self, timeout: Option<Duration>) -> Result<Option<SharedFrame>> {
        // Never toggle `O_NONBLOCK` / `PIPE_NOWAIT`: `reader` and `writer`
        // share the underlying socket/pipe, so non-blocking mode would also
        // break concurrent `Release` and control writes.
        let poll = timeout == Some(Duration::ZERO);
        if !poll {
            self.set_read_timeout(timeout)?;
        }
        loop {
            let event = match self.read_event(poll) {
                Ok(Some(event)) => event,
                Ok(None) => bail!("isocastd closed the shared frame stream"),
                Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Ok(None);
                }
                Err(err) => return Err(err).context("lost the shared frame stream"),
            };
            match event {
                Event::Ring(ring) => {
                    let token = Token::parse(&ring.token)?;
                    let surfaces =
                        isocast_surfaces::fetch(&self.info.service, token, FETCH_TIMEOUT)
                            .context("could not fetch the shared surfaces")?;
                    if surfaces.is_empty() {
                        self.ring.take();
                        continue;
                    }
                    if surfaces.len() != ring.slots as usize {
                        bail!(
                            "isocastd sent {} surfaces for a ring of {}",
                            surfaces.len(),
                            ring.slots
                        );
                    }
                    #[cfg(feature = "wgpu")]
                    let textures = Mutex::new(vec![None; surfaces.len()]);
                    let next_ring = Arc::new(Ring {
                        identity: next_ring_identity()?,
                        generation: ring.generation,
                        surfaces,
                        #[cfg(feature = "wgpu")]
                        textures,
                        _keep: None,
                    });
                    #[cfg(all(windows, feature = "wgpu"))]
                    track_ring(&next_ring);
                    self.ring = Some(next_ring);
                }
                Event::Frame(frame) => {
                    let release = Release {
                        to: ReleaseTo::Daemon {
                            writer: self.writer.clone(),
                            generation: frame.generation,
                        },
                        slot: frame.slot,
                        #[cfg(all(windows, feature = "wgpu"))]
                        queue: registered_queue(),
                    };
                    let Some(ring) = self
                        .ring
                        .clone()
                        .filter(|ring| ring.generation == frame.generation)
                        .filter(|ring| (frame.slot as usize) < ring.surfaces.len())
                    else {
                        // Not a slot of the ring this client has: hand it
                        // straight back.
                        drop(release);
                        continue;
                    };
                    return Ok(Some(SharedFrame {
                        ring,
                        slot: frame.slot,
                        time: frame.time,
                        revision: frame.revision,
                        zoomed: frame.zoomed,
                        _release: release,
                    }));
                }
                Event::End(why) => bail!("the shared frame stream ended: {why}"),
            }
        }
    }

    /// The newest frame that has arrived, waiting up to `timeout` for one
    /// if none has; older frames read on the way are handed back at once.
    pub fn newest(&mut self, timeout: Option<Duration>) -> Result<Option<SharedFrame>> {
        let Some(mut newest) = self.next(timeout)? else {
            return Ok(None);
        };
        // Whatever else is already here.
        while let Some(frame) = self.next(Some(Duration::ZERO))? {
            newest = frame;
        }
        Ok(Some(newest))
    }

    /// A handle that changes this stream's rate or size from any thread.
    pub fn controller(&self) -> SharedController {
        SharedController(self.writer.clone())
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> std::io::Result<()> {
        if self.read_timeout != Some(timeout) {
            self.reader.get_ref().set_read_timeout(timeout)?;
            self.read_timeout = Some(timeout);
        }
        Ok(())
    }

    /// Append up to `remaining` bytes through the next `'\n'` without blocking
    /// or flipping `O_NONBLOCK` / `PIPE_NOWAIT`. Peeks before every refill so
    /// a fragmented line returns `WouldBlock` with its prefix kept in `self.line`.
    fn read_line_nonblocking(&mut self, mut remaining: usize) -> std::io::Result<usize> {
        let mut total = 0;
        while remaining > 0 {
            if self.reader.buffer().is_empty() && !isocast_ipc::readable(self.reader.get_ref())? {
                return Err(std::io::Error::from(ErrorKind::WouldBlock));
            }
            let available = match self.reader.fill_buf() {
                Ok(buf) => buf,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            if available.is_empty() {
                return Ok(total);
            }
            let limit = available.len().min(remaining);
            let (used, done) = match available[..limit].iter().position(|&b| b == b'\n') {
                Some(at) => (at + 1, true),
                None => (limit, false),
            };
            self.line.extend_from_slice(&available[..used]);
            self.reader.consume(used);
            total += used;
            remaining -= used;
            if done {
                return Ok(total);
            }
        }
        Ok(total)
    }

    /// The next line's event; `None` at the end of the stream. A timeout
    /// keeps what was read of the line for the next call.
    fn read_event(&mut self, poll: bool) -> std::io::Result<Option<Event>> {
        loop {
            let remaining = 4097usize.saturating_sub(self.line.len());
            let read = if poll {
                self.read_line_nonblocking(remaining)?
            } else {
                std::io::Read::take(&mut self.reader, remaining as u64)
                    .read_until(b'\n', &mut self.line)?
            };
            if self.line.len() > 4096 {
                self.line.clear();
                return Err(std::io::Error::new(
                    ErrorKind::InvalidData,
                    "shared frame event exceeds 4096 bytes",
                ));
            }
            if read == 0 && self.line.is_empty() {
                return Ok(None);
            }
            let parsed = serde_json::from_slice::<Event>(&self.line);
            self.line.clear();
            // Kinds this build doesn't know (and blank lines) are skipped.
            if let Ok(event) = parsed {
                return Ok(Some(event));
            }
        }
    }
}

impl Drop for SharedFrames {
    fn drop(&mut self) {
        // Outstanding frame leases or GPU-retirement callbacks must not keep a
        // dead viewer's socket/pipe alive or let obsolete slots be republished.
        let _ = self
            .writer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .shutdown(std::net::Shutdown::Both);
    }
}

/// Changes a stream's rate or size (see [`SharedFrames::controller`]).
#[derive(Clone)]
pub struct SharedController(Arc<Mutex<UnixStream>>);

impl SharedController {
    /// At most `fps` frames a second from now on (1 to 60).
    pub fn set_fps(&self, fps: u32) -> Result<()> {
        send(&self.0, &Control::Fps(fps.clamp(1, 60)))
    }

    /// Fit the picture in a new size; a new ring of surfaces follows if its
    /// size changes.
    pub fn set_size(&self, max_width: Option<u32>, max_height: Option<u32>) -> Result<()> {
        send(
            &self.0,
            &Control::Size {
                max_width,
                max_height,
            },
        )
    }
}

fn send(writer: &Mutex<UnixStream>, control: &Control) -> Result<()> {
    let mut line = serde_json::to_vec(control)?;
    line.push(b'\n');
    let mut writer = writer.lock().unwrap();
    let result = writer.write_all(&line);
    if result.is_err() {
        // A timed-out/partial control message cannot safely be retried as a
        // new line. End this viewer instead of silently losing a slot forever.
        let _ = writer.shutdown(std::net::Shutdown::Both);
    }
    result.context("lost the shared frame stream")
}

/// Surfaces this process fills itself (decoded video from another
/// computer's engine), handed out as [`SharedFrame`]s so every preview
/// path shows them as it shows the daemon's. Dropping a frame frees its
/// slot (on Windows once the rendering queue is done reading it).
pub struct LocalRing {
    ring: Arc<Ring>,
    slots: Arc<Slots>,
}

/// Which of a [`LocalRing`]'s slots are free, and whether the ring can't be
/// used any more.
struct Slots {
    free: Mutex<Vec<bool>>,
    /// Why a slot could not be handed back (the GPU never said it was done
    /// reading it): the ring is unusable, and its producer must fall back
    /// rather than wait for slots that never come.
    poisoned: Mutex<Option<String>>,
}

impl Slots {
    /// `slot`'s reads are over (`Ok`), or never will be known to be.
    fn retired(&self, slot: usize, safe: Result<(), String>) {
        match safe {
            Ok(()) => {
                if let Some(slot) = self.free.lock().unwrap().get_mut(slot) {
                    *slot = true;
                }
            }
            Err(why) => {
                isocast_diagnostics::diagnostic!("warn";
                    "decoded pictures: a surface could not be handed back ({why}); falling back");
                self.poisoned.lock().unwrap().get_or_insert(why);
            }
        }
    }
}

impl LocalRing {
    pub fn new(surfaces: Vec<Surface>) -> Result<Self> {
        Self::keeping(surfaces, None)
    }

    /// Surfaces whose pixels belong to `keep` too (a decoder's pixel
    /// buffer, which its pool would otherwise reuse): kept until the last
    /// frame is dropped.
    pub fn keeping(
        surfaces: Vec<Surface>,
        keep: Option<Box<dyn std::any::Any + Send + Sync>>,
    ) -> Result<Self> {
        let identity = next_ring_identity()?;
        let slots = Arc::new(Slots {
            free: Mutex::new(vec![true; surfaces.len()]),
            poisoned: Mutex::new(None),
        });
        #[cfg(feature = "wgpu")]
        let textures = Mutex::new(vec![None; surfaces.len()]);
        let ring = Arc::new(Ring {
            identity,
            generation: identity,
            surfaces,
            #[cfg(feature = "wgpu")]
            textures,
            _keep: keep,
        });
        #[cfg(all(windows, feature = "wgpu"))]
        track_ring(&ring);
        Ok(Self { ring, slots })
    }

    pub fn surfaces(&self) -> &[Surface] {
        &self.ring.surfaces
    }

    /// A free slot to fill, now taken (none: every slot is still shown or
    /// being read). An error once a slot could not be handed back (the GPU
    /// stopped answering): the ring is done for, so fall back to another
    /// way of showing pictures instead of waiting.
    pub fn take(&self) -> Result<Option<u32>> {
        if let Some(why) = self.slots.poisoned.lock().unwrap().as_ref() {
            bail!("decoded pictures' surfaces can't be reused: {why}");
        }
        #[cfg(all(windows, feature = "wgpu"))]
        if isocast_surfaces::retirement_failed() {
            bail!("decoded pictures' surfaces can't be reused: the GPU stopped answering");
        }
        let mut free = self.slots.free.lock().unwrap();
        let Some(slot) = free.iter().position(|free| *free) else {
            return Ok(None);
        };
        free[slot] = false;
        Ok(Some(slot as u32))
    }

    /// Slot `slot` (from [`Self::take`]), filled and finished on the GPU,
    /// as a frame; dropping it frees the slot. Not filled after all: drop
    /// the frame at once.
    pub fn frame(&self, slot: u32, time: u64, revision: Option<u64>) -> SharedFrame {
        SharedFrame {
            ring: self.ring.clone(),
            slot,
            time,
            revision,
            zoomed: Vec::new(),
            _release: Release {
                to: ReleaseTo::Local(self.slots.clone()),
                slot,
                #[cfg(all(windows, feature = "wgpu"))]
                queue: registered_queue(),
            },
        }
    }
}

fn next_ring_identity() -> Result<u64> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| anyhow::anyhow!("shared image cache identity exhausted"))
}

#[cfg(all(windows, feature = "wgpu"))]
fn registered_queue() -> Option<wgpu::Queue> {
    RENDERING_GPU
        .get()
        .and_then(|gpu| gpu.lock().unwrap().as_ref().map(|(_, queue)| queue.clone()))
}

/// Hands a slot back when dropped.
struct Release {
    to: ReleaseTo,
    slot: u32,
    #[cfg(all(windows, feature = "wgpu"))]
    queue: Option<wgpu::Queue>,
}

/// Whose slot it is.
enum ReleaseTo {
    /// The daemon's ring: a release line on the stream.
    Daemon {
        writer: Arc<Mutex<UnixStream>>,
        generation: u64,
    },
    /// A [`LocalRing`] of this process: the slot is marked free.
    Local(Arc<Slots>),
}

impl Drop for Release {
    fn drop(&mut self) {
        let (writer, generation) = match &self.to {
            ReleaseTo::Daemon { writer, generation } => (writer.clone(), *generation),
            ReleaseTo::Local(slots) => {
                let slot = self.slot as usize;
                // Free once the rendering queue's reads of it are done. A
                // stalled or lost GPU never frees it (a picture in use is
                // never overwritten): it poisons the ring instead, so the
                // producer falls back rather than run out of slots.
                #[cfg(all(windows, feature = "wgpu"))]
                if let Some(queue) = &self.queue {
                    let retired = slots.clone();
                    if let Err(error) = isocast_surfaces::retire(
                        queue,
                        Box::new(move |safe| {
                            retired.retired(
                                slot,
                                if safe {
                                    Ok(())
                                } else {
                                    Err("the GPU didn't finish reading it".into())
                                },
                            )
                        }),
                    ) {
                        slots.retired(slot, Err(format!("{error:#}")));
                    }
                    return;
                }
                slots.retired(slot, Ok(()));
                return;
            }
        };
        let control = Control::Release {
            generation,
            slot: self.slot,
        };
        #[cfg(all(windows, feature = "wgpu"))]
        if let Some(queue) = &self.queue {
            let retired = writer.clone();
            if let Err(error) = isocast_surfaces::retire(
                queue,
                Box::new(move |safe| {
                    if safe {
                        let _ = send(&retired, &control);
                    } else {
                        let _ = retired.lock().unwrap().shutdown(std::net::Shutdown::Both);
                    }
                }),
            ) {
                // Never release early on a stalled/lost GPU. The bounded ring
                // stalls only this viewer; closing its stream retires the ring.
                eprintln!("shared preview release: {error:#}");
                let _ = writer.lock().unwrap().shutdown(std::net::Shutdown::Both);
            }
            return;
        }
        // A frame never submitted to a GPU (or a Mac frame retained by the
        // existing presentation contract) can be returned directly.
        let _ = send(&writer, &control);
    }
}

/// A frame in a shared surface, the daemon's GPU done drawing it. Keep it
/// while this process's GPU may still read it (until the next frame has
/// been drawn on screen); dropping it hands the slot back to the daemon.
pub struct SharedFrame {
    ring: Arc<Ring>,
    slot: u32,
    /// When the picture was captured or drawn, on the host clock
    /// ([`isocast_surfaces::host_now`]), in nanoseconds.
    pub time: u64,
    /// For the program and the preview, the setup revision the picture
    /// shows: draw marks over it (a selection box) at that revision's
    /// layout.
    pub revision: Option<u64>,
    /// And what the items zoomed to the mouse show in it.
    pub zoomed: Vec<ZoomedItem>,
    _release: Release,
}

impl SharedFrame {
    /// Stop this viewer, leaving its retained images immutable. Used when a
    /// Windows dialog changes targets before replacing its displayed image.
    #[cfg(windows)]
    pub fn close_stream(&self) {
        if let ReleaseTo::Daemon { writer, .. } = &self._release.to {
            let _ = writer.lock().unwrap().shutdown(std::net::Shutdown::Both);
        }
    }
    /// The surface holding the picture.
    pub fn surface(&self) -> &Surface {
        &self.ring.surfaces[self.slot as usize]
    }

    pub fn width(&self) -> u32 {
        self.surface().width()
    }

    pub fn height(&self) -> u32 {
        self.surface().height()
    }

    /// The slot and the ring (generation) it is in.
    pub fn slot(&self) -> (u64, u32) {
        (self.ring.generation, self.slot)
    }

    /// Image-cache identity, distinct even across reconnects and target
    /// changes whose wire generation/slot numbers happen to repeat.
    pub fn cache_key(&self) -> (u64, u32) {
        (self.ring.identity, self.slot)
    }

    /// The picture as an `Rgba8Unorm` texture of `device` (made once per
    /// slot and device, then reused), usable as `TEXTURE_BINDING |
    /// RENDER_ATTACHMENT` and `COPY_SRC`. Don't draw into it.
    #[cfg(feature = "wgpu")]
    pub fn texture(&self, device: &wgpu::Device) -> Result<wgpu::Texture> {
        #[cfg(windows)]
        {
            let registered = RENDERING_GPU
                .get()
                .context("call shared::register_gpu before opening a Windows preview")?
                .lock()
                .unwrap();
            if registered.as_ref().is_none_or(|(gpu, queue)| {
                gpu != device || self._release.queue.as_ref() != Some(queue)
            }) {
                bail!("shared frame must be received after registering its rendering device/queue");
            }
        }
        let mut textures = self.ring.textures.lock().unwrap();
        let cached = &mut textures[self.slot as usize];
        if let Some((made_for, texture)) = cached.as_ref()
            && made_for == device
        {
            return Ok(texture.clone());
        }
        let texture = self.surface().texture(
            device,
            wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC,
        )?;
        *cached = Some((device.clone(), texture.clone()));
        Ok(texture)
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn a_local_ring_hands_out_each_slot_once_until_its_frame_is_dropped() {
        let surfaces = (0..2).map(|_| Surface::rgba(16, 16).unwrap()).collect();
        let ring = LocalRing::new(surfaces).unwrap();
        let first = ring.take().unwrap().unwrap();
        let second = ring.take().unwrap().unwrap();
        assert_ne!(first, second);
        assert_eq!(ring.take().unwrap(), None, "both slots are taken");
        let frame = ring.frame(first, 1, Some(7));
        assert_eq!((frame.width(), frame.revision), (16, Some(7)));
        assert_eq!(ring.take().unwrap(), None, "a shown frame keeps its slot");
        drop(frame);
        assert_eq!(
            ring.take().unwrap(),
            Some(first),
            "dropping the frame frees its slot"
        );
        // Frames of one ring share its cache identity, slot by slot.
        let (a, b) = (ring.frame(first, 2, None), ring.frame(second, 3, None));
        assert_eq!(a.cache_key().0, b.cache_key().0);
        assert_ne!(a.cache_key().1, b.cache_key().1);
    }

    #[test]
    fn a_slot_that_cant_be_retired_poisons_the_ring_instead_of_freezing_it() {
        let surfaces = (0..2).map(|_| Surface::rgba(16, 16).unwrap()).collect();
        let ring = LocalRing::new(surfaces).unwrap();
        let slot = ring.take().unwrap().unwrap();
        // What the GPU retirement's completion reports when the rendering
        // queue's fence never completes (`isocast_surfaces::retire`).
        ring.slots.retired(
            slot as usize,
            Err("preview GPU completion timed out".into()),
        );
        let error = ring.take().unwrap_err();
        assert!(format!("{error:#}").contains("timed out"), "{error:#}");
        // Still an error with a slot free: the producer must fall back.
        ring.slots.retired(slot as usize, Ok(()));
        assert!(ring.take().is_err());
    }

    #[test]
    fn newest_keeps_socket_blocking_and_shuts_down_on_drop_or_send_error() {
        use std::io::Read;
        use std::os::fd::AsRawFd;

        let (client_raw, mut server) = isocast_ipc::LocalStream::pair().unwrap();
        let writer_raw = client_raw.try_clone().unwrap();
        let fd = writer_raw.as_raw_fd();
        let surfaces = (0..2).map(|_| Surface::rgba(16, 16).unwrap()).collect();
        let ring = Arc::new(Ring {
            identity: next_ring_identity().unwrap(),
            generation: 1,
            surfaces,
            #[cfg(feature = "wgpu")]
            textures: Mutex::new(vec![None; 2]),
            _keep: None,
        });
        let mut frames = SharedFrames {
            info: SharedFrameStream {
                target: "program".into(),
                transport: isocast_surfaces::TRANSPORT.into(),
                service: "test".into(),
                format: "rgba8unorm".into(),
                fps: 60,
                slots: 2,
                host_time: 0,
            },
            reader: BufReader::new(UnixStream::Local(client_raw)),
            writer: Arc::new(Mutex::new(UnixStream::Local(writer_raw))),
            line: Vec::new(),
            ring: Some(ring),
            read_timeout: None,
        };

        let f0 = b"{\"frame\":{\"generation\":1,\"slot\":0,\"time\":1}}\n";
        let f1 = b"{\"frame\":{\"generation\":1,\"slot\":1,\"time\":2}}\n";
        let f2_head = b"{\"frame\":{\"generation\":1,";
        let f2_tail = b"\"slot\":0,\"time\":3}}\n";
        server.write_all(f0).unwrap();
        server.write_all(f1).unwrap();
        server.write_all(f2_head).unwrap();

        let newest = frames
            .newest(Some(Duration::from_millis(200)))
            .unwrap()
            .expect("newest frame");
        assert_eq!(newest.slot(), (1, 1));
        assert_eq!(newest.time, 2);
        assert_eq!(frames.read_timeout, Some(Some(Duration::from_millis(200))));
        assert_eq!(frames.line, f2_head);

        // SAFETY: reading status flags of an open socket owned by `frames`.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert_ne!(flags, -1);
        assert_eq!(flags & libc::O_NONBLOCK, 0, "O_NONBLOCK leaked onto writer");

        server.write_all(f2_tail).unwrap();
        let third = frames
            .next(Some(Duration::ZERO))
            .unwrap()
            .expect("completed partial frame");
        assert_eq!(third.time, 3);
        assert!(frames.line.is_empty());
        assert!(frames.line.capacity() >= f2_head.len() + f2_tail.len());

        // Dropping `SharedFrames` shuts down the socket even while live frames
        // still retain clones of `writer`.
        drop(frames);
        server
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut drained = Vec::new();
        server.read_to_end(&mut drained).unwrap();
        drop((newest, third));

        // A failed `send` on a full send buffer shuts down the stream rather
        // than silently losing a slot.
        let (mut tx_raw, mut rx_raw) = isocast_ipc::LocalStream::pair().unwrap();
        tx_raw.set_nonblocking(true).unwrap();
        for size in [1024usize, 1] {
            let chunk = vec![b'x'; size];
            loop {
                match tx_raw.write(&chunk) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(err) => panic!("unexpected fill error: {err}"),
                }
            }
        }
        let writer = Arc::new(Mutex::new(UnixStream::Local(tx_raw)));
        assert!(
            send(
                &writer,
                &Control::Release {
                    generation: 1,
                    slot: 0,
                }
            )
            .is_err()
        );
        rx_raw
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut rest = Vec::new();
        rx_raw.read_to_end(&mut rest).unwrap();
        drop(writer);
    }
}
