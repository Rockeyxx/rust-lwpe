#version 450
// Depth-only alpha test for image layer shadows, at Wallpaper Engine's threshold.
layout(location = 0) in vec2 v_TexCoord;
layout(location = 1) in float v_Alpha;
layout(set = 0, binding = 0) uniform sampler2D g_Texture0;
layout(push_constant) uniform Push { layout(offset = 92) uint opaque; } p;
void main() {
    float alpha = p.opaque != 0u ? 1.0 : texture(g_Texture0, v_TexCoord).a;
    if (!(alpha * v_Alpha >= 0.5)) discard;
}
