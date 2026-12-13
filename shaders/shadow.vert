#version 450
// Depth-only shadow caster: a static mesh's position through the light's clip matrix (push constant).
layout(location = 0) in vec3 a_Position;
layout(push_constant) uniform Push { mat4 mvp; } p;
void main() { gl_Position = p.mvp * vec4(a_Position, 1.0); }
