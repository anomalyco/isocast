//! The setup itself, the preview, updates and what macOS allows.
use isocast_protocol::api::Method;
use isocast_protocol::devices::{Permission, PermissionKind};
use isocast_protocol::hello::EngineOs;

use super::rows::{Field, bands, button, choices, number, setting, toggle, units};
use super::{App, Draft, Group, PERMISSIONS, WIZARD, at, band, current, edit, engine, kit, leave};

pub(super) fn groups(s: &App, d: &Draft) -> Vec<Group> {
    let name = kit::field("settings/name", &d.setup.name, "Setup name", |s, text| {
        edit(s, |d| d.setup.name = text)
    })
    .label("Setup name");
    let mut setup = vec![at("general/name", setting("Name", name))];
    let status = s.session.status.as_ref();
    if let Some(file) = status.and_then(|x| x.setup_file.as_ref()) {
        let path = kit::mono(file.path.display().to_string()).truncate_middle();
        setup.push(at("general/file", setting("File", path)));
    }
    let wizard = button("settings/wizard", format!("{}…", WIZARD.name), |s| {
        leave(s, WIZARD)
    });
    setup.push(at("general/wizard", setting("Configuration", wizard)));

    let snapping = toggle(
        "snapping",
        "Snap sources to edges and center",
        d.preview.snapping,
        |d, on| d.preview.snapping = on,
    );
    let distance = number(
        d,
        Field("general/snap-distance", "snap-distance", "Snap distance"),
        d.preview.distance,
        1..=40,
        |d, n| d.preview.distance = n,
    );
    let rate = choices(
        "preview-rate",
        Some(d.preview.limit_fps),
        [(false, "Match canvas"), (true, "Up to 30 fps")],
        |d, limit| d.preview.limit_fps = limit,
    );
    let projector_rate = choices(
        "projector-rate",
        Some(d.preview.projector_rate),
        crate::desktop::ProjectorRate::OPTIONS,
        |d, rate| d.preview.projector_rate = rate,
    );
    let mut preview = vec![
        at("general/snapping", snapping),
        at(
            "general/snap-distance",
            setting("Snap distance", units(distance, "pt")),
        ),
        at("general/preview-rate", setting("Frame rate", rate)),
        at(
            "general/projector-rate",
            setting("Projector frame rate", projector_rate),
        ),
    ];
    let show_resolution = crate::preview::has_resolution_setting();
    if show_resolution {
        let resolution = choices(
            "preview-resolution",
            Some(d.preview.resolution),
            crate::desktop::PreviewResolution::OPTIONS,
            |d, resolution| d.preview.resolution = resolution,
        );
        preview.push(at(
            "general/preview-resolution",
            setting("Maximum width", resolution),
        ));
    }
    let mut preview = Group::new("Preview", preview);
    if show_resolution {
        preview = preview.hint(
            "Maximum width also covers projectors, up to 3840 px; higher values use more CPU and memory.",
        );
    }
    let mut groups = vec![Group::new("Setup", setup), preview];
    if crate::update::available() {
        let now = button("settings/check-updates", "Check for Updates…", |_| {
            crate::update::check_now()
        });
        let mut rows = vec![setting("Isocast", now)];
        if crate::update::automatic_available() {
            rows.push(toggle(
                "auto-updates",
                "Check for updates automatically",
                d.updates,
                |d, on| d.updates = on,
            ));
        }
        groups.push(Group::new("Updates", [at("general/updates", bands(rows))]));
    }
    let review = button("settings/permissions", "Permissions…", |s| {
        leave(s, PERMISSIONS)
    });
    let allowed = band()
        .child(
            kit::muted(permissions(s))
                .wrap_anywhere()
                .shrink()
                .grow(1.0),
        )
        .child(review);
    groups.push(Group::new(
        "Permissions",
        [at("general/permissions", allowed)],
    ));
    groups
}

/// The Permissions window says what to do about each one.
fn permissions(s: &App) -> String {
    let Some(report) = &s.settings.permissions else {
        return if s.settings.checking {
            "Checking…".into()
        } else {
            "Couldn’t check what Isocast may use.".into()
        };
    };
    let missing: Vec<_> = report
        .details
        .iter()
        .filter(|detail| !matches!(detail.state, Permission::Granted | Permission::Unknown))
        .map(|detail| detail.permission)
        .filter(|kind| {
            engine::os() != EngineOs::Windows
                || matches!(kind, PermissionKind::Camera | PermissionKind::Microphone)
        })
        .map(PermissionKind::label)
        .collect();
    if missing.is_empty() {
        "Nothing is blocked.".into()
    } else {
        format!("Not allowed yet: {}.", missing.join(", "))
    }
}

pub(super) fn check(s: &mut App) {
    if s.settings.checking || s.settings.permissions.is_some() {
        return;
    }
    s.settings.checking = true;
    let generation = s.settings.generation;
    s.call(Method::Permissions, move |s, result| {
        if !current(s, generation) {
            return;
        }
        s.settings.checking = false;
        s.settings.permissions = result
            .ok()
            .and_then(|value| serde_json::from_value(value).ok());
    });
}
