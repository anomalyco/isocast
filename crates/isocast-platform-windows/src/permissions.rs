//! Windows asks no permission for screen, window or output-audio capture,
//! and desktop apps get no per-app prompt for cameras and microphones.
//! What can stop them is a privacy switch in Settings: Camera or
//! Microphone access for this device, for this user, or for desktop apps.
//! Those switches are read here, from the consent store Settings writes
//! (never written, and nothing is opened or prompted by reading them).

use std::thread;

use anyhow::{Context, Result, anyhow};
use isocast_protocol::devices::{
    Permission, PermissionAction, PermissionDetail, PermissionKind, Permissions, PermissionsReport,
};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR, w};

use crate::system::registry_string_in;

/// Where Settings › Privacy keeps a capability's switches.
const CONSENT_STORE: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore";

/// Which privacy switch turns a capability off for Isocast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Switch {
    /// "Camera access" for every user of this PC (an administrator's).
    Device,
    /// "Camera access" / "Let apps access your camera" for this user.
    User,
    /// "Let desktop apps access your camera".
    DesktopApps,
}

/// The switch that blocks `capability` (`webcam`, `microphone`), if any.
/// A missing value is Windows' default: allowed.
fn blocked(capability: &str) -> Option<Switch> {
    let denied = |root: HKEY, subkey: &str| {
        let subkey = HSTRING::from(subkey);
        registry_string_in(root, PCWSTR(subkey.as_ptr()), w!("Value"))
            .is_some_and(|value| value.eq_ignore_ascii_case("Deny"))
    };
    let key = format!(r"{CONSENT_STORE}\{capability}");
    let non_packaged = format!(r"{key}\NonPackaged");
    // Skip `Policies\Microsoft\Windows\AppPrivacy`: those GPO keys apply to
    // packaged apps only, and `Denied` hard-blocks camera open for this
    // unpackaged desktop app.
    if denied(HKEY_LOCAL_MACHINE, &key) {
        Some(Switch::Device)
    } else if denied(HKEY_CURRENT_USER, &key) {
        Some(Switch::User)
    } else if denied(HKEY_LOCAL_MACHINE, &non_packaged) || denied(HKEY_CURRENT_USER, &non_packaged)
    {
        Some(Switch::DesktopApps)
    } else {
        None
    }
}

fn capability(permission: PermissionKind) -> Option<&'static str> {
    match permission {
        PermissionKind::Camera => Some("webcam"),
        PermissionKind::Microphone => Some("microphone"),
        PermissionKind::ScreenRecording | PermissionKind::SystemAudio => None,
    }
}

fn state(permission: PermissionKind) -> (Permission, Option<Switch>) {
    match capability(permission).and_then(blocked) {
        Some(switch) => (Permission::Denied, Some(switch)),
        None => (Permission::Granted, None),
    }
}

pub(crate) fn states() -> Permissions {
    Permissions {
        screen_recording: state(PermissionKind::ScreenRecording).0,
        camera: state(PermissionKind::Camera).0,
        microphone: state(PermissionKind::Microphone).0,
        system_audio: state(PermissionKind::SystemAudio).0,
    }
}

fn settings_url(permission: PermissionKind) -> &'static str {
    match permission {
        PermissionKind::Camera => "ms-settings:privacy-webcam",
        PermissionKind::Microphone => "ms-settings:privacy-microphone",
        // Nothing to switch on: the privacy overview, if asked for at all.
        PermissionKind::ScreenRecording | PermissionKind::SystemAudio => "ms-settings:privacy",
    }
}

/// What to do about a switch that's off, in Settings' words.
fn next_step(permission: PermissionKind, switch: Switch) -> String {
    let (device, page) = match permission {
        PermissionKind::Microphone => ("microphone", "Microphone"),
        _ => ("camera", "Camera"),
    };
    let which = match switch {
        Switch::Device => format!(
            "{page} access is off for this PC. Turn on {page} access (an administrator may \
             need to)"
        ),
        Switch::User => format!("{page} access is off. Turn on {page} access"),
        Switch::DesktopApps => format!(
            "Desktop apps can't use the {device}. Turn on Let desktop apps access your {device}"
        ),
    };
    format!(
        "{which} in Settings › Privacy & security › {page}, then come back: this updates by \
         itself."
    )
}

pub(crate) fn report() -> PermissionsReport {
    let mut permissions = Permissions {
        screen_recording: Permission::Granted,
        camera: Permission::Granted,
        microphone: Permission::Granted,
        system_audio: Permission::Granted,
    };
    let details = PermissionKind::ALL
        .into_iter()
        .map(|permission| {
            let (state, switch) = state(permission);
            let needed_for = match permission {
                PermissionKind::ScreenRecording => {
                    permissions.screen_recording = state;
                    "Display and window capture"
                }
                PermissionKind::Camera => {
                    permissions.camera = state;
                    "Cameras and capture cards"
                }
                PermissionKind::Microphone => {
                    permissions.microphone = state;
                    "Microphones and audio interfaces"
                }
                PermissionKind::SystemAudio => {
                    permissions.system_audio = state;
                    "What this PC plays"
                }
            };
            PermissionDetail {
                permission,
                state,
                needed_for: needed_for.into(),
                action: if switch.is_some() {
                    PermissionAction::OpenSettings
                } else {
                    PermissionAction::None
                },
                settings_url: settings_url(permission).into(),
                next_step: switch.map(|switch| next_step(permission, switch)),
                restart_after_granting: false,
                app: "Isocast (desktop)".into(),
                app_path: None,
                denied_without_prompt: false,
            }
        })
        .collect();
    PermissionsReport {
        permissions,
        app: "Isocast (desktop)".into(),
        details,
    }
}

/// Only an explicit open-settings request reaches this function. Merely
/// listing/requesting permission never opens UI or changes system settings.
pub(crate) fn open(permission: PermissionKind) -> Result<String> {
    let url = settings_url(permission);
    // ShellExecuteExW expects an STA with OLE1 DDE disabled; RPC threads are
    // implicit MTA members. SEE_MASK_NOASYNC finishes the launch before this
    // short-lived thread uninitializes COM and exits.
    thread::Builder::new()
        .name("Windows open settings".into())
        .spawn(move || -> Result<()> {
            struct Sta;
            impl Drop for Sta {
                fn drop(&mut self) {
                    unsafe { CoUninitialize() };
                }
            }
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }
                .ok()
                .context("permission.settings: could not initialize COM STA")?;
            let _sta = Sta;
            let wide: Vec<u16> = url.encode_utf16().chain(Some(0)).collect();
            let mut info = SHELLEXECUTEINFOW {
                cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
                fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
                lpVerb: w!("open"),
                lpFile: PCWSTR(wide.as_ptr()),
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            unsafe { ShellExecuteExW(&mut info) }
                .with_context(|| format!("permission.settings: Windows could not open {url}"))
        })
        .context("permission.settings: could not spawn settings thread")?
        .join()
        .map_err(|_| anyhow!("permission.settings: settings launcher thread panicked"))??;
    Ok(url.into())
}
