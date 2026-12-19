//! Opt-in per-source temporal frame history (`sources[].history_frames`) and
//! per-item delayed, frozen or variable-speed playback (`scenes[].items[].temporal`).
//!
//! Off by default (`history_frames = 0`): no ring buffer slots or extra VRAM are
//! allocated unless a source opts in.

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Issues;

/// Maximum per-source temporal ring buffer depth in frames (10 s at 60 fps).
/// At runtime the compositor additionally enforces a per-source VRAM byte
/// budget (1 GiB) based on actual frame dimensions.
pub const MAX_HISTORY_FRAMES: u32 = 600;

/// Maximum combined temporal ring buffer frames across all video sources in a
/// setup (20 s total at 60 fps). At runtime the compositor additionally
/// enforces a combined VRAM byte budget (2 GiB) across all opted-in sources.
pub const MAX_TOTAL_HISTORY_FRAMES: u32 = 1200;

/// Maximum per-item temporal delay in milliseconds (10 s).
pub const MAX_TEMPORAL_DELAY_MS: u32 = 10_000;

/// Maximum per-item temporal playback speed multiplier.
pub const MAX_TEMPORAL_SPEED: f32 = 2.0;

/// Per-item temporal playback over a video source's opt-in frame ring buffer
/// (`sources[].history_frames`). Lets one item play a source delayed, frozen,
/// or in slow motion while another item shows the same source live.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ItemTemporal {
    /// Delay behind live capture, in milliseconds (0 to 10000).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub delay_ms: u32,
    /// Hold the exact frame at the item's activation/delay tick until turned
    /// off or changed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub freeze: bool,
    /// Playback speed through buffered frames (0.0 to 2.0, default 1.0).
    /// For example, `0.5` plays buffered frames at half speed (1 source frame
    /// every 2 ticks) while another item shows the same source live at 1.0x.
    #[serde(default = "default_speed", skip_serializing_if = "is_unit_speed")]
    pub speed: f32,
}

impl Default for ItemTemporal {
    fn default() -> Self {
        Self {
            delay_ms: 0,
            freeze: false,
            speed: 1.0,
        }
    }
}

impl ItemTemporal {
    /// Whether this configuration changes temporal sampling relative to live
    /// playback (nonzero delay, frozen, or speed other than 1.0).
    pub fn needs_history(&self) -> bool {
        self.delay_ms > 0 || self.freeze || !is_unit_speed(&self.speed)
    }

    /// True when this is equivalent to normal live 1.0x playback with no delay
    /// or freeze.
    pub fn is_identity(&self) -> bool {
        !self.needs_history()
    }
}

pub(crate) fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn default_speed() -> f32 {
    1.0
}

fn is_unit_speed(v: &f32) -> bool {
    (*v - 1.0).abs() < 1e-6
}

/// Validate `item.temporal` at `path` (e.g. `scenes[0].items[0]`).
pub(crate) fn check_item_temporal(
    path: &str,
    source: Option<&str>,
    temporal: &ItemTemporal,
    source_history: &HashMap<&str, u32>,
    issues: &mut Issues,
) {
    let tpath = format!("{path}.temporal");
    if source.is_none() {
        issues.add(
            &tpath,
            "temporal playback only applies to items showing a video source; set source or remove temporal",
        );
    }
    if temporal.delay_ms > MAX_TEMPORAL_DELAY_MS {
        issues.add(
            format!("{tpath}.delay_ms"),
            format!(
                "{} ms is longer than {MAX_TEMPORAL_DELAY_MS} ms (10 s)",
                temporal.delay_ms
            ),
        );
    }
    if !temporal.speed.is_finite() || !(0.0..=MAX_TEMPORAL_SPEED).contains(&temporal.speed) {
        issues.add(
            format!("{tpath}.speed"),
            format!(
                "{} is out of range; use 0.0 to {MAX_TEMPORAL_SPEED}",
                temporal.speed
            ),
        );
    }
    if let Some(src_id) = source
        && let Some(&history_frames) = source_history.get(src_id)
        && history_frames == 0
    {
        if temporal.delay_ms > 0 {
            issues.add(
                format!("{tpath}.delay_ms"),
                format!(
                    "source {src_id:?} has history_frames = 0; set sources[{src_id}].history_frames (1 to {MAX_HISTORY_FRAMES}) to buffer delayed frames"
                ),
            );
        } else if temporal.freeze || !is_unit_speed(&temporal.speed) {
            issues.add(
                tpath,
                format!(
                    "source {src_id:?} has history_frames = 0; set sources[{src_id}].history_frames (1 to {MAX_HISTORY_FRAMES}) to use temporal freeze or speed"
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{ItemTemporal, MAX_HISTORY_FRAMES, Setup};

    fn setup(sources: &str, items: &str) -> Setup {
        Setup::from_toml(&format!(
            r##"
version = 1
name = "t"
canvas = {{ width = 1280, height = 720, fps = 60 }}
sources = [{sources}]

[[scenes]]
id = "s"
items = [{items}]

[recording]
folder = "."
program = {{ encoder = {{ codec = "hevc", quality = 70 }} }}
"##
        ))
        .unwrap()
    }

    #[test]
    fn defaults_and_roundtrip() {
        let s = setup(
            r#"{ id = "cam", kind = "test_pattern", history_frames = 120 }"#,
            r#"
                { id = "live", source = "cam", rect = { x = 0, y = 0, width = 640, height = 720 } },
                { id = "slomo", source = "cam", rect = { x = 640, y = 0, width = 640, height = 720 }, temporal = { delay_ms = 500, speed = 0.5 } }
            "#,
        );
        assert!(s.validate().is_empty(), "{:?}", s.validate());
        assert_eq!(s.sources[0].history_frames, 120);
        assert_eq!(s.scenes[0].items[0].temporal, None);
        assert_eq!(
            s.scenes[0].items[1].temporal,
            Some(ItemTemporal {
                delay_ms: 500,
                freeze: false,
                speed: 0.5,
            })
        );
        let toml = s.to_toml().unwrap();
        assert_eq!(Setup::from_toml(&toml).unwrap(), s);
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(Setup::from_json(&json).unwrap(), s);
    }

    #[test]
    fn delay_without_history_buffer_fails_with_field_path() {
        let s = setup(
            r#"{ id = "cam", kind = "test_pattern" }"#,
            r#"{ id = "delayed", source = "cam", rect = { x = 0, y = 0, width = 640, height = 360 }, temporal = { delay_ms = 500 } }"#,
        );
        let issues = s.validate();
        assert!(
            issues
                .iter()
                .any(|i| i.path == "scenes[0].items[0].temporal.delay_ms"
                    && i.message.contains("history_frames = 0")),
            "expected field-path error on temporal.delay_ms, got: {issues:?}"
        );
    }

    #[test]
    fn history_frames_cap_and_audio_source_rejected() {
        let over = setup(
            &format!(
                r#"{{ id = "cam", kind = "test_pattern", history_frames = {} }}"#,
                MAX_HISTORY_FRAMES + 1
            ),
            r#"{ source = "cam", rect = { x = 0, y = 0, width = 640, height = 360 } }"#,
        );
        let issues = over.validate();
        assert!(
            issues
                .iter()
                .any(|i| i.path == "sources.cam.history_frames"),
            "{issues:?}"
        );

        let audio = setup(
            r#"{ id = "mic", kind = "tone", history_frames = 30 }, { id = "cam", kind = "test_pattern" }"#,
            r#"{ source = "cam", rect = { x = 0, y = 0, width = 640, height = 360 } }"#,
        );
        let issues = audio.validate();
        assert!(
            issues.iter().any(|i| i.path == "sources.mic.history_frames"
                && i.message.contains("only video sources")),
            "{issues:?}"
        );
    }

    #[test]
    fn speed_and_delay_bounds_validated() {
        let s = setup(
            r#"{ id = "cam", kind = "test_pattern", history_frames = 60 }"#,
            r#"{ id = "bad", source = "cam", rect = { x = 0, y = 0, width = 100, height = 100 }, temporal = { delay_ms = 20000, speed = 3.0 } }"#,
        );
        let issues = s.validate();
        assert!(
            issues
                .iter()
                .any(|i| i.path == "scenes[0].items[0].temporal.delay_ms"),
            "{issues:?}"
        );
        assert!(
            issues
                .iter()
                .any(|i| i.path == "scenes[0].items[0].temporal.speed"),
            "{issues:?}"
        );
    }

    #[test]
    fn shader_filter_and_transition_roundtrip_and_resolve_paths() {
        let mut s = Setup::from_toml(
            r##"
version = 1
name = "t"
canvas = { width = 1280, height = 720, fps = 60 }
sources = [
  { id = "cam", kind = "test_pattern", filters = [
    { kind = "shader", file = "shaders/tint.wgsl", feedback = true, params = { amount = 0.4, tint = "#ff8800" } }
  ] }
]
transition = { kind = "shader", file = "shaders/echo_zoom.wgsl", duration_ms = 500, easing = "ease_in_out", feedback = true, params = { decay = 0.8 } }

[[scenes]]
id = "s"
items = [{ source = "cam", rect = { x = 0, y = 0, width = 1280, height = 720 } }]

[recording]
folder = "."
program = { encoder = { codec = "hevc", quality = 70 } }
"##,
        )
        .unwrap();
        assert!(s.validate().is_empty(), "{:?}", s.validate());
        let toml = s.to_toml().unwrap();
        assert_eq!(Setup::from_toml(&toml).unwrap(), s);
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(Setup::from_json(&json).unwrap(), s);

        let files = s.file_paths();
        assert!(
            files.iter().any(|(_, p)| p == "shaders/tint.wgsl"),
            "{files:?}"
        );
        assert!(
            files.iter().any(|(_, p)| p == "shaders/echo_zoom.wgsl"),
            "{files:?}"
        );

        let base = std::path::Path::new("/project");
        s.resolve_paths(base);
        let resolved = s.file_paths();
        let want_tint = base.join("shaders/tint.wgsl");
        let want_echo = base.join("shaders/echo_zoom.wgsl");
        assert!(
            resolved
                .iter()
                .any(|(_, p)| std::path::Path::new(p) == want_tint),
            "{resolved:?}"
        );
        assert!(
            resolved
                .iter()
                .any(|(_, p)| std::path::Path::new(p) == want_echo),
            "{resolved:?}"
        );
    }

    #[test]
    fn total_history_frames_cap_across_sources_is_enforced() {
        let ok = setup(
            r#"{ id = "a", kind = "test_pattern", history_frames = 600 }, { id = "b", kind = "test_pattern", history_frames = 600 }"#,
            r#"{ source = "a", rect = { x = 0, y = 0, width = 640, height = 360 } }"#,
        );
        assert!(ok.validate().is_empty(), "{:?}", ok.validate());

        let over = setup(
            r#"{ id = "a", kind = "test_pattern", history_frames = 500 }, { id = "b", kind = "test_pattern", history_frames = 500 }, { id = "c", kind = "test_pattern", history_frames = 500 }"#,
            r#"{ source = "a", rect = { x = 0, y = 0, width = 640, height = 360 } }"#,
        );
        let issues = over.validate();
        assert!(
            issues.iter().any(|i| i.path == "sources.c.history_frames"
                && i.message.contains("total history_frames")),
            "expected total history_frames cap error on sources.c.history_frames, got: {issues:?}"
        );
    }

    #[test]
    fn shader_paths_reject_windows_traversal_unc_device_and_nul() {
        for bad in [
            r#"a\..\b.wgsl"#,
            r#"shaders\..\..\evil.wgsl"#,
            r#"C:..\evil.wgsl"#,
            r#"C:a\..\evil.wgsl"#,
            r#"\\server\share\tint.wgsl"#,
            r#"\\?\UNC\server\share\tint.wgsl"#,
            r#"\\.\CON.wgsl"#,
            "shaders/null\0.wgsl",
            "shaders/not_wgsl.glsl",
        ] {
            let mut issues = crate::Issues::default();
            crate::filter::check_shader_file("transition", bad, &mut issues);
            assert!(
                !issues.0.is_empty(),
                "expected check_shader_file to reject {bad:?}"
            );
        }

        // Valid Windows local drive and verbatim disk paths must be accepted.
        for good in [
            r#"C:\shaders\tint.wgsl"#,
            r#"D:\a\isocast\examples\shaders\ripple.wgsl"#,
            r#"\\?\C:\Users\demo\tint.wgsl"#,
            "shaders/tint.wgsl",
        ] {
            let mut issues = crate::Issues::default();
            crate::filter::check_shader_file("transition", good, &mut issues);
            assert!(
                issues.0.is_empty(),
                "expected check_shader_file to accept {good:?}, got: {:?}",
                issues.0
            );
        }
    }
}
