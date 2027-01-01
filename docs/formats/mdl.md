# Model and puppet files (`.mdl`)

Used by puppet-warped 2D image layers (`models/.../*.mdl`) and 3D model layers (static, animated/skinned, orthographic, and multi-mesh), read for vertex meshes, skeletons (`MDLS`), and animations (`MDLA`). Verified against Wallpaper Engine 2.8.42 (`wallpaper64.exe` `0x1402618b0..0x1402623a0`) and installed default projects and Workshop `.mdl` files across `MDLV0004`–`MDLV0026`.

## File header and mesh blocks (`MDLV`)

All integers and floats are little-endian. Strings are NUL-terminated.

| Field | Type | Notes |
|---|---|---|
| `magic` | `cstr` | `"MDLV0004"`..`"MDLV0026"` (`ver` = decimal suffix) |
| `vfmt` | `u32` | header vertex format bitmask (shared by all meshes when `ver < 15`) |
| `mat_count` | `u32` | material slots per mesh (stored in `Mesh.materials`; slot 0 is rendered) |
| `mesh_count` | `u32` | number of submeshes (all usable submeshes are drawn with their own material) |

For each mesh:

- `mat_count` material path strings (`cstr`)
- if `ver >= 4`: `u32 mesh_flags`; if `mesh_flags & 2 != 0`: extra `u32`
- if `ver >= 17`: bounding box `6 * f32` (`min.xyz`, `max.xyz`)
- if `ver >= 15`: per-mesh `u32 vflags` (when `ver < 15`, uses the header `vfmt`)
- `u32 vbytes_len`, followed by raw vertex bytes (`vbytes_len`), unpacked across all 26 Wallpaper Engine vertex attributes into either the 48-byte static layout or the 80-byte skinned `Vertex` layout (requiring both blend indices and blend weights, with weights normalized)
- `u32 ibytes_len`, followed by raw `u16` triangle index bytes (`ibytes_len`)
- if `ver > 20`: `u8 has_a` (if nonzero: `u32`, `u32 len`, `len` bytes), `u8 has_b` (if nonzero: `u32 len`, `len` bytes)
- if `ver > 22`: `u32 sub_count` records of `(u64, cstr, u32, u32 c1 + c1 * 4B, u32 c2 + c2 * 4B)`

Skinned 3D models with `castshadow: true` cast depth-only shadows through `shaders/shadow_skinned.vert` using the same evaluated `g_Bones` matrix block as `generic4`.

### Vertex layout (`vflags = 0x180000f`, stride 80 bytes)

All six inspected workshop `.mdl` files use `vflags = 0x180000f`:

| Offset | Size | Type | Attribute |
|---|---|---|---|
| `0` | `12` | `f32x3` | `a_Position` |
| `12` | `12` | `f32x3` | `a_Normal` |
| `24` | `16` | `f32x4` | `a_Tangent4` |
| `40` | `16` | `u32x4` | `a_BlendIndices` |
| `56` | `16` | `f32x4` | `a_BlendWeights` |
| `72` | `8` | `f32x2` | `a_TexCoord` |

### Static vertex layout (`vflags = 0xf`, stride 48 bytes)

The static 3D models in item `3437487219` (`Earth.mdl` and `Cloud_Cover.mdl`, both `MDLV0023`) have no bones and use `vflags = 0xf`. rust-lwpe draws these meshes for scene objects with `"perspective": true`.

| Offset | Size | Type | Attribute |
|---|---|---|---|
| `0` | `12` | `f32x3` | `a_Position` |
| `12` | `12` | `f32x3` | `a_Normal` |
| `24` | `16` | `f32x4` | `a_Tangent4` |
| `40` | `8` | `f32x2` | `a_TexCoord` |

After all meshes, trailing chunks start with `(cstr chunk_magic, u32 end_offset)` up to an empty magic string (`""`) at EOF, where `end_offset` is the absolute byte offset of the end of that chunk.

### Legacy static format (`MDLV0004`, header `vfmt = 9`)

Older 3D scenes (such as Workshop item `3860990311`) store static meshes as `MDLV0004`: the vertex format `9` appears once in the header (no per-mesh `vflags` or bounding box) and there are no trailing sections. Each mesh contains `mat_count` material paths, `u32 mesh_flags` (skipping one extra `u32` if `mesh_flags & 2 != 0`), `u32 vbytes_len` of 20-byte vertices (`pos: f32x3`, `uv: f32x2`), and `u32 ibytes_len` of `u16` triangle indices. `src/mdl.rs` widens each 20-byte vertex into the 48-byte static layout above (zero normal and tangent, UV at offset `40`).

## Skeleton (`MDLS`)

After `magic` (`"MDLS0002"`..`"MDLS0004"`) and `u32 end_offset`:

- `u32 nbones`
- For each bone: `cstr name`, `u32 flags`, `i32 parent` (`-1` for root), `u32 mat_len` (when `64`: 16 `f32` column-major `4x4` local bind-pose matrix), `cstr props_json`
- If `sver >= 2`: `u16 natt` attachments (`cstr name`, `u32`, `u32`, `16 * f32`), followed by optional constraint/bound data bounded by `end_offset`

### Bind pose and inverse bind pose

Each bone's world bind matrix is accumulated from parent to child:

`world_bind[i] = (parent == -1 ? I : world_bind[parent]) * local_bind[i]`

The inverse bind matrix used during skinning is `inv_bind[i] = inverse(world_bind[i])`.

## Animations (`MDLA`) and runtime evaluation

After `magic` (`"MDLA0005"`..`"MDLA0006"`) and `u32 end_offset`:

- `u32 nanim`
- For each animation:
  - `u64 id`, `cstr name`, `cstr mode` (`""`/`"loop"`, `"mirror"`, `"single"`), `f32 fps`, `u32 nframes`, `u32 flags`, `u32 nbones_frames`
  - For each bone: `u32 bone_flags`, `u32 blen` (`blen == nkeys * 36`, where `nkeys` is typically `nframes + 1` including the closing sample at `t = nframes`, holding `[pos: f32x3, euler_rad: f32x3, scale: f32x3]`)
  - Optional trailing per-animation tracks (`aver >= 3`..`6`): extra tracks, optional per-bone scalar alpha tracks (`(nframes + 1) * f32` for `SKINNING_ALPHA`, uploaded to `g_BonesAlpha` when `has_alpha_tracks` is set, fading bones as observed in item `2955378002`'s glow meshes), constraint overrides, and event records up to `end_offset`

### Euler to quaternion and `g_Bones` layout

For frame Euler angles `(rx, ry, rz)` in radians, half-angles `c = cos(0.5 * a)`, `s = sin(0.5 * a)` produce quaternion `(qx, qy, qz, qw)`:

- `qw = cy * cx * cz + sy * sx * sz`
- `qx = cx * sy * sz - cy * sx * cz`
- `qy = cx * sy * cz + cy * sx * sz`
- `qz = sy * sx * cz - cy * cx * sz`

Frame interpolation uses SLERP on bone quaternions (`dot < 0` negates the second quaternion for shortest path) and linear interpolation on position and scale. Multiple `animationlayers` entries evaluate playback time (`loop`, ping-pong `mirror`, clamping `single`) scaled by `rate`, normalized `blend` weights, or `additive` blending.

The local bone matrix is `T(pos) * R(quat) * S(scale)` (`scale` multiplies columns 0..2). Accumulated down the skeleton (`world_pose[i] = world_pose[parent] * local_pose[i]`), the final matrix uploaded to `uniform mat4x3 g_Bones[BONECOUNT]` is `skin[i] = world_pose[i] * inv_bind[i]`. Because shader `mul(vec4(pos, 1.0), g_Bones[i])` expands to `g_Bones[i] * vec4(pos, 1.0)`, each bone takes the first three rows of columns `0..3` of `skin[i]` in column-major order.
