#version 450
#extension GL_GOOGLE_include_directive : require
#extension GL_EXT_shader_8bit_storage : require
#include "layer.glsl"
layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;
layout(std430, binding = 0) readonly buffer Pixels { uint8_t pixels[]; };
layout(std430, binding = 1) readonly buffer Chroma { uint8_t chroma[]; };

uint word(uint i) {
    return uint(pixels[i]) | (uint(pixels[i + 1]) << 8);
}

vec4 fetchPixel(ivec2 xy, ivec2 size, bool second) {
    uvec2 q = uvec2(clamp(xy, ivec2(0), size - 1));
    bool ten = l.kind == 3;
    if (second) {
        uint i = l.uvOffset + q.y * l.uvPitch + q.x * (ten ? 4 : 2);
        if (!ten) return vec4(uint(chroma[i]), uint(chroma[i + 1]), 0, 0);
        uint u = uint(chroma[i]) | (uint(chroma[i + 1]) << 8);
        uint v = uint(chroma[i + 2]) | (uint(chroma[i + 3]) << 8);
        return vec4(u, v, 0, 0) / 64.0;
    }
    uint i = l.offset + q.y * l.pitch;
    if (l.kind == 1) {
        i += q.x * 4;
        return vec4(uint(pixels[i + 2]), uint(pixels[i + 1]), uint(pixels[i]), uint(pixels[i + 3])) / 255.0;
    }
    if (l.kind == 6) {
        i += q.x * 8;
        return vec4(unpackHalf2x16(word(i) | (word(i + 2) << 16)),
                    unpackHalf2x16(word(i + 4) | (word(i + 6) << 16)));
    }
    return vec4(ten ? float(word(i + q.x * 2)) / 64.0 : float(uint(pixels[i + q.x])));
}

// Interpolate each plane at its own texel centers, clamping cropped edges.
vec4 samplePlane(vec2 st, bool second) {
    ivec2 size = ivec2(l.width, l.height) / (second ? 2 : 1);
    vec2 p = clamp(st, 0.0, 1.0) * size - .5;
    ivec2 a = ivec2(floor(p));
    vec2 f = fract(p);
    vec4 top = mix(fetchPixel(a, size, second), fetchPixel(a + ivec2(1, 0), size, second), f.x);
    vec4 bot = mix(fetchPixel(a + ivec2(0, 1), size, second), fetchPixel(a + 1, size, second), f.x);
    return mix(top, bot, f.y);
}

vec3 decodeYuv(vec2 st) {
    vec3 code = vec3(samplePlane(st, false).r, samplePlane(st, true).rg);
    float factor = l.kind == 3 ? 4.0 : 1.0;
    vec3 v = l.fullRange != 0 ? (code - factor * vec3(0, 128, 128)) / (l.kind == 3 ? 1023.0 : 255.0)
                              : (code / factor - vec3(16, 128, 128)) / vec3(219, 224, 224);
    vec4 m = l.matrix == 2 ? vec4(1.4020, -.34413629, -.71413629, 1.7720)
           : l.matrix == 3 ? vec4(1.4746, -.16455313, -.57135313, 1.8814)
                           : vec4(1.5748, -.18732427, -.46812427, 1.8556);
    return clamp(v.x + vec3(m.x * v.z, dot(m.yz, v.yz), m.w * v.y), 0.0, 1.0);
}

vec3 pattern(vec2 st) {
    if (st.y >= .85) {
        float marker = (float(l.lo % 60) + .5) / 60.0;
        return vec3(abs(st.x - marker) < 1.0 / 60.0 ? .91 : .09);
    }
    if (st.x >= .04 && st.x < .52 && st.y >= .04 && st.y < .28) {
        uvec2 cell = min(uvec2((st - .04) / vec2(.48, .24) * vec2(16, 4)), uvec2(15, 3));
        uint row = uvec4(l.lo, l.lo >> 16, l.seed, ((l.lo ^ l.hi ^ l.seed) & 255) | 0xa500)[cell.y];
        return vec3(((row >> cell.x) & 1) != 0 ? 232.0 / 255.0 : 24.0 / 255.0);
    }
    uint bar = uint(fract(st.x + float(l.lo % 240) / 240.0) * 8.0);
    return .75 * vec3(equal(uvec3(bar) & uvec3(2, 4, 1), uvec3(0)));
}

float box_distance(vec2 p, vec2 extent, float radius_px) {
    float r = min(radius_px, min(extent.x, extent.y));
    vec2 q = abs(p) - extent + r;
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

float coverage(float d) {
    return clamp(0.5 - d / max(fwidth(d), 0.0001), 0.0, 1.0);
}

// Gaussian CDF along the rounded-box normal, sigma = blur / 2.
float shadow_alpha(float d, float blur) {
    if (blur <= 0.0) return coverage(d);
    float x = d / (max(0.5 * blur, 0.01) * 1.41421356);
    float a = min(abs(x), 5.0);
    float t = 1.0 + a * (0.278393 + a * (0.230389 + a * (0.000972 + a * 0.078108)));
    float t2 = t * t;
    return 0.5 - 0.5 * sign(x) * (1.0 - 1.0 / (t2 * t2));
}

float luma709(vec3 rgb) {
    return dot(rgb, vec3(0.2126, 0.7152, 0.0722));
}

vec3 adjust_color(vec3 rgb, vec4 p) {
    vec3 lifted = pow(max(rgb, vec3(0.0, 0.0, 0.0)), p.xxx);
    return (lifted - 0.5) * p.y + 0.5 + p.z;
}

vec4 correct_color(vec4 c, LayerEffects fx) {
    vec3 rgb = adjust_color(c.rgb, fx.correction);
    float y = luma709(rgb);
    rgb = mix(vec3(y, y, y), rgb, fx.correction.w);
    vec3 h = fx.hue.xyz;
    rgb = vec3(dot(h, rgb), dot(h.zxy, rgb), dot(h.yzx, rgb));
    rgb = rgb * fx.multiply.rgb + fx.add.rgb;
    return clamp(vec4(rgb, c.a * fx.multiply.a * fx.hue.w), 0.0, 1.0);
}

vec4 key_pixel(vec4 c, uint mode, LayerEffects fx) {
    vec4 k = fx.key_color;
    float y = luma709(c.rgb);
    if (mode == 3u) {
        float below = k.y > 0.0 ? smoothstep(0.0, max(k.y, 1e-8), k.x - y) : step(y, k.x);
        float above = k.w > 0.0 ? smoothstep(0.0, max(k.w, 1e-8), y - k.z) : step(k.z, y);
        return vec4(c.rgb, c.a * below * above);
    }
    vec4 limits = fx.key_range;
    vec3 rgb = c.rgb;
    float d;
    if (mode == 1u) {
        vec2 ch = vec2((rgb.b - y) / 1.8556, (rgb.r - y) / 1.5748);
        d = distance(ch, k.xy);
        float spill = 1.0 - smoothstep(limits.x, limits.x + limits.y + limits.z, d);
        float len = length(k.xy);
        if (len > 0.0001) {
            vec2 dir = k.xy / max(len, 0.0001);
            ch -= dir * max(dot(ch, dir), 0.0) * spill;
        }
        float r = y + 1.5748 * ch.y;
        float b = y + 1.8556 * ch.x;
        rgb = vec3(r, (y - 0.2126 * r - 0.0722 * b) / 0.7152, b);
    } else {
        d = distance(rgb, k.rgb);
    }
    float keep = smoothstep(limits.x, limits.x + limits.y, d);
    return clamp(vec4(adjust_color(rgb, fx.key_adjust), c.a * keep * limits.w), 0.0, 1.0);
}

void main() {
    uint flags = l.flags;
    vec2 local_uv = uv;
    vec2 dims = l.dst.zw;
    vec2 picture_uv = local_uv;
    float inset = 1.0;
    if ((flags & 128u) != 0u) {
        vec4 rect = effects[l.fxIndex].picture;
        vec2 outside = max(rect.xy - local_uv, local_uv - rect.xy - rect.zw);
        vec2 across = clamp(0.5 - outside / max(fwidth(local_uv), 1e-8), 0.0, 1.0);
        inset = across.x * across.y;
        picture_uv = clamp((local_uv - rect.xy) / max(rect.zw, 1e-8), 0.0, 1.0);
    }
    vec2 st = l.crop.xy + picture_uv * l.crop.zw;
    vec4 col;
    if (l.kind == 0) col = l.solid;
    else if (l.kind == 1 || l.kind == 6) col = samplePlane(st, false);
    else if (l.kind == 2 || l.kind == 3) col = vec4(decodeYuv(st), 1);
    else if (l.kind == 4) col = vec4(vec3(clamp((gl_FragCoord.x - .5) / max(l.canvas.x - 1, 1.0), 0.0, 1.0)), 1);
    else col = vec4(pattern(st), 1);

    // Uniform for the draw. Ordinary layers need only the decoded sample
    // and the pipeline's premultiplied blend equation.
    if ((flags & 255u) == 0u && l.radius <= 0.0) {
        float alpha = clamp(col.a, 0.0, 1.0) * l.opacity;
        col = vec4(col.rgb * alpha, alpha);
        if ((flags & 256u) != 0u) col.rgb += 1.0 - alpha;
        color = col;
        return;
    }

    // Source filters operate on straight decoded colour, before item style.
    if ((flags & 64u) != 0u && st.y >= 0.75) col = vec4(1.0, 1.0, 1.0, 1.0);
    if ((flags & 7u) != 0u) {
        if ((flags & 8u) != 0u) col = correct_color(col, effects[l.fxIndex]);
        uint mode = flags & 3u;
        if (mode != 0u) col = key_pixel(col, mode, effects[l.fxIndex]);
        if ((flags & 12u) == 4u) col = correct_color(col, effects[l.fxIndex]);
    }
    col.a = clamp(col.a, 0.0, 1.0);
    col.rgb *= col.a;
    if ((flags & 128u) != 0u) {
        col *= inset;
        col += effects[l.fxIndex].background * (1.0 - col.a);
    }
    if (l.radius > 0.0 || (flags & 48u) != 0u) {
        vec2 p = (local_uv - 0.5) * dims;
        vec2 extent = 0.5 * dims;
        float d = box_distance(p, extent, l.radius);
        float inside = coverage(d);
        if ((flags & 32u) != 0u) {
            vec2 offset_px = vec2(effects[l.fxIndex].offset_x, effects[l.fxIndex].offset_y);
            float shifted = box_distance(p - offset_px, extent, l.radius);
            col *= shadow_alpha(shifted, effects[l.fxIndex].width) * (1.0 - inside);
        } else {
            if ((flags & 16u) != 0u) col = mix(effects[l.fxIndex].border, col, coverage(d + effects[l.fxIndex].width));
            col *= inside;
        }
    }
    col *= l.opacity;
    if ((flags & 256u) != 0u) col.rgb += 1.0 - col.a;
    color = col;
}
