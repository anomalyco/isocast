use isocast_ipc::Stream;
use isocast_vcam_wire::{HEADER_BYTES, Header, Mode, destination};
use std::{
    ffi::c_void,
    io::{self, Read},
    mem::MaybeUninit,
    net::Shutdown,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;

fn session(pid: u32) -> io::Result<u32> {
    let mut id = 0;
    // SAFETY: id is a writable DWORD for the duration of the call.
    if unsafe { ProcessIdToSessionId(pid, &mut id) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(id)
    }
}
fn endpoint() -> io::Result<(PathBuf, u32)> {
    let id = session(std::process::id())?;
    Ok((destination(&isocast_protocol::api::socket_path(), id), id))
}
fn connect((path, id): &(PathBuf, u32)) -> io::Result<Stream> {
    // One authenticated attempt; the caller controls its retry deadline.
    let pipe = Stream::Local(isocast_ipc::LocalStream::try_connect(path)?);
    if session(isocast_ipc::peer_pid(&pipe)?)? != *id {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(pipe)
}
fn header(pipe: &mut Stream, last: Option<Header>) -> io::Result<Header> {
    let mut h = [0; HEADER_BYTES];
    pipe.read_exact(&mut h)?;
    Header::decode(&h, last)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Format {
    width: u32,
    height: u32,
    fps: u32,
}

extern "C" fn camera_probe() -> Format {
    catch_unwind(|| -> io::Result<Format> {
        let until = Instant::now() + Duration::from_millis(100);
        let ep = endpoint()?;
        let mut pipe = loop {
            if Instant::now() >= until {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match connect(&ep) {
                Ok(pipe) => break pipe,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let left = until.saturating_duration_since(Instant::now());
                    thread::sleep(left.min(Duration::from_millis(5)));
                }
                Err(e) => return Err(e),
            }
        };
        let mut bytes = [0; HEADER_BYTES];
        let mut rest = bytes.as_mut_slice();
        while !rest.is_empty() {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            pipe.set_read_timeout(Some(remaining))?;
            let n = pipe.read(rest)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            rest = &mut rest[n..];
        }
        let mode = Header::decode(&bytes, None)?.mode;
        Ok(Format {
            width: mode.width(),
            height: mode.height(),
            fps: mode.fps(),
        })
    })
    .ok()
    .and_then(Result::ok)
    .unwrap_or(Format {
        width: 1280,
        height: 720,
        fps: 30,
    })
}

struct Picture {
    id: (u64, u64),
    mode: Mode,
    data: Vec<u8>,
}
#[derive(Default)]
struct State {
    stopped: bool,
    pipe: Option<Stream>,
    latest: Option<Arc<Picture>>,
}
type Shared = (Mutex<State>, Condvar);

fn read_generation(shared: &Shared, mut pipe: Stream, generation: u64) -> io::Result<()> {
    pipe.set_read_timeout(Some(Duration::from_secs(2)))?;
    {
        let mut state = shared.0.lock().unwrap();
        if state.stopped {
            return Ok(());
        }
        state.pipe = Some(pipe.try_clone()?);
    }
    let mut previous = None;
    let mut spare = Vec::new();
    loop {
        let h = header(&mut pipe, previous)?;
        spare.resize(h.mode.nv12_len(), 0);
        pipe.read_exact(&mut spare)?;
        // Consecutive held samples carry identical bytes. Preserve the Arc so
        // reconnect/fallback scaling and YUY2 packing aren't repeated at 30 Hz.
        if !h.repeated || previous.is_none_or(|p| h.sequence - p.sequence != 1) {
            let picture = Arc::new(Picture {
                id: (generation, h.sequence),
                mode: h.mode,
                data: std::mem::take(&mut spare),
            });
            let old = shared.0.lock().unwrap().latest.replace(picture);
            if let Some(p) = old.and_then(Arc::into_inner) {
                spare = p.data;
            }
        }
        previous = Some(h);
    }
}

struct Receiver {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    mode: Mode,
    yuy2: bool,
    /// `(connection_generation, sequence)` instead of `Arc<Picture>` so
    /// `read_generation` can reclaim `spare` via `Arc::into_inner`.
    cached_id: Option<(u64, u64)>,
    output: Vec<u8>,
    scratch_nv12: Vec<u8>,
    sx: Vec<u32>,
}

fn copy_to_uninit(src: &[u8], dst: &mut [MaybeUninit<u8>]) {
    assert_eq!(src.len(), dst.len());
    // SAFETY: `src` is initialized for `src.len()` bytes, `dst` is uniquely
    // borrowed for writes of the same length, and the two slices cannot overlap.
    unsafe {
        std::ptr::copy_nonoverlapping(src.as_ptr(), dst.as_mut_ptr().cast::<u8>(), src.len());
    }
}

impl Receiver {
    fn open(mode: Mode, yuy2: bool) -> io::Result<Self> {
        let mut output = Vec::new();
        let mut scratch_nv12 = Vec::new();
        let mut sx = Vec::new();
        render_into(mode, yuy2, None, &mut output, &mut scratch_nv12, &mut sx);
        let shared = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let feed = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("Isocast camera IPC".into())
            .spawn(move || {
                let mut generation = 0u64;
                while !feed.0.lock().unwrap().stopped {
                    // Any transport, identity or format failure invalidates this
                    // generation; never retain old pixels while attempting reopen.
                    if let Ok(pipe) = endpoint().and_then(|ep| connect(&ep)) {
                        generation = generation.wrapping_add(1);
                        let _ = read_generation(&feed, pipe, generation);
                    }
                    let mut state = feed.0.lock().unwrap();
                    state.latest = None;
                    state.pipe = None;
                    let _wait = feed
                        .1
                        .wait_timeout_while(state, Duration::from_millis(200), |s| !s.stopped)
                        .unwrap();
                }
            })?;
        Ok(Self {
            shared,
            worker: Some(worker),
            mode,
            yuy2,
            cached_id: None,
            output,
            scratch_nv12,
            sx,
        })
    }
    fn fill(&mut self, dst: &mut [MaybeUninit<u8>]) -> bool {
        let live = self.shared.0.lock().unwrap().latest.clone();
        let live_id = live.as_ref().map(|p| p.id);
        if let Some(p) = live.as_ref()
            && !self.yuy2
            && p.mode.width() == self.mode.width()
            && p.mode.height() == self.mode.height()
        {
            // Native mode: copy directly to the consumer's allocator buffer.
            // Update `cached_id` so a later `live -> None` edge redraws `OFF`.
            copy_to_uninit(&p.data, dst);
            self.cached_id = live_id;
            return true;
        }
        if live_id != self.cached_id {
            render_into(
                self.mode,
                self.yuy2,
                live.as_deref(),
                &mut self.output,
                &mut self.scratch_nv12,
                &mut self.sx,
            );
            self.cached_id = live_id;
        }
        copy_to_uninit(&self.output, dst);
        true
    }
}
impl Drop for Receiver {
    fn drop(&mut self) {
        let mut state = self.shared.0.lock().unwrap();
        state.stopped = true;
        let pipe = state.pipe.take();
        drop(state);
        if let Some(p) = pipe {
            let _ = p.shutdown(Shutdown::Both);
        }
        self.shared.1.notify_all();
        if let Some(t) = self.worker.take() {
            let _ = t.join();
        }
    }
}

// A graph's sample type cannot silently change after connection. Fit a new
// generation to the existing pin (e.g. a graph opened while the camera was off).
fn render_into(
    mode: Mode,
    yuy2: bool,
    picture: Option<&Picture>,
    out: &mut Vec<u8>,
    scratch_nv12: &mut Vec<u8>,
    sx: &mut Vec<u32>,
) {
    let (w, h) = (mode.width() as usize, mode.height() as usize);
    if let Some(p) = picture
        && (p.mode.width() as usize, p.mode.height() as usize) == (w, h)
    {
        if yuy2 {
            pack_yuy2(&p.data, w, h, out);
        } else {
            out.resize(mode.nv12_len(), 0);
            out.copy_from_slice(&p.data);
        }
        return;
    }
    if yuy2 {
        render_nv12(mode, picture, scratch_nv12, sx);
        pack_yuy2(scratch_nv12, w, h, out);
    } else {
        render_nv12(mode, picture, out, sx);
    }
}

fn render_nv12(mode: Mode, picture: Option<&Picture>, out: &mut Vec<u8>, sx: &mut Vec<u32>) {
    let (w, h) = (mode.width() as usize, mode.height() as usize);
    let y_len = w * h;
    let total = mode.nv12_len();
    if out.len() != total {
        out.clear();
        out.reserve(total);
        out.resize(y_len, 16);
        out.resize(total, 128);
    } else {
        out[..y_len].fill(16);
        out[y_len..].fill(128);
    }
    let (luma, chroma) = out.split_at_mut(y_len);
    if let Some(p) = picture {
        let (sw, sh) = (p.mode.width() as usize, p.mode.height() as usize);
        // Mode bounds dimensions to 3840x2160, so any product of two dimensions
        // (at most 3840 * 3840 = 14_745_600) fits in u32 without 64-bit division
        // on 32-bit x86 hosts.
        let scale = |a: u32, b: u32, c: u32| a * b / c;
        let (wu, hu, swu, shu) = (w as u32, h as u32, sw as u32, sh as u32);
        let dw = (scale(swu, hu, shu).clamp(2, wu) & !1) as usize;
        let dh = (scale(shu, wu, swu).clamp(2, hu) & !1) as usize;
        let (ox, oy) = (((w - dw) / 2) & !1, ((h - dh) / 2) & !1);
        let (dwu, dhu) = (dw as u32, dh as u32);
        sx.clear();
        sx.extend((0..dwu).map(|x| scale(x, swu, dwu)));
        let (src_y, src_uv) = p.data.split_at(sw * sh);
        for y in 0..dh {
            let sy = scale(y as u32, shu, dhu) as usize;
            let src_row = &src_y[sy * sw..(sy + 1) * sw];
            let dst_row = &mut luma[(oy + y) * w + ox..(oy + y) * w + ox + dw];
            for (dst, &src_x) in dst_row.iter_mut().zip(sx.iter()) {
                *dst = src_row[src_x as usize];
            }
            if y.is_multiple_of(2) {
                let src_uv_row = &src_uv[(sy / 2) * sw..(sy / 2 + 1) * sw];
                let dst_uv_row = &mut chroma[(oy + y) / 2 * w + ox..(oy + y) / 2 * w + ox + dw];
                for x in (0..dw).step_by(2) {
                    let src_x = (sx[x] as usize) & !1;
                    dst_uv_row[x..x + 2].copy_from_slice(&src_uv_row[src_x..src_x + 2]);
                }
            }
        }
    } else {
        // A centered, quiet "OFF" slate, drawn only on a live -> off edge.
        let glyphs = [[7, 5, 5, 5, 7], [7, 4, 6, 4, 4], [7, 4, 6, 4, 4]];
        let s = (w / 32).min(h / 16);
        for (n, g) in glyphs.iter().enumerate() {
            for (y, row) in g.iter().enumerate() {
                for x in 0..3 {
                    if row & (4 >> x) != 0 {
                        for dy in 0..s {
                            let i = ((h - 5 * s) / 2 + y * s + dy) * w
                                + (w - 11 * s) / 2
                                + (n * 4 + x) * s;
                            luma[i..i + s].fill(170);
                        }
                    }
                }
            }
        }
    }
}

fn pack_yuy2(nv12: &[u8], w: usize, h: usize, out: &mut Vec<u8>) {
    out.resize(w * h * 2, 0);
    let (luma, chroma) = nv12.split_at(w * h);
    for (y, (y_row, dst_row)) in luma
        .chunks_exact(w)
        .zip(out.chunks_exact_mut(w * 2))
        .enumerate()
    {
        let uv_row = &chroma[(y / 2) * w..(y / 2 + 1) * w];
        for ((y_pair, uv_pair), dst) in y_row
            .as_chunks::<2>()
            .0
            .iter()
            .zip(uv_row.as_chunks::<2>().0.iter())
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
        {
            *dst = [y_pair[0], uv_pair[0], y_pair[1], uv_pair[1]];
        }
    }
}

// The SDK filter owns this box for one Run interval. Only its delivery thread
// calls fill; Stop joins that thread before returning ownership to close.
extern "C" fn camera_open(format: Format, yuy2: bool) -> *mut c_void {
    catch_unwind(|| {
        Mode::new(format.width, format.height, format.fps)
            .and_then(|m| Receiver::open(m, yuy2))
            .map_or(std::ptr::null_mut(), |r| Box::into_raw(Box::new(r)).cast())
    })
    .unwrap_or(std::ptr::null_mut())
}
unsafe extern "C" fn camera_fill(receiver: *mut c_void, data: *mut u8, len: usize) -> bool {
    // On panic the delivery thread aborts the graph; it never reuses this sample.
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: a non-null receiver is the open box used exclusively by this delivery thread.
        let Some(r) = (unsafe { receiver.cast::<Receiver>().as_mut() }) else {
            return false;
        };
        let pixels = r.mode.width() as usize * r.mode.height() as usize;
        let required = if r.yuy2 {
            pixels * 2
        } else {
            r.mode.nv12_len()
        };
        if data.is_null() || len < required {
            return false;
        }
        // SAFETY: the allocator sample grants exclusive write access to at least
        // `required` bytes (possibly uninitialized) until `fill` returns.
        let dst =
            unsafe { std::slice::from_raw_parts_mut(data.cast::<MaybeUninit<u8>>(), required) };
        r.fill(dst)
    }))
    .unwrap_or(false)
}
unsafe extern "C" fn camera_close(receiver: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !receiver.is_null() {
            // SAFETY: the filter joined the delivery thread (or never started it) and returns the open box once.
            drop(unsafe { Box::from_raw(receiver.cast::<Receiver>()) });
        }
    }));
}

// Hand the native factory private callbacks, not DLL exports callable by apps.
// Layout and calling conventions match CameraApi in native/camera.h.
#[repr(C)]
struct CameraApi {
    probe: extern "C" fn() -> Format,
    open: extern "C" fn(Format, bool) -> *mut c_void,
    fill: unsafe extern "C" fn(*mut c_void, *mut u8, usize) -> bool,
    close: unsafe extern "C" fn(*mut c_void),
}
static API: CameraApi = CameraApi {
    probe: camera_probe,
    open: camera_open,
    fill: camera_fill,
    close: camera_close,
};

unsafe extern "C" {
    fn camera_factory(
        api: &CameraApi,
        cls: *const c_void,
        iid: *const c_void,
        out: *mut *mut c_void,
    ) -> i32;
}

#[unsafe(no_mangle)]
unsafe extern "system" fn DllGetClassObject(
    cls: *const c_void,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    // SAFETY: COM supplies the CLSID, IID and output slot per DllGetClassObject's ABI; API lives for the DLL's lifetime.
    unsafe { camera_factory(&API, cls, iid, out) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(mode: Mode, yuy2: bool, picture: Option<&Picture>) -> Vec<u8> {
        let (mut out, mut scratch, mut sx) = (Vec::new(), Vec::new(), Vec::new());
        render_into(mode, yuy2, picture, &mut out, &mut scratch, &mut sx);
        out
    }

    #[test]
    fn off_slate_at_nonstandard_dimensions() {
        // NV12 forbids odd planes, but the centering arithmetic can still
        // have odd remainders in both axes (and scale to zero at tiny sizes).
        assert!(Mode::new(35, 19, 30).is_err());
        let mode = Mode::new(34, 18, 30).unwrap();
        let out = render(mode, false, None);
        let mut expected = vec![16; 34 * 18];
        for (y, row) in [
            "###.###.###",
            "#.#.#...#..",
            "#.#.##..##.",
            "#.#.#...#..",
            "###.#...#..",
        ]
        .iter()
        .enumerate()
        {
            for (x, c) in row.bytes().enumerate() {
                if c == b'#' {
                    expected[(6 + y) * 34 + 11 + x] = 170;
                }
            }
        }
        expected.resize(mode.nv12_len(), 128);
        assert_eq!(out, expected);
        assert_eq!(
            render(Mode::new(2, 2, 30).unwrap(), true, None),
            [16, 128, 16, 128, 16, 128, 16, 128]
        );
    }

    #[test]
    fn yuy2_keeps_luma_and_reuses_chroma_on_both_lines() {
        let mode = Mode::new(2, 2, 30).unwrap();
        let p = Picture {
            id: (1, 1),
            mode,
            data: vec![16, 37, 52, 230, 109, 140],
        };
        assert_eq!(
            render(mode, true, Some(&p)),
            [16, 109, 37, 140, 52, 109, 230, 140]
        );
        let wide = Mode::new(8, 2, 30).unwrap();
        let bytes = render(wide, false, Some(&p));
        assert_eq!(&bytes[..8], &[16, 16, 16, 37, 16, 16, 16, 16]);
        assert_eq!(&bytes[16..], &[128, 128, 109, 140, 128, 128, 128, 128]);
    }

    #[test]
    fn fill_releases_picture_arc_and_redraws_off_after_native_frame() {
        let mode = Mode::new(4, 2, 30).unwrap();
        let small = Mode::new(2, 2, 30).unwrap();
        let off = render(mode, false, None);
        let shared = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let mut rx = Receiver {
            shared: Arc::clone(&shared),
            worker: None,
            mode,
            yuy2: false,
            cached_id: None,
            output: off.clone(),
            scratch_nv12: Vec::new(),
            sx: Vec::new(),
        };
        let mut dst = vec![MaybeUninit::<u8>::uninit(); mode.nv12_len()];
        let read_dst = |buf: &[MaybeUninit<u8>]| -> Vec<u8> {
            // SAFETY: `fill` initialized every byte of `buf`.
            buf.iter().map(|b| unsafe { b.assume_init() }).collect()
        };

        // Scaled frame populates `rx.output` without retaining the `Arc`.
        shared.0.lock().unwrap().latest = Some(Arc::new(Picture {
            id: (1, 1),
            mode: small,
            data: vec![200, 200, 200, 200, 90, 180],
        }));
        assert!(rx.fill(&mut dst));
        assert_ne!(read_dst(&dst), off);
        let native_data = vec![80; mode.nv12_len()];
        let old = shared.0.lock().unwrap().latest.replace(Arc::new(Picture {
            id: (2, 1),
            mode,
            data: native_data.clone(),
        }));
        assert!(Arc::into_inner(old.unwrap()).is_some());

        // Native frame also leaves refcount at 1 and updates `cached_id`.
        let ptr = (&raw mut rx).cast::<c_void>();
        let len = dst.len();
        assert!(!unsafe { camera_fill(ptr, dst.as_mut_ptr().cast(), len - 1) });
        assert!(unsafe { camera_fill(ptr, dst.as_mut_ptr().cast(), len) });
        assert_eq!(read_dst(&dst), native_data);
        let old = shared.0.lock().unwrap().latest.take();
        assert!(Arc::into_inner(old.unwrap()).is_some());

        // `live -> None` after a native frame must redraw `OFF`, not the stale scaled frame.
        assert!(rx.fill(&mut dst));
        assert_eq!(read_dst(&dst), off);
    }
}
