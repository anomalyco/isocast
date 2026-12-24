//! The optional DirectShow component and its latest-picture publisher. Each local
//! reader owns at most one in-flight CPU picture. Neither pipe I/O nor a
//! downstream DXGI lease runs on the program/recording path.
use std::io::{self, Write};
use std::net::Shutdown;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use isocast_engine::{
    Time,
    cover::{Cover, CoverOutput},
    record::CameraSink,
};
use isocast_ipc::{LocalListener, Stream};
use isocast_vcam_wire::{Header, Mode};
use parking_lot::{Condvar, Mutex};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;

use crate::{Frame, PixelFormat, convert::Converter};

const READERS: usize = 4;
const IDLE: Duration = Duration::from_millis(200);
const WRITE_LIMIT: Duration = Duration::from_millis(500);

/// The native half shares registration with the DLL. Only Install and
/// Remove write anything; neither loads a DLL or starts a process.
#[repr(i32)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ComponentAction {
    Inspect,
    Start,
    Install,
    Remove,
}

pub struct Component {
    pub unavailable: Option<&'static str>,
    pub installable: bool,
    pub removable: bool,
}

unsafe extern "C" {
    fn isocast_camera_component(action: i32, removable: *mut bool) -> i32;
}

pub fn component(action: ComponentAction) -> Component {
    use isocast_protocol::api::{default_socket_path, socket_path};
    let mut removable = false;
    // A DirectShow host runs in the interactive user's session and discovers
    // the default engine. An isolated engine must never change that user's camera.
    let result = if socket_path() != default_socket_path() {
        9
    } else if !matches!(session_id(std::process::id()), Ok(1..)) {
        10
    } else {
        // SAFETY: native/virtual_camera.cpp takes a fixed action and writes
        // one bool during the call. No paths or handles cross this boundary.
        unsafe { isocast_camera_component(action as i32, &mut removable) }
    };
    Component {
        unavailable: match result {
            0 => None,
            1 => Some(
                "Isocast Camera is not installed. Install it on the Windows engine for DirectShow apps.",
            ),
            2 => {
                Some("Isocast Camera registration is incomplete. Repair it on the Windows engine.")
            }
            3 => Some(
                "This build lacks the signed 32-bit and 64-bit Isocast Camera components required for DirectShow.",
            ),
            4 => Some(
                "Windows could not verify that both camera DLLs and the engine are signed by the same publisher. Reinstall the signed camera package.",
            ),
            5 => Some(
                "Another installation owns the Isocast Camera registration. Remove the camera from that installation first.",
            ),
            6 => Some("Windows could not read the Isocast Camera registration for this user."),
            7 => Some(
                "Isocast Camera requires x64 Windows and matching 32-bit and 64-bit DirectShow components.",
            ),
            8 => Some(
                "Windows could not update both camera registrations. Close camera apps and retry the operation.",
            ),
            9 => Some(
                "DirectShow apps use the default Isocast engine. Switch to that engine to use the camera.",
            ),
            _ => Some("Run Isocast in the same Windows desktop session as the camera app."),
        },
        installable: matches!(result, 0..=2),
        removable,
    }
}

#[derive(Clone)]
struct Picture {
    sequence: u64,
    pts: Time,
    published: Time,
    repeated: bool,
    cover_gen: u64,
    nv12: Arc<Vec<u8>>,
}

/// Latest frame accepted while zero readers were connected, kept unconverted
/// until a reader joins (or dropped on a newer `send`, `retire_video`, or stop).
#[derive(Clone)]
struct Deferred {
    frame: Frame,
    frame_seq: u64,
    sequence: u64,
    pts: Time,
    published: Time,
    repeated: bool,
    cover_gen: u64,
}

pub(crate) struct FeedState {
    picture: Option<Picture>,
    deferred: Option<Deferred>,
    /// Stored outside `Option<Picture>` so clearing the picture or skipping
    /// readback at zero readers never resets the sequence back to 1.
    next_sequence: u64,
    last_pts: Option<Time>,
    last_published: Option<Time>,
    readers: Vec<(u64, Stream)>,
    next_reader_id: u64,
}

impl FeedState {
    pub(crate) fn new() -> Self {
        Self {
            picture: None,
            deferred: None,
            next_sequence: 1,
            last_pts: None,
            last_published: None,
            readers: Vec::with_capacity(READERS),
            next_reader_id: 1,
        }
    }

    pub(crate) fn clear(&mut self) -> Option<Arc<Vec<u8>>> {
        self.deferred = None;
        self.picture.take().map(|picture| picture.nv12)
    }

    pub(crate) fn is_stale(&self, pts: Time) -> bool {
        self.last_pts.is_some_and(|prev| pts < prev)
    }

    /// Reserve the next monotonic `(sequence, published)` pair satisfying
    /// `isocast_vcam_wire::Header::decode` (`source_ns <= delivery_ns` and
    /// strictly increasing `sequence` and `delivery_ns`).
    pub(crate) fn advance(&mut self, pts: Time, now: Time) -> Option<(u64, Time)> {
        if self.is_stale(pts) {
            return None;
        }
        let sequence = self.next_sequence;
        let next = sequence.checked_add(1)?;
        let mut published_ns = now.as_nanos().max(pts.as_nanos());
        if let Some(prev) = self.last_published {
            published_ns = published_ns.max(prev.as_nanos().checked_add(1)?);
        }
        let published = Time::from_nanos(published_ns);
        self.next_sequence = next;
        self.last_pts = Some(pts);
        self.last_published = Some(published);
        Some((sequence, published))
    }
}

struct Readback {
    platform: crate::WindowsPlatform,
    converter: Option<Converter>,
    staging: Option<((u32, u32), ID3D11Texture2D)>,
    bgra: Vec<u8>,
    spare_nv12: Vec<u8>,
}

impl Readback {
    fn convert(&mut self, frame: &Frame, mode: Mode) -> Result<Option<Vec<u8>>> {
        frame.generation().check()?;
        let converter = match &mut self.converter {
            Some(c) => c,
            slot @ None => slot.insert(Converter::for_software(
                &self.platform.graphics()?,
                mode.width(),
                mode.height(),
                mode.fps(),
                PixelFormat::Bgra8,
                8,
            )?),
        };
        let mut nv12 = std::mem::take(&mut self.spare_nv12);
        let ready = match converter.camera_nv12(frame, &mut self.staging, &mut self.bgra, &mut nv12)
        {
            Ok(ready) => ready,
            Err(error) => {
                self.spare_nv12 = nv12;
                return Err(error);
            }
        };
        if ready {
            Ok(Some(nv12))
        } else {
            self.spare_nv12 = nv12;
            Ok(None)
        }
    }
}

/// Lock order: `readback` before `latest`. Never hold `latest` across GPU
/// readback, pipe I/O, or `Stream::shutdown`.
struct Feed {
    readback: Mutex<Readback>,
    latest: Mutex<FeedState>,
    changed: Condvar,
    stopped: AtomicBool,
    cover: OnceLock<Arc<Cover>>,
    mode: Mode,
}

impl Feed {
    fn cover_times(&self) -> u64 {
        self.cover.get().map_or(0, |cover| cover.times())
    }

    fn cover_current(&self, generation: u64) -> bool {
        self.cover
            .get()
            .is_none_or(|cover| cover.times() == generation)
    }

    fn stop(&self) {
        let streams: Vec<Stream> = {
            let mut state = self.latest.lock();
            self.stopped.store(true, Ordering::Release);
            state.deferred = None;
            state.readers.drain(..).map(|(_, stream)| stream).collect()
        };
        self.changed.notify_all();
        for stream in streams {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    /// Convert the latest zero-reader frame on demand for a joining reader.
    /// Returns `false` only when the frame is not yet GPU-ready.
    fn materialize_deferred(&self) -> bool {
        let mut readback = self.readback.lock();
        let deferred = {
            let state = self.latest.lock();
            if self.stopped.load(Ordering::Acquire) || state.picture.is_some() {
                return true;
            }
            let Some(deferred) = state.deferred.clone() else {
                return true;
            };
            if !self.cover_current(deferred.cover_gen) {
                return true;
            }
            deferred
        };
        let frame_seq = deferred.frame_seq;
        let converted = readback.convert(&deferred.frame, self.mode);
        // Drop the frame lease before releasing `readback` so `retire_video`
        // never returns while a reader thread still holds a deferred frame.
        drop(deferred);
        match converted {
            Ok(Some(nv12)) => {
                let unused = {
                    let mut state = self.latest.lock();
                    if !self.stopped.load(Ordering::Acquire)
                        && state.picture.is_none()
                        && state.deferred.as_ref().is_some_and(|cur| {
                            cur.frame_seq == frame_seq && self.cover_current(cur.cover_gen)
                        })
                    {
                        let cur = state.deferred.take().expect("checked above");
                        state.picture = Some(Picture {
                            sequence: cur.sequence,
                            pts: cur.pts,
                            published: cur.published,
                            repeated: cur.repeated,
                            cover_gen: cur.cover_gen,
                            nv12: Arc::new(nv12),
                        });
                        None
                    } else {
                        Some(nv12)
                    }
                };
                if let Some(buf) = unused {
                    readback.spare_nv12 = buf;
                } else {
                    drop(readback);
                    self.changed.notify_all();
                }
                true
            }
            Ok(None) => false,
            Err(error) => {
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "virtual_camera: convert deferred frame: {error:#}"
                );
                let mut state = self.latest.lock();
                if state
                    .deferred
                    .as_ref()
                    .is_some_and(|cur| cur.frame_seq == frame_seq)
                {
                    state.deferred = None;
                }
                true
            }
        }
    }
}

struct ReaderGuard {
    feed: Arc<Feed>,
    id: u64,
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        let removed = {
            let mut state = self.feed.latest.lock();
            state
                .readers
                .iter()
                .position(|(id, _)| *id == self.id)
                .map(|index| state.readers.swap_remove(index).1)
        };
        drop(removed);
    }
}

struct Publisher {
    feed: Arc<Feed>,
    listener: Option<JoinHandle<Result<()>>>,
}

/// The local diagnostic reader needs the logical endpoint. It includes the
/// user's profile path and must never be part of a broadcast or normal reply.
pub fn publisher_endpoint() -> Result<(std::path::PathBuf, u32)> {
    let session = session_id(std::process::id())?;
    let path = isocast_vcam_wire::destination(&isocast_protocol::api::socket_path(), session);
    Ok((path, session))
}

pub(crate) fn open(
    platform: &crate::WindowsPlatform,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<Box<dyn CameraSink<Frame>>> {
    let mode = Mode::new(width, height, fps)?;
    let converter = Converter::for_software(
        &platform.graphics()?,
        width,
        height,
        fps,
        PixelFormat::Bgra8,
        8,
    )?;
    let (path, session) = publisher_endpoint()?;
    let listener =
        LocalListener::bind(&path).context("virtual_camera: bind owner-only publisher pipe")?;
    let feed = Arc::new(Feed {
        readback: Mutex::new(Readback {
            platform: platform.clone(),
            converter: Some(converter),
            staging: None,
            bgra: Vec::new(),
            spare_nv12: Vec::new(),
        }),
        latest: Mutex::new(FeedState::new()),
        changed: Condvar::new(),
        stopped: AtomicBool::new(false),
        cover: OnceLock::new(),
        mode,
    });
    let shared = Arc::clone(&feed);
    let worker = thread::Builder::new()
        .name("camera pipe".into())
        .spawn(move || serve(listener, session, shared))?;
    Ok(Box::new(Publisher {
        feed,
        listener: Some(worker),
    }))
}

fn session_id(pid: u32) -> windows::core::Result<u32> {
    let mut session = 0;
    // SAFETY: our own PID or the authenticated pipe peer (IPC holds its process handle).
    unsafe { ProcessIdToSessionId(pid, &mut session)? };
    Ok(session)
}

fn serve(listener: LocalListener, session: u32, feed: Arc<Feed>) -> Result<()> {
    let mut readers: Vec<JoinHandle<()>> = Vec::with_capacity(READERS);
    let result = (|| -> Result<()> {
        while !feed.stopped.load(Ordering::Acquire) {
            let client = match listener.accept_timeout(IDLE) {
                Ok(pipe) => Stream::Local(pipe),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::PermissionDenied
                            | io::ErrorKind::BrokenPipe
                    ) =>
                {
                    continue;
                }
                Err(e) => {
                    // A client can exit during peer verification. Only that
                    // connection failed; leave the feed and its readers live.
                    isocast_diagnostics::diagnostic!("warn"; "virtual_camera: accept reader: {e}");
                    thread::sleep(IDLE); // bound retries on a persistent OS error
                    continue;
                }
            };
            for i in (0..readers.len()).rev() {
                if readers[i].is_finished() {
                    readers
                        .swap_remove(i)
                        .join()
                        .map_err(|_| anyhow::anyhow!("virtual_camera reader panicked"))?;
                }
            }
            if readers.len() >= READERS
                || isocast_ipc::peer_pid(&client)
                    .ok()
                    .and_then(|pid| session_id(pid).ok())
                    != Some(session)
            {
                continue;
            }
            let Ok(cancel_stream) = client.try_clone() else {
                continue;
            };
            let reader_id = {
                let mut state = feed.latest.lock();
                if feed.stopped.load(Ordering::Acquire) {
                    break;
                }
                let id = state.next_reader_id;
                state.next_reader_id = id.wrapping_add(1);
                state.readers.push((id, cancel_stream));
                id
            };
            let guard = ReaderGuard {
                feed: Arc::clone(&feed),
                id: reader_id,
            };
            let shared = Arc::clone(&feed);
            readers.push(
                thread::Builder::new()
                    .name("camera reader".into())
                    .spawn(move || {
                        let _guard = guard;
                        // Closed clients and stalled writes end only this subscription.
                        if let Err(error) = deliver(client, &shared) {
                            isocast_diagnostics::diagnostic!(
                                "debug";
                                "camera reader disconnected: {error}"
                            );
                        }
                    })?,
            );
        }
        Ok(())
    })();
    feed.stop();
    let mut panic_error = None;
    for reader in readers {
        if reader.join().is_err() && panic_error.is_none() {
            panic_error = Some(anyhow::anyhow!("virtual_camera reader panicked"));
        }
    }
    result?;
    if let Some(error) = panic_error {
        return Err(error);
    }
    Ok(())
}

fn next_picture(pipe: &Stream, feed: &Feed, seen: u64) -> Option<Picture> {
    loop {
        let need_convert = {
            let mut state = feed.latest.lock();
            loop {
                if feed.stopped.load(Ordering::Acquire) {
                    return None;
                }
                if let Some(picture) = &state.picture
                    && picture.sequence != seen
                    && feed.cover_current(picture.cover_gen)
                {
                    return Some(picture.clone());
                }
                if state.picture.is_none()
                    && state.deferred.as_ref().is_some_and(|deferred| {
                        deferred.sequence != seen && feed.cover_current(deferred.cover_gen)
                    })
                {
                    break true;
                }
                if feed.changed.wait_for(&mut state, IDLE).timed_out() {
                    break false;
                }
            }
        };
        if !need_convert {
            if pipe.hung_up() {
                return None;
            }
            continue;
        }
        if !feed.materialize_deferred() {
            if pipe.hung_up() {
                return None;
            }
            let mut state = feed.latest.lock();
            if feed.stopped.load(Ordering::Acquire) {
                return None;
            }
            if state.picture.is_none() && state.deferred.is_some() {
                let _ = feed.changed.wait_for(&mut state, Duration::from_millis(5));
            }
        }
    }
}

fn deliver(mut pipe: Stream, feed: &Feed) -> io::Result<()> {
    pipe.set_write_timeout(Some(WRITE_LIMIT))?;
    let mut seen = 0;
    let mut cover_output: Option<CoverOutput> = None;
    while let Some(picture) = next_picture(&pipe, feed, seen) {
        // Register lazily before the first write so a reader accepted between
        // `open` and `set_cover` is still gated before seeing any picture.
        let _write = if let Some(cover) = feed.cover.get() {
            let gate = cover_output.get_or_insert_with(|| {
                let cancel = pipe.try_clone().ok().map(|cut| {
                    Box::new(move || {
                        // Named-pipe shutdown cancels both directions, then
                        // joins outstanding OS operations. Never block Cover.
                        if let Ok(stream) = cut.try_clone() {
                            let _ = thread::Builder::new()
                                .name("camera pipe cut".into())
                                .spawn(move || stream.shutdown(Shutdown::Both));
                        }
                    }) as Box<dyn Fn() + Send + Sync>
                });
                cover.output("the virtual camera", cancel)
            });
            let Some(write) = gate.begin(picture.cover_gen) else {
                if cover.times() == picture.cover_gen {
                    // Cancelled at an earlier Cover deadline; let the client reconnect.
                    return Ok(());
                }
                seen = picture.sequence;
                continue;
            };
            Some(write)
        } else {
            None
        };
        // V1: 48 little-endian header bytes, followed by tightly packed
        // Rec.709 limited NV12, Y then interleaved UV. A new pipe = a new
        // sequence space. Even a late join during hold gets a complete picture.
        let header = Header {
            mode: feed.mode,
            repeated: picture.repeated,
            sequence: picture.sequence,
            source_ns: picture.pts.as_nanos(),
            delivery_ns: picture.published.as_nanos(),
        };
        pipe.write_all(&header.encode())?;
        pipe.write_all(&picture.nv12)?;
        seen = picture.sequence;
    }
    Ok(())
}

impl CameraSink<Frame> for Publisher {
    fn retire_video(&mut self) {
        let mut readback = self.feed.readback.lock();
        readback.staging = None;
        readback.converter = None;
        self.feed.latest.lock().deferred = None;
    }
    fn fits_canvas(&self) -> bool {
        // Server 2022 WARP can lose the recording device when re-importing
        // its composited BGRA as a second DX12 draw's input. Read it once
        // and fit on this expendable worker. Hardware keeps the GPU fit.
        isocast_engine::governor::is_software_renderer()
    }
    fn clear_last(&mut self) {
        let old = self.feed.latest.lock().clear();
        if let Some(mut buf) = old.and_then(Arc::into_inner) {
            buf.fill(0);
            if let Some(mut readback) = self.feed.readback.try_lock() {
                readback.spare_nv12 = buf;
            }
        }
    }
    fn set_cover(&mut self, cover: Arc<Cover>) {
        let _ = self.feed.cover.set(cover);
    }
    fn send(&mut self, frame: &Frame, pts: Time) -> Result<bool> {
        let generation = self.feed.cover_times();
        self.send_with_cover(frame, pts, generation)
    }
    fn send_with_cover(&mut self, frame: &Frame, pts: Time, generation: u64) -> Result<bool> {
        frame.generation().check()?;
        ensure!(
            frame.pixel_format() == PixelFormat::Bgra8
                && u64::from(frame.width()) * u64::from(frame.height()) <= 3840 * 2160,
            "virtual_camera: expected a same-device BGRA canvas of at most 3840×2160 pixels"
        );
        let pts = Time::from_nanos(pts.as_nanos().max(0));
        // With zero readers, skip BGRA readback and NV12 conversion while still
        // clearing any stale/pre-Cover picture and advancing `next_sequence` in
        // lockstep with `frames_sent`.
        let deferred_old = {
            let mut state = self.feed.latest.lock();
            ensure!(
                !self.feed.stopped.load(Ordering::Acquire),
                "virtual_camera: publisher stopped"
            );
            if state.is_stale(pts) || !self.feed.cover_current(generation) {
                return Ok(false);
            }
            if state.readers.is_empty() {
                let Some((sequence, published)) = state.advance(pts, crate::now()) else {
                    return Ok(false);
                };
                let old = state.clear();
                state.deferred = Some(Deferred {
                    frame: frame.clone(),
                    frame_seq: sequence,
                    sequence,
                    pts,
                    published,
                    repeated: false,
                    cover_gen: generation,
                });
                Some(old)
            } else {
                None
            }
        };
        if let Some(old) = deferred_old {
            if let Some(buf) = old.and_then(Arc::into_inner)
                && let Some(mut readback) = self.feed.readback.try_lock()
            {
                readback.spare_nv12 = buf;
            }
            return Ok(true);
        }
        let mut readback = self.feed.readback.lock();
        let Some(nv12) = readback.convert(frame, self.feed.mode)? else {
            return Ok(false);
        };
        let old = {
            let mut state = self.feed.latest.lock();
            if self.feed.stopped.load(Ordering::Acquire) {
                readback.spare_nv12 = nv12;
                bail!("virtual_camera: publisher stopped");
            }
            if !self.feed.cover_current(generation) {
                readback.spare_nv12 = nv12;
                return Ok(false);
            }
            let Some((sequence, published)) = state.advance(pts, crate::now()) else {
                readback.spare_nv12 = nv12;
                return Ok(false);
            };
            state.deferred = None;
            state.picture.replace(Picture {
                sequence,
                pts,
                published,
                repeated: false,
                cover_gen: generation,
                nv12: Arc::new(nv12),
            })
        };
        if let Some(buf) = old.and_then(|picture| Arc::into_inner(picture.nv12)) {
            readback.spare_nv12 = buf;
        }
        drop(readback);
        self.feed.changed.notify_all();
        Ok(true)
    }
    fn repeat_last(&mut self) -> Result<bool> {
        let notify = {
            let mut state = self.feed.latest.lock();
            ensure!(
                !self.feed.stopped.load(Ordering::Acquire),
                "virtual_camera: publisher stopped"
            );
            if let Some((pts, cover_gen)) = state
                .picture
                .as_ref()
                .map(|picture| (picture.pts, picture.cover_gen))
            {
                if !self.feed.cover_current(cover_gen) {
                    return Ok(false);
                }
                let Some((sequence, published)) = state.advance(pts, crate::now()) else {
                    return Ok(false);
                };
                let picture = state.picture.as_mut().expect("checked above");
                picture.sequence = sequence;
                picture.published = published;
                picture.repeated = true;
                true
            } else if let Some((pts, cover_gen)) = state
                .deferred
                .as_ref()
                .map(|deferred| (deferred.pts, deferred.cover_gen))
            {
                if !self.feed.cover_current(cover_gen) {
                    return Ok(false);
                }
                let Some((sequence, published)) = state.advance(pts, crate::now()) else {
                    return Ok(false);
                };
                let deferred = state.deferred.as_mut().expect("checked above");
                deferred.sequence = sequence;
                deferred.published = published;
                deferred.repeated = true;
                !state.readers.is_empty()
            } else {
                return Ok(false);
            }
        };
        if notify {
            self.feed.changed.notify_all();
        }
        Ok(true)
    }
    fn transport(&self) -> &'static str {
        "windows-directshow"
    }
    fn destination(&self) -> Option<&str> {
        Some("Isocast Camera (DirectShow)")
    }
    fn close(&mut self) -> Result<()> {
        self.feed.stop();
        if let Some(worker) = self.listener.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("virtual_camera publisher panicked"))??;
        }
        Ok(())
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            isocast_diagnostics::diagnostic!("warn"; "virtual camera close: {error:#}");
        }
    }
}
