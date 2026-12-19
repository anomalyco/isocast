//! Check the staged copy before replacing an installation. The helper
//! repeats this on every launch and loads only the bytes returned here.
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Result, ensure};

pub fn read(path: &Path, digest: &str) -> Result<Vec<u8>> {
    const MAX: u64 = 32 << 20;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX,
        "expected a regular file of at most 32 MiB"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX && isocast_remote::fingerprint(&bytes) == digest,
        "file does not match permissions.vst2_sha256"
    );
    Ok(bytes)
}
