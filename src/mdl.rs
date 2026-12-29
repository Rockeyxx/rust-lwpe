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
    /// A static mesh's vertices: position, normal, tangent4, uv; 48 bytes each. Format 0xf is stored
    /// this way; `MDLV0004` format 9 has only position and uv, so its normal and tangent are zero.
    pub static_verts: Vec<u8>,
    pub indices: Vec<u16>,
    pub material: String,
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

/// Widen format 9 vertices (position, uv; 20 bytes) to the 48-byte static mesh layout.
fn widen_pos_uv(raw: &[u8]) -> Result<Vec<u8>, String> {
    if raw.is_empty() {
        return Err("empty vertex buffer".into());
    }
    let (verts, rest) = raw.as_chunks::<20>();
    if !rest.is_empty() {
        return Err(format!("vertex byte count {} is not a multiple of 20", raw.len()));
    }
    let out_len = verts.len().checked_mul(48).ok_or("vertex buffer too large")?;
    let mut out = vec![0; out_len];
    for (src, dst) in verts.iter().zip(out.as_chunks_mut::<48>().0) {
        dst[..12].copy_from_slice(&src[..12]);
        dst[40..].copy_from_slice(&src[12..]);
    }
    Ok(out)
}

pub fn parse(data: &[u8]) -> Result<Mdl, String> {
    let mut c = Cur { b: data, p: 0 };
    let magic = c.cstr()?;
    let ver = parse_magic_ver(&magic, "MDLV")?;
    let vfmt = c.u32()?;
    // MDLV0004 names the vertex format once, in the header, not before each mesh's vertices
    if ver == 4 && vfmt != 9 {
        return Err(format!("unsupported MDLV0004 vertex format 0x{vfmt:x}"));
    }
    let mat_count = c.u32()? as usize;
    let mesh_count = c.u32()? as usize;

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
        let vflags = if ver == 4 { vfmt } else { c.u32()? };
        let vbytes_len = c.u32()? as usize;
        let vraw = c.bytes(vbytes_len)?;
        let static_verts = match vflags {
            9 if ver == 4 => widen_pos_uv(vraw)?,
            0xf if vbytes_len.is_multiple_of(48) => vraw.to_vec(),
            _ => vec![],
        };
        if static_verts.is_empty() && (vflags != 0x180_000f || vbytes_len % 80 != 0) {
            return Err(format!("unsupported vflags 0x{vflags:x} (bytes={vbytes_len})"));
        }
        let nverts = if static_verts.is_empty() { vbytes_len / 80 } else { 0 };
        let mut verts = Vec::with_capacity(nverts);
        let mut vc = Cur { b: vraw, p: 0 };
        for _ in 0..nverts {
            let pos = [vc.f32()?, vc.f32()?, vc.f32()?];
            let norm = [vc.f32()?, vc.f32()?, vc.f32()?];
            let tan = [vc.f32()?, vc.f32()?, vc.f32()?, vc.f32()?];
            let indices = [vc.u32()?, vc.u32()?, vc.u32()?, vc.u32()?];
            let weights = [vc.f32()?, vc.f32()?, vc.f32()?, vc.f32()?];
            let uv = [vc.f32()?, vc.f32()?];
            verts.push(Vertex { pos, norm, tan, indices, weights, uv });
        }
        let ibytes_len = c.u32()? as usize;
        let iraw = c.bytes(ibytes_len)?;
        if ibytes_len % 2 != 0 {
            return Err(format!("odd index byte count {ibytes_len}"));
        }
        let nidx = ibytes_len / 2;
        let mut indices = Vec::with_capacity(nidx);
        let mut ic = Cur { b: iraw, p: 0 };
        for _ in 0..nidx {
            indices.push(ic.u16()?);
        }
        if ver == 4 {
            let n = static_verts.len() / 48;
            if let Some(i) = indices.iter().find(|&&i| usize::from(i) >= n) {
                return Err(format!("index {i} out of range ({n} vertices)"));
            }
        }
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
            for _ in 0..sub {
                c.skip(8)?;
                let _ = c.cstr()?;
                c.skip(4)?;
                let c1 = c.u32()? as usize;
                c.skip(c1 * 4)?;
                let c2 = c.u32()? as usize;
                c.skip(c2 * 4)?;
            }
        }
        meshes.push(Mesh { verts, static_verts, indices, material: materials.into_iter().next().unwrap_or_default() });
    }

    // a position and uv mesh has no skeleton, so nothing may follow it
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
            for _ in 0..nbones {
                let _name = sc.cstr()?;
                let _flags = sc.u32()?;
                let parent = sc.i32()?;
                let mlen = sc.u32()? as usize;
                let local_bind = if mlen == 64 {
                    let mut m = [0.0f32; 16];
                    for x in &mut m {
                        *x = sc.f32()?;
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
                let inv_bind = if world_bind.determinant().abs() > 1e-8 {
                    world_bind.inverse()
                } else {
                    Mat4::IDENTITY
                };
                let (bind_scale, bind_rot, bind_pos) = local_bind.to_scale_rotation_translation();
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
                        let pos = Vec3::new(tc.f32()?, tc.f32()?, tc.f32()?);
                        let (rx, ry, rz) = (tc.f32()?, tc.f32()?, tc.f32()?);
                        let scale = Vec3::new(tc.f32()?, tc.f32()?, tc.f32()?);
                        keys.push(KeyFrame {
                            pos,
                            rot: euler_to_quat(rx, ry, rz),
                            scale,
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
                                vals.push(af.f32()?);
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
        if nb == 0 {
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
                if let Some(kf) = sample_bone(anim, bi, time, layer.rate) {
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
                if let Some(a) = sample_alpha(anim, bi, time, layer.rate) {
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
                if let Some(kf) = sample_bone(anim, bi, time, layer.rate) {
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
                if let Some(a) = sample_alpha(anim, bi, time, layer.rate) {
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
        assert!(err(&patch(9, 0xf)).contains("vertex format"));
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
        let layers = vec![
            AnimLayer { anim_id: 1, blend: 1.0, rate: 1.0, additive: false, visible: true },
            AnimLayer { anim_id: 2, blend: 1.0, rate: 1.0, additive: true, visible: true },
        ];
        let mut bones = vec![0.0f32; 12];
        let mut alphas = vec![0.0f32; 1];
        mdl.evaluate(&layers, 0.1, &mut bones, &mut alphas);
        assert!((bones[9] - 15.0).abs() < 1e-4, "got tx={}", bones[9]);
        assert!(alphas[0].abs() < 1e-4, "got alpha={}", alphas[0]);

        mdl.evaluate(&layers, 0.2, &mut bones, &mut alphas);
        assert!((bones[9] - 5.0).abs() < 1e-4, "got tx={}", bones[9]);
        assert!((alphas[0] - 1.0).abs() < 1e-4, "got alpha={}", alphas[0]);
    }
}
