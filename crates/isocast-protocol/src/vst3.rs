//! Native VST3 audio effect discovery, parameter control and editor windows.
//!
//! Each VST3 filter runs in its own `isocast-vst3` helper process so a
//! crashing or hanging plugin never brings down `isocastd` or a recording.
//! Plugins are loaded only from the machine's standard VST3 folders (or
//! `ISOCAST_VST3_PATH` when set at daemon startup).

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Maximum decoded size of a VST3 `state` or `controller_state` chunk (1 MiB).
pub const MAX_STATE_BYTES: usize = 1024 * 1024;
/// Maximum base64 length for [`MAX_STATE_BYTES`] (standard padded base64).
pub const MAX_STATE_BASE64_LEN: usize = MAX_STATE_BYTES.div_ceil(3) * 4;

/// Parameters for `vst3_list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Vst3ListParams {
    /// Ignore cached probe results (including previously failed bundles) and
    /// probe every `.vst3` bundle again.
    #[serde(default)]
    pub rescan: bool,
}

/// One discovered VST3 audio effect class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Vst3PluginInfo {
    /// Canonical path to the `.vst3` bundle (or legacy single-file module).
    pub path: String,
    /// Canonical 32-character uppercase hex VST3 class id.
    pub class_id: String,
    /// Display name reported by the plugin factory.
    pub name: String,
    /// Plugin vendor, if reported.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub vendor: String,
    /// Plugin version, if reported.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// VST3 subcategories (for example `["Fx", "Dynamics"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subcategories: Vec<String>,
    /// Channels on the main audio input bus.
    pub main_inputs: u32,
    /// Channels on the main audio output bus.
    pub main_outputs: u32,
    /// Channels on the first auxiliary (sidechain) audio input bus, or 0.
    pub sidechain_inputs: u32,
    /// Whether the plugin exposes an auxiliary audio input bus for `sidechain_source`.
    pub has_sidechain: bool,
}

/// A `.vst3` bundle that could not be probed (crashed, timed out, or refused).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Vst3ProbeFailure {
    pub path: String,
    pub error: String,
}

/// Result of `vst3_list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Vst3Plugins {
    /// Folders scanned for `.vst3` bundles.
    pub folders: Vec<PathBuf>,
    /// Whether the `isocast-vst3` helper binary is installed beside `isocastd`.
    pub available: bool,
    /// Discovered audio effect classes, sorted by name then vendor.
    pub plugins: Vec<Vst3PluginInfo>,
    /// Bundles that failed to probe.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<Vst3ProbeFailure>,
}

/// Identifies one `kind = "vst3"` audio filter in the live setup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Vst3Target {
    /// The audio source's id.
    pub source: String,
    /// The filter's `id` (or `"vst3"` when the filter has no explicit `id`).
    pub filter: String,
}

/// One parameter exposed by a VST3 plugin's edit controller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Vst3ParamInfo {
    /// VST3 `ParamID`.
    pub id: u32,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub short_title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub units: String,
    /// Current normalized value (`0.0` to `1.0`).
    pub value: f64,
    /// Default normalized value (`0.0` to `1.0`).
    pub default_value: f64,
    /// Plugin-formatted value text (for example `"-6.0"` or `"On"`).
    pub display: String,
    /// `0` for continuous, `1` for a toggle, `> 1` for discrete steps.
    pub step_count: i32,
    pub automatable: bool,
    pub read_only: bool,
    pub is_bypass: bool,
    pub is_list: bool,
    pub hidden: bool,
}

/// Result of `vst3_params`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Vst3ParamsInfo {
    pub source: String,
    pub filter: String,
    pub plugin_name: String,
    pub class_id: String,
    /// Whether the helper process is currently alive.
    pub running: bool,
    /// Whether the plugin's native editor window is currently open.
    pub editor_open: bool,
    /// Whether the plugin exposes an auxiliary (sidechain) audio input bus.
    pub has_sidechain: bool,
    /// Plugin-reported internal latency in samples (at 48 kHz).
    pub latency_samples: u32,
    pub params: Vec<Vst3ParamInfo>,
}

/// Parameters for `vst3_set_param`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Vst3SetParamParams {
    /// The audio source's id.
    pub source: String,
    /// The filter's `id` (or `"vst3"` when the filter has no explicit `id`).
    pub filter: String,
    /// VST3 `ParamID` from `vst3_params`.
    pub param_id: u32,
    /// Normalized value in `0.0..=1.0`.
    pub value: f64,
}

/// Result of `vst3_open_editor` and `vst3_close_editor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Vst3EditorStatus {
    pub source: String,
    pub filter: String,
    pub open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

/// Whether `s` is a valid 32-character ASCII hex VST3 class id.
pub fn is_valid_class_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Validate standard padded base64 (no whitespace) and check its decoded byte
/// length is at most [`MAX_STATE_BYTES`], without pulling in an extra crate.
pub(crate) fn check_state_base64(s: &str) -> Result<(), String> {
    if s.len() > MAX_STATE_BASE64_LEN {
        return Err(format!(
            "state chunk is too large (at most {MAX_STATE_BYTES} decoded bytes)"
        ));
    }
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return Ok(());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err("must be valid standard base64 (length a multiple of 4)".into());
    }
    let mut pad = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let valid = b.is_ascii_alphanumeric() || b == b'+' || b == b'/';
        if b == b'=' {
            if i + 2 < bytes.len() {
                return Err("must be valid standard base64 (unexpected '=')".into());
            }
            pad += 1;
        } else if !valid || pad > 0 {
            return Err("must be valid standard base64".into());
        }
    }
    if pad > 2 {
        return Err("must be valid standard base64".into());
    }
    let decoded = (bytes.len() / 4) * 3 - pad;
    if decoded > MAX_STATE_BYTES {
        return Err(format!(
            "state chunk is {decoded} bytes; at most {MAX_STATE_BYTES} bytes are allowed"
        ));
    }
    Ok(())
}
