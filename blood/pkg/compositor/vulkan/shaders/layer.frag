#version 460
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

vec3 pattern() {
    if (uv.y >= .85) {
        float marker = (float(l.lo % 60) + .5) / 60.0;
        return vec3(abs(uv.x - marker) < 1.0 / 60.0 ? .91 : .09);
    }
    if (uv.x >= .04 && uv.x < .52 && uv.y >= .04 && uv.y < .28) {
        uvec2 cell = min(uvec2((uv - .04) / vec2(.48, .24) * vec2(16, 4)), uvec2(15, 3));
        uint row = uvec4(l.lo, l.lo >> 16, l.seed, ((l.lo ^ l.hi ^ l.seed) & 255) | 0xa500)[cell.y];
        return vec3(((row >> cell.x) & 1) != 0 ? 232.0 / 255.0 : 24.0 / 255.0);
    }
    uint bar = uint(fract(uv.x + float(l.lo % 240) / 240.0) * 8.0);
    return .75 * vec3(equal(uvec3(bar) & uvec3(2, 4, 1), uvec3(0)));
}

void main() {
    float mask = 1.0;
    if (l.radius > 0.0) {
        vec2 size = max(l.dst.zw, vec2(1));
        float radius = min(l.radius, .5 * min(size.x, size.y));
        vec2 q = abs((uv - .5) * size) - (.5 * size - radius);
        float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;
        mask = 1.0 - smoothstep(-.75, .75, d);
        if (mask <= .0005) discard;
    }
    vec2 st = l.crop.xy + uv * l.crop.zw;
    if (l.kind == 0) color = l.solid;
    else if (l.kind == 1 || l.kind == 6) color = samplePlane(st, false);
    else if (l.kind == 2 || l.kind == 3) color = vec4(decodeYuv(st), 1);
    else if (l.kind == 4) color = vec4(vec3((gl_FragCoord.x - .5) / max(l.canvas.x - 1, 1.0)), 1);
    else color = vec4(pattern(), 1);
    color.a = clamp(color.a * l.opacity * mask, 0.0, 1.0);
}
