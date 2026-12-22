//! Matching saved camera and microphone sources against connected devices,
//! with safe USB port-change fallback.
//!
//! On macOS (and USB devices without serial numbers), a device's unique id
//! embeds its USB location, so plugging the same camera or microphone into
//! another port or cable changes its id. When the saved `device` selector no
//! longer matches any connected device and the source remembers `device_name`
//! and/or `device_model`, we fall back to a connected device with that
//! identity — only if exactly one unused device matches, never stealing a
//! device another source already uses, and surfacing a warning instead of
//! rewriting the setup file.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Result, bail};
use isocast_protocol::{CameraSource, MicrophoneSource, Setup, SourceKind};
use parking_lot::Mutex;

/// Minimal identity of a connected camera or microphone, enough to match by
/// id, name, or remembered name/model without querying formats or ScreenCaptureKit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub id: String,
    pub name: String,
    pub model: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum DeviceKind {
    Camera,
    Microphone,
}

impl DeviceKind {
    fn singular(self) -> &'static str {
        match self {
            Self::Camera => "camera",
            Self::Microphone => "microphone",
        }
    }

    fn plural(self) -> &'static str {
        match self {
            Self::Camera => "cameras",
            Self::Microphone => "microphones",
        }
    }
}

/// Physical device ids currently claimed by running or opening sources in a
/// live engine (or during a single `doctor` pass), keyed by `(kind, source_id)`.
#[derive(Default)]
pub(crate) struct DeviceClaims {
    by_source: HashMap<(DeviceKind, String), String>,
}

impl DeviceClaims {
    /// Physical device ids currently claimed by any source of `kind` not in
    /// `except`.
    fn used_by_others(&self, kind: DeviceKind, except: &HashSet<&str>) -> HashSet<String> {
        self.by_source
            .iter()
            .filter(|((k, src), _)| *k == kind && !except.contains(src.as_str()))
            .map(|(_, dev_id)| dev_id.clone())
            .collect()
    }

    pub(crate) fn claim(&mut self, kind: DeviceKind, source_id: &str, device_id: String) {
        self.by_source
            .insert((kind, source_id.to_string()), device_id);
    }

    pub(crate) fn release(&mut self, kind: DeviceKind, source_id: &str, device_id: &str) {
        let key = (kind, source_id.to_string());
        if self.by_source.get(&key).map(String::as_str) == Some(device_id) {
            self.by_source.remove(&key);
        }
    }
}

/// RAII lease releasing a source's claimed physical device id when its capture
/// stops or fails to open.
pub(crate) struct DeviceClaim {
    claims: Arc<Mutex<DeviceClaims>>,
    kind: DeviceKind,
    source_id: String,
    device_id: String,
}

impl Drop for DeviceClaim {
    fn drop(&mut self) {
        self.claims
            .lock()
            .release(self.kind, &self.source_id, &self.device_id);
    }
}

/// How a saved device selector resolved against the currently connected devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Resolution {
    /// Pass the selector straight through without claiming a specific id
    /// (e.g. microphone `"default"`, or no connected device matched so the
    /// platform's own wait/error path should run).
    Passthrough,
    /// Matched a specific connected device, either directly (`warning: None`)
    /// or via USB port-change fallback (`warning: Some(...)`).
    Matched {
        device_id: String,
        warning: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrimaryMatch<'a> {
    Unique(&'a DeviceIdentity),
    Ambiguous,
    None,
}

fn match_primary<'a>(devices: &'a [DeviceIdentity], query: &str) -> PrimaryMatch<'a> {
    if query.is_empty() {
        return PrimaryMatch::None;
    }
    let unique = |matches: Vec<&'a DeviceIdentity>| match matches.as_slice() {
        [only] => PrimaryMatch::Unique(only),
        [] => PrimaryMatch::None,
        _ => PrimaryMatch::Ambiguous,
    };
    let by_id: Vec<_> = devices.iter().filter(|d| d.id == query).collect();
    if !by_id.is_empty() {
        return unique(by_id);
    }
    let lower = query.to_lowercase();
    let by_name: Vec<_> = devices
        .iter()
        .filter(|d| d.name.to_lowercase() == lower)
        .collect();
    if !by_name.is_empty() {
        return unique(by_name);
    }
    let by_substring: Vec<_> = devices
        .iter()
        .filter(|d| d.name.to_lowercase().contains(&lower))
        .collect();
    unique(by_substring)
}

/// Match `query` against `devices` only when it resolves unambiguously:
/// exact id first, then exact name (case-insensitive), then name substring.
/// Ambiguous selectors return `None` so the user's selector stays untouched
/// for platform-native selection and errors.
pub fn primary_match<'a>(devices: &'a [DeviceIdentity], query: &str) -> Option<&'a DeviceIdentity> {
    match match_primary(devices, query) {
        PrimaryMatch::Unique(device) => Some(device),
        PrimaryMatch::Ambiguous | PrimaryMatch::None => None,
    }
}

/// Physical device ids that other sources in `setup` directly match (by
/// primary selector) or currently hold in `claims`. Sources saved with the
/// same `query` share one device (a camera shown whole and cropped), so they
/// don't take it from each other.
fn used_device_ids(
    kind: DeviceKind,
    source_id: &str,
    query: &str,
    candidates: &[DeviceIdentity],
    setup: &Setup,
    claims: Option<&DeviceClaims>,
) -> HashSet<String> {
    let selector = |other: &'_ SourceKind| match (kind, other) {
        (DeviceKind::Camera, SourceKind::Camera(c)) => Some(c.device.clone()),
        (DeviceKind::Microphone, SourceKind::Microphone(m)) if m.device != "default" => {
            Some(m.device.clone())
        }
        _ => None,
    };
    let mut sharing: HashSet<&str> = setup
        .sources
        .iter()
        .filter(|s| selector(&s.kind).as_deref() == Some(query))
        .map(|s| s.id.as_str())
        .collect();
    sharing.insert(source_id);
    let mut used = claims
        .map(|c| c.used_by_others(kind, &sharing))
        .unwrap_or_default();
    for other in &setup.sources {
        if sharing.contains(other.id.as_str()) {
            continue;
        }
        if let Some(q) = selector(&other.kind).as_deref()
            && let Some(matched) = primary_match(candidates, q)
        {
            used.insert(matched.id.clone());
        }
    }
    used
}

fn format_candidates(devices: &[&DeviceIdentity]) -> String {
    if devices.is_empty() {
        "none".to_string()
    } else {
        devices
            .iter()
            .map(|d| format!("{:?} (id {})", d.name, d.id))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Resolve a camera or microphone source against `candidates`, falling back to
/// `saved_name` / `saved_model` when `query` doesn't match any connected device.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve(
    kind: DeviceKind,
    source_id: &str,
    query: &str,
    saved_name: Option<&str>,
    saved_model: Option<&str>,
    candidates: &[DeviceIdentity],
    setup: &Setup,
    claims: Option<&DeviceClaims>,
) -> Result<Resolution> {
    if kind == DeviceKind::Microphone && query == "default" {
        return Ok(Resolution::Passthrough);
    }
    match match_primary(candidates, query) {
        PrimaryMatch::Unique(matched) => {
            return Ok(Resolution::Matched {
                device_id: matched.id.clone(),
                warning: None,
            });
        }
        // Leave ambiguous selectors untouched so the platform's own rules and
        // ambiguity errors apply (never silently pick one or trigger USB
        // port-change fallback).
        PrimaryMatch::Ambiguous => return Ok(Resolution::Passthrough),
        PrimaryMatch::None => {}
    }

    let saved_name = saved_name.map(str::trim).filter(|s| !s.is_empty());
    let saved_model = saved_model.map(str::trim).filter(|s| !s.is_empty());
    if saved_name.is_none() && saved_model.is_none() {
        return Ok(Resolution::Passthrough);
    }

    let matching: Vec<&DeviceIdentity> = candidates
        .iter()
        .filter(|d| match (saved_name, saved_model) {
            (Some(name), Some(model)) => d.name.eq_ignore_ascii_case(name) && d.model == model,
            (Some(name), None) => d.name.eq_ignore_ascii_case(name),
            (None, Some(model)) => !d.model.is_empty() && d.model == model,
            (None, None) => false,
        })
        .collect();

    if matching.is_empty() {
        return Ok(Resolution::Passthrough);
    }

    let used = used_device_ids(kind, source_id, query, candidates, setup, claims);
    let available: Vec<&DeviceIdentity> = matching
        .iter()
        .copied()
        .filter(|d| !used.contains(&d.id))
        .collect();

    let label = kind.singular();
    let plural = kind.plural();
    let desc = match (saved_name, saved_model) {
        (Some(name), Some(model)) => format!("{name:?} (model {model:?})"),
        (Some(name), None) => format!("{name:?}"),
        (None, Some(model)) => format!("model {model:?}"),
        (None, None) => String::new(),
    };

    match available.as_slice() {
        [only] => Ok(Resolution::Matched {
            device_id: only.id.clone(),
            warning: Some(format!("using {}, now at a new port", only.name)),
        }),
        [] => {
            let all: Vec<&DeviceIdentity> = candidates.iter().collect();
            bail!(
                "no {label} matches {query:?}; matching {label} {} is already used by another \
                 source; {plural}: {}",
                format_candidates(&matching),
                format_candidates(&all)
            )
        }
        many => bail!(
            "no {label} matches {query:?}; {} {plural} match {desc} (ambiguous): {}",
            many.len(),
            format_candidates(many)
        ),
    }
}

/// Resolve and (when `claims` is provided) atomically claim the matched device
/// id so concurrent source opens cannot claim the same fallback device twice.
pub(crate) fn resolve_camera_and_claim(
    source_id: &str,
    camera: &CameraSource,
    candidates: &[DeviceIdentity],
    setup: &Setup,
    claims: Option<&Arc<Mutex<DeviceClaims>>>,
) -> Result<(String, Option<String>, Option<DeviceClaim>)> {
    resolve_and_claim(
        DeviceKind::Camera,
        source_id,
        &camera.device,
        camera.device_name.as_deref(),
        camera.device_model.as_deref(),
        candidates,
        setup,
        claims,
    )
}

pub(crate) fn resolve_microphone_and_claim(
    source_id: &str,
    mic: &MicrophoneSource,
    candidates: &[DeviceIdentity],
    setup: &Setup,
    claims: Option<&Arc<Mutex<DeviceClaims>>>,
) -> Result<(String, Option<String>, Option<DeviceClaim>)> {
    resolve_and_claim(
        DeviceKind::Microphone,
        source_id,
        &mic.device,
        mic.device_name.as_deref(),
        mic.device_model.as_deref(),
        candidates,
        setup,
        claims,
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_and_claim(
    kind: DeviceKind,
    source_id: &str,
    query: &str,
    saved_name: Option<&str>,
    saved_model: Option<&str>,
    candidates: &[DeviceIdentity],
    setup: &Setup,
    claims: Option<&Arc<Mutex<DeviceClaims>>>,
) -> Result<(String, Option<String>, Option<DeviceClaim>)> {
    if let Some(claims_arc) = claims {
        let mut guard = claims_arc.lock();
        match resolve(
            kind,
            source_id,
            query,
            saved_name,
            saved_model,
            candidates,
            setup,
            Some(&guard),
        )? {
            Resolution::Passthrough => Ok((query.to_string(), None, None)),
            Resolution::Matched { device_id, warning } => {
                guard.claim(kind, source_id, device_id.clone());
                let lease = DeviceClaim {
                    claims: claims_arc.clone(),
                    kind,
                    source_id: source_id.to_string(),
                    device_id: device_id.clone(),
                };
                Ok((device_id, warning, Some(lease)))
            }
        }
    } else {
        match resolve(
            kind,
            source_id,
            query,
            saved_name,
            saved_model,
            candidates,
            setup,
            None,
        )? {
            Resolution::Passthrough => Ok((query.to_string(), None, None)),
            Resolution::Matched { device_id, warning } => Ok((device_id, warning, None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_from(toml: &str) -> Setup {
        Setup::from_toml(toml).expect("valid test setup")
    }

    fn base_toml(sources: &str) -> String {
        format!(
            r##"
version = 1
name = "t"
[canvas]
width = 1280
height = 720
fps = 30
{sources}
[[scenes]]
id = "main"
items = []
[recording]
folder = "/nonexistent/isocast-test"
[recording.program]
encoder = {{ codec = "h264", quality = 70 }}
"##
        )
    }

    #[test]
    fn camera_falls_back_by_name_and_model_when_usb_port_changes() {
        let setup = setup_from(&base_toml(
            r#"
[[sources]]
id = "cam"
kind = "camera"
device = "0x11000000fd900af"
device_name = "Elgato 4K S"
device_model = "UVC Camera VendorID_4057 ProductID_175"
"#,
        ));
        let devices = vec![DeviceIdentity {
            id: "0x12000000fd900af".into(),
            name: "Elgato 4K S".into(),
            model: "UVC Camera VendorID_4057 ProductID_175".into(),
        }];
        let res = resolve(
            DeviceKind::Camera,
            "cam",
            "0x11000000fd900af",
            Some("Elgato 4K S"),
            Some("UVC Camera VendorID_4057 ProductID_175"),
            &devices,
            &setup,
            None,
        )
        .unwrap();
        assert_eq!(
            res,
            Resolution::Matched {
                device_id: "0x12000000fd900af".into(),
                warning: Some("using Elgato 4K S, now at a new port".into()),
            }
        );
    }

    #[test]
    fn ambiguous_fallback_returns_error_listing_all_matches() {
        let setup = setup_from(&base_toml(
            r#"
[[sources]]
id = "cam"
kind = "camera"
device = "0x11000000fd900af"
device_name = "Elgato 4K S"
device_model = "UVC Camera VendorID_4057 ProductID_175"
"#,
        ));
        let devices = vec![
            DeviceIdentity {
                id: "0x12000000fd900af".into(),
                name: "Elgato 4K S".into(),
                model: "UVC Camera VendorID_4057 ProductID_175".into(),
            },
            DeviceIdentity {
                id: "0x13000000fd900af".into(),
                name: "Elgato 4K S".into(),
                model: "UVC Camera VendorID_4057 ProductID_175".into(),
            },
        ];
        let err = resolve(
            DeviceKind::Camera,
            "cam",
            "0x11000000fd900af",
            Some("Elgato 4K S"),
            Some("UVC Camera VendorID_4057 ProductID_175"),
            &devices,
            &setup,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ambiguous"), "{err}");
        assert!(err.contains("0x12000000fd900af"), "{err}");
        assert!(err.contains("0x13000000fd900af"), "{err}");
    }

    #[test]
    fn fallback_never_steals_a_camera_used_by_another_source() {
        let setup = setup_from(&base_toml(
            r#"
[[sources]]
id = "cam-a"
kind = "camera"
device = "0x12000000fd900af"
device_name = "Elgato 4K S"
device_model = "UVC Camera VendorID_4057 ProductID_175"

[[sources]]
id = "cam-b"
kind = "camera"
device = "0x11000000fd900af"
device_name = "Elgato 4K S"
device_model = "UVC Camera VendorID_4057 ProductID_175"
"#,
        ));
        let one_connected = vec![DeviceIdentity {
            id: "0x12000000fd900af".into(),
            name: "Elgato 4K S".into(),
            model: "UVC Camera VendorID_4057 ProductID_175".into(),
        }];
        let err = resolve(
            DeviceKind::Camera,
            "cam-b",
            "0x11000000fd900af",
            Some("Elgato 4K S"),
            Some("UVC Camera VendorID_4057 ProductID_175"),
            &one_connected,
            &setup,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("already used by another source"), "{err}");

        // With a second card plugged in at 0x1300..., cam-b uniquely picks the unused one.
        let two_connected = vec![
            one_connected[0].clone(),
            DeviceIdentity {
                id: "0x13000000fd900af".into(),
                name: "Elgato 4K S".into(),
                model: "UVC Camera VendorID_4057 ProductID_175".into(),
            },
        ];
        let res = resolve(
            DeviceKind::Camera,
            "cam-b",
            "0x11000000fd900af",
            Some("Elgato 4K S"),
            Some("UVC Camera VendorID_4057 ProductID_175"),
            &two_connected,
            &setup,
            None,
        )
        .unwrap();
        assert_eq!(
            res,
            Resolution::Matched {
                device_id: "0x13000000fd900af".into(),
                warning: Some("using Elgato 4K S, now at a new port".into()),
            }
        );
    }

    #[test]
    fn two_views_of_one_camera_both_follow_it_to_its_new_port() {
        let setup = setup_from(&base_toml(
            r#"
[[sources]]
id = "whole"
kind = "camera"
device = "old-port"
device_name = "Webcam"

[[sources]]
id = "cropped"
kind = "camera"
device = "old-port"
device_name = "Webcam"
"#,
        ));
        let connected = [DeviceIdentity {
            id: "new-port".into(),
            name: "Webcam".into(),
            model: String::new(),
        }];
        let claims = Arc::new(Mutex::new(DeviceClaims::default()));
        let mut held = Vec::new();
        for id in ["whole", "cropped"] {
            let SourceKind::Camera(camera) = &setup.source(id).unwrap().kind else {
                unreachable!()
            };
            let (device, warning, claim) =
                resolve_camera_and_claim(id, camera, &connected, &setup, Some(&claims)).unwrap();
            assert_eq!(device, "new-port", "{id}");
            assert!(warning.is_some(), "{id}");
            held.push(claim);
        }
    }

    #[test]
    fn microphone_fallback_uses_model_to_disambiguate_generic_name() {
        let setup = setup_from(&base_toml(
            r#"
[[sources]]
id = "mic"
kind = "microphone"
device = "AppleUSBAudioEngine:CalDigit, Inc.:CalDigit TS5 Plus Audio - Rear:140000:2"
device_name = "Microphone In"
device_model = "CalDigit TS5 Plus Audio - Rear:2188:6647"
"#,
        ));
        let devices = vec![
            DeviceIdentity {
                id: "AppleUSBAudioEngine:CalDigit, Inc.:CalDigit TS5 Plus Audio - Rear:240000:2"
                    .into(),
                name: "Microphone In".into(),
                model: "CalDigit TS5 Plus Audio - Rear:2188:6647".into(),
            },
            DeviceIdentity {
                id: "AppleUSBAudioEngine:Other:Dock:340000:2".into(),
                name: "Microphone In".into(),
                model: "Other Dock:1234:5678".into(),
            },
        ];
        let res = resolve(
            DeviceKind::Microphone,
            "mic",
            "AppleUSBAudioEngine:CalDigit, Inc.:CalDigit TS5 Plus Audio - Rear:140000:2",
            Some("Microphone In"),
            Some("CalDigit TS5 Plus Audio - Rear:2188:6647"),
            &devices,
            &setup,
            None,
        )
        .unwrap();
        assert_eq!(
            res,
            Resolution::Matched {
                device_id:
                    "AppleUSBAudioEngine:CalDigit, Inc.:CalDigit TS5 Plus Audio - Rear:240000:2"
                        .into(),
                warning: Some("using Microphone In, now at a new port".into()),
            }
        );
    }

    #[test]
    fn ambiguous_name_or_substring_leaves_selector_untouched() {
        let setup = setup_from(&base_toml(
            r#"
[[sources]]
id = "cam-a"
kind = "camera"
device = "usb-1"
[[sources]]
id = "cam-b"
kind = "camera"
device = "USB Camera"
device_name = "USB Camera"
device_model = "Generic UVC"
"#,
        ));
        let same_name = vec![
            DeviceIdentity {
                id: "usb-1".into(),
                name: "USB Camera".into(),
                model: "Generic UVC".into(),
            },
            DeviceIdentity {
                id: "usb-2".into(),
                name: "USB Camera".into(),
                model: "Generic UVC".into(),
            },
        ];
        // Two cameras named "USB Camera": neither primary_match nor resolve may
        // silently pick one (even when usb-1 is used by cam-a and saved metadata
        // is present).
        assert_eq!(primary_match(&same_name, "USB Camera"), None);
        assert_eq!(
            resolve(
                DeviceKind::Camera,
                "cam-b",
                "USB Camera",
                Some("USB Camera"),
                Some("Generic UVC"),
                &same_name,
                &setup,
                None,
            )
            .unwrap(),
            Resolution::Passthrough
        );
        // Exact id still resolves directly.
        assert_eq!(
            primary_match(&same_name, "usb-2").map(|d| d.id.as_str()),
            Some("usb-2")
        );

        // Ambiguous substring ("USB") must also pass through untouched rather
        // than picking the shortest name.
        let similar = vec![
            DeviceIdentity {
                id: "usb-1".into(),
                name: "USB Cam".into(),
                model: "M1".into(),
            },
            DeviceIdentity {
                id: "usb-2".into(),
                name: "USB Camera Pro".into(),
                model: "M2".into(),
            },
        ];
        assert_eq!(primary_match(&similar, "USB"), None);
        assert_eq!(
            resolve(
                DeviceKind::Camera,
                "cam-b",
                "USB",
                None,
                None,
                &similar,
                &setup,
                None,
            )
            .unwrap(),
            Resolution::Passthrough
        );
        // Exact name beats another device that only contains it as a substring.
        assert_eq!(
            primary_match(&similar, "USB Cam").map(|d| d.id.as_str()),
            Some("usb-1")
        );
        // Exact id beats another device whose name equals that id.
        let id_vs_name = vec![
            DeviceIdentity {
                id: "other-id".into(),
                name: "usb-1".into(),
                model: "M1".into(),
            },
            DeviceIdentity {
                id: "usb-1".into(),
                name: "Second Camera".into(),
                model: "M2".into(),
            },
        ];
        assert_eq!(
            primary_match(&id_vs_name, "usb-1").map(|d| d.id.as_str()),
            Some("usb-1")
        );
    }
}
