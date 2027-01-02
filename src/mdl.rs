//! Wallpaper Engine `.mdl` puppet mesh, skeleton (`MDLS`), and skeletal animation (`MDLA`).

use glam::{Mat4, Quat, Vec3};

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Vertex {
    pub pos: [f32; 3],
    pub norm: [f32; 3],
    pub tan: [f32; 4],
    pub indices: [u32; 4],
    pub weights: [f32; 4],
    pub uv: [f32; 2],
}

#[derive(Clone, Debug)]
pub struct Mesh {
    pub verts: Vec<Vertex>,
    /// A static mesh's vertices: position, normal, tangent4, uv; 48 bytes each.
    /// Non-0xf static layouts (e.g. 0x9 pos+uv, 0xb pos+norm+uv, 0x27 pos+norm+tan4+uv4)
    /// are packed into this 48-byte layout with missing attributes zeroed.
    pub static_verts: Vec<u8>,
    pub indices: Vec<u16>,
    pub material: String,
    /// All material slots stored on this mesh (`mat_count` entries; `material` is slot 0).
    pub materials: Vec<String>,
}

/// Summary returned by [`inspect`] without decoding vertex or animation payloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdlInfo {
    pub mesh_count: usize,
    pub has_skinned: bool,
    /// Each mesh's first material.
    pub materials: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Bone {
    pub parent: i32,
    pub world_bind: Mat4,
    pub inv_bind: Mat4,
    pub bind_pos: Vec3,
    pub bind_rot: Quat,
    pub bind_scale: Vec3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnimMode {
    Loop,
    Mirror,
    Single,
}

#[derive(Clone, Copy, Debug)]
pub struct KeyFrame {
    pub pos: Vec3,
    pub rot: Quat,
    pub scale: Vec3,
}

#[derive(Clone, Debug)]
pub struct Animation {
    pub id: u64,
    pub mode: AnimMode,
    pub fps: f32,
    pub nframes: u32,
    pub tracks: Vec<Vec<KeyFrame>>,
    pub alpha_tracks: Vec<(usize, Vec<f32>)>,
}

#[derive(Clone, Debug)]
pub struct AnimLayer {
    pub anim_id: u64,
    pub blend: f32,
    pub rate: f32,
    pub additive: bool,
    pub visible: bool,
    /// Script-driven play/pause/stop clock; when `clock_active` is false, `evaluate` uses scene `time * rate`.
    pub paused: bool,
    pub elapsed: f32,
    pub clock_active: bool,
}

#[derive(Clone, Debug)]
pub struct Mdl {
    pub meshes: Vec<Mesh>,
    pub bones: Vec<Bone>,
    pub anims: Vec<Animation>,
    pub has_alpha_tracks: bool,
}

struct Cur<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Cur<'a> {
    fn rem(&self) -> usize {
        self.b.len().saturating_sub(self.p)
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.p.checked_add(n).filter(|&e| e <= self.b.len()).ok_or("unexpected eof")?;
        let s = &self.b[self.p..end];
        self.p = end;
        Ok(s)
    }
    fn skip(&mut self, n: usize) -> Result<(), String> {
        self.bytes(n).map(|_| ())
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    fn i32(&mut self) -> Result<i32, String> {
        Ok(i32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }
    fn f32(&mut self) -> Result<f32, String> {
        Ok(f32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    fn cstr(&mut self) -> Result<String, String> {
        let rel = self.b[self.p..].iter().position(|&c| c == 0).ok_or("unterminated cstr")?;
        let s = String::from_utf8_lossy(&self.b[self.p..self.p + rel]).into_owned();
        self.p += rel + 1;
        Ok(s)
    }
}

/// Convert WE animation Euler angles `(rx, ry, rz)` in radians to a unit quaternion.
pub fn euler_to_quat(rx: f32, ry: f32, rz: f32) -> Quat {
    let (sx, cx) = (0.5 * rx).sin_cos();
    let (sy, cy) = (0.5 * ry).sin_cos();
    let (sz, cz) = (0.5 * rz).sin_cos();
    let qw = cy * cx * cz + sy * sx * sz;
    let qx = cx * sy * sz - cy * sx * cz;
    let qy = cx * sy * cz + cy * sx * sz;
    let qz = sy * sx * cz - cy * cx * sz;
    Quat::from_xyzw(qx, qy, qz, qw).normalize()
}

fn parse_magic_ver(s: &str, prefix: &str) -> Result<u32, String> {
    s.strip_prefix(prefix)
        .and_then(|d| d.parse::<u32>().ok())
        .ok_or_else(|| format!("bad magic '{s}' (expected {prefix}xxxx)"))
}

const VF_POS: u32 = 0x0000_0001;
const VF_POS4: u32 = 0x0001_0000;
const VF_NORM: u32 = 0x0000_0002;
const VF_TAN4: u32 = 0x0000_0004;
const VF_BLEND_INDICES: u32 = 0x0080_0000;
const VF_BLEND_WEIGHTS: u32 = 0x0100_0000;
const VF_TEX2: u32 = 0x0000_0008;
const VF_TEX3: u32 = 0x0000_0010;
const VF_TEX4: u32 = 0x0000_0020;

/// Wallpaper Engine 2.8.42 vertex attributes in buffer order (`wallpaper64.exe` 0x140484a20 / 0x1404849b0).
const VERTEX_ATTRS: [(u32, usize); 26] = [
    (0x0000_0001, 12), // a_Position
    (0x0001_0000, 16), // a_PositionVec4
    (0x0200_0000, 12), // a_PositionC1
    (0x0000_0002, 12), // a_Normal
    (0x0000_0004, 16), // a_Tangent4
    (0x0080_0000, 16), // a_BlendIndices
    (0x0100_0000, 16), // a_BlendWeights
    (0x0000_0008, 8),  // a_TexCoord
    (0x0000_0010, 12), // a_TexCoordVec3
    (0x0000_0020, 16), // a_TexCoordVec4
    (0x0000_0040, 8),  // a_TexCoordC1
    (0x0000_0080, 12), // a_TexCoordVec3C1
    (0x0000_0100, 16), // a_TexCoordVec4C1
    (0x0000_0200, 8),  // a_TexCoordC2
    (0x0000_0400, 12), // a_TexCoordVec3C2
    (0x0000_0800, 16), // a_TexCoordVec4C2
    (0x0000_1000, 8),  // a_TexCoordC3
    (0x0000_2000, 12), // a_TexCoordVec3C3
    (0x0000_4000, 16), // a_TexCoordVec4C3
    (0x0002_0000, 8),  // a_TexCoordC4
    (0x0004_0000, 12), // a_TexCoordVec3C4
    (0x0008_0000, 16), // a_TexCoordVec4C4
    (0x0010_0000, 8),  // a_TexCoordC5
    (0x0020_0000, 12), // a_TexCoordVec3C5
    (0x0040_0000, 16), // a_TexCoordVec4C5
    (0x0000_8000, 16), // a_Color
];
const KNOWN_VFLAGS: u32 = 0x03ff_ffff;

struct VLayout {
    stride: usize,
    skinned: bool,
    pos: usize,
    norm: Option<usize>,
    tan: Option<usize>,
    blend_indices: Option<usize>,
    blend_weights: Option<usize>,
    uv: Option<usize>,
}

fn vertex_layout(vflags: u32) -> Result<VLayout, String> {
    if (vflags & !KNOWN_VFLAGS) != 0 || (vflags & (VF_POS | VF_POS4)) == 0 {
        return Err(format!("unsupported vertex format 0x{vflags:x}"));
    }
    let mut off = 0usize;
    let mut pos = None;
    let mut norm = None;
    let mut tan = None;
    let mut blend_indices = None;
    let mut blend_weights = None;
    let mut uv = None;
    for &(flag, size) in &VERTEX_ATTRS {
        if vflags & flag == 0 {
            continue;
        }
        match flag {
            VF_POS | VF_POS4 => pos.get_or_insert(off),
            VF_NORM => norm.get_or_insert(off),
            VF_TAN4 => tan.get_or_insert(off),
            VF_BLEND_INDICES => blend_indices.get_or_insert(off),
            VF_BLEND_WEIGHTS => blend_weights.get_or_insert(off),
            VF_TEX2 | VF_TEX3 | VF_TEX4 => uv.get_or_insert(off),
            _ => &mut 0,
        };
        off += size;
    }
    Ok(VLayout {
        stride: off,
        skinned: (vflags & (VF_BLEND_INDICES | VF_BLEND_WEIGHTS)) == (VF_BLEND_INDICES | VF_BLEND_WEIGHTS),
        pos: pos.unwrap(),
        norm,
        tan,
        blend_indices,
        blend_weights,
        uv,
    })
}

fn read_f32_finite(b: &[u8], off: usize) -> Result<f32, String> {
    let v = f32::from_le_bytes(b[off..off + 4].try_into().unwrap());
    if !v.is_finite() {
        return Err("non-finite float in mdl".into());
    }
    Ok(v)
}

fn read_f32x2(b: &[u8], off: usize) -> Result<[f32; 2], String> {
    Ok([read_f32_finite(b, off)?, read_f32_finite(b, off + 4)?])
}

fn read_f32x3(b: &[u8], off: usize) -> Result<[f32; 3], String> {
    Ok([read_f32_finite(b, off)?, read_f32_finite(b, off + 4)?, read_f32_finite(b, off + 8)?])
}

fn read_f32x4(b: &[u8], off: usize) -> Result<[f32; 4], String> {
    Ok([
        read_f32_finite(b, off)?,
        read_f32_finite(b, off + 4)?,
        read_f32_finite(b, off + 8)?,
        read_f32_finite(b, off + 12)?,
    ])
}

fn read_u32x4(b: &[u8], off: usize) -> [u32; 4] {
    [
        u32::from_le_bytes(b[off..off + 4].try_into().unwrap()),
        u32::from_le_bytes(b[off + 4..off + 8].try_into().unwrap()),
        u32::from_le_bytes(b[off + 8..off + 12].try_into().unwrap()),
        u32::from_le_bytes(b[off + 12..off + 16].try_into().unwrap()),
    ]
}

fn unpack_static(vraw: &[u8], lay: &VLayout, vflags: u32) -> Result<Vec<u8>, String> {
    let nverts = vraw.len() / lay.stride;
    if vflags == 0xf {
        for chunk in vraw.as_chunks::<4>().0 {
            if !f32::from_le_bytes(*chunk).is_finite() {
                return Err("non-finite float in mdl".into());
            }
        }
        return Ok(vraw.to_vec());
    }
    let out_len = nverts.checked_mul(48).ok_or("vertex buffer too large")?;
    let mut out = vec![0u8; out_len];
    for (vi, dst) in out.as_chunks_mut::<48>().0.iter_mut().enumerate() {
        let src = &vraw[vi * lay.stride..(vi + 1) * lay.stride];
        let pos = read_f32x3(src, lay.pos)?;
        for (k, f) in pos.iter().enumerate() {
            dst[k * 4..(k + 1) * 4].copy_from_slice(&f.to_le_bytes());
        }
        if let Some(o) = lay.norm {
            let n = read_f32x3(src, o)?;
            for (k, f) in n.iter().enumerate() {
                dst[12 + k * 4..16 + k * 4].copy_from_slice(&f.to_le_bytes());
            }
        }
        if let Some(o) = lay.tan {
            let t = read_f32x4(src, o)?;
            for (k, f) in t.iter().enumerate() {
                dst[24 + k * 4..28 + k * 4].copy_from_slice(&f.to_le_bytes());
            }
        }
        if let Some(o) = lay.uv {
            let uv = read_f32x2(src, o)?;
            for (k, f) in uv.iter().enumerate() {
                dst[40 + k * 4..44 + k * 4].copy_from_slice(&f.to_le_bytes());
            }
        }
    }
    Ok(out)
}

fn unpack_skinned(vraw: &[u8], lay: &VLayout) -> Result<Vec<Vertex>, String> {
    let nverts = vraw.len() / lay.stride;
    let mut verts = Vec::with_capacity(nverts);
    for vi in 0..nverts {
        let src = &vraw[vi * lay.stride..(vi + 1) * lay.stride];
        let pos = read_f32x3(src, lay.pos)?;
        let norm = match lay.norm {
            Some(o) => read_f32x3(src, o)?,
            None => [0.0; 3],
        };
        let tan = match lay.tan {
            Some(o) => read_f32x4(src, o)?,
            None => [0.0; 4],
        };
        let mut indices = match lay.blend_indices {
            Some(o) => read_u32x4(src, o),
            None => [0; 4],
        };
        let mut weights = match lay.blend_weights {
            Some(o) => read_f32x4(src, o)?,
            None => [0.0; 4],
        };
        let mut sum = 0.0f32;
        for w in &mut weights {
            if !w.is_finite() || *w < 0.0 {
                *w = 0.0;
            }
            sum += *w;
        }
        if sum.is_finite() && sum > 1e-6 {
            for w in &mut weights {
                *w /= sum;
            }
        } else {
            indices = [0; 4];
            weights = [1.0, 0.0, 0.0, 0.0];
        }
        let uv = match lay.uv {
            Some(o) => read_f32x2(src, o)?,
            None => [0.0; 2],
        };
        verts.push(Vertex { pos, norm, tan, indices, weights, uv });
    }
    Ok(verts)
}

fn skip_mesh_tail(c: &mut Cur<'_>, ver: u32) -> Result<(), String> {
    if ver > 20 {
        if c.u8()? != 0 {
            c.skip(4)?;
            let l = c.u32()? as usize;
            c.skip(l)?;
        }
        if c.u8()? != 0 {
            let l = c.u32()? as usize;
            c.skip(l)?;
        }
    }
    if ver > 22 {
        let sub = c.u32()? as usize;
        if sub > c.rem() / 20 {
            return Err("submesh record count exceeds file size".into());
        }
        for _ in 0..sub {
            c.skip(8)?;
            let _ = c.cstr()?;
            c.skip(4)?;
            let c1 = c.u32()? as usize;
            c.skip(c1.checked_mul(4).ok_or("overflow")?)?;
            let c2 = c.u32()? as usize;
            c.skip(c2.checked_mul(4).ok_or("overflow")?)?;
        }
    }
    Ok(())
}

/// Inspects an `.mdl` header and mesh headers without decoding vertex or animation buffers.
pub fn inspect(data: &[u8]) -> Result<MdlInfo, String> {
    let mut c = Cur { b: data, p: 0 };
    let magic = c.cstr()?;
    let ver = parse_magic_ver(&magic, "MDLV")?;
    let vfmt = c.u32()?;
    let mat_count = c.u32()? as usize;
    let mesh_count = c.u32()? as usize;
    if mesh_count > c.rem() / 8 || (mesh_count > 0 && mat_count > c.rem()) {
        return Err("mesh or material count exceeds file size".into());
    }
    let mut has_skinned = false;
    let mut materials = vec![];
    for _ in 0..mesh_count {
        for i in 0..mat_count {
            let name = c.cstr()?;
            if i == 0 {
                materials.push(name.to_string());
            }
        }
        if ver >= 4 {
            let flags = c.u32()?;
            if flags & 2 != 0 {
                c.skip(4)?;
            }
        }
        if ver >= 17 {
            c.skip(24)?;
        }
        // wallpaper64.exe 0x140261a19: MDLV < 15 shares header `vfmt`; MDLV >= 15 writes per-mesh `vflags`.
        // Also tolerate legacy 5..15 files that repeat `vfmt` before `vbytes_len` (when it cannot be a valid byte count).
        let (vflags, vbytes_len) = if ver >= 15 {
            (c.u32()?, c.u32()? as usize)
        } else {
            let lay0 = vertex_layout(vfmt)?;
            let next = c.u32()? as usize;
            if ver > 4 && next == vfmt as usize && (next == 0 || !next.is_multiple_of(lay0.stride) || next > c.rem()) {
                (vfmt, c.u32()? as usize)
            } else {
                (vfmt, next)
            }
        };
        let lay = vertex_layout(vflags)?;
        has_skinned |= lay.skinned;
        if vbytes_len == 0 || !vbytes_len.is_multiple_of(lay.stride) {
            return Err(format!("vertex byte count {vbytes_len} is not a multiple of {}", lay.stride));
        }
        c.skip(vbytes_len)?;
        let ibytes_len = c.u32()? as usize;
        if ibytes_len % 2 != 0 {
            return Err(format!("odd index byte count {ibytes_len}"));
        }
        c.skip(ibytes_len)?;
        skip_mesh_tail(&mut c, ver)?;
    }
    Ok(MdlInfo { mesh_count, has_skinned, materials })
}

/// Drains every drawable mesh from `mdl`: non-empty indices, all within its vertex count.
pub fn usable_meshes(mdl: &mut Mdl) -> Vec<Mesh> {
    std::mem::take(&mut mdl.meshes)
        .into_iter()
        .filter(|m| {
            let n = if m.static_verts.is_empty() { m.verts.len() } else { m.static_verts.len() / 48 };
            !m.indices.is_empty() && m.indices.iter().all(|&i| usize::from(i) < n)
        })
        .collect()
}

pub fn parse(data: &[u8]) -> Result<Mdl, String> {
    let mut c = Cur { b: data, p: 0 };
    let magic = c.cstr()?;
    let ver = parse_magic_ver(&magic, "MDLV")?;
    let vfmt = c.u32()?;
    let mat_count = c.u32()? as usize;
    let mesh_count = c.u32()? as usize;
    if mesh_count > c.rem() / 8 || (mesh_count > 0 && mat_count > c.rem()) {
        return Err("mesh or material count exceeds file size".into());
    }

    // counts are untrusted, so nothing is reserved from them
    let mut meshes = Vec::new();
    for _ in 0..mesh_count {
        let mut materials = Vec::new();
        for _ in 0..mat_count {
            materials.push(c.cstr()?);
        }
        if ver >= 4 {
            let flags = c.u32()?;
            if flags & 2 != 0 {
                c.skip(4)?;
            }
        }
        if ver >= 17 {
            c.skip(24)?;
        }
        // wallpaper64.exe 0x140261a19: MDLV < 15 shares header `vfmt`; MDLV >= 15 writes per-mesh `vflags`.
        // Also tolerate legacy 5..15 files that repeat `vfmt` before `vbytes_len` (when it cannot be a valid byte count).
        let (vflags, vbytes_len) = if ver >= 15 {
            (c.u32()?, c.u32()? as usize)
        } else {
            let lay0 = vertex_layout(vfmt)?;
            let next = c.u32()? as usize;
            if ver > 4 && next == vfmt as usize && (next == 0 || !next.is_multiple_of(lay0.stride) || next > c.rem()) {
                (vfmt, c.u32()? as usize)
            } else {
                (vfmt, next)
            }
        };
        let lay = vertex_layout(vflags)?;
        let vraw = c.bytes(vbytes_len)?;
        if vbytes_len == 0 {
            return Err("empty vertex buffer".into());
        }
        if !vbytes_len.is_multiple_of(lay.stride) {
            return Err(format!("vertex byte count {vbytes_len} is not a multiple of {}", lay.stride));
        }
        let nverts = vbytes_len / lay.stride;
        let (verts, static_verts) = if lay.skinned {
            (unpack_skinned(vraw, &lay)?, Vec::new())
        } else {
            (Vec::new(), unpack_static(vraw, &lay, vflags)?)
        };
        let ibytes_len = c.u32()? as usize;
        let iraw = c.bytes(ibytes_len)?;
        if ibytes_len % 2 != 0 {
            return Err(format!("odd index byte count {ibytes_len}"));
        }
        let nidx = ibytes_len / 2;
        let mut indices = Vec::with_capacity(nidx);
        let mut ic = Cur { b: iraw, p: 0 };
        for _ in 0..nidx {
            let idx = ic.u16()?;
            if usize::from(idx) >= nverts {
                return Err(format!("index {idx} out of range ({nverts} vertices)"));
            }
            indices.push(idx);
        }
        skip_mesh_tail(&mut c, ver)?;
        let material = materials.first().cloned().unwrap_or_default();
        meshes.push(Mesh { verts, static_verts, indices, material, materials });
    }

    // MDLV0004 has no skeleton or animation chunks, so nothing may follow its meshes
    if ver == 4 && c.rem() > 0 {
        return Err(format!("{} trailing bytes", c.rem()));
    }

    let mut bones: Vec<Bone> = Vec::new();
    let mut anims = Vec::new();
    let mut has_alpha_tracks = false;

    while c.rem() > 0 {
        let cm = c.cstr()?;
        if cm.is_empty() {
            break;
        }
        let end_off = (c.u32()? as usize).min(data.len());
        if end_off < c.p {
            return Err(format!("section '{cm}' ends before it starts"));
        }
        if cm.starts_with("MDLS") {
            let mut sc = Cur { b: &data[c.p..end_off], p: 0 };
            let nbones = sc.u32()? as usize;
            if nbones > sc.rem() / 14 {
                return Err("bone count exceeds section size".into());
            }
            for _ in 0..nbones {
                let _name = sc.cstr()?;
                let _flags = sc.u32()?;
                let parent = sc.i32()?;
                let mlen = sc.u32()? as usize;
                let local_bind = if mlen == 64 {
                    let mut m = [0.0f32; 16];
                    for x in &mut m {
                        let v = sc.f32()?;
                        if !v.is_finite() {
                            return Err("non-finite float in bone matrix".into());
                        }
                        *x = v;
                    }
                    Mat4::from_cols_array(&m)
                } else {
                    sc.skip(mlen)?;
                    Mat4::IDENTITY
                };
                let _props = sc.cstr()?;
                let world_bind = if parent >= 0 && (parent as usize) < bones.len() {
                    bones[parent as usize].world_bind * local_bind
                } else {
                    local_bind
                };
                let wdet = world_bind.determinant();
                let inv_bind = if wdet.is_finite() && wdet != 0.0 {
                    world_bind.inverse()
                } else {
                    Mat4::IDENTITY
                };
                let ldet = local_bind.determinant();
                let (bind_scale, bind_rot, bind_pos) = if ldet.is_finite() && ldet != 0.0 {
                    local_bind.to_scale_rotation_translation()
                } else {
                    (Vec3::ONE, Quat::IDENTITY, local_bind.w_axis.truncate())
                };
                bones.push(Bone {
                    parent,
                    world_bind,
                    inv_bind,
                    bind_pos,
                    bind_rot,
                    bind_scale,
                });
            }
        } else if cm.starts_with("MDLA") {
            let aver = parse_magic_ver(&cm, "MDLA")?;
            let mut ac = Cur { b: &data[c.p..end_off], p: 0 };
            let nanim = ac.u32()? as usize;
            let skel_bones = bones.len();
            for _ in 0..nanim {
                let id = ac.u64()?;
                let _name = ac.cstr()?;
                let mode = match ac.cstr()?.as_str() {
                    "mirror" => AnimMode::Mirror,
                    "single" => AnimMode::Single,
                    _ => AnimMode::Loop,
                };
                let fps = ac.f32()?;
                if !fps.is_finite() {
                    return Err("non-finite animation fps".into());
                }
                let nframes = ac.u32()?;
                let _flags = ac.u32()?;
                let nbf = ac.u32()? as usize;
                let mut tracks = Vec::new();
                for _ in 0..nbf {
                    let _bflags = ac.u32()?;
                    let blen = ac.u32()? as usize;
                    let traw = ac.bytes(blen)?;
                    let nkeys = blen / 36;
                    let mut tc = Cur { b: traw, p: 0 };
                    let mut keys = Vec::with_capacity(nkeys);
                    for _ in 0..nkeys {
                        let (px, py, pz) = (tc.f32()?, tc.f32()?, tc.f32()?);
                        let (rx, ry, rz) = (tc.f32()?, tc.f32()?, tc.f32()?);
                        let (sx, sy, sz) = (tc.f32()?, tc.f32()?, tc.f32()?);
                        if ![px, py, pz, rx, ry, rz, sx, sy, sz].iter().all(|v| v.is_finite()) {
                            return Err("non-finite animation keyframe".into());
                        }
                        keys.push(KeyFrame {
                            pos: Vec3::new(px, py, pz),
                            rot: euler_to_quat(rx, ry, rz),
                            scale: Vec3::new(sx, sy, sz),
                        });
                    }
                    tracks.push(keys);
                }

                let mut alpha_tracks = Vec::new();
                if aver >= 3 && ac.rem() >= 5 {
                    let unk_cnt = ac.u32()? as usize;
                    for _ in 0..unk_cnt {
                        let _ = ac.u32()?;
                        let len = ac.u32()? as usize;
                        ac.skip(len)?;
                    }
                    let has_alpha = ac.u8()?;
                    if has_alpha != 0 {
                        let cnt = skel_bones.max(nbf);
                        for bi in 0..cnt {
                            let _aflags = ac.u32()?;
                            let alen = ac.u32()? as usize;
                            let araw = ac.bytes(alen)?;
                            let mut af = Cur { b: araw, p: 0 };
                            let mut vals = Vec::with_capacity(alen / 4);
                            for _ in 0..alen / 4 {
                                let v = af.f32()?;
                                if !v.is_finite() {
                                    return Err("non-finite alpha keyframe".into());
                                }
                                vals.push(v);
                            }
                            if !vals.is_empty() {
                                has_alpha_tracks = true;
                                alpha_tracks.push((bi, vals));
                            }
                        }
                    }
                }
                let mut abort_tail = false;
                if aver >= 4 && ac.rem() >= 1 {
                    let has_morph = ac.u8()?;
                    if has_morph != 0 {
                        abort_tail = true;
                    }
                }
                if !abort_tail && aver >= 5 && ac.rem() >= 28 {
                    ac.skip(28)?;
                }
                if !abort_tail && aver >= 6 && ac.rem() >= 1 {
                    let has_ext = ac.u8()?;
                    if has_ext != 0 {
                        abort_tail = true;
                    }
                }

                anims.push(Animation {
                    id,
                    mode,
                    fps,
                    nframes,
                    tracks,
                    alpha_tracks,
                });
                if abort_tail {
                    break;
                }
            }
        }
        c.p = end_off;
    }

    Ok(Mdl {
        meshes,
        bones,
        anims,
        has_alpha_tracks,
    })
}

fn sample_frame(anim: &Animation, nkeys: usize, time: f32, rate: f32) -> (usize, usize, f32) {
    if nkeys <= 1 {
        return (0, 0, 0.0);
    }
    let dur = (anim.nframes.max(1) as f32).min((nkeys - 1) as f32);
    let raw = (time * anim.fps * rate).max(0.0);
    let tf = match anim.mode {
        AnimMode::Single => raw.min(dur),
        AnimMode::Loop => raw.rem_euclid(dur),
        AnimMode::Mirror => {
            let p = dur * 2.0;
            let m = raw.rem_euclid(p);
            if m > dur { p - m } else { m }
        }
    };
    let f0 = (tf.floor() as usize).min(nkeys - 1);
    let f1 = (f0 + 1).min(nkeys - 1);
    let frac = (tf - f0 as f32).clamp(0.0, 1.0);
    (f0, f1, frac)
}

fn sample_bone(anim: &Animation, bi: usize, time: f32, rate: f32) -> Option<KeyFrame> {
    let keys = anim.tracks.get(bi)?;
    if keys.is_empty() {
        return None;
    }
    let (f0, f1, frac) = sample_frame(anim, keys.len(), time, rate);
    let k0 = keys[f0];
    let k1 = keys[f1];
    let q1 = if k0.rot.dot(k1.rot) < 0.0 { -k1.rot } else { k1.rot };
    Some(KeyFrame {
        pos: k0.pos.lerp(k1.pos, frac),
        rot: k0.rot.slerp(q1, frac).normalize(),
        scale: k0.scale.lerp(k1.scale, frac),
    })
}

fn sample_alpha(anim: &Animation, bi: usize, time: f32, rate: f32) -> Option<f32> {
    let (_, vals) = anim.alpha_tracks.iter().find(|(idx, _)| *idx == bi)?;
    if vals.is_empty() {
        return None;
    }
    let (f0, f1, frac) = sample_frame(anim, vals.len(), time, rate);
    Some(vals[f0] * (1.0 - frac) + vals[f1] * frac)
}

impl Mdl {
    pub fn evaluate(&self, layers: &[AnimLayer], time: f32, bones_4x3: &mut [f32], bones_alpha: &mut [f32]) {
        let nb = self.bones.len();
        if nb == 0 || bones_4x3.len() < nb * 12 {
            return;
        }
        let mut world = vec![Mat4::IDENTITY; nb];

        for bi in 0..nb {
            let bone = &self.bones[bi];
            let mut pos = bone.bind_pos;
            let mut rot = bone.bind_rot;
            let mut scale = bone.bind_scale;
            let mut alpha = 1.0f32;

            // 1. Base (non-additive) layers
            let mut base_w = 0.0f32;
            let mut acc_pos = Vec3::ZERO;
            let mut acc_scale = Vec3::ZERO;
            let mut acc_rot: Option<Quat> = None;
            let mut alpha_w = 0.0f32;
            let mut acc_alpha = 0.0f32;

            for layer in layers.iter().filter(|l| l.visible && !l.additive && l.blend > 0.0) {
                let Some(anim) = self.anims.iter().find(|a| a.id == layer.anim_id) else {
                    continue;
                };
                let (t, r) = if layer.clock_active { (layer.elapsed, 1.0) } else { (time, layer.rate) };
                if let Some(kf) = sample_bone(anim, bi, t, r) {
                    let w = layer.blend;
                    if let Some(cur) = acc_rot {
                        let q = if cur.dot(kf.rot) < 0.0 { -kf.rot } else { kf.rot };
                        let total = base_w + w;
                        acc_rot = Some(cur.slerp(q, w / total).normalize());
                    } else {
                        acc_rot = Some(kf.rot);
                    }
                    acc_pos += kf.pos * w;
                    acc_scale += kf.scale * w;
                    base_w += w;
                }
                if let Some(a) = sample_alpha(anim, bi, t, r) {
                    acc_alpha += a * layer.blend;
                    alpha_w += layer.blend;
                }
            }

            if base_w > 0.0 {
                let bpos = acc_pos / base_w;
                let brot = acc_rot.unwrap_or(bone.bind_rot);
                let bscale = acc_scale / base_w;
                if base_w >= 1.0 {
                    pos = bpos;
                    rot = brot;
                    scale = bscale;
                } else {
                    pos = bone.bind_pos.lerp(bpos, base_w);
                    let r = if bone.bind_rot.dot(brot) < 0.0 { -brot } else { brot };
                    rot = bone.bind_rot.slerp(r, base_w).normalize();
                    scale = bone.bind_scale.lerp(bscale, base_w);
                }
            }
            if alpha_w > 0.0 {
                let ba = (acc_alpha / alpha_w).clamp(0.0, 1.0);
                alpha = if alpha_w >= 1.0 { ba } else { 1.0 * (1.0 - alpha_w) + ba * alpha_w };
            }

            // 2. Additive layers relative to bind pose
            for layer in layers.iter().filter(|l| l.visible && l.additive && l.blend > 0.0) {
                let Some(anim) = self.anims.iter().find(|a| a.id == layer.anim_id) else {
                    continue;
                };
                let (t, r) = if layer.clock_active { (layer.elapsed, 1.0) } else { (time, layer.rate) };
                if let Some(kf) = sample_bone(anim, bi, t, r) {
                    let w = layer.blend;
                    pos += (kf.pos - bone.bind_pos) * w;
                    let mut dq = (kf.rot * bone.bind_rot.inverse()).normalize();
                    if dq.w < 0.0 {
                        dq = -dq;
                    }
                    rot = (Quat::IDENTITY.slerp(dq, w) * rot).normalize();
                    let rel = kf.scale / Vec3::new(
                        if bone.bind_scale.x.abs() > 1e-5 { bone.bind_scale.x } else { 1.0 },
                        if bone.bind_scale.y.abs() > 1e-5 { bone.bind_scale.y } else { 1.0 },
                        if bone.bind_scale.z.abs() > 1e-5 { bone.bind_scale.z } else { 1.0 },
                    );
                    scale *= Vec3::ONE + (rel - Vec3::ONE) * w;
                }
                if let Some(a) = sample_alpha(anim, bi, t, r) {
                    let w = layer.blend.clamp(0.0, 1.0);
                    alpha = (alpha * (1.0 - w) + a * w).clamp(0.0, 1.0);
                }
            }

            let local = Mat4::from_translation(pos) * Mat4::from_quat(rot) * Mat4::from_scale(scale);
            world[bi] = if bone.parent >= 0 && (bone.parent as usize) < bi {
                world[bone.parent as usize] * local
            } else {
                local
            };

            let skin = world[bi] * bone.inv_bind;
            let cols = skin.to_cols_array_2d();
            let dst = &mut bones_4x3[bi * 12..(bi + 1) * 12];
            for col in 0..4 {
                for row in 0..3 {
                    dst[col * 3 + row] = cols[col][row];
                }
            }
            if let Some(slot) = bones_alpha.get_mut(bi) {
                *slot = alpha;
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn static_mdl_bytes(material: &str) -> Vec<u8> {
    let mut b = b"MDLV0023\0".to_vec();
    for v in [0xfu32, 1, 1] {
        b.extend(v.to_le_bytes());
    }
    b.extend(material.as_bytes());
    b.push(0);
    b.extend(0u32.to_le_bytes());
    b.extend([0u8; 24]);
    let vert: Vec<u8> = (0..12).flat_map(|i| (i as f32).to_le_bytes()).collect();
    b.extend(0xfu32.to_le_bytes());
    b.extend(96u32.to_le_bytes());
    b.extend(&vert);
    b.extend(&vert);
    b.extend(6u32.to_le_bytes());
    for i in [0u16, 1, 0] {
        b.extend(i.to_le_bytes());
    }
    b.extend([0u8; 7]);
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::Assets;

    #[test]
    fn vertex_stride_80() {
        assert_eq!(std::mem::size_of::<Vertex>(), 80);
    }

    #[test]
    fn parse_workshop_mdls() {
        let ws = &crate::ctl::workshop().unwrap_or_default();
        if !ws.exists() {
            return;
        }
        let samples = [
            ("3451208575", "models/20250324_183922_puppet.mdl", 25, 1, false),
            ("2955378002", "models/rennee_puppet.mdl", 19, 2, false),
            ("2955378002", "models/circle-xxl_puppet.mdl", 1, 2, true),
            ("2955378002", "models/flare 2_puppet.mdl", 1, 2, true),
            ("2955378002", "models/nuvola 2_puppet.mdl", 1, 1, false),
            ("2955378002", "models/nuvola 3_puppet.mdl", 1, 1, false),
            ("2955378002", "models/nuvola1_puppet.mdl", 1, 1, false),
            ("2955378002", "models/is the volume_puppet.mdl", 4, 1, false),
        ];
        for (wid, mpath, exp_bones, exp_anims, exp_alpha) in samples {
            let Ok(a) = Assets::open(&ws.join(wid), None) else { continue };
            let Some(bytes) = a.read(mpath) else { continue };
            let mdl = parse(&bytes).unwrap_or_else(|e| panic!("{wid}/{mpath}: {e}"));
            assert!(!mdl.meshes.is_empty(), "{mpath} no meshes");
            assert_eq!(mdl.bones.len(), exp_bones, "{mpath} bones");
            assert_eq!(mdl.anims.len(), exp_anims, "{mpath} anims");
            assert_eq!(mdl.has_alpha_tracks, exp_alpha, "{mpath} alpha");

            let mut m = vec![0.0f32; mdl.bones.len() * 12];
            let mut al = vec![0.0f32; mdl.bones.len()];
            mdl.evaluate(&[], 0.0, &mut m, &mut al);
            for bi in 0..mdl.bones.len() {
                assert!((al[bi] - 1.0).abs() < 1e-5);
                let b = &m[bi * 12..(bi + 1) * 12];
                let id = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0];
                for (k, (&got, &want)) in b.iter().zip(id.iter()).enumerate() {
                    assert!((got - want).abs() < 1e-4, "{mpath} bone {bi}[{k}]={got} want {want}");
                }
            }
        }
    }

    #[test]
    fn static_mesh_keeps_its_48_byte_vertices() {
        let b = static_mdl_bytes("m.json");
        let vert: Vec<u8> = (0..12).flat_map(|i| (i as f32).to_le_bytes()).collect();
        let m = parse(&b).unwrap();
        assert!(m.meshes[0].verts.is_empty());
        assert_eq!(m.meshes[0].static_verts.len(), 96);
        assert_eq!(&m.meshes[0].static_verts[48..], &vert[..]);
        assert_eq!(m.meshes[0].indices, [0, 1, 0]);
        assert_eq!(m.meshes[0].material, "m.json");
    }

    /// One-mesh `MDLV0004` with vertex format 9.
    fn mdl4_bytes(verts: &[u8], indices: &[u16]) -> Vec<u8> {
        let mut b = b"MDLV0004\0".to_vec();
        for v in [9u32, 1, 1] {
            b.extend(v.to_le_bytes());
        }
        b.extend(b"m.json\0");
        b.extend(0u32.to_le_bytes());
        b.extend((verts.len() as u32).to_le_bytes());
        b.extend(verts);
        b.extend((indices.len() as u32 * 2).to_le_bytes());
        for i in indices {
            b.extend(i.to_le_bytes());
        }
        b
    }

    fn floats(v: impl IntoIterator<Item = f32>) -> Vec<u8> {
        v.into_iter().flat_map(f32::to_le_bytes).collect()
    }

    #[test]
    fn mdlv0004_position_uv_vertices_take_the_static_layout() {
        let verts = floats([1.0, 2.0, 3.0, 0.25, 0.5, 4.0, 5.0, 6.0, 0.75, 1.0]);
        let m = parse(&mdl4_bytes(&verts, &[0, 1, 0])).unwrap();
        // position, zero normal and tangent, uv
        let want = floats([
            1.0, 2.0, 3.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.25, 0.5, //
            4.0, 5.0, 6.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.75, 1.0,
        ]);
        assert_eq!(m.meshes.len(), 1);
        assert_eq!(m.meshes[0].static_verts, want);
        assert!(m.meshes[0].verts.is_empty());
        assert_eq!(m.meshes[0].indices, [0, 1, 0]);
        assert_eq!(m.meshes[0].material, "m.json");
        assert!(m.bones.is_empty() && m.anims.is_empty());
    }

    #[test]
    fn mdlv0004_rejects_malformed_input() {
        let verts = [0u8; 60];
        let good = mdl4_bytes(&verts, &[0, 1, 2]);
        assert!(parse(&good).is_ok());
        let err = |b: &[u8]| parse(b).unwrap_err();
        let patch = |at: usize, v: u32| {
            let mut b = good.clone();
            b[at..at + 4].copy_from_slice(&v.to_le_bytes());
            b
        };
        // header: format at 9, material count at 13, mesh count at 17; vertex bytes at 32, index bytes at 96
        assert!(err(&patch(9, 0x8000_0000)).contains("vertex format"));
        assert!(err(&patch(9, 0xf)).contains("multiple of 48"));
        assert!(err(&mdl4_bytes(&verts[..59], &[0, 1, 0])).contains("multiple of 20"));
        assert!(err(&patch(96, 5)).contains("odd index"));
        assert!(err(&mdl4_bytes(&verts, &[0, 1, 3])).contains("out of range"));
        assert!(err(&[good.as_slice(), &[0]].concat()).contains("trailing"));
        for at in [13, 17, 32, 96] {
            assert!(parse(&patch(at, u32::MAX)).is_err(), "huge count at {at}");
        }
        for n in 0..good.len() {
            assert!(parse(&good[..n]).is_err(), "truncated to {n} bytes");
        }
    }

    #[test]
    fn rejects_a_section_that_ends_before_it_starts() {
        let mut b = static_mdl_bytes("m.json");
        b.pop(); // the empty section name that ends the file
        b.extend(b"MDLS0004\0");
        b.extend(0u32.to_le_bytes());
        assert!(parse(&b).unwrap_err().contains("ends before it starts"));
    }

    #[test]
    fn parses_the_installed_static_earth() {
        let ws = crate::ctl::workshop().unwrap_or_default().join("3437487219");
        let Ok(a) = Assets::open(&ws, None) else { return };
        let m = parse(&a.read("models/Earth/Earth.mdl").unwrap()).unwrap();
        assert_eq!(m.meshes[0].static_verts.len(), 7379 * 48);
        assert_eq!(m.meshes[0].indices.len(), 14160 * 3);
    }

    #[test]
    fn mirror_alpha_and_additive_evaluation() {
        let b0 = Bone {
            parent: -1,
            world_bind: Mat4::from_translation(Vec3::new(10.0, 0.0, 0.0)),
            inv_bind: Mat4::from_translation(Vec3::new(-10.0, 0.0, 0.0)),
            bind_pos: Vec3::new(10.0, 0.0, 0.0),
            bind_rot: Quat::IDENTITY,
            bind_scale: Vec3::ONE,
        };
        let kf = |x: f32, rz: f32| KeyFrame {
            pos: Vec3::new(x, 0.0, 0.0),
            rot: Quat::from_rotation_z(rz),
            scale: Vec3::ONE,
        };
        let anim = Animation {
            id: 1,
            mode: AnimMode::Mirror,
            fps: 10.0,
            nframes: 1,
            tracks: vec![vec![kf(10.0, 0.0), kf(20.0, 0.0)]],
            alpha_tracks: vec![(0, vec![1.0, 0.0])],
        };
        let anim_add = Animation {
            id: 2,
            mode: AnimMode::Single,
            fps: 10.0,
            nframes: 1,
            tracks: vec![vec![kf(15.0, 0.0), kf(15.0, 0.0)]],
            alpha_tracks: vec![],
        };
        let mdl = Mdl {
            meshes: vec![],
            bones: vec![b0],
            anims: vec![anim, anim_add],
            has_alpha_tracks: true,
        };
        let mut layers = vec![
            AnimLayer { anim_id: 1, blend: 1.0, rate: 1.0, additive: false, visible: true, paused: false, elapsed: 0.0, clock_active: false },
            AnimLayer { anim_id: 2, blend: 1.0, rate: 1.0, additive: true, visible: true, paused: false, elapsed: 0.0, clock_active: false },
        ];
        let mut bones = vec![0.0f32; 12];
        let mut alphas = vec![0.0f32; 1];
        mdl.evaluate(&layers, 0.1, &mut bones, &mut alphas);
        assert!((bones[9] - 15.0).abs() < 1e-4, "got tx={}", bones[9]);
        assert!(alphas[0].abs() < 1e-4, "got alpha={}", alphas[0]);

        mdl.evaluate(&layers, 0.2, &mut bones, &mut alphas);
        assert!((bones[9] - 5.0).abs() < 1e-4, "got tx={}", bones[9]);
        assert!((alphas[0] - 1.0).abs() < 1e-4, "got alpha={}", alphas[0]);

        // Scripted pause holds the exact elapsed frame regardless of scene time; stop resets to frame 0.
        layers[0].clock_active = true;
        layers[0].elapsed = 0.1;
        layers[0].paused = true;
        layers[1].visible = false;
        mdl.evaluate(&layers, 99.0, &mut bones, &mut alphas);
        assert!((bones[9] - 10.0).abs() < 1e-4, "paused holds frame at elapsed=0.1, got tx={}", bones[9]);
        layers[0].elapsed = 0.0;
        mdl.evaluate(&layers, 99.0, &mut bones, &mut alphas);
        assert!(bones[9].abs() < 1e-4, "stop resets to frame 0, got tx={}", bones[9]);
    }

    /// Builds a synthetic `MDLV0023` file with multiple submeshes (each with its own `vflags`, vertices,
    /// indices, and material list) plus an optional 1-bone `MDLS0004` skeleton.
    fn multi_mesh_mdl23(meshes: &[(&[&str], u32, &[u8], &[u16])], with_bone: bool) -> Vec<u8> {
        let mat_count = meshes.first().map_or(1, |m| m.0.len()) as u32;
        let mut b = b"MDLV0023\0".to_vec();
        for v in [0xfu32, mat_count, meshes.len() as u32] {
            b.extend(v.to_le_bytes());
        }
        for &(mats, vflags, verts, idxs) in meshes {
            assert_eq!(mats.len(), mat_count as usize);
            for m in mats {
                b.extend(m.as_bytes());
                b.push(0);
            }
            b.extend(0u32.to_le_bytes()); // mesh_flags
            b.extend([0u8; 24]); // bbox
            b.extend(vflags.to_le_bytes());
            b.extend((verts.len() as u32).to_le_bytes());
            b.extend(verts);
            b.extend((idxs.len() as u32 * 2).to_le_bytes());
            for &i in idxs {
                b.extend(i.to_le_bytes());
            }
            b.extend([0u8; 6]); // ver > 20 (2 flags) + ver > 22 (sub_count = 0)
        }
        if with_bone {
            let mut bone = Vec::new();
            bone.extend(1u32.to_le_bytes()); // nbones
            bone.extend(b"root\0");
            bone.extend(0u32.to_le_bytes()); // flags
            bone.extend((-1i32).to_le_bytes()); // parent
            bone.extend(64u32.to_le_bytes()); // mat_len
            for f in Mat4::IDENTITY.to_cols_array() {
                bone.extend(f.to_le_bytes());
            }
            bone.push(0); // props
            let end = b.len() + 9 + 4 + bone.len();
            b.extend(b"MDLS0004\0");
            b.extend((end as u32).to_le_bytes());
            b.extend(bone);
        }
        b.push(0); // empty chunk magic
        b
    }

    #[test]
    fn parses_multi_mesh_mdlv_with_distinct_materials_and_formats() {
        let v_48 = floats([
            1.0, 2.0, 3.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.25, 0.5, //
            4.0, 5.0, 6.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.75, 1.0, //
            7.0, 8.0, 9.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.5, 0.25,
        ]);
        let v_20 = floats([
            1.0, 0.0, 0.0, 0.1, 0.2, //
            0.0, 1.0, 0.0, 0.3, 0.4, //
            0.0, 0.0, 1.0, 0.5, 0.6,
        ]);
        let mut v_80 = Vec::new();
        for k in 0..3 {
            v_80.extend(floats([k as f32, 1.0, 2.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0]));
            for bi in [0u32, 0, 0, 0] {
                v_80.extend(bi.to_le_bytes());
            }
            v_80.extend(floats([1.0, 0.0, 0.0, 0.0, 0.25 * k as f32, 0.5]));
        }
        let raw = multi_mesh_mdl23(
            &[
                (&["materials/body.json"], 0xf, &v_48, &[0, 1, 2]),
                (&["materials/glass.json"], 0x9, &v_20, &[0, 2, 1]),
                (&["materials/rigged.json"], 0x180_000f, &v_80, &[0, 1, 2]),
            ],
            true,
        );
        let info = inspect(&raw).unwrap();
        assert_eq!((info.mesh_count, info.has_skinned, info.materials.len()), (3, true, 3));

        let mut mdl = parse(&raw).unwrap();
        assert_eq!(mdl.meshes.len(), 3);
        assert_eq!(mdl.bones.len(), 1);
        assert_eq!(mdl.meshes[0].material, "materials/body.json");
        assert_eq!(mdl.meshes[0].static_verts.len(), 3 * 48);
        assert!(mdl.meshes[0].verts.is_empty());

        assert_eq!(mdl.meshes[1].material, "materials/glass.json");
        assert_eq!(mdl.meshes[1].static_verts.len(), 3 * 48);
        assert!(mdl.meshes[1].verts.is_empty());
        assert_eq!(mdl.meshes[1].indices, [0, 2, 1]);

        assert_eq!(mdl.meshes[2].material, "materials/rigged.json");
        assert!(mdl.meshes[2].static_verts.is_empty());
        assert_eq!(mdl.meshes[2].verts.len(), 3);
        assert_eq!(mdl.meshes[2].verts[2].pos, [2.0, 1.0, 2.0]);

        let usable = usable_meshes(&mut mdl);
        assert_eq!(usable.len(), 3);
        assert!(mdl.meshes.is_empty());
    }

    #[test]
    fn parses_mdlv0014_shared_header_vfmt_and_vflags_0xb_0x27() {
        // MDLV0014 has no per-mesh vflags or bounding box; vfmt in header applies to all meshes.
        let make14 = |vfmt: u32, v0: &[u8], v1: &[u8]| {
            let mut b = b"MDLV0014\0".to_vec();
            for v in [vfmt, 1u32, 2u32] {
                b.extend(v.to_le_bytes());
            }
            for (mat, verts) in [("materials/a.json", v0), ("materials/b.json", v1)] {
                b.extend(mat.as_bytes());
                b.push(0);
                b.extend(0u32.to_le_bytes()); // mesh_flags
                b.extend((verts.len() as u32).to_le_bytes());
                b.extend(verts);
                b.extend(6u32.to_le_bytes());
                for i in [0u16, 1, 2] {
                    b.extend(i.to_le_bytes());
                }
            }
            b
        };
        // vfmt = 0xb: pos(12) + norm(12) + uv(8) = 32 bytes/vert
        let v_0b = floats([
            1.0, 2.0, 3.0, 0.0, 1.0, 0.0, 0.25, 0.5, //
            4.0, 5.0, 6.0, 1.0, 0.0, 0.0, 0.5, 0.75, //
            7.0, 8.0, 9.0, 0.0, 0.0, 1.0, 1.0, 0.0,
        ]);
        let m_0b = parse(&make14(0xb, &v_0b, &v_0b)).unwrap();
        assert_eq!(m_0b.meshes.len(), 2);
        assert_eq!((m_0b.meshes[0].material.as_str(), m_0b.meshes[1].material.as_str()), ("materials/a.json", "materials/b.json"));
        assert_eq!(m_0b.meshes[0].static_verts.len(), 3 * 48);
        // Check widened vertex 0: pos, norm, zero tan4, uv
        let want0 = floats([1.0, 2.0, 3.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.25, 0.5]);
        assert_eq!(&m_0b.meshes[0].static_verts[..48], &want0[..]);

        // vfmt = 0x27: pos(12) + norm(12) + tan4(16) + uv4(16) = 56 bytes/vert
        let v_27 = floats([
            1.0, 2.0, 3.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, -1.0, 0.2, 0.4, 0.8, 0.9, //
            4.0, 5.0, 6.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, -1.0, 0.3, 0.5, 0.7, 0.6, //
            7.0, 8.0, 9.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, -1.0, 0.6, 0.7, 0.1, 0.2,
        ]);
        let m_27 = parse(&make14(0x27, &v_27, &v_27)).unwrap();
        assert_eq!(m_27.meshes.len(), 2);
        let want27 = floats([1.0, 2.0, 3.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, -1.0, 0.2, 0.4]);
        assert_eq!(&m_27.meshes[0].static_verts[..48], &want27[..]);
    }

    #[test]
    fn parses_default_wallpaper_engine_multi_mesh_mdls() {
        let Some(assets_dir) = crate::ctl::assets() else { return };
        let Some(we_root) = assets_dir.parent() else { return };
        let cases = [
            ("projects/defaultprojects/fantasticcar/models/car/body.mdl", 6, "materials/car/body.json", "materials/car/wheel.json"),
            ("projects/defaultprojects/arsenal/models/pistols/pistols.mdl", 6, "materials/pistols/knife_df.json", "materials/pistols/goldmetal.json"),
            ("projects/defaultprojects/ricepod/models/ricepod/ricepod.mdl", 3, "materials/ricepod/separatistship_engine.json", "materials/ricepod/separatistship.json"),
            ("projects/defaultprojects/ricepod/models/ricepod/orbitaleffects.mdl", 3, "materials/ricepod/orbital_ring.json", "materials/ricepod/orbital_aurora.json"),
            ("projects/defaultprojects/techno/models/techno/orbitsmall.mdl", 4, "materials/techno/orbitsmall.json", "materials/techno/orbit.json"),
        ];
        for (rel, exp_count, first_mat, last_mat) in cases {
            let p = we_root.join(rel);
            let Ok(bytes) = std::fs::read(&p) else { continue };
            let mdl = parse(&bytes).unwrap_or_else(|e| panic!("{rel}: {e}"));
            assert_eq!(mdl.meshes.len(), exp_count, "{rel}");
            assert_eq!(mdl.meshes[0].material, first_mat, "{rel} first");
            assert_eq!(mdl.meshes[exp_count - 1].material, last_mat, "{rel} last");
            for (i, m) in mdl.meshes.iter().enumerate() {
                assert!(!m.static_verts.is_empty() && !m.indices.is_empty(), "{rel}[{i}] empty");
            }
        }
        let grid = we_root.join("projects/defaultprojects/audiophile/models/grid/grid.mdl");
        if let Ok(bytes) = std::fs::read(&grid) {
            let mdl = parse(&bytes).unwrap();
            assert_eq!(mdl.meshes.len(), 1);
            assert_eq!(mdl.meshes[0].materials, ["materials/grid/grid.json", "materials/grid/grid2.json"]);
        }
    }

    #[test]
    fn rejects_untrusted_multi_mesh_and_non_finite_values() {
        let v_48 = floats([0.0; 36]);
        let good = multi_mesh_mdl23(&[(&["a.json"], 0xf, &v_48, &[0, 1, 2])], true);
        assert!(parse(&good).is_ok());

        // Out-of-range index on second submesh
        let oob = multi_mesh_mdl23(&[(&["a.json"], 0xf, &v_48, &[0, 1, 2]), (&["b.json"], 0xf, &v_48, &[0, 1, 3])], false);
        assert!(parse(&oob).unwrap_err().contains("out of range"));

        // Non-finite position in static mesh
        let mut nan_v = [0.0f32; 36];
        nan_v[12] = f32::NAN;
        let nan_static = multi_mesh_mdl23(&[(&["a.json"], 0xf, &floats(nan_v), &[0, 1, 2])], false);
        assert!(parse(&nan_static).unwrap_err().contains("non-finite"));

        // Non-finite weight in skinned mesh
        let mut inf_v = Vec::new();
        for _ in 0..3 {
            inf_v.extend(floats([0.0; 10]));
            inf_v.extend([0u8; 16]);
            inf_v.extend(floats([f32::INFINITY, 0.0, 0.0, 0.0, 0.0, 0.0]));
        }
        let inf_skinned = multi_mesh_mdl23(&[(&["a.json"], 0x180_000f, &inf_v, &[0, 1, 2])], false);
        assert!(parse(&inf_skinned).unwrap_err().contains("non-finite"));

        // Unknown vertex flag bit & missing position
        let bad_flag = multi_mesh_mdl23(&[(&["a.json"], 0x8000_0001, &v_48, &[0, 1, 2])], false);
        assert!(parse(&bad_flag).unwrap_err().contains("vertex format"));
        let no_pos = multi_mesh_mdl23(&[(&["a.json"], 0x8, &floats([0.0; 6]), &[0, 1, 2])], false);
        assert!(parse(&no_pos).unwrap_err().contains("vertex format"));

        // Huge mesh_count / mat_count in header must fail immediately without OOM
        for at in [13usize, 17] {
            let mut crafted = good.clone();
            crafted[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(parse(&crafted).is_err());
            assert!(inspect(&crafted).is_err());
        }

        // Singular bone bind matrix must not panic or emit NaN in evaluate
        let singular = Bone {
            parent: -1,
            world_bind: Mat4::ZERO,
            inv_bind: Mat4::IDENTITY,
            bind_pos: Vec3::ZERO,
            bind_rot: Quat::IDENTITY,
            bind_scale: Vec3::ONE,
        };
        let mdl = Mdl { meshes: vec![], bones: vec![singular], anims: vec![], has_alpha_tracks: false };
        let mut bones_short = [0.0f32; 4]; // too short: must not panic
        let mut alphas = [0.0f32; 1];
        mdl.evaluate(&[], 0.0, &mut bones_short, &mut alphas);
        let mut bones_ok = [0.0f32; 12];
        mdl.evaluate(&[], 0.0, &mut bones_ok, &mut alphas);
        assert!(bones_ok.iter().all(|v| v.is_finite()));
    }
}
