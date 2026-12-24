//! Running process plugins: spawning them in a Seatbelt sandbox without
//! isocastd's privacy grants, and telling which process is at the other end
//! of a socket connection.
//!
//! The sandbox is a `sandbox-exec` profile. Apple deprecated sandbox-exec
//! but still ships and uses it; if it goes, plugins run unsandboxed and
//! `doctor` says so.

use std::ffi::{CStr, CString, OsStr, c_char, c_int};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// The program that applies a sandbox profile and runs a command in it.
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Whether plugins can be sandboxed on this Mac.
pub fn sandbox_available() -> bool {
    Path::new(SANDBOX_EXEC).exists()
}

/// The current user's home folder from the passwd database (`getpwuid_r`),
/// canonicalised when possible.
fn passwd_home() -> Option<PathBuf> {
    // SAFETY: `geteuid` and `sysconf` have no preconditions.
    let uid = unsafe { libc::geteuid() };
    let hint = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut cap = usize::try_from(hint).unwrap_or(4096).clamp(1024, 65_536);
    loop {
        let mut buf = vec![0u8; cap];
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `pwd` and `buf` are valid for the duration of the call and
        // `result` is only dereferenced when `getpwuid_r` succeeds and sets it.
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && cap < 65_536 {
            cap = (cap * 2).min(65_536);
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        // SAFETY: `result` points to the initialised `pwd` entry; `pw_dir`
        // points into `buf`, which is still alive until `bytes` is copied.
        let dir = unsafe { (*result).pw_dir };
        if dir.is_null() {
            return None;
        }
        let bytes = unsafe { CStr::from_ptr(dir) }.to_bytes();
        let path = PathBuf::from(OsStr::from_bytes(bytes));
        if !path.is_absolute() {
            return None;
        }
        return Some(path.canonicalize().unwrap_or(path));
    }
}

/// The current user's home folder: `HOME` when set to an absolute path,
/// falling back to `getpwuid_r`.
pub(crate) fn user_home() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && home.is_absolute()
    {
        return Some(home.canonicalize().unwrap_or(home));
    }
    passwd_home()
}

/// What a plugin's process may touch. Every path must be canonical
/// (`/private/tmp`, not `/tmp`): Seatbelt matches resolved paths.
#[derive(Debug, Clone, Default)]
pub struct Sandbox {
    /// The user's home folder, unreadable but for `readable`.
    pub home: PathBuf,
    /// Folders and files it may read inside the home folder: its own
    /// folders and the files it was granted.
    pub readable: Vec<PathBuf>,
    /// Folders it may write in (its data folder).
    pub writable: Vec<PathBuf>,
    /// Programs it may run, and folders whose programs it may run (its own
    /// folder, its interpreter's installation).
    pub programs: Vec<PathBuf>,
    pub program_folders: Vec<PathBuf>,
    /// The socket it reaches isocastd on: the only one it may connect to.
    pub socket: PathBuf,
    /// It may connect anywhere on the network. Without it, it can only
    /// serve (accept connections), and reach isocastd on its socket.
    pub network: bool,
    /// The recordings folders, and what it may do in them (`permissions.
    /// recordings`): nothing (unreadable even outside the home folder),
    /// read, or read and create new files inside their project folders.
    pub recordings: Vec<PathBuf>,
    pub recordings_access: Recordings,
    /// Folders in the recordings folders named like project folders that
    /// aren't (no `.isocast-project.json`): no writing in them either.
    pub not_projects: Vec<PathBuf>,
}

/// A project folder's name as a regex: `<YYYY-MM-DD HH-MM-SS> <name>`.
const PROJECT_NAME: &str =
    "[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9] [0-9][0-9]-[0-9][0-9]-[0-9][0-9] [^/]+";

/// What a plugin may do in the recordings folders.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Recordings {
    /// Nothing: not even read.
    #[default]
    None,
    Read,
    /// Read, and create new files (and folders) inside a folder in a
    /// recordings folder (a project's). Seatbelt's `file-write-create`
    /// alone allows making a file and writing it through the handle that
    /// made it, but not opening an existing file for writing, renaming,
    /// deleting, or hard-linking one: existing media can't be changed.
    Write,
}

/// Mach services a plugin may not look up: privacy-protected devices and
/// data (whose servers would check isocastd's grants, or prompt), the
/// screen and windows, other apps (Launch Services, Apple events), the
/// clipboard and the keychain.
const DENIED_SERVICES: &[&str] = &[
    "com.apple.tccd",
    "com.apple.tccd.system",
    "com.apple.windowserver.active",
    "com.apple.replayd",
    "com.apple.coreservices.launchservicesd",
    "com.apple.lsd.mapdb",
    "com.apple.lsd.modifydb",
    "com.apple.lsd.open",
    "com.apple.lsd.openurl",
    "com.apple.coreservices.appleevents",
    "com.apple.pasteboard.1",
    "com.apple.SecurityServer",
    "com.apple.secd",
    "com.apple.securityd",
    "com.apple.nsurlsessiond",
    "com.apple.accountsd.accountmanager",
    "com.apple.audio.audiohald",
    "com.apple.audio.coreaudiod",
    "com.apple.cmio.registerassistantservice",
    "com.apple.cmio.AppleCameraAssistant",
    "com.apple.cmio.VDCAssistant",
    "com.apple.cmio.IIDCVideoAssistant",
    "com.apple.cmio.AVCAssistant",
    "com.apple.applecamerad",
    "com.apple.locationd.registration",
    "com.apple.contactsd.persistence",
];

/// Mach service name prefixes a plugin may not look up (keychain/security,
/// background URL sessions, camera/CMIO, screen replay, and accounts).
const DENIED_SERVICE_PREFIXES: &[&str] = &[
    "com.apple.secd.",
    "com.apple.securityd.",
    "com.apple.nsurlsessiond.",
    "com.apple.cmio.",
    "com.apple.replayd.",
    "com.apple.accountsd.",
];

impl Sandbox {
    /// The Seatbelt profile.
    pub fn profile(&self) -> String {
        let mut out = String::from("(version 1)\n(allow default)\n");
        let list_allow = |paths: &[PathBuf], filter: &str| -> String {
            paths
                .iter()
                .filter(|path| safe_path(path))
                .map(|path| format!(" ({filter} {})", quote(path)))
                .collect()
        };
        // Deny filters never drop a path containing control characters:
        // `quote` turns it into `""`, which makes `sandbox-exec` fail closed.
        let list_deny = |paths: &[PathBuf], filter: &str| -> String {
            paths
                .iter()
                .map(|path| format!(" ({filter} {})", quote(path)))
                .collect()
        };
        let home = if self.home.is_absolute() {
            self.home.clone()
        } else {
            passwd_home().unwrap_or_default()
        };
        // The home folder, mounted volumes and shared user folder: unreadable
        // but for the plugin's own folders, granted files and interpreter;
        // their parent folders can be looked at (not listed), so paths resolve.
        out.push_str(&format!(
            ";; The home folder and external volumes are unreadable unless granted.\n\
             (deny file-read* (subpath {}))\n\
             (deny file-read* (subpath \"/Volumes\") (subpath \"/Users/Shared\"))\n",
            quote(&home)
        ));
        let mut readable = Vec::new();
        let push_unique = |target: &mut Vec<PathBuf>, path: &Path| {
            if safe_path(path) && !target.iter().any(|p| p == path) {
                target.push(path.to_path_buf());
            }
        };
        for path in &self.readable {
            push_unique(&mut readable, path);
        }
        if self.recordings_access != Recordings::None {
            for path in &self.recordings {
                push_unique(&mut readable, path);
            }
        }
        for path in self.writable.iter().chain(&self.program_folders) {
            push_unique(&mut readable, path);
        }
        let mut read_literals = Vec::new();
        for path in &self.programs {
            push_unique(&mut read_literals, path);
        }
        let in_denied_root = |path: &Path| {
            (!home.as_os_str().is_empty() && path.starts_with(&home))
                || path.starts_with("/Volumes")
                || path.starts_with("/Users/Shared")
        };
        let mut parents: Vec<PathBuf> = Vec::new();
        for path in readable
            .iter()
            .chain(&read_literals)
            .chain(std::slice::from_ref(&self.socket))
        {
            if !safe_path(path) {
                continue;
            }
            for parent in path.ancestors().skip(1) {
                if in_denied_root(parent) {
                    push_unique(&mut parents, parent);
                }
            }
        }
        if safe_path(&self.socket) && in_denied_root(&self.socket) {
            push_unique(&mut parents, &self.socket);
        }
        let read_filters = format!(
            "{}{}",
            list_allow(&readable, "subpath"),
            list_allow(&read_literals, "literal"),
        );
        if !read_filters.is_empty() {
            out.push_str(&format!("(allow file-read*{read_filters})\n"));
        }
        if !parents.is_empty() {
            out.push_str(&format!(
                "(allow file-read-metadata{})\n",
                list_allow(&parents, "literal")
            ));
        }
        if self.recordings_access == Recordings::None && !self.recordings.is_empty() {
            // Later rules win in Seatbelt: emit after `allow file-read*` so a
            // broader parent `files` grant cannot expose recordings.
            out.push_str(&format!(
                ";; Recordings: not granted, so unreadable wherever they are.\n\
                 (deny file-read*{})\n",
                list_deny(&self.recordings, "subpath")
            ));
        }
        out.push_str(&format!(
            ";; Writes only in its data folder.\n\
             (deny file-write*)\n\
             (allow file-write*{} (literal \"/dev/null\") (literal \"/dev/dtracehelper\") \
             (literal \"/dev/tty\"))\n",
            list_allow(&self.writable, "subpath")
        ));
        if !self.recordings.is_empty() {
            // Guard against a broader `writable` ancestor, and never allow
            // hard links: a second name outlives deleting a recording.
            let roots = list_deny(&self.recordings, "subpath");
            out.push_str(&format!(
                ";; Recordings: never freely writable or hard-linked.\n\
                 (deny file-write*{roots})\n\
                 (deny file-link{roots})\n",
            ));
        }
        if self.recordings_access == Recordings::Write {
            // Later rules win: plain files and folders inside a project
            // folder (named `<YYYY-MM-DD HH-MM-SS> …` as Isocast names them;
            // folders so named that aren't projects are listed in
            // `not_projects`), never links, and never the engine's own
            // files (manifests and their `.partial`s, project, lock and
            // probe files).
            let roots: Vec<String> = self
                .recordings
                .iter()
                .filter_map(|root| regex(root))
                .collect();
            if !roots.is_empty() {
                out.push_str(";; Recordings: new plain files inside project folders only.\n");
                out.push_str("(allow file-write-create (require-all (require-any");
                for root in &roots {
                    out.push_str(&format!(" (regex #\"^{root}/{PROJECT_NAME}/\")"));
                }
                out.push_str(") (vnode-type REGULAR-FILE DIRECTORY)))\n(deny file-write-create");
                for root in &roots {
                    out.push_str(&format!(
                        " (regex #\"^{root}/.*\\.session\\.json$\") \
                         (regex #\"^{root}/.*\\.partial$\") \
                         (regex #\"^{root}/.*\\.pointer\\.jsonl$\") \
                         (regex #\"^{root}/(.*/)?\\.isocast[^/]*$\")"
                    ));
                }
                out.push_str(&list_deny(&self.not_projects, "subpath"));
                out.push_str(")\n");
            }
        }
        let exec_filters = format!(
            "{}{}",
            list_allow(&self.programs, "literal"),
            list_allow(&self.program_folders, "subpath")
        );
        out.push_str(";; Programs: only its own command.\n(deny process-exec*)\n");
        if !exec_filters.is_empty() {
            out.push_str(&format!("(allow process-exec*{exec_filters})\n"));
        }
        out.push_str(
            ";; Network: serving pages, and its own socket to isocastd; connecting out only if \
             granted. (Seatbelt can't hold serving to loopback: `localhost` here also admits \
             a bind to 0.0.0.0, so a plugin binds 127.0.0.1 itself.)\n\
             (deny network*)\n\
             (allow network-bind network-inbound (local ip \"localhost:*\"))\n",
        );
        if safe_path(&self.socket) {
            out.push_str(&format!(
                "(allow network-outbound (literal {}))\n",
                quote(&self.socket)
            ));
        }
        if self.network {
            out.push_str(
                "(allow network-outbound (remote ip))\n\
                 (allow network-outbound (literal \"/private/var/run/mDNSResponder\"))\n",
            );
        }
        out.push_str(";; No camera, microphone, screen, other apps, clipboard or keychain.\n");
        out.push_str("(deny device-camera device-microphone)\n(deny mach-lookup");
        for service in DENIED_SERVICES {
            out.push_str(&format!(" (global-name \"{service}\")"));
        }
        for prefix in DENIED_SERVICE_PREFIXES {
            out.push_str(&format!(" (global-name-prefix \"{prefix}\")"));
        }
        out.push_str(")\n");
        out.push_str(
            ";; No preference writes, launchd jobs, app launches, or inspecting/signalling others.\n\
             (deny user-preference-write)\n\
             (deny job-creation lsopen appleevent-send authorization-right-obtain \
             distributed-notification-post)\n\
             (deny signal (target others))\n\
             (deny process-info* (target others))\n",
        );
        out
    }
}

fn has_control(path: &Path) -> bool {
    path.as_os_str().as_bytes().iter().any(u8::is_ascii_control)
}

fn safe_path(path: &Path) -> bool {
    !path.as_os_str().is_empty() && !has_control(path)
}

/// A path as the start of an SBPL regex (`#"..."`, where a quote can't
/// appear): None for a path with a quote, control char, or non-UTF-8 name.
fn regex(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    if text.is_empty() || text.contains('"') || text.chars().any(char::is_control) {
        return None;
    }
    let mut out = String::new();
    for c in text.chars() {
        if "\\.^$|?*+()[]{}".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    Some(out)
}

/// A path as an SBPL string. Paths with ASCII control characters become `""`
/// so `sandbox-exec` refuses the profile instead of mis-parsing a rule.
fn quote(path: &Path) -> String {
    if has_control(path) {
        return String::from("\"\"");
    }
    let text = path.to_string_lossy();
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// How to start a plugin's process.
pub struct Spawn<'a> {
    /// The program, as an absolute path.
    pub program: &'a Path,
    /// Its arguments (not the program itself).
    pub args: &'a [String],
    /// Its whole environment.
    pub env: &'a [(String, String)],
    /// The folder it runs in.
    pub cwd: &'a Path,
    /// Where its output goes (appended).
    pub log: &'a Path,
    /// Run it in this sandbox profile; unsandboxed if absent.
    pub profile: Option<&'a str>,
}

/// Start a plugin's process: in its own process group (so stopping it
/// stops what it started), with only stdin (/dev/null), stdout and stderr
/// (the log) open, default signal handling, and isocastd's responsibility
/// for it disclaimed, so macOS's privacy checks see the plugin itself
/// rather than isocastd and its camera, microphone and screen grants.
/// Returns its process id.
pub fn spawn(spawn: &Spawn) -> io::Result<u32> {
    let log = isocast_diagnostics::output::plugin_pipe(spawn.log)?;
    let null = std::fs::File::open("/dev/null")?;
    let cstring = |text: &[u8]| {
        CString::new(text).map_err(|_| io::Error::other("an argument or variable has a NUL byte"))
    };
    let mut argv: Vec<CString> = Vec::new();
    let path = match spawn.profile {
        Some(profile) => {
            argv.push(cstring(SANDBOX_EXEC.as_bytes())?);
            argv.push(cstring(b"-p")?);
            argv.push(cstring(profile.as_bytes())?);
            argv.push(cstring(b"--")?);
            cstring(SANDBOX_EXEC.as_bytes())?
        }
        None => cstring(spawn.program.as_os_str().as_bytes())?,
    };
    argv.push(cstring(spawn.program.as_os_str().as_bytes())?);
    for arg in spawn.args {
        argv.push(cstring(arg.as_bytes())?);
    }
    let env: Vec<CString> = spawn
        .env
        .iter()
        .map(|(key, value)| cstring(format!("{key}={value}").as_bytes()))
        .collect::<io::Result<_>>()?;
    let cwd = cstring(spawn.cwd.as_os_str().as_bytes())?;
    let mut argv_ptrs: Vec<*mut c_char> = argv.iter().map(|a| a.as_ptr().cast_mut()).collect();
    argv_ptrs.push(std::ptr::null_mut());
    let mut env_ptrs: Vec<*mut c_char> = env.iter().map(|e| e.as_ptr().cast_mut()).collect();
    env_ptrs.push(std::ptr::null_mut());

    // SAFETY: the attribute and file-action objects are initialised before
    // use and destroyed on every path below; every pointer handed to
    // posix_spawn (paths, argv, envp) outlives the call.
    unsafe {
        let mut actions: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
        let mut attr: libc::posix_spawnattr_t = std::ptr::null_mut();
        check(libc::posix_spawn_file_actions_init(&mut actions))?;
        if let Err(err) = check(libc::posix_spawnattr_init(&mut attr)) {
            libc::posix_spawn_file_actions_destroy(&mut actions);
            return Err(err);
        }
        let result = (|| -> io::Result<u32> {
            check(libc::posix_spawn_file_actions_adddup2(
                &mut actions,
                null.as_raw_fd(),
                0,
            ))?;
            check(libc::posix_spawn_file_actions_adddup2(
                &mut actions,
                log.as_raw_fd(),
                1,
            ))?;
            check(libc::posix_spawn_file_actions_adddup2(
                &mut actions,
                log.as_raw_fd(),
                2,
            ))?;
            check(libc::posix_spawn_file_actions_addchdir_np(
                &mut actions,
                cwd.as_ptr(),
            ))?;
            let flags = libc::POSIX_SPAWN_SETPGROUP
                | libc::POSIX_SPAWN_CLOEXEC_DEFAULT
                | libc::POSIX_SPAWN_SETSIGDEF
                | libc::POSIX_SPAWN_SETSIGMASK;
            check(libc::posix_spawnattr_setflags(&mut attr, flags as _))?;
            check(libc::posix_spawnattr_setpgroup(&mut attr, 0))?;
            let mut all: libc::sigset_t = 0;
            libc::sigfillset(&mut all);
            check(libc::posix_spawnattr_setsigdefault(&mut attr, &all))?;
            let mut none: libc::sigset_t = 0;
            libc::sigemptyset(&mut none);
            check(libc::posix_spawnattr_setsigmask(&mut attr, &none))?;
            disclaim(&mut attr)?;
            let mut pid: libc::pid_t = 0;
            check(libc::posix_spawn(
                &mut pid,
                path.as_ptr(),
                &actions,
                &attr,
                argv_ptrs.as_ptr(),
                env_ptrs.as_ptr(),
            ))?;
            Ok(pid as u32)
        })();
        libc::posix_spawnattr_destroy(&mut attr);
        libc::posix_spawn_file_actions_destroy(&mut actions);
        result
    }
}

/// Mark the process `attr` starts as responsible for itself, so macOS's
/// privacy checks (TCC) don't count it as isocastd. Private API in
/// libSystem, stable since macOS 10.14 and what browsers use for their
/// helpers (`isocast-client` launches isocastd the same way).
unsafe fn disclaim(attr: &mut libc::posix_spawnattr_t) -> io::Result<()> {
    unsafe extern "C" {
        fn responsibility_spawnattrs_setdisclaim(
            attrs: *mut libc::posix_spawnattr_t,
            disclaim: c_int,
        ) -> c_int;
    }
    // SAFETY: an initialised attribute object.
    check(unsafe { responsibility_spawnattrs_setdisclaim(attr, 1) })
}

fn check(code: c_int) -> io::Result<()> {
    match code {
        0 => Ok(()),
        code => Err(io::Error::from_raw_os_error(code)),
    }
}

/// The process at the other end of a Unix socket connection.
pub fn peer_pid(fd: RawFd) -> Option<u32> {
    let mut pid: libc::pid_t = 0;
    let mut size = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `size` bytes into `pid`.
    let code = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut size,
        )
    };
    (code == 0 && pid > 0).then_some(pid as u32)
}

/// A process's parent and when it started (seconds and microseconds since
/// 1970, which tell a process from a later one given the same id).
pub fn process_info(pid: u32) -> Option<(u32, (u64, u64))> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as c_int;
    // SAFETY: proc_pidinfo fills at most `size` bytes of `info`, and
    // returns how many it filled; the struct is only read when it is all
    // filled in.
    let filled = unsafe {
        libc::proc_pidinfo(
            pid as c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if filled != size {
        return None;
    }
    // SAFETY: filled in by proc_pidinfo above.
    let info = unsafe { info.assume_init() };
    Some((info.pbi_ppid, (info.pbi_start_tvsec, info.pbi_start_tvusec)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_quote_paths_and_grant_only_what_is_given() {
        let sandbox = Sandbox {
            home: "/Users/alex".into(),
            readable: vec!["/Users/alex/Library/Application Support/Isocast/plugins/deck".into()],
            writable: vec![
                "/Users/alex/Library/Application Support/Isocast/plugins/deck/data".into(),
            ],
            programs: vec!["/opt/homebrew/bin/python3".into()],
            program_folders: vec!["/opt/homebrew/Cellar/python@3.14/3.14.7".into()],
            socket: "/private/tmp/a \"b\".sock".into(),
            network: false,
            recordings: vec!["/Volumes/Media/Rec (1).x".into()],
            recordings_access: Recordings::None,
            not_projects: Vec::new(),
        };
        let profile = sandbox.profile();
        assert!(profile.contains("(deny file-read* (subpath \"/Users/alex\"))"));
        assert!(profile.contains(
            "(allow file-read-metadata (literal \"/Users/alex/Library/Application Support/Isocast/plugins\")"
        ));
        assert!(profile.contains("(literal \"/Users/alex\")"));
        assert!(
            profile
                .contains("(allow network-outbound (literal \"/private/tmp/a \\\"b\\\".sock\"))")
        );
        assert!(!profile.contains("(remote ip)"));
        // Recordings: unreadable without a grant, even outside home.
        assert!(profile.contains("(deny file-read* (subpath \"/Volumes/Media/Rec (1).x\"))"));
        assert!(!profile.contains("file-write-create"));
        let write = Sandbox {
            recordings_access: Recordings::Write,
            ..sandbox.clone()
        }
        .profile();
        assert!(write.contains("(allow file-read* "));
        assert!(write.contains(&format!(
            "(regex #\"^/Volumes/Media/Rec \\(1\\)\\.x/{PROJECT_NAME}/\")"
        )));
        assert!(write.contains("(vnode-type REGULAR-FILE DIRECTORY)"));
        assert!(profile.contains("(deny file-link (subpath \"/Volumes/Media/Rec (1).x\"))"));
        assert!(
            Sandbox {
                network: true,
                ..sandbox
            }
            .profile()
            .contains("(allow network-outbound (remote ip))")
        );
    }

    #[test]
    fn a_process_knows_its_parent() {
        let me = std::process::id();
        let (parent, started) = process_info(me).unwrap();
        // SAFETY: getppid has no preconditions.
        assert_eq!(parent, unsafe { libc::getppid() } as u32);
        assert!(started.0 > 0);
    }

    #[test]
    fn profile_hardening_rule_order_and_guards() {
        let sandbox = Sandbox {
            home: PathBuf::new(),
            readable: vec!["/Volumes/Media".into(), "/tmp/bad\npath".into()],
            writable: vec!["/Volumes/Media".into()],
            programs: Vec::new(),
            program_folders: Vec::new(),
            socket: "/private/tmp/isocast.sock".into(),
            network: false,
            recordings: vec!["/Volumes/Media/Rec".into()],
            recordings_access: Recordings::None,
            not_projects: Vec::new(),
        };
        let profile = sandbox.profile();
        // Empty `home` resolves via `getpwuid_r` instead of emitting `subpath ""`.
        assert!(!profile.contains("(deny file-read* (subpath \"\"))"));
        assert!(
            profile
                .contains("(deny file-read* (subpath \"/Volumes\") (subpath \"/Users/Shared\"))")
        );
        assert!(profile.contains("(allow file-read-metadata (literal \"/Volumes\"))"));
        // `Recordings::None` deny comes after `allow file-read*` so parent grants cannot override it.
        let allow_read = profile.find("(allow file-read* ").unwrap();
        let deny_rec = profile
            .find("(deny file-read* (subpath \"/Volumes/Media/Rec\"))")
            .unwrap();
        assert!(deny_rec > allow_read);
        // `writable` overlap is blocked by a later `deny file-write*`.
        let allow_write = profile.find("(allow file-write* ").unwrap();
        let deny_write = profile
            .find("(deny file-write* (subpath \"/Volumes/Media/Rec\"))")
            .unwrap();
        assert!(deny_write > allow_write);
        // Empty programs never emit a bare `(allow process-exec*)`.
        assert!(!profile.contains("(allow process-exec*"));
        // Control characters are excluded from allow rules.
        assert!(!profile.contains("bad\npath"));
        // Stopgap denies are present.
        assert!(profile.contains("(global-name \"com.apple.secd\")"));
        assert!(profile.contains("(global-name-prefix \"com.apple.securityd.\")"));
        assert!(profile.contains("(deny user-preference-write)"));
        assert!(profile.contains("(deny process-info* (target others))"));
        // `Recordings::Write` also denies `.pointer.jsonl`.
        let write = Sandbox {
            recordings_access: Recordings::Write,
            ..sandbox.clone()
        }
        .profile();
        assert!(write.contains("\\.pointer\\.jsonl$"));
        // Control char in a denied recordings path fails closed to `""`.
        let bad_deny = Sandbox {
            recordings: vec!["/Volumes/Media/Rec\n".into()],
            ..sandbox
        }
        .profile();
        assert!(bad_deny.contains("(deny file-read* (subpath \"\"))"));

        if sandbox_available() {
            let root = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("isocast-sb-{}", std::process::id()));
            let rec = root.join("recordings");
            std::fs::create_dir_all(&rec).unwrap();
            let secret = rec.join("take.mov");
            std::fs::write(&secret, b"secret").unwrap();
            let live = Sandbox {
                home: user_home().unwrap_or_else(|| "/Users/nobody".into()),
                readable: vec![root.clone()],
                programs: vec!["/usr/bin/true".into(), "/bin/cat".into()],
                socket: root.join("sock"),
                recordings: vec![rec],
                recordings_access: Recordings::None,
                ..Sandbox::default()
            }
            .profile();
            let ok = std::process::Command::new(SANDBOX_EXEC)
                .args(["-p", &live, "--", "/usr/bin/true"])
                .output()
                .unwrap();
            assert!(
                ok.status.success(),
                "sandbox-exec rejected profile: {}",
                String::from_utf8_lossy(&ok.stderr)
            );
            let denied = std::process::Command::new(SANDBOX_EXEC)
                .args(["-p", &live, "--", "/bin/cat"])
                .arg(&secret)
                .output()
                .unwrap();
            assert!(
                !denied.status.success(),
                "parent grant bypassed Recordings::None"
            );
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
