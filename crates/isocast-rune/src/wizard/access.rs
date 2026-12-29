use isocast_protocol::SourceKind;
use isocast_protocol::api::{CheckStatus, Doctor, DoctorParams, Opened, RequestPermissionsParams};
use isocast_protocol::devices::{
    Permission, PermissionAction, PermissionDetail, PermissionKind as Kind, PermissionsReport,
};
use isocast_protocol::hello::EngineOs;

use super::{
    App, El, Method, Page, Tx, available, call, col, current, el, engine, go, guide, heading,
    in_use, kit, note, row, separate_call,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum From {
    Welcome,
    Guide,
    Devices,
    Goal,
    Standalone,
}

#[derive(Default)]
pub(super) struct State {
    report: Option<PermissionsReport>,
    checking: bool,
    next_check: f64,
    check_error: String,
    pub(super) x11: bool,
    pub(super) hints: Vec<String>,
    #[cfg(target_os = "linux")]
    pub(super) offer_codec: bool,
    pub(super) step: bool,
}

pub(super) fn open(s: &mut App, from: From) {
    go(s, Page::Permissions(from));
    refresh(s);
    if engine::os() == EngineOs::Linux {
        linux_checks(s);
    }
}

// Check first, without mounting a step that would disappear under the
// pointer on Windows. Once shown, the step stays put after a grant.
pub(super) fn start_guide(s: &mut App) {
    if engine::os() == EngineOs::Macos {
        s.wizard.access.step = true;
        open(s, From::Guide);
        return;
    }
    call(
        s,
        "Checking access…",
        Method::Permissions,
        |s, report: PermissionsReport| {
            let blocked = report.details.iter().any(|d| {
                matches!(d.permission, Kind::Camera | Kind::Microphone)
                    && !matches!(d.state, Permission::Granted | Permission::Unknown)
            });
            let a = &mut s.wizard.access;
            a.step = blocked;
            a.report = Some(report);
            a.next_check = s.now + 1.;
            a.check_error.clear();
            if blocked {
                go(s, Page::Permissions(From::Guide));
            } else {
                guide::show_devices(s);
            }
            if engine::os() == EngineOs::Linux {
                linux_checks(s);
            }
        },
    );
}

fn refresh(s: &mut App) {
    if s.wizard.busy.is_some() || s.wizard.access.checking || !s.connected() {
        return;
    }
    let run = s.wizard.run;
    s.wizard.access.checking = true;
    s.call(Method::Permissions, move |s, reply| {
        if !current(s, run) {
            return;
        }
        let a = &mut s.wizard.access;
        a.checking = false;
        a.next_check = s.now + 1.;
        if !matches!(s.wizard.page, Page::Permissions(_)) || s.wizard.busy.is_some() {
            return;
        }
        let report = match reply.map_err(|e| e.message).and_then(|value| {
            serde_json::from_value::<PermissionsReport>(value).map_err(|e| e.to_string())
        }) {
            Ok(report) => report,
            Err(e) => {
                a.check_error = e;
                return;
            }
        };
        a.check_error.clear();
        a.report = Some(report);
    });
}

pub(super) fn poll(s: &mut App, now: f64, tx: &mut Tx) {
    const KEY: rune::WakeKey = rune::WakeKey::new(u64::from_be_bytes(*b"isoaccss"));
    if !s.connected() || s.wizard.busy.is_some() || s.wizard.access.checking {
        return;
    }
    if now >= s.wizard.access.next_check {
        refresh(s);
    } else {
        tx.wake_at_key(KEY, s.wizard.access.next_check);
    }
}

// Only run the local Debian package's verified downloader. A remote
// engine's suggested fix is text, never an executable or arguments.
#[cfg(target_os = "linux")]
const CODEC_INSTALLER: &str = "/usr/bin/isocast-openh264-install";

#[cfg(target_os = "linux")]
pub(super) fn can_download_codec() -> bool {
    engine::is_local()
        && std::env::var_os("ISOCAST_OPENH264").is_none()
        && std::path::Path::new(CODEC_INSTALLER).is_file()
}

#[cfg(target_os = "linux")]
pub(super) fn codec_offer() -> El {
    row().w_full().gap(12.).center_y()
        .child(note("OpenH264 Video Codec provided by Cisco Systems, Inc.\nFor software H.264 and live previews. Remove with isocast-openh264-install --remove.").grow(1.).min_w(0.))
        .child(kit::button("wizard/openh264", "Download OpenH264", |s| {
            if !s.wizard.access.offer_codec || !can_download_codec() {
                return;
            }
            super::background(s, "Downloading and verifying OpenH264…", || {
                let output = std::process::Command::new(CODEC_INSTALLER).output()?;
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let reason = stderr.lines().rev().find(|line| !line.trim().is_empty())
                        .unwrap_or("Run isocast-openh264-install to retry.");
                    anyhow::bail!("Couldn’t install OpenH264: {reason}");
                }
                Ok(())
            }, |s, ()| {
                s.wizard.access.offer_codec = false;
                linux_checks(s);
            });
        }))
}

pub(super) fn linux_checks(s: &mut App) {
    let run = s.wizard.run;
    let params = DoctorParams {
        setup: None,
        folder: None,
    };
    s.call(Method::Doctor(Box::new(params)), move |s, reply| {
        if !current(s, run) { return; }
        let a = &mut s.wizard.access;
        a.hints.clear();
        a.x11 = false;
        #[cfg(target_os = "linux")]
        { a.offer_codec = false; }
        let Ok(report) = reply.map_err(|e| e.message)
            .and_then(|v| serde_json::from_value::<Doctor>(v).map_err(|e| e.to_string())) else {
            a.hints.push("Couldn’t check screen sharing and H.264 support. Check Diagnostics before recording.".into());
            return;
        };
        for check in report.checks {
            #[cfg(target_os = "linux")]
            if check.name == "codec: OpenH264" && check.status != CheckStatus::Ok
                && check.fix.as_deref() == Some(CODEC_INSTALLER) && can_download_codec() {
                a.offer_codec = true;
                continue;
            }
            if check.name == "ScreenCast portal" {
                a.x11 = check.status == CheckStatus::Ok && check.detail.starts_with("X11 ");
            }
            if check.status != CheckStatus::Ok && matches!(check.name.as_str(),
                "ScreenCast portal" | "codec: OpenH264" | "PipeWire capture and playback") {
                a.hints.push(check.fix.unwrap_or(check.detail));
            }
        }
    });
}

fn request(s: &mut App, kind: Kind) {
    if !engine::is_local() || engine::os() != EngineOs::Macos {
        return;
    }
    let params = RequestPermissionsParams {
        permission: Some(kind),
    };
    separate_call(
        s,
        "Waiting for macOS…",
        Method::RequestPermissions(Some(params)),
        |s, report: PermissionsReport| {
            s.wizard.access.report = Some(report);
            s.wizard.access.check_error.clear();
            s.wizard.access.next_check = s.now + 1.;
        },
    );
}

fn settings(s: &mut App, kind: Kind) {
    if !engine::is_local() {
        return;
    }
    call(
        s,
        "Opening settings…",
        Method::OpenPermissionSettings { permission: kind },
        |s, _: Opened| s.wizard.access.next_check = s.now + 1.,
    );
}

fn restart(s: &mut App) {
    if !engine::is_local() || in_use(s) {
        return;
    }
    call(
        s,
        "Restarting the engine…",
        Method::ShutdownIfIdle,
        |s, _: serde_json::Value| {
            // The client's watcher reconnects and reloads the live setup.
            s.wizard.access.next_check = s.now + 1.5;
            s.wizard.access.report = None;
        },
    );
}

fn needed(s: &App, kind: Kind, report: &PermissionsReport) -> bool {
    let Some(setup) = &s.session.setup else {
        return kind != Kind::SystemAudio;
    };
    setup.sources.iter().any(|src| match src.kind {
        SourceKind::Display(_) | SourceKind::Window(_) | SourceKind::Application(_) => {
            kind == Kind::ScreenRecording
        }
        SourceKind::Camera(_) => kind == Kind::Camera,
        SourceKind::Microphone(_) => kind == Kind::Microphone,
        SourceKind::SystemAudio(_) | SourceKind::ApplicationAudio(_) => {
            if report.permissions.system_audio == Permission::Granted {
                kind == Kind::SystemAudio
            } else {
                kind == Kind::ScreenRecording
            }
        }
        _ => false,
    })
}

fn permission_row(s: &App, report: &PermissionsReport, d: &PermissionDetail) -> El {
    let kind = d.permission;
    let name = match kind {
        Kind::Camera => "Camera",
        Kind::Microphone => "Microphone",
        Kind::ScreenRecording => "Screen Recording",
        Kind::SystemAudio => "System Audio",
    };
    let state = match d.state {
        Permission::Granted => "Allowed",
        _ if d.action == PermissionAction::Restart => "Restart needed",
        Permission::NotDetermined => "Not asked yet",
        Permission::Denied => "Turned off",
        Permission::NotGranted => "Not allowed",
        Permission::Restricted => "Blocked",
        Permission::Unknown => "Checked at capture",
    };
    let mut line = row()
        .center_y()
        .gap(10.)
        .child(kit::title(name))
        .child(kit::muted(state).color(if d.state == Permission::Granted {
            kit::onair()
        } else {
            kit::dim()
        }))
        .child(el().grow(1.));
    let mut detail = if needed(s, kind, report) {
        d.needed_for.clone()
    } else if s.session.setup.is_some() {
        "This setup doesn’t use it.".into()
    } else {
        "Optional. Record app audio without screen recording access.".into()
    };
    if !matches!(d.state, Permission::Granted | Permission::Unknown) {
        let key = format!("wizard/access/{kind:?}");
        let app = if d.app.is_empty() {
            &report.app
        } else {
            &d.app
        };
        match d.action {
            PermissionAction::Request if engine::is_local() => {
                line = line.child(kit::button(key, "Allow…", move |s| request(s, kind)));
            }
            PermissionAction::OpenSettings => {
                detail = if engine::os() == EngineOs::Macos {
                    if d.denied_without_prompt {
                        format!(
                            "macOS didn’t show a prompt. Turn on “{app}” in Privacy & Security or update Isocast."
                        )
                    } else {
                        format!("Turn on “{app}” in System Settings › Privacy & Security.")
                    }
                } else {
                    d.next_step.clone().unwrap_or_else(|| {
                        format!(
                            "Allow desktop apps to use the {} in Windows Settings.",
                            kind.label()
                        )
                    })
                };
                if engine::is_local() {
                    if engine::os() == EngineOs::Macos && kind == Kind::ScreenRecording {
                        line = line.child(kit::quiet(
                            "wizard/register-screen",
                            "Not listed?",
                            move |s| request(s, kind),
                        ));
                    }
                    line = line.child(kit::button(key, "Open Settings", move |s| {
                        settings(s, kind)
                    }));
                }
            }
            PermissionAction::Restart => {
                detail = "Access is on. Restart the engine to use it.".into();
                if engine::is_local() {
                    line = line.child(available(
                        kit::button(key, "Restart Engine", restart),
                        !in_use(s),
                    ));
                }
            }
            PermissionAction::AskAdministrator => {
                detail = d
                    .next_step
                    .clone()
                    .unwrap_or_else(|| "Only an administrator can allow access.".into());
            }
            _ => {}
        }
    }
    col()
        .gap(4.)
        .py(8.)
        .px(10.)
        .fill(kit::inset())
        .child(line)
        .child(note(detail))
}

fn linux(s: &App, report: &PermissionsReport) -> El {
    let mut body = col()
        .gap(8.)
        .child(kit::title("Screens and windows"))
        .child(note(if s.wizard.access.x11 {
            "Choose a display or window in Isocast’s X11 picker."
        } else {
            "Choose what to share in the desktop’s screen-sharing dialog."
        }))
        .child(kit::title("Microphone and desktop audio"))
        .child(note(
            "Isocast uses PipeWire. No permission prompt is needed.",
        ))
        .child(kit::title("Camera"));
    match report.permissions.camera {
        Permission::Granted => body = body.child(note("Camera access is allowed.")),
        Permission::Denied | Permission::Restricted => {
            let command = "sudo usermod -aG video $USER";
            body = body.child(note("Sign in at the recording computer, or add your user to the video group and sign in again."))
                .child(kit::mono(command).selectable(true));
            if engine::is_local() {
                body = body.child(
                    kit::button("wizard/copy-access", "Copy Command", |_| {})
                        .on_press(move |_: &mut App, tx: &mut Tx| tx.copy(command)),
                );
            }
        }
        _ => body = body.child(note("No camera found.")),
    }
    body.children(
        s.wizard
            .access
            .hints
            .iter()
            .map(|hint| note(hint).selectable(true)),
    )
}

pub(super) fn view(s: &App, from: From) -> (El, El) {
    let a = &s.wizard.access;
    let mut body = col()
        .gap(8.)
        .key("wizard/permission-list")
        .on_window_focus(|s: &mut App, focused, _| {
            if focused {
                refresh(s);
            }
        })
        .child(heading("Capture permissions"));
    if !engine::is_local() {
        body = body.child(note("Change permissions on the recording computer. This window will update when access changes."));
    }
    if !a.check_error.is_empty() {
        body = body.child(note(&a.check_error));
    }
    if let Some(report) = &a.report {
        if engine::os() == EngineOs::Linux {
            body = body.child(linux(s, report));
        } else {
            body = body.children(
                report
                    .details
                    .iter()
                    .filter(|d| {
                        engine::os() != EngineOs::Windows
                            || matches!(d.permission, Kind::Camera | Kind::Microphone)
                    })
                    .map(|d| permission_row(s, report, d)),
            );
        }
    } else if a.check_error.is_empty() {
        body = body.child(note("Checking access…"));
    }
    let mut footer = row().w_full().center_y().gap(8.);
    if matches!(from, From::Guide) {
        footer = footer.child(kit::button("wizard/access-back", "Back", |s| {
            go(s, Page::Welcome)
        }));
    }
    footer = footer
        .child(kit::quiet("wizard/recheck", "Check Again", |s| {
            refresh(s);
            if engine::os() == EngineOs::Linux {
                linux_checks(s);
            }
        }))
        .child(el().grow(1.));
    footer = match from {
        From::Goal => footer.child(kit::primary("wizard/access-done", "Done", |s| {
            go(s, Page::Goal)
        })),
        From::Welcome => footer.child(kit::primary("wizard/access-done", "Done", |s| {
            go(s, Page::Welcome)
        })),
        From::Standalone => footer.child(kit::primary("wizard/access-done", "Done", |s| {
            if s.connected() {
                s.load_devices();
            }
            s.close_dialog();
        })),
        From::Devices | From::Guide => footer.child(kit::primary(
            "wizard/access-next",
            "Continue",
            guide::show_devices,
        )),
    };
    (body, footer)
}

#[test]
fn failed_refresh_clears_previous_x11_picker_guidance() {
    use serde_json::json;
    let mut desk = crate::desk::Desk::new();
    desk.calls.clear();
    desk.rt.update(|s, _| {
        go(s, Page::Welcome);
        linux_checks(s);
    });
    desk.settle();
    let (id, _) = desk.asks("doctor");
    desk.answer(
        id,
        json!({
            "machine": {"chip":"test","memory_gb":8,"cores":4,"os":"Linux","hardware_encoders":[]},
            "checks":[{"name":"ScreenCast portal","status":"ok","detail":"X11 capture"}]
        }),
    );
    assert!(desk.rt.state.wizard.access.x11);
    desk.rt.update(|s, _| linux_checks(s));
    desk.settle();
    let (id, _) = desk.asks("doctor");
    desk.refuse(id, -1, "unavailable");
    assert!(!desk.rt.state.wizard.access.x11);
}
