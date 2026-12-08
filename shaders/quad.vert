#version 450
// One textured quad per instance. Images draw one instance; particles/trails draw many.
layout(push_constant) uniform PC {
    mat4 mvp;     // scene or 3D perspective space -> clip space
    vec4 uv;      // texture sub-rect: offset.xy, scale.zw (non-power-of-two padding)
    vec4 color;   // rgb tint (with overbright), a = layer alpha
    vec2 size;    // quad base size (image size, or [1, 1] for particles)
    vec2 extra;   // unused by quad shader (shared Push layout with refract)
} pc;
layout(location = 0) in vec4 ipos;  // x, y, z, rotation (radians)
layout(location = 1) in vec4 isize; // sx, sy, 0, 0
layout(location = 2) in vec4 icol;  // rgba
layout(location = 3) in vec4 iuv;   // animation frame / sub-slice: offset.xy, scale.zw
layout(location = 0) out vec2 v_uv;
layout(location = 1) out vec4 v_col;
const vec2 corners[6] = vec2[](vec2(0, 0), vec2(1, 0), vec2(0, 1), vec2(0, 1), vec2(1, 0), vec2(1, 1));
void main() {
    vec2 c = corners[gl_VertexIndex];
    vec2 local = (c - 0.5) * pc.size * isize.xy;
    float s = sin(ipos.w), k = cos(ipos.w);
    vec3 p = vec3(local.x * k - local.y * s, local.x * s + local.y * k, 0.0) + ipos.xyz;
    gl_Position = pc.mvp * vec4(p, 1.0);
    v_uv = pc.uv.xy + (iuv.xy + vec2(c.x, 1.0 - c.y) * iuv.zw) * pc.uv.zw;
    v_col = pc.color * icol;
}
