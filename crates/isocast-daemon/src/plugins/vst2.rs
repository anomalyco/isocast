//! Linux adapter for the engine's isolated-effect workers. The helper
//! inherits only a private, connected datagram socket on stdin and null
//! stdout/stderr. No setup string, preset bytes or program arguments from
//! clients cross this boundary.

use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use isocast_engine::wasm::vst2::{self, Host, Samples};

pub(super) mod image;

pub(super) fn start() {
    let approved = super::APPROVED_VST2.get_or_init(|| {
        std::env::var("ISOCAST_VST2_SHA256")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| s.len() == 64)
            .map(str::to_owned)
            .collect()
    });
    if !approved.is_empty() {
        vst2::install_host(open);
    }
}

struct Helper {
    child: Child,
    socket: UnixDatagram,
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn open(path: &Path, digest: &str) -> io::Result<Box<dyn Host>> {
    if !super::APPROVED_VST2
        .get()
        .is_some_and(|hashes| hashes.iter().any(|hash| hash == digest))
        || !path.is_absolute()
        || !path.ends_with("effect.so")
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // Pin the checked sibling through exec, even during an upgrade.
    let exe = std::env::current_exe()?.with_file_name("isocast-vst2");
    let program = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(exe)
        .map_err(|_| io::Error::other("install isocast-vst2 beside isocastd"))?;
    let meta = program.metadata()?;
    if !meta.is_file()
        || meta.uid() != std::fs::metadata("/proc/self/exe")?.uid()
        || meta.mode() & 0o6022 != 0
    {
        return Err(io::Error::other("untrusted isocast-vst2 installation"));
    }
    let (socket, peer) = UnixDatagram::pair()?;
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    let child = Command::new(format!("/proc/self/fd/{}", program.as_raw_fd()))
        .env_clear()
        .current_dir("/")
        .arg(std::process::id().to_string())
        .arg(digest)
        .arg(path)
        .stdin(Stdio::from(OwnedFd::from(peer)))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let helper = Helper { child, socket };
    let mut greeting = [0; 16];
    let n = helper.socket.recv(&mut greeting)?;
    if &greeting[..n] != vst2::HELLO {
        return Err(io::Error::other(
            "isocast-vst2 refused the file, sandbox or effect format",
        ));
    }
    let timeout = Some(Duration::from_millis(100));
    helper.socket.set_read_timeout(timeout)?;
    helper.socket.set_write_timeout(timeout)?;
    Ok(Box::new(helper))
}

impl Host for Helper {
    fn process(&mut self, number: u64, samples: &mut Samples) -> io::Result<()> {
        // One request, one reply. The extra byte detects truncation of
        // oversized packets; a short or stale reply retires this helper.
        let mut packet = [0; vst2::PACKET + 1];
        packet[..8].copy_from_slice(&number.to_le_bytes());
        for (out, sample) in packet[8..]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(samples.iter())
        {
            out.copy_from_slice(&sample.to_le_bytes());
        }
        if self.socket.send(&packet[..vst2::PACKET])? != vst2::PACKET
            || self.socket.recv(&mut packet)? != vst2::PACKET
            || packet[..8] != number.to_le_bytes()
        {
            return Err(io::Error::other("invalid VST2 reply"));
        }
        for (sample, bytes) in samples.iter_mut().zip(packet[8..].as_chunks::<4>().0) {
            *sample = f32::from_le_bytes(*bytes);
        }
        Ok(())
    }
}
