#version 450
#extension GL_GOOGLE_include_directive : require
#extension GL_EXT_shader_8bit_storage : require
#include "layer.glsl"
layout(location = 0) in vec2 uv;
layout(binding = 3) uniform sampler2D sourceCanvas;
layout(binding = 4) uniform sampler2D maskBase;
layout(location = 0) out vec4 color;
layout(std430, binding = 0) readonly buffer Pixels { uint8_t pixels[]; };
layout(std430, binding = 1) readonly buffer Chroma { uint8_t chroma[]; };
layout(constant_id = 0) const uint ENABLE_RESAMPLE = 1u;
// CPU-driver specialization (0 on hardware GPUs, keeping one general shader).
// Older lavapipe (Mesa 22.3) predicates dynamic branches instead of skipping
// them, so splitting common draws avoids running dead stages on every pixel.
// 0: general, 1: plain solid, 2: plain BGRA, 3: plain NV12, 4: plain pattern,
// 5: styled non-stage (no pattern), 6: filter stage only.
layout(constant_id = 1) const uint LAYER_MODE = 0u;
// CPU-driver pattern_rust mode (0 on hardware GPUs):
// 1 (Mesa < 25): constant-indexed glyph lookup, single tp_texel loop, and no
//   runtime integer division.
// 2 (Mesa >= 25): constant-indexed glyph lookup and single tp_texel loop,
//   keeping native integer division (faster than limb reduction on Mesa 25+).
layout(constant_id = 2) const uint SOFT_PATTERN = 0u;

uint word(uint i) {
    return uint(pixels[i]) | (uint(pixels[i + 1]) << 8);
}

#ifdef ISO_SOFT_HALF
// Decode IEEE-754 binary16 in integer/float32 math instead of unpackHalf2x16.
// Mesa 22.3 lavapipe on aarch64 (LLVM 15) miscompiles or aborts in JIT
// instruction selection (fp_extend of v4i16) when lowering unpackHalf2x16.
float half_to_float(uint h) {
    uint s = (h & 0x8000u) << 16;
    uint e = (h >> 10) & 0x1fu;
    uint m = h & 0x03ffu;
    if (e == 0u) {
        if (m == 0u) return uintBitsToFloat(s);
        float v = float(m) * (1.0 / 16777216.0);
        return s != 0u ? -v : v;
    }
    if (e == 31u) {
        return uintBitsToFloat(s | 0x7f800000u | (m != 0u ? (0x00400000u | (m << 13)) : 0u));
    }
    return uintBitsToFloat(s | ((e + 112u) << 23) | (m << 13));
}
#endif

vec4 fetchPixel(ivec2 xy, ivec2 size, bool second) {
    uvec2 q = uvec2(clamp(xy, ivec2(0), size - 1));
    bool ten = (LAYER_MODE == 2u || LAYER_MODE == 3u) ? false : (l.kind == 3);
    if (LAYER_MODE != 2u && second) {
        uint i = l.uvOffset + q.y * l.uvPitch + q.x * (ten ? 4 : 2);
        if (!ten) return vec4(uint(chroma[i]), uint(chroma[i + 1]), 0, 0);
        uint u = uint(chroma[i]) | (uint(chroma[i + 1]) << 8);
        uint v = uint(chroma[i + 2]) | (uint(chroma[i + 3]) << 8);
        return vec4(u, v, 0, 0) / 64.0;
    }
    uint i = l.offset + q.y * l.pitch;
    if (LAYER_MODE == 2u || (LAYER_MODE != 3u && l.kind == 1)) {
        i += q.x * 4;
        return vec4(uint(pixels[i + 2]), uint(pixels[i + 1]), uint(pixels[i]), uint(pixels[i + 3])) / 255.0;
    }
    if (LAYER_MODE != 2u && LAYER_MODE != 3u && l.kind == 6) {
        i += q.x * 8;
#ifdef ISO_SOFT_HALF
        return vec4(half_to_float(word(i)), half_to_float(word(i + 2)),
                    half_to_float(word(i + 4)), half_to_float(word(i + 6)));
#else
        // The software decoder slows lavapipe's JIT on x86_64.
        return vec4(unpackHalf2x16(word(i) | (word(i + 2) << 16)),
                    unpackHalf2x16(word(i + 4) | (word(i + 6) << 16)));
#endif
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

const uint kTpGlyphLo[42] = uint[42](
        0x0u, 0x239ace2eu, 0x8421184u, 0x1041062eu, 0x2211105fu, 0x5f928c2u, 0x2210fa1fu,
        0x231f4106u, 0x1082083fu, 0x2317462eu, 0x417c62eu, 0x231fc62eu, 0x231f463eu, 0x2308422eu,
        0x2518c65cu, 0x210f421fu, 0x210f421fu, 0x231bc22eu, 0x231fc631u, 0x842108eu, 0x24210847u,
        0x254c5251u, 0x21084210u, 0x231ad771u, 0x233ae631u, 0x2318c62eu, 0x210f463eu, 0x2558c62eu,
        0x254f463eu, 0x217420fu, 0x842109fu, 0x2318c631u, 0x1518c631u, 0x2b5ac631u, 0x22a22a31u,
        0x8454631u, 0x2082083fu, 0x18c03180u, 0x18000000u, 0xf8000u, 0x84f9080u, 0x41062eu
    );
const uint kTpGlyphHi[42] = uint[42](
        0x0u, 0xeu, 0xeu, 0x1fu, 0xeu, 0x2u, 0xeu,
        0xeu, 0x8u, 0xeu, 0xcu, 0x11u, 0x1eu, 0xeu,
        0x1cu, 0x1fu, 0x10u, 0xfu, 0x11u, 0xeu, 0xcu,
        0x11u, 0x1fu, 0x11u, 0x11u, 0xeu, 0x10u, 0xdu,
        0x11u, 0x1eu, 0x4u, 0xeu, 0x4u, 0xau, 0x11u,
        0x4u, 0x1fu, 0x0u, 0xcu, 0x0u, 0x0u, 0x4u
    );
uint tp_glyph_row(uint code, uint r) {
    uint idx = min(code, 41u);
    if (SOFT_PATTERN == 0u) {
        return (r < 6u) ? ((kTpGlyphLo[idx] >> (r * 5u)) & 31u) : kTpGlyphHi[idx];
    }
    uint g0 = 0u, g1 = 0u;
#define TP_G(k) if (idx == uint(k)) { g0 = kTpGlyphLo[k]; g1 = kTpGlyphHi[k]; }
    TP_G(1)  TP_G(2)  TP_G(3)  TP_G(4)  TP_G(5)  TP_G(6)  TP_G(7)
    TP_G(8)  TP_G(9)  TP_G(10) TP_G(11) TP_G(12) TP_G(13) TP_G(14)
    TP_G(15) TP_G(16) TP_G(17) TP_G(18) TP_G(19) TP_G(20) TP_G(21)
    TP_G(22) TP_G(23) TP_G(24) TP_G(25) TP_G(26) TP_G(27) TP_G(28)
    TP_G(29) TP_G(30) TP_G(31) TP_G(32) TP_G(33) TP_G(34) TP_G(35)
    TP_G(36) TP_G(37) TP_G(38) TP_G(39) TP_G(40) TP_G(41)
#undef TP_G
    return (r < 6u) ? ((g0 >> (r * 5u)) & 31u) : g1;
}

// Exact floor(a / b) for 1 <= b <= 2048 and a / b < 65536 without integer udiv.
uint tp_div_small(uint a, uint b, float inv_b) {
    uint q = uint(float(a) * inv_b);
    if (q * b > a) q -= 1u;
    if ((q + 1u) * b <= a) q += 1u;
    return q;
}

uint tp_mod_small(uint a, uint b, float inv_b) {
    return a - tp_div_small(a, b, inv_b) * b;
}

uint tp_char_at(uint line, uint col, uint label_len, uint w0, uint w1, uint w2, uint frame_lo, uint total_ms) {
    if (line == 0u) {
        if (col >= label_len || col >= 13u) return 0u;
        if (col < 4u) return (w0 >> (col * 6u)) & 63u;
        if (col < 8u) return (w1 >> ((col - 4u) * 6u)) & 63u;
        return (w2 >> ((col - 8u) * 6u)) & 63u;
    }
    if (line == 1u) {
        if (col == 0u) return 16u;
        if (col == 1u) return 28u;
        if (col == 2u) return 11u;
        if (col == 3u) return 23u;
        if (col == 4u) return 15u;
        if (col == 5u) return 0u;
        if (col < 12u) {
            uint f = frame_lo % 1000000u;
            uint d = 0u;
            if (col == 6u) d = (f / 100000u) % 10u;
            else if (col == 7u) d = (f / 10000u) % 10u;
            else if (col == 8u) d = (f / 1000u) % 10u;
            else if (col == 9u) d = (f / 100u) % 10u;
            else if (col == 10u) d = (f / 10u) % 10u;
            else d = f % 10u;
            return 1u + d;
        }
        return 0u;
    }
    if (line == 2u) {
        uint hrs = (total_ms / 3600000u) % 100u;
        uint mins = (total_ms / 60000u) % 60u;
        uint secs = (total_ms / 1000u) % 60u;
        uint ms = total_ms % 1000u;
        if (col == 0u) return 30u;
        if (col == 1u) return 40u;
        if (col == 2u) return 1u + (hrs / 10u);
        if (col == 3u) return 1u + (hrs % 10u);
        if (col == 4u) return 37u;
        if (col == 5u) return 1u + (mins / 10u);
        if (col == 6u) return 1u + (mins % 10u);
        if (col == 7u) return 37u;
        if (col == 8u) return 1u + (secs / 10u);
        if (col == 9u) return 1u + (secs % 10u);
        if (col == 10u) return 38u;
        if (col == 11u) return 1u + (ms / 100u);
        if (col == 12u) return 1u + ((ms / 10u) % 10u);
        if (col == 13u) return 1u + (ms % 10u);
    }
    return 0u;
}

vec3 tp_bar_rgb(uint ix, uint src_w, uint shift, float inv_w) {
    uint x = ix + shift;
    if (x >= src_w) x -= src_w;
    uint x8 = x * 8u;
    uint bar = min(uint(float(x8) * inv_w), 7u);
    if (bar < 7u && (bar + 1u) * src_w <= x8) bar += 1u;
    return (191.0 / 255.0) * vec3(equal(uvec3(bar) & uvec3(2u, 4u, 1u), uvec3(0u)));
}

vec3 tp_texel(uint ix, uint iy, uint src_w, uint src_h, uint shift, bool flash,
              uint s, uint orig, uint box_w, uint box_h,
              uint label_len, uint w0, uint w1, uint w2, uint frame_lo, uint total_ms) {
    uint band = src_h / 4u;
    if (iy >= src_h - band) return flash ? vec3(1.0) : vec3(0.0);
    if (ix >= orig && ix < orig + box_w && iy >= orig && iy < orig + box_h) {
        uint pad = 2u * s;
        if (ix >= orig + pad && iy >= orig + pad) {
            uint gx = SOFT_PATTERN == 1u ? (max(ix, orig + pad) - (orig + pad)) : (ix - (orig + pad));
            uint gy = SOFT_PATTERN == 1u ? (max(iy, orig + pad) - (orig + pad)) : (iy - (orig + pad));
            uint adv = 6u * s;
            uint lh = 9u * s;
            uint line = SOFT_PATTERN == 1u ? tp_div_small(gy, lh, 1.0 / float(lh)) : (gy / lh);
            uint gy_in = gy - line * lh;
            uint col = SOFT_PATTERN == 1u ? tp_div_small(gx, adv, 1.0 / float(adv)) : (gx / adv);
            uint gx_in = gx - col * adv;
            if (line < 3u && gy_in < 7u * s && gx_in < 5u * s) {
                uint ch = tp_char_at(line, col, label_len, w0, w1, w2, frame_lo, total_ms);
                float inv_s = SOFT_PATTERN == 1u ? (1.0 / float(s)) : 0.0;
                uint gr = SOFT_PATTERN == 1u ? tp_div_small(gy_in, s, inv_s) : (gy_in / s);
                uint gc = SOFT_PATTERN == 1u ? tp_div_small(gx_in, s, inv_s) : (gx_in / s);
                uint bits = tp_glyph_row(ch, gr);
                if ((bits & (16u >> gc)) != 0u) return vec3(1.0);
            }
        }
        return vec3(0.0);
    }
    return tp_bar_rgb(ix, src_w, shift, 1.0 / float(src_w));
}

vec3 pattern_rust(vec2 st) {
    uint p0 = uint(l.solid.x);
    uint fps = max((p0 >> 14u) & 511u, 1u);
    uint src_w = max(p0 & 16383u, 1u);
    uint p1 = uint(l.solid.y);
    uint src_h = max(p1 & 16383u, 1u);
    uint label_len = (p1 >> 14u) & 31u;
    bool flash = ((p1 >> 19u) & 1u) != 0u;
    uint w0 = uint(l.solid.z);
    uint w1 = uint(l.solid.w);
    uint band = src_h >> 2u;
    vec2 tc = clamp(st * vec2(float(src_w), float(src_h)) - 0.5,
                    vec2(0.0), vec2(float(src_w - 1u), float(src_h - 1u)));
    uint ix0 = uint(floor(tc.x));
    uint iy0 = uint(floor(tc.y));
    if (iy0 >= src_h - band) return flash ? vec3(1.0) : vec3(0.0);
    uint ix1 = min(ix0 + 1u, src_w - 1u);
    uint iy1 = min(iy0 + 1u, src_h - 1u);
    float fx = tc.x - float(ix0);
    float fy = tc.y - float(iy0);
    uint period = fps << 2u;
    uint phase, shift;
    if (SOFT_PATTERN == 1u) {
        float inv_p = 1.0 / float(period);
        uint m = tp_mod_small(65536u, period, inv_p);
        uint r = tp_mod_small(l.hi >> 16u, period, inv_p);
        r = tp_mod_small(r * m + (l.hi & 0xffffu), period, inv_p);
        r = tp_mod_small(r * m + (l.lo >> 16u), period, inv_p);
        phase = tp_mod_small(r * m + (l.lo & 0xffffu), period, inv_p);
        shift = tp_div_small(phase * src_w, period, inv_p);
    } else {
        phase = (l.hi == 0u) ? (l.lo % period)
            : (((l.hi % period) * (((0xFFFFFFFFu % period) + 1u) % period) + (l.lo % period)) % period);
        shift = (phase * src_w) / period;
    }
    if (shift >= src_w) shift -= src_w;
    uint s = max(src_h / 120u, 1u);
    uint longest = max(label_len, 14u);
    uint orig = s << 2u;
    uint box_w = longest * (6u * s) + 3u * s;
    uint box_h = 29u * s;
    if (iy1 < src_h - band && (iy1 < orig || iy0 >= orig + box_h || ix1 < orig || ix0 >= orig + box_w)) {
        float inv_w = 1.0 / float(src_w);
        vec3 b0 = tp_bar_rgb(ix0, src_w, shift, inv_w);
        if (fx < 1e-4) return b0;
        return mix(b0, tp_bar_rgb(ix1, src_w, shift, inv_w), fx);
    }
    uint total_ms;
    if (SOFT_PATTERN == 1u) {
        float inv_fps = 1.0 / float(fps);
        uint hi16 = l.lo >> 16u;
        uint q1 = tp_div_small(hi16, fps, inv_fps);
        uint rem = ((hi16 - q1 * fps) << 16u) | (l.lo & 0xffffu);
        uint q0 = tp_div_small(rem, fps, inv_fps);
        uint r0 = rem - q0 * fps;
        total_ms = ((q1 << 16u) + q0) * 1000u + tp_div_small(r0 * 1000u, fps, inv_fps);
    } else {
        total_ms = (l.lo / fps) * 1000u + ((l.lo % fps) * 1000u) / fps;
    }
    if (SOFT_PATTERN != 0u) {
        bool exact = fx < 1e-4 && fy < 1e-4;
        uint n = exact ? 1u : 4u;
        vec3 c00 = vec3(0.0), c10 = vec3(0.0), c01 = vec3(0.0), c11 = vec3(0.0);
        for (uint k = 0u; k < n; ++k) {
            uint tx = (k & 1u) == 0u ? ix0 : ix1;
            uint ty = (k & 2u) == 0u ? iy0 : iy1;
            vec3 t = tp_texel(tx, ty, src_w, src_h, shift, flash, s, orig, box_w, box_h, label_len, w0, w1, l.seed, l.lo, total_ms);
            if (k == 0u) c00 = t;
            else if (k == 1u) c10 = t;
            else if (k == 2u) c01 = t;
            else c11 = t;
        }
        return exact ? c00 : mix(mix(c00, c10, fx), mix(c01, c11, fx), fy);
    }
    if (fx < 1e-4 && fy < 1e-4) {
        return tp_texel(ix0, iy0, src_w, src_h, shift, flash, s, orig, box_w, box_h, label_len, w0, w1, l.seed, l.lo, total_ms);
    }
    vec3 c00 = tp_texel(ix0, iy0, src_w, src_h, shift, flash, s, orig, box_w, box_h, label_len, w0, w1, l.seed, l.lo, total_ms);
    vec3 c10 = tp_texel(ix1, iy0, src_w, src_h, shift, flash, s, orig, box_w, box_h, label_len, w0, w1, l.seed, l.lo, total_ms);
    vec3 c01 = tp_texel(ix0, iy1, src_w, src_h, shift, flash, s, orig, box_w, box_h, label_len, w0, w1, l.seed, l.lo, total_ms);
    vec3 c11 = tp_texel(ix1, iy1, src_w, src_h, shift, flash, s, orig, box_w, box_h, label_len, w0, w1, l.seed, l.lo, total_ms);
    return mix(mix(c00, c10, fx), mix(c01, c11, fx), fy);
}

vec3 pattern(vec2 st) {
    if ((uint(l.solid.x + 0.5) >> 14u) != 0u) return pattern_rust(st);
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

vec4 correct_color(vec4 c, vec4 correction, vec4 hue, vec4 multiply, vec4 add_rgb) {
    vec3 rgb = adjust_color(c.rgb, correction);
    float y = luma709(rgb);
    rgb = mix(vec3(y, y, y), rgb, correction.w);
    vec3 h = hue.xyz;
    rgb = vec3(dot(h, rgb), dot(h.zxy, rgb), dot(h.yzx, rgb));
    rgb = rgb * multiply.rgb + add_rgb.rgb;
    return clamp(vec4(rgb, c.a * multiply.a * hue.w), 0.0, 1.0);
}

vec4 key_pixel(vec4 c, uint mode, vec4 key_color, vec4 key_range, vec4 key_adjust) {
    vec4 k = key_color;
    float y = luma709(c.rgb);
    if (mode == 3u) {
        float below = k.y > 0.0 ? smoothstep(0.0, max(k.y, 1e-8), k.x - y) : step(y, k.x);
        float above = k.w > 0.0 ? smoothstep(0.0, max(k.w, 1e-8), y - k.z) : step(k.z, y);
        return vec4(c.rgb, c.a * below * above);
    }
    vec4 limits = key_range;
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
    return clamp(vec4(adjust_color(rgb, key_adjust), c.a * keep * limits.w), 0.0, 1.0);
}

vec2 clamp_inside_crop(vec2 st, vec4 bounds, vec2 dims) {
    vec2 a = bounds.xy;
    vec2 b = bounds.xy + bounds.zw;
    vec2 lo = min(a, b);
    vec2 hi = max(a, b);
    vec2 half_texel = 0.5 / max(dims, vec2(1.0));
    vec2 mid = 0.5 * (lo + hi);
    return clamp(st, min(lo + half_texel, mid), max(hi - half_texel, mid));
}

vec4 read_picture(vec2 st, float screen_x) {
    if (LAYER_MODE == 1u) return l.solid;
    if (LAYER_MODE == 2u) return samplePlane(clamp_inside_crop(st, l.crop, vec2(float(l.width), float(l.height))), false);
    if (LAYER_MODE == 3u) return vec4(decodeYuv(clamp_inside_crop(st, l.crop, vec2(float(l.width), float(l.height)))), 1);
    if (LAYER_MODE == 4u) return vec4(pattern(st), 1);
    vec4 col;
    if (l.kind == 0) col = l.solid;
    else if (l.kind == 1 || l.kind == 6) col = samplePlane(clamp_inside_crop(st, l.crop, vec2(float(l.width), float(l.height))), false);
    else if (l.kind == 2 || l.kind == 3) col = vec4(decodeYuv(clamp_inside_crop(st, l.crop, vec2(float(l.width), float(l.height)))), 1);
    else if (LAYER_MODE == 5u || l.kind == 4) col = vec4(vec3(clamp((screen_x - .5) / max(l.canvas.x - 1, 1.0), 0.0, 1.0)), 1);
    else col = vec4(pattern(st), 1);
    return col;
}

float corner_at(vec2 q, vec4 corners) {
    if (q.y < 0.0) return q.x < 0.0 ? corners.x : corners.y;
    return q.x < 0.0 ? corners.w : corners.z;
}

// A fitted picture and a flattened child each have a window within the
// enclosing item. The item's own rounded edges are smoothed separately.
float window_coverage(vec2 p, vec4 edges) {
    vec2 outside = max(edges.xy - p, p - edges.zw);
    vec2 across = clamp(0.5 - outside / max(fwidth(p), 1e-8), 0.0, 1.0);
    return across.x * across.y;
}

float parent_coverage(vec2 uv0, vec4 x, vec4 y, vec4 radii, vec4 edges) {
    vec3 v = vec3(uv0 - 0.5, 1.0);
    vec2 p = vec2(dot(x.xyz, v), dot(y.xyz, v));
    float d = box_distance(p, vec2(x.w, y.w), corner_at(p, radii));
    return coverage(d) * window_coverage(p, edges);
}

// Evaluate in the input picture's pixels, before the item's own crop,
// mirror, fit or rotation. Polygon and star sectors use upward-positive Y.
float shape_coverage(FilterPass op, vec2 st) {
    vec2 px = st * op.head.yz - op.a.xy;
    vec2 q = vec2(dot(px, op.b.xy), px.y * op.b.x - px.x * op.b.y);
    vec2 ab = op.a.zw;
    float shape = op.b.z;
    float big = op.d.w;
    float d;
    if (shape == 0.0) {
        d = box_distance(q, ab, corner_at(q, op.c));
    } else if (shape == 1.0) {
        vec2 r = max(ab, vec2(0.001, 0.001));
        float k0 = length(q / r);
        float k1 = length(q / (r * r));
        d = k1 < 1e-6 ? -min(r.x, r.y) : k0 * (k0 - 1.0) / max(k1, 1e-6);
    } else if (shape == 2.0) {
        d = length(q) - big;
    } else {
        q = (q - op.e.xy) * vec2(1.0, -1.0);
        if (shape == 5.0) {
            vec2 u = vec2(q.x + q.y, q.y - q.x) * 0.70710678;
            float h = 0.5 * big;
            float square_d = box_distance(u, vec2(h, h), 0.0);
            float lobe = length(vec2(abs(q.x), q.y) - h * 0.70710678) - h;
            d = min(square_d, lobe);
        } else {
            float sector = 6.2831853 / op.d.x;
            float mid = sector * 0.5;
            float angle = dot(q, q) == 0.0 ? 0.0 : atan(q.x, q.y);
            if (shape == 3.0) angle -= mid;
            angle -= sector * round(angle / sector);
            vec2 f = length(q) * vec2(abs(sin(angle)), cos(angle));
            float r = min(op.c.x, big * 0.9);
            if (shape == 3.0) {
                float reach = max(big - r / cos(mid), 0.0);
                vec2 diff = f - reach * vec2(sin(mid), cos(mid));
                d = (diff.y < 0.0 ? diff.y : length(vec2(max(diff.x, 0.0), diff.y))) - r;
            } else {
                vec2 tip = vec2(0.0, max(big - r, 0.0));
                vec2 edge = max(op.d.y * big - r, 0.0) * vec2(sin(mid), cos(mid)) - tip;
                vec2 v = f - tip;
                float t = clamp(dot(v, edge) / max(dot(edge, edge), 1e-6), 0.0, 1.0);
                float dist = length(v - edge * t);
                d = (edge.x * v.y < edge.y * v.x ? -dist : dist) - r;
            }
        }
    }
    float m = clamp(0.5 - d / op.d.z, 0.0, 1.0);
    return op.b.w > 0.5 ? 1.0 - m : m;
}

float kernel_weight(float x, float method) {
    float a = abs(x);
    if (method == 1.0) return max(1.0 - a, 0.0);
    if (method == 3.0) {
        if (a < 1e-5) return 1.0;
        float t = 3.14159265 * a;
        return a >= 3.0 ? 0.0 : 3.0 * sin(t) * sin(t / 3.0) / (t * t);
    }
    if (a < 1.0) return (1.5 * a - 2.5) * a * a + 1.0;
    return a < 2.0 ? ((-0.5 * a + 2.5) * a - 4.0) * a + 2.0 : 0.0;
}

// Only the top-left logical extent of a pooled texture belongs to this
// stage. Clamp every load to it, including the outer taps and wrap seam.
vec4 canvas_load(vec2 at, vec2 dims) {
    ivec2 p = ivec2(clamp(at, vec2(0.0, 0.0), dims - 1.0));
    return texelFetch(sourceCanvas, p, 0);
}

vec4 canvas_linear(vec2 at, vec2 dims, bool repeat_uv) {
    vec2 low = floor(at - 0.5);
    vec2 high = low + 1.0;
    vec2 f = at - 0.5 - low;
    if (repeat_uv) {
        low = low - floor(low / dims) * dims;
        high = high - floor(high / dims) * dims;
    }
    vec4 a = mix(canvas_load(low, dims), canvas_load(vec2(high.x, low.y), dims), f.x);
    vec4 b = mix(canvas_load(vec2(low.x, high.y), dims), canvas_load(high, dims), f.x);
    return mix(a, b, f.y);
}

vec4 scale_canvas(FilterPass op, vec2 st) {
    vec2 dims = op.head.yz;
    if (op.a.z < 1.0) {
        float x = st.x * 2.0 - 1.0;
        st.x = (op.a.z * x + (1.0 - op.a.z) * x * x * x + 1.0) * 0.5;
    }
    vec2 at = st * dims;
    float method = op.head.w;
    vec2 reach = dims / op.a.xy * 0.5;
    if (method == 0.0) return canvas_load(floor(at), dims);
    if (method == 1.0 || (method == 4.0 && max(reach.x, reach.y) <= 0.5))
        return canvas_linear(at, dims, false);

    vec4 sum = vec4(0.0, 0.0, 0.0, 0.0);
    float weight = 0.0;
    if (method == 4.0) {
        vec2 lo = at - reach, hi = at + reach;
        vec2 first = floor(lo);
        ivec2 count = ivec2(clamp(ceil(hi) - first, 1.0, 64.0));
        for (int j = 0; j < count.y; ++j) {
            float y = first.y + float(j);
            float wy = min(y + 1.0, hi.y) - max(y, lo.y);
            for (int i = 0; i < count.x; ++i) {
                float x = first.x + float(i);
                float w = wy * (min(x + 1.0, hi.x) - max(x, lo.x));
                sum += canvas_load(vec2(x, y), dims) * w;
                weight += w;
            }
        }
        return sum / max(weight, 1e-6);
    }
    int taps = method == 3.0 ? 3 : 2;
    vec2 first = floor(at - 0.5);
    vec2 f = at - 0.5 - first;
    for (int j = 1 - taps; j <= taps; ++j) {
        float wy = kernel_weight(float(j) - f.y, method);
        for (int i = 1 - taps; i <= taps; ++i) {
            float w = kernel_weight(float(i) - f.x, method) * wy;
            sum += canvas_load(first + vec2(float(i), float(j)), dims) * w;
            weight += w;
        }
    }
    sum /= max(weight, 1e-6);
    float alpha = clamp(sum.a, 0.0, 1.0);
    return vec4(clamp(sum.rgb, 0.0, alpha), alpha);
}

float gradient_ramp(float t, FilterPass op) {
    int count = int(op.b.w + 0.5);
    vec2 stops[8];
    stops[0] = op.c.xy; stops[1] = op.c.zw;
    stops[2] = op.d.xy; stops[3] = op.d.zw;
    stops[4] = op.e.xy; stops[5] = op.e.zw;
    stops[6] = op.f.xy; stops[7] = op.f.zw;
    vec2 last = stops[0];
    float out_val = last.y;
    bool done = (t <= last.x);
    for (int k = 1; k < 8; ++k) {
        if (!done && k < count) {
            vec2 stop = stops[k];
            if (t <= stop.x) {
                float span = stop.x - last.x;
                out_val = (span <= 0.0) ? stop.y : mix(last.y, stop.y, (t - last.x) / span);
                done = true;
            } else {
                last = stop;
                out_val = last.y;
            }
        }
    }
    return out_val;
}

float gradient_coverage(FilterPass op, vec2 pos) {
    vec2 px = pos - op.a.xy;
    int si = int(op.b.z + 0.5);
    bool radial = (si == 1 || si == 3);
    bool inv = (si >= 2);
    float t = radial ? (length(px) / op.b.x) : (dot(px, op.a.zw) / op.b.x + 0.5);
    float m = gradient_ramp(t, op);
    if (op.b.y > 0.0) {
        float spread = op.b.y / op.b.x;
        float sum = 0.0;
        for (int k = 0; k < 5; ++k) {
            sum += gradient_ramp(t + (float(k) / 4.0 - 0.5) * spread, op);
        }
        m = sum / 5.0;
    }
    return inv ? 1.0 - m : m;
}

vec4 aux_linear(vec2 at, vec2 dims) {
    ivec2 sz = ivec2(dims);
    vec2 low = floor(at - 0.5);
    vec2 high = low + 1.0;
    vec2 f = at - 0.5 - low;
    vec4 a = mix(fetchPixel(ivec2(low), sz, false), fetchPixel(ivec2(high.x, low.y), sz, false), f.x);
    vec4 b = mix(fetchPixel(ivec2(low.x, high.y), sz, false), fetchPixel(ivec2(high), sz, false), f.x);
    return mix(a, b, f.y);
}

vec3 lut_texel(int r, int g, int b, int n, int cols) {
    int ty = b / cols;
    int tx = b - ty * cols;
    return fetchPixel(ivec2(tx * n + r, ty * n + g), ivec2(l.width, l.height), false).rgb;
}

float luma_wipe_level(int kind, vec2 uv0, vec2 size) {
    vec2 d = abs(uv0 - 0.5);
    float level = uv0.x;
    if (kind == 1) level = uv0.y;
    else if (kind == 2) level = (uv0.x + uv0.y) * 0.5;
    else if (kind == 3) level = d.x * 2.0;
    else if (kind == 4) level = d.y * 2.0;
    else if (kind == 5) level = max(d.x, d.y) * 2.0;
    else if (kind == 6) level = length((uv0 - 0.5) * size) / max(length(size * 0.5), 1e-6);
    else if (kind == 7) level = d.x + d.y;
    else if (kind == 8) {
        vec2 p = (uv0 - 0.5) * size;
        level = dot(p, p) == 0.0 ? 0.0 : fract(atan(p.x, -p.y) / 6.28318530718 + 1.0);
    } else if (kind == 9) level = fract(uv0.y * 8.0);
    else if (kind == 10) level = fract(uv0.x * 8.0);
    else if (kind >= 11) {
        vec2 cells = vec2(8.0, max(roundEven(8.0 * size.y / max(size.x, 1.0)), 1.0));
        vec2 cell = floor(uv0 * cells);
        int odd = (int(cell.x) + int(cell.y)) & 1;
        level = (fract(uv0.x * cells.x) + float(odd)) * 0.5;
    }
    return level;
}

// Each invocation reads only already materialized premultiplied pixels.
// Colour operators alone need straight RGB.
vec4 filter_stage(FilterPass op, vec2 pos) {
    vec2 dims = op.head.yz;
    float code = op.head.x;
    if (code == 7.0) return scale_canvas(op, pos / op.a.xy);
    if (code == 8.0) {
        vec2 uv0 = pos / dims + op.a.zw;
        if (op.head.w > 0.5) return canvas_linear(fract(uv0) * dims, dims, true);
        if (uv0.x < 0.0 || uv0.y < 0.0 || uv0.x > 1.0 || uv0.y > 1.0)
            return vec4(0.0, 0.0, 0.0, 0.0);
        return canvas_linear(uv0 * dims, dims, false);
    }
    if (code == 6.0) {
        vec2 at = floor(pos) + op.a.zw;
        if (at.x < 0.0 || at.y < 0.0 || at.x >= dims.x || at.y >= dims.y)
            return vec4(0.0, 0.0, 0.0, 0.0);
        return canvas_load(at, dims);
    }
    vec2 at = floor(pos);
    vec4 c = canvas_load(at, dims);
    if (code == 13.0) return c;
    if (code == 14.0) {
        int ch = int(op.a.x + 0.5);
        float v = ch == 0 ? dot(c.rgb, vec3(0.2126, 0.7152, 0.0722))
                : ch == 1 ? c.a
                : ch == 2 ? c.r
                : ch == 3 ? c.g
                : c.b;
        float m = v >= op.a.y ? 1.0 : 0.0;
        if (op.a.z > 0.0) m = clamp((v - (op.a.y - op.a.z * 0.5)) / op.a.z, 0.0, 1.0);
        if (op.a.w > 0.5) m = 1.0 - m;
        float out_a = clamp(op.b.a * m, 0.0, 1.0);
        return vec4(op.b.rgb * out_a, out_a);
    }
    if (code == 15.0) {
        if (op.c.z > 0.5) return vec4(0.0, 0.0, 0.0, 0.0);
        vec2 uv_m = (pos - (op.a.xy - op.a.zw)) / max(2.0 * op.a.zw, vec2(1e-6));
        float v = 0.0;
        if (uv_m.x >= 0.0 && uv_m.y >= 0.0 && uv_m.x <= 1.0 && uv_m.y <= 1.0) {
            vec4 s = aux_linear(uv_m * op.c.xy, op.c.xy);
            int ch = int(op.b.x + 0.5);
            v = ch == 0 ? luma709(s.rgb)
              : ch == 1 ? s.a
              : ch == 2 ? s.r
              : ch == 3 ? s.g
              : s.b;
        }
        float m = v >= op.b.y ? 1.0 : 0.0;
        if (op.b.z > 0.0) m = clamp((v - (op.b.y - op.b.z * 0.5)) / op.b.z, 0.0, 1.0);
        if (op.b.w > 0.5) m = 1.0 - m;
        if (op.head.w == 0.0) return c * m;
        ivec2 p = ivec2(clamp(at, vec2(0.0, 0.0), dims - 1.0));
        vec4 b = texelFetch(maskBase, p, 0);
        float before = b.a > 0.0 ? clamp(c.a / max(b.a, 1e-8), 0.0, 1.0) : 0.0;
        return b * clamp(before + (op.head.w == 1.0 ? m : -m), 0.0, 1.0);
    }
    if (code == 9.0) {
        vec4 around = canvas_load(at + vec2(1.0, 0.0), dims)
                    + canvas_load(at - vec2(1.0, 0.0), dims)
                    + canvas_load(at + vec2(0.0, 1.0), dims)
                    + canvas_load(at - vec2(0.0, 1.0), dims);
        vec3 sharp = c.rgb + (c.rgb * around.a - around.rgb * c.a) * op.a.x;
        return vec4(clamp(sharp, vec3(0.0), vec3(c.a)), c.a);
    }
    if (code == 5.0 || code == 10.0) {
        float m = code == 5.0 ? shape_coverage(op, pos / dims) : gradient_coverage(op, pos);
        if (op.head.w == 0.0) return c * m;
        ivec2 p = ivec2(clamp(at, vec2(0.0, 0.0), dims - 1.0));
        vec4 b = texelFetch(maskBase, p, 0);
        float before = b.a > 0.0 ? clamp(c.a / max(b.a, 1e-8), 0.0, 1.0) : 0.0;
        return b * clamp(before + (op.head.w == 1.0 ? m : -m), 0.0, 1.0);
    }
    if (code == 11.0) {
        vec4 sc = c.a > 0.0 ? vec4(c.rgb / c.a, c.a) : vec4(0.0, 0.0, 0.0, 0.0);
        vec2 uv_m = (pos / dims - 0.5) * op.a.yz + 0.5;
        vec4 m = aux_linear(uv_m * op.c.xy, op.c.xy);
        int mode = int(op.head.w + 0.5);
        float strength = op.a.x;
        vec3 rgb = sc.rgb;
        float a = sc.a;
        if (mode == 0) {
            vec3 weights = op.b.rgb / max(dot(op.b.rgb, vec3(1.0, 1.0, 1.0)), 1e-6);
            a = a * (1.0 - strength * (1.0 - dot(m.rgb, weights)));
        } else if (mode == 1) {
            a = a * (1.0 - strength * (1.0 - m.a));
        } else {
            vec3 tint = m.rgb * op.b.rgb;
            if (mode == 2) {
                rgb = rgb * (vec3(1.0 - strength * m.a) + tint * strength);
            } else if (mode == 3) {
                rgb = rgb + tint * strength;
            } else {
                rgb = rgb - tint * strength;
            }
        }
        vec4 clamped = clamp(vec4(rgb, a), 0.0, 1.0);
        return vec4(clamped.rgb * clamped.a, clamped.a);
    }
    if (code == 12.0) {
        vec4 sc = c.a > 0.0 ? vec4(c.rgb / c.a, c.a) : vec4(0.0, 0.0, 0.0, 0.0);
        int n = int(op.a.y + 0.5);
        int cols = int(op.a.z + 0.5);
        vec3 span = max(op.c.xyz - op.b.xyz, vec3(1e-6, 1e-6, 1e-6));
        vec3 t = clamp((sc.rgb - op.b.xyz) / span, 0.0, 1.0);
        vec3 coord = t * float(n - 1);
        ivec3 i0 = ivec3(floor(coord));
        ivec3 i1 = min(i0 + ivec3(1, 1, 1), ivec3(n - 1, n - 1, n - 1));
        vec3 f = coord - vec3(i0);
        vec3 c000 = lut_texel(i0.x, i0.y, i0.z, n, cols);
        vec3 c100 = lut_texel(i1.x, i0.y, i0.z, n, cols);
        vec3 c010 = lut_texel(i0.x, i1.y, i0.z, n, cols);
        vec3 c110 = lut_texel(i1.x, i1.y, i0.z, n, cols);
        vec3 c001 = lut_texel(i0.x, i0.y, i1.z, n, cols);
        vec3 c101 = lut_texel(i1.x, i0.y, i1.z, n, cols);
        vec3 c011 = lut_texel(i0.x, i1.y, i1.z, n, cols);
        vec3 c111 = lut_texel(i1.x, i1.y, i1.z, n, cols);
        vec3 c00 = mix(c000, c100, f.x);
        vec3 c10 = mix(c010, c110, f.x);
        vec3 c01 = mix(c001, c101, f.x);
        vec3 c11 = mix(c011, c111, f.x);
        vec3 c0 = mix(c00, c10, f.y);
        vec3 c1 = mix(c01, c11, f.y);
        vec3 graded = mix(c0, c1, f.z);
        vec4 clamped = clamp(vec4(mix(sc.rgb, graded, op.a.x), sc.a), 0.0, 1.0);
        return vec4(clamped.rgb * clamped.a, clamped.a);
    }
    if (code == 20.0) {
        float mode = op.head.w;
        float level;
        if (mode < 0.5) {
            level = luma_wipe_level(int(op.a.w), pos / dims, dims);
        } else {
            ivec2 p = ivec2(clamp(floor(pos), vec2(0.0, 0.0), dims - 1.0));
            vec4 m = texelFetch(maskBase, p, 0);
            vec3 mrgb = mode < 1.5 ? (m.rgb / max(m.a, 1e-6)) : m.rgb;
            level = luma709(mrgb);
        }
        level = clamp(op.a.z > 0.5 ? 1.0 - level : level, 0.0, 1.0);
        float shown;
        if (mode > 1.5) {
            shown = level;
        } else {
            float t = op.a.x * (1.0 + op.a.y);
            shown = op.a.y > 0.0 ? clamp((t - level) / op.a.y, 0.0, 1.0) : (level < t ? 1.0 : 0.0);
        }
        return c * shown;
    }
    c.rgb /= max(c.a, 1e-6);
    if (code == 4.0) c = correct_color(c, op.a, op.b, op.c, op.d);
    else c = key_pixel(c, uint(code), op.a, op.b, op.c);
    return vec4(c.rgb * c.a, c.a);
}

vec4 sample_canvas(vec2 st, vec2 dims, vec4 bounds) {
    vec2 a = bounds.xy * dims;
    vec2 b = (bounds.xy + bounds.zw) * dims;
    vec2 lo = floor(min(a, b) + 0.0001) + 0.5;
    vec2 hi = ceil(max(a, b) - 0.0001) - 0.5;
    vec4 c = canvas_linear(clamp(st * dims, lo, max(lo, hi)), dims, false);
    return vec4(c.rgb / max(c.a, 1e-6), c.a);
}

vec3 decodeYuvPoint(vec2 st) {
    ivec2 ysz = ivec2(l.width, l.height);
    ivec2 csz = max(ysz / 2, ivec2(1));
    vec2 uv_c = clamp(st, 0.0, 1.0);
    vec3 code = vec3(
        fetchPixel(ivec2(floor(uv_c * vec2(ysz))), ysz, false).r,
        fetchPixel(ivec2(floor(uv_c * vec2(csz))), csz, true).rg
    );
    float factor = l.kind == 3 ? 4.0 : 1.0;
    vec3 v = l.fullRange != 0 ? (code - factor * vec3(0, 128, 128)) / (l.kind == 3 ? 1023.0 : 255.0)
                              : (code / factor - vec3(16, 128, 128)) / vec3(219, 224, 224);
    vec4 m = l.matrix == 2 ? vec4(1.4020, -.34413629, -.71413629, 1.7720)
           : l.matrix == 3 ? vec4(1.4746, -.16455313, -.57135313, 1.8814)
                           : vec4(1.5748, -.18732427, -.46812427, 1.8556);
    return clamp(v.x + vec3(m.x * v.z, dot(m.yz, v.yz), m.w * v.y), 0.0, 1.0);
}

vec4 tap_layer_premul(vec2 t, vec2 size, vec2 tap_lo, vec2 tap_hi, bool is_canvas, bool src_premul, bool yuv_point) {
    vec2 tc = clamp(t, tap_lo, tap_hi);
    if (is_canvas) return canvas_load(tc, size);
    if (l.kind == 1 || l.kind == 6) {
        vec4 c = fetchPixel(ivec2(tc), ivec2(l.width, l.height), false);
        return src_premul ? c : vec4(c.rgb * c.a, c.a);
    }
    vec2 uvt = (tc + 0.5) / size;
    return vec4(yuv_point ? decodeYuvPoint(uvt) : decodeYuv(uvt), 1.0);
}

// Resample a filtered canvas or direct texture surface (rcode: 1 point, 2 bicubic,
// 3 lanczos, 4 area with reach > 0.5), returning premultiplied RGBA.
// Uses a single nested loop and one tap_layer_premul call site so software
// Vulkan drivers (lavapipe) do not inline fetchPixel/decodeYuv multiple times.
vec4 resample_layer(vec2 at, vec2 reach, vec2 size, vec2 tap_lo, vec2 tap_hi, uint rcode, bool is_canvas, bool src_premul) {
    bool is_point = rcode == 1u;
    bool is_area = rcode == 4u;
    bool yuv_point = is_point && !is_canvas && (l.kind == 2 || l.kind == 3);
    int taps = rcode == 3u ? 3 : 2;
    float method = rcode == 3u ? 3.0 : 2.0;
    vec2 lo = at - reach, hi = at + reach;
    vec2 texels = at - 0.5;
    vec2 base = floor(texels);
    vec2 f = texels - base;
    vec2 first = is_point ? floor(at) : (is_area ? floor(lo) : base + float(1 - taps));
    vec2 total = max(ceil(hi) - first, vec2(1.0));
    ivec2 count = is_point ? ivec2(1)
                : (is_area ? clamp(ivec2(min(total, vec2(64.0))), ivec2(1), ivec2(64)) : ivec2(2 * taps));
    bool wide_x = is_area && total.x > 64.0;
    bool wide_y = is_area && total.y > 64.0;
    vec2 stride = max(hi - lo, vec2(1e-6)) / vec2(count);
    vec4 sum = vec4(0.0);
    float weight = 0.0;
    for (int j = 0; j < count.y; ++j) {
        float y = wide_y ? floor(lo.y + (float(j) + 0.5) * stride.y) : (first.y + float(j));
        float wy = is_point ? 1.0
                 : (is_area ? (wide_y ? stride.y : (min(y + 1.0, hi.y) - max(y, lo.y)))
                            : kernel_weight(float(j + 1 - taps) - f.y, method));
        for (int i = 0; i < count.x; ++i) {
            float x = wide_x ? floor(lo.x + (float(i) + 0.5) * stride.x) : (first.x + float(i));
            float wx = is_point ? 1.0
                     : (is_area ? (wide_x ? stride.x : (min(x + 1.0, hi.x) - max(x, lo.x)))
                                : kernel_weight(float(i + 1 - taps) - f.x, method));
            float w = wx * wy;
            sum += tap_layer_premul(vec2(x, y), size, tap_lo, tap_hi, is_canvas, src_premul, yuv_point) * w;
            weight += w;
        }
    }
    vec4 c = sum / max(weight, 1e-6);
    if (is_point || is_area) return c;
    float alpha = clamp(c.a, 0.0, 1.0);
    return vec4(clamp(c.rgb, 0.0, alpha), alpha);
}

void main() {
    uint flags = l.flags;
    // Filter-stage passes always bind the ENABLE_RESAMPLE == 0 pipeline, so
    // resample pipelines drop filter_stage completely at specialization time.
    if (LAYER_MODE == 6u) {
        color = filter_stage(effects[l.fxIndex].stage, gl_FragCoord.xy);
        return;
    }
    if (LAYER_MODE >= 1u && LAYER_MODE <= 4u) {
        vec4 pcol = read_picture(l.crop.xy + uv * l.crop.zw, gl_FragCoord.x);
        if ((flags & 8192u) != 0u) {
            float alpha = clamp(pcol.a, 0.0, 1.0);
            pcol = vec4(clamp(pcol.rgb, 0.0, alpha), alpha) * l.opacity;
        } else {
            float alpha = clamp(pcol.a, 0.0, 1.0) * l.opacity;
            pcol = vec4(pcol.rgb * alpha, alpha);
        }
        if ((flags & 256u) != 0u) pcol.rgb += 1.0 - pcol.a;
        color = pcol;
        return;
    }
    if (LAYER_MODE == 0u && ENABLE_RESAMPLE == 0u && (flags & 4096u) != 0u) {
        color = filter_stage(effects[l.fxIndex].stage, gl_FragCoord.xy);
        return;
    }
    vec2 local_uv = uv;
    vec2 dims = l.dst.zw;
    vec2 raw_pic_uv = local_uv;
    vec2 picture_uv = local_uv;
    float inset = 1.0;
    if ((flags & 128u) != 0u) {
        vec4 rect = effects[l.fxIndex].picture;
        vec4 edges = vec4(rect.xy, rect.xy + rect.zw);
        if (edges.x * dims.x <= 0.001) edges.x = -1e9;
        if (edges.y * dims.y <= 0.001) edges.y = -1e9;
        if ((1.0 - edges.z) * dims.x <= 0.001) edges.z = 1e9;
        if ((1.0 - edges.w) * dims.y <= 0.001) edges.w = 1e9;
        inset = window_coverage(local_uv, edges);
        raw_pic_uv = (local_uv - rect.xy) / max(rect.zw, 1e-8);
        picture_uv = clamp(raw_pic_uv, 0.0, 1.0);
    }
    uint rcode = ENABLE_RESAMPLE != 0u ? ((flags >> 14u) & 7u) : 0u;
    vec2 dst_uv = vec2(0.0);
    if (ENABLE_RESAMPLE != 0u && rcode == 4u) {
        dst_uv = fwidth(l.crop.xy + raw_pic_uv * l.crop.zw);
    }
    vec2 st = l.crop.xy + picture_uv * l.crop.zw;
    bool premul_in = (flags & 9216u) == 8192u;
    vec4 col;
    bool is_canvas = (flags & 1024u) != 0u;
    bool do_resample = false;
    vec2 rsize = vec2(0.0), r_at = vec2(0.0), r_reach = vec2(0.0), r_lo = vec2(0.0), r_hi = vec2(0.0);
    if (ENABLE_RESAMPLE != 0u && rcode != 0u && (is_canvas || l.kind == 1 || l.kind == 2 || l.kind == 3 || l.kind == 6)) {
        rsize = is_canvas ? effects[l.fxIndex].stage.head.yz : vec2(float(l.width), float(l.height));
        if (rsize.x >= 1.0 && rsize.y >= 1.0) {
            vec2 a = l.crop.xy * rsize;
            vec2 b = (l.crop.xy + l.crop.zw) * rsize;
            r_lo = clamp(floor(min(a, b) + 0.0001), vec2(0.0), rsize - 1.0);
            r_hi = clamp(max(r_lo, ceil(max(a, b) - 0.0001) - 1.0), vec2(0.0), rsize - 1.0);
            r_at = clamp(st * rsize, r_lo + 0.5, r_hi + 0.5);
            r_reach = clamp(0.5 * dst_uv * rsize, vec2(0.0), rsize);
            if (rcode == 4u && r_reach.x <= 0.5 && r_reach.y <= 0.5) {
                // Reuse the existing bilinear path below (no duplicate samplePlane/decodeYuv).
                st = r_at / rsize;
            } else {
                do_resample = true;
            }
        } else {
            do_resample = true;
        }
    }
    if (ENABLE_RESAMPLE != 0u && do_resample) {
        col = (inset > 0.0 && rsize.x >= 1.0 && rsize.y >= 1.0)
            ? resample_layer(r_at, r_reach, rsize, r_lo, r_hi, rcode, is_canvas, premul_in)
            : vec4(0.0);
        premul_in = true;
    } else if (is_canvas) {
        col = sample_canvas(st, effects[l.fxIndex].stage.head.yz, l.crop);
    } else {
        col = read_picture(st, gl_FragCoord.x);
    }
    // Uniform for the draw. Ordinary layers need only the decoded sample
    // and the pipeline's premultiplied blend equation.
    if ((flags & 3839u) == 0u && l.radius <= 0.0) {
        if (premul_in) {
            float alpha = clamp(col.a, 0.0, 1.0);
            col = vec4(clamp(col.rgb, 0.0, alpha), alpha) * l.opacity;
        } else {
            float alpha = clamp(col.a, 0.0, 1.0) * l.opacity;
            col = vec4(col.rgb * alpha, alpha);
        }
        if ((flags & 256u) != 0u) col.rgb += 1.0 - col.a;
        color = col;
        return;
    }

    // Source filters operate on straight decoded colour, before item style.
    if (premul_in && (flags & 7u) != 0u) {
        col = col.a > 0.0 ? vec4(col.rgb / max(col.a, 1e-6), col.a) : vec4(0.0);
    }
    if ((flags & 1088u) == 64u && st.y >= 0.75) col = vec4(1.0, 1.0, 1.0, 1.0);
    if ((flags & 7u) != 0u) {
        if ((flags & 8u) != 0u) col = correct_color(col, effects[l.fxIndex].correction, effects[l.fxIndex].hue, effects[l.fxIndex].multiply, effects[l.fxIndex].add);
        uint mode = flags & 3u;
        if (mode != 0u) col = key_pixel(col, mode, effects[l.fxIndex].key_color, effects[l.fxIndex].key_range, effects[l.fxIndex].key_adjust);
        if ((flags & 12u) == 4u) col = correct_color(col, effects[l.fxIndex].correction, effects[l.fxIndex].hue, effects[l.fxIndex].multiply, effects[l.fxIndex].add);
    }
    col.a = clamp(col.a, 0.0, 1.0);
    if (premul_in && (flags & 7u) == 0u) col.rgb = clamp(col.rgb, 0.0, col.a);
    else col.rgb *= col.a;
    if ((flags & 128u) != 0u) {
        col *= inset;
        col += effects[l.fxIndex].background * (1.0 - col.a);
    }
    if (l.radius > 0.0 || (flags & 560u) != 0u) {
        vec2 p = (local_uv - 0.5) * dims;
        vec2 extent = 0.5 * dims;
        float r = l.radius;
        if ((flags & 512u) != 0u) r = corner_at(p, effects[l.fxIndex].corners);
        float d = box_distance(p, extent, r);
        float inside = coverage(d);
        if ((flags & 32u) != 0u) {
            vec2 offset_px = vec2(effects[l.fxIndex].offset_x, effects[l.fxIndex].offset_y);
            if ((flags & 512u) != 0u) r = corner_at(p - offset_px, effects[l.fxIndex].corners);
            float shifted = box_distance(p - offset_px, extent, r);
            col *= shadow_alpha(shifted, effects[l.fxIndex].width) * (1.0 - inside);
        } else {
            if ((flags & 16u) != 0u) col = mix(effects[l.fxIndex].border, col, coverage(d + effects[l.fxIndex].width));
            col *= inside;
        }
    }
    if ((flags & 2048u) != 0u) {
        col *= parent_coverage(local_uv, effects[l.fxIndex].clip_x, effects[l.fxIndex].clip_y,
            effects[l.fxIndex].clip_radius, effects[l.fxIndex].clip_window);
    }
    col *= l.opacity;
    if ((flags & 256u) != 0u) col.rgb += 1.0 - col.a;
    color = col;
}
