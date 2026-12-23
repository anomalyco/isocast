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
use std::thread::{self, JoinHandle};

/// What a copy may lack when the writer waits for the rest of it.
const CATCH_UP: u64 = 16 << 20;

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
}

#[derive(Debug)]
struct Copy {
    path: PathBuf,
    file: File,
    /// How much of the original it has once `copying` is done.
    copied: u64,
    copying: Option<JoinHandle<io::Result<()>>>,
}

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
        }
    }

    /// Look for the file, and swap `file` for one that has a place again if
    /// it was deleted. Says each thing once, and never waits for a copy.
    pub fn check(&mut self, file: &mut File) -> Option<Kept> {
        match self.step(file, false) {
            Ok(kept) => kept,
            Err(error) => {
                // Tried again next time: the disk may have room by then.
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

    fn step(&mut self, file: &mut File, wait: bool) -> io::Result<Option<Kept>> {
        if self.copy.is_none() {
            match place(file, &self.path) {
                Place::Here => {
                    self.moved = None;
                    return Ok(None);
                }
                Place::Moved(to) => {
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
                        "{} was deleted while recording. The recording goes on, and what it has \
                         so far is being put back",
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
        let caught_up = copy.catch_up(file, wait);
        if !matches!(caught_up, Ok(true)) {
            match caught_up {
                Ok(_) => self.copy = Some(copy),
                Err(error) => {
                    copy.discard();
                    return Err(error);
                }
            }
            return Ok(None);
        }
        let name = self.name();
        *file = copy.file;
        self.path.clone_from(&copy.path);
        self.moved = None;
        self.refused = false;
        Ok(Some(Kept {
            message: format!(
                "{name} was deleted while recording. It is back with everything recorded so far, \
                 and the recording goes on in {}",
                copy.path.display()
            ),
            back: Some(copy.path),
        }))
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
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        let len = from.metadata()?.len();
        let mut n = 1;
        let (path, file, cloned) = loop {
            let path = numbered(path, n);
            match clone(from, &path) {
                Ok((file, cloned)) => break (path, file, cloned),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists && n < 100 => n += 1,
                Err(error) => return Err(error),
            }
        };
        // As the original was held: nobody repairs a file being written. Some
        // network shares have no locks.
        let _ = file.try_lock();
        let mut copy = Self {
            path,
            file,
            copied: 0,
            copying: None,
        };
        if cloned {
            copy.copied = copy.file.metadata()?.len();
        } else if let Err(error) = copy.start(from, len) {
            copy.discard();
            return Err(error);
        }
        Ok(copy)
    }

    fn start(&mut self, from: &File, end: u64) -> io::Result<()> {
        let (from, to, start) = (from.try_clone()?, self.file.try_clone()?, self.copied);
        self.copying = Some(
            thread::Builder::new()
                .name("putting a recording back".into())
                .spawn(move || copy_range(&from, &to, start, end))?,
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
        }
        let len = from.metadata()?.len();
        if !wait && len.saturating_sub(self.copied) > CATCH_UP {
            self.start(from, len)?;
            return Ok(false);
        }
        copy_range(from, &self.file, self.copied, len)?;
        self.file.seek(SeekFrom::End(0))?;
        Ok(true)
    }

    /// Remove an unfinished copy, if its path is still its own.
    fn discard(self) {
        if matches!(place(&self.file, &self.path), Place::Here) {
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
    // Whether the file is there; `None` if that can't be told.
    let at = |path: &Path| match path.symlink_metadata() {
        Ok(there) => Some(there.dev() == open.dev() && there.ino() == open.ino()),
        Err(error) => matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        )
        .then_some(false),
    };
    if at(path) != Some(false) {
        return Place::Here;
    }
    let now = open_path(file);
    if let Some(now) = &now
        && at(now) == Some(true)
    {
        return Place::Moved(now.clone());
    }
    // exFAT and some shares still count a link on a deleted file.
    let nowhere = |path: &Path| {
        path.symlink_metadata()
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    };
    if open.nlink() == 0 || nowhere(path) && now.as_deref().is_some_and(nowhere) {
        return Place::Gone;
    }
    Place::Here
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

/// A new file at `path`, never one that is there already, and whether it has
/// everything `from` has.
#[cfg(target_vendor = "apple")]
fn clone(from: &File, path: &Path) -> io::Result<(File, bool)> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: a live descriptor and a NUL-terminated path.
    let cloned =
        unsafe { libc::fclonefileat(from.as_raw_fd(), libc::AT_FDCWD, name.as_ptr(), 0) } == 0;
    if !cloned {
        // This file system can't.
        return Ok((create(path)?, false));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    Ok((file, true))
}

#[cfg(target_os = "linux")]
fn clone(from: &File, path: &Path) -> io::Result<(File, bool)> {
    let file = create(path)?;
    // SAFETY: both descriptors are live; FICLONE takes the source's.
    let cloned = unsafe { libc::ioctl(file.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) } == 0;
    Ok((file, cloned))
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
fn clone(_from: &File, path: &Path) -> io::Result<(File, bool)> {
    Ok((create(path)?, false))
}

fn create(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

fn copy_range(from: &File, to: &File, start: u64, end: u64) -> io::Result<()> {
    let mut buffer = vec![0; 1 << 20];
    let mut at = start;
    while at < end {
        let want = buffer.len().min((end - at) as usize);
        let read = from.read_at(&mut buffer[..want], at)?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        to.write_all_at(&buffer[..read], at)?;
        at += read as u64;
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
        let mut file = create(&path).unwrap();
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
        let mut file = create(&path).unwrap();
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
        let mut file = create(&path).unwrap();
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
        let mut file = create(&path).unwrap();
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
}
