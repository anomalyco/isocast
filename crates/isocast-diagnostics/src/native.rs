//! Native stderr relay. It outlives the producer and drains the pipe on EOF,
//! so a fatal native exit cannot race an in-process reader. No raw log file.
#[cfg(unix)]
mod unix {
    use serde_json::{Value, json};
    use std::collections::VecDeque;
    use std::ffi::{CString, OsStr};
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixDatagram;
    use std::os::unix::process::ExitStatusExt;
    use std::sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    };
    const PENDING: &[u8] = b"\x1eisocast-seed-pending\n";
    const READY: &[u8] = b"\x1eisocast-seed-ready\n";
    // Darwin's default maxdgram/SO_SNDBUF is only 2048 bytes, independent of
    // the receive budget. Leave room for the fragment header on both OSes.
    const SEED_FRAGMENT: usize = 1024;
    const MAX_SEED_BYTES: usize = 65536;
    const MAX_OWNERS: usize = 1024;
    const SEED_BARRIER: u8 = 4;
    const SEED_REJECT: u8 = 5;
    const MAX_PENDING_BYTES: usize = 4 << 20;
    struct Seeds {
        socket: Option<UnixDatagram>,
        pending: VecDeque<Vec<u8>>,
        pending_bytes: usize,
        in_fragment: bool,
        needs_reseed: Option<(u64, usize)>,
        need_ack: bool,
        awaiting_ack: Option<std::time::Instant>,
        rejected: bool,
        withheld: bool,
        dropped: u64,
        pending_record: Vec<u8>,
        ready_record: Vec<u8>,
    }
    static SEED: OnceLock<Arc<(Mutex<Seeds>, Condvar)>> = OnceLock::new();
    static PID: AtomicU32 = AtomicU32::new(0);
    static DEATHS: AtomicU64 = AtomicU64::new(0);
    static RESTARTS: AtomicU64 = AtomicU64::new(0);
    static PENDING_BYTES: AtomicUsize = AtomicUsize::new(0);
    static DROPPED_SEEDS: AtomicU64 = AtomicU64::new(0);
    static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
    static LAST_WARNING: Mutex<Option<String>> = Mutex::new(None);
    static WARNING: OnceLock<Box<dyn Fn(String) + Send + Sync>> = OnceLock::new();

    fn wipe_slice(buf: &mut [u8]) {
        for byte in buf.iter_mut() {
            // SAFETY: `byte` is a valid, aligned, mutable byte owned by `buf`.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        std::sync::atomic::compiler_fence(Ordering::SeqCst);
    }
    fn wipe_vec(buf: &mut Vec<u8>) {
        wipe_slice(buf);
        buf.clear();
    }
    fn marker_pair(nonce: &str) -> (Vec<u8>, Vec<u8>) {
        if nonce.is_empty() {
            (PENDING.to_vec(), READY.to_vec())
        } else {
            (
                format!("\x1eisocast-seed-pending:{nonce}\n").into_bytes(),
                format!("\x1eisocast-seed-ready:{nonce}\n").into_bytes(),
            )
        }
    }
    fn framed_marker(marker: &[u8]) -> Vec<u8> {
        let mut record = Vec::with_capacity(1 + marker.len());
        record.push(b'\n');
        record.extend_from_slice(marker);
        record
    }
    fn silence_stderr() {
        // Avoid EPIPE in native producers while no reader exists. Never
        // redirect unsanitized text to a persistent log.
        if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
            unsafe {
                libc::dup2(null.as_raw_fd(), libc::STDERR_FILENO);
            }
        }
    }
    enum MarkerWrite {
        Written,
        WouldBlock,
        Broken,
    }
    fn write_marker(record: &[u8]) -> MarkerWrite {
        let mut pfd = libc::pollfd {
            fd: libc::STDERR_FILENO,
            events: libc::POLLOUT,
            revents: 0,
        };
        // Nonblocking check plus O_NONBLOCK on the relay pipe write end: never
        // blocks under SEED.0 and bypasses std::io::stderr()'s mutex.
        let ready = loop {
            let r = unsafe { libc::poll(&mut pfd, 1, 0) };
            if r < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return MarkerWrite::WouldBlock;
            }
            break r;
        };
        if ready == 0 {
            return MarkerWrite::WouldBlock;
        }
        if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return MarkerWrite::Broken;
        }
        loop {
            let n =
                unsafe { libc::write(libc::STDERR_FILENO, record.as_ptr().cast(), record.len()) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    return MarkerWrite::WouldBlock;
                }
                return MarkerWrite::Broken;
            }
            return if n as usize == record.len() {
                MarkerWrite::Written
            } else {
                MarkerWrite::WouldBlock
            };
        }
    }
    pub(crate) fn shutdown() {
        SHUTTING_DOWN.store(true, Ordering::Release);
        if let Some(queue) = SEED.get() {
            queue.1.notify_all();
        }
    }
    pub fn pid() -> Option<u32> {
        let p = PID.load(Ordering::Relaxed);
        (p != 0).then_some(p)
    }
    pub fn health() -> Value {
        // Lock-free: callers may invoke health() while holding daemon state.
        json!({"unexpected_exits":DEATHS.load(Ordering::Relaxed),
            "restarts":RESTARTS.load(Ordering::Relaxed),
            "pending_seed_bytes":PENDING_BYTES.load(Ordering::Relaxed),
            "dropped_seed_messages":DROPPED_SEEDS.load(Ordering::Relaxed),
            "last_warning":LAST_WARNING.try_lock().ok().and_then(|w| w.clone())})
    }
    pub fn on_warning(notify: impl Fn(String) + Send + Sync + 'static) {
        let _ = WARNING.set(Box::new(notify));
        let previous = LAST_WARNING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(message) = previous
            && let Some(notify) = WARNING.get()
        {
            notify(message);
        }
    }
    fn warning(message: String) {
        *LAST_WARNING.lock().unwrap_or_else(|p| p.into_inner()) = Some(message.clone());
        crate::emit("warn", "native", &message, Value::Null);
        if let Some(notify) = WARNING.get() {
            notify(message);
        }
    }
    impl Seeds {
        fn sync_stats(&self) {
            PENDING_BYTES.store(self.pending_bytes, Ordering::Relaxed);
            DROPPED_SEEDS.store(self.dropped, Ordering::Relaxed);
        }
        fn clear_pending(&mut self) {
            while let Some(mut msg) = self.pending.pop_front() {
                wipe_vec(&mut msg);
            }
            self.pending.shrink_to_fit();
            self.pending_bytes = 0;
            self.in_fragment = false;
        }
        fn drop_queued_after_inflight(&mut self) -> usize {
            if !self.in_fragment {
                let count = self.pending.len();
                self.clear_pending();
                return count;
            }
            let Some(end) = self
                .pending
                .iter()
                .position(|msg| msg.first().is_some_and(|b| b & 1 != 0))
            else {
                return 0;
            };
            let mut removed = 0;
            while self.pending.len() > end + 1 {
                if let Some(mut msg) = self.pending.pop_back() {
                    self.pending_bytes = self.pending_bytes.saturating_sub(msg.len());
                    wipe_vec(&mut msg);
                    removed += 1;
                }
            }
            removed
        }
        fn want_withheld(&self) -> bool {
            self.rejected
                || self.needs_reseed.is_some()
                || !self.pending.is_empty()
                || self.need_ack
                || self.awaiting_ack.is_some()
        }
        fn needs_retry(&self) -> bool {
            self.socket.is_some()
                && if self.rejected {
                    !self.withheld
                } else {
                    self.want_withheld() || self.withheld
                }
        }
        fn reject(&mut self) {
            self.dropped += 1;
            self.rejected = true;
            // A full stderr pipe may delay PENDING. Also poison the private
            // seed channel so later text cannot race a permanent rejection.
            if !self.withheld
                && let Some(socket) = &self.socket
            {
                let _ = socket.send(&[SEED_REJECT]);
            }
            self.needs_reseed = None;
            self.need_ack = false;
            self.awaiting_ack = None;
            self.clear_pending();
            self.sync_stats();
        }
        fn disconnected(&mut self) {
            // Unlike process exit, a live disconnect leaves a writer on the
            // stderr pipe. Close the gate in stream order before dropping tx.
            if let Some(socket) = &self.socket
                && !self.withheld
                && !matches!(write_marker(&self.pending_record), MarkerWrite::Written)
                && !matches!(socket.send(&[SEED_REJECT]), Ok(1))
            {
                // Neither channel can signal the relay. End this pipe so the
                // supervisor can restart it with the gate closed.
                silence_stderr();
            }
            self.socket = None;
            self.dropped += self.pending.len() as u64;
            self.clear_pending();
            self.needs_reseed = None;
            self.awaiting_ack = None;
            self.need_ack = false;
            self.withheld = true;
            self.sync_stats();
        }
        fn send_pending(&mut self) -> bool {
            while let Some(message) = self.pending.front() {
                let Some(socket) = &self.socket else {
                    return false;
                };
                match socket.send(message) {
                    Ok(_) => {
                        if let Some(mut sent) = self.pending.pop_front() {
                            self.pending_bytes = self.pending_bytes.saturating_sub(sent.len());
                            self.in_fragment = sent.first().is_some_and(|b| b & 1 == 0);
                            wipe_vec(&mut sent);
                        }
                    }
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            || e.raw_os_error() == Some(libc::ENOBUFS) =>
                    {
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        // The registry remains authoritative. Never keep a
                        // retry backlog for a dead peer; its replacement is
                        // seeded afresh before it may disclose native text.
                        self.disconnected();
                        return false;
                    }
                }
            }
            true
        }
        // Only one barrier may be outstanding on a relay's private datagram
        // socket. New seeds wait behind it and require a fresh acknowledgement.
        fn deliver(&mut self) {
            let Some(socket) = &self.socket else { return };
            if let Some(since) = self.awaiting_ack {
                let mut reply = [0; 2];
                match socket.recv(&mut reply) {
                    Ok(1) if reply[0] == SEED_BARRIER => self.awaiting_ack = None,
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) && since.elapsed() < std::time::Duration::from_secs(120) =>
                    {
                        return;
                    }
                    _ => return self.reject(),
                }
            }
            if self.pending.is_empty()
                && let Some(mut cursor) = self.needs_reseed
            {
                if crate::redact::owner_count() > MAX_OWNERS {
                    return self.reject();
                }
                let complete = crate::redact::visit_seeds(&mut cursor, |secret, owner| {
                    self.enqueue_raw(secret, owner, false)
                });
                if self.rejected {
                    return;
                }
                self.needs_reseed = (!complete).then_some(cursor);
                self.need_ack = true;
            }
            if !self.send_pending() {
                return;
            }
            if !self.pending.is_empty() || self.needs_reseed.is_some() {
                self.need_ack = true;
                return;
            }
            if self.need_ack
                && let Some(socket) = &self.socket
            {
                match socket.send(&[SEED_BARRIER]) {
                    Ok(1) => {
                        self.need_ack = false;
                        self.awaiting_ack = Some(std::time::Instant::now());
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) || e.raw_os_error() == Some(libc::ENOBUFS) => {}
                    _ => self.reject(),
                }
            }
        }
        fn flush(&mut self) {
            if !self.rejected {
                self.deliver();
            }
            if self.socket.is_none() {
                return;
            }
            self.sync_stats();
            let withheld = self.want_withheld();
            if withheld != self.withheld {
                // Ordered with the producer's text, and serialized with every
                // seed send/retry. A delimiter also handles a partial native
                // line preceding this control record. No secret crosses here.
                let record = if withheld {
                    &self.pending_record
                } else {
                    &self.ready_record
                };
                match write_marker(record) {
                    MarkerWrite::Written => self.withheld = withheld,
                    MarkerWrite::WouldBlock => {}
                    MarkerWrite::Broken => self.disconnected(),
                }
            }
        }
        fn enqueue(&mut self, secret: &str, owner: Option<(&str, &str)>) {
            if self.rejected {
                return;
            }
            if owner.is_some() && crate::redact::owner_count() > MAX_OWNERS {
                return self.reject();
            }
            if self.needs_reseed.is_some() {
                // The registry already contains this update. visit_seeds will
                // restart on its new revision instead of interleaving deltas.
                return;
            }
            self.need_ack |= self.withheld;
            self.enqueue_raw(secret, owner, true);
        }
        fn enqueue_raw(
            &mut self,
            secret: &str,
            owner: Option<(&str, &str)>,
            allow_reseed: bool,
        ) -> bool {
            if self.socket.is_none() {
                self.dropped += 1;
                self.sync_stats();
                return false;
            }
            if secret.len() > MAX_SEED_BYTES
                || owner.is_some_and(|(s, a)| s.len() > MAX_SEED_BYTES || a.len() > MAX_SEED_BYTES)
            {
                self.reject();
                return false;
            }
            let mut payload = owner
                .map(|(service, account)| serde_json::to_vec(&(service, account, secret)).unwrap());
            let raw = payload.as_deref().unwrap_or(secret.as_bytes());
            if raw.is_empty() {
                return true;
            }
            let count = raw.len().div_ceil(SEED_FRAGMENT);
            let total = raw.len().saturating_add(count);
            if raw.len() > MAX_SEED_BYTES || (owner.is_none() && raw.len() > 4096) {
                if let Some(buf) = payload.as_mut() {
                    wipe_vec(buf);
                }
                self.reject();
                return false;
            }
            if self.pending_bytes.saturating_add(total) > MAX_PENDING_BYTES {
                if let Some(buf) = payload.as_mut() {
                    wipe_vec(buf);
                }
                if allow_reseed {
                    let evicted = self.drop_queued_after_inflight();
                    self.dropped += evicted as u64 + 1;
                    self.needs_reseed = Some((0, 0));
                }
                self.sync_stats();
                return false;
            }
            for (i, chunk) in raw.chunks(SEED_FRAGMENT).enumerate() {
                let mut message = Vec::with_capacity(1 + chunk.len());
                message.push((u8::from(owner.is_some()) << 1) | u8::from(i + 1 == count));
                message.extend_from_slice(chunk);
                self.pending_bytes += message.len();
                self.pending.push_back(message);
            }
            if let Some(buf) = payload.as_mut() {
                wipe_vec(buf);
            }
            self.sync_stats();
            true
        }
    }
    pub fn seed(secret: &str, owner: Option<(&str, &str)>) {
        if let Some(queue) = SEED.get() {
            let mut seeds = queue.0.lock().unwrap_or_else(|p| p.into_inner());
            seeds.enqueue(secret, owner);
            seeds.flush();
            if seeds.needs_retry() {
                queue.1.notify_one();
            }
        }
    }
    pub fn start(folder: &std::path::Path, launch: &str, process: &str) -> std::io::Result<()> {
        let queue = Arc::new((
            Mutex::new(Seeds {
                socket: None,
                pending: VecDeque::new(),
                pending_bytes: 0,
                in_fragment: false,
                needs_reseed: None,
                need_ack: false,
                awaiting_ack: None,
                rejected: false,
                withheld: true,
                dropped: 0,
                pending_record: framed_marker(PENDING),
                ready_record: framed_marker(READY),
            }),
            Condvar::new(),
        ));
        let _ = SEED.set(queue.clone());
        let child = spawn_relay(folder, launch, process, 0, &queue)?;
        let retry = queue.clone();
        std::thread::Builder::new()
            .name("native credential retry".into())
            .spawn(move || {
                let mut seeds = retry.0.lock().unwrap_or_else(|p| p.into_inner());
                loop {
                    while !seeds.needs_retry() {
                        if SHUTTING_DOWN.load(Ordering::Acquire) {
                            return;
                        }
                        seeds = retry.1.wait(seeds).unwrap_or_else(|p| p.into_inner());
                    }
                    if SHUTTING_DOWN.load(Ordering::Acquire) {
                        return;
                    }
                    seeds = retry
                        .1
                        .wait_timeout(seeds, std::time::Duration::from_millis(10))
                        .unwrap_or_else(|p| p.into_inner())
                        .0;
                    seeds.flush();
                }
            })?;
        let (folder, launch, process) = (folder.to_owned(), launch.to_owned(), process.to_owned());
        std::thread::Builder::new().name("native relay supervisor".into()).spawn(move || {
            let mut child = child;
            let mut generation = 0;
            loop {
                let ended = child.wait();
                PID.store(0, Ordering::Relaxed);
                {
                    let mut seeds = queue.0.lock().unwrap_or_else(|p| p.into_inner());
                    seeds.disconnected();
                    silence_stderr();
                }
                if SHUTTING_DOWN.load(Ordering::Acquire) {
                    return;
                }
                DEATHS.fetch_add(1, Ordering::Relaxed);
                let reason = ended.map_or_else(|e| e.to_string(), |s| s.to_string());
                warning(format!("native stderr relay exited unexpectedly ({reason}); restarting; native output during the gap is unavailable"));
                let mut previous_error = None;
                loop {
                    // Bound respawn storms (e.g. its log volume is unavailable).
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    if SHUTTING_DOWN.load(Ordering::Acquire) {
                        return;
                    }
                    generation += 1;
                    match spawn_relay(&folder, &launch, &process, generation, &queue) {
                        Ok(next) => {
                            child = next;
                            RESTARTS.fetch_add(1, Ordering::Relaxed);
                            warning("native stderr relay restarted; credential redaction restored before native logging resumes".into());
                            break;
                        }
                        Err(error) => {
                            let error = error.to_string();
                            if previous_error.as_ref() != Some(&error) {
                                warning(format!("native stderr relay unavailable: {error}; retrying"));
                                previous_error = Some(error);
                            }
                        }
                    }
                }
            }
        })?;
        Ok(())
    }
    struct RelayChild {
        pid: libc::pid_t,
    }
    impl RelayChild {
        fn id(&self) -> u32 {
            self.pid as u32
        }
        fn kill(&self) {
            unsafe {
                libc::kill(self.pid, libc::SIGKILL);
            }
        }
        fn wait(&self) -> std::io::Result<std::process::ExitStatus> {
            let mut status: libc::c_int = 0;
            loop {
                if unsafe { libc::waitpid(self.pid, &mut status, 0) } < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                return Ok(std::process::ExitStatus::from_raw(status));
            }
        }
    }
    fn spawn_check(code: libc::c_int) -> std::io::Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(code))
        }
    }
    fn cloexec_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [-1; 2];
        #[cfg(target_os = "linux")]
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        #[cfg(not(target_os = "linux"))]
        {
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            unsafe {
                libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
                libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }
    fn ensure_fd_at_least(fd: OwnedFd, min: libc::c_int) -> std::io::Result<OwnedFd> {
        if fd.as_raw_fd() >= min {
            return Ok(fd);
        }
        let dup = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, min) };
        if dup < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(dup) })
    }
    fn set_nonblocking(fd: libc::c_int) -> std::io::Result<()> {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    /// Whether `version` (from `kern.osproductversion`, e.g. `"14.4"` or
    /// `"14.3.1"`) is at least `major.minor`. Fails closed on malformed input.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn version_at_least(version: &str, major: u32, minor: u32) -> bool {
        let mut parts = version.trim().split('.');
        let Some(maj) = parts.next().and_then(|p| p.parse::<u32>().ok()) else {
            return false;
        };
        let min = match parts.next() {
            Some(p) => match p.parse::<u32>() {
                Ok(v) => v,
                Err(_) => return false,
            },
            None => 0,
        };
        (maj, min) >= (major, minor)
    }
    /// Whether the running macOS is at least `major.minor`.
    ///
    /// Standalone Blood helpers (0.0.28+) import `os_sync_wait_on_address`,
    /// which requires macOS 14.4; callers use this to keep the built-in Rust
    /// fallback on macOS 14.0–14.3 instead of spawning a helper that dies in
    /// dyld. Fails closed if `kern.osproductversion` cannot be read.
    #[cfg(target_os = "macos")]
    pub fn macos_at_least(major: u32, minor: u32) -> bool {
        let mut buf = [0u8; 64];
        let mut size = buf.len();
        let rc = unsafe {
            libc::sysctlbyname(
                c"kern.osproductversion".as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size == 0 || size > buf.len() {
            return false;
        }
        let end = buf[..size].iter().position(|&b| b == 0).unwrap_or(size);
        std::str::from_utf8(&buf[..end])
            .is_ok_and(|version| version_at_least(version, major, minor))
    }
    fn sibling_relay_supported() -> bool {
        #[cfg(target_os = "macos")]
        {
            macos_at_least(14, 4)
        }
        #[cfg(not(target_os = "macos"))]
        {
            true
        }
    }
    /// Resolve the relay binary to spawn with `--native-log-relay`.
    /// `ISOCAST_LOG_RELAY=self` forces `current`; any other non-empty value is
    /// used verbatim. Otherwise a sibling `isocast-log-relay` is chosen only
    /// when `allow_sibling` holds (macOS 14.4+ for Blood's
    /// `os_sync_wait_on_address` floor) and it is a regular executable file
    /// (not a symlink), falling back to `current`.
    pub(super) fn relay_executable(
        current: &std::path::Path,
        override_var: Option<&OsStr>,
        allow_sibling: bool,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        if let Some(value) = override_var.filter(|value| !value.is_empty()) {
            if value == OsStr::new("self") {
                return current.to_path_buf();
            }
            return std::path::PathBuf::from(value);
        }
        if allow_sibling
            && let Some(dir) = current.parent().filter(|dir| !dir.as_os_str().is_empty())
        {
            let candidate = dir.join("isocast-log-relay");
            if let Ok(meta) = std::fs::symlink_metadata(&candidate)
                && meta.file_type().is_file()
                && meta.permissions().mode() & 0o111 != 0
            {
                return candidate;
            }
        }
        current.to_path_buf()
    }
    fn spawn_relay(
        folder: &std::path::Path,
        launch: &str,
        process: &str,
        generation: u64,
        queue: &Arc<(Mutex<Seeds>, Condvar)>,
    ) -> std::io::Result<RelayChild> {
        let (tx, rx) = UnixDatagram::pair()?;
        let capacity: libc::c_int = 256 * 1024;
        if unsafe {
            libc::setsockopt(
                rx.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const capacity).cast(),
                size_of_val(&capacity) as libc::socklen_t,
            )
        } < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        tx.set_nonblocking(true)?;
        // Keep every source descriptor >= 4 so adddup2 onto 0..=3 never
        // clobbers a later source and always clears FD_CLOEXEC (no dup2(k, k)).
        let rx = ensure_fd_at_least(OwnedFd::from(rx), 4)?;
        let (pipe_r, pipe_w) = cloexec_pipe()?;
        let pipe_r = ensure_fd_at_least(pipe_r, 4)?;
        let pipe_w = ensure_fd_at_least(pipe_w, 4)?;
        set_nonblocking(pipe_w.as_raw_fd())?;
        let null = ensure_fd_at_least(
            OwnedFd::from(std::fs::OpenOptions::new().write(true).open("/dev/null")?),
            4,
        )?;
        let mut nonce = [0u8; 8];
        let marker = if getrandom::fill(&mut nonce).is_ok() {
            nonce.iter().map(|b| format!("{b:02x}")).collect::<String>()
        } else {
            String::new()
        };
        let (pending_marker, ready_marker) = marker_pair(&marker);
        let context = json!({"folder":folder,"launch":launch,"process":process,"pid":std::process::id(),"generation":generation,"boot_pending":true,"seed_ack":true,"marker":marker});
        let current = std::env::current_exe()?;
        let relay = relay_executable(
            &current,
            std::env::var_os("ISOCAST_LOG_RELAY").as_deref(),
            sibling_relay_supported(),
        );
        let exe = CString::new(relay.as_os_str().as_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let arg = c"--native-log-relay";
        let mut env = Vec::new();
        for (key, value) in std::env::vars_os() {
            if key == "ISOCAST_NATIVE_RELAY" {
                continue;
            }
            let mut entry = Vec::with_capacity(key.len() + 1 + value.len());
            entry.extend_from_slice(key.as_bytes());
            entry.push(b'=');
            entry.extend_from_slice(value.as_bytes());
            if let Ok(cstr) = CString::new(entry) {
                env.push(cstr);
            }
        }
        env.push(
            CString::new(format!("ISOCAST_NATIVE_RELAY={context}"))
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?,
        );
        let argv_ptrs: [*mut libc::c_char; 3] = [
            exe.as_ptr().cast_mut(),
            arg.as_ptr().cast_mut(),
            std::ptr::null_mut(),
        ];
        let mut env_ptrs: Vec<*mut libc::c_char> =
            env.iter().map(|e| e.as_ptr().cast_mut()).collect();
        env_ptrs.push(std::ptr::null_mut());
        // Use posix_spawn directly (no pre_exec fork of a multithreaded daemon)
        // in its own process group so group SIGTERM/SIGINT doesn't kill the
        // relay before it drains stdin to EOF.
        let pid = unsafe {
            let mut actions = std::mem::MaybeUninit::<libc::posix_spawn_file_actions_t>::zeroed();
            let mut attr = std::mem::MaybeUninit::<libc::posix_spawnattr_t>::zeroed();
            spawn_check(libc::posix_spawn_file_actions_init(actions.as_mut_ptr()))?;
            if let Err(err) = spawn_check(libc::posix_spawnattr_init(attr.as_mut_ptr())) {
                libc::posix_spawn_file_actions_destroy(actions.as_mut_ptr());
                return Err(err);
            }
            let result = (|| -> std::io::Result<libc::pid_t> {
                spawn_check(libc::posix_spawn_file_actions_adddup2(
                    actions.as_mut_ptr(),
                    pipe_r.as_raw_fd(),
                    libc::STDIN_FILENO,
                ))?;
                spawn_check(libc::posix_spawn_file_actions_adddup2(
                    actions.as_mut_ptr(),
                    null.as_raw_fd(),
                    libc::STDOUT_FILENO,
                ))?;
                spawn_check(libc::posix_spawn_file_actions_adddup2(
                    actions.as_mut_ptr(),
                    null.as_raw_fd(),
                    libc::STDERR_FILENO,
                ))?;
                spawn_check(libc::posix_spawn_file_actions_adddup2(
                    actions.as_mut_ptr(),
                    rx.as_raw_fd(),
                    3,
                ))?;
                #[cfg(target_os = "macos")]
                let flags = libc::POSIX_SPAWN_SETPGROUP
                    | libc::POSIX_SPAWN_SETSIGDEF
                    | libc::POSIX_SPAWN_SETSIGMASK
                    | libc::POSIX_SPAWN_CLOEXEC_DEFAULT;
                #[cfg(not(target_os = "macos"))]
                let flags = libc::POSIX_SPAWN_SETPGROUP
                    | libc::POSIX_SPAWN_SETSIGDEF
                    | libc::POSIX_SPAWN_SETSIGMASK;
                spawn_check(libc::posix_spawnattr_setflags(
                    attr.as_mut_ptr(),
                    flags as libc::c_short,
                ))?;
                spawn_check(libc::posix_spawnattr_setpgroup(attr.as_mut_ptr(), 0))?;
                let mut all = std::mem::MaybeUninit::<libc::sigset_t>::zeroed();
                libc::sigfillset(all.as_mut_ptr());
                spawn_check(libc::posix_spawnattr_setsigdefault(
                    attr.as_mut_ptr(),
                    all.as_ptr(),
                ))?;
                let mut none = std::mem::MaybeUninit::<libc::sigset_t>::zeroed();
                libc::sigemptyset(none.as_mut_ptr());
                spawn_check(libc::posix_spawnattr_setsigmask(
                    attr.as_mut_ptr(),
                    none.as_ptr(),
                ))?;
                let mut pid: libc::pid_t = 0;
                spawn_check(libc::posix_spawn(
                    &mut pid,
                    exe.as_ptr(),
                    actions.as_ptr(),
                    attr.as_ptr(),
                    argv_ptrs.as_ptr(),
                    env_ptrs.as_ptr(),
                ))?;
                Ok(pid)
            })();
            libc::posix_spawnattr_destroy(attr.as_mut_ptr());
            libc::posix_spawn_file_actions_destroy(actions.as_mut_ptr());
            result?
        };
        let child = RelayChild { pid };
        drop(pipe_r);
        drop(null);
        drop(rx);
        let mut seeds = queue.0.lock().unwrap_or_else(|p| p.into_inner());
        if unsafe { libc::dup2(pipe_w.as_raw_fd(), libc::STDERR_FILENO) } < 0 {
            let err = std::io::Error::last_os_error();
            child.kill();
            let _ = child.wait();
            return Err(err);
        }
        drop(pipe_w);
        PID.store(child.id(), Ordering::Relaxed);
        seeds.clear_pending();
        seeds.needs_reseed = Some((0, 0));
        seeds.awaiting_ack = None;
        seeds.need_ack = true;
        seeds.rejected = false;
        seeds.socket = Some(tx);
        seeds.withheld = true;
        seeds.pending_record = framed_marker(&pending_marker);
        seeds.ready_record = framed_marker(&ready_marker);
        seeds.flush();
        if seeds.needs_retry() {
            queue.1.notify_one();
        }
        Ok(child)
    }
    pub fn requested() -> bool {
        std::env::args_os().nth(1).as_deref() == Some(OsStr::new("--native-log-relay"))
    }
    pub fn run() -> std::io::Result<()> {
        // Ignore termination signals so the relay drains stdin to EOF when the
        // parent or its process group stops (SIGKILL still terminates it).
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
            libc::signal(libc::SIGINT, libc::SIG_IGN);
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
        }
        let raw = std::env::var("ISOCAST_NATIVE_RELAY").map_err(std::io::Error::other)?;
        let context: Value = serde_json::from_str(&raw).map_err(std::io::Error::other)?;
        let folder = std::path::PathBuf::from(
            context["folder"]
                .as_str()
                .ok_or_else(|| std::io::Error::other("missing relay folder"))?,
        );
        let launch = context["launch"]
            .as_str()
            .ok_or_else(|| std::io::Error::other("missing launch"))?;
        if launch.contains(['/', '\\']) {
            return Err(std::io::Error::other("invalid launch"));
        }
        let generation = context["generation"].as_u64().unwrap_or(0);
        let prefix = format!("{launch}-native-{generation:04}");
        let rx = unsafe { UnixDatagram::from_raw_fd(3) };
        rx.set_nonblocking(true)?;
        let mut segment = 0;
        let mut bytes = 0;
        let mut file = crate::private_file(&folder.join(format!("{prefix}-{segment:04}.jsonl")))?;
        let mut buffer = [0; 4096];
        let require_ack = context["seed_ack"] == true;
        let mut credential = SeedInput::default();
        let mut pending = Vec::new();
        let mut overlong = false;
        let (pending_marker, ready_marker) =
            marker_pair(context["marker"].as_str().unwrap_or_default());
        let mut closed = context["boot_pending"].as_bool().unwrap_or(false);
        let mut redactor = crate::redact::Redactor::default();
        let mut rx_state = SeedState::Open;
        let mut write = |line: &[u8],
                         credential: &mut SeedInput,
                         rx_state: &mut SeedState|
         -> std::io::Result<()> {
            if *rx_state == SeedState::Open {
                *rx_state = drain_seeds(&rx, credential, 0);
            }
            if line == pending_marker.as_slice() {
                closed = true;
                return Ok(());
            }
            if line == ready_marker.as_slice() {
                if !credential.bytes.is_empty() || (require_ack && !credential.acked) {
                    *rx_state = SeedState::Failed;
                }
                credential.acked = false;
                closed = *rx_state == SeedState::Failed;
                return Ok(());
            }
            if line == b"\n" {
                return Ok(());
            }
            let message =
                if closed || *rx_state == SeedState::Failed || !credential.bytes.is_empty() {
                    "[native text withheld: credential seed delivery pending]".into()
                } else {
                    redactor.text(String::from_utf8_lossy(line).trim())
                };
            let record = json!({"time":chrono::Utc::now().to_rfc3339(),"process":context["process"],"pid":context["pid"],"launch":launch,"thread":"native relay","component":"native","level":"info","message":message,"fields":{"relay_pid":std::process::id()}});
            let line = record.to_string() + "\n";
            if bytes + line.len() > 4 << 20 {
                let next = segment + 1;
                let opened =
                    crate::private_file(&folder.join(format!("{prefix}-{next:04}.jsonl")))?;
                file = opened;
                segment = next;
                bytes = 0;
            }
            file.write_all(line.as_bytes())?;
            bytes += line.len();
            Ok(())
        };
        loop {
            let mut fds = [
                libc::pollfd {
                    fd: if rx_state == SeedState::Open {
                        rx.as_raw_fd()
                    } else {
                        -1
                    },
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: libc::STDIN_FILENO,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            // A seed-only wakeup must drain immediately, without waiting for a
            // native line. Use the same receiver before processing each line.
            if rx_state == SeedState::Open {
                rx_state = drain_seeds(&rx, &mut credential, fds[0].revents);
            }
            if fds[1].revents == 0 {
                continue;
            }
            let n =
                unsafe { libc::read(libc::STDIN_FILENO, buffer.as_mut_ptr().cast(), buffer.len()) };
            if n < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if n == 0 {
                break;
            }
            for byte in &buffer[..n as usize] {
                if *byte == b'\n' {
                    if overlong {
                        write(
                            b"[native line omitted: exceeds 16 KiB]",
                            &mut credential,
                            &mut rx_state,
                        )?;
                    } else {
                        pending.push(*byte);
                        write(&pending, &mut credential, &mut rx_state)?;
                    }
                    pending.clear();
                    overlong = false;
                } else if !overlong {
                    if pending.len() >= 16384 {
                        pending.clear();
                        overlong = true;
                    } else {
                        pending.push(*byte);
                    }
                }
            }
        }
        if !pending.is_empty() {
            write(&pending, &mut credential, &mut rx_state)?;
        }
        if overlong {
            write(
                b"[native line omitted: exceeds 16 KiB]",
                &mut credential,
                &mut rx_state,
            )?;
        }
        wipe_vec(&mut credential.bytes);
        file.sync_all()
    }

    #[derive(Default)]
    struct SeedInput {
        bytes: Vec<u8>,
        owned: bool,
        acked: bool,
    }

    impl SeedInput {
        fn accept(&mut self, packet: &[u8]) -> bool {
            if !(2..=SEED_FRAGMENT + 1).contains(&packet.len())
                || packet[0] > 3
                || self.bytes.len() + packet.len() - 1 > MAX_SEED_BYTES
            {
                return false;
            }
            let owned = packet[0] & 2 != 0;
            if !self.bytes.is_empty() && self.owned != owned {
                return false;
            }
            self.owned = owned;
            self.bytes.extend_from_slice(&packet[1..]);
            if packet[0] & 1 == 0 {
                return true;
            }
            let Ok(secret) = std::str::from_utf8(&self.bytes) else {
                return false;
            };
            if owned {
                let Ok((service, account, key)) =
                    serde_json::from_str::<(String, String, String)>(secret)
                else {
                    return false;
                };
                if key.is_empty() || key == "[redacted]" {
                    return false;
                }
                crate::redact::remember_secret(&service, &account, &key);
                if crate::redact::owner_count() > MAX_OWNERS {
                    return false;
                }
            } else if secret.len() <= 4096 && secret != "[redacted]" {
                crate::redact::learn_secret(secret);
            } else {
                return false;
            }
            wipe_vec(&mut self.bytes);
            true
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SeedState {
        Open,
        HungUp,
        Failed,
    }

    fn drain_seeds(rx: &UnixDatagram, input: &mut SeedInput, events: libc::c_short) -> SeedState {
        let mut packet = [0u8; SEED_FRAGMENT + 2];
        let mut state = loop {
            match rx.recv(&mut packet) {
                Ok(1) if packet[0] == SEED_BARRIER && input.bytes.is_empty() => {
                    if !matches!(rx.send(&[SEED_BARRIER]), Ok(1)) {
                        break SeedState::Failed;
                    }
                    input.acked = true;
                }
                Ok(n) if !input.accept(&packet[..n]) => break SeedState::Failed,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break SeedState::Open,
                // Darwin reports peer exit as ECONNRESET. READY and the last
                // native records can still be queued on the separate pipe.
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {
                    break SeedState::HungUp;
                }
                Err(_) => break SeedState::Failed,
            }
        };
        if state == SeedState::Open && events & libc::POLLHUP != 0 {
            state = SeedState::HungUp;
        }
        if events & (libc::POLLERR | libc::POLLNVAL) != 0
            || (state == SeedState::HungUp && !input.bytes.is_empty())
        {
            state = SeedState::Failed;
        }
        if state == SeedState::Failed {
            wipe_vec(&mut input.bytes);
            let _ = rx.send(&[SEED_REJECT]);
        }
        wipe_slice(&mut packet);
        state
    }
}
#[cfg(target_os = "macos")]
pub use unix::macos_at_least;
#[cfg(unix)]
pub(crate) use unix::shutdown;
#[cfg(unix)]
pub use unix::{health, on_warning, pid, requested, run, seed, start};
#[cfg(not(unix))]
pub(crate) fn shutdown() {}
#[cfg(not(unix))]
pub fn seed(_secret: &str, _owner: Option<(&str, &str)>) {}
#[cfg(not(unix))]
pub fn pid() -> Option<u32> {
    None
}
#[cfg(not(unix))]
pub fn health() -> serde_json::Value {
    serde_json::Value::Null
}
#[cfg(not(unix))]
pub fn on_warning(_notify: impl Fn(String) + Send + Sync + 'static) {}

#[cfg(all(test, unix))]
mod tests {
    use super::unix::version_at_least;

    #[test]
    fn macos_version_floor_comparison() {
        assert!(!version_at_least("", 14, 4));
        assert!(!version_at_least("14.x", 14, 4));
        assert!(!version_at_least("13.7", 14, 4));
        assert!(!version_at_least("14", 14, 4));
        assert!(!version_at_least("14.0", 14, 4));
        assert!(!version_at_least("14.3.1", 14, 4));
        assert!(version_at_least("14.4", 14, 4));
        assert!(version_at_least("14.4.1", 14, 4));
        assert!(version_at_least("15.0", 14, 4));
        assert!(version_at_least("27.2.1", 14, 4));
    }

    #[test]
    fn relay_executable_respects_os_floor_and_overrides() {
        use std::ffi::OsStr;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "isocast-relay-floor-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let current = dir.join("isocastd");
        let sibling = dir.join("isocast-log-relay");
        std::fs::write(&sibling, b"").unwrap();
        std::fs::set_permissions(&sibling, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(
            super::unix::relay_executable(&current, None, false),
            current
        );
        assert_eq!(super::unix::relay_executable(&current, None, true), sibling);
        assert_eq!(
            super::unix::relay_executable(&current, Some(OsStr::new("self")), true),
            current
        );
        let custom = dir.join("custom-relay");
        assert_eq!(
            super::unix::relay_executable(&current, Some(custom.as_os_str()), false),
            custom
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
