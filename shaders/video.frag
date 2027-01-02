#version 450

layout(set = 0, binding = 0) uniform sampler2D tex_y;
layout(set = 0, binding = 1) uniform sampler2D tex_uv; // or the HDR bloom
layout(set = 0, binding = 2) uniform sampler2D tex_lut;

layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec4 v_col;
layout(location = 2) in vec4 v_grade;
layout(location = 3) in vec2 v_mode;
layout(location = 4) in vec2 v_hdr;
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

// WE's 13-tap bloom blur (downsample_eighth_blur_v / blur_h_bloom).
const float W[13] = float[](0.006299, 0.017298, 0.039533, 0.075189, 0.119007, 0.156756, 0.171834, 0.156756, 0.119007, 0.075189, 0.039533, 0.017298, 0.006299);

vec3 blur(vec2 s) {
    vec3 c = vec3(0.0);
    for (int i = 0; i < 13; i++) c += texture(tex_y, v_uv + s * float(i - 6)).rgb * W[i];
    return c;
}

vec3 to_linear(vec3 c) {
    return mix(c / 12.92, pow((c + 0.055) / 1.055, vec3(2.4)), step(0.04045, c));
}

vec3 to_srgb(vec3 c) {
    c = clamp(c, 0.0, 1.0);
    return mix(c * 12.92, 1.055 * pow(c, vec3(1.0 / 2.4)) - 0.055, step(0.0031308, c));
}

const float HDR_MAX = 65504.0;

vec3 clean_hdr(vec3 c) {
    c = mix(c, vec3(0.0), isnan(c));
    c = mix(c, vec3(0.0), lessThanEqual(c, vec3(0.0)));
    c = mix(c, vec3(HDR_MAX), greaterThan(c, vec3(HDR_MAX)));
    return c;
}

vec3 srgb_to_linear(vec3 c) {
    c = clean_hdr(c);
    return mix(c / 12.92, pow((c + 0.055) / 1.055, vec3(2.4)), step(vec3(0.04045), c));
}

// ITU-R BT.2087 linear Rec.709 -> linear Rec.2020 (column-major).
const mat3 REC709_TO_REC2020 = mat3(
    vec3(0.6274040, 0.0690970, 0.0163916),
    vec3(0.3292820, 0.9195400, 0.0880132),
    vec3(0.0433136, 0.0113612, 0.8955950)
);

// Converts linear Rec.709 in 80-nit units to SMPTE ST.2084 PQ Rec.2020 [0, 1].
vec3 linear_scrgb_to_pq2020(vec3 scrgb) {
    vec3 rec2020 = REC709_TO_REC2020 * clean_hdr(scrgb);
    vec3 y = clamp(rec2020 * (80.0 / 10000.0), 0.0, 1.0);
    const float m1 = 2610.0 / 16384.0;
    const float m2 = 2523.0 / 4096.0 * 128.0;
    const float c1 = 3424.0 / 4096.0;
    const float c2 = 2413.0 / 4096.0 * 32.0;
    const float c3 = 2392.0 / 4096.0 * 32.0;
    vec3 ym1 = pow(y, vec3(m1));
    vec3 pq = pow((c1 + c2 * ym1) / (1.0 + c3 * ym1), vec3(m2));
    return mix(vec3(0.0), pq, greaterThan(y, vec3(0.0)));
}

vec3 apply_grade(vec3 rgb, int mode) {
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
    return rgb;
}

void main() {
    int mode = int(v_mode.y + 0.5);
    vec2 t = v_grade.xy;
    if ((mode & 4) != 0) {
        // downsample_quarter_bloom: 4 taps, threshold, saturation boost, strength and tint.
        vec3 a = (texture(tex_y, v_uv - t).rgb + texture(tex_y, v_uv + t).rgb + texture(tex_y, v_uv + vec2(-t.x, t.y)).rgb + texture(tex_y, v_uv + vec2(t.x, -t.y)).rgb) * 0.25;
        a *= clamp(max(max(a.r, a.g), a.b) - v_grade.z, 0.0, 1.0);
        a = 2.0 * a - dot(vec3(0.2989, 0.5870, 0.1140), a);
        o = vec4(max(vec3(0.0), a * v_grade.w * v_col.rgb), 1.0);
        return;
    }
    if ((mode & 8) != 0) { o = vec4(blur(vec2(t.x * 8.0, 0.0)), 1.0); return; }
    if ((mode & 16) != 0) { o = vec4(blur(vec2(0.0, t.y * 8.0)), 1.0); return; }
    bool hdr = (mode & 32) != 0, graded = (mode & 1) != 0 || v_mode.x > 0.0;
    bool linear_output = (mode & 64) != 0, display_hdr = (mode & 128) != 0;
    vec3 rgb;
    if ((mode & 2) != 0) {
        rgb = texture(tex_y, v_uv).rgb;
    } else if (hdr) {
        // combine_hdr: the 16-bit scene plus its bloom. WE's screen buffer is linear at Ultra, so color options act on linear light.
        vec2 d = 1.0 / vec2(textureSize(tex_y, 0));
        vec3 bloom = (texture(tex_uv, v_uv + d).rgb + texture(tex_uv, v_uv - d).rgb + texture(tex_uv, v_uv + vec2(d.x, -d.y)).rgb + texture(tex_uv, v_uv + vec2(-d.x, d.y)).rgb) * 0.25;
        if (display_hdr) {
            // Preserve >1.0 scene highlights while matching Ultra's linear-light grading on the [0, 1] SDR base,
            // so color sliders behave identically to Ultra and lut()'s [0, 1] clamp never clips HDR highlights.
            vec3 raw = clean_hdr(texture(tex_y, v_uv).rgb);
            vec3 base = min(raw, vec3(1.0));
            vec3 excess = raw - base;
            if (graded) {
                base = to_linear(base);
                base = apply_grade(base, mode);
                base = to_srgb(clean_hdr(base));
            }
            vec3 albedo = base + excess + clean_hdr(bloom);
            float sdr_white_scale = v_hdr.x;
            float hdr_boost = v_hdr.y;
            float hdr_factors = hdr_boost * smoothstep(1.0, 5.0, dot(vec3(0.299, 0.587, 0.114), albedo)) + sdr_white_scale;
            rgb = clean_hdr(srgb_to_linear(albedo) * hdr_factors);
        } else {
            rgb = clamp(texture(tex_y, v_uv).rgb + bloom, 0.0, 1.0);
            if (graded) rgb = to_linear(rgb);
        }
    } else {
        // BT.709 limited-range NV12 -> RGB
        float y = (texture(tex_y, v_uv).r - (16.0 / 255.0)) * (255.0 / 219.0);
        vec2 cbcr = (texture(tex_uv, v_uv).rg - vec2(128.0 / 255.0)) * (255.0 / 224.0);
        rgb = clamp(vec3(y + 1.5748 * cbcr.y, y - 0.187324 * cbcr.x - 0.468124 * cbcr.y, y + 1.8556 * cbcr.x), 0.0, 1.0);
    }
    if (!display_hdr) {
        rgb = apply_grade(rgb, mode);
    }
    if (hdr && graded && !display_hdr) rgb = to_srgb(rgb);
    if (linear_output && !display_hdr) rgb = srgb_to_linear(clamp(rgb, 0.0, 1.0)) * v_hdr.x;
    if (linear_output) {
        float fade_a = isnan(v_col.a) ? 0.0 : clamp(v_col.a, 0.0, 1.0);
        if (fade_a > 0.0) {
            rgb = mix(clean_hdr(rgb), srgb_to_linear(v_col.rgb) * v_hdr.x, fade_a);
        }
        rgb = linear_scrgb_to_pq2020(clean_hdr(rgb));
        o = vec4(rgb, 1.0);
    } else {
        o = vec4(rgb, 1.0) * v_col;
    }
}
