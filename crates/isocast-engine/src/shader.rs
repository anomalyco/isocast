//! WGSL Shader ABI 1: `naga`-based validation, `Params` struct reflection,
//! loop-iteration guard, temporal feedback (`prev`) detection, and off-hot-path
//! `wgpu` pipeline compilation for custom source filters and scene transitions.
//!
//! Safety invariant:
//! - Shaders run on the compositor, on filtered source previews, and on ISO
//!   stages only when `recording.iso.filtered = true` (unfiltered ISOs never
//!   run shaders).
//! - Every loop in every function and entry point is rewritten in `naga` IR to
//!   break once a shared per-invocation budget of [`MAX_LOOP_ITERATIONS`]
//!   (4,096) weighted steps is exhausted.
//! - Pipelines compile off the compositor hot path on a background thread; while
//!   compiling or on error, a filter is bypassed (or a transition falls back to
//!   smooth fade) with a single diagnostic warning and zero dropped ISO frames.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io::Read;
use std::num::NonZeroU64;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant, SystemTime};

use isocast_protocol::{Color, FilterKind, Issue, Setup, TransitionKind};
use wgpu::naga;
use wgpu::util::DeviceExt;

use crate::gpu::Gpu;

/// Hard per-invocation cap on loop iterations injected into every `naga` loop.
pub const MAX_LOOP_ITERATIONS: u32 = 4096;

/// Maximum WGSL source file size accepted (128 KiB).
pub const MAX_SHADER_BYTES: u64 = 128 * 1024;

/// Maximum aligned size of a reflected `struct Params` uniform buffer (16 KiB).
pub const MAX_PARAMS_BYTES: u32 = 16 * 1024;

/// Maximum byte size of any single WGSL type, total `var<private>`, total
/// module `const`, or per-call-chain `var<function>` storage (16 KiB).
const MAX_SHADER_MEMORY_BYTES: u64 = 16 * 1024;

/// Maximum memoized non-loop call-DAG work units per function, entry point,
/// or single loop iteration (texture reads weigh 16 units).
const MAX_INVOCATION_COST: u64 = 65_536;

/// Work units charged per single step of the shared loop budget counter.
/// Trivial loops stay at step 1 so they terminate at exact `MAX_LOOP_ITERATIONS`.
const LOOP_COST_UNIT: u64 = 64;

/// Backoff before retrying a background compile dropped because the queue was full.
const QUEUE_FULL_BACKOFF: Duration = Duration::from_millis(100);

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// Which Shader ABI 1 contract a WGSL module implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShaderKind {
    /// Source filter: `fn effect(uv: vec2<f32>) -> vec4<f32>` with `input` & `prev`.
    Filter,
    /// Scene transition: `fn transition(uv: vec2<f32>) -> vec4<f32>` with `before`, `after` & `prev`.
    Transition,
}

impl ShaderKind {
    fn entry_fn_signature(self) -> &'static str {
        match self {
            Self::Filter => "fn effect(uv: vec2<f32>) -> vec4<f32>",
            Self::Transition => "fn transition(uv: vec2<f32>) -> vec4<f32>",
        }
    }

    fn prelude(self) -> &'static str {
        match self {
            Self::Filter => FILTER_PRELUDE,
            Self::Transition => TRANSITION_PRELUDE,
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Filter => FILTER_SUFFIX,
            Self::Transition => TRANSITION_SUFFIX,
        }
    }

    fn prelude_bindings(self) -> &'static [(u32, &'static str, naga::AddressSpace)] {
        match self {
            Self::Filter => &[
                (0, "globals", naga::AddressSpace::Uniform),
                (1, "input", naga::AddressSpace::Handle),
                (2, "input_sampler", naga::AddressSpace::Handle),
                (3, "prev", naga::AddressSpace::Handle),
            ],
            Self::Transition => &[
                (0, "globals", naga::AddressSpace::Uniform),
                (1, "before", naga::AddressSpace::Handle),
                (2, "after", naga::AddressSpace::Handle),
                (3, "input_sampler", naga::AddressSpace::Handle),
                (4, "prev", naga::AddressSpace::Handle),
            ],
        }
    }
}

const FILTER_PRELUDE: &str = r#"struct Globals {
    size: vec2<f32>,
    texel: vec2<f32>,
    time: f32,
    frame: u32,
    progress: f32,
    pad: f32,
}
@group(0) @binding(0) var<uniform> globals: Globals;
@group(0) @binding(1) var input: texture_2d<f32>;
@group(0) @binding(2) var input_sampler: sampler;
@group(0) @binding(3) var prev: texture_2d<f32>;
fn sample_input(uv: vec2<f32>) -> vec4<f32> {
    return textureSampleLevel(input, input_sampler, uv, 0.0);
}
fn sample_prev(uv: vec2<f32>) -> vec4<f32> {
    return textureSampleLevel(prev, input_sampler, uv, 0.0);
}
"#;

const FILTER_SUFFIX: &str = r#"
struct _IsocastVaryings {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}
@vertex
fn _isocast_vs(@builtin(vertex_index) index: u32) -> _IsocastVaryings {
    let xy = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    var out: _IsocastVaryings;
    out.position = vec4<f32>(xy * 2.0 - 1.0, 0.0, 1.0);
    out.uv = vec2<f32>(xy.x, 1.0 - xy.y);
    return out;
}
@fragment
fn _isocast_fs(in: _IsocastVaryings) -> @location(0) vec4<f32> {
    let raw = effect(in.uv);
    let is_nan = (bitcast<vec4<u32>>(raw) & vec4<u32>(0x7fffffffu)) > vec4<u32>(0x7f800000u);
    let c = select(raw, vec4<f32>(0.0), is_nan);
    let a = clamp(c.a, 0.0, 1.0);
    return vec4<f32>(clamp(c.rgb, vec3<f32>(0.0), vec3<f32>(a)), a);
}
"#;

const TRANSITION_PRELUDE: &str = r#"struct Globals {
    size: vec2<f32>,
    texel: vec2<f32>,
    time: f32,
    frame: u32,
    progress: f32,
    pad: f32,
}
@group(0) @binding(0) var<uniform> globals: Globals;
@group(0) @binding(1) var before: texture_2d<f32>;
@group(0) @binding(2) var after: texture_2d<f32>;
@group(0) @binding(3) var input_sampler: sampler;
@group(0) @binding(4) var prev: texture_2d<f32>;
fn sample_before(uv: vec2<f32>) -> vec4<f32> {
    return textureSampleLevel(before, input_sampler, uv, 0.0);
}
fn sample_after(uv: vec2<f32>) -> vec4<f32> {
    return textureSampleLevel(after, input_sampler, uv, 0.0);
}
fn sample_prev(uv: vec2<f32>) -> vec4<f32> {
    return textureSampleLevel(prev, input_sampler, uv, 0.0);
}
"#;

const TRANSITION_SUFFIX: &str = r#"
struct _IsocastVaryings {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}
@vertex
fn _isocast_vs(@builtin(vertex_index) index: u32) -> _IsocastVaryings {
    let xy = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    var out: _IsocastVaryings;
    out.position = vec4<f32>(xy * 2.0 - 1.0, 0.0, 1.0);
    out.uv = vec2<f32>(xy.x, 1.0 - xy.y);
    return out;
}
@fragment
fn _isocast_fs(in: _IsocastVaryings) -> @location(0) vec4<f32> {
    return clamp(transition(in.uv), vec4<f32>(0.0), vec4<f32>(1.0));
}
"#;

/// Uniform globals bound at `@group(0) @binding(0)` for Shader ABI 1.
#[derive(Debug, Clone, Copy, Default)]
pub struct ShaderGlobals {
    pub size: [f32; 2],
    pub texel: [f32; 2],
    pub time: f32,
    pub frame: u32,
    pub progress: f32,
}

impl ShaderGlobals {
    pub fn to_bytes(self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out[0..4].copy_from_slice(&self.size[0].to_ne_bytes());
        out[4..8].copy_from_slice(&self.size[1].to_ne_bytes());
        out[8..12].copy_from_slice(&self.texel[0].to_ne_bytes());
        out[12..16].copy_from_slice(&self.texel[1].to_ne_bytes());
        out[16..20].copy_from_slice(&self.time.to_ne_bytes());
        out[20..24].copy_from_slice(&self.frame.to_ne_bytes());
        out[24..28].copy_from_slice(&self.progress.to_ne_bytes());
        // pad = 0.0
        out
    }
}

/// Supported WGSL uniform field types inside `struct Params`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamType {
    F32,
    I32,
    U32,
    Vec2F32,
    Vec3F32,
    Vec4F32,
}

impl ParamType {
    fn byte_size(self) -> u32 {
        match self {
            Self::F32 | Self::I32 | Self::U32 => 4,
            Self::Vec2F32 => 8,
            Self::Vec3F32 => 12,
            Self::Vec4F32 => 16,
        }
    }
}

impl fmt::Display for ParamType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::F32 => "f32",
            Self::I32 => "i32",
            Self::U32 => "u32",
            Self::Vec2F32 => "vec2<f32>",
            Self::Vec3F32 => "vec3<f32>",
            Self::Vec4F32 => "vec4<f32>",
        })
    }
}

/// One reflected field of `struct Params`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamField {
    pub name: String,
    pub ty: ParamType,
    pub offset: u32,
    pub size: u32,
}

/// Reflected uniform buffer layout of `struct Params` at `@group(1) @binding(0)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamsLayout {
    pub fields: Vec<ParamField>,
    pub byte_size: u32,
}

/// A validation error for a single entry in a shader's `params` map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamIssue {
    pub key: String,
    pub message: String,
}

impl ParamsLayout {
    /// Human-readable listing of valid fields in `struct Params`.
    pub fn describe_fields(&self) -> String {
        if self.fields.is_empty() {
            return "(none)".into();
        }
        self.fields
            .iter()
            .map(|f| format!("{} ({})", f.name, f.ty))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Type-check `params` against this layout without allocating a uniform buffer.
    pub fn validate(
        &self,
        params: &BTreeMap<String, serde_json::Value>,
    ) -> Result<(), Vec<ParamIssue>> {
        let mut errors = Vec::new();
        let mut scratch = [0u8; 16];
        for (key, value) in params {
            let Some(field) = self.fields.iter().find(|f| f.name == *key) else {
                errors.push(ParamIssue {
                    key: key.clone(),
                    message: format!(
                        "unknown parameter {key:?}; valid fields in struct Params: {}",
                        self.describe_fields()
                    ),
                });
                continue;
            };
            let checked = encode_param_value(field.ty, value, &mut scratch).and_then(|len| {
                let end = field.offset.checked_add(len as u32);
                if end.is_some_and(|end| end <= self.byte_size) {
                    Ok(())
                } else {
                    Err(format!(
                        "field offset {} ({len} bytes) exceeds struct Params size ({} bytes)",
                        field.offset, self.byte_size
                    ))
                }
            });
            if let Err(message) = checked {
                errors.push(ParamIssue {
                    key: key.clone(),
                    message,
                });
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Type-check and pack `params` into WGSL uniform bytes; missing fields
    /// are zeroed.
    pub fn pack(
        &self,
        params: &BTreeMap<String, serde_json::Value>,
    ) -> Result<Vec<u8>, Vec<ParamIssue>> {
        if self.byte_size > MAX_PARAMS_BYTES {
            return Err(vec![ParamIssue {
                key: String::new(),
                message: format!(
                    "struct Params is {} bytes, exceeding the {MAX_PARAMS_BYTES}-byte limit",
                    self.byte_size
                ),
            }]);
        }
        self.validate(params)?;
        let mut bytes = vec![0u8; self.byte_size as usize];
        for (key, value) in params {
            if let Some(field) = self.fields.iter().find(|f| f.name == *key) {
                let _ = write_param_value(&mut bytes, field, value);
            }
        }
        Ok(bytes)
    }

    /// Pack valid parameters into uniform bytes for runtime rendering, leaving
    /// missing or malformed entries zeroed instead of failing a live frame.
    pub fn pack_lenient(&self, params: &BTreeMap<String, serde_json::Value>) -> Vec<u8> {
        let mut bytes = vec![0u8; self.byte_size.min(MAX_PARAMS_BYTES) as usize];
        for field in &self.fields {
            if let Some(value) = params.get(&field.name) {
                let _ = write_param_value(&mut bytes, field, value);
            }
        }
        bytes
    }
}

fn write_param_value(
    bytes: &mut [u8],
    field: &ParamField,
    value: &serde_json::Value,
) -> Result<(), String> {
    let mut scratch = [0u8; 16];
    let len = encode_param_value(field.ty, value, &mut scratch)?;
    let off = field.offset as usize;
    let Some(dst) = off.checked_add(len).and_then(|end| bytes.get_mut(off..end)) else {
        return Err(format!(
            "field offset {off} ({len} bytes) exceeds buffer size ({} bytes)",
            bytes.len()
        ));
    };
    dst.copy_from_slice(&scratch[..len]);
    Ok(())
}

fn encode_param_value(
    ty: ParamType,
    value: &serde_json::Value,
    out: &mut [u8; 16],
) -> Result<usize, String> {
    match ty {
        ParamType::F32 => {
            let n = as_f32(value).ok_or_else(|| {
                format!("expected f32 (finite number), got {}", describe_json(value))
            })?;
            out[..4].copy_from_slice(&n.to_ne_bytes());
        }
        ParamType::I32 => {
            let n = value
                .as_i64()
                .and_then(|v| i32::try_from(v).ok())
                .ok_or_else(|| {
                    format!(
                        "expected i32 (signed integer), got {}",
                        describe_json(value)
                    )
                })?;
            out[..4].copy_from_slice(&n.to_ne_bytes());
        }
        ParamType::U32 => {
            let n = if let Some(b) = value.as_bool() {
                u32::from(b)
            } else {
                value
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or_else(|| {
                        format!(
                            "expected u32 (non-negative integer or bool), got {}",
                            describe_json(value)
                        )
                    })?
            };
            out[..4].copy_from_slice(&n.to_ne_bytes());
        }
        ParamType::Vec2F32 => {
            let v = as_f32_array::<2>(value).ok_or_else(|| {
                format!(
                    "expected vec2<f32> (array of 2 numbers), got {}",
                    describe_json(value)
                )
            })?;
            for (i, c) in v.iter().enumerate() {
                out[i * 4..(i + 1) * 4].copy_from_slice(&c.to_ne_bytes());
            }
        }
        ParamType::Vec3F32 => {
            let v = if let Some(s) = value.as_str() {
                let rgba = Color(s.to_string()).rgba().ok_or_else(|| {
                    format!("expected vec3<f32> ([r, g, b] or #rgb/#rrggbb colour), got {s:?}")
                })?;
                [rgba[0], rgba[1], rgba[2]]
            } else {
                as_f32_array::<3>(value).ok_or_else(|| {
                    format!(
                        "expected vec3<f32> (array of 3 numbers or #rrggbb colour), got {}",
                        describe_json(value)
                    )
                })?
            };
            for (i, c) in v.iter().enumerate() {
                out[i * 4..(i + 1) * 4].copy_from_slice(&c.to_ne_bytes());
            }
        }
        ParamType::Vec4F32 => {
            let v = if let Some(s) = value.as_str() {
                Color(s.to_string()).rgba().ok_or_else(|| {
                    format!(
                        "expected vec4<f32> ([r, g, b, a] or #rgb/#rrggbb/#rrggbbaa colour), got {s:?}"
                    )
                })?
            } else {
                as_f32_array::<4>(value).ok_or_else(|| {
                    format!(
                        "expected vec4<f32> (array of 4 numbers or #rrggbb/#rrggbbaa colour), got {}",
                        describe_json(value)
                    )
                })?
            };
            for (i, c) in v.iter().enumerate() {
                out[i * 4..(i + 1) * 4].copy_from_slice(&c.to_ne_bytes());
            }
        }
    }
    Ok(ty.byte_size() as usize)
}

fn as_f32(value: &serde_json::Value) -> Option<f32> {
    let n = value.as_f64()?;
    let f = n as f32;
    f.is_finite().then_some(f)
}

fn as_f32_array<const N: usize>(value: &serde_json::Value) -> Option<[f32; N]> {
    let arr = value.as_array()?;
    if arr.len() != N {
        return None;
    }
    let mut out = [0.0f32; N];
    for (slot, item) in out.iter_mut().zip(arr) {
        *slot = as_f32(item)?;
    }
    Some(out)
}

fn describe_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".into(),
        serde_json::Value::Bool(b) => format!("bool ({b})"),
        serde_json::Value::Number(n) => format!("number ({n})"),
        serde_json::Value::String(s) => format!("string ({s:?})"),
        serde_json::Value::Array(a) => format!("array of length {}", a.len()),
        serde_json::Value::Object(_) => "object".into(),
    }
}

fn is_unc_or_device_path(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    if lower.starts_with(r"\\.\")
        || lower.starts_with("//./")
        || lower.starts_with(r"\\?\unc\")
        || lower.starts_with("//?/unc/")
    {
        return true;
    }
    if let Some(rest) = file.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        let is_local_drive = bytes.first().is_some_and(u8::is_ascii_alphabetic)
            && bytes.get(1) == Some(&b':')
            && matches!(bytes.get(2), Some(b'\\' | b'/'));
        return !is_local_drive;
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if matches!(
            Path::new(file).components().next(),
            Some(Component::Prefix(prefix))
                if matches!(
                    prefix.kind(),
                    Prefix::UNC(..) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(..)
                )
        ) {
            return true;
        }
    }
    file.starts_with(r"\\")
}

fn has_parent_traversal(file: &str) -> bool {
    if Path::new(file)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return true;
    }
    let stripped = match file.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => &file[2..],
        _ => file,
    };
    stripped.split(['/', '\\']).any(|seg| seg == "..")
}

/// Reject empty, NUL-containing, UNC/device, parent-traversing, or non-`.wgsl`
/// shader paths, and expand a leading `~/`.
pub fn validate_shader_path(file: &str) -> Result<PathBuf, String> {
    if file.trim().is_empty() {
        return Err("shader file path is empty".into());
    }
    if file.contains('\0') {
        return Err("shader file path must not contain NUL bytes".into());
    }
    if is_unc_or_device_path(file) {
        return Err(format!(
            "{file:?} must be a local file path, not a network share or device path"
        ));
    }
    if has_parent_traversal(file) {
        return Err(format!(
            "{file:?} contains parent directory traversal ('..'), which is not allowed"
        ));
    }
    if !file.to_ascii_lowercase().ends_with(".wgsl") {
        return Err(format!("{file:?} must be a .wgsl shader file"));
    }
    Ok(crate::record::expand_home(file))
}

/// Safely read a `.wgsl` shader file from disk with path validation, regular
/// file verification, and a [`MAX_SHADER_BYTES`] size cap checked before
/// reading bytes.
pub fn read_shader_file(file: &str) -> Result<String, String> {
    let path = validate_shader_path(file)?;
    let meta = std::fs::metadata(&path)
        .map_err(|err| format!("{file}: could not read shader file ({err})"))?;
    if !meta.is_file() {
        return Err(format!("{file}: shader path is not a regular file"));
    }
    if meta.len() > MAX_SHADER_BYTES {
        return Err(format!(
            "{file}: shader file exceeds maximum size of {MAX_SHADER_BYTES} bytes"
        ));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let opened = opts
        .open(&path)
        .map_err(|err| format!("{file}: could not read shader file ({err})"))?;
    let fd_meta = opened
        .metadata()
        .map_err(|err| format!("{file}: could not read shader file ({err})"))?;
    if !fd_meta.is_file() {
        return Err(format!("{file}: shader path is not a regular file"));
    }
    if fd_meta.len() > MAX_SHADER_BYTES {
        return Err(format!(
            "{file}: shader file exceeds maximum size of {MAX_SHADER_BYTES} bytes"
        ));
    }
    let mut buf = Vec::new();
    opened
        .take(MAX_SHADER_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|err| format!("{file}: could not read shader file ({err})"))?;
    if buf.len() as u64 > MAX_SHADER_BYTES {
        return Err(format!(
            "{file}: shader file exceeds maximum size of {MAX_SHADER_BYTES} bytes"
        ));
    }
    String::from_utf8(buf).map_err(|err| format!("{file}: shader file is not valid UTF-8 ({err})"))
}

/// Output of `naga` parsing, validation, reflection, and loop-guard rewriting.
#[derive(Debug)]
pub struct ValidatedShader {
    /// Validated and loop-guarded `naga::Module` ready for `wgpu::ShaderSource::Naga`.
    pub module: naga::Module,
    /// Reflected `struct Params` at `@group(1) @binding(0)`, if declared.
    pub params: Option<ParamsLayout>,
    /// True when the fragment shader actually reads `prev` (e.g. `sample_prev`).
    pub uses_prev: bool,
    /// Number of loops rewritten with the iteration budget guard.
    pub loops_guarded: usize,
}

/// Parse, validate, reflect `struct Params`, detect `prev` usage, and inject
/// the [`MAX_LOOP_ITERATIONS`] loop guard into a Shader ABI 1 WGSL source.
pub fn compile_wgsl(
    kind: ShaderKind,
    file_label: &str,
    user_source: &str,
) -> Result<ValidatedShader, String> {
    if user_source.len() as u64 > MAX_SHADER_BYTES {
        return Err(format!(
            "{file_label}:1:1: shader source exceeds maximum size of {MAX_SHADER_BYTES} bytes"
        ));
    }
    match isocast_diagnostics::contain("WGSL shader validation", || {
        compile_wgsl_inner(kind, file_label, user_source)
    }) {
        Ok(result) => result,
        Err(message) => Err(format!(
            "{file_label}:1:1: WGSL compiler panicked: {message}"
        )),
    }
}

fn compile_wgsl_inner(
    kind: ShaderKind,
    file_label: &str,
    user_source: &str,
) -> Result<ValidatedShader, String> {
    let prelude = kind.prelude();
    let suffix = kind.suffix();
    let prelude_lines = prelude.bytes().filter(|&b| b == b'\n').count() as u32;
    let user_lines = user_source.bytes().filter(|&b| b == b'\n').count() as u32 + 1;
    let combined = format!("{prelude}{user_source}\n{suffix}");

    let mut module = naga::front::wgsl::parse_str(&combined).map_err(|err| {
        format_parse_error(file_label, &combined, prelude_lines, user_lines, &err)
    })?;

    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    );
    let info = validator.validate(&module).map_err(|err| {
        format_valid_error(kind, file_label, &combined, prelude_lines, user_lines, &err)
    })?;

    let params = reflect_params(&module, kind, file_label)?;
    check_module_limits(&module, kind, file_label)?;
    let uses_prev = detect_prev_use(&module, &info);
    let loops_guarded = inject_loop_guard(&mut module, MAX_LOOP_ITERATIONS);

    if loops_guarded > 0 {
        let mut post_validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        );
        post_validator.validate(&module).map_err(|err| {
            format!("{file_label}:1:1: internal loop-guard validation error: {err}")
        })?;
    }

    Ok(ValidatedShader {
        module,
        params,
        uses_prev,
        loops_guarded,
    })
}

/// Maximum entries retained in the process-wide WGSL validation cache used by
/// `plan` / `apply` RPCs so repeated calls with unchanged `.wgsl` files avoid
/// re-reading and re-running `naga` synchronously on the RPC thread.
const VALIDATION_CACHE_MAX_ENTRIES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ValidationCacheKey {
    path: PathBuf,
    kind: ShaderKind,
    stamp: FileStamp,
}

struct ValidationCacheEntry {
    last_used: u64,
    hits: u64,
    result: Result<Option<ParamsLayout>, String>,
}

struct ValidationCache {
    clock: u64,
    entries: HashMap<ValidationCacheKey, ValidationCacheEntry>,
}

static VALIDATION_CACHE: LazyLock<Mutex<ValidationCache>> = LazyLock::new(|| {
    Mutex::new(ValidationCache {
        clock: 0,
        entries: HashMap::new(),
    })
});

fn validate_params_against_layout(
    field_path: &str,
    file_label: &str,
    params_layout: Option<&ParamsLayout>,
    params: &BTreeMap<String, serde_json::Value>,
) -> Vec<Issue> {
    let mut issues = Vec::new();
    match params_layout {
        Some(layout) => {
            if let Err(param_issues) = layout.validate(params) {
                for issue in param_issues {
                    issues.push(Issue {
                        path: format!("{field_path}.params.{}", issue.key),
                        message: issue.message,
                    });
                }
            }
        }
        None if !params.is_empty() => {
            for key in params.keys() {
                issues.push(Issue {
                    path: format!("{field_path}.params.{key}"),
                    message: format!(
                        "unknown parameter {key:?}; shader {file_label:?} declares no `struct Params` at @group(1) @binding(0)"
                    ),
                });
            }
        }
        None => {}
    }
    issues
}

/// Validate a `.wgsl` shader file on disk using a bounded 64-entry cache keyed
/// by `(path, kind, FileStamp)`. Must only be called after `allow_file` has
/// verified caller folder-root / symlink permissions.
fn validate_shader_file_cached(
    kind: ShaderKind,
    file: &str,
) -> Result<Option<ParamsLayout>, String> {
    let path = validate_shader_path(file)?;
    let meta = std::fs::metadata(&path)
        .map_err(|err| format!("{file}: could not read shader file ({err})"))?;
    if !meta.is_file() {
        return Err(format!("{file}: shader path is not a regular file"));
    }
    if meta.len() > MAX_SHADER_BYTES {
        return Err(format!(
            "{file}: shader file exceeds maximum size of {MAX_SHADER_BYTES} bytes"
        ));
    }
    let stamp = meta.modified().ok().map(|modified| FileStamp {
        modified: Some(modified),
        len: meta.len(),
    });

    if let Some(stamp) = stamp {
        let key = ValidationCacheKey {
            path: path.clone(),
            kind,
            stamp,
        };
        let mut cache = lock_unpoisoned(&VALIDATION_CACHE);
        if cache.entries.contains_key(&key) {
            cache.clock = cache.clock.wrapping_add(1);
            let tick = cache.clock;
            let entry = cache.entries.get_mut(&key).expect("checked present");
            entry.last_used = tick;
            entry.hits = entry.hits.saturating_add(1);
            return entry.result.clone();
        }
    }

    let src = read_shader_file(file)?;
    let result = compile_wgsl(kind, file, &src).map(|v| v.params);

    if let Some(stamp) = stamp
        && file_stamp_for_path(&path) == Some(stamp)
    {
        let key = ValidationCacheKey {
            path: path.clone(),
            kind,
            stamp,
        };
        let mut cache = lock_unpoisoned(&VALIDATION_CACHE);
        // Drop any older stamps for the same `(path, kind)` before capping size.
        cache
            .entries
            .retain(|k, _| !(k.path == path && k.kind == kind && k.stamp != stamp));
        if !cache.entries.contains_key(&key)
            && cache.entries.len() >= VALIDATION_CACHE_MAX_ENTRIES
            && let Some(oldest_key) = cache
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
        {
            cache.entries.remove(&oldest_key);
        }
        cache.clock = cache.clock.wrapping_add(1);
        let tick = cache.clock;
        cache.entries.insert(
            key,
            ValidationCacheEntry {
                last_used: tick,
                hits: 0,
                result: result.clone(),
            },
        );
    }

    result
}

/// Validate WGSL source and type-check `params`, returning field-path [`Issue`]s
/// suitable for `plan`.
pub fn validate_wgsl_with_params(
    kind: ShaderKind,
    field_path: &str,
    file_label: &str,
    user_source: &str,
    params: &BTreeMap<String, serde_json::Value>,
) -> Result<ValidatedShader, Vec<Issue>> {
    let validated = match compile_wgsl(kind, file_label, user_source) {
        Ok(v) => v,
        Err(message) => {
            return Err(vec![Issue {
                path: format!("{field_path}.file"),
                message,
            }]);
        }
    };
    let issues =
        validate_params_against_layout(field_path, file_label, validated.params.as_ref(), params);
    if issues.is_empty() {
        Ok(validated)
    } else {
        Err(issues)
    }
}

/// Validate every WGSL shader filter and shader transition referenced by `setup`
/// (called at `plan` time in `isocast-daemon`).
pub fn validate_setup_shaders(setup: &Setup) -> Vec<Issue> {
    validate_setup_shaders_with(setup, |_, _| Ok(()))
}

/// Like [`validate_setup_shaders`], checking `allow_file(field_path, file)`
/// before opening each shader on disk so network-caller folder-root and symlink
/// checks run before any file I/O.
pub fn validate_setup_shaders_with(
    setup: &Setup,
    mut allow_file: impl FnMut(&str, &str) -> Result<(), String>,
) -> Vec<Issue> {
    let mut issues = Vec::new();

    for (i, source) in setup.sources.iter().enumerate() {
        for (j, filter) in source.filters.iter().enumerate() {
            let FilterKind::Shader(shader) = &filter.kind else {
                continue;
            };
            let field_path = format!("sources[{i}].filters[{j}]");
            if validate_shader_path(&shader.file).is_err() {
                // `Setup::validate` already reports empty/traversal/extension issues.
                continue;
            }
            let file_field = format!("sources[{}].filters[{j}].file", source.id);
            if let Err(message) = allow_file(&file_field, &shader.file) {
                let mut issue = Issue {
                    path: format!("{field_path}.file"),
                    message,
                };
                setup.identify_source_issue(&mut issue);
                issues.push(issue);
                continue;
            }
            match validate_shader_file_cached(ShaderKind::Filter, &shader.file) {
                Ok(params_layout) => {
                    for mut issue in validate_params_against_layout(
                        &field_path,
                        &shader.file,
                        params_layout.as_ref(),
                        &shader.params,
                    ) {
                        setup.identify_source_issue(&mut issue);
                        issues.push(issue);
                    }
                }
                Err(message) => {
                    let mut issue = Issue {
                        path: format!("{field_path}.file"),
                        message,
                    };
                    setup.identify_source_issue(&mut issue);
                    issues.push(issue);
                }
            }
        }
    }

    for (i, scene) in setup.scenes.iter().enumerate() {
        for (j, filter) in scene.filters.iter().enumerate() {
            let FilterKind::Shader(shader) = &filter.kind else {
                continue;
            };
            let field_path = format!("scenes[{i}].filters[{j}]");
            if validate_shader_path(&shader.file).is_err() {
                continue;
            }
            let file_field = format!("{field_path}.file");
            if let Err(message) = allow_file(&file_field, &shader.file) {
                issues.push(Issue {
                    path: file_field,
                    message,
                });
                continue;
            }
            match validate_shader_file_cached(ShaderKind::Filter, &shader.file) {
                Ok(params_layout) => {
                    issues.extend(validate_params_against_layout(
                        &field_path,
                        &shader.file,
                        params_layout.as_ref(),
                        &shader.params,
                    ));
                }
                Err(message) => {
                    issues.push(Issue {
                        path: file_field,
                        message,
                    });
                }
            }
        }
    }

    for (field_path, transition) in setup.transitions() {
        let TransitionKind::Shader(shader) = &transition.kind else {
            continue;
        };
        if validate_shader_path(&shader.file).is_err() {
            continue;
        }
        if let Err(message) = allow_file(&field_path, &shader.file) {
            issues.push(Issue {
                path: format!("{field_path}.file"),
                message,
            });
            continue;
        }
        match validate_shader_file_cached(ShaderKind::Transition, &shader.file) {
            Ok(params_layout) => {
                issues.extend(validate_params_against_layout(
                    &field_path,
                    &shader.file,
                    params_layout.as_ref(),
                    &shader.params,
                ));
            }
            Err(message) => issues.push(Issue {
                path: format!("{field_path}.file"),
                message,
            }),
        }
    }

    issues
}

fn map_span(
    combined: &str,
    prelude_lines: u32,
    user_lines: u32,
    span: naga::Span,
) -> Option<(u32, u32)> {
    let range = span.to_range()?;
    if range.start > combined.len() {
        return None;
    }
    let loc = span.location(combined);
    if loc.line_number > prelude_lines && loc.line_number <= prelude_lines + user_lines {
        Some((loc.line_number - prelude_lines, loc.line_position))
    } else {
        None
    }
}

fn format_parse_error(
    file_label: &str,
    combined: &str,
    prelude_lines: u32,
    user_lines: u32,
    err: &naga::front::wgsl::ParseError,
) -> String {
    let mut loc = None;
    let mut detail = None;
    for (span, label) in err.labels() {
        if let Some(mapped) = map_span(combined, prelude_lines, user_lines, span) {
            loc = Some(mapped);
            if !label.is_empty() {
                detail = Some(label.to_string());
            }
            break;
        }
    }
    let (line, col) = loc.unwrap_or((1, 1));
    let msg = err.message();
    // If the error was in the appended wrapper (e.g. missing `effect`/`transition`),
    // make it immediately actionable.
    if loc.is_none() && (msg.contains("effect") || msg.contains("transition")) {
        return format!("{file_label}:1:1: {msg}");
    }
    match detail {
        Some(label) if !msg.contains(&label) => {
            format!("{file_label}:{line}:{col}: {msg} ({label})")
        }
        _ => format!("{file_label}:{line}:{col}: {msg}"),
    }
}

fn format_valid_error(
    kind: ShaderKind,
    file_label: &str,
    combined: &str,
    prelude_lines: u32,
    user_lines: u32,
    err: &naga::WithSpan<naga::valid::ValidationError>,
) -> String {
    let mut loc = None;
    for (span, _) in err.spans() {
        if let Some(mapped) = map_span(combined, prelude_lines, user_lines, *span) {
            loc = Some(mapped);
            break;
        }
    }
    let inner = err.as_inner().to_string();
    match loc {
        Some((line, col)) => format!("{file_label}:{line}:{col}: {inner}"),
        None => format!(
            "{file_label}:1:1: {inner} (expected `{}`)",
            kind.entry_fn_signature()
        ),
    }
}

fn reflect_params(
    module: &naga::Module,
    kind: ShaderKind,
    file_label: &str,
) -> Result<Option<ParamsLayout>, String> {
    let prelude = kind.prelude_bindings();
    let mut seen_bindings: HashSet<(u32, u32)> = HashSet::new();
    let mut params_global = None;
    for (_, gv) in module.global_variables.iter() {
        let Some(binding) = gv.binding else {
            if gv.space != naga::AddressSpace::Private {
                return Err(format!(
                    "{file_label}:1:1: unsupported global address space {:?}; Shader ABI 1 only allows `var<private>`",
                    gv.space
                ));
            }
            continue;
        };
        if !seen_bindings.insert((binding.group, binding.binding)) {
            return Err(format!(
                "{file_label}:1:1: duplicate resource binding @group({}) @binding({})",
                binding.group, binding.binding
            ));
        }
        if binding.group == 0 {
            let allowed = prelude.iter().any(|(b, name, space)| {
                *b == binding.binding && gv.name.as_deref() == Some(*name) && gv.space == *space
            });
            if !allowed {
                return Err(format!(
                    "{file_label}:1:1: unsupported resource binding @group(0) @binding({}); @group(0) is reserved for Shader ABI 1 built-ins",
                    binding.binding
                ));
            }
            continue;
        }
        if binding.group == 1 && binding.binding == 0 {
            if gv.space != naga::AddressSpace::Uniform || params_global.is_some() {
                return Err(format!(
                    "{file_label}:1:1: @group(1) @binding(0) must be a single `var<uniform> params: Params;`"
                ));
            }
            params_global = Some(gv);
        } else {
            return Err(format!(
                "{file_label}:1:1: unsupported resource binding @group({}) @binding({}); Shader ABI 1 only allows @group(1) @binding(0) for `var<uniform> params: Params`",
                binding.group, binding.binding
            ));
        }
    }

    let Some(gv) = params_global else {
        // Catch the common mistake of defining `struct Params` without binding it.
        let has_unbound_params = module
            .types
            .iter()
            .any(|(_, ty)| ty.name.as_deref() == Some("Params"));
        if has_unbound_params {
            return Err(format!(
                "{file_label}:1:1: `struct Params` is declared without a binding; add `@group(1) @binding(0) var<uniform> params: Params;`"
            ));
        }
        return Ok(None);
    };

    let ty = &module.types[gv.ty];
    let naga::TypeInner::Struct { members, span } = &ty.inner else {
        return Err(format!(
            "{file_label}:1:1: @group(1) @binding(0) must have a struct type (`struct Params`)"
        ));
    };

    let Some(byte_size) = span.checked_add(15).map(|n| (n & !15).max(16)) else {
        return Err(format!(
            "{file_label}:1:1: struct Params size ({span} bytes) overflows; maximum is {MAX_PARAMS_BYTES} bytes"
        ));
    };
    if byte_size > MAX_PARAMS_BYTES {
        return Err(format!(
            "{file_label}:1:1: struct Params is {byte_size} bytes, exceeding the {MAX_PARAMS_BYTES}-byte limit"
        ));
    }

    let mut fields = Vec::with_capacity(members.len());
    for member in members {
        let Some(name) = member.name.clone() else {
            return Err(format!(
                "{file_label}:1:1: struct Params members must be named"
            ));
        };
        let member_ty = &module.types[member.ty];
        let param_ty = match &member_ty.inner {
            naga::TypeInner::Scalar(s) => match (s.kind, s.width) {
                (naga::ScalarKind::Float, 4) => ParamType::F32,
                (naga::ScalarKind::Sint, 4) => ParamType::I32,
                (naga::ScalarKind::Uint, 4) => ParamType::U32,
                _ => {
                    return Err(format!(
                        "{file_label}:1:1: unsupported type for Params.{name}; supported types: f32, i32, u32, vec2<f32>, vec3<f32>, vec4<f32>"
                    ));
                }
            },
            naga::TypeInner::Vector { size, scalar }
                if scalar.kind == naga::ScalarKind::Float && scalar.width == 4 =>
            {
                match size {
                    naga::VectorSize::Bi => ParamType::Vec2F32,
                    naga::VectorSize::Tri => ParamType::Vec3F32,
                    naga::VectorSize::Quad => ParamType::Vec4F32,
                }
            }
            _ => {
                return Err(format!(
                    "{file_label}:1:1: unsupported type for Params.{name}; supported types: f32, i32, u32, vec2<f32>, vec3<f32>, vec4<f32>"
                ));
            }
        };
        let size = param_ty.byte_size();
        if member
            .offset
            .checked_add(size)
            .is_none_or(|end| end > byte_size)
        {
            return Err(format!(
                "{file_label}:1:1: Params.{name} at offset {} ({size} bytes) exceeds struct Params size ({byte_size} bytes)",
                member.offset
            ));
        }
        fields.push(ParamField {
            name,
            ty: param_ty,
            offset: member.offset,
            size,
        });
    }

    Ok(Some(ParamsLayout { fields, byte_size }))
}

fn check_module_limits(
    module: &naga::Module,
    kind: ShaderKind,
    file_label: &str,
) -> Result<(), String> {
    if !module.overrides.is_empty() {
        return Err(format!(
            "{file_label}:1:1: pipeline-overridable constants (`override`) are not supported in Shader ABI 1"
        ));
    }
    let (mut seen_vs, mut seen_fs) = (false, false);
    for ep in &module.entry_points {
        match (ep.name.as_str(), ep.stage) {
            ("_isocast_vs", naga::ShaderStage::Vertex) if !seen_vs => seen_vs = true,
            ("_isocast_fs", naga::ShaderStage::Fragment) if !seen_fs => seen_fs = true,
            _ => {
                return Err(format!(
                    "{file_label}:1:1: unexpected entry point `{}`; Shader ABI 1 only allows `{}`",
                    ep.name,
                    kind.entry_fn_signature()
                ));
            }
        }
    }
    if !seen_vs || !seen_fs {
        return Err(format!(
            "{file_label}:1:1: missing required Shader ABI 1 entry point"
        ));
    }

    let mut layouter = naga::proc::Layouter::default();
    layouter
        .update(module.to_ctx())
        .map_err(|err| format!("{file_label}:1:1: invalid shader type layout: {err}"))?;
    for (handle, ty) in module.types.iter() {
        let size = u64::from(layouter[handle].size);
        if size > MAX_SHADER_MEMORY_BYTES {
            let name = ty.name.as_deref().unwrap_or("<anonymous>");
            return Err(format!(
                "{file_label}:1:1: type `{name}` is {size} bytes, exceeding the {MAX_SHADER_MEMORY_BYTES}-byte limit"
            ));
        }
    }
    let mut private_bytes = 0u64;
    for (_, gv) in module.global_variables.iter() {
        if gv.space == naga::AddressSpace::Private {
            private_bytes = private_bytes.saturating_add(u64::from(layouter[gv.ty].size));
        }
    }
    if private_bytes > MAX_SHADER_MEMORY_BYTES {
        return Err(format!(
            "{file_label}:1:1: `var<private>` storage is {private_bytes} bytes, exceeding the {MAX_SHADER_MEMORY_BYTES}-byte limit"
        ));
    }
    let mut const_bytes = 0u64;
    for (_, constant) in module.constants.iter() {
        const_bytes = const_bytes.saturating_add(u64::from(layouter[constant.ty].size));
    }
    if const_bytes > MAX_SHADER_MEMORY_BYTES {
        return Err(format!(
            "{file_label}:1:1: module `const` storage is {const_bytes} bytes, exceeding the {MAX_SHADER_MEMORY_BYTES}-byte limit"
        ));
    }

    let mut fn_costs = Vec::with_capacity(module.functions.len());
    let mut fn_stacks = Vec::with_capacity(module.functions.len());
    let check_fn = |func: &naga::Function,
                    label: &str,
                    costs: &[u64],
                    stacks: &[u64]|
     -> Result<(u64, u64), String> {
        let own_stack = func.local_variables.iter().fold(0u64, |acc, (_, lv)| {
            acc.saturating_add(u64::from(layouter[lv.ty].size))
        });
        let stack = own_stack.saturating_add(max_callee_stack(&func.body, stacks));
        if stack > MAX_SHADER_MEMORY_BYTES {
            return Err(format!(
                "{file_label}:1:1: function `{label}` uses {stack} bytes of local storage, exceeding the {MAX_SHADER_MEMORY_BYTES}-byte limit"
            ));
        }
        let (cost, max_loop) = block_cost(&func.body, &func.expressions, costs);
        if cost > MAX_INVOCATION_COST || max_loop > MAX_INVOCATION_COST {
            return Err(format!(
                "{file_label}:1:1: function `{label}` exceeds the Shader ABI 1 per-invocation complexity limit ({MAX_INVOCATION_COST})"
            ));
        }
        Ok((cost, stack))
    };
    for (_, func) in module.functions.iter() {
        let label = func.name.as_deref().unwrap_or("<fn>");
        let (cost, stack) = check_fn(func, label, &fn_costs, &fn_stacks)?;
        fn_costs.push(cost);
        fn_stacks.push(stack);
    }
    for ep in &module.entry_points {
        check_fn(&ep.function, &ep.name, &fn_costs, &fn_stacks)?;
    }
    Ok(())
}

fn max_callee_stack(block: &naga::Block, fn_stacks: &[u64]) -> u64 {
    let mut best = 0u64;
    for stmt in block.iter() {
        let sub = match stmt {
            naga::Statement::Call { function, .. } => fn_stacks
                .get(function.index())
                .copied()
                .unwrap_or(MAX_SHADER_MEMORY_BYTES + 1),
            naga::Statement::Block(inner) => max_callee_stack(inner, fn_stacks),
            naga::Statement::If { accept, reject, .. } => {
                max_callee_stack(accept, fn_stacks).max(max_callee_stack(reject, fn_stacks))
            }
            naga::Statement::Switch { cases, .. } => cases
                .iter()
                .map(|c| max_callee_stack(&c.body, fn_stacks))
                .max()
                .unwrap_or(0),
            naga::Statement::Loop {
                body, continuing, ..
            } => max_callee_stack(body, fn_stacks).max(max_callee_stack(continuing, fn_stacks)),
            _ => 0,
        };
        best = best.max(sub);
    }
    best
}

fn expr_cost(expr: &naga::Expression) -> u64 {
    match expr {
        naga::Expression::ImageSample { .. } | naga::Expression::ImageLoad { .. } => 16,
        naga::Expression::ImageQuery { .. } => 4,
        _ => 1,
    }
}

/// Returns `(non_loop_cost, max_single_loop_iteration_cost)`. Loops count as 1
/// in their enclosing block because each executed iteration charges the shared
/// `_isocast_loop_budget` counter in proportion to its own body cost.
fn block_cost(
    block: &naga::Block,
    expressions: &naga::Arena<naga::Expression>,
    fn_costs: &[u64],
) -> (u64, u64) {
    let mut cost = 0u64;
    let mut max_loop = 0u64;
    for stmt in block.iter() {
        match stmt {
            naga::Statement::Emit(range) => {
                for handle in range.clone() {
                    cost = cost.saturating_add(expr_cost(&expressions[handle]));
                }
            }
            naga::Statement::Call { function, .. } => {
                let callee = fn_costs
                    .get(function.index())
                    .copied()
                    .unwrap_or(MAX_INVOCATION_COST + 1);
                cost = cost.saturating_add(1).saturating_add(callee);
            }
            naga::Statement::Block(inner) => {
                let (c, l) = block_cost(inner, expressions, fn_costs);
                cost = cost.saturating_add(c);
                max_loop = max_loop.max(l);
            }
            naga::Statement::If { accept, reject, .. } => {
                let (ac, al) = block_cost(accept, expressions, fn_costs);
                let (rc, rl) = block_cost(reject, expressions, fn_costs);
                cost = cost.saturating_add(1).saturating_add(ac.max(rc));
                max_loop = max_loop.max(al).max(rl);
            }
            naga::Statement::Switch { cases, .. } => {
                let mut run = 0u64;
                let mut best = 0u64;
                for case in cases.iter().rev() {
                    let (c, l) = block_cost(&case.body, expressions, fn_costs);
                    run = if case.fall_through {
                        c.saturating_add(run)
                    } else {
                        c
                    };
                    best = best.max(run);
                    max_loop = max_loop.max(l);
                }
                cost = cost.saturating_add(1).saturating_add(best);
            }
            naga::Statement::Loop {
                body, continuing, ..
            } => {
                let (bc, bl) = block_cost(body, expressions, fn_costs);
                let (cc, cl) = block_cost(continuing, expressions, fn_costs);
                cost = cost.saturating_add(1);
                max_loop = max_loop.max(bc.saturating_add(cc)).max(bl).max(cl);
            }
            _ => cost = cost.saturating_add(1),
        }
    }
    (cost, max_loop)
}

fn detect_prev_use(module: &naga::Module, info: &naga::valid::ModuleInfo) -> bool {
    let prev_handle = module
        .global_variables
        .iter()
        .find(|(_, gv)| gv.name.as_deref() == Some("prev"))
        .map(|(h, _)| h);
    let Some(prev_handle) = prev_handle else {
        return false;
    };
    let fs_index = module
        .entry_points
        .iter()
        .position(|ep| ep.name == "_isocast_fs");
    let Some(fs_index) = fs_index else {
        return false;
    };
    !info.get_entry_point(fs_index)[prev_handle].is_empty()
}

/// Rewrite every `Statement::Loop` in every function and entry point of `module`
/// so that an invocation-wide private counter breaks out after `max_iterations`.
///
/// Returns the number of loops rewritten. When 0, `module` is untouched.
pub fn inject_loop_guard(module: &mut naga::Module, max_iterations: u32) -> usize {
    let has_loops = module
        .functions
        .iter()
        .any(|(_, f)| block_has_loop(&f.body))
        || module
            .entry_points
            .iter()
            .any(|ep| block_has_loop(&ep.function.body));
    if !has_loops {
        return 0;
    }

    let u32_ty = module.types.insert(
        naga::Type {
            name: None,
            inner: naga::TypeInner::Scalar(naga::Scalar::U32),
        },
        naga::Span::UNDEFINED,
    );
    let zero_expr = module.global_expressions.append(
        naga::Expression::Literal(naga::Literal::U32(0)),
        naga::Span::UNDEFINED,
    );
    let counter_global = module.global_variables.append(
        naga::GlobalVariable {
            name: Some("_isocast_loop_budget".into()),
            space: naga::AddressSpace::Private,
            binding: None,
            ty: u32_ty,
            init: Some(zero_expr),
            memory_decorations: naga::MemoryDecorations::empty(),
        },
        naga::Span::UNDEFINED,
    );

    let mut fn_costs = Vec::with_capacity(module.functions.len());
    for (_, func) in module.functions.iter() {
        fn_costs.push(block_cost(&func.body, &func.expressions, &fn_costs).0);
    }

    let mut total = 0usize;
    for (_, func) in module.functions.iter_mut() {
        if block_has_loop(&func.body) {
            total += guard_function_loops(func, counter_global, max_iterations, &fn_costs, false);
        }
    }
    for ep in &mut module.entry_points {
        let is_fs = ep.name == "_isocast_fs";
        if is_fs || block_has_loop(&ep.function.body) {
            total += guard_function_loops(
                &mut ep.function,
                counter_global,
                max_iterations,
                &fn_costs,
                is_fs,
            );
        }
    }
    total
}

fn block_has_loop(block: &naga::Block) -> bool {
    for stmt in block.iter() {
        match stmt {
            naga::Statement::Loop { .. } => return true,
            naga::Statement::Block(b) => {
                if block_has_loop(b) {
                    return true;
                }
            }
            naga::Statement::If { accept, reject, .. } => {
                if block_has_loop(accept) || block_has_loop(reject) {
                    return true;
                }
            }
            naga::Statement::Switch { cases, .. }
                if cases.iter().any(|c| block_has_loop(&c.body)) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

struct LoopGuardCtx<'a> {
    ptr: naga::Handle<naga::Expression>,
    limit: naga::Handle<naga::Expression>,
    one: naga::Handle<naga::Expression>,
    max_iterations: u32,
    fn_costs: &'a [u64],
}

fn guard_function_loops(
    func: &mut naga::Function,
    counter_global: naga::Handle<naga::GlobalVariable>,
    max_iterations: u32,
    fn_costs: &[u64],
    reset_at_entry: bool,
) -> usize {
    let ptr = func.expressions.append(
        naga::Expression::GlobalVariable(counter_global),
        naga::Span::UNDEFINED,
    );
    let limit = func.expressions.append(
        naga::Expression::Literal(naga::Literal::U32(max_iterations)),
        naga::Span::UNDEFINED,
    );
    let one = func.expressions.append(
        naga::Expression::Literal(naga::Literal::U32(1)),
        naga::Span::UNDEFINED,
    );
    let ctx = LoopGuardCtx {
        ptr,
        limit,
        one,
        max_iterations,
        fn_costs,
    };

    let mut body = std::mem::take(&mut func.body);
    let count = guard_block(&mut body, &mut func.expressions, &ctx);
    if reset_at_entry {
        let zero = func.expressions.append(
            naga::Expression::Literal(naga::Literal::U32(0)),
            naga::Span::UNDEFINED,
        );
        body.splice(
            0..0,
            naga::Block::from_vec(vec![naga::Statement::Store {
                pointer: ptr,
                value: zero,
            }]),
        );
    }
    func.body = body;
    count
}

fn guard_block(
    block: &mut naga::Block,
    expressions: &mut naga::Arena<naga::Expression>,
    ctx: &LoopGuardCtx<'_>,
) -> usize {
    let mut count = 0usize;
    for (stmt, _) in block.span_iter_mut() {
        match stmt {
            naga::Statement::Loop {
                body, continuing, ..
            } => {
                let iter_cost = block_cost(body, expressions, ctx.fn_costs)
                    .0
                    .saturating_add(block_cost(continuing, expressions, ctx.fn_costs).0);
                let step = u32::try_from(iter_cost.div_ceil(LOOP_COST_UNIT).max(1))
                    .unwrap_or(u32::MAX)
                    .min(ctx.max_iterations.max(1));
                count += 1;
                count += guard_block(body, expressions, ctx);
                count += guard_block(continuing, expressions, ctx);

                // Literals must stay outside `Emit` ranges in naga IR.
                let step_expr = if step == 1 {
                    ctx.one
                } else {
                    expressions.append(
                        naga::Expression::Literal(naga::Literal::U32(step)),
                        naga::Span::UNDEFINED,
                    )
                };
                let cur = expressions.append(
                    naga::Expression::Load { pointer: ctx.ptr },
                    naga::Span::UNDEFINED,
                );
                let over = expressions.append(
                    naga::Expression::Binary {
                        op: naga::BinaryOperator::GreaterEqual,
                        left: cur,
                        right: ctx.limit,
                    },
                    naga::Span::UNDEFINED,
                );
                let next = expressions.append(
                    naga::Expression::Binary {
                        op: naga::BinaryOperator::Add,
                        left: cur,
                        right: step_expr,
                    },
                    naga::Span::UNDEFINED,
                );

                let guard = naga::Block::from_vec(vec![
                    naga::Statement::Emit(naga::Range::new_from_bounds(cur, over)),
                    naga::Statement::If {
                        condition: over,
                        accept: naga::Block::from_vec(vec![naga::Statement::Break]),
                        reject: naga::Block::new(),
                    },
                    naga::Statement::Emit(naga::Range::new_from_bounds(next, next)),
                    naga::Statement::Store {
                        pointer: ctx.ptr,
                        value: next,
                    },
                ]);
                body.splice(0..0, guard);
            }
            naga::Statement::Block(inner) => {
                count += guard_block(inner, expressions, ctx);
            }
            naga::Statement::If { accept, reject, .. } => {
                count += guard_block(accept, expressions, ctx);
                count += guard_block(reject, expressions, ctx);
            }
            naga::Statement::Switch { cases, .. } => {
                for case in cases.iter_mut() {
                    count += guard_block(&mut case.body, expressions, ctx);
                }
            }
            _ => {}
        }
    }
    count
}

// ============================================================================
// Off-hot-path GPU pipeline cache and runtime pass encoding
// ============================================================================

/// A compiled Shader ABI 1 `wgpu::RenderPipeline` with its reflected metadata.
pub struct CompiledShaderPipeline {
    pub pipeline: wgpu::RenderPipeline,
    pub params: Option<ParamsLayout>,
    pub uses_prev: bool,
    pub compile_ms: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

fn file_stamp_for_path(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        modified: meta.modified().ok(),
        len: meta.len(),
    })
}

fn file_stamp(file: &str) -> Option<FileStamp> {
    let path = validate_shader_path(file).ok()?;
    file_stamp_for_path(&path)
}

enum EntryState {
    Compiling {
        previous: Option<Arc<CompiledShaderPipeline>>,
    },
    Deferred {
        retry_at: Instant,
        previous: Option<Arc<CompiledShaderPipeline>>,
    },
    Ready(Arc<CompiledShaderPipeline>),
    Failed {
        message: String,
        warned: bool,
        previous: Option<Arc<CompiledShaderPipeline>>,
    },
}

impl EntryState {
    fn previous(&self) -> Option<Arc<CompiledShaderPipeline>> {
        match self {
            Self::Ready(pipeline) => Some(pipeline.clone()),
            Self::Compiling { previous }
            | Self::Deferred { previous, .. }
            | Self::Failed { previous, .. } => previous.clone(),
        }
    }
}

enum EntryAction {
    Return(Option<Arc<CompiledShaderPipeline>>, Option<String>),
    Retry(Option<FileStamp>, Option<Arc<CompiledShaderPipeline>>),
}

enum EnqueueError {
    Full,
    Failed(String),
}

fn read_entry(entry: &mut CacheEntry, now: Instant) -> EntryAction {
    match &mut entry.state {
        EntryState::Ready(pipeline) => EntryAction::Return(Some(pipeline.clone()), None),
        EntryState::Compiling { previous } => EntryAction::Return(previous.clone(), None),
        EntryState::Deferred { retry_at, previous } => {
            let prev = previous.clone();
            if now >= *retry_at {
                entry.state = EntryState::Compiling {
                    previous: prev.clone(),
                };
                EntryAction::Retry(entry.stamp, prev)
            } else {
                EntryAction::Return(prev, None)
            }
        }
        EntryState::Failed {
            message,
            warned,
            previous,
        } => {
            let warn = (!*warned).then(|| {
                *warned = true;
                message.clone()
            });
            EntryAction::Return(previous.clone(), warn)
        }
    }
}

/// Minimum interval between hot-path `stat()` checks on cached shader files so
/// the 60 fps compositor avoids synchronous filesystem syscalls on every frame
/// while still picking up live shader edits within 250 ms.
const FILE_STAMP_INTERVAL: Duration = Duration::from_millis(250);

struct CacheEntry {
    stamp: Option<FileStamp>,
    checked_at: Instant,
    state: EntryState,
}

#[derive(Clone)]
struct ShaderLayouts {
    filter_group0: wgpu::BindGroupLayout,
    transition_group0: wgpu::BindGroupLayout,
    params_group1: wgpu::BindGroupLayout,
}

/// Maximum queued background shader compile jobs per [`ShaderCache`].
const SHADER_COMPILE_QUEUE_CAP: usize = 64;

struct CompileJob {
    gpu: Gpu,
    kind: ShaderKind,
    file: String,
    stamp: Option<FileStamp>,
    previous: Option<Arc<CompiledShaderPipeline>>,
}

type ShaderCacheKey = (ShaderKind, String);
type PendingCompiles = Arc<Mutex<HashMap<ShaderCacheKey, Option<FileStamp>>>>;

/// Off-hot-path cache of compiled WGSL filter and transition pipelines.
pub struct ShaderCache {
    format: wgpu::TextureFormat,
    layouts: ShaderLayouts,
    sampler: wgpu::Sampler,
    entries: Arc<Mutex<HashMap<ShaderCacheKey, CacheEntry>>>,
    pending: PendingCompiles,
    worker_tx: Mutex<Option<mpsc::SyncSender<CompileJob>>>,
}

impl ShaderCache {
    pub fn new(gpu: &Gpu, format: wgpu::TextureFormat) -> Self {
        let device = &gpu.device;
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let uniform_entry = |binding, min_binding_size| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size,
            },
            count: None,
        };
        let sampler_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        };
        let globals_size = NonZeroU64::new(32);

        let filter_group0 = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("shader-filter-g0"),
            entries: &[
                uniform_entry(0, globals_size),
                tex_entry(1),
                sampler_entry(2),
                tex_entry(3),
            ],
        });
        let transition_group0 = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("shader-transition-g0"),
            entries: &[
                uniform_entry(0, globals_size),
                tex_entry(1),
                tex_entry(2),
                sampler_entry(3),
                tex_entry(4),
            ],
        });
        let params_group1 = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("shader-params-g1"),
            entries: &[uniform_entry(0, None)],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("shader-abi1-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        Self {
            format,
            layouts: ShaderLayouts {
                filter_group0,
                transition_group0,
                params_group1,
            },
            sampler,
            entries: Arc::new(Mutex::new(HashMap::new())),
            pending: Arc::new(Mutex::new(HashMap::new())),
            worker_tx: Mutex::new(None),
        }
    }

    /// Start compiling `file` on a background thread if not already ready or
    /// compiling (or if the file changed on disk). Never blocks the caller.
    pub fn prewarm(&self, gpu: &Gpu, kind: ShaderKind, file: &str) {
        let _ = self.get_or_compile(gpu, kind, file, false);
    }

    /// Retrieve a ready pipeline for `(kind, file)`.
    ///
    /// - When `sync == false` (compositor hot path): never blocks; spawns a
    ///   background thread to compile missing or modified shaders, returning
    ///   the previous ready pipeline (if updating) or `None` while compiling.
    /// - When `sync == true` (snapshots / unit tests): compiles inline.
    pub fn get_or_compile(
        &self,
        gpu: &Gpu,
        kind: ShaderKind,
        file: &str,
        sync: bool,
    ) -> Option<Arc<CompiledShaderPipeline>> {
        let key = (kind, file.to_string());
        let now = Instant::now();

        if !sync {
            let mut map = lock_unpoisoned(&self.entries);
            if let Some(entry) = map.get_mut(&key) {
                if now.saturating_duration_since(entry.checked_at) < FILE_STAMP_INTERVAL {
                    let action = read_entry(entry, now);
                    drop(map);
                    return self.finish_action(gpu, kind, file, action);
                }
                entry.checked_at = now;
            }
        }

        // Stat outside `entries` so filesystem latency never blocks the
        // background compile worker or other cache lookups.
        let stamp = file_stamp(file);

        let mut map = lock_unpoisoned(&self.entries);
        if let Some(entry) = map.get_mut(&key) {
            entry.checked_at = now;
            if entry.stamp == stamp && !(sync && matches!(entry.state, EntryState::Deferred { .. }))
            {
                let action = read_entry(entry, now);
                drop(map);
                return self.finish_action(gpu, kind, file, action);
            }
            let prev = entry.state.previous();
            if sync {
                drop(map);
                return self.compile_and_store_sync(gpu, kind, file, stamp, prev);
            }
            entry.stamp = stamp;
            entry.state = EntryState::Compiling {
                previous: prev.clone(),
            };
            drop(map);
            self.spawn_compile(gpu.clone(), kind, file.to_string(), stamp, prev.clone());
            return prev;
        }

        if sync {
            drop(map);
            return self.compile_and_store_sync(gpu, kind, file, stamp, None);
        }

        map.insert(
            key,
            CacheEntry {
                stamp,
                checked_at: now,
                state: EntryState::Compiling { previous: None },
            },
        );
        drop(map);
        self.spawn_compile(gpu.clone(), kind, file.to_string(), stamp, None);
        None
    }

    fn finish_action(
        &self,
        gpu: &Gpu,
        kind: ShaderKind,
        file: &str,
        action: EntryAction,
    ) -> Option<Arc<CompiledShaderPipeline>> {
        match action {
            EntryAction::Return(pipeline, warn) => {
                if let Some(message) = warn {
                    isocast_diagnostics::diagnostic!(
                        "warn";
                        "isocastd: WGSL shader skipped ({file}): {message}"
                    );
                }
                pipeline
            }
            EntryAction::Retry(stamp, previous) => {
                self.spawn_compile(gpu.clone(), kind, file.to_string(), stamp, previous.clone());
                previous
            }
        }
    }

    fn compile_and_store_sync(
        &self,
        gpu: &Gpu,
        kind: ShaderKind,
        file: &str,
        stamp: Option<FileStamp>,
        previous: Option<Arc<CompiledShaderPipeline>>,
    ) -> Option<Arc<CompiledShaderPipeline>> {
        let key = (kind, file.to_string());
        let built = build_pipeline_from_file(gpu, &self.layouts, self.format, kind, file);
        match built {
            Ok(pipeline) => {
                let pipeline = Arc::new(pipeline);
                lock_unpoisoned(&self.entries).insert(
                    key,
                    CacheEntry {
                        stamp,
                        checked_at: Instant::now(),
                        state: EntryState::Ready(pipeline.clone()),
                    },
                );
                Some(pipeline)
            }
            Err(message) => {
                let warn = message.clone();
                lock_unpoisoned(&self.entries).insert(
                    key,
                    CacheEntry {
                        stamp,
                        checked_at: Instant::now(),
                        state: EntryState::Failed {
                            message,
                            warned: true,
                            previous: previous.clone(),
                        },
                    },
                );
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "isocastd: WGSL shader skipped ({file}): {warn}"
                );
                previous
            }
        }
    }

    /// Evict cached shader entries (including `Failed` entries) no longer
    /// referenced by the active setup.
    pub fn retain(&self, keep: impl Fn(ShaderKind, &str) -> bool) {
        lock_unpoisoned(&self.entries).retain(|(kind, file), _| keep(*kind, file));
        lock_unpoisoned(&self.pending).retain(|(kind, file), _| keep(*kind, file));
    }

    fn spawn_compile(
        &self,
        gpu: Gpu,
        kind: ShaderKind,
        file: String,
        stamp: Option<FileStamp>,
        previous: Option<Arc<CompiledShaderPipeline>>,
    ) {
        let key = (kind, file.clone());
        let job = CompileJob {
            gpu,
            kind,
            file,
            stamp,
            previous: previous.clone(),
        };
        match self.enqueue_compile(key.clone(), job) {
            Ok(()) => {}
            Err(EnqueueError::Full) => self.mark_compile_deferred(&key, stamp, previous),
            Err(EnqueueError::Failed(message)) => {
                self.mark_compile_failed(&key, stamp, message, previous);
            }
        }
    }

    fn enqueue_compile(
        &self,
        key: (ShaderKind, String),
        job: CompileJob,
    ) -> Result<(), EnqueueError> {
        let stamp = job.stamp;
        let mut tx_slot = lock_unpoisoned(&self.worker_tx);
        {
            let mut pending = lock_unpoisoned(&self.pending);
            if pending.get(&key) == Some(&stamp) {
                // Identical `(kind, file, stamp)` compile is already queued or running.
                return Ok(());
            }
            pending.insert(key.clone(), stamp);
        }

        if tx_slot.is_none() {
            match self.spawn_worker_thread() {
                Ok(tx) => *tx_slot = Some(tx),
                Err(err) => {
                    self.clear_pending_if_matching(&key, stamp);
                    return Err(EnqueueError::Failed(format!(
                        "could not spawn shader compile worker: {err}"
                    )));
                }
            }
        }

        let tx = tx_slot.as_ref().expect("worker sender initialized");
        match tx.try_send(job) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => {
                self.clear_pending_if_matching(&key, stamp);
                Err(EnqueueError::Full)
            }
            Err(mpsc::TrySendError::Disconnected(job)) => {
                *tx_slot = None;
                match self.spawn_worker_thread() {
                    Ok(tx) => {
                        let sent = tx.try_send(job);
                        *tx_slot = Some(tx);
                        match sent {
                            Ok(()) => Ok(()),
                            Err(mpsc::TrySendError::Full(_)) => {
                                self.clear_pending_if_matching(&key, stamp);
                                Err(EnqueueError::Full)
                            }
                            Err(mpsc::TrySendError::Disconnected(_)) => {
                                self.clear_pending_if_matching(&key, stamp);
                                Err(EnqueueError::Failed(
                                    "shader compile worker unavailable".into(),
                                ))
                            }
                        }
                    }
                    Err(err) => {
                        self.clear_pending_if_matching(&key, stamp);
                        Err(EnqueueError::Failed(format!(
                            "could not restart shader compile worker: {err}"
                        )))
                    }
                }
            }
        }
    }

    fn clear_pending_if_matching(&self, key: &(ShaderKind, String), stamp: Option<FileStamp>) {
        let mut pending = lock_unpoisoned(&self.pending);
        if pending.get(key) == Some(&stamp) {
            pending.remove(key);
        }
    }

    fn mark_compile_deferred(
        &self,
        key: &(ShaderKind, String),
        stamp: Option<FileStamp>,
        previous: Option<Arc<CompiledShaderPipeline>>,
    ) {
        let now = Instant::now();
        let mut map = lock_unpoisoned(&self.entries);
        if let Some(entry) = map.get_mut(key)
            && entry.stamp == stamp
            && matches!(entry.state, EntryState::Compiling { .. })
        {
            entry.checked_at = now;
            entry.state = EntryState::Deferred {
                retry_at: now + QUEUE_FULL_BACKOFF,
                previous,
            };
        }
    }

    fn mark_compile_failed(
        &self,
        key: &(ShaderKind, String),
        stamp: Option<FileStamp>,
        message: String,
        previous: Option<Arc<CompiledShaderPipeline>>,
    ) {
        let mut map = lock_unpoisoned(&self.entries);
        if map.get(key).is_some_and(|e| e.stamp == stamp) {
            map.insert(
                key.clone(),
                CacheEntry {
                    stamp,
                    checked_at: Instant::now(),
                    state: EntryState::Failed {
                        message,
                        warned: false,
                        previous,
                    },
                },
            );
        }
    }

    fn spawn_worker_thread(&self) -> std::io::Result<mpsc::SyncSender<CompileJob>> {
        let (tx, rx) = mpsc::sync_channel::<CompileJob>(SHADER_COMPILE_QUEUE_CAP);
        let entries = self.entries.clone();
        let pending = self.pending.clone();
        let layouts = self.layouts.clone();
        let format = self.format;
        std::thread::Builder::new()
            .name("shader-compile".into())
            .spawn(move || {
                let mut guard = WorkerGuard {
                    rx,
                    active: None,
                    entries,
                    pending,
                };
                while let Ok(job) = guard.rx.recv() {
                    let key = (job.kind, job.file.clone());
                    let still_wanted = lock_unpoisoned(&guard.entries)
                        .get(&key)
                        .is_some_and(|e| e.stamp == job.stamp);
                    if !still_wanted {
                        let mut pend = lock_unpoisoned(&guard.pending);
                        if pend.get(&key) == Some(&job.stamp) {
                            pend.remove(&key);
                        }
                        continue;
                    }

                    guard.active = Some((key.clone(), job.stamp, job.previous.clone()));
                    let result =
                        build_pipeline_from_file(&job.gpu, &layouts, format, job.kind, &job.file);

                    let mut log_ok = None;
                    let mut log_err = None;
                    {
                        let mut map = lock_unpoisoned(&guard.entries);
                        if map.get(&key).is_some_and(|e| e.stamp == job.stamp) {
                            match result {
                                Ok(pipeline) => {
                                    log_ok = Some((pipeline.compile_ms, pipeline.uses_prev));
                                    map.insert(
                                        key.clone(),
                                        CacheEntry {
                                            stamp: job.stamp,
                                            checked_at: Instant::now(),
                                            state: EntryState::Ready(Arc::new(pipeline)),
                                        },
                                    );
                                }
                                Err(message) => {
                                    log_err = Some(message.clone());
                                    map.insert(
                                        key.clone(),
                                        CacheEntry {
                                            stamp: job.stamp,
                                            checked_at: Instant::now(),
                                            state: EntryState::Failed {
                                                message,
                                                warned: true,
                                                previous: job.previous,
                                            },
                                        },
                                    );
                                }
                            }
                        }
                    }
                    {
                        let mut pend = lock_unpoisoned(&guard.pending);
                        if pend.get(&key) == Some(&job.stamp) {
                            pend.remove(&key);
                        }
                    }
                    guard.active = None;

                    if let Some((compile_ms, uses_prev)) = log_ok {
                        isocast_diagnostics::debug!(
                            "compositor: compiled WGSL shader {:?} in {:.2} ms (prev={})",
                            job.file,
                            compile_ms,
                            uses_prev
                        );
                    } else if let Some(message) = log_err {
                        isocast_diagnostics::diagnostic!(
                            "warn";
                            "isocastd: WGSL shader skipped ({}): {message}",
                            job.file
                        );
                    }
                }
            })?;
        Ok(tx)
    }

    /// Compile WGSL source directly in memory (used by unit/GPU tests).
    pub fn compile_source_sync(
        &self,
        gpu: &Gpu,
        kind: ShaderKind,
        label: &str,
        source: &str,
    ) -> Result<CompiledShaderPipeline, String> {
        let validated = compile_wgsl(kind, label, source)?;
        build_gpu_pipeline(gpu, &self.layouts, self.format, kind, label, validated)
    }

    /// Encode a Shader ABI 1 filter pass into `target`.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_filter(
        &self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        compiled: &CompiledShaderPipeline,
        input: &wgpu::Texture,
        prev: &wgpu::Texture,
        target: &wgpu::Texture,
        globals: ShaderGlobals,
        params: &BTreeMap<String, serde_json::Value>,
    ) {
        let g0_buf = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("shader-globals"),
                contents: &globals.to_bytes(),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let input_view = input.create_view(&Default::default());
        let prev_view = prev.create_view(&Default::default());
        let g0 = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("shader-filter-g0"),
            layout: &self.layouts.filter_group0,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: g0_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&input_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&prev_view),
                },
            ],
        });
        let g1 = compiled.params.as_ref().map(|layout| {
            let bytes = layout.pack_lenient(params);
            let buf = gpu
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("shader-params"),
                    contents: &bytes,
                    usage: wgpu::BufferUsages::UNIFORM,
                });
            gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("shader-params-g1"),
                layout: &self.layouts.params_group1,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buf.as_entire_binding(),
                }],
            })
        });

        let target_view = target.create_view(&Default::default());
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("shader-filter"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &target_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&compiled.pipeline);
        pass.set_bind_group(0, &g0, &[]);
        if let Some(g1) = &g1 {
            pass.set_bind_group(1, g1, &[]);
        }
        pass.draw(0..3, 0..1);
    }

    /// Encode a Shader ABI 1 transition pass into `target`.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_transition(
        &self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        compiled: &CompiledShaderPipeline,
        before: &wgpu::Texture,
        after: &wgpu::Texture,
        prev: &wgpu::Texture,
        target: &wgpu::Texture,
        globals: ShaderGlobals,
        params: &BTreeMap<String, serde_json::Value>,
    ) {
        let g0_buf = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("shader-globals"),
                contents: &globals.to_bytes(),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let before_view = before.create_view(&Default::default());
        let after_view = after.create_view(&Default::default());
        let prev_view = prev.create_view(&Default::default());
        let g0 = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("shader-transition-g0"),
            layout: &self.layouts.transition_group0,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: g0_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&before_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&after_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&prev_view),
                },
            ],
        });
        let g1 = compiled.params.as_ref().map(|layout| {
            let bytes = layout.pack_lenient(params);
            let buf = gpu
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("shader-params"),
                    contents: &bytes,
                    usage: wgpu::BufferUsages::UNIFORM,
                });
            gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("shader-params-g1"),
                layout: &self.layouts.params_group1,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buf.as_entire_binding(),
                }],
            })
        });

        let target_view = target.create_view(&Default::default());
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("shader-transition"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &target_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&compiled.pipeline);
        pass.set_bind_group(0, &g0, &[]);
        if let Some(g1) = &g1 {
            pass.set_bind_group(1, g1, &[]);
        }
        pass.draw(0..3, 0..1);
    }
}

type StrandedJob = (
    ShaderCacheKey,
    Option<FileStamp>,
    Option<Arc<CompiledShaderPipeline>>,
);

/// Drains and clears any active or queued compile jobs if the worker thread
/// exits unexpectedly, so keys are never stranded in `Compiling` / `pending`.
struct WorkerGuard {
    rx: mpsc::Receiver<CompileJob>,
    active: Option<StrandedJob>,
    entries: Arc<Mutex<HashMap<ShaderCacheKey, CacheEntry>>>,
    pending: PendingCompiles,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let mut stranded: Vec<(StrandedJob, bool)> = Vec::new();
        if let Some(active) = self.active.take() {
            stranded.push((active, true));
        }
        while let Ok(job) = self.rx.try_recv() {
            stranded.push((((job.kind, job.file), job.stamp, job.previous), false));
        }
        if stranded.is_empty() {
            return;
        }
        let now = Instant::now();
        {
            let mut map = lock_unpoisoned(&self.entries);
            for ((key, stamp, previous), was_active) in &stranded {
                if let Some(entry) = map.get_mut(key)
                    && entry.stamp == *stamp
                    && matches!(entry.state, EntryState::Compiling { .. })
                {
                    entry.checked_at = now;
                    entry.state = if *was_active {
                        EntryState::Failed {
                            message: "shader compile worker exited unexpectedly".into(),
                            warned: false,
                            previous: previous.clone(),
                        }
                    } else {
                        EntryState::Deferred {
                            retry_at: now + QUEUE_FULL_BACKOFF,
                            previous: previous.clone(),
                        }
                    };
                }
            }
        }
        let mut pend = lock_unpoisoned(&self.pending);
        for ((key, stamp, _), _) in &stranded {
            if pend.get(key) == Some(stamp) {
                pend.remove(key);
            }
        }
    }
}

fn build_pipeline_from_file(
    gpu: &Gpu,
    layouts: &ShaderLayouts,
    format: wgpu::TextureFormat,
    kind: ShaderKind,
    file: &str,
) -> Result<CompiledShaderPipeline, String> {
    match isocast_diagnostics::contain("WGSL pipeline compile", || {
        let source = read_shader_file(file)?;
        let validated = compile_wgsl(kind, file, &source)?;
        build_gpu_pipeline(gpu, layouts, format, kind, file, validated)
    }) {
        Ok(result) => result,
        Err(message) => Err(format!("{file}: GPU shader compiler panicked: {message}")),
    }
}

fn build_gpu_pipeline(
    gpu: &Gpu,
    layouts: &ShaderLayouts,
    format: wgpu::TextureFormat,
    kind: ShaderKind,
    label: &str,
    validated: ValidatedShader,
) -> Result<CompiledShaderPipeline, String> {
    let began = Instant::now();
    #[cfg(windows)]
    let _build = gpu.pipeline_build_guard();
    let device = &gpu.device;

    if let Some(params) = &validated.params {
        let limit = device
            .limits()
            .max_uniform_buffer_binding_size
            .min(u64::from(MAX_PARAMS_BYTES));
        if u64::from(params.byte_size) > limit {
            return Err(format!(
                "{label}: struct Params is {} bytes, exceeding uniform buffer limit of {limit} bytes",
                params.byte_size
            ));
        }
    }

    let val_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let oom_scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let internal_scope = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Naga(Cow::Owned(validated.module)),
    });
    let g0 = match kind {
        ShaderKind::Filter => &layouts.filter_group0,
        ShaderKind::Transition => &layouts.transition_group0,
    };
    let bind_group_layouts: Vec<Option<&wgpu::BindGroupLayout>> = if validated.params.is_some() {
        vec![Some(g0), Some(&layouts.params_group1)]
    } else {
        vec![Some(g0)]
    };
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &bind_group_layouts,
        ..Default::default()
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("_isocast_vs"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("_isocast_fs"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    });
    let internal = crate::gpu::block_on(internal_scope.pop());
    let oom = crate::gpu::block_on(oom_scope.pop());
    let val = crate::gpu::block_on(val_scope.pop());
    if let Some(err) = internal.or(oom).or(val) {
        return Err(format!("{label}: GPU shader compilation failed: {err}"));
    }

    Ok(CompiledShaderPipeline {
        pipeline,
        params: validated.params,
        uses_prev: validated.uses_prev,
        compile_ms: began.elapsed().as_secs_f64() * 1000.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn repo_shader_path(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates dir")
            .parent()
            .expect("repo root")
            .join("examples/shaders")
            .join(name)
    }

    #[test]
    fn syntax_and_type_errors_report_exact_file_line_and_col() {
        let bad = r#"struct Params {
    amount: f32,
}
@group(1) @binding(0) var<uniform> params: Params;

fn effect(uv: vec2<f32>) -> vec4<f32> {
    let c = sample_input(uv);
    return colr * params.amount;
}
"#;
        let err = compile_wgsl(ShaderKind::Filter, "shaders/wobble.wgsl", bad).unwrap_err();
        assert!(
            err.starts_with("shaders/wobble.wgsl:8:"),
            "expected file:line:col on line 8, got: {err}"
        );
        assert!(err.contains("colr"), "expected identifier in error: {err}");
    }

    #[test]
    fn params_reflection_packs_uniform_bytes_and_lists_valid_fields_on_error() {
        let src = r#"struct Params {
    amount: f32,
    count: u32,
    tint: vec4<f32>,
}
@group(1) @binding(0) var<uniform> params: Params;

fn effect(uv: vec2<f32>) -> vec4<f32> {
    let c = sample_input(uv);
    return mix(c, c * params.tint, params.amount + f32(params.count) * 0.0);
}
"#;
        let mut good_params = BTreeMap::new();
        good_params.insert("amount".into(), json!(0.5));
        good_params.insert("count".into(), json!(3));
        good_params.insert("tint".into(), json!("#ff8000"));
        let validated = validate_wgsl_with_params(
            ShaderKind::Filter,
            "sources[0].filters[0]",
            "tint.wgsl",
            src,
            &good_params,
        )
        .expect("valid shader and params");
        assert!(!validated.uses_prev);

        let layout = validated.params.expect("Params reflected");
        assert_eq!(layout.fields.len(), 3);
        let bytes = layout.pack(&good_params).unwrap();
        // Verify exact WGSL uniform offsets (amount @ 0, count @ 4, tint vec4 @ 16).
        let amount = f32::from_ne_bytes(bytes[0..4].try_into().unwrap());
        let count = u32::from_ne_bytes(bytes[4..8].try_into().unwrap());
        let tint_r = f32::from_ne_bytes(bytes[16..20].try_into().unwrap());
        let tint_g = f32::from_ne_bytes(bytes[20..24].try_into().unwrap());
        let tint_b = f32::from_ne_bytes(bytes[24..28].try_into().unwrap());
        let tint_a = f32::from_ne_bytes(bytes[28..32].try_into().unwrap());
        assert!((amount - 0.5).abs() < 1e-6);
        assert_eq!(count, 3);
        assert!((tint_r - 1.0).abs() < 1e-3);
        assert!((tint_g - (128.0 / 255.0)).abs() < 1e-3);
        assert!(tint_b.abs() < 1e-6);
        assert!((tint_a - 1.0).abs() < 1e-6);

        // Unknown param must list struct Params fields; wrong type must name expected type.
        let mut bad_params = BTreeMap::new();
        bad_params.insert("amnt".into(), json!(0.5));
        bad_params.insert("amount".into(), json!("not-a-number"));
        let issues = validate_wgsl_with_params(
            ShaderKind::Filter,
            "sources[0].filters[0]",
            "tint.wgsl",
            src,
            &bad_params,
        )
        .unwrap_err();
        let unknown = issues
            .iter()
            .find(|i| i.path == "sources[0].filters[0].params.amnt")
            .expect("unknown param issue");
        assert!(
            unknown.message.contains("amount (f32)")
                && unknown.message.contains("count (u32)")
                && unknown.message.contains("tint (vec4<f32>)"),
            "unknown param must list struct fields: {}",
            unknown.message
        );
        let wrong_type = issues
            .iter()
            .find(|i| i.path == "sources[0].filters[0].params.amount")
            .expect("wrong type issue");
        assert!(
            wrong_type.message.contains("expected f32"),
            "{}",
            wrong_type.message
        );
    }

    #[test]
    fn path_traversal_and_non_wgsl_paths_are_rejected() {
        for bad in [
            "../secret.wgsl",
            "shaders/../../etc/passwd.wgsl",
            "shaders\\..\\evil.wgsl",
            "/tmp/a/../b.wgsl",
            "shaders/foo.glsl",
            "shaders/null\0.wgsl",
            "",
        ] {
            assert!(
                validate_shader_path(bad).is_err(),
                "path {bad:?} must be rejected"
            );
        }
        assert!(validate_shader_path("examples/shaders/ripple.wgsl").is_ok());

        // Protocol setup validation also rejects traversal on both filters and transitions.
        let setup = Setup::from_toml(
            r##"
version = 1
name = "t"
canvas = { width = 1280, height = 720, fps = 30 }
sources = [{ id = "cam", kind = "test_pattern", filters = [{ kind = "shader", file = "../escape.wgsl" }] }]
transition = { kind = "shader", file = "a/../../b.wgsl", duration_ms = 300 }

[[scenes]]
id = "s"
items = [{ source = "cam", rect = { x = 0, y = 0, width = 1280, height = 720 } }]

[recording]
folder = "."
program = { encoder = { codec = "hevc", quality = 70 } }
"##,
        )
        .unwrap();
        let issues = setup.validate();
        assert!(
            issues
                .iter()
                .any(|i| i.path == "sources.cam.filters[0].file" && i.message.contains("..")),
            "{issues:?}"
        );
        assert!(
            issues
                .iter()
                .any(|i| i.path == "transition.file" && i.message.contains("..")),
            "{issues:?}"
        );
    }

    #[test]
    fn loop_guard_rewrites_infinite_loops_into_valid_bounded_naga_ir() {
        let infinite = r#"fn helper_spin() -> u32 {
    var n: u32 = 0u;
    loop {
        n = n + 1u;
    }
    return n;
}

fn effect(uv: vec2<f32>) -> vec4<f32> {
    var acc: u32 = 0u;
    loop {
        acc = acc + helper_spin();
    }
    let v = f32(acc) / 4096.0;
    return vec4<f32>(v, v, v, 1.0);
}
"#;
        let validated =
            compile_wgsl(ShaderKind::Filter, "infinite.wgsl", infinite).expect("valid guarded IR");
        assert_eq!(validated.loops_guarded, 2);
        // Verify every Statement::Loop body in the rewritten module starts with
        // our budget guard `If { accept: [Break] }`.
        let mut checked = 0usize;
        for (_, func) in validated.module.functions.iter() {
            for stmt in func.body.iter() {
                if let naga::Statement::Loop { body, .. } = stmt {
                    checked += 1;
                    assert!(
                        matches!(
                            body.get(1),
                            Some(naga::Statement::If { accept, .. })
                                if matches!(accept.first(), Some(naga::Statement::Break))
                        ),
                        "loop body must start with break guard: {body:?}"
                    );
                }
            }
        }
        assert_eq!(checked, 2);
    }

    #[test]
    fn all_four_example_wgsl_transitions_validate_reflect_and_compile() {
        let examples = [
            (
                "whip_smear.wgsl",
                false,
                true,
                &["angle", "strength", "samples", "chroma"][..],
            ),
            (
                "freeze_peel.wgsl",
                false,
                false,
                &["radius", "shadow", "angle", "sheen"][..],
            ),
            (
                "echo_zoom.wgsl",
                true,
                false,
                &["decay", "zoom", "twist", "boost"][..],
            ),
            (
                "ripple.wgsl",
                false,
                false,
                &["frequency", "amplitude", "center"][..],
            ),
        ];

        // Headless naga parse + validate + param reflection + prev detection.
        for (name, expect_prev, expect_loop, expected_fields) in examples {
            let path = repo_shader_path(name);
            let src = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let validated = compile_wgsl(ShaderKind::Transition, name, &src)
                .unwrap_or_else(|e| panic!("{name} failed naga validation: {e}"));
            assert_eq!(
                validated.uses_prev, expect_prev,
                "{name}: unexpected uses_prev"
            );
            assert_eq!(
                validated.loops_guarded > 0,
                expect_loop,
                "{name}: unexpected loops_guarded={}",
                validated.loops_guarded
            );
            let layout = validated.params.expect("example declares struct Params");
            let names: Vec<&str> = layout.fields.iter().map(|f| f.name.as_str()).collect();
            assert_eq!(names, expected_fields, "{name}: reflected fields mismatch");
        }

        // If a wgpu adapter is available on this host, compile all 4 into real
        // wgpu RenderPipelines AND execute the infinite-loop guard on GPU!
        let Ok(gpu) = Gpu::new() else {
            return;
        };
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let cache = ShaderCache::new(&gpu, format);
        for (name, ..) in examples {
            let path = repo_shader_path(name);
            let src = std::fs::read_to_string(&path).unwrap();
            let compiled = cache
                .compile_source_sync(&gpu, ShaderKind::Transition, name, &src)
                .unwrap_or_else(|e| panic!("{name} failed wgpu compile: {e}"));
            assert!(compiled.compile_ms >= 0.0);
        }

        // Execute a real invert filter and a guarded infinite-loop filter on GPU.
        let invert_src = r#"fn effect(uv: vec2<f32>) -> vec4<f32> {
    let c = sample_input(uv);
    return vec4<f32>(1.0 - c.r, 1.0 - c.g, 1.0 - c.b, 1.0);
}
"#;
        let invert = cache
            .compile_source_sync(&gpu, ShaderKind::Filter, "invert.wgsl", invert_src)
            .expect("invert compiles");
        let input =
            crate::filter::upload_image(&gpu, 4, 4, &[40, 100, 200, 255].repeat(16)).unwrap();
        let target = crate::scene::canvas_texture(&gpu, format, (4, 4)).unwrap();
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        cache.encode_filter(
            &gpu,
            &mut encoder,
            &invert,
            &input,
            &input,
            &target,
            ShaderGlobals {
                size: [4.0, 4.0],
                texel: [0.25, 0.25],
                time: 0.0,
                frame: 0,
                progress: 0.0,
            },
            &BTreeMap::new(),
        );
        let png = crate::render::read_png(&gpu, encoder, &target).expect("read invert png");
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(img.get_pixel(2, 2).0, [215, 155, 55, 255]);

        // Infinite loop shader must terminate cleanly at MAX_LOOP_ITERATIONS!
        let inf_src = r#"fn effect(uv: vec2<f32>) -> vec4<f32> {
    var n: u32 = 0u;
    loop {
        n = n + 1u;
    }
    let full = f32(n) / 4096.0;
    return vec4<f32>(full, 0.0, 1.0 - full, 1.0);
}
"#;
        let inf = cache
            .compile_source_sync(&gpu, ShaderKind::Filter, "infinite.wgsl", inf_src)
            .expect("guarded infinite loop compiles");
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        cache.encode_filter(
            &gpu,
            &mut encoder,
            &inf,
            &input,
            &input,
            &target,
            ShaderGlobals {
                size: [4.0, 4.0],
                texel: [0.25, 0.25],
                time: 0.0,
                frame: 0,
                progress: 0.0,
            },
            &BTreeMap::new(),
        );
        let png = crate::render::read_png(&gpu, encoder, &target).expect("guarded loop finished");
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        // Loop broke at exactly 4096 iterations -> full == 1.0 -> [255, 0, 0, 255].
        assert_eq!(img.get_pixel(2, 2).0, [255, 0, 0, 255]);
    }

    #[test]
    fn validate_setup_shaders_checks_files_and_params_for_plan() {
        let dir =
            std::env::temp_dir().join(format!("isocast-shader-plan-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let bad_filter = dir.join("bad_filter.wgsl");
        std::fs::write(
            &bad_filter,
            "struct Params {\n    gain: f32,\n}\n@group(1) @binding(0) var<uniform> params: Params;\nfn effect(uv: vec2<f32>) -> vec4<f32> {\n    return unknown_ident * params.gain;\n}\n",
        )
        .unwrap();
        let echo = repo_shader_path("echo_zoom.wgsl");

        let toml = format!(
            r##"
version = 1
name = "t"
canvas = {{ width = 1280, height = 720, fps = 30 }}
sources = [{{ id = "cam", kind = "test_pattern", filters = [{{ kind = "shader", file = {:?} }}] }}]
transition = {{ kind = "shader", file = {:?}, duration_ms = 400, params = {{ bogus_field = 1.0 }} }}

[[scenes]]
id = "s"
items = [{{ source = "cam", rect = {{ x = 0, y = 0, width = 1280, height = 720 }} }}]

[recording]
folder = "."
program = {{ encoder = {{ codec = "hevc", quality = 70 }} }}
"##,
            bad_filter.to_string_lossy(),
            echo.to_string_lossy(),
        );
        let setup = Setup::from_toml(&toml).unwrap();
        assert!(setup.validate().is_empty(), "{:?}", setup.validate());

        let issues = validate_setup_shaders(&setup);
        assert!(
            issues
                .iter()
                .any(|i| i.path == "sources.cam.filters[0].file"
                    && i.message.contains(":6:")
                    && i.message.contains("unknown_ident")),
            "expected line 6 error on bad_filter.wgsl, got: {issues:?}"
        );
        assert!(
            issues
                .iter()
                .any(|i| i.path == "transition.params.bogus_field"
                    && i.message.contains("decay (f32)")
                    && i.message.contains("zoom (f32)")),
            "expected unknown param listing Params fields, got: {issues:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scene_transition_covers_the_canvas_at_both_ends() {
        let Ok(gpu) = Gpu::new() else { return };
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let mut transitions = crate::transition::Transitions::new(&gpu, format);
        let size = (129, 73);
        let solid =
            |value| crate::filter::upload_image(&gpu, 1, 1, &[value, value, value, 255]).unwrap();
        let old = solid(64);
        let new = solid(224);
        let target = crate::scene::canvas_texture(&gpu, format, size).unwrap();
        let now = crate::Time::from_nanos(0);
        let mut errors = vec![];
        let mut check = |name, kind, progress, expected: u8| {
            transitions.draw_at(
                &gpu, &target, &old, &new, &kind, progress, None, size, now, now, true,
            );
            let encoder = gpu.device.create_command_encoder(&Default::default());
            let png = crate::render::read_png(&gpu, encoder, &target).unwrap();
            let image = image::load_from_memory(&png).unwrap().to_rgba8();
            if let Some((x, y, pixel)) = image
                .enumerate_pixels()
                .find(|(_, _, p)| p[0].abs_diff(expected) > 1)
            {
                errors.push(format!(
                    "{name} at {progress}: ({x},{y}) {pixel:?}, expected {expected}"
                ));
            }
        };
        for name in [
            "ripple.wgsl",
            "freeze_peel.wgsl",
            "whip_smear.wgsl",
            "echo_zoom.wgsl",
        ] {
            let kind = TransitionKind::Shader(isocast_protocol::ShaderTransition {
                file: repo_shader_path(name).to_string_lossy().into_owned(),
                params: BTreeMap::new(),
                easing: isocast_protocol::Easing::Linear,
                feedback: false,
            });
            check(name, kind.clone(), 0.0, 64);
            check(name, kind, 1.0, 224);
        }
        // Overshooting the canvas must never uncover black or the old scene.
        let easing = isocast_protocol::Easing::CubicBezier([0.33, -0.5, 0.67, 1.5]);
        for (progress, expected) in [(0.1, 64), (0.9, 224)] {
            check(
                "slide",
                TransitionKind::Slide(isocast_protocol::Slide {
                    easing,
                    ..Default::default()
                }),
                progress,
                expected,
            );
            for swipe_in in [true, false] {
                check(
                    "swipe",
                    TransitionKind::Swipe(isocast_protocol::Swipe {
                        swipe_in,
                        easing,
                        ..Default::default()
                    }),
                    progress,
                    expected,
                );
            }
        }
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }

    #[test]
    fn gpu_feedback_transition_initializes_prev_and_gracefully_falls_back_on_error() {
        let Ok(gpu) = Gpu::new() else {
            return;
        };
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let mut transitions = crate::transition::Transitions::new(&gpu, format);
        let red = crate::filter::upload_image(&gpu, 8, 8, &[255, 0, 0, 255].repeat(64)).unwrap();
        let blue = crate::filter::upload_image(&gpu, 8, 8, &[0, 0, 255, 255].repeat(64)).unwrap();
        let target = crate::scene::canvas_texture(&gpu, format, (8, 8)).unwrap();

        // 1. Run echo_zoom.wgsl (uses `prev` automatically even when feedback = false!).
        let echo_kind = TransitionKind::Shader(isocast_protocol::ShaderTransition {
            file: repo_shader_path("echo_zoom.wgsl")
                .to_string_lossy()
                .into_owned(),
            params: BTreeMap::new(),
            easing: isocast_protocol::Easing::Linear,
            feedback: false,
        });
        let began = crate::Time::from_nanos(0);
        // Frame 0: prev initialized to `before` (red), progress = 0.25 -> non-black blend.
        let sub0 = transitions.draw_at(
            &gpu,
            &target,
            &red,
            &blue,
            &echo_kind,
            0.25,
            None,
            (8, 8),
            began,
            began,
            true,
        );
        let _ = gpu.device.poll(wgpu::PollType::Wait {
            submission_index: Some(sub0),
            timeout: None,
        });
        // Frame 1: prev now holds frame 0's output; progress = 0.5 -> still valid blended output.
        let _ = transitions.draw_at(
            &gpu,
            &target,
            &red,
            &blue,
            &echo_kind,
            0.5,
            None,
            (8, 8),
            began,
            crate::Time::from_nanos(16_666_667),
            true,
        );
        let encoder = gpu.device.create_command_encoder(&Default::default());
        let png = crate::render::read_png(&gpu, encoder, &target).expect("read echo_zoom frame");
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        assert!(
            transitions.has_feedback(),
            "echo_zoom reads prev so feedback textures must be allocated"
        );
        let px = img.get_pixel(4, 4).0;
        assert!(
            px[0] > 0 && px[2] > 0 && px[3] == 255,
            "echo_zoom mid-transition should blend red echo and blue incoming, got {px:?}"
        );
        transitions.clear_feedback();
        assert!(!transitions.has_feedback());

        // Non-feedback shader (ripple.wgsl) must allocate zero feedback textures.
        let ripple_kind = TransitionKind::Shader(isocast_protocol::ShaderTransition {
            file: repo_shader_path("ripple.wgsl")
                .to_string_lossy()
                .into_owned(),
            params: BTreeMap::new(),
            easing: isocast_protocol::Easing::Linear,
            feedback: false,
        });
        let _ = transitions.draw_at(
            &gpu,
            &target,
            &red,
            &blue,
            &ripple_kind,
            0.5,
            None,
            (8, 8),
            began,
            began,
            true,
        );
        assert!(
            !transitions.has_feedback(),
            "ripple.wgsl does not read prev and feedback=false, so 0 feedback VRAM should allocate"
        );

        // 2. Missing/invalid shader degrades gracefully to crossfade without panicking.
        let missing = TransitionKind::Shader(isocast_protocol::ShaderTransition {
            file: "/nonexistent/missing_transition.wgsl".into(),
            params: BTreeMap::new(),
            easing: isocast_protocol::Easing::Linear,
            feedback: false,
        });
        let _ = transitions.draw_at(
            &gpu,
            &target,
            &red,
            &blue,
            &missing,
            0.5,
            None,
            (8, 8),
            began,
            began,
            true,
        );
        let encoder = gpu.device.create_command_encoder(&Default::default());
        let png = crate::render::read_png(&gpu, encoder, &target).expect("fallback fade");
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        let px = img.get_pixel(4, 4).0;
        assert!(
            (120..=135).contains(&px[0]) && (120..=135).contains(&px[2]) && px[3] == 255,
            "failed shader transition must degrade to 50% fade, got {px:?}"
        );
    }

    #[test]
    fn nested_infinite_loops_share_single_invocation_budget() {
        let nested = r#"fn effect(uv: vec2<f32>) -> vec4<f32> {
    var inner_count: u32 = 0u;
    loop {
        loop {
            inner_count = inner_count + 1u;
        }
    }
    let frac = f32(inner_count) / 4096.0;
    return vec4<f32>(frac, 0.0, 1.0 - frac, 1.0);
}
"#;
        let validated =
            compile_wgsl(ShaderKind::Filter, "nested_infinite.wgsl", nested).expect("valid IR");
        assert_eq!(validated.loops_guarded, 2);

        // If a GPU is available, verify execution terminates at 4096 TOTAL
        // iterations (1 outer + 4095 inner), NOT 4096 * 4096 = 16M!
        let Ok(gpu) = Gpu::new() else {
            return;
        };
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let cache = ShaderCache::new(&gpu, format);
        let compiled = cache
            .compile_source_sync(&gpu, ShaderKind::Filter, "nested_infinite.wgsl", nested)
            .expect("nested guarded loop compiles");
        let input = crate::filter::upload_image(&gpu, 4, 4, &[10, 20, 30, 255].repeat(16)).unwrap();
        let target = crate::scene::canvas_texture(&gpu, format, (4, 4)).unwrap();
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        cache.encode_filter(
            &gpu,
            &mut encoder,
            &compiled,
            &input,
            &input,
            &target,
            ShaderGlobals {
                size: [4.0, 4.0],
                texel: [0.25, 0.25],
                time: 0.0,
                frame: 0,
                progress: 0.0,
            },
            &BTreeMap::new(),
        );
        let png = crate::render::read_png(&gpu, encoder, &target).expect("nested loop finished");
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        // 4095 / 4096 = 0.99975 -> red == 255, blue == 0.
        let px = img.get_pixel(2, 2).0;
        assert_eq!(
            px,
            [255, 0, 0, 255],
            "expected bounded nested loop output, got {px:?}"
        );
    }

    #[test]
    fn oversized_non_utf8_and_hostile_wgsl_rejected_without_panicking() {
        let dir = std::env::temp_dir().join(format!(
            "isocast-shader-hostile-test-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);

        // Oversized file (> MAX_SHADER_BYTES) must be rejected before reading.
        let huge = dir.join("huge.wgsl");
        let huge_bytes = vec![b' '; (MAX_SHADER_BYTES + 16) as usize];
        std::fs::write(&huge, &huge_bytes).unwrap();
        let err = read_shader_file(&huge.to_string_lossy()).unwrap_err();
        assert!(
            err.contains("exceeds maximum size"),
            "expected size limit error, got: {err}"
        );

        // Non-UTF-8 file must be rejected cleanly.
        let bad_utf8 = dir.join("bad_utf8.wgsl");
        std::fs::write(&bad_utf8, [0xffu8, 0xfe, 0x00, 0x80]).unwrap();
        let err = read_shader_file(&bad_utf8.to_string_lossy()).unwrap_err();
        assert!(err.contains("UTF-8"), "expected UTF-8 error, got: {err}");

        // Directory masquerading with `.wgsl` suffix must be rejected as non-regular file.
        let dir_wgsl = dir.join("folder.wgsl");
        std::fs::create_dir_all(&dir_wgsl).unwrap();
        let err = read_shader_file(&dir_wgsl.to_string_lossy()).unwrap_err();
        assert!(
            err.contains("regular file"),
            "expected regular-file error, got: {err}"
        );

        // Windows traversal, drive-relative traversal, UNC, and device paths rejected.
        for bad in [
            r#"a\..\b.wgsl"#,
            r#"C:..\evil.wgsl"#,
            r#"\\server\share\a.wgsl"#,
            r#"\\?\UNC\server\share\a.wgsl"#,
            r#"\\.\CON.wgsl"#,
        ] {
            assert!(
                validate_shader_path(bad).is_err(),
                "path {bad:?} must be rejected"
            );
        }

        // Hostile WGSL inputs must return Err cleanly and never panic.
        for (name, src) in [
            ("empty.wgsl", ""),
            ("garbage.wgsl", "@@@ {{{ invalid wgsl !!! ###"),
            (
                "no_return_inf.wgsl",
                "fn effect(uv: vec2<f32>) -> vec4<f32> { loop {} }",
            ),
            (
                "dup_entry.wgsl",
                "fn _isocast_fs() -> vec4<f32> { return vec4<f32>(0.0); } fn effect(uv: vec2<f32>) -> vec4<f32> { return vec4<f32>(0.0); }",
            ),
            (
                "extra_binding.wgsl",
                "@group(2) @binding(0) var<storage, read> buf: array<f32>; fn effect(uv: vec2<f32>) -> vec4<f32> { return vec4<f32>(buf[0], 0.0, 0.0, 1.0); }",
            ),
            (
                "unbound_params.wgsl",
                "struct Params { a: f32 } fn effect(uv: vec2<f32>) -> vec4<f32> { return vec4<f32>(0.0); }",
            ),
            (
                "bad_param_type.wgsl",
                "struct Params { m: mat4x4<f32> } @group(1) @binding(0) var<uniform> params: Params; fn effect(uv: vec2<f32>) -> vec4<f32> { return params.m[0]; }",
            ),
        ] {
            assert!(
                compile_wgsl(ShaderKind::Filter, name, src).is_err(),
                "hostile shader {name} must return Err"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validation_cache_hits_on_unchanged_file_invalidates_on_change_and_caps_at_64() {
        let dir = std::env::temp_dir().join(format!(
            "isocast-shader-valcache-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let shader = dir.join("cached.wgsl");
        std::fs::write(
            &shader,
            "struct Params {\n    gain: f32,\n}\n@group(1) @binding(0) var<uniform> params: Params;\nfn effect(uv: vec2<f32>) -> vec4<f32> {\n    return sample_input(uv) * params.gain;\n}\n",
        )
        .unwrap();

        let make_setup = |file: &Path, param_key: &str| {
            let escaped = file.to_string_lossy().replace('\\', "\\\\");
            Setup::from_toml(&format!(
                r##"
version = 1
name = "t"
canvas = {{ width = 640, height = 360, fps = 30 }}
sources = [
  {{ id = "cam", kind = "test_pattern", filters = [
    {{ kind = "shader", file = "{escaped}", params = {{ {param_key} = 1.0 }} }}
  ] }}
]

[[scenes]]
id = "s"
items = [{{ source = "cam", rect = {{ x = 0, y = 0, width = 640, height = 360 }} }}]

[recording]
folder = "."
program = {{ encoder = {{ codec = "hevc", quality = 70 }} }}
"##
            ))
            .unwrap()
        };

        let setup_ok = make_setup(&shader, "gain");
        assert!(validate_setup_shaders(&setup_ok).is_empty());

        let stamp1 = file_stamp_for_path(&shader).expect("stamp exists");
        let hits_after_first = {
            let cache = lock_unpoisoned(&VALIDATION_CACHE);
            cache
                .entries
                .get(&ValidationCacheKey {
                    path: shader.clone(),
                    kind: ShaderKind::Filter,
                    stamp: stamp1,
                })
                .expect("cached after first call")
                .hits
        };
        assert_eq!(hits_after_first, 0);

        // Second call with unchanged file must hit cache and return identical result.
        assert!(validate_setup_shaders(&setup_ok).is_empty());
        let hits_after_second = {
            let cache = lock_unpoisoned(&VALIDATION_CACHE);
            cache
                .entries
                .get(&ValidationCacheKey {
                    path: shader.clone(),
                    kind: ShaderKind::Filter,
                    stamp: stamp1,
                })
                .expect("still cached")
                .hits
        };
        assert_eq!(hits_after_second, 1);

        // Different params against the same cached file still validate accurately.
        let setup_bad_param = make_setup(&shader, "missing_field");
        let param_issues = validate_setup_shaders(&setup_bad_param);
        assert_eq!(param_issues.len(), 1);
        assert!(param_issues[0].message.contains("missing_field"));

        // Modifying the file (length + content change) invalidates the cache entry.
        std::fs::write(
            &shader,
            "fn effect(uv: vec2<f32>) -> vec4<f32> {\n    return broken_ident_after_edit;\n}\n",
        )
        .unwrap();
        let issues_after_edit = validate_setup_shaders(&setup_ok);
        assert!(
            issues_after_edit
                .iter()
                .any(|i| i.message.contains("broken_ident_after_edit")),
            "expected cache invalidation after edit, got: {issues_after_edit:?}"
        );

        // Cache stays strictly capped at VALIDATION_CACHE_MAX_ENTRIES (64).
        for i in 0..70usize {
            let p = dir.join(format!("cap_{i}.wgsl"));
            std::fs::write(
                &p,
                format!(
                    "// shader {i}\nfn effect(uv: vec2<f32>) -> vec4<f32> {{ return sample_input(uv); }}\n"
                ),
            )
            .unwrap();
            let s = validate_shader_file_cached(ShaderKind::Filter, &p.to_string_lossy());
            assert!(s.is_ok(), "shader {i} failed: {s:?}");
        }
        let len = lock_unpoisoned(&VALIDATION_CACHE).entries.len();
        assert!(
            len <= VALIDATION_CACHE_MAX_ENTRIES,
            "validation cache grew to {len} > {VALIDATION_CACHE_MAX_ENTRIES}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shader_cache_eviction_and_failed_transition_drop_unused_entries() {
        let Ok(gpu) = Gpu::new() else {
            return;
        };
        let cache = ShaderCache::new(&gpu, wgpu::TextureFormat::Rgba8Unorm);

        let dir =
            std::env::temp_dir().join(format!("isocast-shader-evict-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let good_path = dir.join("good.wgsl");
        std::fs::write(
            &good_path,
            "fn effect(uv: vec2<f32>) -> vec4<f32> { return sample_input(uv); }\n",
        )
        .unwrap();
        let bad_path = dir.join("bad.wgsl");
        std::fs::write(
            &bad_path,
            "fn effect(uv: vec2<f32>) -> vec4<f32> { return no_such_ident; }\n",
        )
        .unwrap();

        let good_str = good_path.to_string_lossy().to_string();
        let bad_str = bad_path.to_string_lossy().to_string();

        // Prewarm a valid shader asynchronously (twice in a row to exercise
        // bounded-worker deduplication) and wait for the worker to complete.
        cache.prewarm(&gpu, ShaderKind::Filter, &good_str);
        cache.prewarm(&gpu, ShaderKind::Filter, &good_str);
        let deadline = Instant::now() + Duration::from_secs(5);
        while cache
            .get_or_compile(&gpu, ShaderKind::Filter, &good_str, false)
            .is_none()
        {
            assert!(
                Instant::now() < deadline,
                "bounded shader compile worker did not finish in time"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            cache
                .get_or_compile(&gpu, ShaderKind::Filter, &bad_str, true)
                .is_none()
        );
        assert_eq!(lock_unpoisoned(&cache.entries).len(), 2);

        // Simulate a Compiling entry transitioning to Failed on worker spawn failure.
        let stuck_key = (ShaderKind::Filter, "spawn_fail.wgsl".to_string());
        lock_unpoisoned(&cache.entries).insert(
            stuck_key.clone(),
            CacheEntry {
                stamp: None,
                checked_at: Instant::now(),
                state: EntryState::Compiling { previous: None },
            },
        );
        cache.mark_compile_failed(&stuck_key, None, "spawn failed".into(), None);
        match &lock_unpoisoned(&cache.entries)[&stuck_key].state {
            EntryState::Failed {
                message,
                warned,
                previous,
            } => {
                assert_eq!(message, "spawn failed");
                assert!(!warned);
                assert!(previous.is_none());
            }
            _ => panic!("expected Compiling entry to transition to Failed"),
        }

        // Evict everything except `good_str`: both `bad_str` and `spawn_fail.wgsl` drop.
        cache.retain(|_, file| file == good_str);
        {
            let map = lock_unpoisoned(&cache.entries);
            assert_eq!(map.len(), 1);
            assert!(map.contains_key(&(ShaderKind::Filter, good_str.clone())));
            assert!(!map.contains_key(&(ShaderKind::Filter, bad_str)));
            assert!(!map.contains_key(&stuck_key));
        }

        // Dropping all files leaves the cache completely empty.
        cache.retain(|_, _| false);
        assert!(lock_unpoisoned(&cache.entries).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_oversized_params_duplicate_bindings_overrides_and_dos_shaders() {
        let mut dag = String::from("fn f0(x: f32) -> f32 { return x + 1.0; }\n");
        for i in 1..=20 {
            dag.push_str(&format!(
                "fn f{i}(x: f32) -> f32 {{ return f{p}(x) + f{p}(x); }}\n",
                p = i - 1
            ));
        }
        dag.push_str("fn effect(uv: vec2<f32>) -> vec4<f32> { return vec4<f32>(f20(uv.x)); }\n");

        let cases: &[(&str, &str)] = &[
            (
                "params_128k.wgsl",
                "struct Params { @size(131072u) a: f32 }\n@group(1) @binding(0) var<uniform> params: Params;\nfn effect(uv: vec2<f32>) -> vec4<f32> { return vec4<f32>(0.0); }",
            ),
            (
                "params_align_2g.wgsl",
                "struct Params { @align(2147483648u) a: f32 }\n@group(1) @binding(0) var<uniform> params: Params;\nfn effect(uv: vec2<f32>) -> vec4<f32> { return vec4<f32>(0.0); }",
            ),
            (
                "params_overflow.wgsl",
                "struct Params { @size(2000000000u) a: f32, @size(3000000000u) b: f32 }\n@group(1) @binding(0) var<uniform> params: Params;\nfn effect(uv: vec2<f32>) -> vec4<f32> { return vec4<f32>(0.0); }",
            ),
            (
                "dup_g1_b0.wgsl",
                "struct Bad { m: mat4x4<f32> }\nstruct Ok { a: f32 }\n@group(1) @binding(0) var<uniform> bad: Bad;\n@group(1) @binding(0) var<uniform> ok: Ok;\nfn effect(uv: vec2<f32>) -> vec4<f32> { return bad.m[0]; }",
            ),
            (
                "dup_g0_b0.wgsl",
                "struct Big { a: vec4<f32>, b: vec4<f32>, c: vec4<f32> }\n@group(0) @binding(0) var<uniform> big: Big;\nfn effect(uv: vec2<f32>) -> vec4<f32> { return big.a; }",
            ),
            (
                "extra_g0_b4.wgsl",
                "@group(0) @binding(4) var extra: texture_2d<f32>;\nfn effect(uv: vec2<f32>) -> vec4<f32> { return vec4<f32>(0.0); }",
            ),
            (
                "alias_g0_b3.wgsl",
                "@group(0) @binding(3) var alias_prev: texture_2d<f32>;\nfn effect(uv: vec2<f32>) -> vec4<f32> { return textureSampleLevel(alias_prev, input_sampler, uv, 0.0); }",
            ),
            (
                "workgroup.wgsl",
                "var<workgroup> wg: u32;\nfn effect(uv: vec2<f32>) -> vec4<f32> { return vec4<f32>(0.0); }",
            ),
            (
                "override.wgsl",
                "override k: f32;\nfn effect(uv: vec2<f32>) -> vec4<f32> { return vec4<f32>(k); }",
            ),
            (
                "extra_entry.wgsl",
                "@fragment fn extra_fs() -> @location(0) vec4<f32> { return vec4<f32>(0.0); }\nfn effect(uv: vec2<f32>) -> vec4<f32> { return vec4<f32>(0.0); }",
            ),
            (
                "huge_private.wgsl",
                "var<private> buf: array<vec4<f32>, 2048>;\nfn effect(uv: vec2<f32>) -> vec4<f32> { return buf[0]; }",
            ),
            (
                "huge_local.wgsl",
                "fn effect(uv: vec2<f32>) -> vec4<f32> { var buf: array<vec4<f32>, 2048>; return buf[0]; }",
            ),
            (
                "huge_const.wgsl",
                "const BUF: array<vec4<f32>, 2048> = array<vec4<f32>, 2048>();\nfn effect(uv: vec2<f32>) -> vec4<f32> { return BUF[0]; }",
            ),
            ("call_dag.wgsl", &dag),
        ];
        for (name, src) in cases {
            assert!(
                compile_wgsl(ShaderKind::Filter, name, src).is_err(),
                "{name} must be rejected"
            );
        }

        // Validating a huge forged layout must not allocate `byte_size`, and
        // `pack` must refuse sizes over `MAX_PARAMS_BYTES`.
        let forged = ParamsLayout {
            fields: vec![ParamField {
                name: "a".into(),
                ty: ParamType::F32,
                offset: 0,
                size: 4,
            }],
            byte_size: u32::MAX,
        };
        let mut map = BTreeMap::new();
        map.insert("a".into(), json!(1.0));
        assert!(forged.validate(&map).is_ok());
        assert!(forged.pack(&map).is_err());

        // Heavy loop body compiles with a weighted budget step > 1.
        let mut heavy = String::from(
            "fn effect(uv: vec2<f32>) -> vec4<f32> {\n var acc = vec4<f32>(0.0);\n for (var i = 0u; i < 2u; i = i + 1u) {\n",
        );
        for _ in 0..16 {
            heavy.push_str("  acc = acc + sample_input(uv);\n");
        }
        heavy.push_str(" }\n return acc;\n}\n");
        let validated = compile_wgsl(ShaderKind::Filter, "heavy.wgsl", &heavy).expect("valid");
        assert_eq!(validated.loops_guarded, 1);
        let effect = validated
            .module
            .functions
            .iter()
            .find(|(_, f)| f.name.as_deref() == Some("effect"))
            .map(|(_, f)| f)
            .expect("effect fn");
        let has_weighted_step = effect.expressions.iter().any(|(_, expr)| {
            matches!(expr, naga::Expression::Literal(naga::Literal::U32(v)) if *v >= 4 && *v < MAX_LOOP_ITERATIONS)
        });
        assert!(has_weighted_step, "expected loop budget step > 1");
    }

    #[test]
    fn deferred_entry_retries_after_backoff_and_worker_guard_clears_active() {
        let now = Instant::now();
        let mut entry = CacheEntry {
            stamp: None,
            checked_at: now,
            state: EntryState::Deferred {
                retry_at: now + QUEUE_FULL_BACKOFF,
                previous: None,
            },
        };
        assert!(matches!(
            read_entry(&mut entry, now),
            EntryAction::Return(None, None)
        ));
        assert!(matches!(
            read_entry(&mut entry, now + QUEUE_FULL_BACKOFF),
            EntryAction::Retry(None, None)
        ));
        assert!(matches!(entry.state, EntryState::Compiling { .. }));

        let entries = Arc::new(Mutex::new(HashMap::new()));
        let pending: PendingCompiles = Arc::new(Mutex::new(HashMap::new()));
        let key = (ShaderKind::Filter, "active.wgsl".to_string());
        lock_unpoisoned(&entries).insert(key.clone(), entry);
        lock_unpoisoned(&pending).insert(key.clone(), None);
        let (_tx, rx) = mpsc::sync_channel::<CompileJob>(1);
        drop(WorkerGuard {
            rx,
            active: Some((key.clone(), None, None)),
            entries: entries.clone(),
            pending: pending.clone(),
        });
        assert!(lock_unpoisoned(&pending).is_empty());
        assert!(matches!(
            lock_unpoisoned(&entries)[&key].state,
            EntryState::Failed { warned: false, .. }
        ));
    }
}
