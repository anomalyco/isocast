//! The window's layout and what dragging does in it, checked on its own
//! element tree: no person, no screen, no engine (docs/motion-testing.md).
mod drag;
mod layout;
mod look;

use isocast_protocol::change::merge_patch;
use rune::{Chrome, ChromeInsets, Key, KeyEvent, Mods, PhysicalInput, PhysicalKeyCode};
use serde_json::{Value, json};

use crate::desk::Desk;

const FRAME: f64 = 1. / 60.;
const LONG: &str = "The Weekly Engineering Stream With Far Too Many Words In Its Name";
const WORD: &str = "Donaudampfschifffahrtselektrizitätenhauptbetriebswerkbauunterbeamten";

impl Desk {
    /// The window as it opens on a Mac: its fonts and its close buttons.
    fn window(size: (f32, f32)) -> Self {
        let mut desk = Self::sized(size);
        for font in crate::FONTS {
            desk.rt.add_static_font(font);
        }
        desk.rt.set_font_families("Mona Sans", "Martian Mono");
        if cfg!(target_os = "macos") {
            let mut insets = ChromeInsets::default();
            insets.leading = Chrome::DEFAULT.titlebar_inset();
            desk.rt.set_chrome_insets(insets);
        }
        desk.status["scene"] = json!("main");
        desk.wait(4.);
        desk
    }

    fn change(&mut self, change: impl FnOnce(&mut Value)) {
        change(&mut self.setup);
        self.changed("check");
        self.wait(1.);
    }

    /// Take the edits the window sent, as the engine does.
    fn serve(&mut self) {
        while let Some(at) = self.calls.iter().position(|(_, name, _)| name == "apply") {
            let (id, _, params) = self.calls.remove(at);
            self.setup = match params.get("patch") {
                Some(patch) => merge_patch(&self.setup, patch),
                None => params["setup"].clone(),
            };
            self.revision += 1;
            let applied = json!({"revision": self.revision, "changes": [], "notes": []});
            self.answer(id, applied);
        }
    }

    /// A moment passes, and the engine answers.
    fn tick(&mut self, seconds: f64) {
        self.wait(seconds);
        self.serve();
    }

    /// Escape as the window hears it: a drag takes it before any control.
    fn escape(&mut self) {
        let mods = Mods::NONE;
        let input = PhysicalInput::Key {
            key: PhysicalKeyCode::Escape,
            mods,
            pressed: true,
            repeat: false,
            text: None,
            consumed_mods: mods,
        };
        let key = KeyEvent {
            key: Key::Escape,
            mods,
        };
        self.rt.physical_key_input(input, key, None);
        self.tick(0.05);
    }

    fn resize(&mut self, size: (f32, f32)) {
        self.rt.set_viewport(size, 1.);
        self.rest();
    }

    /// Until everything has come to rest. What was measured in one frame is
    /// laid out in the next.
    fn rest(&mut self) {
        for _ in 0..3 {
            self.rt.settle_all();
            self.rt.frame(FRAME);
        }
    }
}

fn tone(id: String, name: String) -> Value {
    json!({"id": id, "name": name, "kind": "tone", "frequency": 440})
}

fn long(n: usize) -> String {
    let name = if n.is_multiple_of(3) { WORD } else { LONG };
    format!("{name} {n}")
}

/// COUNT more scenes, audio sources and items in the first scene, some of
/// them in groups, all with names nothing has room for.
fn crowd(setup: &mut Value, count: usize) {
    let sources = setup["sources"].as_array_mut().unwrap();
    for n in 0..count {
        sources.push(tone(format!("tone-{n}"), long(n)));
    }
    for source in sources.iter_mut().take(4) {
        source["name"] = json!(LONG);
    }
    let scenes = setup["scenes"].as_array_mut().unwrap();
    for n in 0..count {
        scenes.push(json!({"id": format!("scene-{n}"), "name": long(n), "items": []}));
    }
    scenes[0]["name"] = json!(LONG);
    let items = scenes[0]["items"].as_array_mut().unwrap();
    for n in 0..count {
        let rect = json!({"x": n * 40, "y": n * 20, "width": 320, "height": 180});
        let mut item = json!({"id": format!("{WORD}-{n}"), "source": "camera", "rect": rect});
        if n % 5 == 0 {
            let child = json!({"id": "inside", "source": "slides", "rect": rect});
            let group = json!({"id": "deeper", "rect": rect, "children": [child]});
            item = json!({"id": format!("group-{n}"), "rect": rect, "children": [group]});
        }
        items.push(item);
    }
}
