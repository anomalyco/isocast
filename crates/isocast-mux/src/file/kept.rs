//! A recording's file that is deleted or moved while it is being written.
//!
//! The open file keeps everything recorded so far, but it goes when it is
//! closed. So its writer looks for it now and then, and puts it back where it
//! was. The file only ever grows until it is finished: what it holds is
//! cloned, or copied while the recording goes on, and the writer moves to
//! the copy once that has caught up.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// What a copy may lack when the writer waits for the rest of it.
const CATCH_UP: u64 = 16 << 20;
/// Free space kept untouched during a non-reflink copy so restoring one
/// deleted file cannot drive the live recording (or sibling ISOs) to `ENOSPC`.
const COPY_HEADROOM: u64 = 64 << 20;
/// How often `copy_range` re-checks free space while copying.
const SPACE_CHECK_EVERY: u64 = 16 << 20;
/// Initial and maximum delay before `check()` retries a failed restore.
const BACKOFF_MIN: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Default mode when creating a restored file if the source has no mode bits.
const DEFAULT_MODE: u32 = 0o600;

/// What became of a recording's file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    /// What to tell the person recording.
    pub message: String,
    /// Where the file is again, once it is.
    pub back: Option<PathBuf>,
}

/// Looks after one open file, which belongs at `path`.
#[derive(Debug)]
pub struct Keeper {
    path: PathBuf,
    /// Where it was last said to have been moved to.
    moved: Option<PathBuf>,
    copy: Option<Copy>,
    /// It was said that it can't be put back.
    refused: bool,
    /// Earliest time `check()` retries after a failure; `settle()` ignores it.
    retry_at: Option<Instant>,
    /// Delay applied on the most recent failure (doubled up to `BACKOFF_MAX`).
    backoff: Duration,
}

#[derive(Debug)]
struct Copy {
    path: PathBuf,
    /// `None` once handed to the caller on a completed swap.
    file: Option<File>,
    /// How much of the original it has once `copying` is done.
    copied: u64,
    /// Whether `file` has been synced through `copied`.
    synced: bool,
    cancel: Arc<AtomicBool>,
    copying: Option<JoinHandle<io::Result<()>>>,
}

#[derive(Debug, PartialEq, Eq)]
enum Place {
    Here,
    Moved(PathBuf),
    Gone,
}

impl Keeper {
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            moved: None,
            copy: None,
            refused: false,
            retry_at: None,
            backoff: Duration::ZERO,
        }
    }

    /// Look for the file, and swap `file` for one that has a place again if
    /// it was deleted. Says each thing once, and never waits for a copy.
    pub fn check(&mut self, file: &mut File) -> Option<Kept> {
        self.check_at(file, Instant::now())
    }

    fn check_at(&mut self, file: &mut File, now: Instant) -> Option<Kept> {
        if self.retry_at.is_some_and(|at| now < at) {
            return None;
        }
        self.retry_at = None;
        match self.step(file, false) {
            Ok(kept) => kept,
            Err(error) => {
                // Back off exponentially so a full or blocked disk isn't
                // hammered every second; `backoff` resets only on recovery.
                let delay = if self.backoff.is_zero() {
                    BACKOFF_MIN
                } else {
                    self.backoff.saturating_mul(2).min(BACKOFF_MAX)
                };
                self.backoff = delay;
                self.retry_at = Some(now + delay);
                let first = !std::mem::replace(&mut self.refused, true);
                first.then(|| Kept {
                    message: format!(
                        "{} was deleted while recording and can’t be put back: {error}. It will \
                         be lost when this recording stops",
                        self.name()
                    ),
                    back: None,
                })
            }
        }
    }

    /// The same before the file is finished, waiting for all of it. An error
    /// means that the file is lost once it is closed.
    pub fn settle(&mut self, file: &mut File) -> io::Result<Option<Kept>> {
        self.step(file, true)
    }

    fn clear_backoff(&mut self) {
        self.retry_at = None;
        self.backoff = Duration::ZERO;
    }

    fn step(&mut self, file: &mut File, wait: bool) -> io::Result<Option<Kept>> {
        let attempts = if wait { 2 } else { 1 };
        for attempt in 0..attempts {
            if self.copy.is_none() {
                match place(file, &self.path) {
                    Place::Here => {
                        self.moved = None;
                        self.refused = false;
                        self.clear_backoff();
                        return Ok(None);
                    }
                    Place::Moved(to) => {
                        self.clear_backoff();
                        if self.moved.as_ref() == Some(&to) {
                            return Ok(None);
                        }
                        let message = format!(
                            "{} was moved while recording. It is still being recorded, in {}",
                            self.name(),
                            to.display()
                        );
                        self.moved = Some(to);
                        return Ok(Some(Kept {
                            message,
                            back: None,
                        }));
                    }
                    Place::Gone => {}
                }
                let copy = Copy::begin(file, &self.path)?;
                let copying = copy.copying.is_some();
                self.copy = Some(copy);
                if copying && !wait {
                    return Ok(Some(Kept {
                        message: format!(
                            "{} was deleted while recording. The recording goes on, and what it \
                             has so far is being put back",
                            self.name()
                        ),
                        back: None,
                    }));
                }
            }
            let Some(mut copy) = self.copy.take() else {
                return Ok(None);
            };
            if !wait && copy.copying.as_ref().is_some_and(|c| !c.is_finished()) {
                self.copy = Some(copy);
                return Ok(None);
            }
            if !copy.catch_up(file, wait)? {
                self.copy = Some(copy);
                return Ok(None);
            }
            // Re-check before swapping so a copy deleted or replaced mid-copy
            // never replaces the writer's handle with an unlinked file.
            if !matches!(place(copy.file(), &copy.path), Place::Here)
                || !is_same_file(copy.file(), &copy.path)
            {
                drop(copy);
                if attempt + 1 < attempts {
                    continue;
                }
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "the restored recording was moved or deleted before it could be used",
                ));
            }
            let (restored, path) = copy.finish();
            let name = self.name();
            *file = restored;
            self.path.clone_from(&path);
            self.moved = None;
            self.refused = false;
            self.clear_backoff();
            return Ok(Some(Kept {
                message: format!(
                    "{name} was deleted while recording. It is back with everything recorded so \
                     far, and the recording goes on in {}",
                    path.display()
                ),
                back: Some(path),
            }));
        }
        unreachable!("attempts is at least 1")
    }

    fn name(&self) -> String {
        let name = self.path.file_name().unwrap_or(self.path.as_os_str());
        name.to_string_lossy().into_owned()
    }
}

impl Copy {
    /// A new file at `path`, or beside whatever has been put there since,
    /// that has or is getting all of `from`.
    fn begin(from: &File, path: &Path) -> io::Result<Self> {
        if let Some(folder) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(folder)?;
        }
        let meta = from.metadata()?;
        let len = meta.len();
        let mode = source_mode(&meta);
        let mut n = 1;
        let (path, file, cloned) = loop {
            let path = numbered(path, n);
            match clone(from, &path, mode) {
                Ok((file, cloned)) => break (path, file, cloned),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists && n < 100 => n += 1,
                Err(error) => return Err(error),
            }
        };
        // Lock before wrapping in `Copy` so we never unlink a file another
        // writer already holds a lock on.
        lock_copy(&file, &path)?;
        let mut copy = Self {
            path,
            file: Some(file),
            copied: 0,
            synced: false,
            cancel: Arc::new(AtomicBool::new(false)),
            copying: None,
        };
        if cloned {
            copy.copied = copy.file().metadata()?.len();
        } else {
            copy.start(from, len)?;
        }
        Ok(copy)
    }

    fn file(&self) -> &File {
        self.file.as_ref().expect("copy still owns its file")
    }

    fn file_mut(&mut self) -> &mut File {
        self.file.as_mut().expect("copy still owns its file")
    }

    fn finish(mut self) -> (File, PathBuf) {
        debug_assert!(self.copying.is_none());
        let file = self.file.take().expect("copy still owns its file");
        let path = std::mem::take(&mut self.path);
        (file, path)
    }

    fn start(&mut self, from: &File, end: u64) -> io::Result<()> {
        if end <= self.copied {
            return Ok(());
        }
        check_space(free_bytes(self.file())?, end - self.copied)?;
        let (from, to, start) = (from.try_clone()?, self.file().try_clone()?, self.copied);
        let cancel = self.cancel.clone();
        self.synced = false;
        self.copying = Some(
            thread::Builder::new()
                .name("putting a recording back".into())
                .spawn(move || {
                    copy_range(&from, &to, start, end, &cancel)?;
                    if cancel.load(Ordering::Acquire) {
                        return Err(cancelled());
                    }
                    to.sync_all()
                })?,
        );
        self.copied = end;
        Ok(())
    }

    /// Whether the copy has all of `from`, now that `copying` is done; else
    /// it goes on copying.
    fn catch_up(&mut self, from: &File, wait: bool) -> io::Result<bool> {
        if let Some(copying) = self.copying.take() {
            copying
                .join()
                .map_err(|_| io::Error::other("copying it stopped"))??;
            self.synced = true;
        }
        let len = from.metadata()?.len();
        if !wait && len.saturating_sub(self.copied) > CATCH_UP {
            self.start(from, len)?;
            return Ok(false);
        }
        if len > self.copied {
            copy_range(from, self.file(), self.copied, len, &self.cancel)?;
            self.copied = len;
            self.synced = false;
        }
        if !self.synced {
            self.file().sync_all()?;
            self.synced = true;
        }
        sync_parent(&self.path);
        self.file_mut().seek(SeekFrom::End(0))?;
        Ok(true)
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(copying) = self.copying.take() {
            let _ = copying.join();
        }
        if let Some(file) = self.file.take()
            && is_same_file(&file, &self.path)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Where the open `file` is, which was made at `path`. Anything that can't
/// be told is `Here`: a volume that is gone fails the next write.
fn place(file: &File, path: &Path) -> Place {
    let Ok(open) = file.metadata() else {
        return Place::Here;
    };
    place_with((open.dev(), open.ino()), open.nlink(), path, || {
        open_path(file)
    })
}

fn place_with(
    id: (u64, u64),
    nlink: u64,
    path: &Path,
    current_path: impl FnOnce() -> Option<PathBuf>,
) -> Place {
    // Whether the file is there; `None` if that can't be told.
    let at = |path: &Path| match path.symlink_metadata() {
        Ok(there) => Some((there.dev(), there.ino()) == id),
        Err(error) => matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        )
        .then_some(false),
    };
    if at(path) != Some(false) {
        return Place::Here;
    }
    let now = current_path();
    let at_now = now.as_deref().and_then(at);
    if let Some(now) = now
        && at_now == Some(true)
    {
        return Place::Moved(now);
    }
    // exFAT and some shares still report `nlink == 1` on a deleted file; if
    // neither `path` nor `current_path` holds this inode (including when
    // replaced or when a parent is now a non-directory), it is gone.
    if nlink == 0 || at_now == Some(false) {
        return Place::Gone;
    }
    Place::Here
}

fn is_same_file(file: &File, path: &Path) -> bool {
    let (Ok(open), Ok(there)) = (file.metadata(), path.symlink_metadata()) else {
        return false;
    };
    there.dev() == open.dev() && there.ino() == open.ino()
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn sync_parent(path: &Path) {
    if let Ok(dir) = super::platform::open_directory(parent_dir(path)) {
        let _ = dir.sync_all();
    }
}

/// The path the system has for an open file.
#[cfg(target_vendor = "apple")]
fn open_path(file: &File) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut path = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes a NUL-terminated path of at most PATH_MAX bytes.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) } != 0 {
        return None;
    }
    path.truncate(path.iter().position(|b| *b == 0)?);
    Some(std::ffi::OsString::from_vec(path).into())
}

#[cfg(not(target_vendor = "apple"))]
fn open_path(file: &File) -> Option<PathBuf> {
    // A deleted file's ends in " (deleted)", where nothing is.
    fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()
}

/// `name (2).mov` for the second try at `name.mov`.
fn numbered(path: &Path, n: u32) -> PathBuf {
    if n == 1 {
        return path.to_path_buf();
    }
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(format!(" ({n})"));
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    path.with_file_name(name)
}

/// Only these reflink errors mean the filesystem cannot clone; real failures
/// such as `ENOSPC`, `EDQUOT`, `EACCES`, `EROFS`, or `EEXIST` must propagate.
#[cfg(any(target_vendor = "apple", target_os = "linux"))]
fn clone_unsupported(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| {
        [libc::ENOTSUP, libc::EOPNOTSUPP, libc::EXDEV, libc::EINVAL].contains(&code)
    })
}

/// Reopen a cloned leaf relative to its pinned parent with
/// `O_NOFOLLOW | O_NONBLOCK`, rejecting non-regular files and hard links.
#[cfg(any(target_vendor = "apple", test))]
fn reopen_clone(dir: &File, leaf: &std::ffi::OsStr) -> io::Result<File> {
    super::platform::open_child(dir, leaf, super::OpenMode::Repair)
}

/// A new file at `path`, never one that is there already, and whether it has
/// everything `from` has.
#[cfg(target_vendor = "apple")]
fn clone(from: &File, path: &Path, mode: u32) -> io::Result<(File, bool)> {
    use std::os::unix::ffi::OsStrExt;
    let Some(leaf) = path.file_name() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "recording path has no file name",
        ));
    };
    let dir = super::platform::open_directory(parent_dir(path))?;
    let name = std::ffi::CString::new(leaf.as_bytes())?;
    // SAFETY: `from` and `dir` are live descriptors and `name` is NUL-terminated.
    if unsafe { libc::fclonefileat(from.as_raw_fd(), dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        let error = io::Error::last_os_error();
        if !clone_unsupported(&error) {
            return Err(error);
        }
        // This file system can't reflink; fall back to a copy.
        return Ok((create(path, mode)?, false));
    }
    Ok((reopen_clone(&dir, leaf)?, true))
}

#[cfg(target_os = "linux")]
fn clone(from: &File, path: &Path, mode: u32) -> io::Result<(File, bool)> {
    let file = create(path, mode)?;
    // SAFETY: both descriptors are live; FICLONE takes the source's.
    if unsafe { libc::ioctl(file.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) } == 0 {
        return Ok((file, true));
    }
    let error = io::Error::last_os_error();
    if clone_unsupported(&error) {
        return Ok((file, false));
    }
    if is_same_file(&file, path) {
        let _ = fs::remove_file(path);
    }
    Err(error)
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
fn clone(_from: &File, path: &Path, mode: u32) -> io::Result<(File, bool)> {
    Ok((create(path, mode)?, false))
}

fn source_mode(meta: &fs::Metadata) -> u32 {
    let bits = meta.mode() & 0o777;
    if bits == 0 { DEFAULT_MODE } else { bits }
}

fn lock_copy(file: &File, path: &Path) -> io::Result<()> {
    // As the original was held: nobody repairs a file being written. Some
    // network shares have no locks, so only a lock held by another writer fails.
    match file.try_lock() {
        Ok(()) | Err(fs::TryLockError::Error(_)) => Ok(()),
        Err(fs::TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("{} is already locked by another writer", path.display()),
        )),
    }
}

fn create(path: &Path, mode: u32) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

/// Bytes available to an unprivileged writer on the volume holding `file`.
#[cfg(target_vendor = "apple")]
fn free_bytes(file: &File) -> io::Result<u64> {
    // macOS `statvfs` narrows `f_bavail` to 32-bit `fsblkcnt_t` (16 TiB at
    // 4 KiB blocks); `fstatfs` preserves the full 64-bit block count.
    let mut stats = std::mem::MaybeUninit::<libc::statfs>::uninit();
    loop {
        // SAFETY: `file` is live and `stats` has space for one `statfs`.
        if unsafe { libc::fstatfs(file.as_raw_fd(), stats.as_mut_ptr()) } == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    // SAFETY: `fstatfs` returned 0, initializing `stats`.
    let stats = unsafe { stats.assume_init() };
    Ok(stats.f_bavail.saturating_mul(u64::from(stats.f_bsize)))
}

/// Bytes available to an unprivileged writer on the volume holding `file`.
#[cfg(not(target_vendor = "apple"))]
#[allow(clippy::useless_conversion)]
fn free_bytes(file: &File) -> io::Result<u64> {
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    loop {
        // SAFETY: `file` is live and `stats` has space for one `statvfs`.
        if unsafe { libc::fstatvfs(file.as_raw_fd(), stats.as_mut_ptr()) } == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    // SAFETY: `fstatvfs` returned 0, initializing `stats`.
    let stats = unsafe { stats.assume_init() };
    let frsize = u64::from(stats.f_frsize);
    let block = if frsize > 0 {
        frsize
    } else {
        u64::from(stats.f_bsize)
    };
    Ok(u64::from(stats.f_bavail).saturating_mul(block))
}

fn check_space(free: u64, need: u64) -> io::Result<()> {
    let Some(required) = need.checked_add(COPY_HEADROOM) else {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "not enough free disk space to copy it back",
        ));
    };
    if free < required {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            format!(
                "not enough free disk space to copy it back ({free} bytes free, need {required})"
            ),
        ));
    }
    Ok(())
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "copy cancelled")
}

fn read_at_retry(
    buf: &mut [u8],
    offset: u64,
    cancel: &AtomicBool,
    mut read_at: impl FnMut(&mut [u8], u64) -> io::Result<usize>,
) -> io::Result<usize> {
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        match read_at(buf, offset) {
            Ok(n) => return Ok(n),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

fn copy_range(from: &File, to: &File, start: u64, end: u64, cancel: &AtomicBool) -> io::Result<()> {
    copy_range_with(
        to,
        start,
        end,
        cancel,
        || free_bytes(to),
        |buf, at| from.read_at(buf, at),
    )
}

fn copy_range_with(
    to: &File,
    start: u64,
    end: u64,
    cancel: &AtomicBool,
    mut available: impl FnMut() -> io::Result<u64>,
    mut read_at: impl FnMut(&mut [u8], u64) -> io::Result<usize>,
) -> io::Result<()> {
    if start >= end {
        return Ok(());
    }
    if cancel.load(Ordering::Acquire) {
        return Err(cancelled());
    }
    check_space(available()?, end - start)?;
    let mut buffer = vec![0; (end - start).min(1 << 20) as usize];
    let mut at = start;
    let mut since_check = 0u64;
    while at < end {
        if cancel.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        if since_check >= SPACE_CHECK_EVERY {
            check_space(available()?, end - at)?;
            since_check = 0;
        }
        let want = (end - at).min(buffer.len() as u64) as usize;
        let read = read_at_retry(&mut buffer[..want], at, cancel, &mut read_at)?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if cancel.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        to.write_all_at(&buffer[..read], at)?;
        let read = read as u64;
        at += read;
        since_check += read;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let name = format!("isocast-kept-{name}-{}", std::process::id());
            let folder = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&folder);
            fs::create_dir_all(folder.join("show/take")).unwrap();
            Self(folder.canonicalize().unwrap())
        }

        fn media(&self) -> PathBuf {
            self.0.join("show/take/program.mov")
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Check until the file is back, writing on in between.
    fn until_back(keeper: &mut Keeper, file: &mut File, wrote: &mut Vec<u8>) -> PathBuf {
        for _ in 0..500 {
            if let Some(back) = keeper.check(file).and_then(|kept| kept.back) {
                return back;
            }
            file.write_all(b"while copying").unwrap();
            wrote.extend_from_slice(b"while copying");
            thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("it never came back");
    }

    #[test]
    fn a_deleted_recording_is_put_back_whole_and_goes_on() {
        let folder = Folder::new("deleted");
        let path = folder.media();
        let mut file = create(&path, DEFAULT_MODE).unwrap();
        let mut wrote = vec![7; 3 << 20];
        file.write_all(&wrote).unwrap();
        let mut keeper = Keeper::new(&path);
        assert_eq!(keeper.check(&mut file), None);

        fs::remove_dir_all(folder.0.join("show")).unwrap();
        assert_eq!(until_back(&mut keeper, &mut file, &mut wrote), path);
        file.write_all(b"more").unwrap();
        wrote.extend_from_slice(b"more");
        assert_eq!(keeper.check(&mut file), None);
        assert!(fs::read(&path).unwrap() == wrote);

        // Again, just before it is finished.
        fs::remove_file(&path).unwrap();
        let kept = keeper.settle(&mut file).unwrap().unwrap();
        assert_eq!(kept.back.as_deref(), Some(&*path));
        assert!(fs::read(&path).unwrap() == wrote);
    }

    #[test]
    fn what_someone_put_in_its_place_is_left_alone() {
        let folder = Folder::new("taken");
        let path = folder.media();
        let mut file = create(&path, DEFAULT_MODE).unwrap();
        file.write_all(b"recorded").unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"theirs").unwrap();
        let mut keeper = Keeper::new(&path);
        let kept = keeper.settle(&mut file).unwrap().unwrap();
        let back = kept.back.unwrap();
        assert_eq!(back, path.with_file_name("program (2).mov"));
        assert_eq!(fs::read(&back).unwrap(), b"recorded");
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
    }

    #[test]
    fn a_moved_recording_stays_where_it_was_moved_to() {
        let folder = Folder::new("moved");
        let path = folder.media();
        let mut file = create(&path, DEFAULT_MODE).unwrap();
        let mut keeper = Keeper::new(&path);
        fs::rename(folder.0.join("show"), folder.0.join("elsewhere")).unwrap();
        let to = folder.0.join("elsewhere/take/program.mov");
        let kept = keeper.check(&mut file).unwrap();
        assert!(kept.message.contains(&to.display().to_string()));
        assert_eq!(kept.back, None);
        assert_eq!(keeper.check(&mut file), None);
        file.write_all(b"recorded").unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"recorded");
        assert!(!path.exists());
    }

    #[test]
    fn a_folder_that_cant_be_made_again_is_said_once() {
        let folder = Folder::new("blocked");
        let path = folder.media();
        let mut file = create(&path, DEFAULT_MODE).unwrap();
        fs::remove_dir_all(folder.0.join("show")).unwrap();
        fs::write(folder.0.join("show"), b"a file now").unwrap();
        let mut keeper = Keeper::new(&path);
        let kept = keeper.check(&mut file).unwrap();
        assert!(kept.message.contains("can’t be put back"), "{kept:?}");
        assert_eq!(keeper.check(&mut file), None);
        assert!(keeper.settle(&mut file).is_err());
        fs::remove_file(folder.0.join("show")).unwrap();
        file.write_all(b"recorded").unwrap();
        keeper.settle(&mut file).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"recorded");
    }

    #[cfg(any(target_vendor = "apple", target_os = "linux"))]
    #[test]
    fn clone_falls_back_only_on_unsupported_errors() {
        for code in [libc::ENOTSUP, libc::EOPNOTSUPP, libc::EXDEV, libc::EINVAL] {
            assert!(clone_unsupported(&io::Error::from_raw_os_error(code)));
        }
        for code in [
            libc::ENOSPC,
            libc::EDQUOT,
            libc::EACCES,
            libc::EROFS,
            libc::EEXIST,
            libc::EIO,
        ] {
            assert!(!clone_unsupported(&io::Error::from_raw_os_error(code)));
        }
    }

    #[test]
    fn failed_restore_backs_off_exponentially_and_resets_on_recovery() {
        let folder = Folder::new("backoff");
        let path = folder.media();
        let mut file = create(&path, DEFAULT_MODE).unwrap();
        let show = folder.0.join("show");
        fs::remove_dir_all(&show).unwrap();
        fs::write(&show, b"blocker").unwrap();
        let mut keeper = Keeper::new(&path);
        let mut now = Instant::now();

        assert!(keeper.check_at(&mut file, now).is_some());
        assert_eq!(keeper.backoff, Duration::from_secs(5));

        // Even once unblocked, `check_at` waits out the backoff window.
        fs::remove_file(&show).unwrap();
        assert_eq!(
            keeper.check_at(&mut file, now + Duration::from_secs(4)),
            None
        );
        assert!(!path.exists());

        fs::write(&show, b"blocker").unwrap();
        for expected in [10, 20, 40, 60, 60] {
            now += keeper.backoff;
            assert_eq!(keeper.check_at(&mut file, now), None);
            assert_eq!(keeper.backoff, Duration::from_secs(expected));
        }

        fs::remove_file(&show).unwrap();
        now += keeper.backoff;
        let kept = keeper.check_at(&mut file, now).unwrap();
        assert_eq!(kept.back.as_deref(), Some(path.as_path()));
        assert_eq!(keeper.backoff, Duration::ZERO);
        assert_eq!(keeper.retry_at, None);
    }

    #[test]
    fn dropping_copy_cancels_joins_and_removes_only_its_own_file() {
        let folder = Folder::new("drop-cancel");
        let path = folder.media();
        let file = create(&path, DEFAULT_MODE).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let copying = {
            let cancel = cancel.clone();
            let stopped = stopped.clone();
            thread::spawn(move || {
                while !cancel.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(2));
                }
                stopped.store(true, Ordering::Release);
                Err(cancelled())
            })
        };
        let copy = Copy {
            path: path.clone(),
            file: Some(file),
            copied: 0,
            synced: false,
            cancel: cancel.clone(),
            copying: Some(copying),
        };
        drop(copy);
        assert!(cancel.load(Ordering::Acquire));
        assert!(stopped.load(Ordering::Acquire));
        assert!(!path.exists());

        // A replacement file at `path` is never unlinked on drop.
        let file = create(&path, DEFAULT_MODE).unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"theirs").unwrap();
        drop(Copy {
            path: path.clone(),
            file: Some(file),
            copied: 0,
            synced: false,
            cancel: Arc::new(AtomicBool::new(false)),
            copying: None,
        });
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
    }

    #[test]
    fn copy_deleted_mid_copy_is_never_swapped_in() {
        let folder = Folder::new("redelete");
        let path = folder.media();
        let mut file = create(&path, DEFAULT_MODE).unwrap();
        file.write_all(b"recorded").unwrap();
        let orig_ino = file.metadata().unwrap().ino();
        fs::remove_file(&path).unwrap();
        let mut keeper = Keeper::new(&path);

        let stage_copy = |p: &Path| Copy {
            path: p.to_path_buf(),
            file: Some(create(p, DEFAULT_MODE).unwrap()),
            copied: 0,
            synced: false,
            cancel: Arc::new(AtomicBool::new(false)),
            copying: None,
        };

        // `check()` refuses to swap in an unlinked copy.
        keeper.copy = Some(stage_copy(&path));
        fs::remove_file(&path).unwrap();
        let kept = keeper.check(&mut file).unwrap();
        assert_eq!(kept.back, None);
        assert_eq!(file.metadata().unwrap().ino(), orig_ino);

        // `settle()` retries once when the staged copy was replaced mid-copy,
        // leaving the replacement alone and restoring beside it.
        keeper.copy = Some(stage_copy(&path));
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"theirs").unwrap();
        let kept = keeper.settle(&mut file).unwrap().unwrap();
        let back = kept.back.unwrap();
        assert_eq!(back, path.with_file_name("program (2).mov"));
        assert!(is_same_file(&file, &back));
        assert_eq!(fs::read(&back).unwrap(), b"recorded");
        assert_eq!(fs::read(&path).unwrap(), b"theirs");

        // When the retry also fails, `settle()` returns `Err` without swapping.
        let cur_ino = file.metadata().unwrap().ino();
        fs::remove_file(&back).unwrap();
        keeper.copy = Some(stage_copy(&back));
        let show = folder.0.join("show");
        fs::remove_dir_all(&show).unwrap();
        fs::write(&show, b"blocker").unwrap();
        assert!(keeper.settle(&mut file).is_err());
        assert_eq!(file.metadata().unwrap().ino(), cur_ino);
    }

    #[test]
    fn copy_range_checks_space_retries_eintr_and_cancels() {
        let folder = Folder::new("copy-range");
        let path = folder.media();
        let to = create(&path, DEFAULT_MODE).unwrap();
        let cancel = AtomicBool::new(false);

        assert!(free_bytes(&to).unwrap() > 0);

        // Refused before writing when free space is below `len + COPY_HEADROOM`.
        let err = copy_range_with(
            &to,
            0,
            1024,
            &cancel,
            || Ok(COPY_HEADROOM + 1023),
            |_, _| panic!("must not read when disk lacks headroom"),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(to.metadata().unwrap().len(), 0);

        // `Copy::start` also refuses before spawning a thread.
        let src_path = path.with_file_name("src.mov");
        let src = create(&src_path, DEFAULT_MODE).unwrap();
        let dst_path = path.with_file_name("dst.mov");
        let mut copy = Copy {
            path: dst_path.clone(),
            file: Some(create(&dst_path, DEFAULT_MODE).unwrap()),
            copied: 0,
            synced: false,
            cancel: Arc::new(AtomicBool::new(false)),
            copying: None,
        };
        assert_eq!(
            copy.start(&src, u64::MAX).unwrap_err().kind(),
            io::ErrorKind::StorageFull
        );
        assert!(copy.copying.is_none());
        drop(copy);
        assert!(!dst_path.exists());

        // Retries `EINTR` from `read_at`.
        let mut interrupts = 2;
        copy_range_with(
            &to,
            0,
            5,
            &cancel,
            || Ok(COPY_HEADROOM + 1024),
            |buf, at| {
                if interrupts > 0 {
                    interrupts -= 1;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let data = &b"hello"[at as usize..];
                let n = buf.len().min(data.len());
                buf[..n].copy_from_slice(&data[..n]);
                Ok(n)
            },
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"hello");

        // Stops mid-copy if free space drops below remaining + headroom.
        to.set_len(0).unwrap();
        let total = SPACE_CHECK_EVERY + (1 << 20);
        let mut checks = 0;
        let err = copy_range_with(
            &to,
            0,
            total,
            &cancel,
            || {
                checks += 1;
                Ok(if checks == 1 {
                    total + COPY_HEADROOM
                } else {
                    COPY_HEADROOM
                })
            },
            |buf, _| {
                buf.fill(0x5a);
                Ok(buf.len())
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(to.metadata().unwrap().len(), SPACE_CHECK_EVERY);

        // Stops before writing once `cancel` is set.
        to.set_len(0).unwrap();
        let err = copy_range_with(
            &to,
            0,
            8,
            &cancel,
            || Ok(COPY_HEADROOM + 1024),
            |buf, _| {
                cancel.store(true, Ordering::Release);
                buf.fill(1);
                Ok(buf.len())
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert_eq!(to.metadata().unwrap().len(), 0);
    }

    #[test]
    fn place_detects_gone_with_nlink_one_when_replaced_or_not_a_dir() {
        let folder = Folder::new("place-nlink");
        let path = folder.media();
        let file = create(&path, DEFAULT_MODE).unwrap();
        let meta = file.metadata().unwrap();
        let id = (meta.dev(), meta.ino());

        let moved = path.with_file_name("moved.mov");
        fs::rename(&path, &moved).unwrap();
        assert_eq!(
            place_with(id, 1, &path, || Some(moved.clone())),
            Place::Moved(moved.clone())
        );

        // Replaced path while `nlink` stays 1 (exFAT/SMB).
        fs::remove_file(&moved).unwrap();
        fs::write(&path, b"replacement").unwrap();
        assert_eq!(place_with(id, 1, &path, || Some(path.clone())), Place::Gone);

        // Parent replaced with a regular file (`NotADirectory`) while `nlink == 1`.
        let show = folder.0.join("show");
        fs::remove_dir_all(&show).unwrap();
        fs::write(&show, b"not a dir").unwrap();
        assert_eq!(place_with(id, 1, &path, || Some(path.clone())), Place::Gone);

        // Unknown `open_path`: only `nlink == 0` proves deletion.
        assert_eq!(place_with(id, 1, &path, || None), Place::Here);
        assert_eq!(place_with(id, 0, &path, || None), Place::Gone);
    }

    #[test]
    fn preserves_mode_rejects_locked_and_non_regular_reopen() {
        use std::ffi::{CString, OsStr};
        use std::os::unix::ffi::OsStrExt;

        let folder = Folder::new("mode-lock");
        let path = folder.media();
        let mut file = create(&path, 0o600).unwrap();
        file.write_all(b"secret").unwrap();
        let meta = file.metadata().unwrap();
        assert_eq!(source_mode(&meta), 0o600);

        let copied_path = path.with_file_name("created.mov");
        let copied = create(&copied_path, source_mode(&meta)).unwrap();
        assert_eq!(copied.metadata().unwrap().mode() & 0o777, 0o600);

        fs::remove_file(&path).unwrap();
        let mut keeper = Keeper::new(&path);
        keeper.settle(&mut file).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);

        // `lock_copy` rejects `WouldBlock` when another descriptor holds the lock.
        let other = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert_eq!(
            lock_copy(&other, &path).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        // `reopen_clone` rejects a FIFO (without blocking) and a hard link.
        let take = path.parent().unwrap();
        let dir = super::super::platform::open_directory(take).unwrap();
        let fifo = take.join("pipe");
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo_c` is a valid NUL-terminated path in our temp folder.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        assert_eq!(
            reopen_clone(&dir, OsStr::new("pipe")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let linked = take.join("linked.mov");
        fs::hard_link(&copied_path, &linked).unwrap();
        assert_eq!(
            reopen_clone(&dir, OsStr::new("linked.mov"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
