//! The helper on Linux: see main.rs.

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::io::{BufRead, Write};
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use gtk4::prelude::*;
use gtk4::{gdk, glib};

mod webkit;
use crate::out::{FrameOutcome, FrameTiming, Out};
use webkit::WebView;

/// The script that routes a page's sound to `isocastAudio` (shared with
/// the macOS browser source).
// An empty audio record opens each document's timeline, before any samples
// from it (including same-URL reloads and script-initiated navigation).
const AUDIO_SCRIPT: &str = concat!(
    "window.webkit.messageHandlers.isocastAudio.postMessage('48000:');\n",
    include_str!("../../isocast-platform-macos/src/browser/audio.js")
);
const AUDIO_HANDLER: &str = "isocastAudio";
/// What Isocast's own pages (`--own`) post to: `paint MS` when what they draw
/// changes for that long, and text for isocastd.
const PAGE_HANDLER: &str = "isocastPage";
/// How long the private display may take to start.
const DISPLAY_START: Duration = Duration::from_secs(10);
/// While a page loads (no pictures yet), how often isocastd hears it's
/// still alive, so a slow page isn't taken for a hung one.
const LOADING_BEAT: Duration = Duration::from_secs(1);
/// A page still loading after this fails, and isocastd restarts it.
const LOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// Consecutive snapshot failures before the helper exits with `FAIL`.
const MAX_SNAPSHOT_ERRORS: u32 = 30;

/// Custom scheme serving local browser-source files strictly from the entry
/// file's parent directory (or the single entry file for `--own`).
const LOCAL_SCHEME: &str = "isocast-file";
const LOCAL_SCHEME_C: &CStr = c"isocast-file";
const LOCAL_HOST: &str = "localhost";
const SENSITIVE_FOLDERS: [&str; 3] = ["Downloads", "Desktop", "Documents"];

#[derive(Debug, PartialEq, Eq)]
enum Location {
    Url(String),
    File(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
enum ScopeError {
    InvalidUri,
    Forbidden,
    NotFound,
    NotRegularFile,
    UnsupportedMethod,
    Io(String),
}

impl ScopeError {
    fn from_io(err: std::io::Error) -> Self {
        match err.raw_os_error() {
            Some(libc::ENOENT) => Self::NotFound,
            Some(libc::EACCES | libc::EPERM | libc::ELOOP) => Self::Forbidden,
            Some(libc::EISDIR | libc::ENOTDIR | libc::ENXIO) => Self::NotRegularFile,
            _ => match err.kind() {
                std::io::ErrorKind::NotFound => Self::NotFound,
                std::io::ErrorKind::PermissionDenied => Self::Forbidden,
                _ => Self::Io(err.to_string()),
            },
        }
    }

    fn describe(&self) -> &str {
        match self {
            Self::InvalidUri => "invalid path",
            Self::Forbidden => "access denied",
            Self::NotFound => "file not found",
            Self::NotRegularFile => "not a regular file",
            Self::UnsupportedMethod => "method not allowed",
            Self::Io(detail) => detail.as_str(),
        }
    }
}

#[derive(Debug)]
struct OpenedFile {
    file: std::fs::File,
    len: u64,
    mime: &'static str,
}

/// Confines `isocast-file://localhost/...` reads to a pinned canonical folder
/// (or, when `single_file` is set for `--own`, to the single entry file).
#[derive(Debug)]
struct FileScope {
    root: PathBuf,
    root_fd: OwnedFd,
    entry_name: OsString,
    single_file: bool,
}

impl FileScope {
    fn new(
        path: &Path,
        single_file: bool,
        home: Option<&Path>,
    ) -> Result<(Self, Option<&'static str>), String> {
        let resolved = std::fs::canonicalize(path)
            .map_err(|e| format!("browser source file {}: {e}", path.display()))?;
        let warning = if single_file {
            None
        } else {
            check_file_folder(&resolved, home)?
        };
        let Some(parent) = resolved.parent() else {
            return Err(format!(
                "browser source file {} has no parent folder",
                path.display()
            ));
        };
        let Some(entry_name) = resolved.file_name().map(OsStr::to_os_string) else {
            return Err(format!(
                "browser source file {} has no file name",
                path.display()
            ));
        };
        let root = parent.to_path_buf();
        let root_fd = open_root_dir(&root)
            .map_err(|e| format!("browser source folder {}: {}", root.display(), e.describe()))?;
        open_regular_at(&root_fd, Path::new(&entry_name))
            .map_err(|e| format!("browser source file {}: {}", path.display(), e.describe()))?;
        Ok((
            Self {
                root,
                root_fd,
                entry_name,
                single_file,
            },
            warning,
        ))
    }

    fn entry_uri(&self, suffix: &str) -> String {
        use std::os::unix::ffi::OsStrExt;
        format!(
            "{LOCAL_SCHEME}://{LOCAL_HOST}/{}{suffix}",
            encode_path_segment(self.entry_name.as_bytes())
        )
    }

    fn nav_policy(&self) -> NavPolicy {
        if self.single_file {
            NavPolicy::OwnFile(self.entry_name.clone())
        } else {
            NavPolicy::LocalFolder
        }
    }

    fn open_uri(&self, uri: &str) -> Result<OpenedFile, ScopeError> {
        use std::os::unix::ffi::OsStrExt;
        let segments = parse_local_uri_segments(uri)?;
        if self.single_file
            && (segments.len() != 1 || segments[0].as_slice() != self.entry_name.as_bytes())
        {
            return Err(ScopeError::Forbidden);
        }
        let mut candidate = self.root.clone();
        for segment in &segments {
            candidate.push(OsStr::from_bytes(segment));
        }
        let canonical = std::fs::canonicalize(&candidate).map_err(ScopeError::from_io)?;
        let Ok(rel) = canonical.strip_prefix(&self.root) else {
            return Err(ScopeError::Forbidden);
        };
        if rel.as_os_str().is_empty()
            || (self.single_file && rel.as_os_str() != self.entry_name.as_os_str())
        {
            return Err(ScopeError::Forbidden);
        }
        // Walk the canonical relative path from the pinned root fd with
        // `O_NOFOLLOW | O_NONBLOCK` so a concurrent symlink swap cannot escape
        // and a FIFO cannot block the GTK thread.
        let (file, len) = open_regular_at(&self.root_fd, rel)?;
        Ok(OpenedFile {
            file,
            len,
            mime: mime_type_for_path(&canonical),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum NavPolicy {
    Remote,
    LocalFolder,
    OwnFile(OsString),
}

impl NavPolicy {
    fn allows(&self, uri: &str) -> bool {
        use std::os::unix::ffi::OsStrExt;
        if uri.eq_ignore_ascii_case("about:blank") {
            return true;
        }
        match self {
            Self::OwnFile(entry_name) => parse_local_uri_segments(uri).is_ok_and(|segments| {
                segments.len() == 1 && segments[0].as_slice() == entry_name.as_bytes()
            }),
            Self::Remote => uri.eq_ignore_ascii_case("about:srcdoc") || is_http_url(uri),
            Self::LocalFolder => {
                uri.eq_ignore_ascii_case("about:srcdoc")
                    || is_http_url(uri)
                    || parse_local_uri_segments(uri).is_ok()
            }
        }
    }
}

struct Target {
    uri: String,
    file_scope: Option<FileScope>,
    nav_policy: NavPolicy,
    warning: Option<&'static str>,
}

fn resolve_target(location: &Location, own: bool, home: Option<&Path>) -> Result<Target, String> {
    let (path, suffix) = match location {
        Location::File(path) => (path.clone(), ""),
        Location::Url(url) => {
            let Some((scheme, _)) = url.split_once(':') else {
                return Err("unsupported page URL scheme (expected http, https, or file)".into());
            };
            if scheme.eq_ignore_ascii_case("file") {
                parse_file_url(url)?
            } else if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
                return Ok(Target {
                    uri: url.clone(),
                    file_scope: None,
                    nav_policy: NavPolicy::Remote,
                    warning: None,
                });
            } else {
                return Err("unsupported page URL scheme (expected http, https, or file)".into());
            }
        }
    };
    let (scope, warning) = FileScope::new(&path, own, home)?;
    let uri = scope.entry_uri(suffix);
    let nav_policy = scope.nav_policy();
    Ok(Target {
        uri,
        file_scope: Some(scope),
        nav_policy,
        warning,
    })
}

fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Refuse granting sibling-file read access to `/` or the user's home folder,
/// and flag broad user folders (`Downloads`, `Desktop`, `Documents`) for a
/// warning without breaking sibling-asset overlays stored there.
fn check_file_folder(path: &Path, home: Option<&Path>) -> Result<Option<&'static str>, String> {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let resolved = abs
        .canonicalize()
        .unwrap_or_else(|_| normalize_lexical(&abs));
    let Some(parent) = resolved.parent() else {
        return Err(format!(
            "browser source file {} has no parent folder",
            path.display()
        ));
    };
    let folder = parent
        .canonicalize()
        .unwrap_or_else(|_| parent.to_path_buf());
    if folder == Path::new("/") {
        return Err(format!(
            "browser source cannot load {} directly from /; put the page in its own folder so sibling files stay unreadable",
            path.display()
        ));
    }
    if let Some(home) = home {
        let home = home.canonicalize().unwrap_or_else(|_| {
            let abs_home = std::path::absolute(home).unwrap_or_else(|_| home.to_path_buf());
            normalize_lexical(&abs_home)
        });
        if folder == home {
            return Err(format!(
                "browser source cannot load {} directly from your home folder; put the page in its own folder so sibling files stay unreadable",
                path.display()
            ));
        }
        for sensitive in SENSITIVE_FOLDERS {
            let dir = home.join(sensitive);
            let dir = dir.canonicalize().unwrap_or(dir);
            if folder == dir {
                return Ok(Some(sensitive));
            }
        }
    }
    Ok(None)
}

fn open_root_dir(root: &Path) -> Result<OwnedFd, ScopeError> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(root.as_os_str().as_bytes()).map_err(|_| ScopeError::InvalidUri)?;
    let flags =
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `c_path` is NUL-terminated and `O_CREAT` is not set.
    let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
    if fd < 0 {
        return Err(ScopeError::from_io(std::io::Error::last_os_error()));
    }
    // SAFETY: `fd` is a newly opened, uniquely owned directory descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn open_regular_at(root_fd: &OwnedFd, rel: &Path) -> Result<(std::fs::File, u64), ScopeError> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let mut parts = Vec::new();
    for component in rel.components() {
        let Component::Normal(name) = component else {
            return Err(ScopeError::Forbidden);
        };
        let c_name = CString::new(name.as_bytes()).map_err(|_| ScopeError::InvalidUri)?;
        parts.push(c_name);
    }
    let Some((leaf, dirs)) = parts.split_last() else {
        return Err(ScopeError::Forbidden);
    };
    let mut current: Option<OwnedFd> = None;
    let dir_flags =
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    for dir in dirs {
        let parent_fd = current.as_ref().unwrap_or(root_fd).as_raw_fd();
        // SAFETY: `parent_fd` is an open directory fd, `dir` is NUL-terminated,
        // and `O_CREAT` is not set.
        let fd = unsafe { libc::openat(parent_fd, dir.as_ptr(), dir_flags) };
        if fd < 0 {
            return Err(ScopeError::from_io(std::io::Error::last_os_error()));
        }
        // SAFETY: `fd` is a newly opened, uniquely owned directory descriptor.
        current = Some(unsafe { OwnedFd::from_raw_fd(fd) });
    }
    let parent_fd = current.as_ref().unwrap_or(root_fd).as_raw_fd();
    let file_flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `parent_fd` is an open directory fd, `leaf` is NUL-terminated,
    // and `O_CREAT` is not set.
    let fd = unsafe { libc::openat(parent_fd, leaf.as_ptr(), file_flags) };
    if fd < 0 {
        return Err(ScopeError::from_io(std::io::Error::last_os_error()));
    }
    // SAFETY: `fd` is a newly opened, uniquely owned file descriptor.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = file.metadata().map_err(ScopeError::from_io)?;
    if !meta.file_type().is_file() {
        return Err(ScopeError::NotRegularFile);
    }
    // Clear `O_NONBLOCK` now that `fstat` confirmed a regular file (it only
    // prevents `openat` from blocking on a FIFO).
    // SAFETY: `file` owns a live file descriptor.
    unsafe {
        let flags = libc::fcntl(file.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 && (flags & libc::O_NONBLOCK) != 0 {
            let _ = libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK);
        }
    }
    Ok((file, meta.len()))
}

fn is_http_url(uri: &str) -> bool {
    uri.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

fn split_url_suffix(uri: &str) -> (&str, &str) {
    match uri.find(['?', '#']) {
        Some(idx) => uri.split_at(idx),
        None => (uri, ""),
    }
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex_val(*bytes.get(i + 1)?)?;
            let lo = hex_val(*bytes.get(i + 2)?)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

fn encode_path_segment(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

fn parse_file_url(url: &str) -> Result<(PathBuf, &str), String> {
    let (base, suffix) = split_url_suffix(url);
    let Some((scheme, rest)) = base.split_once("://") else {
        return Err("browser source file URL must start with file://".into());
    };
    if !scheme.eq_ignore_ascii_case("file") {
        return Err("browser source file URL must start with file://".into());
    }
    let Some(slash) = rest.find('/') else {
        return Err("browser source file URL has no path".into());
    };
    let host = &rest[..slash];
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return Err(format!(
            "browser source file URL host {host:?} is not supported (expected empty or localhost)"
        ));
    }
    let bytes = percent_decode(&rest[slash..])
        .ok_or_else(|| "browser source file URL has invalid percent-encoding".to_string())?;
    if bytes.contains(&0) {
        return Err("browser source file URL contains a NUL byte".into());
    }
    Ok((
        PathBuf::from(<OsString as std::os::unix::ffi::OsStringExt>::from_vec(
            bytes,
        )),
        suffix,
    ))
}

fn parse_local_uri_segments(uri: &str) -> Result<Vec<Vec<u8>>, ScopeError> {
    let (base, _) = split_url_suffix(uri);
    let Some((scheme, rest)) = base.split_once("://") else {
        return Err(ScopeError::InvalidUri);
    };
    if !scheme.eq_ignore_ascii_case(LOCAL_SCHEME) {
        return Err(ScopeError::InvalidUri);
    }
    let Some((host, raw_path)) = rest.split_once('/') else {
        return Err(ScopeError::InvalidUri);
    };
    if !host.eq_ignore_ascii_case(LOCAL_HOST) {
        return Err(ScopeError::Forbidden);
    }
    if raw_path.is_empty() {
        return Err(ScopeError::NotRegularFile);
    }
    let mut segments = Vec::new();
    for raw in raw_path.split('/') {
        if raw.is_empty() {
            return Err(ScopeError::InvalidUri);
        }
        let decoded = percent_decode(raw).ok_or(ScopeError::InvalidUri)?;
        if matches!(decoded.as_slice(), b"" | b"." | b"..")
            || decoded.iter().any(|&b| matches!(b, b'\0' | b'/' | b'\\'))
        {
            return Err(ScopeError::Forbidden);
        }
        segments.push(decoded);
    }
    Ok(segments)
}

fn mime_type_for_path(path: &Path) -> &'static str {
    let Some(ext) = path.extension().and_then(OsStr::to_str) else {
        return "application/octet-stream";
    };
    match ext.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "xhtml" => "application/xhtml+xml; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "vtt" => "text/vtt; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "apng" => "image/apng",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "ogg" | "oga" => "audio/ogg",
        "opus" => "audio/opus",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "weba" => "audio/webm",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "ogv" => "video/ogg",
        "mov" => "video/quicktime",
        _ => "application/octet-stream",
    }
}

struct Args {
    location: Location,
    width: u32,
    height: u32,
    fps: u32,
    css: String,
    audio: bool,
    own: bool,
}

/// The page and its CSS: `page url|file <hex> <hex css>`, the first line
/// isocastd writes to stdin (never arguments, which anyone can read).
fn parse_page(line: &str) -> Result<(Location, String), String> {
    let bad = || {
        format!(
            "expected \"page url|file <hex> <hex>\" on stdin, got {:.40?}",
            line
        )
    };
    let unhex = |word: &str| -> Result<Vec<u8>, String> {
        if !word.len().is_multiple_of(2) {
            return Err(bad());
        }
        (0..word.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(word.get(i..i + 2).ok_or_else(bad)?, 16).map_err(|_| bad()))
            .collect()
    };
    let words: Vec<&str> = line.trim_end_matches(['\n', '\r']).split(' ').collect();
    let [page, kind, location, css] = words[..] else {
        return Err(bad());
    };
    if page != "page" {
        return Err(bad());
    }
    let location = unhex(location)?;
    let css = String::from_utf8(unhex(css)?).map_err(|_| bad())?;
    let location = match kind {
        "url" => Location::Url(String::from_utf8(location).map_err(|_| bad())?),
        "file" => Location::File(PathBuf::from(
            <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(location),
        )),
        _ => return Err(bad()),
    };
    Ok((location, css))
}

fn parse_args() -> Result<Args, String> {
    let mut first = String::new();
    std::io::stdin()
        .read_line(&mut first)
        .map_err(|e| format!("reading the page from stdin: {e}"))?;
    let (location, css) = parse_page(&first)?;
    let mut args = std::env::args().skip(1);
    let (mut width, mut height, mut fps, mut audio, mut own) = (0, 0, 0, false, false);
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--width" => width = value("--width")?.parse().map_err(|_| "--width: a number")?,
            "--height" => {
                height = value("--height")?
                    .parse()
                    .map_err(|_| "--height: a number")?
            }
            "--fps" => fps = value("--fps")?.parse().map_err(|_| "--fps: a number")?,
            "--audio" => audio = true,
            "--own" => own = true,
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) || !(1..=240).contains(&fps) {
        return Err(format!("bad size or rate: {width}x{height} at {fps} fps"));
    }
    Ok(Args {
        location,
        width,
        height,
        fps,
        css,
        audio,
        own,
    })
}

/// Take over stdout for records: they go to a private close-on-exec copy of
/// it, and fd 1 becomes /dev/null, so the processes WebKit and GTK start
/// never hold isocastd's pipe open (it would outlive this helper) and
/// nothing else can write into the record stream.
fn take_stdout() -> std::fs::File {
    use std::os::fd::FromRawFd;
    let copy = unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
    let records = if copy >= 0 {
        if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
            unsafe { libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&null), libc::STDOUT_FILENO) };
        }
        copy
    } else {
        // Can't copy it: records stay on fd 1.
        libc::STDOUT_FILENO
    };
    // SAFETY: `records` is either a fresh CLOEXEC duplicate or fd 1 owned for
    // the rest of this process.
    unsafe { std::fs::File::from_raw_fd(records) }
}

fn make_record(tag: &[u8; 4], payload_len: usize) -> Vec<u8> {
    let len = u32::try_from(payload_len).expect("browser record payload exceeds u32::MAX");
    let mut record = Vec::with_capacity(8 + payload_len);
    record.extend_from_slice(tag);
    record.extend_from_slice(&len.to_le_bytes());
    record
}

fn fail_record(reason: &str) -> Vec<u8> {
    let end = reason.floor_char_boundary(4000);
    let mut record = make_record(b"FAIL", end);
    record.extend_from_slice(&reason.as_bytes()[..end]);
    record
}

fn write_fail(records: &mut std::fs::File, reason: &str) {
    let _ = records
        .write_all(&fail_record(reason))
        .and_then(|_| records.flush());
}

/// Ends the main loop with an exit status.
struct Exit {
    main: glib::MainLoop,
    code: Cell<i32>,
}

impl Exit {
    /// Tell isocastd why, then end with `code`.
    fn fail(&self, out: &Out, reason: &str, code: i32) {
        if self.code.get() == 0 {
            out.fail(fail_record(reason));
            self.code.set(code);
        }
        self.main.quit();
    }
}

/// A private Broadway display for this page; stopped with the helper.
struct Display {
    child: Child,
    /// GTK's socket for the display, in the runtime folder.
    socket: PathBuf,
    _folder: TempFolder,
}

impl Drop for Display {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

const FOLDER_PREFIX: &str = "isocast-browser-";

/// Where helpers keep their private folders: the user's runtime folder
/// when it is usable (private to them), else the temporary folder.
fn private_base() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| usable_folder(path))
        .unwrap_or_else(std::env::temp_dir);
    std::fs::canonicalize(&base).unwrap_or(base)
}

/// Remove what killed helpers couldn't clean up: their private folders
/// (this user's, named for a pid no helper runs as) and, in the runtime
/// folder, GTK display sockets nothing answers on.
fn sweep(base: &std::path::Path) {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    let me = unsafe { libc::getuid() };
    for entry in entries.flatten() {
        let name = entry.file_name();
        // A GTK display socket nothing answers on (its helper was killed).
        let display_socket = name.to_str().is_some_and(|n| {
            n.strip_prefix("broadway")
                .and_then(|n| n.strip_suffix(".socket"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        });
        if display_socket {
            if stale_socket(&entry.path()) {
                let _ = std::fs::remove_file(entry.path());
            }
            continue;
        }
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix(FOLDER_PREFIX))
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let alive = std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .is_ok_and(|comm| comm.trim() == "isocast-browser");
        let ours = entry
            .path()
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir() && m.uid() == me);
        if ours && !alive {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Create this helper's private folder (0700) in `base`. One already
/// there is replaced only if it is this user's own folder: a symlink or
/// someone else's (planted in a shared /tmp) is refused.
fn private_folder(base: &std::path::Path, pid: u32) -> Result<PathBuf, String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let folder = base.join(format!("{FOLDER_PREFIX}{pid}"));
    let create = || std::fs::DirBuilder::new().mode(0o700).create(&folder);
    match create() {
        Ok(()) => Ok(folder),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let ours = folder
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir() && m.uid() == unsafe { libc::getuid() });
            if !ours {
                return Err(format!(
                    "{} exists and isn't this user's folder; refusing to use it",
                    folder.display()
                ));
            }
            std::fs::remove_dir_all(&folder)
                .and_then(|_| create())
                .map_err(|e| format!("{}: {e}", folder.display()))?;
            Ok(folder)
        }
        Err(err) => Err(format!("{}: {err}", folder.display())),
    }
}

/// Whether process `pid` holds the listening Unix socket bound at `path`
/// (its inode, from /proc/net/unix, among the process's open files).
fn listens_on(pid: u32, path: &std::path::Path) -> bool {
    let Ok(table) = std::fs::read_to_string("/proc/net/unix") else {
        return false;
    };
    let path = path.to_string_lossy();
    // Num RefCount Protocol Flags Type St Inode [Path]
    let inodes: Vec<String> = table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            (fields.len() >= 8 && fields[7] == path).then(|| fields[6].to_string())
        })
        .collect();
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    fds.flatten().any(|fd| {
        std::fs::read_link(fd.path()).is_ok_and(|target| {
            let target = target.to_string_lossy();
            inodes
                .iter()
                .any(|inode| target == format!("socket:[{inode}]"))
        })
    })
}

/// A GTK display socket left by a killed helper: nothing answers on it.
fn stale_socket(socket: &std::path::Path) -> bool {
    matches!(
        std::os::unix::net::UnixStream::connect(socket),
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused
    )
}

struct TempFolder(PathBuf);

impl Drop for TempFolder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Start `gtk4-broadwayd` on a free display number. Its web server listens
/// on a Unix socket in a private folder, never a TCP port.
fn start_display() -> Result<Display, String> {
    let base = private_base();
    sweep(&base);
    let folder = TempFolder(private_folder(&base, std::process::id())?);
    // GTK's sockets live in the runtime folder: when $XDG_RUNTIME_DIR is
    // unset, missing or not writable (a service, sudo, a stale session),
    // this helper's private folder stands in for it.
    // Decided from the variable itself, before GLib is asked: GLib caches
    // the runtime folder the first time, and GTK would keep a bad one.
    let given = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    // Canonical, and given back to GTK as such: the display's socket is
    // matched by its path in /proc/net/unix (listens_on), which a symlinked
    // or relative spelling wouldn't match.
    let runtime = match given
        .filter(|path| usable_folder(path))
        .map(std::fs::canonicalize)
    {
        Some(Ok(path)) => {
            unsafe { std::env::set_var("XDG_RUNTIME_DIR", &path) };
            path
        }
        _ => {
            eprintln!(
                "{} isn't a usable runtime folder; the page's display uses a private one",
                std::env::var_os("XDG_RUNTIME_DIR")
                    .map_or("$XDG_RUNTIME_DIR (unset)".into(), |p| {
                        PathBuf::from(p).display().to_string()
                    })
            );
            unsafe { std::env::set_var("XDG_RUNTIME_DIR", &folder.0) };
            folder.0.clone()
        }
    };
    // A daemon that exits at once, again and again, won't start on any
    // number: say why instead of trying them all.
    let mut quick_exits = 0;
    let start = std::process::id() % 800;
    for n in (0..800).map(|i| 100 + (start + i) % 800) {
        // GTK's display :n is the socket broadway{n+1}.socket.
        let socket = runtime.join(format!("broadway{}.socket", n + 1));
        if socket.exists() {
            if !stale_socket(&socket) {
                continue;
            }
            let _ = std::fs::remove_file(&socket);
        }
        let mut command = Command::new("gtk4-broadwayd");
        command
            .arg(format!(":{n}"))
            .arg("--unixsocket")
            .arg(folder.0.join("http.socket"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // It dies with this process, even if this one is killed.
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let mut child = command.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                "gtk4-broadwayd is not installed: install libgtk-4-bin \
                 (Debian/Ubuntu), gtk4 (Fedora) or gtk4 (Arch)"
                    .to_string()
            }
            _ => format!("gtk4-broadwayd: {e}"),
        })?;
        let deadline = Instant::now() + DISPLAY_START;
        while Instant::now() < deadline {
            // Only a socket our own daemon listens on: a helper racing for
            // the same number may have made it, with ours about to exit
            // (and removing the other's socket later would break it).
            let alive = matches!(child.try_wait(), Ok(None));
            if alive && socket.exists() && listens_on(child.id(), &socket) {
                unsafe { std::env::set_var("BROADWAY_DISPLAY", format!(":{n}")) };
                return Ok(Display {
                    child,
                    socket,
                    _folder: folder,
                });
            }
            if let Ok(Some(status)) = child.try_wait() {
                // Taken meanwhile, or it can't start at all.
                quick_exits += 1;
                if quick_exits >= 3 {
                    let mut why = String::new();
                    if let Some(mut err) = child.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut err, &mut why);
                    }
                    let why = why
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("")
                        .trim();
                    return Err(format!(
                        "gtk4-broadwayd exits at once ({status}){}",
                        if why.is_empty() {
                            String::new()
                        } else {
                            format!(": {why}")
                        }
                    ));
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    Err("no free GTK Broadway display (gtk4-broadwayd did not start)".into())
}

/// A folder this user can create sockets in.
fn usable_folder(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).is_ok_and(|m| {
        m.is_dir() && m.uid() == unsafe { libc::getuid() } && m.mode() & 0o700 == 0o700
    })
}

/// WebKit's sandbox needs unprivileged user namespaces, which Ubuntu 24.04
/// restricts to programs with an AppArmor profile. Installed with the .deb,
/// this helper runs under its own (packaging/deb/apparmor/isocast-browser).
/// Without it, refuse the page rather than bypassing WebKit's sandbox.
fn sandbox_note() -> Option<&'static str> {
    let restricted =
        std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
            .is_ok_and(|v| v.trim() == "1");
    let label = std::fs::read_to_string("/proc/self/attr/apparmor/current")
        .or_else(|_| std::fs::read_to_string("/proc/self/attr/current"))
        .unwrap_or_default();
    sandbox_blocked(restricted, &label).then_some(
        "this system restricts unprivileged user namespaces \
         (kernel.apparmor_restrict_unprivileged_userns=1) and isocast-browser has no AppArmor \
         profile allowing them",
    )
}

fn sandbox_blocked(restricted: bool, label: &str) -> bool {
    restricted && label.split_whitespace().next() != Some(APPARMOR_PROFILE)
}

/// The AppArmor profile's name (packaging/deb/apparmor/isocast-browser).
const APPARMOR_PROFILE: &str = "isocast-browser";

pub fn main() -> i32 {
    // SAFETY: before starting the writer or initializing GTK and WebKit.
    // Never inherit a request to run untrusted pages without a sandbox.
    unsafe { std::env::remove_var("WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS") };
    // For isocastd's doctor: this helper's sandbox decision, as it runs.
    if std::env::args().nth(1).as_deref() == Some("--sandbox-status") {
        match sandbox_note() {
            Some(reason) => println!("sandbox off: {reason}"),
            None => println!("sandbox on"),
        }
        return 0;
    }
    // Isolate fd 1 first and keep all `set_var` calls (including those in
    // `start_display`) strictly single-threaded, before GIO/GTK init and
    // before spawning `Out`'s writer thread.
    let mut records = take_stdout();
    let args = match parse_args() {
        Ok(args) => args,
        Err(err) => {
            write_fail(&mut records, &err);
            return 2;
        }
    };
    if let Some(note) = sandbox_note() {
        write_fail(
            &mut records,
            &format!(
                "WebKit's sandbox is required: {note}; install Isocast's Ubuntu .deb with its AppArmor profile"
            ),
        );
        return 3;
    }
    // Validate and pin any local file scope before starting Broadway or GTK
    // (pure std/libc, no GIO/GVfs threads, and `root_fd` is `O_CLOEXEC`).
    let target = match resolve_target(&args.location, args.own, user_home().as_deref()) {
        Ok(target) => target,
        Err(err) => {
            write_fail(&mut records, &err);
            return 2;
        }
    };
    if let Some(folder) = target.warning {
        eprintln!(
            "warning: browser source loads from ~/{folder}; the page can read sibling files there (move the overlay into its own subfolder to isolate it)"
        );
    }
    // Software rendering throughout: no GPU is assumed or touched.
    // SAFETY: no other threads or GIO/GTK calls have run yet.
    unsafe {
        std::env::set_var("GDK_BACKEND", "broadway");
        std::env::set_var("GSK_RENDERER", "cairo");
    }
    let _display = match start_display() {
        Ok(display) => display,
        Err(err) => {
            write_fail(&mut records, &err);
            return 3;
        }
    };
    if let Err(err) = gtk4::init() {
        write_fail(
            &mut records,
            &format!("GTK could not start on its private display: {err}"),
        );
        return 3;
    }
    run(args, target, records)
}

fn run(args: Args, target: Target, records: std::fs::File) -> i32 {
    let url = target.uri;
    let main = glib::MainLoop::new(None, false);
    let out = {
        let quit_loop = main.clone();
        Rc::new(Out::start(records, move || {
            // isocastd closed stdout: wake the GLib loop so `Display::drop`
            // runs cleanly, falling back to `_exit` (never `process::exit`)
            // if the main thread is wedged.
            let ctx = quit_loop.context();
            ctx.invoke(move || quit_loop.quit());
            std::thread::sleep(Duration::from_secs(2));
            // SAFETY: immediate process termination without running `atexit`.
            unsafe { libc::_exit(0) };
        }))
    };
    let view = WebView::new(&args.css, target.file_scope, target.nav_policy);
    view.set_size_request(args.width as i32, args.height as i32);
    if args.audio {
        let audio_out = out.clone();
        let registered = view.receive_messages(AUDIO_HANDLER, Some(AUDIO_SCRIPT), move |message| {
            if let Some(decoded) = decode_audio(message) {
                let record = match decoded.timing {
                    Some((resumed, end_us)) if !decoded.bytes.is_empty() => {
                        let mut record = make_record(b"AUDT", 13 + decoded.bytes.len());
                        record.extend_from_slice(&decoded.rate.to_le_bytes());
                        record.push(u8::from(resumed));
                        record.extend_from_slice(&end_us.to_le_bytes());
                        record.extend_from_slice(&decoded.bytes);
                        record
                    }
                    _ => {
                        let mut record = make_record(b"AUDI", 4 + decoded.bytes.len());
                        record.extend_from_slice(&decoded.rate.to_le_bytes());
                        record.extend_from_slice(&decoded.bytes);
                        record
                    }
                };
                audio_out.send_audio(record);
            }
        });
        if !registered {
            out.fail(fail_record(
                "WebKit could not register the page audio handler",
            ));
            return 3;
        }
    }
    let painting = args.own.then(|| {
        Rc::new(Painting {
            until: Cell::new(Instant::now()),
            changed: Cell::new(true),
        })
    });
    if let Some(painting) = painting.clone() {
        let page_out = out.clone();
        let registered = view.receive_messages(PAGE_HANDLER, None, move |message| {
            if let Some(ms) = message
                .strip_prefix("paint ")
                .and_then(|ms| ms.trim().parse::<u32>().ok())
            {
                let until = Instant::now() + Duration::from_millis(ms.min(10_000).into());
                painting.until.set(painting.until.get().max(until));
                painting.changed.set(true);
            } else if message.len() <= 4096 {
                let mut record = make_record(b"PAGE", message.len());
                record.extend_from_slice(message.as_bytes());
                page_out.send_page(record);
            }
        });
        if !registered {
            out.fail(fail_record(
                "WebKit could not register the page's message handler",
            ));
            return 3;
        }
    }
    let window = gtk4::Window::new();
    window.set_default_size(args.width as i32, args.height as i32);
    window.set_decorated(false);
    window.set_child(Some(&view));
    window.present();
    let exit = Rc::new(Exit {
        main: main.clone(),
        code: Cell::new(0),
    });
    let now = Instant::now();
    let pacer = Rc::new(Pacer {
        start: Cell::new(now),
        fps: args.fps,
        tick: Cell::new(0),
        scheduled: Cell::new(false),
        busy: Cell::new(false),
        cleared: Cell::new(false),
        frame: RefCell::new(Vec::new()),
        warned: Cell::new(false),
        errors: Cell::new(0),
        load_started: Cell::new(now),
        last_beat: Cell::new(now),
        painting,
    });
    // WebKit's web process ending leaves a dead view that would never
    // draw again: say why and exit, and isocastd restarts the page.
    {
        let (exit, out) = (exit.clone(), out.clone());
        view.on_termination(move |why| {
            exit.fail(&out, &format!("the page's web process {why}"), 4);
        });
    }
    let loaded = Rc::new(Cell::new(true));
    // Every navigation restarts the load clock: isocastd's loads and
    // reloads, and the page's own (location.reload(), a meta refresh, a
    // link), which are "loading" too.
    {
        let pacer = pacer.clone();
        view.on_load_started(move || {
            pacer.load_started.set(Instant::now());
            pacer.errors.set(0);
            if let Some(painting) = &pacer.painting {
                painting.changed.set(true);
            }
        });
    }
    let load = {
        let view = view.clone();
        move || view.load_uri(&url)
    };
    load();
    out.send_beat();

    // Commands from isocastd, polled on the main loop.
    let (send, commands) = mpsc::channel::<String>();
    std::thread::Builder::new()
        .name("isocast-browser-in".into())
        .spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() {
                    return;
                }
            }
            let _ = send.send("quit".into());
        })
        .expect("the input thread starts");
    {
        let (view, loaded, main, pacer, out, exit) = (
            view.clone(),
            loaded.clone(),
            main.clone(),
            pacer.clone(),
            out.clone(),
            exit.clone(),
        );
        let (w, h) = (args.width, args.height);
        glib::timeout_add_local(Duration::from_millis(20), move || {
            if out.is_closed() {
                main.quit();
                return glib::ControlFlow::Break;
            }
            while let Ok(command) = commands.try_recv() {
                match command.trim() {
                    "reload" if loaded.get() => view.reload_bypass_cache(),
                    "unload" => {
                        if loaded.replace(false) {
                            pacer.cleared.set(false);
                            pacer.errors.set(0);
                            view.clear();
                        }
                        clear_once(&pacer.cleared, || send_blank(&out, w, h));
                        if !pacer.cleared.get() {
                            schedule(
                                pacer.clone(),
                                view.clone(),
                                loaded.clone(),
                                out.clone(),
                                exit.clone(),
                                w,
                                h,
                            );
                        }
                    }
                    "load" if !loaded.get() => {
                        loaded.set(true);
                        pacer.cleared.set(false);
                        pacer.reset(Instant::now());
                        load();
                        schedule(
                            pacer.clone(),
                            view.clone(),
                            loaded.clone(),
                            out.clone(),
                            exit.clone(),
                            w,
                            h,
                        );
                    }
                    "quit" => {
                        main.quit();
                        return glib::ControlFlow::Break;
                    }
                    _ => {}
                }
            }
            glib::ControlFlow::Continue
        });
    }

    // Snapshots at the frame rate, on a schedule that doesn't drift; a tick
    // is skipped while one is in flight.
    if out.is_closed() {
        return exit.code.get();
    }
    schedule(
        pacer,
        view.clone(),
        loaded,
        out,
        exit.clone(),
        args.width,
        args.height,
    );
    main.run();
    exit.code.get()
}

struct Pacer {
    start: Cell<Instant>,
    fps: u32,
    tick: Cell<u64>,
    /// Whether a snapshot timeout is currently armed on the GLib main loop.
    scheduled: Cell<bool>,
    busy: Cell<bool>,
    /// An empty picture has been sent since the page was unloaded.
    cleared: Cell<bool>,
    /// The picture being sent's bytes (reused).
    frame: RefCell<Vec<u8>>,
    warned: Cell<bool>,
    /// Consecutive failed snapshots; suppresses `REDY` beats while non-zero.
    errors: Cell<u32>,
    /// When the page (re)started loading.
    load_started: Cell<Instant>,
    /// When isocastd last heard the page is still loading, or still.
    last_beat: Cell<Instant>,
    /// For Isocast's own pages; others may change at any time.
    painting: Option<Rc<Painting>>,
}

/// When one of Isocast's own pages needs pictures taken: it says when what it
/// draws changes, and a picture is taken after the last change.
struct Painting {
    until: Cell<Instant>,
    /// Changed since a picture was last begun.
    changed: Cell<bool>,
}

impl Pacer {
    fn reset(&self, now: Instant) {
        self.start.set(now);
        self.tick.set(0);
        self.errors.set(0);
        self.load_started.set(now);
        self.last_beat.set(now);
        if let Some(painting) = &self.painting {
            painting.changed.set(true);
        }
    }

    fn next_delay(&self) -> Duration {
        self.next_delay_at(Instant::now())
    }

    fn next_delay_at(&self, now: Instant) -> Duration {
        let start = self.start.get();
        let fps = u128::from(self.fps);
        let due_for = |tick: u64| {
            let ns = u128::from(tick) * 1_000_000_000 / fps;
            start + Duration::from_nanos(u64::try_from(ns).unwrap_or(u64::MAX))
        };
        let mut n = self.tick.get().saturating_add(1);
        let mut due = due_for(n);
        if now >= due {
            // Skip missed ticks after a stall instead of firing a burst of
            // zero-delay callbacks.
            let elapsed = now.saturating_duration_since(start).as_nanos();
            n = u64::try_from(elapsed * fps / 1_000_000_000)
                .unwrap_or(u64::MAX - 1)
                .saturating_add(1);
            due = due_for(n);
            while now >= due && n < u64::MAX {
                n += 1;
                due = due_for(n);
            }
        }
        self.tick.set(n);
        due.saturating_duration_since(now)
    }
}

fn schedule(
    pacer: Rc<Pacer>,
    view: WebView,
    loaded: Rc<Cell<bool>>,
    out: Rc<Out>,
    exit: Rc<Exit>,
    w: u32,
    h: u32,
) {
    if pacer.scheduled.replace(true) {
        return;
    }
    let delay = pacer.next_delay();
    glib::timeout_add_local_once(delay, move || {
        pacer.scheduled.set(false);
        if tick(&pacer, &view, &loaded, &out, &exit, w, h) {
            schedule(pacer, view, loaded, out, exit, w, h);
        }
    });
}

fn tick(
    pacer: &Rc<Pacer>,
    view: &WebView,
    loaded: &Rc<Cell<bool>>,
    out: &Rc<Out>,
    exit: &Rc<Exit>,
    w: u32,
    h: u32,
) -> bool {
    if out.is_closed() {
        return false;
    }
    if !loaded.get() {
        clear_once(&pacer.cleared, || send_blank(out, w, h));
        // Pause the snapshot timer once the empty frame has been queued.
        return !pacer.cleared.get() && !out.is_closed();
    }
    pacer.cleared.set(false);
    // Nothing until the page has loaded (as on macOS): the first picture a
    // source shows is the page, not an empty view. Meanwhile isocastd
    // hears that it is loading, and a page that never finishes fails.
    if view.is_loading() {
        if pacer.load_started.get().elapsed() > LOAD_TIMEOUT {
            exit.fail(
                out,
                &format!(
                    "the page didn't finish loading within {} s",
                    LOAD_TIMEOUT.as_secs()
                ),
                5,
            );
        } else if pacer.last_beat.get().elapsed() >= LOADING_BEAT {
            pacer.last_beat.set(Instant::now());
            out.send_beat();
        }
        return true;
    }
    if pacer.busy.get() {
        return true;
    }
    if let Some(painting) = &pacer.painting {
        let now = Instant::now();
        let changed = painting.changed.replace(false);
        let until = painting.until.get();
        if !changed && now > until {
            // Nothing new to draw; isocastd hears that the page is alive
            // unless snapshots are currently failing.
            if pacer.errors.get() == 0 && pacer.last_beat.get().elapsed() >= LOADING_BEAT {
                pacer.last_beat.set(now);
                out.send_beat();
            }
            return true;
        }
        // Keep one final settled snapshot armed after the paint window ends.
        if now <= until {
            painting.changed.set(true);
        }
    }
    pacer.busy.set(true);
    // Video reference point: `Instant::now()` when `view.snapshot` is requested
    // minus half of WebKit's 60 Hz display paint interval; `Out` patches
    // `FRMT`'s `age_us` right before writing so queue wait is included.
    let timing = FrameTiming {
        captured: Instant::now(),
        base_age_us: 500_000 / u64::from(pacer.fps.max(60)),
    };
    let (pacer, loaded, out, exit) = (pacer.clone(), loaded.clone(), out.clone(), exit.clone());
    view.snapshot(move |result| {
        pacer.busy.set(false);
        if !loaded.get() {
            return;
        }
        match result {
            Ok(texture) => {
                let mut scratch = pacer.frame.borrow_mut();
                let record = picture(&texture, w, h, out.buffer(), &mut scratch);
                // Drop-oldest: the newest picture always replaces an older
                // unsent one; only a closed writer rejects it.
                match out.send_frame(record, Some(timing)) {
                    FrameOutcome::Queued | FrameOutcome::Replaced => {
                        pacer.errors.set(0);
                        pacer.last_beat.set(Instant::now());
                    }
                    FrameOutcome::Closed => {
                        if let Some(painting) = &pacer.painting {
                            painting.changed.set(true);
                        }
                    }
                }
            }
            Err(err) => {
                if let Some(painting) = &pacer.painting {
                    painting.changed.set(true);
                }
                let errors = pacer.errors.get().saturating_add(1);
                pacer.errors.set(errors);
                if !pacer.warned.replace(true) {
                    eprintln!("snapshot failed: {err}");
                }
                if errors >= MAX_SNAPSHOT_ERRORS {
                    exit.fail(&out, &format!("snapshot failed: {err}"), 4);
                }
            }
        }
    });
    true
}

/// Send one empty picture once the page is unloaded, so the source shows
/// nothing rather than the page's last picture. `send` returns false when
/// the queue was full (isocastd is behind): then it's tried again on the
/// next tick, not counted as sent.
fn clear_once(cleared: &Cell<bool>, send: impl FnOnce() -> bool) {
    if !cleared.get() && send() {
        cleared.set(true);
    }
}

/// A `FRMT` record of `texture`, straight-alpha BGRA at exactly w × h (a
/// smaller or larger snapshot is cropped or padded with transparency), in
/// `record` (a reused buffer, not re-zeroed when already large enough).
/// `Out` patches `age_us` right before writing.
fn picture(
    texture: &gdk::Texture,
    w: u32,
    h: u32,
    mut record: Vec<u8>,
    scratch: &mut Vec<u8>,
) -> Vec<u8> {
    let (tw, th) = (
        texture.width().max(0) as u32,
        texture.height().max(0) as u32,
    );
    let len = w as usize * h as usize * 4;
    let payload = u32::try_from(12 + len).expect("browser frame payload exceeds u32::MAX");
    record.resize(20 + len, 0);
    record[0..4].copy_from_slice(b"FRMT");
    record[4..8].copy_from_slice(&payload.to_le_bytes());
    record[8..12].copy_from_slice(&w.to_le_bytes());
    record[12..16].copy_from_slice(&h.to_le_bytes());
    record[16..20].copy_from_slice(&0u32.to_le_bytes());
    let pixels = &mut record[20..];
    // Cairo's ARGB32: premultiplied, BGRA in memory on little-endian.
    if (tw, th) == (w, h) {
        texture.download(pixels, w as usize * 4);
    } else {
        if tw < w || th < h {
            pixels.fill(0);
        }
        if tw > 0 && th > 0 {
            let stride = tw as usize * 4;
            scratch.resize(stride * th as usize, 0);
            texture.download(scratch, stride);
            let copy = w.min(tw) as usize * 4;
            let dst_row = w as usize * 4;
            for y in 0..h.min(th) as usize {
                let row = &scratch[y * stride..y * stride + copy];
                pixels[y * dst_row..y * dst_row + copy].copy_from_slice(row);
            }
        }
    }
    unpremultiply(pixels);
    record
}

/// Fill a reused buffer with a transparent (zeroed) `FRAM` record.
fn blank_frame(record: &mut Vec<u8>, w: u32, h: u32) {
    let len = w as usize * h as usize * 4;
    let payload = u32::try_from(8 + len).expect("browser frame payload exceeds u32::MAX");
    record.clear();
    record.extend_from_slice(b"FRAM");
    record.extend_from_slice(&payload.to_le_bytes());
    record.extend_from_slice(&w.to_le_bytes());
    record.extend_from_slice(&h.to_le_bytes());
    record.resize(16 + len, 0);
}

fn send_blank(out: &Out, w: u32, h: u32) -> bool {
    let mut record = out.buffer();
    blank_frame(&mut record, w, h);
    out.send_frame(record, None) != FrameOutcome::Closed
}

/// Fixed-point reciprocals `ceil((255 << 16) / a)` for `1..=254`: exact match
/// for `((c * 255 + a / 2) / a).min(255)` across every `(a, c)` when `c < a`.
const INV_ALPHA: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut a = 1usize;
    while a < 255 {
        table[a] = (255u32 << 16).div_ceil(a as u32);
        a += 1;
    }
    table
};

/// Premultiplied BGRA to straight alpha, in place.
fn unpremultiply(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let a = pixel[3];
        if a != 0 && a != 255 {
            let inv = INV_ALPHA[usize::from(a)];
            for c in &mut pixel[..3] {
                *c = if *c >= a {
                    255
                } else {
                    ((u32::from(*c) * inv + 0x8000) >> 16) as u8
                };
            }
        }
    }
}

/// Audio rates passed on (isocastd refuses others): the page's script
/// picks the rate, so a page could ask for any.
const AUDIO_RATES: std::ops::RangeInclusive<u32> = 8_000..=192_000;

#[derive(Debug, PartialEq, Eq)]
struct DecodedAudio {
    rate: u32,
    timing: Option<(bool, u64)>,
    bytes: Vec<u8>,
}

/// `rate[(@|+)end_us]:base64` from audio.js: the rate, optional page timing
/// `(resumed, end_us)` and the samples' raw bytes (interleaved stereo f32,
/// little-endian). The page can post anything there, so a rate outside
/// [`AUDIO_RATES`] or more than a second of sound in one message is dropped,
/// before decoding.
fn decode_audio(message: &str) -> Option<DecodedAudio> {
    let (head, data) = message.split_once(':')?;
    let (rate, timing) = if let Some((rate, end_us)) = head.split_once('@') {
        (rate.parse().ok()?, Some((false, end_us.parse().ok()?)))
    } else if let Some((rate, end_us)) = head.split_once('+') {
        (rate.parse().ok()?, Some((true, end_us.parse().ok()?)))
    } else {
        (head.parse().ok()?, None)
    };
    if !AUDIO_RATES.contains(&rate) {
        return None;
    }
    let second = rate as usize * 8;
    if data.len() > second.div_ceil(3) * 4 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    (bytes.len().is_multiple_of(8) && bytes.len() <= second).then_some(DecodedAudio {
        rate,
        timing,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpremultiplies_partly_transparent_pixels_only() {
        let mut pixels = [64, 32, 0, 128, 10, 20, 30, 255, 0, 0, 0, 0];
        unpremultiply(&mut pixels);
        assert_eq!(pixels, [128, 64, 0, 128, 10, 20, 30, 255, 0, 0, 0, 0]);
        for a in 1u8..=254 {
            for c in 0u8..=255 {
                let mut px = [c, 0, 0, a];
                unpremultiply(&mut px);
                let expected = ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255);
                assert_eq!(u32::from(px[0]), expected, "a={a}, c={c}");
            }
        }
    }

    #[test]
    fn the_sandbox_stays_on_under_the_apparmor_profile() {
        assert!(!sandbox_blocked(false, "unconfined\n"));
        assert!(sandbox_blocked(true, "unconfined\n"));
        assert!(sandbox_blocked(true, ""));
        assert!(sandbox_blocked(true, "isocast-browser-other (enforce)\n"));
        assert!(!sandbox_blocked(true, "isocast-browser (unconfined)\n"));
    }

    #[test]
    fn private_folders_are_made_safely_and_swept() {
        use std::os::unix::fs::PermissionsExt;
        let base =
            std::env::temp_dir().join(format!("isocast-browser-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        // Fresh: 0700.
        let folder = private_folder(&base, 7).unwrap();
        assert_eq!(
            folder.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        // Our own leftover (pid reuse) is replaced, emptied.
        std::fs::write(folder.join("http.socket"), b"").unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        let again = private_folder(&base, 7).unwrap();
        assert!(!again.join("http.socket").exists());
        assert_eq!(
            again.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        // A planted symlink isn't followed or used.
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, base.join("isocast-browser-8")).unwrap();
        assert!(private_folder(&base, 8).is_err());
        assert!(elsewhere.exists());
        // The sweep removes dead helpers' folders only (pid 7 isn't an
        // isocast-browser), never what a symlink points at.
        let stale = base.join("broadway901.socket");
        // Make the node a dead listener leaves behind, without opening an fd
        // that another test's concurrently forked child could keep alive.
        let path = std::ffi::CString::new(stale.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: path is NUL-terminated; a socket node needs no device number.
        let rc = unsafe { libc::mknod(path.as_ptr(), libc::S_IFSOCK | 0o600, 0) };
        assert_eq!(rc, 0, "mknod: {}", std::io::Error::last_os_error());
        let live = base.join("broadway902.socket");
        let _listening = std::os::unix::net::UnixListener::bind(&live).unwrap();
        sweep(&base);
        assert!(!base.join("isocast-browser-7").exists());
        assert!(!stale.exists(), "a dead display's socket is removed");
        assert!(live.exists(), "a live display's socket is kept");
        assert!(elsewhere.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_display_socket_counts_only_for_the_process_listening_on_it() {
        let base =
            std::env::temp_dir().join(format!("isocast-browser-sock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join("broadway901.socket");
        let _listening = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(listens_on(std::process::id(), &path));
        // Another live process (a racing helper's daemon) doesn't own it.
        let mut other = Command::new("sleep").arg("5").spawn().unwrap();
        assert!(!listens_on(other.id(), &path));
        let _ = other.kill();
        let _ = other.wait();
        assert!(!listens_on(
            std::process::id(),
            &base.join("broadway902.socket")
        ));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_empty_picture_after_unload_is_retried_until_it_is_queued() {
        let cleared = Cell::new(false);
        let tries = Cell::new(0);
        let full = || {
            tries.set(tries.get() + 1);
            false
        };
        clear_once(&cleared, full);
        clear_once(&cleared, full);
        assert_eq!(
            (tries.get(), cleared.get()),
            (2, false),
            "a full queue: tried again"
        );
        clear_once(&cleared, || {
            tries.set(tries.get() + 1);
            true
        });
        assert_eq!((tries.get(), cleared.get()), (3, true));
        clear_once(&cleared, || panic!("sent once only"));
    }

    #[test]
    fn reads_the_page_line() {
        let line = format!(
            "page url {} {}\n",
            hexed("https://x.test/?t=1 2"),
            hexed("body{}")
        );
        assert_eq!(
            parse_page(&line).unwrap(),
            (
                Location::Url("https://x.test/?t=1 2".into()),
                "body{}".into()
            )
        );
        let (location, css) =
            parse_page(&format!("page file {} \n", hexed("/tmp/a b.html"))).unwrap();
        assert_eq!(location, Location::File(PathBuf::from("/tmp/a b.html")));
        assert_eq!(css, "");
        assert_eq!(encode_path_segment(b"a b #1?.html"), "a%20b%20%231%3F.html");
        for bad in [
            "",
            "page url zz \n",
            "page ftp 61 \n",
            "page url 6 \n",
            "page url 61\n",
        ] {
            assert!(parse_page(bad).is_err(), "{bad:?}");
        }
    }

    fn hexed(text: &str) -> String {
        text.bytes().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn decodes_audio_messages() {
        let samples: Vec<u8> = [0.5f32, -0.5]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let message = format!(
            "44100:{}",
            base64::engine::general_purpose::STANDARD.encode(&samples)
        );
        assert_eq!(
            decode_audio(&message),
            Some(DecodedAudio {
                rate: 44100,
                timing: None,
                bytes: samples.clone(),
            })
        );
        assert_eq!(
            decode_audio(&message.replacen("44100:", "48000@12500:", 1)),
            Some(DecodedAudio {
                rate: 48000,
                timing: Some((false, 12_500)),
                bytes: samples,
            })
        );
        assert_eq!(decode_audio("48000@bad:"), None);
        assert_eq!(decode_audio("48000:@@"), None);
        // Rates a page may claim but isocastd won't resample, and more
        // than a second of sound in one message.
        let pair = base64::engine::general_purpose::STANDARD.encode([0u8; 8]);
        assert_eq!(decode_audio(&format!("1:{pair}")), None);
        assert_eq!(decode_audio(&format!("7999:{pair}")), None);
        assert_eq!(decode_audio(&format!("192001:{pair}")), None);
        assert_eq!(decode_audio(&format!("4294967295:{pair}")), None);
        assert!(decode_audio(&format!("8000:{pair}")).is_some());
        let second = base64::engine::general_purpose::STANDARD.encode(vec![0u8; 8000 * 8]);
        assert!(decode_audio(&format!("8000:{second}")).is_some());
        let over = base64::engine::general_purpose::STANDARD.encode(vec![0u8; 8000 * 8 + 8]);
        assert_eq!(decode_audio(&format!("8000:{over}")), None);
        assert_eq!(decode_audio("no-colon"), None);
        // Not whole stereo f32 frames.
        assert_eq!(
            decode_audio(&format!(
                "48000:{}",
                base64::engine::general_purpose::STANDARD.encode([1, 2, 3])
            )),
            None
        );
    }

    #[test]
    fn frame_records_carry_size_and_zero_reused_pixels() {
        let mut record = vec![0xEE; 24];
        let ptr = record.as_ptr();
        blank_frame(&mut record, 2, 1);
        assert_eq!(record.as_ptr(), ptr);
        assert_eq!(&record[..4], b"FRAM");
        assert_eq!(u32::from_le_bytes(record[4..8].try_into().unwrap()), 16);
        assert_eq!(u32::from_le_bytes(record[8..12].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(record[12..16].try_into().unwrap()), 1);
        assert_eq!(&record[16..], &[0; 8]);
    }

    #[test]
    fn pacer_skips_missed_ticks_after_a_stall() {
        let start = Instant::now();
        let pacer = Pacer {
            start: Cell::new(start),
            fps: 60,
            tick: Cell::new(0),
            scheduled: Cell::new(false),
            busy: Cell::new(false),
            cleared: Cell::new(false),
            frame: RefCell::new(Vec::new()),
            warned: Cell::new(false),
            errors: Cell::new(0),
            load_started: Cell::new(start),
            last_beat: Cell::new(start),
            painting: None,
        };
        let delay = pacer.next_delay_at(start + Duration::from_secs(10));
        assert!(delay > Duration::ZERO && delay <= Duration::from_millis(17));
        assert_eq!(pacer.tick.get(), 601);
    }

    #[test]
    fn out_prioritizes_control_keeps_latest_frame_and_patches_age() {
        use std::sync::{Arc, Condvar, Mutex};
        struct Gate {
            open: bool,
            entered: bool,
            records: Vec<Vec<u8>>,
        }
        struct Sink(Arc<(Mutex<Gate>, Condvar)>);
        impl Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let (lock, cv) = &*self.0;
                let mut gate = lock.lock().unwrap();
                gate.entered = true;
                cv.notify_all();
                while !gate.open {
                    gate = cv.wait(gate).unwrap();
                }
                gate.records.push(buf.to_vec());
                cv.notify_all();
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let shared = Arc::new((
            Mutex::new(Gate {
                open: false,
                entered: false,
                records: Vec::new(),
            }),
            Condvar::new(),
        ));
        let out = Out::start(Sink(shared.clone()), || {});
        // Park the writer inside the first beat.
        out.send_beat();
        {
            let (lock, cv) = &*shared;
            let mut gate = lock.lock().unwrap();
            while !gate.entered {
                gate = cv.wait(gate).unwrap();
            }
        }
        let make_frmt = |fill: u8| {
            let mut r = make_record(b"FRMT", 16);
            r.extend_from_slice(&1u32.to_le_bytes());
            r.extend_from_slice(&1u32.to_le_bytes());
            r.extend_from_slice(&0u32.to_le_bytes());
            r.extend_from_slice(&[fill; 4]);
            r
        };
        let timing = FrameTiming {
            captured: Instant::now(),
            base_age_us: 1_000,
        };
        let old = make_frmt(1);
        let old_ptr = old.as_ptr();
        assert_eq!(out.send_frame(old, Some(timing)), FrameOutcome::Queued);
        assert_eq!(
            out.send_frame(make_frmt(2), Some(timing)),
            FrameOutcome::Replaced
        );
        // Evicted buffer is immediately recycled.
        let buf = out.buffer();
        assert_eq!(buf.as_ptr(), old_ptr);
        let mut reset = make_record(b"AUDI", 4);
        reset.extend_from_slice(&48_000u32.to_le_bytes());
        let mut sample = make_record(b"AUDT", 21);
        sample.extend_from_slice(&[0; 21]);
        out.send_audio(reset);
        out.send_audio(sample);
        let mut page = make_record(b"PAGE", 2);
        page.extend_from_slice(b"ok");
        out.send_page(page);
        std::thread::sleep(Duration::from_millis(15));
        {
            let (lock, cv) = &*shared;
            let mut gate = lock.lock().unwrap();
            gate.open = true;
            cv.notify_all();
            while gate.records.len() < 5 {
                gate = cv.wait(gate).unwrap();
            }
            let tags: Vec<&[u8]> = gate.records.iter().map(|r| &r[..4]).collect();
            assert_eq!(tags, [&b"REDY"[..], b"AUDI", b"AUDT", b"PAGE", b"FRMT"]);
            assert_eq!(&gate.records[4][20..], &[2; 4]);
            let age = u32::from_le_bytes(gate.records[4][16..20].try_into().unwrap());
            assert!(age >= 10_000, "age_us did not include queue wait: {age}");
        }
        out.fail(fail_record("boom"));
        assert!(out.is_closed());
        assert_eq!(&shared.0.lock().unwrap().records[5][..4], b"FAIL");
    }

    #[test]
    fn file_folder_refuses_root_and_home_and_warns_on_broad_folders() {
        let home = Path::new("/home/alex");
        assert!(check_file_folder(Path::new("/overlay.html"), Some(home)).is_err());
        assert!(check_file_folder(Path::new("/sub/../overlay.html"), Some(home)).is_err());
        assert!(check_file_folder(Path::new("/"), Some(home)).is_err());
        assert!(check_file_folder(Path::new("/home/alex/overlay.html"), Some(home)).is_err());
        assert!(check_file_folder(Path::new("/home/alex/sub/../a.html"), Some(home)).is_err());
        for name in ["Downloads", "Desktop", "Documents"] {
            let page = home.join(name).join("overlay.html");
            assert_eq!(check_file_folder(&page, Some(home)).unwrap(), Some(name));
        }
        assert_eq!(
            check_file_folder(Path::new("/home/alex/Downloads/ov/index.html"), Some(home)).unwrap(),
            None
        );
        assert_eq!(
            check_file_folder(Path::new("/tmp/green.html"), Some(home)).unwrap(),
            None
        );
        assert_eq!(
            check_file_folder(Path::new("/tmp/run-1/gap.html"), Some(home)).unwrap(),
            None
        );
    }

    #[test]
    fn file_scope_confines_reads_and_blocks_traversal_symlinks_and_fifos() {
        use std::io::Read as _;
        let base =
            std::env::temp_dir().join(format!("isocast-browser-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let overlay = base.join("overlay");
        let sub = overlay.join("sub");
        let outside = base.join("overlay-other");
        let fake_home = base.join("home");
        let downloads = fake_home.join("Downloads");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&downloads).unwrap();

        let entry = overlay.join("page #1.html");
        std::fs::write(&entry, b"<h1>hi</h1>").unwrap();
        std::fs::write(sub.join("app.mjs"), b"export const x = 1;").unwrap();
        std::fs::write(outside.join("secret.txt"), b"top-secret").unwrap();
        std::fs::write(fake_home.join("root.html"), b"home").unwrap();
        std::fs::write(downloads.join("dl.html"), b"dl").unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), overlay.join("escape.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, overlay.join("escape-dir")).unwrap();
        std::os::unix::fs::symlink(sub.join("app.mjs"), overlay.join("in-root.mjs")).unwrap();
        std::os::unix::fs::symlink(fake_home.join("root.html"), overlay.join("to-home.html"))
            .unwrap();
        let fifo = overlay.join("pipe");
        let c_fifo = CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c_fifo` is NUL-terminated.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo: {}", std::io::Error::last_os_error());

        // Real `$HOME` (and a symlink into it) is refused; `Downloads` warns.
        assert!(FileScope::new(&fake_home.join("root.html"), false, Some(&fake_home)).is_err());
        assert!(FileScope::new(&overlay.join("to-home.html"), false, Some(&fake_home)).is_err());
        assert!(FileScope::new(&fifo, false, Some(&fake_home)).is_err());
        assert!(FileScope::new(&sub, false, Some(&fake_home)).is_err());
        let (_, dl_warn) =
            FileScope::new(&downloads.join("dl.html"), false, Some(&fake_home)).unwrap();
        assert_eq!(dl_warn, Some("Downloads"));

        // `file://` URL resolves to the custom scheme and keeps query/fragment.
        let file_url = format!(
            "file://localhost{}/page%20%231.html?k=1#top",
            overlay.display()
        );
        let target = resolve_target(&Location::Url(file_url), false, Some(&fake_home)).unwrap();
        assert_eq!(
            target.uri,
            "isocast-file://localhost/page%20%231.html?k=1#top"
        );
        assert_eq!(target.warning, None);
        assert_eq!(target.nav_policy, NavPolicy::LocalFolder);
        let scope = target.file_scope.unwrap();

        let mut opened = scope.open_uri(&target.uri).unwrap();
        assert_eq!(opened.mime, "text/html; charset=utf-8");
        let mut body = String::new();
        opened.file.read_to_string(&mut body).unwrap();
        assert_eq!(body, "<h1>hi</h1>");

        // Overwriting the file on disk is visible on the next open (reload).
        std::fs::write(&entry, b"<h1>v2</h1>").unwrap();
        body.clear();
        scope
            .open_uri(&target.uri)
            .unwrap()
            .file
            .read_to_string(&mut body)
            .unwrap();
        assert_eq!(body, "<h1>v2</h1>");

        // Sibling subdirectory and in-root symlink succeed.
        assert_eq!(
            scope
                .open_uri("isocast-file://localhost/sub/app.mjs")
                .unwrap()
                .mime,
            "text/javascript; charset=utf-8"
        );
        assert!(
            scope
                .open_uri("isocast-file://localhost/in-root.mjs")
                .is_ok()
        );

        // Traversal, encoded separators, NULs, wrong hosts, and symlink escapes fail.
        for bad in [
            "isocast-file://localhost/../overlay-other/secret.txt",
            "isocast-file://localhost/%2e%2e/overlay-other/secret.txt",
            "isocast-file://localhost/..%2foverlay-other/secret.txt",
            "isocast-file://localhost/sub/../page%20%231.html",
            "isocast-file://localhost/./page%20%231.html",
            "isocast-file://localhost/sub%5capp.mjs",
            "isocast-file://localhost/page%00.html",
            "isocast-file://evil/page%20%231.html",
            "isocast-file://localhost:80/page%20%231.html",
            "isocast-file:///etc/passwd",
            "isocast-file://localhost/escape.txt",
            "isocast-file://localhost/escape-dir/secret.txt",
        ] {
            assert_eq!(
                scope.open_uri(bad).unwrap_err(),
                ScopeError::Forbidden,
                "{bad}"
            );
        }
        assert_eq!(
            scope
                .open_uri("isocast-file://localhost//etc/passwd")
                .unwrap_err(),
            ScopeError::InvalidUri
        );
        assert_eq!(
            scope
                .open_uri("isocast-file://localhost/bad%ZZ")
                .unwrap_err(),
            ScopeError::InvalidUri
        );
        assert_eq!(
            scope
                .open_uri("isocast-file://localhost/etc/passwd")
                .unwrap_err(),
            ScopeError::NotFound
        );
        assert_eq!(
            scope.open_uri("isocast-file://localhost/pipe").unwrap_err(),
            ScopeError::NotRegularFile
        );
        assert_eq!(
            scope.open_uri("isocast-file://localhost/sub").unwrap_err(),
            ScopeError::NotRegularFile
        );
        assert_eq!(
            scope.open_uri("isocast-file://localhost/").unwrap_err(),
            ScopeError::NotRegularFile
        );
        if Path::new("/etc/passwd").exists() {
            std::os::unix::fs::symlink("/etc/passwd", overlay.join("passwd")).unwrap();
            assert_eq!(
                scope
                    .open_uri("isocast-file://localhost/passwd")
                    .unwrap_err(),
                ScopeError::Forbidden
            );
        }

        // `OwnPage` (`single_file`) serves only its own entry file, never
        // siblings, and refuses if the entry is swapped for a symlink.
        let (own_scope, own_warn) = FileScope::new(&entry, true, Some(&fake_home)).unwrap();
        assert_eq!(own_warn, None);
        assert!(
            own_scope
                .open_uri("isocast-file://localhost/page%20%231.html?v=1")
                .is_ok()
        );
        assert_eq!(
            own_scope
                .open_uri("isocast-file://localhost/sub/app.mjs")
                .unwrap_err(),
            ScopeError::Forbidden
        );
        std::fs::remove_file(&entry).unwrap();
        std::os::unix::fs::symlink(sub.join("app.mjs"), &entry).unwrap();
        assert_eq!(
            own_scope
                .open_uri("isocast-file://localhost/page%20%231.html")
                .unwrap_err(),
            ScopeError::Forbidden
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn file_urls_nav_policy_and_mime_types() {
        assert_eq!(
            parse_file_url("file:///tmp/ov/a%20b.html?x=1#y").unwrap(),
            (PathBuf::from("/tmp/ov/a b.html"), "?x=1#y")
        );
        for bad in [
            "file:/tmp/a.html",
            "file://",
            "file://remote/tmp/a.html",
            "file:///tmp/a%00.html",
            "file:///tmp/a%2",
        ] {
            assert!(parse_file_url(bad).is_err(), "{bad}");
        }
        assert!(resolve_target(&Location::Url("javascript:alert(1)".into()), false, None).is_err());
        assert!(resolve_target(&Location::Url("data:text/html,hi".into()), false, None).is_err());

        assert!(NavPolicy::Remote.allows("https://example.test/"));
        assert!(NavPolicy::Remote.allows("about:blank"));
        assert!(!NavPolicy::Remote.allows("file:///etc/passwd"));
        assert!(!NavPolicy::Remote.allows("isocast-file://localhost/a.html"));

        assert!(NavPolicy::LocalFolder.allows("isocast-file://localhost/a.html"));
        assert!(NavPolicy::LocalFolder.allows("https://example.test/"));
        assert!(NavPolicy::LocalFolder.allows("about:srcdoc"));
        assert!(!NavPolicy::LocalFolder.allows("file:///etc/passwd"));
        assert!(!NavPolicy::LocalFolder.allows("isocast-file://localhost/../a.html"));
        assert!(!NavPolicy::LocalFolder.allows("javascript:void(0)"));

        let own = NavPolicy::OwnFile(OsString::from("chat.html"));
        assert!(own.allows("isocast-file://localhost/chat.html"));
        assert!(own.allows("isocast-file://localhost/chat.html#top"));
        assert!(own.allows("about:blank"));
        assert!(!own.allows("isocast-file://localhost/other.html"));
        assert!(!own.allows("https://example.test/"));
        assert!(!own.allows("file:///tmp/chat.html"));

        for (name, expected) in [
            ("index.HTML", "text/html; charset=utf-8"),
            ("style.css", "text/css; charset=utf-8"),
            ("mod.mjs", "text/javascript; charset=utf-8"),
            ("data.json", "application/json; charset=utf-8"),
            ("icon.svg", "image/svg+xml"),
            ("pic.png", "image/png"),
            ("font.woff2", "font/woff2"),
            ("code.wasm", "application/wasm"),
            ("beep.wav", "audio/wav"),
            ("clip.webm", "video/webm"),
            ("blob.unknown", "application/octet-stream"),
            ("noext", "application/octet-stream"),
        ] {
            assert_eq!(mime_type_for_path(Path::new(name)), expected, "{name}");
        }
    }
}
