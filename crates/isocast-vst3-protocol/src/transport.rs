//! Authenticated local IPC channels for `isocast-vst3`: Unix domain sockets
//! inside a `0700` directory on macOS/Linux, and owner-only single-instance
//! overlapped named pipes on Windows. Kept free of `isocast-ipc` so the helper
//! binary does not link TLS/crypto crates from `isocast-remote`.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::{PROTOCOL_VERSION, ct_eq};

const HELLO_MAGIC: [u8; 4] = *b"IV3H";
const TOKEN_HEX_LEN: usize = 32;
const HELLO_LEN: usize = 4 + 4 + 1 + TOKEN_HEX_LEN; // magic + version + role + token

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Which of the helper's two channels a connection serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Role {
    Control = 1,
    Audio = 2,
}

fn encode_hello(role: Role, token: &str) -> io::Result<[u8; HELLO_LEN]> {
    if token.len() != TOKEN_HEX_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid VST3 handshake token length",
        ));
    }
    let mut buf = [0u8; HELLO_LEN];
    buf[0..4].copy_from_slice(&HELLO_MAGIC);
    buf[4..8].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    buf[8] = role as u8;
    buf[9..].copy_from_slice(token.as_bytes());
    Ok(buf)
}

fn verify_hello(buf: &[u8; HELLO_LEN], role: Role, token: &str) -> io::Result<()> {
    let expected = encode_hello(role, token)?;
    if !ct_eq(buf, &expected) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "VST3 helper handshake rejected",
        ));
    }
    Ok(())
}

fn random_hex<const N: usize>() -> io::Result<String> {
    let mut bytes = [0u8; N];
    imp::fill_random(&mut bytes)?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(N * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

fn next_seq() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Server-side one-shot listener pair owned by `isocastd` while spawning a helper.
pub struct Server {
    inner: imp::Server,
    token: String,
}

impl Server {
    /// Bind a fresh control endpoint (and an audio endpoint when `with_audio`).
    pub fn bind(with_audio: bool) -> io::Result<Self> {
        let token = random_hex::<16>()?;
        // Keep the full 128-bit auth token off the filesystem / pipe namespace.
        let tag = random_hex::<6>()?;
        let inner = imp::Server::bind(with_audio, &tag, next_seq())?;
        Ok(Self { inner, token })
    }

    pub fn ctrl_endpoint(&self) -> &str {
        self.inner.ctrl_endpoint()
    }

    pub fn audio_endpoint(&self) -> Option<&str> {
        self.inner.audio_endpoint()
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Accept and authenticate the helper's connection(s), checking both peer
    /// PID and the one-time 128-bit token within `timeout`.
    pub fn accept(
        self,
        expected_pid: u32,
        timeout: Duration,
    ) -> io::Result<(Channel, Option<Channel>)> {
        self.accept_while(expected_pid, timeout, || true)
    }

    /// Like [`Self::accept`], stopping early with `UnexpectedEof` if `is_alive`
    /// returns `false` (for example, when a helper exits or crashes before
    /// connecting).
    pub fn accept_while(
        self,
        expected_pid: u32,
        timeout: Duration,
        mut is_alive: impl FnMut() -> bool,
    ) -> io::Result<(Channel, Option<Channel>)> {
        let deadline = Instant::now() + timeout;
        let (mut ctrl, audio) = self.inner.accept(expected_pid, deadline, &mut is_alive)?;
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for VST3 control handshake",
            ));
        }
        ctrl.set_read_timeout(Some(left))?;
        let mut hello = [0u8; HELLO_LEN];
        ctrl.read_exact(&mut hello)?;
        verify_hello(&hello, Role::Control, &self.token)?;
        ctrl.set_read_timeout(None)?;

        let audio = if let Some(mut audio) = audio {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for VST3 audio handshake",
                ));
            }
            audio.set_read_timeout(Some(left))?;
            let mut hello = [0u8; HELLO_LEN];
            audio.read_exact(&mut hello)?;
            verify_hello(&hello, Role::Audio, &self.token)?;
            audio.set_read_timeout(None)?;
            Some(Channel(audio))
        } else {
            None
        };
        Ok((Channel(ctrl), audio))
    }
}

/// A full-duplex local byte stream supporting independent read/write timeouts
/// and cloning for concurrent reader/writer threads.
pub struct Channel(imp::Channel);

impl Channel {
    /// Connect to `endpoint` and send the authenticated handshake.
    pub fn connect(endpoint: &str, role: Role, token: &str, timeout: Duration) -> io::Result<Self> {
        let hello = encode_hello(role, token)?;
        let mut inner = imp::Channel::connect(endpoint, timeout)?;
        inner.set_write_timeout(Some(timeout))?;
        inner.write_all(&hello)?;
        inner.flush()?;
        inner.set_write_timeout(None)?;
        Ok(Self(inner))
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_read_timeout(timeout)
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_write_timeout(timeout)
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }

    /// Interrupt any blocked reader/writer and close the stream for further I/O.
    pub fn shutdown(&self) {
        self.0.shutdown();
    }
}

impl Read for Channel {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for Channel {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(unix)]
mod imp {
    use std::fs::{self, DirBuilder, File};
    use std::io::{self, Read, Write};
    use std::net::Shutdown;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    pub(super) fn fill_random(buf: &mut [u8]) -> io::Result<()> {
        let mut f = File::open("/dev/urandom")?;
        f.read_exact(buf)
    }

    pub(super) struct Server {
        dir: PathBuf,
        ctrl_path: String,
        audio_path: Option<String>,
        ctrl: UnixListener,
        audio: Option<UnixListener>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.ctrl_path);
            if let Some(p) = &self.audio_path {
                let _ = fs::remove_file(p);
            }
            let _ = fs::remove_dir(&self.dir);
        }
    }

    impl Server {
        pub(super) fn bind(with_audio: bool, tag: &str, seq: u64) -> io::Result<Self> {
            // Keep paths short so macOS's 104-byte `sun_path` never overflows.
            let base = if cfg!(target_os = "macos") {
                PathBuf::from("/tmp")
            } else {
                let tmp = std::env::temp_dir();
                if tmp.as_os_str().len() <= 48 {
                    tmp
                } else {
                    PathBuf::from("/tmp")
                }
            };
            let dir = base.join(format!("iv3-{}-{seq}-{tag}", std::process::id()));
            DirBuilder::new().mode(0o700).create(&dir)?;
            let ctrl_pb = dir.join("c");
            let ctrl = match UnixListener::bind(&ctrl_pb) {
                Ok(l) => l,
                Err(err) => {
                    let _ = fs::remove_dir_all(&dir);
                    return Err(err);
                }
            };
            ctrl.set_nonblocking(true)?;
            let ctrl_path = ctrl_pb.to_string_lossy().into_owned();
            let (audio, audio_path) = if with_audio {
                let audio_pb = dir.join("a");
                let l = match UnixListener::bind(&audio_pb) {
                    Ok(l) => l,
                    Err(err) => {
                        let _ = fs::remove_dir_all(&dir);
                        return Err(err);
                    }
                };
                l.set_nonblocking(true)?;
                (Some(l), Some(audio_pb.to_string_lossy().into_owned()))
            } else {
                (None, None)
            };
            Ok(Self {
                dir,
                ctrl_path,
                audio_path,
                ctrl,
                audio,
            })
        }

        pub(super) fn ctrl_endpoint(&self) -> &str {
            &self.ctrl_path
        }

        pub(super) fn audio_endpoint(&self) -> Option<&str> {
            self.audio_path.as_deref()
        }

        pub(super) fn accept(
            self,
            expected_pid: u32,
            deadline: Instant,
            is_alive: &mut dyn FnMut() -> bool,
        ) -> io::Result<(Channel, Option<Channel>)> {
            let ctrl = accept_one(&self.ctrl, expected_pid, deadline, is_alive)?;
            let audio = match &self.audio {
                Some(l) => Some(accept_one(l, expected_pid, deadline, is_alive)?),
                None => None,
            };
            // `self` drops here, removing the socket files and 0700 dir.
            Ok((Channel(ctrl), audio.map(Channel)))
        }
    }

    fn accept_one(
        listener: &UnixListener,
        expected_pid: u32,
        deadline: Instant,
        is_alive: &mut dyn FnMut() -> bool,
    ) -> io::Result<UnixStream> {
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false)?;
                    let pid = peer_pid(&stream)?;
                    if pid != expected_pid {
                        // Reject a stray same-user connection and keep waiting.
                        continue;
                    }
                    return Ok(stream);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    if !is_alive() {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "VST3 helper exited before connecting",
                        ));
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "timed out waiting for VST3 helper to connect",
                        ));
                    }
                    let ms = left.as_millis().clamp(1, 50) as i32;
                    let mut pfd = libc::pollfd {
                        fd: listener.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: `pfd` points to one initialized `pollfd` for a live fd.
                    let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
                    if rc < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(err);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn peer_pid(stream: &UnixStream) -> io::Result<u32> {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: `LOCAL_PEERPID` writes a `pid_t` into the provided buffer.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        if rc != 0 || pid <= 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(pid as u32)
    }

    #[cfg(target_os = "linux")]
    fn peer_pid(stream: &UnixStream) -> io::Result<u32> {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `SO_PEERCRED` writes a `ucred` into the provided buffer.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if rc != 0 || cred.pid <= 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(cred.pid as u32)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn peer_pid(_stream: &UnixStream) -> io::Result<u32> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "peer PID lookup is unsupported on this OS",
        ))
    }

    pub(super) struct Channel(UnixStream);

    impl Channel {
        pub(super) fn connect(endpoint: &str, timeout: Duration) -> io::Result<Self> {
            let deadline = Instant::now() + timeout;
            loop {
                match UnixStream::connect(endpoint) {
                    Ok(s) => return Ok(Self(s)),
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        ) && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        pub(super) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            self.0.set_read_timeout(timeout)
        }

        pub(super) fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            self.0.set_write_timeout(timeout)
        }

        pub(super) fn try_clone(&self) -> io::Result<Self> {
            self.0.try_clone().map(Self)
        }

        pub(super) fn shutdown(&self) {
            let _ = self.0.shutdown(Shutdown::Both);
        }
    }

    impl Read for Channel {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }

    impl Write for Channel {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::io::{self, Read, Write};
    use std::mem::{align_of, size_of};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING,
        ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, GetLengthSid,
        GetTokenInformation, InitializeAcl, InitializeSecurityDescriptor, IsValidSid,
        SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SetSecurityDescriptorControl,
        SetSecurityDescriptorDacl, SetSecurityDescriptorOwner, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ALL_ACCESS, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
        OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT, WriteFile,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
    };
    use windows_sys::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, INFINITE, OpenProcessToken, ResetEvent,
        WaitForSingleObject,
    };

    const PIPE_BUF: u32 = 64 * 1024;

    pub(super) fn fill_random(buf: &mut [u8]) -> io::Result<()> {
        // SAFETY: `BCryptGenRandom` with `BCRYPT_USE_SYSTEM_PREFERRED_RNG` fills `buf`.
        let status = unsafe {
            BCryptGenRandom(
                null_mut(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status < 0 {
            return Err(io::Error::other(format!(
                "BCryptGenRandom failed: {status:#x}"
            )));
        }
        Ok(())
    }

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn create_event() -> io::Result<OwnedHandle> {
        // SAFETY: manual-reset, initially unsignaled, non-inheritable event.
        let h = unsafe { CreateEventW(null(), 1, 0, null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `h` is a newly created valid handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(h) })
    }

    fn create_owner_only_pipe(name: &str) -> io::Result<OwnedHandle> {
        let mut token: HANDLE = null_mut();
        // SAFETY: query current process token for its user SID.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `token` is a newly opened valid handle.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut needed = 0u32;
        let ok = unsafe {
            GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut needed)
        };
        if ok == 0 && unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
            return Err(io::Error::last_os_error());
        }
        if (needed as usize) < size_of::<TOKEN_USER>() {
            return Err(io::Error::other("invalid TOKEN_USER size"));
        }
        let mut user_buf = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
        // SAFETY: `user_buf` is aligned to `usize` and at least `needed` bytes.
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                user_buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `GetTokenInformation` initialized `TOKEN_USER` inside `user_buf`.
        let sid = unsafe { (*user_buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
            return Err(io::Error::other("invalid current user SID"));
        }
        // SAFETY: `sid` was just verified with `IsValidSid`.
        let sid_len = unsafe { GetLengthSid(sid) } as usize;
        let acl_bytes = (size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + sid_len)
            .next_multiple_of(align_of::<u32>());
        let mut acl_buf = vec![0u32; acl_bytes / 4];
        let acl: *mut ACL = acl_buf.as_mut_ptr().cast();
        // SAFETY: `acl_buf` has `acl_bytes` bytes aligned to `u32`.
        if unsafe { InitializeAcl(acl, acl_bytes as u32, ACL_REVISION) } == 0
            || unsafe { AddAccessAllowedAce(acl, ACL_REVISION, FILE_ALL_ACCESS, sid) } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut sd: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
        let sd_ptr = (&mut sd as *mut SECURITY_DESCRIPTOR).cast();
        // SAFETY: initialize owner-only protected DACL pointing into live `sid` and `acl_buf`.
        if unsafe { InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) } == 0
            || unsafe { SetSecurityDescriptorOwner(sd_ptr, sid, 0) } == 0
            || unsafe { SetSecurityDescriptorDacl(sd_ptr, 1, acl, 0) } == 0
            || unsafe { SetSecurityDescriptorControl(sd_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED) }
                == 0
        {
            return Err(io::Error::last_os_error());
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd_ptr,
            bInheritHandle: 0,
        };
        let wname = wide(name);
        // SAFETY: `wname` is NUL-terminated and `sa` remains valid for the call.
        let handle = unsafe {
            CreateNamedPipeW(
                wname.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                PIPE_BUF,
                PIPE_BUF,
                0,
                &sa,
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `handle` is a newly created valid pipe handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    fn wait_overlapped(
        handle: HANDLE,
        ov: &mut OVERLAPPED,
        event: HANDLE,
        timeout: Option<Duration>,
    ) -> io::Result<u32> {
        let ms = match timeout {
            None => INFINITE,
            Some(d) => d.as_millis().min((INFINITE - 1) as u128) as u32,
        };
        // SAFETY: `event` is a valid manual-reset event handle.
        let waited = unsafe { WaitForSingleObject(event, ms) };
        if waited == WAIT_TIMEOUT {
            // SAFETY: cancel only this `OVERLAPPED` and wait until the kernel releases it.
            unsafe {
                CancelIoEx(handle, ov);
                let mut done = 0u32;
                let _ = GetOverlappedResult(handle, ov, &mut done, 1);
            }
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "pipe I/O timed out",
            ));
        }
        if waited != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error());
        }
        let mut transferred = 0u32;
        // SAFETY: `ov` completed because `event` was signaled.
        if unsafe { GetOverlappedResult(handle, ov, &mut transferred, 0) } == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_BROKEN_PIPE {
                return Ok(0);
            }
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        Ok(transferred)
    }

    fn accept_pipe(
        pipe: OwnedHandle,
        expected_pid: u32,
        deadline: Instant,
        is_alive: &mut dyn FnMut() -> bool,
    ) -> io::Result<Channel> {
        let event = create_event()?;
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = event.as_raw_handle();
        // SAFETY: `pipe` is an overlapped named pipe server handle and `ov` lives until wait ends.
        let ok = unsafe { ConnectNamedPipe(pipe.as_raw_handle(), &mut ov) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_IO_PENDING {
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    let slice = left.min(Duration::from_millis(50));
                    let ms = slice.as_millis().min((INFINITE - 1) as u128) as u32;
                    // SAFETY: `event` is a valid manual-reset event handle.
                    let waited = unsafe { WaitForSingleObject(event.as_raw_handle(), ms) };
                    if waited == WAIT_OBJECT_0 {
                        let mut done = 0u32;
                        // SAFETY: `ov` completed because `event` was signaled.
                        if unsafe { GetOverlappedResult(pipe.as_raw_handle(), &ov, &mut done, 0) }
                            == 0
                        {
                            return Err(io::Error::last_os_error());
                        }
                        break;
                    }
                    let alive = is_alive();
                    if waited != WAIT_TIMEOUT || !alive || Instant::now() >= deadline {
                        // SAFETY: cancel this `OVERLAPPED` and wait until the kernel releases it.
                        unsafe {
                            CancelIoEx(pipe.as_raw_handle(), &ov);
                            let mut done = 0u32;
                            let _ = GetOverlappedResult(pipe.as_raw_handle(), &ov, &mut done, 1);
                        }
                        if !alive {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "VST3 helper exited before connecting",
                            ));
                        }
                        if waited == WAIT_TIMEOUT {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "timed out waiting for VST3 helper to connect",
                            ));
                        }
                        return Err(io::Error::last_os_error());
                    }
                }
            } else if err != ERROR_PIPE_CONNECTED {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
        }
        let mut pid = 0u32;
        // SAFETY: `pipe` is a connected server named pipe.
        if unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if pid != expected_pid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("unexpected VST3 helper PID {pid} (expected {expected_pid})"),
            ));
        }
        Channel::from_handle(Arc::new(pipe))
    }

    pub(super) struct Server {
        ctrl_name: String,
        audio_name: Option<String>,
        ctrl: OwnedHandle,
        audio: Option<OwnedHandle>,
    }

    impl Server {
        pub(super) fn bind(with_audio: bool, tag: &str, seq: u64) -> io::Result<Self> {
            let pid = std::process::id();
            let ctrl_name = format!(r"\\.\pipe\isocast-vst3-{pid}-{seq}-{tag}-c");
            let ctrl = create_owner_only_pipe(&ctrl_name)?;
            let (audio, audio_name) = if with_audio {
                let name = format!(r"\\.\pipe\isocast-vst3-{pid}-{seq}-{tag}-a");
                let h = create_owner_only_pipe(&name)?;
                (Some(h), Some(name))
            } else {
                (None, None)
            };
            Ok(Self {
                ctrl_name,
                audio_name,
                ctrl,
                audio,
            })
        }

        pub(super) fn ctrl_endpoint(&self) -> &str {
            &self.ctrl_name
        }

        pub(super) fn audio_endpoint(&self) -> Option<&str> {
            self.audio_name.as_deref()
        }

        pub(super) fn accept(
            self,
            expected_pid: u32,
            deadline: Instant,
            is_alive: &mut dyn FnMut() -> bool,
        ) -> io::Result<(Channel, Option<Channel>)> {
            let ctrl = accept_pipe(self.ctrl, expected_pid, deadline, is_alive)?;
            let audio = match self.audio {
                Some(h) => Some(accept_pipe(h, expected_pid, deadline, is_alive)?),
                None => None,
            };
            Ok((ctrl, audio))
        }
    }

    pub(super) struct Channel {
        handle: Arc<OwnedHandle>,
        closed: Arc<AtomicBool>,
        read_event: OwnedHandle,
        write_event: OwnedHandle,
        read_timeout: Mutex<Option<Duration>>,
        write_timeout: Mutex<Option<Duration>>,
    }

    impl Channel {
        fn from_handle(handle: Arc<OwnedHandle>) -> io::Result<Self> {
            Self::from_shared(handle, Arc::new(AtomicBool::new(false)))
        }

        fn from_shared(handle: Arc<OwnedHandle>, closed: Arc<AtomicBool>) -> io::Result<Self> {
            Ok(Self {
                handle,
                closed,
                read_event: create_event()?,
                write_event: create_event()?,
                read_timeout: Mutex::new(None),
                write_timeout: Mutex::new(None),
            })
        }

        pub(super) fn connect(endpoint: &str, timeout: Duration) -> io::Result<Self> {
            let wname = wide(endpoint);
            let deadline = Instant::now() + timeout;
            loop {
                // SAFETY: open the local named pipe with overlapped I/O and identification-only SQOS.
                let h = unsafe {
                    CreateFileW(
                        wname.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        null(),
                        OPEN_EXISTING,
                        FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                        null_mut(),
                    )
                };
                if h != INVALID_HANDLE_VALUE && !h.is_null() {
                    // SAFETY: `h` is a newly opened valid pipe handle.
                    let owned = unsafe { OwnedHandle::from_raw_handle(h) };
                    return Self::from_handle(Arc::new(owned));
                }
                let err = unsafe { GetLastError() };
                if (err == ERROR_PIPE_BUSY || err == ERROR_FILE_NOT_FOUND)
                    && Instant::now() < deadline
                {
                    let left = deadline.saturating_duration_since(Instant::now());
                    let ms = left.as_millis().clamp(1, 50) as u32;
                    if err == ERROR_PIPE_BUSY {
                        // SAFETY: `wname` is NUL-terminated.
                        unsafe { WaitNamedPipeW(wname.as_ptr(), ms) };
                    } else {
                        std::thread::sleep(Duration::from_millis(ms as u64));
                    }
                    continue;
                }
                return Err(io::Error::from_raw_os_error(err as i32));
            }
        }

        pub(super) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            *self.read_timeout.lock().unwrap_or_else(|e| e.into_inner()) = timeout;
            Ok(())
        }

        pub(super) fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            *self.write_timeout.lock().unwrap_or_else(|e| e.into_inner()) = timeout;
            Ok(())
        }

        pub(super) fn try_clone(&self) -> io::Result<Self> {
            let cloned = Self::from_shared(self.handle.clone(), self.closed.clone())?;
            let rt = *self.read_timeout.lock().unwrap_or_else(|e| e.into_inner());
            let wt = *self.write_timeout.lock().unwrap_or_else(|e| e.into_inner());
            cloned.set_read_timeout(rt)?;
            cloned.set_write_timeout(wt)?;
            Ok(cloned)
        }

        pub(super) fn shutdown(&self) {
            self.closed.store(true, Ordering::Release);
            // SAFETY: cancel all pending overlapped I/O on this pipe handle.
            unsafe {
                CancelIoEx(self.handle.as_raw_handle(), null());
            }
        }
    }

    impl Read for Channel {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.closed.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"));
            }
            if buf.is_empty() {
                return Ok(0);
            }
            let len = buf.len().min(u32::MAX as usize) as u32;
            let event = self.read_event.as_raw_handle();
            // SAFETY: reset our owned manual-reset event before issuing overlapped `ReadFile`.
            unsafe { ResetEvent(event) };
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = event;
            let mut read = 0u32;
            // SAFETY: `buf` and `ov` stay alive until `ReadFile` completes or is cancelled.
            let ok = unsafe {
                ReadFile(
                    self.handle.as_raw_handle(),
                    buf.as_mut_ptr().cast(),
                    len,
                    &mut read,
                    &mut ov,
                )
            };
            if ok != 0 {
                return Ok(read as usize);
            }
            let err = unsafe { GetLastError() };
            if err == ERROR_BROKEN_PIPE {
                return Ok(0);
            }
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            let timeout = *self.read_timeout.lock().unwrap_or_else(|e| e.into_inner());
            wait_overlapped(self.handle.as_raw_handle(), &mut ov, event, timeout)
                .map(|n| n as usize)
        }
    }

    impl Write for Channel {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.closed.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"));
            }
            if buf.is_empty() {
                return Ok(0);
            }
            let len = buf.len().min(u32::MAX as usize) as u32;
            let event = self.write_event.as_raw_handle();
            // SAFETY: reset our owned manual-reset event before issuing overlapped `WriteFile`.
            unsafe { ResetEvent(event) };
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = event;
            let mut written = 0u32;
            // SAFETY: `buf` and `ov` stay alive until `WriteFile` completes or is cancelled.
            let ok = unsafe {
                WriteFile(
                    self.handle.as_raw_handle(),
                    buf.as_ptr().cast(),
                    len,
                    &mut written,
                    &mut ov,
                )
            };
            if ok != 0 {
                return Ok(written as usize);
            }
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            let timeout = *self.write_timeout.lock().unwrap_or_else(|e| e.into_inner());
            wait_overlapped(self.handle.as_raw_handle(), &mut ov, event, timeout)
                .map(|n| n as usize)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
