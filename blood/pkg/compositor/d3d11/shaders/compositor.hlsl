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

// Shader Model 5. The 30 registers match Constants in d3d11.c.
cbuffer Params : register(b0) {
    float4 dst;
    float4 crop;
    float4 solid;
    float2 canvas;
    float radius, opacity;
    float rotation;
    uint kind, matrix_id, full_range;
    uint frame_low, frame_high, pattern_seed, ten_bit;
    uint siting, key_mode, scale_mode, transfer_id;
    uint2 src_size, dst_size;
    LayerEffects layer_fx;
};

Texture2D<float4> source : register(t0);
Texture2D<float2> chroma : register(t1);
Texture2D<float4> mask_base : register(t2);
SamplerState linear_clamp : register(s0);

struct Vertex {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

Vertex vs_layer(uint id : SV_VertexID) {
    Vertex v;
    v.uv = float2(id & 1, id >> 1);
    // Grow geometry without stretching the local mask or source UVs.
    uint flags = layer_fx.flags;
    float margin = radius > 0.0 || (flags & 528u) != 0u ? 2.0 : 0.0;
    if ((flags & 32u) != 0u) {
        margin = 2.0 + 1.5 * layer_fx.width + max(abs(layer_fx.offset_x), abs(layer_fx.offset_y));
    }
    v.uv += (2.0 * v.uv - 1.0) * margin / max(dst.zw, 0.0001);
    float2 p = (v.uv - 0.5) * dst.zw;
    float s, c;
    sincos(rotation, s, c);
    p = dst.xy + 0.5 * dst.zw + float2(p.x * c - p.y * s, p.x * s + p.y * c);
    v.pos = float4(p / canvas * float2(2, -2) + float2(-1, 1), 0, 1);
    return v;
}

float4 vs_full(uint id : SV_VertexID) : SV_Position {
    return float4(float2(id & 1, id >> 1) * float2(4, -4) + float2(-1, 1), 0, 1);
}

// --- YCbCr <-> RGB matrices (BT.709, BT.601, BT.2020Ncl) ---
float3 ycbcr_to_rgb(float y, float cb, float cr, uint color_matrix) {
    float r, g, b;
    if (color_matrix == 2u) {
        // BT.601
        r = y + 1.4020f * cr;
        g = y - 0.34413629f * cb - 0.71413629f * cr;
        b = y + 1.7720f * cb;
    } else if (color_matrix == 3u) {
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

float rgb_to_y(float3 c, uint color_matrix) {
    if (color_matrix == 2u) return 0.2990f * c.r + 0.5870f * c.g + 0.1140f * c.b;
    if (color_matrix == 3u) return 0.2627f * c.r + 0.6780f * c.g + 0.0593f * c.b;
    return 0.2126f * c.r + 0.7152f * c.g + 0.0722f * c.b;
}

float2 rgb_to_cbcr(float3 c, uint color_matrix) {
    float y = rgb_to_y(c, color_matrix);
    if (color_matrix == 2u) return float2((c.b - y) * (1.0f / 1.7720f), (c.r - y) * (1.0f / 1.4020f));
    if (color_matrix == 3u) return float2((c.b - y) * (1.0f / 1.8814f), (c.r - y) * (1.0f / 1.4746f));
    return float2((c.b - y) * (1.0f / 1.8556f), (c.r - y) * (1.0f / 1.5748f));
}

float pack_y_val(float y, uint is_ten, uint range_id) {
    y = clamp(y, 0.0f, 1.0f);
    if (is_ten != 0u) {
        uint code = (range_id == 1u)
            ? uint(clamp(round(1023.0f * y), 0.0f, 1023.0f))
            : uint(clamp(round(64.0f + 876.0f * y), 64.0f, 940.0f));
        return float(code << 6) * (1.0f / 65535.0f);
    }
    if (range_id == 1u) {
        return clamp(round(255.0f * y), 0.0f, 255.0f) * (1.0f / 255.0f);
    }
    return clamp(round(16.0f + 219.0f * y), 16.0f, 235.0f) * (1.0f / 255.0f);
}

float2 pack_uv_val(float2 cbcr, uint is_ten, uint range_id) {
    cbcr = clamp(cbcr, -0.5f, 0.5f);
    if (is_ten != 0u) {
        uint2 code = (range_id == 1u)
            ? uint2(clamp(round(512.0f + 1023.0f * cbcr), 0.0f, 1023.0f))
            : uint2(clamp(round(512.0f + 896.0f * cbcr), 64.0f, 960.0f));
        return float2(float(code.x << 6), float(code.y << 6)) * (1.0f / 65535.0f);
    }
    if (range_id == 1u) {
        return clamp(round(128.0f + 255.0f * cbcr), 0.0f, 255.0f) * (1.0f / 255.0f);
    }
    return clamp(round(128.0f + 224.0f * cbcr), 16.0f, 240.0f) * (1.0f / 255.0f);
}

// --- Transfer functions for linear-light downscaling ---
float srgb_to_linear_ch(float v) {
    v = clamp(v, 0.0f, 1.0f);
    return (v <= 0.04045f) ? (v / 12.92f) : pow((v + 0.055f) / 1.055f, 2.4f);
}

float linear_to_srgb_ch(float v) {
    v = clamp(v, 0.0f, 1.0f);
    return (v <= 0.0031308f) ? (v * 12.92f) : (1.055f * pow(v, 1.0f / 2.4f) - 0.055f);
}

float bt709_to_linear_ch(float v) {
    v = clamp(v, 0.0f, 1.0f);
    return (v < 0.081f) ? (v / 4.5f) : pow((v + 0.099f) / 1.099f, 1.0f / 0.45f);
}

float linear_to_bt709_ch(float v) {
    v = clamp(v, 0.0f, 1.0f);
    return (v < 0.018f) ? (4.5f * v) : (1.099f * pow(v, 0.45f) - 0.099f);
}

float3 to_linear(float3 c, uint transfer) {
    if (transfer == 4u) return c;
    if (transfer == 0u) return float3(srgb_to_linear_ch(c.r), srgb_to_linear_ch(c.g), srgb_to_linear_ch(c.b));
    if (transfer == 1u) return float3(bt709_to_linear_ch(c.r), bt709_to_linear_ch(c.g), bt709_to_linear_ch(c.b));
    // PQ / HLG: preserve signal energy directly when unspecified or nonlinear HDR
    return c;
}

float3 from_linear(float3 c, uint transfer) {
    if (transfer == 4u) return c;
    if (transfer == 0u) return float3(linear_to_srgb_ch(c.r), linear_to_srgb_ch(c.g), linear_to_srgb_ch(c.b));
    if (transfer == 1u) return float3(linear_to_bt709_ch(c.r), linear_to_bt709_ch(c.g), linear_to_bt709_ch(c.b));
    return c;
}

// --- Deterministic TestPattern generator (8 scrolling color bars + 16x4 binary block code + marker) ---
float3 eval_test_pattern(float2 uv, uint frame_lo, uint frame_hi, uint seed) {
    static const float3 kBars[8] = {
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
    float sx = frac(uv.x + shift);
    uint bar = min(uint(sx * 8.0f), 7u);
    float3 col = kBars[bar];

    // Bottom 15%: moving marker on black rail
    if (uv.y >= 0.85f) {
        float mx = (float(frame_lo % 60u) + 0.5f) / 60.0f;
        float on = (abs(uv.x - mx) < (1.0f / 60.0f)) ? 0.91f : 0.09f;
        return on.xxx;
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
        return level.xxx;
    }
    return col;
}

float box_distance(float2 p, float2 extent, float radius_px) {
    float r = min(radius_px, min(extent.x, extent.y));
    float2 q = abs(p) - extent + r;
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

float luma709(float3 rgb) {
    return dot(rgb, float3(0.2126, 0.7152, 0.0722));
}

float3 adjust_color(float3 rgb, float4 p) {
    float3 lifted = pow(max(rgb, float3(0.0, 0.0, 0.0)), p.xxx);
    return (lifted - 0.5) * p.y + 0.5 + p.z;
}

float4 correct_color(float4 c, float4 correction, float4 hue, float4 multiply, float4 add_rgb) {
    float3 rgb = adjust_color(c.rgb, correction);
    float y = luma709(rgb);
    rgb = lerp(float3(y, y, y), rgb, correction.w);
    float3 h = hue.xyz;
    rgb = float3(dot(h, rgb), dot(h.zxy, rgb), dot(h.yzx, rgb));
    rgb = rgb * multiply.rgb + add_rgb.rgb;
    return clamp(float4(rgb, c.a * multiply.a * hue.w), 0.0, 1.0);
}

float4 key_pixel(float4 c, uint mode, float4 key_color, float4 key_range, float4 key_adjust) {
    float4 k = key_color;
    float y = luma709(c.rgb);
    if (mode == 3u) {
        float below = k.y > 0.0 ? smoothstep(0.0, max(k.y, 1e-8), k.x - y) : step(y, k.x);
        float above = k.w > 0.0 ? smoothstep(0.0, max(k.w, 1e-8), y - k.z) : step(k.z, y);
        return float4(c.rgb, c.a * below * above);
    }
    float4 limits = key_range;
    float3 rgb = c.rgb;
    float d;
    if (mode == 1u) {
        float2 ch = float2((rgb.b - y) / 1.8556, (rgb.r - y) / 1.5748);
        d = distance(ch, k.xy);
        float spill = 1.0 - smoothstep(limits.x, limits.x + limits.y + limits.z, d);
        float len = length(k.xy);
        if (len > 0.0001) {
            float2 dir = k.xy / max(len, 0.0001);
            ch -= dir * max(dot(ch, dir), 0.0) * spill;
        }
        float r = y + 1.5748 * ch.y;
        float b = y + 1.8556 * ch.x;
        rgb = float3(r, (y - 0.2126 * r - 0.0722 * b) / 0.7152, b);
    } else {
        d = distance(rgb, k.rgb);
    }
    float keep = smoothstep(limits.x, limits.x + limits.y, d);
    return clamp(float4(adjust_color(rgb, key_adjust), c.a * keep * limits.w), 0.0, 1.0);
}

float4 read_picture(float2 st, float screen_x) {
    float4 col = solid;
    if (kind == 1) {
        col = source.SampleLevel(linear_clamp, st, 0);
    } else if (kind == 2 || kind == 3) {
        float multiplier = kind == 3 ? 65535.0 / 64.0 : 255.0;
        float scale = kind == 3 ? 4.0 : 1.0;
        float full = kind == 3 ? 1023.0 : 255.0;
        float y = source.SampleLevel(linear_clamp, st, 0).r * multiplier;
        float2 cc = chroma.SampleLevel(linear_clamp, st, 0) * multiplier - 128.0 * scale;
        y = full_range ? y / full : (y / scale - 16.0) / 219.0;
        cc /= full_range ? full : 224.0 * scale;
        col = float4(ycbcr_to_rgb(y, cc.x, cc.y, matrix_id), 1);
    } else if (kind == 4) {
        float grey = saturate((screen_x - 0.5) / max(canvas.x - 1.0, 1.0));
        col = float4(grey.xxx, 1);
    } else if (kind == 5) {
        col = float4(eval_test_pattern(st, frame_low, frame_high, pattern_seed), 1);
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
float4 canvas_load(float2 at, float2 dims) {
    int2 p = int2(clamp(at, float2(0.0, 0.0), dims - 1.0));
    return source.Load(int3(p, 0));
}

float4 canvas_linear(float2 at, float2 dims, bool repeat_uv) {
    float2 low = floor(at - 0.5);
    float2 high = low + 1.0;
    float2 f = at - 0.5 - low;
    if (repeat_uv) {
        low = low - floor(low / dims) * dims;
        high = high - floor(high / dims) * dims;
    }
    float4 a = lerp(canvas_load(low, dims), canvas_load(float2(high.x, low.y), dims), f.x);
    float4 b = lerp(canvas_load(float2(low.x, high.y), dims), canvas_load(high, dims), f.x);
    return lerp(a, b, f.y);
}

float4 scale_canvas(FilterPass op, float2 st) {
    float2 dims = op.head.yz;
    if (op.a.z < 1.0) {
        float x = st.x * 2.0 - 1.0;
        st.x = (op.a.z * x + (1.0 - op.a.z) * x * x * x + 1.0) * 0.5;
    }
    float2 at = st * dims;
    float method = op.head.w;
    float2 reach = dims / op.a.xy * 0.5;
    float4 result = float4(0.0, 0.0, 0.0, 0.0);
    if (method == 0.0) {
        result = canvas_load(floor(at), dims);
    } else if (method == 1.0 || (method == 4.0 && max(reach.x, reach.y) <= 0.5)) {
        result = canvas_linear(at, dims, false);
    } else if (method == 4.0) {
        float4 sum = float4(0.0, 0.0, 0.0, 0.0);
        float weight = 0.0;
        float2 lo = at - reach, hi = at + reach;
        float2 first = floor(lo);
        int2 count = int2(clamp(ceil(hi) - first, 1.0, 64.0));
        [loop] for (int j = 0; j < count.y; ++j) {
            float y = first.y + float(j);
            float wy = min(y + 1.0, hi.y) - max(y, lo.y);
            [loop] for (int i = 0; i < count.x; ++i) {
                float x = first.x + float(i);
                float w = wy * (min(x + 1.0, hi.x) - max(x, lo.x));
                sum += canvas_load(float2(x, y), dims) * w;
                weight += w;
            }
        }
        result = sum / max(weight, 1e-6);
    } else {
        float4 sum = float4(0.0, 0.0, 0.0, 0.0);
        float weight = 0.0;
        int taps = method == 3.0 ? 3 : 2;
        float2 first = floor(at - 0.5);
        float2 f = at - 0.5 - first;
        [loop] for (int j = 1 - taps; j <= taps; ++j) {
            float wy = kernel_weight(float(j) - f.y, method);
            [loop] for (int i = 1 - taps; i <= taps; ++i) {
                float w = kernel_weight(float(i) - f.x, method) * wy;
                sum += canvas_load(first + float2(float(i), float(j)), dims) * w;
                weight += w;
            }
        }
        sum /= max(weight, 1e-6);
        float alpha = clamp(sum.a, 0.0, 1.0);
        result = float4(clamp(sum.rgb, 0.0, alpha), alpha);
    }
    return result;
}

float gradient_ramp(float t, FilterPass op) {
    int count = int(op.b.w + 0.5);
    float2 stops[8];
    stops[0] = op.c.xy; stops[1] = op.c.zw;
    stops[2] = op.d.xy; stops[3] = op.d.zw;
    stops[4] = op.e.xy; stops[5] = op.e.zw;
    stops[6] = op.f.xy; stops[7] = op.f.zw;
    float2 last = stops[0];
    float out_val = last.y;
    bool done = (t <= last.x);
    [unroll] for (int k = 1; k < 8; ++k) {
        if (!done && k < count) {
            float2 stop = stops[k];
            if (t <= stop.x) {
                float span = stop.x - last.x;
                out_val = (span <= 0.0) ? stop.y : lerp(last.y, stop.y, (t - last.x) / span);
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
        [unroll] for (int k = 0; k < 5; ++k) {
            sum += gradient_ramp(t + (float(k) / 4.0 - 0.5) * spread, op);
        }
        m = sum / 5.0;
    }
    return inv ? 1.0 - m : m;
}

float4 aux_load(float2 at, float2 dims) {
    int2 p = int2(clamp(at, float2(0.0, 0.0), dims - 1.0));
    return mask_base.Load(int3(p, 0));
}

float4 aux_linear(float2 at, float2 dims) {
    float2 low = floor(at - 0.5);
    float2 high = low + 1.0;
    float2 f = at - 0.5 - low;
    float4 a = lerp(aux_load(low, dims), aux_load(float2(high.x, low.y), dims), f.x);
    float4 b = lerp(aux_load(float2(low.x, high.y), dims), aux_load(high, dims), f.x);
    return lerp(a, b, f.y);
}

float3 lut_texel(uint r, uint g, uint b, uint n, uint cols) {
    uint ty = b / cols;
    uint tx = b - ty * cols;
    return mask_base.Load(int3(int(tx * n + r), int(ty * n + g), 0)).rgb;
}

float luma_wipe_level(int pattern_kind, float2 uv0, float2 size) {
    float2 d = abs(uv0 - 0.5);
    float level = uv0.x;
    if (pattern_kind == 1) {
        level = uv0.y;
    } else if (pattern_kind == 2) {
        level = (uv0.x + uv0.y) * 0.5;
    } else if (pattern_kind == 3) {
        level = d.x * 2.0;
    } else if (pattern_kind == 4) {
        level = d.y * 2.0;
    } else if (pattern_kind == 5) {
        level = max(d.x, d.y) * 2.0;
    } else if (pattern_kind == 6) {
        level = length((uv0 - 0.5) * size) / max(length(size * 0.5), 1e-6);
    } else if (pattern_kind == 7) {
        level = d.x + d.y;
    } else if (pattern_kind == 8) {
        float2 p = (uv0 - 0.5) * size;
        level = dot(p, p) == 0.0 ? 0.0 : frac(atan2(p.x, -p.y) / 6.28318530718 + 1.0);
    } else if (pattern_kind == 9) {
        level = frac(uv0.y * 8.0);
    } else if (pattern_kind == 10) {
        level = frac(uv0.x * 8.0);
    } else if (pattern_kind >= 11) {
        float2 cells = float2(8.0, max(round(8.0 * size.y / max(size.x, 1.0)), 1.0));
        float2 cell = floor(uv0 * cells);
        int odd = (int(cell.x) + int(cell.y)) & 1;
        level = (frac(uv0.x * cells.x) + float(odd)) * 0.5;
    }
    return level;
}

// Each invocation reads only already materialized premultiplied pixels.
// Colour operators alone need straight RGB.
float4 filter_stage(FilterPass op, float2 pos) {
    float2 dims = op.head.yz;
    float code = op.head.x;
    float4 result = float4(0.0, 0.0, 0.0, 0.0);
    if (code == 7.0) {
        result = scale_canvas(op, pos / op.a.xy);
    } else if (code == 8.0) {
        float2 uv0 = pos / dims + op.a.zw;
        if (op.head.w > 0.5) {
            result = canvas_linear(frac(uv0) * dims, dims, true);
        } else if (!(uv0.x < 0.0 || uv0.y < 0.0 || uv0.x > 1.0 || uv0.y > 1.0)) {
            result = canvas_linear(uv0 * dims, dims, false);
        }
    } else if (code == 6.0) {
        float2 at = floor(pos) + op.a.zw;
        if (!(at.x < 0.0 || at.y < 0.0 || at.x >= dims.x || at.y >= dims.y)) {
            result = canvas_load(at, dims);
        }
    } else {
        float2 at = floor(pos);
        float4 c = canvas_load(at, dims);
        if (code == 13.0) {
            result = c;
        } else if (code == 14.0) {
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
            result = float4(op.b.rgb * out_a, out_a);
        } else if (code == 9.0) {
            float4 around = canvas_load(at + float2(1.0, 0.0), dims)
                          + canvas_load(at - float2(1.0, 0.0), dims)
                          + canvas_load(at + float2(0.0, 1.0), dims)
                          + canvas_load(at - float2(0.0, 1.0), dims);
            float3 sharp = c.rgb + (c.rgb * around.a - around.rgb * c.a) * op.a.x;
            result = float4(clamp(sharp, float3(0.0, 0.0, 0.0), float3(c.a, c.a, c.a)), c.a);
        } else if (code == 5.0 || code == 10.0) {
            float m = code == 5.0 ? shape_coverage(op, pos / dims) : gradient_coverage(op, pos);
            if (op.head.w == 0.0) {
                result = c * m;
            } else {
                int2 p = int2(clamp(at, float2(0.0, 0.0), dims - 1.0));
                float4 b = mask_base.Load(int3(p, 0));
                float before = b.a > 0.0 ? clamp(c.a / max(b.a, 1e-8), 0.0, 1.0) : 0.0;
                result = b * clamp(before + (op.head.w == 1.0 ? m : -m), 0.0, 1.0);
            }
        } else if (code == 11.0) {
            float4 sc = c.a > 0.0 ? float4(c.rgb / c.a, c.a) : float4(0.0, 0.0, 0.0, 0.0);
            float2 uv_m = (pos / dims - 0.5) * op.a.yz + 0.5;
            float4 m = aux_linear(uv_m * op.c.xy, op.c.xy);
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
                    rgb = rgb * (float3(1.0, 1.0, 1.0) * (1.0 - strength * m.a) + tint * strength);
                } else if (mode == 3) {
                    rgb = rgb + tint * strength;
                } else {
                    rgb = rgb - tint * strength;
                }
            }
            float4 clamped = clamp(float4(rgb, a), 0.0, 1.0);
            result = float4(clamped.rgb * clamped.a, clamped.a);
        } else if (code == 12.0) {
            float4 sc = c.a > 0.0 ? float4(c.rgb / c.a, c.a) : float4(0.0, 0.0, 0.0, 0.0);
            uint n = uint(op.a.y + 0.5);
            uint cols = uint(op.a.z + 0.5);
            float3 span = max(op.c.xyz - op.b.xyz, float3(1e-6, 1e-6, 1e-6));
            float3 t = clamp((sc.rgb - op.b.xyz) / span, 0.0, 1.0);
            float3 coord = t * float(n - 1u);
            uint3 i0 = uint3(floor(coord));
            uint3 i1 = min(i0 + uint3(1u, 1u, 1u), uint3(n - 1u, n - 1u, n - 1u));
            float3 f = coord - float3(i0);
            float3 c000 = lut_texel(i0.x, i0.y, i0.z, n, cols);
            float3 c100 = lut_texel(i1.x, i0.y, i0.z, n, cols);
            float3 c010 = lut_texel(i0.x, i1.y, i0.z, n, cols);
            float3 c110 = lut_texel(i1.x, i1.y, i0.z, n, cols);
            float3 c001 = lut_texel(i0.x, i0.y, i1.z, n, cols);
            float3 c101 = lut_texel(i1.x, i0.y, i1.z, n, cols);
            float3 c011 = lut_texel(i0.x, i1.y, i1.z, n, cols);
            float3 c111 = lut_texel(i1.x, i1.y, i1.z, n, cols);
            float3 c00 = lerp(c000, c100, f.x);
            float3 c10 = lerp(c010, c110, f.x);
            float3 c01 = lerp(c001, c101, f.x);
            float3 c11 = lerp(c011, c111, f.x);
            float3 c0 = lerp(c00, c10, f.y);
            float3 c1 = lerp(c01, c11, f.y);
            float3 graded = lerp(c0, c1, f.z);
            float4 clamped = clamp(float4(lerp(sc.rgb, graded, op.a.x), sc.a), 0.0, 1.0);
            result = float4(clamped.rgb * clamped.a, clamped.a);
        } else if (code == 20.0) {
            float mode = op.head.w;
            float level = 0.0;
            if (mode < 0.5) {
                level = luma_wipe_level(int(op.a.w), pos / dims, dims);
            } else {
                int2 p = int2(clamp(floor(pos), float2(0.0, 0.0), dims - 1.0));
                float4 m = mask_base.Load(int3(p, 0));
                float3 mrgb = mode < 1.5 ? (m.rgb / max(m.a, 1e-6)) : m.rgb;
                level = luma709(mrgb);
            }
            level = clamp(op.a.z > 0.5 ? 1.0 - level : level, 0.0, 1.0);
            float shown = level;
            if (mode <= 1.5) {
                float t = op.a.x * (1.0 + op.a.y);
                shown = op.a.y > 0.0 ? clamp((t - level) / op.a.y, 0.0, 1.0) : (level < t ? 1.0 : 0.0);
            }
            result = c * shown;
        } else {
            c.rgb /= max(c.a, 1e-6);
            if (code == 4.0) c = correct_color(c, op.a, op.b, op.c, op.d);
            else c = key_pixel(c, uint(code), op.a, op.b, op.c);
            result = float4(c.rgb * c.a, c.a);
        }
    }
    return result;
}

float4 sample_canvas(float2 st, float2 dims, float4 bounds) {
    float2 a = bounds.xy * dims;
    float2 b = (bounds.xy + bounds.zw) * dims;
    float2 lo = floor(min(a, b) + 0.0001) + 0.5;
    float2 hi = ceil(max(a, b) - 0.0001) - 0.5;
    float4 c = canvas_linear(clamp(st * dims, lo, max(lo, hi)), dims, false);
    return float4(c.rgb / max(c.a, 1e-6), c.a);
}

float4 ps_layer(Vertex v) : SV_Target {
    uint flags = layer_fx.flags;
    [branch] if ((flags & 4096u) != 0u) return filter_stage(layer_fx.stage, v.pos.xy);
    float2 local_uv = v.uv;
    float2 dims = dst.zw;
    float2 picture_uv = local_uv;
    float inset = 1.0;
    if ((flags & 128u) != 0u) {
        float4 rect = layer_fx.picture;
        float4 edges = float4(rect.xy, rect.xy + rect.zw);
        if (edges.x * dims.x <= 0.001) edges.x = -1e9;
        if (edges.y * dims.y <= 0.001) edges.y = -1e9;
        if ((1.0 - edges.z) * dims.x <= 0.001) edges.z = 1e9;
        if ((1.0 - edges.w) * dims.y <= 0.001) edges.w = 1e9;
        inset = window_coverage(local_uv, edges);
        picture_uv = clamp((local_uv - rect.xy) / max(rect.zw, 1e-8), 0.0, 1.0);
    }
    float2 st = crop.xy + picture_uv * crop.zw;
    float4 col;
    [branch] if ((flags & 1024u) != 0u) col = sample_canvas(st, layer_fx.stage.head.yz, crop);
    else col = read_picture(st, v.pos.x);

    // Uniform for the draw. Ordinary layers need only the decoded sample
    // and the pipeline's premultiplied blend equation.
    [branch] if ((flags & 3839u) == 0u && radius <= 0.0) {
        float alpha = clamp(col.a, 0.0, 1.0) * opacity;
        col = float4(col.rgb * alpha, alpha);
        if ((flags & 256u) != 0u) col.rgb += 1.0 - alpha;
        return col;
    }

    // Source filters operate on straight decoded colour, before item style.
    if ((flags & 1088u) == 64u && st.y >= 0.75) col = float4(1.0, 1.0, 1.0, 1.0);
    if ((flags & 7u) != 0u) {
        if ((flags & 8u) != 0u) col = correct_color(col, layer_fx.correction, layer_fx.hue, layer_fx.multiply, layer_fx.add);
        uint mode = flags & 3u;
        if (mode != 0u) col = key_pixel(col, mode, layer_fx.key_color, layer_fx.key_range, layer_fx.key_adjust);
        if ((flags & 12u) == 4u) col = correct_color(col, layer_fx.correction, layer_fx.hue, layer_fx.multiply, layer_fx.add);
    }
    col.a = clamp(col.a, 0.0, 1.0);
    col.rgb *= col.a;
    if ((flags & 128u) != 0u) {
        col *= inset;
        col += layer_fx.background * (1.0 - col.a);
    }
    if (radius > 0.0 || (flags & 560u) != 0u) {
        float2 p = (local_uv - 0.5) * dims;
        float2 extent = 0.5 * dims;
        float r = radius;
        if ((flags & 512u) != 0u) r = corner_at(p, layer_fx.corners);
        float d = box_distance(p, extent, r);
        float inside = coverage(d);
        if ((flags & 32u) != 0u) {
            float2 offset_px = float2(layer_fx.offset_x, layer_fx.offset_y);
            if ((flags & 512u) != 0u) r = corner_at(p - offset_px, layer_fx.corners);
            float shifted = box_distance(p - offset_px, extent, r);
            col *= shadow_alpha(shifted, layer_fx.width) * (1.0 - inside);
        } else {
            if ((flags & 16u) != 0u) col = lerp(layer_fx.border, col, coverage(d + layer_fx.width));
            col *= inside;
        }
    }
    if ((flags & 2048u) != 0u) {
        col *= parent_coverage(local_uv, layer_fx.clip_x, layer_fx.clip_y,
            layer_fx.clip_radius, layer_fx.clip_window);
    }
    col *= opacity;
    if ((flags & 256u) != 0u) col.rgb += 1.0 - col.a;
    return col;
}

float4 linear_sample(int2 xy) {
    float4 s = source.Load(int3(clamp(xy, 0, int2(src_size) - 1), 0));
    return float4(to_linear(s.rgb, transfer_id), s.a);
}

float4 ps_scale(float4 pos : SV_Position) : SV_Target {
    float2 scale = float2(src_size) / float2(dst_size);
    float4 value = 0;
    if (scale_mode == 0) {
        // Decode before interpolation. Alpha is already linear.
        float2 center = pos.xy * scale - 0.5;
        int2 p = int2(floor(center));
        float2 t = frac(center);
        value = lerp(lerp(linear_sample(p), linear_sample(p + int2(1, 0)), t.x),
                     lerp(linear_sample(p + int2(0, 1)), linear_sample(p + 1), t.x), t.y);
    } else {
        float2 lo = floor(pos.xy) * scale;
        float2 hi = (floor(pos.xy) + 1.0) * scale;
        int2 end = min(int2(ceil(hi)), int2(src_size));
        float weight = 0;
        [loop] for (int y = int(lo.y); y < end.y; ++y) {
            float wy = min(hi.y, y + 1.0) - max(lo.y, float(y));
            [loop] for (int x = int(lo.x); x < end.x; ++x) {
                float w = wy * (min(hi.x, x + 1.0) - max(lo.x, float(x)));
                value += linear_sample(int2(x, y)) * w;
                weight += w;
            }
        }
        value /= max(weight, 1e-12);
    }
    return float4(from_linear(value.rgb, transfer_id), saturate(value.a));
}

float ps_y(float4 pos : SV_Position) : SV_Target {
    float4 c = source.Load(int3(int2(pos.xy), 0));
    return pack_y_val(key_mode == 2 ? c.a : rgb_to_y(c.rgb, matrix_id), ten_bit, full_range);
}

float3 fetch_rgb(int2 p) {
    return source.Load(int3(max(p, 0), 0)).rgb;
}

float3 horizontal(int2 p) {
    float3 c = fetch_rgb(p);
    float3 right = fetch_rgb(p + int2(1, 0));
    if (siting == 1) return 0.5 * (c + right);
    return 0.25 * (fetch_rgb(p - int2(1, 0)) + 2.0 * c + right);
}

float2 ps_uv(float4 pos : SV_Position) : SV_Target {
    if (key_mode == 2) return pack_uv_val(float2(0, 0), ten_bit, full_range);
    // Left: [1 2 1]/4 across the actual boundary, [1 1]/2 vertically.
    // Center: 2x2 box. TopLeft: [1 2 1]/4 in both directions.
    int2 p = int2(pos.xy) * 2;
    float3 mid = horizontal(p);
    float3 next = horizontal(p + int2(0, 1));
    float3 c = siting == 2 ? 0.25 * (horizontal(p - int2(0, 1)) + 2.0 * mid + next)
                           : 0.5 * (mid + next);
    return pack_uv_val(rgb_to_cbcr(c, matrix_id), ten_bit, full_range);
}

float4 ps_rgb(float4 pos : SV_Position) : SV_Target {
    float4 c = source.Load(int3(int2(pos.xy), 0));
    if (key_mode == 2) return float4(c.aaa, 1);
    if (key_mode == 1) c.a = 1;
    return c;
}
