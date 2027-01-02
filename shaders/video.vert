#version 450

layout(push_constant) uniform PC {
    mat4 mvp;
    vec4 uv;
    vec4 col;
    vec2 sz;
    vec2 extra;
} pc;

layout(location = 0) in vec3 pos;
layout(location = 1) in vec2 uv;

layout(location = 0) out vec2 v_uv;
layout(location = 1) out vec4 v_col;
layout(location = 2) out vec4 v_grade;
layout(location = 3) out vec2 v_mode;
layout(location = 4) out vec2 v_hdr;

void main() {
    gl_Position = pc.mvp * vec4(pos, 1.0);
    v_uv = uv;
    v_col = pc.col;
    v_grade = pc.uv;
    v_mode = pc.extra;
    v_hdr = pc.sz;
}
