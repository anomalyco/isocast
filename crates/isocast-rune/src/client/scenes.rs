//! Scene controls follow the edited canvas. Linked canvases share the
//! main scene; independent canvases have their own program and preview.

use isocast_protocol::api::Method;
use isocast_protocol::{CanvasId, Transition};

use crate::session::Selection;
use crate::{App, clock};

impl App {
    pub fn select(&mut self, path: &str) {
        self.session.selection = self
            .session
            .editing_scene()
            .filter(|_| !path.is_empty())
            .map(|scene| Selection {
                scene,
                path: path.to_owned(),
            });
        self.prune_selection();
    }

    pub(super) fn prune_selection(&mut self) {
        let s = &mut self.session;
        if let Some(selected) = &s.selection
            && (s.editing_scene().as_ref() != Some(&selected.scene)
                || s.selected(|_, _| ()).is_none())
        {
            s.selection = None;
        }
    }

    pub fn choose_scene(&mut self, id: &str) {
        let s = &mut self.session;
        s.selection = None;
        let canvas = s.scene_canvas();
        let scene = id.to_owned();
        if s.studio {
            self.stage(canvas, scene);
        } else {
            if canvas.is_main() {
                s.scene = Some(scene.clone());
            } else {
                s.canvas_scenes.insert(canvas, scene.clone());
            }
            self.switch(
                Method::SwitchScene {
                    scene,
                    transition: None,
                    canvas,
                },
                "Couldn’t switch scenes",
            );
        }
    }

    pub fn take(&mut self, transition: Option<Transition>) {
        let s = &mut self.session;
        let canvas = s.scene_canvas();
        let Some(preview) = s.staged().cloned() else {
            return;
        };
        // The scene that went off air is staged now. The end of a
        // double-click, or Return held down, would put it straight back.
        let back = s.taken_off.as_ref() == Some(&(canvas, preview.clone()));
        if self.pressed_twice("take") && back {
            return;
        }
        let s = &mut self.session;
        s.taken_off = s.on_air().map(|scene| (canvas, scene.clone()));
        if canvas.is_main() {
            s.preview = s.scene.replace(preview);
        } else if let Some(old) = s.canvas_scenes.insert(canvas, preview) {
            s.canvas_previews.insert(canvas, old);
        } else {
            s.canvas_previews.remove(&canvas);
        }
        self.prune_selection();
        self.switch(
            Method::Take { transition, canvas },
            "Couldn’t take the preview to air",
        );
    }

    pub fn set_studio(&mut self, on: bool) {
        self.session.studio = on;
        self.session.selection = None;
        if !on {
            self.session.preview = None;
            self.switch(Method::ClearPreview, "Couldn’t leave Studio Mode");
        } else if self.session.preview.is_none()
            && let Some(scene) = self.session.scene.clone().or_else(|| {
                self.session
                    .setup
                    .as_ref()?
                    .scenes
                    .first()
                    .map(|sc| sc.id.clone())
            })
        {
            self.stage(CanvasId::Main, scene);
        }
        self.stage_extra_preview();
    }

    pub fn stage_extra_preview(&mut self) {
        let s = &mut self.session;
        let canvas = s.scene_canvas();
        if canvas.is_main() {
            return;
        }
        if !s.studio {
            if s.canvas_previews.remove(&canvas).is_some() {
                self.switch(
                    Method::ClearCanvasPreview { canvas },
                    "Couldn’t clear the canvas preview",
                );
            }
        } else if !s.canvas_previews.contains_key(&canvas)
            && let Some(scene) = s.on_air().cloned().or_else(|| s.editing_scene())
        {
            self.stage(canvas, scene);
        }
    }

    fn stage(&mut self, canvas: CanvasId, scene: String) {
        if canvas.is_main() {
            self.session.preview = Some(scene.clone());
        } else {
            self.session.canvas_previews.insert(canvas, scene.clone());
        }
        self.switch(
            Method::Preview { scene, canvas },
            "Couldn’t put the scene in preview",
        );
    }

    fn switch(&mut self, method: Method, title: &'static str) {
        let at = clock::now();
        self.session.switched_at = Some(at);
        self.call(method, move |s, result| {
            if let Err(error) = result {
                s.error(format!("{title}: {error}"));
                // A refused switch needs an authoritative read immediately,
                // unless a newer optimistic switch is already on its way.
                if s.session.switched_at == Some(at) {
                    s.session.switched_at = None;
                    s.read_status(true);
                }
            }
        });
    }
}
