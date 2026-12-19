//! The optional DirectShow component and its latest-picture publisher. Each local
//! reader owns at most one in-flight CPU picture. Neither pipe I/O nor a
//! downstream DXGI lease runs on the program/recording path.
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use isocast_engine::{Time, record::CameraSink};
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
    nv12: Arc<Vec<u8>>,
}

struct Feed {
    latest: Mutex<Option<Picture>>,
    changed: Condvar,
    stopped: AtomicBool,
    mode: Mode,
}

struct Publisher {
    feed: Arc<Feed>,
    platform: crate::WindowsPlatform,
    converter: Option<Converter>,
    staging: Option<((u32, u32), ID3D11Texture2D)>,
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
        latest: Mutex::new(None),
        changed: Condvar::new(),
        stopped: AtomicBool::new(false),
        mode,
    });
    let shared = Arc::clone(&feed);
    let worker = thread::Builder::new()
        .name("camera pipe".into())
        .spawn(move || serve(listener, session, shared))?;
    Ok(Box::new(Publisher {
        platform: platform.clone(),
        converter: Some(converter),
        staging: None,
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
            let feed = Arc::clone(&feed);
            readers.push(thread::Builder::new().name("camera reader".into()).spawn(move || {
                // Closed clients and stalled writes end only this subscription.
                if let Err(error) = deliver(client, &feed) {
                    isocast_diagnostics::diagnostic!("debug"; "camera reader disconnected: {error}");
                }
            })?);
        }
        Ok(())
    })();
    feed.stopped.store(true, Ordering::Release);
    feed.changed.notify_all();
    for reader in readers {
        reader
            .join()
            .map_err(|_| anyhow::anyhow!("virtual_camera reader panicked"))?;
    }
    result
}

fn deliver(mut pipe: Stream, feed: &Feed) -> io::Result<()> {
    pipe.set_write_timeout(Some(WRITE_LIMIT))?;
    let mut seen = 0;
    loop {
        let picture = {
            let mut latest = feed.latest.lock();
            while !feed.stopped.load(Ordering::Acquire)
                && latest.as_ref().is_none_or(|p| p.sequence == seen)
            {
                if feed.changed.wait_for(&mut latest, IDLE).timed_out() {
                    drop(latest);
                    if pipe.hung_up() {
                        return Ok(());
                    }
                    latest = feed.latest.lock();
                }
            }
            if feed.stopped.load(Ordering::Acquire) {
                return Ok(());
            }
            latest.as_ref().expect("new picture above").clone()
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
}

impl Publisher {
    fn publish(&self, live: Option<(Time, Vec<u8>)>) -> Result<bool> {
        ensure!(
            !self.feed.stopped.load(Ordering::Acquire),
            "virtual_camera: publisher stopped"
        );
        let Some(mut latest) = self.feed.latest.try_lock() else {
            return Ok(false);
        };
        let sequence = latest.as_ref().map_or(1, |p| p.sequence + 1);
        let published = crate::now();
        match (live, latest.as_mut()) {
            (Some((pts, bytes)), _) => {
                *latest = Some(Picture {
                    sequence,
                    pts,
                    published,
                    repeated: false,
                    nv12: Arc::new(bytes),
                })
            }
            (None, Some(p)) => {
                p.sequence = sequence;
                p.published = published;
                p.repeated = true;
            }
            (None, None) => return Ok(false),
        }
        drop(latest);
        self.feed.changed.notify_all();
        Ok(true)
    }
}

impl CameraSink<Frame> for Publisher {
    fn retire_video(&mut self) {
        self.staging = None;
        self.converter = None;
    }
    fn fits_canvas(&self) -> bool {
        // Server 2022 WARP can lose the recording device when re-importing
        // its composited BGRA as a second DX12 draw's input. Read it once
        // and fit on this expendable worker. Hardware keeps the GPU fit.
        isocast_engine::governor::is_software_renderer()
    }
    fn send(&mut self, frame: &Frame, pts: Time) -> Result<bool> {
        let mode = self.feed.mode;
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
        let Some(nv12) = converter.camera_nv12(frame, &mut self.staging)? else {
            return Ok(false);
        };
        self.publish(Some((pts, nv12)))
    }
    fn repeat_last(&mut self) -> Result<bool> {
        self.publish(None)
    }
    fn transport(&self) -> &'static str {
        "windows-directshow"
    }
    fn destination(&self) -> Option<&str> {
        Some("Isocast Camera (DirectShow)")
    }
    fn close(&mut self) -> Result<()> {
        self.feed.stopped.store(true, Ordering::Release);
        self.feed.changed.notify_all();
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
