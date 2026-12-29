//! Pull file-clock samples from the sibling GStreamer process, never from a
//! plugin in the recorder. The caller paces or holds a cued reader; only an
//! outstanding operation has a deadline. A closed pipe is not a file end.
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::{ffi::OsStrExt, net::UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::frames::{Frame, FramePool};
use anyhow::{Context, Result, bail, ensure};
use isocast_engine::{FramePool as _, MediaInfo, MediaPart};
use isocast_media_protocol::{Header, VERSION, read_header, write_record};
use isocast_protocol::api::{Check, CheckStatus};

// Cold init may scan every installed plugin before saving the registry cache.
pub(super) const REGISTRY_INIT: Duration = Duration::from_secs(60);
const OPEN: Duration = Duration::from_millis(7500);
const SAMPLE: Duration = Duration::from_secs(10);
/// Cap each socket wait so `setsockopt` is called only when the applied
/// timeout actually changes (typically once per stream), while still enforcing
/// the exact overall `until` deadline across partial reads/writes.
const TIMEOUT_SLICE: Duration = Duration::from_millis(500);
const FIX: &str = "install the matching isocast-media helper, GStreamer 1.x and its base plugins";

/// A `FAIL` record deliberately reported by the media helper (for example a
/// missing file, unsupported part or missing codec). The helper's message
/// already says what is wrong or which package to install, so don't append
/// the missing-runtime suggestion that is meant for spawn/protocol failures.
#[derive(Debug)]
struct HelperReported(String);

impl std::fmt::Display for HelperReported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HelperReported {}

fn helper_failure(what: &str, status: &str, reported: bool) -> String {
    if reported {
        format!("isocast-media {what} failed{status}")
    } else {
        format!("isocast-media {what} failed{status}; {FIX} if the runtime is missing")
    }
}

struct Channel {
    socket: UnixStream,
    until: Instant,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    poisoned: bool,
}
impl Channel {
    fn remaining(&self) -> io::Result<Duration> {
        if self.poisoned {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "media helper stream closed after earlier error",
            ));
        }
        self.until
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or(io::ErrorKind::TimedOut.into())
    }
    fn poison(&mut self) {
        if !self.poisoned {
            self.poisoned = true;
            let _ = self.socket.shutdown(std::net::Shutdown::Both);
        }
    }
    fn body(&mut self, n: usize) -> Result<Vec<u8>> {
        let mut bytes = vec![0; n];
        self.read_exact(&mut bytes)?;
        Ok(bytes)
    }
    fn reply(&mut self) -> Result<Header> {
        let header = read_header(self)?;
        if let Header::Fail(n) = header {
            let body = self.body(n)?;
            return Err(HelperReported(String::from_utf8_lossy(&body).into_owned()).into());
        }
        Ok(header)
    }
}
// Socket timeout by itself is per syscall and resets on a short read. Check the
// remaining budget on every call, updating SO_RCVTIMEO/SO_SNDTIMEO only when
// the clamped slice changes and retrying early slice expiries until `until`.
impl Read for Channel {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let slice = self.remaining()?.min(TIMEOUT_SLICE);
            if self.read_timeout != Some(slice) {
                self.socket.set_read_timeout(Some(slice))?;
                self.read_timeout = Some(slice);
            }
            match self.socket.read(buf) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    // Loop so `remaining()` returns TimedOut once `until` passes.
                    continue;
                }
                other => return other,
            }
        }
    }
}
impl Write for Channel {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            let slice = self.remaining()?.min(TIMEOUT_SLICE);
            if self.write_timeout != Some(slice) {
                self.socket.set_write_timeout(Some(slice))?;
                self.write_timeout = Some(slice);
            }
            match self.socket.write(buf) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                other => return other,
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Helper {
    child: Child,
    channel: Channel,
    what: String,
}
impl Helper {
    fn start(op: &str, path: Option<&Path>) -> Result<Self> {
        let exe = match std::env::var_os("ISOCAST_MEDIA_HELPER") {
            Some(path) => PathBuf::from(path),
            None => std::env::current_exe()?.with_file_name("isocast-media"),
        };
        let (socket, peer) = UnixStream::pair()?;
        let mut cmd = Command::new(&exe);
        cmd.args([VERSION, op])
            .arg(std::process::id().to_string())
            .stdin(Stdio::from(OwnedFd::from(peer.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(peer)))
            .stderr(Stdio::inherit());
        let child = cmd
            .spawn()
            .with_context(|| format!("starting {}: {FIX}", exe.display()))?;
        drop(cmd); // no parent copy of the helper's socket on EOF
        let what = match path {
            Some(p) => format!("{op} {}", p.display()),
            None => op.to_owned(),
        };
        let mut h = Self {
            child,
            channel: Channel {
                socket,
                until: Instant::now() + REGISTRY_INIT,
                read_timeout: None,
                write_timeout: None,
                poisoned: false,
            },
            what: format!("GStreamer registry initialization for {what}"),
        };
        h.call(|c| {
            ensure!(c.reply()? == Header::Initialized, "expected INIT");
            Ok(())
        })?;
        h.what = what;
        h.channel.until = Instant::now() + OPEN;
        if let Some(p) = path {
            let bytes = p.as_os_str().as_bytes();
            ensure!(bytes.len() <= 4096, "media file path exceeds 4096 bytes");
            h.call(|c| Ok(write_record(c, b"PATH", &[bytes])?))?;
        }
        Ok(h)
    }
    fn call<T>(&mut self, f: impl FnOnce(&mut Channel) -> Result<T>) -> Result<T> {
        match f(&mut self.channel) {
            Ok(v) => Ok(v),
            Err(e) => {
                // Any failed framing/payload step may leave unread bytes in the
                // socket; poison and shut it down so later calls cannot desync.
                self.channel.poison();
                let timed = e.downcast_ref::<io::Error>().is_some_and(|io| {
                    matches!(
                        io.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    )
                });
                if timed {
                    bail!("media decoder timed out during {}", self.what)
                }
                let status = self
                    .child
                    .try_wait()?
                    .map(|s| format!(" ({s})"))
                    .unwrap_or_default();
                let reported = e.is::<HelperReported>();
                Err(e).with_context(|| helper_failure(&self.what, &status, reported))
            }
        }
    }
}
impl Drop for Helper {
    fn drop(&mut self) {
        // No cooperative shutdown: a stopped plugin cannot consume a quit message.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn media_info(path: &Path) -> Result<MediaInfo> {
    Helper::start("info", Some(path))?.call(|c| {
        let Header::Info(n) = c.reply()? else {
            bail!("expected INFO")
        };
        let (video, audio, ns): (Option<(u32, u32)>, bool, u64) =
            serde_json::from_slice(&c.body(n)?)?;
        ensure!(
            ns > 0 && video.is_none_or(|(w, h)| (1..=8192).contains(&w) && (1..=8192).contains(&h)),
            "invalid media dimensions/duration"
        );
        Ok(MediaInfo {
            video,
            audio,
            duration: Duration::from_nanos(ns),
        })
    })
}
pub fn decoders_check() -> Check {
    let probe = || {
        Helper::start("check", None)?.call(|c| {
            let Header::Check(n) = c.reply()? else {
                bail!("expected CHCK")
            };
            Ok(serde_json::from_slice(&c.body(n)?)?)
        })
    };
    probe().unwrap_or_else(|e| Check {
        name: "media decoders (GStreamer)".into(),
        status: CheckStatus::Warning,
        detail: format!("media file sources unavailable: {e:#}"),
        fix: Some(FIX.into()),
    })
}
pub fn open_media(path: &Path, part: MediaPart) -> Result<Reader> {
    let mut helper = Helper::start(
        match part {
            MediaPart::Video => "video",
            MediaPart::Audio => "audio",
        },
        Some(path),
    )?;
    helper.call(|c| {
        ensure!(c.reply()? == Header::Ready, "expected REDY");
        Ok(())
    })?;
    Ok(Reader {
        helper,
        pool: None,
        ended: false,
        failed: None,
    })
}
pub struct Reader {
    helper: Helper,
    pool: Option<FramePool>,
    ended: bool,
    failed: Option<String>,
}
impl Reader {
    fn next<T>(
        &mut self,
        f: impl FnOnce(Header, &mut Channel, &mut Option<FramePool>) -> Result<T>,
    ) -> Result<Option<T>> {
        if let Some(reason) = &self.failed {
            bail!("media decoder stream closed after earlier error: {reason}");
        }
        if self.ended {
            return Ok(None);
        }
        self.helper.channel.until = Instant::now() + SAMPLE;
        let result = match self.helper.call(|c| {
            write_record(c, b"NEXT", &[])?;
            match c.reply()? {
                Header::End => Ok(None),
                h => Ok(Some(f(h, c, &mut self.pool)?)),
            }
        }) {
            Ok(value) => value,
            Err(error) => {
                self.failed = Some(format!("{error:#}"));
                let _ = self.helper.child.kill();
                return Err(error);
            }
        };
        self.ended = result.is_none();
        Ok(result)
    }
}
impl isocast_engine::MediaReader for Reader {
    type Frame = Frame;
    fn next_video(&mut self) -> Result<Option<(Frame, Duration)>> {
        self.next(|header, c, pool| {
            let Header::Video { ns, w, h, bytes } = header else {
                bail!("expected VBGR or END")
            };
            if pool.as_ref().is_none_or(|p| p.size() != (w, h)) {
                *pool = Some(FramePool::new(w, h)?);
            }
            let pool = pool.as_mut().expect("initialized");
            let start = Instant::now();
            loop {
                let mut read = Ok(());
                if let Some(frame) = pool.draw(&mut |out, _| {
                    read = c.read_exact(&mut out[..bytes]);
                })? {
                    read?;
                    return Ok((frame, Duration::from_nanos(ns)));
                }
                ensure!(
                    start.elapsed() < Duration::from_secs(2),
                    "every decoded frame is still in use"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        })
    }
    fn next_audio(&mut self) -> Result<Option<(Vec<f32>, Duration)>> {
        self.next(|header, c, _| {
            let Header::Audio { ns, bytes } = header else {
                bail!("expected AF32 or END")
            };
            let pcm = c
                .body(bytes)?
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect();
            Ok((pcm, Duration::from_nanos(ns)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_reported_failures_do_not_suggest_installing_the_runtime() {
        let missing = helper_failure("video /tmp/missing.mp4", "", true);
        assert_eq!(missing, "isocast-media video /tmp/missing.mp4 failed");
        assert!(!missing.contains("install the matching"));

        let runtime = helper_failure("video /tmp/clip.mp4", " (signal: 9 (SIGKILL))", false);
        assert!(runtime.contains("install the matching isocast-media helper"));
        assert!(runtime.contains("if the runtime is missing"));
    }
}
