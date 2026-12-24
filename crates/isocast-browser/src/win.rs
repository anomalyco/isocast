//! The helper on Windows: see main.rs.
//!
//! The page lives in a WebView2 *composition controller*: WebView2 draws
//! into a Windows.UI.Composition visual this process owns, hosted in a tool
//! window placed outside every screen (it never shows, takes focus or
//! appears in the taskbar). Windows.Graphics.Capture captures that visual
//! (premultiplied BGRA, transparent where the page is); at the source's
//! frame rate the newest picture is read back, made straight-alpha and sent
//! as a `FRAM` record. A visual only produces pictures when it changes, so
//! a page that hasn't changed for a second sends a `REDY` beat instead.
//!
//! WebView2 runs its own browser, renderer and GPU processes (children of
//! this one, in isocastd's kill-on-close job). A renderer or browser that
//! dies or stops responding ends this helper with `FAIL`, and isocastd
//! starts a new one.

use std::cell::{Cell, RefCell};
use std::io::{BufRead, Write};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use crate::out::{FrameOutcome, FrameTiming, Out};
use base64::Engine as _;
use isocast_browser_protocol as protocol;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    AddScriptToExecuteOnDocumentCreatedCompletedHandler, CoTaskMemPWSTR,
    CoreWebView2EnvironmentOptions, CreateCoreWebView2CompositionControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, DownloadStartingEventHandler,
    LaunchingExternalUriSchemeEventHandler, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler,
    PermissionRequestedEventHandler, ProcessFailedEventHandler, ScriptDialogOpeningEventHandler,
    WebMessageReceivedEventHandler,
};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{Compositor, ContainerVisual, Visual};
use windows::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, E_POINTER, HANDLE, HANDLE_FLAG_INHERIT,
    HANDLE_FLAGS, HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, RECT, RO_E_CLOSED, STILL_ACTIVE,
    SetHandleInformation, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, IDXGIDevice,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, GetCurrentProcess,
    GetCurrentThreadId, GetExitCodeProcess, INFINITE, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, SetEvent, SetWaitableTimer,
    TIMER_ALL_ACCESS, TerminateProcess,
};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetSystemMetrics, MSG, MWMO_INPUTAVAILABLE,
    MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostThreadMessageW, QS_ALLINPUT,
    RegisterClassW, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWNOACTIVATE, ShowWindow,
    TranslateMessage, WM_APP, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
    WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{HRESULT, HSTRING, Interface, PCWSTR, PWSTR, w};
use windows_numerics::Vector2;

/// Where to get the runtime when it's missing.
const RUNTIME_LINK: &str = "https://go.microsoft.com/fwlink/p/?LinkId=2124703";
/// The script that routes a page's sound to `isocastAudio` (shared with
/// the macOS and Linux browser sources).
const AUDIO_SCRIPT: &str = include_str!("../../isocast-platform-macos/src/browser/audio.js");
/// How long WebView2 may take to start its browser and the page's view.
const START: Duration = Duration::from_secs(30);
/// While a page loads or shows a still picture (no new pictures), how often
/// isocastd hears it's alive, so it isn't taken for a hung one.
const BEAT: Duration = Duration::from_secs(1);
/// A page still loading after this fails, and isocastd restarts it.
const LOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// After `NavigationCompleted` with no WGC frame yet, wait this long before
/// emitting one transparent `FRAM` (avoids a blank flash on slow/WARP paints
/// while keeping empty/static pages from timing out).
const BLANK_AFTER_LOAD: Duration = Duration::from_millis(350);
/// Consecutive non-fatal capture errors before exiting with `FAIL`.
const MAX_CAPTURE_ERRORS: u32 = 30;
/// Chromium switches: pages play sound and run timers at full speed without
/// a click or a visible window (the window is outside every screen, which
/// Chromium would otherwise treat as hidden and throttle).
const BROWSER_ARGUMENTS: &str = "--autoplay-policy=no-user-gesture-required \
     --disable-features=CalculateNativeWinOcclusion \
     --disable-background-timer-throttling --disable-renderer-backgrounding \
     --disable-backgrounding-occluded-windows";
/// audio.js posts to WebKit's message handler: on WebView2, that is the
/// page's `chrome.webview.postMessage` (top frame only, as on macOS).
const AUDIO_SHIM: &str = "if (window === window.top && window.chrome && window.chrome.webview) { \
     window.webkit = window.webkit || {}; \
     window.webkit.messageHandlers = { isocastAudio: { postMessage: (m) => window.chrome.webview.postMessage(m) } }; \
     window.webkit.messageHandlers.isocastAudio.postMessage('48000:'); }\n";

/// Virtual host mapped to a local browser source's parent folder (or, for
/// `--own`, a private folder holding only the single entry file). Using
/// `.localhost` avoids a network DNS lookup (RFC 6761) while keeping an HTTPS
/// secure context and blocking all `file://` access.
const LOCAL_HOST: &str = "isocast-file.localhost";
const SENSITIVE_FOLDERS: [&str; 3] = ["Downloads", "Desktop", "Documents"];

struct Args {
    url: String,
    file_scope: Option<FileScope>,
    nav_policy: NavPolicy,
    warning: Option<&'static str>,
    width: u32,
    height: u32,
    fps: u32,
    css: String,
    audio: bool,
    /// One of Isocast's own pages: what it posts goes to isocastd.
    own: bool,
}

/// The page from the first line on stdin, the rest from the arguments.
fn parse_args() -> Result<Args, String> {
    let mut first = String::new();
    std::io::stdin()
        .read_line(&mut first)
        .map_err(|e| format!("reading the page from stdin: {e}"))?;
    let (location, css) = protocol::parse_page_line(&first)?;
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
    let target = resolve_target(&location, own, user_home().as_deref())?;
    Ok(Args {
        url: target.url,
        file_scope: target.file_scope,
        nav_policy: target.nav_policy,
        warning: target.warning,
        width,
        height,
        fps,
        css,
        audio,
        own,
    })
}

/// Duplicate stdout into a private, non-inheritable `File` (bypassing `std`'s
/// `LineWriter` newline scan on every frame) and redirect `STD_OUTPUT_HANDLE`
/// to `NUL` so DLLs and WebView2 child processes neither write into nor
/// inherit isocastd's record pipe.
fn take_stdout() -> Result<std::fs::File, String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle};
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5; // (DWORD)-11
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetStdHandle(n_std_handle: u32, h_handle: *mut core::ffi::c_void) -> i32;
    }
    let current = unsafe { GetCurrentProcess() };
    let original = HANDLE(std::io::stdout().as_raw_handle());
    let mut dup = HANDLE::default();
    // SAFETY: `DuplicateHandle` with `bInheritHandle = false` creates an
    // independent, non-inheritable handle owned solely by the returned `File`.
    unsafe {
        DuplicateHandle(
            current,
            original,
            current,
            &mut dup,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
    }
    .map_err(hr("duplicating stdout"))?;
    // Clear inheritance on the original handle without closing it (UCRT may
    // hold a cached copy in fd 1), and point `STD_OUTPUT_HANDLE` at `NUL`.
    unsafe {
        let _ = SetHandleInformation(original, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
    }
    if let Ok(nul) = std::fs::OpenOptions::new().write(true).open("NUL") {
        let nul_raw = nul.into_raw_handle();
        // SAFETY: called single-threaded at startup before any child spawn.
        unsafe {
            if SetStdHandle(STD_OUTPUT_HANDLE, nul_raw) == 0 {
                let _ = CloseHandle(HANDLE(nul_raw));
            }
        }
    }
    // SAFETY: `dup` is a freshly duplicated, uniquely owned handle.
    Ok(unsafe { std::fs::File::from_raw_handle(dup.0) })
}

#[derive(Debug, PartialEq, Eq)]
struct DecodedAudio {
    rate: u32,
    timing: Option<(bool, u64)>,
    bytes: Vec<u8>,
}

/// `rate[(@|+)end_us]:base64` from audio.js: the rate, optional page timing
/// `(resumed, end_us)` and the samples' raw bytes (interleaved stereo f32,
/// little-endian). The page can post anything there, so a rate isocastd would
/// refuse or more than a second of sound in one message is dropped, before
/// decoding.
fn decode_audio(message: &str) -> Option<DecodedAudio> {
    let (head, data) = message.split_once(':')?;
    let (rate, timing) = if let Some((rate, end_us)) = head.split_once('@') {
        (rate.parse().ok()?, Some((false, end_us.parse().ok()?)))
    } else if let Some((rate, end_us)) = head.split_once('+') {
        (rate.parse().ok()?, Some((true, end_us.parse().ok()?)))
    } else {
        (head.parse().ok()?, None)
    };
    if !protocol::AUDIO_RATES.contains(&rate) {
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

pub fn main() -> i32 {
    // The page's own background is transparent until it paints one; set
    // before spawning threads or initializing COM/WebView2 to avoid a flash.
    // SAFETY: the process is still single-threaded.
    unsafe { std::env::set_var("WEBVIEW2_DEFAULT_BACKGROUND_COLOR", "0") };
    let mut records = match take_stdout() {
        Ok(file) => file,
        Err(err) => {
            eprintln!("{err}");
            return 3;
        }
    };
    let args = match parse_args() {
        Ok(args) => args,
        Err(err) => {
            let _ = records
                .write_all(&protocol::fail(&err))
                .and_then(|_| records.flush());
            return 2;
        }
    };
    if let Some(folder) = args.warning {
        eprintln!(
            "warning: browser source loads from ~/{folder}; the page can read sibling files there (move the overlay into its own subfolder to isolate it)"
        );
    }
    let main_thread = unsafe { GetCurrentThreadId() };
    let out = Out::start(records, move || {
        // isocastd closed stdout: wake the STA loop for clean shutdown, and
        // terminate without concurrent DLL_PROCESS_DETACH if it is wedged.
        unsafe {
            let _ = PostThreadMessageW(main_thread, WM_APP, WPARAM(0), LPARAM(0));
        }
        std::thread::sleep(Duration::from_secs(2));
        unsafe {
            let _ = TerminateProcess(GetCurrentProcess(), 0);
        }
    });
    match run(&args, &out) {
        Ok(code) => code,
        Err(err) => {
            out.fail(protocol::fail(&err));
            3
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileScope {
    /// Canonical entry file path (kept verbatim so long paths still open).
    entry: PathBuf,
    /// Canonical parent folder without `\\?\`, for `SetVirtualHostNameToFolderMapping`.
    folder: PathBuf,
    /// Entry file name inside `folder` (and inside the `--own` staging folder).
    entry_name: String,
    /// `true` for Isocast's own self-contained pages (`--own`).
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
        let meta = std::fs::metadata(&resolved)
            .map_err(|e| format!("browser source file {}: {e}", path.display()))?;
        if !meta.file_type().is_file() {
            return Err(format!(
                "browser source file {} is not a regular file",
                path.display()
            ));
        }
        let warning = if single_file {
            None
        } else {
            check_file_folder(&resolved, home)?
        };
        let clean = strip_verbatim_prefix(&resolved);
        let Some(parent) = clean.parent() else {
            return Err(format!(
                "browser source file {} has no parent folder",
                path.display()
            ));
        };
        let Some(entry_name) = clean.file_name().and_then(|n| n.to_str()) else {
            return Err(format!(
                "browser source file {} has no UTF-8 file name",
                path.display()
            ));
        };
        Ok((
            Self {
                entry: resolved,
                folder: parent.to_path_buf(),
                entry_name: entry_name.to_string(),
                single_file,
            },
            warning,
        ))
    }

    fn nav_policy(&self) -> NavPolicy {
        if self.single_file {
            NavPolicy::OwnFile(self.entry_name.clone())
        } else {
            NavPolicy::LocalFolder
        }
    }
}

/// Navigation schemes allowed for top-level and subframe loads (`about:blank`
/// is used by `unload`; `file:` is never allowed because local pages are
/// served through `https://isocast-file.localhost`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum NavPolicy {
    Remote,
    LocalFolder,
    OwnFile(String),
}

impl NavPolicy {
    fn allows(&self, uri: &str) -> bool {
        if uri.eq_ignore_ascii_case("about:blank") {
            return true;
        }
        match self {
            Self::OwnFile(entry_name) => parse_local_entry_segment(uri)
                .is_some_and(|name| name.to_lowercase() == entry_name.to_lowercase()),
            Self::Remote => {
                uri.eq_ignore_ascii_case("about:srcdoc")
                    || (is_http_url(uri) && !is_local_host_url(uri))
            }
            Self::LocalFolder => uri.eq_ignore_ascii_case("about:srcdoc") || is_http_url(uri),
        }
    }
}

struct Target {
    url: String,
    file_scope: Option<FileScope>,
    nav_policy: NavPolicy,
    warning: Option<&'static str>,
}

fn resolve_target(
    location: &protocol::Location,
    own: bool,
    home: Option<&Path>,
) -> Result<Target, String> {
    let (path, suffix) = match location {
        protocol::Location::File(raw) => {
            let text = std::str::from_utf8(raw).map_err(|_| "the page's path isn't UTF-8")?;
            (PathBuf::from(text), "")
        }
        protocol::Location::Url(url) => {
            let Some((scheme, _)) = url.split_once(':') else {
                return Err("unsupported page URL scheme (expected http, https, or file)".into());
            };
            if scheme.eq_ignore_ascii_case("file") {
                parse_file_url(url)?
            } else if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
                if is_local_host_url(url) {
                    return Err(format!(
                        "browser source URL may not use reserved host {LOCAL_HOST}"
                    ));
                }
                return Ok(Target {
                    url: url.clone(),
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
    let url = virtual_host_url(&scope.entry_name, suffix);
    let nav_policy = scope.nav_policy();
    Ok(Target {
        url,
        file_scope: Some(scope),
        nav_policy,
        warning,
    })
}

fn user_home() -> Option<PathBuf> {
    if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(profile));
    }
    let mut full = std::env::var_os("HOMEDRIVE").filter(|v| !v.is_empty())?;
    let path = std::env::var_os("HOMEPATH").filter(|v| !v.is_empty())?;
    full.push(path);
    Some(PathBuf::from(full))
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let Some(rest) = raw.strip_prefix(r"\\?\") else {
        return path.to_path_buf();
    };
    if let Some(prefix) = rest.get(..4)
        && prefix.eq_ignore_ascii_case(r"UNC\")
    {
        PathBuf::from(format!(r"\\{}", &rest[4..]))
    } else {
        PathBuf::from(rest)
    }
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

fn normalize_windows_key(path: &Path) -> String {
    let clean = strip_verbatim_prefix(path);
    let mut text = clean.to_string_lossy().replace('/', "\\");
    while text.len() > 3 && text.ends_with('\\') {
        text.pop();
    }
    text.to_lowercase()
}

fn same_windows_path(a: &Path, b: &Path) -> bool {
    normalize_windows_key(a) == normalize_windows_key(b)
}

fn is_root_folder(folder: &Path) -> bool {
    folder.parent().is_none()
        || !folder
            .components()
            .any(|c| matches!(c, Component::Normal(_)))
}

/// Pure check on an already-resolved parent folder (no filesystem or SMB I/O).
fn check_resolved_folder(
    folder: &Path,
    display_path: &Path,
    home: Option<&Path>,
    sensitive_dirs: &[(&'static str, PathBuf)],
) -> Result<Option<&'static str>, String> {
    let folder = strip_verbatim_prefix(folder);
    if is_root_folder(&folder) {
        return Err(format!(
            "browser source cannot load {} directly from a drive or share root; put the page in its own folder so sibling files stay unreadable",
            display_path.display()
        ));
    }
    if let Some(home) = home
        && same_windows_path(&folder, home)
    {
        return Err(format!(
            "browser source cannot load {} directly from your home folder; put the page in its own folder so sibling files stay unreadable",
            display_path.display()
        ));
    }
    for (name, dir) in sensitive_dirs {
        if same_windows_path(&folder, dir) {
            return Ok(Some(*name));
        }
    }
    Ok(None)
}

/// Refuse mapping a drive/share root or `%USERPROFILE%`, and flag broad user
/// folders (`Downloads`, `Desktop`, `Documents`) for a warning without
/// breaking sibling-asset overlays stored there.
fn check_file_folder(path: &Path, home: Option<&Path>) -> Result<Option<&'static str>, String> {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let resolved = match abs.canonicalize() {
        Ok(canon) => strip_verbatim_prefix(&canon),
        Err(_) => normalize_lexical(&strip_verbatim_prefix(&abs)),
    };
    let Some(parent) = resolved.parent() else {
        return Err(format!(
            "browser source file {} has no parent folder",
            path.display()
        ));
    };
    let folder = match parent.canonicalize() {
        Ok(canon) => strip_verbatim_prefix(&canon),
        Err(_) => parent.to_path_buf(),
    };
    let resolved_home = home.map(|h| match h.canonicalize() {
        Ok(canon) => strip_verbatim_prefix(&canon),
        Err(_) => {
            let abs_home = std::path::absolute(h).unwrap_or_else(|_| h.to_path_buf());
            normalize_lexical(&strip_verbatim_prefix(&abs_home))
        }
    });
    let mut sensitive_dirs = Vec::new();
    if let Some(home) = &resolved_home {
        for name in SENSITIVE_FOLDERS {
            let dir = home.join(name);
            let dir = dir
                .canonicalize()
                .map(|c| strip_verbatim_prefix(&c))
                .unwrap_or(dir);
            sensitive_dirs.push((name, dir));
        }
    }
    check_resolved_folder(&folder, path, resolved_home.as_deref(), &sensitive_dirs)
}

/// Copy only the canonical `--own` entry file into an isolated folder inside
/// this helper's unique profile directory so `SetVirtualHostNameToFolderMapping`
/// never exposes sibling files from the entry's original folder.
fn stage_own_page(entry: &Path, stage_dir: &Path, file_name: &str) -> Result<(), String> {
    let canonical = std::fs::canonicalize(entry)
        .map_err(|e| format!("browser source file {}: {e}", entry.display()))?;
    if !same_windows_path(&canonical, entry) {
        return Err(format!(
            "browser source file {} changed target and was refused",
            entry.display()
        ));
    }
    std::fs::create_dir_all(stage_dir)
        .map_err(|e| format!("creating isolated page folder {}: {e}", stage_dir.display()))?;
    let mut src = std::fs::File::open(&canonical)
        .map_err(|e| format!("opening browser source file {}: {e}", entry.display()))?;
    let meta = src
        .metadata()
        .map_err(|e| format!("inspecting browser source file {}: {e}", entry.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "browser source file {} is not a regular file",
            entry.display()
        ));
    }
    let dest = stage_dir.join(file_name);
    let mut dst = std::fs::File::create(&dest)
        .map_err(|e| format!("staging browser source file {}: {e}", dest.display()))?;
    std::io::copy(&mut src, &mut dst)
        .map_err(|e| format!("copying browser source file {}: {e}", entry.display()))?;
    Ok(())
}

fn is_http_url(uri: &str) -> bool {
    uri.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

fn is_local_host_url(uri: &str) -> bool {
    let (base, _) = split_url_suffix(uri);
    let Some((_, rest)) = base.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '\\']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let host = host_port.split(':').next().unwrap_or("");
    host.eq_ignore_ascii_case(LOCAL_HOST)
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

fn virtual_host_url(entry_name: &str, suffix: &str) -> String {
    format!(
        "https://{LOCAL_HOST}/{}{suffix}",
        encode_path_segment(entry_name.as_bytes())
    )
}

fn parse_local_entry_segment(uri: &str) -> Option<String> {
    let (base, _) = split_url_suffix(uri);
    let (scheme, rest) = base.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let (host, raw_path) = rest.split_once('/')?;
    if !host.eq_ignore_ascii_case(LOCAL_HOST) || raw_path.is_empty() || raw_path.contains('/') {
        return None;
    }
    let bytes = percent_decode(raw_path)?;
    if bytes.iter().any(|&b| matches!(b, b'\0' | b'/' | b'\\')) {
        return None;
    }
    let name = String::from_utf8(bytes).ok()?;
    if name == "." || name == ".." {
        return None;
    }
    Some(name)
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
    let authority = &rest[..slash];
    let bytes = percent_decode(&rest[slash..])
        .ok_or_else(|| "browser source file URL has invalid percent-encoding".to_string())?;
    if bytes.contains(&0) {
        return Err("browser source file URL contains a NUL byte".into());
    }
    let decoded = String::from_utf8(bytes)
        .map_err(|_| "browser source file URL path isn't UTF-8".to_string())?;
    if authority.is_empty() || authority.eq_ignore_ascii_case("localhost") {
        let body = decoded.strip_prefix('/').unwrap_or(&decoded);
        let raw = body.as_bytes();
        let has_drive = raw.len() >= 3
            && raw[0].is_ascii_alphabetic()
            && raw[1] == b':'
            && matches!(raw[2], b'/' | b'\\');
        if !has_drive {
            return Err("browser source file URL must include a drive letter".into());
        }
        Ok((PathBuf::from(body.replace('/', "\\")), suffix))
    } else {
        let valid_host = authority != "."
            && authority != ".."
            && authority
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
        if !valid_host {
            return Err(format!(
                "browser source file URL host {authority:?} is not supported"
            ));
        }
        let body = decoded.replace('/', "\\");
        Ok((PathBuf::from(format!(r"\\{authority}{body}")), suffix))
    }
}

/// A JavaScript string literal of `text`.
fn js_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c == '\u{2028}' || c == '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", c as u32))
            }
            '<' => out.push_str("\\u003c"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A script that adds `css` as the page's last style sheet.
fn css_script(css: &str) -> String {
    format!(
        "(() => {{ const add = () => {{ const s = document.createElement('style'); \
         s.textContent = {}; (document.head || document.documentElement).appendChild(s); }}; \
         if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', add); \
         else add(); }})();",
        js_string(css)
    )
}

fn hr(context: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |err| format!("{context}: {err}")
}

fn wv(context: &str) -> impl Fn(webview2_com::Error) -> String + '_ {
    move |err| format!("{context}: {err:?}")
}

/// The installed WebView2 Runtime's version, or why there is none.
fn runtime_version() -> Result<String, String> {
    let mut version = PWSTR::null();
    let result =
        unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version) };
    let version = CoTaskMemPWSTR::from(version).to_string();
    match result {
        Ok(()) if !version.is_empty() => Ok(version),
        _ => Err(format!(
            "browser sources need the Microsoft Edge WebView2 Runtime, which isn't installed: \
             get it from {RUNTIME_LINK}"
        )),
    }
}

/// Best-effort removal of this helper's profile directory on clean exit
/// (killed helpers are cleaned up by the next helper's background sweep).
struct ProfileFolder(PathBuf);

impl Drop for ProfileFolder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn profile_nonce(attempt: u32) -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    hasher.write_i64(qpc_100ns().unwrap_or(0));
    hasher.write_u32(attempt);
    hasher.finish()
}

/// Parse `<pid>` (legacy) or `<pid>-<hex>` profile directory names.
fn parse_profile_pid(name: &str) -> Option<u32> {
    let pid_part = match name.split_once('-') {
        Some((pid, nonce)) if !nonce.is_empty() && nonce.bytes().all(|b| b.is_ascii_hexdigit()) => {
            pid
        }
        Some(_) => return None,
        None => name,
    };
    if pid_part.is_empty() || !pid_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    pid_part.parse::<u32>().ok()
}

fn is_live_helper(pid: u32, own_exe_name: Option<&str>) -> bool {
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return false;
    };
    let mut code = 0u32;
    let active =
        unsafe { GetExitCodeProcess(handle, &mut code) }.is_ok() && code == STILL_ACTIVE.0 as u32;
    let same_image = active && {
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        if unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        }
        .is_ok()
        {
            let path = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
            let file = Path::new(&path).file_name().and_then(|n| n.to_str());
            let expected = own_exe_name.unwrap_or("isocast-browser.exe");
            file.is_none_or(|name| name.eq_ignore_ascii_case(expected))
        } else {
            true
        }
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    same_image
}

fn sweep_profiles(root: &Path, self_pid: u32, own_name: &str) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let own_exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_owned));
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name == own_name {
            continue;
        }
        let Some(pid) = parse_profile_pid(name) else {
            continue;
        };
        let path = entry.path();
        let is_real_dir = path
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        if !is_real_dir {
            continue;
        }
        // Any other folder carrying our own PID belongs to a dead predecessor.
        if pid == self_pid || !is_live_helper(pid, own_exe.as_deref()) {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// This helper's WebView2 profile: a unique `<pid>-<nonce>` folder per
/// process (never reused on PID wrap), with orphaned folders swept in the
/// background so startup isn't delayed before `REDY`.
fn user_data_folder() -> Result<ProfileFolder, String> {
    let root = std::env::temp_dir().join("isocast-browser");
    std::fs::create_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;
    let self_pid = std::process::id();
    let mut created = None;
    for attempt in 0..8 {
        let name = format!("{self_pid}-{:016x}", profile_nonce(attempt));
        let folder = root.join(&name);
        match std::fs::create_dir(&folder) {
            Ok(()) => {
                created = Some((folder, name));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("{}: {err}", folder.display())),
        }
    }
    let (folder, own_name) = created.ok_or_else(|| {
        format!(
            "{}: could not create a unique profile folder",
            root.display()
        )
    })?;
    let _ = std::thread::Builder::new()
        .name("isocast-browser-sweep".into())
        .spawn(move || sweep_profiles(&root, self_pid, &own_name));
    Ok(ProfileFolder(folder))
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// The window hosting the page's visual: a tool window (no taskbar button,
/// never activated) outside every screen, unless `ISOCAST_BROWSER_WINDOW`
/// says `screen` (top left of the primary screen, to look at it) or
/// `cloaked` (on screen but cloaked by DWM).
fn host_window(width: u32, height: u32) -> Result<HWND, String> {
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None) }
        .map_err(hr("GetModuleHandleW"))?
        .into();
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: w!("IsocastBrowserPage"),
        ..Default::default()
    };
    unsafe { RegisterClassW(&class) };
    let mode = std::env::var("ISOCAST_BROWSER_WINDOW").unwrap_or_default();
    let (x, y) = match mode.as_str() {
        "screen" | "cloaked" => (0, 0),
        _ => unsafe {
            // Left of the leftmost screen, with a margin.
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN) - width as i32 - 1000,
                GetSystemMetrics(SM_YVIRTUALSCREEN),
            )
        },
    };
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            w!("IsocastBrowserPage"),
            w!("Isocast browser source"),
            WS_POPUP,
            x,
            y,
            width as i32,
            height as i32,
            None,
            None,
            Some(instance),
            None,
        )
    }
    .map_err(hr("creating the page's window"))?;
    if mode == "cloaked" {
        let cloak: i32 = 1;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CLOAK,
                (&cloak as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
        }
    }
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    Ok(hwnd)
}

/// A D3D11 device for reading pictures back: the GPU, else WARP.
fn d3d_device() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let mut last = String::new();
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        match create_device(driver) {
            Ok(device) => return Ok(device),
            Err(err) => last = err.to_string(),
        }
    }
    Err(format!(
        "no Direct3D 11 device for the page's pictures: {last}"
    ))
}

fn create_device(
    driver: D3D_DRIVER_TYPE,
) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None,
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    let device: ID3D11Device = device.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
    let context: ID3D11DeviceContext =
        context.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
    // The capture's free-threaded pool uses the device from its own thread.
    let multithread: ID3D11Multithread = context.cast()?;
    unsafe {
        let _ = multithread.SetMultithreadProtected(true);
    }
    Ok((device, context))
}

/// What the page's events tell the main loop.
struct PageState {
    /// A navigation is under way (nothing is sent until it completes).
    loading: Cell<bool>,
    /// `Navigate` was called and its `NavigationStarting` has not fired yet,
    /// so a stale `NavigationCompleted` from an older navigation is ignored.
    awaiting_start: Cell<bool>,
    /// `NavigationId` of the latest accepted `NavigationStarting`.
    nav_id: Cell<Option<u64>>,
    /// When the current navigation started.
    load_started: Cell<Instant>,
    /// When the latest matching `NavigationCompleted` fired.
    completed_at: Cell<Option<Instant>>,
    /// The page's processes failed: the reason, and the helper ends.
    failed: RefCell<Option<String>>,
}

impl PageState {
    fn begin_navigation(&self, now: Instant) {
        self.loading.set(true);
        self.awaiting_start.set(true);
        self.nav_id.set(None);
        self.load_started.set(now);
        self.completed_at.set(None);
    }
}

struct CaptureError {
    code: HRESULT,
    message: String,
}

impl CaptureError {
    fn new(context: &str, err: windows::core::Error) -> Self {
        Self {
            code: err.code(),
            message: format!("{context}: {err}"),
        }
    }

    fn is_fatal(&self) -> bool {
        matches!(
            self.code,
            DXGI_ERROR_DEVICE_REMOVED
                | DXGI_ERROR_DEVICE_RESET
                | DXGI_ERROR_DEVICE_HUNG
                | RO_E_CLOSED
        )
    }
}

/// Current QPC time in 100-nanosecond units, matching WGC's `SystemRelativeTime`.
fn qpc_100ns() -> Option<i64> {
    unsafe extern "system" {
        fn QueryPerformanceCounter(count: *mut i64) -> i32;
        fn QueryPerformanceFrequency(freq: *mut i64) -> i32;
    }
    let (mut ticks, mut freq) = (0i64, 0i64);
    unsafe {
        if QueryPerformanceCounter(&mut ticks) != 0
            && QueryPerformanceFrequency(&mut freq) != 0
            && freq > 0
        {
            return i64::try_from(i128::from(ticks) * 10_000_000 / i128::from(freq)).ok();
        }
    }
    None
}

/// The capture of the page's visual and its readback.
struct Capture {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    ready: HANDLE,
    arrived_token: i64,
    closed_token: i64,
    closed: Arc<AtomicBool>,
    /// Newest frame drained from the 3-slot pool while loading (held without
    /// readback so static pages that paint before `NavigationCompleted` still
    /// emit their picture once loading finishes).
    pending: RefCell<Option<Direct3D11CaptureFrame>>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
}

impl Capture {
    fn start(visual: &Visual, width: u32, height: u32) -> Result<Self, String> {
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            return Err("Windows.Graphics.Capture is unavailable on this desktop \
                 (browser sources need Windows 10 version 1903 or newer and a signed-in desktop)"
                .into());
        }
        let (device, context) = d3d_device()?;
        let dxgi: IDXGIDevice = device.cast().map_err(hr("IDXGIDevice"))?;
        let winrt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .and_then(|d| d.cast())
            .map_err(hr("CreateDirect3D11DeviceFromDXGIDevice"))?;
        let item = GraphicsCaptureItem::CreateFromVisual(visual)
            .map_err(hr("capturing the page's visual"))?;
        let size = SizeInt32 {
            Width: width as i32,
            Height: height as i32,
        };
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            3,
            size,
        )
        .map_err(hr("Direct3D11CaptureFramePool"))?;
        let session = pool
            .CreateCaptureSession(&item)
            .map_err(hr("CreateCaptureSession"))?;
        // Windows 10 2004+ and 11 only; older ones never draw either.
        let _ = session.SetIsCursorCaptureEnabled(false);
        let _ = session.SetIsBorderRequired(false);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging)) }
            .map_err(hr("the readback texture"))?;
        let staging = staging.ok_or("D3D11 returned no readback texture")?;
        let ready = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(hr("CreateEventW"))?;
        let raw_ready = ready.0 as usize;
        let arrived_token = match pool.FrameArrived(&TypedEventHandler::<
            Direct3D11CaptureFramePool,
            windows::core::IInspectable,
        >::new(move |_, _| {
            unsafe {
                let _ = SetEvent(HANDLE(raw_ready as *mut core::ffi::c_void));
            }
            Ok(())
        })) {
            Ok(token) => token,
            Err(err) => {
                unsafe {
                    let _ = CloseHandle(ready);
                }
                return Err(hr("FrameArrived")(err));
            }
        };
        let closed = Arc::new(AtomicBool::new(false));
        let closed_flag = closed.clone();
        let closed_token = match item.Closed(&TypedEventHandler::<
            GraphicsCaptureItem,
            windows::core::IInspectable,
        >::new(move |_, _| {
            closed_flag.store(true, Ordering::Release);
            Ok(())
        })) {
            Ok(token) => token,
            Err(err) => {
                let _ = pool.RemoveFrameArrived(arrived_token);
                let _ = session.Close();
                let _ = pool.Close();
                unsafe {
                    let _ = CloseHandle(ready);
                }
                return Err(hr("GraphicsCaptureItem::Closed")(err));
            }
        };
        if let Err(err) = session.StartCapture() {
            let _ = pool.RemoveFrameArrived(arrived_token);
            let _ = item.RemoveClosed(closed_token);
            let _ = session.Close();
            let _ = pool.Close();
            unsafe {
                let _ = CloseHandle(ready);
            }
            return Err(hr("StartCapture")(err));
        }
        Ok(Self {
            item,
            pool,
            session,
            ready,
            arrived_token,
            closed_token,
            closed,
            pending: RefCell::new(None),
            device,
            context,
            staging,
            width,
            height,
        })
    }

    /// Drain the WGC frame pool without readback, keeping only the newest
    /// frame so the 3-slot pool never drops a newer paint while loading.
    fn drain_pool(&self) -> Result<(), CaptureError> {
        loop {
            match self.pool.TryGetNextFrame() {
                Ok(frame) => {
                    let older = self.pending.borrow_mut().replace(frame);
                    if let Some(older) = older {
                        let _ = older.Close();
                    }
                }
                // An empty pool is S_OK with no frame.
                Err(err) if err.code().is_ok() => return Ok(()),
                Err(err) => return Err(CaptureError::new("reading the page's picture", err)),
            }
        }
    }

    /// Discard any retained or queued frames from an earlier page.
    fn clear_pending(&self) {
        let frame = self.pending.borrow_mut().take();
        if let Some(frame) = frame {
            let _ = frame.Close();
        }
        while let Ok(frame) = self.pool.TryGetNextFrame() {
            let _ = frame.Close();
        }
    }

    /// Fail if the capture item closed or the D3D11 device was removed/reset.
    fn check_health(&self) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("the page's capture item closed".into());
        }
        unsafe { self.device.GetDeviceRemovedReason() }
            .map_err(hr("the page's Direct3D 11 device was lost"))
    }

    /// The newest picture (including one retained while loading) as a `FRMT`
    /// record in `record`; `Ok(None)` if the visual hasn't changed.
    fn read(&self, record: &mut Vec<u8>) -> Result<Option<FrameTiming>, CaptureError> {
        self.drain_pool()?;
        let Some(frame) = self.pending.borrow_mut().take() else {
            return Ok(None);
        };
        // Video reference point: WGC `Direct3D11CaptureFrame::SystemRelativeTime()`
        // QPC (DWM composition vblank), carried to `isocastd` as `FRMT` `age_us`
        // (patched again in `Out` right before writing to include queue wait).
        let captured_100ns = frame.SystemRelativeTime().map(|t| t.Duration).ok();
        let copied = (|| -> windows::core::Result<(u32, u32)> {
            let content = frame.ContentSize()?;
            let (cw, ch) = (
                (content.Width.max(0) as u32).min(self.width),
                (content.Height.max(0) as u32).min(self.height),
            );
            if cw > 0 && ch > 0 {
                let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                let source: ID3D11Texture2D = unsafe { access.GetInterface() }?;
                unsafe {
                    self.context.CopySubresourceRegion(
                        &self.staging,
                        0,
                        0,
                        0,
                        0,
                        &source,
                        0,
                        Some(&D3D11_BOX {
                            left: 0,
                            top: 0,
                            front: 0,
                            right: cw,
                            bottom: ch,
                            back: 1,
                        }),
                    );
                }
            }
            Ok((cw, ch))
        })();
        let _ = frame.Close();
        let (cw, ch) = copied.map_err(|e| CaptureError::new("copying the page's picture", e))?;
        let pixels = protocol::timed_frame(record, self.width, self.height);
        if cw == 0 || ch == 0 {
            pixels.fill(0);
        } else {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                self.context
                    .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| CaptureError::new("reading the page's picture back", e))?;
                let row = self.width as usize * 4;
                let copy = cw as usize * 4;
                let pitch = mapped.RowPitch as usize;
                if cw == self.width && pitch == row {
                    let bytes = ch as usize * row;
                    let source = std::slice::from_raw_parts(mapped.pData as *const u8, bytes);
                    pixels[..bytes].copy_from_slice(source);
                } else {
                    for y in 0..ch as usize {
                        let source = std::slice::from_raw_parts(
                            (mapped.pData as *const u8).add(y * pitch),
                            copy,
                        );
                        let dst = &mut pixels[y * row..(y + 1) * row];
                        dst[..copy].copy_from_slice(source);
                        if copy < row {
                            dst[copy..].fill(0);
                        }
                    }
                }
                if ch < self.height {
                    pixels[ch as usize * row..].fill(0);
                }
                self.context.Unmap(&self.staging, 0);
            }
            // DWM composes premultiplied alpha.
            protocol::unpremultiply(pixels);
        }
        let captured = Instant::now();
        let base_age_us = captured_100ns
            .zip(qpc_100ns())
            .map(|(ts, now)| (now.saturating_sub(ts).max(0) / 10).min(500_000) as u64)
            .unwrap_or(0);
        Ok(Some(FrameTiming {
            captured,
            base_age_us,
        }))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.arrived_token);
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        if let Some(frame) = self.pending.get_mut().take() {
            let _ = frame.Close();
        }
        let _ = self.pool.Close();
        unsafe {
            let _ = CloseHandle(self.ready);
        }
    }
}

/// A drift-free schedule at the page's frame rate.
struct Pacer {
    start: Instant,
    fps: u32,
    tick: u64,
}

impl Pacer {
    fn due(&self) -> Instant {
        let ns = u128::from(self.tick.saturating_add(1)) * 1_000_000_000 / u128::from(self.fps);
        self.start + Duration::from_nanos(u64::try_from(ns).unwrap_or(u64::MAX))
    }
}

fn run(args: &Args, out: &Out) -> Result<i32, String> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(hr("CoInitializeEx"))?;
    }
    let version = runtime_version()?;
    eprintln!("WebView2 Runtime {version}");
    // Windows.UI.Composition needs a dispatcher queue on this thread.
    let _queue = unsafe {
        CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: std::mem::size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_STA,
        })
    }
    .map_err(hr("CreateDispatcherQueueController"))?;
    let (width, height) = (args.width, args.height);
    let hwnd = host_window(width, height)?;

    let compositor = Compositor::new().map_err(hr("Compositor"))?;
    let interop: ICompositorDesktopInterop =
        compositor.cast().map_err(hr("ICompositorDesktopInterop"))?;
    let target: DesktopWindowTarget = unsafe { interop.CreateDesktopWindowTarget(hwnd, false) }
        .map_err(hr("CreateDesktopWindowTarget"))?;
    let root: ContainerVisual = compositor
        .CreateContainerVisual()
        .map_err(hr("CreateContainerVisual"))?;
    root.SetSize(Vector2 {
        X: width as f32,
        Y: height as f32,
    })
    .map_err(hr("sizing the page's visual"))?;
    target.SetRoot(&root).map_err(hr("SetRoot"))?;

    let profile = user_data_folder()?;
    let webview_data = if args.file_scope.as_ref().is_some_and(|s| s.single_file) {
        let dir = profile.0.join("webview");
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        dir
    } else {
        profile.0.clone()
    };
    let options = CoreWebView2EnvironmentOptions::default();
    unsafe { options.set_additional_browser_arguments(BROWSER_ARGUMENTS.to_string()) };
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let started = Instant::now();
    let environment = {
        let (send, receive) = mpsc::channel();
        let folder = HSTRING::from(webview_data.as_os_str());
        CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| unsafe {
                CreateCoreWebView2EnvironmentWithOptions(
                    PCWSTR::null(),
                    &folder,
                    &options,
                    &handler,
                )
                .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |result, environment| {
                result?;
                let _ = send.send(environment.ok_or_else(|| windows::core::Error::from(E_POINTER)));
                Ok(())
            }),
        )
        .map_err(wv("starting WebView2"))?;
        receive
            .recv()
            .map_err(|_| "WebView2 didn't start".to_string())?
            .map_err(hr("starting WebView2"))?
    };
    let environment: ICoreWebView2Environment3 = environment.cast().map_err(hr(
        "this WebView2 Runtime is too old for browser sources (no composition hosting)",
    ))?;
    let composition = {
        let (send, receive) = mpsc::channel();
        CreateCoreWebView2CompositionControllerCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| unsafe {
                environment
                    .CreateCoreWebView2CompositionController(hwnd, &handler)
                    .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |result, controller| {
                result?;
                let _ = send.send(controller.ok_or_else(|| windows::core::Error::from(E_POINTER)));
                Ok(())
            }),
        )
        .map_err(wv("creating the page's view"))?;
        receive
            .recv()
            .map_err(|_| "WebView2 didn't create the page's view".to_string())?
            .map_err(hr("creating the page's view"))?
    };
    if started.elapsed() > START {
        eprintln!(
            "WebView2 took {:.1} s to start",
            started.elapsed().as_secs_f64()
        );
    }
    let controller: ICoreWebView2Controller =
        composition.cast().map_err(hr("ICoreWebView2Controller"))?;
    unsafe {
        let visual: windows::core::IUnknown = root.cast().map_err(hr("the page's visual"))?;
        composition
            .SetRootVisualTarget(&visual)
            .map_err(hr("SetRootVisualTarget"))?;
        if let Ok(controller3) = controller.cast::<ICoreWebView2Controller3>() {
            // The page is laid out at exactly the source's size in pixels,
            // whatever the screens' scaling.
            let _ = controller3.SetBoundsMode(COREWEBVIEW2_BOUNDS_MODE_USE_RAW_PIXELS);
            let _ = controller3.SetShouldDetectMonitorScaleChanges(false);
            let _ = controller3.SetRasterizationScale(1.0);
        }
        controller
            .SetBounds(RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            })
            .map_err(hr("SetBounds"))?;
        if let Ok(controller2) = controller.cast::<ICoreWebView2Controller2>() {
            controller2
                .SetDefaultBackgroundColor(COREWEBVIEW2_COLOR {
                    A: 0,
                    R: 0,
                    G: 0,
                    B: 0,
                })
                .map_err(hr("a transparent background"))?;
        }
        controller.SetIsVisible(true).map_err(hr("SetIsVisible"))?;
    }
    let webview = unsafe { controller.CoreWebView2() }.map_err(hr("CoreWebView2"))?;
    unsafe {
        if let Ok(settings) = webview.Settings() {
            let _ = settings.SetAreDefaultContextMenusEnabled(false);
            let _ = settings.SetAreDefaultScriptDialogsEnabled(false);
            let _ = settings.SetAreHostObjectsAllowed(false);
            let _ = settings.SetIsWebMessageEnabled(args.audio || args.own);
            let _ = settings.SetIsStatusBarEnabled(false);
            let _ = settings.SetIsZoomControlEnabled(false);
            let _ = settings.SetAreDevToolsEnabled(false);
        }
    }
    let own_stage = if let Some(scope) = &args.file_scope {
        let mapped = if scope.single_file {
            let dir = profile.0.join("own-page");
            stage_own_page(&scope.entry, &dir, &scope.entry_name)?;
            dir
        } else {
            scope.folder.clone()
        };
        let mapped_clean = strip_verbatim_prefix(&mapped);
        let webview3: ICoreWebView2_3 = webview.cast().map_err(hr(
            "this WebView2 Runtime is too old for local browser sources (no virtual host mapping)",
        ))?;
        let mapped_hstring = HSTRING::from(mapped_clean.as_os_str());
        // SAFETY: `webview3` is a live WebView2 on this STA thread; `DENY`
        // blocks all cross-origin access to the mapped folder while allowing
        // same-origin loads from `https://isocast-file.localhost`.
        unsafe {
            webview3
                .SetVirtualHostNameToFolderMapping(
                    w!("isocast-file.localhost"),
                    &mapped_hstring,
                    COREWEBVIEW2_HOST_RESOURCE_ACCESS_KIND_DENY,
                )
                .map_err(hr("mapping the page's folder"))?;
        }
        scope.single_file.then_some(mapped)
    } else {
        None
    };

    let state = Rc::new(PageState {
        loading: Cell::new(false),
        awaiting_start: Cell::new(false),
        nav_id: Cell::new(None),
        load_started: Cell::new(Instant::now()),
        completed_at: Cell::new(None),
        failed: RefCell::new(None),
    });
    let visual: Visual = root.cast().map_err(hr("the page's visual"))?;
    let capture = Rc::new(Capture::start(&visual, width, height)?);
    let mut scripts = Vec::new();
    if !args.css.trim().is_empty() {
        scripts.push(css_script(&args.css));
    }
    if args.audio {
        scripts.push(format!("{AUDIO_SHIM}{AUDIO_SCRIPT}"));
    }
    for script in scripts {
        let script = HSTRING::from(script);
        let webview = webview.clone();
        AddScriptToExecuteOnDocumentCreatedCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| unsafe {
                webview
                    .AddScriptToExecuteOnDocumentCreated(&script, &handler)
                    .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(|result, _id| result),
        )
        .map_err(wv("adding the page's scripts"))?;
    }
    let mut token = 0i64;
    unsafe {
        // Deny popups, script dialogs, permissions (except autoplay),
        // downloads and external URI launches so overlays stay headless.
        let _ = webview.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(|_, event| {
                if let Some(event) = event {
                    let _ = event.SetHandled(true);
                }
                Ok(())
            })),
            &mut token,
        );
        let _ = webview.add_ScriptDialogOpening(
            &ScriptDialogOpeningEventHandler::create(Box::new(|_, _| Ok(()))),
            &mut token,
        );
        let _ = webview.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(|_, event| {
                if let Some(event) = event {
                    let mut kind = COREWEBVIEW2_PERMISSION_KIND_UNKNOWN_PERMISSION;
                    let _ = event.PermissionKind(&mut kind);
                    let decision = if kind == COREWEBVIEW2_PERMISSION_KIND_AUTOPLAY {
                        COREWEBVIEW2_PERMISSION_STATE_ALLOW
                    } else {
                        COREWEBVIEW2_PERMISSION_STATE_DENY
                    };
                    let _ = event.SetState(decision);
                }
                Ok(())
            })),
            &mut token,
        );
        if let Ok(webview4) = webview.cast::<ICoreWebView2_4>() {
            let _ = webview4.add_DownloadStarting(
                &DownloadStartingEventHandler::create(Box::new(|_, event| {
                    if let Some(event) = event {
                        let _ = event.SetCancel(true);
                        let _ = event.SetHandled(true);
                    }
                    Ok(())
                })),
                &mut token,
            );
        }
        if let Ok(webview18) = webview.cast::<ICoreWebView2_18>() {
            let _ = webview18.add_LaunchingExternalUriScheme(
                &LaunchingExternalUriSchemeEventHandler::create(Box::new(|_, event| {
                    if let Some(event) = event {
                        let _ = event.SetCancel(true);
                    }
                    Ok(())
                })),
                &mut token,
            );
        }
        if args.audio {
            // Each message is one chunk of the page's sound.
            let audio_out = out.clone();
            webview
                .add_WebMessageReceived(
                    &WebMessageReceivedEventHandler::create(Box::new(move |_, message| {
                        let Some(message) = message else {
                            return Ok(());
                        };
                        let mut text = PWSTR::null();
                        if message.TryGetWebMessageAsString(&mut text).is_ok() {
                            let text = CoTaskMemPWSTR::from(text).to_string();
                            if let Some(decoded) = decode_audio(&text) {
                                let record = match decoded.timing {
                                    Some((resumed, end_us)) if !decoded.bytes.is_empty() => {
                                        protocol::timed_audio(
                                            decoded.rate,
                                            resumed,
                                            end_us,
                                            &decoded.bytes,
                                        )
                                    }
                                    _ => protocol::audio(decoded.rate, &decoded.bytes),
                                };
                                audio_out.send_audio(record);
                            }
                        }
                        Ok(())
                    })),
                    &mut token,
                )
                .map_err(hr("listening to the page's sound"))?;
        }
        if args.own {
            let page_out = out.clone();
            webview
                .add_WebMessageReceived(
                    &WebMessageReceivedEventHandler::create(Box::new(move |_, message| {
                        let Some(message) = message else {
                            return Ok(());
                        };
                        let mut text = PWSTR::null();
                        if message.TryGetWebMessageAsString(&mut text).is_ok() {
                            let text = CoTaskMemPWSTR::from(text).to_string();
                            // A visual makes pictures only when it changes, so
                            // when to take them needs no telling here.
                            if !text.starts_with("paint ")
                                && let Some(record) = protocol::page(&text)
                            {
                                page_out.send_page(record);
                            }
                        }
                        Ok(())
                    })),
                    &mut token,
                )
                .map_err(hr("listening to the page"))?;
        }
        let starting = state.clone();
        let starting_capture = Rc::downgrade(&capture);
        let nav_policy = args.nav_policy.clone();
        webview
            .add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_, event| {
                    let mut nav_id = 0u64;
                    let mut has_id = false;
                    if let Some(event) = event {
                        let mut uri = PWSTR::null();
                        let allowed = if event.Uri(&mut uri).is_ok() {
                            let uri = CoTaskMemPWSTR::from(uri).to_string();
                            nav_policy.allows(&uri)
                        } else {
                            false
                        };
                        if !allowed {
                            let _ = event.SetCancel(true);
                            return Ok(());
                        }
                        has_id = event.NavigationId(&mut nav_id).is_ok();
                    }
                    starting.loading.set(true);
                    starting.awaiting_start.set(false);
                    starting.nav_id.set(has_id.then_some(nav_id));
                    starting.load_started.set(Instant::now());
                    starting.completed_at.set(None);
                    // Drop frames from the previous document before the new
                    // navigation commits (NavigationStarting is cancelable).
                    if let Some(capture) = starting_capture.upgrade() {
                        capture.clear_pending();
                    }
                    Ok(())
                })),
                &mut token,
            )
            .map_err(hr("NavigationStarting"))?;
        let frame_policy = args.nav_policy.clone();
        webview
            .add_FrameNavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_, event| {
                    if let Some(event) = event {
                        let mut uri = PWSTR::null();
                        let allowed = if event.Uri(&mut uri).is_ok() {
                            let uri = CoTaskMemPWSTR::from(uri).to_string();
                            frame_policy.allows(&uri)
                        } else {
                            false
                        };
                        if !allowed {
                            let _ = event.SetCancel(true);
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )
            .map_err(hr("FrameNavigationStarting"))?;
        let completed = state.clone();
        webview
            .add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |_, event| {
                    if completed.awaiting_start.get() {
                        return Ok(());
                    }
                    let mut nav_id = 0u64;
                    let has_id = event.is_some_and(|e| e.NavigationId(&mut nav_id).is_ok());
                    if let Some(expected) = completed.nav_id.get()
                        && has_id
                        && nav_id != expected
                    {
                        return Ok(());
                    }
                    if completed.loading.replace(false) {
                        completed.completed_at.set(Some(Instant::now()));
                    }
                    Ok(())
                })),
                &mut token,
            )
            .map_err(hr("NavigationCompleted"))?;
        let failed = state.clone();
        webview
            .add_ProcessFailed(
                &ProcessFailedEventHandler::create(Box::new(move |_, event| {
                    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND_UNKNOWN_PROCESS_EXITED;
                    if let Some(event) = event {
                        let _ = event.ProcessFailedKind(&mut kind);
                    }
                    let why = match kind {
                        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => {
                            Some("the page's browser process exited")
                        }
                        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED => {
                            Some("the page's renderer exited")
                        }
                        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE => {
                            Some("the page stopped responding")
                        }
                        // WebView2 does not auto-reload exited OOPIF renderers;
                        // fail so the host restarts with backoff.
                        COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED => {
                            Some("a frame renderer in the page exited")
                        }
                        // GPU and utility processes are restarted by WebView2 itself.
                        _ => None,
                    };
                    if let Some(why) = why {
                        failed
                            .failed
                            .borrow_mut()
                            .get_or_insert_with(|| why.to_string());
                    }
                    Ok(())
                })),
                &mut token,
            )
            .map_err(hr("ProcessFailed"))?;
    }

    let url = HSTRING::from(args.url.as_str());
    state.begin_navigation(Instant::now());
    unsafe { webview.Navigate(&url) }.map_err(hr("opening the page"))?;
    out.send_beat();

    // Commands from isocastd; the reader wakes this thread's message loop.
    let (send, commands) = mpsc::channel::<String>();
    let thread = unsafe { GetCurrentThreadId() };
    std::thread::Builder::new()
        .name("isocast-browser-in".into())
        .spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() {
                    return;
                }
                unsafe {
                    let _ = PostThreadMessageW(thread, WM_APP, WPARAM(0), LPARAM(0));
                }
            }
            let _ = send.send("quit".into());
            unsafe {
                let _ = PostThreadMessageW(thread, WM_APP, WPARAM(0), LPARAM(0));
            }
        })
        .map_err(|e| format!("starting the input thread: {e}"))?;

    // A high-resolution timer paces the ticks (plain waits round to the
    // 15.6 ms system tick).
    let timer = unsafe {
        CreateWaitableTimerExW(
            None,
            PCWSTR::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
    }
    .ok();
    let mut pacer = Pacer {
        start: Instant::now(),
        fps: args.fps,
        tick: 0,
    };
    let mut loaded = true;
    let mut cleared = false;
    let mut has_picture = false;
    let mut warned = false;
    let mut capture_errors = 0u32;
    let mut record = Vec::new();
    let mut last_sent = Instant::now();
    // Counted for the log, every 10 s: pictures sent, pictures isocastd was
    // too busy to take, and ticks where the page hadn't changed.
    let (mut pictures, mut behind, mut unchanged) = (0u64, 0u64, 0u64);
    let mut reported = Instant::now();
    // When a tick found no new DWM frame yet, wake immediately on FrameArrived
    // and phase-align the pacer to DWM's vblank instead of adding another 1/fps.
    let mut waiting_for_frame = false;
    let close_controller = || unsafe {
        let _ = controller.Close();
        if let Some(handle) = timer {
            let _ = CloseHandle(handle);
        }
    };
    loop {
        // Wait for the next tick (or FrameArrived when waiting), always
        // pumping STA messages, commands and failure state BEFORE checking
        // `!loaded` or `due` so a readback >= 1/fps cannot starve WebView2.
        let mut frame_woke = false;
        loop {
            pump();
            if out.is_closed() {
                close_controller();
                return Ok(0);
            }
            while let Ok(command) = commands.try_recv() {
                match command.trim() {
                    "reload" if loaded => {
                        if let (Some(scope), Some(dir)) = (&args.file_scope, &own_stage)
                            && let Err(err) = stage_own_page(&scope.entry, dir, &scope.entry_name)
                        {
                            eprintln!("warning: {err}");
                        }
                        unsafe {
                            let _ = webview.Reload();
                        }
                    }
                    "unload" if loaded => {
                        loaded = false;
                        cleared = false;
                        has_picture = false;
                        waiting_for_frame = false;
                        frame_woke = false;
                        capture_errors = 0;
                        capture.clear_pending();
                        unsafe {
                            let _ = controller.SetIsVisible(false);
                            let _ = webview.Navigate(w!("about:blank"));
                        }
                    }
                    "load" if !loaded => {
                        let now = Instant::now();
                        loaded = true;
                        has_picture = false;
                        waiting_for_frame = false;
                        frame_woke = false;
                        capture_errors = 0;
                        capture.clear_pending();
                        state.begin_navigation(now);
                        pacer.start = now;
                        pacer.tick = 0;
                        last_sent = now;
                        reported = now;
                        if let (Some(scope), Some(dir)) = (&args.file_scope, &own_stage)
                            && let Err(err) = stage_own_page(&scope.entry, dir, &scope.entry_name)
                        {
                            eprintln!("warning: {err}");
                        }
                        unsafe {
                            let _ = controller.SetIsVisible(true);
                            let _ = webview.Navigate(&url);
                        }
                    }
                    "quit" => {
                        close_controller();
                        return Ok(0);
                    }
                    _ => {}
                }
            }
            if let Some(why) = state.failed.borrow().clone() {
                out.fail(protocol::fail(&why));
                close_controller();
                return Ok(4);
            }
            if !loaded && !cleared {
                // Overwrites any older unsent frame in the 1-slot video queue
                // so the last page picture never stays shown while unloaded.
                protocol::frame(&mut record, width, height);
                if out.send_frame(std::mem::take(&mut record), None) == FrameOutcome::Closed {
                    close_controller();
                    return Ok(0);
                }
                record = out.buffer();
                cleared = true;
            }
            if !loaded {
                unsafe {
                    MsgWaitForMultipleObjectsEx(None, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                }
                continue;
            }
            let now = Instant::now();
            let due = if waiting_for_frame && !state.loading.get() && capture_errors == 0 {
                // Still page: sleep until the next beat, 10 s log, or pending
                // blank fallback; `capture.ready` wakes immediately on change.
                let mut next = (last_sent + BEAT).min(reported + Duration::from_secs(10));
                if !has_picture && let Some(completed_at) = state.completed_at.get() {
                    next = next.min(completed_at + BLANK_AFTER_LOAD);
                }
                next
            } else {
                pacer.due()
            };
            if frame_woke || now >= due {
                break;
            }
            let wait = due - now;
            let mut handles = [HANDLE::default(); 2];
            let mut count = 0usize;
            if waiting_for_frame {
                handles[count] = capture.ready;
                count += 1;
            }
            if let Some(handle) = timer {
                let relative = -((wait.as_nanos() / 100) as i64).max(1);
                unsafe {
                    let _ = SetWaitableTimer(handle, &relative, 0, None, None, false);
                }
                handles[count] = handle;
                count += 1;
            }
            let millis = u32::try_from(wait.as_millis())
                .unwrap_or(u32::MAX - 2)
                .saturating_add(1);
            let woke = unsafe {
                MsgWaitForMultipleObjectsEx(
                    (count > 0).then_some(&handles[..count]),
                    millis,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if waiting_for_frame && woke == WAIT_OBJECT_0 {
                frame_woke = true;
            }
        }
        let now = Instant::now();
        if frame_woke {
            pacer.start = now;
            pacer.tick = 0;
        } else {
            pacer.tick += 1;
            // Behind by a tick or more (a slow readback, a busy machine):
            // skip ahead rather than send a burst.
            if now >= pacer.due() {
                let ticks = (now - pacer.start).as_nanos() * u128::from(pacer.fps) / 1_000_000_000;
                pacer.tick = u64::try_from(ticks).unwrap_or(u64::MAX - 1);
                while now >= pacer.due() && pacer.tick < u64::MAX - 1 {
                    pacer.tick += 1;
                }
            }
        }
        // Nothing until the page has loaded (as on macOS): the first
        // picture a source shows is the page, not an empty view. A page
        // that never finishes loading fails.
        let loading = state.loading.get();
        if loading && state.load_started.get().elapsed() > LOAD_TIMEOUT {
            out.fail(protocol::fail(&format!(
                "the page didn't finish loading within {} s",
                LOAD_TIMEOUT.as_secs()
            )));
            close_controller();
            return Ok(5);
        }
        if reported.elapsed() >= Duration::from_secs(10) {
            reported = Instant::now();
            eprintln!(
                "last 10 s: {pictures} pictures, {behind} dropped (isocastd behind), {unchanged} ticks unchanged"
            );
            (pictures, behind, unchanged) = (0, 0, 0);
        }
        let step = if loading {
            capture.drain_pool().map(|()| None)
        } else {
            capture.read(&mut record)
        };
        let (sent, errored) = match step {
            Ok(Some(timing)) => {
                capture_errors = 0;
                waiting_for_frame = false;
                has_picture = true;
                match out.send_frame(std::mem::take(&mut record), Some(timing)) {
                    FrameOutcome::Queued => pictures += 1,
                    FrameOutcome::Replaced => behind += 1,
                    FrameOutcome::Closed => {
                        close_controller();
                        return Ok(0);
                    }
                }
                record = out.buffer();
                (true, false)
            }
            Ok(None) if loading => {
                waiting_for_frame = false;
                (false, false)
            }
            Ok(None) => {
                waiting_for_frame = true;
                if !has_picture
                    && capture_errors == 0
                    && state
                        .completed_at
                        .get()
                        .is_some_and(|at| at.elapsed() >= BLANK_AFTER_LOAD)
                {
                    protocol::frame(&mut record, width, height);
                    match out.send_frame(std::mem::take(&mut record), None) {
                        FrameOutcome::Queued => pictures += 1,
                        FrameOutcome::Replaced => behind += 1,
                        FrameOutcome::Closed => {
                            close_controller();
                            return Ok(0);
                        }
                    }
                    record = out.buffer();
                    has_picture = true;
                    (true, false)
                } else {
                    unchanged += 1;
                    (false, false)
                }
            }
            Err(err) => {
                waiting_for_frame = false;
                capture_errors = capture_errors.saturating_add(1);
                if !warned {
                    warned = true;
                    eprintln!("{}", err.message);
                }
                if err.is_fatal() || capture_errors >= MAX_CAPTURE_ERRORS {
                    out.fail(protocol::fail(&err.message));
                    close_controller();
                    return Ok(4);
                }
                if let Err(reason) = capture.check_health() {
                    out.fail(protocol::fail(&reason));
                    close_controller();
                    return Ok(4);
                }
                (false, true)
            }
        };
        // A still page (the capture only makes pictures when it changes) or
        // a loading one: isocastd hears it lives. Suppress `REDY` on capture
        // errors and verify device/item health before sending a beat.
        if sent {
            last_sent = Instant::now();
        } else if !errored && capture_errors == 0 && last_sent.elapsed() >= BEAT {
            if let Err(reason) = capture.check_health() {
                out.fail(protocol::fail(&reason));
                close_controller();
                return Ok(4);
            }
            last_sent = Instant::now();
            out.send_beat();
        }
    }
}

/// Handle every waiting message.
fn pump() {
    let mut message = MSG::default();
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_file_paths_and_urls_map_to_virtual_host() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\a b\page.html")),
            PathBuf::from(r"C:\a b\page.html")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\a.html")),
            PathBuf::from(r"\\server\share\a.html")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\unc\server\share\a.html")),
            PathBuf::from(r"\\server\share\a.html")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"C:\ov\a.html")),
            PathBuf::from(r"C:\ov\a.html")
        );
        assert_eq!(
            virtual_host_url("page #1?.html", "?k=1#top"),
            "https://isocast-file.localhost/page%20%231%3F.html?k=1#top"
        );
        assert_eq!(
            parse_file_url("file:///C:/Users/Alex%20Smith/ov/page%20%231.html?a=1#b").unwrap(),
            (
                PathBuf::from(r"C:\Users\Alex Smith\ov\page #1.html"),
                "?a=1#b"
            )
        );
        assert_eq!(
            parse_file_url("file://localhost/C:/ov/a.html").unwrap(),
            (PathBuf::from(r"C:\ov\a.html"), "")
        );
        assert_eq!(
            parse_file_url("file://server/share/ov/a.html").unwrap(),
            (PathBuf::from(r"\\server\share\ov\a.html"), "")
        );
        for bad in [
            "file:/C:/ov/a.html",
            "file://",
            "file://C:/ov/a.html",
            "file:///no-drive/a.html",
            "file://./pipe/foo",
            "file://?/C:/a.html",
            "file://%3F/C:/a.html",
            "file:///C:/ov/a%00.html",
            "file:///C:/ov/a%2",
        ] {
            assert!(parse_file_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn file_folder_refuses_roots_and_home_and_stages_own_page_alone() {
        let home = Path::new(r"C:\Users\Alex");
        let sensitive = [
            ("Downloads", home.join("Downloads")),
            ("Desktop", home.join("Desktop")),
            ("Documents", home.join("Documents")),
        ];
        // Pure checks avoid slow SMB lookups for synthetic UNC/drive roots.
        for root in [r"C:\", r"D:\", r"\\?\C:\", r"\", r"\\server\share\"] {
            assert!(
                check_resolved_folder(Path::new(root), Path::new("a.html"), Some(home), &sensitive)
                    .is_err(),
                "{root}"
            );
        }
        assert!(
            check_resolved_folder(
                Path::new(r"c:\users\ALEX\"),
                Path::new("a.html"),
                Some(home),
                &sensitive
            )
            .is_err()
        );
        for name in ["Downloads", "Desktop", "Documents"] {
            let lower = home.join(name.to_lowercase());
            assert_eq!(
                check_resolved_folder(&lower, Path::new("a.html"), Some(home), &sensitive).unwrap(),
                Some(name)
            );
        }
        assert_eq!(
            check_resolved_folder(
                Path::new(r"\\server\share\ov"),
                Path::new("a.html"),
                Some(home),
                &sensitive
            )
            .unwrap(),
            None
        );
        assert!(check_file_folder(Path::new(r"C:\isocast-missing-root.html"), Some(home)).is_err());
        assert!(
            check_file_folder(Path::new(r"\\?\C:\sub\..\isocast-missing.html"), Some(home))
                .is_err()
        );
        assert!(
            check_file_folder(Path::new(r"C:\Users\Alex\sub\..\missing.html"), Some(home)).is_err()
        );
        assert_eq!(
            check_file_folder(Path::new(r"C:\Users\Alex\Downloads\ov\a.html"), Some(home)).unwrap(),
            None
        );

        let base =
            std::env::temp_dir().join(format!("isocast-browser-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let fake_home = base.join("home");
        let downloads = fake_home.join("Downloads");
        let overlay = base.join("overlay");
        let stage = base.join("stage");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::create_dir_all(&overlay).unwrap();
        std::fs::write(fake_home.join("root.html"), b"home").unwrap();
        std::fs::write(downloads.join("dl.html"), b"dl").unwrap();
        let entry = overlay.join("chat #1.html");
        std::fs::write(&entry, b"<p>v1</p>").unwrap();
        std::fs::write(overlay.join("sibling.txt"), b"secret").unwrap();

        assert!(FileScope::new(&fake_home.join("root.html"), false, Some(&fake_home)).is_err());
        assert!(FileScope::new(&overlay, false, Some(&fake_home)).is_err());
        let (_, dl_warn) =
            FileScope::new(&downloads.join("dl.html"), false, Some(&fake_home)).unwrap();
        assert_eq!(dl_warn, Some("Downloads"));

        let target = resolve_target(
            &protocol::Location::File(entry.to_string_lossy().into_owned().into_bytes()),
            false,
            Some(&fake_home),
        )
        .unwrap();
        assert_eq!(
            target.url,
            "https://isocast-file.localhost/chat%20%231.html"
        );
        assert_eq!(target.nav_policy, NavPolicy::LocalFolder);
        let scope = target.file_scope.unwrap();
        assert!(!scope.folder.to_string_lossy().starts_with(r"\\?\"));

        // `OwnPage` stages only its single entry file and refreshes on reload.
        let (own_scope, own_warn) = FileScope::new(&entry, true, Some(&fake_home)).unwrap();
        assert_eq!(own_warn, None);
        stage_own_page(&own_scope.entry, &stage, &own_scope.entry_name).unwrap();
        assert_eq!(
            std::fs::read_to_string(stage.join("chat #1.html")).unwrap(),
            "<p>v1</p>"
        );
        assert!(!stage.join("sibling.txt").exists());
        assert_eq!(std::fs::read_dir(&stage).unwrap().count(), 1);
        std::fs::write(&entry, b"<p>v2</p>").unwrap();
        stage_own_page(&own_scope.entry, &stage, &own_scope.entry_name).unwrap();
        assert_eq!(
            std::fs::read_to_string(stage.join("chat #1.html")).unwrap(),
            "<p>v2</p>"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn navigation_schemes_profile_names_and_fatal_hresults() {
        assert!(NavPolicy::Remote.allows("https://example.test/"));
        assert!(NavPolicy::Remote.allows("HTTP://example.test/"));
        assert!(NavPolicy::Remote.allows("about:blank"));
        assert!(NavPolicy::Remote.allows("about:srcdoc"));
        assert!(!NavPolicy::Remote.allows("file:///C:/a.html"));
        assert!(!NavPolicy::Remote.allows("https://isocast-file.localhost/a.html"));
        assert!(!NavPolicy::Remote.allows("https://user@isocast-file.localhost/a.html"));

        assert!(NavPolicy::LocalFolder.allows("https://isocast-file.localhost/a.html"));
        assert!(NavPolicy::LocalFolder.allows("https://example.test/"));
        assert!(!NavPolicy::LocalFolder.allows("file:///C:/a.html"));
        assert!(!NavPolicy::LocalFolder.allows("ms-settings:display"));
        assert!(!NavPolicy::LocalFolder.allows("javascript:alert(1)"));

        let own = NavPolicy::OwnFile("chat #1.html".into());
        assert!(own.allows("https://isocast-file.localhost/chat%20%231.html"));
        assert!(own.allows("HTTPS://ISOCAST-FILE.LOCALHOST/CHAT%20%231.html?v=1#top"));
        assert!(own.allows("about:blank"));
        assert!(!own.allows("http://isocast-file.localhost/chat%20%231.html"));
        assert!(!own.allows("https://isocast-file.localhost/sibling.html"));
        assert!(!own.allows("https://isocast-file.localhost/sub/chat%20%231.html"));
        assert!(!own.allows("https://example.test/"));
        assert!(!own.allows("file:///C:/chat.html"));

        assert!(
            resolve_target(
                &protocol::Location::Url("https://isocast-file.localhost/a.html".into()),
                false,
                None
            )
            .is_err()
        );
        assert!(
            resolve_target(
                &protocol::Location::Url("javascript:alert(1)".into()),
                false,
                None
            )
            .is_err()
        );

        assert_eq!(parse_profile_pid("1234"), Some(1234));
        assert_eq!(parse_profile_pid("1234-00ffAB12"), Some(1234));
        assert_eq!(parse_profile_pid("1234-"), None);
        assert_eq!(parse_profile_pid("1234-xyz"), None);
        assert_eq!(parse_profile_pid("+1234"), None);
        assert_eq!(parse_profile_pid("other"), None);

        for code in [
            DXGI_ERROR_DEVICE_REMOVED,
            DXGI_ERROR_DEVICE_RESET,
            DXGI_ERROR_DEVICE_HUNG,
            RO_E_CLOSED,
        ] {
            let err = CaptureError {
                code,
                message: String::new(),
            };
            assert!(err.is_fatal(), "{code:?}");
        }
        let other = CaptureError {
            code: E_POINTER,
            message: String::new(),
        };
        assert!(!other.is_fatal());
    }

    #[test]
    fn out_keeps_audio_reset_on_overflow_and_notifies_on_broken_pipe() {
        use std::sync::{Condvar, Mutex};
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
        out.send_beat();
        {
            let (lock, cv) = &*shared;
            let mut gate = lock.lock().unwrap();
            while !gate.entered {
                gate = cv.wait(gate).unwrap();
            }
        }
        out.send_audio(protocol::audio(48_000, &[]));
        for i in 0..140u8 {
            out.send_audio(protocol::timed_audio(48_000, false, u64::from(i), &[i; 8]));
        }
        {
            let (lock, cv) = &*shared;
            let mut gate = lock.lock().unwrap();
            gate.open = true;
            cv.notify_all();
            // 1 initial REDY + 128 bounded audio records (reset marker kept first).
            while gate.records.len() < 129 {
                gate = cv.wait(gate).unwrap();
            }
            assert_eq!(gate.records[1], protocol::audio(48_000, &[]));
            assert_eq!(&gate.records[128][..4], protocol::TIMED_AUDIO);
        }
        // Broken pipe marks Out closed and runs on_closed without exiting.
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (tx, rx) = mpsc::channel();
        let broken = Out::start(Broken, move || {
            let _ = tx.send(());
        });
        broken.send_beat();
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(broken.is_closed());
    }

    #[test]
    fn page_audio_messages_are_bounded() {
        assert_eq!(
            decode_audio("48000:"),
            Some(DecodedAudio {
                rate: 48000,
                timing: None,
                bytes: vec![],
            })
        );
        let samples: Vec<u8> = [0.5f32, -0.5]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&samples);
        assert_eq!(
            decode_audio(&format!("44100:{encoded}")),
            Some(DecodedAudio {
                rate: 44100,
                timing: None,
                bytes: samples.clone(),
            })
        );
        assert_eq!(
            decode_audio(&format!("48000+75000:{encoded}")),
            Some(DecodedAudio {
                rate: 48000,
                timing: Some((true, 75_000)),
                bytes: samples,
            })
        );
        // A rate isocastd refuses, garbage, half frames.
        assert_eq!(decode_audio(&format!("1:{encoded}")), None);
        assert_eq!(decode_audio(&format!("48000@bad:{encoded}")), None);
        assert_eq!(decode_audio("48000:@@"), None);
        let odd = base64::engine::general_purpose::STANDARD.encode([1, 2, 3]);
        assert_eq!(decode_audio(&format!("48000:{odd}")), None);
    }

    #[test]
    fn css_is_a_safe_script_string() {
        let script = css_script("body { content: \"</style>\\\n\" }");
        assert!(
            script.contains(r#""body { content: \"\u003c/style>\\\n\" }""#),
            "{script}"
        );
    }
}
