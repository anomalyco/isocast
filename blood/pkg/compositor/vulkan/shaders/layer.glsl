// Same 116 bytes for both stages, including the packed surface layout in bytes.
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
} l;
