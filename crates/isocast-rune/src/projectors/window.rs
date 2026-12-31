//! Window lifetime follows the controller. Only projector metadata crosses
//! the child's stdin; pictures arrive through its own shared-frame client.
//! EOF also closes the window if the controller exits unexpectedly.
use std::io::{self, BufRead, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use isocast_client::Engine;
use isocast_protocol::CanvasId;
use isocast_protocol::api::Method;
use isocast_protocol::devices::Display;
use isocast_protocol::projector::{
    Frame, MultiviewLayout, PlaceParams, Placement, Projector, ProjectorView, Projectors,
};
use rune::{Tx, Waker, WindowPlacement};

use crate::{App, engine};

const OWNER: &str = "ISOCAST_PROJECTOR_ID";
const PLACEMENT: rune::WakeKey = rune::WakeKey::new(u64::from_be_bytes(*b"isoprjpl"));
const EXIT_TIMEOUT: Duration = Duration::from_secs(2);
const FULLSCREEN_GRACE: f64 = 2.5;

pub(super) struct Child {
    updates: Sender<Projectors>,
    exit: Option<Receiver<Result<()>>>,
}

impl Child {
    pub fn launch(p: &Projector, displays: &[Display], waker: Option<Waker>) -> Self {
        let (updates, rx) = mpsc::channel();
        let (done, exit) = mpsc::channel();
        let child = Self {
            updates,
            exit: Some(exit),
        };
        child.update(p, displays);
        let id = p.id.clone();
        let target = p.target().unwrap_or_else(|| "multiview".to_owned());
        let engine = match engine::current() {
            Engine::Local => "local".to_owned(),
            Engine::Remote { target } => target,
        };
        thread::spawn(move || {
            let result = run(&engine, &id, &target, rx);
            if done.send(result).is_ok()
                && let Some(wake) = waker
            {
                wake();
            }
        });
        child
    }

    pub fn finished(&mut self) -> Option<Result<()>> {
        let result = self.exit.as_ref()?.try_recv().ok()?;
        // Keep the ID claimed until the engine acknowledges the close.
        self.exit = None;
        Some(result)
    }

    pub fn exited(&self) -> bool {
        self.exit.is_none()
    }

    pub fn update(&self, p: &Projector, displays: &[Display]) {
        // The receiver disappears when the window closes; `exit` reports it.
        let _ = self.updates.send(Projectors {
            projectors: vec![p.clone()],
            displays: displays.to_vec(),
        });
    }
}

#[cfg(target_os = "macos")]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Prefer the optional standalone `isocast-projector` helper on macOS for a
/// local engine (it presents `shared_frames` IOSurfaces without a Metal
/// device). `ISOCAST_PROJECTOR_BIN=rune` forces the built-in viewer; any other
/// non-empty value selects an explicit executable path.
#[cfg(target_os = "macos")]
fn projector_exe(
    current: std::path::PathBuf,
    local: bool,
    override_bin: Option<&std::ffi::OsStr>,
) -> std::path::PathBuf {
    if !local {
        return current;
    }
    if let Some(bin) = override_bin.filter(|b| !b.is_empty()) {
        if bin == std::ffi::OsStr::new("rune") {
            return current;
        }
        let path = std::path::PathBuf::from(bin);
        if is_executable(&path) {
            return path;
        }
        isocast_diagnostics::diagnostic!(
            "warn";
            "ISOCAST_PROJECTOR_BIN is not an executable file; using built-in projector"
        );
        return current;
    }
    // Automatic discovery must leave macOS 14.0–14.3 on Rune. The Blood
    // runtime imports os_sync_wait_on_address, introduced in 14.4.
    if !isocast_diagnostics::native::macos_at_least(14, 4) {
        return current;
    }
    let Some(dir) = current.parent() else {
        return current;
    };
    let bundled = dir
        .parent()
        .map(|contents| contents.join("Helpers/isocast-projector"));
    let sibling = dir.join("isocast-projector");
    bundled
        .into_iter()
        .chain(std::iter::once(sibling))
        .find(|path| is_executable(path))
        .unwrap_or(current)
}

fn run(engine: &str, id: &str, target: &str, rx: Receiver<Projectors>) -> Result<()> {
    let current = std::env::current_exe()?;
    #[cfg(target_os = "macos")]
    let exe = projector_exe(
        current,
        crate::engine::is_local() && engine == "local",
        std::env::var_os("ISOCAST_PROJECTOR_BIN").as_deref(),
    );
    #[cfg(not(target_os = "macos"))]
    let exe = current;
    let mut child = Command::new(exe)
        .env_remove("ISOCAST_ENGINE")
        .env(OWNER, id)
        .args(["--engine", engine, "--projector", target])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .context("couldn’t start a projector window")?;
    let mut input = child.stdin.take().context("missing projector input")?;
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(list) => {
                let mut line = serde_json::to_vec(&list)?;
                line.push(b'\n');
                if input.write_all(&line).is_err() {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "projector exited with {status}");
            return Ok(());
        }
    }
    drop(input);
    let status = wait_or_kill(&mut child)?;
    ensure!(status.success(), "projector exited with {status}");
    Ok(())
}

fn wait_or_kill(child: &mut std::process::Child) -> io::Result<std::process::ExitStatus> {
    let deadline = Instant::now() + EXIT_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = child.kill();
            return child.wait();
        }
        thread::sleep((deadline - now).min(Duration::from_millis(25)));
    }
}

fn listen(id: String, waker: Option<Waker>) -> Receiver<Projectors> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(io::Result::ok) {
            let Ok(list) = serde_json::from_str::<Projectors>(&line) else {
                break;
            };
            if list.projectors.len() != 1 || list.projectors[0].id != id || tx.send(list).is_err() {
                break;
            }
            if let Some(wake) = &waker {
                wake();
            }
        }
        drop(tx);
        if let Some(wake) = waker {
            wake();
        }
    });
    rx
}

/// `--projector TARGET` also works by itself, without changing the daemon's
/// projector list. Accept shared-frame targets and the human-facing `source:ID`.
fn direct(target: String) -> Projector {
    let mut p = Projector {
        id: String::new(),
        canvas: CanvasId::Main.to_string(),
        view: ProjectorView::Program,
        scene: None,
        source: None,
        layout: None,
        vertical: false,
        canvases: Vec::new(),
        placement: Placement::default(),
        shown: false,
        owner: None,
        owner_name: None,
    };
    if target == "multiview" || target.starts_with("multiview:") {
        p.view = ProjectorView::Multiview;
        p.layout = Some(match target.split_once(':').map(|(_, layout)| layout) {
            Some("2x2") => MultiviewLayout::Grid2,
            Some("3x3") => MultiviewLayout::Grid3,
            _ => MultiviewLayout::Top8,
        });
    } else if let Some((canvas, preview)) = CanvasId::from_target(&target) {
        p.canvas = canvas.to_string();
        p.view = if preview {
            ProjectorView::Preview
        } else {
            ProjectorView::Program
        };
    } else if let Some((canvas, scene)) = CanvasId::from_scene_target(&target) {
        p.canvas = canvas.to_string();
        p.view = ProjectorView::Scene;
        p.scene = Some(scene.to_owned());
    } else {
        p.view = ProjectorView::Source;
        p.source = Some(target.strip_prefix("source:").unwrap_or(&target).to_owned());
    }
    p
}

#[derive(Default)]
pub(super) struct Viewer {
    pub projector: Option<Projector>,
    pub scale: f32,
    id: Option<String>,
    input: Option<Receiver<Projectors>>,
    displays: Vec<Display>,
    title: String,
    native: Option<WindowPlacement>,
    enter_on: Option<((i32, i32), (u32, u32))>,
    pending_fullscreen: Option<f64>,
    report_at: Option<f64>,
}

impl Viewer {
    pub fn new(target: String) -> Self {
        let id = std::env::var(OWNER).ok();
        Self {
            projector: id.is_none().then(|| direct(target)),
            id,
            scale: 1.,
            ..Self::default()
        }
    }

    fn apply(&mut self, p: Projector, displays: Vec<Display>, tx: &mut Tx) {
        let moved = self
            .projector
            .as_ref()
            .is_none_or(|old| p.placement != old.placement)
            || (p.placement.fullscreen && self.displays != displays);
        self.displays = displays;
        let report = moved || !p.shown;
        let place = &self.projector.insert(p).placement;
        if moved {
            self.enter_on = None;
            self.pending_fullscreen = None;
            if !place.fullscreen {
                tx.set_full_screen(false);
                if let Some(frame) = place.frame {
                    tx.instant();
                    tx.set_window_frame([
                        frame.x as f32,
                        frame.y as f32,
                        frame.width as f32,
                        frame.height as f32,
                    ]);
                }
            } else {
                self.enter(tx);
            }
        }
        if report {
            self.schedule_report(tx, false);
        }
    }

    fn schedule_report(&mut self, tx: &mut Tx, entered: bool) {
        // Give a native full-screen exit, move or queued entry time to finish.
        // Pin F/double-click immediately; only window drags need debouncing.
        let delay = if self.enter_on.is_some() {
            2.0
        } else if entered {
            0.0
        } else {
            0.5
        };
        let mut at = tx.clock() + delay;
        if let Some(until) = self.pending_fullscreen {
            at = at.max(until);
        }
        self.report_at = Some(at);
        tx.wake_at_key(PLACEMENT, at);
    }

    fn named_target(&self) -> Option<&str> {
        let place = &self.projector.as_ref()?.placement;
        place
            .display
            .as_deref()
            .filter(|_| place.fullscreen && engine::is_local())
    }

    // Rune enters full screen on the current monitor. Re-resolve the
    // physical identity after each asynchronous exit/move: another panel
    // can take the old coordinates while the window is in flight.
    fn enter(&mut self, tx: &mut Tx) {
        let Some(id) = self.named_target() else {
            if !self.native.is_some_and(|n| n.full_screen) {
                self.pending_fullscreen = Some(tx.clock() + FULLSCREEN_GRACE);
            }
            tx.set_full_screen(true);
            return;
        };
        let screens = rune::displays();
        let Some(d) = screen(id, &screens, &self.displays) else {
            // The controller closes this entry, keeping its requested
            // placement. Never report a fallback window as its new home.
            tx.quit();
            return;
        };
        let at = (d.position, d.size);
        if screens.len() == 1 || self.native.and_then(|n| n.display) == Some(at) {
            self.enter_on = None;
            if !self.native.is_some_and(|n| n.full_screen) {
                self.pending_fullscreen = Some(tx.clock() + FULLSCREEN_GRACE);
            }
            tx.set_full_screen(true);
            return;
        }
        self.enter_on = Some(at);
        if self.native.is_some_and(|n| n.full_screen) {
            tx.set_full_screen(false);
            return;
        }
        // AppKit uses global points. Windows and X11 multiply frame
        // requests by the *current* window scale, before it moves.
        let scale = if cfg!(target_os = "macos") {
            d.scale as f32
        } else {
            tx.scale()
        };
        let w = (d.size.0 as f32 / scale).min(960.);
        let h = (d.size.1 as f32 / scale).min(540.);
        tx.instant();
        tx.set_window_frame([
            (d.position.0 as f32 + d.size.0 as f32 * 0.5) / scale - w * 0.5,
            (d.position.1 as f32 + d.size.1 as f32 * 0.5) / scale - h * 0.5,
            w,
            h,
        ]);
    }

    fn measured(&self, desired: &Placement) -> Option<Placement> {
        let Some(window) = self.native else {
            return Some(desired.clone());
        };
        let frame = if window.full_screen || window.maximized {
            desired.frame
        } else {
            let (width, height) = window.logical_content_size();
            Some(Frame {
                x: f64::from(window.content_position.0) / window.scale,
                y: f64::from(window.content_position.1) / window.scale,
                width: f64::from(width),
                height: f64::from(height),
            })
        };
        let display = window
            .display
            .filter(|_| engine::is_local())
            .and_then(|at| {
                let screens = rune::displays();
                let monitor = unique(screens.iter().filter(|d| (d.position, d.size) == at))?;
                display_id(monitor, &self.displays, screens.len() == 1)
            });
        if window.full_screen
            && let Some(id) = self.named_target()
            && display
                .as_deref()
                .is_none_or(|actual| !same_display(actual, id))
        {
            return None;
        }
        Some(Placement {
            fullscreen: window.full_screen,
            display: display.or_else(|| desired.display.clone()),
            frame,
        })
    }
}

fn unique<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let first = items.next()?;
    items.next().is_none().then_some(first)
}

fn same_display(a: &str, b: &str) -> bool {
    a == b || (cfg!(any(windows, target_os = "macos")) && a.eq_ignore_ascii_case(b))
}

fn screen<'a>(
    id: &str,
    screens: &'a [rune::Display],
    displays: &[Display],
) -> Option<&'a rune::Display> {
    let target = unique(screens.iter().filter(|m| {
        display_id(m, displays, screens.len() == 1).is_some_and(|actual| same_display(&actual, id))
    }))?;
    // WindowPlacement reports only bounds, so a mirrored pair cannot
    // confirm that the window landed on the requested display.
    unique(
        screens
            .iter()
            .filter(|m| m.position == target.position && m.size == target.size),
    )
}

#[cfg(not(any(windows, target_os = "macos")))]
fn display_id(screen: &rune::Display, displays: &[Display], only: bool) -> Option<String> {
    // Portal screen labels aren't physical identities. Only accept a
    // unique explicit match or the portal's "main", never a similar mode.
    unique(displays.iter().filter(|d| {
        if d.main {
            screen.primary || only
        } else {
            !screen.primary
                && screen
                    .name
                    .as_deref()
                    .is_some_and(|name| !name.is_empty() && (name == d.id || name == d.name))
        }
    }))
    .map(|d| d.id.clone())
}

#[cfg(any(windows, target_os = "macos"))]
fn display_id(screen: &rune::Display, displays: &[Display], _only: bool) -> Option<String> {
    let id = native_id(screen)?;
    // Preserve the daemon's spelling (Windows paths are case-insensitive).
    // A projector event can arrive before the first display list.
    Some(
        displays
            .iter()
            .find(|d| d.id.eq_ignore_ascii_case(&id))
            .map_or(id, |d| d.id.clone()),
    )
}

#[cfg(target_os = "macos")]
fn native_id(screen: &rune::Display) -> Option<String> {
    use std::ffi::c_void;
    #[repr(C)]
    struct UuidBytes([u8; 16]);
    #[link(name = "ColorSync", kind = "framework")]
    unsafe extern "C" {
        fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFUUIDGetUUIDBytes(uuid: *const c_void) -> UuidBytes;
        fn CFRelease(value: *const c_void);
    }
    let rune::NativeDisplayId::MacOS(id) = screen.native_id()? else {
        return None;
    };
    if id == 0 {
        return None;
    }
    // SAFETY: ColorSync returns an owned CFUUID or null. Copy its sixteen
    // bytes before releasing the reference, matching the daemon's CFUUID string.
    let bytes = unsafe {
        let uuid = CGDisplayCreateUUIDFromDisplayID(id);
        if uuid.is_null() {
            return Some(format!("display-{id}"));
        }
        let bytes = CFUUIDGetUUIDBytes(uuid);
        CFRelease(uuid);
        bytes.0
    };
    let mut text = format!("{:032X}", u128::from_be_bytes(bytes));
    for index in [20, 16, 12, 8] {
        text.insert(index, '-');
    }
    Some(text)
}

#[cfg(windows)]
fn native_id(screen: &rune::Display) -> Option<String> {
    // Rune's monitor name is MONITORINFOEXW.szDevice (a GDI source).
    // EDD_GET_DEVICE_INTERFACE_NAME asks for the same monitor interface
    // path as DISPLAYCONFIG_TARGET_DEVICE_NAME.monitorDevicePath.
    #[repr(C)]
    struct DisplayDevice {
        size: u32,
        _name: [u16; 32],
        _description: [u16; 128],
        state: u32,
        id: [u16; 128],
        _key: [u16; 128],
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumDisplayDevicesW(
            device: *const u16,
            index: u32,
            info: *mut DisplayDevice,
            flags: u32,
        ) -> i32;
    }
    const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 1;
    const DISPLAY_DEVICE_ACTIVE: u32 = 1;
    let device: Vec<_> = screen.name.as_ref()?.encode_utf16().chain([0]).collect();
    let mut found = None;
    for index in 0.. {
        // SAFETY: DISPLAY_DEVICEW contains only integers.
        let mut info: DisplayDevice = unsafe { std::mem::zeroed() };
        info.size = size_of::<DisplayDevice>() as u32;
        // SAFETY: The source is nul-terminated and the output advertises
        // its exact buffer size. Both live through the synchronous call.
        if unsafe {
            EnumDisplayDevicesW(
                device.as_ptr(),
                index,
                &mut info,
                EDD_GET_DEVICE_INTERFACE_NAME,
            )
        } == 0
        {
            break;
        }
        if info.state & DISPLAY_DEVICE_ACTIVE == 0 {
            continue;
        }
        if found.is_some() || info.id[0] == 0 {
            return None; // Missing or mirrored, as in the engine inventory.
        }
        let len = info.id.iter().position(|&c| c == 0)?;
        found = Some(String::from_utf16(&info.id[..len]).ok()?);
    }
    found
}

/// The viewer's `on_placement` hook. Transient positions during a drag
/// never go on the wire or into the engine's remembered window frame.
pub fn placement(s: &mut App, native: WindowPlacement, tx: &mut Tx) -> bool {
    let Some(v) = &mut s.projectors.viewer else {
        return false;
    };
    if native.minimized || native.content_size.0 == 0 || native.content_size.1 == 0 {
        return false;
    }
    let previous = v.native.replace(native);
    let was_full = previous.is_some_and(|p| p.full_screen);
    if native.full_screen {
        v.pending_fullscreen = None;
    }
    if v.enter_on.is_some() {
        if !native.full_screen && (was_full || native.display == v.enter_on) {
            v.enter(tx);
        }
    } else if (was_full || native.full_screen)
        && previous
            .is_none_or(|p| p.display != native.display || p.full_screen != native.full_screen)
        && let Some(id) = v.named_target()
    {
        // A desktop may move the window to primary before the daemon
        // sees an unplug. Close instead of recording that as a new target.
        let screens = rune::displays();
        if screen(id, &screens, &v.displays)
            .is_none_or(|d| native.full_screen && native.display != Some((d.position, d.size)))
        {
            tx.quit();
            return false;
        }
    }
    if v.id.is_some() {
        v.schedule_report(tx, native.full_screen && !was_full);
    }
    false
}

pub(super) fn poll(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    let connected = s.connected();
    let Some(v) = &mut s.projectors.viewer else {
        return false;
    };
    v.scale = tx.scale();
    if v.input.is_none()
        && let Some(id) = &v.id
    {
        v.input = Some(listen(id.clone(), s.waker.clone()));
    }
    let mut changed = false;
    if let Some(rx) = &v.input {
        let mut latest = None;
        loop {
            match rx.try_recv() {
                Ok(list) => latest = Some(list),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    tx.quit();
                    return false;
                }
            }
        }
        if let Some(mut list) = latest
            && let Some(projector) = list.projectors.pop()
        {
            v.apply(projector, list.displays, tx);
            if !s.headless {
                let saved = crate::desktop::Layout::load().preview;
                s.layout.preview.projector_rate = saved.projector_rate;
                s.layout.preview.resolution = saved.resolution;
            }
            changed = true;
        }
    }
    let Some(p) = &v.projector else {
        return changed;
    };
    let heading = super::title(&s.session, p);
    if heading != v.title {
        tx.set_title(heading.clone());
        v.title = heading;
    }
    if let Some(at) = v.report_at {
        if now < at {
            tx.wake_at_key(PLACEMENT, at);
        } else if connected {
            if v.enter_on.is_some() {
                // No native acknowledgement of the move. A late report
                // from the old display must not overwrite the request.
                tx.quit();
                return false;
            }
            v.pending_fullscreen = None;
            v.report_at = None;
            let Some(placement) = v.measured(&p.placement) else {
                tx.quit();
                return false;
            };
            // Windows doesn't send the daemon's device_changed event.
            // Check the local monitor even if Windows reused its bounds;
            // an unchanged placement needs no RPC.
            #[cfg(windows)]
            if placement.fullscreen && placement.display.is_some() && engine::is_local() {
                v.report_at = Some(now + 1.0);
                tx.wake_at_key(PLACEMENT, now + 1.0);
            }
            if !p.shown || p.placement != placement {
                let Some(p) = &mut v.projector else {
                    return changed;
                };
                p.shown = true;
                p.placement = placement.clone();
                let params = PlaceParams {
                    id: p.id.clone(),
                    placement,
                    shown: true,
                };
                s.call(Method::ProjectorPlace(Box::new(params)), |s, result| {
                    if let Err(error) = result {
                        s.error(format!("Couldn’t place the projector: {error}"));
                    }
                });
            }
        }
    }
    changed
}
