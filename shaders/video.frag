#version 450

layout(set = 0, binding = 0) uniform sampler2D tex_y;
layout(set = 0, binding = 1) uniform sampler2D tex_uv;

layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec4 v_col;
layout(location = 0) out vec4 o;

void main() {
    // BT.709 limited-range NV12 -> RGB
    float y = (texture(tex_y, v_uv).r - (16.0 / 255.0)) * (255.0 / 219.0);
    vec2 cbcr = (texture(tex_uv, v_uv).rg - vec2(128.0 / 255.0)) * (255.0 / 224.0);
    float r = y + 1.5748 * cbcr.y;
    float g = y - 0.187324 * cbcr.x - 0.468124 * cbcr.y;
    float b = y + 1.8556 * cbcr.x;
    o = clamp(vec4(r, g, b, 1.0), 0.0, 1.0) * v_col;
}
