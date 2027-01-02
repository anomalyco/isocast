#include <metal_stdlib>
using namespace metal;

struct FilterPass {
    float4 head, a, b, c, d, e, f;
};

// See compositor.ShaderParams for the shared bit assignments and units.
struct LayerEffects {
    uint flags;
    float width;
    float offset_x;
    float offset_y;
    float4 border;
    float4 background;
    float4 picture;
    float4 correction;
    float4 hue;
    float4 multiply;
    float4 add;
    float4 key_color;
    float4 key_range;
    float4 key_adjust;
    float4 corners;
    FilterPass stage;
    float4 clip_x, clip_y, clip_radius, clip_window;
};

struct LayerUniforms {
    float4 dst_px;        // x, y, w, h in render-target pixels
    float4 src_uv;        // u, v, uw, vh in [0, 1]
    float4 solid_rgba;    // solid fill color
    float2 canvas_px;     // render-target width, height
    float  corner_radius; // pixels in render-target space
    float  opacity;
    float  rotation_rad;
    uint   kind;          // 0=Solid, 1=Rgb, 2=Nv12, 3=P010, 4=Ramp10Bit, 5=TestPattern
    uint   matrix;        // 0=Rgb, 1=Bt709, 2=Bt601, 3=Bt2020Ncl
    uint   range;         // 0=Limited, 1=Full
    uint   frame_lo;
    uint   frame_hi;
    uint   seed;
    uint   filter_tag;
    LayerEffects fx;
};

struct PackParams {
    uint width;
    uint height;
    uint matrix;      // 0=Rgb, 1=Bt709, 2=Bt601, 3=Bt2020Ncl
    uint range;       // 0=Limited, 1=Full
    uint siting;      // 0=Left, 1=Center, 2=TopLeft
    uint is_10bit;    // 0=8-bit, 1=10-bit P010 (code << 6)
    uint key_fill;    // 0=None, 1=Fill, 2=KeyAlpha
    uint pad0;
};

struct ScaleParams {
    uint src_width;
    uint src_height;
    uint dst_width;
    uint dst_height;
    uint filter_mode; // 0=Bilinear, 1=Area, 2=Lanczos3
    uint transfer;    // 0=Srgb, 1=Bt709, 2=Pq, 3=Hlg, 4=Linear
    uint pad0;
    uint pad1;
};

struct VSOut {
    float4 pos    [[position]];
    float2 uv;
};

struct FullVSOut {
    float4 pos [[position]];
    float2 uv;
};

vertex VSOut vs_quad(uint vid [[vertex_id]], constant LayerUniforms &u [[buffer(0)]]) {
    constexpr float2 kCorner[6] = {
        float2(0.0f, 0.0f), float2(1.0f, 0.0f), float2(0.0f, 1.0f),
        float2(1.0f, 0.0f), float2(1.0f, 1.0f), float2(0.0f, 1.0f),
    };
    float2 p = kCorner[vid];
    // Grow geometry without stretching the local mask or source UVs.
    uint flags = u.fx.flags;
    float margin = u.corner_radius > 0.0f || (flags & 528u) != 0u ? 2.0f : 0.0f;
    if ((flags & 32u) != 0u) {
        margin = 2.0f + 1.5f * u.fx.width + max(abs(u.fx.offset_x), abs(u.fx.offset_y));
    }
    p += (2.0f * p - 1.0f) * margin / max(u.dst_px.zw, 0.0001f);
    float2 local_px = (p - 0.5f) * u.dst_px.zw;
    float c = cos(u.rotation_rad);
    float s = sin(u.rotation_rad);
    float2 rot_px = float2(local_px.x * c - local_px.y * s,
                           local_px.x * s + local_px.y * c);
    float2 center_px = u.dst_px.xy + u.dst_px.zw * 0.5f;
    float2 pos_px = center_px + rot_px;

    float2 inv_canvas = 1.0f / max(u.canvas_px, float2(1.0f));
    float ndc_x = pos_px.x * inv_canvas.x * 2.0f - 1.0f;
    float ndc_y = 1.0f - pos_px.y * inv_canvas.y * 2.0f;

    VSOut o;
    o.pos = float4(ndc_x, ndc_y, 0.0f, 1.0f);
    o.uv = p;
    return o;
}

vertex FullVSOut vs_fullscreen(uint vid [[vertex_id]]) {
    constexpr float2 kUv[3] = {
        float2(0.0f, 0.0f),
        float2(2.0f, 0.0f),
        float2(0.0f, 2.0f),
    };
    float2 uv = kUv[vid];
    FullVSOut o;
    o.uv = uv;
    o.pos = float4(uv.x * 2.0f - 1.0f, 1.0f - uv.y * 2.0f, 0.0f, 1.0f);
    return o;
}

// --- YCbCr <-> RGB matrices (BT.709, BT.601, BT.2020Ncl) ---
static inline float3 ycbcr_to_rgb(float y, float cb, float cr, uint matrix) {
    float r, g, b;
    if (matrix == 2u) {
        // BT.601
        r = y + 1.4020f * cr;
        g = y - 0.34413629f * cb - 0.71413629f * cr;
        b = y + 1.7720f * cb;
    } else if (matrix == 3u) {
        // BT.2020 NCL
        r = y + 1.4746f * cr;
        g = y - 0.16455313f * cb - 0.57135313f * cr;
        b = y + 1.8814f * cb;
    } else {
        // BT.709 (default)
        r = y + 1.5748f * cr;
        g = y - 0.18732427f * cb - 0.46812427f * cr;
        b = y + 1.8556f * cb;
    }
    return clamp(float3(r, g, b), 0.0f, 1.0f);
}

static inline float rgb_to_y(float3 c, uint matrix) {
    if (matrix == 2u) return 0.2990f * c.r + 0.5870f * c.g + 0.1140f * c.b;
    if (matrix == 3u) return 0.2627f * c.r + 0.6780f * c.g + 0.0593f * c.b;
    return 0.2126f * c.r + 0.7152f * c.g + 0.0722f * c.b;
}

static inline float2 rgb_to_cbcr(float3 c, uint matrix) {
    float y = rgb_to_y(c, matrix);
    if (matrix == 2u) return float2((c.b - y) * (1.0f / 1.7720f), (c.r - y) * (1.0f / 1.4020f));
    if (matrix == 3u) return float2((c.b - y) * (1.0f / 1.8814f), (c.r - y) * (1.0f / 1.4746f));
    return float2((c.b - y) * (1.0f / 1.8556f), (c.r - y) * (1.0f / 1.5748f));
}

static inline float pack_y_val(float y, uint is_10bit, uint range) {
    y = clamp(y, 0.0f, 1.0f);
    if (is_10bit != 0u) {
        uint code = (range == 1u)
            ? uint(clamp(rint(1023.0f * y), 0.0f, 1023.0f))
            : uint(clamp(rint(64.0f + 876.0f * y), 64.0f, 940.0f));
        return float(code << 6) * (1.0f / 65535.0f);
    }
    if (range == 1u) {
        return clamp(rint(255.0f * y), 0.0f, 255.0f) * (1.0f / 255.0f);
    }
    return clamp(rint(16.0f + 219.0f * y), 16.0f, 235.0f) * (1.0f / 255.0f);
}

static inline float2 pack_uv_val(float2 cbcr, uint is_10bit, uint range) {
    cbcr = clamp(cbcr, -0.5f, 0.5f);
    if (is_10bit != 0u) {
        uint2 code = (range == 1u)
            ? uint2(clamp(rint(512.0f + 1023.0f * cbcr), 0.0f, 1023.0f))
            : uint2(clamp(rint(512.0f + 896.0f * cbcr), 64.0f, 960.0f));
        return float2(float(code.x << 6), float(code.y << 6)) * (1.0f / 65535.0f);
    }
    if (range == 1u) {
        return clamp(rint(128.0f + 255.0f * cbcr), 0.0f, 255.0f) * (1.0f / 255.0f);
    }
    return clamp(rint(128.0f + 224.0f * cbcr), 16.0f, 240.0f) * (1.0f / 255.0f);
}

// --- Transfer functions for linear-light downscaling ---
static inline float srgb_to_linear_ch(float v) {
    v = clamp(v, 0.0f, 1.0f);
    return (v <= 0.04045f) ? (v / 12.92f) : pow((v + 0.055f) / 1.055f, 2.4f);
}

static inline float linear_to_srgb_ch(float v) {
    v = clamp(v, 0.0f, 1.0f);
    return (v <= 0.0031308f) ? (v * 12.92f) : (1.055f * pow(v, 1.0f / 2.4f) - 0.055f);
}

static inline float bt709_to_linear_ch(float v) {
    v = clamp(v, 0.0f, 1.0f);
    return (v < 0.081f) ? (v / 4.5f) : pow((v + 0.099f) / 1.099f, 1.0f / 0.45f);
}

static inline float linear_to_bt709_ch(float v) {
    v = clamp(v, 0.0f, 1.0f);
    return (v < 0.018f) ? (4.5f * v) : (1.099f * pow(v, 0.45f) - 0.099f);
}

static inline float3 to_linear(float3 c, uint transfer) {
    if (transfer == 4u) return c;
    if (transfer == 0u) return float3(srgb_to_linear_ch(c.r), srgb_to_linear_ch(c.g), srgb_to_linear_ch(c.b));
    if (transfer == 1u) return float3(bt709_to_linear_ch(c.r), bt709_to_linear_ch(c.g), bt709_to_linear_ch(c.b));
    // PQ / HLG: preserve signal energy directly when unspecified or nonlinear HDR
    return c;
}

static inline float3 from_linear(float3 c, uint transfer) {
    if (transfer == 4u) return c;
    if (transfer == 0u) return float3(linear_to_srgb_ch(c.r), linear_to_srgb_ch(c.g), linear_to_srgb_ch(c.b));
    if (transfer == 1u) return float3(linear_to_bt709_ch(c.r), linear_to_bt709_ch(c.g), linear_to_bt709_ch(c.b));
    return c;
}

constant uint kTpGlyphLo[42] = {
        0x0u, 0x239ace2eu, 0x8421184u, 0x1041062eu, 0x2211105fu, 0x5f928c2u, 0x2210fa1fu,
        0x231f4106u, 0x1082083fu, 0x2317462eu, 0x417c62eu, 0x231fc62eu, 0x231f463eu, 0x2308422eu,
        0x2518c65cu, 0x210f421fu, 0x210f421fu, 0x231bc22eu, 0x231fc631u, 0x842108eu, 0x24210847u,
        0x254c5251u, 0x21084210u, 0x231ad771u, 0x233ae631u, 0x2318c62eu, 0x210f463eu, 0x2558c62eu,
        0x254f463eu, 0x217420fu, 0x842109fu, 0x2318c631u, 0x1518c631u, 0x2b5ac631u, 0x22a22a31u,
        0x8454631u, 0x2082083fu, 0x18c03180u, 0x18000000u, 0xf8000u, 0x84f9080u, 0x41062eu
    };
constant uint kTpGlyphHi[42] = {
        0x0u, 0xeu, 0xeu, 0x1fu, 0xeu, 0x2u, 0xeu,
        0xeu, 0x8u, 0xeu, 0xcu, 0x11u, 0x1eu, 0xeu,
        0x1cu, 0x1fu, 0x10u, 0xfu, 0x11u, 0xeu, 0xcu,
        0x11u, 0x1fu, 0x11u, 0x11u, 0xeu, 0x10u, 0xdu,
        0x11u, 0x1eu, 0x4u, 0xeu, 0x4u, 0xau, 0x11u,
        0x4u, 0x1fu, 0x0u, 0xcu, 0x0u, 0x0u, 0x4u
    };
static inline uint tp_glyph_row(uint code, uint r) {
    uint idx = min(code, 41u);
    return (r < 6u) ? ((kTpGlyphLo[idx] >> (r * 5u)) & 31u) : kTpGlyphHi[idx];
}

static inline uint tp_char_at(uint line, uint col, uint label_len, uint w0, uint w1, uint w2, uint frame_lo, uint total_ms) {
    if (line == 0u) {
        if (col >= label_len || col >= 13u) return 0u;
        if (col < 4u) return (w0 >> (col * 6u)) & 63u;
        if (col < 8u) return (w1 >> ((col - 4u) * 6u)) & 63u;
        return (w2 >> ((col - 8u) * 6u)) & 63u;
    }
    if (line == 1u) {
        if (col == 0u) return 16u; // F
        if (col == 1u) return 28u; // R
        if (col == 2u) return 11u; // A
        if (col == 3u) return 23u; // M
        if (col == 4u) return 15u; // E
        if (col == 5u) return 0u;  // ' '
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
        if (col == 0u) return 30u; // T
        if (col == 1u) return 40u; // +
        if (col == 2u) return 1u + (hrs / 10u);
        if (col == 3u) return 1u + (hrs % 10u);
        if (col == 4u) return 37u; // :
        if (col == 5u) return 1u + (mins / 10u);
        if (col == 6u) return 1u + (mins % 10u);
        if (col == 7u) return 37u; // :
        if (col == 8u) return 1u + (secs / 10u);
        if (col == 9u) return 1u + (secs % 10u);
        if (col == 10u) return 38u; // .
        if (col == 11u) return 1u + (ms / 100u);
        if (col == 12u) return 1u + ((ms / 10u) % 10u);
        if (col == 13u) return 1u + (ms % 10u);
    }
    return 0u;
}

static inline float3 tp_bar_rgb(uint ix, uint src_w, uint shift) {
    constexpr float k75 = 191.0f / 255.0f;
    constexpr float3 kBars[8] = {
        float3(k75, k75, k75),
        float3(k75, k75, 0.0f),
        float3(0.0f, k75, k75),
        float3(0.0f, k75, 0.0f),
        float3(k75, 0.0f, k75),
        float3(k75, 0.0f, 0.0f),
        float3(0.0f, 0.0f, k75),
        float3(0.0f, 0.0f, 0.0f),
    };
    uint bar = min((((ix + shift) % src_w) * 8u) / src_w, 7u);
    return kBars[bar];
}

static inline float3 tp_texel(uint ix, uint iy, uint src_w, uint src_h, uint shift, bool flash,
                              uint s, uint orig, uint box_w, uint box_h,
                              uint label_len, uint w0, uint w1, uint w2, uint frame_lo, uint total_ms) {
    uint band = src_h / 4u;
    if (iy >= src_h - band) return flash ? float3(1.0f) : float3(0.0f);
    if (ix >= orig && ix < orig + box_w && iy >= orig && iy < orig + box_h) {
        uint pad = 2u * s;
        if (ix >= orig + pad && iy >= orig + pad) {
            uint gx = ix - (orig + pad);
            uint gy = iy - (orig + pad);
            uint adv = 6u * s;
            uint lh = 9u * s;
            uint line = gy / lh;
            uint gy_in = gy - line * lh;
            uint col = gx / adv;
            uint gx_in = gx - col * adv;
            if (line < 3u && gy_in < 7u * s && gx_in < 5u * s) {
                uint ch = tp_char_at(line, col, label_len, w0, w1, w2, frame_lo, total_ms);
                uint bits = tp_glyph_row(ch, gy_in / s);
                if ((bits & (16u >> (gx_in / s))) != 0u) return float3(1.0f);
            }
        }
        return float3(0.0f);
    }
    return tp_bar_rgb(ix, src_w, shift);
}

static inline float3 eval_test_pattern_rust(float2 uv, uint frame_lo, uint frame_hi, uint seed, float4 meta) {
    uint p0 = uint(meta.x);
    uint fps = max((p0 >> 14) & 511u, 1u);
    uint src_w = max(p0 & 16383u, 1u);
    uint p1 = uint(meta.y);
    uint src_h = max(p1 & 16383u, 1u);
    uint label_len = (p1 >> 14) & 31u;
    bool flash = ((p1 >> 19) & 1u) != 0u;
    uint w0 = uint(meta.z);
    uint w1 = uint(meta.w);
    uint period = 4u * fps;
    uint hi_mod = ((0xFFFFFFFFu % period) + 1u) % period;
    uint phase = ((frame_hi % period) * hi_mod + (frame_lo % period)) % period;
    uint shift = ((phase * src_w) / period) % src_w;
    uint s = max(src_h / 120u, 1u);
    uint longest = max(label_len, 14u);
    uint orig = 4u * s;
    uint box_w = longest * (6u * s) + 4u * s - s;
    uint box_h = 3u * (9u * s) + 4u * s - 2u * s;
    uint band = src_h / 4u;
    float2 tc = clamp(uv * float2(float(src_w), float(src_h)) - 0.5f,
                      float2(0.0f), float2(float(src_w - 1u), float(src_h - 1u)));
    uint ix0 = uint(floor(tc.x));
    uint iy0 = uint(floor(tc.y));
    uint ix1 = min(ix0 + 1u, src_w - 1u);
    uint iy1 = min(iy0 + 1u, src_h - 1u);
    float fx = tc.x - float(ix0);
    float fy = tc.y - float(iy0);
    if (iy0 >= src_h - band) return flash ? float3(1.0f) : float3(0.0f);
    if (iy1 < src_h - band && (iy1 < orig || iy0 >= orig + box_h || ix1 < orig || ix0 >= orig + box_w)) {
        float3 b0 = tp_bar_rgb(ix0, src_w, shift);
        if (fx < 1e-4f) return b0;
        return mix(b0, tp_bar_rgb(ix1, src_w, shift), fx);
    }
    uint total_ms = (frame_lo / fps) * 1000u + ((frame_lo % fps) * 1000u) / fps;
    if (fx < 1e-4f && fy < 1e-4f) {
        return tp_texel(ix0, iy0, src_w, src_h, shift, flash, s, orig, box_w, box_h, label_len, w0, w1, seed, frame_lo, total_ms);
    }
    float3 c00 = tp_texel(ix0, iy0, src_w, src_h, shift, flash, s, orig, box_w, box_h, label_len, w0, w1, seed, frame_lo, total_ms);
    float3 c10 = tp_texel(ix1, iy0, src_w, src_h, shift, flash, s, orig, box_w, box_h, label_len, w0, w1, seed, frame_lo, total_ms);
    float3 c01 = tp_texel(ix0, iy1, src_w, src_h, shift, flash, s, orig, box_w, box_h, label_len, w0, w1, seed, frame_lo, total_ms);
    float3 c11 = tp_texel(ix1, iy1, src_w, src_h, shift, flash, s, orig, box_w, box_h, label_len, w0, w1, seed, frame_lo, total_ms);
    return mix(mix(c00, c10, fx), mix(c01, c11, fx), fy);
}

// --- Deterministic TestPattern generator (8 scrolling color bars + 16x4 binary block code + marker) ---
static inline float3 eval_test_pattern(float2 uv, uint frame_lo, uint frame_hi, uint seed, float4 meta) {
    if ((uint(meta.x + 0.5f) >> 14) != 0u) return eval_test_pattern_rust(uv, frame_lo, frame_hi, seed, meta);
    constexpr float3 kBars[8] = {
        float3(0.75f, 0.75f, 0.75f), // white
        float3(0.75f, 0.75f, 0.00f), // yellow
        float3(0.00f, 0.75f, 0.75f), // cyan
        float3(0.00f, 0.75f, 0.00f), // green
        float3(0.75f, 0.00f, 0.75f), // magenta
        float3(0.75f, 0.00f, 0.00f), // red
        float3(0.00f, 0.00f, 0.75f), // blue
        float3(0.00f, 0.00f, 0.00f), // black
    };
    float shift = float(frame_lo % 240u) * (1.0f / 240.0f);
    float sx = fract(uv.x + shift);
    uint bar = min(uint(sx * 8.0f), 7u);
    float3 col = kBars[bar];

    // Bottom 15%: moving marker on black rail
    if (uv.y >= 0.85f) {
        float mx = (float(frame_lo % 60u) + 0.5f) / 60.0f;
        float on = (abs(uv.x - mx) < (1.0f / 60.0f)) ? 0.91f : 0.09f;
        return float3(on);
    }

    // Top-left 16x4 binary block code in [0.04..0.52] x [0.04..0.28]
    if (uv.x >= 0.04f && uv.x < 0.52f && uv.y >= 0.04f && uv.y < 0.28f) {
        uint bx = min(uint(((uv.x - 0.04f) / 0.48f) * 16.0f), 15u);
        uint by = min(uint(((uv.y - 0.04f) / 0.24f) * 4.0f), 3u);
        uint word = 0u;
        if (by == 0u)      word = frame_lo & 0xFFFFu;
        else if (by == 1u) word = (frame_lo >> 16) & 0xFFFFu;
        else if (by == 2u) word = seed & 0xFFFFu;
        else               word = ((frame_lo ^ frame_hi ^ seed) & 0xFFu) | (0xA5u << 8);
        uint bit = (word >> bx) & 1u;
        float level = (bit != 0u) ? (232.0f / 255.0f) : (24.0f / 255.0f);
        return float3(level);
    }
    return col;
}

float box_distance(float2 p, float2 extent, float radius_px) {
    float r = min(radius_px, min(extent.x, extent.y));
    float2 q = abs(p) - extent + r;
    return min(max(q.x, q.y), 0.0f) + length(max(q, 0.0f)) - r;
}

float coverage(float d) {
    return clamp(0.5f - d / max(fwidth(d), 0.0001f), 0.0f, 1.0f);
}

// Gaussian CDF along the rounded-box normal, sigma = blur / 2.
float shadow_alpha(float d, float blur) {
    if (blur <= 0.0f) return coverage(d);
    float x = d / (max(0.5f * blur, 0.01f) * 1.41421356f);
    float a = min(abs(x), 5.0f);
    float t = 1.0f + a * (0.278393f + a * (0.230389f + a * (0.000972f + a * 0.078108f)));
    float t2 = t * t;
    return 0.5f - 0.5f * sign(x) * (1.0f - 1.0f / (t2 * t2));
}

float luma709(float3 rgb) {
    return dot(rgb, float3(0.2126f, 0.7152f, 0.0722f));
}

float3 adjust_color(float3 rgb, float4 p) {
    float3 lifted = pow(max(rgb, float3(0.0f, 0.0f, 0.0f)), p.xxx);
    return (lifted - 0.5f) * p.y + 0.5f + p.z;
}

float4 correct_color(float4 c, float4 correction, float4 hue, float4 multiply, float4 add_rgb) {
    float3 rgb = adjust_color(c.rgb, correction);
    float y = luma709(rgb);
    rgb = mix(float3(y, y, y), rgb, correction.w);
    float3 h = hue.xyz;
    rgb = float3(dot(h, rgb), dot(h.zxy, rgb), dot(h.yzx, rgb));
    rgb = rgb * multiply.rgb + add_rgb.rgb;
    return clamp(float4(rgb, c.a * multiply.a * hue.w), 0.0f, 1.0f);
}

float4 key_pixel(float4 c, uint mode, float4 key_color, float4 key_range, float4 key_adjust) {
    float4 k = key_color;
    float y = luma709(c.rgb);
    if (mode == 3u) {
        float below = k.y > 0.0f ? smoothstep(0.0f, max(k.y, 1e-8f), k.x - y) : step(y, k.x);
        float above = k.w > 0.0f ? smoothstep(0.0f, max(k.w, 1e-8f), y - k.z) : step(k.z, y);
        return float4(c.rgb, c.a * below * above);
    }
    float4 limits = key_range;
    float3 rgb = c.rgb;
    float d;
    if (mode == 1u) {
        float2 ch = float2((rgb.b - y) / 1.8556f, (rgb.r - y) / 1.5748f);
        d = distance(ch, k.xy);
        float spill = 1.0f - smoothstep(limits.x, limits.x + limits.y + limits.z, d);
        float len = length(k.xy);
        if (len > 0.0001f) {
            float2 dir = k.xy / max(len, 0.0001f);
            ch -= dir * max(dot(ch, dir), 0.0f) * spill;
        }
        float r = y + 1.5748f * ch.y;
        float b = y + 1.8556f * ch.x;
        rgb = float3(r, (y - 0.2126f * r - 0.0722f * b) / 0.7152f, b);
    } else {
        d = distance(rgb, k.rgb);
    }
    float keep = smoothstep(limits.x, limits.x + limits.y, d);
    return clamp(float4(adjust_color(rgb, key_adjust), c.a * keep * limits.w), 0.0f, 1.0f);
}

float4 read_picture(float2 st, float screen_x, constant LayerUniforms &u, texture2d<float> tex0, texture2d<float> tex1) {
    if (u.kind == 1u || u.kind == 2u || u.kind == 3u) {
        float2 a = u.src_uv.xy;
        float2 b = u.src_uv.xy + u.src_uv.zw;
        float2 lo = min(a, b);
        float2 hi = max(a, b);
        float2 dims = max(float2(float(tex0.get_width()), float(tex0.get_height())), float2(1.0f));
        float2 half_texel = 0.5f / dims;
        float2 mid = 0.5f * (lo + hi);
        st = clamp(st, min(lo + half_texel, mid), max(hi - half_texel, mid));
    }
    float4 col = float4(0.0f, 0.0f, 0.0f, 1.0f);
    if (u.kind == 0u) {
        col = u.solid_rgba;
    } else if (u.kind == 1u) {
        constexpr sampler s(filter::linear, address::clamp_to_edge);
        col = tex0.sample(s, st);
    } else if (u.kind == 2u) {
        constexpr sampler s(filter::linear, address::clamp_to_edge);
        float y_raw = tex0.sample(s, st).r * 255.0f;
        float2 uv_raw = tex1.sample(s, st).rg * 255.0f;
        float y, cb, cr;
        if (u.range == 1u) {
            y  = y_raw * (1.0f / 255.0f);
            cb = (uv_raw.x - 128.0f) * (1.0f / 255.0f);
            cr = (uv_raw.y - 128.0f) * (1.0f / 255.0f);
        } else {
            y  = (y_raw - 16.0f) * (1.0f / 219.0f);
            cb = (uv_raw.x - 128.0f) * (1.0f / 224.0f);
            cr = (uv_raw.y - 128.0f) * (1.0f / 224.0f);
        }
        col = float4(ycbcr_to_rgb(y, cb, cr, u.matrix), 1.0f);
    } else if (u.kind == 3u) {
        constexpr sampler s(filter::linear, address::clamp_to_edge);
        float y_code = tex0.sample(s, st).r * (65535.0f / 64.0f);
        float2 uv_code = tex1.sample(s, st).rg * (65535.0f / 64.0f);
        float y, cb, cr;
        if (u.range == 1u) {
            y  = y_code * (1.0f / 1023.0f);
            cb = (uv_code.x - 512.0f) * (1.0f / 1023.0f);
            cr = (uv_code.y - 512.0f) * (1.0f / 1023.0f);
        } else {
            y  = (y_code - 64.0f) * (1.0f / 876.0f);
            cb = (uv_code.x - 512.0f) * (1.0f / 896.0f);
            cr = (uv_code.y - 512.0f) * (1.0f / 896.0f);
        }
        col = float4(ycbcr_to_rgb(y, cb, cr, u.matrix), 1.0f);
    } else if (u.kind == 4u) {
        // Exact analytic 10-bit neutral grey horizontal ramp across pixel centers
        float v = clamp((screen_x - 0.5f) / max(u.canvas_px.x - 1.0f, 1.0f), 0.0f, 1.0f);
        col = float4(v, v, v, 1.0f);
    } else {
        col = float4(eval_test_pattern(st, u.frame_lo, u.frame_hi, u.seed, u.solid_rgba), 1.0f);
    }
    return col;
}

float corner_at(float2 q, float4 corners) {
    if (q.y < 0.0) return q.x < 0.0 ? corners.x : corners.y;
    return q.x < 0.0 ? corners.w : corners.z;
}

// A fitted picture and a flattened child each have a window within the
// enclosing item. The item's own rounded edges are smoothed separately.
float window_coverage(float2 p, float4 edges) {
    float2 outside = max(edges.xy - p, p - edges.zw);
    float2 across = clamp(0.5 - outside / max(fwidth(p), 1e-8), 0.0, 1.0);
    return across.x * across.y;
}

float parent_coverage(float2 uv0, float4 x, float4 y, float4 radii, float4 edges) {
    float3 v = float3(uv0 - 0.5, 1.0);
    float2 p = float2(dot(x.xyz, v), dot(y.xyz, v));
    float d = box_distance(p, float2(x.w, y.w), corner_at(p, radii));
    return coverage(d) * window_coverage(p, edges);
}

// Evaluate in the input picture's pixels, before the item's own crop,
// mirror, fit or rotation. Polygon and star sectors use upward-positive Y.
float shape_coverage(FilterPass op, float2 st) {
    float2 px = st * op.head.yz - op.a.xy;
    float2 q = float2(dot(px, op.b.xy), px.y * op.b.x - px.x * op.b.y);
    float2 ab = op.a.zw;
    float shape = op.b.z;
    float big = op.d.w;
    float d;
    if (shape == 0.0) {
        d = box_distance(q, ab, corner_at(q, op.c));
    } else if (shape == 1.0) {
        float2 r = max(ab, float2(0.001, 0.001));
        float k0 = length(q / r);
        float k1 = length(q / (r * r));
        d = k1 < 1e-6 ? -min(r.x, r.y) : k0 * (k0 - 1.0) / max(k1, 1e-6);
    } else if (shape == 2.0) {
        d = length(q) - big;
    } else {
        q = (q - op.e.xy) * float2(1.0, -1.0);
        if (shape == 5.0) {
            float2 u = float2(q.x + q.y, q.y - q.x) * 0.70710678;
            float h = 0.5 * big;
            float square_d = box_distance(u, float2(h, h), 0.0);
            float lobe = length(float2(abs(q.x), q.y) - h * 0.70710678) - h;
            d = min(square_d, lobe);
        } else {
            float sector = 6.2831853 / op.d.x;
            float mid = sector * 0.5;
            float angle = dot(q, q) == 0.0 ? 0.0 : atan2(q.x, q.y);
            if (shape == 3.0) angle -= mid;
            angle -= sector * round(angle / sector);
            float2 f = length(q) * float2(abs(sin(angle)), cos(angle));
            float r = min(op.c.x, big * 0.9);
            if (shape == 3.0) {
                float reach = max(big - r / cos(mid), 0.0);
                float2 diff = f - reach * float2(sin(mid), cos(mid));
                d = (diff.y < 0.0 ? diff.y : length(float2(max(diff.x, 0.0), diff.y))) - r;
            } else {
                float2 tip = float2(0.0, max(big - r, 0.0));
                float2 edge = max(op.d.y * big - r, 0.0) * float2(sin(mid), cos(mid)) - tip;
                float2 v = f - tip;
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
float4 canvas_load(float2 at, float2 dims, texture2d<float> tex0) {
    int2 p = int2(clamp(at, float2(0.0, 0.0), dims - 1.0));
    return tex0.read(uint2(p));
}

float4 canvas_linear(float2 at, float2 dims, bool repeat_uv, texture2d<float> tex0) {
    float2 low = floor(at - 0.5);
    float2 high = low + 1.0;
    float2 f = at - 0.5 - low;
    if (repeat_uv) {
        low = low - floor(low / dims) * dims;
        high = high - floor(high / dims) * dims;
    }
    float4 a = mix(canvas_load(low, dims, tex0), canvas_load(float2(high.x, low.y), dims, tex0), f.x);
    float4 b = mix(canvas_load(float2(low.x, high.y), dims, tex0), canvas_load(high, dims, tex0), f.x);
    return mix(a, b, f.y);
}

float4 scale_canvas(FilterPass op, float2 st, texture2d<float> tex0) {
    float2 dims = op.head.yz;
    if (op.a.z < 1.0) {
        float x = st.x * 2.0 - 1.0;
        st.x = (op.a.z * x + (1.0 - op.a.z) * x * x * x + 1.0) * 0.5;
    }
    float2 at = st * dims;
    float method = op.head.w;
    float2 reach = dims / op.a.xy * 0.5;
    if (method == 0.0) return canvas_load(floor(at), dims, tex0);
    if (method == 1.0 || (method == 4.0 && max(reach.x, reach.y) <= 0.5))
        return canvas_linear(at, dims, false, tex0);

    float4 sum = float4(0.0, 0.0, 0.0, 0.0);
    float weight = 0.0;
    if (method == 4.0) {
        float2 lo = at - reach, hi = at + reach;
        float2 first = floor(lo);
        int2 count = int2(clamp(ceil(hi) - first, 1.0, 64.0));
        for (int j = 0; j < count.y; ++j) {
            float y = first.y + float(j);
            float wy = min(y + 1.0, hi.y) - max(y, lo.y);
            for (int i = 0; i < count.x; ++i) {
                float x = first.x + float(i);
                float w = wy * (min(x + 1.0, hi.x) - max(x, lo.x));
                sum += canvas_load(float2(x, y), dims, tex0) * w;
                weight += w;
            }
        }
        return sum / max(weight, 1e-6);
    }
    int taps = method == 3.0 ? 3 : 2;
    float2 first = floor(at - 0.5);
    float2 f = at - 0.5 - first;
    for (int j = 1 - taps; j <= taps; ++j) {
        float wy = kernel_weight(float(j) - f.y, method);
        for (int i = 1 - taps; i <= taps; ++i) {
            float w = kernel_weight(float(i) - f.x, method) * wy;
            sum += canvas_load(first + float2(float(i), float(j)), dims, tex0) * w;
            weight += w;
        }
    }
    sum /= max(weight, 1e-6);
    float alpha = clamp(sum.a, 0.0, 1.0);
    return float4(clamp(sum.rgb, 0.0, alpha), alpha);
}

float gradient_ramp(float t, FilterPass op) {
    int count = int(op.b.w + 0.5);
    float2 stops[8] = {
        op.c.xy, op.c.zw, op.d.xy, op.d.zw,
        op.e.xy, op.e.zw, op.f.xy, op.f.zw
    };
    float2 last = stops[0];
    float out_val = last.y;
    bool done = (t <= last.x);
    for (int k = 1; k < 8; ++k) {
        if (!done && k < count) {
            float2 stop = stops[k];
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

float gradient_coverage(FilterPass op, float2 pos) {
    float2 px = pos - op.a.xy;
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

float3 lut_texel(int r, int g, int b, int n, int cols, texture2d<float> tex1) {
    int ty = b / cols;
    int tx = b - ty * cols;
    return tex1.read(uint2(tx * n + r, ty * n + g)).rgb;
}

float luma_wipe_level(int kind, float2 uv, float2 size) {
    float2 d = abs(uv - 0.5f);
    float level = uv.x;
    if (kind == 1) level = uv.y;
    else if (kind == 2) level = (uv.x + uv.y) * 0.5f;
    else if (kind == 3) level = d.x * 2.0f;
    else if (kind == 4) level = d.y * 2.0f;
    else if (kind == 5) level = max(d.x, d.y) * 2.0f;
    else if (kind == 6) level = length((uv - 0.5f) * size) / max(length(size * 0.5f), 1e-6f);
    else if (kind == 7) level = d.x + d.y;
    else if (kind == 8) {
        float2 p = (uv - 0.5f) * size;
        level = dot(p, p) == 0.0f ? 0.0f : fract(atan2(p.x, -p.y) / 6.28318530718f + 1.0f);
    } else if (kind == 9) level = fract(uv.y * 8.0f);
    else if (kind == 10) level = fract(uv.x * 8.0f);
    else if (kind >= 11) {
        float2 cells = float2(8.0f, max(rint(8.0f * size.y / max(size.x, 1.0f)), 1.0f));
        float2 cell = floor(uv * cells);
        int odd = (int(cell.x) + int(cell.y)) & 1;
        level = (fract(uv.x * cells.x) + float(odd)) * 0.5f;
    }
    return level;
}

// Each invocation reads only already materialized premultiplied pixels.
// Colour operators alone need straight RGB.
float4 filter_stage(FilterPass op, float2 pos, texture2d<float> tex0, texture2d<float> tex1, texture2d<float> tex2) {
    float2 dims = op.head.yz;
    float code = op.head.x;
    if (code == 7.0) return scale_canvas(op, pos / op.a.xy, tex0);
    if (code == 8.0) {
        float2 uv0 = pos / dims + op.a.zw;
        if (op.head.w > 0.5) return canvas_linear(fract(uv0) * dims, dims, true, tex0);
        if (uv0.x < 0.0 || uv0.y < 0.0 || uv0.x > 1.0 || uv0.y > 1.0)
            return float4(0.0, 0.0, 0.0, 0.0);
        return canvas_linear(uv0 * dims, dims, false, tex0);
    }
    if (code == 6.0) {
        float2 at = floor(pos) + op.a.zw;
        if (at.x < 0.0 || at.y < 0.0 || at.x >= dims.x || at.y >= dims.y)
            return float4(0.0, 0.0, 0.0, 0.0);
        return canvas_load(at, dims, tex0);
    }
    float2 at = floor(pos);
    float4 c = canvas_load(at, dims, tex0);
    if (code == 13.0) return c;
    if (code == 14.0) {
        int ch = int(op.a.x + 0.5);
        float v = ch == 0 ? dot(c.rgb, float3(0.2126, 0.7152, 0.0722))
                : ch == 1 ? c.a
                : ch == 2 ? c.r
                : ch == 3 ? c.g
                : c.b;
        float m = v >= op.a.y ? 1.0 : 0.0;
        if (op.a.z > 0.0) m = clamp((v - (op.a.y - op.a.z * 0.5)) / op.a.z, 0.0, 1.0);
        if (op.a.w > 0.5) m = 1.0 - m;
        float out_a = clamp(op.b.a * m, 0.0, 1.0);
        return float4(op.b.rgb * out_a, out_a);
    }
    if (code == 15.0) {
        if (op.c.z > 0.5) return float4(0.0, 0.0, 0.0, 0.0);
        float2 uv_m = (pos - (op.a.xy - op.a.zw)) / max(2.0 * op.a.zw, float2(1e-6));
        float v = 0.0;
        if (uv_m.x >= 0.0 && uv_m.y >= 0.0 && uv_m.x <= 1.0 && uv_m.y <= 1.0) {
            float4 s = canvas_linear(uv_m * op.c.xy, op.c.xy, false, tex1);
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
        int2 p = int2(clamp(at, float2(0.0, 0.0), dims - 1.0));
        float4 b = tex2.read(uint2(p));
        float before = b.a > 0.0 ? clamp(c.a / max(b.a, 1e-8), 0.0, 1.0) : 0.0;
        return b * clamp(before + (op.head.w == 1.0 ? m : -m), 0.0, 1.0);
    }
    if (code == 9.0) {
        float4 around = canvas_load(at + float2(1.0, 0.0), dims, tex0)
                      + canvas_load(at - float2(1.0, 0.0), dims, tex0)
                      + canvas_load(at + float2(0.0, 1.0), dims, tex0)
                      + canvas_load(at - float2(0.0, 1.0), dims, tex0);
        float3 sharp = c.rgb + (c.rgb * around.a - around.rgb * c.a) * op.a.x;
        return float4(clamp(sharp, float3(0.0), float3(c.a)), c.a);
    }
    if (code == 5.0 || code == 10.0) {
        float m = code == 5.0 ? shape_coverage(op, pos / dims) : gradient_coverage(op, pos);
        if (op.head.w == 0.0) return c * m;
        int2 p = int2(clamp(at, float2(0.0, 0.0), dims - 1.0));
        float4 b = tex1.read(uint2(p));
        float before = b.a > 0.0 ? clamp(c.a / max(b.a, 1e-8), 0.0, 1.0) : 0.0;
        return b * clamp(before + (op.head.w == 1.0 ? m : -m), 0.0, 1.0);
    }
    if (code == 11.0) {
        float4 sc = c.a > 0.0 ? float4(c.rgb / c.a, c.a) : float4(0.0, 0.0, 0.0, 0.0);
        float2 uv_m = (pos / dims - 0.5) * op.a.yz + 0.5;
        float4 m = canvas_linear(uv_m * op.c.xy, op.c.xy, false, tex1);
        int mode = int(op.head.w + 0.5);
        float strength = op.a.x;
        float3 rgb = sc.rgb;
        float a = sc.a;
        if (mode == 0) {
            float3 weights = op.b.rgb / max(dot(op.b.rgb, float3(1.0, 1.0, 1.0)), 1e-6);
            a = a * (1.0 - strength * (1.0 - dot(m.rgb, weights)));
        } else if (mode == 1) {
            a = a * (1.0 - strength * (1.0 - m.a));
        } else {
            float3 tint = m.rgb * op.b.rgb;
            if (mode == 2) {
                rgb = rgb * (float3(1.0 - strength * m.a) + tint * strength);
            } else if (mode == 3) {
                rgb = rgb + tint * strength;
            } else {
                rgb = rgb - tint * strength;
            }
        }
        float4 clamped = clamp(float4(rgb, a), 0.0, 1.0);
        return float4(clamped.rgb * clamped.a, clamped.a);
    }
    if (code == 12.0) {
        float4 sc = c.a > 0.0 ? float4(c.rgb / c.a, c.a) : float4(0.0, 0.0, 0.0, 0.0);
        int n = int(op.a.y + 0.5);
        int cols = int(op.a.z + 0.5);
        float3 span = max(op.c.xyz - op.b.xyz, float3(1e-6, 1e-6, 1e-6));
        float3 t = clamp((sc.rgb - op.b.xyz) / span, 0.0, 1.0);
        float3 coord = t * float(n - 1);
        int3 i0 = int3(floor(coord));
        int3 i1 = min(i0 + int3(1, 1, 1), int3(n - 1, n - 1, n - 1));
        float3 f = coord - float3(i0);
        float3 c000 = lut_texel(i0.x, i0.y, i0.z, n, cols, tex1);
        float3 c100 = lut_texel(i1.x, i0.y, i0.z, n, cols, tex1);
        float3 c010 = lut_texel(i0.x, i1.y, i0.z, n, cols, tex1);
        float3 c110 = lut_texel(i1.x, i1.y, i0.z, n, cols, tex1);
        float3 c001 = lut_texel(i0.x, i0.y, i1.z, n, cols, tex1);
        float3 c101 = lut_texel(i1.x, i0.y, i1.z, n, cols, tex1);
        float3 c011 = lut_texel(i0.x, i1.y, i1.z, n, cols, tex1);
        float3 c111 = lut_texel(i1.x, i1.y, i1.z, n, cols, tex1);
        float3 c00 = mix(c000, c100, f.x);
        float3 c10 = mix(c010, c110, f.x);
        float3 c01 = mix(c001, c101, f.x);
        float3 c11 = mix(c011, c111, f.x);
        float3 c0 = mix(c00, c10, f.y);
        float3 c1 = mix(c01, c11, f.y);
        float3 graded = mix(c0, c1, f.z);
        float4 clamped = clamp(float4(mix(sc.rgb, graded, op.a.x), sc.a), 0.0, 1.0);
        return float4(clamped.rgb * clamped.a, clamped.a);
    }
    if (code == 20.0) {
        float mode = op.head.w;
        float level;
        if (mode < 0.5) {
            level = luma_wipe_level(int(op.a.w), pos / dims, dims);
        } else {
            int2 p = int2(clamp(floor(pos), float2(0.0, 0.0), dims - 1.0));
            float4 m = tex1.read(uint2(p));
            float3 mrgb = mode < 1.5 ? (m.rgb / max(m.a, 1e-6)) : m.rgb;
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
    return float4(c.rgb * c.a, c.a);
}

float4 sample_canvas(float2 st, float2 dims, float4 bounds, texture2d<float> tex0) {
    float2 a = bounds.xy * dims;
    float2 b = (bounds.xy + bounds.zw) * dims;
    float2 lo = floor(min(a, b) + 0.0001) + 0.5;
    float2 hi = ceil(max(a, b) - 0.0001) - 0.5;
    float4 c = canvas_linear(clamp(st * dims, lo, max(lo, hi)), dims, false, tex0);
    return float4(c.rgb / max(c.a, 1e-6), c.a);
}

static inline float4 decode_yuv_sample(float y_s, float2 uv_s, constant LayerUniforms &u) {
    float y, cb, cr;
    if (u.kind == 3u) {
        float y_code = y_s * (65535.0f / 64.0f);
        float2 uv_code = uv_s * (65535.0f / 64.0f);
        if (u.range == 1u) {
            y = y_code * (1.0f / 1023.0f);
            cb = (uv_code.x - 512.0f) * (1.0f / 1023.0f);
            cr = (uv_code.y - 512.0f) * (1.0f / 1023.0f);
        } else {
            y = (y_code - 64.0f) * (1.0f / 876.0f);
            cb = (uv_code.x - 512.0f) * (1.0f / 896.0f);
            cr = (uv_code.y - 512.0f) * (1.0f / 896.0f);
        }
    } else {
        float y_raw = y_s * 255.0f;
        float2 uv_raw = uv_s * 255.0f;
        if (u.range == 1u) {
            y = y_raw * (1.0f / 255.0f);
            cb = (uv_raw.x - 128.0f) * (1.0f / 255.0f);
            cr = (uv_raw.y - 128.0f) * (1.0f / 255.0f);
        } else {
            y = (y_raw - 16.0f) * (1.0f / 219.0f);
            cb = (uv_raw.x - 128.0f) * (1.0f / 224.0f);
            cr = (uv_raw.y - 128.0f) * (1.0f / 224.0f);
        }
    }
    return float4(ycbcr_to_rgb(y, cb, cr, u.matrix), 1.0f);
}

static inline float4 tap_layer_premul(float2 t, float2 size, float2 tap_lo, float2 tap_hi,
    bool is_canvas, bool src_premul, constant LayerUniforms &u, texture2d<float> tex0, texture2d<float> tex1) {
    float2 tc = clamp(t, tap_lo, tap_hi);
    if (is_canvas) return canvas_load(tc, size, tex0);
    if (u.kind == 1u) {
        float4 c = tex0.read(uint2(tc));
        return src_premul ? c : float4(c.rgb * c.a, c.a);
    }
    constexpr sampler s(filter::linear, address::clamp_to_edge);
    float2 uv = (tc + 0.5f) / size;
    return decode_yuv_sample(tex0.sample(s, uv, level(0)).r, tex1.sample(s, uv, level(0)).rg, u);
}

// Resample a filtered canvas or direct texture surface (rcode: 1 point, 2 bicubic,
// 3 lanczos, 4 area), returning premultiplied RGBA.
float4 resample_layer(float2 st, float2 dst_uv, float2 size, float4 bounds, uint rcode,
    bool is_canvas, bool src_premul, constant LayerUniforms &u, texture2d<float> tex0, texture2d<float> tex1) {
    if (size.x < 1.0f || size.y < 1.0f) return float4(0.0f);
    float2 a = bounds.xy * size;
    float2 b = (bounds.xy + bounds.zw) * size;
    float2 tap_lo = clamp(floor(min(a, b) + 0.0001f), float2(0.0f), size - 1.0f);
    float2 tap_hi = clamp(max(tap_lo, ceil(max(a, b) - 0.0001f) - 1.0f), float2(0.0f), size - 1.0f);
    float2 at = clamp(st * size, tap_lo + 0.5f, tap_hi + 0.5f);
    if (rcode == 1u) {
        if (!is_canvas && (u.kind == 2u || u.kind == 3u)) {
            constexpr sampler sn(filter::nearest, address::clamp_to_edge);
            float2 uv = at / size;
            return decode_yuv_sample(tex0.sample(sn, uv, level(0)).r, tex1.sample(sn, uv, level(0)).rg, u);
        }
        return tap_layer_premul(floor(at), size, tap_lo, tap_hi, is_canvas, src_premul, u, tex0, tex1);
    }
    float2 reach = clamp(0.5f * dst_uv * size, float2(0.0f), size);
    if (rcode == 4u && reach.x <= 0.5f && reach.y <= 0.5f) {
        if (is_canvas) return canvas_linear(at, size, false, tex0);
        constexpr sampler sl(filter::linear, address::clamp_to_edge);
        float2 uv = at / size;
        if (u.kind == 1u) {
            float4 c = tex0.sample(sl, uv, level(0));
            return src_premul ? c : float4(c.rgb * c.a, c.a);
        }
        return decode_yuv_sample(tex0.sample(sl, uv, level(0)).r, tex1.sample(sl, uv, level(0)).rg, u);
    }
    float4 sum = float4(0.0f);
    float weight = 0.0f;
    if (rcode == 4u) {
        float2 lo = at - reach, hi = at + reach;
        float2 first = floor(lo);
        float2 total = max(ceil(hi) - first, float2(1.0f));
        int2 count = clamp(int2(min(total, float2(64.0f))), int2(1), int2(64));
        bool wide_x = total.x > 64.0f;
        bool wide_y = total.y > 64.0f;
        float2 stride = max(hi - lo, float2(1e-6f)) / float2(count);
        for (int j = 0; j < count.y; ++j) {
            float y = wide_y ? floor(lo.y + (float(j) + 0.5f) * stride.y) : (first.y + float(j));
            float wy = wide_y ? stride.y : (min(y + 1.0f, hi.y) - max(y, lo.y));
            for (int i = 0; i < count.x; ++i) {
                float x = wide_x ? floor(lo.x + (float(i) + 0.5f) * stride.x) : (first.x + float(i));
                float wx = wide_x ? stride.x : (min(x + 1.0f, hi.x) - max(x, lo.x));
                float w = wx * wy;
                sum += tap_layer_premul(float2(x, y), size, tap_lo, tap_hi, is_canvas, src_premul, u, tex0, tex1) * w;
                weight += w;
            }
        }
        return sum / max(weight, 1e-6f);
    }
    int taps = rcode == 3u ? 3 : 2;
    float method = rcode == 3u ? 3.0f : 2.0f;
    float2 texels = at - 0.5f;
    float2 base = floor(texels);
    float2 f = texels - base;
    for (int j = 1 - taps; j <= taps; ++j) {
        float wy = kernel_weight(float(j) - f.y, method);
        for (int i = 1 - taps; i <= taps; ++i) {
            float w = kernel_weight(float(i) - f.x, method) * wy;
            sum += tap_layer_premul(base + float2(float(i), float(j)), size, tap_lo, tap_hi, is_canvas, src_premul, u, tex0, tex1) * w;
            weight += w;
        }
    }
    float4 c = sum / max(weight, 1e-6f);
    float alpha = clamp(c.a, 0.0f, 1.0f);
    return float4(clamp(c.rgb, 0.0f, alpha), alpha);
}

constant bool ordered_filters [[function_constant(0)]];

fragment half4 fs_layer(
    VSOut in [[stage_in]],
    constant LayerUniforms &u [[buffer(0)]],
    texture2d<float> tex0 [[texture(0)]],
    texture2d<float> tex1 [[texture(1)]],
    texture2d<float> tex2 [[texture(2)]])
{
    uint flags = u.fx.flags;
    if (ordered_filters && (flags & 4096u) != 0u)
        return half4(filter_stage(u.fx.stage, in.pos.xy, tex0, tex1, tex2));
    float2 local_uv = in.uv;
    float2 dims = u.dst_px.zw;
    float2 raw_pic_uv = local_uv;
    float2 picture_uv = local_uv;
    float inset = 1.0f;
    if ((flags & 128u) != 0u) {
        float4 rect = u.fx.picture;
        float4 edges = float4(rect.xy, rect.xy + rect.zw);
        if (edges.x * dims.x <= 0.001) edges.x = -1e9;
        if (edges.y * dims.y <= 0.001) edges.y = -1e9;
        if ((1.0 - edges.z) * dims.x <= 0.001) edges.z = 1e9;
        if ((1.0 - edges.w) * dims.y <= 0.001) edges.w = 1e9;
        inset = window_coverage(local_uv, edges);
        raw_pic_uv = (local_uv - rect.xy) / max(rect.zw, 1e-8f);
        picture_uv = clamp(raw_pic_uv, 0.0f, 1.0f);
    }
    uint rcode = (flags >> 14u) & 7u;
    float2 dst_uv = float2(0.0f);
    if (rcode == 4u) {
        dst_uv = fwidth(u.src_uv.xy + raw_pic_uv * u.src_uv.zw);
    }
    float2 st = u.src_uv.xy + picture_uv * u.src_uv.zw;
    bool premul_in = (flags & 9216u) == 8192u;
    float4 col;
    if (rcode != 0u && (ordered_filters || u.kind == 1u || u.kind == 2u || u.kind == 3u)) {
        float2 rsize = ordered_filters ? u.fx.stage.head.yz : float2(float(tex0.get_width()), float(tex0.get_height()));
        col = inset > 0.0f ? resample_layer(st, dst_uv, rsize, u.src_uv, rcode, ordered_filters, premul_in, u, tex0, tex1) : float4(0.0f);
        premul_in = true;
    } else if (ordered_filters) {
        col = sample_canvas(st, u.fx.stage.head.yz, u.src_uv, tex0);
    } else {
        col = read_picture(st, in.pos.x, u, tex0, tex1);
    }
    // Uniform for the draw. Ordinary layers need only the decoded sample
    // and the pipeline's premultiplied blend equation.
    if ((flags & 3839u) == 0u && u.corner_radius <= 0.0f) {
        if (premul_in) {
            float alpha = clamp(col.a, 0.0f, 1.0f);
            col = float4(clamp(col.rgb, 0.0f, alpha), alpha) * u.opacity;
        } else {
            float alpha = clamp(col.a, 0.0f, 1.0f) * u.opacity;
            col = float4(col.rgb * alpha, alpha);
        }
        if ((flags & 256u) != 0u) col.rgb += 1.0f - col.a;
        return half4(col);
    }

    // Source filters operate on straight decoded colour, before item style.
    if (premul_in && (flags & 7u) != 0u) {
        col = col.a > 0.0f ? float4(col.rgb / max(col.a, 1e-6f), col.a) : float4(0.0f);
    }
    if ((flags & 1088u) == 64u && st.y >= 0.75f) col = float4(1.0f, 1.0f, 1.0f, 1.0f);
    if ((flags & 7u) != 0u) {
        if ((flags & 8u) != 0u) col = correct_color(col, u.fx.correction, u.fx.hue, u.fx.multiply, u.fx.add);
        uint mode = flags & 3u;
        if (mode != 0u) col = key_pixel(col, mode, u.fx.key_color, u.fx.key_range, u.fx.key_adjust);
        if ((flags & 12u) == 4u) col = correct_color(col, u.fx.correction, u.fx.hue, u.fx.multiply, u.fx.add);
    }
    col.a = clamp(col.a, 0.0f, 1.0f);
    if (premul_in && (flags & 7u) == 0u) col.rgb = clamp(col.rgb, 0.0f, col.a);
    else col.rgb *= col.a;
    if ((flags & 128u) != 0u) {
        col *= inset;
        col += u.fx.background * (1.0f - col.a);
    }
    if (u.corner_radius > 0.0f || (flags & 560u) != 0u) {
        float2 p = (local_uv - 0.5f) * dims;
        float2 extent = 0.5f * dims;
        float r = u.corner_radius;
        if ((flags & 512u) != 0u) r = corner_at(p, u.fx.corners);
        float d = box_distance(p, extent, r);
        float inside = coverage(d);
        if ((flags & 32u) != 0u) {
            float2 offset_px = float2(u.fx.offset_x, u.fx.offset_y);
            if ((flags & 512u) != 0u) r = corner_at(p - offset_px, u.fx.corners);
            float shifted = box_distance(p - offset_px, extent, r);
            col *= shadow_alpha(shifted, u.fx.width) * (1.0f - inside);
        } else {
            if ((flags & 16u) != 0u) col = mix(u.fx.border, col, coverage(d + u.fx.width));
            col *= inside;
        }
    }
    if ((flags & 2048u) != 0u) {
        col *= parent_coverage(local_uv, u.fx.clip_x, u.fx.clip_y,
            u.fx.clip_radius, u.fx.clip_window);
    }
    col *= u.opacity;
    if ((flags & 256u) != 0u) col.rgb += 1.0f - col.a;
    return half4(col);
}

// --- Path A: TBDR Single-Pass Tile Shader (Memoryless Canvas -> IOSurface Y/UV, Center siting) ---
struct TileColor {
    half4 color [[color(0)]];
};

kernel void tile_pack_yuv(
    imageblock<TileColor, imageblock_layout_implicit> img,
    texture2d<float, access::write> outY [[texture(0)]],
    texture2d<float, access::write> outUV [[texture(1)]],
    constant PackParams &p [[buffer(0)]],
    ushort2 tid [[thread_position_in_threadgroup]],
    ushort2 gid [[thread_position_in_grid]])
{
    if (gid.x >= p.width || gid.y >= p.height) return;
    float3 c00 = float3(img.read(tid).color.rgb);
    outY.write(float4(pack_y_val(rgb_to_y(c00, p.matrix), p.is_10bit, p.range), 0.0f, 0.0f, 1.0f), gid);

    if (((tid.x & 1u) == 0u) && ((tid.y & 1u) == 0u)) {
        ushort tx1 = (gid.x + 1u < p.width) ? (tid.x + 1u) : tid.x;
        ushort ty1 = (gid.y + 1u < p.height) ? (tid.y + 1u) : tid.y;
        float3 c10 = float3(img.read(ushort2(tx1, tid.y)).color.rgb);
        float3 c01 = float3(img.read(ushort2(tid.x, ty1)).color.rgb);
        float3 c11 = float3(img.read(ushort2(tx1, ty1)).color.rgb);
        float3 avg = 0.25f * (c00 + c10 + c01 + c11);
        float2 uv = pack_uv_val(rgb_to_cbcr(avg, p.matrix), p.is_10bit, p.range);
        outUV.write(float4(uv.x, uv.y, 0.0f, 1.0f), gid >> 1);
    }
}

// --- Path B-RT: Render-Pass-Only Multi-Scale Downscaler (Linear-Light Area / Lanczos3 / Bilinear) ---
static inline float lanczos3_w(float x) {
    float ax = abs(x);
    if (ax < 1.0e-5f) return 1.0f;
    if (ax >= 3.0f) return 0.0f;
    float pix = 3.14159265f * ax;
    return (sin(pix) / pix) * (sin(pix / 3.0f) / (pix / 3.0f));
}

fragment half4 fs_scale(
    FullVSOut in [[stage_in]],
    texture2d<half, access::sample> src [[texture(0)]],
    constant ScaleParams &p [[buffer(0)]])
{
    if (p.filter_mode == 0u) {
        constexpr sampler s(filter::linear, address::clamp_to_edge);
        return src.sample(s, in.uv);
    }

    int2 dst_xy = int2(in.pos.xy);
    float scale_x = float(p.src_width) / float(max(p.dst_width, 1u));
    float scale_y = float(p.src_height) / float(max(p.dst_height, 1u));
    int max_x = int(p.src_width) - 1;
    int max_y = int(p.src_height) - 1;

    if (p.filter_mode == 1u) {
        // Exact pixel-footprint Area average in linear light (alpha averaged linearly)
        float x0 = float(dst_xy.x) * scale_x;
        float x1 = float(dst_xy.x + 1) * scale_x;
        float y0 = float(dst_xy.y) * scale_y;
        float y1 = float(dst_xy.y + 1) * scale_y;
        int ix0 = clamp(int(floor(x0)), 0, max_x);
        int ix1 = clamp(int(ceil(x1)) - 1, ix0, min(ix0 + 7, max_x));
        int iy0 = clamp(int(floor(y0)), 0, max_y);
        int iy1 = clamp(int(ceil(y1)) - 1, iy0, min(iy0 + 7, max_y));

        float3 rgb_sum = float3(0.0f);
        float  a_sum = 0.0f;
        float  w_sum = 0.0f;
        for (int sy = iy0; sy <= iy1; sy++) {
            float oy = max(0.0f, min(y1, float(sy + 1)) - max(y0, float(sy)));
            for (int sx = ix0; sx <= ix1; sx++) {
                float ox = max(0.0f, min(x1, float(sx + 1)) - max(x0, float(sx)));
                float w = ox * oy;
                if (w <= 0.0f) continue;
                float4 s = float4(src.read(uint2(uint(sx), uint(sy))));
                rgb_sum += to_linear(s.rgb, p.transfer) * w;
                a_sum += s.a * w;
                w_sum += w;
            }
        }
        float inv_w = (w_sum > 0.0f) ? (1.0f / w_sum) : 1.0f;
        float3 rgb = from_linear(rgb_sum * inv_w, p.transfer);
        return half4(half3(clamp(rgb, 0.0f, 1.0f)), half(clamp(a_sum * inv_w, 0.0f, 1.0f)));
    }

    // Lanczos3 in linear light
    float cx = (float(dst_xy.x) + 0.5f) * scale_x - 0.5f;
    float cy = (float(dst_xy.y) + 0.5f) * scale_y - 0.5f;
    float fx = max(scale_x, 1.0f);
    float fy = max(scale_y, 1.0f);
    int rx = min(int(ceil(3.0f * fx)), 6);
    int ry = min(int(ceil(3.0f * fy)), 6);
    int icx = int(floor(cx));
    int icy = int(floor(cy));

    float3 rgb_sum = float3(0.0f);
    float  a_sum = 0.0f;
    float  w_sum = 0.0f;
    for (int dy = -ry; dy <= ry; dy++) {
        int sy = clamp(icy + dy, 0, max_y);
        float wy = lanczos3_w((float(icy + dy) - cy) / fy);
        if (wy == 0.0f) continue;
        for (int dx = -rx; dx <= rx; dx++) {
            int sx = clamp(icx + dx, 0, max_x);
            float wx = lanczos3_w((float(icx + dx) - cx) / fx);
            float w = wx * wy;
            if (w == 0.0f) continue;
            float4 s = float4(src.read(uint2(uint(sx), uint(sy))));
            rgb_sum += to_linear(s.rgb, p.transfer) * w;
            a_sum += s.a * w;
            w_sum += w;
        }
    }
    float inv_w = (w_sum > 0.0f) ? (1.0f / w_sum) : 1.0f;
    float3 rgb = from_linear(rgb_sum * inv_w, p.transfer);
    return half4(half3(clamp(rgb, 0.0f, 1.0f)), half(clamp(a_sum * inv_w, 0.0f, 1.0f)));
}

// --- Path B-RT: ColorAttachment-Only Y, UV, and RGB/KeyAlpha Output Passes ---
fragment float fs_pack_y_rt(
    FullVSOut in [[stage_in]],
    texture2d<half, access::read> srcRGB [[texture(0)]],
    constant PackParams &p [[buffer(0)]])
{
    uint2 xy = min(uint2(in.pos.xy), uint2(p.width - 1u, p.height - 1u));
    float4 c = float4(srcRGB.read(xy));
    float y = (p.key_fill == 2u) ? c.a : rgb_to_y(c.rgb, p.matrix);
    return pack_y_val(y, p.is_10bit, p.range);
}

fragment float2 fs_pack_uv_rt(
    FullVSOut in [[stage_in]],
    texture2d<half, access::read> srcRGB [[texture(0)]],
    constant PackParams &p [[buffer(0)]])
{
    if (p.key_fill == 2u) {
        return pack_uv_val(float2(0.0f, 0.0f), p.is_10bit, p.range);
    }
    uint2 uv_xy = uint2(in.pos.xy);
    uint bx = uv_xy.x * 2u;
    uint by = uv_xy.y * 2u;
    uint max_x = p.width - 1u;
    uint max_y = p.height - 1u;
    uint x0 = min(bx, max_x);
    uint x1 = min(bx + 1u, max_x);
    uint y0 = min(by, max_y);
    uint y1 = min(by + 1u, max_y);

    float3 c00 = float3(srcRGB.read(uint2(x0, y0)).rgb);
    float3 c10 = float3(srcRGB.read(uint2(x1, y0)).rgb);
    float3 c01 = float3(srcRGB.read(uint2(x0, y1)).rgb);
    float3 c11 = float3(srcRGB.read(uint2(x1, y1)).rgb);

    float3 avg;
    if (p.siting == 0u) {
        // Exact cross-tile Left siting: [1, 2, 1]/4 horizontally x [1, 1]/2 vertically
        uint xm1 = (x0 > 0u) ? (x0 - 1u) : 0u;
        float3 cm0 = float3(srcRGB.read(uint2(xm1, y0)).rgb);
        float3 cm1 = float3(srcRGB.read(uint2(xm1, y1)).rgb);
        avg = 0.125f * (cm0 + cm1) + 0.25f * (c00 + c01) + 0.125f * (c10 + c11);
    } else if (p.siting == 2u) {
        // TopLeft cosited: [1, 2, 1]/4 horizontally x [1, 2, 1]/4 vertically
        uint xm1 = (x0 > 0u) ? (x0 - 1u) : 0u;
        uint ym1 = (y0 > 0u) ? (y0 - 1u) : 0u;
        float3 top = 0.25f * float3(srcRGB.read(uint2(xm1, ym1)).rgb)
                   + 0.50f * float3(srcRGB.read(uint2(x0,  ym1)).rgb)
                   + 0.25f * float3(srcRGB.read(uint2(x1,  ym1)).rgb);
        float3 mid = 0.25f * float3(srcRGB.read(uint2(xm1, y0)).rgb)
                   + 0.50f * c00
                   + 0.25f * c10;
        float3 bot = 0.25f * float3(srcRGB.read(uint2(xm1, y1)).rgb)
                   + 0.50f * c01
                   + 0.25f * c11;
        avg = 0.25f * top + 0.50f * mid + 0.25f * bot;
    } else {
        // Center siting: exact 2x2 box
        avg = 0.25f * (c00 + c10 + c01 + c11);
    }
    return pack_uv_val(rgb_to_cbcr(avg, p.matrix), p.is_10bit, p.range);
}

fragment half4 fs_pack_rgb_key(
    FullVSOut in [[stage_in]],
    texture2d<half, access::read> srcRGB [[texture(0)]],
    constant PackParams &p [[buffer(0)]])
{
    uint2 xy = min(uint2(in.pos.xy), uint2(p.width - 1u, p.height - 1u));
    half4 c = srcRGB.read(xy);
    if (p.key_fill == 2u) {
        return half4(c.a, c.a, c.a, 1.0h);
    }
    if (p.key_fill == 1u) {
        return half4(c.rgb, 1.0h);
    }
    return c;
}
