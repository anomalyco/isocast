// Velocity-aware directional blur whip-pan transition (Isocast Shader ABI 1).
// Translates the outgoing scene out and the incoming scene in along `angle`,
// smearing along the motion axis proportional to instantaneous velocity.

struct Params {
    angle: f32,    // radians (0 = horizontal right-to-left whip)
    strength: f32, // blur smear span at peak velocity (default 0.14)
    samples: u32,  // directional taps (default 12, clamped 4..=24)
    chroma: f32,   // subtle RGB channel split at peak velocity (default 0.006)
}
@group(1) @binding(0) var<uniform> params: Params;

fn sample_pan(uv: vec2<f32>, p: f32, dir: vec2<f32>) -> vec4<f32> {
    // Outgoing scene exits along +dir; incoming scene enters from -dir.
    let uv_before = uv + dir * p;
    let uv_after = uv + dir * (p - 1.0);
    let in_before = all(uv_before >= vec2<f32>(0.0)) && all(uv_before <= vec2<f32>(1.0));
    let in_after = all(uv_after >= vec2<f32>(0.0)) && all(uv_after <= vec2<f32>(1.0));
    if (in_after) {
        return sample_after(clamp(uv_after, vec2<f32>(0.0), vec2<f32>(1.0)));
    }
    if (in_before) {
        return sample_before(clamp(uv_before, vec2<f32>(0.0), vec2<f32>(1.0)));
    }
    return mix(sample_before(uv), sample_after(uv), p);
}

fn transition(uv: vec2<f32>) -> vec4<f32> {
    let p = clamp(globals.progress, 0.0, 1.0);
    let strength = select(params.strength, 0.14, params.strength <= 0.0);
    let raw_samples = select(params.samples, 12u, params.samples == 0u);
    let taps = clamp(raw_samples, 4u, 24u);
    let chroma = select(params.chroma, 0.006, params.chroma <= 0.0);

    let dir = vec2<f32>(cos(params.angle), sin(params.angle));
    // Bell-shaped instantaneous speed: zero at start/end, peak at p = 0.5.
    let s = sin(p * 3.14159265);
    let velocity = s * s;
    let span = dir * (velocity * strength);

    var accum = vec4<f32>(0.0);
    var weight_sum = 0.0;
    let n = f32(taps);
    for (var i: u32 = 0u; i < taps; i = i + 1u) {
        let t = (f32(i) + 0.5) / n - 0.5;
        // Triangular tent weight keeps the smear smooth without ringing.
        let w = 1.0 - abs(t) * 1.4;
        let sample_uv = uv + span * t;
        accum = accum + sample_pan(sample_uv, p, dir) * w;
        weight_sum = weight_sum + w;
    }
    var color = accum / max(weight_sum, 0.0001);

    // Subtle velocity-scaled chromatic fringe along the whip axis.
    let shift = dir * (velocity * chroma);
    let r = sample_pan(uv + shift, p, dir).r;
    let b = sample_pan(uv - shift, p, dir).b;
    color = vec4<f32>(mix(color.r, r, 0.35), color.g, mix(color.b, b, 0.35), color.a);
    return color;
}