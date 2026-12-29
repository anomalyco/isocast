//! Desktop shell for the same isocastd API as the CLI and the other desktop client.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod alerts;
mod app;
mod canvas;
#[cfg(test)]
mod checks;
mod client;
#[cfg(not(target_os = "macos"))]
mod compositor;
mod controls;
mod cover;
mod cues;
#[cfg(test)]
mod desk;
mod desktop;
mod diagnostics;
mod history;
mod hotkeys;
mod kit;
mod library;
mod mixer;
mod palette;
#[cfg(target_os = "macos")]
mod platform;
mod preview;
mod projectors;
mod properties;
mod remote;
mod scenes;
mod settings;
mod shows;
mod sources;
#[allow(dead_code, unused_imports)]
mod update;
#[cfg(any(target_os = "macos", windows))]
mod update_host;
mod wizard;
#[cfg(target_os = "linux")]
mod x11_pick;
#[cfg(target_os = "linux")]
#[path = "../../isocast-platform-linux/src/x11_session.rs"]
mod x11_session;
mod zoom;

// The toolkit-independent parts of the desktop client, including the
// actual RPC worker, watcher and session history. No window.
#[allow(dead_code)]
mod clock;
#[allow(dead_code)]
mod daemon;
#[allow(dead_code)]
mod engine;
#[allow(dead_code)]
mod model;
#[allow(dead_code)]
mod session;

use anyhow::{Context, Result, bail};
use app::App;
use rune::{AppSpec, CloseResponse, QuitResponse};

// Mona Sans and Hubot Sans (github/mona-sans 2.027, github/hubot-sans) and
// Martian Mono (evilmartians/mono), SIL OFL 1.1: the projects' own static
// cuts, unmodified. One we cut ourselves would be a Modified Version, which
// may not carry a Reserved Font Name. Licences: assets/fonts/LICENSE-*.
const FONTS: &[&[u8]] = &[
    include_bytes!("../../../assets/fonts/MonaSans-Regular.ttf"),
    include_bytes!("../../../assets/fonts/MonaSans-Light.ttf"),
    include_bytes!("../../../assets/fonts/MonaSans-Medium.ttf"),
    include_bytes!("../../../assets/fonts/MonaSans-SemiBold.ttf"),
    include_bytes!("../../../assets/fonts/HubotSans-Medium.ttf"),
    include_bytes!("../../../assets/fonts/MartianMono-ExtraLight.ttf"),
];

fn main() -> Result<()> {
    #[cfg(target_os = "macos")]
    if std::env::var_os("RUNE_VIDEO_LAYER").is_none() && desktop::preview_video_layer() {
        // SAFETY: before Rune, logging or any worker threads start.
        unsafe { std::env::set_var("RUNE_VIDEO_LAYER", "1") };
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() && x11_session::x11_session() {
            // SAFETY: before Rune, logging or any worker threads start.
            unsafe { std::env::remove_var("WAYLAND_DISPLAY") };
        }
        if std::env::args().nth(1).as_deref() == Some("--x11-pick") {
            return x11_pick::run();
        }
    }
    #[cfg(windows)]
    if let Some(result) = update::command_line(&std::env::args().skip(1).collect::<Vec<_>>()) {
        return result;
    }
    isocast_client::set_default_by("app");
    let mut target = None;
    let mut projector = None;
    let mut state = None;
    let mut flags = Vec::new();
    let mut args = std::env::args().skip(1);
    let mut wait = 0;
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--engine" => target = Some(value()?),
            "--projector" => projector = Some(value()?),
            "--state" => state = Some(value()?),
            "--wait-ms" => {
                wait = value()?
                    .parse::<u64>()
                    .context("--wait-ms expects milliseconds")?
                    .min(30_000)
            }
            "--snapshot" => flags.extend(["--snap".into(), value()?]),
            "--version" | "-V" => {
                println!("Isocast {} (Rune)", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--help" | "-h" => {
                println!(
                    "isocast-rune [--engine TARGET] [--projector TARGET]\n\
                    Offscreen: --snapshot OUT.png [--size WxH] [--scale N] [--state PANEL] [--wait-ms MS]\n\
                    Rune: --tree OUT.json, --script INPUT.json, --at SECONDS\n\
                    Use scripts/snapshot.sh for an isolated engine."
                );
                return Ok(());
            }
            _ => flags.push(arg),
        }
    }
    engine::select(target.as_deref())?;
    // Layout callbacks measure the canvas and dock widths. Run Rune's
    // zero-time layout passes before capturing even the very first frame.
    if flags
        .iter()
        .any(|arg| matches!(arg.as_str(), "--snap" | "--tree"))
        && !flags.iter().any(|arg| arg == "--settle")
    {
        flags.push("--settle".into());
    }
    // Rune tooling can send real input. Never replay a script or capture
    // diagnostics on the user's regular engine, including via a symlink.
    let headless = !flags.is_empty() || state.is_some();
    if headless {
        let socket = isocast_protocol::api::socket_path();
        let own = isocast_protocol::api::default_socket_path();
        let folder = |p: &std::path::Path| p.parent().and_then(|p| p.canonicalize().ok());
        let same_socket = socket
            .canonicalize()
            .ok()
            .is_some_and(|path| own.canonicalize().is_ok_and(|own| path == own));
        if !engine::is_local()
            || isocast_protocol::api::path_env("ISOCAST_SOCKET").is_none()
            || socket == own
            || same_socket
            || (socket.file_name() == own.file_name()
                && folder(&socket).is_some()
                && folder(&socket) == folder(&own))
        {
            bail!(
                "Rune tooling requires an isolated local ISOCAST_SOCKET. Use scripts/snapshot.sh."
            );
        }
    }
    // Skip projector children: `isocast-diagnostics` stops scanning abnormal
    // `isocast-ui` runs at the newest clean marker, so a projector exiting
    // cleanly on stdin EOF would mask a crashed main window.
    let _logs = projector
        .is_none()
        .then(|| isocast_diagnostics::init("isocast-ui", true));
    let spec = AppSpec {
        fonts: FONTS,
        families: ("Mona Sans", "Martian Mono"),
        min_size: Some(if projector.is_some() {
            (240., 135.)
        } else {
            (960., 620.)
        }),
        setup: Some(app::start),
        poll: Some(app::poll),
        on_key: Some(desktop::key),
        ..AppSpec::without_init("Isocast", (1280., 800.), desktop::view)
    };
    let mut window = spec
        .with_state(App::new(projector.as_deref(), headless, state, wait))
        .app_id("dev.isocast.Isocast")
        .args(flags)
        .settle_ready(std::time::Duration::from_secs(6), App::capture_ready)
        .on_key_capture(key_capture)
        .on_key_up_capture(|s, event, tx| {
            palette::key_up(s, event);
            hotkeys::key_up(s, event, tx)
        })
        .on_modifiers(hotkeys::modifiers)
        .on_focus(hotkeys::focus)
        .on_visibility(app::visibility)
        .media_keys()
        .on_quit(desktop::save)
        .on_close_request(|s, _| {
            if s.can_leave() {
                CloseResponse::Close
            } else {
                CloseResponse::Defer
            }
        })
        .on_quit_request(|s, _| {
            if s.can_leave() {
                QuitResponse::Quit
            } else {
                QuitResponse::Defer
            }
        });
    #[cfg(not(target_os = "macos"))]
    {
        window = window.compositor(preview::VideoCompositor::default());
    }
    window = window.on_frame_drawn(|rt| rt.state.feeds.drawn());
    if projector.is_none() {
        window = desktop::menus(window).chrome(rune::Chrome {
            traffic_lights: Some(canvas::LIGHTS),
            ..rune::Chrome::DEFAULT
        });
    } else {
        // Standard titled frame on macOS so traffic lights never cover
        // windowed single-view video and the projector title stays visible;
        // fullscreen still offsets multiview by `chrome.top` in `tiles.rs`.
        window = window
            .chrome(rune::Chrome {
                full_size_content: false,
                ..rune::Chrome::DEFAULT
            })
            .on_placement(projectors::placement);
    }
    #[cfg(windows)]
    match compositor::windows_gpu() {
        Ok(gpu) => window = window.with_gpu(gpu),
        Err(error) => {
            isocast_diagnostics::diagnostic!(
                "warn";
                "could not prepare shared Windows GPU, letting Rune choose one: {error:#}"
            );
        }
    }
    // Normal quits bypass the return from try_run on every platform. Startup
    // and display errors still return, so keep `_logs` and the cleanup below
    // for those paths.
    rune::fast_exit(on_exit);
    let result = window.try_run().map_err(anyhow::Error::msg);
    if let Err(error) = &result {
        isocast_diagnostics::diagnostic!("error"; "window failed: {error:#}");
    }
    #[cfg(windows)]
    update::cleanup();
    result
}

/// `hotkeys::key` enforces `quit`, `menu`, and `confirmation` blocks itself so
/// non-typing `cover.on` and `cover.toggle` still reach the engine.
fn key_capture(s: &mut App, event: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
    palette::key_first(s, event, tx.key_repeat(), tx.clock()) || hotkeys::key(s, event, tx)
}

fn on_exit() {
    #[cfg(windows)]
    update::cleanup();
    isocast_diagnostics::clean_exit();
}
