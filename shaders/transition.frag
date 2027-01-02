#version 450

// Wallpaper Engine playlist transitions: the old wallpaper's last frame (u_prev) gives way to the
// new wallpaper (u_next). Drawn with video.vert, whose `uv` push constant arrives here as
// p = (progress 0..1, transition id 0..26, width / height, random seed 0..1).

layout(set = 0, binding = 0) uniform sampler2D u_prev;
layout(set = 0, binding = 1) uniform sampler2D u_next;

layout(location = 0) in vec2 v_uv;
layout(location = 2) in vec4 p;
layout(location = 4) in vec2 v_hdr;
layout(location = 0) out vec4 o;

const float PI = 3.14159265;
const float HDR_MAX = 65504.0;
const float SDR_WHITE_NITS = 203.0;
const float PQ_MAX_NITS = 10000.0;
const float PQ_M1 = 2610.0 / 16384.0;
const float PQ_M2 = 2523.0 / 4096.0 * 128.0;
const float PQ_C1 = 3424.0 / 4096.0;
const float PQ_C2 = 2413.0 / 4096.0 * 32.0;
const float PQ_C3 = 2392.0 / 4096.0 * 32.0;

// ITU-R BT.2087 linear Rec.709 <-> linear Rec.2020 (column-major).
const mat3 REC709_TO_REC2020 = mat3(
    vec3(0.6274040, 0.0690970, 0.0163916),
    vec3(0.3292820, 0.9195400, 0.0880132),
    vec3(0.0433136, 0.0113612, 0.8955950)
);
const mat3 REC2020_TO_REC709 = mat3(
    vec3( 1.6604910, -0.1245505, -0.0181508),
    vec3(-0.5876411,  1.1328999, -0.1005789),
    vec3(-0.0728499, -0.0083494,  1.1187297)
);

vec3 clean_hdr(vec3 c) {
    c = mix(c, vec3(0.0), isnan(c));
    c = mix(c, vec3(0.0), lessThanEqual(c, vec3(0.0)));
    c = mix(c, vec3(HDR_MAX), greaterThan(c, vec3(HDR_MAX)));
    return c;
}

vec3 pq2020_to_ext_srgb(vec3 pq) {
    vec3 x = clamp(clean_hdr(pq), 0.0, 1.0);
    vec3 xp = pow(max(x, vec3(1e-30)), vec3(1.0 / PQ_M2));
    vec3 num = max(xp - PQ_C1, vec3(0.0));
    vec3 den = max(PQ_C2 - PQ_C3 * xp, vec3(1e-6));
    vec3 ratio = num / den;
    vec3 y = mix(vec3(0.0), pow(max(ratio, vec3(1e-30)), vec3(1.0 / PQ_M1)), greaterThan(ratio, vec3(0.0)));
    y = mix(vec3(0.0), y, greaterThan(x, vec3(0.0)));
    vec3 lin709 = clean_hdr(REC2020_TO_REC709 * (y * PQ_MAX_NITS)) / SDR_WHITE_NITS;
    return mix(lin709 * 12.92, 1.055 * pow(max(lin709, vec3(0.0031308)), vec3(1.0 / 2.4)) - 0.055, step(vec3(0.0031308), lin709));
}

vec3 ext_srgb_to_pq2020(vec3 srgb) {
    vec3 c = clean_hdr(srgb);
    vec3 lin709 = mix(c / 12.92, pow((c + 0.055) / 1.055, vec3(2.4)), step(vec3(0.04045), c));
    vec3 nits2020 = clean_hdr(REC709_TO_REC2020 * (lin709 * SDR_WHITE_NITS));
    vec3 y = clamp(nits2020 / PQ_MAX_NITS, 0.0, 1.0);
    vec3 ym1 = pow(max(y, vec3(1e-30)), vec3(PQ_M1));
    vec3 pq = pow((PQ_C1 + PQ_C2 * ym1) / (1.0 + PQ_C3 * ym1), vec3(PQ_M2));
    return mix(vec3(0.0), pq, greaterThan(y, vec3(0.0)));
}

float hash12(vec2 q) {
    vec3 h = fract(vec3(q.xyx) * 0.1031);
    h += dot(h, h.yzx + 33.33);
    return fract((h.x + h.y) * h.z);
}

vec2 hash22(vec2 q) {
    vec3 h = fract(vec3(q.xyx) * vec3(0.1031, 0.1030, 0.0973));
    h += dot(h, h.yzx + 33.33);
    return fract((h.xx + h.yz) * h.zy);
}

float noise(vec2 q) {
    vec2 i = floor(q), f = fract(q);
    vec2 u = f * f * (3.0 - 2.0 * f);
    return mix(mix(hash12(i), hash12(i + vec2(1.0, 0.0)), u.x), mix(hash12(i + vec2(0.0, 1.0)), hash12(i + vec2(1.0, 1.0)), u.x), u.y);
}

// 0..1, spread out from fbm's bunching around 0.5.
float fbm(vec2 q) {
    float s = 0.0, a = 0.5;
    for (int i = 0; i < 5; i++) {
        s += a * noise(q);
        q = q * 2.03 + vec2(17.0, 9.0);
        a *= 0.5;
    }
    return clamp((s / 0.96875 - 0.2) / 0.6, 0.0, 1.0);
}

// How far `n` (0..1, when this pixel turns) has turned at progress t, with a soft edge `w` wide.
// 0 for every n at t = 0 and 1 for every n at t = 1.
float reveal(float n, float t, float w) {
    return smoothstep(n - w, n + w, mix(-w, 1.0 + w, t));
}

vec4 P(vec2 uv) {
    vec4 c = texture(u_prev, uv);
    if (v_hdr.x > 0.5) c.rgb = pq2020_to_ext_srgb(c.rgb);
    return c;
}
vec4 N(vec2 uv) {
    vec4 c = texture(u_next, uv);
    if (v_hdr.x > 0.5) c.rgb = pq2020_to_ext_srgb(c.rgb);
    return c;
}

bool inside(vec2 uv) { return all(greaterThanEqual(uv, vec2(0.0))) && all(lessThanEqual(uv, vec2(1.0))); }

// Distance-to-centre in screen proportions: 0 at the centre, 1 at the corners.
float radial(vec2 uv, float aspect) {
    vec2 d = (uv - 0.5) * vec2(aspect, 1.0);
    return length(d) / length(vec2(aspect, 1.0) * 0.5);
}

vec2 rotate(vec2 v, float a) {
    float c = cos(a), s = sin(a);
    return vec2(c * v.x - s * v.y, s * v.x + c * v.y);
}

// Nearest and second-nearest jittered cell points: (F1, F2, cell id hash).
vec3 voronoi(vec2 q, float seed) {
    vec2 i = floor(q);
    float f1 = 8.0, f2 = 8.0, id = 0.0;
    for (int y = -1; y <= 1; y++) {
        for (int x = -1; x <= 1; x++) {
            vec2 c = i + vec2(x, y);
            vec2 pt = c + 0.1 + 0.8 * hash22(c + seed * 31.0);
            float d = length(q - pt);
            if (d < f1) {
                f2 = f1;
                f1 = d;
                id = hash12(c + seed * 17.0);
            } else if (d < f2) {
                f2 = d;
            }
        }
    }
    return vec3(f1, f2, id);
}

vec4 transition(int mode, vec2 uv, float t, float aspect, float seed) {
    float e = smoothstep(0.0, 1.0, t);
    float tri = sin(PI * t);
    bool flip = seed > 0.5;
    switch (mode) {
    case 0: // Fade
        return mix(P(uv), N(uv), t);
    case 1: { // Mosaic: square tiles turn over in random order
        vec2 cells = vec2(max(1.0, floor(16.0 * aspect + 0.5)), 16.0);
        vec2 c = floor(uv * cells);
        float m = reveal(hash12(c + seed * 97.0), t, 0.06);
        vec2 f = fract(uv * cells) - 0.5;
        // the tile shrinks out of its old picture and grows into the new one
        float s = abs(1.0 - 2.0 * m);
        bool face = abs(f.x) <= 0.5 * s && abs(f.y) <= 0.5 * s;
        vec4 tile = m < 0.5 ? P(uv) : N(uv);
        return face ? tile : mix(P(uv), N(uv), step(0.5, m)) * 0.35;
    }
    case 2: { // Diffuse: a fine random dissolve
        vec2 px = floor(uv * vec2(textureSize(u_next, 0)) * 0.5);
        return mix(P(uv), N(uv), reveal(hash12(px + seed * 131.0), t, 0.04));
    }
    case 3: { // Horizontal slide: the new picture pushes the old one out
        float x = flip ? uv.x - e : uv.x + e;
        return x >= 0.0 && x <= 1.0 ? P(vec2(x, uv.y)) : N(vec2(flip ? x + 1.0 : x - 1.0, uv.y));
    }
    case 4: { // Vertical slide
        float y = flip ? uv.y - e : uv.y + e;
        return y >= 0.0 && y <= 1.0 ? P(vec2(uv.x, y)) : N(vec2(uv.x, flip ? y + 1.0 : y - 1.0));
    }
    case 5: // Horizontal fade: a soft wipe across
        return mix(P(uv), N(uv), reveal(flip ? 1.0 - uv.x : uv.x, t, 0.2));
    case 6: // Vertical fade
        return mix(P(uv), N(uv), reveal(flip ? 1.0 - uv.y : uv.y, t, 0.2));
    case 7: // Clouds
        return mix(P(uv), N(uv), reveal(fbm(uv * vec2(aspect, 1.0) * 3.0 + seed * 50.0), t, 0.12));
    case 8: { // Burnt paper: a charred, glowing edge eats the old picture
        float n = fbm(uv * vec2(aspect, 1.0) * 4.0 + seed * 50.0);
        float d = n - mix(-0.16, 1.16, t);
        if (d < 0.0) return mix(N(uv), vec4(0.0, 0.0, 0.0, 1.0), smoothstep(-0.03, 0.0, d) * 0.8);
        vec4 old = P(uv);
        float burn = 1.0 - smoothstep(0.0, 0.14, d);
        vec3 glow = mix(vec3(1.0, 0.85, 0.3), vec3(0.6, 0.12, 0.0), smoothstep(0.0, 0.05, d));
        vec3 c = mix(old.rgb * (1.0 - 0.7 * burn), glow, (1.0 - smoothstep(0.0, 0.06, d)) * 0.9);
        return vec4(c, old.a);
    }
    case 9: // Circular: a circle opens from the centre
        return mix(P(uv), N(uv), reveal(radial(uv, aspect), t, 0.02));
    case 10: { // Zipper: strips of the new picture slide in alternately from top and bottom
        float k = floor(uv.x * 24.0);
        float dir = mod(k, 2.0) < 1.0 ? 1.0 : -1.0;
        float y = uv.y + dir * (1.0 - e);
        return y >= 0.0 && y <= 1.0 ? N(vec2(uv.x, y)) : P(uv);
    }
    case 11: { // Door: the old picture opens as two doors
        float half_w = 0.5 * (1.0 - e);
        float shade = 1.0 - 0.5 * e;
        if (uv.x < half_w) return vec4(P(vec2(uv.x + 0.5 * e, uv.y)).rgb * shade, 1.0);
        if (uv.x > 1.0 - half_w) return vec4(P(vec2(uv.x - 0.5 * e, uv.y)).rgb * shade, 1.0);
        return N(uv);
    }
    case 12: { // Lines: horizontal lines wipe across at different times, in alternating directions
        float k = floor(uv.y * 24.0);
        float x = mod(k, 2.0) < 1.0 ? uv.x : 1.0 - uv.x;
        return mix(P(uv), N(uv), reveal(0.7 * x + 0.3 * hash12(vec2(k, seed * 59.0)), t, 0.02));
    }
    case 13: { // Zoom: the old picture rushes towards the viewer as the new one settles in
        vec2 c = uv - 0.5;
        vec4 a = P(c / (1.0 + 2.0 * e) + 0.5);
        vec4 b = N(c / (1.0 + 0.5 * (1.0 - e)) + 0.5);
        return mix(a, b, e);
    }
    case 14: { // Drip: the new picture runs down from the top in drips
        float drips = noise(vec2(uv.x * 40.0 * aspect / 1.78, seed * 23.0)) * 0.6 + noise(vec2(uv.x * 9.0, seed * 7.0)) * 0.4;
        return mix(P(uv), N(uv), reveal(0.65 * uv.y + 0.35 * drips, t, 0.01));
    }
    case 15: { // Pixelate: blocks grow, the picture changes, blocks shrink
        float block = 1.0 + 63.0 * tri;
        vec2 sp = block / vec2(textureSize(u_prev, 0)), sn = block / vec2(textureSize(u_next, 0));
        vec2 qp = (floor(uv / sp) + 0.5) * sp, qn = (floor(uv / sn) + 0.5) * sn;
        return mix(P(qp), N(qn), smoothstep(0.4, 0.6, t));
    }
    case 16: { // Bricks: the new picture is laid brick by brick
        vec2 cells = vec2(10.0, 20.0);
        float row = floor(uv.y * cells.y);
        float col = floor(uv.x * cells.x + (mod(row, 2.0) < 1.0 ? 0.0 : 0.5));
        float m = reveal(0.75 * hash12(vec2(col, row) + seed * 43.0) + 0.25 * (1.0 - uv.y), t, 0.05);
        vec2 f = fract(vec2(uv.x * cells.x + (mod(row, 2.0) < 1.0 ? 0.0 : 0.5), uv.y * cells.y));
        float mortar = step(min(min(f.x, 1.0 - f.x) * 0.5, min(f.y, 1.0 - f.y)), 0.04) * tri;
        vec4 c = mix(P(uv), N(uv), m);
        return vec4(mix(c.rgb, c.rgb * 0.4, mortar * m * (1.0 - m) * 4.0), c.a);
    }
    case 17: { // Paint: brush strokes drag the new picture across
        float band = floor(uv.y * 9.0 + 0.6 * noise(vec2(uv.x * 3.0, seed * 13.0)));
        float bristle = noise(vec2(uv.x * 6.0, uv.y * 90.0) + seed * 29.0);
        float x = mod(band, 2.0) < 1.0 ? uv.x : 1.0 - uv.x;
        return mix(P(uv), N(uv), reveal(clamp(0.72 * x + 0.2 * hash12(vec2(band, seed * 71.0)) + 0.08 * bristle, 0.0, 1.0), t, 0.03));
    }
    case 18: // Fade to black
        return t < 0.5 ? P(uv) * vec4(vec3(1.0 - smoothstep(0.0, 0.5, t)), 1.0) : N(uv) * vec4(vec3(smoothstep(0.5, 1.0, t)), 1.0);
    case 19: { // Twister: both pictures spin into a whirl and out of it
        vec2 d = (uv - 0.5) * vec2(aspect, 1.0);
        float r = length(d) / length(vec2(aspect, 1.0) * 0.5);
        float a = 6.0 * tri * (1.0 - smoothstep(0.0, 1.0, r)) * (flip ? -1.0 : 1.0);
        vec2 q = rotate(d, a) / vec2(aspect, 1.0) + 0.5;
        return mix(P(q), N(q), smoothstep(0.3, 0.7, t));
    }
    case 20: { // Black hole: the old picture is pulled into the centre and swallowed
        vec2 d = (uv - 0.5) * vec2(aspect, 1.0);
        float rmax = length(vec2(aspect, 1.0) * 0.5);
        float r = length(d) / rmax;
        float hole = 1.0 - e;
        if (r >= hole) return N(uv);
        float k = r / max(hole, 1e-4); // where this pixel sits in the shrinking old picture
        vec2 q = rotate(d, 5.0 * e * (1.0 - k)) * (k / max(r, 1e-4)) * rmax / vec2(aspect, 1.0) + 0.5;
        vec4 old = P(r < 1e-4 ? vec2(0.5) : q);
        return vec4(old.rgb * (1.0 - e * smoothstep(0.4, 1.0, k)), old.a);
    }
    case 21: { // CRT: the old picture switches off like a tube, the new one switches on
        float a = t < 0.5 ? t * 2.0 : (1.0 - t) * 2.0;
        float sy = max(1.0 - smoothstep(0.0, 0.6, a), 0.004);
        float sx = max(1.0 - smoothstep(0.6, 1.0, a), 0.002);
        vec2 q = (uv - 0.5) / vec2(sx, sy) + 0.5;
        if (!inside(q)) return vec4(0.0, 0.0, 0.0, 1.0);
        vec4 c = t < 0.5 ? P(q) : N(q);
        float scan = 1.0 - 0.25 * a * step(0.5, fract(uv.y * float(textureSize(u_next, 0).y) * 0.5));
        float glow = 1.0 + 2.0 * smoothstep(0.3, 1.0, a);
        vec3 crt = c.rgb * glow * scan;
        return vec4(v_hdr.x > 0.5 ? crt : min(crt, vec3(1.0)), c.a);
    }
    case 22: { // Radial wipe: a clock hand sweeps around from twelve o'clock
        vec2 d = (uv - 0.5) * vec2(aspect, 1.0) + vec2(1e-6, 0.0);
        float ang = fract(atan(flip ? -d.x : d.x, -d.y) / (2.0 * PI) + 1.0);
        return mix(P(uv), N(uv), reveal(ang, t, 0.004));
    }
    case 23: { // Glass shatter: the old picture cracks into shards that fall away
        vec2 q = uv * vec2(aspect, 1.0) * 6.0;
        vec3 v = voronoi(q, seed);
        float m = reveal(v.z, t, 0.08);
        if (m >= 1.0) return N(uv);
        vec2 fall = vec2((v.z - 0.5) * 0.15, -0.6 * m * m) * m;
        vec2 src = uv + vec2(fall.x, fall.y);
        vec4 shard = inside(src) ? P(src) : vec4(0.0, 0.0, 0.0, 1.0);
        float crack = (1.0 - smoothstep(0.0, 0.05, v.y - v.x)) * smoothstep(0.0, 0.1, t);
        shard.rgb = mix(shard.rgb, vec3(1.0), crack * 0.6);
        return mix(shard, N(uv), m);
    }
    case 24: { // Bullets: holes are shot through the old picture and widen
        vec2 cell = vec2(aspect, 1.0) * 5.0;
        vec2 q = uv * cell;
        vec2 i = floor(q);
        float best = 1e9;
        for (int y = -1; y <= 1; y++) {
            for (int x = -1; x <= 1; x++) {
                vec2 c = i + vec2(x, y);
                vec2 pt = c + 0.1 + 0.8 * hash22(c + seed * 37.0);
                float start = 0.6 * hash12(c + seed * 53.0);
                float r = 1.5 * clamp((t - start) / (1.0 - start), 0.0, 1.0);
                best = min(best, length(q - pt) - r);
            }
        }
        if (best <= 0.0) return N(uv);
        vec4 old = P(uv);
        return vec4(old.rgb * (0.25 + 0.75 * smoothstep(0.0, 0.12, best)), old.a);
    }
    case 25: { // Ice: frost spreads over the old picture and thaws into the new one
        float n = fbm(uv * vec2(aspect, 1.0) * 5.0 + seed * 50.0);
        float crystals = noise(uv * vec2(aspect, 1.0) * 60.0 + seed * 11.0);
        float m = reveal(clamp(0.85 * n + 0.15 * crystals, 0.0, 1.0), t, 0.1);
        float frost = m * (1.0 - m) * 4.0;
        vec2 bend = (vec2(noise(uv * 30.0), noise(uv * 30.0 + 5.0)) - 0.5) * 0.03 * frost;
        vec4 c = mix(P(uv + bend), N(uv + bend), m);
        return vec4(mix(c.rgb, vec3(0.82, 0.92, 1.0), 0.65 * frost), c.a);
    }
    case 26: { // Boilover: the new picture bubbles up from the bottom
        vec3 v = voronoi(uv * vec2(aspect, 1.0) * 9.0 + vec2(0.0, 3.0 * t), seed);
        float bubbles = smoothstep(0.0, 0.5, v.x);
        float n = clamp(0.7 * (1.0 - uv.y) + 0.3 * bubbles, 0.0, 1.0);
        float m = reveal(n, t, 0.03);
        vec2 boil = (vec2(noise(uv * 20.0 + t * 4.0), noise(uv * 20.0 + 7.0 - t * 4.0)) - 0.5) * 0.02 * tri;
        vec4 c = mix(P(uv + boil), N(uv), m);
        float rim = m * (1.0 - m) * 4.0;
        return vec4(c.rgb + rim * 0.25, c.a);
    }
    default:
        return mix(P(uv), N(uv), t);
    }
}

void main() {
    float t = clamp(p.x, 0.0, 1.0);
    if (t <= 0.0) {
        o = texture(u_prev, v_uv);
    } else if (t >= 1.0) {
        o = texture(u_next, v_uv);
    } else {
        o = transition(int(p.y + 0.5), v_uv, t, max(p.z, 1e-3), p.w);
        if (v_hdr.x > 0.5) {
            o.rgb = ext_srgb_to_pq2020(o.rgb);
        }
    }
    o.a = 1.0;
}
