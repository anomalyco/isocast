// Temporal feedback ghost-zoom transition (Isocast Shader ABI 1).
// Uses `sample_prev(uv)` (initialized to `before` on frame 0) to accumulate a
// zooming, softly twisting ghost trail that resolves cleanly into `after`.

struct Params {
    decay: f32, // temporal feedback persistence (default 0.76, clamped 0..0.95)
    zoom: f32,  // per-frame zoom pull on the echo trail (default 0.045)
    twist: f32, // subtle per-frame rotation in radians (default 0.035)
    boost: f32, // mid-transition glow boost (default 0.18)
}
@group(1) @binding(0) var<uniform> params: Params;

fn rotate2d(v: vec2<f32>, a: f32) -> vec2<f32> {
    let c = cos(a);
    let s = sin(a);
    return vec2<f32>(v.x * c - v.y * s, v.x * s + v.y * c);
}

fn transition(uv: vec2<f32>) -> vec4<f32> {
    let p = clamp(globals.progress, 0.0, 1.0);
    let decay = clamp(select(params.decay, 0.76, params.decay <= 0.0), 0.0, 0.95);
    let zoom = select(params.zoom, 0.045, params.zoom <= 0.0);
    let twist = select(params.twist, 0.035, params.twist == 0.0);
    let boost = select(params.boost, 0.18, params.boost <= 0.0);

    let center = vec2<f32>(0.5, 0.5);
    let bell = sin(p * 3.14159265);

    // Sample the previous composited frame slightly zoomed + twisted inward.
    let echo_delta = rotate2d((uv - center) * (1.0 - zoom * (0.4 + 0.6 * bell)), twist * bell);
    let echo_uv = clamp(center + echo_delta, vec2<f32>(0.0), vec2<f32>(1.0));
    let echo = sample_prev(echo_uv);

    // Zoom out of `before` and pull into `after`.
    let before_uv = clamp(center + (uv - center) * (1.0 - 0.18 * p), vec2<f32>(0.0), vec2<f32>(1.0));
    let after_uv = clamp(center + (uv - center) * (1.0 + 0.14 * (1.0 - p)), vec2<f32>(0.0), vec2<f32>(1.0));
    let live = mix(sample_before(before_uv), sample_after(after_uv), smoothstep(0.15, 0.85, p));

    // Fade feedback persistence smoothly to zero at the end so p == 1.0 lands on pure `after`.
    let trail_weight = decay * bell * (1.0 - smoothstep(0.82, 1.0, p));
    let mixed = mix(live, echo * (1.0 + boost * bell), trail_weight);
    return mix(mixed, sample_after(uv), smoothstep(0.92, 1.0, p));
}