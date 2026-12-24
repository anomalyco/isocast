//! `mouse_zoom`: zoom a screen source to the mouse, and back.
//!
//! Which sources are zoomed ([`Zooms`]) is one for the process, handed to
//! every engine it starts as the cover's gate is. It isn't part of the
//! setup, so zooming never makes a revision, and it starts off with the
//! engine.

use super::*;
use isocast_engine::zoom::Zooms;
use isocast_protocol::zoom::{MouseZoomParams, MouseZoomed, ZOOM_KINDS, zoomable};

#[derive(Default)]
pub(crate) struct Runtime {
    pub(crate) zooms: Arc<Zooms>,
    /// One change at a time, so its events come in the order they happened.
    changing: Mutex<()>,
}

/// Why this engine can't zoom to the mouse, if it can't.
fn unavailable() -> Option<&'static str> {
    // A developer's scripted screen has a pointer everywhere.
    let scripted = std::env::var_os("ISOCAST_TEST_SCREEN").is_some();
    if cfg!(target_os = "macos") || (scripted && isocast_diagnostics::developer()) {
        None
    } else if cfg!(target_os = "linux") {
        Some(
            "zooming to the mouse needs an engine on macOS: Linux desktops don't tell apps where \
             the pointer is. Crop the item to enlarge part of the screen",
        )
    } else {
        Some(
            "zooming to the mouse needs an engine on macOS so far. Crop the item to enlarge part \
             of the screen",
        )
    }
}

impl Daemon {
    pub(crate) fn mouse_zoom(&self, params: MouseZoomParams) -> Result<MouseZoomed, RpcError> {
        let invalid = |message: String| RpcError {
            code: RpcError::INVALID_PARAMS,
            message,
        };
        if let Some(why) = unavailable() {
            return Err(RpcError {
                code: RpcError::UNSUPPORTED,
                message: format!("mouse_zoom: {why}"),
            });
        }
        let MouseZoomParams { source: id, on } = params;
        let _changing = self.zoom.changing.lock();
        let state = self.state.read();
        let setup = state
            .setup
            .as_ref()
            .ok_or_else(|| state.no_setup("zooming needs a screen source"))?;
        let screens = || {
            let screens = setup.sources.iter().filter(|s| zoomable(&s.kind));
            let ids: Vec<&str> = screens.map(|s| s.id.as_str()).collect();
            match ids.is_empty() {
                true => "none; add a display source".into(),
                false => ids.join(", "),
            }
        };
        let Some(source) = setup.source(&id) else {
            return Err(invalid(format!(
                "source: no source {id:?}; sources that can zoom: {}",
                screens()
            )));
        };
        if !zoomable(&source.kind) {
            return Err(invalid(format!(
                "source: {id:?} is a {} source, and only {} sources zoom to the mouse; sources \
                 that can: {}",
                source.kind.label(),
                ZOOM_KINDS.join(" and "),
                screens()
            )));
        }
        let zoom = source.mouse_zoom.unwrap_or_default();
        let on_air = state.scene.iter().chain(state.canvas_scenes.values());
        let shown = on_air
            .filter_map(|scene| setup.scenes.iter().find(|s| s.id == *scene))
            .any(|scene| scene.video_sources(&setup.scenes).contains(&id.as_str()));
        // Release `state` before `switch`, which queries WindowServer for
        // display bounds and the current pointer location.
        drop(state);
        let (on, changed) = self.zoom.zooms.switch(&id, now(), on);
        if changed {
            let control = self.state.read().control();
            if let Some(control) = control {
                // A take says when it was zoomed at once, so a crash keeps it.
                control.note_changed();
            }
            self.publish(Event::MouseZoomChanged {
                source: id.clone(),
                on,
            });
        }
        let mut warnings = Vec::new();
        if on && !shown {
            warnings.push(format!(
                "no scene on air shows {id:?}; it is zoomed whenever one does"
            ));
        }
        Ok(MouseZoomed {
            source: id,
            on,
            changed,
            zoom,
            warnings,
        })
    }

    /// `status.zoomed`: the live setup's sources that are zoomed now.
    pub(crate) fn zoomed(&self, setup: Option<&Setup>) -> Vec<String> {
        let mut zoomed = self.zoom.zooms.on();
        zoomed.retain(|id| setup.is_some_and(|setup| setup.source(id).is_some()));
        zoomed
    }
}
