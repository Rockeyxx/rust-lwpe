#version 450
layout(push_constant) uniform PC {
    mat4 mvp;
    vec4 uv;
    vec4 color;
    vec2 size;
    vec2 extra; // extra.x = refract_amount, extra.y = tex1_fmt
} pc;
layout(location = 0) in vec4 ipos;
layout(location = 1) in vec4 isize;
layout(location = 2) in vec4 icol;
layout(location = 3) in vec4 iuv;
layout(location = 0) out vec2 v_uv;
layout(location = 1) out vec4 v_col;
layout(location = 2) out vec3 v_screen;
layout(location = 3) out vec2 v_rot;
layout(location = 4) out vec2 v_extra;
const vec2 corners[6] = vec2[](vec2(0, 0), vec2(1, 0), vec2(0, 1), vec2(0, 1), vec2(1, 0), vec2(1, 1));
void main() {
    vec2 c = corners[gl_VertexIndex];
    vec2 local = (c - 0.5) * pc.size * isize.xy;
    float s = sin(ipos.w), k = cos(ipos.w);
    vec3 p = vec3(local.x * k - local.y * s, local.x * s + local.y * k, 0.0) + ipos.xyz;
    gl_Position = pc.mvp * vec4(p, 1.0);
    v_uv = pc.uv.xy + (iuv.xy + vec2(c.x, 1.0 - c.y) * iuv.zw) * pc.uv.zw;
    v_col = pc.color * icol;
    v_screen = gl_Position.xyw;
    v_rot = vec2(k, -s);
    v_extra = pc.extra;
}
