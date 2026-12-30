#version 450
// Shadow caster for a puppet image layer: its skinned vertices through the light's clip matrix. The bones are the ones
// the layer's lit pass draws with, read from that pass's uniform block.
layout(location = 0) in vec3 a_Position;
layout(location = 1) in vec2 a_TexCoord;
layout(location = 4) in uvec4 a_BlendIndices;
layout(location = 5) in vec4 a_BlendWeights;
layout(push_constant) uniform Push {
    mat4 mvp;
    vec4 frame;       // the texture frame's origin and size
    uint bones;       // vec4 index of g_Bones, four per bone
    uint alphas;      // vec4 index of g_BonesAlpha, one per bone; NO_ALPHAS without alpha tracks
    uint bone_count;
    uint opaque;
    float alpha;
} p;
layout(set = 1, binding = 0, std140) uniform LitPass { vec4 u[4096]; };
layout(location = 0) out vec2 v_TexCoord;
layout(location = 1) out float v_Alpha;

const uint NO_ALPHAS = 0xffffffffu;

void main() {
    vec3 pos = vec3(0.0);
    float alpha = 0.0;
    for (int i = 0; i < 4; i++) {
        uint bone = min(a_BlendIndices[i], p.bone_count - 1u);
        float weight = a_BlendWeights[i];
        uint m = p.bones + bone * 4u;
        pos += weight * (u[m].xyz * a_Position.x + u[m + 1u].xyz * a_Position.y + u[m + 2u].xyz * a_Position.z + u[m + 3u].xyz);
        if (p.alphas != NO_ALPHAS) alpha += weight * u[p.alphas + bone].x;
    }
    gl_Position = p.mvp * vec4(pos, 1.0);
    v_TexCoord = p.frame.xy + a_TexCoord * p.frame.zw;
    v_Alpha = p.alpha * (p.alphas != NO_ALPHAS ? clamp(alpha, 0.0, 1.0) : 1.0);
}
