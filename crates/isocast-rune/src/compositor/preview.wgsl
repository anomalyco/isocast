// Rune supplies clip_alpha_stops via CLIP_WGSL.
struct Placement {
    rect: vec4f,
    viewport: vec4f,
    clip: vec4f,
    fade: vec4u,
    stops: vec2f,
    opacity: f32,
    srgb_blend: f32,
}

@group(0) @binding(0) var<uniform> slot: Placement;
@group(0) @binding(1) var picture: texture_2d<f32>;
@group(0) @binding(2) var bilinear: sampler;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let uv = vec2f(f32(i & 1u), f32(i >> 1u));
    let px = slot.rect.xy - slot.viewport.xy + uv * slot.rect.zw;
    let ndc = px / slot.viewport.zw * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
    return vec4f(ndc, 0.0, 1.0);
}

@fragment
fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    // Window coordinates keep a clipped or isolated monitor's UVs intact.
    let px = pos.xy + slot.viewport.xy;
    let uv = (px - slot.rect.xy) / slot.rect.zw;
    var rgb = textureSample(picture, bilinear, uv).rgb;
    // The engine composites over opaque black and stores sRGB bytes in
    // Rgba8Unorm. Only a linear-blending pass needs the inverse transfer.
    if slot.srgb_blend == 0.0 {
        rgb = select(rgb / 12.92, pow((rgb + 0.055) / 1.055, vec3f(2.4)), rgb > vec3f(0.04045));
    }
    let alpha = slot.opacity * clip_alpha_stops(px, slot.clip, slot.fade, slot.stops);
    return vec4f(rgb * alpha, alpha);
}
