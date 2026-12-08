#version 450
layout(set = 0, binding = 0) uniform sampler2D tex_diff;
layout(set = 0, binding = 1) uniform sampler2D tex_norm;
layout(set = 0, binding = 2) uniform sampler2D tex_bg;
layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec4 v_col;
layout(location = 2) in vec3 v_screen;
layout(location = 3) in vec2 v_rot;
layout(location = 4) in vec2 v_extra;
layout(location = 0) out vec4 o;
void main() {
    vec4 diff = texture(tex_diff, v_uv) * v_col;
    if (diff.a <= 0.001) discard;
    vec4 nraw = texture(tex_norm, v_uv);
    int fmt = int(v_extra.y + 0.5);
    vec2 nxy;
    if (fmt == 8) {
        nxy = nraw.gr * 2.0 - 1.0;
    } else if ((fmt >= 3 && fmt <= 7) || fmt == 12) {
        nxy = nraw.wy * 2.0 - vec2(0.965, 1.0);
    } else {
        nxy = nraw.wy * 2.0 - 1.0;
    }
    vec2 rn = vec2(nxy.x * v_rot.x - nxy.y * v_rot.y, nxy.x * v_rot.y + nxy.y * v_rot.x);
    vec2 suv = clamp(v_screen.xy / v_screen.z * 0.5 + 0.5 + rn * v_extra.x * diff.a, vec2(0.0), vec2(1.0));
    vec3 bg = texture(tex_bg, suv).rgb;
    o = vec4(bg * mix(vec3(1.0), diff.rgb, 0.2), diff.a);
}
