// Curling/peeling page-turn wipe (Isocast Shader ABI 1).
// Designed to pair with `freeze_before = true` so the outgoing scene freezes
// as a physical sheet that curls away while the incoming scene plays live
// underneath.

struct Params {
    radius: f32, // curl cylinder radius in UV space (default 0.16)
    shadow: f32, // cast shadow intensity onto `after` (default 0.55)
    angle: f32,  // peel axis angle in radians (default 0.25)
    sheen: f32,  // highlight sheen on curled sheet back (default 0.28)
}
@group(1) @binding(0) var<uniform> params: Params;

fn transition(uv: vec2<f32>) -> vec4<f32> {
    let pi = 3.14159265;
    let p = clamp(globals.progress, 0.0, 1.0);
    let radius = select(params.radius, 0.16, params.radius <= 0.0);
    let shadow_strength = select(params.shadow, 0.55, params.shadow <= 0.0);
    let angle = select(params.angle, 0.25, params.angle == 0.0);
    let sheen = select(params.sheen, 0.28, params.sheen <= 0.0);

    let dir = normalize(vec2<f32>(cos(angle), sin(angle)));
    let min_proj = min(dir.x, 0.0) + min(dir.y, 0.0);
    let max_proj = max(dir.x, 0.0) + max(dir.y, 0.0);
    let proj = dot(uv, dir);

    // Include the crease on the first frame and the full cast shadow on the last.
    let line = mix(max_proj + radius * 0.6, min_proj - radius * 2.35, p);
    let dist = proj - line;

    let live_after = sample_after(uv);

    // Region already uncovered behind the peel line: live `after` with soft shadow.
    if (dist > radius) {
        let shadow_t = clamp(1.0 - (dist - radius) / (radius * 1.35), 0.0, 1.0);
        let darken = 1.0 - shadow_t * shadow_t * shadow_strength;
        return vec4<f32>(live_after.rgb * darken, live_after.a);
    }

    // Region inside the cylindrical curl strip [0, radius].
    if (dist >= 0.0) {
        let theta = asin(clamp(dist / radius, 0.0, 1.0));
        // Backface of the curled sheet (arc length pi - theta around cylinder).
        let back_arc = (pi - theta) * radius;
        let back_uv = uv + dir * (back_arc - dist);
        let front_arc = theta * radius;
        let front_uv = uv + dir * (front_arc - dist);

        let inside_back = all(back_uv >= vec2<f32>(0.0)) && all(back_uv <= vec2<f32>(1.0));
        if (inside_back) {
            let curled = sample_before(clamp(back_uv, vec2<f32>(0.0), vec2<f32>(1.0)));
            let s_theta = max(sin(theta), 0.0);
            let light = s_theta * sqrt(s_theta);
            let shade = 0.62 + 0.38 * cos(theta);
            let rgb = curled.rgb * shade + vec3<f32>(light * sheen * curled.a);
            return vec4<f32>(rgb, curled.a);
        }

        let inside_front = all(front_uv >= vec2<f32>(0.0)) && all(front_uv <= vec2<f32>(1.0));
        if (inside_front) {
            let front = sample_before(clamp(front_uv, vec2<f32>(0.0), vec2<f32>(1.0)));
            let shade = 0.78 + 0.22 * cos(theta);
            return vec4<f32>(front.rgb * shade, front.a);
        }
        return live_after;
    }

    // Unpeeled frozen `before` sheet ahead of the curl, with subtle crease shadow.
    let crease = clamp(1.0 + dist / (radius * 0.6), 0.0, 1.0);
    let frozen_before = sample_before(uv);
    let shade = 1.0 - crease * crease * 0.14;
    return vec4<f32>(frozen_before.rgb * shade, frozen_before.a);
}
