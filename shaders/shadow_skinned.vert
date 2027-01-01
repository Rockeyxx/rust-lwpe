#version 450
// Depth-only shadow caster for a skinned 3D model: its skinned vertices through the light's clip matrix.
// The bones are the ones the model's lit pass draws with, read from that pass's uniform block.
layout(location = 0) in vec3 a_Position;
layout(location = 4) in uvec4 a_BlendIndices;
layout(location = 5) in vec4 a_BlendWeights;
layout(push_constant) uniform Push {
    mat4 mvp;
    uint bones;       // vec4 index of g_Bones, four per bone
    uint bone_count;
} p;
layout(set = 0, binding = 0, std140) uniform LitPass { vec4 u[4096]; };

void main() {
    vec3 pos = a_Position;
    if (p.bone_count > 0u) {
        pos = vec3(0.0);
        for (int i = 0; i < 4; i++) {
            uint bone = min(a_BlendIndices[i], p.bone_count - 1u);
            float weight = a_BlendWeights[i];
            uint m = p.bones + bone * 4u;
            pos += weight * (u[m].xyz * a_Position.x + u[m + 1u].xyz * a_Position.y + u[m + 2u].xyz * a_Position.z + u[m + 3u].xyz);
        }
    }
    gl_Position = p.mvp * vec4(pos, 1.0);
}
