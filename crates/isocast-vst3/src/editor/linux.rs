//! X11 is optional until the editor opens. The plugin's X connection and timers
//! are driven by the same poll loop as the embedding window and control wake.
use std::ffi::c_void;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use vst3::Steinberg::{Linux::*, *};
use vst3::{ComPtr, ComRef};
use x11rb::connection::Connection;
use x11rb::properties::WmSizeHints;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask, InputFocus,
    PropMode, StackMode, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, CURRENT_TIME};

use super::{Editor, PlugFrame, Size, View};

pub(super) const PLATFORM: FIDString = kPlatformTypeX11EmbedWindowID;

pub struct Wake {
    read: OwnedFd,
    write: OwnedFd,
}

impl Wake {
    pub fn signal(&self) {
        // EAGAIN means the loop already has a pending wake.
        unsafe {
            libc::write(self.write.as_raw_fd(), (&1u8 as *const u8).cast(), 1);
        }
    }

    fn drain(&self) {
        let mut bytes = [0u8; 256];
        while unsafe {
            libc::read(
                self.read.as_raw_fd(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
            )
        } > 0
        {}
    }
}

struct Fd {
    handler: ComPtr<IEventHandler>,
    fd: FileDescriptor,
}

struct Timer {
    handler: Arc<ComPtr<ITimerHandler>>,
    interval: Duration,
    next: Instant,
}

pub(super) struct Handlers {
    wake: Arc<Wake>,
    fds: Mutex<Vec<Arc<Fd>>>,
    timers: Mutex<Vec<Timer>>,
}

impl Handlers {
    pub(super) fn new(wake: Arc<Wake>) -> Self {
        Self {
            wake,
            fds: Mutex::default(),
            timers: Mutex::default(),
        }
    }

    fn timeout(&self, mut wait: Duration) -> Duration {
        let now = Instant::now();
        for timer in self.timers.lock().unwrap().iter() {
            wait = wait.min(timer.next.saturating_duration_since(now));
        }
        wait
    }

    fn fire(&self) {
        let now = Instant::now();
        let mut due = Vec::new();
        for timer in self.timers.lock().unwrap().iter_mut() {
            if timer.next <= now {
                timer.next = now + timer.interval;
                due.push(timer.handler.clone());
            }
        }
        // Callbacks may unregister themselves or register new timers.
        for handler in due {
            unsafe {
                handler.onTimer();
            }
        }
    }
}

impl IRunLoopTrait for PlugFrame {
    unsafe fn registerEventHandler(
        &self,
        handler: *mut IEventHandler,
        fd: FileDescriptor,
    ) -> tresult {
        let Some(h) = (unsafe { ComRef::from_raw(handler) }) else {
            return kInvalidArgument;
        };
        if fd < 0 {
            return kInvalidArgument;
        }
        let entry = Arc::new(Fd {
            handler: h.to_com_ptr(),
            fd,
        });
        let mut fds = self.handlers.fds.lock().unwrap();
        if fds
            .iter()
            .any(|f| f.handler.as_ptr() == handler && f.fd == fd)
        {
            return kResultFalse;
        }
        fds.push(entry);
        drop(fds);
        self.handlers.wake.signal();
        kResultOk
    }

    unsafe fn unregisterEventHandler(&self, handler: *mut IEventHandler) -> tresult {
        let mut fds = self.handlers.fds.lock().unwrap();
        let (removed, keep): (Vec<_>, Vec<_>) =
            fds.drain(..).partition(|f| f.handler.as_ptr() == handler);
        *fds = keep;
        drop(fds);
        if removed.is_empty() {
            return kResultFalse;
        }
        self.handlers.wake.signal();
        kResultOk
    }

    unsafe fn registerTimer(
        &self,
        handler: *mut ITimerHandler,
        milliseconds: TimerInterval,
    ) -> tresult {
        let Some(h) = (unsafe { ComRef::from_raw(handler) }) else {
            return kInvalidArgument;
        };
        let interval = Duration::from_millis(milliseconds.max(1));
        let Some(next) = Instant::now().checked_add(interval) else {
            return kInvalidArgument;
        };
        let timer = Timer {
            handler: Arc::new(h.to_com_ptr()),
            interval,
            next,
        };
        let mut timers = self.handlers.timers.lock().unwrap();
        if timers.iter().any(|t| t.handler.as_ptr() == handler) {
            return kResultFalse;
        }
        timers.push(timer);
        drop(timers);
        self.handlers.wake.signal();
        kResultOk
    }

    unsafe fn unregisterTimer(&self, handler: *mut ITimerHandler) -> tresult {
        let mut timers = self.handlers.timers.lock().unwrap();
        let Some(index) = timers.iter().position(|t| t.handler.as_ptr() == handler) else {
            return kResultFalse;
        };
        let _removed = timers.swap_remove(index);
        drop(timers);
        self.handlers.wake.signal();
        kResultOk
    }
}

pub struct Pump {
    pub wake: Arc<Wake>,
}

fn poll_fd(fd: i32) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

impl Pump {
    pub fn new() -> Result<Self> {
        let mut fds = [-1; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let wake = unsafe {
            Wake {
                read: OwnedFd::from_raw_fd(fds[0]),
                write: OwnedFd::from_raw_fd(fds[1]),
            }
        };
        Ok(Self {
            wake: Arc::new(wake),
        })
    }

    pub(super) fn prepare(&mut self) -> Result<()> {
        ensure!(
            std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()),
            "VST3 editor requires DISPLAY (X11 or XWayland)"
        );
        Ok(())
    }

    pub fn wait(&self, mut timeout: Duration, editor: Option<&Editor>) -> Result<()> {
        let mut fds = vec![poll_fd(self.wake.read.as_raw_fd())];
        let mut snapshot = Vec::new();
        if let Some(editor) = editor {
            let window = editor.view.window();
            // A synchronous X11 reply may have buffered events in x11rb.
            if window.events(&editor.view).unwrap_or_else(|_| {
                editor.view.close.set(true);
                true
            }) {
                timeout = Duration::ZERO;
            }
            fds.push(poll_fd(window.conn.stream().as_raw_fd()));
            let handlers = &editor.frame.handlers;
            timeout = handlers.timeout(timeout);
            snapshot = handlers.fds.lock().unwrap().clone();
            fds.extend(snapshot.iter().map(|f| poll_fd(f.fd)));
        }
        let ms = timeout.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
        let count = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
        if count < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err.into());
            }
        }
        if fds[0].revents != 0 {
            self.wake.drain();
        }
        if let Some(editor) = editor {
            if fds[1].revents != 0 && editor.view.window().events(&editor.view).is_err() {
                editor.view.close.set(true);
            }
            for (entry, fd) in snapshot.iter().zip(&fds[2..]) {
                if fd.revents & libc::POLLIN != 0 {
                    unsafe {
                        entry.handler.onFDIsSet(entry.fd);
                    }
                }
                // A plugin can close a descriptor before unregistering it.
                // Leaving it in the poll set would spin the main thread.
                if fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    editor
                        .frame
                        .handlers
                        .fds
                        .lock()
                        .unwrap()
                        .retain(|f| !Arc::ptr_eq(f, entry));
                }
            }
            editor.frame.handlers.fire();
        }
        Ok(())
    }
}

pub(super) struct Window {
    conn: RustConnection,
    id: u32,
    protocols: Atom,
    delete: Atom,
    resizable: bool,
}

impl Window {
    pub(super) fn new(view: &Rc<View>, title: &str) -> Result<Self> {
        let (conn, screen) = RustConnection::connect(None)
            .context("cannot open DISPLAY for VST3 editor (X11 or XWayland required)")?;
        let screen = &conn.setup().roots[screen];
        let atom =
            |name: &[u8]| -> Result<Atom> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
        let protocols = atom(b"WM_PROTOCOLS")?;
        let delete = atom(b"WM_DELETE_WINDOW")?;
        let utf8 = atom(b"UTF8_STRING")?;
        let net_name = atom(b"_NET_WM_NAME")?;
        let id = conn.generate_id()?;
        let size = view.size.get();
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            id,
            screen.root,
            0,
            0,
            size.0 as u16,
            size.1 as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        )?
        .check()?;
        conn.change_property32(PropMode::REPLACE, id, protocols, AtomEnum::ATOM, &[delete])?;
        conn.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        )?;
        conn.change_property8(PropMode::REPLACE, id, net_name, utf8, title.as_bytes())?;
        conn.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"isocast-vst3\0Isocast\0",
        )?;
        let window = Self {
            conn,
            id,
            protocols,
            delete,
            resizable: view.can_resize,
        };
        window.hints(size)?;
        window.conn.flush()?;
        Ok(window)
    }

    fn hints(&self, Size(w, h): Size) -> Result<()> {
        if !self.resizable {
            let mut hints = WmSizeHints::new();
            hints.min_size = Some((w, h));
            hints.max_size = Some((w, h));
            hints.set_normal_hints(&self.conn, self.id)?;
        }
        Ok(())
    }

    pub(super) fn handle(&self) -> *mut c_void {
        self.id as usize as *mut c_void
    }

    pub(super) fn resize(&self, size: Size) -> Result<()> {
        self.hints(size)?;
        self.conn.configure_window(
            self.id,
            &ConfigureWindowAux::new()
                .width(size.0 as u32)
                .height(size.1 as u32),
        )?;
        self.conn.flush()?;
        Ok(())
    }

    pub(super) fn focus(&self) -> Result<()> {
        self.conn.map_window(self.id)?;
        self.conn.configure_window(
            self.id,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        )?;
        self.conn
            .set_input_focus(InputFocus::PARENT, self.id, CURRENT_TIME)?;
        self.conn.flush()?;
        Ok(())
    }

    fn events(&self, view: &View) -> Result<bool> {
        let mut handled = false;
        for _ in 0..128 {
            let Some(event) = self.conn.poll_for_event()? else {
                break;
            };
            handled = true;
            match event {
                Event::ClientMessage(e)
                    if e.window == self.id
                        && e.type_ == self.protocols
                        && e.format == 32
                        && e.data.as_data32()[0] == self.delete =>
                {
                    view.close.set(true)
                }
                Event::ConfigureNotify(e) if e.window == self.id => {
                    view.resized(Size(i32::from(e.width), i32::from(e.height)))
                }
                Event::DestroyNotify(e) if e.window == self.id => view.close.set(true),
                _ => {}
            }
        }
        Ok(handled)
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.conn.destroy_window(self.id);
        let _ = self.conn.flush();
    }
}
