//! The daemon's byte-stream transport. Local operations retain the standard
//! Unix socket / authenticated Windows named-pipe behavior without buffering.
//!
//! Windows pipe names include the process user's binary SID and the normalized
//! logical path. This namespace replaced path-only names: restart existing
//! Windows development daemons when upgrading; there is no old-name fallback.
//! A SID is not secret. Namespace isolation does not prevent targeted name
//! squatting; first-instance reservation, owner-only ACLs and peer checks remain
//! the security boundary.

#[cfg(unix)]
pub use std::os::unix::net::{UnixListener as LocalListener, UnixStream as LocalStream};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{Listener as LocalListener, Stream as LocalStream};

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::path::Path;
use std::time::Duration;

pub const MAX_REMOTE_REQUEST: usize = isocast_remote::MAX_REQUEST;

pub enum Stream {
    Local(LocalStream),
    Tls(isocast_remote::Duplex),
}

pub struct Listener(LocalListener);

impl Listener {
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        #[cfg(unix)]
        {
            bind_private(path.as_ref()).map(Self)
        }
        #[cfg(not(unix))]
        {
            LocalListener::bind(path).map(Self)
        }
    }

    pub fn incoming(&self) -> impl Iterator<Item = io::Result<Stream>> + '_ {
        self.0.incoming().map(|stream| {
            let stream = stream?;
            #[cfg(unix)]
            check_peer_uid(&stream)?;
            Ok(Stream::Local(stream))
        })
    }
}

impl Stream {
    pub fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        let stream = LocalStream::connect(path)?;
        #[cfg(unix)]
        check_peer_uid(&stream)?;
        Ok(Self::Local(stream))
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Local(stream) => stream.try_clone().map(Self::Local),
            Self::Tls(stream) => stream.try_clone().map(Self::Tls),
        }
    }

    pub fn local(&self) -> Option<&LocalStream> {
        match self {
            Self::Local(stream) => Some(stream),
            Self::Tls(_) => None,
        }
    }

    pub fn peer(&self) -> Option<&isocast_remote::Peer> {
        match self {
            Self::Local(_) => None,
            Self::Tls(stream) => Some(stream.peer()),
        }
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match self {
            Self::Local(stream) => stream.shutdown(how),
            Self::Tls(stream) => stream.shutdown(how),
        }
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Local(stream) => stream.set_read_timeout(timeout),
            Self::Tls(stream) => stream.set_read_timeout(timeout),
        }
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Local(stream) => stream.set_write_timeout(timeout),
            Self::Tls(stream) => stream.set_write_timeout(timeout),
        }
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        match self {
            Self::Local(stream) => stream.set_nonblocking(nonblocking),
            Self::Tls(stream) => stream.set_nonblocking(nonblocking),
        }
    }

    pub fn hung_up(&self) -> bool {
        hung_up(self)
    }

    pub fn aborted(&self) -> bool {
        matches!(self, Self::Tls(stream) if stream.aborted())
    }
}

impl Read for Stream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Local(stream) => stream.read(bytes),
            Self::Tls(stream) => stream.read(bytes),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Local(stream) => stream.write(bytes),
            Self::Tls(stream) => stream.write(bytes),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Local(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

pub fn hung_up(stream: &Stream) -> bool {
    match stream {
        Stream::Local(stream) => local_hung_up(stream),
        Stream::Tls(stream) => stream.hung_up(),
    }
}

#[cfg(windows)]
fn local_hung_up(stream: &LocalStream) -> bool {
    windows::hung_up(stream)
}

#[cfg(all(test, unix))]
mod readiness_tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn readiness_does_not_consume_bytes_and_observes_eof() {
        let (left, mut right) = LocalStream::pair().unwrap();
        let mut left = Stream::Local(left);
        assert!(!readable(&left).unwrap());
        right.write_all(b"x").unwrap();
        assert!(readable(&left).unwrap());
        let mut byte = [0];
        left.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"x");
        assert!(!readable(&left).unwrap());
        drop(right);
        assert!(readable(&left).unwrap());
        assert!(hung_up(&left));
    }

    #[test]
    fn bind_creates_private_socket_and_checks_peer() {
        use std::os::unix::fs::PermissionsExt;
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::path::PathBuf::from(format!("/tmp/isocast-ipc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let _cleanup = Cleanup(dir.clone());
        // Non-private parent exercises the staged 0700 sibling-dir bind path.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let sock = dir.join("control.sock");
        let listener = Listener::bind(&sock).unwrap();
        let mode = std::fs::symlink_metadata(&sock)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let entries: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(entries.len(), 1, "staging directory must be removed");
        assert_eq!(
            Listener::bind(&sock)
                .err()
                .expect("duplicate bind must fail")
                .kind(),
            io::ErrorKind::AddrInUse
        );

        let client = Stream::connect(&sock).unwrap();
        let server = listener.incoming().next().unwrap().unwrap();
        #[cfg(target_os = "linux")]
        {
            assert_eq!(peer_pid(&client).unwrap(), std::process::id());
            assert_eq!(peer_pid(&server).unwrap(), std::process::id());
        }
        let _ = (client, server);

        // SAFETY: `geteuid` has no preconditions.
        let euid = unsafe { libc::geteuid() };
        assert!(verify_uid(euid, euid).is_ok());
        assert_eq!(
            verify_uid(euid.wrapping_add(1), euid).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        let too_long = dir.join("a".repeat(200));
        assert_eq!(
            Listener::bind(&too_long)
                .err()
                .expect("overlong path must fail")
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }
}

#[cfg(any(windows, target_os = "linux"))]
pub fn peer_pid(stream: &Stream) -> io::Result<u32> {
    match stream {
        #[cfg(windows)]
        Stream::Local(stream) => windows::peer_pid(stream),
        #[cfg(target_os = "linux")]
        Stream::Local(stream) => linux_peer_pid(stream),
        Stream::Tls(_) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a TLS peer has no local process id",
        )),
    }
}

#[cfg(target_os = "linux")]
fn linux_peer_cred(stream: &LocalStream) -> io::Result<libc::ucred> {
    use std::os::fd::AsRawFd;
    // SAFETY: `ucred` is plain integer data filled by `getsockopt` on success.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `stream` is an open socket and `cred`/`len` match its size.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if (len as usize) < size_of::<libc::ucred>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short SO_PEERCRED response",
        ));
    }
    Ok(cred)
}

#[cfg(target_os = "linux")]
fn linux_peer_pid(stream: &LocalStream) -> io::Result<u32> {
    let pid = linux_peer_cred(stream)?.pid;
    u32::try_from(pid)
        .ok()
        .filter(|&pid| pid != 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "peer has no visible process id"))
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &LocalStream) -> io::Result<libc::uid_t> {
    linux_peer_cred(stream).map(|cred| cred.uid)
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
fn peer_uid(stream: &LocalStream) -> io::Result<libc::uid_t> {
    use std::os::fd::AsRawFd;
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: `stream` is an open Unix stream socket and both out pointers are valid.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))
))]
fn peer_uid(_stream: &LocalStream) -> io::Result<libc::uid_t> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "peer credential checks are unsupported on this platform",
    ))
}

#[cfg(unix)]
fn verify_uid(actual: libc::uid_t, expected: libc::uid_t) -> io::Result<()> {
    if actual != expected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("local socket peer is owned by uid {actual}, expected {expected}"),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn check_peer_uid(stream: &LocalStream) -> io::Result<()> {
    // SAFETY: `geteuid` has no preconditions and reads the effective user id.
    verify_uid(peer_uid(stream)?, unsafe { libc::geteuid() })
}

/// Bind a Unix socket with mode `0o600` without mutating process-global `umask`.
/// Inside a shared or non-`0700` parent, stage the socket in a short `0700`
/// sibling directory, `chmod 0600`, and atomically rename it into place without
/// replacing an existing entry.
#[cfg(unix)]
fn bind_private(path: &Path) -> io::Result<LocalListener> {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    if path.file_name().is_none() {
        return LocalListener::bind(path);
    }
    // SAFETY: only the length of `sun_path` is read.
    let max_len = unsafe { std::mem::zeroed::<libc::sockaddr_un>() }
        .sun_path
        .len();
    if path.as_os_str().as_bytes().len() >= max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket path must be shorter than SUN_LEN",
        ));
    }
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let parent_meta = std::fs::metadata(parent)?;
    if !parent_meta.is_dir() {
        return LocalListener::bind(path);
    }
    // SAFETY: `geteuid` has no preconditions.
    let euid = unsafe { libc::geteuid() };
    let parent_private = parent_meta.uid() == euid && parent_meta.mode() & 0o077 == 0;
    // `/.sXXXXXX/s` adds 11 bytes to `parent`.
    let staged_fits = parent.as_os_str().as_bytes().len().saturating_add(11) < max_len;
    if parent_private || !staged_fits {
        let listener = LocalListener::bind(path)?;
        if let Err(err) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
            let _ = std::fs::remove_file(path);
            return Err(err);
        }
        return Ok(listener);
    }

    struct StageDir(std::path::PathBuf);
    impl Drop for StageDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0.join("s"));
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    let mut stage = None;
    for _ in 0..32 {
        let tag = (RandomState::new().build_hasher().finish() as u32) & 0x00ff_ffff;
        let candidate = parent.join(format!(".s{tag:06x}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => {
                stage = Some(StageDir(candidate));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    let stage = stage.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not create a private staging directory for the socket",
        )
    })?;
    // Callers with a restrictive umask (such as 0o177) strip the owner search
    // bit from mkdir; restore 0o700 explicitly before binding inside it.
    std::fs::set_permissions(&stage.0, std::fs::Permissions::from_mode(0o700))?;
    let staged = stage.0.join("s");
    let listener = LocalListener::bind(&staged)?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))?;
    rename_noreplace(&staged, path)?;
    Ok(listener)
}

#[cfg(unix)]
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let nul = |_| io::Error::new(io::ErrorKind::InvalidInput, "socket path contains NUL");
        let from_c = CString::new(from.as_os_str().as_bytes()).map_err(nul)?;
        let to_c = CString::new(to.as_os_str().as_bytes()).map_err(nul)?;
        #[cfg(target_os = "macos")]
        // SAFETY: both paths are valid NUL-terminated strings.
        let rc = unsafe { libc::renamex_np(from_c.as_ptr(), to_c.as_ptr(), libc::RENAME_EXCL) };
        #[cfg(target_os = "linux")]
        // SAFETY: both paths are valid NUL-terminated strings.
        let rc = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from_c.as_ptr(),
                libc::AT_FDCWD,
                to_c.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EEXIST) {
            return Err(io::Error::new(io::ErrorKind::AddrInUse, err));
        }
        #[cfg(target_os = "macos")]
        let unsupported = matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::EINVAL));
        #[cfg(target_os = "linux")]
        let unsupported = matches!(
            err.raw_os_error(),
            Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
        );
        if !unsupported {
            return Err(err);
        }
    }
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(io::Error::from(io::ErrorKind::AddrInUse));
    }
    std::fs::rename(from, to)
}

/// Whether data or EOF can be read without blocking; does not consume it.
pub fn readable(stream: &Stream) -> io::Result<bool> {
    match stream {
        Stream::Local(stream) => local_readable(stream),
        Stream::Tls(stream) => Ok(stream.readable()),
    }
}

#[cfg(windows)]
fn local_readable(stream: &LocalStream) -> io::Result<bool> {
    windows::readable(stream)
}

#[cfg(unix)]
fn local_readable(stream: &LocalStream) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let mut byte = 0u8;
    // SAFETY: a one-byte, non-consuming peek into a valid local buffer.
    let read = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            (&raw mut byte).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    if read >= 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(false),
        _ => Err(error),
    }
}

/// Whether the peer closed, without consuming any data.
#[cfg(unix)]
fn local_hung_up(stream: &LocalStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut byte = 0u8;
    // SAFETY: a one-byte peek into a local buffer on an open socket.
    let read = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            (&raw mut byte).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    read == 0
        || (read < 0
            && !matches!(
                std::io::Error::last_os_error().kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            ))
}
