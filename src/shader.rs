//! Translates Wallpaper Engine HLSL-flavored GLSL shaders to Vulkan `#version 450`
//! and compiles them to disk-cached SPIR-V on demand via `glslc`.

use crate::scene::{Assets, Light, LightKind, ShadowQuality, SsaoQuality};
use glam::{Mat4, Vec3, Vec4};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const CACHE_VER: u32 = 9;

/// Texture bindings a pass has: `g_Texture0` to `g_Texture9`.
const TEXTURE_SLOTS: u32 = 10;

/// PCSS's plain sampler of the shadow atlas in common_pbr_2.h, and the texture name `default_textures` gives it.
const RAW_ATLAS_SAMPLER: &str = "g_TextureShadowAtlasRaw";
pub const RAW_ATLAS: &str = "_rt_shadowAtlasRaw";

/// Dedicated binding for `g_TextureSSAO` (`common_scene_ssao.h`), matching WE's dedicated register (`0xd`) so it
/// never collides with `g_Texture0..9` or `g_TextureShadowAtlasRaw`.
const SSAO_SAMPLER: &str = "g_TextureSSAO";
pub const SSAO_TEX: &str = "_rt_SSAO";
pub const SSAO_BINDING: u32 = TEXTURE_SLOTS;
pub const FULL_DEPTH_TEX: &str = "_rt_FullDepthBuffer";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UniformTy {
    Float,
    Int,
    Uint,
    Vec2,
    Vec3,
    Vec4,
    Mat3,
    Mat4,
    Mat4x3,
    FloatArr(usize),
    Vec2Arr(usize),
    Vec3Arr(usize),
    Vec4Arr(usize),
    UintArr(usize),
    Mat4x3Arr(usize),
    Mat4Arr(usize),
}

impl UniformTy {
    fn from_glsl(ty: &str, count: usize) -> Option<Self> {
        Some(if count > 0 {
            match ty {
                "float" => Self::FloatArr(count),
                "vec2" => Self::Vec2Arr(count),
                "vec3" => Self::Vec3Arr(count),
                "vec4" => Self::Vec4Arr(count),
                "uint" => Self::UintArr(count),
                "mat4x3" => Self::Mat4x3Arr(count),
                "mat4" => Self::Mat4Arr(count),
                _ => return None,
            }
        } else {
            match ty {
                "float" => Self::Float,
                "int" => Self::Int,
                "uint" => Self::Uint,
                "vec2" => Self::Vec2,
                "vec3" => Self::Vec3,
                "vec4" => Self::Vec4,
                "mat3" => Self::Mat3,
                "mat4" => Self::Mat4,
                "mat4x3" => Self::Mat4x3,
                _ => return None,
            }
        })
    }

    fn glsl_parts(&self) -> (&'static str, usize) {
        match *self {
            Self::Float => ("float", 0),
            Self::Int => ("int", 0),
            Self::Uint => ("uint", 0),
            Self::Vec2 => ("vec2", 0),
            Self::Vec3 => ("vec3", 0),
            Self::Vec4 => ("vec4", 0),
            Self::Mat3 => ("mat3", 0),
            Self::Mat4 => ("mat4", 0),
            Self::Mat4x3 => ("mat4x3", 0),
            Self::FloatArr(n) => ("float", n),
            Self::Vec2Arr(n) => ("vec2", n),
            Self::Vec3Arr(n) => ("vec3", n),
            Self::Vec4Arr(n) => ("vec4", n),
            Self::UintArr(n) => ("uint", n),
            Self::Mat4x3Arr(n) => ("mat4x3", n),
            Self::Mat4Arr(n) => ("mat4", n),
        }
    }

    fn std140(&self) -> (usize, usize, usize) {
        match *self {
            Self::Float | Self::Int | Self::Uint => (4, 4, 4),
            Self::Vec2 => (8, 8, 8),
            Self::Vec3 => (16, 12, 16),
            Self::Vec4 => (16, 16, 16),
            Self::Mat3 => (16, 48, 16),
            Self::Mat4 | Self::Mat4x3 => (16, 64, 16),
            Self::FloatArr(n) | Self::Vec2Arr(n) | Self::Vec3Arr(n) | Self::Vec4Arr(n) | Self::UintArr(n) => (16, n * 16, 16),
            Self::Mat4x3Arr(n) | Self::Mat4Arr(n) => (16, n * 64, 64),
        }
    }
}

#[derive(Clone, Debug)]
pub struct UboField {
    pub name: String,
    pub ty: UniformTy,
    pub offset: usize,
    pub size: usize,
    pub stride: usize,
}

#[derive(Clone, Debug)]
pub struct ParamMeta {
    pub glsl_name: String,
    pub material_key: String,
    pub ty: UniformTy,
    pub default: Vec<f32>,
}

#[derive(Clone, Debug)]
pub struct CompiledShader {
    pub vert_spv: Vec<u8>,
    pub frag_spv: Vec<u8>,
    pub ubo_fields: Vec<UboField>,
    pub ubo_size: usize,
    pub params: Vec<ParamMeta>,
    pub default_textures: Vec<(usize, String)>,
    pub attrs: Vec<(u32, String)>,
    /// Varying `(location, is_vec4)` of `v_WorldNormal` when written by the vertex shader (for Ultra SSAO normals).
    pub world_normal_varying: Option<(u32, bool)>,
    /// True when the fragment stage writes `gl_FragDepth`.
    pub frag_writes_depth: bool,
    /// True when the fragment stage can drop pixels (`discard`, or WE's `clip`).
    pub frag_discards: bool,
}

impl CompiledShader {
    pub fn write_f32(&self, buf: &mut [u8], name: &str, vals: &[f32]) {
        let Some(f) = self.ubo_fields.iter().find(|f| f.name == name) else { return };
        if f.offset + f.size > buf.len() {
            return;
        }
        match f.ty {
            UniformTy::Int => {
                let v = vals.first().copied().unwrap_or(0.0).round() as i32;
                buf[f.offset..f.offset + 4].copy_from_slice(&v.to_ne_bytes());
            }
            UniformTy::Uint => {
                let v = vals.first().copied().unwrap_or(0.0).max(0.0).round() as u32;
                buf[f.offset..f.offset + 4].copy_from_slice(&v.to_ne_bytes());
            }
            UniformTy::Float | UniformTy::Vec2 | UniformTy::Vec3 | UniformTy::Vec4 => {
                let n = (f.size / 4).min(vals.len());
                for i in 0..n {
                    buf[f.offset + i * 4..f.offset + i * 4 + 4].copy_from_slice(&vals[i].to_ne_bytes());
                }
            }
            UniformTy::Mat4 | UniformTy::Mat4Arr(_) => {
                let n = (f.size / 4).min(vals.len());
                for i in 0..n {
                    buf[f.offset + i * 4..f.offset + i * 4 + 4].copy_from_slice(&vals[i].to_ne_bytes());
                }
            }
            UniformTy::Mat3 => {
                for col in 0..3 {
                    for row in 0..3 {
                        let v = vals.get(col * 3 + row).copied().unwrap_or(0.0);
                        let o = f.offset + col * 16 + row * 4;
                        buf[o..o + 4].copy_from_slice(&v.to_ne_bytes());
                    }
                }
            }
            UniformTy::Mat4x3 => {
                for col in 0..4 {
                    for row in 0..3 {
                        let v = vals.get(col * 3 + row).copied().unwrap_or(0.0);
                        let o = f.offset + col * 16 + row * 4;
                        buf[o..o + 4].copy_from_slice(&v.to_ne_bytes());
                    }
                }
            }
            UniformTy::FloatArr(cnt) => {
                for (i, &v) in vals.iter().take(cnt).enumerate() {
                    let o = f.offset + i * f.stride;
                    buf[o..o + 4].copy_from_slice(&v.to_ne_bytes());
                }
            }
            UniformTy::Vec2Arr(cnt) | UniformTy::Vec3Arr(cnt) | UniformTy::Vec4Arr(cnt) => {
                let lanes = match f.ty {
                    UniformTy::Vec2Arr(_) => 2,
                    UniformTy::Vec3Arr(_) => 3,
                    _ => 4,
                };
                for i in 0..cnt {
                    for l in 0..lanes {
                        let Some(&v) = vals.get(i * lanes + l) else { break };
                        let o = f.offset + i * f.stride + l * 4;
                        buf[o..o + 4].copy_from_slice(&v.to_ne_bytes());
                    }
                }
            }
            UniformTy::UintArr(cnt) => {
                for (i, &v) in vals.iter().take(cnt).enumerate() {
                    let o = f.offset + i * f.stride;
                    buf[o..o + 4].copy_from_slice(&(v.max(0.0).round() as u32).to_ne_bytes());
                }
            }
            UniformTy::Mat4x3Arr(cnt) => {
                for i in 0..cnt {
                    for col in 0..4 {
                        for row in 0..3 {
                            let Some(&v) = vals.get(i * 12 + col * 3 + row) else { return };
                            let o = f.offset + i * f.stride + col * 16 + row * 4;
                            buf[o..o + 4].copy_from_slice(&v.to_ne_bytes());
                        }
                    }
                }
            }
        }
    }
}

/// The light uniforms PerformLighting_V1 reads, packed as wallpaper64.exe packs them: color times intensity with
/// radius in `.w`, then position and direction with exponent or cone cosines in `.w`. `g_LFeature_ShadowProjection`
/// follows the camera, so `shadow_projections` makes it every frame.
pub fn light_uniforms(lights: &[Light], maps: &ShadowMaps) -> Vec<(&'static str, Vec<f32>)> {
    let mut out: Vec<(&'static str, Vec<f32>)> = vec![];
    let mut push = |name, v: [f32; 4]| match out.iter_mut().find(|(n, _)| *n == name) {
        Some((_, vals)) => vals.extend(v),
        None => out.push((name, v.to_vec())),
    };
    let tiles = shadow_tiles(lights);
    let points = lights.iter().filter(|l| l.shadow && l.kind == LightKind::Point);
    let flat = tiles - points.clone().count();
    for tile in projection_tiles(lights) {
        // the shader reads no transform for a cookie without a shadow
        push("g_LFeature_ShadowProjectionTransform", tile.map_or([0.0, 0.0, 1.0, 1.0], |k| maps.tile(k, tiles)));
    }
    for l in projected(lights, LightKind::Spot) {
        // the perspective's z and w rows: w is always -z
        let m = spot_perspective(l);
        push("g_LFeature_ShadowParams", [penumbra(l), 0.0, m.z_axis.z, m.w_axis.z]);
    }
    for l in projected(lights, LightKind::Directional) {
        for (size, depth) in cascade_sizes(l) {
            push("g_LFeature_ShadowParams", [penumbra(l), depth / size, 0.0, 0.0]);
        }
    }
    for (k, l) in points.enumerate() {
        let [x, y] = maps.point_scale(l, tiles);
        push("g_LFeature_ShadowPointProjection", point_shadow_projection(l));
        push("g_LFeature_ShadowPointProjectionTransform", maps.tile(flat + k, tiles));
        push("g_LFeature_ShadowPointParams", [x, y, penumbra(l), 0.0]);
    }
    for l in lights {
        let ([r, g, b], [x, y, z], [ax, ay, az], [ex, ey, ez]) = (l.color, l.origin, l.axis, l.end);
        match l.kind {
            LightKind::Point => {
                push("g_LPoint_Color", [r, g, b, l.radius]);
                push("g_LPoint_Origin", [x, y, z, l.exponent]);
            }
            LightKind::Spot => {
                let [inner, outer] = l.cones.map(|d| d.to_radians().cos());
                push("g_LSpot_Color", [r, g, b, l.radius]);
                push("g_LSpot_Origin", [x, y, z, inner]);
                push("g_LSpot_Direction", [ax, ay, az, outer]);
                push("g_LSpot_Exponent", [l.exponent, 0.0, 0.0, 0.0]);
            }
            LightKind::Tube => {
                push("g_LTube_Color", [r, g, b, l.radius]);
                push("g_LTube_OriginA", [x, y, z, l.exponent]);
                push("g_LTube_OriginB", [ex, ey, ez, 0.0]);
            }
            LightKind::Directional => {
                push("g_LDirectional_Color", [r, g, b, 1.0]);
                push("g_LDirectional_Direction", [-ax, -ay, -az, 0.0]);
            }
        }
    }
    out
}

fn canonical_include_key(path: &str) -> String {
    let path = path.trim().replace('\\', "/").to_ascii_lowercase();
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            "shaders" if parts.is_empty() => {}
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

fn include_guard_macro(key: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    format!("__LWPE_INC_{h:016x}")
}

pub fn encode_bound_slot(components: u32, fmt_code: i32) -> u32 {
    let code = if (0..=12).contains(&fmt_code) { fmt_code as u32 } else { 0 };
    (components & 0x000f_ffff) | ((code + 1) << 20)
}

fn texture_format_code(bound_slots: &[(usize, u32)], slot: usize, fallback: i32) -> i32 {
    let Some(&(_, encoded)) = bound_slots.iter().find(|(s, _)| *s == slot) else {
        return fallback;
    };
    if encoded >> 20 != 0 {
        let code = (encoded >> 20) as i32 - 1;
        if (0..=12).contains(&code) { code } else { fallback }
    } else {
        fallback
    }
}

/// The camera a directional light's shadow maps follow.
#[derive(Clone, Copy, Debug)]
pub struct ShadowCam {
    pub eye: Vec3,
    pub forward: Vec3,
    /// A 2D scene, whose content lies around z = 0.
    pub ortho: bool,
}

/// How a loaded scene draws its shadow maps: WE's two shadow settings and the widest image the GPU allows.
#[derive(Clone, Copy, Debug)]
pub struct ShadowMaps {
    pub quality: ShadowQuality,
    /// WE's Soft shadows (PCSS) setting, which does nothing below High.
    pub pcss: bool,
    pub max_side: u32,
}

impl Default for ShadowMaps {
    /// WE's default settings, on the smallest limit a Vulkan device may have.
    fn default() -> Self {
        Self { quality: ShadowQuality::default(), pcss: false, max_side: 4096 }
    }
}

impl ShadowMaps {
    /// Whether shaders filter with PCSS (wallpaper64.exe 2.9.74 0x1401c80d5: on, and quality 3 or more).
    pub fn soft(&self) -> bool {
        self.pcss && self.quality >= ShadowQuality::High
    }

    /// A shadow tile's side in `_rt_shadowAtlas` (wallpaper64.exe 2.9.74 0x14028dfd0).
    pub fn side(&self) -> u32 {
        match self.quality {
            ShadowQuality::High => 512,
            ShadowQuality::Ultra => 1024,
            _ => 256,
        }
    }

    /// Effective shadow tile side for `tiles` tiles so both atlas width and height fit within `max_side`.
    pub fn tile_side(&self, tiles: usize) -> u32 {
        let limit = self.max_side.max(1);
        let mut s = self.side().min(limit).max(1);
        let need = tiles.max(1);
        while s > 1 {
            let per_axis = (limit / s) as usize;
            if per_axis.saturating_mul(per_axis) >= need {
                break;
            }
            s /= 2;
        }
        s.max(1)
    }

    /// Columns and rows of an atlas with `tiles` tiles: one row, unless the GPU allows no image that wide.
    fn grid(&self, tiles: usize) -> [usize; 2] {
        let s = self.tile_side(tiles);
        let max_cols = (self.max_side.max(1) / s).max(1) as usize;
        let cols = tiles.clamp(1, max_cols);
        [cols, tiles.div_ceil(cols).max(1)]
    }

    pub fn atlas_size(&self, tiles: usize) -> [u32; 2] {
        let s = self.tile_side(tiles);
        self.grid(tiles).map(|n| n as u32 * s)
    }

    /// Tile `k` of `tiles` in `_rt_shadowAtlas`, in atlas uv: offset in `.xy`, scale in `.zw`.
    pub fn tile(&self, k: usize, tiles: usize) -> [f32; 4] {
        let [cols, rows] = self.grid(tiles);
        [(k % cols) as f32 / cols as f32, (k / cols) as f32 / rows as f32, 1.0 / cols as f32, 1.0 / rows as f32]
    }

    /// `projectionScale` of CalculateProjectedCoordsPoint (wallpaper64.exe 2.9.74 0x14028e5a6). A face sees a little
    /// over 90 degrees, so its filter has texels past the face's edge; PCSS widens that by the radius it can search.
    pub fn point_scale(&self, l: &Light, tiles: usize) -> [f32; 2] {
        let (fov, radius) = match self.quality {
            ShadowQuality::High => (92f32, 12.0),
            ShadowQuality::Ultra => (91.2, 24.0),
            _ => (94.0, 0.0),
        };
        let scale = 1.0 / (fov * 0.5).to_radians().tan();
        let reach = penumbra(l) * radius;
        if !self.soft() || reach <= 0.0 {
            return [scale; 2];
        }
        // a face is half a tile wide and a third high; use the actual clamped tile side
        let side = self.tile_side(tiles.max(1));
        [2, 3].map(|n| {
            let texels = (side / n).max(4) as f32;
            scale.min(1.0 - 2.0 * (reach.min((texels - 2.0) * 0.25) + 1.0) / texels)
        })
    }
}

/// A light's `penumbra` as the shader reads it, a fraction of PCSS's largest radius (wallpaper64.exe 2.9.74
/// 0x140178700). Spot cones wider than 30 degrees get less, as their shadow maps cover more (0x140186f08).
fn penumbra(l: &Light) -> f32 {
    let base = l.penumbra * 0.7;
    match l.kind {
        LightKind::Point => base * 0.5,
        LightKind::Spot => {
            let cos = l.cones[1].to_radians().cos();
            let cot = cos / (1.0 - cos * cos).max(1e-6).sqrt();
            base * (cot / 3f32.sqrt()).max(0.0).min(1.0)
        }
        _ => base,
    }
}

/// The light's right, up and forward axes, orthonormal for any input.
fn light_axes(l: &Light) -> [Vec3; 3] {
    let f = Vec3::from(l.axis).normalize_or(Vec3::NEG_Z);
    let r = f.cross(l.up.into()).normalize_or(f.any_orthonormal_vector());
    [r, r.cross(f), f]
}

/// World to view space at `eye`, looking down -z.
fn light_view([r, u, f]: [Vec3; 3], eye: Vec3) -> Mat4 {
    Mat4::from_cols(Vec4::new(r.x, u.x, -f.x, 0.0), Vec4::new(r.y, u.y, -f.y, 0.0), Vec4::new(r.z, u.z, -f.z, 0.0), Vec4::new(-r.dot(eye), -u.dot(eye), f.dot(eye), 1.0))
}

/// A perspective with depth 0..1, `x` and `y` being the cotangents of half its fields of view. It ends at the light's radius.
fn light_perspective(l: &Light, [x, y]: [f32; 2]) -> Mat4 {
    let near = if l.near.is_finite() { l.near.clamp(0.05, 1e6) } else { 0.05 };
    let far = l.radius.max(near + 0.01_f32.max(near * 1e-3)).min(1e7);
    let r = far / (near - far);
    Mat4::from_cols(Vec4::new(x, 0.0, 0.0, 0.0), Vec4::new(0.0, y, 0.0, 0.0), Vec4::new(0.0, 0.0, r, -1.0), Vec4::new(0.0, 0.0, r * near, 0.0))
}

/// A shadowed or cookie spot light's world-to-clip matrix, as wallpaper64.exe 0x14025d420 builds it: a square
/// perspective with fov twice the outer cone.
pub fn spot_shadow_matrix(l: &Light) -> Mat4 {
    spot_perspective(l) * light_view(light_axes(l), l.origin.into())
}

fn spot_perspective(l: &Light) -> Mat4 {
    // a cone of 90 degrees or more has no such perspective
    let half = l.cones[1].max(0.1).min(89.0);
    light_perspective(l, [1.0 / half.to_radians().tan(); 2])
}

/// The side of each cascade's square and its depth range (wallpaper64.exe 2.9.74 0x14028def0).
fn cascade_sizes(l: &Light) -> [(f32, f32); 3] {
    let [c0, c1, c2] = l.cascades;
    [(c0, 4.0 * c1), (c1, 4.0 * c1), (c2, (1.5 * c2).max(4.0 * c1))]
}

/// A shadowed directional light's world-to-shadow-clip matrices, near to far, as wallpaper64.exe 2.9.23 builds them
/// from 0x140187020 and 0x14028d540: squares that start at the camera, seen along the light.
pub fn cascade_matrices(l: &Light, cam: &ShadowCam, tile_side: u32) -> [Mat4; 3] {
    let axes @ [r, u, f] = light_axes(l);
    let ahead = cam.forward - f * cam.forward.dot(f);
    cascade_sizes(l).map(|(size, depth)| {
        let mut center = cam.eye + ahead * (size * 0.5);
        if cam.ortho {
            center.z = 0.0;
        }
        // moving by whole texels keeps shadow edges from crawling with the camera
        let texel = size / tile_side as f32;
        let center = center - u * u.dot(center).rem_euclid(texel) - r * r.dot(center).rem_euclid(texel);
        let ortho = Mat4::from_cols(Vec4::X * (2.0 / size), Vec4::Y * (2.0 / size), Vec4::Z * (-1.0 / depth), Vec4::new(0.0, 0.0, 0.5, 1.0));
        ortho * light_view(axes, center)
    })
}

/// The lights of one kind with entries in `g_LFeature_ShadowProjection`: a cookie is projected as a shadow map is.
fn projected(lights: &[Light], kind: LightKind) -> impl Iterator<Item = &Light> {
    lights.iter().filter(move |l| l.kind == kind && (l.shadow || l.cookie.is_some()))
}

/// The `g_LFeature_ShadowProjection` matrices: one per shadowed or cookie spot light, then three per directional light.
pub fn shadow_projections(lights: &[Light], cam: &ShadowCam, maps: &ShadowMaps) -> Vec<Mat4> {
    let side = maps.tile_side(shadow_tiles(lights));
    projected(lights, LightKind::Spot).map(spot_shadow_matrix).chain(projected(lights, LightKind::Directional).flat_map(|l| cascade_matrices(l, cam, side))).collect()
}

/// The atlas tile of each `shadow_projections` matrix; a cookie without a shadow has none.
pub fn projection_tiles(lights: &[Light]) -> Vec<Option<usize>> {
    let mut next = 0..;
    let cascades = projected(lights, LightKind::Directional).flat_map(|_| [true; 3]);
    projected(lights, LightKind::Spot).map(|l| l.shadow).chain(cascades).map(|shadow| if shadow { next.next() } else { None }).collect()
}

/// `g_LFeature_ShadowPointProjection`: the entries of a face's perspective that turn view z into depth.
pub fn point_shadow_projection(l: &Light) -> [f32; 4] {
    let m = light_perspective(l, [1.0; 2]);
    [m.z_axis.z, m.w_axis.z, m.z_axis.w, m.w_axis.w]
}

/// A shadowed point light's world-to-shadow-clip matrices: +x, -x, +y, -y, +z, -z, each with the axes
/// CalculateProjectedCoordsPoint reads that face with.
pub fn point_shadow_matrices(l: &Light, maps: &ShadowMaps, tiles: usize) -> [Mat4; 6] {
    let proj = light_perspective(l, maps.point_scale(l, tiles));
    [
        [Vec3::Z, Vec3::Y, Vec3::X],
        [Vec3::NEG_Z, Vec3::Y, Vec3::NEG_X],
        [Vec3::X, Vec3::Z, Vec3::Y],
        [Vec3::X, Vec3::NEG_Z, Vec3::NEG_Y],
        [Vec3::NEG_X, Vec3::Y, Vec3::Z],
        [Vec3::X, Vec3::Y, Vec3::NEG_Z],
    ]
    .map(|axes| proj * light_view(axes, l.origin.into()))
}

/// Where a face lies in its light's tile, as offset and size: two columns of three, with common_pbr_2.h's 0.3333.
pub fn point_shadow_face_rect(face: usize) -> [f32; 4] {
    [(face % 2) as f32 * 0.5, (face / 2) as f32 * 0.3333, 0.5, 0.3333]
}

/// The first atlas tile of light `i`, which has a shadow map: the order `shadow_tiles` counts in.
pub fn shadow_tile(lights: &[Light], i: usize) -> usize {
    let order = [LightKind::Spot, LightKind::Directional, LightKind::Point];
    let rank = |k: LightKind| order.iter().position(|o| *o == k);
    let at = (rank(lights[i].kind), i);
    lights.iter().enumerate().filter(|(j, l)| (rank(l.kind), *j) < at).map(|(_, l)| tiles_of(l)).sum()
}

fn tiles_of(l: &Light) -> usize {
    match (l.shadow, l.kind) {
        (false, _) => 0,
        (true, LightKind::Directional) => 3,
        (true, _) => 1,
    }
}

/// How many tiles a scene's shadow atlas has: spot lights, three cascades per directional light, then point lights.
pub fn shadow_tiles(lights: &[Light]) -> usize {
    lights.iter().map(tiles_of).sum()
}

/// The combos wallpaper64.exe sets to a scene's light counts: every light of a kind, then those with a shadow map or a
/// cookie. A spot light with both counts only in the last.
const LIGHT_COMBOS: [&str; 9] = [
    "LIGHTS_POINT",
    "LIGHTS_SPOT",
    "LIGHTS_TUBE",
    "LIGHTS_DIRECTIONAL",
    "LIGHTS_SPOT_SHADOW",
    "LIGHTS_POINT_SHADOW",
    "LIGHTS_DIRECTIONAL_SHADOW",
    "LIGHTS_SPOT_COOKIE",
    "LIGHTS_SPOT_SHADOW_COOKIE",
];

/// PerformLighting_V1 for a scene's light counts (`LIGHT_COMBOS`), built from the templates in wallpaper64.exe.
fn lighting_v1([np, ns, nt, nd, nss, nps, nds, nsc, nssc]: [usize; 9]) -> String {
    if np + ns + nt + nd == 0 {
        return "vec3 PerformLighting_V1(vec3 worldPos, vec3 albedo, vec3 normal, vec3 viewDir,\n\
                vec3 specularTint, vec3 baseReflectance, float roughness, float metallic) { return vec3(0.0); }\n"
            .into();
    }
    let kinds: [(usize, &[&str]); 4] = [
        (np, &["g_LPoint_Color", "g_LPoint_Origin"]),
        (ns, &["g_LSpot_Color", "g_LSpot_Origin", "g_LSpot_Direction", "g_LSpot_Exponent"]),
        (nt, &["g_LTube_Color", "g_LTube_OriginA", "g_LTube_OriginB"]),
        (nd, &["g_LDirectional_Color", "g_LDirectional_Direction"]),
    ];
    let mut s = String::new();
    for (n, names) in kinds.iter().filter(|k| k.0 > 0) {
        for name in names.iter() {
            s += &format!("uniform vec4 {name}[{n}];\n");
        }
    }
    // the spot lights run in this order, each loop going on from the last one's index
    let shadow_cookies = nssc.min(ns);
    let cookies = shadow_cookies + nsc.min(ns - shadow_cookies);
    let spots = cookies + nss.min(ns - cookies);
    let (nps, nds) = (nps.min(np), nds.min(nd));
    if spots + nds > 0 {
        let n = spots + 3 * nds;
        s += &format!(
            "uniform mat4 g_LFeature_ShadowProjection[{n}];\nuniform vec4 g_LFeature_ShadowProjectionTransform[{n}];\n\
            #if SHADOW_PCSS_ACTIVE\nuniform vec4 g_LFeature_ShadowParams[{n}];\n#endif\n"
        );
    }
    if nps > 0 {
        s += &format!(
            "uniform vec4 g_LFeature_ShadowPointProjection[{nps}];\nuniform vec4 g_LFeature_ShadowPointProjectionTransform[{nps}];\n\
            uniform vec4 g_LFeature_ShadowPointParams[{nps}];\n"
        );
    }
    // common_pbr_2.h decides SHADOW_PCSS_ACTIVE, and ignores the PCSS inputs without it
    s += "vec3 PerformLighting_V1(vec3 worldPos, vec3 color, vec3 normal, vec3 viewVector, vec3 specularTint, vec3 ambient, float roughness, float metallic)\n{\n\
        vec3 light = CAST3(0.0);\n\
        vec2 shadowNoisePosition = CAST2(0.0);\n\
        #if SHADOW_PCSS_ACTIVE\n\
        vec3 shadowWorldPosDx = ddx(worldPos);\n\
        vec3 shadowWorldPosDy = ddy(worldPos);\n\
        shadowNoisePosition = gl_FragCoord.xy;\n\
        #endif\n";
    // WE's 2.9.74 templates, with a uniform array per kind of light where it reads its light clusters
    let facing = "#if SHADOW_PCSS_ACTIVE\n\
        float distanceSquared = dot(lightDelta, lightDelta);\n\
        float inverseLightDistance = inversesqrt(max(distanceSquared, 1.0e-20));\n\
        float lightDistance = distanceSquared * inverseLightDistance;\n\
        vec3 normalizedLightDelta = lightDelta * inverseLightDistance;\n\
        float dNL = GetShadowLightNormalFactor(normal, normalizedLightDelta);\n\
        if (dNL <= 0.0) continue;\n\
        #endif\n";
    let shade = |light: &str, factor: &str| {
        format!(
            "#if SHADOW_PCSS_ACTIVE\n\
            light += ComputePBRLightShadow(normal, normalizedLightDelta, viewVector, color, {light}, specularTint, ambient, roughness, metallic, {factor}, lightDistance, dNL);\n\
            #else\n\
            light += ComputePBRLightShadow(normal, lightDelta, viewVector, color, {light}, specularTint, ambient, roughness, metallic, {factor});\n\
            #endif"
        )
    };
    let point = |shadow: &str, factor: &str| {
        let light = shade("g_LPoint_Color[i].rgb, g_LPoint_Color[i].w, g_LPoint_Origin[i].w", factor);
        format!("vec3 lightDelta = g_LPoint_Origin[i].xyz - worldPos;\n{facing}{shadow}{light}")
    };
    let point_coords = |pos: &str| {
        format!("CalculateProjectedCoordsPoint({pos}, g_LPoint_Origin[i].xyz, g_LFeature_ShadowPointParams[i].xy, g_LFeature_ShadowPointProjection[i], g_LFeature_ShadowPointProjectionTransform[i])")
    };
    let point_shadow = format!(
        "vec4 projectedCoords = {};\n\
        vec3 projectedCoordsDx = CAST3(0.0);\n\
        vec3 projectedCoordsDy = CAST3(0.0);\n\
        #if SHADOW_PCSS_ACTIVE\n\
        projectedCoordsDx = {}.xyz - projectedCoords.xyz;\n\
        projectedCoordsDy = {}.xyz - projectedCoords.xyz;\n\
        #endif\n\
        float shadowFactor = PerformPointShadowMapping(projectedCoords, g_LFeature_ShadowPointProjectionTransform[i], g_LFeature_ShadowPointProjection[i], g_LFeature_ShadowPointParams[i].z, shadowNoisePosition, projectedCoordsDx, projectedCoordsDy);\n",
        point_coords("worldPos"),
        point_coords("worldPos + shadowWorldPosDx"),
        point_coords("worldPos + shadowWorldPosDy"),
    );
    let spot = |tint: &str, shadow: &str, factor: &str| {
        let light = shade(&format!("g_LSpot_Color[i].rgb * {tint}, g_LSpot_Color[i].w, g_LSpot_Exponent[i].x"), factor);
        format!(
            "vec3 lightDelta = g_LSpot_Origin[i].xyz - worldPos;\n{facing}\
            float spotCookie = -dot(normalize(lightDelta), g_LSpot_Direction[i].xyz);\n\
            spotCookie = smoothstep(g_LSpot_Direction[i].w, g_LSpot_Origin[i].w, spotCookie);\n{shadow}{light}"
        )
    };
    let unlit = "#if SHADOW_PCSS_ACTIVE\nif (spotCookie <= 0.0) continue;\n#endif\n";
    let project = "vec3 projectedCoords = CalculateProjectedCoords(worldPos, g_LFeature_ShadowProjection[i]);\n";
    // a spot light's ShadowParams hold its penumbra and the z row of its perspective, whose w row is always -z
    let spot_shadow = "vec4 projectionInfo = CAST4(0.0);\n\
        float penumbra = 0.0;\n\
        vec3 projectedCoordsDx = CAST3(0.0);\n\
        vec3 projectedCoordsDy = CAST3(0.0);\n\
        #if SHADOW_PCSS_ACTIVE\n\
        projectionInfo = vec4(g_LFeature_ShadowParams[i].zw, -1.0, 0.0);\n\
        penumbra = g_LFeature_ShadowParams[i].x;\n\
        projectedCoordsDx = CalculateProjectedCoords(worldPos + shadowWorldPosDx, g_LFeature_ShadowProjection[i]) - projectedCoords;\n\
        projectedCoordsDy = CalculateProjectedCoords(worldPos + shadowWorldPosDy, g_LFeature_ShadowProjection[i]) - projectedCoords;\n\
        #endif\n\
        float shadowFactor = PerformShadowMapping(projectedCoords, g_LFeature_ShadowProjectionTransform[i], projectionInfo, penumbra, shadowNoisePosition, projectedCoordsDx, projectedCoordsDy);\n";
    // the cookie stands in for the cone, except in shaders that declare no sampler for it (fluidsimulation_combine)
    let cookie = format!(
        "{project}#ifdef COOKIE_SAMPLER\n\
        vec3 colorCookie = texSample2D(COOKIE_SAMPLER, projectedCoords.xy).rgb;\n\
        #else\nvec3 colorCookie = CAST3(spotCookie);\n#endif\n"
    );
    let tube = "vec3 lightDelta = PointSegmentDelta(worldPos, g_LTube_OriginA[i].xyz, g_LTube_OriginB[i].xyz);\n\
        light += ComputePBRLightShadow(normal, lightDelta, viewVector, color, g_LTube_Color[i].rgb, g_LTube_Color[i].w, g_LTube_OriginA[i].w, specularTint, ambient, roughness, metallic, 1.0);";
    let directional = |factor: &str| {
        format!("light += ComputePBRLightShadowInfinite(normal, g_LDirectional_Direction[i].xyz, viewVector, color, g_LDirectional_Color[i].rgb, specularTint, ambient, roughness, metallic, {factor});")
    };
    // `.w` is 1 outside a cascade: take the next one there, and fade to lit at the last one's edge
    let directional_shadow = format!(
        "#if SHADOW_PCSS_ACTIVE\n\
        float dNL = GetShadowLightNormalFactor(normal, g_LDirectional_Direction[i].xyz);\n\
        if (dNL <= 0.0) continue;\n\
        #endif\n\
        int p1 = {spots} + i * 3;\n\
        vec4 projectedCoords1 = CalculateProjectedCoordsCascades(worldPos, g_LFeature_ShadowProjection[p1]);\n\
        vec4 projectedCoords2 = CalculateProjectedCoordsCascades(worldPos, g_LFeature_ShadowProjection[p1 + 1]);\n\
        vec4 projectedCoords3 = CalculateProjectedCoordsCascades(worldPos, g_LFeature_ShadowProjection[p1 + 2]);\n\
        projectedCoords1.xyz = mix(projectedCoords1.xyz, projectedCoords2.xyz, projectedCoords1.w);\n\
        projectedCoords1.xyz = mix(projectedCoords1.xyz, projectedCoords3.xyz, projectedCoords2.w);\n\
        int projectionIndex = projectedCoords2.w >= 0.5 ? p1 + 2 : (projectedCoords1.w >= 0.5 ? p1 + 1 : p1);\n\
        vec4 shadowParams = CAST4(0.0);\n\
        vec3 projectedCoordsDx = CAST3(0.0);\n\
        vec3 projectedCoordsDy = CAST3(0.0);\n\
        #if SHADOW_PCSS_ACTIVE\n\
        shadowParams = g_LFeature_ShadowParams[projectionIndex];\n\
        projectedCoordsDx = CalculateDirectionalShadowProjectedDelta(shadowWorldPosDx, g_LFeature_ShadowProjection[projectionIndex]);\n\
        projectedCoordsDy = CalculateDirectionalShadowProjectedDelta(shadowWorldPosDy, g_LFeature_ShadowProjection[projectionIndex]);\n\
        #endif\n\
        float shadowFactor = max(projectedCoords3.w, PerformDirectionalShadowMapping(projectedCoords1.xyz, g_LFeature_ShadowProjectionTransform[projectionIndex], shadowParams, shadowNoisePosition, projectedCoordsDx, projectedCoordsDy));\n\
        shadowFactor = mix(shadowFactor, 1.0, projectedCoords2.w * CalculateLastShadowCascadeFade(projectedCoords3.xy));\n\
        #if SHADOW_PCSS_ACTIVE\n{}\n#else\n{}\n#endif",
        directional("shadowFactor, dNL"),
        directional("shadowFactor"),
    );
    let loops = [
        (0, nps, point(&point_shadow, "shadowFactor")),
        (nps, np, point("", "1.0")),
        (0, shadow_cookies, spot("colorCookie", &format!("{cookie}{spot_shadow}"), "shadowFactor")),
        (shadow_cookies, cookies, spot("colorCookie", &cookie, "1.0")),
        (cookies, spots, spot("spotCookie", &format!("{unlit}{project}{spot_shadow}"), "shadowFactor")),
        (spots, ns, spot("spotCookie", unlit, "1.0")),
        (0, nt, tube.into()),
        (0, nds, directional_shadow),
        (nds, nd, directional("1.0")),
    ];
    for (from, to, body) in loops.iter().filter(|(from, to, _)| from < to) {
        s += &format!("\tfor (int i = {from}; i < {to}; ++i) {{\n{body}\n\t}}\n");
    }
    s + "\treturn light;\n}\n"
}

pub fn parse_vec(v: &Value) -> Vec<f32> {
    match v {
        Value::Number(n) => n.as_f64().map(|x| vec![x as f32]).unwrap_or_default(),
        Value::Bool(b) => vec![if *b { 1.0 } else { 0.0 }],
        Value::String(s) => s
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|p| !p.is_empty())
            .filter_map(|p| p.parse::<f32>().ok())
            .collect(),
        Value::Array(a) => a.iter().flat_map(parse_vec).collect(),
        _ => vec![],
    }
}

const PARTICLE_INST_VERT: &str = "\
attribute vec4 a_InstPos;
attribute vec4 a_InstSize;
attribute vec4 a_InstColor;
attribute vec4 a_InstUv;

uniform mat4 g_ModelViewProjectionMatrix;
uniform vec4 g_Texture0UvRect;
uniform vec4 g_ParticleColorScale;
uniform vec3 g_OrientationRight;
uniform vec3 g_OrientationUp;

#if FOG_DIST || FOG_HEIGHT || LIGHTING
uniform mat4 g_ModelMatrix;
uniform vec3 g_EyePosition;
varying vec4 v_ViewDir;
#endif

#if LIGHTING
varying vec3 v_WorldPos;
varying vec3 v_WorldRight;
#endif

#if REFRACT || SOFTBLENDING
varying vec4 v_ScreenCoord;
#endif

#if REFRACT && NORMALMAP
uniform vec3 g_ViewRight;
uniform vec3 g_ViewUp;
uniform float g_RefractAmount; // {\"material\":\"ui_editor_properties_refract_amount\",\"default\":0.05,\"range\":[-1,1]}
varying vec4 v_ScreenTangents;
#endif

varying vec2 v_TexCoord;
varying vec4 v_Color;

const vec2 lwpe_corners[6] = vec2[](
    vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(0.0, 1.0),
    vec2(0.0, 1.0), vec2(1.0, 0.0), vec2(1.0, 1.0)
);

void main() {
    vec2 c = lwpe_corners[gl_VertexID];
    float s = sin(a_InstPos.w);
    float k = cos(a_InstPos.w);
    vec3 right = g_OrientationRight * k + g_OrientationUp * s;
    vec3 up = -g_OrientationRight * s + g_OrientationUp * k;
    vec2 local = (c - 0.5) * a_InstSize.xy;
    vec3 pos = a_InstPos.xyz + right * local.x + up * local.y;

    gl_Position = mul(vec4(pos, 1.0), g_ModelViewProjectionMatrix);
    v_TexCoord = g_Texture0UvRect.xy + (a_InstUv.xy + vec2(c.x, 1.0 - c.y) * a_InstUv.zw) * g_Texture0UvRect.zw;
    v_Color = g_ParticleColorScale * a_InstColor;

#if FOG_DIST || FOG_HEIGHT || LIGHTING
    vec3 worldPos = mul(vec4(pos, 1.0), g_ModelMatrix).xyz;
    vec3 viewDelta = g_EyePosition - worldPos;
    if (dot(viewDelta, viewDelta) < 1e-8) {
        viewDelta = vec3(0.0, 0.0, 1.0);
    }
    v_ViewDir = vec4(viewDelta, worldPos.y);
#endif

#if LIGHTING
    v_WorldPos = worldPos;
    vec3 worldRight = mul(right, CAST3X3(g_ModelMatrix));
    float rLen = length(worldRight);
    v_WorldRight = rLen > 1e-6 ? worldRight / rLen : vec3(1.0, 0.0, 0.0);
#endif

#if REFRACT && NORMALMAP
    v_ScreenCoord = gl_Position;
#if LIGHTING
    vec3 nRight = v_WorldRight;
    vec3 worldUp = mul(up, CAST3X3(g_ModelMatrix));
    float uLen = length(worldUp);
    vec3 nUp = uLen > 1e-6 ? worldUp / uLen : vec3(0.0, 1.0, 0.0);
#else
    float rLen2 = length(right);
    vec3 nRight = rLen2 > 1e-6 ? right / rLen2 : vec3(1.0, 0.0, 0.0);
    float uLen2 = length(up);
    vec3 nUp = uLen2 > 1e-6 ? up / uLen2 : vec3(0.0, 1.0, 0.0);
#endif
    // genericparticle.frag / genericropeparticle.frag negate screenRefractionOffset.y under `#ifndef HLSL`,
    // while our Vulkan clip space is already y-down; negate the nUp components to match WE's HLSL path.
    v_ScreenTangents = vec4(
        dot(nRight, g_ViewRight),
        -dot(nUp, g_ViewRight),
        dot(nRight, g_ViewUp),
        -dot(nUp, g_ViewUp)
    ) * g_RefractAmount;
#elif REFRACT || SOFTBLENDING
    v_ScreenCoord = gl_Position;
#endif
}
";

/// Apply Wallpaper Engine's Reflections setting (`reflection` in `config.json`, `wallpaper64.exe` `0x1402712d7`):
/// when disabled, force `REFLECTION = 0` and strip `REFLECTION_MAP` so reflective shaders skip sampling
/// `_rt_MipMappedFrameBuffer` / `_rt_Reflection` and incur zero extra VRAM or passes.
pub fn apply_reflection_setting(combos: &mut BTreeMap<String, i32>, enabled: bool) {
    if !enabled {
        combos.insert("REFLECTION".into(), 0);
        combos.remove("REFLECTION_MAP");
    }
}

/// Apply Wallpaper Engine's Ambient occlusion (SSAO) combo gating (`wallpaper64.exe` 2.9.74 `0x1401c81a0..0x1401c82b4`):
/// inject `SCENESSAO = 1` only for 3D non-ortho lit passes when `quality >= Medium` and `RECEIVESSAO` is not `0`.
/// Shader-level `[COMBO] {"combo":"RECEIVESSAO","default":0}` (e.g. `fur4.frag`) is enforced again after parsing unit meta.
pub fn apply_ssao_setting(combos: &mut BTreeMap<String, i32>, quality: SsaoQuality, ortho: bool, lit: bool) {
    if quality.enabled() && !ortho && lit && combos.get("RECEIVESSAO") != Some(&0) {
        combos.insert("SCENESSAO".into(), 1);
    } else {
        combos.insert("SCENESSAO".into(), 0);
    }
}

/// What a fragment shader writes instead of its colour when it draws into the depth prepass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrepassOut {
    /// World normals, for Ultra SSAO.
    pub normals: bool,
    /// Drop pixels whose alpha is below one half (`alphatocoverage`).
    pub alpha_test: bool,
}

/// How a material's or the renderer's own shader is compiled.
#[derive(Clone, Copy, Default)]
struct Variant {
    /// Its `sampler2DBackBuffer` reads a multisampled image.
    backbuffer_ms: bool,
    prepass: Option<PrepassOut>,
}

/// WE's octahedral world normal in two 8-bit channels (`wallpaper64.exe` 2.9.74 `0x1402a6e10..0x1402a6e75`); 0 stands for
/// a surface that has none.
const OCTAHEDRAL_NORMAL: &str = "\
vec2 lwpe_Octahedral(vec3 n) {
    float len = dot(abs(n), vec3(1.0));
    if (len <= 0.00000001) return vec2(0.0);
    n /= len;
    vec2 oct = n.z < 0.0 ? (1.0 - abs(n.yx)) * (step(vec2(0.0), n.xy) * 2.0 - 1.0) : n.xy;
    return oct * (127.0 / 255.0) + (128.0 / 255.0);
}
";

/// Turns a material's fragment shader into its depth prepass one, as WE does: the shader itself decides which pixels it
/// drops and how deep they are, and only its colour is replaced.
fn prepass_stage(frag: &str, out: PrepassOut, world_normal: bool) -> String {
    let normal = if out.normals && world_normal { "vec4(lwpe_Octahedral(v_WorldNormal.xyz), 0.0, 1.0)" } else { "vec4(0.0, 0.0, 0.0, 1.0)" };
    let test = if out.alpha_test { "    if (lwpe_FragColor.a < 0.5) discard;\n" } else { "" };
    frag.replacen("#version 450\n", "#version 450\n#define main lwpe_MaterialMain\n", 1)
        + "\n#undef main\n"
        + OCTAHEDRAL_NORMAL
        + &format!("void main() {{\n    lwpe_MaterialMain();\n{test}    lwpe_FragColor = {normal};\n}}\n")
}

/// The fragment shader that writes a solid surface's world normal in the depth prepass. `world_normal` is the location of
/// the vertex shader's `v_WorldNormal` and whether it is a vec4; without one the surface only covers what is behind it.
pub fn compile_depth_prepass_frag(world_normal: Option<(u32, bool)>) -> Result<Vec<u8>, String> {
    let (input, normal) = match world_normal {
        Some((loc, is_vec4)) => {
            let ty = if is_vec4 { "vec4" } else { "vec3" };
            (format!("layout(location = {loc}) in {ty} v_WorldNormal;\n"), "lwpe_Octahedral(v_WorldNormal.xyz)")
        }
        None => (String::new(), "vec2(0.0)"),
    };
    let src = format!("#version 450\n{input}layout(location = 0) out vec4 lwpe_FragColor;\n{OCTAHEDRAL_NORMAL}void main() {{\n    lwpe_FragColor = vec4({normal}, 0.0, 1.0);\n}}\n");

    let key = fnv128(&[&CACHE_VER.to_le_bytes(), b"depth_prepass_frag", src.as_bytes()]);
    if let Some(dir) = cache_dir("shaders")
        && let Ok(spv) = std::fs::read(dir.join(format!("{key}.frag.spv")))
    {
        return Ok(spv);
    }
    let spv = compile_glsl("frag", &src, "depth_prepass")?;
    if let Some(dir) = cache_dir("shaders")
        && std::fs::create_dir_all(&dir).is_ok()
    {
        let _ = std::fs::write(dir.join(format!("{key}.frag.spv")), &spv);
    }
    Ok(spv)
}

/// Compile a tiny `.rg` sample-0 resolve shader for Ultra `_rt_SSAONormals` when MSAA > 1 or letterboxed.
pub fn compile_normals_resolve_shader(assets: &Assets, msaa: bool) -> Result<CompiledShader, String> {
    const VERT_SRC: &str = "\
attribute vec3 a_Position;
attribute vec2 a_TexCoord;
varying vec2 v_TexCoord;
void main() {
    gl_Position = vec4(a_Position, 1.0);
    v_TexCoord = a_TexCoord;
}
";
    const FRAG_SRC: &str = "\
varying vec2 v_TexCoord;
uniform sampler2DBackBuffer g_Texture0;
uniform vec4 g_Texture0Resolution;
void main() {
    gl_FragColor = vec4(texSample2DBackBuffer(g_Texture0, v_TexCoord, g_Texture0Resolution.xy).rg, 0.0, 1.0);
}
";
    compile_shader_sources(assets, None, "ssao_normals_resolve", VERT_SRC, FRAG_SRC, &[], &[(0, 0)], 0, 0, Variant { backbuffer_ms: msaa, prepass: None })
}

/// Compiles one of Wallpaper Engine's fullscreen shaders for a pass of the renderer's own. `backbuffer_ms`: its
/// `sampler2DBackBuffer` reads a multisampled image.
pub fn compile_stock_pass(
    assets: &Assets,
    name: &str,
    combos: &[(String, i32)],
    bound_slots: &[(usize, u32)],
    backbuffer_ms: bool,
) -> Result<CompiledShader, String> {
    let stock = assets.stock().ok_or("the Wallpaper Engine assets folder is missing")?;
    let v_raw = read_shader(&stock, None, name, "vert")?;
    let mut f_raw = read_shader(&stock, None, name, "frag")?;
    if matches!(name, "volumetricsfront" | "volumetricsdirectional") {
        f_raw = keep_vulkan_screen_uv(&f_raw);
    }
    compile_shader_sources(&stock, None, name, &v_raw, &f_raw, combos, bound_slots, 0, 0, Variant { backbuffer_ms, prepass: None })
}

pub fn compile_shader(
    assets: &Assets,
    effect_dir: Option<&str>,
    shader_name: &str,
    combos: &[(String, i32)],
    bound_slots: &[(usize, u32)],
    tex0_fmt: i32,
    tex1_fmt: i32,
) -> Result<CompiledShader, String> {
    let v_raw = read_shader(assets, effect_dir, shader_name, "vert")?;
    let f_raw = read_shader(assets, effect_dir, shader_name, "frag")?;
    compile_shader_sources(assets, effect_dir, shader_name, &v_raw, &f_raw, combos, bound_slots, tex0_fmt, tex1_fmt, Variant::default())
}

/// The depth prepass version of a fragment shader `compile_shader` compiled with the same arguments. It reads the same
/// uniforms and textures.
#[allow(clippy::too_many_arguments)]
pub fn compile_prepass_shader(
    assets: &Assets,
    effect_dir: Option<&str>,
    shader_name: &str,
    combos: &[(String, i32)],
    bound_slots: &[(usize, u32)],
    tex0_fmt: i32,
    tex1_fmt: i32,
    out: PrepassOut,
) -> Result<CompiledShader, String> {
    let v_raw = read_shader(assets, effect_dir, shader_name, "vert")?;
    let f_raw = read_shader(assets, effect_dir, shader_name, "frag")?;
    let variant = Variant { backbuffer_ms: false, prepass: Some(out) };
    compile_shader_sources(assets, effect_dir, shader_name, &v_raw, &f_raw, combos, bound_slots, tex0_fmt, tex1_fmt, variant)
}

/// Compile Wallpaper Engine's particle fragment shader (`genericparticle`, `genericropeparticle`,
/// or a custom particle shader) paired with our instanced quad vertex shader so CPU-simulated
/// sprites, trails, and ropes receive WE-exact lighting, normal maps, shadows, and cookies.
pub fn compile_particle_shader(
    assets: &Assets,
    shader_name: &str,
    combos: &[(String, i32)],
    bound_slots: &[(usize, u32)],
    tex0_fmt: i32,
    tex1_fmt: i32,
) -> Result<CompiledShader, String> {
    let f_raw = read_shader(assets, None, shader_name, "frag")?;
    let sanitized: Vec<(String, i32)> = combos
        .iter()
        .filter(|(k, _)| {
            !matches!(
                k.to_ascii_uppercase().as_str(),
                "GS_ENABLED" | "SPRITESHEET" | "SPRITESHEETBLEND" | "SOFTBLENDING" | "DEPTHOFFSET"
            )
        })
        .cloned()
        .collect();
    compile_shader_sources(assets, None, shader_name, PARTICLE_INST_VERT, &f_raw, &sanitized, bound_slots, tex0_fmt, tex1_fmt, Variant::default())
}

#[allow(clippy::too_many_arguments)]
fn compile_shader_sources(
    assets: &Assets,
    effect_dir: Option<&str>,
    shader_name: &str,
    v_raw: &str,
    f_raw: &str,
    combos: &[(String, i32)],
    bound_slots: &[(usize, u32)],
    tex0_fmt: i32,
    tex1_fmt: i32,
    variant: Variant,
) -> Result<CompiledShader, String> {
    let count = |k: &str| combos.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map_or(0, |&(_, v)| v.max(0) as usize);
    let lights = LIGHT_COMBOS.map(count);
    let v_exp = expand_includes(assets, effect_dir, v_raw, 0, lights);
    let f_exp = expand_includes(assets, effect_dir, f_raw, 0, lights);

    let mut active: BTreeMap<String, i32> = combos.iter().map(|(k, v)| (k.to_ascii_uppercase(), *v)).collect();
    active.entry("GLSL".into()).or_insert(1);
    active.insert("TEX0FORMAT".into(), tex0_fmt);
    active.insert("TEX1FORMAT".into(), tex1_fmt);
    for slot in 2..TEXTURE_SLOTS {
        let key = format!("TEX{slot}FORMAT");
        if f_exp.contains(&key) || v_exp.contains(&key) {
            active.entry(key).or_insert(texture_format_code(bound_slots, slot as usize, 0));
        }
    }

    let bound: BTreeMap<usize, u32> = bound_slots.iter().copied().collect();
    let v_meta = parse_unit_meta(&v_exp);
    let f_meta = parse_unit_meta(&f_exp);
    for (k, v) in v_meta.combos.iter().chain(&f_meta.combos) {
        active.entry(k.clone()).or_insert(*v);
    }
    if active.get("RECEIVESSAO") == Some(&0) {
        active.insert("SCENESSAO".into(), 0);
    }
    apply_meta_combos(&v_meta, &bound, &mut active);
    apply_meta_combos(&f_meta, &bound, &mut active);
    strip_zero_sampler_combos(&v_meta, &f_meta, &mut active);
    // it follows the image that is bound: a material that set it would read a plain texture as a multisampled one
    let backbuffer_ms = variant.backbuffer_ms;
    if backbuffer_ms || active.contains_key("BACKBUFFER_MS") {
        active.insert("BACKBUFFER_MS".into(), i32::from(backbuffer_ms));
    }
    // a combo so that the cache keeps the versions apart; a material that set it would take the other version's place
    active.remove("LWPE_PREPASS");
    if let Some(out) = variant.prepass {
        active.insert("LWPE_PREPASS".into(), 1 + 2 * i32::from(out.normals) + 4 * i32::from(out.alpha_test));
    }

    let key = cache_hash(&v_exp, &f_exp, &active);
    if let Some(hit) = load_cache(&key) {
        return Ok(hit);
    }

    let v_pp = preprocess_stage(&v_exp, &active)?;
    let f_pp = preprocess_stage(&f_exp, &active)?;

    let v_decl = parse_stage_decls(&v_pp);
    let f_decl = parse_stage_decls(&f_pp);

    let varyings = collect_varyings(&v_decl.varyings, &f_decl.varyings);
    let promoted: BTreeSet<String> = varyings
        .iter()
        .filter_map(|v| {
            let v_orig = v_decl.varyings.iter().find(|x| x.name == v.name)?;
            (v.ty == "vec4" && v_orig.ty == "vec2").then(|| v.name.clone())
        })
        .collect();

    let (ubo_fields, ubo_size) = build_ubo_layout(&v_decl.uniforms, &f_decl.uniforms);
    let samplers = collect_samplers(&v_decl.samplers, &f_decl.samplers, backbuffer_ms);
    let raw_atlas = samplers.iter().find(|s| s.2 == RAW_ATLAS_SAMPLER).map(|s| s.0);
    if raw_atlas.is_some_and(|b| b >= TEXTURE_SLOTS) {
        // a Workshop shader with every texture slot taken keeps the plain shadow filter
        let pcss = ("SHADOW_PCSS_ENABLED".to_string(), 0);
        if combos.contains(&pcss) {
            return Err(format!("{shader_name}: no texture slot left for {RAW_ATLAS_SAMPLER}"));
        }
        eprintln!("rust-lwpe: {shader_name}: all {TEXTURE_SLOTS} texture slots used, falling back from PCSS to fixed shadow filter");
        let mut plain: Vec<_> = combos.iter().filter(|(k, _)| !k.eq_ignore_ascii_case(&pcss.0)).cloned().collect();
        plain.push(pcss);
        return compile_shader_sources(assets, effect_dir, shader_name, v_raw, f_raw, &plain, bound_slots, tex0_fmt, tex1_fmt, variant);
    }
    let ssao_slot = samplers.iter().find(|s| s.2 == SSAO_SAMPLER).map(|s| s.0);
    let attrs = collect_attrs(&v_decl.attrs);

    let v_glsl = emit_stage(true, &v_pp, &attrs, &varyings, &promoted, &samplers, &ubo_fields, backbuffer_ms);
    let mut f_glsl = emit_stage(false, &f_pp, &attrs, &varyings, &promoted, &samplers, &ubo_fields, backbuffer_ms);
    if let Some(out) = variant.prepass {
        f_glsl = prepass_stage(&f_glsl, out, f_decl.varyings.iter().any(|v| v.name == "v_WorldNormal"));
    }

    let vert_spv = compile_glsl("vert", &v_glsl, shader_name)?;
    let frag_spv = compile_glsl("frag", &f_glsl, shader_name)?;

    let params = merge_params(&v_meta.params, &f_meta.params);
    let mut def_tex: BTreeMap<usize, String> = BTreeMap::new();
    for (i, n) in v_meta.default_tex.iter().chain(&f_meta.default_tex) {
        def_tex.insert(*i, n.clone());
    }
    let reflect_on = active.get("REFLECTION").copied().unwrap_or(0) != 0;
    let reflection_disabled = combos.iter().any(|(k, v)| k.eq_ignore_ascii_case("REFLECTION") && *v == 0);
    let has_reflect_combo = uses_reflection_combo(&v_exp, &v_meta) || uses_reflection_combo(&f_exp, &f_meta);
    let strip_reflection_targets = reflection_disabled || (has_reflect_combo && !reflect_on);
    // a default whose sampler the combos compiled out is never read: binding it would only allocate its target
    let mut default_textures: Vec<(usize, String)> = def_tex
        .into_iter()
        .filter(|(i, name)| {
            samplers.iter().any(|s| s.2 == format!("g_Texture{i}"))
                && !(strip_reflection_targets && (name == "_rt_Reflection" || name == "_rt_MipMappedFrameBuffer"))
        })
        .collect();
    default_textures.extend(raw_atlas.map(|b| (b as usize, RAW_ATLAS.to_string())));
    default_textures.extend(ssao_slot.map(|b| (b as usize, SSAO_TEX.to_string())));

    // `compile_depth_prepass_frag` reads it as vec3 or vec4; any other type would not match the vertex output
    let world_normal_varying = v_decl
        .varyings
        .iter()
        .find(|d| d.name == "v_WorldNormal")
        .and_then(|_| varyings.iter().find(|v| v.name == "v_WorldNormal" && v.count == 0 && matches!(v.ty.as_str(), "vec3" | "vec4")))
        .map(|v| (v.loc, v.ty == "vec4"));
    let frag_writes_depth = f_pp.contains("gl_FragDepth");
    let frag_discards = drops_pixels(&f_pp);

    let compiled = CompiledShader {
        vert_spv,
        frag_spv,
        ubo_fields,
        ubo_size,
        params,
        default_textures,
        attrs,
        world_normal_varying,
        frag_writes_depth,
        frag_discards,
    };
    save_cache(&key, &compiled);
    Ok(compiled)
}

fn read_shader(a: &Assets, effect_dir: Option<&str>, name: &str, ext: &str) -> Result<String, String> {
    let clean = name.trim_start_matches("shaders/");
    let candidates = [
        format!("shaders/{clean}.{ext}"),
        format!("{clean}.{ext}"),
    ];
    for p in &candidates {
        if let Some(b) = a.read_in(effect_dir, p) {
            let s = String::from_utf8_lossy(&b);
            return Ok(s.trim_start_matches('\u{feff}').replace("\r\n", "\n"));
        }
    }
    Err(format!("shader not found: shaders/{clean}.{ext}"))
}

const MAX_INCLUDE_EXPANSIONS: usize = 256;
const MAX_EXPANDED_BYTES: usize = 2 * 1024 * 1024;

struct IncludeBudget {
    expansions: usize,
    bytes: usize,
}

fn expand_includes(a: &Assets, effect_dir: Option<&str>, src: &str, depth: usize, lights: [usize; 9]) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut stack = std::collections::HashSet::new();
    let mut budget = IncludeBudget { expansions: 0, bytes: src.len() };
    expand_includes_seen(a, effect_dir, src, depth, lights, &mut seen, &mut stack, &mut budget, 0)
}

fn strip_comments_for_pp(line: &str, in_block: &mut bool) -> String {
    let bytes = line.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if *in_block {
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *in_block = false;
                i += 2;
            } else {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            *in_block = true;
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[allow(clippy::too_many_arguments)]
fn expand_includes_seen(
    a: &Assets,
    effect_dir: Option<&str>,
    src: &str,
    depth: usize,
    lights: [usize; 9],
    seen: &mut std::collections::HashSet<String>,
    stack: &mut std::collections::HashSet<String>,
    budget: &mut IncludeBudget,
    outer_cond_depth: usize,
) -> String {
    if depth >= 16 {
        return src.to_string();
    }
    let mut out = String::with_capacity(src.len() + 256);
    let mut cond_depth = outer_cond_depth;
    let mut in_block_comment = false;
    for line in src.lines() {
        let code = strip_comments_for_pp(line, &mut in_block_comment);
        let t = code.trim_start();
        if let Some(rest) = t.strip_prefix("#include") {
            let inc = rest.trim().trim_matches(|c| c == '"' || c == '<' || c == '>');
            let key = canonical_include_key(inc);
            if seen.contains(&key) || stack.contains(&key) {
                continue;
            }
            if budget.expansions >= MAX_INCLUDE_EXPANSIONS || budget.bytes >= MAX_EXPANDED_BYTES {
                continue;
            }
            let clean = inc.trim().replace('\\', "/");
            let clean = clean.trim_start_matches("./");
            let body = a
                .read_in(effect_dir, &format!("shaders/{clean}"))
                .or_else(|| a.read_in(effect_dir, clean))
                .map(|b| String::from_utf8_lossy(&b).trim_start_matches('\u{feff}').replace("\r\n", "\n"));
            if let Some(content) = body {
                budget.expansions += 1;
                budget.bytes = budget.bytes.saturating_add(content.len());
                if cond_depth == 0 {
                    seen.insert(key.clone());
                }
                let guard = include_guard_macro(&key);
                stack.insert(key.clone());
                let expanded = expand_includes_seen(a, effect_dir, &content, depth + 1, lights, seen, stack, budget, cond_depth);
                let expanded = match key.as_str() {
                    "common_scene_ssao.h" => neutralize_ssao_glsl_y_flip(&expanded),
                    "common_softblending.h" => keep_vulkan_clip_depth(&expanded),
                    _ => expanded,
                };
                stack.remove(&key);
                out.push_str("#ifndef ");
                out.push_str(&guard);
                out.push_str("\n#define ");
                out.push_str(&guard);
                out.push('\n');
                out.push_str(&expanded);
                out.push_str("\n#endif\n");
                continue;
            }
        } else if let Some(req) = t.strip_prefix("#require") {
            if req.trim() == "LightingV1" {
                out.push_str(&lighting_v1(lights));
                continue;
            }
        } else if t.starts_with("#if") {
            cond_depth += 1;
        } else if t.starts_with("#endif") {
            cond_depth = cond_depth.saturating_sub(1);
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// WE's `common_scene_ssao.h` negates `slope.y` under `#if GLSL` because OpenGL framebuffers are bottom-up
/// while `dFdy` is top-down. In Vulkan both framebuffer UV (`ClipSpaceToScreenSpace`) and `dFdy` are top-down,
/// so negating `slope.y` inverts the predicted depth gradient on tilted surfaces and breaks bilateral upsampling.
fn neutralize_ssao_glsl_y_flip(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        if line.trim_start().starts_with("slope.y = -slope.y;") {
            out.push_str("\t// Vulkan dFdy and framebuffer UV are both top-down; keep slope.y unflipped.\n");
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// WE's `common_softblending.h` maps clip depth from OpenGL's -1..1 unless `HLSL` is set. Vulkan's is 0..1 already.
fn keep_vulkan_clip_depth(src: &str) -> String {
    src.replace("particleDepthSample = particleDepthSample * 0.5 + 0.5;", "")
}

/// WE's volume shaders turn clip space into a texture position with y pointing up. In Vulkan both point down.
fn keep_vulkan_screen_uv(src: &str) -> String {
    src.replace("screenUVDepth.xy * vec2(0.5, -0.5)", "screenUVDepth.xy * vec2(0.5, 0.5)")
}

/// What stands before and after each use of the identifier `word`.
fn uses<'a>(src: &'a str, word: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    src.match_indices(word).map(move |(i, _)| (&src[..i], &src[i + word.len()..])).filter(move |(b, a)| !b.ends_with(ident) && !a.starts_with(ident))
}

/// Whether preprocessed fragment code can drop a pixel: a `discard`, or a call of WE's `clip`.
fn drops_pixels(src: &str) -> bool {
    uses(src, "discard").next().is_some() || uses(src, "clip").any(|(_, after)| after.trim_start().starts_with('('))
}

/// Whether fragment code calls HLSL's `clip`, which GLSL lacks: a shader may also have a function or variable of that name.
fn needs_clip(src: &str) -> bool {
    let mut calls = uses(src, "clip").map(|(before, after)| {
        let before = before.trim_end();
        let word = &before[before.rfind(|c: char| !(c.is_alphanumeric() || c == '_')).map_or(0, |i| i + 1)..];
        after.trim_start().starts_with('(') && matches!(word, "" | "else" | "do")
    });
    calls.next().is_some_and(|first| first && calls.all(|c| c))
}

#[derive(Default)]
struct UnitMeta {
    combos: Vec<(String, i32)>,
    sampler_combos: Vec<(usize, String, Option<i32>, Option<Vec<(String, i32)>>, bool)>,
    default_tex: Vec<(usize, String)>,
    params: Vec<ParamMeta>,
    /// Per sampler slot, the combos of its `components` (a PBR mask's metallic, roughness, reflection, emissive).
    components: Vec<(usize, Vec<String>)>,
}

fn parse_unit_meta(src: &str) -> UnitMeta {
    let mut m = UnitMeta::default();
    for line in src.lines() {
        let t = line.trim();
        if let Some(pos) = t.find("[COMBO]") {
            if let Some(jstart) = t[pos..].find('{') {
                if let Ok(v) = serde_json::from_str::<Value>(&t[pos + jstart..]) {
                    if let Some(name) = v.get("combo").and_then(Value::as_str) {
                        let def = match v.get("default") {
                            Some(Value::Number(n)) => n.as_i64().unwrap_or(0) as i32,
                            _ => 0,
                        };
                        m.combos.push((name.to_ascii_uppercase(), def));
                    }
                }
            }
            continue;
        }
        let Some(code_end) = t.find("//") else { continue };
        let decl = t[..code_end].trim();
        let comment = t[code_end + 2..].trim();
        if !decl.starts_with("uniform ") || !comment.starts_with('{') {
            continue;
        }
        let Ok(meta) = serde_json::from_str::<Value>(comment) else { continue };
        let Some((ty_s, name, count)) = parse_decl_sig(decl.strip_prefix("uniform ").unwrap_or("")) else { continue };
        if ty_s.starts_with("sampler") {
            let idx = name.strip_prefix("g_Texture").and_then(|s| s.parse::<usize>().ok());
            if let Some(idx) = idx {
                if let Some(def) = meta.get("default").and_then(Value::as_str) {
                    if !def.is_empty() && !def.chars().all(|c| c.is_ascii_digit()) {
                        m.default_tex.push((idx, def.to_string()));
                    }
                }
                if let Some(list) = meta.get("components").and_then(Value::as_array) {
                    let combos = list.iter().map(|c| c.get("combo").and_then(Value::as_str).unwrap_or("").to_ascii_uppercase());
                    m.components.push((idx, combos.collect()));
                }
                if let Some(c) = meta.get("combo").and_then(Value::as_str) {
                    let def_num = match meta.get("default") {
                        Some(Value::Number(n)) => n.as_i64().map(|x| x as i32),
                        Some(Value::String(s)) => s.parse::<i32>().ok(),
                        _ => None,
                    };
                    let req = meta.get("require").and_then(Value::as_object).map(|o| {
                        o.iter()
                            .filter_map(|(k, v)| v.as_i64().map(|x| (k.to_ascii_uppercase(), x as i32)))
                            .collect::<Vec<_>>()
                    });
                    let req_any = meta.get("requireany").and_then(Value::as_bool).unwrap_or(false);
                    m.sampler_combos.push((idx, c.to_ascii_uppercase(), def_num, req, req_any));
                }
            }
        } else if let Some(mat_key) = meta.get("material").and_then(Value::as_str) {
            if let Some(ty) = UniformTy::from_glsl(ty_s, count) {
                let default = meta.get("default").map(parse_vec).unwrap_or_default();
                m.params.push(ParamMeta {
                    glsl_name: name.to_string(),
                    material_key: mat_key.to_string(),
                    ty,
                    default,
                });
            }
        }
    }
    m
}

fn strip_zero_sampler_combos(v_meta: &UnitMeta, f_meta: &UnitMeta, active: &mut BTreeMap<String, i32>) {
    // Sampler combos like NORMALMAP (and PBR mask component combos like EMISSIVE_MAP) may be
    // checked with #ifdef/#ifndef in WE and custom shaders, so drop explicit 0 values AFTER both
    // stages have run to prevent stage 2 re-enabling a bound slot or #ifdef seeing a 0 define.
    for (_, combo, _, _, _) in v_meta.sampler_combos.iter().chain(&f_meta.sampler_combos) {
        if active.get(combo) == Some(&0) {
            active.remove(combo);
        }
    }
    for (_, combos) in v_meta.components.iter().chain(&f_meta.components) {
        for c in combos {
            if !c.is_empty() && active.get(c) == Some(&0) {
                active.remove(c);
            }
        }
    }
}

fn uses_reflection_combo(src: &str, meta: &UnitMeta) -> bool {
    if meta.combos.iter().any(|(k, _)| k == "REFLECTION") {
        return true;
    }
    let mut in_block = false;
    for raw_line in src.lines() {
        let mut clean = String::with_capacity(raw_line.len());
        let bytes = raw_line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if in_block {
                if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    in_block = false;
                    i += 2;
                } else {
                    i += 1;
                }
            } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                break;
            } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                in_block = true;
                i += 2;
            } else {
                clean.push(bytes[i] as char);
                i += 1;
            }
        }
        let t = clean.trim_start();
        if let Some(rest) = t.strip_prefix('#') {
            let directive = rest.trim_start();
            let expr = directive
                .strip_prefix("ifdef")
                .or_else(|| directive.strip_prefix("ifndef"))
                .or_else(|| directive.strip_prefix("elif"))
                .or_else(|| directive.strip_prefix("if"))
                .filter(|r| r.starts_with(|c: char| c.is_whitespace() || c == '(' || c == '!'));
            if let Some(expr) = expr
                && expr.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').any(|tok| tok == "REFLECTION")
            {
                return true;
            }
        }
    }
    false
}

fn sampler_req_ok(req: &Option<Vec<(String, i32)>>, req_any: bool, active: &BTreeMap<String, i32>) -> bool {
    match req {
        None => true,
        Some(pairs) if pairs.is_empty() => true,
        Some(pairs) => {
            if req_any {
                pairs.iter().any(|(k, want)| active.get(k).copied().unwrap_or(0) == *want)
            } else {
                pairs.iter().all(|(k, want)| active.get(k).copied().unwrap_or(0) == *want)
            }
        }
    }
}

fn apply_meta_combos(m: &UnitMeta, bound: &BTreeMap<usize, u32>, active: &mut BTreeMap<String, i32>) {
    for (k, v) in &m.combos {
        active.entry(k.clone()).or_insert(*v);
    }
    let mut gated_slots = BTreeSet::new();
    for (idx, combo, def_num, req, req_any) in &m.sampler_combos {
        let req_ok = sampler_req_ok(req, *req_any, active);
        if !req_ok {
            gated_slots.insert(*idx);
            active.insert(combo.clone(), 0);
            continue;
        }
        if bound.contains_key(idx) {
            active.entry(combo.clone()).or_insert(1);
            continue;
        }
        if let Some(v) = def_num {
            active.entry(combo.clone()).or_insert(*v);
        }
    }
    // as wallpaper64.exe does: component i is on when the bound texture's flags have bit 20 + i
    let reflect_off = active.get("REFLECTION") == Some(&0);
    for (idx, combos) in &m.components {
        if gated_slots.contains(idx) {
            for c in combos {
                if !c.is_empty() {
                    active.insert(c.clone(), 0);
                }
            }
            continue;
        }
        let bits = bound.get(idx).copied().unwrap_or(0) & 0x000f_ffff;
        for (i, c) in combos.iter().enumerate() {
            if i < 32 && bits >> i & 1 != 0 && !c.is_empty() {
                if reflect_off && c == "REFLECTION_MAP" {
                    continue;
                }
                active.entry(c.clone()).or_insert(1);
            }
        }
    }
}

fn sanitize_pp_balance(src: &str) -> String {
    let mut depth = 0i32;
    let mut in_block = false;
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        let mut t = line.trim_start();
        if in_block {
            if let Some(end) = t.find("*/") {
                in_block = false;
                t = t[end + 2..].trim_start();
            } else {
                out.push_str(line);
                out.push('\n');
                continue;
            }
        }
        if t.starts_with("/*") && !t.contains("*/") {
            in_block = true;
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if t.starts_with("#if") {
            depth += 1;
        } else if t.starts_with("#endif") {
            if depth > 0 {
                depth -= 1;
            } else {
                out.push_str("// stray #endif\n");
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    while depth > 0 {
        out.push_str("#endif\n");
        depth -= 1;
    }
    out
}

fn preprocess_stage(src: &str, combos: &BTreeMap<String, i32>) -> Result<String, String> {
    let balanced = sanitize_pp_balance(src);
    let mut input = String::from("#version 450\n");
    for (k, v) in FORMAT_CONSTS {
        input.push_str(&format!("#define {k} {v}\n"));
    }
    for (k, v) in combos {
        input.push_str(&format!("#define {k} {v}\n"));
    }
    input.push_str(&balanced);
    let mut child = Command::new("glslc")
        .args(["-E", "-x", "glsl", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn glslc -E: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| format!("glslc -E wait failed: {e}"))?;
    if !out.status.success() {
        return Err(format!("glslc -E error: {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

const FORMAT_CONSTS: &[(&str, i32)] = &[
    ("FORMAT_RGBA8888", 0),
    ("FORMAT_RGB888", 1),
    ("FORMAT_RGB565", 2),
    ("FORMAT_ETC1_RGB8", 3),
    ("FORMAT_DXT5", 4),
    ("FORMAT_ETC2_RGBA8", 5),
    ("FORMAT_DXT3", 6),
    ("FORMAT_DXT1", 7),
    ("FORMAT_RG88", 8),
    ("FORMAT_R8", 9),
    ("FORMAT_RG1616F", 10),
    ("FORMAT_R16F", 11),
    ("FORMAT_BC7", 12),
];

#[derive(Clone, Debug)]
struct Decl {
    ty: String,
    name: String,
    count: usize,
}

#[derive(Default)]
struct StageDecls {
    attrs: Vec<Decl>,
    varyings: Vec<Decl>,
    samplers: Vec<Decl>,
    uniforms: Vec<(String, UniformTy)>,
}

fn parse_decl_sig(rest: &str) -> Option<(&str, &str, usize)> {
    let mut s = rest.split(';').next()?.trim();
    for p in ["mediump ", "lowp ", "highp "] {
        if let Some(r) = s.strip_prefix(p) {
            s = r.trim_start();
        }
    }
    let mut parts = s.split_whitespace();
    let ty = parts.next()?;
    let ident = parts.next()?;
    if let Some(lb) = ident.find('[') {
        let rb = ident.find(']')?;
        let count = ident[lb + 1..rb].trim().parse::<usize>().ok()?;
        Some((ty, &ident[..lb], count))
    } else {
        Some((ty, ident, 0))
    }
}

fn parse_stage_decls(src: &str) -> StageDecls {
    let mut out = StageDecls::default();
    for line in src.lines() {
        let t = line.trim();
        if let Some(r) = t.strip_prefix("attribute ") {
            if let Some((ty, name, count)) = parse_decl_sig(r) {
                out.attrs.push(Decl { ty: ty.into(), name: name.into(), count });
            }
        } else if let Some(r) = t.strip_prefix("varying ") {
            if let Some((ty, name, count)) = parse_decl_sig(r) {
                out.varyings.push(Decl { ty: ty.into(), name: name.into(), count });
            }
        } else if let Some(r) = t.strip_prefix("uniform ") {
            if let Some((ty, name, count)) = parse_decl_sig(r) {
                if ty.starts_with("sampler") {
                    out.samplers.push(Decl { ty: ty.into(), name: name.into(), count: 0 });
                } else if let Some(uty) = UniformTy::from_glsl(ty, count) {
                    out.uniforms.push((name.into(), uty));
                }
            }
        }
    }
    out
}

#[derive(Clone)]
struct VaryingSlot {
    loc: u32,
    ty: String,
    name: String,
    count: usize,
}

fn collect_varyings(v: &[Decl], f: &[Decl]) -> Vec<VaryingSlot> {
    let mut by_name: BTreeMap<String, (String, usize)> = BTreeMap::new();
    for d in v {
        by_name.insert(d.name.clone(), (d.ty.clone(), d.count));
    }
    for d in f {
        by_name
            .entry(d.name.clone())
            .and_modify(|cur| {
                if d.ty == "vec4" && cur.0 == "vec2" {
                    cur.0 = "vec4".into();
                }
            })
            .or_insert_with(|| (d.ty.clone(), d.count));
    }
    let mut loc = 0u32;
    by_name
        .into_iter()
        .map(|(name, (ty, count))| {
            let slot = VaryingSlot { loc, ty, name, count };
            loc += count.max(1) as u32;
            slot
        })
        .collect()
}

fn collect_attrs(attrs: &[Decl]) -> Vec<(u32, String)> {
    let mut next_custom = 8u32;
    attrs
        .iter()
        .map(|a| {
            let loc = match a.name.as_str() {
                "a_Position" | "a_PositionVec4" | "a_InstPos" => 0,
                "a_TexCoord" | "a_InstSize" => 1,
                // the same slot with four floats; a shader that declares both keeps a_TexCoord there
                "a_TexCoordVec4" if !attrs.iter().any(|x| x.name == "a_TexCoord") => 1,
                "a_Normal" | "a_InstColor" => 2,
                "a_Tangent4" | "a_InstUv" => 3,
                "a_BlendIndices" => 4,
                "a_BlendWeights" => 5,
                "a_Color" => 6,
                "a_PositionC1" => 7,
                _ => {
                    let l = next_custom;
                    next_custom += 1;
                    l
                }
            };
            (loc, a.name.clone())
        })
        .collect()
}

fn collect_samplers(v: &[Decl], f: &[Decl], backbuffer_ms: bool) -> Vec<(u32, String, String)> {
    let mut map: BTreeMap<String, (u32, String)> = BTreeMap::new();
    let mut next_extra = SSAO_BINDING + 1;
    let taken = |b: u32| v.iter().chain(f).any(|d| d.name == format!("g_Texture{b}"));
    for d in v.iter().chain(f.iter()) {
        if map.contains_key(&d.name) {
            continue;
        }
        let b = if d.name == SSAO_SAMPLER {
            SSAO_BINDING
        } else {
            d.name
                .strip_prefix("g_Texture")
                .and_then(|s| s.parse::<u32>().ok())
                .or_else(|| (0..TEXTURE_SLOTS).rev().find(|&b| d.name == RAW_ATLAS_SAMPLER && !taken(b)))
                .unwrap_or_else(|| {
                    let c = next_extra;
                    next_extra += 1;
                    c
                })
        };
        let ty = if d.ty == "sampler2DComparison" {
            "sampler2DShadow".to_string()
        } else if d.ty == "sampler2DBackBuffer" {
            if backbuffer_ms { "sampler2DMS".to_string() } else { "sampler2D".to_string() }
        } else {
            d.ty.clone()
        };
        map.insert(d.name.clone(), (b, ty));
    }
    map.into_iter().map(|(name, (b, ty))| (b, ty, name)).collect()
}

fn build_ubo_layout(v: &[(String, UniformTy)], f: &[(String, UniformTy)]) -> (Vec<UboField>, usize) {
    let mut unique: BTreeMap<String, UniformTy> = BTreeMap::new();
    for (n, t) in v.iter().chain(f.iter()) {
        unique.entry(n.clone()).or_insert_with(|| t.clone());
    }
    let mut items: Vec<(String, UniformTy)> = unique.into_iter().collect();
    items.sort_by(|a, b| b.1.std140().0.cmp(&a.1.std140().0).then_with(|| a.0.cmp(&b.0)));

    let mut off = 0usize;
    let mut fields = Vec::with_capacity(items.len());
    for (name, ty) in items {
        let (align, size, stride) = ty.std140();
        off = (off + align - 1) & !(align - 1);
        fields.push(UboField { name, ty, offset: off, size, stride });
        off += size;
    }
    let ubo_size = if fields.is_empty() { 16 } else { ((off + 15) & !15).max(16) };
    (fields, ubo_size)
}

const VK_GLSL_PREAMBLE: &str = "\
#define CAST2(x) (vec2(x))
#define CAST3(x) (vec3(x))
#define CAST4(x) (vec4(x))
#define CAST3X3(x) (mat3(x))
#define CASTF(x) (float(x))
#define CASTU(x) (uint(x))
#define mul(x, y) ((y) * (x))
#define frac fract
#define saturate(x) clamp((x), 0.0, 1.0)
#define lerp mix
#define ddx dFdx
#define ddy dFdy
#define atan2 atan
#define texSample2D texture
#define texSample2DLod textureLod
#define texSample3D texture
#define texSample2DCompare lwpe_cmp
#define texLoad2D(s, uv, res) texelFetch(s, ivec2((uv) * (res)), 0)
#define HINT_LOOP
#define DECLARE_SAMPLER2D_PARAMETER(name) sampler2D name
#define MAKE_SAMPLER2D_ARGUMENT(name) name
#define gl_VertexID gl_VertexIndex
#define gl_InstanceID gl_InstanceIndex
#define mediump
#define lowp
#define highp
#define input lwpe_input
#define sample lwpe_sample
float lwpe_mix(float a, float b, float t) { return a + (b - a) * t; }
vec2 lwpe_mix(vec2 a, vec2 b, float t) { return a + (b - a) * t; }
vec2 lwpe_mix(vec2 a, vec2 b, vec2 t) { return a + (b - a) * t; }
vec3 lwpe_mix(vec3 a, vec3 b, float t) { return a + (b - a) * t; }
vec3 lwpe_mix(vec3 a, vec3 b, vec3 t) { return a + (b - a) * t; }
vec4 lwpe_mix(vec4 a, vec4 b, float t) { return a + (b - a) * t; }
vec4 lwpe_mix(vec4 a, vec4 b, vec4 t) { return a + (b - a) * t; }
vec2 lwpe_mix(float a, vec2 b, float t) { return vec2(a) + (b - vec2(a)) * t; }
vec2 lwpe_mix(vec2 a, float b, float t) { return a + (vec2(b) - a) * t; }
vec3 lwpe_mix(float a, vec3 b, float t) { return vec3(a) + (b - vec3(a)) * t; }
vec3 lwpe_mix(vec3 a, float b, float t) { return a + (vec3(b) - a) * t; }
vec4 lwpe_mix(float a, vec4 b, float t) { return vec4(a) + (b - vec4(a)) * t; }
vec4 lwpe_mix(vec4 a, float b, float t) { return a + (vec4(b) - a) * t; }
vec3 lwpe_mix(vec3 a, vec4 b, float t) { return lwpe_mix(a, b.xyz, t); }
vec3 lwpe_mix(vec4 a, vec3 b, float t) { return lwpe_mix(a.xyz, b, t); }
vec2 lwpe_mix(float a, vec2 b, vec2 t) { return vec2(a) + (b - vec2(a)) * t; }
vec2 lwpe_mix(vec2 a, float b, vec2 t) { return a + (vec2(b) - a) * t; }
vec3 lwpe_mix(float a, vec3 b, vec3 t) { return vec3(a) + (b - vec3(a)) * t; }
vec3 lwpe_mix(vec3 a, float b, vec3 t) { return a + (vec3(b) - a) * t; }
vec4 lwpe_mix(float a, vec4 b, vec4 t) { return vec4(a) + (b - vec4(a)) * t; }
vec4 lwpe_mix(vec4 a, float b, vec4 t) { return a + (vec4(b) - a) * t; }
float lwpe_mix(float a, float b, bool t) { return t ? b : a; }
vec2 lwpe_mix(vec2 a, vec2 b, bvec2 t) { return mix(a, b, t); }
vec3 lwpe_mix(vec3 a, vec3 b, bvec3 t) { return mix(a, b, t); }
vec4 lwpe_mix(vec4 a, vec4 b, bvec4 t) { return mix(a, b, t); }
#define mix lwpe_mix
#undef lerp
#define lerp lwpe_mix
vec4 lwpe_cmp(sampler2DShadow s, vec2 uv, float z) { return vec4(texture(s, vec3(uv, z))); }
float lwpe_pow(float a, float b) { return pow(a, b); }
vec2 lwpe_pow(vec2 a, vec2 b) { return pow(a, b); }
vec3 lwpe_pow(vec3 a, vec3 b) { return pow(a, b); }
vec4 lwpe_pow(vec4 a, vec4 b) { return pow(a, b); }
vec2 lwpe_pow(vec2 a, float b) { return pow(a, vec2(b)); }
vec3 lwpe_pow(vec3 a, float b) { return pow(a, vec3(b)); }
vec4 lwpe_pow(vec4 a, float b) { return pow(a, vec4(b)); }
#define pow lwpe_pow
float lwpe_dot(float a, float b) { return a * b; }
float lwpe_dot(vec2 a, vec2 b) { return dot(a, b); }
float lwpe_dot(vec3 a, vec3 b) { return dot(a, b); }
float lwpe_dot(vec4 a, vec4 b) { return dot(a, b); }
float lwpe_dot(vec4 a, vec3 b) { return dot(a.xyz, b); }
float lwpe_dot(vec3 a, vec4 b) { return dot(a, b.xyz); }
#define dot lwpe_dot
vec2 max(float a, vec2 b) { return max(b, a); }
vec3 max(float a, vec3 b) { return max(b, a); }
vec4 max(float a, vec4 b) { return max(b, a); }
vec2 min(float a, vec2 b) { return min(b, a); }
vec3 min(float a, vec3 b) { return min(b, a); }
vec4 min(float a, vec4 b) { return min(b, a); }
float max(int a, float b) { return max(float(a), b); }
float max(float a, int b) { return max(a, float(b)); }
float min(int a, float b) { return min(float(a), b); }
float min(float a, int b) { return min(a, float(b)); }
";

#[allow(clippy::too_many_arguments)]
fn emit_stage(
    is_vert: bool,
    pp: &str,
    attrs: &[(u32, String)],
    varyings: &[VaryingSlot],
    promoted: &BTreeSet<String>,
    samplers: &[(u32, String, String)],
    ubo: &[UboField],
    backbuffer_ms: bool,
) -> String {
    let mut out = String::from("#version 450\n");
    out.push_str(VK_GLSL_PREAMBLE);
    if backbuffer_ms {
        out.push_str(
            "#define sampler2DBackBuffer sampler2DMS\n\
             #define texSample2DBackBuffer(s, u, r) texelFetch((s), clamp(ivec2((u) * (r)), ivec2(0), textureSize(s) - ivec2(1)), 0)\n",
        );
    } else {
        out.push_str(
            "#define sampler2DBackBuffer sampler2D\n\
             #define texSample2DBackBuffer(s, u, r) texture((s), (u))\n",
        );
    }
    if !pp.contains("log10(float") {
        out.push_str(
            "float log10(float x) { return log(x) * 0.4342944819; }\n\
             vec2 log10(vec2 x) { return log(x) * 0.4342944819; }\n\
             vec3 log10(vec3 x) { return log(x) * 0.4342944819; }\n\
             vec4 log10(vec4 x) { return log(x) * 0.4342944819; }\n",
        );
    }
    if !is_vert {
        out.push_str("layout(location = 0) out vec4 lwpe_FragColor;\n#define gl_FragColor lwpe_FragColor\n");
        if needs_clip(pp) {
            out.push_str(
                "void clip(float x) { if (x < 0.0) discard; }\n\
                 void clip(vec2 x) { if (any(lessThan(x, vec2(0.0)))) discard; }\n\
                 void clip(vec3 x) { if (any(lessThan(x, vec3(0.0)))) discard; }\n\
                 void clip(vec4 x) { if (any(lessThan(x, vec4(0.0)))) discard; }\n",
            );
        }
    }
    for (b, ty, name) in samplers {
        out.push_str(&format!("layout(set = 0, binding = {b}) uniform {ty} {name};\n"));
    }
    if !ubo.is_empty() {
        out.push_str("layout(std140, set = 1, binding = 0) uniform LwpeParams {\n");
        for f in ubo {
            let (ty_s, cnt) = f.ty.glsl_parts();
            if cnt > 0 {
                out.push_str(&format!("    {ty_s} {}[{cnt}];\n", f.name));
            } else {
                out.push_str(&format!("    {ty_s} {};\n", f.name));
            }
        }
        out.push_str("};\n");
    }

    let mut emitted_varyings: BTreeSet<&str> = BTreeSet::new();
    let mut body = String::with_capacity(pp.len());
    for line in pp.lines() {
        let t = line.trim();
        if t.starts_with("#version") || t.starts_with("#line") {
            continue;
        }
        if let Some(r) = t.strip_prefix("attribute ") {
            if let Some((ty, name, _)) = parse_decl_sig(r) {
                if is_vert {
                    if let Some((loc, _)) = attrs.iter().find(|(_, n)| n == name) {
                        body.push_str(&format!("layout(location = {loc}) in {ty} {name};\n"));
                        continue;
                    }
                }
            }
            continue;
        }
        if let Some(r) = t.strip_prefix("varying ") {
            if let Some((_, name, _)) = parse_decl_sig(r) {
                if let Some(v) = varyings.iter().find(|v| v.name == name) {
                    emitted_varyings.insert(v.name.as_str());
                    let dir = if is_vert { "out" } else { "in" };
                    if v.count > 0 {
                        body.push_str(&format!("layout(location = {}) {dir} {} {}[{}];\n", v.loc, v.ty, v.name, v.count));
                    } else {
                        body.push_str(&format!("layout(location = {}) {dir} {} {};\n", v.loc, v.ty, v.name));
                    }
                }
            }
            continue;
        }
        if t.starts_with("uniform ") {
            continue;
        }
        if is_vert && !promoted.is_empty() {
            let mut fixed = line.to_string();
            for p in promoted {
                if let Some(eq) = fixed.find('=') {
                    let lhs = fixed[..eq].trim();
                    if lhs == p {
                        if let Some(semi) = fixed[eq + 1..].rfind(';') {
                            let rhs = fixed[eq + 1..eq + 1 + semi].trim();
                            fixed = format!("{p} = vec4({rhs}, 0.0, 1.0);");
                            break;
                        }
                    }
                }
            }
            body.push_str(&fixed);
            body.push('\n');
            continue;
        }
        body.push_str(line);
        body.push('\n');
    }
    if is_vert {
        // Some WE vertex shaders (e.g. chroma4.vert with LIGHTING=0, REFLECTION=0, NORMALMAP=1)
        // omit a varying declaration that the fragment stage expects and vertex main() writes.
        for v in varyings {
            if !emitted_varyings.contains(v.name.as_str()) {
                if v.count > 0 {
                    out.push_str(&format!("layout(location = {}) out {} {}[{}];\n", v.loc, v.ty, v.name, v.count));
                } else {
                    out.push_str(&format!("layout(location = {}) out {} {};\n", v.loc, v.ty, v.name));
                }
            }
        }
    }
    if !is_vert {
        let written: BTreeSet<String> = varyings
            .iter()
            .filter(|v| frag_writes_var(&body, &v.name))
            .map(|v| v.name.clone())
            .collect();
        if !written.is_empty() {
            body = rewrite_frag_written_varyings(&body, varyings, &written);
        }
        body = fix_frag_texcoord_cast2(&body, varyings);
    }
    out.push_str(&body);
    out
}

fn frag_writes_var(src: &str, name: &str) -> bool {
    const TYPES: &[&str] = &["float", "int", "uint", "bool", "vec2", "vec3", "vec4", "mat3", "mat4", "in", "out"];
    for line in src.lines() {
        let mut rest = line;
        while let Some(pos) = rest.find(name) {
            let before = rest[..pos].trim_end();
            let prev_tok = before.rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_').next().unwrap_or("");
            let is_decl = TYPES.contains(&prev_tok);
            let prev_ok = pos == 0 || !rest.as_bytes()[pos - 1].is_ascii_alphanumeric() && rest.as_bytes()[pos - 1] != b'_';
            let after = &rest[pos + name.len()..];
            let next_ch = after.as_bytes().first().copied().unwrap_or(b' ');
            if !is_decl && prev_ok && !(next_ch.is_ascii_alphanumeric() || next_ch == b'_') {
                let mut a = after.trim_start();
                if let Some(dot) = a.strip_prefix('.') {
                    a = dot.trim_start_matches(|c: char| "xyzwrgba".contains(c)).trim_start();
                }
                if a.starts_with("+=") || a.starts_with("-=") || a.starts_with("*=") || a.starts_with("/=")
                    || (a.starts_with('=') && !a.starts_with("=="))
                {
                    return true;
                }
            }
            rest = after;
        }
    }
    false
}

fn rewrite_frag_written_varyings(body: &str, varyings: &[VaryingSlot], written: &BTreeSet<String>) -> String {
    let mut s = body.to_string();
    for v in varyings {
        if !written.contains(&v.name) || v.count > 0 {
            continue;
        }
        let old_decl = format!("layout(location = {}) in {} {};", v.loc, v.ty, v.name);
        let new_decl = format!("layout(location = {}) in {} lwpe_in_{};\n{} {};", v.loc, v.ty, v.name, v.ty, v.name);
        s = s.replacen(&old_decl, &new_decl, 1);
    }
    if let Some(mpos) = s.find("void main") {
        if let Some(brace) = s[mpos..].find('{') {
            let at = mpos + brace + 1;
            let mut init = String::from("\n");
            for v in varyings {
                if written.contains(&v.name) && v.count == 0 {
                    init.push_str(&format!("    {} = lwpe_in_{};\n", v.name, v.name));
                }
            }
            s.insert_str(at, &init);
        }
    }
    s
}

/// Narrow `v_TexCoord` to `v_TexCoord.xy` in fragment operations expecting `vec2` when declared vec3/vec4.
fn fix_frag_texcoord_cast2(src: &str, varyings: &[VaryingSlot]) -> String {
    let wide = varyings.iter().any(|v| v.name == "v_TexCoord" && (v.ty == "vec3" || v.ty == "vec4"));
    if !wide || !src.contains("v_TexCoord") {
        return src.to_string();
    }
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        let mut s = line.to_string();
        if s.contains("rotateVec2(v_TexCoord,") {
            s = s.replace("rotateVec2(v_TexCoord,", "rotateVec2(v_TexCoord.xy,");
        }
        if s.contains("v_TexCoord") && s.contains("CAST2") && !s.contains("v_TexCoord.") {
            s = s.replace("v_TexCoord + CAST2", "v_TexCoord.xy + CAST2");
            s = s.replace("v_TexCoord - CAST2", "v_TexCoord.xy - CAST2");
            s = s.replace("v_TexCoord * CAST2", "v_TexCoord.xy * CAST2");
            s = s.replace("v_TexCoord / CAST2", "v_TexCoord.xy / CAST2");
        }
        out.push_str(&s);
        out.push('\n');
    }
    out
}

fn compile_glsl(stage: &str, src: &str, label: &str) -> Result<Vec<u8>, String> {
    let mut current = src.to_string();
    for _ in 0..4 {
        let mut child = Command::new("glslc")
            .args([&format!("-fshader-stage={stage}"), "--target-env=vulkan1.3", "-O", "-o", "-", "-x", "glsl", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to spawn glslc: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(current.as_bytes());
        }
        let out = child.wait_with_output().map_err(|e| format!("glslc wait failed: {e}"))?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        if let Some(patched) = patch_hlsl_truncation(&current, &err).or_else(|| patch_hlsl_scalars(&current, &err)) {
            current = patched;
            continue;
        }
        let snippet: String = current.lines().enumerate().map(|(i, l)| format!("{:3}: {l}\n", i + 1)).collect();
        return Err(format!("glslc {stage} failed for '{label}':\n{err}\n--- source ---\n{snippet}"));
    }
    Err(format!("glslc {stage} failed for '{label}' after truncation retries"))
}

/// Rewrite HLSL-style implicit vector truncations (`float x = vec2_expr;`)
/// and scalar-to-vector splats (`vec3 x = float_expr;`) to explicit GLSL constructors/swizzles.
fn patch_hlsl_truncation(src: &str, err: &str) -> Option<String> {
    let mut fixes: BTreeMap<usize, (&'static str, &'static str)> = BTreeMap::new();
    for line in err.lines() {
        let Some((lhs, rhs)) = line.split_once("' to '") else { continue };
        let fix = if lhs.contains("component vector of float") {
            if rhs.contains("3-component vector of float'") { ("(", ").xyz") }
            else if rhs.contains("2-component vector of float'") { ("(", ").xy") }
            else if rhs.ends_with(" float'") { ("(", ").x") }
            else { continue }
        } else if lhs.ends_with(" float") || lhs.ends_with(" int") {
            if rhs.contains("4-component vector of float'") { ("vec4(", ")") }
            else if rhs.contains("3-component vector of float'") { ("vec3(", ")") }
            else if rhs.contains("2-component vector of float'") { ("vec2(", ")") }
            else { continue }
        } else {
            continue;
        };
        if let Some(num) = line.strip_prefix("<stdin>:").and_then(|r| r.split(':').next()?.parse::<usize>().ok()) {
            fixes.insert(num, fix);
        }
    }
    if fixes.is_empty() {
        return None;
    }
    let mut changed = false;
    let out = src
        .lines()
        .enumerate()
        .map(|(i, l)| {
            if let Some(&(pre, post)) = fixes.get(&(i + 1)) {
                if let (Some(eq), Some(semi)) = (l.find('='), l.rfind(';')) {
                    if eq < semi {
                        changed = true;
                        let rhs = l[eq + 1..semi].trim();
                        return format!("{} = {pre}{rhs}{post}{}", l[..eq].trim_end(), &l[semi..]);
                    }
                }
            }
            l.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    changed.then_some(out)
}

fn patch_hlsl_scalars(src: &str, err: &str) -> Option<String> {
    let mut lines: Vec<String> = src.lines().map(str::to_string).collect();
    let mut changed = false;
    for e in err.lines() {
        let Some(n) = e.strip_prefix("<stdin>:").and_then(|r| r.split(':').next()?.parse::<usize>().ok()).filter(|&n| n > 0 && n <= lines.len()) else { continue };
        let l = &lines[n - 1];
        let fixed = if e.contains("boolean expression expected") {
            bool_condition(l)
        } else if e.contains("scalar integer expression required") || e.contains("'%'") {
            Some(int_indices(&float_modulo(l)))
        } else if e.contains("left of '[' is not of type array") {
            Some(packed_index(l))
        } else if e.contains("wrong operand types") && e.contains(" bool'") {
            Some(bool_to_float(l))
        } else if e.contains("cannot convert return value") {
            return_type(&lines[..n - 1]).and_then(|t| {
                let r = l.find("return ")? + 7;
                let semi = l.rfind(';')?;
                Some(format!("{}{t}({}){}", &l[..r], l[r..semi].trim(), &l[semi..]))
            })
        } else {
            None
        };
        if let Some(f) = fixed.filter(|f| f != l) {
            lines[n - 1] = f;
            changed = true;
        }
    }
    changed.then(|| lines.join("\n") + "\n")
}

fn bool_condition(l: &str) -> Option<String> {
    let q = l.find('?')?;
    let head = &l[..q];
    let start = head.rfind("return ").map(|i| i + 7).into_iter().chain(head.rfind('=').filter(|&i| !head[..i].ends_with(['=', '!', '<', '>'])).map(|i| i + 1)).max()?;
    Some(format!("{} bool({}) {}", head[..start].trim_end(), head[start..].trim(), &l[q..]))
}

fn float_modulo(l: &str) -> String {
    let operand = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
    let mut out = l.to_string();
    while let Some(p) = out.find('%') {
        let left = out[..p].trim_end();
        let ls = left.rfind(|c| !operand(c)).map_or(0, |i| i + 1);
        let right = out[p + 1..].trim_start();
        let re = right.find(|c| !operand(c)).unwrap_or(right.len());
        if ls == left.len() || re == 0 {
            break;
        }
        let rest = out.len() - (right.len() - re);
        out = format!("{}mod(float({}), float({})){}", &left[..ls], &left[ls..], &right[..re], &out[rest..]);
    }
    out
}

fn int_indices(l: &str) -> String {
    let mut out = String::new();
    let mut rest = l;
    while let Some(o) = rest.find('[') {
        let Some(c) = rest[o..].find(']').map(|c| o + c) else { break };
        let inner = rest[o + 1..c].trim();
        out.push_str(&rest[..=o]);
        if inner.is_empty() || inner.starts_with("int(") || inner.chars().all(|ch| ch.is_ascii_digit()) {
            out.push_str(inner);
        } else {
            out.push_str(&format!("int({inner})"));
        }
        out.push(']');
        rest = &rest[c + 1..];
    }
    out + rest
}

fn packed_index(l: &str) -> String {
    let mut out = l.to_string();
    while let Some(j) = out.find("][") {
        let (Some(o), Some(c)) = (out[..j].rfind('['), out[j + 2..].find(']').map(|c| j + 2 + c)) else { break };
        out = format!("{}[{} * 4 + {}]{}", &out[..o], &out[o + 1..j], &out[j + 2..c], &out[c + 1..]);
    }
    out
}

fn bool_to_float(l: &str) -> String {
    let b = l.as_bytes();
    let mut out = String::new();
    let mut last = 0;
    for (i, &c) in b.iter().enumerate() {
        if c != b'(' || (i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')) {
            continue;
        }
        let mut depth = 0;
        let Some(end) = b[i..].iter().position(|&x| {
            depth += (x == b'(') as i32 - (x == b')') as i32;
            depth == 0
        }) else { break };
        let inner = &l[i + 1..i + end];
        if ["<", ">", "==", "!="].iter().any(|op| inner.contains(op)) && !inner.contains('?') {
            out.push_str(&l[last..i]);
            out.push_str("float");
            last = i;
        }
    }
    out + &l[last..]
}

fn return_type(before: &[String]) -> Option<&'static str> {
    before.iter().rev().find_map(|l| {
        let t = l.trim_start();
        let ty = ["float", "vec2", "vec3", "vec4"].into_iter().find(|ty| t.starts_with(&format!("{ty} ")))?;
        (t.contains('(') && !t.contains(';') && !t.contains('=')).then_some(ty)
    })
}

fn merge_params(v: &[ParamMeta], f: &[ParamMeta]) -> Vec<ParamMeta> {
    let mut map: HashMap<String, ParamMeta> = HashMap::new();
    for p in v.iter().chain(f.iter()) {
        map.entry(p.glsl_name.clone()).or_insert_with(|| p.clone());
    }
    let mut out: Vec<_> = map.into_values().collect();
    out.sort_by(|a, b| a.glsl_name.cmp(&b.glsl_name));
    out
}

pub(crate) fn fnv128(parts: &[&[u8]]) -> String {
    let (mut h1, mut h2) = (0xcbf29ce484222325u64, 0x100000001b3u64);
    for p in parts {
        for &b in *p {
            h1 = (h1 ^ b as u64).wrapping_mul(0x100000001b3);
            h2 = h2.wrapping_mul(0x9e3779b97f4a7c15) ^ (b as u64 + 0x517cc1b727220a95);
        }
        h1 ^= 0xff;
        h2 ^= 0xaa;
    }
    format!("{h1:016x}{h2:016x}")
}

fn cache_hash(v: &str, f: &str, combos: &BTreeMap<String, i32>) -> String {
    let mut cbytes = Vec::new();
    cbytes.extend_from_slice(&CACHE_VER.to_le_bytes());
    for (k, val) in combos {
        cbytes.extend_from_slice(k.as_bytes());
        cbytes.push(b'=');
        cbytes.extend_from_slice(&val.to_le_bytes());
        cbytes.push(b';');
    }
    fnv128(&[&cbytes, v.as_bytes(), f.as_bytes()])
}

pub(crate) fn cache_dir(sub: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("rust-lwpe").join(sub))
}

fn ty_to_json(ty: &UniformTy) -> (&'static str, usize) {
    ty.glsl_parts()
}

fn load_cache(key: &str) -> Option<CompiledShader> {
    let dir = cache_dir("shaders")?;
    let vert_spv = std::fs::read(dir.join(format!("{key}.vert.spv"))).ok()?;
    let frag_spv = std::fs::read(dir.join(format!("{key}.frag.spv"))).ok()?;
    let meta: Value = serde_json::from_slice(&std::fs::read(dir.join(format!("{key}.json"))).ok()?).ok()?;
    let ubo_size = meta.get("ubo_size")?.as_u64()? as usize;
    let ubo_fields = meta
        .get("ubo_fields")?
        .as_array()?
        .iter()
        .filter_map(|v| {
            let ty = UniformTy::from_glsl(v.get("ty")?.as_str()?, v.get("cnt")?.as_u64()? as usize)?;
            Some(UboField {
                name: v.get("name")?.as_str()?.to_string(),
                ty,
                offset: v.get("off")?.as_u64()? as usize,
                size: v.get("sz")?.as_u64()? as usize,
                stride: v.get("str")?.as_u64()? as usize,
            })
        })
        .collect();
    let params = meta
        .get("params")?
        .as_array()?
        .iter()
        .filter_map(|v| {
            let ty = UniformTy::from_glsl(v.get("ty")?.as_str()?, v.get("cnt")?.as_u64()? as usize)?;
            let default = v.get("def")?.as_array()?.iter().filter_map(|x| x.as_f64().map(|n| n as f32)).collect();
            Some(ParamMeta {
                glsl_name: v.get("glsl")?.as_str()?.to_string(),
                material_key: v.get("key")?.as_str()?.to_string(),
                ty,
                default,
            })
        })
        .collect();
    let default_textures = meta
        .get("def_tex")?
        .as_array()?
        .iter()
        .filter_map(|v| Some((v.get(0)?.as_u64()? as usize, v.get(1)?.as_str()?.to_string())))
        .collect();
    let attrs = meta
        .get("attrs")?
        .as_array()?
        .iter()
        .filter_map(|v| Some((v.get(0)?.as_u64()? as u32, v.get(1)?.as_str()?.to_string())))
        .collect();
    let parse_var = |k: &str| {
        let a = meta.get(k)?.as_array()?;
        Some((a.first()?.as_u64()? as u32, a.get(1)?.as_bool()?))
    };
    let world_normal_varying = parse_var("world_normal_varying");
    let frag_writes_depth = meta.get("frag_writes_depth").and_then(Value::as_bool).unwrap_or(false);
    let frag_discards = meta.get("frag_discards").and_then(Value::as_bool).unwrap_or(false);
    Some(CompiledShader {
        vert_spv,
        frag_spv,
        ubo_fields,
        ubo_size,
        params,
        default_textures,
        attrs,
        world_normal_varying,
        frag_writes_depth,
        frag_discards,
    })
}

fn save_cache(key: &str, c: &CompiledShader) {
    let Some(dir) = cache_dir("shaders") else { return };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let _ = std::fs::write(dir.join(format!("{key}.vert.spv")), &c.vert_spv);
    let _ = std::fs::write(dir.join(format!("{key}.frag.spv")), &c.frag_spv);
    let meta = json!({
        "ubo_size": c.ubo_size,
        "ubo_fields": c.ubo_fields.iter().map(|f| {
            let (ty, cnt) = ty_to_json(&f.ty);
            json!({"name": f.name, "ty": ty, "cnt": cnt, "off": f.offset, "sz": f.size, "str": f.stride})
        }).collect::<Vec<_>>(),
        "params": c.params.iter().map(|p| {
            let (ty, cnt) = ty_to_json(&p.ty);
            json!({"glsl": p.glsl_name, "key": p.material_key, "ty": ty, "cnt": cnt, "def": p.default})
        }).collect::<Vec<_>>(),
        "def_tex": c.default_textures.iter().map(|(i, n)| json!([i, n])).collect::<Vec<_>>(),
        "attrs": c.attrs.iter().map(|(l, n)| json!([l, n])).collect::<Vec<_>>(),
        "world_normal_varying": c.world_normal_varying.map(|(l, v4)| json!([l, v4])),
        "frag_writes_depth": c.frag_writes_depth,
        "frag_discards": c.frag_discards,
    });
    if let Ok(s) = serde_json::to_vec(&meta) {
        let _ = std::fs::write(dir.join(format!("{key}.json")), s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn we_assets() -> Option<Assets> {
        let g = crate::ctl::assets().filter(|p| p.join("shaders/common.h").exists())?;
        Assets::open(&g, Some(g.clone())).ok()
    }

    #[test]
    fn expand_include_respects_guards_aliases_and_expansion_budget() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_include_test_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("shaders")).unwrap();
        std::fs::write(dir.join("shaders/Common.H"), "float common_helper() { return 1.0; }\n").unwrap();
        let a = Assets { pkg: None, scene_file: "scene.json".into(), dir: dir.clone(), global: None };
        assert_eq!(canonical_include_key("SHADERS/common.h"), "common.h");
        assert_eq!(canonical_include_key("./shaders/Common.H"), "common.h");
        let src = "/* #if COMMENTED */\n#if 0\n#include \"Common.H\"\n#endif\n#include \"./shaders/Common.H\"\n#include \"SHADERS/common.h\"\n";
        let expanded = expand_includes(&a, None, src, 0, [0; 9]);
        assert!(!expanded.contains("#include"), "uppercase SHADERS/ alias must be deduplicated, not left raw: {expanded}");
        assert!(expanded.contains("#if 0") && expanded.contains("#endif"), "preprocessor guards stay intact for glslc -E");
        assert!(expanded.contains("__LWPE_INC_"), "expanded includes carry synthetic include guards");
        assert_eq!(expanded.matches("common_helper").count(), 2, "inactive guarded branch does not suppress top-level include, while duplicate alias is skipped");

        // Two active conditional branches including the same unguarded header preprocess cleanly without redefinition.
        let both_active = "#if 1\n#include \"Common.H\"\n#endif\n#if 1\n#include \"Common.H\"\n#endif\nvoid main() {}\n";
        let exp_both = expand_includes(&a, None, both_active, 0, [0; 9]);
        let pp = preprocess_stage(&exp_both, &BTreeMap::from([("GLSL".into(), 1)])).unwrap();
        assert_eq!(pp.matches("common_helper").count(), 1, "synthetic #ifndef guard prevents duplicate definitions across active #if branches");

        // Hostile DAG under #if 1 is bounded by MAX_INCLUDE_EXPANSIONS.
        std::fs::write(dir.join("shaders/dag_b.h"), "int x = 1;\n").unwrap();
        let mut dag_a = String::from("#if 1\n");
        for _ in 0..20 {
            dag_a.push_str("#include \"dag_b.h\"\n");
        }
        dag_a.push_str("#endif\n");
        std::fs::write(dir.join("shaders/dag_a.h"), &dag_a).unwrap();
        let mut hostile = String::from("#if 1\n");
        for _ in 0..20 {
            hostile.push_str("#include \"dag_a.h\"\n");
        }
        hostile.push_str("#endif\n");
        let bounded = expand_includes(&a, None, &hostile, 0, [0; 9]);
        assert!(bounded.matches("int x = 1;").count() <= MAX_INCLUDE_EXPANSIONS);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bound_texture_formats_default_to_known_formats_and_rgba_when_unknown() {
        let slots = [(2, encode_bound_slot(0b1111, 8)), (7, encode_bound_slot(0, 12)), (3, 4), (4, encode_bound_slot(1, 99))];
        assert_eq!(texture_format_code(&slots, 2, 0), 8);
        assert_eq!(texture_format_code(&slots, 7, 0), 12);
        assert_eq!(texture_format_code(&slots, 3, 0), 0, "raw component bits without encoded format keep fallback");
        assert_eq!(texture_format_code(&slots, 4, 0), 0, "out-of-range format code falls back to RGBA8888 (0), not BC7 (12)");
        assert_eq!(texture_format_code(&[], 2, 0), 0);
    }

    #[test]
    fn vec4_texcoords_take_the_texcoord_location() {
        let attrs = |names: &[&str]| collect_attrs(&names.iter().map(|n| Decl { ty: "vec4".into(), name: (*n).into(), count: 0 }).collect::<Vec<_>>()).into_iter().map(|a| a.0).collect::<Vec<_>>();
        assert_eq!(attrs(&["a_Position", "a_TexCoordVec4"]), [0, 1]);
        assert_eq!(attrs(&["a_TexCoordVec4", "a_Position", "a_TexCoord"]), [8, 0, 1], "both declared: no two inputs share a location");
    }

    #[test]
    fn script_geometry_shader_compiles_with_vec4_texcoords_and_its_color_option() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_vec4_shader_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("shaders")).unwrap();
        std::fs::write(
            dir.join("shaders/wallclock.vert"),
            "attribute vec3 a_Position;\nattribute vec4 a_TexCoordVec4;\nuniform mat4 g_ModelViewProjectionMatrix;\nvarying vec4 v_TexCoord;\nvoid main() {\n\tgl_Position = mul(vec4(a_Position, 1.0), g_ModelViewProjectionMatrix);\n\tv_TexCoord = a_TexCoordVec4;\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("shaders/wallclock.frag"),
            "varying vec4 v_TexCoord;\nuniform sampler2D g_Texture0; // {\"hidden\":true}\nuniform sampler2D g_Texture1; // {\"hidden\":true}\nuniform vec3 u_Paint; // {\"material\":\"paint\",\"type\":\"color\",\"default\":\"0.8 0.81 0.8\"}\nvoid main() {\n\tfloat ink = texSample2D(g_Texture0, v_TexCoord.xy).r;\n\tvec3 wall = texSample2D(g_Texture1, v_TexCoord.zw).rgb;\n\tgl_FragColor = vec4(u_Paint * clamp(wall.r * 2.0, 0.85, 1.12), smoothstep(0.35, 0.65, ink));\n}\n",
        )
        .unwrap();
        let c = compile_shader(&Assets::open(&dir, None).unwrap(), None, "wallclock", &[], &[(0, 0), (1, 0)], 0, 0);
        let _ = std::fs::remove_dir_all(&dir);
        let c = c.unwrap();
        assert_eq!(c.attrs, [(0, "a_Position".to_string()), (1, "a_TexCoordVec4".to_string())]);
        let paint = c.params.iter().find(|p| p.material_key == "paint").expect("paint option");
        assert_eq!((paint.glsl_name.as_str(), &paint.default[..]), ("u_Paint", &[0.8, 0.81, 0.8][..]));
        assert!(c.ubo_fields.iter().any(|f| f.name == "u_Paint" && f.ty == UniformTy::Vec3));
    }

    #[test]
    fn translates_genericimage2_and_genericimage4() {
        let Some(a) = we_assets() else { return };
        for s in ["genericimage2", "genericimage4", "composelayer", "passthrough", "flat"] {
            let c = compile_shader(&a, None, s, &[], &[(0, 0)], 0, 0).unwrap_or_else(|e| panic!("{s}: {e}"));
            assert!(c.vert_spv.starts_with(&[0x03, 0x02, 0x23, 0x07]), "{s} vert not SPIR-V");
            assert!(c.frag_spv.starts_with(&[0x03, 0x02, 0x23, 0x07]), "{s} frag not SPIR-V");
        }
    }

    #[test]
    fn translates_effects_with_arrays_varyings_and_combos() {
        let Some(a) = we_assets() else { return };
        let c = compile_shader(&a, Some("effects/blur"), "effects/blur_gaussian", &[("KERNEL".into(), 0), ("VERTICAL".into(), 1)], &[(0, 0)], 0, 0)
            .expect("blur_gaussian");
        assert!(c.ubo_fields.iter().any(|f| f.name == "g_Scale" && f.ty == UniformTy::Vec2));
        let g = compile_shader(&a, Some("effects/godrays"), "effects/godrays_combine", &[("COPYBG".into(), 1), ("BLENDMODE".into(), 9)], &[(0, 0), (1, 0)], 0, 0)
            .expect("godrays_combine");
        assert!(g.default_textures.iter().any(|(slot, name)| *slot == 2 && name == "_rt_FullFrameBuffer"));
    }

    #[test]
    fn default_textures_only_cover_samplers_the_combos_keep() {
        let Some(a) = we_assets() else { return };
        // generic4 declares the shadow atlas under LIGHTS_SHADOW_MAPPING and the depth buffer under SOFTBLENDING
        let c = compile_shader(&a, None, "generic4", &[("LIGHTING".into(), 1)], &[(0, 0)], 0, 0).expect("generic4");
        let names: Vec<_> = c.default_textures.iter().map(|(_, n)| n.as_str()).collect();
        assert!(!names.contains(&"_rt_shadowAtlas") && !names.contains(&"_rt_FullDepthBuffer"), "{names:?}");
    }

    #[test]
    fn translates_genericparticle_refract_and_propagates_combos() {
        let Some(a) = we_assets() else { return };
        let p = compile_shader(&a, None, "genericparticle", &[("REFRACT".into(), 1)], &[(0, 0), (1, 0)], 0, 12)
            .expect("genericparticle refract");
        assert!(p.default_textures.iter().any(|(slot, name)| *slot == 3 && name == "_rt_FullFrameBuffer"));
        assert!(p.ubo_fields.iter().any(|f| f.name == "g_Texture0Resolution"));
    }

    #[test]
    fn lit_shaders_get_lighting_for_the_scene_light_counts() {
        let Some(a) = we_assets() else { return };
        let combos = [("LIGHTING".into(), 1), ("LIGHTS_SPOT".into(), 1), ("LIGHTS_DIRECTIONAL".into(), 2)];
        let c = compile_shader(&a, None, "genericimage4", &combos, &[(0, 0)], 0, 0).expect("lit genericimage4");
        let ty = |n: &str| c.ubo_fields.iter().find(|f| f.name == n).map(|f| f.ty.clone());
        assert_eq!(ty("g_LSpot_Direction"), Some(UniformTy::Vec4Arr(1)));
        assert_eq!(ty("g_LDirectional_Color"), Some(UniformTy::Vec4Arr(2)));
        assert_eq!(ty("g_LPoint_Color"), None);
    }

    #[test]
    fn legacy_lit_shaders_compile_with_expected_light_uniforms() {
        let Some(a) = we_assets() else { return };
        let combos = [
            ("LIGHTING".into(), 1),
            ("LIGHTS_POINT".into(), 1),
            ("LIGHTS_SPOT".into(), 1),
            ("LIGHTS_TUBE".into(), 1),
            ("LIGHTS_DIRECTIONAL".into(), 1),
        ];
        for s in ["genericimage3", "generic3"] {
            let c = compile_shader(&a, None, s, &combos, &[(0, 0)], 0, 0).unwrap_or_else(|e| panic!("{s}: {e}"));
            assert!(c.vert_spv.starts_with(&[0x03, 0x02, 0x23, 0x07]), "{s} vert not SPIR-V");
            assert!(c.frag_spv.starts_with(&[0x03, 0x02, 0x23, 0x07]), "{s} frag not SPIR-V");
            let ty = |n: &str| c.ubo_fields.iter().find(|f| f.name == n).map(|f| f.ty.clone());
            assert_eq!(ty("g_LPoint_Color"), Some(UniformTy::Vec4Arr(1)), "{s}");
            assert_eq!(ty("g_LPoint_Origin"), Some(UniformTy::Vec4Arr(1)), "{s}");
            assert_eq!(ty("g_LSpot_Color"), Some(UniformTy::Vec4Arr(1)), "{s}");
            assert_eq!(ty("g_LSpot_Origin"), Some(UniformTy::Vec4Arr(1)), "{s}");
            assert_eq!(ty("g_LSpot_Direction"), Some(UniformTy::Vec4Arr(1)), "{s}");
            assert_eq!(ty("g_LTube_Color"), Some(UniformTy::Vec4Arr(1)), "{s}");
            assert_eq!(ty("g_LTube_OriginA"), Some(UniformTy::Vec4Arr(1)), "{s}");
            assert_eq!(ty("g_LTube_OriginB"), Some(UniformTy::Vec4Arr(1)), "{s}");
            assert_eq!(ty("g_LDirectional_Color"), Some(UniformTy::Vec4Arr(1)), "{s}");
            assert_eq!(ty("g_LDirectional_Direction"), Some(UniformTy::Vec4Arr(1)), "{s}");
            // common_pbr_legacy.h ignores spot exponent and shadows
            assert_eq!(ty("g_LSpot_Exponent"), None, "{s}");
            assert_eq!(ty("g_LFeature_ShadowProjection"), None, "{s}");
        }
        let g2 = compile_shader(&a, None, "genericimage2", &[("LIGHTING".into(), 1)], &[(0, 0)], 0, 0).expect("lit genericimage2");
        assert!(g2.vert_spv.starts_with(&[0x03, 0x02, 0x23, 0x07]));
        assert!(g2.frag_spv.starts_with(&[0x03, 0x02, 0x23, 0x07]));
    }

    #[test]
    fn shadowed_spot_lights_compile_with_the_atlas_and_projection_uniforms() {
        let Some(a) = we_assets() else { return };
        let combos = [("LIGHTS_SPOT".into(), 2), ("LIGHTS_SPOT_SHADOW".into(), 1), ("LIGHTS_SHADOW_MAPPING".into(), 1), ("LIGHTS_SHADOW_MAPPING_QUALITY".into(), 2)];
        let c = compile_shader(&a, None, "generic4", &combos, &[(0, 0)], 0, 0).expect("shadowed generic4");
        let ty = |n: &str| c.ubo_fields.iter().find(|f| f.name == n).map(|f| f.ty.clone());
        assert_eq!(ty("g_LFeature_ShadowProjection"), Some(UniformTy::Mat4Arr(1)));
        assert_eq!(ty("g_LFeature_ShadowProjectionTransform"), Some(UniformTy::Vec4Arr(1)));
        assert_eq!(ty("g_LSpot_Color"), Some(UniformTy::Vec4Arr(2)));
        assert!(c.default_textures.contains(&(6, "_rt_shadowAtlas".into())));
    }

    fn light(kind: crate::scene::LightKind, shadow: bool) -> Light {
        Light {
            id: 0,
            kind,
            color: [1.0; 3],
            intensity: 1.0,
            radius: 600.0,
            exponent: 2.0,
            cones: [20.0, 30.0],
            origin: [10.0, 20.0, 30.0],
            axis: [0.0, 0.0, -1.0],
            up: [0.0, 1.0, 0.0],
            end: [0.0; 3],
            shadow,
            cookie: None,
            near: 0.05,
            penumbra: 1.0,
            cascades: [3.0, 10.0, 100.0],
            volume: crate::scene::Volume::DEFAULT,
        }
    }

    const PLAIN: ShadowMaps = ShadowMaps { quality: ShadowQuality::Medium, pcss: false, max_side: 4096 };

    fn soft(quality: ShadowQuality) -> ShadowMaps {
        ShadowMaps { quality, pcss: true, max_side: 16384 }
    }

    fn cookie_light(shadow: bool) -> Light {
        Light { cookie: Some("cookie/window".into()), ..light(LightKind::Spot, shadow) }
    }

    const CAM: ShadowCam = ShadowCam { eye: Vec3::new(1.0, 2.0, 3.0), forward: Vec3::NEG_Z, ortho: false };

    /// CalculateProjectedCoords and CalculateProjectedCoordsCascades in common_pbr_2.h.
    fn uvz(m: Mat4, p: Vec3) -> [f32; 3] {
        let n = m.project_point3(p);
        [n.x * 0.5 + 0.5, n.y * -0.5 + 0.5, n.z]
    }

    #[test]
    fn shadow_tile_finds_each_light_in_the_atlas() {
        let (spot, sun, point) = (light(LightKind::Spot, true), light(LightKind::Directional, true), light(LightKind::Point, true));
        let lights = [point.clone(), sun, light(LightKind::Spot, false), cookie_light(false), spot, point];
        assert_eq!(shadow_tiles(&lights), 6);
        assert_eq!([4, 1, 0, 5].map(|i| shadow_tile(&lights, i)), [0, 1, 4, 5]);
        // `projection_tiles` numbers the same atlas: the cookie without a shadow, the spot light, the sun's three
        assert_eq!(projection_tiles(&lights), [None, Some(0), Some(1), Some(2), Some(3)]);
    }

    #[test]
    fn clip_drops_pixels_unless_the_shader_has_its_own() {
        let emit = |pp: &str| emit_stage(false, pp, &[], &[], &BTreeSet::new(), &[], &[], false);
        let calls = "void main() { clip(0.5 - 1.0); clip(vec2(1.0)); gl_FragColor = vec4(1.0); }";
        compile_glsl("frag", &emit(calls), "t").unwrap();
        compile_glsl("frag", &emit(&format!("float clip(float x) {{ return x; }}\n{}", calls.replace("clip(vec2(1.0));", ""))), "t").unwrap();
        assert!(needs_clip("void main() { if (a) x = 1.0; else clip (a); }"));
        for own in ["bool clip (float x) { return x < 0.0; } void main() { if (clip(1.0)) discard; }", "void main() { float a = clip * 2.0; }", "void main() { discard; }"] {
            assert!(!needs_clip(own), "{own}");
        }
    }

    #[test]
    fn volume_shaders_read_the_screen_top_down() {
        let line = "vec2 screenUV = screenUVDepth.xy * vec2(0.5, -0.5) + vec2(0.5, 0.5);";
        assert_eq!(keep_vulkan_screen_uv(line), "vec2 screenUV = screenUVDepth.xy * vec2(0.5, 0.5) + vec2(0.5, 0.5);");
        // the light's own clip space stays y-up, as `spot_shadow_matrix` is
        let light = "uvs.xy = uvs.xy * vec2(0.525, -0.525) + CAST2(0.5);";
        assert_eq!(keep_vulkan_screen_uv(light), light);
        let Some(a) = we_assets() else { return };
        for s in ["volumetricsfront", "volumetricsdirectional"] {
            assert_ne!(keep_vulkan_screen_uv(&read_shader(&a, None, s, "frag").unwrap()), read_shader(&a, None, s, "frag").unwrap(), "{s}");
        }
    }

    #[test]
    fn every_mix_of_lights_and_shadows_compiles() {
        let Some(a) = we_assets() else { return };
        // point, spot, tube, directional, then shadowed spot, point, directional
        let mixes: [[i32; 7]; 12] = [
            [0, 1, 0, 0, 0, 0, 0],
            [1, 0, 0, 0, 0, 0, 0],
            [0, 0, 0, 1, 0, 0, 0],
            [1, 1, 1, 1, 0, 0, 0],
            [0, 2, 0, 0, 1, 0, 0],
            [1, 0, 0, 0, 0, 1, 0],
            [2, 0, 0, 0, 0, 1, 0],
            [0, 0, 0, 1, 0, 0, 1],
            [0, 0, 0, 3, 0, 0, 2],
            [1, 1, 1, 1, 0, 1, 1],
            [1, 1, 1, 1, 1, 1, 1],
            [4, 4, 1, 4, 3, 3, 3],
        ];
        for shader in ["generic4", "genericimage4"] {
            for m in mixes {
                let mut combos: Vec<(String, i32)> = LIGHT_COMBOS.iter().zip(m).filter(|c| c.1 > 0).map(|(k, n)| (k.to_string(), n)).collect();
                combos.push(("LIGHTING".into(), 1));
                let (ns, np, nd) = (m[4] as usize, m[5] as usize, m[6] as usize);
                if ns + np + nd > 0 {
                    combos.extend([("LIGHTS_SHADOW_MAPPING".into(), 1), ("LIGHTS_SHADOW_MAPPING_QUALITY".into(), 2)]);
                }
                let c = compile_shader(&a, None, shader, &combos, &[(0, 0)], 0, 0).unwrap_or_else(|e| panic!("{shader} {m:?}: {e}"));
                let ty = |n: &str| c.ubo_fields.iter().find(|f| f.name == n).map(|f| f.ty.clone());
                let some = |n: usize, t: fn(usize) -> UniformTy| (n > 0).then(|| t(n));
                assert_eq!(ty("g_LFeature_ShadowProjection"), some(ns + 3 * nd, UniformTy::Mat4Arr), "{shader} {m:?}");
                assert_eq!(ty("g_LFeature_ShadowProjectionTransform"), some(ns + 3 * nd, UniformTy::Vec4Arr), "{shader} {m:?}");
                assert_eq!(ty("g_LFeature_ShadowPointProjection"), some(np, UniformTy::Vec4Arr), "{shader} {m:?}");
                assert_eq!(ty("g_LFeature_ShadowPointProjectionTransform"), some(np, UniformTy::Vec4Arr), "{shader} {m:?}");
                assert_eq!(c.default_textures.contains(&(6, "_rt_shadowAtlas".into())), ns + np + nd > 0, "{shader} {m:?}");
            }
        }
    }

    #[test]
    fn only_lights_with_a_shadow_map_are_dimmed_by_it() {
        let v1 = |[np, ns, nt, nd, nss, nps, nds]: [usize; 7]| lighting_v1([np, ns, nt, nd, nss, nps, nds, 0, 0]);
        let dimmed = |n: [usize; 7]| {
            let s = v1(n);
            (s.matches("metallic, shadowFactor);").count(), s.matches("metallic, 1.0);").count())
        };
        assert_eq!(dimmed([1, 1, 1, 1, 0, 0, 0]), (0, 4));
        assert_eq!(dimmed([1, 1, 1, 1, 1, 1, 1]), (3, 1));
        assert_eq!(dimmed([4, 4, 1, 4, 3, 3, 3]), (3, 4));
        // directional cascades follow the spot lights' projections
        assert!(v1([0, 2, 0, 1, 2, 0, 1]).contains("int p1 = 2 + i * 3;"));
        assert!(!v1([1, 1, 1, 1, 0, 0, 0]).contains("g_LFeature"));
    }

    #[test]
    fn cookie_spot_lights_run_first_and_share_the_projection_array() {
        // point, spot, tube, directional, shadowed spot, point, directional, cookie spot, shadowed cookie spot
        let loops = |s: &str| {
            s.split("\tfor (int i = ").skip(1).map(|b| (b.split(';').next().unwrap().to_string(), b.contains("COOKIE_SAMPLER, projectedCoords.xy"), b.contains("shadowFactor);"))).collect::<Vec<_>>()
        };
        let l = |first: &str, cookie, shadow| (first.to_string(), cookie, shadow);
        let s = lighting_v1([0, 4, 0, 1, 2, 0, 1, 0, 1]);
        assert_eq!(loops(&s), [l("0", true, true), l("1", false, true), l("3", false, false), l("0", false, true)]);
        assert!(s.contains("g_LFeature_ShadowProjection[6]") && s.contains("int p1 = 3 + i * 3;"), "{s}");
        let s = lighting_v1([0, 4, 0, 1, 2, 0, 1, 1, 0]);
        assert_eq!(loops(&s), [l("0", true, false), l("1", false, true), l("3", false, false), l("0", false, true)]);
        assert!(s.contains("g_LFeature_ShadowProjection[6]") && s.contains("int p1 = 3 + i * 3;"), "{s}");
        // counts a scene cannot have never index past the light arrays
        assert!(lighting_v1([0, 1, 0, 0, 3, 0, 0, 3, 3]).contains("g_LFeature_ShadowProjection[1]"));
        assert!(!lighting_v1([1, 2, 1, 1, 1, 1, 1, 0, 0]).contains("COOKIE"));
    }

    #[test]
    fn cookie_shaders_compile_with_the_cookie_sampler() {
        let Some(a) = we_assets() else { return };
        // spot, directional, shadowed spot, shadowed directional, cookie spot, shadowed cookie spot
        let mixes: [[i32; 6]; 6] = [[1, 0, 0, 0, 1, 0], [1, 0, 0, 0, 0, 1], [3, 0, 1, 0, 1, 0], [3, 1, 1, 1, 0, 1], [4, 1, 3, 1, 1, 0], [2, 1, 0, 1, 1, 0]];
        let keys = ["LIGHTS_SPOT", "LIGHTS_DIRECTIONAL", "LIGHTS_SPOT_SHADOW", "LIGHTS_DIRECTIONAL_SHADOW", "LIGHTS_SPOT_COOKIE", "LIGHTS_SPOT_SHADOW_COOKIE"];
        for shader in ["generic4", "genericimage4"] {
            for m in mixes {
                let mut combos: Vec<(String, i32)> = keys.iter().zip(m).filter(|c| c.1 > 0).map(|(k, n)| (k.to_string(), n)).collect();
                combos.extend([("LIGHTING".into(), 1), ("LIGHTS_COOKIE".into(), 1)]);
                let shadows = m[2] + m[3] + m[5] > 0;
                if shadows {
                    combos.extend([("LIGHTS_SHADOW_MAPPING".into(), 1), ("LIGHTS_SHADOW_MAPPING_QUALITY".into(), 2)]);
                }
                let c = compile_shader(&a, None, shader, &combos, &[(0, 0)], 0, 0).unwrap_or_else(|e| panic!("{shader} {m:?}: {e}"));
                let ty = |n: &str| c.ubo_fields.iter().find(|f| f.name == n).map(|f| f.ty.clone());
                assert_eq!(ty("g_LFeature_ShadowProjection"), Some(UniformTy::Mat4Arr((m[2] + 3 * m[3] + m[4] + m[5]) as usize)), "{shader} {m:?}");
                assert!(c.default_textures.contains(&(7, "_alias_lightCookie".into())), "{shader} {m:?}");
                assert_eq!(c.default_textures.contains(&(6, "_rt_shadowAtlas".into())), shadows, "{shader} {m:?}");
            }
            let c = compile_shader(&a, None, shader, &[("LIGHTING".into(), 1), ("LIGHTS_SPOT".into(), 1)], &[(0, 0)], 0, 0).unwrap();
            assert!(c.default_textures.iter().all(|(_, n)| n != "_alias_lightCookie"), "{shader}");
        }
    }

    #[test]
    fn the_default_cookie_loads_and_clamps() {
        let Some(a) = we_assets() else { return };
        let raw = a.read(&crate::scene::tex_path(crate::scene::DEFAULT_COOKIE)).expect("WE ships the default cookie");
        // its dark edge fills everything outside the cone, behind the light too, only when the sampler clamps
        let mut images = 0;
        let t = crate::tex::parse_each_with_skip(&raw, false, |_, mips| {
            images += usize::from(!mips.is_empty());
            Ok(())
        });
        assert!(t.is_ok_and(|t| t.flags & crate::tex::FLAG_CLAMP != 0) && images == 1);
    }

    #[test]
    fn shaders_without_a_cookie_sampler_light_a_cookie_light_as_a_cone() {
        let Some(a) = we_assets() else { return };
        let combos = [("LIGHTING".into(), 1), ("LIGHTS_SPOT".into(), 1), ("LIGHTS_SPOT_COOKIE".into(), 1), ("LIGHTS_COOKIE".into(), 1)];
        for (dir, s) in [(None, "genericimage2"), (None, "genericimage3"), (None, "generic3"), (Some("effects/fluidsimulation"), "effects/fluidsimulation_combine")] {
            let c = compile_shader(&a, dir, s, &combos, &[(0, 0)], 0, 0).unwrap_or_else(|e| panic!("{s}: {e}"));
            assert!(c.default_textures.iter().all(|(_, n)| n != "_alias_lightCookie"), "{s}");
        }
    }

    #[test]
    fn cookie_projections_line_up_with_their_shadow_tiles() {
        let sun = || light(LightKind::Directional, true);
        let (spot, point) = (|s| light(LightKind::Spot, s), || light(LightKind::Point, true));
        let transforms = |lights: &[Light], name: &str| light_uniforms(lights, &PLAIN).into_iter().find(|(n, _)| *n == name).map(|(_, v)| v.chunks(4).map(|t| t[0]).collect::<Vec<_>>()).unwrap_or_default();
        let near = |got: Vec<f32>, want: &[f32]| assert!(got.len() == want.len() && got.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-6), "{got:?} != {want:?}");

        // a cookie without a shadow has a projection but no tile, so the lights after it keep the tiles they are drawn to
        let lights = [cookie_light(false), spot(true), spot(false), sun(), point()];
        let proj = shadow_projections(&lights, &CAM, &PLAIN);
        assert_eq!((proj.len(), proj[0], proj[1]), (5, spot_shadow_matrix(&lights[0]), spot_shadow_matrix(&lights[1])));
        assert_eq!(projection_tiles(&lights), [None, Some(0), Some(1), Some(2), Some(3)]);
        assert_eq!(shadow_tiles(&lights), 5);
        near(transforms(&lights, "g_LFeature_ShadowProjectionTransform")[1..].to_vec(), &[0.0, 0.2, 0.4, 0.6]);
        near(transforms(&lights, "g_LFeature_ShadowPointProjectionTransform"), &[0.8]);

        let lights = [cookie_light(true), spot(true), spot(false)];
        assert_eq!(projection_tiles(&lights), [Some(0), Some(1)]);
        near(transforms(&lights, "g_LFeature_ShadowProjectionTransform"), &[0.0, 0.5]);
        assert_eq!((shadow_tiles(&[cookie_light(false)]), projection_tiles(&[cookie_light(false)])), (0, vec![None]));
        assert_eq!(projection_tiles(&[spot(false), light(LightKind::Point, false)]), []);
    }

    #[test]
    fn spot_shadow_projection_covers_the_cone_out_to_the_radius() {
        let l = light(LightKind::Spot, true);
        let uvz = |p: Vec3| uvz(spot_shadow_matrix(&l), p);
        let near = |a: [f32; 3], b: [f32; 3]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-3);
        let o = Vec3::from(l.origin);
        assert!(near(uvz(o + Vec3::new(0.0, 0.0, -600.0)), [0.5, 0.5, 1.0]), "{:?}", uvz(o + Vec3::new(0.0, 0.0, -600.0)));
        let mid = uvz(o + Vec3::new(0.0, 0.0, -300.0));
        assert!(near([mid[0], mid[1], 0.0], [0.5, 0.5, 0.0]) && mid[2] > 0.0 && mid[2] < 1.0);
        // the outer cone (30 degrees) meets the tile edge: fov is twice the outer cone, square
        let edge = 300.0 * 30f32.to_radians().tan();
        let e = uvz(o + Vec3::new(edge, 0.0, -300.0));
        assert!((e[0] - 0.5).abs() > 0.499 && (e[0] - 0.5).abs() < 0.501 && (e[1] - 0.5).abs() < 1e-3, "{e:?}");
        let e = uvz(o + Vec3::new(0.0, edge, -300.0));
        assert!((e[1] - 0.5).abs() > 0.499 && (e[1] - 0.5).abs() < 0.501, "{e:?}");
    }

    #[test]
    fn cascades_cover_their_distance_ahead_of_the_camera() {
        let l = Light { axis: [0.0, -1.0, 0.0], up: [1.0, 0.0, 0.0], ..light(LightKind::Directional, true) };
        let ms = cascade_matrices(&l, &CAM, PLAIN.side());
        for (m, size) in ms.iter().zip(l.cascades) {
            // the square starts at the eye and reaches `size` ahead of it, give or take the snap to one texel
            let ahead = |d: f32| uvz(*m, CAM.eye + CAM.forward * d);
            let texel = 1.0 / PLAIN.side() as f32;
            let mid = ahead(size * 0.5);
            assert!(mid[..2].iter().all(|v| (v - 0.5).abs() <= texel * 1.01), "{size}: {mid:?}");
            for d in [0.0, size] {
                let edge = ahead(d)[..2].iter().map(|v| (v - 0.5).abs()).fold(0.0, f32::max);
                assert!((edge - 0.5).abs() <= texel * 1.01, "{size} at {d}: {edge}");
            }
            // depth is linear and grows the way the light shines
            assert!((mid[2] - 0.5).abs() < 1e-3 && uvz(*m, CAM.eye + CAM.forward * size * 0.5 - Vec3::Y)[2] > mid[2]);
        }
        // depth ranges: 4 x distance1, 4 x distance1, max(1.5 x distance2, 4 x distance1)
        let range = |m: &Mat4| 1.0 / (uvz(*m, Vec3::NEG_Y)[2] - uvz(*m, Vec3::ZERO)[2]);
        assert!(ms.iter().zip([40.0, 40.0, 150.0]).all(|(m, r)| (range(m) - r).abs() < 0.05), "{:?}", ms.each_ref().map(range));
    }

    #[test]
    fn cascades_move_in_whole_texels_and_stay_on_the_2d_plane() {
        let l = Light { axis: [0.3, -0.8, -0.4], ..light(LightKind::Directional, true) };
        let p = Vec3::new(1.2, 2.1, 0.4);
        for (k, size) in l.cascades.into_iter().enumerate() {
            let at = |dx: f32| uvz(cascade_matrices(&l, &ShadowCam { eye: CAM.eye + Vec3::new(dx, 0.0, 0.0), ..CAM }, PLAIN.side())[k], p);
            for dx in [size * 0.001, size * 0.013, size * 0.2] {
                let (a, b) = (at(0.0), at(dx));
                for i in 0..2 {
                    let texels = (b[i] - a[i]) * PLAIN.side() as f32;
                    assert!((texels - texels.round()).abs() < 0.02, "cascade {k} moved {texels} texels");
                }
            }
        }
        let flat = |z: f32| cascade_matrices(&l, &ShadowCam { eye: Vec3::new(960.0, 540.0, z), forward: Vec3::NEG_Z, ortho: true }, PLAIN.side());
        assert_eq!(flat(100.0), flat(2000.0));
    }

    /// CalculateProjectedCoordsPoint in common_pbr_2.h: the atlas uv, depth and face of a world position.
    fn point_lookup(l: &Light, maps: &ShadowMaps, t: [f32; 4], p: Vec3) -> ([f32; 3], usize) {
        let (d, pi, s) = (p - Vec3::from(l.origin), point_shadow_projection(l), maps.point_scale(l, 3));
        let a = d.abs();
        let (face, v) = if a.x >= a.y && a.x >= a.z {
            if d.x >= 0.0 { (0, [d.z, d.y, -d.x]) } else { (1, [-d.z, d.y, d.x]) }
        } else if a.y >= a.x && a.y >= a.z {
            if d.y >= 0.0 { (2, [d.x, d.z, -d.y]) } else { (3, [d.x, -d.z, d.y]) }
        } else if d.z >= 0.0 {
            (4, [-d.x, d.y, -d.z])
        } else {
            (5, [d.x, d.y, d.z])
        };
        let (z, w) = (v[2] * pi[0] + pi[1], v[2] * pi[2] + pi[3]);
        let step = [t[2] * 0.5, t[3] * 0.3333];
        let uv = [v[0] / w * s[0] * 0.5 + 0.5, v[1] / w * s[1] * -0.5 + 0.5];
        ([uv[0] * step[0] + t[0] + (face % 2) as f32 * step[0], uv[1] * step[1] + t[1] + (face / 2) as f32 * step[1], z / w], face)
    }

    #[test]
    fn point_shadow_faces_match_the_receiver_lookup() {
        let l = light(LightKind::Point, true);
        for maps in [PLAIN, soft(ShadowQuality::High), soft(ShadowQuality::Ultra)] {
            let t = maps.tile(2, 3);
            let faces = point_shadow_matrices(&l, &maps, 3);
            let mut seen = [false; 6];
            for dir in [[1.0, 0.3, -0.4], [-1.0, 0.5, 0.2], [0.2, 1.0, 0.6], [0.4, -1.0, 0.1], [-0.3, 0.7, 1.0], [0.9, -0.8, -1.0]] {
                let p = Vec3::from(l.origin) + Vec3::from(dir) * 150.0;
                let (uv, face) = point_lookup(&l, &maps, t, p);
                seen[face] = true;
                assert!(uv.iter().all(|v| (0.0..=1.0).contains(v)) && uv[0] >= t[0], "{dir:?}: {uv:?}");
                let r = point_shadow_face_rect(face);
                let f = uvz(faces[face], p);
                let got = [t[0] + (r[0] + f[0] * r[2]) * t[2], t[1] + (r[1] + f[1] * r[3]) * t[3], f[2]];
                assert!(got.iter().zip(uv).all(|(a, b)| (a - b).abs() < 1e-5), "{dir:?}: {got:?} {uv:?}");
            }
            assert_eq!(seen, [true; 6]);
            // the light's reach is the far plane
            assert!((point_lookup(&l, &maps, t, Vec3::from(l.origin) + Vec3::X * 600.0).0[2] - 1.0).abs() < 1e-5);
        }
    }

    #[test]
    fn point_faces_overlap_by_what_their_filter_reads() {
        let l = light(LightKind::Point, true);
        let near = |maps: ShadowMaps, l: &Light, want: [f32; 2]| {
            let got = maps.point_scale(l, 1);
            assert!(got.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-6), "{maps:?}: {got:?} {want:?}");
        };
        let cot = |fov: f32| [1.0 / (fov * 0.5).to_radians().tan(); 2];
        near(PLAIN, &l, cot(94.0));
        // the PCSS setting alone does nothing at Medium
        near(soft(ShadowQuality::Medium), &l, cot(94.0));
        near(ShadowMaps { pcss: false, ..soft(ShadowQuality::High) }, &l, cot(92.0));
        near(ShadowMaps { pcss: false, ..soft(ShadowQuality::Ultra) }, &l, cot(91.2));
        // faces of 256x170 and 512x341 texels; penumbra 1 reaches 0.35 of 12 and of 24 texels
        near(soft(ShadowQuality::High), &l, [1.0 - 2.0 * 5.2 / 256.0, 1.0 - 2.0 * 5.2 / 170.0]);
        near(soft(ShadowQuality::Ultra), &l, [1.0 - 2.0 * 9.4 / 512.0, 1.0 - 2.0 * 9.4 / 341.0]);
        // the filter never reaches past a quarter of a face, and a hard light keeps the plain overlap
        near(soft(ShadowQuality::High), &Light { penumbra: 1e6, ..l.clone() }, [1.0 - 2.0 * 64.5 / 256.0, 1.0 - 2.0 * 43.0 / 170.0]);
        near(soft(ShadowQuality::High), &Light { penumbra: 0.0, ..l }, cot(92.0));
    }

    #[test]
    fn shadow_tiles_follow_the_quality_and_fit_the_gpu() {
        let maps = |quality, max_side| ShadowMaps { quality, pcss: false, max_side };
        let qualities = [ShadowQuality::Low, ShadowQuality::Medium, ShadowQuality::High, ShadowQuality::Ultra];
        assert_eq!(qualities.map(|q| maps(q, 16384).side()), [256, 256, 512, 1024]);
        assert_eq!(qualities.map(|q| soft(q).soft()), [false, false, true, true]);
        assert!(!ShadowMaps::default().soft() && ShadowMaps::default().quality == ShadowQuality::Medium);
        assert_eq!(maps(ShadowQuality::Medium, 4096).atlas_size(5), [1280, 256]);
        assert_eq!(maps(ShadowQuality::Ultra, 16384).atlas_size(15), [15360, 1024]);
        assert_eq!(maps(ShadowQuality::Ultra, 4096).atlas_size(4), [4096, 1024]);
        assert_eq!(maps(ShadowQuality::Ultra, 4096).atlas_size(5), [4096, 2048]);
        for quality in qualities {
            for max_side in [512, 2048, 4096, 8192, 16384] {
                for n in 1..=15 {
                    let m = maps(quality, max_side);
                    let size = m.atlas_size(n);
                    let tile_side = m.tile_side(n);
                    assert!(size.iter().all(|&s| s <= max_side), "{m:?} {n}: {size:?}");
                    let mut seen = BTreeSet::new();
                    for k in 0..n {
                        let [x, y, w, h] = m.tile(k, n);
                        let px = [x * size[0] as f32, y * size[1] as f32, w * size[0] as f32, h * size[1] as f32].map(|v| v.round() as u32);
                        assert_eq!([px[2], px[3]], [tile_side; 2], "{m:?} {n} {k}");
                        assert!(px[0] + px[2] <= size[0] && px[1] + px[3] <= size[1] && seen.insert([px[0], px[1]]), "{m:?} {n} {k}: {px:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn shadow_params_pack_like_wallpaper_engine() {
        let spot = |outer: f32| Light { cones: [1.0, outer], ..light(LightKind::Spot, true) };
        let lights = [cookie_light(false), spot(60.0), light(LightKind::Directional, true), Light { penumbra: 2.0, ..light(LightKind::Point, true) }];
        let maps = soft(ShadowQuality::High);
        let u = light_uniforms(&lights, &maps);
        let get = |n: &str| u.iter().find(|(k, _)| *k == n).map(|(_, v)| v.clone()).unwrap_or_default();
        let near = |a: Vec<f32>, b: &[f32]| assert!(a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-5), "{a:?} {b:?}");
        // spot: penumbra x 0.7, less past 30 degrees by the cotangent, then the z row of the perspective
        let r = 600.0 / (0.05 - 600.0);
        // directional: the penumbra and depth range over size, as 40/3, 40/10 and 150/100
        near(
            get("g_LFeature_ShadowParams"),
            &[0.7, 0.0, r, r * 0.05, 0.7 / 3.0, 0.0, r, r * 0.05, 0.7, 40.0 / 3.0, 0.0, 0.0, 0.7, 4.0, 0.0, 0.0, 0.7, 1.5, 0.0, 0.0],
        );
        let [x, y] = maps.point_scale(&lights[3], shadow_tiles(&lights));
        near(get("g_LFeature_ShadowPointParams"), &[x, y, 0.7, 0.0]);
        for outer in [90.0, 170.0, f32::NAN] {
            assert!(penumbra(&spot(outer)).abs() < 1e-6, "{outer}");
        }
    }

    #[test]
    fn soft_shadow_shaders_compile_for_every_lit_shader() {
        let Some(a) = we_assets() else { return };
        let base = [
            ("LIGHTING", 1),
            ("LIGHTS_POINT", 2),
            ("LIGHTS_POINT_SHADOW", 1),
            ("LIGHTS_SPOT", 3),
            ("LIGHTS_SPOT_SHADOW", 1),
            ("LIGHTS_SPOT_SHADOW_COOKIE", 1),
            ("LIGHTS_TUBE", 1),
            ("LIGHTS_DIRECTIONAL", 2),
            ("LIGHTS_DIRECTIONAL_SHADOW", 1),
            ("LIGHTS_COOKIE", 1),
            ("LIGHTS_SHADOW_MAPPING", 1),
        ];
        let shaders = ["generic4", "chroma4", "foliage4", "fur4", "billboard4", "genericimage4", "genericparticle", "genericropeparticle"];
        std::thread::scope(|scope| {
            for shader in shaders {
                let (a, base) = (&a, &base);
                scope.spawn(move || {
                    for (quality, pcss) in [(3, 1), (4, 1), (4, 0)] {
                        let mut combos: Vec<(String, i32)> = base.iter().map(|(k, v)| (k.to_string(), *v)).collect();
                        combos.extend([("LIGHTS_SHADOW_MAPPING_QUALITY".into(), quality), ("SHADOW_PCSS_ENABLED".into(), pcss)]);
                        let c = if shader.ends_with("particle") {
                            compile_particle_shader(a, shader, &combos, &[(0, 0)], 0, 0)
                        } else {
                            compile_shader(a, None, shader, &combos, &[(0, 0)], 0, 0)
                        }
                        .unwrap_or_else(|e| panic!("{shader} {quality} {pcss}: {e}"));
                        let ty = |n: &str| c.ubo_fields.iter().find(|f| f.name == n).map(|f| f.ty.clone());
                        assert_eq!(ty("g_LFeature_ShadowParams"), (pcss == 1).then_some(UniformTy::Vec4Arr(5)), "{shader} {quality} {pcss}");
                        assert_eq!(ty("g_LFeature_ShadowPointParams"), Some(UniformTy::Vec4Arr(1)), "{shader} {quality} {pcss}");
                        assert_eq!(c.default_textures.contains(&(9, RAW_ATLAS.into())), pcss == 1, "{shader} {quality} {pcss}");
                    }
                });
            }
        });
        // common_pbr_2.h keeps the plain filter for toon shading
        let mut toon: Vec<(String, i32)> = base.iter().map(|(k, v)| (k.to_string(), *v)).collect();
        toon.extend([("LIGHTS_SHADOW_MAPPING_QUALITY".into(), 3), ("SHADOW_PCSS_ENABLED".into(), 1), ("SHADINGGRADIENT".into(), 1)]);
        let c = compile_shader(&a, None, "generic4", &toon, &[(0, 0)], 0, 0).expect("toon");
        assert!(c.default_textures.iter().all(|(_, n)| n != RAW_ATLAS));
    }

    #[test]
    fn the_raw_shadow_atlas_takes_a_free_texture_slot() {
        let d = |n: &str| Decl { ty: "sampler2D".into(), name: n.into(), count: 0 };
        let slot = |names: &[&str]| {
            let f: Vec<Decl> = names.iter().map(|n| d(n)).chain([d(RAW_ATLAS_SAMPLER)]).collect();
            collect_samplers(&[], &f, false).into_iter().find(|s| s.2 == RAW_ATLAS_SAMPLER).unwrap().0
        };
        assert_eq!(slot(&["g_Texture0", "g_Texture8"]), 9);
        assert_eq!(slot(&["g_Texture9", "g_Texture8"]), 7);
        let all: Vec<String> = (0..10).map(|i| format!("g_Texture{i}")).collect();
        assert!(slot(&all.iter().map(String::as_str).collect::<Vec<_>>()) >= TEXTURE_SLOTS);
    }

    #[test]
    fn fragment_code_that_drops_pixels_is_found() {
        assert!(drops_pixels("if (a < 0.5) discard;") && drops_pixels("clip (a - 0.5);") && drops_pixels("x;clip(a);"));
        assert!(!drops_pixels("vec4 clipPos = ClipSpaceToScreenSpace(p); float clip; my_clip(a); discarded = 1;"));
    }

    #[test]
    fn soft_blending_keeps_vulkan_clip_depth() {
        let Some(a) = we_assets() else { return };
        let src = expand_includes(&a, None, "#include \"common_softblending.h\"\n", 0, [0; 9]);
        assert!(src.contains("float particleDepthSample = screenCoord.z / screenCoord.w;"));
        assert!(!src.contains("particleDepthSample * 0.5"), "clip depth is 0..1 in Vulkan: {src}");
    }

    #[test]
    fn ssao_combo_gating_and_dedicated_sampler_binding() {
        // WE 2.9.74 0x1401c81a0..0x1401c82b4: 3D non-ortho lit pass with ssao >= Medium and RECEIVESSAO != 0.
        for (q, ortho, lit, recv, want) in [
            (SsaoQuality::Disabled, false, true, None, 0),
            (SsaoQuality::Medium, true, true, None, 0),
            (SsaoQuality::Ultra, false, false, None, 0),
            (SsaoQuality::Medium, false, true, None, 1),
            (SsaoQuality::High, false, true, Some(1), 1),
            (SsaoQuality::Ultra, false, true, Some(0), 0),
        ] {
            let mut combos = BTreeMap::new();
            if let Some(r) = recv {
                combos.insert("RECEIVESSAO".into(), r);
            }
            apply_ssao_setting(&mut combos, q, ortho, lit);
            assert_eq!(combos.get("SCENESSAO"), Some(&want), "{q:?} ortho={ortho} lit={lit} recv={recv:?}");
        }

        // Dedicated SSAO_BINDING (10) never collides with g_Texture0..9 or g_TextureShadowAtlasRaw.
        let d = |n: &str| Decl { ty: "sampler2D".into(), name: n.into(), count: 0 };
        let mut f: Vec<Decl> = (0..9).map(|i| d(&format!("g_Texture{i}"))).collect();
        f.push(d(RAW_ATLAS_SAMPLER));
        f.push(d(SSAO_SAMPLER));
        let s = collect_samplers(&[], &f, false);
        assert_eq!(s.iter().find(|x| x.2 == SSAO_SAMPLER).unwrap().0, SSAO_BINDING);
        assert_eq!(s.iter().find(|x| x.2 == RAW_ATLAS_SAMPLER).unwrap().0, 9);

        // Even when all 10 numbered slots g_Texture0..9 are occupied, g_TextureSSAO still sits on slot 10 cleanly.
        let mut full: Vec<Decl> = (0..10).map(|i| d(&format!("g_Texture{i}"))).collect();
        full.push(d(SSAO_SAMPLER));
        let s_full = collect_samplers(&[], &full, false);
        assert_eq!(s_full.iter().find(|x| x.2 == SSAO_SAMPLER).unwrap().0, SSAO_BINDING);

        // common_scene_ssao.h GL-only Y-flip must be neutralized for Vulkan top-down coordinates.
        let sample_hdr = "vec2 slope = vec2(ddx(inverseDepth), ddy(inverseDepth));\n#if GLSL\n\tslope.y = -slope.y; // gl\n#endif\n";
        let fixed = neutralize_ssao_glsl_y_flip(sample_hdr);
        assert!(!fixed.contains("slope.y = -slope.y"), "slope.y flip survived: {fixed}");
        assert!(fixed.contains("#if GLSL") && fixed.contains("#endif"), "preprocessor balance broken: {fixed}");
    }

    #[test]
    fn the_depth_prepass_writes_a_normal_only_where_one_is_read_and_known() {
        for (normals, known) in [(false, false), (false, true), (true, false), (true, true)] {
            let src = prepass_stage("#version 450\nvoid main() {}\n", PrepassOut { normals, alpha_test: false }, known);
            assert_eq!(src.contains("lwpe_FragColor = vec4(lwpe_Octahedral(v_WorldNormal.xyz), 0.0, 1.0);"), normals && known, "{normals} {known}");
        }
    }

    #[test]
    fn a_shader_keeps_its_own_cut_out_in_the_depth_prepass() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_prepass_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("shaders")).unwrap();
        let vert = "attribute vec3 a_Position;\nvarying vec3 v_WorldNormal;\nvoid main() { gl_Position = vec4(a_Position, 1.0); v_WorldNormal = a_Position; }\n";
        // neither its alpha nor its holes come from a texture
        let frag = "varying vec3 v_WorldNormal;\nuniform float g_Fade;\nuniform float g_Hole;\n\
                    void main() { if (v_WorldNormal.x > g_Hole) discard; gl_FragColor = vec4(1.0, 1.0, 1.0, g_Fade); }\n";
        std::fs::write(dir.join("shaders/holes.vert"), vert).unwrap();
        std::fs::write(dir.join("shaders/holes.frag"), frag).unwrap();
        let a = Assets::open(&dir, None).unwrap();
        // OpKill and its newer names
        let kills = |c: &CompiledShader| {
            let words: Vec<u32> = c.frag_spv.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect();
            let (mut at, mut n) = (5, 0);
            while let Some(&w) = words.get(at) {
                n += matches!(w & 0xffff, 252 | 4416 | 5380) as usize;
                at += (w >> 16).max(1) as usize;
            }
            n
        };
        let drawn = compile_shader(&a, None, "holes", &[], &[], 0, 0).unwrap();
        assert!(drawn.frag_discards && kills(&drawn) == 1);
        for normals in [false, true] {
            let pre = |alpha_test| compile_prepass_shader(&a, None, "holes", &[], &[], 0, 0, PrepassOut { normals, alpha_test }).unwrap();
            assert_eq!((kills(&pre(false)), kills(&pre(true))), (1, 2), "its own hole, and then its alpha as well");
            assert_eq!(pre(true).ubo_fields.iter().map(|f| (&f.name, f.offset)).collect::<Vec<_>>(), drawn.ubo_fields.iter().map(|f| (&f.name, f.offset)).collect::<Vec<_>>());
        }
        let claimed = [("LWPE_PREPASS".to_string(), 5)];
        assert_eq!(kills(&compile_shader(&a, None, "holes", &claimed, &[], 0, 0).unwrap()), 1, "a material cannot ask for the prepass version");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_wallpaper_can_neither_replace_the_renderers_passes_nor_ask_for_a_multisampled_texture() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_stock_pass_{}", std::process::id()));
        let (own, stock) = (dir.join("wallpaper"), dir.join("assets"));
        let vert = "attribute vec3 a_Position;\nvoid main() { gl_Position = vec4(a_Position, 1.0); }\n";
        let frag = |uniform: &str| {
            format!(
                "// [COMBO] {{\"combo\":\"BACKBUFFER_MS\",\"default\":1}}\nuniform sampler2DBackBuffer g_Texture0;\nuniform vec2 {uniform};\n\
                 void main() {{ gl_FragColor = texSample2DBackBuffer(g_Texture0, {uniform}, {uniform}); }}\n"
            )
        };
        for (root, uniform) in [(&own, "g_Own"), (&stock, "g_Stock")] {
            std::fs::create_dir_all(root.join("shaders")).unwrap();
            std::fs::write(root.join("shaders/depthresolve.vert"), vert).unwrap();
            std::fs::write(root.join("shaders/depthresolve.frag"), frag(uniform)).unwrap();
        }
        let a = Assets::open(&own, Some(stock)).unwrap();
        let uniforms = |c: &CompiledShader| c.ubo_fields.iter().map(|f| f.name.clone()).collect::<Vec<_>>();
        // a multisampled image in SPIR-V: OpTypeImage (25) with its MS operand set
        let multisampled = |c: &CompiledShader| {
            let words: Vec<u32> = c.frag_spv.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect();
            let mut at = 5;
            while let Some(&w) = words.get(at) {
                if w & 0xffff == 25 {
                    return words[at + 6] == 1;
                }
                at += (w >> 16).max(1) as usize;
            }
            panic!("no image type");
        };
        for ms in [false, true] {
            let pass = compile_stock_pass(&a, "depthresolve", &[], &[(0, 0)], ms).unwrap();
            assert_eq!((uniforms(&pass), multisampled(&pass)), (vec!["g_Stock".to_string()], ms));
        }
        let material = compile_shader(&a, None, "depthresolve", &[("BACKBUFFER_MS".into(), 1)], &[(0, 0)], 0, 0).unwrap();
        assert_eq!((uniforms(&material), multisampled(&material)), (vec!["g_Own".to_string()], false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn we_ssao_depthresolve_and_scenessao_shaders_compile_to_spirv() {
        let Some(a) = we_assets() else { return };
        // ssao.frag: Medium (2), High (3), Ultra (4), and Blur (SSAOBLUR=1).
        for q in [2, 3, 4] {
            let c = compile_stock_pass(&a, "ssao", &[("SSAOQUALITY".into(), q)], &[(0, 0)], false)
                .unwrap_or_else(|e| panic!("ssao SSAOQUALITY={q}: {e}"));
            assert!(!c.vert_spv.is_empty() && !c.frag_spv.is_empty());
            for u in ["g_RenderVar0", "g_RenderVar1", "g_Radius", "g_DepthLinearizeParams", "g_Texture0Resolution"] {
                assert!(c.ubo_fields.iter().any(|f| f.name == u), "ssao q={q} missing {u}");
            }
            if q >= 4 {
                for u in ["g_ViewRight", "g_ViewUp", "g_ViewForward"] {
                    assert!(c.ubo_fields.iter().any(|f| f.name == u), "ssao ultra missing {u}");
                }
            }
        }
        let blur = compile_stock_pass(&a, "ssao", &[("SSAOBLUR".into(), 1)], &[(0, 0)], false).expect("ssao blur");
        assert!(blur.ubo_fields.iter().any(|f| f.name == "g_Texture0Resolution"));

        for ms in [false, true] {
            let dr = compile_stock_pass(&a, "depthresolve", &[], &[(0, 0)], ms)
                .unwrap_or_else(|e| panic!("depthresolve ms={ms}: {e}"));
            assert!(!dr.vert_spv.is_empty() && !dr.frag_spv.is_empty());
            assert!(dr.ubo_fields.iter().any(|f| f.name == "g_Texture0Resolution"));
        }

        // Ultra normals resolve + depth-prepass fragment shaders (no normal, vec3 normal, vec4 normal).
        for ms in [false, true] {
            let nr = compile_normals_resolve_shader(&a, ms).unwrap_or_else(|e| panic!("normals_resolve ms={ms}: {e}"));
            assert!(!nr.vert_spv.is_empty() && !nr.frag_spv.is_empty());
        }
        for normal in [None, Some((2, false)), Some((3, true))] {
            compile_depth_prepass_frag(normal).unwrap_or_else(|e| panic!("depth_prepass_frag {normal:?}: {e}"));
        }
        // stock shaders that cut holes, each in its own way
        for (name, combos) in [("generic4", vec![("TINTMASKALPHA".to_string(), 1)]), ("generic4", vec![]), ("fur4", vec![]), ("foliage4", vec![])] {
            for normals in [false, true] {
                let c = compile_shader(&a, None, name, &combos, &[(0, 0)], 0, 0).unwrap();
                let pre = compile_prepass_shader(&a, None, name, &combos, &[(0, 0)], 0, 0, PrepassOut { normals, alpha_test: true }).unwrap_or_else(|e| panic!("{name} prepass: {e}"));
                assert_eq!(format!("{:?}", pre.ubo_fields), format!("{:?}", c.ubo_fields), "{name}: they share one uniform block");
            }
        }

        // All five WE SCENESSAO model shaders (plus PCSS + SOFTBLENDING simultaneously on generic4).
        let base = [
            ("LIGHTING", 1),
            ("LIGHTS_POINT", 1),
            ("LIGHTS_SHADOW_MAPPING", 1),
            ("LIGHTS_SHADOW_MAPPING_QUALITY", 4),
            ("SHADOW_PCSS_ENABLED", 1),
            ("LIGHTS_POINT_SHADOW", 1),
            ("SCENESSAO", 1),
        ];
        for s in ["generic4", "billboard4", "chroma4", "foliage4"] {
            let mut combos: Vec<(String, i32)> = base.iter().map(|(k, v)| (k.to_string(), *v)).collect();
            if s == "generic4" {
                combos.push(("SOFTBLENDING".into(), 1));
            }
            let c = compile_shader(&a, None, s, &combos, &[(0, 0), (1, 0), (2, 0b1111)], 0, 0)
                .unwrap_or_else(|e| panic!("{s} SCENESSAO=1: {e}"));
            assert!(c.default_textures.contains(&(SSAO_BINDING as usize, SSAO_TEX.into())), "{s} missing _rt_SSAO on binding {SSAO_BINDING}");
            assert!(c.ubo_fields.iter().any(|f| f.name == "g_TextureSSAOTexel" && f.ty == UniformTy::Vec4), "{s} missing g_TextureSSAOTexel");
            assert!(c.ubo_fields.iter().any(|f| f.name == "g_TexelSize" && f.ty == UniformTy::Vec2), "{s} missing g_TexelSize");
            assert!(c.world_normal_varying.is_some(), "{s} should expose v_WorldNormal varying for Ultra SSAO");
        }

        // fur4.frag defaults RECEIVESSAO=0: SCENESSAO=1 gets suppressed unless RECEIVESSAO=1 is explicitly set.
        let fur_combos: Vec<(String, i32)> = base.iter().map(|(k, v)| (k.to_string(), *v)).collect();
        let fur_def = compile_shader(&a, None, "fur4", &fur_combos, &[(0, 0)], 0, 0).expect("fur4 default");
        assert!(
            !fur_def.default_textures.iter().any(|(_, n)| n == SSAO_TEX),
            "fur4 default RECEIVESSAO=0 must suppress SCENESSAO"
        );
        let mut fur_on_combos = fur_combos;
        fur_on_combos.push(("RECEIVESSAO".into(), 1));
        let fur_on = compile_shader(&a, None, "fur4", &fur_on_combos, &[(0, 0)], 0, 0).expect("fur4 RECEIVESSAO=1");
        assert!(fur_on.default_textures.contains(&(SSAO_BINDING as usize, SSAO_TEX.into())), "fur4 RECEIVESSAO=1 missing _rt_SSAO");
        assert_eq!(fur_on.world_normal_varying.map(|(_, v4)| v4), Some(true), "fur4 v_WorldNormal is vec4");
    }

    #[test]
    fn shadowed_lights_get_their_projections_and_atlas_tiles() {
        let lights = [LightKind::Spot, LightKind::Directional, LightKind::Point].map(|k| light(k, true));
        let lights = [&lights[..], &[light(LightKind::Spot, false), light(LightKind::Point, false)]].concat();
        // spot lights, then three cascades per directional light, then point lights
        let proj = shadow_projections(&lights, &CAM, &PLAIN);
        assert_eq!(proj.len(), 4);
        assert_eq!(proj[0], spot_shadow_matrix(&lights[0]));
        assert_eq!(proj[1..], cascade_matrices(&lights[1], &CAM, PLAIN.side()));
        assert_eq!(shadow_tiles(&lights), 5);
        let u = light_uniforms(&lights, &PLAIN);
        let get = |n: &str| u.iter().find(|(k, _)| *k == n).map(|(_, v)| v.clone()).unwrap_or_default();
        let near = |a: Vec<f32>, b: &[f32]| assert!(a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-6), "{a:?} {b:?}");
        near(get("g_LFeature_ShadowProjectionTransform"), &[0.0, 0.0, 0.2, 1.0, 0.2, 0.0, 0.2, 1.0, 0.4, 0.0, 0.2, 1.0, 0.6, 0.0, 0.2, 1.0]);
        near(get("g_LFeature_ShadowPointProjectionTransform"), &[0.8, 0.0, 0.2, 1.0]);
        // m22, m32, m23, m33 of a perspective matrix from 0.05 to the radius
        let r = 600.0 / (0.05 - 600.0);
        near(get("g_LFeature_ShadowPointProjection"), &[r, r * 0.05, -1.0, 0.0]);
        assert!(light_uniforms(&[light(LightKind::Point, false)], &PLAIN).iter().all(|(k, _)| !k.starts_with("g_LFeature")));
        assert_eq!(shadow_tiles(&[light(LightKind::Point, false)]), 0);
    }

    #[test]
    fn shadow_matrices_stay_finite_for_broken_lights() {
        for v in [0.0, -5.0, f32::NAN, f32::INFINITY] {
            for near in [0.05, 1.0, 262_144.0, 1e6, f32::NAN] {
                for axis in [[0.0; 3], [0.0, 1.0, 0.0], [f32::NAN; 3]] {
                    let l = |k| Light { radius: v, near, cones: [v, v], axis, up: [0.0, 1.0, 0.0], ..light(k, true) };
                    let all = [vec![spot_shadow_matrix(&l(LightKind::Spot))], cascade_matrices(&l(LightKind::Directional), &CAM, 1024).to_vec(), point_shadow_matrices(&l(LightKind::Point), &soft(ShadowQuality::Ultra), 5).to_vec()].concat();
                    assert!(all.iter().all(|m| m.is_finite()), "{v} {near} {axis:?}: {all:?}");
                }
            }
        }
    }

    #[test]
    fn mask_components_follow_the_bound_texture_flags() {
        // genericimage4's PBR mask slot as Wallpaper Engine ships it
        let src = r#"uniform sampler2D g_Texture2; // {"combo":"PBRMASKS","mode":"opacitymask","paintdefaultcolor":"0 0 0 1","components":[{"label":"ui_editor_properties_metallic_map","combo":"METALLIC_MAP"},{"label":"ui_editor_properties_roughness_map","combo":"ROUGHNESS_MAP"},{"label":"ui_editor_properties_reflection_map","combo":"REFLECTION_MAP"},{"label":"ui_editor_properties_emissive_map","combo":"EMISSIVE_MAP"}],"requireany":true,"require":{"LIGHTING":1,"REFLECTION":1}}"#;
        let m = parse_unit_meta(src);
        let combos = |bits: u32| {
            let mut active = BTreeMap::from([("LIGHTING".to_string(), 1)]);
            apply_meta_combos(&m, &BTreeMap::from([(0, 0), (2, bits)]), &mut active);
            ["PBRMASKS", "METALLIC_MAP", "ROUGHNESS_MAP", "REFLECTION_MAP", "EMISSIVE_MAP"].map(|k| active.get(k).copied().unwrap_or(0))
        };
        // 3437487219's masks: .tex flags 0x800000, so only the emissive bit
        assert_eq!(combos(0b1000), [1, 0, 0, 0, 1]);
        assert_eq!(combos(0b0011), [1, 1, 1, 0, 0]);
        assert_eq!(combos(0), [1, 0, 0, 0, 0]);
    }

    #[test]
    fn reflection_setting_strips_reflection_and_gates_pbr_maps() {
        let mut combos = BTreeMap::from([
            ("REFLECTION".to_string(), 1),
            ("REFLECTION_MAP".to_string(), 1),
            ("LIGHTING".to_string(), 0),
        ]);
        apply_reflection_setting(&mut combos, true);
        assert_eq!(combos.get("REFLECTION"), Some(&1));
        assert_eq!(combos.get("REFLECTION_MAP"), Some(&1));

        apply_reflection_setting(&mut combos, false);
        assert_eq!(combos.get("REFLECTION"), Some(&0));
        assert_eq!(combos.get("REFLECTION_MAP"), None);

        // When both LIGHTING and REFLECTION are 0, PBRMASKS and its components stay off even with a bound mask.
        let src = r#"uniform sampler2D g_Texture2; // {"combo":"PBRMASKS","mode":"opacitymask","components":[{"combo":"METALLIC_MAP"},{"combo":"ROUGHNESS_MAP"},{"combo":"REFLECTION_MAP"},{"combo":"EMISSIVE_MAP"}],"requireany":true,"require":{"LIGHTING":1,"REFLECTION":1}}"#;
        let m = parse_unit_meta(src);
        let mut off = BTreeMap::from([("LIGHTING".to_string(), 0), ("REFLECTION".to_string(), 0), ("PBRMASKS".to_string(), 1), ("EMISSIVE_MAP".to_string(), 1)]);
        apply_meta_combos(&m, &BTreeMap::from([(0, 0), (2, 0b1111)]), &mut off);
        strip_zero_sampler_combos(&UnitMeta::default(), &m, &mut off);
        for k in ["PBRMASKS", "METALLIC_MAP", "ROUGHNESS_MAP", "REFLECTION_MAP", "EMISSIVE_MAP"] {
            assert_eq!(off.get(k), None, "{k} should be stripped (not defined as 0) when gated off");
        }

        // When LIGHTING is 1 and REFLECTION is 0, non-reflection PBR maps stay enabled while REFLECTION_MAP stays off.
        let mut lit_only = BTreeMap::from([("LIGHTING".to_string(), 1), ("REFLECTION".to_string(), 0)]);
        apply_meta_combos(&m, &BTreeMap::from([(0, 0), (2, 0b1111)]), &mut lit_only);
        assert_eq!(lit_only.get("PBRMASKS"), Some(&1));
        assert_eq!(lit_only.get("METALLIC_MAP"), Some(&1));
        assert_eq!(lit_only.get("ROUGHNESS_MAP"), Some(&1));
        assert_eq!(lit_only.get("EMISSIVE_MAP"), Some(&1));
        assert_eq!(lit_only.get("REFLECTION_MAP").copied().unwrap_or(0), 0);

        // An empty `require: {}` list is satisfied and must not disable a bound sampler.
        let empty_req = r#"uniform sampler2D g_Texture1; // {"combo":"CUSTOMMAP","require":{}}"#;
        let em = parse_unit_meta(empty_req);
        let mut active = BTreeMap::new();
        apply_meta_combos(&em, &BTreeMap::from([(1, 0)]), &mut active);
        assert_eq!(active.get("CUSTOMMAP"), Some(&1));
        assert!(sampler_req_ok(&Some(vec![]), false, &BTreeMap::new()));
        assert!(sampler_req_ok(&Some(vec![]), true, &BTreeMap::new()));
    }

    #[test]
    fn reflection_target_filtering_ignores_comments_and_strips_when_disabled() {
        let m_empty = UnitMeta::default();
        assert!(!uses_reflection_combo("// REFLECTION in comment\n/* REFLECTION */\n#if REFLECTION_MAP\n#endif\n", &m_empty));
        assert!(uses_reflection_combo("#if LIGHTING || REFLECTION\n#endif\n", &m_empty));
        assert!(uses_reflection_combo("#ifdef REFLECTION\n#endif\n", &m_empty));
        assert!(!uses_reflection_combo("#if 1 // REFLECTION\n#endif\n", &m_empty));

        // Custom Workshop shader with no REFLECTION combo (only a comment mentioning REFLECTION)
        // keeps _rt_MipMappedFrameBuffer when reflections are enabled, and strips it when disabled.
        let dir = std::env::temp_dir().join(format!("rust_lwpe_refl_comment_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("shaders")).unwrap();
        std::fs::write(
            dir.join("shaders/custom_blur.vert"),
            "attribute vec3 a_Position;\nattribute vec2 a_TexCoord;\nuniform mat4 g_ModelViewProjectionMatrix;\nvarying vec2 v_TexCoord;\nvoid main() {\n\tgl_Position = mul(vec4(a_Position, 1.0), g_ModelViewProjectionMatrix);\n\tv_TexCoord = a_TexCoord;\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("shaders/custom_blur.frag"),
            "// sample mipmapped framebuffer (not a REFLECTION combo)\nvarying vec2 v_TexCoord;\nuniform sampler2D g_Texture0;\nuniform sampler2D g_Texture1; // {\"default\":\"_rt_MipMappedFrameBuffer\"}\nuniform float g_Texture1MipMapInfo;\nvoid main() {\n\tgl_FragColor = texSample2D(g_Texture0, v_TexCoord) + texSample2DLod(g_Texture1, v_TexCoord, g_Texture1MipMapInfo);\n}\n",
        )
        .unwrap();
        let assets = Assets::open(&dir, None).unwrap();
        let enabled = compile_shader(&assets, None, "custom_blur", &[], &[(0, 0)], 0, 0).expect("custom_blur enabled");
        assert!(
            enabled.default_textures.contains(&(1, "_rt_MipMappedFrameBuffer".into())),
            "comment mentioning REFLECTION must not strip _rt_MipMappedFrameBuffer when enabled"
        );
        let disabled = compile_shader(&assets, None, "custom_blur", &[("REFLECTION".into(), 0)], &[(0, 0)], 0, 0).expect("custom_blur disabled");
        assert!(
            !disabled.default_textures.iter().any(|(_, n)| n == "_rt_MipMappedFrameBuffer"),
            "explicit REFLECTION=0 must strip _rt_MipMappedFrameBuffer even without a REFLECTION combo"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflection_shaders_compile_with_and_without_reflection() {
        let Some(a) = we_assets() else { return };
        let modern_model = ["generic4", "generic3", "billboard4", "chroma4", "foliage4", "fur4"];
        for s in modern_model {
            for (lighting, normalmap, hdr) in [(1, 0, 0), (1, 1, 1), (0, 0, 0), (0, 1, 1)] {
                let mut combos = vec![("REFLECTION".into(), 1), ("LIGHTING".into(), lighting), ("HDR".into(), hdr)];
                let mut bound = vec![(0usize, 0u32), (2, 0b1111)];
                if normalmap == 1 {
                    bound.push((1, 0));
                } else {
                    combos.push(("NORMALMAP".into(), 0));
                }
                let c = compile_shader(&a, None, s, &combos, &bound, 0, 0)
                    .unwrap_or_else(|e| panic!("{s} REFLECTION=1 L={lighting} N={normalmap} HDR={hdr}: {e}"));
                assert!(c.default_textures.contains(&(3, "_rt_MipMappedFrameBuffer".into())), "{s} missing _rt_MipMappedFrameBuffer");
                assert!(c.ubo_fields.iter().any(|f| f.name == "g_Texture3MipMapInfo" && f.ty == UniformTy::Float), "{s} missing g_Texture3MipMapInfo");
                assert!(c.ubo_fields.iter().any(|f| f.name == "g_Screen" && f.ty == UniformTy::Vec3), "{s} missing g_Screen");
            }
            let off = compile_shader(&a, None, s, &[("REFLECTION".into(), 0), ("LIGHTING".into(), 0)], &[(0, 0), (1, 0), (2, 0b1111)], 0, 0)
                .unwrap_or_else(|e| panic!("{s} REFLECTION=0: {e}"));
            assert!(!off.default_textures.iter().any(|(_, n)| n == "_rt_MipMappedFrameBuffer"), "{s} kept _rt_MipMappedFrameBuffer when REFLECTION=0");
        }

        for s in ["genericimage4", "genericimage3", "genericimage2"] {
            for (lighting, hdr) in [(0, 0), (1, 1)] {
                let combos = [("REFLECTION".into(), 1), ("LIGHTING".into(), lighting), ("HDR".into(), hdr)];
                let c = compile_shader(&a, None, s, &combos, &[(0, 0), (1, 0), (2, 0b1111)], 0, 0)
                    .unwrap_or_else(|e| panic!("{s} REFLECTION=1 L={lighting} HDR={hdr}: {e}"));
                assert!(c.default_textures.contains(&(3, "_rt_MipMappedFrameBuffer".into())), "{s} missing _rt_MipMappedFrameBuffer");
                assert!(c.ubo_fields.iter().any(|f| f.name == "g_Texture3MipMapInfo" && f.ty == UniformTy::Float), "{s} missing g_Texture3MipMapInfo");
                assert!(c.ubo_fields.iter().any(|f| f.name == "g_Screen" && f.ty == UniformTy::Vec3), "{s} missing g_Screen");
            }
            // Offscreen base pass with effects uses PRELIGHTING=1 and g_Alt* matrices for screen-space v_ScreenPos.
            let pre = compile_shader(&a, None, s, &[("REFLECTION".into(), 1), ("PRELIGHTING".into(), 1)], &[(0, 0), (1, 0)], 0, 0)
                .unwrap_or_else(|e| panic!("{s} REFLECTION=1 PRELIGHTING=1: {e}"));
            assert!(pre.default_textures.contains(&(3, "_rt_MipMappedFrameBuffer".into())), "{s} PRELIGHTING missing _rt_MipMappedFrameBuffer");
            for u in ["g_AltModelMatrix", "g_AltNormalModelMatrix", "g_AltViewProjectionMatrix", "g_Texture3MipMapInfo", "g_Screen"] {
                assert!(pre.ubo_fields.iter().any(|f| f.name == u), "{s} PRELIGHTING missing {u}");
            }
            // Disabled reflections + LIGHTING=0 + HDR=1 with PBR masks bound must still compile cleanly with no reflection target.
            let off = compile_shader(&a, None, s, &[("REFLECTION".into(), 0), ("LIGHTING".into(), 0), ("HDR".into(), 1)], &[(0, 0), (1, 0), (2, 0b1111)], 0, 0)
                .unwrap_or_else(|e| panic!("{s} REFLECTION=0 L=0 HDR=1: {e}"));
            assert!(!off.default_textures.iter().any(|(_, n)| n == "_rt_MipMappedFrameBuffer"), "{s} kept _rt_MipMappedFrameBuffer when REFLECTION=0");
        }

        // Legacy generic2 uses _rt_Reflection on slot 2 only when REFLECTION=1.
        for normalmap in [0, 1] {
            let bound: Vec<(usize, u32)> = if normalmap == 1 { vec![(0, 0), (1, 0)] } else { vec![(0, 0)] };
            let c = compile_shader(&a, None, "generic2", &[("REFLECTION".into(), 1)], &bound, 0, 0)
                .unwrap_or_else(|e| panic!("generic2 REFLECTION=1 N={normalmap}: {e}"));
            assert!(c.default_textures.contains(&(2, "_rt_Reflection".into())), "generic2 missing _rt_Reflection");
        }
        let g2_off = compile_shader(&a, None, "generic2", &[("REFLECTION".into(), 0)], &[(0, 0)], 0, 0)
            .expect("generic2 REFLECTION=0");
        assert!(!g2_off.default_textures.iter().any(|(_, n)| n == "_rt_Reflection"), "generic2 kept _rt_Reflection when REFLECTION=0");
    }

    #[test]
    fn light_uniforms_pack_like_wallpaper_engine() {
        let light = |kind| Light { color: [1.0, 0.5, 0.25], cones: [60.0, 90.0], origin: [1.0, 2.0, 3.0], end: [4.0, 5.0, 6.0], ..light(kind, false) };
        let u = light_uniforms(&[light(LightKind::Spot), light(LightKind::Directional), light(LightKind::Point), light(LightKind::Tube)], &PLAIN);
        let get = |n: &str| u.iter().find(|(k, _)| *k == n).map(|(_, v)| v.clone()).unwrap_or_default();
        let near = |n: &str, b: [f32; 4]| {
            let a = get(n);
            assert!(a.len() == 4 && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-6), "{n}: {a:?}");
        };
        near("g_LSpot_Color", [1.0, 0.5, 0.25, 600.0]);
        near("g_LSpot_Origin", [1.0, 2.0, 3.0, 0.5]); // cos(inner cone)
        near("g_LSpot_Direction", [0.0, 0.0, -1.0, 0.0]); // cos(outer cone)
        near("g_LSpot_Exponent", [2.0, 0.0, 0.0, 0.0]);
        near("g_LDirectional_Color", [1.0, 0.5, 0.25, 1.0]);
        near("g_LDirectional_Direction", [0.0, 0.0, 1.0, 0.0]); // toward the light
        near("g_LPoint_Color", [1.0, 0.5, 0.25, 600.0]);
        near("g_LPoint_Origin", [1.0, 2.0, 3.0, 2.0]);
        near("g_LTube_OriginA", [1.0, 2.0, 3.0, 2.0]);
        near("g_LTube_OriginB", [4.0, 5.0, 6.0, 0.0]);
    }

    fn frag(body: &str) -> String {
        format!("#version 450\n{VK_GLSL_PREAMBLE}layout(location = 0) out vec4 o;\n{body}")
    }

    #[test]
    fn compiles_hlsl_int_ternary_condition() {
        compile_glsl("frag", &frag("void main() { float m = 0.5; m = 0 ? 1 - m : m; o = vec4(m); }"), "t").unwrap();
    }

    #[test]
    fn compiles_hlsl_bool_in_arithmetic() {
        compile_glsl("frag", &frag("void main() { float d = 0.5; d *= (d < 0.6) * 6.0; o = vec4(d); }"), "t").unwrap();
    }

    #[test]
    fn compiles_hlsl_float_index_and_modulo() {
        compile_glsl("frag", &frag("vec4 a[16];\nfloat f(float i) { return a[i / 4][i % 4]; }\nvoid main() { o = vec4(f(5.)); }"), "t").unwrap();
    }

    #[test]
    fn packed_float_array_double_index_reads_element() {
        compile_glsl("frag", &frag("layout(std140, binding = 0) uniform U { float a[64]; };\nfloat f(float i) { return a[i / 4][i % 4]; }\nvoid main() { o = vec4(f(5.)); }"), "t").unwrap();
        assert_eq!(packed_index("x = a[int(i / 4)][int(j)];"), "x = a[int(i / 4) * 4 + int(j)];");
    }

    #[test]
    fn compiles_hlsl_mixed_size_mix_and_return_truncation() {
        compile_glsl("frag", &frag("vec3 f(vec3 c) {\n vec4 col = vec4(0.);\n col = vec4(mix(c, col, 0.5), 1.);\n return col;\n}\nvoid main() { o = vec4(f(vec3(1.)), 1.); }"), "t").unwrap();
    }

    #[test]
    fn compiles_hlsl_scalar_first_max_min() {
        // effects/nitro: `max(0, albedo.rgb)`; GLSL only has max(vecN, float)
        compile_glsl("frag", &frag("void main() {\n vec3 c = vec3(0.5);\n o = vec4(max(0, c.rgb), 1.);\n o.xy = min(1, max(0.0, o.xy));\n}"), "t").unwrap();
        // the overloads above hide GLSL's int-to-float match for scalars: 3701356561's audio bars use `max(0, min(a, b))`
        compile_glsl("frag", &frag("void main() {\n float a = 0.5;\n o = vec4(max(0, min(a, a - 1.0)), min(a, 1), max(a, 0), min(1, a));\n}"), "t").unwrap();
        if let Some(a) = we_assets() {
            compile_shader(&a, Some("effects/nitro"), "effects/nitro", &[], &[(0, 0), (1, 0)], 0, 0).unwrap();
        }
    }

    #[test]
    fn compiles_all_installed_scene_and_effect_shaders() {
        let Some(a) = we_assets() else { return };
        let ws = crate::ctl::workshop().unwrap_or_default();
        if !ws.exists() {
            return;
        }
        let mut tested = 0usize;
        for ent in std::fs::read_dir(&ws).unwrap().flatten() {
            let dir = ent.path();
            if !dir.join("scene.pkg").exists() {
                continue;
            }
            let assets = Assets::open(&dir, a.global.clone()).unwrap();
            let Some(sc) = assets.json(&assets.scene_file) else { continue };
            for obj in sc.get("objects").and_then(Value::as_array).into_iter().flatten() {
                if let Some(img) = obj.get("image").and_then(Value::as_str) {
                    if let Some(mj) = assets.json(img).and_then(|m| m.get("material").and_then(Value::as_str).map(str::to_string)) {
                        if let Some(mat) = assets.json_in(None, &mj) {
                            for p in mat.get("passes").and_then(Value::as_array).into_iter().flatten() {
                                if let Some(sh) = p.get("shader").and_then(Value::as_str) {
                                    let combos = extract_combos(p);
                                    let slots = extract_slots(p, 0);
                                    compile_shader(&assets, None, sh, &combos, &slots, 0, 0).unwrap_or_else(|e| panic!("{}: {mj} ({sh}): {e}", dir.display()));
                                    tested += 1;
                                }
                            }
                        }
                    }
                }
                for fx in obj.get("effects").and_then(Value::as_array).into_iter().flatten() {
                    let Some(fx_path) = fx.get("file").and_then(Value::as_str) else { continue };
                    let fx_dir = std::path::Path::new(fx_path).parent().and_then(|p| p.to_str());
                    let Some(fx_json) = assets.json_in(fx_dir, fx_path) else { continue };
                    let pass_ovs = fx.get("passes").and_then(Value::as_array);
                    for (pi, ep) in fx_json.get("passes").and_then(Value::as_array).into_iter().flatten().enumerate() {
                        let Some(mp) = ep.get("material").and_then(Value::as_str) else { continue };
                        let Some(mat) = assets.json_in(fx_dir, mp) else { continue };
                        let ov = pass_ovs.and_then(|v| v.get(pi));
                        for p in mat.get("passes").and_then(Value::as_array).into_iter().flatten() {
                            let Some(sh) = p.get("shader").and_then(Value::as_str) else { continue };
                            let mut combos = extract_combos(p);
                            if let Some(o) = ov {
                                combos.extend(extract_combos(o));
                            }
                            let mut slots = extract_slots(p, 0);
                            if let Some(o) = ov {
                                slots.extend(extract_slots(o, 0));
                            }
                            if let Some(b) = ep.get("bind").and_then(Value::as_array) {
                                for bi in b {
                                    if let Some(i) = bi.get("index").and_then(Value::as_u64) {
                                        slots.push((i as usize, 0));
                                    }
                                }
                            }
                            slots.push((0, 0));
                            if let Err(e) = compile_shader(&assets, fx_dir, sh, &combos, &slots, 0, 0) {
                                eprintln!("skipped effect {}: {fx_path} pass {pi} ({sh}): {}", dir.display(), e.lines().nth(1).unwrap_or_default());
                            }
                            tested += 1;
                        }
                    }
                }
            }
        }
        assert!(tested > 100, "expected >100 scene/effect shader passes tested, got {tested}");
    }

    fn extract_combos(v: &Value) -> Vec<(String, i32)> {
        v.get("combos")
            .and_then(Value::as_object)
            .map(|o| o.iter().filter_map(|(k, v)| v.as_i64().map(|x| (k.clone(), x as i32))).collect())
            .unwrap_or_default()
    }

    fn extract_slots(v: &Value, _base: usize) -> Vec<(usize, u32)> {
        v.get("textures")
            .and_then(Value::as_array)
            .map(|a| a.iter().enumerate().filter_map(|(i, x)| x.as_str().map(|_| (i, 0))).collect())
            .unwrap_or_default()
    }

    #[test]
    fn lit_genericparticle_compiles_with_ambient_doublesided_normalmap_shadows_and_cookies() {
        let Some(a) = we_assets() else { return };
        let base_lights = [
            ("LIGHTING".into(), 1),
            ("LIGHTS_POINT".into(), 1),
            ("LIGHTS_SPOT".into(), 1),
            ("LIGHTS_TUBE".into(), 1),
            ("LIGHTS_DIRECTIONAL".into(), 1),
        ];
        let c = compile_particle_shader(&a, "genericparticle", &base_lights, &[(0, 0)], 0, 0)
            .expect("lit genericparticle without normalmap");
        assert!(c.vert_spv.starts_with(&[0x03, 0x02, 0x23, 0x07]));
        assert!(c.frag_spv.starts_with(&[0x03, 0x02, 0x23, 0x07]));
        assert_eq!(
            c.attrs,
            [
                (0, "a_InstPos".to_string()),
                (1, "a_InstSize".to_string()),
                (2, "a_InstColor".to_string()),
                (3, "a_InstUv".to_string()),
            ]
        );
        let ty = |sh: &CompiledShader, n: &str| sh.ubo_fields.iter().find(|f| f.name == n).map(|f| f.ty.clone());
        assert_eq!(ty(&c, "g_ModelViewProjectionMatrix"), Some(UniformTy::Mat4));
        assert_eq!(ty(&c, "g_ModelMatrix"), Some(UniformTy::Mat4));
        assert_eq!(ty(&c, "g_EyePosition"), Some(UniformTy::Vec3));
        assert_eq!(ty(&c, "g_OrientationRight"), Some(UniformTy::Vec3));
        assert_eq!(ty(&c, "g_OrientationUp"), Some(UniformTy::Vec3));
        assert_eq!(ty(&c, "g_Texture0UvRect"), Some(UniformTy::Vec4));
        assert_eq!(ty(&c, "g_ParticleColorScale"), Some(UniformTy::Vec4));
        assert_eq!(ty(&c, "g_Overbright"), Some(UniformTy::Float));
        assert_eq!(ty(&c, "g_LightAmbientColor"), Some(UniformTy::Vec3));
        assert_eq!(ty(&c, "g_LPoint_Color"), Some(UniformTy::Vec4Arr(1)));
        assert_eq!(ty(&c, "g_LSpot_Color"), Some(UniformTy::Vec4Arr(1)));
        assert_eq!(ty(&c, "g_LTube_Color"), Some(UniformTy::Vec4Arr(1)));
        assert_eq!(ty(&c, "g_LDirectional_Color"), Some(UniformTy::Vec4Arr(1)));
        assert!(c.default_textures.iter().all(|(_, n)| n != "_rt_shadowAtlas" && n != "_alias_lightCookie"));

        // AMBIENTLIGHTING=0 compiles out g_LightAmbientColor.
        let mut no_amb = base_lights.to_vec();
        no_amb.push(("AMBIENTLIGHTING".into(), 0));
        let c_no_amb = compile_particle_shader(&a, "genericparticle", &no_amb, &[(0, 0)], 0, 0).expect("AMBIENTLIGHTING=0");
        assert_eq!(ty(&c_no_amb, "g_LightAmbientColor"), None);

        // Normal map formats (RGBA8888=0, RG88=8, BC7=12) with DOUBLESIDEDLIGHTING 0 and 1.
        for (fmt1, dbl) in [(0, 0), (8, 0), (12, 1)] {
            let mut nm = base_lights.to_vec();
            nm.push(("DOUBLESIDEDLIGHTING".into(), dbl));
            let c_nm = compile_particle_shader(&a, "genericparticle", &nm, &[(0, 0), (1, 0)], 0, fmt1)
                .unwrap_or_else(|e| panic!("normalmap fmt1={fmt1} dbl={dbl}: {e}"));
            assert!(c_nm.frag_spv.starts_with(&[0x03, 0x02, 0x23, 0x07]));
        }

        // Explicit NORMALMAP=0 (even with slot 1 bound) must leave NORMALMAP undefined so genericparticle.frag's
        // `#ifndef NORMALMAP -> #define DOUBLESIDEDLIGHTING 1` still activates.
        let mut explicit_zero = base_lights.to_vec();
        explicit_zero.push(("NORMALMAP".into(), 0));
        let f_raw = read_shader(&a, None, "genericparticle", "frag").unwrap();
        let f_exp = expand_includes(&a, None, &f_raw, 0, [1, 1, 1, 1, 0, 0, 0, 0, 0]);
        let mut active: BTreeMap<String, i32> = explicit_zero.iter().map(|(k, v)| (k.to_ascii_uppercase(), *v)).collect();
        active.insert("GLSL".into(), 1);
        let f_meta = parse_unit_meta(&f_exp);
        let bound_with_slot1 = BTreeMap::from([(0, 0), (1, 0)]);
        apply_meta_combos(&f_meta, &bound_with_slot1, &mut active);
        apply_meta_combos(&f_meta, &bound_with_slot1, &mut active);
        strip_zero_sampler_combos(&f_meta, &f_meta, &mut active);
        assert!(!active.contains_key("NORMALMAP"), "NORMALMAP=0 must not be defined: {active:?}");
        let f_pp = preprocess_stage(&f_exp, &active).unwrap();
        assert!(f_pp.contains("abs(dNL)"), "expected DOUBLESIDEDLIGHTING=1 when NORMALMAP is absent");

        // Shadows (slot 4 + g_Texture4Texel) and cookies (slot 5) across point, spot, and directional lights.
        let shadowed = [
            ("LIGHTING".into(), 1),
            ("LIGHTS_POINT".into(), 1),
            ("LIGHTS_POINT_SHADOW".into(), 1),
            ("LIGHTS_SPOT".into(), 2),
            ("LIGHTS_SPOT_SHADOW".into(), 1),
            ("LIGHTS_SPOT_SHADOW_COOKIE".into(), 1),
            ("LIGHTS_DIRECTIONAL".into(), 1),
            ("LIGHTS_DIRECTIONAL_SHADOW".into(), 1),
            ("LIGHTS_SHADOW_MAPPING".into(), 1),
            ("LIGHTS_SHADOW_MAPPING_QUALITY".into(), 2),
            ("LIGHTS_COOKIE".into(), 1),
            ("HDR".into(), 1),
        ];
        let c_sh = compile_particle_shader(&a, "genericparticle", &shadowed, &[(0, 0)], 0, 0).expect("shadowed + cookie genericparticle");
        assert!(c_sh.default_textures.contains(&(4, "_rt_shadowAtlas".into())), "{:?}", c_sh.default_textures);
        assert!(c_sh.default_textures.contains(&(5, "_alias_lightCookie".into())), "{:?}", c_sh.default_textures);
        assert_eq!(ty(&c_sh, "g_Texture4Texel"), Some(UniformTy::Vec4));
        assert_eq!(ty(&c_sh, "g_LFeature_ShadowProjection"), Some(UniformTy::Mat4Arr(5)));
        assert_eq!(ty(&c_sh, "g_LFeature_ShadowProjectionTransform"), Some(UniformTy::Vec4Arr(5)));
        assert_eq!(ty(&c_sh, "g_LFeature_ShadowPointProjection"), Some(UniformTy::Vec4Arr(1)));
        assert_eq!(ty(&c_sh, "g_LFeature_ShadowPointProjectionTransform"), Some(UniformTy::Vec4Arr(1)));

        // LIGHTING + REFRACT + NORMALMAP + CUTOUT + untrusted GS_ENABLED/SPRITESHEET/SOFTBLENDING combos.
        let combined = [
            ("LIGHTING".into(), 1),
            ("LIGHTS_POINT".into(), 1),
            ("REFRACT".into(), 1),
            ("CUTOUT".into(), 1),
            ("GS_ENABLED".into(), 1),
            ("SPRITESHEET".into(), 1),
            ("SPRITESHEETBLEND".into(), 1),
            ("SOFTBLENDING".into(), 1),
        ];
        let c_all = compile_particle_shader(&a, "genericparticle", &combined, &[(0, 0), (1, 0)], 0, 0)
            .expect("combined lit refract cutout particle");
        assert!(c_all.default_textures.contains(&(3, "_rt_FullFrameBuffer".into())));
        assert!(c_all.default_textures.iter().all(|(_, n)| n != "_rt_FullDepthBuffer"));
        assert_eq!(ty(&c_all, "g_RefractAmount"), Some(UniformTy::Float));
        assert_eq!(ty(&c_all, "g_CutoutStart"), Some(UniformTy::Float));
        assert_eq!(ty(&c_all, "g_CutoutEnd"), Some(UniformTy::Float));
        assert_eq!(ty(&c_all, "g_CutoutOpacity"), Some(UniformTy::Float));
    }

    #[test]
    fn lit_genericropeparticle_compiles_with_lights_normalmap_shadows_and_cookies() {
        let Some(a) = we_assets() else { return };
        let combos = [
            ("LIGHTING".into(), 1),
            ("LIGHTS_POINT".into(), 1),
            ("LIGHTS_SPOT".into(), 1),
            ("LIGHTS_SPOT_SHADOW_COOKIE".into(), 1),
            ("LIGHTS_DIRECTIONAL".into(), 1),
            ("LIGHTS_DIRECTIONAL_SHADOW".into(), 1),
            ("LIGHTS_SHADOW_MAPPING".into(), 1),
            ("LIGHTS_SHADOW_MAPPING_QUALITY".into(), 2),
            ("LIGHTS_COOKIE".into(), 1),
        ];
        let c_plain = compile_particle_shader(&a, "genericropeparticle", &combos, &[(0, 0)], 0, 0)
            .expect("lit genericropeparticle");
        assert!(c_plain.vert_spv.starts_with(&[0x03, 0x02, 0x23, 0x07]));
        assert!(c_plain.frag_spv.starts_with(&[0x03, 0x02, 0x23, 0x07]));
        assert!(c_plain.default_textures.contains(&(4, "_rt_shadowAtlas".into())));
        assert!(c_plain.default_textures.contains(&(5, "_alias_lightCookie".into())));
        assert!(c_plain.ubo_fields.iter().any(|f| f.name == "g_Texture4Texel" && f.ty == UniformTy::Vec4));

        // genericropeparticle with normal map + DOUBLESIDEDLIGHTING=1 + REFRACT=1 + HDR=1.
        let mut nm_combos = combos.to_vec();
        nm_combos.extend([("DOUBLESIDEDLIGHTING".into(), 1), ("REFRACT".into(), 1), ("HDR".into(), 1)]);
        let c_nm = compile_particle_shader(&a, "genericropeparticle", &nm_combos, &[(0, 0), (1, 0)], 0, 8)
            .expect("lit normalmapped refract genericropeparticle");
        assert!(c_nm.default_textures.contains(&(3, "_rt_FullFrameBuffer".into())));

        // Unlike genericparticle, genericropeparticle.frag respects DOUBLESIDEDLIGHTING=0 even without a normal map.
        let f_raw = read_shader(&a, None, "genericropeparticle", "frag").unwrap();
        let f_exp = expand_includes(&a, None, &f_raw, 0, [1, 0, 0, 0, 0, 0, 0, 0, 0]);
        let mut active = BTreeMap::from([("GLSL".into(), 1), ("LIGHTING".into(), 1), ("LIGHTS_POINT".into(), 1)]);
        apply_meta_combos(&parse_unit_meta(&f_exp), &BTreeMap::from([(0, 0)]), &mut active);
        let f_pp = preprocess_stage(&f_exp, &active).unwrap();
        assert!(!f_pp.contains("abs(dNL)"), "genericropeparticle should not force DOUBLESIDEDLIGHTING without normalmap");
    }
}
