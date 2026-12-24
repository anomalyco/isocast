//! Secrets live in the desktop keyring through the Secret Service (GNOME
//! Keyring, KWallet, KeePassXC) when one answers on the session bus, as items
//! with the attributes `application`, `service` and `account`. Without one
//! (headless machines, CI, VMs), or with `ISOCAST_SECRET_STORE=file`, they
//! are plaintext 0600 files in an owner-only XDG directory, which processes
//! running as this user can read.
//! A file is always newer than the keyring's item: a keyring write deletes
//! it, so reads take the file first. A secret deleted while the keyring is
//! away leaves an empty file, which hides the keyring's older item until a
//! keyring write or delete removes it. Reading a file once the keyring
//! answers moves its value, or its delete, into the keyring. Isocast never starts the keyring's
//! unlock or confirmation prompts: a locked keyring is an error.

use std::collections::{HashMap, VecDeque};
use std::ffi::{CString, OsString};
use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use zbus::Connection;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

const MAX_SECRET: u64 = 64 * 1024;
/// A writer's temporary file lives for milliseconds; one this old whose
/// process has exited was abandoned by a crash.
const STALE_TEMP: Duration = Duration::from_secs(10 * 60);
/// Bounds the directory scan and removals per write.
const CLEANUP_SCAN: usize = 256;
const CLEANUP_REMOVE: usize = 16;
const WRITE_LOCK_WAIT: Duration = Duration::from_secs(2);

fn root() -> Result<PathBuf> {
    let config = match std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(std::env::var_os("HOME").context("secret store: HOME is not set")?)
            .join(".config"),
    };
    ensure!(
        config.is_absolute(),
        "secret store: XDG_CONFIG_HOME must be absolute"
    );
    Ok(config.join("isocast/credentials"))
}

fn open_directory(path: &Path) -> Result<Option<File>> {
    let dir = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(dir) => dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "secret store: cannot open {} as a directory (symlinks are refused); move it \
                     aside and run the command again to recreate it as a private 0700 directory",
                    path.display()
                )
            });
        }
    };
    check_owner(&dir, path, true)?;
    Ok(Some(dir))
}

fn directory(path: &Path) -> Result<File> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| {
            format!(
                "secret store: cannot create {}; make its parent writable by you, or set \
                 XDG_CONFIG_HOME to a directory you own",
                path.display()
            )
        })?;
    open_directory(path)?.with_context(|| {
        format!(
            "secret store: {} disappeared after creation",
            path.display()
        )
    })
}

fn command_path(path: &Path) -> String {
    let quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
    // The CLI redacts the literal home directory to ~. A quoted '~' would
    // not expand in a shell, so use a quoted variable for home-relative fixes.
    if let Some(home) = std::env::var_os("HOME")
        && let Ok(relative) = path.strip_prefix(home)
    {
        return if relative.as_os_str().is_empty() {
            "\"$HOME\"".into()
        } else {
            format!("\"$HOME\"/{}", quote(relative))
        };
    }
    quote(path)
}

fn check_owner(file: &File, path: &Path, dir: bool) -> Result<Metadata> {
    let meta = file
        .metadata()
        .with_context(|| format!("secret store: cannot inspect {}", path.display()))?;
    // SAFETY: geteuid reads the process effective user id.
    let uid = unsafe { libc::geteuid() };
    let quoted = command_path(path);
    let path = path.display();
    ensure!(
        meta.uid() == uid,
        "secret store: {path} is owned by uid {}, not the current user (uid {uid}); run \
         `sudo chown {uid} {quoted}` or remove it",
        meta.uid()
    );
    ensure!(
        if dir {
            meta.is_dir()
        } else {
            meta.is_file() && meta.nlink() == 1
        },
        "secret store: {path} must be {}",
        if dir {
            "a private directory; move it aside and run the command again"
        } else {
            "a regular file with no other hard links; remove it and store the secret again"
        }
    );
    ensure!(
        meta.mode() & 0o077 == 0,
        "secret store: {path} has mode {:04o} but must be owner-only; run `chmod {} {quoted}`",
        meta.mode() & 0o7777,
        if dir { "700" } else { "600" }
    );
    Ok(meta)
}

fn key(service: &str, account: &str) -> CString {
    let mut hash = Sha256::new();
    hash.update((service.len() as u64).to_be_bytes());
    hash.update(service.as_bytes());
    hash.update(account.as_bytes());
    CString::new(format!("{:x}", hash.finalize())).expect("hex contains no NUL")
}

fn open(dir: &File, name: &CString, flags: i32) -> std::io::Result<File> {
    // SAFETY: dir and name are live, flags never request an unnamed file;
    // the mode is supplied for O_CREAT. Returned fd is owned exactly once.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0o600,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: openat returned a new owned file descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn entry(root: &Path, name: &CString) -> PathBuf {
    root.join(name.to_str().expect("names are ASCII"))
}

fn open_entry(
    dir: &File,
    root: &Path,
    name: &CString,
) -> Result<Option<(File, PathBuf, Metadata)>> {
    let path = entry(root, name);
    let file = match open(dir, name, libc::O_RDONLY) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "secret store: cannot open {} (symlinks are refused); remove it and store \
                     the secret again",
                    path.display()
                )
            });
        }
    };
    let meta = check_owner(&file, &path, false)?;
    ensure!(
        meta.len() <= MAX_SECRET,
        "secret store: {} exceeds 64 KiB; remove it and store the secret again",
        path.display()
    );
    Ok(Some((file, path, meta)))
}

fn get(dir: &File, root: &Path, name: &CString) -> Result<Option<String>> {
    let Some((file, path, _)) = open_entry(dir, root, name)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    if let Err(error) = file.take(MAX_SECRET + 1).read_to_end(&mut bytes) {
        crate::wipe(&mut bytes);
        return Err(error).with_context(|| {
            format!(
                "secret store: cannot read {} as text; remove it and store the secret again",
                path.display()
            )
        });
    }
    if bytes.len() as u64 > MAX_SECRET {
        crate::wipe(&mut bytes);
        bail!(
            "secret store: {} exceeds 64 KiB; remove it and store the secret again",
            path.display()
        );
    }
    String::from_utf8(bytes).map(Some).map_err(|error| {
        let utf8 = error.utf8_error();
        let mut raw = error.into_bytes();
        crate::wipe(&mut raw);
        anyhow::Error::new(utf8).context(format!(
            "secret store: cannot read {} as text; remove it and store the secret again",
            path.display()
        ))
    })
}

/// The pid in a `.write-<pid>-<serial>` name `set` creates, or None for any
/// other name.
fn temp_pid(name: &str) -> Option<libc::pid_t> {
    let (pid, serial) = name.strip_prefix(".write-")?.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(pid) || !digits(serial) {
        return None;
    }
    let parsed = pid.parse::<libc::pid_t>().ok().filter(|pid| *pid > 0)?;
    let number = serial.parse::<u64>().ok()?;
    (parsed.to_string() == pid && number.to_string() == serial).then_some(parsed)
}

fn process_alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    found || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Removes temporary files that crashed writers left behind. A candidate
/// must have exactly `set`'s name, be a regular single-link file owned by
/// this user (never a symlink, which is not followed), be older than
/// [`STALE_TEMP`], and its writer process must be gone, so an active write
/// is never touched. The caller holds the directory write lock, serializing
/// cleanup with every Isocast writer. Best effort and bounded.
fn cleanup(dir: &File) -> usize {
    let Ok(entries) = std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())) else {
        return 0;
    };
    // SAFETY: geteuid reads the process effective user id.
    let uid = unsafe { libc::geteuid() };
    let own = std::process::id() as libc::pid_t;
    let mut removed = 0;
    for item in entries.take(CLEANUP_SCAN).flatten() {
        if removed == CLEANUP_REMOVE {
            break;
        }
        let name = item.file_name();
        let Some(pid) = name.to_str().and_then(temp_pid) else {
            continue;
        };
        if pid == own || process_alive(pid) {
            continue;
        }
        let Ok(name) = CString::new(name.into_encoded_bytes()) else {
            continue;
        };
        // SAFETY: stat is plain old data; fstatat writes it on success.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: single component relative to the pinned directory; the
        // final component is never followed.
        if unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                name.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            continue;
        }
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(stat.st_mtime.max(0) as u64);
        let stale = SystemTime::now()
            .duration_since(modified)
            .is_ok_and(|age| age >= STALE_TEMP);
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG
            || stat.st_uid != uid
            || stat.st_nlink != 1
            || !stale
        {
            continue;
        }
        // SAFETY: single component in the pinned owner-only directory;
        // unlinkat removes a name and never follows a link.
        if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } == 0 {
            removed += 1;
        }
    }
    removed
}

struct Unlock<'a>(&'a File);

impl Drop for Unlock<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.0.unlock() {
            eprintln!("secret store: could not release write lock: {error}");
        }
    }
}

fn lock_dir<'a>(dir: &'a File, root: &Path) -> Result<Unlock<'a>> {
    let deadline = Instant::now() + WRITE_LOCK_WAIT;
    loop {
        match dir.try_lock() {
            Ok(()) => return Ok(Unlock(dir)),
            Err(error) => {
                let error: std::io::Error = error.into();
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                return Err(error).with_context(|| format!(
                    "secret store: cannot lock {}; retry after other writes finish, or set XDG_CONFIG_HOME to a local filesystem supporting advisory locks",
                    root.display()));
            }
        }
    }
}

fn set(dir: &File, root: &Path, name: &CString, value: &str) -> Result<()> {
    // A stale name must not be replaced by another writer between inspection
    // and unlink. The private directory lock is shared by cleanup, writes and
    // deletes.
    let _unlock = lock_dir(dir, root)?;
    ensure!(
        value.len() as u64 <= MAX_SECRET,
        "secret store: value for {} exceeds 64 KiB; store a smaller secret",
        entry(root, name).display()
    );
    cleanup(dir);
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    const MAX_TEMP_ATTEMPTS: usize = 64;
    let mut attempt = 0;
    let (temp, mut file) = loop {
        let candidate = CString::new(format!(
            ".write-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ))?;
        match open(
            dir,
            &candidate,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        ) {
            Ok(file) => break (candidate, file),
            // After PID reuse (e.g. a crashed container PID 1), a leftover
            // temp file with our own PID is skipped by `cleanup`; advance the
            // serial instead of failing with a misleading chmod hint.
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    && attempt + 1 < MAX_TEMP_ATTEMPTS =>
            {
                attempt += 1;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "secret store: cannot create a file in {}; run `chmod 700 {}`",
                        root.display(),
                        command_path(root)
                    )
                });
            }
        }
    };
    let result = (|| {
        file.write_all(value.as_bytes())?;
        file.sync_all()?;
        // SAFETY: both single-component names are relative to the same
        // pinned private directory. Rename replaces, never follows a link.
        if unsafe {
            libc::renameat(
                dir.as_raw_fd(),
                temp.as_ptr(),
                dir.as_raw_fd(),
                name.as_ptr(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error()).context("installing secret");
        }
        dir.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        // SAFETY: this is only our exclusive temporary name in the pinned directory.
        unsafe { libc::unlinkat(dir.as_raw_fd(), temp.as_ptr(), 0) };
    }
    result.with_context(|| format!("secret store: could not persist {}; check directory permissions and free disk space, then retry", entry(root, name).display()))
}

enum FileState {
    Present,
    Deleted,
    Nothing,
}

fn file_secret(service: &str, account: &str) -> Result<Option<String>> {
    let root = root()?;
    let Some(dir) = open_directory(&root)? else {
        return Ok(None);
    };
    get(&dir, &root, &key(service, account))
}

fn file_presence(service: &str, account: &str) -> Result<FileState> {
    let root = root()?;
    let Some(dir) = open_directory(&root)? else {
        return Ok(FileState::Nothing);
    };
    let Some((_, _, meta)) = open_entry(&dir, &root, &key(service, account))? else {
        return Ok(FileState::Nothing);
    };
    Ok(if meta.len() == 0 {
        FileState::Deleted
    } else {
        FileState::Present
    })
}

fn file_set(service: &str, account: &str, value: &str) -> Result<()> {
    let root = root()?;
    set(&directory(&root)?, &root, &key(service, account), value)
}

fn unlink_entry(dir: &File, root: &Path, name: &CString) -> Result<bool> {
    // SAFETY: single component beneath an owned directory; unlink never
    // follows a symlink and cannot delete a directory without AT_REMOVEDIR.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(error).with_context(|| {
            format!(
                "secret store: cannot remove {}; run `chmod 700 {}`",
                entry(root, name).display(),
                command_path(root)
            )
        });
    }
    dir.sync_all()?;
    Ok(true)
}

fn file_delete(service: &str, account: &str) -> Result<bool> {
    let root = root()?;
    let Some(dir) = open_directory(&root)? else {
        return Ok(false);
    };
    let _unlock = lock_dir(&dir, &root)?;
    unlink_entry(&dir, &root, &key(service, account))
}

const SECRETS: &str = "org.freedesktop.secrets";
const SERVICE: &str = "org.freedesktop.Secret.Service";
const COLLECTION: &str = "org.freedesktop.Secret.Collection";
const ITEM: &str = "org.freedesktop.Secret.Item";
/// Every Secret Service call fails after this long.
const KEYRING_CALL: Duration = Duration::from_secs(5);
/// After a time-out, calls fail at once for this long, so stream status,
/// which checks every destination's key, doesn't wait on each.
const KEYRING_BACKOFF: Duration = Duration::from_secs(60);
static TIMED_OUT_AT: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
const TIMED_OUT: &str = "keyring: the session bus or its Secret Service (org.freedesktop.secrets) \
                         did not answer within 5 seconds; restart the desktop keyring, or log out \
                         and in, and retry (Isocast asks it again 60 s after a time-out)";

/// Isocast never starts a Secret Service prompt: the daemon would wait on it
/// while holding its state lock, as the macOS build never lets the Keychain
/// ask either.
const LOCKED: &str = "keyring: the desktop keyring is locked, and Isocast never asks to unlock \
                      it; unlock it (log in to the desktop session, or unlock it in Passwords \
                      and Keys, KWallet or KeePassXC) and retry, or start Isocast with \
                      ISOCAST_SECRET_STORE=file to keep its secrets in files";

fn confirm(action: &str) -> String {
    format!(
        "keyring: the Secret Service wants a prompt to confirm this {action}, and Isocast never \
         shows one; turn that confirmation off in your keyring app and retry"
    )
}

fn timed_out_at() -> std::sync::MutexGuard<'static, Option<Instant>> {
    TIMED_OUT_AT
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

/// zbus reports a call past [`KEYRING_CALL`] as a `TimedOut` I/O error;
/// `Keyring::open` reports a slow connection as a bare one.
fn timed_out(error: &anyhow::Error) -> bool {
    let timed_out = |io: &std::io::Error| io.kind() == std::io::ErrorKind::TimedOut;
    error.chain().any(|cause| {
        matches!(cause.downcast_ref::<zbus::Error>(), Some(zbus::Error::InputOutput(io)) if timed_out(io))
            || cause.downcast_ref::<std::io::Error>().is_some_and(timed_out)
    })
}

/// Calls a Secret Service method and decodes its reply into the type the
/// caller binds it to.
macro_rules! call {
    ($keyring:expr, $path:expr, $interface:expr, $method:expr, $body:expr) => {
        async {
            $keyring
                .conn
                .call_method(Some(SECRETS), $path, Some($interface), $method, $body)
                .await?
                .body()
                .deserialize()
        }
        .await
        .with_context(|| format!("keyring: {}.{} failed", $interface, $method))
    };
}

fn no_path(path: &ObjectPath<'_>) -> bool {
    path.as_str() == "/"
}

fn wipe_string(value: &mut String) {
    // SAFETY: zero bytes are valid UTF-8, and `clear` resets length to 0.
    crate::wipe(unsafe { value.as_bytes_mut() });
    value.clear();
}

struct SecretString(String);

impl SecretString {
    fn into_string(mut self) -> String {
        std::mem::take(&mut self.0)
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        wipe_string(&mut self.0);
    }
}

fn service_absent(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<zbus::Error>(),
            Some(zbus::Error::MethodError(name, ..))
                if matches!(
                    name.as_str(),
                    "org.freedesktop.DBus.Error.ServiceUnknown"
                        | "org.freedesktop.DBus.Error.NameHasNoOwner"
                )
        )
    })
}

fn should_reset_connection(error: &anyhow::Error) -> bool {
    timed_out(error)
        || error.chain().any(|cause| {
            matches!(
                cause.downcast_ref::<zbus::Error>(),
                Some(zbus::Error::InputOutput(_) | zbus::Error::Connection(..))
            ) || matches!(
                cause.downcast_ref::<zbus::Error>(),
                Some(zbus::Error::MethodError(name, ..))
                    if name.as_str() == "org.freedesktop.Secret.Error.NoSession"
            )
        })
}

/// A Secret Service connection whose "plain" session is opened lazily only
/// when reading or writing a secret: presence checks and deletes skip
/// `OpenSession`. Secrets cross only the user's private session bus, which
/// same-user processes could read from the keyring anyway.
struct Keyring {
    conn: Connection,
    session: Option<OwnedObjectPath>,
}

impl Keyring {
    /// None when there is no session bus.
    async fn connect() -> Result<Option<Self>> {
        let connected = async {
            zbus::connection::Builder::session()?
                .method_timeout(KEYRING_CALL)
                .build()
                .await
        }
        .await;
        let conn = match connected {
            Ok(conn) => conn,
            Err(zbus::Error::Address(_)) => return Ok(None),
            Err(zbus::Error::Connection(io, _))
                if matches!(
                    io.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error).context("keyring: cannot connect to the session bus"),
        };
        Ok(Some(Self {
            conn,
            session: None,
        }))
    }

    async fn ensure_session(&mut self) -> Result<OwnedObjectPath> {
        if let Some(session) = &self.session {
            return Ok(session.clone());
        }
        let (_, session): (OwnedValue, OwnedObjectPath) = call!(
            self,
            "/org/freedesktop/secrets",
            SERVICE,
            "OpenSession",
            &("plain", Value::from(""))
        )?;
        self.session = Some(session.clone());
        Ok(session)
    }

    /// The unlocked items, then the locked ones.
    async fn search(
        &self,
        service: &str,
        account: &str,
    ) -> Result<(Vec<OwnedObjectPath>, Vec<OwnedObjectPath>)> {
        call!(
            self,
            "/org/freedesktop/secrets",
            SERVICE,
            "SearchItems",
            &attributes(service, account)
        )
    }

    async fn has(&self, service: &str, account: &str) -> Result<bool> {
        let (unlocked, locked) = self.search(service, account).await?;
        Ok(!unlocked.is_empty() || !locked.is_empty())
    }

    async fn read(&mut self, service: &str, account: &str) -> Result<Option<SecretString>> {
        let (unlocked, locked) = self.search(service, account).await?;
        let Some(item) = unlocked.into_iter().next() else {
            ensure!(locked.is_empty(), LOCKED);
            return Ok(None);
        };
        let session = self.ensure_session().await?;
        let (_, mut params, value, _): (OwnedObjectPath, Vec<u8>, Vec<u8>, String) =
            call!(self, item.as_str(), ITEM, "GetSecret", &(&session,))?;
        crate::wipe(&mut params);
        String::from_utf8(value)
            .map(|text| Some(SecretString(text)))
            .map_err(|error| {
                let utf8 = error.utf8_error();
                let mut raw = error.into_bytes();
                crate::wipe(&mut raw);
                anyhow::Error::new(utf8).context(format!(
                    "keyring: the item for {service} ({account}) is not text; delete it with \
                     `secret-tool clear application isocast service '{service}' account '{account}'` \
                     and store the secret again"
                ))
            })
    }

    /// The collection behind the `default` alias, else `login`.
    async fn collection(&self) -> Result<OwnedObjectPath> {
        for alias in ["default", "login"] {
            let path: OwnedObjectPath = call!(
                self,
                "/org/freedesktop/secrets",
                SERVICE,
                "ReadAlias",
                &alias
            )?;
            if !no_path(&path) {
                return Ok(path);
            }
        }
        bail!(
            "keyring: the Secret Service has no default keyring (no \"default\" or \"login\" \
             alias); create one in your keyring app (Passwords and Keys, KWallet, KeePassXC) \
             and retry, or start Isocast with ISOCAST_SECRET_STORE=file to keep its secrets in \
             files"
        )
    }

    async fn create(
        &self,
        collection: &ObjectPath<'_>,
        session: &OwnedObjectPath,
        service: &str,
        account: &str,
        value: &str,
    ) -> Result<()> {
        let label = format!("Isocast: {service} ({account})");
        let properties = HashMap::from([
            (
                "org.freedesktop.Secret.Item.Label",
                Value::from(label.as_str()),
            ),
            (
                "org.freedesktop.Secret.Item.Attributes",
                Value::from(attributes(service, account)),
            ),
        ]);
        let secret = (session, Vec::<u8>::new(), value.as_bytes(), "text/plain");
        let (_, prompt): (OwnedObjectPath, OwnedObjectPath) = call!(
            self,
            collection.as_str(),
            COLLECTION,
            "CreateItem",
            // true: replace an item with the same attributes.
            &(properties, secret, true)
        )?;
        ensure!(no_path(&prompt), confirm("write"));
        Ok(())
    }

    async fn store(&mut self, service: &str, account: &str, value: &str) -> Result<()> {
        let session = self.ensure_session().await?;
        let collection = self.collection().await?;
        let locked: OwnedValue = call!(
            self,
            collection.as_str(),
            "org.freedesktop.DBus.Properties",
            "Get",
            &(COLLECTION, "Locked")
        )?;
        ensure!(!bool::try_from(locked)?, LOCKED);
        self.create(&collection, &session, service, account, value)
            .await
    }

    async fn delete(&self, service: &str, account: &str) -> Result<bool> {
        let (unlocked, locked) = self.search(service, account).await?;
        ensure!(locked.is_empty(), LOCKED);
        for item in &unlocked {
            let prompt: OwnedObjectPath = call!(self, item.as_str(), ITEM, "Delete", &())?;
            ensure!(no_path(&prompt), confirm("delete"));
        }
        Ok(!unlocked.is_empty())
    }
}

fn attributes<'a>(service: &'a str, account: &'a str) -> HashMap<&'a str, &'a str> {
    HashMap::from([
        ("application", "isocast"),
        ("service", service),
        ("account", account),
    ])
}

/// How long the reusable D-Bus worker stays alive with no queued requests.
const KEYRING_IDLE: Duration = Duration::from_secs(5);
/// Upper bound on queued Secret Service requests.
const MAX_KEYRING_QUEUE: usize = 32;

enum KeyringOp {
    Has {
        service: String,
        account: String,
    },
    Read {
        service: String,
        account: String,
    },
    Store {
        service: String,
        account: String,
        value: SecretString,
    },
    Delete {
        service: String,
        account: String,
    },
}

enum KeyringReply {
    Bool(bool),
    Text(Option<SecretString>),
    Unit,
}

struct KeyringRequest {
    op: KeyringOp,
    bus_env: Option<OsString>,
    deadline: Instant,
    reply: mpsc::SyncSender<Result<Option<KeyringReply>>>,
}

struct WorkerState {
    running: bool,
    queue: VecDeque<KeyringRequest>,
}

static WORKER: (Mutex<WorkerState>, Condvar) = (
    Mutex::new(WorkerState {
        running: false,
        queue: VecDeque::new(),
    }),
    Condvar::new(),
);

fn lock_worker() -> MutexGuard<'static, WorkerState> {
    WORKER.0.lock().unwrap_or_else(|poison| poison.into_inner())
}

async fn dispatch_op(
    cached: &mut Option<(Option<OsString>, Keyring)>,
    bus_env: &Option<OsString>,
    op: &KeyringOp,
) -> Result<Option<KeyringReply>> {
    if cached.as_ref().is_some_and(|(addr, _)| addr != bus_env) {
        *cached = None;
    }
    if cached.is_none() {
        let Some(keyring) = Keyring::connect().await? else {
            return Ok(None);
        };
        *cached = Some((bus_env.clone(), keyring));
    }
    let (_, keyring) = cached.as_mut().expect("connected above");
    let reply = match op {
        KeyringOp::Has { service, account } => {
            KeyringReply::Bool(keyring.has(service, account).await?)
        }
        KeyringOp::Read { service, account } => {
            KeyringReply::Text(keyring.read(service, account).await?)
        }
        KeyringOp::Store {
            service,
            account,
            value,
        } => {
            keyring.store(service, account, &value.0).await?;
            KeyringReply::Unit
        }
        KeyringOp::Delete { service, account } => {
            KeyringReply::Bool(keyring.delete(service, account).await?)
        }
    };
    Ok(Some(reply))
}

fn run_worker() {
    struct WorkerGuard {
        active: bool,
    }
    impl Drop for WorkerGuard {
        fn drop(&mut self) {
            if self.active {
                let mut state = lock_worker();
                state.running = false;
                state.queue.clear();
            }
        }
    }
    let mut guard = WorkerGuard { active: true };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let message = format!("keyring: cannot start its D-Bus runtime: {error}");
            let mut state = lock_worker();
            state.running = false;
            guard.active = false;
            for req in state.queue.drain(..) {
                let _ = req.reply.send(Err(anyhow::anyhow!("{message}")));
            }
            return;
        }
    };
    let mut cached: Option<(Option<OsString>, Keyring)> = None;
    loop {
        let req = {
            let mut state = lock_worker();
            loop {
                if let Some(req) = state.queue.pop_front() {
                    break Some(req);
                }
                let (next, wait) = WORKER
                    .1
                    .wait_timeout(state, KEYRING_IDLE)
                    .unwrap_or_else(|poison| poison.into_inner());
                state = next;
                if state.queue.is_empty() && wait.timed_out() {
                    state.running = false;
                    guard.active = false;
                    break None;
                }
            }
        };
        let Some(KeyringRequest {
            op,
            bus_env,
            deadline,
            reply,
        }) = req
        else {
            break;
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || timed_out_at().is_some_and(|at| at.elapsed() < KEYRING_BACKOFF) {
            let _ = reply.send(Err(
                std::io::Error::from(std::io::ErrorKind::TimedOut).into()
            ));
            continue;
        }
        // One deadline covers connect, SASL, Hello and every D-Bus method step.
        // Drop any evicted zbus `Connection` inside the runtime context.
        let result = runtime.block_on(async {
            let outcome =
                tokio::time::timeout(remaining, dispatch_op(&mut cached, &bus_env, &op)).await;
            match outcome {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(error)) if service_absent(&error) => {
                    if let Some((_, keyring)) = &mut cached {
                        keyring.session = None;
                    }
                    Ok(None)
                }
                Ok(Err(error)) => {
                    if should_reset_connection(&error) {
                        cached = None;
                    }
                    if timed_out(&error) {
                        *timed_out_at() = Some(Instant::now());
                    }
                    Err(error)
                }
                Err(_) => {
                    cached = None;
                    *timed_out_at() = Some(Instant::now());
                    Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into())
                }
            }
        });
        let _ = reply.send(result);
    }
    {
        let _enter = runtime.enter();
        drop(cached);
    }
    // Also cancels zbus's socket tasks.
    runtime.shutdown_timeout(Duration::from_millis(100));
}

/// Runs `op` against the desktop keyring on a lazy, reusable worker thread
/// and runtime (callers may already be on a Tokio runtime). None when there
/// is no session bus or no Secret Service on it, or with
/// `ISOCAST_SECRET_STORE=file`; callers then use the files. Any other failure
/// is an error, never a file write.
fn call_keyring(op: KeyringOp) -> Result<Option<KeyringReply>> {
    match std::env::var_os("ISOCAST_SECRET_STORE") {
        Some(store) if store == "file" => return Ok(None),
        Some(store) if !store.is_empty() => bail!(
            "secret store: ISOCAST_SECRET_STORE is {store:?}; set it to \"file\" to keep \
             secrets in files, or unset it to use the keyring"
        ),
        _ => {}
    }
    if timed_out_at().is_some_and(|at| at.elapsed() < KEYRING_BACKOFF) {
        bail!(TIMED_OUT);
    }
    let deadline = Instant::now() + KEYRING_CALL;
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    let request = KeyringRequest {
        op,
        bus_env: std::env::var_os("DBUS_SESSION_BUS_ADDRESS"),
        deadline,
        reply: reply_tx,
    };
    {
        let mut state = lock_worker();
        ensure!(
            state.queue.len() < MAX_KEYRING_QUEUE,
            "keyring: too many concurrent Secret Service requests; retry shortly"
        );
        state.queue.push_back(request);
        if !state.running {
            state.running = true;
            if let Err(error) = std::thread::Builder::new()
                .name("keyring-dbus".into())
                .spawn(run_worker)
            {
                state.running = false;
                state.queue.pop_back();
                return Err(error).context("keyring: cannot start its D-Bus thread");
            }
        } else {
            WORKER.1.notify_one();
        }
    }
    match reply_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(Ok(reply)) => Ok(reply),
        Ok(Err(error)) if timed_out(&error) => {
            *timed_out_at() = Some(Instant::now());
            bail!(TIMED_OUT)
        }
        Ok(Err(error)) => Err(error),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            *timed_out_at() = Some(Instant::now());
            bail!(TIMED_OUT)
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            bail!("keyring: the D-Bus thread panicked")
        }
    }
}

/// What the files hold for a secret.
#[derive(PartialEq)]
enum Filed {
    Value(String),
    /// An empty file: the secret was deleted while the keyring was away, and
    /// the keyring's older item must stay hidden.
    Deleted,
    Nothing,
}

impl Filed {
    fn from_raw(raw: Option<String>) -> Self {
        match raw {
            None => Self::Nothing,
            Some(value) if value.is_empty() => Self::Deleted,
            Some(value) => Self::Value(value),
        }
    }
}

impl Drop for Filed {
    fn drop(&mut self) {
        if let Self::Value(value) = self {
            wipe_string(value);
        }
    }
}

fn filed(service: &str, account: &str) -> Result<Filed> {
    file_secret(service, account).map(Filed::from_raw)
}

// A migration, set or delete can update both the keyring and the file. No
// other mutation in this process may run between those two updates.
static STORE: Mutex<()> = Mutex::new(());

fn lock_store() -> MutexGuard<'static, ()> {
    STORE.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn reconcile_file(
    service: &str,
    account: &str,
    observed: &Filed,
    sync_keyring: impl FnOnce() -> Result<Option<()>>,
) {
    let _store = lock_store();
    // A writer may have replaced or cleared the file since the initial read.
    if !filed(service, account).is_ok_and(|current| &current == observed) {
        return;
    }
    if !matches!(sync_keyring(), Ok(Some(()))) {
        return;
    }
    // Lock the directory only after the D-Bus call finishes so a slow keyring
    // does not block other processes, then re-check before unlinking so a
    // concurrent writer's newer secret or tombstone is never removed.
    let Ok(root) = root() else { return };
    let Ok(Some(dir)) = open_directory(&root) else {
        return;
    };
    let Ok(_unlock) = lock_dir(&dir, &root) else {
        return;
    };
    let name = key(service, account);
    if get(&dir, &root, &name)
        .map(Filed::from_raw)
        .is_ok_and(|current| &current == observed)
    {
        let _ = unlink_entry(&dir, &root, &name);
    }
}

/// A file left from a time without the keyring moves into it once the
/// keyring answers with no prompt, and a pending delete finishes. Neither
/// ever fails the read.
pub fn secret(service: &str, account: &str) -> Result<Option<String>> {
    let mut observed = filed(service, account)?;
    match &observed {
        Filed::Value(value) => reconcile_file(service, account, &observed, || {
            Ok(call_keyring(KeyringOp::Store {
                service: service.to_owned(),
                account: account.to_owned(),
                value: SecretString(value.clone()),
            })?
            .map(drop))
        }),
        Filed::Deleted => reconcile_file(service, account, &observed, || {
            Ok(call_keyring(KeyringOp::Delete {
                service: service.to_owned(),
                account: account.to_owned(),
            })?
            .map(drop))
        }),
        Filed::Nothing => {
            return match call_keyring(KeyringOp::Read {
                service: service.to_owned(),
                account: account.to_owned(),
            })? {
                Some(KeyringReply::Text(value)) => Ok(value.map(SecretString::into_string)),
                None => Ok(None),
                Some(_) => unreachable!("read reply kind"),
            };
        }
    }
    Ok(match &mut observed {
        Filed::Value(value) => Some(std::mem::take(value)),
        _ => None,
    })
}

/// True for an item in a locked keyring too.
pub fn has_secret(service: &str, account: &str) -> Result<bool> {
    match file_presence(service, account)? {
        FileState::Present => Ok(true),
        FileState::Deleted => Ok(false),
        FileState::Nothing => match call_keyring(KeyringOp::Has {
            service: service.to_owned(),
            account: account.to_owned(),
        })? {
            Some(KeyringReply::Bool(kept)) => Ok(kept),
            None => Ok(false),
            Some(_) => unreachable!("has reply kind"),
        },
    }
}

pub fn set_secret(service: &str, account: &str, value: &str) -> Result<()> {
    let _store = lock_store();
    ensure!(
        value.len() as u64 <= MAX_SECRET,
        "secret store: value for {service} ({account}) exceeds 64 KiB; store a smaller secret"
    );
    ensure!(
        !value.is_empty(),
        "secret store: value for {service} ({account}) is empty; delete the secret instead"
    );
    match call_keyring(KeyringOp::Store {
        service: service.to_owned(),
        account: account.to_owned(),
        value: SecretString(value.to_owned()),
    })? {
        // Reads take a file first, so an older one must go.
        Some(KeyringReply::Unit) => file_delete(service, account).map(drop),
        None => file_set(service, account, value),
        Some(_) => unreachable!("store reply kind"),
    }
}

pub fn delete_secret(service: &str, account: &str) -> Result<bool> {
    let _store = lock_store();
    let in_file = matches!(file_presence(service, account)?, FileState::Present);
    match call_keyring(KeyringOp::Delete {
        service: service.to_owned(),
        account: account.to_owned(),
    })? {
        Some(KeyringReply::Bool(in_keyring)) => {
            file_delete(service, account)?;
            Ok(in_keyring || in_file)
        }
        // The keyring may hold an older item, which must not come back.
        None => {
            file_set(service, account, "")?;
            Ok(in_file)
        }
        Some(_) => unreachable!("delete reply kind"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn scratch(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("isocast-credentials-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    // Use the real file store in a private child environment. Take the same
    // snapshot as secret(), let a writer finish, then resume reconciliation.
    fn with_private_file_store(run: impl FnOnce()) {
        const CHILD: &str = "ISOCAST_TEST_STALE_READ";
        let thread = std::thread::current();
        let case = thread.name().unwrap();
        if std::env::var(CHILD).as_deref() == Ok(case) {
            run();
            return;
        }
        let config = scratch(case);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", case])
            .env(CHILD, case)
            .env("XDG_CONFIG_HOME", &config)
            .env("ISOCAST_SECRET_STORE", "file")
            .status()
            .unwrap();
        let _ = std::fs::remove_dir_all(config);
        assert!(status.success());
    }

    #[test]
    fn has_secret_does_not_create_directory() {
        with_private_file_store(|| {
            let dir = root().unwrap();
            assert!(!dir.exists());
            assert!(!has_secret("svc", "acct").unwrap());
            assert_eq!(secret("svc", "acct").unwrap(), None);
            assert!(!dir.exists());
        });
    }

    #[test]
    fn reconcile_keeps_file_replaced_during_keyring_sync() {
        with_private_file_store(|| {
            set_secret("svc", "acct", "old").unwrap();
            let observed = filed("svc", "acct").unwrap();
            reconcile_file("svc", "acct", &observed, || {
                file_set("svc", "acct", "newer").unwrap();
                Ok(Some(()))
            });
            assert_eq!(
                file_secret("svc", "acct").unwrap().as_deref(),
                Some("newer")
            );
        });
    }

    #[test]
    fn stale_migration_does_not_restore_a_cleared_key() {
        with_private_file_store(|| {
            set_secret("svc", "acct", "old").unwrap();
            let observed = filed("svc", "acct").unwrap();
            assert!(delete_secret("svc", "acct").unwrap());
            reconcile_file("svc", "acct", &observed, || panic!("stale keyring store"));
            assert_eq!(file_secret("svc", "acct").unwrap().as_deref(), Some(""));
        });
    }

    #[test]
    fn stale_delete_does_not_remove_a_new_key() {
        with_private_file_store(|| {
            delete_secret("svc", "acct").unwrap();
            let observed = filed("svc", "acct").unwrap();
            set_secret("svc", "acct", "new").unwrap();
            reconcile_file("svc", "acct", &observed, || panic!("stale keyring delete"));
            assert_eq!(file_secret("svc", "acct").unwrap().as_deref(), Some("new"));
        });
    }

    #[test]
    fn private_atomic_roundtrip_and_link_refusal() {
        let root = scratch("roundtrip");
        let dir = directory(&root).unwrap();
        let name = key("service", "../account");
        assert!(get(&dir, &root, &name).unwrap().is_none());
        set(&dir, &root, &name, "test-only-value").unwrap();
        let path = root.join(name.to_str().unwrap());
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            get(&dir, &root, &name).unwrap().as_deref(),
            Some("test-only-value")
        );
        set(&dir, &root, &name, "replacement").unwrap();
        assert_eq!(
            get(&dir, &root, &name).unwrap().as_deref(),
            Some("replacement")
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = format!("{:#}", get(&dir, &root, &name).unwrap_err());
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(error.contains("chmod 600"), "{error}");
        assert!(!error.contains("replacement"), "{error}");
        std::fs::remove_file(&path).unwrap();
        symlink("/dev/null", &path).unwrap();
        let error = format!("{:#}", get(&dir, &root, &name).unwrap_err());
        assert!(error.contains(&path.display().to_string()), "{error}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn open_directory_names_path_and_chmod() {
        let root = scratch("mode");
        drop(directory(&root).unwrap());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let error = format!("{:#}", directory(&root).unwrap_err());
        assert!(error.contains(&root.display().to_string()), "{error}");
        assert!(error.contains("chmod 700"), "{error}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn permission_commands_survive_home_redaction_and_spaces() {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(command_path(&home.join("a b'c")), "\"$HOME\"/'a b'\\''c'");
        assert_eq!(command_path(Path::new("a b'c")), "'a b'\\''c'");
    }

    #[test]
    fn temp_names_are_exactly_sets() {
        assert_eq!(temp_pid(".write-123-0"), Some(123));
        for name in [
            ".write-0-1",
            ".write-12",
            ".write-12-",
            ".write--1",
            ".write-1-2-3",
            ".write-+1-2",
            "write-1-2",
            ".write-99999999999999-1",
            ".write-00123-0",
            ".write-123-00",
            ".write-123-18446744073709551616",
        ] {
            assert_eq!(temp_pid(name), None, "{name}");
        }
    }

    #[test]
    fn cleanup_removes_only_stale_abandoned_temp_files() {
        let root = scratch("cleanup");
        let dir = directory(&root).unwrap();
        // A pid whose process has exited (and been reaped).
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        assert!(!process_alive(dead as libc::pid_t));
        let old = SystemTime::now() - STALE_TEMP - Duration::from_secs(60);
        let make = |name: &str, aged: bool| {
            let path = root.join(name);
            let file = File::create(&path).unwrap();
            if aged {
                file.set_modified(old).unwrap();
            }
            path
        };
        let stale = make(&format!(".write-{dead}-0"), true);
        let fresh = make(&format!(".write-{dead}-1"), false);
        let own = make(&format!(".write-{}-0", std::process::id()), true);
        let other = make(".write-notes", true);
        let secret = make(&key("service", "account").into_string().unwrap(), true);
        // A symlink with a temp name: neither it nor its target is touched.
        let target = make("target", true);
        let link = root.join(format!(".write-{dead}-2"));
        symlink(&target, &link).unwrap();
        // A hard-linked temp name is someone else's data, never removed.
        let linked = root.join(format!(".write-{dead}-3"));
        std::fs::hard_link(&target, &linked).unwrap();

        dir.try_lock().unwrap();
        assert_eq!(cleanup(&dir), 1);
        dir.unlock().unwrap();
        assert!(!stale.exists());
        for kept in [&fresh, &own, &other, &secret, &target, &linked] {
            assert!(kept.exists(), "{}", kept.display());
        }
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());

        // A write sweeps abandoned temp files and leaves its own none.
        let again = make(&format!(".write-{dead}-4"), true);
        set(&dir, &root, &key("service", "other"), "test-only-value").unwrap();
        assert!(!again.exists());
        assert!(std::fs::read_dir(&root).unwrap().flatten().all(|entry| {
            !entry
                .file_name()
                .to_string_lossy()
                .starts_with(&format!(".write-{}-", std::process::id()))
                || entry.path() == own
        }));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_writer_waits_for_the_active_write() {
        let root = scratch("busy");
        let dir = directory(&root).unwrap();
        let other = directory(&root).unwrap();
        dir.try_lock().unwrap();
        let (entered, entering) = std::sync::mpsc::sync_channel(1);
        let (done, finished) = std::sync::mpsc::sync_channel(1);
        let path = root.clone();
        let writer = std::thread::spawn(move || {
            assert!(other.try_lock().is_err());
            entered.send(()).unwrap();
            done.send(set(
                &other,
                &path,
                &key("service", "account"),
                "test-only-value",
            ))
            .unwrap();
        });
        entering.recv_timeout(Duration::from_secs(1)).unwrap();
        // This is a real kernel-lock integration check, not a simulated
        // clock: the contending write must neither fail nor finish early.
        assert!(matches!(
            finished.recv_timeout(Duration::from_millis(30)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        dir.unlock().unwrap();
        finished.recv_timeout(WRITE_LOCK_WAIT).unwrap().unwrap();
        writer.join().unwrap();
        assert_eq!(
            get(&dir, &root, &key("service", "account"))
                .unwrap()
                .as_deref(),
            Some("test-only-value")
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
