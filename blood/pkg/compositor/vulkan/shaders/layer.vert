#version 460
#extension GL_GOOGLE_include_directive : require
#include "layer.glsl"
layout(location = 0) out vec2 uv;

void main() {
    uv = vec2(gl_VertexIndex & 1, gl_VertexIndex >> 1);
    vec2 p = (uv - .5) * l.dst.zw;
    float c = cos(l.rotation), s = sin(l.rotation);
    vec2 pos = l.dst.xy + .5 * l.dst.zw + mat2(c, s, -s, c) * p;
    gl_Position = vec4(2.0 * pos / l.canvas - 1.0, 0, 1);
}
