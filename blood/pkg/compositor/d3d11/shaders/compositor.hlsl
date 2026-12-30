// Shader Model 5. The eight registers match Constants in d3d11.c.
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
};

Texture2D<float4> source : register(t0);
Texture2D<float2> chroma : register(t1);
SamplerState linear_clamp : register(s0);

struct Vertex {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

Vertex vs_layer(uint id : SV_VertexID) {
    Vertex v;
    v.uv = float2(id & 1, id >> 1);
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

float4 ps_layer(Vertex v) : SV_Target {
    float mask = 1.0;
    if (radius > 0.0) {
        float2 size = max(dst.zw, 1.0);
        float r = min(radius, 0.5 * min(size.x, size.y));
        float2 q = abs((v.uv - 0.5) * size) - (0.5 * size - r);
        float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
        mask = 1.0 - smoothstep(-0.75, 0.75, d);
        clip(mask - 0.0005);
    }

    float2 uv = crop.xy + v.uv * crop.zw;
    float4 col = solid;
    if (kind == 1) {
        col = source.SampleLevel(linear_clamp, uv, 0);
    } else if (kind == 2 || kind == 3) {
        float multiplier = kind == 3 ? 65535.0 / 64.0 : 255.0;
        float scale = kind == 3 ? 4.0 : 1.0;
        float full = kind == 3 ? 1023.0 : 255.0;
        float y = source.SampleLevel(linear_clamp, uv, 0).r * multiplier;
        float2 cc = chroma.SampleLevel(linear_clamp, uv, 0) * multiplier - 128.0 * scale;
        y = full_range ? y / full : (y / scale - 16.0) / 219.0;
        cc /= full_range ? full : 224.0 * scale;
        col = float4(ycbcr_to_rgb(y, cc.x, cc.y, matrix_id), 1);
    } else if (kind == 4) {
        float grey = saturate((v.pos.x - 0.5) / max(canvas.x - 1.0, 1.0));
        col = float4(grey.xxx, 1);
    } else if (kind == 5) {
        col = float4(eval_test_pattern(v.uv, frame_low, frame_high, pattern_seed), 1);
    }
    col.a = saturate(col.a * mask * opacity);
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
