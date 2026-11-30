#version 450

layout(location = 0) out vec2 v_uv;

void main() {
    // Fullscreen triangle covering clip-space [-1, 1] without a vertex buffer.
    vec2 pos = vec2((gl_VertexIndex << 1) & 2, gl_VertexIndex & 2);
    v_uv = pos;
    gl_Position = vec4(pos * 2.0 - 1.0, 0.0, 1.0);
}
