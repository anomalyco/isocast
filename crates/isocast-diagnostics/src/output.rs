//! Bounded, redacted plugin output and a nonblocking callback log queue.
use serde_json::Value;
#[cfg(unix)]
use std::io::{Read, Write};
use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering},
    mpsc,
};

type Record = (&'static str, &'static str, String);
static QUEUE: OnceLock<mpsc::SyncSender<Record>> = OnceLock::new();
static DROPPED: AtomicU64 = AtomicU64::new(0);
fn queue() -> &'static mpsc::SyncSender<Record> {
    QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Record>(256);
        let _ = std::thread::Builder::new()
            .name("callback diagnostics".into())
            .spawn(move || {
                for (level, component, message) in rx {
                    crate::emit(level, component, &message, Value::Null);
                }
            });
        tx
    })
}

/// Pre-start the deferred callback logger so the first real-time callback
/// never spawns a thread.
pub(crate) fn start() {
    let _ = queue();
}

pub fn deferred(level: &'static str, component: &'static str, message: String) {
    if queue().try_send((level, component, message)).is_err() {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}
pub fn dropped() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

#[cfg(unix)]
fn open_plugin_log(path: &std::path::Path) -> std::io::Result<(std::fs::File, u64)> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    let file = opts.open(path)?;
    let len = file.metadata().map_or(0, |m| m.len());
    Ok((file, len))
}

#[cfg(unix)]
pub(crate) fn drain_plugin_output(mut input: impl Read, path: &std::path::Path) {
    let mut buffer = [0; 4096];
    let mut line = Vec::new();
    let mut oversized = false;
    let mut redactor = crate::redact::Redactor::default();
    let mut current: Option<(std::fs::File, u64)> = None;
    let mut save = |line: &[u8]| {
        let text = redactor.text(String::from_utf8_lossy(line).trim());
        if current.is_none() {
            current = open_plugin_log(path).ok();
        }
        if current.as_ref().is_some_and(|(_, len)| *len >= 1 << 20) {
            current = None;
            let _ = std::fs::rename(path, path.with_extension("previous"));
            current = open_plugin_log(path).ok();
        }
        let failed = if let Some((file, len)) = current.as_mut() {
            if writeln!(file, "{text}").is_ok() {
                *len += text.len() as u64 + 1;
                false
            } else {
                true
            }
        } else {
            false
        };
        if failed {
            current = None;
        }
    };
    loop {
        let n = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        for b in &buffer[..n] {
            if *b == b'\n' {
                if oversized {
                    save(b"[plugin line omitted: exceeds 16 KiB]");
                } else {
                    save(&line);
                }
                line.clear();
                oversized = false;
            } else if !oversized {
                if line.len() >= 16384 {
                    line.clear();
                    oversized = true;
                } else {
                    line.push(*b);
                }
            }
        }
    }
    if oversized {
        save(b"[plugin line omitted: exceeds 16 KiB]");
    } else if !line.is_empty() {
        save(&line);
    }
}

#[cfg(unix)]
pub fn plugin_pipe(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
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
    let read = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    let path = path.to_owned();
    std::thread::Builder::new()
        .name("plugin diagnostics".into())
        .spawn(move || drain_plugin_output(read, &path))?;
    Ok(write)
}
