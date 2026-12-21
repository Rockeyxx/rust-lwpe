#version 450

// One pass of WE's HDR bloom chain (hdr_downsample), drawn with video.vert.
layout(set = 0, binding = 0) uniform sampler2D tex;

layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec4 v_col;
layout(location = 2) in vec4 v_grade; // tap offset, threshold, knee
layout(location = 3) in vec2 v_mode;  // scatter, pass
layout(location = 0) out vec4 o;

const int THRESHOLD = 0;
const int UP = 2;
const int UP_BICUBIC = 3;

vec4 cubic(float v) {
    vec4 n = vec4(1.0, 2.0, 3.0, 4.0) - v;
    vec4 s = n * n * n;
    float x = s.x;
    float y = s.y - 4.0 * s.x;
    float z = s.z - 4.0 * s.y + 6.0 * s.x;
    return vec4(x, y, z, 6.0 - x - y - z) / 6.0;
}

// Cubic B-spline in four linear fetches. The source size comes from the offset, as in WE: an odd size is not rounded.
vec3 bicubic(vec2 uv) {
    vec2 texel = v_grade.xy * 2.0;
    vec2 p = uv / texel - 0.5;
    vec2 f = fract(p);
    p -= f;
    vec4 cx = cubic(f.x), cy = cubic(f.y);
    vec4 s = vec4(cx.xz + cx.yw, cy.xz + cy.yw);
    vec4 at = (p.xxyy + vec2(-0.5, 1.5).xyxy + vec4(cx.yw, cy.yw) / s) * texel.xxyy;
    vec3 top = mix(texture(tex, at.yz).rgb, texture(tex, at.xz).rgb, s.x / (s.x + s.y));
    vec3 bottom = mix(texture(tex, at.yw).rgb, texture(tex, at.xw).rgb, s.x / (s.x + s.y));
    return mix(bottom, top, s.z / (s.z + s.w));
}

vec3 tap(vec2 uv, int pass) {
    return pass == UP_BICUBIC ? bicubic(uv) : texture(tex, uv).rgb;
}

void main() {
    int pass = int(v_mode.y + 0.5);
    vec4 t = vec4(v_grade.xy, -v_grade.xy);
    vec3 c = (tap(v_uv + t.xy, pass) + tap(v_uv + t.zy, pass) + tap(v_uv + t.xw, pass) + tap(v_uv + t.zw, pass)) * 0.25;
    if (pass >= UP) c *= v_mode.x;
    if (pass == THRESHOLD) {
        float threshold = v_grade.z, knee = v_grade.w;
        c = max(vec3(0.0), c);
        float b = max(c.r, max(c.g, c.b));
        float soft = clamp(b - threshold + knee, 0.0, 2.0 * knee);
        soft = soft * soft * 0.25 / (knee + 1e-5);
        c *= max(soft, b - threshold) / max(b, 1e-5) * v_col.rgb;
    }
    o = vec4(c, 1.0);
}
