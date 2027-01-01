struct FilterPass {
    vec4 head, a, b, c, d, e, f;
};

// See compositor.ShaderParams for the shared bit assignments and units.
struct LayerEffects {
    uint flags;
    float width;
    float offset_x;
    float offset_y;
    vec4 border;
    vec4 background;
    vec4 picture;
    vec4 correction;
    vec4 hue;
    vec4 multiply;
    vec4 add;
    vec4 key_color;
    vec4 key_range;
    vec4 key_adjust;
    vec4 corners;
    FilterPass stage;
    vec4 clip_x, clip_y, clip_radius, clip_window;
};

// 124 bytes shared by both stages, below the 128-byte guaranteed minimum.
layout(push_constant) uniform Layer {
    vec4 dst;
    vec4 crop;
    vec4 solid;
    vec2 canvas;
    float radius;
    float opacity;
    float rotation;
    uint kind;
    uint matrix;
    uint fullRange;
    uint lo;
    uint hi;
    uint seed;
    uint width;
    uint height;
    uint pitch;
    uint uvPitch;
    uint offset;
    uint uvOffset;
    uint fxIndex;
    uint flags;
} l;

// A frame owns one persistently mapped buffer, indexed by draw order.
// The flags in push constants let plain draws bypass this buffer entirely.
layout(std430, binding = 2) readonly buffer DrawEffects { LayerEffects effects[]; };
