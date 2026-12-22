// Smooth radial refraction/wave wipe transition (Isocast Shader ABI 1).
// Expands a circular water-like wavefront from `center`, refracting both scenes
// along the radial normal with a subtle caustic highlight on the wave crest.

struct Params {
    frequency: f32,    // spatial wave frequency (default 28.0)
    amplitude: f32,    // UV refraction amplitude (default 0.035)
    center: vec2<f32>, // ripple origin in UV space (default 0.5, 0.5)
}
@group(1) @binding(0) var<uniform> params: Params;

fn transition(uv: vec2<f32>) -> vec4<f32> {
    let p = clamp(globals.progress, 0.0, 1.0);
    let freq = select(params.frequency, 28.0, params.frequency <= 0.0);
    let amp = select(params.amplitude, 0.035, params.amplitude <= 0.0);
    let use_default_center = params.center.x == 0.0 && params.center.y == 0.0;
    let center = select(params.center, vec2<f32>(0.5, 0.5), use_default_center);

    // Aspect-corrected radial distance so the ripple stays circular on 16:9 canvases.
    let aspect = globals.size.x / max(globals.size.y, 1.0);
    let delta = uv - center;
    let aspect_delta = vec2<f32>(delta.x * aspect, delta.y);
    let dist = length(aspect_delta);
    let dir = select(vec2<f32>(0.0), delta / max(length(delta), 0.0001), dist > 0.0001);

    let max_radius = length(vec2<f32>(max(center.x, 1.0 - center.x) * aspect, max(center.y, 1.0 - center.y))) + 0.25;
    // Start the entire soft edge outside the image, including its centre.
    let front = mix(-0.08, max_radius, p);
    let band = dist - front;

    // Envelope concentrates refraction near the expanding crest and vanishes at p = 0 and p = 1.
    let envelope = exp(-band * band * 26.0) * sin(p * 3.14159265);
    let wave = sin(band * freq - p * 12.0) * envelope;
    let offset = dir * (wave * amp);

    let a = sample_before(clamp(uv + offset, vec2<f32>(0.0), vec2<f32>(1.0)));
    let b = sample_after(clamp(uv - offset * 0.75, vec2<f32>(0.0), vec2<f32>(1.0)));

    let reveal = 1.0 - smoothstep(-0.08, 0.08, band);
    var color = mix(a, b, reveal);

    // Subtle specular caustic glint along the leading wave crest.
    let caustic = max(wave, 0.0) * 0.18 * color.a;
    color = vec4<f32>(color.rgb + vec3<f32>(caustic), color.a);
    return color;
}
