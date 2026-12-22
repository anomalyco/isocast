//! What viewers see and hear while covered, and the keys for it.
use super::rows::{bands, choice, setting, toggle};
use super::{App, Draft, Group, at, edit, hotkeys};
use crate::{cover, model};

pub(super) fn groups(s: &App, d: &Draft) -> Vec<Group> {
    let setup = &d.setup;
    let current = setup.cover.scene.as_deref();
    let open = d.device_picker.as_deref() == Some("cover");
    let shown = current.map_or("Black", |id| {
        model::find_scene(setup, id).map_or(id, model::scene_name)
    });
    let mut picker = vec![setting(
        "Viewers see",
        choice(
            "settings/cover/scene",
            format!("{shown}  ▾"),
            open,
            move |s| edit(s, |d| d.device_picker = (!open).then(|| "cover".into())),
        )
        .grow(1.0)
        .shrink()
        .justify_between()
        .label(format!("Viewers see: {shown}")),
    )];
    if open {
        let option = |key: String, name: &str, id: Option<String>, active: bool| {
            choice(key, name, active, move |s| {
                edit(s, |d| {
                    d.setup.cover.scene = id.clone();
                    d.device_picker = None;
                })
            })
            .h(28.0)
            .ml(154.0)
        };
        picker.push(option(
            "settings/cover/black".into(),
            "Black",
            None,
            current.is_none(),
        ));
        for scene in &setup.scenes {
            let name = model::scene_name(scene);
            let key = format!("settings/cover/scene/{}", scene.id);
            picker.push(if cover::exposes(setup, scene) {
                option(key, &format!("{name} · shows a screen"), None, false)
                    .disabled(true)
                    .inert()
                    .opacity(0.4)
            } else {
                let active = current == Some(scene.id.as_str());
                option(key, name, Some(scene.id.clone()), active)
            });
        }
    }
    let mute = toggle(
        "cover/mute",
        "Mute microphones",
        setup.cover.mute,
        |d, on| d.setup.cover.mute = on,
    );
    let rows = [
        at("cover/scene", bands(picker)),
        at("cover/mute", mute),
        at(
            "cover/hotkey",
            hotkeys::row_for(s, "cover.toggle", "Hotkey"),
        ),
    ];
    vec![
        Group::new("Cover", rows)
            .hint("ISO files and the replay buffer still hold what was on screen."),
    ]
}
