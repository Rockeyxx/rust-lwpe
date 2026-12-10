#version 450

layout(set = 0, binding = 0) uniform sampler2D tex_y;
layout(set = 0, binding = 1) uniform sampler2D tex_uv;
layout(set = 0, binding = 2) uniform sampler2D tex_lut;

layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec4 v_col;
layout(location = 2) in vec4 v_grade;
layout(location = 3) in vec2 v_mode;
layout(location = 0) out vec4 o;

vec3 hsv2rgb(vec3 c) {
    vec4 K = vec4(1.0, 2.0 / 3.0, 1.0 / 3.0, 3.0);
    vec3 p = abs(fract(c.xxx + K.xyz) * 6.0 - K.www);
    return c.z * mix(K.xxx, clamp(p - K.xxx, 0.0, 1.0), c.y);
}

vec3 rgb2hsv(vec3 c) {
    vec4 P = (c.g < c.b) ? vec4(c.bg, -1.0, 2.0 / 3.0) : vec4(c.gb, 0.0, -1.0 / 3.0);
    vec4 Q = (c.r < P.x) ? vec4(P.xyw, c.r) : vec4(c.r, P.yzx);
    float C = Q.x - min(Q.w, Q.y);
    float H = abs((Q.w - Q.y) / (6.0 * C + 1e-10) + Q.z);
    return vec3(H, C / (Q.x + 1e-10), Q.x);
}

vec3 lut(vec3 c) {
    c = clamp(c, 0.0, 1.0);
    float b = c.b * 31.0;
    float s0 = floor(b);
    vec2 uv = vec2((c.r * 31.0 + 0.5) / 32.0, (c.g * 31.0 + 0.5) / 1024.0);
    vec3 a = textureLod(tex_lut, uv + vec2(0.0, s0 / 32.0), 0.0).rgb;
    vec3 d = textureLod(tex_lut, uv + vec2(0.0, min(s0 + 1.0, 31.0) / 32.0), 0.0).rgb;
    return mix(a, d, b - s0);
}

void main() {
    int mode = int(v_mode.y + 0.5);
    vec3 rgb;
    if ((mode & 2) != 0) {
        rgb = texture(tex_y, v_uv).rgb;
    } else {
        // BT.709 limited-range NV12 -> RGB
        float y = (texture(tex_y, v_uv).r - (16.0 / 255.0)) * (255.0 / 219.0);
        vec2 cbcr = (texture(tex_uv, v_uv).rg - vec2(128.0 / 255.0)) * (255.0 / 224.0);
        rgb = clamp(vec3(y + 1.5748 * cbcr.y, y - 0.187324 * cbcr.x - 0.468124 * cbcr.y, y + 1.8556 * cbcr.x), 0.0, 1.0);
    }
    if ((mode & 1) != 0) {
        rgb = mix(vec3(0.5), rgb, v_grade.y);
        vec3 hsv = rgb2hsv(rgb);
        hsv.z *= v_grade.x;
        hsv.y *= v_grade.z;
        hsv.x += v_grade.w;
        rgb = hsv2rgb(hsv);
    }
    if (v_mode.x > 0.0) {
        rgb = mix(rgb, lut(rgb), v_mode.x);
    }
    o = vec4(rgb, 1.0) * v_col;
}
