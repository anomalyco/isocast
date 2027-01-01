#version 450
#extension GL_GOOGLE_include_directive : require
#include "layer.glsl"
layout(location = 0) out vec2 uv;

void main() {
    uv = vec2(gl_VertexIndex & 1, gl_VertexIndex >> 1);
    // Grow geometry without stretching the local mask or source UVs.
    uint flags = l.flags;
    float margin = l.radius > 0.0 || (flags & 528u) != 0u ? 2.0 : 0.0;
    if ((flags & 32u) != 0u) {
        margin = 2.0 + 1.5 * effects[l.fxIndex].width + max(abs(effects[l.fxIndex].offset_x), abs(effects[l.fxIndex].offset_y));
    }
    uv += (2.0 * uv - 1.0) * margin / max(l.dst.zw, 0.0001);
    vec2 p = (uv - .5) * l.dst.zw;
    float c = cos(l.rotation), s = sin(l.rotation);
    vec2 pos = l.dst.xy + .5 * l.dst.zw + mat2(c, s, -s, c) * p;
    gl_Position = vec4(2.0 * pos / l.canvas - 1.0, 0, 1);
}
