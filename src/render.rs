//! Scene renderer: WE GLSL material & effect passes, offscreen ping-pong/FBOs,
//! `_rt_FullFrameBuffer` snapshots, and instanced sprite/trail/refract particles.

use crate::audio::{AudioInputSettings, AudioMonitor};
use crate::mdl;
use crate::media::{self, MediaEvent, MediaInfo};
use crate::particles::{self, Inst, ParticleEvent, Sim};
use crate::scene::{self, Assets, Blend, Bloom, HdrBloom, Layer, Light, LightKind, Material, ModelMesh, ParticleChild, ParticleChildKind, Scene, ShadowQuality, SsaoQuality, Xform};
use crate::script::{AnimPatch, LightPatch, MODEL_VERTEX_FLOATS, ModelLayer, ScriptPatch, ScriptRuntime, SoundCmd, SoundPatch, VideoCmd};
use crate::shader::{self, CompiledShader, ShadowMaps, UboField, UniformTy};
use crate::tex::{self, Format, TextureResolution};
use crate::text;
use crate::timeline::Player;
use crate::video::{self, VideoPlayer};
use crate::vk::{self as gvk, Gpu, Msaa, R, Texture};
use ash::vk;
use glam::{Mat3, Mat4, Vec3, Vec4};
use serde_json::Value;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::mpsc::Receiver;
use std::sync::atomic::Ordering;

const VERT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/quad.vert.spv"));
const FRAG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/quad.frag.spv"));
const REFRACT_VERT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/refract.vert.spv"));
const REFRACT_FRAG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/refract.frag.spv"));
const VIDEO_VERT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/video.vert.spv"));
const BLOOM_FRAG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bloom.frag.spv"));
const VIDEO_FRAG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/video.frag.spv"));
const SHADOW_VERT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/shadow.vert.spv"));
const SHADOW_SKINNED_VERT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/shadow_skinned.vert.spv"));
const SHADOW_IMAGE_VERT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/shadow_image.vert.spv"));
const SHADOW_IMAGE_FRAG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/shadow_image.frag.spv"));
const TRANSITION_FRAG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/transition.frag.spv"));
const INST_BYTES: u64 = 64;
const MAX_PARTICLE_INSTANCES: usize = 20_000;
const MAX_EVENT_POOL: usize = 16;
const TEXTURE_SLOTS: usize = 10;
/// `g_Texture0..9` plus dedicated `g_TextureSSAO` at `shader::SSAO_BINDING` (10).
const FX_SLOTS: usize = 11;

struct EventChild {
    id_prefix: u64,
    sim: Sim,
    parent_pid: Option<u64>,
    anchor: [f32; 3],
}

struct EventState {
    parent_draw: usize,
    kind: ParticleChildKind,
    system: Value,
    over: Value,
    maxcount: u32,
    probability: f32,
    child_xform: Xform,
    is_worldspace: bool,
    uses_cursor: bool,
    active: Vec<EventChild>,
    pool: Vec<Sim>,
    live_overrides: HashMap<String, [f32; 4]>,
    script_cps: [(Option<[f32; 3]>, Option<[f32; 3]>); 8],
    rng: u64,
    next_seed: u64,
    next_inst_id: u64,
    first_tick: bool,
}

impl EventState {
    fn spawn_one(&mut self, parent_pid: Option<u64>, anchor: [f32; 3]) {
        if self.active.len() >= self.maxcount as usize {
            return;
        }
        if self.probability < 1.0 && particles::rng_f32(&mut self.rng) > self.probability {
            return;
        }
        let id_prefix = self.next_inst_id;
        self.next_inst_id = (self.next_inst_id + 1) & 0xFFFF_FFFF;
        if self.next_inst_id == 0 {
            self.next_inst_id = 1;
        }
        let seed = self.next_seed;
        self.next_seed = self.next_seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut sim = if let Some(mut s) = self.pool.pop() {
            s.reset_for_reuse(seed);
            s
        } else {
            Sim::new(&self.system, &self.over, seed)
        };
        for (k, v) in &self.live_overrides {
            sim.set_override(k, *v);
        }
        for (idx, &(pos, angle)) in self.script_cps.iter().enumerate() {
            if pos.is_some() || angle.is_some() {
                sim.set_script_control_point(idx, pos, angle);
            }
        }
        sim.set_id_prefix(id_prefix);
        sim.set_spawn_scale(self.child_xform.scale);
        if self.is_worldspace {
            sim.set_origin_offset([
                anchor[0] + self.child_xform.origin[0],
                anchor[1] + self.child_xform.origin[1],
                anchor[2] + self.child_xform.origin[2],
            ]);
        }
        self.active.push(EventChild { id_prefix, sim, parent_pid, anchor });
    }

    fn to_parent_space(&self, anchor: [f32; 3], pos: [f32; 3]) -> [f32; 3] {
        event_to_parent(self.is_worldspace, self.child_xform, anchor, pos)
    }
}

fn event_to_parent(is_worldspace: bool, xf: Xform, anchor: [f32; 3], pos: [f32; 3]) -> [f32; 3] {
    if is_worldspace {
        pos
    } else {
        let (s, co) = xf.angle.sin_cos();
        let (px, py) = (pos[0] * xf.scale[0], pos[1] * xf.scale[1]);
        [anchor[0] + xf.origin[0] + px * co - py * s, anchor[1] + xf.origin[1] + px * s + py * co, anchor[2] + xf.origin[2] + pos[2] * xf.scale[2]]
    }
}

enum ParticleState {
    Single(Sim),
    Event(Box<EventState>),
}

impl ParticleState {
    fn pos_of(&self, id: u64) -> Option<[f32; 3]> {
        match self {
            ParticleState::Single(sim) => sim.pos_of(id),
            ParticleState::Event(ev) => {
                let prefix = id >> 32;
                let ch = ev.active.iter().find(|c| c.id_prefix == prefix)?;
                let p = ch.sim.pos_of(id)?;
                Some(ev.to_parent_space(ch.anchor, p))
            }
        }
    }

    fn live_events(&self) -> Vec<ParticleEvent> {
        match self {
            ParticleState::Single(sim) => sim.live_events(),
            ParticleState::Event(ev) => {
                let mut out = vec![];
                for ch in &ev.active {
                    out.extend(ch.sim.live_events().into_iter().map(|mut e| {
                        e.pos = ev.to_parent_space(ch.anchor, e.pos);
                        e
                    }));
                }
                out
            }
        }
    }

    fn set_override(&mut self, name: &str, v: [f32; 4]) {
        match self {
            ParticleState::Single(sim) => sim.set_override(name, v),
            ParticleState::Event(ev) => {
                ev.live_overrides.insert(name.to_string(), v);
                for ch in &mut ev.active {
                    ch.sim.set_override(name, v);
                }
                for s in &mut ev.pool {
                    s.set_override(name, v);
                }
            }
        }
    }

    fn set_script_control_point(&mut self, index: usize, pos: Option<[f32; 3]>, angle: Option<[f32; 3]>) {
        match self {
            ParticleState::Single(sim) => sim.set_script_control_point(index, pos, angle),
            ParticleState::Event(ev) => {
                if let Some(slot) = ev.script_cps.get_mut(index) {
                    if pos.is_some() {
                        slot.0 = pos;
                    }
                    if angle.is_some() {
                        slot.1 = angle;
                    }
                }
                for ch in &mut ev.active {
                    ch.sim.set_script_control_point(index, pos, angle);
                }
                for s in &mut ev.pool {
                    s.set_script_control_point(index, pos, angle);
                }
            }
        }
    }

    fn emit_burst(&mut self, count: u32) {
        match self {
            ParticleState::Single(sim) => sim.emit_burst(count),
            ParticleState::Event(ev) => {
                for ch in &mut ev.active {
                    ch.sim.emit_burst(count);
                }
            }
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Push {
    mvp: [f32; 16],
    uv: [f32; 4],
    color: [f32; 4],
    size: [f32; 2],
    extra: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct PosTex {
    pos: [f32; 3],
    uv: [f32; 2],
}

struct GpuTex {
    images: Vec<Texture>,
    quad_views: Vec<vk::ImageView>,
    sets: Vec<vk::DescriptorSet>,
    uv: [f32; 4],
    size: [f32; 2],
    /// `[alloc_w, alloc_h, real_w, real_h]` matching WE's `g_TextureKResolution`.
    res: [f32; 4],
    /// WE `common_fragment.h` format code (0=RGBA8, 4=DXT5, 6=DXT3, 7=DXT1, 8=RG88, 9=R8).
    fmt_code: i32,
    /// `.tex` flags from bit 20 up: bit i set means a PBR mask's component i is painted (wallpaper64.exe defines its combo).
    components: u32,
    frames: Vec<([f32; 4], f32, u32)>,
    /// Index into Renderer::samplers: bit 0 nearest, bit 1 clamp.
    sampler: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum TexRef {
    Asset(usize),
    FullFb,
    MipMappedFb,
    Reflection,
    FullDepth,
    Ssao,
    Scratch(u32, u32, usize),
    Named(String, u32, u32, vk::Format),
    ShadowAtlas,
    /// The atlas as plain depth values, which PCSS searches for blockers.
    ShadowAtlasRaw,
}

fn builtin_render_target_ref(name: &str) -> Option<TexRef> {
    match name {
        "_rt_FullFrameBuffer" => Some(TexRef::FullFb),
        "_rt_MipMappedFrameBuffer" => Some(TexRef::MipMappedFb),
        "_rt_Reflection" => Some(TexRef::Reflection),
        shader::FULL_DEPTH_TEX => Some(TexRef::FullDepth),
        shader::SSAO_TEX => Some(TexRef::Ssao),
        "_rt_shadowAtlas" => Some(TexRef::ShadowAtlas),
        shader::RAW_ATLAS => Some(TexRef::ShadowAtlasRaw),
        _ => None,
    }
}

/// Computes Wallpaper Engine 2.9.74's SSAO target dimensions `[ao_w, ao_h]` and `g_TextureSSAOTexel` /
/// `g_RenderVar1` `[ao_w, ao_h, stride_x, stride_y]` (`wallpaper64.exe` `0x140174bac..0x140174da8`):
/// half-resolution clamped to at least 2 px, aspect-preserving capped to `1280x720` landscape / `720x1280`
/// portrait below Ultra, and uncapped half-res at Ultra.
pub(crate) fn ssao_extent_and_texel(depth_w: u32, depth_h: u32, quality: SsaoQuality) -> ([u32; 2], [f32; 4]) {
    let dw = depth_w.max(1);
    let dh = depth_h.max(1);
    let (cap_w, cap_h) = if dw < dh { (720u32, 1280u32) } else { (1280u32, 720u32) };
    let mut ao_w = (dw / 2).max(2);
    let mut ao_h = (dh / 2).max(2);
    let mut stride_x = 2.0f32;
    let mut stride_y = 2.0f32;
    if quality < SsaoQuality::Ultra && (ao_w > cap_w || ao_h > cap_h) {
        let dw_f = dw as f32;
        let dh_f = dh as f32;
        let scale = (cap_w as f32 / dw_f).min(cap_h as f32 / dh_f);
        ao_w = ((scale * dw_f).round() as u32).max(2);
        ao_h = ((scale * dh_f).round() as u32).max(2);
        stride_x = dw_f / ao_w as f32;
        stride_y = dh_f / ao_h as f32;
    }
    let max_sx = (dw.max(2) - 1) as f32;
    let max_sy = (dh.max(2) - 1) as f32;
    ([ao_w, ao_h], [ao_w as f32, ao_h as f32, stride_x.min(max_sx), stride_y.min(max_sy)])
}

/// Computes WE 2.9.74's `g_DepthLinearizeParams` / `g_DepthLinearizeParamsPerspective` (`0x14017d810`)
/// for Vulkan `[0, 1]` clip depth (`a = 1.0, b = 0.0`):
/// `LinearizeSceneDepth(d) = (d * p33 - p32) / (d * p23 - p22) = eye_depth`.
pub(crate) fn depth_linearize_params(proj: Mat4) -> [f32; 4] {
    [proj.z_axis.w, -proj.z_axis.z, proj.w_axis.w, -proj.w_axis.z]
}

/// Projection parameters `g_RenderVar0 = (P00, P11, P20, P21)` passed to `ssao.frag` (`0x140174e22`).
/// With Vulkan `proj_3d`, `P11` is already negative (`-g`), so `uvToView = 2.0 / g_RenderVar0.xy`
/// under `GLSL=1` maps top-down framebuffer UV `(0..1)` directly to right-handed view space (`+Y` up).
pub(crate) fn ssao_proj_params(proj: Mat4) -> [f32; 4] {
    [proj.x_axis.x, proj.y_axis.y, proj.z_axis.x, proj.z_axis.y]
}

/// Orthographic depth linearization matching `ortho_depth()` (`eye_depth = d * 2 * ORTHO_Z`).
fn ortho_depth_linearize_params() -> [f32; 4] {
    [0.0, 1.0 / (2.0 * ORTHO_Z), 1.0, 0.0]
}

fn combos_soft_blend(combos: &[(String, i32)]) -> bool {
    combos.iter().any(|(k, v)| k.eq_ignore_ascii_case("SOFTBLENDING") && *v != 0)
}

fn material_uses_full_depth(m: &Material) -> bool {
    m.textures.iter().any(|t| t == shader::FULL_DEPTH_TEX) || combos_soft_blend(&m.combos)
}

/// Whether anything in a layer reads `_rt_FullDepthBuffer`, so the prepass has to fill it. Our particles draw without
/// soft blending, and only a texture they name themselves counts.
fn layer_uses_full_depth(l: &Layer, assets: &Assets, user_props: &HashMap<String, Value>) -> bool {
    let fx = |effects: &[scene::EffectSpec]| {
        effects.iter().flat_map(|e| &e.passes).any(|p| {
            material_uses_full_depth(&p.material)
                || combos_soft_blend(&p.combos)
                || p.textures.iter().chain(&p.binds).any(|(_, t)| t == shader::FULL_DEPTH_TEX)
        })
    };
    match l {
        Layer::Image(im) => {
            material_uses_full_depth(&im.material)
                || fx(&im.effects)
                || match &im.model {
                    Some(scene::Model { mesh: ModelMesh::File(path), .. }) => assets
                        .read(path)
                        .and_then(|b| mdl::inspect(&b).ok())
                        .is_some_and(|i| i.materials.iter().any(|p| scene::material(assets, p, user_props).is_some_and(|m| material_uses_full_depth(&m)))),
                    _ => false,
                }
        }
        Layer::Text(tx) => fx(&tx.effects),
        Layer::Particles(p) => p.material.as_ref().is_some_and(|m| m.textures.iter().any(|t| t == shader::FULL_DEPTH_TEX)),
    }
}

/// Whether a pass draws into the depth prepass: depth-tested and written surfaces whose every covered pixel is solid,
/// or cut out the way `compile_depth_prepass_frag` repeats.
fn in_depth_prepass(depth_cull: Option<(bool, bool, bool)>, blend: Blend, cut_out: bool, sh: &CompiledShader) -> bool {
    depth_cull.is_some_and(|(test, write, _)| test && write)
        && (cut_out || (blend == Blend::Opaque && !sh.frag_discards))
        && !sh.frag_writes_depth
}

fn mip_map_info(levels: u32) -> f32 {
    levels.saturating_sub(1) as f32
}

fn screen_uniform(w: u32, h: u32) -> [f32; 3] {
    let wf = w.max(1) as f32;
    let hf = h.max(1) as f32;
    [wf, hf, wf / hf]
}

fn reflection_blit_offsets(rect: vk::Rect2D, dst_w: u32, dst_h: u32) -> ([vk::Offset3D; 2], [vk::Offset3D; 2]) {
    let src = [
        vk::Offset3D { x: rect.offset.x, y: rect.offset.y, z: 0 },
        vk::Offset3D {
            x: rect.offset.x + rect.extent.width.max(1) as i32,
            y: rect.offset.y + rect.extent.height.max(1) as i32,
            z: 1,
        },
    ];
    let dst = [
        vk::Offset3D { x: 0, y: dst_h.max(1) as i32, z: 0 },
        vk::Offset3D { x: dst_w.max(1) as i32, y: 0, z: 1 },
    ];
    (src, dst)
}

/// Old image layout for a reflection snapshot target before transferring into it:
/// `UNDEFINED` on the first capture after allocation/resize, and `SHADER_READ_ONLY_OPTIMAL`
/// on every subsequent capture so back-to-back reflective draws synchronize WAR properly.
fn capture_old_layout(initialized: bool) -> vk::ImageLayout {
    if initialized { vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL } else { vk::ImageLayout::UNDEFINED }
}

/// Tracks whether a per-frame scene snapshot (`_rt_MipMappedFrameBuffer` / `_rt_Reflection`)
/// needs to be recaptured before a pass reads it.
///
/// Sibling submeshes of the same model/layer share a `draw_key` and reuse one snapshot; any
/// subsequent distinct layer or intervening non-reflective scene draw invalidates the snapshot.
#[derive(Default)]
struct SnapshotTracker {
    captured_for: Option<i64>,
}

impl SnapshotTracker {
    fn needs_capture(&self, draw_key: i64) -> bool {
        self.captured_for != Some(draw_key)
    }

    fn mark_captured(&mut self, draw_key: i64) {
        self.captured_for = Some(draw_key);
    }

    fn on_scene_write(&mut self, draw_key: i64, read_this_snapshot: bool) {
        if !(read_this_snapshot && self.captured_for == Some(draw_key)) {
            self.captured_for = None;
        }
    }
}

/// Whether pass `k` is an offscreen reflective base pass of an unskinned image shader that uses
/// WE's `PRELIGHTING=1` path (`g_AltModelMatrix` / `g_AltNormalModelMatrix` / `g_AltViewProjectionMatrix`)
/// so `v_ScreenPos` stays in screen space while `gl_Position` rasterizes into the scratch target.
fn should_use_prelighting(k: usize, is_mesh: bool, skinned: bool, dst: &PassDst, reflective: bool, passthrough: bool, shader: &str) -> bool {
    k == 0
        && !is_mesh
        && !skinned
        && !matches!(dst, PassDst::Scene)
        && reflective
        && !passthrough
        && matches!(shader.trim_start_matches("shaders/"), "genericimage2" | "genericimage3" | "genericimage4")
}

/// Orthographic view-projection with proper Z depth scale for 2D reflective layers so
/// `normalize(normal * mat3(g_ViewProjectionMatrix))` produces WE-scale XY normal offsets
/// instead of being squashed by `z = 1.0` (or collapsed to `0` by `flat_view`), while keeping
/// `gl_Position.z` inside Vulkan's `[0, 1]` range on both straight and tipped 2D cameras.
fn reflective_ortho_vp(vp: Mat4, scene: [f32; 2]) -> Mat4 {
    let z_range = if is_tipped(&vp) { ORTHO_Z.max(scene[0].hypot(scene[1])) } else { ORTHO_Z };
    Mat4::from_translation(Vec3::new(0.0, 0.0, 0.5)) * Mat4::from_scale(Vec3::new(1.0, 1.0, -0.5 / z_range)) * vp
}

#[derive(Clone, PartialEq, Eq)]
enum PassDst {
    Scene,
    Scratch(u32, u32, usize),
    Named(String, u32, u32, vk::Format),
}

struct DynUbo {
    mvp: Option<UboField>,
    mvp_inv: Option<UboField>,
    eff_mvp: Option<UboField>,
    vp: Option<UboField>,
    time: Option<UboField>,
    daytime: Option<UboField>,
    texel: Option<UboField>,
    texel_half: Option<UboField>,
    screen: Option<UboField>,
    tex0_rot: Option<UboField>,
    tex0_trans: Option<UboField>,
    alpha: Option<UboField>,
    user_alpha: Option<UboField>,
    color: Option<UboField>,
    color4: Option<UboField>,
    audio16_l: Option<UboField>,
    audio16_r: Option<UboField>,
    audio32_l: Option<UboField>,
    audio32_r: Option<UboField>,
    audio64_l: Option<UboField>,
    audio64_r: Option<UboField>,
    pointer: Option<UboField>,
    pointer_last: Option<UboField>,
    pointer_state: Option<UboField>,
    parallax: Option<UboField>,
    /// g_ModelMatrix, for lit/reflective passes and models only
    model: Option<UboField>,
    eye: Option<UboField>,
    normal: Option<UboField>,
    /// g_Alt* matrices for offscreen `PRELIGHTING=1` reflective base passes
    alt_model: Option<UboField>,
    alt_normal: Option<UboField>,
    alt_vp: Option<UboField>,
    /// g_ViewUp, g_ViewRight, g_ViewForward: the perspective camera's axes in world space
    view_up: Option<UboField>,
    view_right: Option<UboField>,
    view_forward: Option<UboField>,
    /// g_LFeature_ShadowProjection: cascades follow the camera
    shadow_proj: Option<UboField>,
    /// g_TextureSSAOTexel: `(ao_w, ao_h, stride_x, stride_y)` or zeroes when SSAO is inactive
    ssao_texel: Option<UboField>,
    /// g_DepthLinearizeParams and g_DepthLinearizeParamsPerspective (`common_depth.h`)
    depth_linearize: Option<UboField>,
    depth_linearize_persp: Option<UboField>,
}

impl DynUbo {
    fn has_audio(&self) -> bool {
        self.audio16_l.is_some()
            || self.audio16_r.is_some()
            || self.audio32_l.is_some()
            || self.audio32_r.is_some()
            || self.audio64_l.is_some()
            || self.audio64_r.is_some()
    }
}

struct VideoState {
    player: VideoPlayer,
    y_tex: Texture,
    uv_tex: Texture,
    stg_buf: vk::Buffer,
    stg_mem: vk::DeviceMemory,
    stg_ptr: *mut u8,
    y_sz: usize,
    uv_sz: usize,
    last_seq: u64,
    desc_set: vk::DescriptorSet,
}

struct VideoTex {
    st: VideoState,
    tex: usize,
    layer_ids: Vec<i64>,
    source: String,
    cached: bool,
    ready: bool,
    needs_frame: bool,
    paused: bool,
    looping: bool,
    rate: f32,
    size: [u32; 2],
    fps: f32,
    duration: f32,
    seek: f32,
    elapsed: f32,
    ended_fired: bool,
    convert: Option<(Child, PathBuf)>,
}

fn part_path(cache: &Path) -> PathBuf {
    cache.with_extension("part")
}

struct PuppetRig {
    mdl: mdl::Mdl,
    layers: Vec<mdl::AnimLayer>,
    vb: (vk::Buffer, vk::DeviceMemory),
    ib: (vk::Buffer, vk::DeviceMemory),
    index_count: u32,
    mesh_size: [f32; 2],
    f_bones: Option<UboField>,
    f_bones_alpha: Option<UboField>,
    bones_buf: Vec<f32>,
    alpha_buf: Vec<f32>,
    /// Set when the puppet casts shadows.
    caster: Option<BoneSlots>,
}

/// A model's static mesh (48-byte vertices).
struct StaticMesh {
    vb: (vk::Buffer, vk::DeviceMemory),
    ib: (vk::Buffer, vk::DeviceMemory),
    index_count: u32,
    cast_shadow: bool,
}

/// The geometry a model pass draws.
enum PassMesh {
    Static(StaticMesh),
    /// The pass's `rig`; `cast_shadow` is set when the model casts shadows.
    Skinned { cast_shadow: bool },
    /// The `ScriptModel` with this id; layers can share one.
    Script(i64),
}

/// The vertex buffer of a script's `createModelData`. It stays mapped and keeps its size, as `applyData` may not grow it.
struct ScriptModel {
    buf: vk::Buffer,
    mem: vk::DeviceMemory,
    ptr: *mut f32,
    capacity: usize,
    vertices: u32,
}

impl ScriptModel {
    fn new(gpu: &Gpu, verts: &[f32]) -> R<Self> {
        let d = &gpu.device;
        let (buf, mem) = gpu.buffer(bytes(verts), vk::BufferUsageFlags::VERTEX_BUFFER)?;
        match unsafe { d.map_memory(mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) } {
            Ok(p) => Ok(ScriptModel { buf, mem, ptr: p as *mut f32, capacity: verts.len(), vertices: (verts.len() / MODEL_VERTEX_FLOATS) as u32 }),
            Err(e) => {
                unsafe {
                    d.destroy_buffer(buf, None);
                    d.free_memory(mem, None);
                }
                Err(e.into())
            }
        }
    }

    /// Call only while the GPU does not read the buffer: while loading, or while recording a frame, which starts after
    /// the last frame's fence.
    fn write(&mut self, verts: &[f32]) {
        if verts.len() <= self.capacity {
            // Safety: `ptr` maps `capacity` floats, coherent, until `destroy`.
            unsafe { std::ptr::copy_nonoverlapping(verts.as_ptr(), self.ptr, verts.len()) };
            self.vertices = (verts.len() / MODEL_VERTEX_FLOATS) as u32;
        }
    }

    fn destroy(self, d: &ash::Device) {
        unsafe {
            d.destroy_buffer(self.buf, None);
            d.free_memory(self.mem, None);
        }
    }
}

/// Shadow maps: `_rt_shadowAtlas` with the tiles `shader::shadow_tiles` counts, its comparison sampler, the depth-only
/// pipeline for static models, and optional pipelines for casting skinned models and puppet image layers.
struct Shadows {
    atlas: Texture,
    sampler: vk::Sampler,
    layout: vk::PipelineLayout,
    pipe: vk::Pipeline,
    skinned: Option<(vk::PipelineLayout, vk::Pipeline)>,
    image: Option<(vk::PipelineLayout, vk::Pipeline)>,
}

/// One caster draw into the shadow atlas: the clip matrix and the pixels it fills (x, y, width, height).
struct ShadowView {
    vp: Mat4,
    rect: [f32; 4],
}

struct TextRender {
    tex_idx: usize,
    font: Option<text::TextFont>,
    spec: text::TextSpec,
    current: String,
    anchor: String,
}

const LIGHT_UNIFORMS: [&str; 14] = [
    "g_LPoint_Color",
    "g_LPoint_Origin",
    "g_LSpot_Color",
    "g_LSpot_Origin",
    "g_LSpot_Direction",
    "g_LSpot_Exponent",
    "g_LTube_Color",
    "g_LTube_OriginA",
    "g_LTube_OriginB",
    "g_LDirectional_Color",
    "g_LDirectional_Direction",
    "g_LFeature_ShadowParams",
    "g_LFeature_ShadowPointProjection",
    "g_LFeature_ShadowPointParams",
];

struct FullscreenUtilPass {
    pipeline: vk::Pipeline,
    desc_set: vk::DescriptorSet,
    bound_views: [vk::ImageView; 2],
    bound_gen: u64,
    ubo_off: usize,
    ubo_size: usize,
    f_tex0_res: Option<UboField>,
    f_render_var0: Option<UboField>,
    f_render_var1: Option<UboField>,
    f_radius: Option<UboField>,
    f_depth_lin: Option<UboField>,
    f_depth_lin_persp: Option<UboField>,
    f_view_right: Option<UboField>,
    f_view_up: Option<UboField>,
    f_view_forward: Option<UboField>,
}

struct UtilUniforms {
    tex0_res: [f32; 4],
    render_var0: Option<[f32; 4]>,
    render_var1: Option<[f32; 4]>,
    radius: Option<f32>,
    depth_lin: Option<[f32; 4]>,
    depth_lin_persp: Option<[f32; 4]>,
    view_right: Option<[f32; 3]>,
    view_up: Option<[f32; 3]>,
    view_forward: Option<[f32; 3]>,
}

struct RectQuad {
    buf: vk::Buffer,
    mem: vk::DeviceMemory,
    ptr: *mut u8,
    last: (vk::Rect2D, vk::Extent2D),
}

struct ShaderPass {
    pipeline: vk::Pipeline,
    /// Shared 3D depth (+ Ultra octahedral normal) prepass pipeline; null when the pass does not write prepass depth.
    depth_prepass_pipe: vk::Pipeline,
    receives_ssao: bool,
    dst: PassDst,
    quad_ndc: bool,
    passthrough_copy: bool,
    passthrough_final: bool,
    reflective: bool,
    prelighting: bool,
    custom_vb: Option<(vk::Buffer, vk::DeviceMemory)>,
    rig: Option<PuppetRig>,
    mesh: Option<PassMesh>,
    depth_cull: Option<(bool, bool, bool)>,
    fx_id: Option<(usize, usize)>,
    fx_fields: Vec<(String, UboField)>,
    light_fields: [Option<UboField>; 14],
    /// True for submesh 0, submeshes sharing submesh 0's material, and script models so `MATERIAL_PASS` patches target only them.
    primary_material: bool,
    model: Mat4,
    size: [f32; 2],
    fullscreen_passthrough: bool,
    slots: [Option<TexRef>; FX_SLOTS],
    desc_set: vk::DescriptorSet,
    desc_gen: u64,
    ubo_off: usize,
    ubo_init: Vec<u8>,
    dyn_f: DynUbo,
    res_fields: Vec<(usize, Option<UboField>)>,
    mipmap_fields: Vec<(usize, UboField)>,
    tex0_anim: bool,
}

enum Draw {
    ImageLayer {
        parent: Option<i64>,
        visible: bool,
        world_visible: bool,
        local_xform: Xform,
        base_size: [f32; 2],
        alignment: String,
        fullscreen: bool,
        perspective: bool,
        alpha: f32,
        brightness: f32,
        overbright: f32,
        color: [f32; 3],
        manual_tex_frame: Option<usize>,
        text_state: Option<TextRender>,
        snapshot_before: bool,
        fx_hidden: Vec<bool>,
        passes: Vec<ShaderPass>,
    },
    Particles {
        parent: Option<i64>,
        visible: bool,
        world_visible: bool,
        local_xform: Xform,
        local_offset: Xform,
        tex: usize,
        norm_tex: Option<(usize, vk::DescriptorSet, u64)>,
        refract_amount: f32,
        xform: Xform,
        flags: u32,
        overbright: f32,
        brightness: f32,
        state: ParticleState,
        buf: vk::Buffer,
        mem: vk::DeviceMemory,
        ptr: *mut u8,
        buf_cap: usize,
        blend: Blend,
        count: u32,
        spawned: Vec<ParticleEvent>,
        dead: Vec<ParticleEvent>,
        lit: Option<Box<LitParticlePass>>,
    },
}

struct LitParticlePass {
    pipeline: vk::Pipeline,
    desc_set: vk::DescriptorSet,
    desc_gen: u64,
    slots: [Option<TexRef>; FX_SLOTS],
    ubo_off: usize,
    ubo_size: usize,
    needs_full_fb: bool,
    needs_mipmapped_fb: bool,
    needs_reflection_fb: bool,
    depth_cull: Option<(bool, bool, bool)>,
    f_mvp: Option<UboField>,
    f_model: Option<UboField>,
    f_eye: Option<UboField>,
    f_orient_right: Option<UboField>,
    f_orient_up: Option<UboField>,
    f_view_right: Option<UboField>,
    f_view_up: Option<UboField>,
    f_color_scale: Option<UboField>,
    f_shadow_proj: Option<UboField>,
    f_depth_lin: Option<UboField>,
    f_depth_lin_persp: Option<UboField>,
    f_time: Option<UboField>,
    f_screen: Option<UboField>,
    mipmap_fields: Vec<(usize, UboField)>,
    light_fields: [Option<UboField>; 14],
    is_sprite: bool,
}

#[derive(Clone, Copy, Debug)]
struct ParticleView {
    mvp: Mat4,
    model: Mat4,
    face_vp: Mat4,
    face_model: Mat4,
    eye: Vec3,
    orient_right: Vec3,
    orient_up: Vec3,
    view_right: Vec3,
    view_up: Vec3,
}

/// The vertices a pass reads: a layer's quad, a puppet, a .mdl model, script geometry (`MODEL_VERTEX_FLOATS`),
/// or instanced particle quads (`INST_BYTES`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum VertexLayout {
    Quad,
    Skinned,
    Mesh,
    Script,
    ParticleInst,
}

/// `mdl::Vertex` as shaders take it.
const SKINNED_ATTRIBUTES: [vk::VertexInputAttributeDescription; 6] = {
    const fn at(location: u32, format: vk::Format, offset: usize) -> vk::VertexInputAttributeDescription {
        vk::VertexInputAttributeDescription { location, binding: 0, format, offset: offset as u32 }
    }
    [
        at(0, vk::Format::R32G32B32_SFLOAT, std::mem::offset_of!(mdl::Vertex, pos)),
        at(1, vk::Format::R32G32_SFLOAT, std::mem::offset_of!(mdl::Vertex, uv)),
        at(2, vk::Format::R32G32B32_SFLOAT, std::mem::offset_of!(mdl::Vertex, norm)),
        at(3, vk::Format::R32G32B32A32_SFLOAT, std::mem::offset_of!(mdl::Vertex, tan)),
        at(4, vk::Format::R32G32B32A32_UINT, std::mem::offset_of!(mdl::Vertex, indices)),
        at(5, vk::Format::R32G32B32A32_SFLOAT, std::mem::offset_of!(mdl::Vertex, weights)),
    ]
};

#[derive(Clone, PartialEq, Eq, Hash)]
struct DepthPipeKey {
    vert: Vec<u8>,
    frag: Option<Vec<u8>>,
    verts: VertexLayout,
    cull: bool,
    write_normals: bool,
    samples: u32,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct PipeKey {
    format: vk::Format,
    vert: Vec<u8>,
    frag: Vec<u8>,
    blend: u8,
    offscreen: bool,
    verts: VertexLayout,
    /// depth test, depth write and back-face cull on the scene pass
    depth_cull: Option<(bool, bool, bool)>,
    samples: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Scaling {
    #[default]
    Fill,
    Fit,
    Stretch,
    Center,
    Free,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Align {
    pub pos: f32,
    pub x: f32,
    pub y: f32,
    pub zoom: f32,
}

impl Default for Align {
    fn default() -> Self {
        Self { pos: 0.5, x: 0.5, y: 0.5, zoom: 1.0 }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Grade {
    pub flip: bool,
    pub color: Option<[f32; 4]>,
    pub lut: Option<(PathBuf, f32)>,
}

pub fn image_rect(mode: Scaling, a: Align, img: [f32; 2], out: [f32; 2]) -> [f32; 4] {
    let ([iw, ih], [sw, sh]) = (img, out);
    let wider = sw / sh > iw / ih;
    let bar_x = (sw - iw * sh / ih) / 2.0;
    let bar_y = (sh - ih * sw / iw) / 2.0;
    let [l, r, t, b] = match mode {
        Scaling::Stretch => [0.0; 4],
        Scaling::Fit if wider => [2.0 * a.pos * bar_x, 2.0 * (1.0 - a.pos) * bar_x, 0.0, 0.0],
        Scaling::Fit => [0.0, 0.0, 2.0 * a.pos * bar_y, 2.0 * (1.0 - a.pos) * bar_y],
        Scaling::Fill if !wider && sw / sh != iw / ih => [2.0 * (1.0 - a.pos) * bar_x, 2.0 * a.pos * bar_x, 0.0, 0.0],
        Scaling::Fill => [0.0, 0.0, 2.0 * a.pos * bar_y, 2.0 * (1.0 - a.pos) * bar_y],
        Scaling::Center => [a.x * (sw - iw), (1.0 - a.x) * (sw - iw), a.y * (sh - ih), (1.0 - a.y) * (sh - ih)],
        Scaling::Free => {
            let z = (2.0 - a.zoom).powi(4).max(0.01);
            let (w, h) = (iw / z, ih / z);
            [a.x * (sw + w) - w, (1.0 - a.x) * (sw + w) - w, a.y * (sh + h) - h, (1.0 - a.y) * (sh + h) - h]
        }
    };
    [l, t, sw - r, sh - b]
}

pub fn place(mode: Scaling, a: Align, scene: [f32; 2], out: [f32; 2]) -> ([f32; 2], vk::Rect2D, Mat4) {
    let [x0, y0, x1, y1] = image_rect(mode, a, scene, out);
    let vx0 = x0.clamp(0.0, out[0] - 1.0).round();
    let vy0 = y0.clamp(0.0, out[1] - 1.0).round();
    let (vw, vh) = ((x1.min(out[0]).round() - vx0).max(1.0), (y1.min(out[1]).round() - vy0).max(1.0));
    let rect = vk::Rect2D { offset: vk::Offset2D { x: vx0 as i32, y: vy0 as i32 }, extent: vk::Extent2D { width: vw as u32, height: vh as u32 } };
    let (rw, rh) = (x1 - x0, y1 - y0);
    let n = Mat4::from_translation(Vec3::new((x0 + x1 - 2.0 * vx0 - vw) / vw, (y0 + y1 - 2.0 * vy0 - vh) / vh, 0.0)) * Mat4::from_scale(Vec3::new(rw / vw, rh / vh, 1.0));
    (if mode == Scaling::Stretch { scene } else { [rw, rh] }, rect, n)
}

fn parallax_step(cam: [f32; 2], pointer: [f32; 2], size: [f32; 2], [_, delay, influence]: [f32; 3], dt: f32) -> [f32; 2] {
    let m = [pointer[0].clamp(0.0, 1.0), (1.0 - pointer[1]).clamp(0.0, 1.0)];
    let target = [0, 1].map(|i| size[i] * (0.5 + (m[i] - 0.5) * influence));
    if delay <= 0.0 {
        return target;
    }
    let k = ((1.0 - delay / 3.0) * 10.0 * dt).min(1.0);
    [0, 1].map(|i| cam[i] + (target[i] - cam[i]) * k)
}

fn parallax_offset(origin: [f32; 2], cam: [f32; 2], amount: f32, depth: [f32; 2]) -> [f32; 2] {
    [0, 1].map(|i| (origin[i] - cam[i]) * amount * depth[i])
}

pub fn pointer_uv(p: [f32; 2], r: vk::Rect2D) -> [f32; 2] {
    [(p[0] - r.offset.x as f32) / r.extent.width as f32, (p[1] - r.offset.y as f32) / r.extent.height as f32]
}

fn mip_count(w: u32, h: u32) -> u32 {
    32 - w.max(h).max(1).leading_zeros()
}

fn rgba_mips(w: u32, h: u32, rgba: &[u8]) -> Vec<Vec<u8>> {
    let mut out = vec![rgba.to_vec()];
    for l in 1..mip_count(w, h) {
        let (sw, sh, dw, dh) = ((w >> (l - 1)).max(1) as usize, (h >> (l - 1)).max(1) as usize, (w >> l).max(1) as usize, (h >> l).max(1) as usize);
        let src = &out[l as usize - 1];
        let mut dst = vec![0u8; dw * dh * 4];
        for y in 0..dh {
            for x in 0..dw {
                for c in 0..4 {
                    let at = |sx: usize, sy: usize| src[(sy.min(sh - 1) * sw + sx.min(sw - 1)) * 4 + c] as u32;
                    dst[(y * dw + x) * 4 + c] = ((at(2 * x, 2 * y) + at(2 * x + 1, 2 * y) + at(2 * x, 2 * y + 1) + at(2 * x + 1, 2 * y + 1) + 2) / 4) as u8;
                }
            }
        }
        out.push(dst);
    }
    out
}

fn scene_scratch(dst: &PassDst, slots: &[Option<TexRef>]) -> Vec<(u32, u32, usize)> {
    let mut out = vec![];
    for s in slots.iter().filter(|_| *dst == PassDst::Scene) {
        if let Some(TexRef::Scratch(w, h, i)) = s
            && !out.contains(&(*w, *h, *i))
        {
            out.push((*w, *h, *i));
        }
    }
    out
}

fn screen_footprint(mvp: Mat4, px: [f32; 2]) -> [f32; 2] {
    [mvp.x_axis, mvp.y_axis].map(|c| (c.x * px[0] / 2.0).hypot(c.y * px[1] / 2.0))
}

#[derive(Default)]
struct Cursor {
    hover: Vec<i64>,
    pressed: Vec<i64>,
    down: bool,
}

fn cursor_events(c: &mut Cursor, hits: &[i64], down: bool, moved: bool) -> Vec<(&'static str, i64)> {
    let mut ev: Vec<(&'static str, i64)> = c.hover.iter().filter(|h| !hits.contains(h)).map(|&h| ("cursorLeave", h)).collect();
    ev.extend(hits.iter().filter(|h| !c.hover.contains(h)).map(|&h| ("cursorEnter", h)));
    c.hover = hits.to_vec();
    if moved {
        ev.extend(hits.iter().map(|&h| ("cursorMove", h)));
        ev.extend(c.pressed.iter().filter(|p| !hits.contains(p)).map(|&p| ("cursorMove", p)));
    }
    if down && !c.down {
        ev.extend(hits.iter().map(|&h| ("cursorDown", h)));
        c.pressed = hits.to_vec();
    } else if !down {
        for p in std::mem::take(&mut c.pressed) {
            ev.push(("cursorUp", p));
            ev.extend(hits.contains(&p).then_some(("cursorClick", p)));
        }
    }
    c.down = down;
    ev
}

fn cursor_world(uv: [f32; 2], scene: [f32; 2], out: [f32; 2], n: Mat4) -> [f32; 2] {
    let p = (n * cover(scene, out)).inverse().transform_point3(Vec3::new(uv[0] * 2.0 - 1.0, uv[1] * 2.0 - 1.0, 0.0));
    [p.x, p.y]
}

fn scene_insets(scene: [f32; 2], out: [f32; 2], n: Mat4) -> [f32; 4] {
    let tl = cursor_world([0.0, 0.0], scene, out, n);
    let br = cursor_world([1.0, 1.0], scene, out, n);
    [tl[0], scene[1] - tl[1], scene[0] - br[0], br[1]].map(|v| v.max(0.0))
}

fn anchor_offset(anchor: &str, [l, t, r, b]: [f32; 4]) -> [f32; 2] {
    if !["center", "top", "topright", "right", "bottomright", "bottom", "bottomleft", "left", "topleft"].contains(&anchor) {
        return [0.0, 0.0];
    }
    let x = if anchor.ends_with("left") { l } else if anchor.ends_with("right") { -r } else { (l - r) / 2.0 };
    let y = if anchor.starts_with("top") { -t } else if anchor.starts_with("bottom") { b } else { (b - t) / 2.0 };
    [x, y]
}

fn layer_local(world: [f32; 2], model: Mat4, size: [f32; 2]) -> Option<[f32; 2]> {
    let l = model.inverse().transform_point3(Vec3::new(world[0], world[1], 0.0));
    (l.x.abs() <= size[0] / 2.0 && l.y.abs() <= size[1] / 2.0).then_some([l.x, l.y])
}

/// Intersects the screen ray at `ndc` (`-1..1`) with a perspective layer's `z = 0` plane in local coordinates.
/// Solves the 2x2 planar homography directly in `f64` to avoid `f32` `mvp.inverse()` near/far conditioning error.
fn unproject_z0(ndc: [f32; 2], mvp: Mat4) -> Option<[f32; 2]> {
    let m = mvp.to_cols_array_2d();
    let (nx, ny) = (ndc[0] as f64, ndc[1] as f64);
    let a00 = m[0][0] as f64 - nx * m[0][3] as f64;
    let a01 = m[1][0] as f64 - nx * m[1][3] as f64;
    let b0 = nx * m[3][3] as f64 - m[3][0] as f64;
    let a10 = m[0][1] as f64 - ny * m[0][3] as f64;
    let a11 = m[1][1] as f64 - ny * m[1][3] as f64;
    let b1 = ny * m[3][3] as f64 - m[3][1] as f64;
    let det = a00 * a11 - a01 * a10;
    if det.abs() <= 1e-12 {
        return None;
    }
    let x = (b0 * a11 - a01 * b1) / det;
    let y = (a00 * b1 - b0 * a10) / det;
    let w = m[0][3] as f64 * x + m[1][3] as f64 * y + m[3][3] as f64;
    let z = m[0][2] as f64 * x + m[1][2] as f64 * y + m[3][2] as f64;
    if !w.is_finite() || w <= 0.0 || z < 0.0 {
        return None;
    }
    Some([x as f32, y as f32])
}

fn layer_local_persp(ndc: [f32; 2], mvp: Mat4, size: [f32; 2]) -> Option<[f32; 2]> {
    let [x, y] = unproject_z0(ndc, mvp)?;
    (x.abs() <= size[0] / 2.0 && y.abs() <= size[1] / 2.0).then_some([x, y])
}

fn xform_2d_mat(origin: [f32; 3], angle: f32, scale: [f32; 3]) -> Mat4 {
    let sz = if scale[2].abs() > 1e-6 { scale[2] } else { 1.0 };
    Mat4::from_translation(Vec3::from(origin)) * Mat4::from_rotation_z(angle) * Mat4::from_scale(Vec3::new(scale[0], scale[1], sz))
}

/// Map normalized screen pointer UV into a particle simulation's coordinate space,
/// matching wallpaper64.exe's mouse-linked control point conversion (`flags & 1`).
#[allow(clippy::too_many_arguments)]
fn particle_cursor_local(
    uv: [f32; 2],
    scene: [f32; 2],
    out: [f32; 2],
    place_n: Mat4,
    vp: Mat4,
    fov: f32,
    flags: u32,
    xform: Xform,
    event_frame: Option<(bool, Xform, [f32; 3])>,
    persp_shake: [f32; 3],
) -> Option<[f32; 3]> {
    let ndc = [uv[0] * 2.0 - 1.0, uv[1] * 2.0 - 1.0];
    if flags & 4 != 0 {
        let mut mvp = place_n * persp_mvp_shaken(scene, out, fov, persp_shake, xform);
        if let Some((false, cxf, anchor)) = event_frame {
            let off = [anchor[0] + cxf.origin[0], anchor[1] + cxf.origin[1], anchor[2] + cxf.origin[2]];
            mvp *= xform_2d_mat(off, cxf.angle, cxf.scale);
        }
        return unproject_z0(ndc, mvp).map(|[x, y]| [x, y, 0.0]);
    }
    if vp.determinant().abs() <= 1e-12 {
        return None;
    }
    let world_pt = if is_tipped(&vp) {
        let [x, y] = unproject_z0(ndc, flat_view(vp))?;
        Vec3::new(x, y, 0.0)
    } else {
        let w = vp.inverse().project_point3(Vec3::new(ndc[0], ndc[1], 0.0));
        Vec3::new(w.x, w.y, 0.0)
    };
    let mut to_world = xform_2d_mat(xform.origin, xform.angle, xform.scale);
    if let Some((false, cxf, anchor)) = event_frame {
        let off = [anchor[0] + cxf.origin[0], anchor[1] + cxf.origin[1], anchor[2] + cxf.origin[2]];
        to_world *= xform_2d_mat(off, cxf.angle, cxf.scale);
    }
    if to_world.determinant().abs() <= 1e-12 {
        return None;
    }
    let lp = to_world.inverse().transform_point3(world_pt);
    Some([lp.x, lp.y, lp.z])
}

/// Builds an image layer's model matrix and scaled quad size; perspective layers rotate in 3D about `origin` before applying local alignment offsets.
fn image_model(x: Xform, perspective: bool, base_size: [f32; 2], alignment: &str, pivot: [f32; 2]) -> (Mat4, [f32; 2]) {
    let (w, h) = (base_size[0] * x.scale[0], base_size[1] * x.scale[1]);
    let dx = pivot[0] * x.scale[0] + if alignment.contains("left") { w / 2.0 } else if alignment.contains("right") { -w / 2.0 } else { 0.0 };
    let dy = pivot[1] * x.scale[1] + if alignment.contains("top") { -h / 2.0 } else if alignment.contains("bottom") { h / 2.0 } else { 0.0 };
    let model = if perspective {
        Mat4::from_translation(Vec3::from(x.origin)) * x.rotation() * Mat4::from_translation(Vec3::new(dx, dy, 0.0))
    } else {
        Mat4::from_translation(Vec3::from(x.origin) + Vec3::new(dx, dy, 0.0)) * Mat4::from_rotation_z(x.angle)
    };
    (model, [w, h])
}

/// The world matrix and quad size of a layer's pass. Models and puppets have their own vertices, so only `x` scales
/// them; `image` is the layer's `image_model`.
fn pass_transform(is_model: bool, is_puppet: bool, x: Xform, image: (Mat4, [f32; 2])) -> (Mat4, [f32; 2]) {
    match (is_model, is_puppet) {
        (true, _) => (x.matrix(), [1.0, 1.0]),
        (false, true) => (image.0, [x.scale[0], x.scale[1]]),
        (false, false) => image,
    }
}

pub fn edge_blits(full: vk::Extent2D, r: vk::Rect2D) -> Vec<([i32; 4], [i32; 4])> {
    let (x0, y0) = (r.offset.x, r.offset.y);
    let (x1, y1) = (x0 + r.extent.width as i32, y0 + r.extent.height as i32);
    let (w, h) = (full.width as i32, full.height as i32);
    let mut v = vec![];
    if x0 > 0 {
        v.push(([x0, y0, x0 + 1, y1], [0, y0, x0, y1]));
    }
    if x1 < w {
        v.push(([x1 - 1, y0, x1, y1], [x1, y0, w, y1]));
    }
    if y0 > 0 {
        v.push(([x0, y0, x1, y0 + 1], [x0, 0, x1, y0]));
    }
    if y1 < h {
        v.push(([x0, y1 - 1, x1, y1], [x0, y1, x1, h]));
    }
    v
}

/// Where each edge's 1 px source line sits in the scratch strip, and the strip's size: side columns
/// first, then top and bottom rows beside them (free scaling can leave bars on all four sides).
pub fn strip_layout(blits: &[([i32; 4], [i32; 4])]) -> ([u32; 2], Vec<[i32; 2]>) {
    let cols = blits.iter().filter(|(b, t)| t[0] != b[0]).count() as i32;
    let (mut c, mut r, mut size) = (0, 0, [0; 2]);
    let at = blits
        .iter()
        .map(|(b, t)| {
            let p = if t[0] != b[0] { (c, 0) } else { (cols, r) };
            (c, r) = if t[0] != b[0] { (c + 1, r) } else { (c, r + 1) };
            size = [size[0].max(p.0 + b[2] - b[0]), size[1].max(p.1 + b[3] - b[1])];
            [p.0, p.1]
        })
        .collect();
    (size.map(|v| v as u32), at)
}

/// The orthographic camera: `zoom` about the scene center, then the shake moves the camera, so the scene moves the other way.
fn scene_camera(scene: [f32; 2], zoom: f32, shake: [f32; 2]) -> Mat4 {
    let c = Vec3::new(scene[0] / 2.0, scene[1] / 2.0, 0.0);
    Mat4::from_translation(c) * Mat4::from_scale(Vec3::new(zoom, zoom, 1.0)) * Mat4::from_translation(-c - Vec3::new(shake[0], shake[1], 0.0))
}

/// The view of a 2D scene whose camera does not look straight down -Z with +Y up: its axes in the scene, and the
/// camera's z. WE draws 2D scenes through a full look-at too (2.9.74 `0x14017c560`, `0x14017c800`), so the scene turns the
/// other way than the camera, around the place the camera is at. At `camera.eye` 0 0 that is the lower left corner.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ViewTurn {
    right: Vec3,
    up: Vec3,
    back: Vec3,
    z: f32,
}

impl ViewTurn {
    /// None for a straight view, which needs no turn.
    fn of(cam: &scene::Camera) -> Option<ViewTurn> {
        let f = (Vec3::from(cam.center) - Vec3::from(cam.eye)).normalize();
        let right = f.cross(Vec3::from(cam.up)).normalize();
        let up = right.cross(f);
        // by direction, since normalizing can leave a length just off 1
        let straight = right.x > 0.0 && up.y > 0.0 && [right.y, right.z, up.x, up.z] == [0.0; 4];
        (!straight).then_some(ViewTurn { right, up, back: -f, z: cam.eye[2] })
    }

    /// Scene space to view space, for a camera at `at`. Depth stays measured from z = 0, as in a straight view.
    fn matrix(&self, at: [f32; 2]) -> Mat4 {
        let (r, u, b, eye) = (self.right, self.up, self.back, Vec3::new(at[0], at[1], self.z));
        Mat4::from_cols(
            Vec4::new(r.x, u.x, b.x, 0.0),
            Vec4::new(r.y, u.y, b.y, 0.0),
            Vec4::new(r.z, u.z, b.z, 0.0),
            Vec4::new(-eye.dot(r), -eye.dot(u), 0.0, 1.0),
        )
    }
}

/// `scene_camera` for a camera at `at` that may be turned.
fn turned_scene_camera(scene: [f32; 2], zoom: f32, turn: Option<&ViewTurn>, at: [f32; 2]) -> Mat4 {
    match turn {
        Some(t) => scene_camera(scene, zoom, [0.0; 2]) * t.matrix(at),
        None => scene_camera(scene, zoom, at),
    }
}

/// What goes between `model_view_proj_3d` and the scene when the 2D camera at `at` is turned: that matrix moves the
/// scene by `-at` itself, which here happens in view space (WE 2.9.23 `0x140176a70`).
fn turned_persp(turn: &ViewTurn, at: [f32; 2]) -> Mat4 {
    Mat4::from_translation(Vec3::new(at[0], at[1], 0.0)) * turn.matrix(at)
}

/// Whether the 2D view `vp` tips the scene plane, so that x and y reach into clip depth.
fn is_tipped(vp: &Mat4) -> bool {
    let depth = vp.row(2);
    depth.x != 0.0 || depth.y != 0.0
}

/// `vp` for layers without depth, which the near and far planes must not cut when the view is tipped.
fn flat_view(vp: Mat4) -> Mat4 {
    if is_tipped(&vp) { Mat4::from_scale(Vec3::new(1.0, 1.0, 0.0)) * vp } else { vp }
}

/// WE's camera shake for orthographic scenes (wallpaper64.exe 0x140199580): the camera offset in scene pixels.
fn shake_offset([speed, amplitude, roughness]: [f32; 3], height: f32, time: f32) -> [f32; 2] {
    let t = speed * speed * time;
    let v = [t.cos(), (t * 1.333).sin()];
    let (r, len) = (roughness.powi(3), v[0].hypot(v[1]));
    let k = if r > 0.001 && r != 1.0 && len > 0.0 { len.powf(r) / len } else { 1.0 };
    v.map(|c| c * k * amplitude * 0.1 * height * 0.1)
}

/// WE's camera shake offset (wallpaper64.exe 0x140199580, WE 2.9.23 0x1401704de):
/// - orthographic (`ortho == true`): `(cos(t), sin(1.333*t), 0)` scaled by `amplitude * 0.1 * height * 0.1` scene pixels.
/// - perspective (`ortho == false`): `(cos(t), sin(1.333*t), sin(t))` scaled by `amplitude * 0.1` world units.
/// Both reshape length to `|v|^(roughness^3)` when `roughness^3 > 0.001 && roughness^3 != 1.0`.
fn shake_offset_3d(params: [f32; 3], ortho: bool, height: f32, time: f32) -> [f32; 3] {
    if ortho {
        let [x, y] = shake_offset(params, height, time);
        return [x, y, 0.0];
    }
    let [speed, amplitude, roughness] = params;
    if !speed.is_finite() || !amplitude.is_finite() || !time.is_finite() || amplitude == 0.0 {
        return [0.0; 3];
    }
    let t = speed * speed * time;
    if !t.is_finite() {
        return [0.0; 3];
    }
    let v = [t.cos(), (t * 1.333).sin(), t.sin()];
    let r = roughness.powi(3);
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    let k = if r.is_finite() && r > 0.001 && r != 1.0 && len > 0.0 {
        let p = len.powf(r) / len;
        if p.is_finite() { p } else { 1.0 }
    } else {
        1.0
    };
    let scale = amplitude * 0.1;
    v.map(|c| c * k * scale)
}

/// `_rt_4FrameBuffer`, `_rt_8FrameBuffer` and `_rt_Bloom`: WE's standard bloom targets.
fn bloom_sizes(full: vk::Extent2D) -> [(u32, u32); 3] {
    let (q, e) = ((full.width / 4, full.height / 4), (full.width / 8, full.height / 8));
    [q, e, e]
}

/// What an HDR scene is drawn in: WE's `rgba_backbuffer` at Post-processing Ultra.
const HDR_FORMAT: vk::Format = vk::Format::R16G16B16A16_SFLOAT;
const SDR_FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
const HDR_LEVELS: u32 = 8;
#[cfg(test)]
const HDR_MAX: f32 = 65504.0;

/// Working format for SDR scenes, video textures, standard bloom, and non-wide effect FBOs.
/// On an HDR swapchain this stays `B8G8R8A8_UNORM` so SDR scenes keep [0, 1] clamping and 1x VRAM.
fn working_sdr_format(swapchain_format: vk::Format, swapchain_hdr: bool) -> vk::Format {
    if swapchain_hdr { SDR_FORMAT } else { swapchain_format }
}

fn scene_working_format(swapchain_format: vk::Format, swapchain_hdr: bool, hdr_bloom: bool) -> vk::Format {
    if hdr_bloom { HDR_FORMAT } else { working_sdr_format(swapchain_format, swapchain_hdr) }
}

/// Sanitizes non-finite (`NaN`, `±inf`) and out-of-range values to `[0.0, HDR_MAX]` matching `shaders/video.frag::clean_hdr`.
#[cfg(test)]
fn clean_hdr_channel(c: f32) -> f32 {
    if c.is_nan() || c <= 0.0 {
        0.0
    } else if c > HDR_MAX {
        HDR_MAX
    } else {
        c
    }
}

/// Exact IEC 61966-2-1 sRGB -> linear transfer matching `shaders/video.frag`, sanitizing non-finite and negative values.
#[cfg(test)]
fn srgb_to_linear_channel(c: f32) -> f32 {
    let c = clean_hdr_channel(c);
    if c < 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Converts linear Rec.709 in 80-nit units to SMPTE ST.2084 PQ Rec.2020 `[0, 1]`,
/// matching `shaders/video.frag::linear_scrgb_to_pq2020` (exact `0.0 -> 0.0`).
#[cfg(test)]
fn linear_scrgb_to_pq2020(scrgb: [f32; 3]) -> [f32; 3] {
    let s = scrgb.map(clean_hdr_channel);
    let rec2020 = [
        0.627404 * s[0] + 0.329282 * s[1] + 0.0433136 * s[2],
        0.069097 * s[0] + 0.91954 * s[1] + 0.0113612 * s[2],
        0.0163916 * s[0] + 0.0880132 * s[1] + 0.895595 * s[2],
    ];
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = 2523.0 / 4096.0 * 128.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 4096.0 * 32.0;
    const C3: f32 = 2392.0 / 4096.0 * 32.0;
    rec2020.map(|c| {
        let y = (c * (80.0 / 10000.0)).clamp(0.0, 1.0);
        if y <= 0.0 {
            return 0.0;
        }
        let ym1 = y.powf(M1);
        ((C1 + C2 * ym1) / (1.0 + C3 * ym1)).powf(M2)
    })
}

/// Encodes camera-fade tint and alpha into `Push.color` for `shaders/video.frag` when `linear_output` is active.
/// Returns `[0.0; 4]` when no fade is active so `video.frag` skips linear-light fade mixing.
fn hdr_fade_push_color(fade_color: [f32; 3], fade_alpha: f32) -> [f32; 4] {
    if !fade_alpha.is_finite() || fade_alpha <= 0.0 {
        return [0.0; 4];
    }
    [fade_color[0], fade_color[1], fade_color[2], fade_alpha.clamp(0.0, 1.0)]
}

#[cfg(test)]
fn hdr_linear_fade_pq2020(scene_scrgb: [f32; 3], fade_color: [f32; 3], fade_alpha: f32, sdr_white_scale: f32) -> [f32; 3] {
    let col = hdr_fade_push_color(fade_color, fade_alpha);
    let mut rgb = scene_scrgb.map(clean_hdr_channel);
    let a = col[3].clamp(0.0, 1.0);
    if a > 0.0 {
        let fade_lin = [col[0], col[1], col[2]].map(|c| srgb_to_linear_channel(c) * sdr_white_scale);
        rgb = [0, 1, 2].map(|i| rgb[i] * (1.0 - a) + fade_lin[i] * a);
    }
    linear_scrgb_to_pq2020(rgb)
}

#[cfg(test)]
fn pq2020_to_ext_srgb(pq: [f32; 3]) -> [f32; 3] {
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = 2523.0 / 4096.0 * 128.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 4096.0 * 32.0;
    const C3: f32 = 2392.0 / 4096.0 * 32.0;
    let nits2020 = pq.map(|c| {
        let x = clean_hdr_channel(c).clamp(0.0, 1.0);
        if x <= 0.0 {
            return 0.0;
        }
        let xp = x.powf(1.0 / M2);
        let num = (xp - C1).max(0.0);
        let den = (C2 - C3 * xp).max(1e-6);
        let ratio = num / den;
        if ratio <= 0.0 { 0.0 } else { ratio.powf(1.0 / M1) * 10000.0 }
    });
    let lin709 = [
        1.660_491 * nits2020[0] - 0.5876411 * nits2020[1] - 0.0728499 * nits2020[2],
        -0.1245505 * nits2020[0] + 1.1328999 * nits2020[1] - 0.0083494 * nits2020[2],
        -0.0181508 * nits2020[0] - 0.1005789 * nits2020[1] + 1.1187297 * nits2020[2],
    ];
    lin709.map(|c| {
        let v = clean_hdr_channel(c) / 203.0;
        if v < 0.0031308 {
            v * 12.92
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        }
    })
}

#[cfg(test)]
fn ext_srgb_to_pq2020(srgb: [f32; 3]) -> [f32; 3] {
    let scrgb = srgb.map(|c| srgb_to_linear_channel(c) * (203.0 / 80.0));
    linear_scrgb_to_pq2020(scrgb)
}

fn transition_push(t: f32, mode: u8, aspect: f32, seed: f32, swapchain_hdr: bool) -> Push {
    Push {
        mvp: Mat4::IDENTITY.to_cols_array(),
        uv: [t.max(0.0), mode as f32, aspect, seed],
        color: [1.0; 4],
        size: [if swapchain_hdr { 1.0 } else { 0.0 }, 0.0],
        extra: [0.0; 2],
    }
}

#[cfg(test)]
fn to_srgb_channel(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c < 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

/// CPU mirror of WE `combine_hdr.frag` `#if DISPLAYHDR == 1` + PQ Rec.2020 output used in `shaders/video.frag`.
#[cfg(test)]
fn display_hdr_transfer(albedo: [f32; 3], bloom: [f32; 3], sdr_white_scale: f32, hdr_boost: f32) -> [f32; 3] {
    display_hdr_transfer_graded(albedo, bloom, sdr_white_scale, hdr_boost, None, None)
}

#[cfg(test)]
fn rgb2hsv_cpu(c: [f32; 3]) -> [f32; 3] {
    let p = if c[1] < c[2] { [c[2], c[1], -1.0, 2.0 / 3.0] } else { [c[1], c[2], 0.0, -1.0 / 3.0] };
    let q = if c[0] < p[0] { [p[0], p[1], p[3], c[0]] } else { [c[0], p[1], p[2], p[0]] };
    let chroma = q[0] - q[3].min(q[1]);
    let h = ((q[3] - q[1]) / (6.0 * chroma + 1e-10) + q[2]).abs();
    [h, chroma / (q[0] + 1e-10), q[0]]
}

#[cfg(test)]
fn hsv2rgb_cpu(c: [f32; 3]) -> [f32; 3] {
    let k = [1.0f32, 2.0 / 3.0, 1.0 / 3.0, 3.0];
    let p = [0, 1, 2].map(|i| {
        let x = c[0] + k[i];
        ((x - x.floor()) * 6.0 - k[3]).abs()
    });
    [0, 1, 2].map(|i| {
        let t = (p[i] - k[0]).clamp(0.0, 1.0);
        c[2] * (k[0] * (1.0 - c[1]) + t * c[1])
    })
}

#[cfg(test)]
type LutMix = (f32, fn([f32; 3]) -> [f32; 3]);

#[cfg(test)]
fn apply_grade_cpu(
    mut rgb: [f32; 3],
    grade: Option<[f32; 4]>,
    lut_mix: Option<LutMix>,
) -> [f32; 3] {
    if let Some([brightness, contrast, saturation, hue]) = grade {
        rgb = rgb.map(|c| 0.5 * (1.0 - contrast) + c * contrast);
        let mut hsv = rgb2hsv_cpu(rgb);
        hsv[2] *= brightness;
        hsv[1] *= saturation;
        hsv[0] += hue;
        rgb = hsv2rgb_cpu(hsv);
    }
    if let Some((amount, lut_fn)) = lut_mix
        && amount > 0.0
    {
        let mapped = lut_fn(rgb.map(|c| c.clamp(0.0, 1.0)));
        rgb = [0, 1, 2].map(|i| rgb[i] * (1.0 - amount) + mapped[i] * amount);
    }
    rgb
}

/// CPU mirror of `shaders/video.frag` `display_hdr` linear scRGB result (in 80-nit units) before PQ encoding.
#[cfg(test)]
fn display_hdr_linear_graded(
    albedo: [f32; 3],
    bloom: [f32; 3],
    sdr_white_scale: f32,
    hdr_boost: f32,
    grade: Option<[f32; 4]>,
    lut_mix: Option<LutMix>,
) -> [f32; 3] {
    let raw = albedo.map(clean_hdr_channel);
    let mut base = raw.map(|c| c.min(1.0));
    let excess = [0, 1, 2].map(|i| raw[i] - base[i]);
    let graded = grade.is_some() || lut_mix.is_some_and(|(a, _)| a > 0.0);
    if graded {
        base = base.map(srgb_to_linear_channel);
        base = apply_grade_cpu(base, grade, lut_mix);
        base = base.map(|c| to_srgb_channel(clean_hdr_channel(c)));
    }
    let combined = [0, 1, 2].map(|i| base[i] + excess[i] + clean_hdr_channel(bloom[i]));
    let luma = 0.299 * combined[0] + 0.587 * combined[1] + 0.114 * combined[2];
    let t = ((luma - 1.0) / (5.0 - 1.0)).clamp(0.0, 1.0);
    let smooth = t * t * (3.0 - 2.0 * t);
    let hdr_factors = hdr_boost * smooth + sdr_white_scale;
    combined.map(|c| clean_hdr_channel(srgb_to_linear_channel(c) * hdr_factors))
}

/// CPU mirror of `shaders/video.frag` `display_hdr` + PQ Rec.2020 output.
#[cfg(test)]
fn display_hdr_transfer_graded(
    albedo: [f32; 3],
    bloom: [f32; 3],
    sdr_white_scale: f32,
    hdr_boost: f32,
    grade: Option<[f32; 4]>,
    lut_mix: Option<LutMix>,
) -> [f32; 3] {
    linear_scrgb_to_pq2020(display_hdr_linear_graded(albedo, bloom, sdr_white_scale, hdr_boost, grade, lut_mix))
}

/// CPU mirror of `shaders/video.frag` Ultra SDR combine path (`hdr && !display_hdr`).
#[cfg(test)]
fn ultra_sdr_transfer_graded(
    albedo: [f32; 3],
    bloom: [f32; 3],
    grade: Option<[f32; 4]>,
    lut_mix: Option<LutMix>,
) -> [f32; 3] {
    let mut rgb = [0, 1, 2].map(|i| (albedo[i] + bloom[i]).clamp(0.0, 1.0));
    let graded = grade.is_some() || lut_mix.is_some_and(|(a, _)| a > 0.0);
    if graded {
        rgb = rgb.map(srgb_to_linear_channel);
        rgb = apply_grade_cpu(rgb, grade, lut_mix);
        rgb = rgb.map(to_srgb_channel);
    }
    rgb
}

/// The HDR bloom targets: half the frame, then half again for every iteration while the short side has a pixel left.
fn hdr_bloom_sizes(full: vk::Extent2D, iterations: u32) -> Vec<(u32, u32)> {
    let levels = full.width.min(full.height).max(2).ilog2().min(HDR_LEVELS);
    (1..=iterations.clamp(1, levels)).map(|k| ((full.width >> k).max(1), (full.height >> k).max(1))).collect()
}

/// The first pass's constants for `levels` targets: [threshold, knee] and the tint times the strength each level gets.
fn hdr_threshold(b: &HdrBloom, levels: usize) -> ([f32; 2], [f32; 3]) {
    let strength = b.strength / (b.scatter.powi(levels.max(2) as i32 - 2) + 1.0);
    ([b.threshold, b.threshold * b.feather], b.tint.map(|t| t * strength))
}

/// One pass of the HDR bloom chain: `src` 0 is the scene, `src` k the target k - 1.
struct HdrPass {
    src: usize,
    dst: usize,
    /// Tap offset in frame texels.
    scale: f32,
    /// As in bloom.frag: 0 threshold, 1 down, 2 up, 3 up with a bicubic filter.
    mode: f32,
}

fn hdr_passes(levels: usize) -> Vec<HdrPass> {
    let scale = |k: usize| (1u32 << k) as f32;
    let down = (0..levels).map(|k| HdrPass { src: k, dst: k, scale: scale(k), mode: if k == 0 { 0.0 } else { 1.0 } });
    let up = (1..levels).rev().map(|k| HdrPass { src: k + 1, dst: k - 1, scale: scale(k), mode: if k + 2 >= levels { 3.0 } else { 2.0 } });
    down.chain(up).collect()
}

/// Pipelines that draw into 16-bit float, built only while an HDR scene is loaded.
struct HdrPipelines {
    quads: [vk::Pipeline; 3],
    refract: vk::Pipeline,
    bloom: vk::Pipeline,
    bloom_add: vk::Pipeline,
}

/// Non-HDR scene particle pipelines compiled for the active MSAA sample count.
struct MsaaPipelines {
    quads: [vk::Pipeline; 3],
    refract: vk::Pipeline,
}

fn viewport(r: vk::Rect2D) -> vk::Viewport {
    vk::Viewport { x: r.offset.x as f32, y: r.offset.y as f32, width: r.extent.width as f32, height: r.extent.height as f32, min_depth: 0.0, max_depth: 1.0 }
}

unsafe fn present(d: &ash::Device, cb: vk::CommandBuffer, img: vk::Image, [from, to]: [vk::ImageLayout; 2], full: vk::Extent2D, r: vk::Rect2D, strip: Option<vk::Image>) {
    let (Some(s), blits) = (strip, edge_blits(full, r)) else {
        return gvk::barrier(d, cb, img, from, to, 1);
    };
    let sub = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
    let off = |x: i32, y: i32, z: i32| vk::Offset3D { x, y, z };
    let (_, at) = strip_layout(&blits);
    let copies: Vec<_> = blits
        .iter()
        .enumerate()
        .map(|(k, (b, _))| {
            let [x, y] = at[k];
            vk::ImageCopy::default().src_subresource(sub).dst_subresource(sub).src_offset(off(b[0], b[1], 0)).dst_offset(off(x, y, 0)).extent(vk::Extent3D { width: (b[2] - b[0]) as u32, height: (b[3] - b[1]) as u32, depth: 1 })
        })
        .collect();
    let regions: Vec<_> = blits
        .iter()
        .enumerate()
        .map(|(k, (b, t))| {
            let [x, y] = at[k];
            vk::ImageBlit::default().src_subresource(sub).dst_subresource(sub).src_offsets([off(x, y, 0), off(x + b[2] - b[0], y + b[3] - b[1], 1)]).dst_offsets([off(t[0], t[1], 0), off(t[2], t[3], 1)])
        })
        .collect();
    gvk::barrier(d, cb, img, from, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, 1);
    gvk::barrier(d, cb, s, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, 1);
    unsafe { d.cmd_copy_image(cb, img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, s, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &copies) };
    gvk::barrier(d, cb, s, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, 1);
    gvk::barrier(d, cb, img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::TRANSFER_DST_OPTIMAL, 1);
    unsafe { d.cmd_blit_image(cb, s, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &regions, vk::Filter::NEAREST) };
    gvk::barrier(d, cb, img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, to, 1);
}

/// A playlist transition in progress. Everything here is freed when it ends, so a renderer
/// holds no transition memory between changes.
struct Transition {
    /// The old wallpaper's last frame.
    prev: Texture,
    /// The new wallpaper's frame, drawn here first, at the size of what it shows on.
    next: Option<Texture>,
    pipe: vk::Pipeline,
    pool: vk::DescriptorPool,
    /// `transition.frag`'s binding 0 is `prev`, binding 1 `next`.
    set: vk::DescriptorSet,
    mode: u8,
    seed: f32,
    started: std::time::Instant,
    secs: f32,
}

impl Transition {
    fn progress(&self) -> f32 {
        self.started.elapsed().as_secs_f32() / self.secs
    }

    fn destroy(self, gpu: &Gpu) {
        let d = &gpu.device;
        unsafe {
            let _ = d.device_wait_idle();
            d.destroy_pipeline(self.pipe, None);
            d.destroy_descriptor_pool(self.pool, None);
        }
        destroy_tex(gpu, self.prev);
        if let Some(n) = self.next {
            destroy_tex(gpu, n);
        }
    }
}

#[derive(Clone, Copy)]
struct LastView {
    rect: vk::Rect2D,
    out_sz: [f32; 2],
    place_n: Mat4,
    view_proj: Mat4,
    persp_shake: [f32; 3],
}

pub struct Renderer {
    pub final_layout: vk::ImageLayout,
    format: vk::Format,
    /// Whether the swapchain uses HDR10 ST.2084 PQ (`Swapchain::hdr`).
    swapchain_hdr: bool,
    /// Working format for SDR scenes, video textures, standard bloom, and non-wide effect FBOs.
    sdr_format: vk::Format,
    /// What the scene and its wide effect buffers are drawn in: `sdr_format`, or `HDR_FORMAT` in an HDR bloom scene.
    scene_format: vk::Format,
    layout: vk::PipelineLayout,
    set_layout: vk::DescriptorSetLayout,
    pipelines: [vk::Pipeline; 3],
    refract_layout: vk::PipelineLayout,
    refract_pipe: vk::Pipeline,
    video_pipe: vk::Pipeline,
    /// `VIDEO_FRAG` pipeline compiled for `sdr_format` when it differs from `format` (used for standard bloom and video textures).
    sdr_video_pipe: Option<vk::Pipeline>,
    fade_pipe: vk::Pipeline,
    fade_set: vk::DescriptorSet,
    fx_set_layout: vk::DescriptorSetLayout,
    fx_ubo_layout: vk::DescriptorSetLayout,
    fx_layout: vk::PipelineLayout,
    fx_pipelines: HashMap<PipeKey, vk::Pipeline>,
    depth_prepass_pipelines: HashMap<DepthPipeKey, vk::Pipeline>,
    samplers: [vk::Sampler; 4],
    pool: vk::DescriptorPool,
    ubo_set: vk::DescriptorSet,
    ubo_buf: vk::Buffer,
    ubo_mem: vk::DeviceMemory,
    ubo_ptr: *mut u8,
    quad_ndc: (vk::Buffer, vk::DeviceMemory),
    quad_unit: (vk::Buffer, vk::DeviceMemory),
    dummy: Texture,
    texs: Vec<GpuTex>,
    draws: Vec<Draw>,
    scene_fb: Option<Texture>,
    full_fb: Option<Texture>,
    mipmapped_fb: Option<Texture>,
    mipmapped_fb_initialized: bool,
    reflection_fb: Option<Texture>,
    reflection_fb_initialized: bool,
    depth_fb: Option<Texture>,
    /// Single-sample readable `_rt_FullDepthBuffer` (`R32_SFLOAT`), shared by SSAO and future Volumetric Lighting (#154).
    full_depth_fb: Option<Texture>,
    /// Half-resolution (capped below Ultra) raw and blurred SSAO targets (`R16G16_SFLOAT`).
    ssao_raw_fb: Option<Texture>,
    ssao_fb: Option<Texture>,
    /// Ultra world-space octahedral normals (`R8G8_UNORM`), single-sample and optional MSAA/full prepass target.
    ssao_normals_fb: Option<Texture>,
    ssao_normals_msaa_fb: Option<Texture>,
    depth_resolve: Option<FullscreenUtilPass>,
    normals_resolve: Option<FullscreenUtilPass>,
    ssao_pass: Option<FullscreenUtilPass>,
    ssao_blur_pass: Option<FullscreenUtilPass>,
    rect_quad: Option<RectQuad>,
    msaa_color_fb: Option<Texture>,
    shadow: Option<Shadows>,
    /// The shadow settings of the loaded scene.
    shadow_maps: ShadowMaps,
    edge_strip: Option<Texture>,
    pp_targets: HashMap<(u32, u32), [Texture; 2]>,
    named_targets: HashMap<(String, u32, u32, vk::Format), Texture>,
    target_extent: (vk::Extent2D, vk::Extent2D),
    target_gen: u64,
    needs_full_fb: bool,
    needs_mipmapped_fb: bool,
    needs_reflection_fb: bool,
    needs_depth: bool,
    needs_full_depth: bool,
    forward_reads_full_depth: bool,
    needs_ssao: bool,
    build_depth_prepass: bool,
    depth_prepass_writes_normals: bool,
    clear: [f32; 3],
    clear_enabled: bool,
    scene_fb_layout: vk::ImageLayout,
    scene_size: [f32; 2],
    fov: f32,
    persp_fov: f32,
    pub scaling: Scaling,
    pub align: Align,
    pub grade: Grade,
    /// Display HDR `[sdr_white_scale, hdr_boost]` (`g_RenderVar0.xy`) in Windows-scRGB units (`1.0 = 80 cd/m²`).
    pub hdr_params: [f32; 2],
    pub texture_resolution: TextureResolution,
    pub msaa: Msaa,
    /// WE's Shadows and Soft shadows (PCSS) settings; like `msaa`, `load` reads them.
    pub shadow_quality: ShadowQuality,
    pub shadow_pcss: bool,
    /// WE's Ambient occlusion (SSAO) setting (`ssao` in `config.json`); `load` reads it.
    pub ssao: SsaoQuality,
    /// WE's Reflections setting (`reflection` in `config.json`); `load` reads it.
    pub reflection: bool,
    pub audio_input: AudioInputSettings,
    recording: bool,
    audio_wanted: bool,
    audio_zero_pending: bool,
    halve_textures: bool,
    msaa_samples: vk::SampleCountFlags,
    insets: [f32; 4],
    lut: Option<usize>,
    post_set: vk::DescriptorSet,
    bloom: Option<Bloom>,
    bloom_rts: Vec<Texture>,
    /// Reads the scene, then each of `bloom_rts`.
    bloom_sets: Vec<vk::DescriptorSet>,
    bloom_add: vk::Pipeline,
    hdr: Option<HdrPipelines>,
    msaa_pipes: Option<MsaaPipelines>,
    pub edge: bool,
    pub animated: bool,
    pub uses_pointer: bool,
    pub sound_cmds: Vec<(i64, SoundCmd)>,
    pub sound_props: Vec<SoundPatch>,
    media: Option<(Receiver<media::Msg>, MediaInfo)>,
    media_tex: Vec<(usize, bool)>,
    media_art: Option<media::Art>,
    pub pointer: Option<[f32; 2]>,
    pub pointer_down: bool,
    pointer_last: [f32; 2],
    last_view: Option<LastView>,
    parallax: Option<[f32; 3]>,
    ortho: bool,
    shake: Option<[f32; 3]>,
    zoom: f32,
    scene_zoom: f32,
    /// A 3D scene's camera, as scene.json sets it and scripts move it; None in a 2D scene.
    camera: Option<scene::Camera>,
    scene_camera: Option<scene::Camera>,
    /// The 3D camera's vertical fov (`thisScene.fov`) and its near and far planes.
    cam_fov: f32,
    scene_fov: f32,
    clip: [f32; 2],
    camera_rig: Option<crate::camera_path::CameraRig>,
    fade_color: [f32; 3],
    fade_alpha: f32,
    /// Where a camera path or camera layer moved the camera of a 2D scene, in scene pixels.
    pan: [f32; 2],
    /// How it turned the view.
    turn: Option<ViewTurn>,
    camera_layer_frame: Option<crate::camera_path::CameraFrame>,
    parallax_cam: [f32; 2],
    depth: HashMap<i64, [f32; 2]>,
    draw_root: Vec<i64>,
    draw_id: Vec<i64>,
    cursor: Cursor,
    disable_propagation: HashSet<i64>,
    scripts: Option<ScriptRuntime>,
    timelines: Option<Player>,
    audio: Option<AudioMonitor>,
    video: Option<VideoState>,
    video_texs: Vec<VideoTex>,
    video_out: [f32; 2],
    video_fps: f32,
    last_time: f32,
    meta_state: HashMap<i64, (Option<i64>, bool, Xform)>,
    draws_by_id: HashMap<i64, Vec<usize>>,
    script_models: HashMap<i64, ScriptModel>,
    lights: Vec<scene::Light>,
    scratch: Vec<Inst>,
    pub notes: Vec<String>,
    transition: Option<Transition>,
}

fn shader(d: &ash::Device, code: &[u8]) -> R<vk::ShaderModule> {
    let words = ash::util::read_spv(&mut std::io::Cursor::new(code))?;
    Ok(unsafe { d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)? })
}

/// Color-blend attachment state for `build_video_pipeline` (opaque wallpaper output, bloom, transitions, fades).
/// Always enables the alpha write mask (`RGBA`) so opaque wallpaper draws write `alpha = 1.0` on transparent
/// premultiplied FP16 HDR swapchains and offscreen `picture` targets without altering uncovered web regions.
fn video_pipeline_blend_att(blend: Blend) -> vk::PipelineColorBlendAttachmentState {
    blend_att(blend, true)
}

fn blend_att(blend: Blend, offscreen: bool) -> vk::PipelineColorBlendAttachmentState {
    let base = match blend {
        Blend::Opaque => vk::PipelineColorBlendAttachmentState::default(),
        Blend::Translucent => vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .alpha_blend_op(vk::BlendOp::ADD),
        Blend::Additive => vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
            .dst_color_blend_factor(vk::BlendFactor::ONE)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ZERO)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE)
            .alpha_blend_op(vk::BlendOp::ADD),
    };
    let mask = if offscreen {
        vk::ColorComponentFlags::RGBA
    } else {
        vk::ColorComponentFlags::R | vk::ColorComponentFlags::G | vk::ColorComponentFlags::B
    };
    base.color_write_mask(mask)
}

/// Builds the two triangles for a `shape: "quad"` layer from its four corner points (`[0, 1]` UV space).
fn shape_quad_verts(pts: [[f32; 2]; 4]) -> [PosTex; 6] {
    let v = |i: usize| PosTex { pos: [pts[i][0] - 0.5, 0.5 - pts[i][1], 0.0], uv: pts[i] };
    [v(0), v(1), v(2), v(0), v(2), v(3)]
}

/// Resolves `point0..point3` using override -> material -> shader parameter default precedence.
fn resolve_shape_quad_points(
    ov: &[(String, Value)],
    mat: &[(String, Value)],
    params: &[shader::ParamMeta],
) -> Option<[[f32; 2]; 4]> {
    let find_const = |pairs: &[(String, Value)], key: &str| {
        pairs
            .iter()
            .rev()
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(key))
            .map(|(_, v)| shader::parse_vec(v))
            .filter(|v| v.len() >= 2)
            .map(|v| [v[0], v[1]])
    };
    let mut out = [[0.0f32; 2]; 4];
    for (i, key) in ["point0", "point1", "point2", "point3"].iter().enumerate() {
        out[i] = find_const(ov, key)
            .or_else(|| find_const(mat, key))
            .or_else(|| {
                params
                    .iter()
                    .find(|p| p.material_key.trim().eq_ignore_ascii_case(key))
                    .filter(|p| p.default.len() >= 2)
                    .map(|p| [p.default[0], p.default[1]])
            })?;
    }
    Some(out)
}

fn make_pos_tex_vb(gpu: &Gpu, x0: f32, y0: f32, x1: f32, y1: f32, u1: f32, v1: f32) -> R<(vk::Buffer, vk::DeviceMemory)> {
    let verts = [
        PosTex { pos: [x0, y0, 0.0], uv: [0.0, 0.0] },
        PosTex { pos: [x1, y0, 0.0], uv: [u1, 0.0] },
        PosTex { pos: [x0, y1, 0.0], uv: [0.0, v1] },
        PosTex { pos: [x0, y1, 0.0], uv: [0.0, v1] },
        PosTex { pos: [x1, y0, 0.0], uv: [u1, 0.0] },
        PosTex { pos: [x1, y1, 0.0], uv: [u1, v1] },
    ];
    gpu.buffer(bytes(&verts), vk::BufferUsageFlags::VERTEX_BUFFER)
}

impl Renderer {
    pub fn new(gpu: &Gpu, format: vk::Format, swapchain_hdr: bool) -> R<Self> {
        let d = &gpu.device;
        let sdr_format = working_sdr_format(format, swapchain_hdr);
        unsafe {
            let binding = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
            let set_layout = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding), None)?;
            let push = [vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::VERTEX).size(size_of::<Push>() as u32)];
            let layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[set_layout]).push_constant_ranges(&push), None)?;

            let fx_bindings: Vec<_> = (0..FX_SLOTS as u32)
                .map(|b| {
                    vk::DescriptorSetLayoutBinding::default()
                        .binding(b)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .descriptor_count(1)
                        .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
                })
                .collect();
            let fx_set_layout = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&fx_bindings), None)?;
            let ubo_bind = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)];
            let fx_ubo_layout = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&ubo_bind), None)?;
            let fx_layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[fx_set_layout, fx_ubo_layout]), None)?;
            let refract_layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[fx_set_layout]).push_constant_ranges(&push), None)?;

            let pipelines = Self::build_quad_pipelines(d, sdr_format, layout, VERT, FRAG, false, vk::SampleCountFlags::TYPE_1)?;
            let refract_pipe = Self::build_quad_pipelines(d, sdr_format, refract_layout, REFRACT_VERT, REFRACT_FRAG, true, vk::SampleCountFlags::TYPE_1)?[1];
            let video_pipe = Self::build_video_pipeline(d, format, refract_layout, VIDEO_FRAG, Blend::Opaque)?;
            let sdr_video_pipe = if sdr_format != format {
                Some(Self::build_video_pipeline(d, sdr_format, refract_layout, VIDEO_FRAG, Blend::Opaque)?)
            } else {
                None
            };
            let fade_pipe = Self::build_video_pipeline(d, format, refract_layout, VIDEO_FRAG, Blend::Translucent)?;

            let mut samplers = [vk::Sampler::null(); 4];
            for (i, s) in samplers.iter_mut().enumerate() {
                let filter = if i & 1 == 0 { vk::Filter::LINEAR } else { vk::Filter::NEAREST };
                let mode = if i & 2 == 0 { vk::SamplerAddressMode::REPEAT } else { vk::SamplerAddressMode::CLAMP_TO_EDGE };
                *s = d.create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .mag_filter(filter)
                        .min_filter(filter)
                        .mipmap_mode(if i & 1 == 0 { vk::SamplerMipmapMode::LINEAR } else { vk::SamplerMipmapMode::NEAREST })
                        .address_mode_u(mode)
                        .address_mode_v(mode)
                        .anisotropy_enable(i & 1 == 0 && gpu.max_aniso > 1.0)
                        .max_anisotropy(gpu.max_aniso)
                        .max_lod(vk::LOD_CLAMP_NONE),
                    None,
                )?;
            }
            let quad_ndc = make_pos_tex_vb(gpu, -1.0, -1.0, 1.0, 1.0, 1.0, 1.0)?;
            let quad_unit = make_pos_tex_vb(gpu, -0.5, 0.5, 0.5, -0.5, 1.0, 1.0)?;
            let dummy = Texture::upload(gpu, vk::Format::R8G8B8A8_UNORM, 1, 1, &[&[255, 255, 255, 255]])?;

            Ok(Renderer {
                final_layout: vk::ImageLayout::PRESENT_SRC_KHR,
                format,
                swapchain_hdr,
                sdr_format,
                scene_format: sdr_format,
                layout,
                set_layout,
                pipelines,
                refract_layout,
                refract_pipe,
                video_pipe,
                sdr_video_pipe,
                fade_pipe,
                fade_set: vk::DescriptorSet::null(),
                fx_set_layout,
                fx_ubo_layout,
                fx_layout,
                fx_pipelines: HashMap::new(),
                depth_prepass_pipelines: HashMap::new(),
                samplers,
                pool: vk::DescriptorPool::null(),
                ubo_set: vk::DescriptorSet::null(),
                ubo_buf: vk::Buffer::null(),
                ubo_mem: vk::DeviceMemory::null(),
                ubo_ptr: std::ptr::null_mut(),
                quad_ndc,
                quad_unit,
                dummy,
                texs: vec![],
                draws: vec![],
                scene_fb: None,
                full_fb: None,
                mipmapped_fb: None,
                mipmapped_fb_initialized: false,
                reflection_fb: None,
                reflection_fb_initialized: false,
                depth_fb: None,
                full_depth_fb: None,
                ssao_raw_fb: None,
                ssao_fb: None,
                ssao_normals_fb: None,
                ssao_normals_msaa_fb: None,
                depth_resolve: None,
                normals_resolve: None,
                ssao_pass: None,
                ssao_blur_pass: None,
                rect_quad: None,
                msaa_color_fb: None,
                shadow: None,
                shadow_maps: ShadowMaps::default(),
                edge_strip: None,
                pp_targets: HashMap::new(),
                named_targets: HashMap::new(),
                target_extent: Default::default(),
                target_gen: 0,
                needs_full_fb: false,
                needs_mipmapped_fb: false,
                needs_reflection_fb: false,
                needs_depth: false,
                needs_full_depth: false,
                forward_reads_full_depth: false,
                needs_ssao: false,
                build_depth_prepass: false,
                depth_prepass_writes_normals: false,
                clear: [0.0; 3],
                clear_enabled: true,
                scene_fb_layout: vk::ImageLayout::UNDEFINED,
                scene_size: [1920.0, 1080.0],
                fov: 50.0,
                persp_fov: 50.0,
                scaling: Scaling::Fill,
                align: Align::default(),
                grade: Grade::default(),
                hdr_params: crate::wl::DEFAULT_HDR_PARAMS,
                texture_resolution: TextureResolution::default(),
                msaa: Msaa::default(),
                shadow_quality: ShadowQuality::default(),
                shadow_pcss: false,
                ssao: SsaoQuality::default(),
                reflection: true,
                audio_input: AudioInputSettings::default(),
                recording: true,
                audio_wanted: false,
                audio_zero_pending: false,
                halve_textures: false,
                msaa_samples: vk::SampleCountFlags::TYPE_1,
                insets: [0.0; 4],
                lut: None,
                post_set: vk::DescriptorSet::null(),
                bloom: None,
                bloom_rts: vec![],
                bloom_sets: vec![],
                bloom_add: vk::Pipeline::null(),
                hdr: None,
                msaa_pipes: None,
                edge: false,
                animated: false,
                uses_pointer: false,
                sound_cmds: vec![],
                sound_props: vec![],
                media: None,
                media_tex: vec![],
                media_art: None,
                pointer: None,
                pointer_down: false,
                pointer_last: [0.5, 0.5],
                last_view: None,
                parallax: None,
                ortho: true,
                shake: None,
                zoom: 1.0,
                scene_zoom: 1.0,
                camera: None,
                scene_camera: None,
                cam_fov: 50.0,
                scene_fov: 50.0,
                clip: [0.01, 10000.0],
                camera_rig: None,
                fade_color: crate::camera_path::fade_color(crate::camera_path::DEFAULT_FADE_TINT),
                fade_alpha: 0.0,
                pan: [0.0; 2],
                turn: None,
                camera_layer_frame: None,
                parallax_cam: [960.0, 540.0],
                depth: HashMap::new(),
                draw_root: vec![],
                draw_id: vec![],
                cursor: Cursor::default(),
                disable_propagation: HashSet::new(),
                scripts: None,
                timelines: None,
                audio: None,
                video: None,
                video_texs: vec![],
                video_out: [1920.0, 1080.0],
                video_fps: 30.0,
                last_time: 0.0,
                meta_state: HashMap::new(),
                draws_by_id: HashMap::new(),
                script_models: HashMap::new(),
                lights: vec![],
                scratch: vec![],
                notes: vec![],
                transition: None,
            })
        }
    }

    unsafe fn build_quad_pipelines(
        d: &ash::Device,
        format: vk::Format,
        layout: vk::PipelineLayout,
        vspv: &[u8],
        fspv: &[u8],
        refract_only: bool,
        samples: vk::SampleCountFlags,
    ) -> R<[vk::Pipeline; 3]> {
        unsafe {
            let (vs, fs) = (shader(d, vspv)?, shader(d, fspv)?);
            let stages = [
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main"),
            ];
            let vb = [vk::VertexInputBindingDescription::default().stride(INST_BYTES as u32).input_rate(vk::VertexInputRate::INSTANCE)];
            let va: Vec<_> = (0..4)
                .map(|i| vk::VertexInputAttributeDescription::default().location(i).format(vk::Format::R32G32B32A32_SFLOAT).offset(i * 16))
                .collect();
            let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&vb).vertex_attribute_descriptions(&va);
            let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
            let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
            let rs = vk::PipelineRasterizationStateCreateInfo::default().cull_mode(vk::CullModeFlags::NONE).line_width(1.0);
            let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(samples);
            let dyns = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
            let ds = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyns);
            let formats = [format];
            let mut out = [vk::Pipeline::null(); 3];
            for (i, &blend) in [Blend::Opaque, Blend::Translucent, Blend::Additive].iter().enumerate() {
                if refract_only && i != 1 {
                    continue;
                }
                let atts = [blend_att(blend, false)];
                let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(&atts);
                let mut rendering = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);
                let info = vk::GraphicsPipelineCreateInfo::default()
                    .stages(&stages)
                    .vertex_input_state(&vi)
                    .input_assembly_state(&ia)
                    .viewport_state(&vp)
                    .rasterization_state(&rs)
                    .multisample_state(&ms)
                    .color_blend_state(&cb)
                    .dynamic_state(&ds)
                    .layout(layout)
                    .push_next(&mut rendering);
                out[i] = d.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None).map_err(|(_, e)| e)?[0];
            }
            d.destroy_shader_module(vs, None);
            d.destroy_shader_module(fs, None);
            Ok(out)
        }
    }

    unsafe fn build_video_pipeline(d: &ash::Device, format: vk::Format, layout: vk::PipelineLayout, fspv: &[u8], blend: Blend) -> R<vk::Pipeline> {
        unsafe {
            let (vs, fs) = (shader(d, VIDEO_VERT)?, shader(d, fspv)?);
            let stages = [
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main"),
            ];
            let vb = [vk::VertexInputBindingDescription::default().stride(size_of::<PosTex>() as u32).input_rate(vk::VertexInputRate::VERTEX)];
            let va = [
                vk::VertexInputAttributeDescription::default().location(0).format(vk::Format::R32G32B32_SFLOAT).offset(0),
                vk::VertexInputAttributeDescription::default().location(1).format(vk::Format::R32G32_SFLOAT).offset(12),
            ];
            let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&vb).vertex_attribute_descriptions(&va);
            let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
            let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
            let rs = vk::PipelineRasterizationStateCreateInfo::default().cull_mode(vk::CullModeFlags::NONE).line_width(1.0);
            let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
            let dyns = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
            let ds = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyns);
            let formats = [format];
            let atts = [video_pipeline_blend_att(blend)];
            let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(&atts);
            let mut rendering = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);
            let info = vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .vertex_input_state(&vi)
                .input_assembly_state(&ia)
                .viewport_state(&vp)
                .rasterization_state(&rs)
                .multisample_state(&ms)
                .color_blend_state(&cb)
                .dynamic_state(&ds)
                .layout(layout)
                .push_next(&mut rendering);
            let p = d.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None).map_err(|(_, e)| e)?[0];
            d.destroy_shader_module(vs, None);
            d.destroy_shader_module(fs, None);
            Ok(p)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fx_pipeline(&mut self, gpu: &Gpu, format: vk::Format, vspv: &[u8], fspv: &[u8], blend: Blend, offscreen: bool, verts: VertexLayout, depth_cull: Option<(bool, bool, bool)>, samples: vk::SampleCountFlags) -> R<vk::Pipeline> {
        let key = PipeKey {
            format,
            vert: vspv.to_vec(),
            frag: fspv.to_vec(),
            blend: match blend { Blend::Opaque => 0, Blend::Translucent => 1, Blend::Additive => 2 },
            offscreen,
            verts,
            depth_cull,
            samples: samples.as_raw(),
        };
        if let Some(&p) = self.fx_pipelines.get(&key) {
            return Ok(p);
        }
        let d = &gpu.device;
        unsafe {
            let (vs, fs) = (shader(d, vspv)?, shader(d, fspv)?);
            let stages = [
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main"),
            ];
            let vb_quad = [vk::VertexInputBindingDescription::default().stride(size_of::<PosTex>() as u32).input_rate(vk::VertexInputRate::VERTEX)];
            let va_quad = [
                vk::VertexInputAttributeDescription::default().location(0).format(vk::Format::R32G32B32_SFLOAT).offset(0),
                vk::VertexInputAttributeDescription::default().location(1).format(vk::Format::R32G32_SFLOAT).offset(12),
            ];
            let vb_skin = [vk::VertexInputBindingDescription::default().stride(size_of::<mdl::Vertex>() as u32).input_rate(vk::VertexInputRate::VERTEX)];
            let vb_mesh = [vk::VertexInputBindingDescription::default().stride(48).input_rate(vk::VertexInputRate::VERTEX)];
            let va_mesh = [
                vk::VertexInputAttributeDescription::default().location(0).format(vk::Format::R32G32B32_SFLOAT).offset(0),
                vk::VertexInputAttributeDescription::default().location(1).format(vk::Format::R32G32_SFLOAT).offset(40),
                vk::VertexInputAttributeDescription::default().location(2).format(vk::Format::R32G32B32_SFLOAT).offset(12),
                vk::VertexInputAttributeDescription::default().location(3).format(vk::Format::R32G32B32A32_SFLOAT).offset(24),
            ];
            let vb_script = [vk::VertexInputBindingDescription::default().stride((MODEL_VERTEX_FLOATS * size_of::<f32>()) as u32).input_rate(vk::VertexInputRate::VERTEX)];
            let va_script = [
                vk::VertexInputAttributeDescription::default().location(0).format(vk::Format::R32G32B32_SFLOAT).offset(0),
                vk::VertexInputAttributeDescription::default().location(1).format(vk::Format::R32G32B32A32_SFLOAT).offset(12),
            ];
            let vb_pinst = [vk::VertexInputBindingDescription::default().stride(INST_BYTES as u32).input_rate(vk::VertexInputRate::INSTANCE)];
            let va_pinst = [
                vk::VertexInputAttributeDescription::default().location(0).format(vk::Format::R32G32B32A32_SFLOAT).offset(0),
                vk::VertexInputAttributeDescription::default().location(1).format(vk::Format::R32G32B32A32_SFLOAT).offset(16),
                vk::VertexInputAttributeDescription::default().location(2).format(vk::Format::R32G32B32A32_SFLOAT).offset(32),
                vk::VertexInputAttributeDescription::default().location(3).format(vk::Format::R32G32B32A32_SFLOAT).offset(48),
            ];
            let (vb, va) = match verts {
                VertexLayout::Quad => (&vb_quad, &va_quad[..]),
                VertexLayout::Skinned => (&vb_skin, &SKINNED_ATTRIBUTES[..]),
                VertexLayout::Mesh => (&vb_mesh, &va_mesh[..]),
                VertexLayout::Script => (&vb_script, &va_script[..]),
                VertexLayout::ParticleInst => (&vb_pinst, &va_pinst[..]),
            };
            let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(vb).vertex_attribute_descriptions(va);
            let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
            let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
            let cull = if depth_cull.is_some_and(|m| m.2) { vk::CullModeFlags::BACK } else { vk::CullModeFlags::NONE };
            let rs = vk::PipelineRasterizationStateCreateInfo::default().cull_mode(cull).line_width(1.0);
            let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(samples);
            // a perspective draw's winding on screen depends on the camera flip, so its front face is set per draw
            let dyns = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR, vk::DynamicState::FRONT_FACE];
            let ds = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyns[..if depth_cull.is_some() { 3 } else { 2 }]);
            let formats = [format];
            let atts = [blend_att(blend, offscreen)];
            let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(&atts);
            let (dtest, dwrite) = depth_cull.map_or((false, false), |m| (m.0, m.1));
            let dss = vk::PipelineDepthStencilStateCreateInfo::default().depth_test_enable(dtest).depth_write_enable(dwrite).depth_compare_op(vk::CompareOp::LESS_OR_EQUAL);
            let depth_fmt = if dtest || dwrite { vk::Format::D32_SFLOAT } else { vk::Format::UNDEFINED };
            let mut rendering = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats).depth_attachment_format(depth_fmt);
            let info = vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .vertex_input_state(&vi)
                .input_assembly_state(&ia)
                .viewport_state(&vp)
                .rasterization_state(&rs)
                .multisample_state(&ms)
                .depth_stencil_state(&dss)
                .color_blend_state(&cb)
                .dynamic_state(&ds)
                .layout(self.fx_layout)
                .push_next(&mut rendering);
            let pipe = d.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None).map_err(|(_, e)| e)?[0];
            d.destroy_shader_module(vs, None);
            d.destroy_shader_module(fs, None);
            self.fx_pipelines.insert(key, pipe);
            Ok(pipe)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn depth_prepass_pipeline(
        &mut self,
        gpu: &Gpu,
        vspv: &[u8],
        fspv: Option<&[u8]>,
        verts: VertexLayout,
        cull: bool,
        write_normals: bool,
        samples: vk::SampleCountFlags,
    ) -> R<vk::Pipeline> {
        let key = DepthPipeKey {
            vert: vspv.to_vec(),
            frag: fspv.map(|b| b.to_vec()),
            verts,
            cull,
            write_normals,
            samples: samples.as_raw(),
        };
        if let Some(&p) = self.depth_prepass_pipelines.get(&key) {
            return Ok(p);
        }
        let d = &gpu.device;
        unsafe {
            let vs = shader(d, vspv)?;
            let fs = match fspv.map(|f| shader(d, f)).transpose() {
                Ok(fs) => fs,
                Err(e) => {
                    d.destroy_shader_module(vs, None);
                    return Err(e);
                }
            };
            let mut stages = vec![vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main")];
            if let Some(m) = fs {
                stages.push(vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(m).name(c"main"));
            }
            let vb_quad = [vk::VertexInputBindingDescription::default().stride(size_of::<PosTex>() as u32).input_rate(vk::VertexInputRate::VERTEX)];
            let va_quad = [
                vk::VertexInputAttributeDescription::default().location(0).format(vk::Format::R32G32B32_SFLOAT).offset(0),
                vk::VertexInputAttributeDescription::default().location(1).format(vk::Format::R32G32_SFLOAT).offset(12),
            ];
            let vb_skin = [vk::VertexInputBindingDescription::default().stride(size_of::<mdl::Vertex>() as u32).input_rate(vk::VertexInputRate::VERTEX)];
            let vb_mesh = [vk::VertexInputBindingDescription::default().stride(48).input_rate(vk::VertexInputRate::VERTEX)];
            let va_mesh = [
                vk::VertexInputAttributeDescription::default().location(0).format(vk::Format::R32G32B32_SFLOAT).offset(0),
                vk::VertexInputAttributeDescription::default().location(1).format(vk::Format::R32G32_SFLOAT).offset(40),
                vk::VertexInputAttributeDescription::default().location(2).format(vk::Format::R32G32B32_SFLOAT).offset(12),
                vk::VertexInputAttributeDescription::default().location(3).format(vk::Format::R32G32B32A32_SFLOAT).offset(24),
            ];
            let vb_script = [vk::VertexInputBindingDescription::default().stride((MODEL_VERTEX_FLOATS * size_of::<f32>()) as u32).input_rate(vk::VertexInputRate::VERTEX)];
            let va_script = [
                vk::VertexInputAttributeDescription::default().location(0).format(vk::Format::R32G32B32_SFLOAT).offset(0),
                vk::VertexInputAttributeDescription::default().location(1).format(vk::Format::R32G32B32A32_SFLOAT).offset(12),
            ];
            let (vb, va) = match verts {
                VertexLayout::Quad => (&vb_quad, &va_quad[..]),
                VertexLayout::Skinned => (&vb_skin, &SKINNED_ATTRIBUTES[..]),
                VertexLayout::Mesh => (&vb_mesh, &va_mesh[..]),
                VertexLayout::Script => (&vb_script, &va_script[..]),
                VertexLayout::ParticleInst => (&vb_quad, &va_quad[..]),
            };
            let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(vb).vertex_attribute_descriptions(va);
            let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
            let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
            let cull_mode = if cull { vk::CullModeFlags::BACK } else { vk::CullModeFlags::NONE };
            let rs = vk::PipelineRasterizationStateCreateInfo::default().cull_mode(cull_mode).line_width(1.0);
            let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(samples);
            let dyns = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR, vk::DynamicState::FRONT_FACE];
            let ds = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyns);
            let color_formats = [vk::Format::R8G8_UNORM];
            let blend_atts = [blend_att(Blend::Opaque, true)];
            let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(if write_normals { &blend_atts } else { &[] });
            let dss = vk::PipelineDepthStencilStateCreateInfo::default()
                .depth_test_enable(true)
                .depth_write_enable(true)
                .depth_compare_op(vk::CompareOp::LESS_OR_EQUAL);
            let mut rendering = vk::PipelineRenderingCreateInfo::default()
                .color_attachment_formats(if write_normals { &color_formats } else { &[] })
                .depth_attachment_format(vk::Format::D32_SFLOAT);
            let info = vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .vertex_input_state(&vi)
                .input_assembly_state(&ia)
                .viewport_state(&vp)
                .rasterization_state(&rs)
                .multisample_state(&ms)
                .depth_stencil_state(&dss)
                .color_blend_state(&cb)
                .dynamic_state(&ds)
                .layout(self.fx_layout)
                .push_next(&mut rendering);
            let res = d.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None);
            d.destroy_shader_module(vs, None);
            if let Some(m) = fs {
                d.destroy_shader_module(m, None);
            }
            let pipe = res.map_err(|(_, e)| e)?[0];
            self.depth_prepass_pipelines.insert(key, pipe);
            Ok(pipe)
        }
    }

    fn build_fullscreen_util_pass(
        &mut self,
        gpu: &Gpu,
        format: vk::Format,
        sh: &CompiledShader,
        ubo_bytes: &mut Vec<u8>,
    ) -> R<FullscreenUtilPass> {
        let pipeline = self.fx_pipeline(gpu, format, &sh.vert_spv, &sh.frag_spv, Blend::Opaque, true, VertexLayout::Quad, None, vk::SampleCountFlags::TYPE_1)?;
        let desc_set = unsafe {
            gpu.device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.pool).set_layouts(&[self.fx_set_layout]))?[0]
        };
        for b in 0..FX_SLOTS as u32 {
            self.write_set(gpu, desc_set, b, self.dummy.view);
        }
        let align = gpu.ubo_align as usize;
        let aligned = sh.ubo_size.next_multiple_of(align);
        let ubo_off = ubo_bytes.len();
        ubo_bytes.resize(ubo_off + aligned, 0);
        let mut ubo_init = vec![0u8; sh.ubo_size];
        for p in &sh.params {
            if !p.default.is_empty() {
                sh.write_f32(&mut ubo_init, &p.glsl_name, &p.default);
            }
        }
        ubo_bytes[ubo_off..ubo_off + sh.ubo_size].copy_from_slice(&ubo_init);
        let find_f = |n: &str| sh.ubo_fields.iter().find(|f| f.name == n).cloned();
        Ok(FullscreenUtilPass {
            pipeline,
            desc_set,
            bound_views: [vk::ImageView::null(); 2],
            bound_gen: u64::MAX,
            ubo_off,
            ubo_size: sh.ubo_size,
            f_tex0_res: find_f("g_Texture0Resolution"),
            f_render_var0: find_f("g_RenderVar0"),
            f_render_var1: find_f("g_RenderVar1"),
            f_radius: find_f("g_Radius"),
            f_depth_lin: find_f("g_DepthLinearizeParams"),
            f_depth_lin_persp: find_f("g_DepthLinearizeParamsPerspective"),
            f_view_right: find_f("g_ViewRight"),
            f_view_up: find_f("g_ViewUp"),
            f_view_forward: find_f("g_ViewForward"),
        })
    }

    pub fn load(&mut self, gpu: &Gpu, sc: &Scene, assets: &Assets, out: [f32; 2], fps: f32) -> R<()> {
        self.unload(gpu);
        self.video_out = out;
        self.video_fps = fps.clamp(1.0, 60.0);
        self.halve_textures = match self.texture_resolution {
            TextureResolution::Auto => {
                let (is_perspective, scene_size) = assets
                    .json(&assets.scene_file)
                    .map(|j| scene_auto_projection(&j, [sc.width, sc.height]))
                    .unwrap_or((false, [sc.width, sc.height]));
                self.texture_resolution.should_halve_for(scene_size, out, is_perspective)
            }
            res => res.should_halve([sc.width, sc.height], out),
        };
        // the first tick also says how many layers scripts add, which the descriptor pool has to hold
        let mut scripts = if sc.scripts.is_empty() { None } else { ScriptRuntime::new(sc, assets).ok() };
        let init_patch = scripts.as_mut().map(|rt| rt.tick(0.0, 0.0));
        let script_layers = init_patch.as_ref().map_or(0, |p| p.model_layers.len());
        let d = &gpu.device;
        let model_budget = scene_model_budget(&sc.layers, assets);
        let pass_est: usize = sc.layers.iter().map(|l| match l {
            Layer::Image(im) => 2 + im.effects.iter().map(|e| e.passes.len()).sum::<usize>(),
            Layer::Text(tx) => 2 + tx.effects.iter().map(|e| e.passes.len()).sum::<usize>(),
            Layer::Particles(p) => 2 + count_particle_nodes(&p.children),
        }).sum::<usize>() + model_budget.extra_submeshes + 2 * script_layers + 24 + if sc.bloom.is_some() { HDR_LEVELS as usize + 1 } else { 0 };
        let tex_est = (sc.layers.len() + model_budget.extra_submeshes + script_layers) * 4 + 32;
        unsafe {
            let sizes = [
                vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: ((pass_est + 1) * FX_SLOTS + tex_est * 4) as u32 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC, descriptor_count: 4 },
            ];
            self.pool = d.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets((pass_est + tex_est * 2 + 10) as u32).pool_sizes(&sizes), None)?;
        }
        self.bloom = sc.bloom;
        let scene_wants_full_depth = !sc.ortho
            && (self.ssao.enabled()
                || sc.layers.iter().any(|l| layer_uses_full_depth(l, assets, &sc.user_props)));
        self.msaa_samples = if scene_wants_full_depth {
            self.msaa.resolve_samples(gpu.msaa_sample_counts & gpu.sampled_msaa_counts)
        } else {
            gpu.msaa_samples(self.msaa)
        };
        self.scene_format = scene_working_format(self.format, self.swapchain_hdr, matches!(self.bloom, Some(Bloom::Hdr(_))));
        if !matches!(self.bloom, Some(Bloom::Hdr(_))) && self.msaa_samples != vk::SampleCountFlags::TYPE_1 {
            unsafe {
                self.msaa_pipes = Some(MsaaPipelines {
                    quads: Self::build_quad_pipelines(d, self.scene_format, self.layout, VERT, FRAG, false, self.msaa_samples)?,
                    refract: Self::build_quad_pipelines(d, self.scene_format, self.refract_layout, REFRACT_VERT, REFRACT_FRAG, true, self.msaa_samples)?[1],
                });
            }
        }
        if let Some(b) = self.bloom {
            unsafe {
                let sets = match b {
                    Bloom::Standard { .. } => {
                        self.bloom_add = Self::build_video_pipeline(d, self.scene_format, self.refract_layout, VIDEO_FRAG, Blend::Additive)?;
                        4
                    }
                    Bloom::Hdr(_) => {
                        self.hdr = Some(HdrPipelines {
                            quads: Self::build_quad_pipelines(d, HDR_FORMAT, self.layout, VERT, FRAG, false, self.msaa_samples)?,
                            refract: Self::build_quad_pipelines(d, HDR_FORMAT, self.refract_layout, REFRACT_VERT, REFRACT_FRAG, true, self.msaa_samples)?[1],
                            bloom: Self::build_video_pipeline(d, HDR_FORMAT, self.refract_layout, BLOOM_FRAG, Blend::Opaque)?,
                            bloom_add: Self::build_video_pipeline(d, HDR_FORMAT, self.refract_layout, BLOOM_FRAG, Blend::Additive)?,
                        });
                        HDR_LEVELS as usize + 1
                    }
                };
                self.bloom_sets = d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.pool).set_layouts(&vec![self.fx_set_layout; sets]))?;
            }
            for &set in &self.bloom_sets {
                for b in 0..3 {
                    self.write_set(gpu, set, b, self.dummy.view);
                }
            }
        }
        let can_read_ubo = gpu.max_ubo_range() >= CASTER_BLOCK_BYTES as u64;
        let skinned_casters = can_read_ubo && model_budget.skinned_caster;
        let image_casters = can_read_ubo
            && sc.layers.iter().any(|l| matches!(l, Layer::Image(i) if i.cast_shadow));
        self.shadow_maps = ShadowMaps { quality: self.shadow_quality, pcss: self.shadow_pcss, max_side: gpu.max_image_side() };
        self.lights = shadow_lights(&sc.lights, self.shadow_quality);
        self.shadow = build_shadows(
            gpu,
            &self.lights,
            &self.shadow_maps,
            skinned_casters.then_some(self.fx_ubo_layout),
            image_casters.then_some([self.set_layout, self.fx_ubo_layout]),
        )?;
        self.clear = sc.clear;
        self.clear_enabled = sc.clear_enabled;
        self.scene_size = [sc.width, sc.height];
        self.fov = sc.fov;
        self.ortho = sc.ortho;
        (self.shake, self.zoom, self.scene_zoom) = (sc.camera_shake, sc.zoom, sc.zoom);
        self.persp_fov = sc.persp_fov;
        // a 2D scene keeps drawing through its 2D camera, even when scene.json also saves a `camera`
        self.camera = if sc.ortho { None } else { sc.camera };
        self.scene_camera = self.camera;
        (self.cam_fov, self.scene_fov, self.clip) = (sc.fov, sc.fov, [sc.nearz, sc.farz]);
        self.camera_rig = crate::camera_path::CameraRig::new(sc);
        self.fade_color = crate::camera_path::fade_color(sc.scheme_color);
        self.fade_alpha = 0.0;
        self.pan = [0.0; 2];
        self.turn = None;
        self.camera_layer_frame = None;
        if sc.camera_fade && self.camera_rig.is_some() {
            let set = unsafe { d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.pool).set_layouts(&[self.fx_set_layout]))?[0] };
            for b in 0..3 {
                self.write_set(gpu, set, b, self.dummy.view);
            }
            self.fade_set = set;
        }
        self.animated = self.shake.is_some() || self.camera_rig.as_ref().is_some_and(|r| r.has_animated_paths());
        self.uses_pointer = false;
        self.last_view = None;
        self.needs_full_fb = false;
        self.needs_mipmapped_fb = false;
        self.needs_reflection_fb = false;
        self.needs_depth = false;
        self.needs_full_depth = false;
        self.forward_reads_full_depth = false;
        self.needs_ssao = false;
        self.build_depth_prepass = scene_wants_full_depth;
        self.depth_prepass_writes_normals = scene_wants_full_depth && self.ssao.uses_normals();
        self.last_time = 0.0;
        self.animated |= !sc.scripts.is_empty();
        self.scripts = scripts;
        self.timelines = Player::new(&sc.timelines, &sc.all_layers);
        self.animated |= self.timelines.is_some();
        self.uses_pointer = self.scripts.as_ref().is_some_and(|rt| !rt.cursor_ids.is_empty() || rt.reads_input);
        self.cursor = Cursor::default();
        self.meta_state.clear();
        for m in &sc.all_layers {
            self.meta_state.insert(m.id, (m.parent, m.visible, m.xform));
        }
        self.depth = sc.all_layers.iter().map(|m| (m.id, m.depth)).collect();
        self.parallax = sc.parallax;
        self.parallax_cam = [sc.width / 2.0, sc.height / 2.0];
        self.animated |= self.parallax.is_some();
        self.draws_by_id.clear();

        let mut cache: HashMap<String, usize> = HashMap::new();
        let mut font_bank: Option<text::SharedFontBank> = None;
        let mut font_cache: HashMap<String, Option<text::TextFont>> = HashMap::new();
        let mut ubo_bytes: Vec<u8> = vec![];
        for (kind, name) in &sc.skipped {
            self.notes.push(format!("not drawn yet: {kind} '{name}'"));
        }

        for m in init_patch.iter().flat_map(|p| &p.models) {
            match ScriptModel::new(gpu, &m.verts) {
                Ok(sm) => {
                    if let Some(old) = self.script_models.insert(m.id, sm) {
                        old.destroy(&gpu.device);
                    }
                }
                Err(e) => self.notes.push(format!("script model '{}': {e}", m.material)),
            }
        }
        let mut added = init_patch.iter().flat_map(|p| p.model_layers.iter().map(move |l| (p, l))).peekable();
        let mut pos = 0;
        for layer in &sc.layers {
            pos += sc.all_layers[pos..].iter().position(|m| m.id == layer.id()).unwrap_or(0);
            while let Some((p, l)) = added.next_if(|(_, l)| l.index <= pos) {
                self.build_script_layer(gpu, sc, assets, &mut cache, &mut ubo_bytes, p, l);
            }
            match layer {
                Layer::Image(img) => {
                    let (r, skipped) = retry_without_failing_effects(&img.effects, |fx| {
                        let img = scene::Image { effects: fx.to_vec(), ..img.clone() };
                        let before = ubo_bytes.len();
                        let r = self.build_image_layer(gpu, sc, assets, &mut cache, &mut ubo_bytes, &img, None);
                        if r.is_err() {
                            ubo_bytes.truncate(before);
                        }
                        r
                    });
                    self.notes.extend(skipped.into_iter().map(|m| format!("image '{}': skipped {m}", img.name)));
                    if let Err(e) = r {
                        self.notes.push(format!("image '{}': {e}", img.name));
                    }
                }
                Layer::Text(tx) => {
                    let init_txt = init_patch
                        .as_ref()
                        .and_then(|p| p.layers.iter().find(|l| l.id == tx.id).and_then(|l| l.text.as_ref()))
                        .cloned()
                        .unwrap_or_else(|| tx.text.clone());
                    let font = font_cache
                        .entry(tx.spec.font_path.clone())
                        .or_insert_with(|| {
                            let bank = font_bank.get_or_insert_with(|| text::FontBank::shared(assets.global.clone()));
                            text::load_font_shared(bank, assets, &tx.spec.font_path)
                        })
                        .clone();
                    let (tw, th, rgba) = text::rasterize(font.as_ref(), &tx.spec, &init_txt);
                    match self.upload_rgba_tex(gpu, tw, th, &rgba) {
                        Ok(ti) => {
                            let img = scene::Image {
                                id: tx.id,
                                parent: tx.parent,
                                name: tx.name.clone(),
                                visible: tx.visible,
                                xform: tx.xform,
                                local_xform: tx.local_xform,
                                size: [tw as f32, th as f32],
                                fullscreen: false,
                                passthrough: false,
                                solidlayer: false,
                                copy_background: false,
                                alignment: tx.alignment.clone(),
                                alpha: tx.alpha,
                                brightness: tx.brightness,
                                color: tx.color,
                                color_blend: tx.color_blend,
                                material: tx.material.clone(),
                                effects: tx.effects.clone(),
                                puppet: None,
                                anim_layers: vec![],
                                model: None,
                                shape_quad: false,
                                perspective: tx.perspective,
                                cast_shadow: false,
                            };
                            let tr = TextRender { tex_idx: ti, font, spec: tx.spec.clone(), current: init_txt, anchor: tx.anchor.clone() };
                            if let Err(e) = self.build_image_layer(gpu, sc, assets, &mut cache, &mut ubo_bytes, &img, Some(tr)) {
                                self.notes.push(format!("text '{}': {e}", tx.name));
                            }
                        }
                        Err(e) => self.notes.push(format!("text '{}': {e}", tx.name)),
                    }
                }
                Layer::Particles(p) => {
                    let mut seq = 0u64;
                    self.build_particle_node(gpu, sc, assets, &mut cache, &mut ubo_bytes, p, &p.system, &p.material, p.xform, Xform { origin: [0.0; 3], scale: [1.0; 3], angle: 0.0, angles: [0.0; 3] }, None, None, &p.children, &mut seq)?;
                }
            }
        }

        for (p, l) in added {
            self.build_script_layer(gpu, sc, assets, &mut cache, &mut ubo_bytes, p, l);
        }
        self.build_depth_prepass = false;

        // Shared 3D depth prepass & SSAO fullscreen utility passes (zero allocations when unused).
        let has_prepass_caster = self.draws.iter().any(|d| {
            matches!(d, Draw::ImageLayer { passes, .. } if passes.iter().any(|p| p.depth_prepass_pipe != vk::Pipeline::null()))
        });
        if !has_prepass_caster && !self.forward_reads_full_depth {
            self.needs_ssao = false;
            self.needs_full_depth = false;
        }
        let msaa_active = self.msaa_samples != vk::SampleCountFlags::TYPE_1;
        if self.needs_ssao && self.ssao.enabled() && !self.ortho {
            let ssao_combos = [("SSAOQUALITY".to_string(), self.ssao.combo_value())];
            let blur_combos = [("SSAOBLUR".to_string(), 1)];
            let bound = if self.ssao.uses_normals() { &[(0usize, 0u32), (1, 0)][..] } else { &[(0usize, 0u32)][..] };
            match (
                shader::compile_shader(assets, None, "ssao", &ssao_combos, bound, 0, 0),
                shader::compile_shader(assets, None, "ssao", &blur_combos, &[(0, 0)], 0, 0),
            ) {
                (Ok(sh_ao), Ok(sh_blur)) => {
                    let ao_res = self.build_fullscreen_util_pass(gpu, vk::Format::R16G16_SFLOAT, &sh_ao, &mut ubo_bytes);
                    let blur_res = self.build_fullscreen_util_pass(gpu, vk::Format::R16G16_SFLOAT, &sh_blur, &mut ubo_bytes);
                    match (ao_res, blur_res) {
                        (Ok(ao_p), Ok(blur_p)) => {
                            self.ssao_pass = Some(ao_p);
                            self.ssao_blur_pass = Some(blur_p);
                            if self.ssao.uses_normals() {
                                match shader::compile_normals_resolve_shader(assets, msaa_active)
                                    .and_then(|sh_nr| self.build_fullscreen_util_pass(gpu, vk::Format::R8G8_UNORM, &sh_nr, &mut ubo_bytes).map_err(|e| e.to_string()))
                                {
                                    Ok(nr_p) => self.normals_resolve = Some(nr_p),
                                    Err(e) => self.notes.push(format!("ssao normals resolve: {e}")),
                                }
                            }
                        }
                        (Err(e), _) | (_, Err(e)) => {
                            self.notes.push(format!("ssao pipeline: {e}"));
                            self.needs_ssao = false;
                            if !self.forward_reads_full_depth {
                                self.needs_full_depth = false;
                            }
                        }
                    }
                }
                (Err(e), _) | (_, Err(e)) => {
                    self.notes.push(format!("ssao shader: {e}"));
                    self.needs_ssao = false;
                    if !self.forward_reads_full_depth {
                        self.needs_full_depth = false;
                    }
                }
            }
        } else {
            self.needs_ssao = false;
        }
        if self.needs_full_depth {
            let dr_combos = [("BACKBUFFER_MS".to_string(), i32::from(msaa_active))];
            match shader::compile_shader(assets, None, "depthresolve", &dr_combos, &[(0, 0)], 0, 0)
                .and_then(|sh_dr| self.build_fullscreen_util_pass(gpu, vk::Format::R32_SFLOAT, &sh_dr, &mut ubo_bytes).map_err(|e| e.to_string()))
            {
                Ok(dr_p) => self.depth_resolve = Some(dr_p),
                Err(e) => self.notes.push(format!("depthresolve shader: {e}")),
            }
        }

        // Dynamic UBO offsets require a finite range within the buffer and device limit; puppet casters also read 64 KB.
        let util_ubo = [&self.depth_resolve, &self.normals_resolve, &self.ssao_pass, &self.ssao_blur_pass]
            .into_iter()
            .flatten()
            .map(|p| p.ubo_size)
            .max()
            .unwrap_or(0);
        let max_pass_ubo = self.draws.iter()
            .filter_map(|d| match d {
                Draw::ImageLayer { passes, .. } => passes.iter().map(|p| p.ubo_init.len()).max(),
                Draw::Particles { lit: Some(lp), .. } => Some(lp.ubo_size),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            .max(util_ubo);
        let caster_block = if self.shadow.as_ref().is_some_and(|s| s.image.is_some() || s.skinned.is_some()) { CASTER_BLOCK_BYTES } else { 0 };
        let tail = caster_block.max(max_pass_ubo);
        let ubo_total = (ubo_bytes.len() + tail).max(256);
        if ubo_bytes.len() < ubo_total {
            ubo_bytes.resize(ubo_total, 0);
        }
        let (ubuf, umem) = gpu.buffer(&ubo_bytes, vk::BufferUsageFlags::UNIFORM_BUFFER)?;
        let uptr = unsafe { d.map_memory(umem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())? as *mut u8 };
        let uset = unsafe { d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.pool).set_layouts(&[self.fx_ubo_layout]))?[0] };
        let ubo_range = if tail > 0 { tail as u64 } else { vk::WHOLE_SIZE };
        let binfo = [vk::DescriptorBufferInfo::default().buffer(ubuf).offset(0).range(ubo_range)];
        let uw = [vk::WriteDescriptorSet::default().dst_set(uset).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC).buffer_info(&binfo)];
        unsafe { d.update_descriptor_sets(&uw, &[]) };
        self.ubo_buf = ubuf;
        self.ubo_mem = umem;
        self.ubo_ptr = uptr;
        self.ubo_set = uset;
        if let Some(ref p) = init_patch {
            self.apply_patch(gpu, p);
        }
        self.update_effective_camera(0.0, false);
        self.rebuild_draw_roots();
        if self.scripts.is_some() {
            let frames: Vec<(i64, Vec<f32>)> = self
                .draws_by_id
                .iter()
                .filter_map(|(&id, idxs)| {
                    idxs.iter().find_map(|&i| match &self.draws[i] {
                        Draw::ImageLayer { passes, .. } => passes.iter().find(|p| p.tex0_anim).and_then(|p| match &p.slots[0] {
                            Some(TexRef::Asset(ti)) => Some((id, self.texs[*ti].frames.iter().map(|f| f.1).collect())),
                            _ => None,
                        }),
                        _ => None,
                    })
                })
                .collect();
            if let Some(rt) = self.scripts.as_mut() {
                rt.set_tex_frames(&frames);
                let sizes: Vec<_> = self.draws_by_id.iter().filter_map(|(&id, idxs)| idxs.iter().find_map(|&i| match &self.draws[i] {
                    Draw::ImageLayer { text_state: Some(_), base_size, .. } => Some((id, *base_size)),
                    _ => None,
                })).collect();
                rt.set_text_sizes(&sizes);
                let vts: Vec<(i64, f32)> = self
                    .video_texs
                    .iter()
                    .flat_map(|v| v.layer_ids.iter().map(move |&id| (id, v.duration)))
                    .collect();
                if !vts.is_empty() {
                    rt.set_video_textures_managed(&vts);
                }
            }
        }
        let uses_audio = self.draws.iter().any(|d| matches!(d, Draw::ImageLayer { passes, .. } if passes.iter().any(|p| p.dyn_f.has_audio())))
            || self.scripts.as_ref().is_some_and(ScriptRuntime::has_audio_buffers);
        self.audio_wanted = uses_audio && crate::ctl::audio(&sc.user_props);
        self.audio_zero_pending = false;
        self.animated |= self.audio_wanted;
        if self.scripts.as_ref().is_some_and(|rt| rt.uses_media) || !self.media_tex.is_empty() {
            self.animated = true;
            self.media = Some((media::start(), MediaInfo::default()));
        }
        Ok(())
    }

    fn poll_media(&mut self, gpu: &Gpu) -> Vec<MediaEvent> {
        let Some((rx, last)) = self.media.as_mut() else { return vec![] };
        let (mut evs, mut art) = (vec![], None);
        while let Ok(m) = rx.try_recv() {
            match m {
                media::Msg::Info(i) => {
                    evs.extend(media::events(last, &i));
                    *last = i;
                }
                media::Msg::Art(a) => {
                    evs.push(MediaEvent::Thumbnail { primary: a.primary, secondary: a.secondary, tertiary: a.tertiary });
                    art = Some(a);
                }
            }
        }
        if let Some(a) = art {
            let old = self.media_art.take();
            for &(ti, prev) in &self.media_tex {
                if let Some(src) = if prev { old.as_ref() } else { Some(&a) }
                    && swap_image(gpu, &mut self.texs[ti], src.w, src.h, &src.rgba)
                {
                    // the texture's own set still names the destroyed view
                    self.write_set(gpu, self.texs[ti].sets[0], 0, self.texs[ti].images[0].view);
                }
            }
            self.media_art = Some(a);
            self.target_gen = self.target_gen.wrapping_add(1);
        }
        evs
    }

    pub fn load_video(&mut self, gpu: &Gpu, path: &Path, fps: f32, rate: f32) -> R<()> {
        self.load_video_with_loop(gpu, path, fps, rate, true)
    }

    pub fn load_video_with_loop(&mut self, gpu: &Gpu, path: &Path, fps: f32, rate: f32, loop_video: bool) -> R<()> {
        self.unload(gpu);
        let player = VideoPlayer::open_with_loop(path, fps, rate, loop_video)?;
        let sizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: FX_SLOTS as u32 }];
        self.pool = unsafe { gpu.device.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(2).pool_sizes(&sizes), None)? };
        self.video = Some(self.video_state(gpu, player)?);
        self.animated = true;
        Ok(())
    }

    pub fn video_ended(&self) -> bool {
        self.video.as_ref().is_some_and(|v| v.player.ended())
    }

    fn sdr_video_pipe(&self) -> vk::Pipeline {
        self.sdr_video_pipe.unwrap_or(self.video_pipe)
    }

    fn post(&self) -> bool {
        self.video.is_none() && (self.hdr.is_some() || self.swapchain_hdr || self.grade.color.is_some() || self.lut.is_some())
    }

    /// `source` is what video.frag reads: 0 a video, 2 the scene, 32 an HDR scene and its bloom.
    fn grade_push(&self, source: u8) -> ([f32; 4], [f32; 2]) {
        let amount = self.lut.and(self.grade.lut.as_ref()).map_or(0.0, |l| l.1);
        let linear_output = self.swapchain_hdr as u8 * 64;
        let display_hdr = (self.swapchain_hdr && self.hdr.is_some()) as u8 * 128;
        (self.grade.color.unwrap_or([1.0, 1.0, 1.0, 0.0]), [amount, (self.grade.color.is_some() as u8 | source | linear_output | display_hdr) as f32])
    }

    fn write_set(&self, gpu: &Gpu, set: vk::DescriptorSet, binding: u32, view: vk::ImageView) {
        let info = vk::DescriptorImageInfo::default().sampler(self.samplers[2]).image_view(view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let w = vk::WriteDescriptorSet::default().dst_set(set).dst_binding(binding).descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(std::slice::from_ref(&info));
        unsafe { gpu.device.update_descriptor_sets(&[w], &[]) };
    }

    pub fn load_grade(&mut self, gpu: &Gpu) -> R<()> {
        if let Some((path, _)) = self.grade.lut.clone() {
            match load_tex(gpu, std::fs::read(&path)?, false) {
                Ok(t) => {
                    self.texs.push(t);
                    self.lut = Some(self.texs.len() - 1);
                }
                Err(e) => eprintln!("rust-lwpe: image filter {}: {e}", path.display()),
            }
        }
        let lut_view = self.lut.map(|i| self.texs[i].images[0].view);
        if let (Some(v), Some(view)) = (self.video.as_ref(), lut_view) {
            self.write_set(gpu, v.desc_set, 2, view);
        }
        if self.post() {
            self.post_set = unsafe { gpu.device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.pool).set_layouts(&[self.fx_set_layout]))?[0] };
            for b in 0..FX_SLOTS as u32 {
                self.write_set(gpu, self.post_set, b, if b == 2 { lut_view.unwrap_or(self.dummy.view) } else { self.dummy.view });
            }
        }
        Ok(())
    }

    fn video_state(&self, gpu: &Gpu, player: VideoPlayer) -> R<VideoState> {
        let (w, h) = (player.width, player.height);
        let (y_sz, uv_sz) = video::nv12_plane_sizes(w, h);
        let y_tex = Texture::upload(gpu, vk::Format::R8_UNORM, w, h, &[&vec![0u8; y_sz]])?;
        let uv_tex = Texture::upload(gpu, vk::Format::R8G8_UNORM, w / 2, h / 2, &[&vec![128u8; uv_sz]])?;

        let d = &gpu.device;
        let desc_set = unsafe { d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.pool).set_layouts(&[self.fx_set_layout]))?[0] };

        let mut infos = [vk::DescriptorImageInfo::default(); FX_SLOTS];
        infos[0] = vk::DescriptorImageInfo::default().sampler(self.samplers[2]).image_view(y_tex.view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        infos[1] = vk::DescriptorImageInfo::default().sampler(self.samplers[2]).image_view(uv_tex.view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        for item in &mut infos[2..] {
            *item = vk::DescriptorImageInfo::default().sampler(self.samplers[2]).image_view(self.dummy.view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        }
        let writes: Vec<_> = infos
            .iter()
            .enumerate()
            .map(|(i, inf)| {
                vk::WriteDescriptorSet::default()
                    .dst_set(desc_set)
                    .dst_binding(i as u32)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(std::slice::from_ref(inf))
            })
            .collect();
        unsafe { d.update_descriptor_sets(&writes, &[]) };

        let total = (y_sz + uv_sz).max(4) as u64;
        let (stg_buf, stg_mem, stg_ptr) = unsafe {
            let b = d.create_buffer(&vk::BufferCreateInfo::default().size(total).usage(vk::BufferUsageFlags::TRANSFER_SRC), None)?;
            let m = gpu.alloc(d.get_buffer_memory_requirements(b), vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT)?;
            d.bind_buffer_memory(b, m, 0)?;
            let p = d.map_memory(m, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())? as *mut u8;
            (b, m, p)
        };
        Ok(VideoState { player, y_tex, uv_tex, stg_buf, stg_mem, stg_ptr, y_sz, uv_sz, last_seq: 0, desc_set })
    }

    fn video_texture(&mut self, gpu: &Gpu, assets: &Assets, path: &str, t: &tex::Tex) -> R<(GpuTex, VideoTex)> {
        let (off, len) = t.video.ok_or("not a video texture")?;
        let (file, base) = assets.locate(path).ok_or("file not found")?;
        let input = video::subfile(&file, base + off as u64, len as u64);
        let (sw, sh, duration) = video::probe(&input)?;
        let size = video::screen_size([t.width, t.height], cover_scale(self.scene_size, self.video_out));
        let fps = self.video_fps;
        let mtime = std::fs::metadata(&file).and_then(|m| m.modified()).ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        let small = sw as f32 <= self.video_out[0] && sh as f32 <= self.video_out[1];
        let cache = if small { None } else { video::cache_path(&assets.dir, path, size, mtime) };
        let cached = cache.as_ref().filter(|c| c.is_file()).map(|c| c.display().to_string());
        let is_cached = cached.is_some();
        let source = cached.unwrap_or_else(|| input.clone());
        let args = video::texture_args(&source, size, fps, 0.0, is_cached);
        let player = VideoPlayer::open_texture(&args, size, fps)?;
        let convert = cache.filter(|_| !is_cached).and_then(|c| {
            std::fs::create_dir_all(c.parent()?).ok()?;
            let mut cmd = std::process::Command::new("nice");
            cmd.args(["-n", "19", "ffmpeg"]).args(video::convert_args(&input, size, &part_path(&c)));
            let child = crate::sound::die_with_parent(&mut cmd).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().ok()?;
            Some((child, c))
        });
        let st = self.video_state(gpu, player)?;
        let target = Texture::target(gpu, self.sdr_format, size[0], size[1], 1)?;
        let (w, h) = (size[0] as f32, size[1] as f32);
        let g = GpuTex {
            images: vec![target],
            quad_views: vec![],
            sets: vec![],
            uv: [0.0, 0.0, 1.0, 1.0],
            size: [t.width as f32, t.height as f32],
            res: [w, h, w, h],
            fmt_code: 0,
            components: 0,
            frames: vec![],
            sampler: (t.flags & tex::FLAG_NO_INTERP != 0) as usize | ((t.flags & tex::FLAG_CLAMP != 0) as usize) << 1,
        };
        self.animated = true;
        Ok((g, VideoTex { st, tex: 0, layer_ids: Vec::new(), source, cached: is_cached, ready: false, needs_frame: true, paused: false, looping: true, rate: 1.0, size, fps, duration, seek: 0.0, elapsed: 0.0, ended_fired: false, convert }))
    }

    fn update_video_texs(&mut self, gpu: &Gpu, cb: vk::CommandBuffer, dt: f32) {
        let d = &gpu.device;
        let mut syncs: Vec<(i64, f32, bool)> = Vec::new();
        for v in &mut self.video_texs {
            if let Some((c, cache)) = &mut v.convert
                && let Ok(Some(status)) = c.try_wait()
            {
                let part = part_path(cache);
                if status.success() && std::fs::rename(&part, &*cache).is_ok() {
                    let pos = if v.duration > 0.0 { v.elapsed.clamp(0.0, v.duration) } else { 0.0 };
                    let src = cache.display().to_string();
                    let args = video::texture_args_with_rate(&src, v.size, v.fps, pos, v.rate, true);
                    match VideoPlayer::open_texture(&args, v.size, v.fps) {
                        Ok(p) => {
                            v.st.player = p;
                            v.st.last_seq = 0;
                            v.seek = pos;
                            v.elapsed = pos;
                            v.source = src;
                            v.cached = true;
                            if (v.paused || v.rate <= 0.0) && !v.needs_frame {
                                v.st.player.drawn.store(0, Ordering::Relaxed);
                            }
                            eprintln!("rust-lwpe: video texture now plays from {}", cache.display());
                        }
                        Err(e) => eprintln!("rust-lwpe: cached video texture: {e}"),
                    }
                } else {
                    let _ = std::fs::remove_file(&part);
                }
                v.convert = None;
            }
            if !v.paused && dt > 0.0 && v.duration > 0.0 && v.rate > 0.0 {
                v.elapsed += dt * v.rate;
                let mut ended = false;
                if v.elapsed >= v.duration {
                    ended = true;
                    if v.looping {
                        v.elapsed %= v.duration;
                    } else {
                        v.elapsed = v.duration;
                        v.paused = true;
                        v.st.player.drawn.store(0, Ordering::Relaxed);
                    }
                }
                let fire_end = ended && (v.looping || !v.ended_fired);
                if ended && !v.looping {
                    v.ended_fired = true;
                }
                for &id in &v.layer_ids {
                    syncs.push((id, v.elapsed, fire_end));
                }
            }
            if (v.paused || v.rate <= 0.0) && v.ready && !v.needs_frame {
                continue;
            }
            let fresh = unsafe { upload_frame(d, cb, &mut v.st) };
            if fresh {
                v.needs_frame = false;
                if v.paused || v.rate <= 0.0 {
                    v.st.player.drawn.store(0, Ordering::Relaxed);
                }
            }
            if !fresh && v.ready {
                continue;
            }
            v.ready = true;
            let tgt = &self.texs[v.tex].images[0];
            let extent = vk::Extent2D { width: tgt.width, height: tgt.height };
            unsafe {
                gvk::barrier(d, cb, tgt.image, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);
                let att = [vk::RenderingAttachmentInfo::default()
                    .image_view(tgt.view)
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .load_op(vk::AttachmentLoadOp::CLEAR)
                    .store_op(vk::AttachmentStoreOp::STORE)
                    .clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } })];
                let area = vk::Rect2D { offset: vk::Offset2D::default(), extent };
                d.cmd_begin_rendering(cb, &vk::RenderingInfo::default().render_area(area).layer_count(1).color_attachments(&att));
                d.cmd_set_viewport(cb, 0, &[vk::Viewport { x: 0.0, y: 0.0, width: extent.width as f32, height: extent.height as f32, min_depth: 0.0, max_depth: 1.0 }]);
                d.cmd_set_scissor(cb, 0, &[area]);
                let push = Push { mvp: Mat4::IDENTITY.to_cols_array(), uv: [0.0, 0.0, 1.0, 1.0], color: [1.0; 4], size: [1.0, 1.0], extra: [0.0; 2] };
                d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, self.sdr_video_pipe.unwrap_or(self.video_pipe));
                d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, self.refract_layout, 0, &[v.st.desc_set], &[]);
                d.cmd_push_constants(cb, self.refract_layout, vk::ShaderStageFlags::VERTEX, 0, bytes(std::slice::from_ref(&push)));
                d.cmd_bind_vertex_buffers(cb, 0, &[self.quad_ndc.0], &[0]);
                d.cmd_draw(cb, 6, 1, 0, 0);
                d.cmd_end_rendering(cb);
                gvk::barrier(d, cb, tgt.image, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, 1);
            }
        }
        if let Some(rt) = self.scripts.as_mut() {
            for (id, pos, ended) in syncs {
                rt.sync_video_time(id, pos, ended);
            }
        }
    }

    /// Builds the draw of a layer a script made with `createLayer({ model })`. Its script sets everything else through
    /// its `LayerPatch`, so it starts at the defaults.
    #[allow(clippy::too_many_arguments)]
    fn build_script_layer(&mut self, gpu: &Gpu, sc: &Scene, assets: &Assets, cache: &mut HashMap<String, usize>, ubo_bytes: &mut Vec<u8>, patch: &ScriptPatch, layer: &ModelLayer) {
        if self.meta_state.contains_key(&layer.id) {
            self.notes.push(format!("script layer '{}': id {} already exists", layer.name, layer.id));
            return;
        }
        let xform = Xform { origin: [0.0; 3], scale: [1.0; 3], angle: 0.0, angles: [0.0; 3] };
        self.meta_state.insert(layer.id, (None, true, xform));
        self.depth.insert(layer.id, [1.0, 1.0]); // parallaxDepth's default (lib.sceneScript.d.ts)
        let data = patch.models.iter().find(|m| m.id == layer.model && self.script_models.contains_key(&m.id));
        let Some(material) = data.and_then(|m| scene::material(assets, &m.material, &sc.user_props)) else {
            self.notes.push(format!("script layer '{}': no usable geometry or material", layer.name));
            return;
        };
        let img = scene::Image {
            id: layer.id,
            parent: None,
            name: layer.name.clone(),
            visible: true,
            xform,
            local_xform: xform,
            size: [1.0, 1.0],
            fullscreen: false,
            passthrough: false,
            solidlayer: false,
            copy_background: false,
            alignment: "center".into(),
            alpha: 1.0,
            brightness: 1.0,
            color: [1.0; 3],
            color_blend: 0,
            effects: vec![],
            puppet: None,
            anim_layers: vec![],
            model: Some(scene::Model { mesh: ModelMesh::Script(layer.model), depth_test: material.depth_test, depth_write: material.depth_write, cull: material.cull, cast_shadow: false }),
            material,
            shape_quad: false,
            perspective: true,
            cast_shadow: false,
        };
        let before = ubo_bytes.len();
        if let Err(e) = self.build_image_layer(gpu, sc, assets, cache, ubo_bytes, &img, None) {
            ubo_bytes.truncate(before);
            self.notes.push(format!("script layer '{}': {e}", layer.name));
        }
    }

    fn build_image_layer(
        &mut self,
        gpu: &Gpu,
        sc: &Scene,
        assets: &Assets,
        cache: &mut HashMap<String, usize>,
        ubo_bytes: &mut Vec<u8>,
        img: &scene::Image,
        text_state: Option<TextRender>,
    ) -> R<()> {
        if let Some(m @ scene::Model { mesh: ModelMesh::File(path), .. }) = &img.model {
            return self.build_model_layer(gpu, sc, assets, cache, ubo_bytes, img, m, path);
        }
        self.build_layer_draw(gpu, sc, assets, cache, ubo_bytes, img, text_state, None, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_model_layer(
        &mut self,
        gpu: &Gpu,
        sc: &Scene,
        assets: &Assets,
        cache: &mut HashMap<String, usize>,
        ubo_bytes: &mut Vec<u8>,
        img: &scene::Image,
        model: &scene::Model,
        path: &str,
    ) -> R<()> {
        let bytes = assets.read(path).ok_or_else(|| format!("model {path} missing"))?;
        let mut parsed = mdl::parse(&bytes).map_err(|e| format!("model {path}: {e}"))?;
        let submeshes = mdl::usable_meshes(&mut parsed);
        if submeshes.is_empty() {
            return Err(format!("model {path} has no usable mesh").into());
        }
        let skeleton = parsed;
        let total = submeshes.len();
        fn mat_of(m: &mdl::Mesh) -> &str {
            m.materials.first().map(String::as_str).unwrap_or(m.material.as_str())
        }
        let first_mat = submeshes
            .iter()
            .find_map(|m| {
                let mp = mat_of(m);
                scene::material(assets, mp, &sc.user_props).map(|_| mp.to_string())
            })
            .unwrap_or_else(|| mat_of(&submeshes[0]).to_string());
        let mut built = 0usize;
        let mut first_err: Option<Box<dyn std::error::Error>> = None;
        for (mi, mesh) in submeshes.into_iter().enumerate() {
            let mat_path = mat_of(&mesh);
            let is_primary = !first_mat.is_empty() && mat_path == first_mat;
            let (mat, depth_test, depth_write, cull) = if is_primary {
                (img.material.clone(), model.depth_test, model.depth_write, model.cull)
            } else {
                match submesh_material(assets, mat_path, &sc.user_props) {
                    Some(resolved) => resolved,
                    None => {
                        self.notes.push(format!("model '{}' submesh {mi}: material '{mat_path}' missing or unreadable", img.name));
                        continue;
                    }
                }
            };
            let sub_img = scene::Image {
                material: mat,
                model: Some(scene::Model {
                    mesh: model.mesh.clone(),
                    depth_test,
                    depth_write,
                    cull,
                    cast_shadow: model.cast_shadow,
                }),
                ..img.clone()
            };
            let preloaded = if mesh.static_verts.is_empty() {
                PreloadedMesh::Skinned(skeleton.clone(), mesh.verts, mesh.indices)
            } else {
                PreloadedMesh::Static(mesh)
            };
            let before = ubo_bytes.len();
            match self.build_layer_draw(gpu, sc, assets, cache, ubo_bytes, &sub_img, None, Some(preloaded), is_primary) {
                Ok(()) => built += 1,
                Err(e) => {
                    ubo_bytes.truncate(before);
                    if total == 1 {
                        return Err(e);
                    }
                    self.notes.push(format!("model '{}' submesh {mi}: {e}", img.name));
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if built == 0 {
            return Err(first_err.unwrap_or_else(|| format!("model {path} has no usable mesh").into()));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn build_layer_draw(
        &mut self,
        gpu: &Gpu,
        sc: &Scene,
        assets: &Assets,
        cache: &mut HashMap<String, usize>,
        ubo_bytes: &mut Vec<u8>,
        img: &scene::Image,
        text_state: Option<TextRender>,
        preloaded: Option<PreloadedMesh>,
        primary_material: bool,
    ) -> R<()> {
        if img.passthrough && img.effects.is_empty() {
            return Ok(());
        }
        let mut puppet_data = img.puppet.as_deref().and_then(|mp| {
            let bytes = assets.read(mp)?;
            let mut parsed = mdl::parse(&bytes).ok()?;
            let mut verts = Vec::new();
            let mut indices = Vec::new();
            for m in std::mem::take(&mut parsed.meshes) {
                let Ok(base) = u16::try_from(verts.len()) else { break };
                verts.extend_from_slice(&m.verts);
                indices.extend(m.indices.iter().filter_map(|&i| base.checked_add(i)));
            }
            (!verts.is_empty() && !indices.is_empty()).then_some((parsed, verts, indices))
        });
        let mesh_data = match &img.model {
            Some(m) => {
                let mesh = match preloaded {
                    Some(PreloadedMesh::Static(mesh)) => Some(mesh),
                    Some(PreloadedMesh::Skinned(skel, verts, indices)) => {
                        puppet_data = Some((skel, verts, indices));
                        None
                    }
                    None => None,
                };
                Some((m, mesh))
            }
            None => None,
        };
        let script_mesh = matches!(img.model, Some(scene::Model { mesh: ModelMesh::Script(_), .. }));

        let tex0 = if img.shape_quad {
            None
        } else if let Some(ref tr) = text_state {
            Some(tr.tex_idx)
        } else {
            let tex0_name = img.material.textures.first().filter(|t| !t.is_empty() && !t.starts_with("_rt_"));
            if let Some(n) = tex0_name {
                match self.texture(gpu, assets, cache, n) {
                    Some(i) => Some(i),
                    None => return Err(format!("texture {n} not loadable").into()),
                }
            } else if img.material.textures.first().map(String::as_str) == Some("_rt_FullFrameBuffer") || img.passthrough || img.solidlayer || (img.model.is_some() && img.material.textures.is_empty()) {
                None
            } else {
                return Err(format!("has no texture (shader {})", img.material.shader).into());
            }
        };

        if let Some(t0) = tex0 {
            self.animated |= self.texs[t0].frames.len() > 1;
            if let Some(vt) = self.video_texs.iter_mut().find(|v| v.tex == t0) {
                if !vt.layer_ids.contains(&img.id) {
                    vt.layer_ids.push(img.id);
                }
            }
        }
        let t0_size = tex0.map(|i| self.texs[i].size).unwrap_or([100.0, 100.0]);
        let mut size = if img.size[0] > 0.0 && img.size[1] > 0.0 { img.size } else { t0_size };
        let base_size = size;
        let mut x = img.xform;
        if img.fullscreen {
            size = [sc.width, sc.height];
            x.origin = [sc.width / 2.0, sc.height / 2.0, 0.0];
        }
        let pivot = text_state.as_ref().map_or([0.0; 2], |t| t.spec.pivot_offset(size));
        let (model, [w, h]) = image_model(x, img.perspective, size, &img.alignment, pivot);

        let dim = if img.fullscreen && img.passthrough {
            [0u32, 0u32]
        } else if img.shape_quad {
            [(sc.width * 0.5).round().max(1.0) as u32, (sc.height * 0.5).round().max(1.0) as u32]
        } else {
            [(size[0].round().max(1.0) as u32), (size[1].round().max(1.0) as u32)]
        };

        struct Spec {
            dir: Option<String>,
            mat: Material,
            target: Option<String>,
            binds: Vec<(usize, String)>,
            combos: Vec<(String, i32)>,
            constants: Vec<(String, Value)>,
            textures: Vec<(usize, String)>,
            fx_id: Option<(usize, usize)>,
            passthrough_final: bool,
        }

        let mut specs = Vec::new();
        if !img.shape_quad {
            specs.push(Spec {
                dir: None,
                mat: img.material.clone(),
                target: None,
                binds: vec![],
                combos: vec![],
                constants: vec![],
                textures: vec![],
                fx_id: None,
                passthrough_final: false,
            });
        }
        let mut fbos: HashMap<String, (u32, vk::Format)> = HashMap::new();
        for (fx_idx, fx) in img.effects.iter().enumerate() {
            for fb in &fx.fbos {
                fbos.insert(fb.name.clone(), (fb.scale, if fb.wide { self.scene_format } else { self.sdr_format }));
            }
            for (pass_idx, ep) in fx.passes.iter().enumerate() {
                specs.push(Spec {
                    dir: (!fx.effect_dir.is_empty()).then(|| fx.effect_dir.clone()),
                    mat: ep.material.clone(),
                    target: ep.target.clone(),
                    binds: ep.binds.clone(),
                    combos: ep.combos.clone(),
                    constants: ep.constants.clone(),
                    textures: ep.textures.clone(),
                    fx_id: Some((fx_idx, pass_idx)),
                    passthrough_final: false,
                });
            }
        }
        if specs.is_empty() {
            return Ok(());
        }
        if !img.shape_quad
            && (img.color_blend > 0 || img.effects.iter().any(|e| e.visible.is_some()))
            && let Some(mut pm) = scene::material(assets, "materials/util/effectpassthrough.json", &Default::default())
        {
            let (combo_blend, final_blend) = passthrough_blend(img.color_blend, specs[0].mat.blend);
            pm.blend = final_blend;
            specs.push(Spec {
                dir: None,
                mat: pm,
                target: None,
                binds: vec![],
                combos: vec![("BLENDMODE".into(), combo_blend)],
                constants: vec![],
                textures: vec![],
                fx_id: None,
                passthrough_final: true,
            });
        }
        let m = specs.len();
        if img.shape_quad {
            // WE's ShapeLayer draws its final effect pass directly to the scene with additive blending.
            specs[m - 1].mat.blend = Blend::Additive;
        } else if m > 1 {
            let passthrough_final = specs[m - 1].passthrough_final;
            let base_blend = specs[0].mat.blend;
            if !passthrough_final {
                specs[m - 1].mat.blend = base_blend;
            }
            specs[m - 1].mat.depth_test = specs[0].mat.depth_test;
            specs[m - 1].mat.depth_write = specs[0].mat.depth_write;
            specs[m - 1].mat.cull = specs[0].mat.cull;
            specs[0].mat.blend = pass0_blend(img.color_blend, passthrough_final, base_blend);
        }

        let mut pp_write = 0usize;
        let mut as_input: Option<TexRef> = if let Some(t0) = tex0 {
            Some(TexRef::Asset(t0))
        } else if let Some(rt) = img.material.textures.first().and_then(|n| builtin_render_target_ref(n)) {
            if !self.reflection && matches!(rt, TexRef::MipMappedFb | TexRef::Reflection) {
                None
            } else {
                match rt {
                    TexRef::FullFb => self.needs_full_fb = true,
                    TexRef::MipMappedFb => self.needs_mipmapped_fb = true,
                    TexRef::Reflection => self.needs_reflection_fb = true,
                    _ => {}
                }
                Some(rt)
            }
        } else {
            None
        };
        let mut in_target_seq = false;
        let mut effect_input: Option<TexRef> = None;
        let mut snapshot_before = img.copy_background;
        if snapshot_before {
            self.needs_full_fb = true;
        }

        let self_comp_a = format!("_rt_imageLayerComposite_{}_a", img.id);
        let self_comp_b = format!("_rt_imageLayerComposite_{}_b", img.id);

        let mut compiled_passes = Vec::with_capacity(m);
        for (k, sp) in specs.iter().enumerate() {
            let mut dst = if m == 1 {
                PassDst::Scene
            } else if k == 0 {
                PassDst::Scratch(dim[0], dim[1], pp_write)
            } else if let Some(tname) = &sp.target {
                if !in_target_seq {
                    effect_input = as_input.clone();
                    in_target_seq = true;
                }
                let (s, format) = fbos.get(tname).copied().unwrap_or((1, self.scene_format));
                PassDst::Named(tname.clone(), dim[0] / s, dim[1] / s, format)
            } else if k == m - 1 {
                PassDst::Scene
            } else {
                PassDst::Scratch(dim[0], dim[1], pp_write)
            };

            // Determine texture bindings cleanly: binds > ov.textures > mat.textures > defaults
            let mut slot_names: BTreeMap<usize, String> = BTreeMap::new();
            for (i, t) in sp.mat.textures.iter().enumerate() {
                if !t.is_empty() {
                    slot_names.insert(i, t.clone());
                }
            }
            for (i, t) in &sp.textures {
                slot_names.insert(*i, t.clone());
            }
            for (i, t) in &sp.binds {
                slot_names.insert(*i, t.clone());
            }

            let mut slot_ids: Vec<usize> = slot_names.keys().copied().collect();
            if k > 0 || as_input.is_some() {
                if !slot_ids.contains(&0) {
                    slot_ids.push(0);
                }
            }
            slot_ids.sort_unstable();
            let mut bound_slots: Vec<(usize, u32)> = Vec::with_capacity(slot_ids.len());
            for i in slot_ids {
                // a PBR mask's painted components ride on its .tex flags
                let r = slot_names.get(&i).filter(|_| i < FX_SLOTS).and_then(|n| {
                    self.resolve_tex_ref(gpu, assets, cache, n, &self_comp_a, &self_comp_b, &fbos, dim, &effect_input, &as_input, is_morph_slot(&sp.mat.shader, i))
                });
                let encoded = if let Some(TexRef::Asset(t)) = r {
                    let texture = &self.texs[t];
                    shader::encode_bound_slot(texture.components, texture.fmt_code)
                } else {
                    0
                };
                bound_slots.push((i, encoded));
            }

            let slot0_ref = slot_names.get(&0).and_then(|n| {
                self.resolve_tex_ref(gpu, assets, cache, n, &self_comp_a, &self_comp_b, &fbos, dim, &effect_input, &as_input, false)
            }).or_else(|| as_input.clone());
            let slot1_ref = slot_names.get(&1).and_then(|n| {
                self.resolve_tex_ref(gpu, assets, cache, n, &self_comp_a, &self_comp_b, &fbos, dim, &effect_input, &as_input, false)
            });
            let fmt0 = match slot0_ref { Some(TexRef::Asset(i)) => self.texs[i].fmt_code, _ => 0 };
            let fmt1 = match slot1_ref { Some(TexRef::Asset(i)) => self.texs[i].fmt_code, _ => 0 };

            let mut combos: BTreeMap<String, i32> = BTreeMap::new();
            for (ck, cv) in &sp.mat.combos {
                let key = ck.to_ascii_uppercase();
                if !key.starts_with("LIGHTS_") {
                    combos.insert(key, *cv);
                }
            }
            for (ck, cv) in &sp.combos {
                let key = ck.to_ascii_uppercase();
                if !key.starts_with("LIGHTS_") {
                    combos.insert(key, *cv);
                }
            }
            if k == 0 && tex0.is_some_and(|i| self.texs[i].frames.len() > 1) {
                combos.insert("SPRITESHEET".into(), 1);
            }
            let is_mesh = k == 0 && mesh_data.is_some();
            if is_mesh {
                // model shaders light by default: LIGHTING is 1 in their [COMBO] line, which materials leave out
                combos.entry("LIGHTING".into()).or_insert(1);
            }
            shader::apply_reflection_setting(&mut combos, self.reflection);
            let lit = combos.get("LIGHTING").is_some_and(|&v| v != 0);
            let reflective = combos.get("REFLECTION").is_some_and(|&v| v != 0);
            shader::apply_ssao_setting(&mut combos, self.ssao, self.ortho, lit && matches!(dst, PassDst::Scene));
            if lit {
                // as wallpaper64.exe does: the light counts, and a head-on view vector for 2D quads
                if !is_mesh {
                    combos.insert("SCENE_ORTHO".into(), 1);
                }
                add_light_combos(&self.lights, &self.shadow_maps, &mut combos);
            } else if reflective && !is_mesh {
                combos.insert("SCENE_ORTHO".into(), 1);
            }
            let skinned = k == 0 && puppet_data.is_some();
            if skinned {
                if let Some((ref m_mdl, _, _)) = puppet_data {
                    if !m_mdl.bones.is_empty() {
                        combos.insert("SKINNING".into(), 1);
                        combos.insert("BONECOUNT".into(), m_mdl.bones.len() as i32);
                        if m_mdl.has_alpha_tracks {
                            combos.insert("SKINNING_ALPHA".into(), 1);
                        }
                    }
                }
            }
            let prelighting = should_use_prelighting(k, is_mesh, skinned, &dst, reflective, img.passthrough, &sp.mat.shader);
            if prelighting {
                combos.insert("PRELIGHTING".into(), 1);
            }
            let quad_ndc = match dst {
                PassDst::Scene => img.fullscreen && img.passthrough,
                PassDst::Scratch(..) if k == 0 => img.fullscreen && img.passthrough,
                _ => true,
            };
            if sp.mat.shader == "passthrough" && !quad_ndc {
                combos.insert("TRANSFORM".into(), 1);
            }
            if self.hdr.is_some() {
                // only defined in HDR scenes: some shaders test it with #ifdef
                combos.insert("HDR".into(), 1);
            }
            let combo_vec: Vec<_> = combos.into_iter().collect();

            if skinned
                && let Some((m_mdl, ..)) = &puppet_data
                && (m_mdl.bones.len() as u64).saturating_mul(64) > gpu.max_ubo_range()
            {
                unsafe { free_passes(&gpu.device, std::mem::take(&mut compiled_passes)) };
                return Err(format!("its {} bones exceed the GPU uniform limit of {} bytes", m_mdl.bones.len(), gpu.max_ubo_range()).into());
            }

            let sh = match shader::compile_shader(assets, sp.dir.as_deref(), &sp.mat.shader, &combo_vec, &bound_slots, fmt0, fmt1) {
                Ok(sh) => sh,
                Err(e) => {
                    unsafe { free_passes(&gpu.device, std::mem::take(&mut compiled_passes)) };
                    return Err(match sp.fx_id {
                        Some((fx, _)) => Box::new(EffectFailed { fx, msg: e.split("--- source ---").next().unwrap_or(&e).trim().to_string() }),
                        None => e.into(),
                    });
                }
            };

            if skinned && sh.ubo_size as u64 > gpu.max_ubo_range() {
                unsafe { free_passes(&gpu.device, std::mem::take(&mut compiled_passes)) };
                return Err(format!("its bones need {} bytes of uniforms, the GPU allows {}", sh.ubo_size, gpu.max_ubo_range()).into());
            }

            if is_mesh
                && script_mesh
                && let Some((_, input)) = sh.attrs.iter().find(|(_, n)| n != "a_Position" && n != "a_TexCoordVec4")
            {
                return Err(format!("the script's vertex format has no {input} for shader {}", sp.mat.shader).into());
            }

            // Populate default textures when slot is not explicitly set
            for (di, dn) in &sh.default_textures {
                if dn == shader::RAW_ATLAS || dn == shader::SSAO_TEX {
                    // no sampler of the shader's own reads this slot, whatever the material names there
                    slot_names.insert(*di, dn.clone());
                }
                slot_names.entry(*di).or_insert_with(|| dn.clone());
            }

            let receives_ssao = sh.default_textures.iter().any(|(_, n)| n == shader::SSAO_TEX);
            let mut slots: [Option<TexRef>; FX_SLOTS] = std::array::from_fn(|_| None);
            slots[0] = slot0_ref.clone();
            for (idx, name) in &slot_names {
                if *idx < FX_SLOTS {
                    if *idx == 0 && slots[0].is_some() && !sp.binds.iter().any(|(bi, _)| *bi == 0) && sp.textures.iter().all(|(ti, _)| *ti != 0) && sp.mat.textures.first().is_none_or(String::is_empty) {
                        continue;
                    }
                    if let Some(tr) = self.resolve_tex_ref(gpu, assets, cache, name, &self_comp_a, &self_comp_b, &fbos, dim, &effect_input, &as_input, is_morph_slot(&sp.mat.shader, *idx)) {
                        slots[*idx] = Some(tr);
                    }
                }
            }
            for s in slots.iter().flatten() {
                match s {
                    TexRef::FullFb => {
                        // any pass reading the framebuffer sees the scene as it was before this layer
                        self.needs_full_fb = true;
                        snapshot_before = true;
                    }
                    TexRef::MipMappedFb => {
                        self.needs_mipmapped_fb = true;
                    }
                    TexRef::Reflection => {
                        self.needs_reflection_fb = true;
                    }
                    TexRef::FullDepth => {
                        self.needs_full_depth = true;
                        self.forward_reads_full_depth = true;
                        self.needs_depth = true;
                    }
                    TexRef::Ssao => {
                        self.needs_ssao = true;
                        self.needs_full_depth = true;
                        self.needs_depth = true;
                    }
                    _ => {}
                }
            }

            let offscreen = !matches!(dst, PassDst::Scene);
            let depth_cull = if is_mesh {
                mesh_data.as_ref().map(|(m, _)| (m.depth_test, m.depth_write, m.cull))
            } else if img.perspective && !offscreen && (sp.mat.depth_test || sp.mat.depth_write || sp.mat.cull) {
                self.needs_depth |= sp.mat.depth_test || sp.mat.depth_write;
                Some((sp.mat.depth_test, sp.mat.depth_write, sp.mat.cull))
            } else {
                None
            };
            let format = if let PassDst::Named(.., f) = dst { f } else { self.scene_format };
            let samples = if offscreen { vk::SampleCountFlags::TYPE_1 } else { self.msaa_samples };
            let verts = match (skinned, is_mesh, script_mesh) {
                (true, ..) => VertexLayout::Skinned,
                (_, true, true) => VertexLayout::Script,
                (_, true, false) => VertexLayout::Mesh,
                (_, false, _) => VertexLayout::Quad,
            };
            let pipe = self.fx_pipeline(gpu, format, &sh.vert_spv, &sh.frag_spv, sp.mat.blend, offscreen, verts, depth_cull, samples)?;
            let alpha_test_tc = sp.mat.alpha_test.then_some(sh.tex_coord_varying).flatten();
            let depth_prepass_pipe = if self.build_depth_prepass
                && !self.ortho
                && !offscreen
                && in_depth_prepass(depth_cull, sp.mat.blend, alpha_test_tc.is_some(), &sh)
            {
                let cull = depth_cull.is_some_and(|(_, _, c)| c);
                let write_normals = self.depth_prepass_writes_normals;
                let frag_spv = if write_normals || alpha_test_tc.is_some() {
                    shader::compile_depth_prepass_frag(write_normals, sh.world_normal_varying, alpha_test_tc).ok()
                } else {
                    None
                };
                if (write_normals || alpha_test_tc.is_some()) && frag_spv.is_none() {
                    vk::Pipeline::null()
                } else {
                    self.depth_prepass_pipeline(gpu, &sh.vert_spv, frag_spv.as_deref(), verts, cull, write_normals, samples)
                        .unwrap_or(vk::Pipeline::null())
                }
            } else {
                vk::Pipeline::null()
            };

            let align = gpu.ubo_align as usize;
            let aligned = sh.ubo_size.next_multiple_of(align);
            let ubo_off = ubo_bytes.len();
            ubo_bytes.resize(ubo_off + aligned, 0);
            let mut ubo_init = vec![0u8; sh.ubo_size];

            write_static_uniforms(&sh, &mut ubo_init, sc, &self.lights, &self.shadow_maps, img, sp.passthrough_final, &sp.mat.constants, &sp.constants);
            for (idx, tr) in slots.iter().enumerate() {
                if let Some(TexRef::Asset(ti)) = tr {
                    sh.write_f32(&mut ubo_init, &format!("g_Texture{idx}Resolution"), &self.texs[*ti].res);
                    let levels = self.texs[*ti].images.first().map_or(1, |img| img.levels);
                    sh.write_f32(&mut ubo_init, &format!("g_Texture{idx}MipMapInfo"), &[mip_map_info(levels)]);
                }
            }
            if let Some(TexRef::Asset(t0)) = slots[0] {
                let u = self.texs[t0].uv;
                sh.write_f32(&mut ubo_init, "g_Texture0Rotation", &[u[2], 0.0, 0.0, u[3]]);
                sh.write_f32(&mut ubo_init, "g_Texture0Translation", &[u[0], u[1]]);
            } else {
                sh.write_f32(&mut ubo_init, "g_Texture0Rotation", &[1.0, 0.0, 0.0, 1.0]);
                sh.write_f32(&mut ubo_init, "g_Texture0Translation", &[0.0, 0.0]);
            }

            let rig = if skinned {
                if let Some((m_mdl, mut verts, indices)) = puppet_data.as_ref().map(|(m, v, i)| (m.clone(), v.clone(), i.clone())) {
                    if let Some(TexRef::Asset(t0)) = slots[0] {
                        let u = self.texs[t0].uv;
                        if (u[2] - 1.0).abs() > 1e-4 || (u[3] - 1.0).abs() > 1e-4 {
                            for v in &mut verts {
                                v.uv[0] *= u[2];
                                v.uv[1] *= u[3];
                            }
                        }
                    }
                    let nb = m_mdl.bones.len();
                    clear_stray_bones(&mut verts, nb);
                    let mut bones_buf = vec![0.0f32; nb * 12];
                    let mut alpha_buf = vec![1.0f32; nb];
                    if nb > 0 {
                        m_mdl.evaluate(&img.anim_layers, 0.0, &mut bones_buf, &mut alpha_buf);
                        sh.write_f32(&mut ubo_init, "g_Bones", &bones_buf);
                        sh.write_f32(&mut ubo_init, "g_BonesAlpha", &alpha_buf);
                    }
                    if !img.anim_layers.is_empty() && !m_mdl.anims.is_empty() {
                        self.animated = true;
                    }
                    let vb = gpu.buffer(bytes(&verts), vk::BufferUsageFlags::VERTEX_BUFFER)?;
                    let ib = gpu.buffer(bytes(&indices), vk::BufferUsageFlags::INDEX_BUFFER)?;
                    let f_bones = sh.ubo_fields.iter().find(|f| f.name == "g_Bones").cloned();
                    let f_bones_alpha = sh.ubo_fields.iter().find(|f| f.name == "g_BonesAlpha").cloned();
                    let caster = if is_mesh {
                        if mesh_data.as_ref().is_some_and(|(m, _)| m.cast_shadow) {
                            if nb > 0 {
                                bone_slots(f_bones.as_ref(), None)
                            } else {
                                Some(BoneSlots { bones: 0, alphas: u32::MAX, count: 0 })
                            }
                        } else {
                            None
                        }
                    } else if img.cast_shadow {
                        bone_slots(f_bones.as_ref(), f_bones_alpha.as_ref())
                    } else {
                        None
                    };
                    Some(PuppetRig {
                        caster,
                        mdl: m_mdl,
                        layers: img.anim_layers.clone(),
                        vb,
                        ib,
                        index_count: indices.len() as u32,
                        mesh_size: size,
                        f_bones,
                        f_bones_alpha,
                        bones_buf,
                        alpha_buf,
                    })
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((m, _)) = mesh_data.as_ref().filter(|_| is_mesh) {
                self.needs_depth |= m.depth_test || m.depth_write;
            }
            let mesh = match mesh_data.as_ref().filter(|_| is_mesh) {
                Some((scene::Model { mesh: ModelMesh::Script(id), .. }, _)) => Some(PassMesh::Script(*id)),
                Some((m, Some(mesh))) => {
                    let mut verts = mesh.static_verts.clone();
                    if let Some(TexRef::Asset(t0)) = slots[0] {
                        // padded textures shrink the UVs, as for puppets
                        let u = self.texs[t0].uv;
                        if (u[2] - 1.0).abs() > 1e-4 || (u[3] - 1.0).abs() > 1e-4 {
                            for v in verts.as_chunks_mut::<48>().0 {
                                for (o, sc) in [(40, u[2]), (44, u[3])] {
                                    let f = f32::from_le_bytes(v[o..o + 4].try_into().unwrap()) * sc;
                                    v[o..o + 4].copy_from_slice(&f.to_le_bytes());
                                }
                            }
                        }
                    }
                    let vb = gpu.buffer(&verts, vk::BufferUsageFlags::VERTEX_BUFFER)?;
                    let ib = gpu.buffer(bytes(&mesh.indices), vk::BufferUsageFlags::INDEX_BUFFER)?;
                    Some(PassMesh::Static(StaticMesh { vb, ib, index_count: mesh.indices.len() as u32, cast_shadow: m.cast_shadow }))
                }
                Some((m, None)) => Some(PassMesh::Skinned { cast_shadow: m.cast_shadow }),
                None => None,
            };
            ubo_bytes[ubo_off..ubo_off + sh.ubo_size].copy_from_slice(&ubo_init);

            let find_f = |n: &str| sh.ubo_fields.iter().find(|f| f.name == n).cloned();
            let dyn_f = DynUbo {
                mvp: find_f("g_ModelViewProjectionMatrix"),
                mvp_inv: find_f("g_ModelViewProjectionMatrixInverse"),
                eff_mvp: find_f("g_EffectModelViewProjectionMatrix"),
                vp: find_f("g_ViewProjectionMatrix"),
                time: find_f("g_Time"),
                daytime: find_f("g_Daytime"),
                texel: find_f("g_TexelSize"),
                texel_half: find_f("g_TexelSizeHalf"),
                screen: find_f("g_Screen"),
                tex0_rot: find_f("g_Texture0Rotation"),
                tex0_trans: find_f("g_Texture0Translation"),
                alpha: find_f("g_Alpha"),
                user_alpha: find_f("g_UserAlpha"),
                color: find_f("g_Color"),
                color4: find_f("g_Color4"),
                audio16_l: find_f("g_AudioSpectrum16Left"),
                audio16_r: find_f("g_AudioSpectrum16Right"),
                audio32_l: find_f("g_AudioSpectrum32Left"),
                audio32_r: find_f("g_AudioSpectrum32Right"),
                audio64_l: find_f("g_AudioSpectrum64Left"),
                audio64_r: find_f("g_AudioSpectrum64Right"),
                pointer: find_f("g_PointerPosition"),
                pointer_last: find_f("g_PointerPositionLast"),
                pointer_state: find_f("g_PointerState"),
                parallax: find_f("g_ParallaxPosition"),
                model: find_f("g_ModelMatrix").filter(|_| lit || reflective || is_mesh),
                eye: find_f("g_EyePosition").filter(|_| is_mesh || (img.perspective && matches!(dst, PassDst::Scene))),
                normal: find_f("g_NormalModelMatrix").filter(|_| is_mesh || (img.perspective && matches!(dst, PassDst::Scene))),
                alt_model: find_f("g_AltModelMatrix").filter(|_| prelighting),
                alt_normal: find_f("g_AltNormalModelMatrix").filter(|_| prelighting),
                alt_vp: find_f("g_AltViewProjectionMatrix").filter(|_| prelighting),
                view_up: find_f("g_ViewUp").filter(|_| is_mesh || (img.perspective && matches!(dst, PassDst::Scene))),
                view_right: find_f("g_ViewRight").filter(|_| is_mesh || (img.perspective && matches!(dst, PassDst::Scene))),
                view_forward: find_f("g_ViewForward").filter(|_| is_mesh || (img.perspective && matches!(dst, PassDst::Scene))),
                shadow_proj: find_f("g_LFeature_ShadowProjection"),
                ssao_texel: find_f("g_TextureSSAOTexel"),
                depth_linearize: find_f("g_DepthLinearizeParams"),
                depth_linearize_persp: find_f("g_DepthLinearizeParamsPerspective"),
            };
            if dyn_f.time.is_some() {
                self.animated = true;
            }
            self.uses_pointer |= dyn_f.pointer.is_some() || dyn_f.pointer_last.is_some() || dyn_f.pointer_state.is_some();
            let res_fields: Vec<_> = (0..FX_SLOTS).filter_map(|i| find_f(&format!("g_Texture{i}Resolution")).map(|f| (i, Some(f)))).collect();
            let mipmap_fields: Vec<_> = (0..FX_SLOTS).filter_map(|i| find_f(&format!("g_Texture{i}MipMapInfo")).map(|f| (i, f))).collect();
            let fx_fields: Vec<_> = sh
                .params
                .iter()
                .filter_map(|par| find_f(&par.glsl_name).map(|f| (par.material_key.trim().to_string(), f)))
                .collect();

            let custom_vb = if !quad_ndc && rig.is_none() && mesh.is_none() {
                if img.shape_quad {
                    resolve_shape_quad_points(&sp.constants, &sp.mat.constants, &sh.params)
                        .map(|pts| gpu.buffer(bytes(&shape_quad_verts(pts)), vk::BufferUsageFlags::VERTEX_BUFFER))
                        .transpose()?
                } else if let Some(TexRef::Asset(t0)) = slots[0] {
                    let u = self.texs[t0].uv;
                    if (u[2] - 1.0).abs() > 1e-4 || (u[3] - 1.0).abs() > 1e-4 {
                        Some(make_pos_tex_vb(gpu, -0.5, 0.5, 0.5, -0.5, u[2], u[3])?)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let desc_set = unsafe { gpu.device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.pool).set_layouts(&[self.fx_set_layout]))?[0] };
            let tex0_anim = matches!(slots[0], Some(TexRef::Asset(ti)) if self.texs[ti].frames.len() > 1);
            let (pass_model, pass_size) = pass_transform(is_mesh, rig.is_some(), x, (model, [w, h]));

            let light_fields = LIGHT_UNIFORMS.map(find_f);
            compiled_passes.push(ShaderPass {
                pipeline: pipe,
                depth_prepass_pipe,
                receives_ssao,
                dst: std::mem::replace(&mut dst, PassDst::Scene), // moved into Pass
                quad_ndc,
                passthrough_copy: img.passthrough && k == 0,
                passthrough_final: sp.passthrough_final,
                reflective,
                prelighting,
                custom_vb,
                rig,
                model: pass_model,
                mesh,
                depth_cull,
                fx_id: sp.fx_id,
                fx_fields,
                light_fields,
                primary_material,
                size: pass_size,
                fullscreen_passthrough: img.fullscreen && img.passthrough,
                slots,
                desc_set,
                desc_gen: u64::MAX,
                ubo_off,
                ubo_init,
                dyn_f,
                res_fields,
                mipmap_fields,
                tex0_anim,
            });

            // Advance ping-pong / target state for subsequent pass
            match &compiled_passes.last().unwrap().dst {
                PassDst::Named(n, nw, nh, format) => {
                    as_input = Some(TexRef::Named(n.clone(), *nw, *nh, *format));
                }
                PassDst::Scratch(sw, sh, pw) => {
                    as_input = Some(TexRef::Scratch(*sw, *sh, *pw));
                    pp_write = 1 - *pw;
                    in_target_seq = false;
                    effect_input = None;
                }
                PassDst::Scene => {}
            }
        }

        let di = self.draws.len();
        self.draws_by_id.entry(img.id).or_default().push(di);
        self.draws.push(Draw::ImageLayer {
            parent: img.parent,
            visible: img.visible,
            world_visible: img.visible,
            local_xform: img.local_xform,
            base_size,
            alignment: img.alignment.clone(),
            fullscreen: img.fullscreen,
            perspective: img.perspective,
            alpha: img.alpha,
            brightness: img.brightness,
            overbright: img.material.overbright,
            color: img.color,
            manual_tex_frame: None,
            text_state,
            snapshot_before,
            fx_hidden: img.effects.iter().map(|e| e.visible == Some(false)).collect(),
            passes: compiled_passes,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    /// Draws every visible casting model and puppet into each shadowed light's atlas tiles, at the world matrix its lit
    /// pass uses. Puppets read their bones from that pass's uniforms, written later in this recording: the GPU runs after it.
    unsafe fn shadow_pass(&self, d: &ash::Device, cb: vk::CommandBuffer, sh: &Shadows, views: &[ShadowView], anchors: &[Mat4], time: f32) {
        let datt = vk::RenderingAttachmentInfo::default()
            .image_view(sh.atlas.view)
            .image_layout(vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } });
        let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: sh.atlas.width, height: sh.atlas.height } };
        unsafe {
            gvk::depth_layout(d, cb, sh.atlas.image, vk::ImageLayout::UNDEFINED, vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL);
            d.cmd_begin_rendering(cb, &vk::RenderingInfo::default().render_area(area).layer_count(1).depth_attachment(&datt));
            for v in views {
                let [x, y, width, height] = v.rect;
                d.cmd_set_viewport(cb, 0, &[vk::Viewport { x, y, width, height, min_depth: 0.0, max_depth: 1.0 }]);
                d.cmd_set_scissor(cb, 0, &[shadow_scissor(v.rect)]);
                d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, sh.pipe);
                for (di, dr) in self.draws.iter().enumerate() {
                    let Draw::ImageLayer { world_visible: true, passes, .. } = dr else { continue };
                    for p in passes {
                        let Some(PassMesh::Static(m @ StaticMesh { cast_shadow: true, .. })) = &p.mesh else { continue };
                        let world = p.model * anchors[di] * Mat4::from_scale(Vec3::new(p.size[0], p.size[1], 1.0));
                        d.cmd_push_constants(cb, sh.layout, vk::ShaderStageFlags::VERTEX, 0, bytes(&(v.vp * world).to_cols_array()));
                        d.cmd_bind_vertex_buffers(cb, 0, &[m.vb.0], &[0]);
                        d.cmd_bind_index_buffer(cb, m.ib.0, 0, vk::IndexType::UINT16);
                        d.cmd_draw_indexed(cb, m.index_count, 1, 0, 0, 0);
                    }
                }
                if let Some((layout, pipe)) = sh.skinned {
                    d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
                    for (di, dr) in self.draws.iter().enumerate() {
                        let Draw::ImageLayer { world_visible: true, passes, .. } = dr else { continue };
                        for p in passes {
                            let (Some(PassMesh::Skinned { cast_shadow: true }), Some(rig)) = (&p.mesh, &p.rig) else { continue };
                            let Some(bones) = rig.caster else { continue };
                            let world = p.model * anchors[di] * Mat4::from_scale(Vec3::new(p.size[0], p.size[1], 1.0));
                            let push = skinned_caster_push(v.vp * world, bones);
                            d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, layout, 0, &[self.ubo_set], &[p.ubo_off as u32]);
                            d.cmd_push_constants(cb, layout, vk::ShaderStageFlags::VERTEX, 0, bytes(std::slice::from_ref(&push)));
                            d.cmd_bind_vertex_buffers(cb, 0, &[rig.vb.0], &[0]);
                            d.cmd_bind_index_buffer(cb, rig.ib.0, 0, vk::IndexType::UINT16);
                            d.cmd_draw_indexed(cb, rig.index_count, 1, 0, 0, 0);
                        }
                    }
                }
                let Some((layout, pipe)) = sh.image else { continue };
                d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
                for (di, dr) in self.draws.iter().enumerate() {
                    let Draw::ImageLayer { world_visible: true, alpha, manual_tex_frame, passes, .. } = dr else { continue };
                    for p in passes {
                        if p.mesh.is_some() {
                            continue;
                        }
                        let (Some(rig), Some(TexRef::Asset(ti))) = (&p.rig, &p.slots[0]) else { continue };
                        let Some(bones) = rig.caster else { continue };
                        let t = &self.texs[*ti];
                        let (frame, _, image) = if p.tex0_anim { tex_frame(&t.frames, *manual_tex_frame, time) } else { ([0.0, 0.0, 1.0, 1.0], 0.0, 0) };
                        let world = p.model * anchors[di] * Mat4::from_scale(Vec3::new(p.size[0], p.size[1], 1.0));
                        // one and two channel textures have no alpha of their own, and p.desc_set binds their unswizzled view where .a == 1.0
                        let Some(push) = caster_push(v.vp * world, frame, bones, !t.quad_views.is_empty(), *alpha) else { continue };
                        let set = t.sets[(image as usize).min(t.sets.len() - 1)];
                        d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, layout, 0, &[set, self.ubo_set], &[p.ubo_off as u32]);
                        d.cmd_push_constants(cb, layout, CASTER_STAGES, 0, bytes(std::slice::from_ref(&push)));
                        d.cmd_bind_vertex_buffers(cb, 0, &[rig.vb.0], &[0]);
                        d.cmd_bind_index_buffer(cb, rig.ib.0, 0, vk::IndexType::UINT16);
                        d.cmd_draw_indexed(cb, rig.index_count, 1, 0, 0, 0);
                    }
                }
            }
            d.cmd_end_rendering(cb);
            gvk::depth_layout(d, cb, sh.atlas.image, vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        }
    }

    fn resolve_tex_ref(
        &mut self,
        gpu: &Gpu,
        assets: &Assets,
        cache: &mut HashMap<String, usize>,
        name: &str,
        self_a: &str,
        self_b: &str,
        fbos: &HashMap<String, (u32, vk::Format)>,
        dim: [u32; 2],
        effect_input: &Option<TexRef>,
        as_input: &Option<TexRef>,
        force_full: bool,
    ) -> Option<TexRef> {
        if name == "previous" || name == self_a || name == self_b {
            return effect_input.clone().or_else(|| as_input.clone());
        }
        if let Some(rt) = builtin_render_target_ref(name) {
            if !self.reflection && matches!(rt, TexRef::MipMappedFb | TexRef::Reflection) {
                return None;
            }
            return Some(rt);
        }
        if name == "_alias_lightCookie" {
            let cookie = light_cookie(&self.lights)?.to_string();
            // WE's default also stands in for a cookie it cannot load (wallpaper64.exe 2.8.42 0x14025d1a6)
            let i = self.texture(gpu, assets, cache, &cookie).or_else(|| self.texture(gpu, assets, cache, scene::DEFAULT_COOKIE))?;
            cache.insert(cookie, i);
            return Some(TexRef::Asset(i));
        }
        if name.starts_with("_alias_") {
            return None;
        }
        if is_render_target(name, fbos) {
            let (s, format) = fbos.get(name).copied().unwrap_or((1, self.scene_format));
            return Some(TexRef::Named(name.to_string(), dim[0] / s, dim[1] / s, format));
        }
        self.texture_ex(gpu, assets, cache, name, force_full).map(TexRef::Asset)
    }

    fn upload_rgba_tex(&mut self, gpu: &Gpu, w: u32, h: u32, rgba: &[u8]) -> R<usize> {
        let mips = rgba_mips(w, h, rgba);
        let img = Texture::upload(gpu, vk::Format::R8G8B8A8_UNORM, w, h, &mips.iter().map(Vec::as_slice).collect::<Vec<_>>())?;
        let d = &gpu.device;
        let sl = [self.set_layout];
        let set = unsafe { d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.pool).set_layouts(&sl))?[0] };
        let info = [vk::DescriptorImageInfo::default()
            .sampler(self.samplers[2])
            .image_view(img.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let wr = [vk::WriteDescriptorSet::default().dst_set(set).descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(&info)];
        unsafe { d.update_descriptor_sets(&wr, &[]) };
        self.texs.push(GpuTex {
            images: vec![img],
            quad_views: vec![],
            sets: vec![set],
            uv: [0.0, 0.0, 1.0, 1.0],
            size: [w as f32, h as f32],
            res: [w as f32, h as f32, w as f32, h as f32],
            fmt_code: 0,
            components: 0,
            frames: vec![([0.0, 0.0, 1.0, 1.0], 1.0, 0)],
            sampler: 2,
        });
        Ok(self.texs.len() - 1)
    }

    fn texture(&mut self, gpu: &Gpu, assets: &Assets, cache: &mut HashMap<String, usize>, name: &str) -> Option<usize> {
        self.texture_ex(gpu, assets, cache, name, false)
    }

    fn texture_ex(&mut self, gpu: &Gpu, assets: &Assets, cache: &mut HashMap<String, usize>, name: &str, force_full: bool) -> Option<usize> {
        let skip_top_mip = self.halve_textures && !force_full && !keep_full_texture_path(name);
        let cache_key = if force_full && self.halve_textures && !keep_full_texture_path(name) {
            format!("{name}\0full")
        } else {
            name.to_string()
        };
        if let Some(&i) = cache.get(&cache_key) {
            return Some(i);
        }
        if let Some(k) = name.strip_prefix("$media") {
            let i = self.upload_rgba_tex(gpu, 1, 1, &[0; 4]).ok()?;
            self.media_tex.push((i, k == "PreviousThumbnail"));
            cache.insert(cache_key, i);
            return Some(i);
        }
        let path = scene::tex_path(name);
        let loaded = match assets.read(&path) {
            None => Err("file not found".into()),
            Some(raw) => match tex::video_range(&raw) {
                Ok(Some(t)) => {
                    drop(raw);
                    self.video_texture(gpu, assets, &path, &t).map(|(g, v)| (g, Some(v)))
                }
                _ => load_tex(gpu, raw, skip_top_mip).map(|g| (g, None)),
            },
        };
        let (t, vt) = match loaded {
            Ok(t) => t,
            Err(e) => {
                self.notes.push(format!("texture {name}: {e}"));
                return None;
            }
        };
        let d = &gpu.device;
        let mut t = t;
        let sl = [self.set_layout];
        for _ in &t.images {
            let set = unsafe { d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.pool).set_layouts(&sl)).ok()?[0] };
            t.sets.push(set);
        }
        for (i, (img, &set)) in t.images.iter().zip(&t.sets).enumerate() {
            let view = t.quad_views.get(i).copied().unwrap_or(img.view);
            let info = [vk::DescriptorImageInfo::default()
                .sampler(self.samplers[t.sampler])
                .image_view(view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let w = [vk::WriteDescriptorSet::default().dst_set(set).descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(&info)];
            unsafe { d.update_descriptor_sets(&w, &[]) };
        }
        self.texs.push(t);
        if let Some(mut v) = vt {
            v.tex = self.texs.len() - 1;
            self.video_texs.push(v);
        }
        cache.insert(cache_key, self.texs.len() - 1);
        Some(self.texs.len() - 1)
    }

    pub fn format(&self) -> vk::Format {
        self.format
    }

    pub fn swapchain_hdr(&self) -> bool {
        self.swapchain_hdr
    }

    pub fn audio_pid(&self) -> Option<i32> {
        self.audio.as_ref().and_then(AudioMonitor::pid)
    }

    pub fn set_audio_recording(&mut self, on: bool) {
        self.recording = on;
        if !on && self.audio.take().is_some() {
            self.audio_zero_pending = true;
        }
    }

    pub fn pids(&self) -> Vec<i32> {
        let players = self.video.iter().chain(self.video_texs.iter().map(|v| &v.st)).filter_map(|v| v.player.pid());
        let converts = self.video_texs.iter().filter_map(|v| v.convert.as_ref().map(|c| c.0.id() as i32));
        players.chain(converts).chain(self.audio.iter().filter_map(AudioMonitor::pid)).collect()
    }

    pub fn unload(&mut self, gpu: &Gpu) {
        self.end_transition(gpu);
        let d = &gpu.device;
        unsafe {
            let _ = d.device_wait_idle();
            for dr in self.draws.drain(..) {
                match dr {
                    Draw::ImageLayer { passes, .. } => free_passes(d, passes),
                    Draw::Particles { buf, mem, .. } => {
                        d.destroy_buffer(buf, None);
                        d.free_memory(mem, None);
                    }
                }
            }
            for (_, m) in self.script_models.drain() {
                m.destroy(d);
            }
            for (_, pipe) in self.fx_pipelines.drain() {
                d.destroy_pipeline(pipe, None);
            }
            for (_, pipe) in self.depth_prepass_pipelines.drain() {
                d.destroy_pipeline(pipe, None);
            }
            if let Some(rq) = self.rect_quad.take() {
                d.unmap_memory(rq.mem);
                d.destroy_buffer(rq.buf, None);
                d.free_memory(rq.mem, None);
            }
            self.depth_resolve = None;
            self.normals_resolve = None;
            self.ssao_pass = None;
            self.ssao_blur_pass = None;
            if self.ubo_buf != vk::Buffer::null() {
                d.destroy_buffer(self.ubo_buf, None);
                d.free_memory(self.ubo_mem, None);
                self.ubo_buf = vk::Buffer::null();
                self.ubo_mem = vk::DeviceMemory::null();
                self.ubo_ptr = std::ptr::null_mut();
            }
            self.destroy_targets(gpu);
            for t in self.texs.drain(..) {
                for v in t.quad_views {
                    d.destroy_image_view(v, None);
                }
                for i in t.images {
                    destroy_tex(gpu, i);
                }
            }
            if self.pool != vk::DescriptorPool::null() {
                d.destroy_descriptor_pool(self.pool, None);
                self.pool = vk::DescriptorPool::null();
            }
            (self.lut, self.post_set) = (None, vk::DescriptorSet::null());
            if self.bloom_add != vk::Pipeline::null() {
                d.destroy_pipeline(self.bloom_add, None);
            }
            if let Some(h) = self.hdr.take() {
                h.quads.into_iter().chain([h.refract, h.bloom, h.bloom_add]).for_each(|p| d.destroy_pipeline(p, None));
            }
            if let Some(m) = self.msaa_pipes.take() {
                m.quads.into_iter().chain([m.refract]).for_each(|p| d.destroy_pipeline(p, None));
            }
            self.msaa_samples = vk::SampleCountFlags::TYPE_1;
            self.scene_format = self.sdr_format;
            self.halve_textures = false;
            if let Some(s) = self.shadow.take() {
                for (layout, pipe) in s.image.into_iter().chain(s.skinned).chain([(s.layout, s.pipe)]) {
                    d.destroy_pipeline(pipe, None);
                    d.destroy_pipeline_layout(layout, None);
                }
                d.destroy_sampler(s.sampler, None);
                destroy_tex(gpu, s.atlas);
            }
            (self.bloom, self.bloom_sets, self.bloom_add) = (None, vec![], vk::Pipeline::null());
            for v in self.video.take().into_iter().chain(self.video_texs.drain(..).map(|mut v| {
                if let Some((mut c, cache)) = v.convert.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                    let _ = std::fs::remove_file(part_path(&cache));
                }
                v.st
            })) {
                d.unmap_memory(v.stg_mem);
                d.destroy_buffer(v.stg_buf, None);
                d.free_memory(v.stg_mem, None);
                destroy_tex(gpu, v.y_tex);
                destroy_tex(gpu, v.uv_tex);
            }
        }
        self.audio = None;
        self.audio_wanted = false;
        self.audio_zero_pending = false;
        self.scripts = None;
        self.timelines = None;
        self.camera_rig = None;
        self.fade_set = vk::DescriptorSet::null();
        self.fade_alpha = 0.0;
        self.pan = [0.0; 2];
        self.turn = None;
        self.camera_layer_frame = None;
        self.sound_cmds.clear();
        self.sound_props.clear();
        self.media = None;
        self.media_tex.clear();
        self.media_art = None;
        self.meta_state.clear();
        self.draws_by_id.clear();
        self.lights.clear();
        self.clear_enabled = true;
        self.needs_full_fb = false;
        self.needs_mipmapped_fb = false;
        self.needs_reflection_fb = false;
        self.needs_depth = false;
        self.needs_full_depth = false;
        self.forward_reads_full_depth = false;
        self.needs_ssao = false;
        self.build_depth_prepass = false;
        self.depth_prepass_writes_normals = false;
        self.scene_fb_layout = vk::ImageLayout::UNDEFINED;
        self.disable_propagation.clear();
        self.last_time = 0.0;
        self.notes.clear();
    }

    /// The camera perspective draws go through: a 3D scene's own camera, filling the render area `px` at its
    /// aspect, or WE's camera for perspective objects in a 2D scene, placed like the 2D scene.
    fn persp_view(&self, out_sz: [f32; 2], place_n: Mat4, flip: Mat4, px: [f32; 2], shake: [f32; 3]) -> PerspView {
        match self.camera {
            Some(cam) => {
                let v = custom_view_proj_3d(&cam, px[0] / px[1], self.cam_fov, self.clip[0], self.clip[1], shake);
                PerspView { vp: flip * v.vp, proj: flip * v.proj, face: flip * v.face, ..v }
            }
            None => {
                let (proj, cam, eye) = model_view_proj_3d_parts(self.scene_size, out_sz, self.persp_fov, self.zoom, shake);
                let face = place_n * cam;
                let proj = place_n * proj;
                match &self.turn {
                    Some(t) => PerspView { vp: face * turned_persp(t, [shake[0], shake[1]]), proj, face, eye, right: t.right, up: t.up },
                    None => PerspView { vp: face, proj, face, eye, right: Vec3::X, up: Vec3::Y },
                }
            }
        }
    }

    fn par_shift(&self, di: usize) -> Mat4 {
        let r = self.draw_root.get(di).unwrap_or(&-1);
        match (self.parallax, self.meta_state.get(r), self.depth.get(r)) {
            (Some([amount, ..]), Some(m), Some(&depth)) => {
                let o = parallax_offset([m.2.origin[0], m.2.origin[1]], self.parallax_cam, amount, depth);
                Mat4::from_translation(Vec3::new(o[0], o[1], 0.0))
            }
            _ => Mat4::IDENTITY,
        }
    }

    fn anchor_shift(&self, di: usize) -> Mat4 {
        match &self.draws[di] {
            Draw::ImageLayer { text_state: Some(t), .. } => {
                let [x, y] = anchor_offset(&t.anchor, self.insets);
                Mat4::from_translation(Vec3::new(x, y, 0.0))
            }
            _ => Mat4::IDENTITY,
        }
    }

    fn hit_box(&self, di: usize) -> Option<(Mat4, [f32; 2], bool)> {
        match &self.draws[di] {
            Draw::ImageLayer { perspective, passes, .. } => passes.first().map(|p| (self.par_shift(di) * p.model * self.anchor_shift(di), p.size, *perspective)),
            Draw::Particles { .. } => None,
        }
    }

    fn resolve_meta(&self, parent: Option<i64>, local_vis: bool, local_xf: Xform) -> (bool, Xform) {
        let mut chain = Vec::with_capacity(8);
        let mut cur = parent;
        let mut vis = local_vis;
        while let Some(pid) = cur {
            if chain.len() >= 32 {
                break;
            }
            let Some(&(next_p, pv, pxf)) = self.meta_state.get(&pid) else {
                break;
            };
            vis &= pv;
            chain.push(pxf);
            cur = next_p;
        }
        let mut acc = match chain.pop() {
            Some(root) => root,
            None => return (vis, local_xf),
        };
        while let Some(mid) = chain.pop() {
            acc = scene::fold_xform(acc, mid);
        }
        (vis, scene::fold_xform(acc, local_xf))
    }

    pub fn sounds_ended(&mut self, ids: &[i64]) {
        if let Some(rt) = self.scripts.as_mut() {
            rt.sounds_ended(ids);
        }
    }

    fn rebuild_draw_roots(&mut self) {
        self.draw_root = vec![-1; self.draws.len()];
        self.draw_id = vec![-1; self.draws.len()];
        for (&id, idxs) in &self.draws_by_id {
            let mut root = id;
            for _ in 0..32 {
                match self.meta_state.get(&root).and_then(|m| m.0) {
                    Some(p) => root = p,
                    None => break,
                }
            }
            for &i in idxs {
                self.draw_root[i] = root;
                self.draw_id[i] = id;
            }
        }
    }

    fn apply_camera_frame(&mut self, frame: crate::camera_path::CameraFrame) {
        if self.scene_camera.is_some() {
            self.camera = frame.camera.or(self.scene_camera);
            self.cam_fov = frame.fov.unwrap_or(self.scene_fov);
        } else {
            self.zoom = frame.zoom.unwrap_or(self.scene_zoom);
            self.pan = frame.camera.map_or([0.0; 2], |c| [c.eye[0], c.eye[1]]);
            self.turn = frame.camera.as_ref().and_then(ViewTurn::of);
        }
        self.fade_alpha = frame.fade_alpha;
    }

    /// The camera's offset from the middle of the scene: WE adds the shake to the camera position (2.9.23 `0x14017b93c`).
    fn panned(&self, [x, y, z]: [f32; 3]) -> [f32; 3] {
        [x + self.pan[0], y + self.pan[1], z]
    }

    fn update_effective_camera(&mut self, dt: f32, advance: bool) {
        let tod = Some(crate::playlist::today() as f32);
        if self.scripts.is_none() {
            if let Some(rig) = self.camera_rig.as_mut() {
                rig.sync_layers(&self.meta_state);
                let frame = if advance { rig.step_with_tod(dt, tod) } else { rig.sample_current() };
                self.apply_camera_frame(frame);
            }
        } else if let Some(frame) = self.camera_layer_frame {
            self.apply_camera_frame(frame);
        } else if let Some(frame) = self.camera_rig.as_mut().and_then(|r| if advance { r.step_legacy_with_tod(dt, tod) } else { r.sample_legacy() }) {
            self.apply_camera_frame(frame);
        } else {
            self.camera = self.scene_camera;
            self.cam_fov = self.scene_fov;
            self.zoom = self.scene_zoom;
            self.fade_alpha = 0.0;
            self.pan = [0.0; 2];
            self.turn = None;
        }
    }

    unsafe fn draw_fade(&self, d: &ash::Device, cb: vk::CommandBuffer, rect: vk::Rect2D) {
        if self.swapchain_hdr || self.fade_set == vk::DescriptorSet::null() {
            return;
        }
        let Some(push) = fade_overlay_push(self.fade_color, self.fade_alpha) else {
            return;
        };
        unsafe {
            d.cmd_set_viewport(cb, 0, &[viewport(rect)]);
            d.cmd_set_scissor(cb, 0, &[rect]);
            d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, self.fade_pipe);
            d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, self.refract_layout, 0, &[self.fade_set], &[]);
            d.cmd_push_constants(cb, self.refract_layout, vk::ShaderStageFlags::VERTEX, 0, bytes(std::slice::from_ref(&push)));
            d.cmd_bind_vertex_buffers(cb, 0, &[self.quad_ndc.0], &[0]);
            d.cmd_draw(cb, 6, 1, 0, 0);
        }
    }

    fn apply_patch(&mut self, gpu: &Gpu, patch: &ScriptPatch) {
        self.sound_cmds.extend_from_slice(&patch.sounds);
        self.sound_props.extend_from_slice(&patch.sound_props);
        for (id, verts) in &patch.model_verts {
            let Some(m) = self.script_models.get_mut(id) else { continue };
            if verts.len() <= m.capacity {
                m.write(verts);
                continue;
            }
            match ScriptModel::new(gpu, verts) {
                Ok(new) => std::mem::replace(m, new).destroy(&gpu.device),
                Err(e) => self.notes.push(format!("script model {id}: {e}")),
            }
        }
        for id in &patch.freed_models {
            if let Some(m) = self.script_models.remove(id) {
                m.destroy(&gpu.device);
            }
        }
        // Always update base scene camera/fov even while a camera layer is active so deactivating restores them.
        if self.scene_camera.is_some() {
            if let Some(c) = patch.camera {
                self.scene_camera = Some(c);
            }
            if let Some(f) = patch.fov {
                self.scene_fov = f;
            }
        }
        self.camera_layer_frame = patch.camera_layer;
        if let Some(rig) = self.camera_rig.as_mut() {
            for c in &patch.cameras {
                rig.set_lens(c.id, c.fov, c.zoom);
            }
        }
        let mut dirty_ids: Vec<i64> = Vec::with_capacity(patch.layers.len() + patch.parents.len());
        let mut lights_dirty = false;
        if let Some(c) = patch.scene_clear_enabled {
            self.clear_enabled = c;
        }
        for &(id, block) in &patch.disable_propagation {
            if block {
                self.disable_propagation.insert(id);
            } else {
                self.disable_propagation.remove(&id);
            }
        }
        for cp in &patch.particle_cps {
            for &di in self.draws_by_id.get(&cp.id).into_iter().flatten() {
                if let Draw::Particles { state, .. } = &mut self.draws[di] {
                    state.set_script_control_point(cp.index, cp.pos, cp.angle);
                }
            }
        }
        for &(id, count) in &patch.particle_emits {
            for &di in self.draws_by_id.get(&id).into_iter().flatten() {
                if let Draw::Particles { state, .. } = &mut self.draws[di] {
                    state.emit_burst(count);
                }
            }
        }
        if !patch.video_cmds.is_empty() {
            let mut reopen: BTreeMap<usize, f32> = BTreeMap::new();
            for &(id, cmd) in &patch.video_cmds {
                for (vi, v) in self.video_texs.iter_mut().enumerate().filter(|(_, v)| v.layer_ids.contains(&id)) {
                    match cmd {
                        VideoCmd::Play => {
                            let at_end = !v.looping && v.duration > 0.0 && v.elapsed >= v.duration;
                            if at_end {
                                v.seek = 0.0;
                                v.elapsed = 0.0;
                                v.needs_frame = true;
                                reopen.insert(vi, 0.0);
                            }
                            v.paused = false;
                            v.ended_fired = false;
                        }
                        VideoCmd::Pause => {
                            v.paused = true;
                            v.st.player.drawn.store(0, Ordering::Relaxed);
                        }
                        VideoCmd::Stop => {
                            v.paused = true;
                            v.seek = 0.0;
                            v.elapsed = 0.0;
                            v.ended_fired = false;
                            v.needs_frame = true;
                            v.st.player.drawn.store(0, Ordering::Relaxed);
                            reopen.insert(vi, 0.0);
                        }
                        VideoCmd::Seek(t) => {
                            let pos = if v.duration > 0.0 { t.clamp(0.0, v.duration) } else { t.max(0.0) };
                            let same_pos = (pos - v.elapsed).abs() <= 1e-4 && v.rate <= 0.0 && !v.needs_frame;
                            v.seek = pos;
                            v.elapsed = pos;
                            v.ended_fired = false;
                            if !same_pos {
                                v.needs_frame = true;
                                reopen.insert(vi, pos);
                            }
                        }
                        VideoCmd::Rate(r) => {
                            let nr = r.clamp(0.0, 100.0);
                            if (nr - v.rate).abs() > 1e-4 {
                                v.rate = nr;
                                if nr <= 0.0 {
                                    v.st.player.drawn.store(0, Ordering::Relaxed);
                                } else {
                                    reopen.insert(vi, v.elapsed.max(0.0));
                                }
                            }
                        }
                        VideoCmd::Loop(l) => {
                            v.looping = l;
                        }
                    }
                }
            }
            for (vi, pos) in reopen {
                let v = &mut self.video_texs[vi];
                if video_reopen_allowed(&v.source) {
                    let args = video::texture_args_with_rate(&v.source, v.size, v.fps, pos, v.rate, v.cached);
                    if let Ok(p) = VideoPlayer::open_texture(&args, v.size, v.fps) {
                        v.st.player = p;
                        v.st.last_seq = 0;
                        if v.needs_frame {
                            v.st.player.drawn.store(video::now_ms(), Ordering::Relaxed);
                        } else if v.paused || v.rate <= 0.0 {
                            v.st.player.drawn.store(0, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
        if let Some(order) = &patch.order {
            let mut rank = vec![usize::MAX; self.draws.len()];
            for (r, id) in order.iter().enumerate() {
                for &di in self.draws_by_id.get(id).into_iter().flatten() {
                    rank[di] = r;
                }
            }
            let mut perm: Vec<usize> = (0..rank.len()).collect();
            perm.sort_by_key(|&i| rank[i]);
            let mut old: Vec<_> = self.draws.drain(..).map(Some).collect();
            self.draws = perm.iter().filter_map(|&i| old[i].take()).collect();
            let mut at = vec![0; perm.len()];
            for (new, &i) in perm.iter().enumerate() {
                at[i] = new;
            }
            for i in self.draws_by_id.values_mut().flatten() {
                *i = at[*i];
            }
            self.rebuild_draw_roots();
        }
        for &(id, new_parent) in &patch.parents {
            dirty_ids.push(id);
            if let Some(meta) = self.meta_state.get_mut(&id) {
                meta.0 = new_parent;
            }
            for &di in self.draws_by_id.get(&id).into_iter().flatten() {
                match &mut self.draws[di] {
                    Draw::ImageLayer { parent, .. } | Draw::Particles { parent, .. } => *parent = new_parent,
                }
            }
        }
        if !patch.parents.is_empty() {
            self.rebuild_draw_roots();
        }
        for (id, new) in &patch.alignments {
            dirty_ids.push(*id);
            for &di in self.draws_by_id.get(id).into_iter().flatten() {
                if let Draw::ImageLayer { alignment, .. } = &mut self.draws[di] {
                    alignment.clone_from(new);
                }
            }
        }
        // the new layout comes first, so that a text that changes too is drawn with it
        let mut text_sizes = vec![];
        for tp in &patch.texts {
            dirty_ids.push(tp.id);
            let new_text = patch.layers.iter().rev().find(|l| l.id == tp.id).and_then(|l| l.text.as_ref());
            for &di in self.draws_by_id.get(&tp.id).into_iter().flatten() {
                if let Draw::ImageLayer { text_state: Some(tr), base_size, passes, .. } = &mut self.draws[di] {
                    tp.apply(&mut tr.spec, &mut tr.anchor);
                    if let Some(t) = new_text {
                        tr.current.clone_from(t);
                    }
                    redraw_text(gpu, &mut self.texs, tr, base_size, passes);
                    text_sizes.push((tp.id, *base_size));
                }
            }
        }
        for lp in &patch.layers {
            dirty_ids.push(lp.id);
            if let Some(meta) = self.meta_state.get_mut(&lp.id) {
                meta.1 = lp.visible;
                meta.2 = Xform {
                    origin: lp.origin,
                    scale: lp.scale,
                    angle: lp.angles[2],
                    angles: lp.angles,
                };
            }
            if !patch.lights.iter().any(|x| x.id == lp.id)
                && let Some(l) = self.lights.iter_mut().find(|l| l.id == lp.id)
            {
                let nc = if lp.visible { lp.color.map(|c| c * l.intensity) } else { [0.0; 3] };
                if nc != l.color {
                    l.color = nc;
                    lights_dirty = true;
                }
            }
            let Some(idxs) = self.draws_by_id.get(&lp.id) else {
                continue;
            };
            for &di in idxs {
                match &mut self.draws[di] {
                    Draw::ImageLayer {
                        visible,
                        local_xform,
                        base_size,
                        alpha,
                        brightness,
                        overbright,
                        color,
                        manual_tex_frame,
                        text_state,
                        passes,
                        ..
                    } => {
                        *visible = lp.visible;
                        *alpha = lp.alpha;
                        *color = lp.color;
                        local_xform.origin = lp.origin;
                        local_xform.scale = lp.scale;
                        local_xform.angles = lp.angles;
                        local_xform.angle = lp.angles[2];
                        *manual_tex_frame = lp.tex_frame;

                        if let Some(ref new_txt) = lp.text {
                            if let Some(tr) = text_state.as_mut() {
                                if tr.current != *new_txt {
                                    tr.current = new_txt.clone();
                                    redraw_text(gpu, &mut self.texs, tr, base_size, passes);
                                    text_sizes.push((lp.id, *base_size));
                                }
                            }
                        }

                        if !self.ubo_ptr.is_null() {
                            let hdr = self.hdr.is_some();
                            let (c, c4) = layer_color(*color, *overbright, *brightness, *alpha, hdr);
                            for p in passes.iter() {
                                let dst_slice = unsafe { std::slice::from_raw_parts_mut(self.ubo_ptr.add(p.ubo_off), p.ubo_init.len()) };
                                for (f, v) in [(&p.dyn_f.alpha, &[*alpha][..]), (&p.dyn_f.user_alpha, &[*alpha]), (&p.dyn_f.color, &c), (&p.dyn_f.color4, &c4)] {
                                    if let Some(f) = f.as_ref().filter(|f| !v.is_empty() && layer_writes(p.fx_id, p.passthrough_final, &p.fx_fields, f)) {
                                        write_field_slice(dst_slice, f, v);
                                    }
                                }
                            }
                        }
                    }
                    Draw::Particles { visible, local_xform, .. } => {
                        *visible = lp.visible;
                        local_xform.origin = lp.origin;
                        local_xform.scale = lp.scale;
                        local_xform.angles = lp.angles;
                        local_xform.angle = lp.angles[2];
                    }
                }
            }
        }

        if let Some(rt) = self.scripts.as_mut().filter(|_| !text_sizes.is_empty()) {
            rt.set_text_sizes(&text_sizes);
        }

        for lp in &patch.lights {
            let (parent, orig_scale) = self.meta_state.get(&lp.id).map_or((None, [1.0; 3]), |m| (m.0, m.2.scale));
            let local_xf = Xform { origin: lp.origin, scale: orig_scale, angle: lp.angles[2], angles: lp.angles };
            if let Some(meta) = self.meta_state.get_mut(&lp.id) {
                meta.1 = lp.visible;
                meta.2 = local_xf;
            }
            let (wvis, wxf) = self.resolve_meta(parent, lp.visible, local_xf);
            if let Some(l) = self.lights.iter_mut().find(|l| l.id == lp.id) {
                apply_light_patch(l, lp, wvis, wxf, self.ortho);
                lights_dirty = true;
            }
        }

        if lights_dirty && !self.ubo_ptr.is_null() {
            let u = shader::light_uniforms(&self.lights, &self.shadow_maps);
            for dr in &self.draws {
                match dr {
                    Draw::ImageLayer { passes, .. } => {
                        for p in passes {
                            if p.light_fields.iter().all(Option::is_none) {
                                continue;
                            }
                            let dst_slice = unsafe { std::slice::from_raw_parts_mut(self.ubo_ptr.add(p.ubo_off), p.ubo_init.len()) };
                            for (name, vals) in &u {
                                if let Some(fld) = LIGHT_UNIFORMS.iter().position(|n| n == name).and_then(|i| p.light_fields[i].as_ref()) {
                                    write_field_slice(dst_slice, fld, vals);
                                }
                            }
                        }
                    }
                    Draw::Particles { lit: Some(lp), .. } => {
                        if lp.light_fields.iter().all(Option::is_none) {
                            continue;
                        }
                        let dst_slice = unsafe { std::slice::from_raw_parts_mut(self.ubo_ptr.add(lp.ubo_off), lp.ubo_size) };
                        for (name, vals) in &u {
                            if let Some(fld) = LIGHT_UNIFORMS.iter().position(|n| n == name).and_then(|i| lp.light_fields[i].as_ref()) {
                                write_field_slice(dst_slice, fld, vals);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if !dirty_ids.is_empty() {
            for idx in 0..self.draws.len() {
                let (parent, lvis, lxf) = match &self.draws[idx] {
                    Draw::ImageLayer { parent, visible, local_xform, .. } => (*parent, *visible, *local_xform),
                    Draw::Particles { parent, visible, local_xform, .. } => (*parent, *visible, *local_xform),
                };
                let (wvis, wxf) = self.resolve_meta(parent, lvis, lxf);
                match &mut self.draws[idx] {
                    Draw::ImageLayer { world_visible, base_size, alignment, fullscreen, perspective, passes, text_state, .. } => {
                        *world_visible = wvis;
                        if !*fullscreen {
                            let pivot = text_state.as_ref().map_or([0.0; 2], |t| t.spec.pivot_offset(*base_size));
                            let image = image_model(wxf, *perspective, *base_size, alignment, pivot);
                            for p in passes.iter_mut() {
                                (p.model, p.size) = pass_transform(p.mesh.is_some(), p.rig.is_some(), wxf, image);
                            }
                        }
                    }
                    Draw::Particles { world_visible, xform, local_offset, .. } => {
                        *world_visible = wvis;
                        *xform = scene::fold_xform(wxf, *local_offset);
                    }
                }
            }
        }

        for fp in patch.fx.iter().filter(|fp| fp.fx_idx == scene::INSTANCE_PASS) {
            for &di in self.draws_by_id.get(&fp.obj_id).into_iter().flatten() {
                if let Draw::Particles { state, brightness, .. } = &mut self.draws[di] {
                    if fp.name == "brightness" {
                        *brightness = fp.vals[0];
                    }
                    state.set_override(&fp.name, fp.vals);
                }
            }
        }

        if !self.ubo_ptr.is_null() {
            for fp in &patch.fx {
                if let Some(idxs) = self.draws_by_id.get(&fp.obj_id) {
                    for &di in idxs {
                        if let Draw::ImageLayer { passes, .. } = &self.draws[di] {
                            for p in passes {
                                // a model's own material constants come as MATERIAL_PASS
                                if p.fx_id == Some((fp.fx_idx, fp.pass_idx)) || (p.mesh.is_some() && p.primary_material && fp.fx_idx == scene::MATERIAL_PASS) {
                                    if let Some((_, fld)) = p.fx_fields.iter().find(|(k, _)| k.eq_ignore_ascii_case(&fp.name)) {
                                        unsafe {
                                            let dst_slice = std::slice::from_raw_parts_mut(self.ubo_ptr.add(p.ubo_off), p.ubo_init.len());
                                            write_field_slice(dst_slice, fld, &fp.vals[..fp.len]);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        for &(id, fx, v) in &patch.fx_vis {
            for &di in self.draws_by_id.get(&id).into_iter().flatten() {
                if let Draw::ImageLayer { fx_hidden, .. } = &mut self.draws[di]
                    && let Some(h) = fx_hidden.get_mut(fx)
                {
                    *h = !v;
                }
            }
        }

        for ap in &patch.anims {
            if let Some(idxs) = self.draws_by_id.get(&ap.obj_id) {
                for &di in idxs {
                    if let Draw::ImageLayer { passes, .. } = &mut self.draws[di] {
                        for p in passes.iter_mut() {
                            if let Some(rig) = &mut p.rig {
                                if let Some(al) = rig.layers.get_mut(ap.anim_idx) {
                                    apply_anim_patch(al, ap, self.last_time);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn destroy_targets(&mut self, gpu: &Gpu) {
        if let Some(t) = self.scene_fb.take() {
            destroy_tex(gpu, t);
        }
        if let Some(t) = self.full_fb.take() {
            destroy_tex(gpu, t);
        }
        if let Some(t) = self.mipmapped_fb.take() {
            destroy_tex(gpu, t);
        }
        self.mipmapped_fb_initialized = false;
        if let Some(t) = self.reflection_fb.take() {
            destroy_tex(gpu, t);
        }
        self.reflection_fb_initialized = false;
        if let Some(t) = self.depth_fb.take() {
            destroy_tex(gpu, t);
        }
        if let Some(t) = self.full_depth_fb.take() {
            destroy_tex(gpu, t);
        }
        if let Some(t) = self.ssao_raw_fb.take() {
            destroy_tex(gpu, t);
        }
        if let Some(t) = self.ssao_fb.take() {
            destroy_tex(gpu, t);
        }
        if let Some(t) = self.ssao_normals_fb.take() {
            destroy_tex(gpu, t);
        }
        if let Some(t) = self.ssao_normals_msaa_fb.take() {
            destroy_tex(gpu, t);
        }
        if let Some(t) = self.msaa_color_fb.take() {
            destroy_tex(gpu, t);
        }
        if let Some(t) = self.edge_strip.take() {
            destroy_tex(gpu, t);
        }
        for (_, pair) in self.pp_targets.drain() {
            for t in pair {
                destroy_tex(gpu, t);
            }
        }
        for (_, t) in self.named_targets.drain() {
            destroy_tex(gpu, t);
        }
        for t in self.bloom_rts.drain(..) {
            destroy_tex(gpu, t);
        }
        self.target_extent = Default::default();
        self.scene_fb_layout = vk::ImageLayout::UNDEFINED;
    }

    fn ensure_targets(&mut self, gpu: &Gpu, full: vk::Extent2D, extent: vk::Extent2D, rect: vk::Rect2D) -> R<()> {
        let msaa = self.msaa_samples != vk::SampleCountFlags::TYPE_1;
        let letterboxed = rect.offset != vk::Offset2D::default() || rect.extent != full;
        let want_full_depth = self.needs_full_depth && (msaa || letterboxed || self.forward_reads_full_depth);
        let want_ssao = self.needs_ssao && self.ssao_pass.is_some() && self.ssao_blur_pass.is_some();
        let want_normals = self.needs_full_depth && self.depth_prepass_writes_normals && (want_ssao || self.forward_reads_full_depth);
        let want_normals_msaa = want_normals && (msaa || letterboxed);
        // Bloom reads the scene from the screen image; only a driver that can't sample it costs a full-size copy.
        let scene_fb = !self.clear_enabled
            || self.needs_full_fb
            || self.needs_mipmapped_fb
            || self.needs_reflection_fb
            || self.post()
            || (self.bloom.is_some() && !gpu.swap_sampled);
        if self.target_extent == (full, extent)
            && (!self.needs_full_fb || self.full_fb.is_some())
            && (!self.needs_mipmapped_fb || self.mipmapped_fb.is_some())
            && (!self.needs_reflection_fb || self.reflection_fb.is_some())
            && (!self.needs_depth || self.depth_fb.is_some())
            && (!want_full_depth || self.full_depth_fb.is_some())
            && (!want_ssao || (self.ssao_raw_fb.is_some() && self.ssao_fb.is_some()))
            && (!want_normals || self.ssao_normals_fb.is_some())
            && (!want_normals_msaa || self.ssao_normals_msaa_fb.is_some())
            && (!scene_fb || self.scene_fb.is_some())
            && (!msaa || self.msaa_color_fb.is_some())
            && (self.bloom.is_none() || !self.bloom_rts.is_empty())
        {
            // Also verify scratch / named dimensions used by current draws are allocated
            let mut missing = false;
            for dr in &self.draws {
                if let Draw::ImageLayer { passes, .. } = dr {
                    for p in passes {
                        let res = |w: u32, h: u32| ((if w == 0 { extent.width } else { w }).max(1), (if h == 0 { extent.height } else { h }).max(1));
                        match &p.dst {
                            PassDst::Scratch(w, h, _) if !self.pp_targets.contains_key(&res(*w, *h)) => missing = true,
                            PassDst::Named(n, w, h, f) => {
                                let (rw, rh) = res(*w, *h);
                                if !self.named_targets.contains_key(&(n.clone(), rw, rh, *f)) {
                                    missing = true;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            if !missing {
                return Ok(());
            }
        }
        if self.target_extent != (full, extent) {
            unsafe { gpu.device.device_wait_idle()? };
            self.destroy_targets(gpu);
            self.target_extent = (full, extent);
        }
        if scene_fb && self.scene_fb.is_none() {
            let fb = Texture::target(gpu, self.scene_format, full.width, full.height, 1)?;
            if self.post_set != vk::DescriptorSet::null() {
                self.write_set(gpu, self.post_set, 0, fb.view);
            }
            if self.hdr.is_some() {
                self.write_set(gpu, self.bloom_sets[0], 0, fb.view);
            }
            self.scene_fb = Some(fb);
        }
        if self.needs_full_fb && self.full_fb.is_none() {
            self.full_fb = Some(Texture::target(gpu, self.scene_format, extent.width, extent.height, 1)?);
        }
        if self.needs_mipmapped_fb && self.mipmapped_fb.is_none() {
            let levels = mip_count(extent.width, extent.height);
            self.mipmapped_fb = Some(Texture::target(gpu, self.scene_format, extent.width, extent.height, levels)?);
            self.mipmapped_fb_initialized = false;
        }
        if self.needs_reflection_fb && self.reflection_fb.is_none() {
            self.reflection_fb = Some(Texture::target(gpu, self.scene_format, extent.width, extent.height, 1)?);
            self.reflection_fb_initialized = false;
        }
        if msaa && self.msaa_color_fb.is_none() {
            self.msaa_color_fb = Some(Texture::target_msaa(gpu, self.scene_format, full.width, full.height, self.msaa_samples)?);
        }
        if self.needs_depth && self.depth_fb.is_none() {
            self.depth_fb = Some(Texture::depth_msaa(gpu, full.width, full.height, self.needs_full_depth, self.msaa_samples)?);
        }
        if want_full_depth && self.full_depth_fb.is_none() {
            self.full_depth_fb = Some(Texture::target(gpu, vk::Format::R32_SFLOAT, extent.width, extent.height, 1)?);
        }
        if want_ssao {
            let ([ao_w, ao_h], _) = ssao_extent_and_texel(extent.width, extent.height, self.ssao);
            if self.ssao_raw_fb.is_none() {
                self.ssao_raw_fb = Some(Texture::target(gpu, vk::Format::R16G16_SFLOAT, ao_w, ao_h, 1)?);
            }
            if self.ssao_fb.is_none() {
                self.ssao_fb = Some(Texture::target(gpu, vk::Format::R16G16_SFLOAT, ao_w, ao_h, 1)?);
            }
        }
        if want_normals && self.ssao_normals_fb.is_none() {
            self.ssao_normals_fb = Some(Texture::target(gpu, vk::Format::R8G8_UNORM, extent.width, extent.height, 1)?);
        }
        if want_normals_msaa && self.ssao_normals_msaa_fb.is_none() {
            self.ssao_normals_msaa_fb = Some(if msaa {
                Texture::target_msaa_sampled(gpu, vk::Format::R8G8_UNORM, full.width, full.height, self.msaa_samples)?
            } else {
                Texture::target(gpu, vk::Format::R8G8_UNORM, full.width, full.height, 1)?
            });
        }
        if let (Some(b), true) = (self.bloom, self.bloom_rts.is_empty()) {
            let sizes = match b {
                Bloom::Standard { .. } => bloom_sizes(full).to_vec(),
                Bloom::Hdr(b) => hdr_bloom_sizes(full, b.iterations),
            };
            for (i, (w, h)) in sizes.into_iter().enumerate() {
                self.bloom_rts.push(Texture::target(gpu, self.scene_format, w, h, 1)?);
                self.write_set(gpu, self.bloom_sets[i + 1], 0, self.bloom_rts[i].view);
            }
            if self.hdr.is_some() && self.post_set != vk::DescriptorSet::null() {
                self.write_set(gpu, self.post_set, 1, self.bloom_rts[0].view);
            }
        }
        let mut need_pp = vec![];
        let mut need_named = vec![];
        let res_dim = |w: u32, h: u32| ((if w == 0 { extent.width } else { w }).max(1), (if h == 0 { extent.height } else { h }).max(1));
        for dr in &self.draws {
            if let Draw::ImageLayer { passes, .. } = dr {
                for p in passes {
                    match &p.dst {
                        PassDst::Scratch(w, h, _) => need_pp.push(res_dim(*w, *h)),
                        PassDst::Named(n, w, h, f) => need_named.push((n.clone(), res_dim(*w, *h), *f)),
                        PassDst::Scene => {}
                    }
                    for s in p.slots.iter().flatten() {
                        match s {
                            TexRef::Scratch(w, h, _) => need_pp.push(res_dim(*w, *h)),
                            TexRef::Named(n, w, h, f) => need_named.push((n.clone(), res_dim(*w, *h), *f)),
                            _ => {}
                        }
                    }
                }
            }
        }
        for (rw, rh) in need_pp {
            if !self.pp_targets.contains_key(&(rw, rh)) {
                let a = Texture::target(gpu, self.scene_format, rw, rh, mip_count(rw, rh))?;
                let b = Texture::target(gpu, self.scene_format, rw, rh, mip_count(rw, rh))?;
                self.pp_targets.insert((rw, rh), [a, b]);
            }
        }
        for (n, (rw, rh), format) in need_named {
            if let Entry::Vacant(e) = self.named_targets.entry((n, rw, rh, format)) {
                e.insert(Texture::target(gpu, format, rw, rh, 1)?);
            }
        }
        self.target_gen = self.target_gen.wrapping_add(1);
        Ok(())
    }

    fn strip(&mut self, gpu: &Gpu, full: vk::Extent2D, r: vk::Rect2D) -> Option<vk::Image> {
        let blits = edge_blits(full, r);
        if !self.edge || blits.is_empty() {
            return None;
        }
        let ([w, h], _) = strip_layout(&blits);
        if self.edge_strip.as_ref().is_some_and(|t| (t.width, t.height) != (w, h)) {
            unsafe { gpu.device.device_wait_idle().ok()? };
            destroy_tex(gpu, self.edge_strip.take()?);
        }
        if self.edge_strip.is_none() {
            self.edge_strip = Texture::target(gpu, self.format, w, h, 1).ok();
        }
        self.edge_strip.as_ref().map(|t| t.image)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_particle_node(
        &mut self,
        gpu: &Gpu,
        sc: &Scene,
        assets: &Assets,
        cache: &mut HashMap<String, usize>,
        ubo_bytes: &mut Vec<u8>,
        p: &scene::Particles,
        sys: &Value,
        mat: &Option<Material>,
        xf: Xform,
        local_offset: Xform,
        event_parent: Option<usize>,
        child_meta: Option<&ParticleChild>,
        children: &[ParticleChild],
        seq: &mut u64,
    ) -> R<()> {
        let d = &gpu.device;
        let idx = *seq;
        *seq += 1;
        let Some(mat) = mat else { return Ok(()) };
        let name = mat.textures.first().filter(|s| !s.is_empty()).cloned().unwrap_or_else(|| "util/white".into());
        let Some(tex) = self.texture(gpu, assets, cache, &name) else {
            self.notes.push(format!("particles '{}': texture {name} not loadable", p.name));
            return Ok(());
        };
        let seed = ((p.id as u64) << 16) | (idx & 0xFFFF);
        let template = Sim::new(sys, &p.over, seed);
        for u in &template.unknown {
            self.notes.push(format!("particles '{}': block '{u}' not simulated yet", p.name));
        }

        let lit = if particle_is_lit(mat) {
            let mut slots: [Option<TexRef>; FX_SLOTS] = std::array::from_fn(|_| None);
            slots[0] = Some(TexRef::Asset(tex));
            let mut bound_slots = vec![(0usize, shader::encode_bound_slot(self.texs[tex].components, self.texs[tex].fmt_code))];
            for (si, tname) in mat.textures.iter().enumerate().skip(1).take(TEXTURE_SLOTS - 1) {
                if !tname.is_empty()
                    && let Some(ti) = self.texture(gpu, assets, cache, tname)
                {
                    slots[si] = Some(TexRef::Asset(ti));
                    let texture = &self.texs[ti];
                    bound_slots.push((si, shader::encode_bound_slot(texture.components, texture.fmt_code)));
                }
            }
            let fmt0 = self.texs[tex].fmt_code;
            let fmt1 = match slots[1] {
                Some(TexRef::Asset(ti)) => self.texs[ti].fmt_code,
                _ => 0,
            };
            let shader_name = particle_shader_name(&mat.shader, template.renderer);
            let mut combo_map: BTreeMap<String, i32> = particle_lit_combos(mat, &self.lights, &self.shadow_maps, self.hdr.is_some()).into_iter().collect();
            shader::apply_reflection_setting(&mut combo_map, self.reflection);
            let combos: Vec<_> = combo_map.into_iter().collect();
            match shader::compile_particle_shader(assets, shader_name, &combos, &bound_slots, fmt0, fmt1) {
                Ok(sh) if sh.ubo_size as u64 > gpu.max_ubo_range() => {
                    self.notes.push(format!(
                        "particles '{}': lit shader '{}' needs {} bytes of uniforms (limit {}); drawing unlit",
                        p.name, shader_name, sh.ubo_size, gpu.max_ubo_range()
                    ));
                    None
                }
                Ok(sh) => {
                    let mut needs_full_fb = false;
                    let mut needs_mipmapped_fb = false;
                    let mut needs_reflection_fb = false;
                    let mut needs_full_depth = false;
                    for (di, dn) in &sh.default_textures {
                        if *di >= FX_SLOTS || (slots[*di].is_some() && dn != shader::RAW_ATLAS && dn != shader::SSAO_TEX) {
                            continue;
                        }
                        if let Some(rt) = builtin_render_target_ref(dn) {
                            if !self.reflection && matches!(rt, TexRef::MipMappedFb | TexRef::Reflection) {
                                continue;
                            }
                            match rt {
                                TexRef::FullFb => needs_full_fb = true,
                                TexRef::MipMappedFb => needs_mipmapped_fb = true,
                                TexRef::Reflection => needs_reflection_fb = true,
                                TexRef::FullDepth => needs_full_depth = true,
                                _ => {}
                            }
                            slots[*di] = Some(rt);
                        } else if dn == "_alias_lightCookie" {
                            if let Some(cookie) = light_cookie(&self.lights).map(str::to_string)
                                && let Some(ci) = self.texture(gpu, assets, cache, &cookie).or_else(|| self.texture(gpu, assets, cache, scene::DEFAULT_COOKIE))
                            {
                                cache.insert(cookie, ci);
                                slots[*di] = Some(TexRef::Asset(ci));
                            }
                        } else if !dn.starts_with("_alias_") && !dn.starts_with("_rt_") {
                            slots[*di] = self.texture(gpu, assets, cache, dn).map(TexRef::Asset);
                        }
                    }
                    let depth_cull = (mat.depth_test || mat.depth_write || mat.cull).then_some((mat.depth_test, mat.depth_write, mat.cull));
                    match self.fx_pipeline(gpu, self.scene_format, &sh.vert_spv, &sh.frag_spv, mat.blend, false, VertexLayout::ParticleInst, depth_cull, self.msaa_samples) {
                        Ok(pipeline) => match unsafe { d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.pool).set_layouts(&[self.fx_set_layout])) } {
                            Ok(sets) => {
                                let desc_set = sets[0];
                                self.needs_full_fb |= needs_full_fb;
                                self.needs_mipmapped_fb |= needs_mipmapped_fb;
                                self.needs_reflection_fb |= needs_reflection_fb;
                                self.needs_full_depth |= needs_full_depth;
                                self.forward_reads_full_depth |= needs_full_depth;
                                self.needs_depth |= mat.depth_test || mat.depth_write || needs_full_depth;
                                let align = gpu.ubo_align as usize;
                                let aligned = sh.ubo_size.next_multiple_of(align);
                                let ubo_off = ubo_bytes.len();
                                ubo_bytes.resize(ubo_off + aligned, 0);
                                let mut ubo_init = vec![0u8; sh.ubo_size];
                                write_particle_static_uniforms(&sh, &mut ubo_init, sc.ambient, sc.skylight, &self.lights, &self.shadow_maps, &mat.constants, self.texs[tex].uv, &slots);
                                for (si, tr) in slots.iter().enumerate() {
                                    if let Some(TexRef::Asset(ti)) = tr {
                                        sh.write_f32(&mut ubo_init, &format!("g_Texture{si}Resolution"), &self.texs[*ti].res);
                                        let levels = self.texs[*ti].images.first().map_or(1, |img| img.levels);
                                        sh.write_f32(&mut ubo_init, &format!("g_Texture{si}MipMapInfo"), &[mip_map_info(levels)]);
                                    }
                                }
                                ubo_bytes[ubo_off..ubo_off + sh.ubo_size].copy_from_slice(&ubo_init);
                                let find_f = |n: &str| sh.ubo_fields.iter().find(|f| f.name == n).cloned();
                                let mipmap_fields: Vec<_> = (0..FX_SLOTS).filter_map(|i| find_f(&format!("g_Texture{i}MipMapInfo")).map(|f| (i, f))).collect();
                                Some(Box::new(LitParticlePass {
                                    pipeline,
                                    desc_set,
                                    desc_gen: u64::MAX,
                                    slots,
                                    ubo_off,
                                    ubo_size: sh.ubo_size,
                                    needs_full_fb,
                                    needs_mipmapped_fb,
                                    needs_reflection_fb,
                                    depth_cull,
                                    f_mvp: find_f("g_ModelViewProjectionMatrix"),
                                    f_model: find_f("g_ModelMatrix"),
                                    f_eye: find_f("g_EyePosition"),
                                    f_orient_right: find_f("g_OrientationRight"),
                                    f_orient_up: find_f("g_OrientationUp"),
                                    f_view_right: find_f("g_ViewRight"),
                                    f_view_up: find_f("g_ViewUp"),
                                    f_color_scale: find_f("g_ParticleColorScale"),
                                    f_shadow_proj: find_f("g_LFeature_ShadowProjection"),
                                    f_depth_lin: find_f("g_DepthLinearizeParams"),
                                    f_depth_lin_persp: find_f("g_DepthLinearizeParamsPerspective"),
                                    f_time: find_f("g_Time"),
                                    f_screen: find_f("g_Screen"),
                                    mipmap_fields,
                                    light_fields: LIGHT_UNIFORMS.map(find_f),
                                    is_sprite: matches!(template.renderer, particles::Renderer::Sprite),
                                }))
                            }
                            Err(e) => {
                                self.notes.push(format!("particles '{}': lit descriptor set failed ({e}); drawing unlit", p.name));
                                None
                            }
                        },
                        Err(e) => {
                            self.notes.push(format!("particles '{}': lit pipeline failed ({e}); drawing unlit", p.name));
                            None
                        }
                    }
                }
                Err(e) => {
                    self.notes.push(format!(
                        "particles '{}': lit shader '{}' failed ({}); drawing unlit",
                        p.name,
                        shader_name,
                        e.split("--- source ---").next().unwrap_or(&e).trim()
                    ));
                    None
                }
            }
        } else {
            None
        };

        let norm_tex = if lit.is_none() && mat.refract {
            self.needs_full_fb = true;
            let nname = mat.textures.get(1).filter(|s| !s.is_empty()).map(String::as_str).unwrap_or("util/flatnormal");
            let ni = self.texture(gpu, assets, cache, nname).unwrap_or(tex);
            let set = unsafe { d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.pool).set_layouts(&[self.fx_set_layout]))?[0] };
            Some((ni, set, u64::MAX))
        } else {
            None
        };
        let flags = template.flags;
        let brightness = template.brightness;
        let uses_cursor = template.uses_cursor();
        self.uses_pointer |= uses_cursor;
        let is_event = event_parent.is_some();
        let (state, buf_cap) = if let (Some(parent_draw), Some(ch)) = (event_parent, child_meta) {
            let cap = template.capacity().clamp(1, 16);
            let is_worldspace = template.is_worldspace();
            let ev = EventState {
                parent_draw,
                kind: ch.kind,
                system: sys.clone(),
                over: p.over.clone(),
                maxcount: ch.maxcount,
                probability: ch.probability,
                child_xform: ch.xform,
                is_worldspace,
                uses_cursor,
                active: vec![],
                pool: vec![],
                live_overrides: HashMap::new(),
                script_cps: [(None, None); 8],
                rng: seed.wrapping_mul(0x517C_C1B7_2722_0A95) | 1,
                next_seed: seed.wrapping_add(1),
                next_inst_id: 1,
                first_tick: true,
            };
            (ParticleState::Event(Box::new(ev)), cap)
        } else {
            let cap = template.capacity().clamp(1, MAX_PARTICLE_INSTANCES);
            (ParticleState::Single(template), cap)
        };
        let (buf, mem) = gpu.buffer(&vec![0; buf_cap * INST_BYTES as usize], vk::BufferUsageFlags::VERTEX_BUFFER)?;
        let ptr = unsafe { d.map_memory(mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())? as *mut u8 };
        self.animated = true;
        let di = self.draws.len();
        self.draws_by_id.entry(p.id).or_default().push(di);
        self.draws.push(Draw::Particles {
            parent: p.parent,
            visible: p.visible,
            world_visible: p.visible,
            local_xform: p.local_xform,
            local_offset,
            tex,
            norm_tex,
            refract_amount: mat.refract_amount,
            xform: xf,
            flags,
            overbright: mat.overbright,
            brightness,
            state,
            buf,
            mem,
            ptr,
            buf_cap,
            blend: mat.blend,
            count: 0,
            spawned: vec![],
            dead: vec![],
            lit,
        });
        for ch in children {
            match ch.kind {
                ParticleChildKind::Static => {
                    if is_event {
                        self.notes.push(format!("particles '{}': static child inside event child skipped", p.name));
                        continue;
                    }
                    let c_offset = scene::fold_xform(local_offset, ch.xform);
                    let c_xf = scene::fold_xform(xf, ch.xform);
                    self.build_particle_node(gpu, sc, assets, cache, ubo_bytes, p, &ch.system, &ch.material, c_xf, c_offset, None, None, &ch.children, seq)?;
                }
                ParticleChildKind::EventFollow | ParticleChildKind::EventSpawn | ParticleChildKind::EventDeath => {
                    // Event children operate in their parent draw's coordinate space.
                    self.build_particle_node(gpu, sc, assets, cache, ubo_bytes, p, &ch.system, &ch.material, xf, local_offset, Some(di), Some(ch), &ch.children, seq)?;
                }
            }
        }
        Ok(())
    }

    pub fn update(&mut self, gpu: &Gpu, dt: f32) {
        if let Some(p) = self.parallax {
            self.parallax_cam = parallax_step(self.parallax_cam, self.pointer_last, self.scene_size, p, dt);
        }
        let ptr_view = self.pointer.zip(self.last_view).map(|(p, lv)| (pointer_uv(p, lv.rect), lv));
        let len = self.draws.len();
        for idx in 0..len {
            let cursor_vp = ptr_view.map(|(_, lv)| lv.view_proj * self.par_shift(idx));
            let (before, rest) = self.draws.split_at_mut(idx);
            let Draw::Particles { tex, xform, flags, state, ptr, buf, mem, buf_cap, count, spawned, dead, .. } = &mut rest[0] else {
                continue;
            };
            let t = &self.texs[*tex];
            let ratio = if t.size[0] > 0.0 { t.size[1] / t.size[0] } else { 1.0 };
            let frames = &t.frames;
            let scratch = &mut self.scratch;
            spawned.clear();
            dead.clear();
            match state {
                ParticleState::Single(sim) => {
                    if sim.uses_cursor() {
                        let local = ptr_view.zip(cursor_vp).and_then(|((uv, lv), vp)| {
                            particle_cursor_local(uv, self.scene_size, lv.out_sz, lv.place_n, vp, self.fov, *flags, *xform, None, lv.persp_shake)
                        });
                        sim.set_cursor(local);
                    }
                    sim.step(dt);
                    spawned.extend_from_slice(sim.spawned_events());
                    dead.extend_from_slice(sim.dead_events());
                    sim.draw_instances(ratio, frames.len(), scratch);
                }
                ParticleState::Event(ev) => {
                    if let Some(Draw::Particles { state: pstate, spawned: psp, dead: pdead, .. }) = before.get(ev.parent_draw) {
                        match ev.kind {
                            ParticleChildKind::EventFollow => {
                                if ev.first_tick {
                                    ev.first_tick = false;
                                    for e in pstate.live_events() {
                                        ev.spawn_one(Some(e.id), e.pos);
                                    }
                                }
                                for e in pdead {
                                    for ch in &mut ev.active {
                                        if ch.parent_pid == Some(e.id) {
                                            ch.parent_pid = None;
                                            ch.sim.stop_emitting();
                                        }
                                    }
                                }
                                for e in psp {
                                    ev.spawn_one(Some(e.id), e.pos);
                                }
                                for ch in &mut ev.active {
                                    if let Some(pid) = ch.parent_pid {
                                        if let Some(pos) = pstate.pos_of(pid) {
                                            ch.anchor = pos;
                                            if ev.is_worldspace {
                                                ch.sim.set_origin_offset([
                                                    pos[0] + ev.child_xform.origin[0],
                                                    pos[1] + ev.child_xform.origin[1],
                                                    pos[2] + ev.child_xform.origin[2],
                                                ]);
                                            }
                                        } else {
                                            ch.parent_pid = None;
                                            ch.sim.stop_emitting();
                                        }
                                    }
                                }
                            }
                            ParticleChildKind::EventSpawn => {
                                for e in psp {
                                    ev.spawn_one(None, e.pos);
                                }
                            }
                            ParticleChildKind::EventDeath => {
                                for e in pdead {
                                    ev.spawn_one(None, e.pos);
                                }
                            }
                            ParticleChildKind::Static => {}
                        }
                    }
                    scratch.clear();
                    let (is_ws, child_xf) = (ev.is_worldspace, ev.child_xform);
                    for ch in &mut ev.active {
                        if ev.uses_cursor {
                            let local = ptr_view.zip(cursor_vp).and_then(|((uv, lv), vp)| {
                                particle_cursor_local(uv, self.scene_size, lv.out_sz, lv.place_n, vp, self.fov, *flags, *xform, Some((is_ws, child_xf, ch.anchor)), lv.persp_shake)
                            });
                            ch.sim.set_cursor(local);
                        }
                        ch.sim.step(dt);
                        spawned.extend(ch.sim.spawned_events().iter().map(|e| ParticleEvent { id: e.id, pos: event_to_parent(is_ws, child_xf, ch.anchor, e.pos) }));
                        dead.extend(ch.sim.dead_events().iter().map(|e| ParticleEvent { id: e.id, pos: event_to_parent(is_ws, child_xf, ch.anchor, e.pos) }));
                        ch.sim.append_draw_instances(
                            ratio,
                            frames.len(),
                            [
                                ch.anchor[0] + child_xf.origin[0],
                                ch.anchor[1] + child_xf.origin[1],
                                ch.anchor[2] + child_xf.origin[2],
                            ],
                            child_xf.scale,
                            child_xf.angle,
                            scratch,
                        );
                    }
                    let mut i = 0;
                    while i < ev.active.len() {
                        if !ev.active[i].sim.is_alive() {
                            let done = ev.active.swap_remove(i);
                            if ev.pool.len() < MAX_EVENT_POOL {
                                ev.pool.push(done.sim);
                            }
                        } else {
                            i += 1;
                        }
                    }
                }
            }
            let n = scratch.len().min(MAX_PARTICLE_INSTANCES);
            if n > *buf_cap {
                let new_cap = n.next_power_of_two().min(MAX_PARTICLE_INSTANCES);
                if let Ok((nbuf, nmem)) = gpu.buffer(&vec![0; new_cap * INST_BYTES as usize], vk::BufferUsageFlags::VERTEX_BUFFER) {
                    unsafe {
                        let _ = gpu.device.device_wait_idle();
                        gpu.device.destroy_buffer(*buf, None);
                        gpu.device.free_memory(*mem, None);
                        if let Ok(nptr) = gpu.device.map_memory(nmem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) {
                            *buf = nbuf;
                            *mem = nmem;
                            *ptr = nptr as *mut u8;
                            *buf_cap = new_cap;
                        } else {
                            gpu.device.destroy_buffer(nbuf, None);
                            gpu.device.free_memory(nmem, None);
                        }
                    }
                }
            }
            let n = n.min(*buf_cap);
            let dst = unsafe { std::slice::from_raw_parts_mut(*ptr as *mut f32, n * 16) };
            for (i, inst) in scratch[..n].iter().enumerate() {
                let base = if frames.len() > 1 {
                    let k = if inst.frame < 0.0 {
                        ((-inst.frame - 1.0).round() as usize) % frames.len()
                    } else {
                        ((inst.frame * frames.len() as f32).floor() as usize).min(frames.len() - 1)
                    };
                    frames[k].0
                } else {
                    [0.0, 0.0, 1.0, 1.0]
                };
                let uv = [base[0], base[1] + inst.v_span[0] * base[3], base[2], base[3] * inst.v_span[1]];
                let fin = |x: f32, d: f32| if x.is_finite() { x } else { d };
                let o = i * 16;
                dst[o..o + 4].copy_from_slice(&[fin(inst.pos[0], 0.0), fin(inst.pos[1], 0.0), fin(inst.pos[2], 0.0), fin(inst.rot, 0.0)]);
                dst[o + 4..o + 8].copy_from_slice(&[fin(inst.size[0], 0.0), fin(inst.size[1], 0.0), 0.0, 0.0]);
                dst[o + 8..o + 12].copy_from_slice(&[fin(inst.color[0], 0.0), fin(inst.color[1], 0.0), fin(inst.color[2], 0.0), fin(inst.color[3], 0.0)]);
                dst[o + 12..o + 16].copy_from_slice(&[fin(uv[0], 0.0), fin(uv[1], 0.0), fin(uv[2], 1.0), fin(uv[3], 1.0)]);
            }
            *count = n as u32;
        }
    }

    /// Whether a scene or video is loaded and can draw.
    pub fn is_loaded(&self) -> bool {
        self.pool != vk::DescriptorPool::null()
    }

    /// The frame showing now, drawn once more into a new texture `extent` big (on the GPU), for a
    /// transition to start from. None when nothing is loaded.
    pub fn snapshot(&mut self, gpu: &Gpu, extent: vk::Extent2D) -> R<Option<Texture>> {
        if !self.is_loaded() {
            return Ok(None);
        }
        let tex = Texture::target(gpu, self.format, extent.width, extent.height, 1)?;
        let to = std::mem::replace(&mut self.final_layout, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        // the time of the last frame: scripts, timelines and particles do not move
        let time = self.last_time;
        let done = gpu.one_shot(|cb| self.record(gpu, cb, tex.image, tex.rt_view, extent, time));
        self.final_layout = to;
        if let Err(e) = done {
            destroy_tex(gpu, tex);
            return Err(e);
        }
        Ok(Some(tex))
    }

    /// Show the wallpaper just loaded through transition `mode` (`0..TRANSITION_COUNT`) from `prev`
    /// (a `snapshot`) over `secs`. Takes `prev` either way; with nothing loaded it is freed.
    pub fn start_transition(&mut self, gpu: &Gpu, prev: Texture, mode: u8, secs: f32, seed: f32) -> R<()> {
        self.end_transition(gpu);
        if !self.is_loaded() || secs <= 0.0 {
            destroy_tex(gpu, prev);
            return Ok(());
        }
        let d = &gpu.device;
        let sizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: FX_SLOTS as u32 }];
        let parts = unsafe {
            Self::build_video_pipeline(d, self.format, self.refract_layout, TRANSITION_FRAG, Blend::Opaque).and_then(|pipe| {
                let pool = match d.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes), None) {
                    Ok(pool) => pool,
                    Err(e) => {
                        d.destroy_pipeline(pipe, None);
                        return Err(e.into());
                    }
                };
                match d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&[self.fx_set_layout])) {
                    Ok(sets) => Ok((pipe, pool, sets[0])),
                    Err(e) => {
                        d.destroy_descriptor_pool(pool, None);
                        d.destroy_pipeline(pipe, None);
                        Err(e.into())
                    }
                }
            })
        };
        let (pipe, pool, set) = match parts {
            Ok(parts) => parts,
            Err(e) => {
                destroy_tex(gpu, prev);
                return Err(e);
            }
        };
        for b in 0..FX_SLOTS as u32 {
            self.write_set(gpu, set, b, if b == 0 { prev.view } else { self.dummy.view });
        }
        let started = std::time::Instant::now();
        self.transition = Some(Transition { prev, next: None, pipe, pool, set, mode, seed, started, secs });
        Ok(())
    }

    /// Whether a transition still draws; the caller keeps drawing frames until it ends.
    pub fn in_transition(&self) -> bool {
        self.transition.is_some()
    }

    /// Stop a transition (if one runs) and free its memory; the next frame shows the new wallpaper.
    pub fn end_transition(&mut self, gpu: &Gpu) {
        if let Some(tr) = self.transition.take() {
            tr.destroy(gpu);
        }
    }

    /// Draw a frame into `swap_image`: the wallpaper, or while a transition runs, the old frame giving
    /// way to the new one. Leaves the image in `final_layout`.
    pub fn record(&mut self, gpu: &Gpu, cb: vk::CommandBuffer, swap_image: vk::Image, swap_view: vk::ImageView, extent: vk::Extent2D, time: f32) {
        let Some(mut tr) = self.transition.take() else {
            return self.record_frame(gpu, cb, swap_image, swap_view, extent, time);
        };
        let t = tr.progress();
        if t >= 1.0 {
            tr.destroy(gpu);
            return self.record_frame(gpu, cb, swap_image, swap_view, extent, time);
        }
        if tr.next.as_ref().is_none_or(|n| (n.width, n.height) != (extent.width, extent.height)) {
            match Texture::target(gpu, self.format, extent.width, extent.height, 1) {
                Ok(n) => {
                    self.write_set(gpu, tr.set, 1, n.view);
                    if let Some(old) = tr.next.replace(n) {
                        destroy_tex(gpu, old);
                    }
                }
                Err(e) => {
                    eprintln!("rust-lwpe: transition skipped: {e}");
                    tr.destroy(gpu);
                    return self.record_frame(gpu, cb, swap_image, swap_view, extent, time);
                }
            }
        }
        let next = tr.next.as_ref().expect("next frame target");
        let to = std::mem::replace(&mut self.final_layout, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        self.record_frame(gpu, cb, next.image, next.rt_view, extent, time);
        self.final_layout = to;
        let d = &gpu.device;
        let area = vk::Rect2D { offset: vk::Offset2D::default(), extent };
        let aspect = extent.width as f32 / extent.height.max(1) as f32;
        let push = transition_push(t, tr.mode, aspect, tr.seed, self.swapchain_hdr);
        unsafe {
            gvk::barrier(d, cb, swap_image, vk::ImageLayout::UNDEFINED, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);
            let att = [vk::RenderingAttachmentInfo::default()
                .image_view(swap_view)
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } })];
            d.cmd_begin_rendering(cb, &vk::RenderingInfo::default().render_area(area).layer_count(1).color_attachments(&att));
            d.cmd_set_viewport(cb, 0, &[viewport(area)]);
            d.cmd_set_scissor(cb, 0, &[area]);
            d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, tr.pipe);
            d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, self.refract_layout, 0, &[tr.set], &[]);
            d.cmd_push_constants(cb, self.refract_layout, vk::ShaderStageFlags::VERTEX, 0, bytes(std::slice::from_ref(&push)));
            d.cmd_bind_vertex_buffers(cb, 0, &[self.quad_ndc.0], &[0]);
            d.cmd_draw(cb, 6, 1, 0, 0);
            d.cmd_end_rendering(cb);
            gvk::barrier(d, cb, swap_image, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, to, 1);
        }
        self.transition = Some(tr);
    }

    /// Returns a fullscreen NDC quad whose UVs sample `rect` inside `full` (zero allocations when fullscreen).
    fn rect_quad_buffer(&mut self, gpu: &Gpu, rect: vk::Rect2D, full: vk::Extent2D) -> vk::Buffer {
        if rect.offset == vk::Offset2D::default() && rect.extent == full {
            return self.quad_ndc.0;
        }
        let u0 = rect.offset.x as f32 / full.width.max(1) as f32;
        let v0 = rect.offset.y as f32 / full.height.max(1) as f32;
        let u1 = (rect.offset.x as f32 + rect.extent.width as f32) / full.width.max(1) as f32;
        let v1 = (rect.offset.y as f32 + rect.extent.height as f32) / full.height.max(1) as f32;
        let verts = [
            PosTex { pos: [-1.0, -1.0, 0.0], uv: [u0, v0] },
            PosTex { pos: [1.0, -1.0, 0.0], uv: [u1, v0] },
            PosTex { pos: [-1.0, 1.0, 0.0], uv: [u0, v1] },
            PosTex { pos: [-1.0, 1.0, 0.0], uv: [u0, v1] },
            PosTex { pos: [1.0, -1.0, 0.0], uv: [u1, v0] },
            PosTex { pos: [1.0, 1.0, 0.0], uv: [u1, v1] },
        ];
        if let Some(rq) = self.rect_quad.as_mut() {
            if rq.last != (rect, full) {
                let src = bytes(&verts);
                unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), rq.ptr, src.len()) };
                rq.last = (rect, full);
            }
            return rq.buf;
        }
        if let Ok((buf, mem)) = gpu.buffer(bytes(&verts), vk::BufferUsageFlags::VERTEX_BUFFER) {
            if let Ok(ptr) = unsafe { gpu.device.map_memory(mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) } {
                self.rect_quad = Some(RectQuad { buf, mem, ptr: ptr as *mut u8, last: (rect, full) });
                return buf;
            }
            unsafe {
                gpu.device.destroy_buffer(buf, None);
                gpu.device.free_memory(mem, None);
            }
        }
        self.quad_ndc.0
    }

    fn record_frame(&mut self, gpu: &Gpu, cb: vk::CommandBuffer, swap_image: vk::Image, swap_view: vk::ImageView, extent: vk::Extent2D, time: f32) {
        let to = self.final_layout;
        let dt = (time - self.last_time).clamp(0.0, 0.25);
        self.last_time = time;
        if let Some((w, h)) = self.video.as_ref().map(|v| (v.player.width as f32, v.player.height as f32)) {
            let (msz, r, n) = place(self.scaling, self.align, [w, h], [extent.width as f32, extent.height as f32]);
            let (grade, mode) = self.grade_push(0);
            let n = n * Mat4::from_scale(Vec3::new(if self.grade.flip { -1.0 } else { 1.0 }, 1.0, 1.0));
            let strip = self.strip(gpu, extent, r);
            let v = self.video.as_mut().expect("video");
            let d = &gpu.device;
            unsafe {
                v.player.drawn.store(video::now_ms(), Ordering::Relaxed);
                upload_frame(d, cb, v);
                gvk::barrier(d, cb, swap_image, vk::ImageLayout::UNDEFINED, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);
                let att = [vk::RenderingAttachmentInfo::default()
                    .image_view(swap_view)
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .load_op(vk::AttachmentLoadOp::CLEAR)
                    .store_op(vk::AttachmentStoreOp::STORE)
                    .clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } })];
                let area = vk::Rect2D { offset: vk::Offset2D::default(), extent };
                d.cmd_begin_rendering(cb, &vk::RenderingInfo::default().render_area(area).layer_count(1).color_attachments(&att));
                d.cmd_set_viewport(cb, 0, &[viewport(r)]);
                d.cmd_set_scissor(cb, 0, &[r]);
                let sc = video::cover_ndc_scale([w, h], msz);
                let video_color = if self.swapchain_hdr { [0.0; 4] } else { [1.0; 4] };
                let push = Push { mvp: (n * Mat4::from_scale(Vec3::new(sc[0], sc[1], 1.0))).to_cols_array(), uv: grade, color: video_color, size: self.hdr_params, extra: mode };
                d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, self.video_pipe);
                d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, self.refract_layout, 0, &[v.desc_set], &[]);
                d.cmd_push_constants(cb, self.refract_layout, vk::ShaderStageFlags::VERTEX, 0, bytes(std::slice::from_ref(&push)));
                d.cmd_bind_vertex_buffers(cb, 0, &[self.quad_ndc.0], &[0]);
                d.cmd_draw(cb, 6, 1, 0, 0);
                d.cmd_end_rendering(cb);
                present(d, cb, swap_image, [vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, to], extent, r, strip);
            }
            return;
        }
        let full = extent;
        let (out_sz, rect, place_n) = place(self.scaling, self.align, self.scene_size, [full.width as f32, full.height as f32]);
        // shortcut: insets and cursor hits ignore `zoom` and the camera shake (off by up to 1.3%, about 12 px, at zoom 1.013); fold `scene_camera` in when a zoomed scene uses cursor scripts or anchors.
        self.insets = scene_insets(self.scene_size, out_sz, place_n);
        let flip = Mat4::from_scale(Vec3::new(if self.grade.flip { -1.0 } else { 1.0 }, 1.0, 1.0));
        let place_n = place_n * flip;
        let extent = rect.extent;
        let px = [extent.width as f32, extent.height as f32];
        let screen_pointer = self.pointer.map_or([0.5, 0.5], |p| pointer_uv(p, rect));
        let pointer = if self.grade.flip { [1.0 - screen_pointer[0], screen_pointer[1]] } else { screen_pointer };
        let (pointer_last, pointer_state) = (std::mem::replace(&mut self.pointer_last, pointer), [self.pointer_down as u8 as f32]);
        if self.audio_wanted && self.recording && self.audio.is_none() {
            self.audio = Some(AudioMonitor::start(&self.audio_input));
        }
        let audio_sp = if let Some(a) = self.audio.as_mut() {
            Some(a.update(dt).clone())
        } else if std::mem::take(&mut self.audio_zero_pending) {
            Some(crate::audio::Spectrum::default())
        } else {
            None
        };
        let media_evs = self.poll_media(gpu);
        let tl_vals = self.timelines.as_mut().map(|p| p.advance(dt));
        let mut tl_patch = match (&self.timelines, &tl_vals) {
            (Some(p), Some(v)) => p.patch(v),
            _ => ScriptPatch::default(),
        };
        let shake = self.shake.map_or([0.0; 3], |s| shake_offset_3d(s, self.ortho, self.scene_size[1], time));
        let persp_shake = if self.ortho { [0.0; 3] } else { shake };
        if let Some(mut rt) = self.scripts.take() {
            if let (Some(p), Some(v)) = (&self.timelines, &tl_vals) {
                rt.sync_timelines(p, v, &mut tl_patch);
            }
            for e in &media_evs {
                rt.media(e);
            }
            if let Some(ref sp) = audio_sp {
                rt.set_audio(sp);
            }
            rt.set_screen(px);
            let screen_px = [pointer[0] * px[0], pointer[1] * px[1]];
            let mut cursor_sent = false;
            if !rt.cursor_ids.is_empty() {
                let world = cursor_world(screen_pointer, self.scene_size, out_sz, place_n);
                let ndc = [screen_pointer[0] * 2.0 - 1.0, screen_pointer[1] * 2.0 - 1.0];
                // cursor hits see last frame's camera; drawing below sees the one scripts set this frame
                let persp_vp = self.persp_view(out_sz, place_n, flip, px, self.panned(shake)).vp;
                let mut cursor = std::mem::take(&mut self.cursor);
                let local = |id: i64, size: Option<[f32; 2]>| {
                    self.draws_by_id.get(&id)?.iter().find_map(|&di| self.hit_box(di)).and_then(|(m, s, persp)| {
                        let s = size.unwrap_or(s);
                        if persp { layer_local_persp(ndc, persp_vp * m, s) } else { layer_local(world, m, s) }
                    })
                };
                let is_visible = |id: i64| {
                    self.draws_by_id
                        .get(&id)
                        .is_some_and(|idxs| idxs.iter().any(|&di| matches!(self.draws[di], Draw::ImageLayer { world_visible: true, .. })))
                };
                let hits: Vec<i64> = match self.pointer {
                    Some(_) => filter_cursor_hits(&self.draw_id, &self.disable_propagation, |id| rt.takes_cursor(id), |id| local(id, None).is_some(), is_visible),
                    None => vec![],
                };
                let evs: Vec<_> = cursor_events(&mut cursor, &hits, self.pointer_down, pointer != pointer_last)
                    .into_iter()
                    .map(|(n, id)| (n, id, local(id, Some([f32::MAX; 2])).unwrap_or_default()))
                    .collect();
                self.cursor = cursor;
                if !evs.is_empty() {
                    rt.cursor(world, screen_px, self.pointer_down, &evs);
                    cursor_sent = true;
                }
            }
            // scripts that read `input` in update() see the cursor every frame, cursor events or not
            if rt.reads_input && !cursor_sent {
                rt.cursor(cursor_world(screen_pointer, self.scene_size, out_sz, place_n), screen_px, self.pointer_down, &[]);
            }
            let patch = rt.tick(time, dt);
            if let Some(p) = self.timelines.as_mut() {
                for &(i, c) in &patch.timeline {
                    p.command(i, c);
                }
            }
            // script values land after the timeline's, so they win
            tl_patch.layers.extend(patch.layers);
            tl_patch.fx.extend(patch.fx);
            tl_patch.anims.extend(patch.anims);
            tl_patch.sounds = patch.sounds;
            tl_patch.sound_props = patch.sound_props;
            tl_patch.texts = patch.texts;
            tl_patch.alignments = patch.alignments;
            tl_patch.parents = patch.parents;
            tl_patch.fx_vis = patch.fx_vis;
            (tl_patch.camera, tl_patch.fov, tl_patch.camera_layer) = (patch.camera, patch.fov, patch.camera_layer);
            tl_patch.model_verts = patch.model_verts;
            tl_patch.order = patch.order;
            tl_patch.freed_models = patch.freed_models;
            tl_patch.scene_clear_enabled = patch.scene_clear_enabled;
            tl_patch.lights = patch.lights;
            tl_patch.particle_cps = patch.particle_cps;
            tl_patch.particle_emits = patch.particle_emits;
            tl_patch.disable_propagation = patch.disable_propagation;
            tl_patch.video_cmds = patch.video_cmds;
            self.scripts = Some(rt);
        }
        if self.scripts.is_some() || self.timelines.is_some() {
            self.apply_patch(gpu, &tl_patch);
        }
        self.update_effective_camera(dt, true);
        let shake = self.panned(shake);
        let shake_xy = [shake[0], shake[1]];
        let persp = self.persp_view(out_sz, place_n, flip, px, shake);
        let _ = self.ensure_targets(gpu, full, extent, rect);
        let msaa_active = self.msaa_samples != vk::SampleCountFlags::TYPE_1;
        let letterboxed = rect.offset != vk::Offset2D::default() || rect.extent != full;
        let resolve_vb = if self.needs_full_depth && letterboxed {
            self.rect_quad_buffer(gpu, rect, full)
        } else {
            self.quad_ndc.0
        };
        let depth_lin_persp = depth_linearize_params(persp.proj);
        let depth_lin = if self.ortho { ortho_depth_linearize_params() } else { depth_lin_persp };
        let ([ao_w, ao_h], ssao_texel) = ssao_extent_and_texel(extent.width, extent.height, self.ssao);
        let view_forward = persp.up.cross(persp.right);
        if (self.post() && (self.scene_fb.is_none() || self.post_set == vk::DescriptorSet::null()))
            || (self.hdr.is_some() && self.bloom_rts.is_empty())
            || (msaa_active && self.msaa_color_fb.is_none())
        {
            // out of memory or a failed load: the 16-bit, post, or multisampled pipelines can't draw on the screen image itself
            return gvk::barrier(&gpu.device, cb, swap_image, vk::ImageLayout::UNDEFINED, to, 1);
        }
        let strip = self.strip(gpu, full, rect);
        self.update_video_texs(gpu, cb, dt);
        let d = &gpu.device;
        let view_proj = place_n * cover(self.scene_size, out_sz) * turned_scene_camera(self.scene_size, self.zoom, self.turn.as_ref(), shake_xy);
        self.last_view = Some(LastView { rect, out_sz, place_n, view_proj, persp_shake });
        let (scene_img, scene_view) = self.scene_fb.as_ref().map_or((swap_image, swap_view), |t| (t.image, t.view));
        let (draw_img, draw_view) = self.msaa_color_fb.as_ref().filter(|_| msaa_active).map_or((scene_img, scene_view), |t| (t.image, t.view));
        let res_dim = |w: u32, h: u32| ((if w == 0 { extent.width } else { w }).max(1), (if h == 0 { extent.height } else { h }).max(1));

        unsafe {
            let preserve_scene = !self.clear_enabled
                && self.scene_fb.is_some()
                && !msaa_active
                && self.scene_fb_layout != vk::ImageLayout::UNDEFINED
                && (self.bloom.is_none() || self.hdr.is_some())
                && (self.post() || self.fade_set == vk::DescriptorSet::null() || self.fade_alpha <= 0.0);
            let init_layout = if preserve_scene { self.scene_fb_layout } else { vk::ImageLayout::UNDEFINED };
            gvk::barrier(d, cb, draw_img, init_layout, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);
            let mut scene_cleared = preserve_scene;
            let mut in_scene_rp = false;
            let mut depth_cleared = false;
            let mut msaa_dirty = msaa_active;
            let mut scene_dst_layout = vk::ImageLayout::UNDEFINED;

            let begin_scene = |d: &ash::Device, cleared: &mut bool, in_rp: &mut bool, dirty: &mut bool| {
                if *in_rp {
                    return;
                }
                let load = if *cleared { vk::AttachmentLoadOp::LOAD } else { *cleared = true; vk::AttachmentLoadOp::CLEAR };
                let c = if self.clear_enabled { self.clear } else { [0.0; 3] };
                let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: full };
                let scene_color = vk::ClearValue { color: vk::ClearColorValue { float32: [c[0], c[1], c[2], 1.0] } };
                let att = [vk::RenderingAttachmentInfo::default()
                    .image_view(draw_view)
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .load_op(load)
                    .store_op(vk::AttachmentStoreOp::STORE)
                    .clear_value(if rect == area { scene_color } else { vk::ClearValue::default() })];
                d.cmd_begin_rendering(cb, &vk::RenderingInfo::default().render_area(area).layer_count(1).color_attachments(&att));
                if load == vk::AttachmentLoadOp::CLEAR && rect != area {
                    let ca = [vk::ClearAttachment::default().aspect_mask(vk::ImageAspectFlags::COLOR).clear_value(scene_color)];
                    d.cmd_clear_attachments(cb, &ca, &[vk::ClearRect { rect, base_array_layer: 0, layer_count: 1 }]);
                }
                d.cmd_set_viewport(cb, 0, &[viewport(rect)]);
                d.cmd_set_scissor(cb, 0, &[rect]);
                *in_rp = true;
                if msaa_active {
                    *dirty = true;
                }
            };

            let end_scene = |d: &ash::Device, in_rp: &mut bool| {
                if *in_rp {
                    d.cmd_end_rendering(cb);
                    *in_rp = false;
                }
            };

            let resolve_scene = |d: &ash::Device, dirty: &mut bool, dst_layout: &mut vk::ImageLayout| {
                if msaa_active && *dirty {
                    gvk::resolve_image(d, cb, draw_img, scene_img, *dst_layout, full);
                    *dst_layout = vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL;
                    *dirty = false;
                }
            };

            let ortho_eye = ortho_eye(self.scene_size, shake_xy);
            // perspective draws see the 2D camera's parallax shift through the perspective camera
            let pars: Vec<Mat4> = (0..self.draws.len()).map(|di| self.par_shift(di)).collect();
            let par_vp: Vec<Mat4> = pars.iter().map(|s| view_proj * *s).collect();
            let anchors: Vec<Mat4> = (0..self.draws.len()).map(|di| self.anchor_shift(di)).collect();
            let mut shadow_proj = vec![];
            if self.shadow.is_some() || light_cookie(&self.lights).is_some() {
                let cam = shader::ShadowCam { eye: persp.eye, forward: view_forward, ortho: self.ortho };
                let proj = shader::shadow_projections(&self.lights, &cam, &self.shadow_maps);
                if let Some(sh) = &self.shadow {
                    self.shadow_pass(d, cb, sh, &shadow_views(&self.lights, &proj, &self.shadow_maps), &anchors, time);
                }
                shadow_proj = proj.iter().flat_map(Mat4::to_cols_array).collect();
            }

            // Shared 3D depth (+ Ultra octahedral world normal) prepass, MSAA/letterbox depth resolve, and SSAO.
            let mut prepass_ran = false;
            let mut ssao_ran = false;
            let want_full_depth = self.needs_full_depth && (msaa_active || letterboxed || self.forward_reads_full_depth);
            let want_ssao = self.needs_ssao && self.ssao_pass.is_some() && self.ssao_blur_pass.is_some();
            let want_normals = self.needs_full_depth && self.depth_prepass_writes_normals && (want_ssao || self.forward_reads_full_depth);
            let want_normals_msaa = want_normals && (msaa_active || letterboxed);
            let prepass_normals = if want_normals_msaa {
                self.ssao_normals_msaa_fb.as_ref().map(|t| (t.image, t.rt_view))
            } else if want_normals {
                self.ssao_normals_fb.as_ref().map(|t| (t.image, t.rt_view))
            } else {
                None
            };
            if self.needs_full_depth
                && let Some((depth_img, depth_view)) = self.depth_fb.as_ref().map(|t| (t.image, t.view))
                && (!self.depth_prepass_writes_normals || prepass_normals.is_some())
            {
                // Update descriptor sets BEFORE cmd_bind_descriptor_sets so we never mutate a bound set mid-command-buffer.
                for dr in self.draws.iter_mut() {
                    let Draw::ImageLayer { world_visible: true, manual_tex_frame, passes, fx_hidden, .. } = dr else { continue };
                    for p in passes.iter_mut() {
                        if p.depth_prepass_pipe == vk::Pipeline::null() || p.fx_id.is_some_and(|(f, _)| fx_hidden.get(f) == Some(&true)) {
                            continue;
                        }
                        let anim_frame = match p.slots[0] {
                            Some(TexRef::Asset(ti)) if p.tex0_anim => Some(tex_frame(&self.texs[ti].frames, *manual_tex_frame, time)),
                            _ => None,
                        };
                        if p.desc_gen != self.target_gen || anim_frame.is_some() {
                            update_pass_desc_set(
                                d,
                                p,
                                anim_frame,
                                &self.texs,
                                &self.samplers,
                                self.dummy.view,
                                self.full_fb.as_ref(),
                                self.mipmapped_fb.as_ref(),
                                self.reflection_fb.as_ref(),
                                self.full_depth_fb.as_ref(),
                                self.ssao_fb.as_ref(),
                                self.shadow.as_ref(),
                                &self.pp_targets,
                                &self.named_targets,
                                res_dim,
                            );
                            p.desc_gen = self.target_gen;
                        }
                    }
                }
                gvk::depth_layout(d, cb, depth_img, vk::ImageLayout::UNDEFINED, vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL);
                let mut norm_att = [vk::RenderingAttachmentInfo::default()];
                if let Some((n_img, n_view)) = prepass_normals {
                    gvk::barrier(d, cb, n_img, vk::ImageLayout::UNDEFINED, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);
                    norm_att[0] = vk::RenderingAttachmentInfo::default()
                        .image_view(n_view)
                        .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                        .load_op(vk::AttachmentLoadOp::CLEAR)
                        .store_op(vk::AttachmentStoreOp::STORE)
                        .clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } });
                }
                let datt = vk::RenderingAttachmentInfo::default()
                    .image_view(depth_view)
                    .image_layout(vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL)
                    .load_op(vk::AttachmentLoadOp::CLEAR)
                    .store_op(vk::AttachmentStoreOp::STORE)
                    .clear_value(vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } });
                let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: full };
                let info = vk::RenderingInfo::default()
                    .render_area(area)
                    .layer_count(1)
                    .color_attachments(if prepass_normals.is_some() { &norm_att } else { &[] })
                    .depth_attachment(&datt);
                d.cmd_begin_rendering(cb, &info);
                d.cmd_set_viewport(cb, 0, &[viewport(rect)]);
                d.cmd_set_scissor(cb, 0, &[rect]);
                for (di, dr) in self.draws.iter().enumerate() {
                    let Draw::ImageLayer { world_visible: true, perspective, passes, fx_hidden, .. } = dr else { continue };
                    let raw_vp = par_vp.get(di).copied().unwrap_or(view_proj);
                    let par = pars.get(di).copied().unwrap_or(Mat4::IDENTITY);
                    for p in passes {
                        if p.depth_prepass_pipe == vk::Pipeline::null() || p.fx_id.is_some_and(|(f, _)| fx_hidden.get(f) == Some(&true)) {
                            continue;
                        }
                        let (_, face_vp, _) = layer_view(*perspective, p.mesh.is_some(), raw_vp, par, &persp, ortho_eye);
                        let world = p.model * anchors[di] * Mat4::from_scale(Vec3::new(p.size[0], p.size[1], 1.0));
                        d.cmd_set_front_face(cb, persp_front_face(face_vp, world, p.mesh.is_some()));
                        d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, p.depth_prepass_pipe);
                        d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, self.fx_layout, 0, &[p.desc_set, self.ubo_set], &[p.ubo_off as u32]);
                        if let Some(rig) = &p.rig {
                            d.cmd_bind_vertex_buffers(cb, 0, &[rig.vb.0], &[0]);
                            d.cmd_bind_index_buffer(cb, rig.ib.0, 0, vk::IndexType::UINT16);
                            d.cmd_draw_indexed(cb, rig.index_count, 1, 0, 0, 0);
                        } else {
                            match &p.mesh {
                                Some(PassMesh::Static(m)) => {
                                    d.cmd_bind_vertex_buffers(cb, 0, &[m.vb.0], &[0]);
                                    d.cmd_bind_index_buffer(cb, m.ib.0, 0, vk::IndexType::UINT16);
                                    d.cmd_draw_indexed(cb, m.index_count, 1, 0, 0, 0);
                                }
                                Some(PassMesh::Script(id)) => {
                                    if let Some(m) = self.script_models.get(id).filter(|m| m.vertices > 0) {
                                        d.cmd_bind_vertex_buffers(cb, 0, &[m.buf], &[0]);
                                        d.cmd_draw(cb, m.vertices, 1, 0, 0);
                                    }
                                }
                                Some(PassMesh::Skinned { .. }) => {}
                                None => {
                                    let vb = p.custom_vb.as_ref().map(|x| x.0).unwrap_or_else(|| if p.quad_ndc { self.quad_ndc.0 } else { self.quad_unit.0 });
                                    d.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
                                    d.cmd_draw(cb, 6, 1, 0, 0);
                                }
                            }
                        }
                    }
                }
                d.cmd_end_rendering(cb);
                prepass_ran = true;

                gvk::depth_layout(d, cb, depth_img, vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                if let Some((n_img, _)) = prepass_normals {
                    gvk::barrier(d, cb, n_img, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, 1);
                }

                let full_res = [full.width as f32, full.height as f32, full.width as f32, full.height as f32];
                let mut depth_resolved = false;
                if want_full_depth
                    && let (Some(dr_pass), Some(fd)) = (self.depth_resolve.as_mut(), self.full_depth_fb.as_ref())
                {
                    let u = UtilUniforms {
                        tex0_res: full_res,
                        render_var0: None,
                        render_var1: None,
                        radius: None,
                        depth_lin: None,
                        depth_lin_persp: None,
                        view_right: None,
                        view_up: None,
                        view_forward: None,
                    };
                    run_fullscreen_util_pass(
                        d,
                        cb,
                        self.fx_layout,
                        self.ubo_set,
                        self.ubo_ptr,
                        self.samplers[3],
                        self.target_gen,
                        dr_pass,
                        fd,
                        [depth_view, self.dummy.view],
                        resolve_vb,
                        &u,
                    );
                    depth_resolved = true;
                }

                let mut normals_ready = !self.ssao.uses_normals();
                if want_normals_msaa {
                    if let (Some(nr_pass), Some(src), Some(dst)) = (self.normals_resolve.as_mut(), self.ssao_normals_msaa_fb.as_ref(), self.ssao_normals_fb.as_ref()) {
                        let u = UtilUniforms {
                            tex0_res: full_res,
                            render_var0: None,
                            render_var1: None,
                            radius: None,
                            depth_lin: None,
                            depth_lin_persp: None,
                            view_right: None,
                            view_up: None,
                            view_forward: None,
                        };
                        run_fullscreen_util_pass(
                            d,
                            cb,
                            self.fx_layout,
                            self.ubo_set,
                            self.ubo_ptr,
                            self.samplers[3],
                            self.target_gen,
                            nr_pass,
                            dst,
                            [src.view, self.dummy.view],
                            resolve_vb,
                            &u,
                        );
                        normals_ready = true;
                    }
                } else if want_normals && self.ssao_normals_fb.is_some() {
                    normals_ready = true;
                }

                let ssao_depth_view = if want_full_depth {
                    depth_resolved.then(|| self.full_depth_fb.as_ref().map(|t| t.view)).flatten()
                } else {
                    Some(depth_view)
                };
                if want_ssao
                    && normals_ready
                    && let (Some(ao_depth), Some(ao_pass), Some(blur_pass), Some(ao_raw), Some(ao_dst)) = (
                        ssao_depth_view,
                        self.ssao_pass.as_mut(),
                        self.ssao_blur_pass.as_mut(),
                        self.ssao_raw_fb.as_ref(),
                        self.ssao_fb.as_ref(),
                    )
                {
                    let norm_view = if self.ssao.uses_normals() {
                        self.ssao_normals_fb.as_ref().map_or(self.dummy.view, |t| t.view)
                    } else {
                        self.dummy.view
                    };
                    let u_ao = UtilUniforms {
                        tex0_res: [px[0], px[1], px[0], px[1]],
                        render_var0: Some(ssao_proj_params(persp.proj)),
                        render_var1: Some(ssao_texel),
                        radius: Some(1.0),
                        depth_lin: Some(depth_lin),
                        depth_lin_persp: Some(depth_lin_persp),
                        view_right: Some(persp.right.to_array()),
                        view_up: Some(persp.up.to_array()),
                        view_forward: Some(view_forward.to_array()),
                    };
                    run_fullscreen_util_pass(
                        d,
                        cb,
                        self.fx_layout,
                        self.ubo_set,
                        self.ubo_ptr,
                        self.samplers[3],
                        self.target_gen,
                        ao_pass,
                        ao_raw,
                        [ao_depth, norm_view],
                        self.quad_ndc.0,
                        &u_ao,
                    );
                    let u_blur = UtilUniforms {
                        tex0_res: [ao_w as f32, ao_h as f32, ao_w as f32, ao_h as f32],
                        render_var0: None,
                        render_var1: None,
                        radius: None,
                        depth_lin: None,
                        depth_lin_persp: None,
                        view_right: None,
                        view_up: None,
                        view_forward: None,
                    };
                    run_fullscreen_util_pass(
                        d,
                        cb,
                        self.fx_layout,
                        self.ubo_set,
                        self.ubo_ptr,
                        self.samplers[3],
                        self.target_gen,
                        blur_pass,
                        ao_dst,
                        [ao_raw.view, self.dummy.view],
                        self.quad_ndc.0,
                        &u_blur,
                    );
                    ssao_ran = true;
                }

                // The forward pass clears this depth and fills it again. Drawing against the prepass depth would hide what is
                // behind blended edges, and what a mid-frame copy of the scene shows behind later models.
                gvk::depth_layout(d, cb, depth_img, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL);
            }

            begin_scene(d, &mut scene_cleared, &mut in_scene_rp, &mut msaa_dirty);
            let mut mipmapped_tracker = SnapshotTracker::default();
            let mut reflection_tracker = SnapshotTracker::default();
            let screen_u = screen_uniform(extent.width, extent.height);
            let parallax_pos = match self.parallax {
                Some(_) => [0, 1].map(|i| (self.parallax_cam[i] / self.scene_size[i]).clamp(0.0, 1.0)),
                None => [0.5, 0.5],
            };
            for (di, dr) in self.draws.iter_mut().enumerate() {
                let raw_vp = par_vp.get(di).copied().unwrap_or(view_proj);
                let draw_key = self.draw_id.get(di).copied().filter(|&id| id >= 0).unwrap_or(-(di as i64) - 1);
                match dr {
                    Draw::ImageLayer { world_visible, perspective, manual_tex_frame, snapshot_before, passes, fx_hidden, .. } => {
                        if !*world_visible {
                            continue;
                        }
                        if *snapshot_before {
                            if let Some(full_fb) = &self.full_fb {
                                end_scene(d, &mut in_scene_rp);
                                resolve_scene(d, &mut msaa_dirty, &mut scene_dst_layout);
                                gvk::copy_image(d, cb, scene_img, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, full_fb.image, vk::ImageLayout::UNDEFINED, rect);
                            }
                        }
                        for p in passes.iter_mut() {
                            let uses_mipmapped_fb = p.slots.iter().any(|s| matches!(s, Some(TexRef::MipMappedFb)));
                            let uses_reflection_fb = p.slots.iter().any(|s| matches!(s, Some(TexRef::Reflection)));
                            if p.fx_id.is_some_and(|(f, _)| fx_hidden.get(f) == Some(&true)) {
                                if uses_mipmapped_fb
                                    && mipmapped_tracker.needs_capture(draw_key)
                                    && let Some(mip_fb) = &self.mipmapped_fb
                                {
                                    end_scene(d, &mut in_scene_rp);
                                    resolve_scene(d, &mut msaa_dirty, &mut scene_dst_layout);
                                    snapshot_mipmapped_fb(d, cb, scene_img, mip_fb, rect, capture_old_layout(self.mipmapped_fb_initialized));
                                    self.mipmapped_fb_initialized = true;
                                    mipmapped_tracker.mark_captured(draw_key);
                                }
                                if uses_reflection_fb
                                    && reflection_tracker.needs_capture(draw_key)
                                    && let Some(refl_fb) = &self.reflection_fb
                                {
                                    end_scene(d, &mut in_scene_rp);
                                    resolve_scene(d, &mut msaa_dirty, &mut scene_dst_layout);
                                    snapshot_reflection_fb(d, cb, scene_img, refl_fb, rect, capture_old_layout(self.reflection_fb_initialized));
                                    self.reflection_fb_initialized = true;
                                    reflection_tracker.mark_captured(draw_key);
                                }
                                let rt = |t: &TexRef| match t {
                                    TexRef::Scratch(w, h, i) => Some(&self.pp_targets[&res_dim(*w, *h)][*i]),
                                    TexRef::Named(n, w, h, f) => self.named_targets.get(&(n.clone(), res_dim(*w, *h).0, res_dim(*w, *h).1, *f)),
                                    TexRef::FullFb => self.full_fb.as_ref(),
                                    TexRef::MipMappedFb => self.mipmapped_fb.as_ref(),
                                    TexRef::Reflection => self.reflection_fb.as_ref(),
                                    TexRef::FullDepth => self.full_depth_fb.as_ref(),
                                    TexRef::Ssao => self.ssao_fb.as_ref(),
                                    TexRef::ShadowAtlas | TexRef::ShadowAtlasRaw => None,
                                    TexRef::Asset(i) => self.texs[*i].images.first(),
                                };
                                let dst = match &p.dst {
                                    PassDst::Scratch(w, h, i) => Some(TexRef::Scratch(*w, *h, *i)),
                                    PassDst::Named(n, w, h, f) => Some(TexRef::Named(n.clone(), *w, *h, *f)),
                                    PassDst::Scene => None,
                                };
                                if let (Some(src), Some(dst)) = (p.slots[0].as_ref().and_then(rt), dst.as_ref().and_then(rt)) {
                                    end_scene(d, &mut in_scene_rp);
                                    gvk::blit(d, cb, src, dst);
                                } else if matches!(p.dst, PassDst::Scene) {
                                    mipmapped_tracker.on_scene_write(draw_key, false);
                                    reflection_tracker.on_scene_write(draw_key, false);
                                }
                                continue;
                            }
                            for v in &self.video_texs {
                                if (!v.paused && v.rate > 0.0 || v.needs_frame)
                                    && p.slots.iter().any(|s| *s == Some(TexRef::Asset(v.tex)))
                                {
                                    v.st.player.drawn.store(video::now_ms(), Ordering::Relaxed);
                                }
                            }
                            let anim_frame = match p.slots[0] {
                                Some(TexRef::Asset(ti)) if p.tex0_anim => Some(tex_frame(&self.texs[ti].frames, *manual_tex_frame, time)),
                                _ => None,
                            };

                            if uses_mipmapped_fb
                                && mipmapped_tracker.needs_capture(draw_key)
                                && let Some(mip_fb) = &self.mipmapped_fb
                            {
                                end_scene(d, &mut in_scene_rp);
                                resolve_scene(d, &mut msaa_dirty, &mut scene_dst_layout);
                                snapshot_mipmapped_fb(d, cb, scene_img, mip_fb, rect, capture_old_layout(self.mipmapped_fb_initialized));
                                self.mipmapped_fb_initialized = true;
                                mipmapped_tracker.mark_captured(draw_key);
                            }
                            if uses_reflection_fb
                                && reflection_tracker.needs_capture(draw_key)
                                && let Some(refl_fb) = &self.reflection_fb
                            {
                                end_scene(d, &mut in_scene_rp);
                                resolve_scene(d, &mut msaa_dirty, &mut scene_dst_layout);
                                snapshot_reflection_fb(d, cb, scene_img, refl_fb, rect, capture_old_layout(self.reflection_fb_initialized));
                                self.reflection_fb_initialized = true;
                                reflection_tracker.mark_captured(draw_key);
                            }

                            let prepass_updated = prepass_ran && p.depth_prepass_pipe != vk::Pipeline::null();
                            if !prepass_updated && (p.desc_gen != self.target_gen || anim_frame.is_some()) {
                                update_pass_desc_set(
                                    d,
                                    p,
                                    anim_frame,
                                    &self.texs,
                                    &self.samplers,
                                    self.dummy.view,
                                    self.full_fb.as_ref(),
                                    self.mipmapped_fb.as_ref(),
                                    self.reflection_fb.as_ref(),
                                    self.full_depth_fb.as_ref(),
                                    self.ssao_fb.as_ref(),
                                    self.shadow.as_ref(),
                                    &self.pp_targets,
                                    &self.named_targets,
                                    res_dim,
                                );
                                p.desc_gen = self.target_gen;
                            }

                            let dst_ext = match &p.dst {
                                PassDst::Scene => extent,
                                PassDst::Scratch(w, h, _) | PassDst::Named(_, w, h, _) => {
                                    let (rw, rh) = res_dim(*w, *h);
                                    vk::Extent2D { width: rw, height: rh }
                                }
                            };
                            let par = pars.get(di).copied().unwrap_or(Mat4::IDENTITY);
                            let (mut vp, face_vp, eye) = layer_view(*perspective, p.mesh.is_some(), raw_vp, par, &persp, ortho_eye);
                            if !*perspective && p.mesh.is_none() && p.reflective {
                                // Compose ORTHO_Z depth scaling onto `raw_vp` (which already includes parallax `par`),
                                // matching `ortho_depth()`'s Z orientation and preserving XY parallax translation.
                                vp = reflective_ortho_vp(raw_vp, self.scene_size);
                            }
                            let world = p.model * anchors[di] * Mat4::from_scale(Vec3::new(p.size[0], p.size[1], 1.0));
                            let scene_mvp = if p.fullscreen_passthrough { Mat4::IDENTITY } else { vp * world };
                            let mvp = match &p.dst {
                                PassDst::Scene => scene_mvp,
                                _ if p.passthrough_copy => scene_mvp,
                                _ if p.rig.is_some() => {
                                    let ms = p.rig.as_ref().unwrap().mesh_size;
                                    Mat4::from_scale(Vec3::new(2.0 / ms[0], -2.0 / ms[1], 1.0))
                                }
                                _ if !p.quad_ndc && !p.fullscreen_passthrough => Mat4::from_scale(Vec3::new(2.0, -2.0, 1.0)),
                                _ => Mat4::IDENTITY,
                            };

                            // Update dynamic UBO slice cleanly in place
                            if !self.ubo_ptr.is_null() {
                                let dst_slice = std::slice::from_raw_parts_mut(self.ubo_ptr.add(p.ubo_off), p.ubo_init.len());
                                let wr = |buf: &mut [u8], f: &Option<UboField>, vals: &[f32]| {
                                    if let Some(fld) = f {
                                        write_field_slice(buf, fld, vals);
                                    }
                                };
                                wr(dst_slice, &p.dyn_f.mvp, &mvp.to_cols_array());
                                wr(dst_slice, &p.dyn_f.mvp_inv, &mvp.inverse().to_cols_array());
                                wr(dst_slice, &p.dyn_f.eff_mvp, &scene_mvp.to_cols_array());
                                wr(dst_slice, &p.dyn_f.vp, &(if p.reflective { vp } else { view_proj }).to_cols_array());
                                if p.prelighting {
                                    wr(dst_slice, &p.dyn_f.alt_model, &world.to_cols_array());
                                    wr(dst_slice, &p.dyn_f.alt_normal, &normal_matrix(world).to_cols_array());
                                    wr(dst_slice, &p.dyn_f.alt_vp, &vp.to_cols_array());
                                    wr(dst_slice, &p.dyn_f.model, &world.to_cols_array());
                                    wr(dst_slice, &p.dyn_f.vp, &vp.to_cols_array());
                                } else if p.dyn_f.model.is_some() {
                                    // lit/reflective shaders place the quad at g_ViewProjectionMatrix * g_ModelMatrix and shade it at g_ModelMatrix
                                    wr(dst_slice, &p.dyn_f.model, &world.to_cols_array());
                                    let pass_vp = if matches!(p.dst, PassDst::Scene) && !p.fullscreen_passthrough {
                                        vp
                                    } else {
                                        mvp * world.inverse()
                                    };
                                    wr(dst_slice, &p.dyn_f.vp, &pass_vp.to_cols_array());
                                }
                                wr(dst_slice, &p.dyn_f.eye, &eye.to_array());
                                wr(dst_slice, &p.dyn_f.view_up, &persp.up.to_array());
                                wr(dst_slice, &p.dyn_f.view_right, &persp.right.to_array());
                                wr(dst_slice, &p.dyn_f.view_forward, &view_forward.to_array());
                                wr(dst_slice, &p.dyn_f.shadow_proj, &shadow_proj);
                                let pass_ssao = if ssao_ran && matches!(p.dst, PassDst::Scene) && p.receives_ssao { ssao_texel } else { [0.0; 4] };
                                wr(dst_slice, &p.dyn_f.ssao_texel, &pass_ssao);
                                wr(dst_slice, &p.dyn_f.depth_linearize, &depth_lin);
                                wr(dst_slice, &p.dyn_f.depth_linearize_persp, &depth_lin_persp);
                                wr(dst_slice, &p.dyn_f.normal, &normal_matrix(world).to_cols_array());
                                wr(dst_slice, &p.dyn_f.time, &[time]);
                                wr(dst_slice, &p.dyn_f.daytime, &[0.5]);
                                wr(dst_slice, &p.dyn_f.pointer, &pointer);
                                wr(dst_slice, &p.dyn_f.pointer_last, &pointer_last);
                                wr(dst_slice, &p.dyn_f.pointer_state, &pointer_state);
                                wr(dst_slice, &p.dyn_f.parallax, &parallax_pos);
                                if let Some(ref sp) = audio_sp {
                                    wr(dst_slice, &p.dyn_f.audio16_l, &sp.l16);
                                    wr(dst_slice, &p.dyn_f.audio16_r, &sp.r16);
                                    wr(dst_slice, &p.dyn_f.audio32_l, &sp.l32);
                                    wr(dst_slice, &p.dyn_f.audio32_r, &sp.r32);
                                    wr(dst_slice, &p.dyn_f.audio64_l, &sp.l64);
                                    wr(dst_slice, &p.dyn_f.audio64_r, &sp.r64);
                                }
                                wr(dst_slice, &p.dyn_f.texel, &[1.0 / dst_ext.width as f32, 1.0 / dst_ext.height as f32]);
                                wr(dst_slice, &p.dyn_f.texel_half, &[0.5 / dst_ext.width as f32, 0.5 / dst_ext.height as f32]);
                                wr(dst_slice, &p.dyn_f.screen, &screen_u);
                                for (si, fld) in &p.res_fields {
                                    if let Some(fld) = fld {
                                        let r = match &p.slots[*si] {
                                            Some(TexRef::FullFb) | Some(TexRef::MipMappedFb) | Some(TexRef::Reflection) | Some(TexRef::FullDepth) => [px[0], px[1], px[0], px[1]],
                                            Some(TexRef::Ssao) => [ao_w as f32, ao_h as f32, ao_w as f32, ao_h as f32],
                                            Some(TexRef::Scratch(w, h, _)) | Some(TexRef::Named(_, w, h, _)) => {
                                                let (rw, rh) = res_dim(*w, *h);
                                                [rw as f32, rh as f32, rw as f32, rh as f32]
                                            }
                                            _ => continue,
                                        };
                                        write_field_slice(dst_slice, fld, &r);
                                    }
                                }
                                for (si, fld) in &p.mipmap_fields {
                                    let levels = match &p.slots[*si] {
                                        Some(TexRef::Asset(ti)) => {
                                            let t = &self.texs[*ti];
                                            let img_i = if *si == 0 { anim_frame.map_or(0, |fr| (fr.2 as usize).min(t.images.len() - 1)) } else { 0 };
                                            t.images.get(img_i).map_or(1, |img| img.levels)
                                        }
                                        Some(TexRef::MipMappedFb) => self.mipmapped_fb.as_ref().map_or(1, |t| t.levels),
                                        Some(TexRef::Scratch(w, h, idx)) => self.pp_targets.get(&res_dim(*w, *h)).map_or(1, |pair| pair[*idx].levels),
                                        Some(TexRef::Named(n, w, h, f)) => {
                                            let (rw, rh) = res_dim(*w, *h);
                                            self.named_targets.get(&(n.clone(), rw, rh, *f)).map_or(1, |t| t.levels)
                                        }
                                        Some(TexRef::FullFb)
                                        | Some(TexRef::Reflection)
                                        | Some(TexRef::FullDepth)
                                        | Some(TexRef::Ssao)
                                        | Some(TexRef::ShadowAtlas)
                                        | Some(TexRef::ShadowAtlasRaw)
                                        | None => 1,
                                    };
                                    write_field_slice(dst_slice, fld, &[mip_map_info(levels)]);
                                }
                                if let Some(fr) = anim_frame {
                                    wr(dst_slice, &p.dyn_f.tex0_trans, &[fr.0[0], fr.0[1]]);
                                    wr(dst_slice, &p.dyn_f.tex0_rot, &[fr.0[2], 0.0, 0.0, fr.0[3]]);
                                }
                                if let Some(rig) = &mut p.rig {
                                    if !rig.mdl.bones.is_empty() && !rig.layers.is_empty() && !rig.mdl.anims.is_empty() {
                                        for al in &mut rig.layers {
                                            if al.clock_active && !al.paused {
                                                al.elapsed += dt * al.rate;
                                            }
                                        }
                                        rig.mdl.evaluate(&rig.layers, time, &mut rig.bones_buf, &mut rig.alpha_buf);
                                        if let Some(ref fld) = rig.f_bones {
                                            write_field_slice(dst_slice, fld, &rig.bones_buf);
                                        }
                                        if let Some(ref fld) = rig.f_bones_alpha {
                                            write_field_slice(dst_slice, fld, &rig.alpha_buf);
                                        }
                                    }
                                }
                            }

                            let vb = p.custom_vb.as_ref().map(|x| x.0).unwrap_or_else(|| if p.quad_ndc { self.quad_ndc.0 } else { self.quad_unit.0 });
                            for (w, h, idx) in scene_scratch(&p.dst, &p.slots) {
                                let t = &self.pp_targets[&res_dim(w, h)][idx];
                                let f = screen_footprint(mvp, px).map(|v| v * if p.quad_ndc { 2.0 } else { 1.0 });
                                if t.levels > 1 && (f[0] < t.width as f32 || f[1] < t.height as f32) {
                                    end_scene(d, &mut in_scene_rp);
                                    gen_mips(d, cb, t);
                                }
                            }
                            let depth_fb = p.depth_cull.filter(|&(dt, dw, _)| dt || dw).map(|_| self.depth_fb.as_ref());
                            let separate_rp = p.mesh.is_some() || p.depth_cull.is_some();
                            match &p.dst {
                                PassDst::Scene if separate_rp => {
                                    if matches!(depth_fb, Some(None)) {
                                        continue; // the depth buffer failed to allocate
                                    }
                                    end_scene(d, &mut in_scene_rp);
                                    let att = [vk::RenderingAttachmentInfo::default()
                                        .image_view(draw_view)
                                        .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                                        .load_op(vk::AttachmentLoadOp::LOAD)
                                        .store_op(vk::AttachmentStoreOp::STORE)];
                                    let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: full };
                                    let mut datt = vk::RenderingAttachmentInfo::default();
                                    if let Some(Some(t)) = depth_fb {
                                        let from = if depth_cleared { vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL } else { vk::ImageLayout::UNDEFINED };
                                        gvk::depth_barrier(d, cb, t.image, from);
                                        datt = datt
                                            .image_view(t.view)
                                            .image_layout(vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL)
                                            .load_op(if depth_cleared { vk::AttachmentLoadOp::LOAD } else { vk::AttachmentLoadOp::CLEAR })
                                            .store_op(vk::AttachmentStoreOp::STORE)
                                            .clear_value(vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } });
                                        depth_cleared = true;
                                    }
                                    let info = vk::RenderingInfo::default().render_area(area).layer_count(1).color_attachments(&att);
                                    d.cmd_begin_rendering(cb, &if depth_fb.is_some() { info.depth_attachment(&datt) } else { info });
                                    d.cmd_set_viewport(cb, 0, &[viewport(rect)]);
                                    d.cmd_set_scissor(cb, 0, &[rect]);
                                    d.cmd_set_front_face(cb, persp_front_face(face_vp, world, p.mesh.is_some()));
                                    if msaa_active {
                                        msaa_dirty = true;
                                    }
                                }
                                PassDst::Scene => begin_scene(d, &mut scene_cleared, &mut in_scene_rp, &mut msaa_dirty),
                                PassDst::Scratch(w, h, idx) => {
                                    end_scene(d, &mut in_scene_rp);
                                    let (rw, rh) = res_dim(*w, *h);
                                    let tgt = &self.pp_targets[&(rw, rh)][*idx];
                                    begin_offscreen(d, cb, tgt, dst_ext, vk::AttachmentLoadOp::CLEAR);
                                }
                                PassDst::Named(n, w, h, f) => {
                                    end_scene(d, &mut in_scene_rp);
                                    let (rw, rh) = res_dim(*w, *h);
                                    let tgt = &self.named_targets[&(n.clone(), rw, rh, *f)];
                                    begin_offscreen(d, cb, tgt, dst_ext, vk::AttachmentLoadOp::CLEAR);
                                }
                            }

                            d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, p.pipeline);
                            d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, self.fx_layout, 0, &[p.desc_set, self.ubo_set], &[p.ubo_off as u32]);
                            if let Some(rig) = &p.rig {
                                d.cmd_bind_vertex_buffers(cb, 0, &[rig.vb.0], &[0]);
                                d.cmd_bind_index_buffer(cb, rig.ib.0, 0, vk::IndexType::UINT16);
                                d.cmd_draw_indexed(cb, rig.index_count, 1, 0, 0, 0);
                            } else {
                                match &p.mesh {
                                    Some(PassMesh::Static(m)) => {
                                        d.cmd_bind_vertex_buffers(cb, 0, &[m.vb.0], &[0]);
                                        d.cmd_bind_index_buffer(cb, m.ib.0, 0, vk::IndexType::UINT16);
                                        d.cmd_draw_indexed(cb, m.index_count, 1, 0, 0, 0);
                                    }
                                    Some(PassMesh::Script(id)) => {
                                        if let Some(m) = self.script_models.get(id).filter(|m| m.vertices > 0) {
                                            d.cmd_bind_vertex_buffers(cb, 0, &[m.buf], &[0]);
                                            d.cmd_draw(cb, m.vertices, 1, 0, 0);
                                        }
                                    }
                                    // a skinned model has a rig, drawn above
                                    Some(PassMesh::Skinned { .. }) => {}
                                    None => {
                                        d.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
                                        d.cmd_draw(cb, 6, 1, 0, 0);
                                    }
                                }
                            }
                            if matches!(p.dst, PassDst::Scene) && separate_rp {
                                d.cmd_end_rendering(cb);
                            }

                            match &p.dst {
                                PassDst::Scene => {
                                    mipmapped_tracker.on_scene_write(draw_key, uses_mipmapped_fb);
                                    reflection_tracker.on_scene_write(draw_key, uses_reflection_fb);
                                }
                                PassDst::Scratch(w, h, idx) => {
                                    let (rw, rh) = res_dim(*w, *h);
                                    end_offscreen(d, cb, self.pp_targets[&(rw, rh)][*idx].image);
                                }
                                PassDst::Named(n, w, h, f) => {
                                    let (rw, rh) = res_dim(*w, *h);
                                    end_offscreen(d, cb, self.named_targets[&(n.clone(), rw, rh, *f)].image);
                                }
                            }
                        }
                    }
                    Draw::Particles { world_visible, tex, norm_tex, refract_amount, xform, flags, overbright, brightness, blend, buf, count, lit, .. } => {
                        if !*world_visible || *count == 0 {
                            continue;
                        }
                        if let Some(lp) = lit {
                            if lp.needs_full_fb
                                && let Some(full_fb) = &self.full_fb
                            {
                                end_scene(d, &mut in_scene_rp);
                                resolve_scene(d, &mut msaa_dirty, &mut scene_dst_layout);
                                gvk::copy_image(d, cb, scene_img, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, full_fb.image, vk::ImageLayout::UNDEFINED, rect);
                            }
                            if lp.needs_mipmapped_fb
                                && mipmapped_tracker.needs_capture(draw_key)
                                && let Some(mip_fb) = &self.mipmapped_fb
                            {
                                end_scene(d, &mut in_scene_rp);
                                resolve_scene(d, &mut msaa_dirty, &mut scene_dst_layout);
                                snapshot_mipmapped_fb(d, cb, scene_img, mip_fb, rect, capture_old_layout(self.mipmapped_fb_initialized));
                                self.mipmapped_fb_initialized = true;
                                mipmapped_tracker.mark_captured(draw_key);
                            }
                            if lp.needs_reflection_fb
                                && reflection_tracker.needs_capture(draw_key)
                                && let Some(refl_fb) = &self.reflection_fb
                            {
                                end_scene(d, &mut in_scene_rp);
                                resolve_scene(d, &mut msaa_dirty, &mut scene_dst_layout);
                                snapshot_reflection_fb(d, cb, scene_img, refl_fb, rect, capture_old_layout(self.reflection_fb_initialized));
                                self.reflection_fb_initialized = true;
                                reflection_tracker.mark_captured(draw_key);
                            }
                            if lp.desc_gen != self.target_gen {
                                let mut writes = [vk::DescriptorImageInfo::default(); FX_SLOTS];
                                for s in 0..FX_SLOTS {
                                    let (view, sampler) = match &lp.slots[s] {
                                        Some(TexRef::Asset(ti)) => {
                                            let t = &self.texs[*ti];
                                            (t.images[0].view, self.samplers[t.sampler])
                                        }
                                        Some(TexRef::FullFb) => (self.full_fb.as_ref().map_or(self.dummy.view, |t| t.view), self.samplers[2]),
                                        Some(TexRef::MipMappedFb) => (self.mipmapped_fb.as_ref().map_or(self.dummy.view, |t| t.view), self.samplers[2]),
                                        Some(TexRef::Reflection) => (self.reflection_fb.as_ref().map_or(self.dummy.view, |t| t.view), self.samplers[2]),
                                        Some(TexRef::FullDepth) => (self.full_depth_fb.as_ref().map_or(self.dummy.view, |t| t.view), self.samplers[3]),
                                        Some(TexRef::Ssao) => (self.ssao_fb.as_ref().map_or(self.dummy.view, |t| t.view), self.samplers[3]),
                                        Some(TexRef::ShadowAtlas) => self.shadow.as_ref().map_or((self.dummy.view, self.samplers[2]), |s| (s.atlas.view, s.sampler)),
                                        // unfiltered: a depth between two surfaces is neither
                                        Some(TexRef::ShadowAtlasRaw) => (self.shadow.as_ref().map_or(self.dummy.view, |s| s.atlas.view), self.samplers[3]),
                                        _ => (self.dummy.view, self.samplers[2]),
                                    };
                                    writes[s] = vk::DescriptorImageInfo::default().sampler(sampler).image_view(view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                                }
                                let wd: Vec<_> = (0..FX_SLOTS).map(|s| vk::WriteDescriptorSet::default().dst_set(lp.desc_set).dst_binding(s as u32).descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(std::slice::from_ref(&writes[s]))).collect();
                                d.update_descriptor_sets(&wd, &[]);
                                lp.desc_gen = self.target_gen;
                            }
                            let par = pars.get(di).copied().unwrap_or(Mat4::IDENTITY);
                            let use_depth = lp.depth_cull.is_some_and(|(dt, dw, _)| dt || dw);
                            let pv = particle_lighting_view(self.ortho, self.scene_size, out_sz, place_n, raw_vp, par, &persp, ortho_eye, self.fov, persp_shake, *flags, *xform, use_depth, lp.is_sprite);
                            let hdr_bright = layer_brightness(*brightness, self.hdr.is_some());
                            let hdr_bright = if hdr_bright.is_finite() { hdr_bright } else { 1.0 };
                            if !self.ubo_ptr.is_null() {
                                let dst_slice = std::slice::from_raw_parts_mut(self.ubo_ptr.add(lp.ubo_off), lp.ubo_size);
                                let wr = |buf: &mut [u8], f: &Option<UboField>, vals: &[f32]| {
                                    if let Some(fld) = f {
                                        write_field_slice(buf, fld, vals);
                                    }
                                };
                                wr(dst_slice, &lp.f_mvp, &pv.mvp.to_cols_array());
                                wr(dst_slice, &lp.f_model, &pv.model.to_cols_array());
                                wr(dst_slice, &lp.f_eye, &pv.eye.to_array());
                                wr(dst_slice, &lp.f_orient_right, &pv.orient_right.to_array());
                                wr(dst_slice, &lp.f_orient_up, &pv.orient_up.to_array());
                                wr(dst_slice, &lp.f_view_right, &pv.view_right.to_array());
                                wr(dst_slice, &lp.f_view_up, &pv.view_up.to_array());
                                wr(dst_slice, &lp.f_color_scale, &[hdr_bright, hdr_bright, hdr_bright, 1.0]);
                                wr(dst_slice, &lp.f_shadow_proj, &shadow_proj);
                                wr(dst_slice, &lp.f_depth_lin, &depth_lin);
                                wr(dst_slice, &lp.f_depth_lin_persp, &depth_lin_persp);
                                wr(dst_slice, &lp.f_time, &[time]);
                                wr(dst_slice, &lp.f_screen, &screen_u);
                                for (si, fld) in &lp.mipmap_fields {
                                    let levels = match &lp.slots[*si] {
                                        Some(TexRef::Asset(ti)) => self.texs[*ti].images.first().map_or(1, |img| img.levels),
                                        Some(TexRef::MipMappedFb) => self.mipmapped_fb.as_ref().map_or(1, |t| t.levels),
                                        _ => 1,
                                    };
                                    write_field_slice(dst_slice, fld, &[mip_map_info(levels)]);
                                }
                            }
                            let depth_fb = use_depth.then_some(self.depth_fb.as_ref());
                            if lp.depth_cull.is_some() {
                                if matches!(depth_fb, Some(None)) {
                                    continue;
                                }
                                if !scene_cleared {
                                    begin_scene(d, &mut scene_cleared, &mut in_scene_rp, &mut msaa_dirty);
                                }
                                end_scene(d, &mut in_scene_rp);
                                let att = [vk::RenderingAttachmentInfo::default()
                                    .image_view(draw_view)
                                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                                    .load_op(vk::AttachmentLoadOp::LOAD)
                                    .store_op(vk::AttachmentStoreOp::STORE)];
                                let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: full };
                                let mut datt = vk::RenderingAttachmentInfo::default();
                                if let Some(Some(t)) = depth_fb {
                                    let from = if depth_cleared { vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL } else { vk::ImageLayout::UNDEFINED };
                                    gvk::depth_barrier(d, cb, t.image, from);
                                    datt = datt
                                        .image_view(t.view)
                                        .image_layout(vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL)
                                        .load_op(if depth_cleared { vk::AttachmentLoadOp::LOAD } else { vk::AttachmentLoadOp::CLEAR })
                                        .store_op(vk::AttachmentStoreOp::STORE)
                                        .clear_value(vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } });
                                    depth_cleared = true;
                                }
                                let info = vk::RenderingInfo::default().render_area(area).layer_count(1).color_attachments(&att);
                                d.cmd_begin_rendering(cb, &if depth_fb.is_some() { info.depth_attachment(&datt) } else { info });
                                d.cmd_set_viewport(cb, 0, &[viewport(rect)]);
                                d.cmd_set_scissor(cb, 0, &[rect]);
                                // lwpe_corners is counter-clockwise (like 3D meshes); face_model is IDENTITY for 3D & flags&4
                                d.cmd_set_front_face(cb, persp_front_face(pv.face_vp, pv.face_model, true));
                                if msaa_active {
                                    msaa_dirty = true;
                                }
                            } else {
                                begin_scene(d, &mut scene_cleared, &mut in_scene_rp, &mut msaa_dirty);
                            }
                            d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, lp.pipeline);
                            d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, self.fx_layout, 0, &[lp.desc_set, self.ubo_set], &[lp.ubo_off as u32]);
                            d.cmd_bind_vertex_buffers(cb, 0, &[*buf], &[0]);
                            d.cmd_draw(cb, 6, *count, 0, 0);
                            if lp.depth_cull.is_some() {
                                d.cmd_end_rendering(cb);
                            }
                            mipmapped_tracker.on_scene_write(draw_key, lp.needs_mipmapped_fb);
                            reflection_tracker.on_scene_write(draw_key, lp.needs_reflection_fb);
                            continue;
                        }
                        let light = *overbright * if self.hdr.is_some() { *brightness } else { 1.0 };
                        if let Some((ni, rset, tgen)) = norm_tex {
                            if let Some(full_fb) = &self.full_fb {
                                end_scene(d, &mut in_scene_rp);
                                resolve_scene(d, &mut msaa_dirty, &mut scene_dst_layout);
                                gvk::copy_image(d, cb, scene_img, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, full_fb.image, vk::ImageLayout::UNDEFINED, rect);
                                if *tgen != self.target_gen {
                                    let t0 = &self.texs[*tex];
                                    let tn = &self.texs[*ni];
                                    let v0 = t0.quad_views.first().copied().unwrap_or(t0.images[0].view);
                                    let mut infos = [vk::DescriptorImageInfo::default(); FX_SLOTS];
                                    infos[0] = vk::DescriptorImageInfo::default().sampler(self.samplers[t0.sampler]).image_view(v0).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                                    infos[1] = vk::DescriptorImageInfo::default().sampler(self.samplers[tn.sampler]).image_view(tn.images[0].view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                                    infos[2] = vk::DescriptorImageInfo::default().sampler(self.samplers[2]).image_view(full_fb.view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                                    for i in 3..FX_SLOTS {
                                        infos[i] = vk::DescriptorImageInfo::default().sampler(self.samplers[2]).image_view(self.dummy.view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                                    }
                                    let wd: Vec<_> = (0..FX_SLOTS).map(|s| vk::WriteDescriptorSet::default().dst_set(*rset).dst_binding(s as u32).descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(std::slice::from_ref(&infos[s]))).collect();
                                    d.update_descriptor_sets(&wd, &[]);
                                    *tgen = self.target_gen;
                                }
                            }
                            begin_scene(d, &mut scene_cleared, &mut in_scene_rp, &mut msaa_dirty);
                            let m = particle_mvp(self.scene_size, out_sz, place_n, raw_vp, self.fov, *flags, *xform, persp_shake);
                            let t0 = &self.texs[*tex];
                            let tn = &self.texs[*ni];
                            let push = Push { mvp: m.to_cols_array(), uv: t0.uv, color: [light, light, light, 1.0], size: [1.0, 1.0], extra: [*refract_amount, tn.fmt_code as f32] };
                            let pipe = self.hdr.as_ref().map(|h| h.refract).or_else(|| self.msaa_pipes.as_ref().map(|m| m.refract)).unwrap_or(self.refract_pipe);
                            d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
                            d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, self.refract_layout, 0, &[*rset], &[]);
                            d.cmd_push_constants(cb, self.refract_layout, vk::ShaderStageFlags::VERTEX, 0, bytes(std::slice::from_ref(&push)));
                            d.cmd_bind_vertex_buffers(cb, 0, &[*buf], &[0]);
                            d.cmd_draw(cb, 6, *count, 0, 0);
                        } else {
                            begin_scene(d, &mut scene_cleared, &mut in_scene_rp, &mut msaa_dirty);
                            let m = particle_mvp(self.scene_size, out_sz, place_n, raw_vp, self.fov, *flags, *xform, persp_shake);
                            let t = &self.texs[*tex];
                            let push = Push { mvp: m.to_cols_array(), uv: t.uv, color: [light, light, light, 1.0], size: [1.0, 1.0], extra: [0.0; 2] };
                            let bi = match blend { Blend::Opaque => 0, Blend::Translucent => 1, Blend::Additive => 2 };
                            let pipe = self.hdr.as_ref().map(|h| h.quads).or_else(|| self.msaa_pipes.as_ref().map(|m| m.quads)).unwrap_or(self.pipelines)[bi];
                            d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
                            d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, self.layout, 0, &[t.sets[0]], &[]);
                            d.cmd_push_constants(cb, self.layout, vk::ShaderStageFlags::VERTEX, 0, bytes(std::slice::from_ref(&push)));
                            d.cmd_bind_vertex_buffers(cb, 0, &[*buf], &[0]);
                            d.cmd_draw(cb, 6, *count, 0, 0);
                        }
                        mipmapped_tracker.on_scene_write(draw_key, false);
                        reflection_tracker.on_scene_write(draw_key, false);
                    }
                }
            }

            end_scene(d, &mut in_scene_rp);
            resolve_scene(d, &mut msaa_dirty, &mut scene_dst_layout);
            if let (Some(Bloom::Standard { strength, threshold, tint: [r, g, b] }), [q, e, bl]) = (self.bloom, &self.bloom_rts[..]) {
                // WE's standard bloom: threshold to 1/4, blur x to 1/8, blur y, then add onto the scene.
                gvk::barrier(d, cb, scene_img, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, 1);
                self.write_set(gpu, self.bloom_sets[0], 0, scene_view);
                let texel = [1.0 / full.width as f32, 1.0 / full.height as f32];
                d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, self.sdr_video_pipe());
                d.cmd_bind_vertex_buffers(cb, 0, &[self.quad_ndc.0], &[0]);
                for (i, (dst, mode)) in [(q, 4.0), (e, 8.0), (bl, 16.0)].into_iter().enumerate() {
                    begin_offscreen(d, cb, dst, vk::Extent2D { width: dst.width, height: dst.height }, vk::AttachmentLoadOp::CLEAR);
                    let color = if i == 0 { [r, g, b, 1.0] } else { [1.0; 4] };
                    let push = Push { mvp: Mat4::IDENTITY.to_cols_array(), uv: [texel[0], texel[1], threshold, strength], color, size: [1.0, 1.0], extra: [0.0, mode] };
                    d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, self.refract_layout, 0, &[self.bloom_sets[i]], &[]);
                    d.cmd_push_constants(cb, self.refract_layout, vk::ShaderStageFlags::VERTEX, 0, bytes(std::slice::from_ref(&push)));
                    d.cmd_draw(cb, 6, 1, 0, 0);
                    end_offscreen(d, cb, dst.image);
                }
                gvk::barrier(d, cb, scene_img, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);
                let att = [vk::RenderingAttachmentInfo::default().image_view(scene_view).image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL).load_op(vk::AttachmentLoadOp::LOAD).store_op(vk::AttachmentStoreOp::STORE)];
                let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: full };
                d.cmd_begin_rendering(cb, &vk::RenderingInfo::default().render_area(area).layer_count(1).color_attachments(&att));
                d.cmd_set_viewport(cb, 0, &[viewport(area)]);
                d.cmd_set_scissor(cb, 0, &[rect]);
                let push = Push { mvp: Mat4::IDENTITY.to_cols_array(), uv: [0.0; 4], color: [1.0; 4], size: [1.0, 1.0], extra: [0.0, 2.0] };
                d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, self.bloom_add);
                d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, self.refract_layout, 0, &[self.bloom_sets[3]], &[]);
                d.cmd_push_constants(cb, self.refract_layout, vk::ShaderStageFlags::VERTEX, 0, bytes(std::slice::from_ref(&push)));
                d.cmd_draw(cb, 6, 1, 0, 0);
                d.cmd_end_rendering(cb);
            }
            if let (Some(Bloom::Hdr(b)), Some(pipes)) = (self.bloom, &self.hdr) {
                gvk::barrier(d, cb, scene_img, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, 1);
                let ([threshold, knee], tint) = hdr_threshold(&b, self.bloom_rts.len());
                d.cmd_bind_vertex_buffers(cb, 0, &[self.quad_ndc.0], &[0]);
                for p in hdr_passes(self.bloom_rts.len()) {
                    let dst = &self.bloom_rts[p.dst];
                    let ext = vk::Extent2D { width: dst.width, height: dst.height };
                    begin_offscreen(d, cb, dst, ext, if p.mode < 2.0 { vk::AttachmentLoadOp::CLEAR } else { vk::AttachmentLoadOp::LOAD });
                    let texel = [p.scale / full.width as f32, p.scale / full.height as f32];
                    let push = Push { mvp: Mat4::IDENTITY.to_cols_array(), uv: [texel[0], texel[1], threshold, knee], color: [tint[0], tint[1], tint[2], 1.0], size: [1.0, 1.0], extra: [b.scatter, p.mode] };
                    d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, if p.mode < 2.0 { pipes.bloom } else { pipes.bloom_add });
                    d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, self.refract_layout, 0, &[self.bloom_sets[p.src]], &[]);
                    d.cmd_push_constants(cb, self.refract_layout, vk::ShaderStageFlags::VERTEX, 0, bytes(std::slice::from_ref(&push)));
                    d.cmd_draw(cb, 6, 1, 0, 0);
                    end_offscreen(d, cb, dst.image);
                }
                gvk::barrier(d, cb, scene_img, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);
            }
            if self.post() && scene_img != swap_image {
                gvk::barrier(d, cb, scene_img, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, 1);
                gvk::barrier(d, cb, swap_image, vk::ImageLayout::UNDEFINED, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);
                let att = [vk::RenderingAttachmentInfo::default()
                    .image_view(swap_view)
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .load_op(vk::AttachmentLoadOp::CLEAR)
                    .store_op(vk::AttachmentStoreOp::STORE)
                    .clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } })];
                let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: full };
                d.cmd_begin_rendering(cb, &vk::RenderingInfo::default().render_area(area).layer_count(1).color_attachments(&att));
                d.cmd_set_viewport(cb, 0, &[viewport(area)]);
                // the glow (or HDR linear fade) would reach past the picture
                d.cmd_set_scissor(cb, 0, &[if self.hdr.is_some() || self.swapchain_hdr { rect } else { area }]);
                let (grade, mode) = self.grade_push(if self.hdr.is_some() { 32 } else { 2 });
                let post_color = if self.swapchain_hdr { hdr_fade_push_color(self.fade_color, self.fade_alpha) } else { [1.0; 4] };
                let push = Push { mvp: Mat4::IDENTITY.to_cols_array(), uv: grade, color: post_color, size: self.hdr_params, extra: mode };
                d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, self.video_pipe);
                d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, self.refract_layout, 0, &[self.post_set], &[]);
                d.cmd_push_constants(cb, self.refract_layout, vk::ShaderStageFlags::VERTEX, 0, bytes(std::slice::from_ref(&push)));
                d.cmd_bind_vertex_buffers(cb, 0, &[self.quad_ndc.0], &[0]);
                d.cmd_draw(cb, 6, 1, 0, 0);
                self.draw_fade(d, cb, rect);
                d.cmd_end_rendering(cb);
                self.scene_fb_layout = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
                present(d, cb, swap_image, [vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, to], full, rect, strip);
            } else {
                if self.fade_set != vk::DescriptorSet::null() && self.fade_alpha > 0.0 {
                    let att = [vk::RenderingAttachmentInfo::default().image_view(scene_view).image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL).load_op(vk::AttachmentLoadOp::LOAD).store_op(vk::AttachmentStoreOp::STORE)];
                    let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: full };
                    d.cmd_begin_rendering(cb, &vk::RenderingInfo::default().render_area(area).layer_count(1).color_attachments(&att));
                    self.draw_fade(d, cb, rect);
                    d.cmd_end_rendering(cb);
                }
                if scene_img != swap_image {
                    gvk::barrier(d, cb, scene_img, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, 1);
                    gvk::barrier(d, cb, swap_image, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, 1);
                    let sub = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
                    let region = [vk::ImageCopy::default().src_subresource(sub).dst_subresource(sub).extent(vk::Extent3D { width: full.width, height: full.height, depth: 1 })];
                    d.cmd_copy_image(cb, scene_img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, swap_image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &region);
                    self.scene_fb_layout = vk::ImageLayout::TRANSFER_SRC_OPTIMAL;
                    present(d, cb, swap_image, [vk::ImageLayout::TRANSFER_DST_OPTIMAL, to], full, rect, strip);
                } else {
                    present(d, cb, swap_image, [vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, to], full, rect, strip);
                }
            }
        }
    }
}

/// Apply a scripted `ILightLayer` mutation (`LightPatch`) to a live `scene::Light` using its resolved world
/// visibility and transform (`wvis`, `wxf`), preserving orthographic point-light `near = 1.0`.
fn apply_light_patch(l: &mut Light, lp: &LightPatch, wvis: bool, wxf: Xform, ortho: bool) {
    let m = wxf.matrix();
    l.intensity = lp.intensity;
    l.color = if wvis { lp.color.map(|c| c * lp.intensity) } else { [0.0; 3] };
    l.radius = lp.radius;
    l.exponent = lp.exponent;
    l.cones = [lp.innercone, lp.outercone];
    l.origin = wxf.origin;
    l.axis = m.x_axis.truncate().into();
    l.up = m.y_axis.truncate().into();
    l.end = m.transform_point3(Vec3::from(lp.controlpoint)).into();
    if !ortho && l.kind == LightKind::Point {
        l.near = lp.lightsourcesize.clamp(0.05, 1e6);
    }
    l.cascades = lp.cascades;
}

/// Apply an `AnimPatch` (`rate`/`blend`/`visible`/`additive`/`play`/`pause`/`stop`) to a puppet/model `AnimLayer`.
fn apply_anim_patch(al: &mut mdl::AnimLayer, ap: &AnimPatch, scene_time: f32) {
    if let Some(r) = ap.rate {
        al.rate = r;
    }
    if let Some(b) = ap.blend {
        al.blend = b;
    }
    if let Some(v) = ap.visible {
        al.visible = v;
    }
    if let Some(a) = ap.additive {
        al.additive = a;
    }
    if ap.playing.is_some() || ap.reset {
        if !al.clock_active {
            al.elapsed = scene_time * al.rate;
            al.clock_active = true;
        }
        if ap.reset {
            al.elapsed = 0.0;
        }
        if let Some(playing) = ap.playing {
            al.paused = !playing;
        } else if ap.reset {
            al.paused = true;
        }
    }
}

fn video_reopen_allowed(source: &str) -> bool {
    !source.is_empty()
}

/// Collect cursor-hit layer IDs top-to-bottom, stopping propagation behind any visible hit layer with `disablepropagation`.
fn filter_cursor_hits(
    draw_ids: &[i64],
    disable_prop: &HashSet<i64>,
    mut takes: impl FnMut(i64) -> bool,
    mut hits_box: impl FnMut(i64) -> bool,
    mut is_visible: impl FnMut(i64) -> bool,
) -> Vec<i64> {
    let mut hits = Vec::new();
    for &id in draw_ids.iter().rev() {
        let want = takes(id);
        let stop = disable_prop.contains(&id);
        if !want && !stop {
            continue;
        }
        if !hits_box(id) {
            continue;
        }
        if want && !hits.contains(&id) {
            hits.push(id);
        }
        if stop && is_visible(id) {
            break;
        }
    }
    hits
}

/// Push constants for the SDR translucent fullscreen camera-fade overlay (`video.frag` mode 2 with `dummy` white texture).
fn fade_overlay_push(fade_color: [f32; 3], fade_alpha: f32) -> Option<Push> {
    if !fade_alpha.is_finite() || fade_alpha <= 0.0 {
        return None;
    }
    Some(Push {
        mvp: Mat4::IDENTITY.to_cols_array(),
        uv: [0.0; 4],
        color: [fade_color[0], fade_color[1], fade_color[2], fade_alpha.clamp(0.0, 1.0)],
        size: [1.0, 1.0],
        extra: [0.0, 2.0],
    })
}

unsafe fn begin_offscreen(d: &ash::Device, cb: vk::CommandBuffer, tgt: &Texture, ext: vk::Extent2D, load: vk::AttachmentLoadOp) {
    let from = if load == vk::AttachmentLoadOp::LOAD { vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL } else { vk::ImageLayout::UNDEFINED };
    gvk::barrier(d, cb, tgt.image, from, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);
    let att = [vk::RenderingAttachmentInfo::default()
        .image_view(tgt.rt_view)
        .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .load_op(load)
        .store_op(vk::AttachmentStoreOp::STORE)
        .clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 0.0] } })];
    let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: ext };
    unsafe {
        d.cmd_begin_rendering(cb, &vk::RenderingInfo::default().render_area(area).layer_count(1).color_attachments(&att));
        d.cmd_set_viewport(cb, 0, &[vk::Viewport { x: 0.0, y: 0.0, width: ext.width as f32, height: ext.height as f32, min_depth: 0.0, max_depth: 1.0 }]);
        d.cmd_set_scissor(cb, 0, &[area]);
    }
}

unsafe fn gen_mips(d: &ash::Device, cb: vk::CommandBuffer, t: &Texture) {
    let level = |l: u32, from, to| {
        let b = [vk::ImageMemoryBarrier2::default()
            .image(t.image)
            .old_layout(from)
            .new_layout(to)
            .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
            .dst_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
            .src_access_mask(vk::AccessFlags2::MEMORY_WRITE)
            .dst_access_mask(vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE)
            .subresource_range(gvk::color_range(1).base_mip_level(l))];
        unsafe { d.cmd_pipeline_barrier2(cb, &vk::DependencyInfo::default().image_memory_barriers(&b)) };
    };
    let size = |l: u32| vk::Offset3D { x: (t.width >> l).max(1) as i32, y: (t.height >> l).max(1) as i32, z: 1 };
    let sub = |l| vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).mip_level(l).layer_count(1);
    for l in 1..t.levels {
        level(l - 1, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        level(l, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        let blit = [vk::ImageBlit::default().src_subresource(sub(l - 1)).src_offsets([vk::Offset3D::default(), size(l - 1)]).dst_subresource(sub(l)).dst_offsets([vk::Offset3D::default(), size(l)])];
        unsafe { d.cmd_blit_image(cb, t.image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, t.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &blit, vk::Filter::LINEAR) };
        level(l - 1, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        level(l, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
    }
}

/// Copies `rect` from `scene_img` (`COLOR_ATTACHMENT_OPTIMAL`) into mip 0 of `dst` and generates
/// its full mip chain via linear `vkCmdBlitImage` (mandatory on both `B8G8R8A8_UNORM` and
/// `R16G16B16A16_SFLOAT`), leaving `scene_img` in `COLOR_ATTACHMENT_OPTIMAL` and every mip of `dst`
/// in `SHADER_READ_ONLY_OPTIMAL`. `old_layout` is `UNDEFINED` on the first capture and
/// `SHADER_READ_ONLY_OPTIMAL` on repeated captures for proper WAR synchronization.
unsafe fn snapshot_mipmapped_fb(
    d: &ash::Device,
    cb: vk::CommandBuffer,
    scene_img: vk::Image,
    dst: &Texture,
    rect: vk::Rect2D,
    old_layout: vk::ImageLayout,
) {
    let level = |l: u32, from, to| {
        let b = [vk::ImageMemoryBarrier2::default()
            .image(dst.image)
            .old_layout(from)
            .new_layout(to)
            .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
            .dst_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
            .src_access_mask(vk::AccessFlags2::MEMORY_WRITE | vk::AccessFlags2::SHADER_READ)
            .dst_access_mask(vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE)
            .subresource_range(gvk::color_range(1).base_mip_level(l))];
        unsafe { d.cmd_pipeline_barrier2(cb, &vk::DependencyInfo::default().image_memory_barriers(&b)) };
    };
    let sub = |l| vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).mip_level(l).layer_count(1);
    let size = |l: u32| vk::Offset3D { x: (dst.width >> l).max(1) as i32, y: (dst.height >> l).max(1) as i32, z: 1 };

    gvk::barrier(d, cb, scene_img, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, 1);
    level(0, old_layout, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
    let region = [vk::ImageCopy::default()
        .src_subresource(sub(0))
        .dst_subresource(sub(0))
        .src_offset(vk::Offset3D { x: rect.offset.x, y: rect.offset.y, z: 0 })
        .extent(vk::Extent3D {
            width: rect.extent.width.min(dst.width).max(1),
            height: rect.extent.height.min(dst.height).max(1),
            depth: 1,
        })];
    unsafe { d.cmd_copy_image(cb, scene_img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, dst.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &region) };
    gvk::barrier(d, cb, scene_img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);

    for l in 1..dst.levels {
        level(l - 1, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        level(l, old_layout, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        let blit = [vk::ImageBlit::default()
            .src_subresource(sub(l - 1))
            .src_offsets([vk::Offset3D::default(), size(l - 1)])
            .dst_subresource(sub(l))
            .dst_offsets([vk::Offset3D::default(), size(l)])];
        unsafe { d.cmd_blit_image(cb, dst.image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, dst.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &blit, vk::Filter::LINEAR) };
        level(l - 1, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
    }
    level(dst.levels.saturating_sub(1), vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
}

/// Blits `rect` from `scene_img` (`COLOR_ATTACHMENT_OPTIMAL`) vertically mirrored into `dst`
/// (`_rt_Reflection` for legacy `generic2.frag`), leaving `scene_img` in `COLOR_ATTACHMENT_OPTIMAL`
/// and `dst` in `SHADER_READ_ONLY_OPTIMAL`.
unsafe fn snapshot_reflection_fb(
    d: &ash::Device,
    cb: vk::CommandBuffer,
    scene_img: vk::Image,
    dst: &Texture,
    rect: vk::Rect2D,
    old_layout: vk::ImageLayout,
) {
    let sub = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
    let (src_offsets, dst_offsets) = reflection_blit_offsets(rect, dst.width, dst.height);
    gvk::barrier(d, cb, scene_img, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, 1);
    gvk::barrier(d, cb, dst.image, old_layout, vk::ImageLayout::TRANSFER_DST_OPTIMAL, 1);
    let blit = [vk::ImageBlit::default()
        .src_subresource(sub)
        .src_offsets(src_offsets)
        .dst_subresource(sub)
        .dst_offsets(dst_offsets)];
    unsafe { d.cmd_blit_image(cb, scene_img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, dst.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &blit, vk::Filter::LINEAR) };
    gvk::barrier(d, cb, dst.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, 1);
    gvk::barrier(d, cb, scene_img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);
}

unsafe fn end_offscreen(d: &ash::Device, cb: vk::CommandBuffer, img: vk::Image) {
    unsafe { d.cmd_end_rendering(cb) };
    gvk::barrier(d, cb, img, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, 1);
}

#[allow(clippy::too_many_arguments)]
unsafe fn update_pass_desc_set(
    d: &ash::Device,
    p: &ShaderPass,
    anim_frame: Option<([f32; 4], f32, u32)>,
    texs: &[GpuTex],
    samplers: &[vk::Sampler; 4],
    dummy_view: vk::ImageView,
    full_fb: Option<&Texture>,
    mipmapped_fb: Option<&Texture>,
    reflection_fb: Option<&Texture>,
    full_depth_fb: Option<&Texture>,
    ssao_fb: Option<&Texture>,
    shadow: Option<&Shadows>,
    pp_targets: &HashMap<(u32, u32), [Texture; 2]>,
    named_targets: &HashMap<(String, u32, u32, vk::Format), Texture>,
    res_dim: impl Fn(u32, u32) -> (u32, u32),
) {
    let mut writes = [vk::DescriptorImageInfo::default(); FX_SLOTS];
    for s in 0..FX_SLOTS {
        let (view, sampler) = match &p.slots[s] {
            Some(TexRef::Asset(ti)) => {
                let t = &texs[*ti];
                let img_i = if s == 0 { anim_frame.map_or(0, |fr| (fr.2 as usize).min(t.images.len() - 1)) } else { 0 };
                (t.images[img_i].view, samplers[t.sampler])
            }
            Some(TexRef::FullFb) => (full_fb.map_or(dummy_view, |t| t.view), samplers[2]),
            Some(TexRef::MipMappedFb) => (mipmapped_fb.map_or(dummy_view, |t| t.view), samplers[2]),
            Some(TexRef::Reflection) => (reflection_fb.map_or(dummy_view, |t| t.view), samplers[2]),
            Some(TexRef::FullDepth) => (full_depth_fb.map_or(dummy_view, |t| t.view), samplers[3]),
            Some(TexRef::Ssao) => (ssao_fb.map_or(dummy_view, |t| t.view), samplers[3]),
            Some(TexRef::ShadowAtlas) => shadow.map_or((dummy_view, samplers[2]), |s| (s.atlas.view, s.sampler)),
            // unfiltered: a depth between two surfaces is neither
            Some(TexRef::ShadowAtlasRaw) => (shadow.map_or(dummy_view, |s| s.atlas.view), samplers[3]),
            Some(TexRef::Scratch(w, h, idx)) => {
                let (rw, rh) = res_dim(*w, *h);
                let t = &pp_targets[&(rw, rh)][*idx];
                (if p.dst == PassDst::Scene { t.view } else { t.rt_view }, samplers[2])
            }
            Some(TexRef::Named(n, w, h, f)) => {
                let (rw, rh) = res_dim(*w, *h);
                (named_targets[&(n.clone(), rw, rh, *f)].view, samplers[2])
            }
            None => (dummy_view, samplers[2]),
        };
        writes[s] = vk::DescriptorImageInfo::default().sampler(sampler).image_view(view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
    }
    let wd: Vec<_> = (0..FX_SLOTS)
        .map(|s| {
            vk::WriteDescriptorSet::default()
                .dst_set(p.desc_set)
                .dst_binding(s as u32)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(std::slice::from_ref(&writes[s]))
        })
        .collect();
    unsafe { d.update_descriptor_sets(&wd, &[]) };
}

#[allow(clippy::too_many_arguments)]
unsafe fn run_fullscreen_util_pass(
    d: &ash::Device,
    cb: vk::CommandBuffer,
    fx_layout: vk::PipelineLayout,
    ubo_set: vk::DescriptorSet,
    ubo_ptr: *mut u8,
    sampler: vk::Sampler,
    target_gen: u64,
    pass: &mut FullscreenUtilPass,
    dst: &Texture,
    src_views: [vk::ImageView; 2],
    vb: vk::Buffer,
    u: &UtilUniforms,
) {
    if pass.bound_gen != target_gen || pass.bound_views != src_views {
        let infos = [0, 1].map(|i| {
            vk::DescriptorImageInfo::default()
                .sampler(sampler)
                .image_view(src_views[i])
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
        });
        let writes = [0, 1].map(|i| {
            vk::WriteDescriptorSet::default()
                .dst_set(pass.desc_set)
                .dst_binding(i as u32)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(std::slice::from_ref(&infos[i]))
        });
        unsafe { d.update_descriptor_sets(&writes, &[]) };
        pass.bound_views = src_views;
        pass.bound_gen = target_gen;
    }
    if !ubo_ptr.is_null() && pass.ubo_size > 0 {
        let dst_slice = unsafe { std::slice::from_raw_parts_mut(ubo_ptr.add(pass.ubo_off), pass.ubo_size) };
        let wr = |buf: &mut [u8], f: &Option<UboField>, vals: &[f32]| {
            if let Some(fld) = f {
                write_field_slice(buf, fld, vals);
            }
        };
        wr(dst_slice, &pass.f_tex0_res, &u.tex0_res);
        if let Some(v) = &u.render_var0 {
            wr(dst_slice, &pass.f_render_var0, v);
        }
        if let Some(v) = &u.render_var1 {
            wr(dst_slice, &pass.f_render_var1, v);
        }
        if let Some(v) = u.radius {
            wr(dst_slice, &pass.f_radius, &[v]);
        }
        if let Some(v) = &u.depth_lin {
            wr(dst_slice, &pass.f_depth_lin, v);
        }
        if let Some(v) = &u.depth_lin_persp {
            wr(dst_slice, &pass.f_depth_lin_persp, v);
        }
        if let Some(v) = &u.view_right {
            wr(dst_slice, &pass.f_view_right, v);
        }
        if let Some(v) = &u.view_up {
            wr(dst_slice, &pass.f_view_up, v);
        }
        if let Some(v) = &u.view_forward {
            wr(dst_slice, &pass.f_view_forward, v);
        }
    }
    let ext = vk::Extent2D { width: dst.width, height: dst.height };
    unsafe {
        begin_offscreen(d, cb, dst, ext, vk::AttachmentLoadOp::CLEAR);
        d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pass.pipeline);
        d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, fx_layout, 0, &[pass.desc_set, ubo_set], &[pass.ubo_off as u32]);
        d.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
        d.cmd_draw(cb, 6, 1, 0, 0);
        end_offscreen(d, cb, dst.image);
    }
}

fn write_field_slice(buf: &mut [u8], f: &UboField, vals: &[f32]) {
    if f.offset + f.size > buf.len() {
        return;
    }
    let tmp = CompiledShader {
        vert_spv: vec![],
        frag_spv: vec![],
        ubo_fields: std::slice::from_ref(f).to_vec(),
        ubo_size: buf.len(),
        params: vec![],
        default_textures: vec![],
        attrs: vec![],
        world_normal_varying: None,
        tex_coord_varying: None,
        frag_writes_depth: false,
        frag_discards: false,
    };
    tmp.write_f32(buf, &f.name, vals);
}

/// `effectpassthrough` blend mode combo and hardware blend state matching wallpaper64.exe
/// (`0x1401ebc96..0x1401ebcab`, `0x1401ea096..0x1401ea0b6`): additive (31) clears `BLENDMODE`
/// and uses hardware additive blending.
fn passthrough_blend(color_blend: i32, base_blend: Blend) -> (i32, Blend) {
    if color_blend == 31 { (0, Blend::Additive) } else { (color_blend, base_blend) }
}

/// Pass 0 blend mode when rendering a multi-pass layer into a cleared `(0,0,0,0)` target.
/// Hardware-additive `effectpassthrough` (`colorBlendMode == 31`) keeps the base pass blend
/// (verified against WE 2.9.23 on `3437487219`: `Rim glow` matches `rgb * a^2` and `Planet sky`
/// blend 32 stays unpremultiplied `Opaque`).
fn pass0_blend(color_blend: i32, passthrough_final: bool, base_blend: Blend) -> Blend {
    if passthrough_final && color_blend == 31 { base_blend } else { Blend::Opaque }
}

/// `g_Color` and `g_Color4` of a layer. In WE, layer `brightness` applies only in HDR scenes at Ultra;
/// there it is baked into `g_Color` and `g_Color4` so it reaches every shader while `g_Brightness` stays the material's own.
fn layer_color(color: [f32; 3], overbright: f32, brightness: f32, alpha: f32, hdr: bool) -> ([f32; 3], [f32; 4]) {
    let c = color.map(|v| v * overbright);
    let [r, g, b] = c.map(|v| v * layer_brightness(brightness, hdr));
    (if hdr { [r, g, b] } else { c }, [r, g, b, alpha])
}

/// Inverse-transpose of the model's upper-left 3x3 scaled by its largest column length so
/// uniformly scaled models keep unit normals in shaders that omit `normalize(worldNormal)`
/// (such as `chroma4.vert`'s `ApplyAmbientLighting`) while non-uniform scales stay perpendicular.
fn normal_matrix(world: Mat4) -> Mat3 {
    let m3 = Mat3::from_mat4(world);
    let det = m3.determinant();
    if det == 0.0 || !det.is_finite() {
        return Mat3::IDENTITY;
    }
    let m = m3.inverse().transpose();
    let max_len = m.x_axis.length().max(m.y_axis.length()).max(m.z_axis.length());
    if max_len.is_finite() && max_len > 0.0 && m.x_axis.is_finite() && m.y_axis.is_finite() && m.z_axis.is_finite() {
        m / max_len
    } else {
        Mat3::IDENTITY
    }
}

fn layer_brightness(brightness: f32, hdr: bool) -> f32 {
    if hdr { brightness } else { 1.0 }
}

/// Layer alpha, color and brightness reach a pass's uniform unless an effect binds it to its own constant
/// (the opacity effect's `g_UserAlpha` is its `alpha`), or the pass is `effectpassthrough`, which wallpaper64.exe
/// (`0x1401ea030..0x1401ea063`) draws with unit `g_Color4` so the layer tint and alpha are not squared.
fn layer_writes(fx_id: Option<(usize, usize)>, passthrough_final: bool, fx_fields: &[(String, UboField)], f: &UboField) -> bool {
    !passthrough_final && (fx_id.is_none() || !fx_fields.iter().any(|(_, x)| x.name == f.name))
}

fn write_static_uniforms(
    sh: &CompiledShader,
    buf: &mut [u8],
    sc: &Scene,
    lights: &[Light],
    maps: &ShadowMaps,
    img: &scene::Image,
    passthrough_final: bool,
    mat_c: &[(String, Value)],
    ov_c: &[(String, Value)],
) {
    let hdr = matches!(sc.bloom, Some(Bloom::Hdr(_)));
    let (c, c4, brightness, alpha) = if passthrough_final {
        ([1.0, 1.0, 1.0], [1.0, 1.0, 1.0, 1.0], 1.0, 1.0)
    } else {
        let ob = img.material.overbright;
        let (c, c4) = layer_color(img.color, ob, img.brightness, img.alpha, hdr);
        (c, c4, img.brightness, img.alpha)
    };
    sh.write_f32(buf, "g_Brightness", &[layer_brightness(brightness, hdr)]);
    sh.write_f32(buf, "g_UserAlpha", &[alpha]);
    sh.write_f32(buf, "g_Alpha", &[alpha]);
    sh.write_f32(buf, "g_Color", &c);
    sh.write_f32(buf, "g_Color4", &c4);
    sh.write_f32(buf, "g_CompositeColor", &[1.0, 1.0, 1.0]);
    sh.write_f32(buf, "g_LightAmbientColor", &sc.ambient);
    sh.write_f32(buf, "g_LightSkylightColor", &sc.skylight);
    for (name, vals) in shader::light_uniforms(lights, maps) {
        sh.write_f32(buf, name, &vals);
    }
    let tiles = shader::shadow_tiles(lights);
    if tiles > 0 {
        let [w, h] = maps.atlas_size(tiles).map(|v| v as f32);
        let texel = [1.0 / w, 1.0 / h, w, h];
        sh.write_f32(buf, "g_Texture6Texel", &texel);
        sh.write_f32(buf, "g_TextureShadowAtlasTexel", &texel);
    }
    sh.write_f32(buf, "g_EyePosition", &[0.0, 0.0, 1000.0]);
    sh.write_f32(buf, "g_TextureReductionScale", &[1.0]);
    let ident3 = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    let ident4 = Mat4::IDENTITY.to_cols_array();
    sh.write_f32(buf, "g_NormalModelMatrix", &ident3);
    sh.write_f32(buf, "g_ModelMatrix", &ident4);
    sh.write_f32(buf, "g_AltModelMatrix", &ident4);
    sh.write_f32(buf, "g_AltNormalModelMatrix", &ident3);
    sh.write_f32(buf, "g_AltViewProjectionMatrix", &ident4);
    sh.write_f32(buf, "g_EffectModelMatrix", &ident4);
    sh.write_f32(buf, "g_EffectTextureProjectionMatrix", &ident4);
    sh.write_f32(buf, "g_EffectTextureProjectionMatrixInverse", &ident4);

    for p in &sh.params {
        if !p.default.is_empty() {
            sh.write_f32(buf, &p.glsl_name, &p.default);
        }
    }
    let apply_consts = |pairs: &[(String, Value)], buf: &mut [u8]| {
        for (k, v) in pairs {
            let kt = k.trim();
            if let Some(p) = sh.params.iter().find(|p| p.material_key.trim() == kt)
                .or_else(|| sh.params.iter().find(|p| p.material_key.trim().eq_ignore_ascii_case(kt)))
            {
                let vals = shader::parse_vec(v);
                if !vals.is_empty() {
                    sh.write_f32(buf, &p.glsl_name, &vals);
                }
            }
        }
    };
    apply_consts(mat_c, buf);
    apply_consts(ov_c, buf);
}

#[allow(clippy::too_many_arguments)]
fn write_particle_static_uniforms(
    sh: &CompiledShader,
    buf: &mut [u8],
    ambient: [f32; 3],
    skylight: [f32; 3],
    lights: &[Light],
    maps: &ShadowMaps,
    mat_c: &[(String, Value)],
    tex0_uv: [f32; 4],
    slots: &[Option<TexRef>; FX_SLOTS],
) {
    sh.write_f32(buf, "g_LightAmbientColor", &ambient);
    sh.write_f32(buf, "g_LightSkylightColor", &skylight);
    for (name, vals) in shader::light_uniforms(lights, maps) {
        sh.write_f32(buf, name, &vals);
    }
    let tiles = shader::shadow_tiles(lights);
    if tiles > 0 {
        let [w, h] = maps.atlas_size(tiles).map(|v| v as f32);
        let texel = [1.0 / w, 1.0 / h, w, h];
        for (si, tr) in slots.iter().enumerate() {
            if matches!(tr, Some(TexRef::ShadowAtlas)) {
                sh.write_f32(buf, &format!("g_Texture{si}Texel"), &texel);
            }
        }
        sh.write_f32(buf, "g_TextureShadowAtlasTexel", &texel);
    }
    let ident3 = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    let ident4 = Mat4::IDENTITY.to_cols_array();
    sh.write_f32(buf, "g_Brightness", &[1.0]);
    sh.write_f32(buf, "g_UserAlpha", &[1.0]);
    sh.write_f32(buf, "g_Alpha", &[1.0]);
    sh.write_f32(buf, "g_Color", &[1.0, 1.0, 1.0]);
    sh.write_f32(buf, "g_Color4", &[1.0, 1.0, 1.0, 1.0]);
    sh.write_f32(buf, "g_CompositeColor", &[1.0, 1.0, 1.0]);
    sh.write_f32(buf, "g_TextureReductionScale", &[1.0]);
    sh.write_f32(buf, "g_NormalModelMatrix", &ident3);
    sh.write_f32(buf, "g_ModelMatrix", &ident4);
    sh.write_f32(buf, "g_ModelViewProjectionMatrix", &ident4);
    sh.write_f32(buf, "g_EyePosition", &[0.0, 0.0, 1000.0]);
    sh.write_f32(buf, "g_OrientationRight", &[1.0, 0.0, 0.0]);
    sh.write_f32(buf, "g_OrientationUp", &[0.0, 1.0, 0.0]);
    sh.write_f32(buf, "g_ViewRight", &[1.0, 0.0, 0.0]);
    sh.write_f32(buf, "g_ViewUp", &[0.0, 1.0, 0.0]);
    sh.write_f32(buf, "g_Texture0UvRect", &tex0_uv);
    sh.write_f32(buf, "g_ParticleColorScale", &[1.0, 1.0, 1.0, 1.0]);
    for p in &sh.params {
        if !p.default.is_empty() {
            sh.write_f32(buf, &p.glsl_name, &p.default);
        }
    }
    for (k, v) in mat_c {
        let kt = k.trim();
        if let Some(p) = sh.params.iter().find(|p| p.material_key.trim() == kt)
            .or_else(|| sh.params.iter().find(|p| p.material_key.trim().eq_ignore_ascii_case(kt)))
        {
            let vals = shader::parse_vec(v);
            if !vals.is_empty() && vals.iter().all(|x| x.is_finite()) {
                sh.write_f32(buf, &p.glsl_name, &vals);
            }
        }
    }
}

fn count_particle_nodes(children: &[ParticleChild]) -> usize {
    children.iter().map(|c| 1 + count_particle_nodes(&c.children)).sum()
}

/// A scene's lights at a Shadows setting: switched off, none has a shadow map. The order `limit_shadows` gave them holds.
fn shadow_lights(lights: &[Light], quality: ShadowQuality) -> Vec<Light> {
    let mut lights = lights.to_vec();
    if quality == ShadowQuality::Off {
        lights.iter_mut().for_each(|l| l.shadow = false);
    }
    lights
}

fn add_light_combos(lights: &[Light], maps: &ShadowMaps, combos: &mut BTreeMap<String, i32>) {
    // the setting decides, never a material
    combos.remove("SHADOW_PCSS_ENABLED");
    for (kind, key) in [(LightKind::Point, "LIGHTS_POINT"), (LightKind::Spot, "LIGHTS_SPOT"), (LightKind::Tube, "LIGHTS_TUBE"), (LightKind::Directional, "LIGHTS_DIRECTIONAL")] {
        let n = lights.iter().filter(|l| l.kind == kind).count();
        if n > 0 {
            combos.insert(key.into(), n as i32);
        }
    }
    let count = |kind, shadow, cookie| lights.iter().filter(|l| l.kind == kind && l.shadow == shadow && l.cookie.is_some() == cookie).count();
    for (kind, cookie, key) in [
        (LightKind::Point, false, "LIGHTS_POINT_SHADOW"),
        (LightKind::Spot, false, "LIGHTS_SPOT_SHADOW"),
        (LightKind::Directional, false, "LIGHTS_DIRECTIONAL_SHADOW"),
        (LightKind::Spot, true, "LIGHTS_SPOT_SHADOW_COOKIE"),
    ] {
        let n = count(kind, true, cookie);
        if n > 0 {
            // every lit material receives, as in WE
            combos.extend([(key.into(), n as i32), ("LIGHTS_SHADOW_MAPPING".into(), 1), ("LIGHTS_SHADOW_MAPPING_QUALITY".into(), maps.quality as i32)]);
            if maps.soft() {
                combos.insert("SHADOW_PCSS_ENABLED".into(), 1);
            }
        }
    }
    let n = count(LightKind::Spot, false, true);
    if n > 0 {
        combos.insert("LIGHTS_SPOT_COOKIE".into(), n as i32);
    }
    if light_cookie(lights).is_some() {
        combos.insert("LIGHTS_COOKIE".into(), 1);
    }
}

fn particle_is_lit(mat: &Material) -> bool {
    mat.combos.iter().any(|(k, v)| k.eq_ignore_ascii_case("LIGHTING") && *v != 0)
}

/// Wallpaper Engine overrides `genericparticle` to `genericropeparticle` for rope/ropetrail renderers
/// (`wallpaper64.exe` `0x1401d0419..0x1401d0430`, `0x1401d236d..0x1401d2391`).
fn particle_shader_name(mat_shader: &str, renderer: particles::Renderer) -> &str {
    let is_rope = matches!(renderer, particles::Renderer::Rope { .. } | particles::Renderer::RopeTrail { .. });
    let base = mat_shader.trim().trim_start_matches("shaders/");
    if base.is_empty() || base.eq_ignore_ascii_case("genericparticle") {
        if is_rope { "genericropeparticle" } else { "genericparticle" }
    } else {
        base
    }
}

fn particle_lit_combos(mat: &Material, lights: &[Light], maps: &ShadowMaps, hdr: bool) -> Vec<(String, i32)> {
    let mut combos: BTreeMap<String, i32> = BTreeMap::new();
    for (ck, cv) in &mat.combos {
        let key = ck.to_ascii_uppercase();
        if key.starts_with("LIGHTS_")
            || matches!(
                key.as_str(),
                "GS_ENABLED" | "SPRITESHEET" | "SPRITESHEETBLEND" | "SOFTBLENDING" | "DEPTHOFFSET" | "HDR" | "SCENE_ORTHO"
            )
        {
            continue;
        }
        combos.insert(key, *cv);
    }
    combos.insert("LIGHTING".into(), 1);
    add_light_combos(lights, maps, &mut combos);
    if hdr {
        combos.insert("HDR".into(), 1);
    }
    combos.into_iter().collect()
}

#[allow(clippy::too_many_arguments)]
fn particle_lighting_view(
    ortho: bool,
    scene: [f32; 2],
    out: [f32; 2],
    place_n: Mat4,
    vp: Mat4,
    par: Mat4,
    persp: &PerspView,
    ortho_eye: Vec3,
    fov: f32,
    persp_shake: [f32; 3],
    flags: u32,
    x: Xform,
    use_depth: bool,
    is_sprite: bool,
) -> ParticleView {
    let model = x.matrix();
    if !ortho {
        let (orient_right, orient_up, face_model) = if is_sprite {
            let m3 = glam::Mat3::from_mat4(model);
            let inv = if m3.determinant().abs() > 1e-8 { m3.inverse() } else { glam::Mat3::IDENTITY };
            ((inv * persp.right).normalize_or(Vec3::X), (inv * persp.up).normalize_or(Vec3::Y), Mat4::IDENTITY)
        } else {
            (Vec3::X, Vec3::Y, model)
        };
        ParticleView {
            mvp: persp.vp * par * model,
            model,
            face_vp: persp.face,
            face_model,
            eye: persp.eye,
            orient_right,
            orient_up,
            view_right: persp.right,
            view_up: persp.up,
        }
    } else if flags & 4 != 0 {
        let mvp = place_n * persp_mvp_shaken(scene, out, fov, persp_shake, x);
        ParticleView {
            mvp,
            model,
            face_vp: mvp,
            face_model: Mat4::IDENTITY,
            eye: Vec3::new(scene[0] * 0.5 + persp_shake[0], scene[1] * 0.5 + persp_shake[1], 1000.0 + persp_shake[2]),
            orient_right: Vec3::X,
            orient_up: Vec3::Y,
            view_right: Vec3::X,
            view_up: Vec3::Y,
        }
    } else {
        let (mvp, lit_model) = if use_depth {
            (ortho_depth() * vp * model, model)
        } else {
            let flat_model = Mat4::from_translation(Vec3::from(x.origin)) * Mat4::from_rotation_z(x.angle) * Mat4::from_scale(Vec3::from(x.scale));
            (flat_view(vp) * Mat4::from_scale(Vec3::new(1.0, 1.0, 0.0)) * flat_model, flat_model)
        };
        ParticleView {
            mvp,
            model: lit_model,
            face_vp: if is_tipped(&vp) { persp.face } else { vp },
            face_model: lit_model,
            eye: ortho_eye,
            orient_right: Vec3::X,
            orient_up: Vec3::Y,
            view_right: Vec3::X,
            view_up: Vec3::Y,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn particle_mvp(scene: [f32; 2], out: [f32; 2], n: Mat4, view_proj: Mat4, fov: f32, flags: u32, x: Xform, persp_shake: [f32; 3]) -> Mat4 {
    if flags & 4 != 0 {
        n * persp_mvp_shaken(scene, out, fov, persp_shake, x)
    } else {
        let model = Mat4::from_translation(Vec3::from(x.origin)) * Mat4::from_rotation_z(x.angle) * Mat4::from_scale(Vec3::from(x.scale));
        flat_view(view_proj) * Mat4::from_scale(Vec3::new(1.0, 1.0, 0.0)) * model
    }
}

/// Scene space (pixels, y up, origin bottom-left) to clip space.
fn cover_scale(scene: [f32; 2], out: [f32; 2]) -> f32 {
    (out[0] / scene[0]).max(out[1] / scene[1])
}

pub fn cover(scene: [f32; 2], out: [f32; 2]) -> Mat4 {
    let s = cover_scale(scene, out);
    let (vw, vh) = (out[0] / s, out[1] / s);
    let (cx, cy) = (scene[0] / 2.0, scene[1] / 2.0);
    Mat4::from_scale(Vec3::new(2.0 / vw, -2.0 / vh, 1.0)) * Mat4::from_translation(Vec3::new(-cx, -cy, 0.0))
}

/// WE's orthographic camera sees z from -2000 to 2000 (wallpaper64.exe 2.8.42 0x140183df9) and gives shaders an eye at
/// the near end (0x140189df0).
const ORTHO_Z: f32 = 2000.0;

/// Maps `cover`'s untouched z to clip depth, 0 at the eye, for models: other 2D layers are flat and have no depth test.
fn ortho_depth() -> Mat4 {
    Mat4::from_translation(Vec3::new(0.0, 0.0, 0.5)) * Mat4::from_scale(Vec3::new(1.0, 1.0, -0.5 / ORTHO_Z))
}

/// What `g_EyePosition` holds for models drawn through the orthographic camera.
fn ortho_eye(scene: [f32; 2], shake: [f32; 2]) -> Vec3 {
    Vec3::new(scene[0] * 0.5 + shake[0], scene[1] * 0.5 + shake[1], ORTHO_Z)
}

/// Perspective projection (`flags & 4`) matching CParticle's `eye = (0,0,1000)` camera.
#[cfg(test)]
pub fn persp_mvp(scene: [f32; 2], out: [f32; 2], fov_deg: f32, x: Xform) -> Mat4 {
    persp_mvp_shaken(scene, out, fov_deg, [0.0; 3], x)
}

/// Like `persp_mvp`, shifting the eye (and target) by WE's 3D camera shake offset `(dx, dy, dz)`.
pub fn persp_mvp_shaken(scene: [f32; 2], out: [f32; 2], fov_deg: f32, shake: [f32; 3], x: Xform) -> Mat4 {
    let s = cover_scale(scene, out);
    let (vw, vh) = (out[0] / s, out[1] / s);
    let clip = Mat4::from_scale(Vec3::new(scene[0] / vw, -scene[1] / vh, 1.0));
    let (g, aspect, n, f) = (1.0 / (fov_deg.to_radians() * 0.5).tan(), scene[0] / scene[1], 0.01f32, 10000.0f32);
    let proj = Mat4::from_cols(
        Vec4::new(g / aspect, 0.0, 0.0, 0.0),
        Vec4::new(0.0, g, 0.0, 0.0),
        Vec4::new(0.0, 0.0, f / (n - f), -1.0),
        Vec4::new(0.0, 0.0, (n * f) / (n - f), 0.0),
    );
    let view = Mat4::from_translation(Vec3::new(0.0, 0.0, -1000.0) - Vec3::from(shake));
    let centered = Mat4::from_translation(Vec3::new(-scene[0] * 0.5, -scene[1] * 0.5, 0.0)) * x.matrix();
    clip * proj * view * centered
}

/// Wallpaper Engine's camera for `perspective` objects in a 2D scene (wallpaper64.exe 0x1401e5b60):
/// the eye looks down -z from where the fov exactly fills the visible region, so z = 0 matches the 2D camera,
/// zoom and shake included.
#[cfg(test)]
pub fn model_view_proj(scene: [f32; 2], out: [f32; 2], fov_deg: f32, zoom: f32, shake: [f32; 2]) -> (Mat4, Vec3) {
    model_view_proj_3d(scene, out, fov_deg, zoom, [shake[0], shake[1], 0.0])
}

/// Like `model_view_proj`, shifting the eye (and target) by WE's 3D camera shake offset `(dx, dy, dz)`.
pub fn model_view_proj_3d(scene: [f32; 2], out: [f32; 2], fov_deg: f32, zoom: f32, shake: [f32; 3]) -> (Mat4, Vec3) {
    let (_, vp, eye) = model_view_proj_3d_parts(scene, out, fov_deg, zoom, shake);
    (vp, eye)
}

fn model_view_proj_3d_parts(scene: [f32; 2], out: [f32; 2], fov_deg: f32, zoom: f32, shake: [f32; 3]) -> (Mat4, Mat4, Vec3) {
    let s = cover_scale(scene, out);
    let (vw, vh) = (out[0] / s, out[1] / s);
    let fov = fov_deg.clamp(0.1, 179.9).to_radians();
    let eye = Vec3::new(scene[0] * 0.5 + shake[0], scene[1] * 0.5 + shake[1], vh / zoom * 0.5 / (fov * 0.5).tan() + shake[2]);
    let (g, n, f) = (1.0 / (fov * 0.5).tan(), 5.0, 15000f32.max(eye.z + 1000.0));
    let proj = Mat4::from_cols(
        Vec4::new(g * vh / vw, 0.0, 0.0, 0.0),
        Vec4::new(0.0, -g, 0.0, 0.0),
        Vec4::new(0.0, 0.0, f / (n - f), -1.0),
        Vec4::new(0.0, 0.0, n * f / (n - f), 0.0),
    );
    (proj, proj * Mat4::from_translation(-eye), eye)
}

/// A perspective camera for one frame: what perspective draws multiply by, and what their shaders read.
#[derive(Clone, Copy, Debug)]
struct PerspView {
    /// World to clip space, output placement and mirroring included.
    vp: Mat4,
    /// View to clip space (projection matrix, mirroring and placement included), for depth linearization and SSAO rays.
    proj: Mat4,
    /// `vp` without the view's rotation, so the world XY plane faces the camera: `front_face` reads the mirroring from it.
    face: Mat4,
    eye: Vec3,
    right: Vec3,
    up: Vec3,
}

/// What a layer's pass draws through: world to clip space, the matrix its front face comes from, and the shader's eye.
/// `vp` is the 2D camera with the layer's parallax `par` already in it.
fn layer_view(perspective: bool, is_model: bool, vp: Mat4, par: Mat4, persp: &PerspView, ortho_eye: Vec3) -> (Mat4, Mat4, Vec3) {
    let tipped = is_tipped(&vp);
    match (perspective, is_model) {
        (true, _) => (persp.vp * par, persp.face, persp.eye),
        (false, true) => {
            let vp = ortho_depth() * vp;
            (vp, if tipped { persp.face } else { vp }, ortho_eye)
        }
        (false, false) => (flat_view(vp), if tipped { persp.face } else { vp }, persp.eye),
    }
}

/// Vertical `fov_deg` over `aspect`, clip depth 0 at `near` and 1 at `far`, y down for Vulkan, as in `model_view_proj_3d`.
fn proj_3d(aspect: f32, fov_deg: f32, near: f32, far: f32) -> Mat4 {
    let aspect = if aspect.is_finite() && aspect > 0.0 { aspect } else { 1.0 };
    let fov = if fov_deg.is_finite() { fov_deg.clamp(0.1, 179.9) } else { 50.0 };
    let g = 1.0 / (fov.to_radians() * 0.5).tan();
    Mat4::from_cols(
        Vec4::new(g / aspect, 0.0, 0.0, 0.0),
        Vec4::new(0.0, -g, 0.0, 0.0),
        Vec4::new(0.0, 0.0, far / (near - far), -1.0),
        Vec4::new(0.0, 0.0, near * far / (near - far), 0.0),
    )
}

/// WE's camera in a 3D scene: a right-handed look-at from `eye` to `center` (view space x right, y up, -z ahead)
/// with `up` (`scene::Camera::new` keeps it off the view direction), through `proj_3d`.
/// The shake moves eye and center together, so the view direction stays.
fn custom_view_proj_3d(cam: &scene::Camera, aspect: f32, fov_deg: f32, near: f32, far: f32, shake: [f32; 3]) -> PerspView {
    let eye = Vec3::from(cam.eye) + Vec3::from(shake);
    let f = (Vec3::from(cam.center) - Vec3::from(cam.eye)).normalize();
    let r = f.cross(Vec3::from(cam.up)).normalize();
    let u = r.cross(f);
    let view = Mat4::from_cols(
        Vec4::new(r.x, u.x, -f.x, 0.0),
        Vec4::new(r.y, u.y, -f.y, 0.0),
        Vec4::new(r.z, u.z, -f.z, 0.0),
        Vec4::new(-eye.dot(r), -eye.dot(u), eye.dot(f), 1.0),
    );
    let proj = proj_3d(aspect, fov_deg, near, far);
    PerspView { vp: proj * view, proj, face: proj, eye, right: r, up: u }
}

/// The front face that keeps triangles wound counter-clockwise towards the camera, after any mirroring in `vp`.
fn front_face(vp: Mat4) -> vk::FrontFace {
    let p = vp.inverse().project_point3(Vec3::new(0.0, 0.0, 0.5));
    let [a, b, c] = [p, p + Vec3::X, p + Vec3::Y].map(|q| vp.project_point3(q));
    let area = (b.x - a.x) * (c.y - a.y) - (c.x - a.x) * (b.y - a.y);
    if area < 0.0 { vk::FrontFace::COUNTER_CLOCKWISE } else { vk::FrontFace::CLOCKWISE }
}

/// Front face for a perspective draw: camera mirroring from `vp`, scale parity from `world`, and `quad_unit`'s CW winding.
fn persp_front_face(vp: Mat4, world: Mat4, is_mesh: bool) -> vk::FrontFace {
    let flip = (world.determinant() < 0.0) ^ !is_mesh;
    match (front_face(vp), flip) {
        (f, false) => f,
        (vk::FrontFace::COUNTER_CLOCKWISE, true) => vk::FrontFace::CLOCKWISE,
        (vk::FrontFace::CLOCKWISE, true) => vk::FrontFace::COUNTER_CLOCKWISE,
        (f, true) => f,
    }
}

fn bytes<T: Copy>(v: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, std::mem::size_of_val(v)) }
}

fn fmt_code(f: Format, fif: i32) -> i32 {
    if fif >= 0 {
        return 0;
    }
    match f {
        Format::Rgba8 => 0,
        Format::Dxt5 => 4,
        Format::Dxt3 => 6,
        Format::Dxt1 => 7,
        Format::Rg8 => 8,
        Format::R8 => 9,
        Format::Other(n) => n as i32,
    }
}

unsafe fn upload_frame(d: &ash::Device, cb: vk::CommandBuffer, v: &mut VideoState) -> bool {
    unsafe {
        let dst = std::slice::from_raw_parts_mut(v.stg_ptr, v.y_sz + v.uv_sz);
        if !v.player.try_copy_if_newer(&mut v.last_seq, dst) {
            return false;
        }
        let (w, h) = (v.player.width, v.player.height);
        let sub = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
        for (tex, ext, off) in [
            (&v.y_tex, vk::Extent3D { width: w, height: h, depth: 1 }, 0u64),
            (&v.uv_tex, vk::Extent3D { width: w / 2, height: h / 2, depth: 1 }, v.y_sz as u64),
        ] {
            gvk::barrier(d, cb, tex.image, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::ImageLayout::TRANSFER_DST_OPTIMAL, 1);
            let copy = [vk::BufferImageCopy::default().buffer_offset(off).image_subresource(sub).image_extent(ext)];
            d.cmd_copy_buffer_to_image(cb, v.stg_buf, tex.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &copy);
            gvk::barrier(d, cb, tex.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, 1);
        }
        true
    }
}

/// Matches Wallpaper Engine (`wallpaper64.exe` `0x1401874f6..0x140187691`) for the scene
/// projection flag (`[rcx+0x118]` bit `0x400`) and scene size (`[rcx+0x84..0x88]`) read by
/// `TextureResolution::Auto`: returns `(is_perspective, scene_size)`.
fn scene_auto_projection(scene_json: &Value, fallback_size: [f32; 2]) -> (bool, [f32; 2]) {
    let Some(ortho) = scene_json.get("general").and_then(|g| g.get("orthogonalprojection")).and_then(Value::as_object) else {
        return (true, fallback_size);
    };
    if ortho.get("auto").and_then(Value::as_bool) == Some(true) {
        // WE sets bit 0x400 (orthographic) and leaves scene_w = scene_h = 0, so auto keeps mip 0.
        return (false, [0.0, 0.0]);
    }
    let (Some(w), Some(h)) = (ortho.get("width").and_then(Value::as_f64), ortho.get("height").and_then(Value::as_f64)) else {
        return (true, fallback_size);
    };
    let (wi, hi) = (w as i32 as f32, h as i32 as f32);
    if wi == 0.0 || hi == 0.0 {
        return (true, fallback_size);
    }
    (false, [wi, hi])
}

/// Keeps LUTs, masks, and morph maps at full resolution even when halving textures.
fn keep_full_texture_path(name: &str) -> bool {
    let lower = name.replace('\\', "/").to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('/').collect();
    if parts.iter().any(|&p| p == "lut" || p == "masks") {
        return true;
    }
    let file = parts.last().copied().unwrap_or("");
    let stem = file.strip_suffix(".tex").unwrap_or(file);
    stem == "mask"
        || stem.starts_with("mask_")
        || stem.ends_with("_mask")
        || stem.contains("_mask_")
        || stem.starts_with("lut_")
        || stem.starts_with("lutx")
        || stem.contains("morph")
}

/// Morph maps (`g_Texture5`) index texels directly by `g_Texture5Resolution.x/.y`.
fn is_morph_slot(shader: &str, slot: usize) -> bool {
    slot == 5 && matches!(shader, "genericimage3" | "genericimage4" | "clippingmaskimage4")
}

/// Computes normalized UVs and `g_TextureKResolution` (`[alloc_w, alloc_h, real_w, real_h]`),
/// preserving mip-0 UV space when the top mip was skipped.
fn texture_uv_and_res(skipped_mips: u32, mw: u32, mh: u32, base_w: u32, base_h: u32, w: f32, h: f32) -> ([f32; 4], [f32; 4]) {
    if skipped_mips == 0 || base_w == 0 || base_h == 0 {
        return ([0.0, 0.0, w / mw.max(1) as f32, h / mh.max(1) as f32], [mw as f32, mh as f32, w, h]);
    }
    let (u, v) = (w / base_w as f32, h / base_h as f32);
    ([0.0, 0.0, u, v], [mw as f32, mh as f32, mw as f32 * u, mh as f32 * v])
}

fn load_tex(gpu: &Gpu, raw: Vec<u8>, skip_top_mip: bool) -> R<GpuTex> {
    let mut images: Vec<Texture> = vec![];
    let mut quad_views: Vec<vk::ImageView> = vec![];
    let mut fmt_out = vk::Format::R8G8B8A8_UNORM;
    let mut swz_out = None;
    let res = tex::parse_each_with_skip(&raw, skip_top_mip, |t, mips| {
        let (tx, fmt, swz, qv) = upload_image(gpu, t, &mips).map_err(|e| std::io::Error::other(e.to_string()))?;
        fmt_out = fmt;
        swz_out = swz;
        if let Some(v) = qv {
            quad_views.push(v);
        }
        images.push(tx);
        Ok(())
    });
    drop(raw);
    let _ = (fmt_out, swz_out);
    let t = match res {
        Ok(t) if !images.is_empty() => t,
        other => {
            for v in quad_views {
                unsafe { gpu.device.destroy_image_view(v, None) };
            }
            for i in images {
                destroy_tex(gpu, i);
            }
            return Err(other.err().map_or_else(|| "texture has no images".into(), |e| e.to_string().into()));
        }
    };
    let (mw, mh) = (images[0].width, images[0].height);
    let (w, h) = (t.width.max(1) as f32, t.height.max(1) as f32);
    let (uv, tex_res) = texture_uv_and_res(t.skipped_mips, mw, mh, t.base_width, t.base_height, w, h);
    let atlases: Vec<_> = images.iter().map(|i| (i.width, i.height)).collect();
    let frames = t.frames.iter().map(|f| (frame_uv(f, &atlases), f.time, f.image)).collect();
    let size = if t.frames.is_empty() { [w, h] } else { [t.frames[0].w, t.frames[0].h] };
    let sampler = (t.flags & tex::FLAG_NO_INTERP != 0) as usize | ((t.flags & tex::FLAG_CLAMP != 0) as usize) << 1;
    let fmt_code = fmt_code(t.format, t.fif);
    Ok(GpuTex {
        images,
        quad_views,
        sets: vec![],
        uv: if t.frames.is_empty() { uv } else { [0.0, 0.0, 1.0, 1.0] },
        size,
        res: tex_res,
        fmt_code,
        components: t.flags >> 20,
        frames,
        sampler,
    })
}

fn frame_uv(f: &tex::Frame, atlases: &[(u32, u32)]) -> [f32; 4] {
    let (w, h) = atlases.get(f.image as usize).or(atlases.first()).map_or((1.0, 1.0), |&(w, h)| (w.max(1) as f32, h.max(1) as f32));
    [f.x / w, f.y / h, f.w / w, f.h / h]
}

/// The texture `_alias_lightCookie` names: `scene::limit_shadows` leaves at most one light with a cookie.
fn light_cookie(lights: &[Light]) -> Option<&str> {
    lights.iter().find_map(|l| l.cookie.as_deref())
}

fn is_render_target<T>(name: &str, fbos: &HashMap<String, T>) -> bool {
    name.starts_with("_rt_") || fbos.contains_key(name)
}

#[derive(Debug)]
struct EffectFailed {
    fx: usize,
    msg: String,
}

impl std::fmt::Display for EffectFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "effect {}: {}", self.fx, self.msg)
    }
}

impl std::error::Error for EffectFailed {}

fn retry_without_failing_effects<T: Clone>(effects: &[T], mut build: impl FnMut(&[T]) -> R<()>) -> (R<()>, Vec<String>) {
    let mut fx = effects.to_vec();
    let mut skipped = vec![];
    loop {
        match build(&fx).map_err(|e| e.downcast::<EffectFailed>()) {
            Err(Ok(f)) if f.fx < fx.len() => {
                skipped.push(f.to_string());
                fx.remove(f.fx);
            }
            Err(Ok(f)) => return (Err(f), skipped),
            Err(Err(e)) => return (Err(e), skipped),
            Ok(()) => return (Ok(()), skipped),
        }
    }
}

unsafe fn free_passes(d: &ash::Device, passes: Vec<ShaderPass>) {
    for p in passes {
        unsafe {
            if let Some((b, m)) = p.custom_vb {
                d.destroy_buffer(b, None);
                d.free_memory(m, None);
            }
            if let Some(rig) = p.rig {
                d.destroy_buffer(rig.vb.0, None);
                d.free_memory(rig.vb.1, None);
                d.destroy_buffer(rig.ib.0, None);
                d.free_memory(rig.ib.1, None);
            }
            if let Some(PassMesh::Static(m)) = p.mesh {
                for (b, mem) in [m.vb, m.ib] {
                    d.destroy_buffer(b, None);
                    d.free_memory(mem, None);
                }
            }
        }
    }
}

fn refit(w: &mut u32, h: &mut u32, old: [u32; 2], new: [u32; 2]) {
    if *w == 0 {
        return;
    }
    let s = (old[0] / *w).max(1);
    (*w, *h) = ((new[0] / s).max(1), (new[1] / s).max(1));
}

/// Draws a text layer's picture again after its text or layout changed, and fits its passes to the new size.
fn redraw_text(gpu: &Gpu, texs: &mut [GpuTex], tr: &TextRender, base_size: &mut [f32; 2], passes: &mut [ShaderPass]) {
    let (nw, nh, rgba) = text::rasterize(tr.font.as_ref(), &tr.spec, &tr.current);
    if !swap_image(gpu, &mut texs[tr.tex_idx], nw, nh, &rgba) {
        return;
    }
    let old = base_size.map(|v| v.round().max(1.0) as u32);
    *base_size = [nw as f32, nh as f32];
    for p in passes {
        if let PassDst::Scratch(w, h, _) | PassDst::Named(_, w, h, _) = &mut p.dst {
            refit(w, h, old, [nw, nh]);
        }
        for t in p.slots.iter_mut().flatten() {
            if let TexRef::Scratch(w, h, _) | TexRef::Named(_, w, h, _) = t {
                refit(w, h, old, [nw, nh]);
            }
        }
        p.desc_gen = u64::MAX;
    }
}

fn swap_image(gpu: &Gpu, gt: &mut GpuTex, w: u32, h: u32, rgba: &[u8]) -> bool {
    let Ok(new_img) = Texture::upload(gpu, vk::Format::R8G8B8A8_UNORM, w, h, &rgba_mips(w, h, rgba).iter().map(Vec::as_slice).collect::<Vec<_>>()) else { return false };
    if let Some(old_img) = gt.images.first_mut() {
        destroy_tex(gpu, std::mem::replace(old_img, new_img));
    }
    gt.size = [w as f32, h as f32];
    gt.res = [w as f32, h as f32, w as f32, h as f32];
    true
}

/// The casters' clip matrix for a shadow map: the receivers' matrix with y flipped, since Vulkan rasterizes +y down the
/// atlas where common_pbr_2.h reads +y up, and `bias` away from the light, so a surface does not shadow itself.
fn shadow_caster_vp(receiver: Mat4, bias: f32) -> Mat4 {
    let mut m = Mat4::from_scale(Vec3::new(1.0, -1.0, 1.0)) * receiver;
    m.w_axis.z += bias;
    m
}

/// The size of shadow_image.vert's uniform block, the most D3D11 gives WE's own shaders.
const CASTER_BLOCK_BYTES: usize = 65536;
const CASTER_STAGES: vk::ShaderStageFlags = vk::ShaderStageFlags::from_raw(vk::ShaderStageFlags::VERTEX.as_raw() | vk::ShaderStageFlags::FRAGMENT.as_raw());

/// Drops blend slots that name a bone the file does not have: the shader reads `g_Bones` at every slot, whatever its weight.
/// Renormalizes remaining weights if a non-zero slot was dropped, falling back to bone 0 if nothing remains.
fn clear_stray_bones(verts: &mut [mdl::Vertex], bones: usize) {
    for v in verts {
        let mut dropped = false;
        for (i, w) in v.indices.iter_mut().zip(&mut v.weights) {
            if *i as usize >= bones {
                dropped |= *w != 0.0;
                (*i, *w) = (0, 0.0);
            }
        }
        if dropped && bones > 0 {
            let sum: f32 = v.weights.iter().sum();
            if sum.is_finite() && sum.abs() > 1e-6 {
                for w in &mut v.weights {
                    *w /= sum;
                }
            } else {
                v.indices[0] = 0;
                v.weights = [1.0, 0.0, 0.0, 0.0];
            }
        }
    }
}

/// Where shadow_image.vert finds a skinned pass's bones in that pass's uniforms: vec4 indices of `g_Bones` and
/// `g_BonesAlpha` (`u32::MAX` without alpha tracks), and the bone count.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct BoneSlots {
    bones: u32,
    alphas: u32,
    count: u32,
}

/// None without bones, or when they reach past `CASTER_BLOCK_BYTES`.
fn bone_slots(bones: Option<&UboField>, alphas: Option<&UboField>) -> Option<BoneSlots> {
    let bones = bones?;
    let UniformTy::Mat4x3Arr(count) = bones.ty else { return None };
    let fits = |f: &UboField| f.offset.is_multiple_of(16) && f.offset.checked_add(f.size).is_some_and(|end| end <= CASTER_BLOCK_BYTES);
    let alphas_ok = alphas.is_none_or(|a| fits(a) && matches!(a.ty, UniformTy::FloatArr(n) if n >= count));
    (count > 0 && bones.size >= count.saturating_mul(64) && fits(bones) && alphas_ok).then_some(BoneSlots {
        bones: (bones.offset / 16) as u32,
        alphas: alphas.map_or(u32::MAX, |f| (f.offset / 16) as u32),
        count: count as u32,
    })
}

/// Pre-parsed submesh passed from `build_model_layer` into `build_layer_draw`.
enum PreloadedMesh {
    Static(mdl::Mesh),
    Skinned(mdl::Mdl, Vec<mdl::Vertex>, Vec<u16>),
}

/// Descriptor-pool and shadow-pipeline budget computed from a scene's `.mdl` model layers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ModelBudget {
    /// Additional submeshes beyond the first per model layer.
    extra_submeshes: usize,
    /// True if any casting model layer has at least one skinned submesh.
    skinned_caster: bool,
}

fn scene_model_budget(layers: &[Layer], assets: &Assets) -> ModelBudget {
    let mut extra_submeshes = 0usize;
    let mut skinned_caster = false;
    for l in layers {
        let Layer::Image(im) = l else { continue };
        let Some(scene::Model { mesh: ModelMesh::File(path), cast_shadow, .. }) = &im.model else { continue };
        let Some(bytes) = assets.read(path) else { continue };
        let Ok(info) = mdl::inspect(&bytes) else { continue };
        extra_submeshes = extra_submeshes.saturating_add(info.mesh_count.saturating_sub(1));
        if *cast_shadow && info.has_skinned {
            skinned_caster = true;
        }
    }
    ModelBudget { extra_submeshes, skinned_caster }
}

fn resolve_pass_str<'a>(val: Option<&'a Value>, user_props: &'a HashMap<String, Value>) -> Option<&'a str> {
    let v = val?;
    if let Some(s) = v.as_str() {
        return Some(s);
    }
    if let Some(u) = v.get("user").and_then(Value::as_str).and_then(|k| user_props.get(k))
        && let Some(s) = u.as_str()
    {
        return Some(s);
    }
    v.get("value").and_then(Value::as_str)
}

/// Resolves a submesh's material and depth/cull state, matching WE 2.8.42 model defaults:
/// `depthtest`, `depthwrite`, and `cullmode` default to enabled unless explicitly disabled/`"nocull"`.
fn submesh_material(assets: &Assets, mat_path: &str, user_props: &HashMap<String, Value>) -> Option<(Material, bool, bool, bool)> {
    let mat = scene::material(assets, mat_path, user_props)?;
    let pass = assets.json(mat_path).and_then(|j| j.get("passes")?.get(0).cloned()).unwrap_or(Value::Null);
    let dt = resolve_pass_str(pass.get("depthtest"), user_props) != Some("disabled");
    let dw = resolve_pass_str(pass.get("depthwrite"), user_props) != Some("disabled");
    let cull = resolve_pass_str(pass.get("cullmode"), user_props) != Some("nocull");
    Some((mat, dt, dw, cull))
}

/// shadow_skinned.vert's push constants for depth-only skinned 3D model shadows.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct SkinnedCasterPush {
    mvp: [f32; 16],
    bones: u32,
    bone_count: u32,
}

fn skinned_caster_push(mvp: Mat4, bones: BoneSlots) -> SkinnedCasterPush {
    SkinnedCasterPush { mvp: mvp.to_cols_array(), bones: bones.bones, bone_count: bones.count }
}

/// shadow_image.vert's push constants; the fragment shader reads `opaque`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CasterPush {
    mvp: [f32; 16],
    frame: [f32; 4],
    bones: BoneSlots,
    opaque: u32,
    alpha: f32,
}

/// None when the layer's alpha alone fails the 0.5 test of WE's shadowcasterpuppet.frag, as texture and bone alpha
/// only lower it.
fn caster_push(mvp: Mat4, frame: [f32; 4], bones: BoneSlots, opaque: bool, alpha: f32) -> Option<CasterPush> {
    (alpha >= 0.5).then(|| CasterPush { mvp: mvp.to_cols_array(), frame, bones, opaque: opaque as u32, alpha })
}

/// The spritesheet frame showing at `time`, or the one a script picked.
fn tex_frame(frames: &[([f32; 4], f32, u32)], manual: Option<usize>, time: f32) -> ([f32; 4], f32, u32) {
    if let Some(i) = manual {
        return frames[i % frames.len()];
    }
    let total: f32 = frames.iter().map(|f| f.1).sum::<f32>().max(1e-3);
    let mut at = time % total;
    *frames.iter().find(|f| { at -= f.1; at < 0.0 }).unwrap_or(&frames[0])
}

/// Every caster draw a frame's shadow atlas needs, `proj` being its `shader::shadow_projections`. The biases are
/// wallpaper64.exe 2.9.23's: 0x14018a9dd for spot lights and cascades, 0x140188e38 for point lights.
fn shadow_views(lights: &[Light], proj: &[Mat4], maps: &ShadowMaps) -> Vec<ShadowView> {
    let total = shader::shadow_tiles(lights);
    let [aw, ah] = maps.atlas_size(total).map(|v| v as f32);
    let side = maps.tile_side(total) as f32;
    let corner = |k| {
        let [x, y, ..] = maps.tile(k, total);
        [(x * aw).round(), (y * ah).round()]
    };
    let tiles = shader::projection_tiles(lights);
    let first_point = tiles.iter().flatten().count();
    let flat = proj.iter().zip(tiles).filter_map(|(m, k)| {
        let [x, y] = corner(k?);
        Some(ShadowView { vp: shadow_caster_vp(*m, 0.0005), rect: [x, y, side, side] })
    });
    let points = lights.iter().filter(|l| l.shadow && l.kind == LightKind::Point).enumerate().flat_map(|(k, l)| {
        let [x, y] = corner(first_point + k);
        shader::point_shadow_matrices(l, maps, total).into_iter().enumerate().map(move |(face, m)| {
            let [fx, fy, w, h] = shader::point_shadow_face_rect(face).map(|v| v * side);
            ShadowView { vp: shadow_caster_vp(m, 0.001), rect: [x + fx, y + fy, w, h] }
        })
    });
    flat.chain(points).collect()
}

/// The whole texels of a view's rectangle; neighbours share an edge and no texel.
fn shadow_scissor([x, y, w, h]: [f32; 4]) -> vk::Rect2D {
    let [x0, y0, x1, y1] = [x, y, x + w, y + h].map(|v| v.round() as i32);
    vk::Rect2D { offset: vk::Offset2D { x: x0, y: y0 }, extent: vk::Extent2D { width: (x1 - x0) as u32, height: (y1 - y0) as u32 } }
}

/// Constant and slope depth bias of casters. High and Ultra are wallpaper64.exe 2.9.74's (0x14032933d); the lower
/// settings keep common values, where WE has slope 4 as well.
fn caster_bias(quality: ShadowQuality) -> [f32; 2] {
    match quality {
        ShadowQuality::Ultra => [0.0, 2.0],
        ShadowQuality::High => [0.0, 4.0],
        _ => [1.25, 1.75],
    }
}

/// The shadow atlas and caster pipelines, only for scenes with a shadowed light (which implies a caster). `skinned_set`
/// is the lit pass's uniform set layout for skinned 3D models; `image_sets` are the texture and uniform set layouts for puppets.
fn build_shadows(
    gpu: &Gpu,
    lights: &[Light],
    maps: &ShadowMaps,
    skinned_set: Option<vk::DescriptorSetLayout>,
    image_sets: Option<[vk::DescriptorSetLayout; 2]>,
) -> R<Option<Shadows>> {
    let tiles = shader::shadow_tiles(lights);
    if tiles == 0 {
        return Ok(None);
    }
    let d = &gpu.device;
    let [w, h] = maps.atlas_size(tiles);
    let bias = caster_bias(maps.quality);
    let atlas = Texture::depth(gpu, w, h, true)?;
    unsafe {
        let edge = vk::SamplerAddressMode::CLAMP_TO_EDGE;
        let sampler = match d.create_sampler(
            &vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::LINEAR)
                .min_filter(vk::Filter::LINEAR)
                .address_mode_u(edge)
                .address_mode_v(edge)
                .address_mode_w(edge)
                .compare_enable(true)
                .compare_op(vk::CompareOp::LESS_OR_EQUAL),
            None,
        ) {
            Ok(s) => s,
            Err(e) => {
                destroy_tex(gpu, atlas);
                return Err(e.into());
            }
        };
        let mut layout = vk::PipelineLayout::null();
        let mut pipe = vk::Pipeline::null();
        let mut skin_layout = vk::PipelineLayout::null();
        let mut skin_pipe = vk::Pipeline::null();
        let mut img_layout = vk::PipelineLayout::null();
        let res = (|| -> R<(Option<(vk::PipelineLayout, vk::Pipeline)>, Option<(vk::PipelineLayout, vk::Pipeline)>)> {
            let range = [vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::VERTEX).size(64)];
            layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().push_constant_ranges(&range), None)?;
            let va = [vk::VertexInputAttributeDescription::default().location(0).format(vk::Format::R32G32B32_SFLOAT).offset(0)];
            pipe = caster_pipeline(d, layout, bias, SHADOW_VERT, None, 48, &va)?;
            let skinned = match skinned_set {
                Some(ubo) => {
                    let sets = [ubo];
                    let range = [vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::VERTEX).size(size_of::<SkinnedCasterPush>() as u32)];
                    skin_layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&sets).push_constant_ranges(&range), None)?;
                    skin_pipe = caster_pipeline(d, skin_layout, bias, SHADOW_SKINNED_VERT, None, size_of::<mdl::Vertex>() as u32, &SKINNED_ATTRIBUTES)?;
                    Some((skin_layout, skin_pipe))
                }
                None => None,
            };
            let image = match image_sets {
                Some(sets) => {
                    let range = [vk::PushConstantRange::default().stage_flags(CASTER_STAGES).size(size_of::<CasterPush>() as u32)];
                    img_layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&sets).push_constant_ranges(&range), None)?;
                    let img_pipe = caster_pipeline(d, img_layout, bias, SHADOW_IMAGE_VERT, Some(SHADOW_IMAGE_FRAG), size_of::<mdl::Vertex>() as u32, &SKINNED_ATTRIBUTES)?;
                    Some((img_layout, img_pipe))
                }
                None => None,
            };
            Ok((skinned, image))
        })();
        match res {
            Ok((skinned, image)) => Ok(Some(Shadows { atlas, sampler, layout, pipe, skinned, image })),
            Err(e) => {
                if img_layout != vk::PipelineLayout::null() {
                    d.destroy_pipeline_layout(img_layout, None);
                }
                if skin_pipe != vk::Pipeline::null() {
                    d.destroy_pipeline(skin_pipe, None);
                }
                if skin_layout != vk::PipelineLayout::null() {
                    d.destroy_pipeline_layout(skin_layout, None);
                }
                if pipe != vk::Pipeline::null() {
                    d.destroy_pipeline(pipe, None);
                }
                if layout != vk::PipelineLayout::null() {
                    d.destroy_pipeline_layout(layout, None);
                }
                d.destroy_sampler(sampler, None);
                destroy_tex(gpu, atlas);
                Err(e)
            }
        }
    }
}

/// A depth-only pipeline into the shadow atlas; `frag` only discards.
unsafe fn caster_pipeline(d: &ash::Device, layout: vk::PipelineLayout, [bias, slope]: [f32; 2], vert: &[u8], frag: Option<&[u8]>, stride: u32, va: &[vk::VertexInputAttributeDescription]) -> R<vk::Pipeline> {
    unsafe {
        let vs = shader(d, vert)?;
        let fs = match frag.map(|f| shader(d, f)).transpose() {
            Ok(fs) => fs,
            Err(e) => {
                d.destroy_shader_module(vs, None);
                return Err(e);
            }
        };
        let stage = |s, m| vk::PipelineShaderStageCreateInfo::default().stage(s).module(m).name(c"main");
        let stages: Vec<_> = std::iter::once(stage(vk::ShaderStageFlags::VERTEX, vs)).chain(fs.map(|m| stage(vk::ShaderStageFlags::FRAGMENT, m))).collect();
        let vb = [vk::VertexInputBindingDescription::default().stride(stride).input_rate(vk::VertexInputRate::VERTEX)];
        let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&vb).vertex_attribute_descriptions(va);
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
        // on top of WE's clip-space bias (`shadow_views`)
        let rs = vk::PipelineRasterizationStateCreateInfo::default().cull_mode(vk::CullModeFlags::NONE).line_width(1.0).depth_bias_enable(true).depth_bias_constant_factor(bias).depth_bias_slope_factor(slope);
        let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let dss = vk::PipelineDepthStencilStateCreateInfo::default().depth_test_enable(true).depth_write_enable(true).depth_compare_op(vk::CompareOp::LESS_OR_EQUAL);
        let dyns = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let ds = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyns);
        let cbs = vk::PipelineColorBlendStateCreateInfo::default();
        let mut rendering = vk::PipelineRenderingCreateInfo::default().depth_attachment_format(vk::Format::D32_SFLOAT);
        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vi)
            .input_assembly_state(&ia)
            .viewport_state(&vp)
            .rasterization_state(&rs)
            .multisample_state(&ms)
            .depth_stencil_state(&dss)
            .color_blend_state(&cbs)
            .dynamic_state(&ds)
            .layout(layout)
            .push_next(&mut rendering);
        let pipe = d.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None).map_err(|(_, e)| e);
        for m in std::iter::once(vs).chain(fs) {
            d.destroy_shader_module(m, None);
        }
        Ok(pipe?[0])
    }
}

pub(crate) fn destroy_tex(gpu: &Gpu, t: Texture) {
    unsafe {
        if t.rt_view != t.view {
            gpu.device.destroy_image_view(t.rt_view, None);
        }
        gpu.device.destroy_image_view(t.view, None);
        gpu.device.destroy_image(t.image, None);
        gpu.device.free_memory(t.mem, None);
    }
}

fn upload_image(gpu: &Gpu, t: &tex::Tex, mips: &[tex::Mip]) -> R<(Texture, vk::Format, Option<[vk::ComponentSwizzle; 4]>, Option<vk::ImageView>)> {
    let (fmt, swz) = match t.format {
        _ if t.fif >= 0 => (vk::Format::R8G8B8A8_UNORM, None),
        Format::Rgba8 => (vk::Format::R8G8B8A8_UNORM, None),
        Format::Dxt1 => (vk::Format::BC1_RGBA_UNORM_BLOCK, None),
        Format::Dxt3 => (vk::Format::BC2_UNORM_BLOCK, None),
        Format::Dxt5 => (vk::Format::BC3_UNORM_BLOCK, None),
        Format::Rg8 => (vk::Format::R8G8_UNORM, Some([vk::ComponentSwizzle::R, vk::ComponentSwizzle::R, vk::ComponentSwizzle::R, vk::ComponentSwizzle::G])),
        Format::R8 => (vk::Format::R8_UNORM, Some([vk::ComponentSwizzle::ONE, vk::ComponentSwizzle::ONE, vk::ComponentSwizzle::ONE, vk::ComponentSwizzle::R])),
        Format::Other(n) => return Err(format!("texture format {n} not supported yet").into()),
    };
    let first = mips.first().ok_or("image without mips")?;
    let tx = if t.fif >= 0 {
        let img = image::load_from_memory(&first.data)?.into_rgba8();
        let (w, h) = img.dimensions();
        let mips = rgba_mips(w, h, img.as_raw());
        Texture::upload(gpu, fmt, w, h, &mips.iter().map(Vec::as_slice).collect::<Vec<_>>())?
    } else {
        check_mip_sizes(fmt, mips)?;
        let levels: Vec<&[u8]> = mips.iter().map(|m| m.data.as_slice()).collect();
        Texture::upload(gpu, fmt, first.width, first.height, &levels)?
    };
    let Some(s) = swz else { return Ok((tx, fmt, None, None)) };
    let levels = if t.fif >= 0 { 1 } else { mips.len() as u32 };
    let qv = unsafe {
        gpu.device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(tx.image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(fmt)
                .components(vk::ComponentMapping { r: s[0], g: s[1], b: s[2], a: s[3] })
                .subresource_range(gvk::color_range(levels)),
            None,
        )?
    };
    Ok((tx, fmt, swz, Some(qv)))
}

fn check_mip_sizes(fmt: vk::Format, mips: &[tex::Mip]) -> R<()> {
    for m in mips {
        let (bw, bh) = ((m.width as usize).div_ceil(4), (m.height as usize).div_ceil(4));
        let want = match fmt {
            vk::Format::BC1_RGBA_UNORM_BLOCK => bw * bh * 8,
            vk::Format::BC2_UNORM_BLOCK | vk::Format::BC3_UNORM_BLOCK => bw * bh * 16,
            vk::Format::R8G8_UNORM => (m.width * m.height * 2) as usize,
            vk::Format::R8_UNORM => (m.width * m.height) as usize,
            _ => (m.width * m.height * 4) as usize,
        };
        if m.data.len() < want {
            return Err(format!("mip {}x{} has {} bytes, needs {want}", m.width, m.height, m.data.len()).into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{builtin_render_target_ref, capture_old_layout, in_depth_prepass, layer_uses_full_depth, CompiledShader, depth_linearize_params, mip_map_info, ortho_depth_linearize_params, reflection_blit_offsets, reflective_ortho_vp, screen_uniform, should_use_prelighting, ssao_extent_and_texel, ssao_proj_params, ORTHO_Z, SnapshotTracker, light_cookie, bone_slots, clear_stray_bones, ortho_depth, ortho_eye, layer_view, pass_transform, flat_view, is_tipped, turned_persp, turned_scene_camera, PerspView, ViewTurn, caster_push, skinned_caster_push, submesh_material, scene_model_budget, ModelBudget, tex_frame, BoneSlots, CasterPush, SkinnedCasterPush, SHADOW_IMAGE_FRAG, SHADOW_IMAGE_VERT, SHADOW_SKINNED_VERT, SKINNED_ATTRIBUTES, custom_view_proj_3d, proj_3d, event_to_parent, image_model, is_morph_slot, keep_full_texture_path, layer_brightness, layer_color, layer_local_persp, layer_writes, normal_matrix, particle_cursor_local, particle_is_lit, particle_lighting_view, particle_lit_combos, particle_mvp, particle_shader_name, pass0_blend, passthrough_blend, persp_front_face, persp_mvp_shaken, resolve_shape_quad_points, scene_auto_projection, add_light_combos, caster_bias, shadow_lights, shadow_scissor, shadow_views, ShadowView, shape_quad_verts, texture_uv_and_res, write_particle_static_uniforms, Align, FX_SLOTS, bloom_sizes, hdr_bloom_sizes, hdr_passes, hdr_threshold, front_face, model_view_proj, model_view_proj_3d, scene_camera, shake_offset, shake_offset_3d, anchor_offset, scene_insets, EffectFailed, PosTex, Scaling, image_rect, cover, edge_blits, strip_layout, frame_uv, is_render_target, mip_count, scene_scratch, PassDst, TexRef, rgba_mips, screen_footprint, Cursor, cursor_events, cursor_world, layer_local, parallax_offset, parallax_step, persp_mvp, place, pointer_uv, refit, retry_without_failing_effects, write_field_slice};
    use crate::particles;
    use crate::scene::{self, Assets, Blend, HdrBloom, Light, LightKind, ShadowQuality, SsaoQuality};
    use std::collections::BTreeMap;
    use crate::tex::TextureResolution;
    use ash::vk;
    use crate::scene::Xform;
    use crate::shader::{self, ShadowMaps, UboField, UniformTy};
    use glam::{Mat4, Vec3, Vec4};

    #[test]
    fn layer_properties_leave_effect_constants_alone() {
        let f = |n: &str| UboField { name: n.into(), ty: UniformTy::Float, offset: 0, size: 4, stride: 0 };
        let opacity = vec![("alpha".to_string(), f("g_UserAlpha"))];
        assert!(layer_writes(None, false, &opacity, &f("g_UserAlpha")), "the layer's own material takes its alpha");
        assert!(!layer_writes(Some((0, 0)), false, &opacity, &f("g_UserAlpha")), "an opacity effect keeps its alpha constant");
        assert!(layer_writes(Some((0, 0)), false, &opacity, &f("g_Alpha")));
        assert!(!layer_writes(None, true, &[], &f("g_Color4")), "effectpassthrough keeps unit g_Color4 instead of squaring layer tint/alpha");
    }

    #[test]
    fn effect_passthrough_uses_hardware_additive_for_blend_mode_31() {
        assert_eq!(passthrough_blend(31, Blend::Translucent), (0, Blend::Additive));
        assert_eq!(passthrough_blend(32, Blend::Translucent), (32, Blend::Translucent));
        assert_eq!(passthrough_blend(0, Blend::Translucent), (0, Blend::Translucent));
    }

    #[test]
    fn effect_passthrough_preserves_base_blend_into_cleared_target_for_additive_31() {
        assert_eq!(pass0_blend(31, true, Blend::Translucent), Blend::Translucent);
        assert_eq!(pass0_blend(31, true, Blend::Opaque), Blend::Opaque);
        assert_eq!(pass0_blend(32, true, Blend::Translucent), Blend::Opaque);
        assert_eq!(pass0_blend(0, false, Blend::Translucent), Blend::Opaque);
    }

    #[test]
    fn scene_camera_zooms_about_the_center_then_follows_the_shake() {
        let m = scene_camera([1000.0, 500.0], 2.0, [10.0, -5.0]);
        let p = |x: f32, y: f32| { let v = m * Vec4::new(x, y, 0.0, 1.0); [v.x, v.y] };
        assert_eq!(p(500.0, 250.0), [480.0, 260.0]);
        assert_eq!(p(600.0, 250.0), [680.0, 260.0]);
        assert_eq!(scene_camera([1000.0, 500.0], 1.0, [0.0; 2]), Mat4::IDENTITY);
    }

    /// A camera at `eye` rolled by `degrees` counter-clockwise, seen from the front.
    fn rolled(eye: [f32; 3], degrees: f32) -> scene::Camera {
        let (s, c) = degrees.to_radians().sin_cos();
        scene::Camera::new(eye, [eye[0], eye[1], eye[2] - 5.0], [-s, c, 0.0]).unwrap()
    }

    #[test]
    fn a_straight_2d_camera_keeps_the_matrices_it_had() {
        let scene = [1920.0, 1080.0];
        for z in [0.0, 5.0, 49.0, -3.7] {
            let cam = scene::Camera::new([300.0, -20.0, z], [300.0, -20.0, z - 49.0], [0.0, 3.0, 0.0]).unwrap();
            assert_eq!(ViewTurn::of(&cam), None, "{z}");
        }
        for (zoom, at) in [(1.0, [0.0; 2]), (1.25, [300.0, -20.0])] {
            let m = turned_scene_camera(scene, zoom, None, at);
            assert_eq!(m, scene_camera(scene, zoom, at));
            let vp = cover(scene, [1280.0, 720.0]) * m;
            assert!(!is_tipped(&vp));
            assert_eq!(flat_view(vp), vp);
        }
    }

    #[test]
    fn a_rolled_2d_camera_turns_the_scene_the_other_way_around_its_own_place() {
        let scene = [1000.0, 500.0];
        let at = |m: Mat4, p: [f32; 2]| m.transform_point3(Vec3::new(p[0], p[1], 7.0));
        // at 0 0 the lower left corner stays, and a quarter turn to the left shows what is above the corner to its right
        let t = ViewTurn::of(&rolled([0.0, 0.0, 5.0], 90.0)).unwrap();
        let m = turned_scene_camera(scene, 1.0, Some(&t), [0.0; 2]);
        for (p, want) in [([0.0, 0.0], [0.0, 0.0]), ([0.0, 100.0], [100.0, 0.0]), ([100.0, 0.0], [0.0, -100.0])] {
            let q = at(m, p);
            assert!((q.x - want[0]).abs() < 1e-3 && (q.y - want[1]).abs() < 1e-3 && q.z == 7.0, "{p:?}: {q}");
        }
        // a moved camera turns around where it is, which the view shows in that same corner; the zoom is around the middle
        let t = ViewTurn::of(&rolled([200.0, 100.0, 5.0], 30.0)).unwrap();
        let m = turned_scene_camera(scene, 2.0, Some(&t), [200.0, 100.0]);
        let q = at(m, [200.0, 100.0]);
        assert!((q.x - -500.0).abs() < 1e-2 && (q.y - -250.0).abs() < 1e-2, "{q}");
        let (s, c) = 30f32.to_radians().sin_cos();
        let q = at(m, [210.0, 100.0]) - q;
        assert!((q.x - 20.0 * c).abs() < 1e-2 && (q.y - -20.0 * s).abs() < 1e-2, "{q}");
        // rolling keeps depth, so layers are neither flattened nor cut
        let vp = cover(scene, scene) * m;
        assert!(!is_tipped(&vp));
        assert_eq!(flat_view(vp), vp);
        assert_eq!(front_face(vp), front_face(cover(scene, scene)));
    }

    #[test]
    fn perspective_objects_follow_a_turned_2d_camera() {
        let (scene, out, zoom, at) = ([1920.0, 1080.0], [1280.0, 720.0], 1.3, [40.0, -25.0]);
        for cam in [rolled([40.0, -25.0, 5.0], 33.0), scene::Camera::new([40.0, -25.0, 5.0], [41.0, -24.5, 0.0], [0.2, 1.0, 0.0]).unwrap()] {
            let t = ViewTurn::of(&cam).unwrap();
            let flat = cover(scene, out) * turned_scene_camera(scene, zoom, Some(&t), at);
            let persp = model_view_proj_3d(scene, out, 50.0, zoom, [at[0], at[1], 0.0]).0 * turned_persp(&t, at);
            // a point of the plane through z = 0 of the view, which both show in the same place
            for p in [[960.0, 540.0], [100.0, 900.0]] {
                let on_plane = t.matrix(at).inverse().transform_point3(Vec3::new(p[0], p[1], 0.0));
                let (a, b) = (flat.project_point3(on_plane), persp.project_point3(on_plane));
                assert!((a.x - b.x).abs() < 1e-3 && (a.y - b.y).abs() < 1e-3, "{a} {b}");
            }
        }
    }

    #[test]
    fn a_tipped_2d_view_flattens_layers_without_depth() {
        let scene = [1920.0, 1080.0];
        // the camera moved 300 to the side while its target stayed
        let cam = scene::Camera::new([300.0, 0.0, 300.0], [0.0, 0.0, 0.0], [0.0, 1.0, 0.0]).unwrap();
        let t = ViewTurn::of(&cam).unwrap();
        let vp = cover(scene, scene) * turned_scene_camera(scene, 1.0, Some(&t), [300.0, 0.0]);
        assert!(is_tipped(&vp));
        let p = Vec3::new(1200.0, 300.0, 0.0);
        let (raw, flat) = (vp.project_point3(p), flat_view(vp).project_point3(p));
        assert!((raw.x, raw.y) == (flat.x, flat.y) && raw.z.abs() > 1.0 && flat.z == 0.0, "{raw} {flat}");
        // front faces still come from a matrix that can be inverted
        let (persp, eye) = model_view_proj(scene, scene, 50.0, 1.0, [300.0, 0.0]);
        let view = PerspView { vp: persp, proj: Mat4::IDENTITY, face: persp, eye, right: t.right, up: t.up };
        for is_model in [false, true] {
            assert_eq!(layer_view(false, is_model, vp, Mat4::IDENTITY, &view, eye).1, persp);
        }
    }

    #[test]
    fn camera_shake_follows_wallpaper_engine_path_and_scale() {
        // speed 2 -> t = 4 * time; roughness 1 leaves the length alone; scale = 0.5 * 0.1 * 1000 * 0.1 = 5 px.
        let o = shake_offset([2.0, 0.5, 1.0], 1000.0, 0.25);
        assert!((o[0] - 5.0 * 1f32.cos()).abs() < 1e-4 && (o[1] - 5.0 * 1.333f32.sin()).abs() < 1e-4, "{o:?}");
        // roughness 1.1 -> |v| becomes |v|^1.331, same direction.
        let (v, r) = ([1f32.cos(), 1.333f32.sin()], 1.1f32.powi(3));
        let len = v[0].hypot(v[1]);
        let o = shake_offset([2.0, 0.5, 1.1], 1000.0, 0.25);
        assert!((o[0] - 5.0 * v[0] / len * len.powf(r)).abs() < 1e-4 && (o[1] - 5.0 * v[1] / len * len.powf(r)).abs() < 1e-4, "{o:?}");
    }

    #[test]
    fn camera_shake_3d_follows_wallpaper_engine_path_and_scale() {
        // Orthographic output through shake_offset_3d is bit-for-bit identical to shake_offset with z = 0.
        let ortho2 = shake_offset([2.0, 0.5, 1.1], 1080.0, 0.25);
        let ortho3 = shake_offset_3d([2.0, 0.5, 1.1], true, 1080.0, 0.25);
        assert_eq!(ortho3.map(f32::to_bits), [ortho2[0].to_bits(), ortho2[1].to_bits(), 0.0f32.to_bits()]);

        // Perspective: t = 2^2 * 0.25 = 1.0, roughness 1 -> k = 1, scale = 0.5 * 0.1 = 0.05 world units, independent of height.
        let p1 = shake_offset_3d([2.0, 0.5, 1.0], false, 1080.0, 0.25);
        let p2 = shake_offset_3d([2.0, 0.5, 1.0], false, 4320.0, 0.25);
        assert_eq!(p1.map(f32::to_bits), p2.map(f32::to_bits));
        assert!(p1.iter().all(|c| c.is_finite() && *c != 0.0), "{p1:?}");
        assert!((p1[0] - 0.05 * 1.0f32.cos()).abs() < 1e-6);
        assert!((p1[1] - 0.05 * 1.333f32.sin()).abs() < 1e-6);
        assert!((p1[2] - 0.05 * 1.0f32.sin()).abs() < 1e-6);

        // Perspective roughness 1.1 reshapes the 3D vector length |v| to |v|^(1.1^3).
        let v = [1.0f32.cos(), 1.333f32.sin(), 1.0f32.sin()];
        let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        let k = len.powf(1.1f32.powi(3)) / len;
        let pr = shake_offset_3d([2.0, 0.5, 1.1], false, 1080.0, 0.25);
        for i in 0..3 {
            assert!((pr[i] - v[i] * k * 0.05).abs() < 1e-6, "axis {i}: {pr:?}");
        }

        // Zero amplitude yields exact zero, including when time is NaN.
        assert_eq!(shake_offset_3d([2.0, 0.0, 1.0], false, 1080.0, 0.25), [0.0; 3]);
        assert_eq!(shake_offset_3d([2.0, 0.0, 1.0], false, 1080.0, f32::NAN), [0.0; 3]);

        // NaN / zero / overflow inputs stay finite and safe; roughness <= 0.001^cbrt or NaN skips reshaping (k = 1).
        assert_eq!(shake_offset_3d([0.0, 0.5, 1.0], false, 1080.0, 0.25), [0.05, 0.0, 0.0]);
        assert_eq!(shake_offset_3d([2.0, 0.5, 0.0], false, 1080.0, 0.25).map(f32::to_bits), p1.map(f32::to_bits));
        assert_eq!(shake_offset_3d([2.0, 0.5, -1.0], false, 1080.0, 0.25).map(f32::to_bits), p1.map(f32::to_bits));
        assert_eq!(shake_offset_3d([2.0, 0.5, f32::NAN], false, 1080.0, 0.25).map(f32::to_bits), p1.map(f32::to_bits));
        assert_eq!(shake_offset_3d([2.0, 0.5, 100.0], false, 1080.0, 0.25).map(f32::to_bits), p1.map(f32::to_bits));
        assert_eq!(shake_offset_3d([f32::NAN, 0.5, 1.0], false, 1080.0, 0.25), [0.0; 3]);
        assert_eq!(shake_offset_3d([2.0, f32::NAN, 1.0], false, 1080.0, 0.25), [0.0; 3]);
        assert_eq!(shake_offset_3d([1e20, 0.5, 1.0], false, 1080.0, 1.0), [0.0; 3]);
        assert_eq!(shake_offset_3d([2.0, 0.5, 1.0], false, 1080.0, f32::INFINITY), [0.0; 3]);
    }

    #[test]
    fn scene_3d_camera_looks_from_eye_to_center_with_vulkan_clip_conventions() {
        // 3860990311's saved camera and clip planes
        let cam = crate::scene::Camera { eye: [0.0; 3], center: [0.0, 0.0, -1.0], up: [0.0, 1.0, 0.0] };
        let (aspect, fov) = (16.0 / 9.0, 73.650589f32);
        let v = custom_view_proj_3d(&cam, aspect, fov, 0.05, 5000.0, [0.0; 3]);
        let ndc = |p: Vec3| {
            let c = v.vp * p.extend(1.0);
            (c.truncate() / c.w, c.w)
        };
        let (ahead, w) = ndc(Vec3::new(0.0, 0.0, -10.0));
        assert!(w > 0.0 && ahead.x.abs() < 1e-6 && ahead.y.abs() < 1e-6 && ahead.z > 0.0 && ahead.z < 1.0, "{ahead:?}");
        assert!(ndc(Vec3::new(0.0, 0.0, -0.05)).0.z.abs() < 1e-5, "near plane at depth 0");
        assert!((ndc(Vec3::new(0.0, 0.0, -5000.0)).0.z - 1.0).abs() < 1e-5, "far plane at depth 1");
        assert!(ndc(Vec3::new(0.0, 0.0, 10.0)).1 <= 0.0, "behind the eye is clipped");
        // world up is screen up (Vulkan's y points down), world right is screen right
        let half = (fov.to_radians() * 0.5).tan() * 10.0;
        assert!((ndc(Vec3::new(0.0, half, -10.0)).0.y + 1.0).abs() < 1e-4, "fov is vertical: the top edge");
        assert!((ndc(Vec3::new(half * aspect, 0.0, -10.0)).0.x - 1.0).abs() < 1e-4, "aspect widens x: the right edge");
        assert!((v.eye - Vec3::ZERO).length() < 1e-6 && (v.right - Vec3::X).length() < 1e-6 && (v.up - Vec3::Y).length() < 1e-6);

        // a camera turned to look along +x, rolled about its view by its own up
        let cam = crate::scene::Camera { eye: [1.0, 2.0, 3.0], center: [11.0, 2.0, 3.0], up: [0.0, 1.0, 0.0] };
        let v = custom_view_proj_3d(&cam, aspect, fov, 0.05, 5000.0, [0.0; 3]);
        let c = v.vp * Vec4::new(6.0, 2.0, 3.0, 1.0);
        assert!(c.w > 0.0 && (c.x / c.w).abs() < 1e-5 && (c.y / c.w).abs() < 1e-5);
        assert!((v.right - Vec3::Z).length() < 1e-6 && (v.up - Vec3::Y).length() < 1e-6, "{:?} {:?}", v.right, v.up);
        // broken aspect or fov stay finite
        assert!(proj_3d(f32::NAN, f32::INFINITY, 0.05, 5000.0).to_cols_array().iter().all(|x| x.is_finite()));
        assert!(proj_3d(1.0, f32::NAN, 0.05, 5000.0).to_cols_array().iter().all(|x| x.is_finite()));
    }

    #[test]
    fn scene_3d_camera_shake_moves_eye_and_center_together() {
        let cam = crate::scene::Camera { eye: [0.4, 1.1, 9.0], center: [0.3, 1.0, -1.0], up: [0.02, 1.0, 0.0] };
        let shake = [0.03, -0.04, 0.05];
        let v0 = custom_view_proj_3d(&cam, 1.5, 60.0, 0.05, 5000.0, [0.0; 3]);
        let vs = custom_view_proj_3d(&cam, 1.5, 60.0, 0.05, 5000.0, shake);
        assert!((vs.eye - (v0.eye + Vec3::from(shake))).length() < 1e-6);
        // the whole view slides: every point moved with the shake lands where it was, so the look direction stays
        for p in [Vec3::new(0.3, 1.0, -1.0), Vec3::new(-2.0, 0.5, -30.0), Vec3::new(4.0, 3.0, 2.0)] {
            let a = v0.vp.project_point3(p);
            let b = vs.vp.project_point3(p + Vec3::from(shake));
            assert!((a - b).length() < 1e-4, "{a:?} vs {b:?}");
        }
        assert!((vs.right - v0.right).length() < 1e-6 && (vs.up - v0.up).length() < 1e-6);
    }

    #[test]
    fn scene_3d_camera_front_face_ignores_where_the_camera_turns() {
        let area = |vp: Mat4, a: Vec3, b: Vec3, c: Vec3| {
            let [a, b, c] = [a, b, c].map(|q| vp.project_point3(q));
            (b.x - a.x) * (c.y - a.y) - (c.x - a.x) * (b.y - a.y)
        };
        let (eye, center) = (Vec3::new(1.0, 2.0, 3.0), Vec3::new(11.0, 2.5, 1.0));
        let cam = crate::scene::Camera { eye: eye.to_array(), center: center.to_array(), up: [0.0, 1.0, 0.0] };
        let v = custom_view_proj_3d(&cam, 16.0 / 9.0, 70.0, 0.05, 5000.0, [0.0; 3]);
        // a triangle facing the eye winds on screen as the XY plane does in front of the unturned camera
        let p0 = eye + (center - eye).normalize() * 5.0;
        let turned = area(v.vp, p0, p0 + v.right, p0 + v.up);
        let flat = area(v.face, Vec3::new(0.0, 0.0, -5.0), Vec3::new(1.0, 0.0, -5.0), Vec3::new(0.0, 1.0, -5.0));
        assert!(turned != 0.0 && turned.signum() == flat.signum(), "{turned} {flat}");
        // so the 3D camera keeps the 2D-scene perspective camera's winding, and a mirrored output flips it
        let (cam_2d, _) = model_view_proj_3d([1920.0, 1080.0], [1920.0, 1080.0], 50.0, 1.0, [0.0; 3]);
        assert_eq!(front_face(v.face), front_face(cam_2d));
        let mirror = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
        assert_ne!(front_face(mirror * v.face), front_face(v.face));
        assert_eq!(persp_front_face(v.face, Mat4::IDENTITY, true), persp_front_face(cam_2d, Mat4::IDENTITY, true));
    }

    #[test]
    fn scene_3d_projection_shares_the_2d_scene_perspective_camera_conventions() {
        // model_view_proj_3d (2D scenes like 3437487219) is proj_3d over the visible region, near 5, behind a translation to the eye
        let (scene, out, fov) = ([1920.0, 1080.0], [2560.0, 1080.0], 50.0);
        let (cam, eye) = model_view_proj_3d(scene, out, fov, 1.0, [0.0; 3]);
        let s = (out[0] / scene[0]).max(out[1] / scene[1]);
        let (vw, vh) = (out[0] / s, out[1] / s);
        let want = proj_3d(vw / vh, fov, 5.0, 15000f32.max(eye.z + 1000.0)) * Mat4::from_translation(-eye);
        for (a, b) in cam.to_cols_array().iter().zip(want.to_cols_array()) {
            assert!((a - b).abs() <= 1e-6 * b.abs().max(1.0), "{cam:?} vs {want:?}");
        }
    }

    #[test]
    fn perspective_cameras_apply_3d_shake_offset_to_eye_and_target() {
        let scene = [1920.0, 1080.0];
        let out = [1920.0, 1080.0];
        let shake = [0.03, -0.04, 0.05];

        let (vp0, eye0) = model_view_proj(scene, out, 50.0, 1.0, [0.0; 2]);
        let (vp0_3d, eye0_3d) = model_view_proj_3d(scene, out, 50.0, 1.0, [0.0; 3]);
        assert_eq!(vp0, vp0_3d);
        assert_eq!(eye0, eye0_3d);

        let (vp_s, eye_s) = model_view_proj_3d(scene, out, 50.0, 1.0, shake);
        assert!((eye_s - (eye0 + Vec3::from(shake))).length() < 1e-5, "{eye_s:?} vs {eye0:?}");
        let base_c = vp0 * Vec4::new(960.0, 540.0, 0.0, 1.0);
        let shifted_c = vp_s * Vec4::new(960.0 + shake[0], 540.0 + shake[1], shake[2], 1.0);
        assert!((shifted_c.x / shifted_c.w).abs() < 1e-5 && (shifted_c.y / shifted_c.w).abs() < 1e-5);
        assert!((shifted_c.z / shifted_c.w - base_c.z / base_c.w).abs() < 1e-5);

        let x0 = Xform { origin: [960.0, 540.0, 0.0], scale: [1.0; 3], angle: 0.0, angles: [0.0; 3] };
        let xs = Xform { origin: [960.0 + shake[0], 540.0 + shake[1], shake[2]], scale: [1.0; 3], angle: 0.0, angles: [0.0; 3] };
        assert_eq!(persp_mvp(scene, out, 50.0, x0), persp_mvp_shaken(scene, out, 50.0, [0.0; 3], x0));
        let p0 = persp_mvp(scene, out, 50.0, x0) * Vec4::new(10.0, -20.0, 30.0, 1.0);
        let ps = persp_mvp_shaken(scene, out, 50.0, shake, xs) * Vec4::new(10.0, -20.0, 30.0, 1.0);
        assert!((p0.x / p0.w - ps.x / ps.w).abs() < 1e-5 && (p0.y / p0.w - ps.y / ps.w).abs() < 1e-5 && (p0.z / p0.w - ps.z / ps.w).abs() < 1e-5, "{p0:?} vs {ps:?}");
    }

    #[test]
    fn bloom_targets_are_quarter_eighth_and_eighth_of_the_frame() {
        assert_eq!(bloom_sizes(vk::Extent2D { width: 1920, height: 1080 }), [(480, 270), (240, 135), (240, 135)]);
        assert_eq!(bloom_sizes(vk::Extent2D { width: 3840, height: 2160 }), [(960, 540), (480, 270), (480, 270)]);
    }

    #[test]
    fn hdr_bloom_halves_the_frame_once_per_iteration() {
        let e = |width, height| vk::Extent2D { width, height };
        assert_eq!(hdr_bloom_sizes(e(1920, 1080), 8), [(960, 540), (480, 270), (240, 135), (120, 67), (60, 33), (30, 16), (15, 8), (7, 4)]);
        assert_eq!(hdr_bloom_sizes(e(1920, 1080), 3), [(960, 540), (480, 270), (240, 135)]);
        assert_eq!(hdr_bloom_sizes(e(1920, 1080), 20).len(), 8);
        assert_eq!(hdr_bloom_sizes(e(1920, 1080), 0), [(960, 540)]);
        assert_eq!(hdr_bloom_sizes(e(1920, 9), 8), [(960, 4), (480, 2), (240, 1)], "stops when the short side is one pixel");
        assert_eq!(hdr_bloom_sizes(e(1, 1), 8), [(1, 1)]);
    }

    #[test]
    fn hdr_bloom_strength_is_shared_over_the_scattered_levels() {
        let b = HdrBloom { strength: 2.0, threshold: 1.0, feather: 0.1, scatter: 1.619, iterations: 8, tint: [1.0, 0.5, 0.0] };
        let (blend, tint) = hdr_threshold(&b, 8);
        assert_eq!(blend, [1.0, 0.1]);
        let k = 2.0 / (1.619f32.powi(6) + 1.0);
        assert!((tint[0] - k).abs() < 1e-6 && (tint[1] - k / 2.0).abs() < 1e-6 && tint[2] == 0.0);
        assert_eq!(hdr_threshold(&b, 1).1[0], 1.0, "one or two levels: scatter^0 + 1");
        assert_eq!(hdr_threshold(&b, 2).1[0], 1.0);
    }

    #[test]
    fn layer_brightness_is_part_of_the_color_in_hdr_scenes() {
        assert_eq!(layer_color([0.5, 1.0, 0.25], 1.0, 2.0, 0.5, false), ([0.5, 1.0, 0.25], [0.5, 1.0, 0.25, 0.5]));
        assert_eq!(layer_color([0.5, 1.0, 0.25], 1.0, 2.0, 0.5, true), ([1.0, 2.0, 0.5], [1.0, 2.0, 0.5, 0.5]));
        assert_eq!((layer_brightness(2.0, false), layer_brightness(2.0, true)), (1.0, 2.0));
    }

    #[test]
    fn hdr_bloom_passes_go_down_then_add_back_up() {
        let p = hdr_passes(4);
        assert_eq!(p.iter().map(|p| (p.src, p.dst, p.scale, p.mode)).collect::<Vec<_>>(), [(0, 0, 1.0, 0.0), (1, 1, 2.0, 1.0), (2, 2, 4.0, 1.0), (3, 3, 8.0, 1.0), (4, 2, 8.0, 3.0), (3, 1, 4.0, 3.0), (2, 0, 2.0, 2.0)]);
        assert_eq!(hdr_passes(1).len(), 1);
    }

    #[test]
    fn scene_corners_map_to_clip() {
        let m = cover([1920.0, 1080.0], [1920.0, 1080.0]);
        assert_eq!(m * Vec4::new(0.0, 0.0, 0.0, 1.0), Vec4::new(-1.0, 1.0, 0.0, 1.0));
        assert_eq!(m * Vec4::new(1920.0, 1080.0, 0.0, 1.0), Vec4::new(1.0, -1.0, 0.0, 1.0));
        let p = cover([1080.0, 1920.0], [1920.0, 1080.0]) * Vec4::new(1080.0, 960.0, 0.0, 1.0);
        assert!((p.x - 1.0).abs() < 1e-5 && p.y.abs() < 1e-5);
    }

    fn rect(x: i32, y: i32, w: u32, h: u32) -> vk::Rect2D {
        vk::Rect2D { offset: vk::Offset2D { x, y }, extent: vk::Extent2D { width: w, height: h } }
    }

    #[test]
    fn place_keeps_fill_fit_and_stretch_at_default_alignment() {
        let (scene, wide, tall) = ([1920.0, 1080.0], [2560.0, 1080.0], [1080.0, 1920.0]);
        for (mode, out, old_out, old_rect) in [
            (Scaling::Fill, wide, wide, rect(0, 0, 2560, 1080)),
            (Scaling::Fill, tall, tall, rect(0, 0, 1080, 1920)),
            (Scaling::Stretch, wide, scene, rect(0, 0, 2560, 1080)),
            (Scaling::Fit, wide, [1920.0, 1080.0], rect(320, 0, 1920, 1080)),
            (Scaling::Fit, tall, [1080.0, 608.0], rect(0, 656, 1080, 608)),
            (Scaling::Fit, scene, scene, rect(0, 0, 1920, 1080)),
        ] {
            let (o, r, n) = place(mode, Align::default(), scene, out);
            assert_eq!(r, old_rect, "{mode:?} {out:?}");
            let (new, old) = ((n * cover(scene, o)).to_cols_array(), cover(scene, old_out).to_cols_array());
            assert!(new.iter().zip(old).all(|(a, b)| (a - b).abs() < 2e-3), "{mode:?} {out:?} {new:?} {old:?}");
        }
    }

    #[test]
    fn image_rect_follows_wallpaper_engine_alignment() {
        let (scene, wide, tall) = ([1920.0, 1080.0], [2560.0, 1080.0], [1080.0, 1920.0]);
        let a = |pos: f32, x: f32, y: f32, zoom: f32| Align { pos, x, y, zoom };
        let close = |got: [f32; 4], want: [f32; 4]| assert!(got.iter().zip(want).all(|(g, w)| (g - w).abs() < 0.05), "{got:?} != {want:?}");
        close(image_rect(Scaling::Fit, a(0.0, 0.5, 0.5, 1.0), scene, wide), [0.0, 0.0, 1920.0, 1080.0]);
        close(image_rect(Scaling::Fit, a(1.0, 0.5, 0.5, 1.0), scene, wide), [640.0, 0.0, 2560.0, 1080.0]);
        close(image_rect(Scaling::Fit, a(0.0, 0.5, 0.5, 1.0), scene, tall), [0.0, 0.0, 1080.0, 607.5]);
        close(image_rect(Scaling::Fill, a(0.0, 0.5, 0.5, 1.0), scene, tall), [-2333.33, 0.0, 1080.0, 1920.0]);
        close(image_rect(Scaling::Fill, a(0.0, 0.5, 0.5, 1.0), scene, wide), [0.0, 0.0, 2560.0, 1440.0]);
        close(image_rect(Scaling::Center, a(0.5, 0.0, 0.0, 1.0), scene, wide), [0.0, 0.0, 1920.0, 1080.0]);
        close(image_rect(Scaling::Center, a(0.5, 0.0, 0.0, 1.0), scene, tall), [0.0, 0.0, 1920.0, 1080.0]);
        close(image_rect(Scaling::Center, a(0.5, 0.0, 1.0, 1.0), scene, tall), [0.0, 840.0, 1920.0, 1920.0]);
        close(image_rect(Scaling::Free, Align::default(), scene, wide), [320.0, 0.0, 2240.0, 1080.0]);
        close(image_rect(Scaling::Free, a(0.5, 0.5, 0.5, 0.0), scene, wide), [1220.0, 506.25, 1340.0, 573.75]);
        close(image_rect(Scaling::Free, a(0.5, 0.0, 0.5, 1.0), scene, wide), [-1920.0, 0.0, 0.0, 1080.0]);
        close(image_rect(Scaling::Free, a(0.5, 0.5, 0.0, 1.0), scene, wide), [320.0, -1080.0, 2240.0, 0.0]);
        assert_eq!(place(Scaling::Free, a(0.5, 0.5, 0.5, 0.0), scene, wide).1, rect(1220, 506, 120, 68));
        assert_eq!(place(Scaling::Free, a(0.5, 0.0, 0.5, 1.0), scene, wide).1.extent.width, 1);
    }

    #[test]
    fn parallax_camera_follows_the_pointer_with_influence_and_delay() {
        let size = [2480.0, 1396.0];
        assert_eq!(parallax_step([0.0, 0.0], [0.5, 0.5], size, [0.5, 0.0, 0.5], 0.016), [1240.0, 698.0]);
        assert_eq!(parallax_step([0.0, 0.0], [1.0, 0.0], size, [0.5, 0.0, 0.5], 0.016), [1860.0, 1047.0]);
        let c = parallax_step([1240.0, 698.0], [1.0, 0.5], size, [0.5, 0.1, 1.0], 0.016);
        assert!((c[0] - (1240.0 + 1240.0 * (1.0 - 0.1 / 3.0) * 0.16)).abs() < 0.01 && c[1] == 698.0, "{c:?}");
        assert_eq!(parallax_step([0.0, 0.0], [1.0, 1.0], size, [0.5, 3.0, 1.0], 10.0), [0.0, 0.0]);
        assert_eq!(parallax_step([0.0, 0.0], [2.0, -1.0], size, [0.5, 0.0, 1.0], 0.016), [2480.0, 1396.0]);
    }

    #[test]
    fn parallax_offset_is_root_distance_from_camera_times_amount_and_depth() {
        let o = parallax_offset([1445.0, 307.0], [1240.0, 698.0], 0.5, [0.1, 0.2]);
        assert!((o[0] - 10.25).abs() < 1e-4 && (o[1] + 39.1).abs() < 1e-4, "{o:?}");
        assert_eq!(parallax_offset([1445.0, 307.0], [1240.0, 698.0], 0.5, [0.0, 0.0]), [0.0, 0.0]);
    }

    #[test]
    fn refit_keeps_each_target_scale_when_text_resizes() {
        let (mut w, mut h) = (4, 4);
        refit(&mut w, &mut h, [4, 4], [872, 302]);
        assert_eq!((w, h), (872, 302));
        let (mut w, mut h) = (436, 91);
        refit(&mut w, &mut h, [872, 182], [872, 302]);
        assert_eq!((w, h), (436, 151));
    }

    #[test]
    fn scene_auto_projection_matches_we_ortho_flag_and_area_rule() {
        use serde_json::json;
        let fallback = [1920.0, 1080.0];
        for persp in [
            json!({}),
            json!({"general": {}}),
            json!({"general": {"orthogonalprojection": null}}),
            json!({"general": {"orthogonalprojection": false}}),
            json!({"general": {"orthogonalprojection": {"width": 1920}}}),
            json!({"general": {"orthogonalprojection": {"width": "1920", "height": 1080}}}),
            json!({"general": {"orthogonalprojection": {"width": 0, "height": 1080}}}),
            json!({"general": {"orthogonalprojection": {"width": 1920, "height": 0}}}),
            json!({"general": {"orthogonalprojection": {"width": 0.5, "height": 1080}}}),
        ] {
            let (is_persp, sz) = scene_auto_projection(&persp, fallback);
            assert!(is_persp, "{persp}");
            assert_eq!(sz, fallback);
            assert!(TextureResolution::Auto.should_halve_for(sz, [1280.0, 720.0], is_persp), "{persp}");
            assert!(!TextureResolution::Auto.should_halve_for(sz, [1920.0, 1080.0], is_persp), "{persp}");
        }
        let auto_ortho = json!({"general": {"orthogonalprojection": {"auto": true, "width": 3840, "height": 2160}}});
        assert_eq!(scene_auto_projection(&auto_ortho, fallback), (false, [0.0, 0.0]));
        assert!(!TextureResolution::Auto.should_halve_for([0.0, 0.0], [640.0, 360.0], false));

        let uhd_ortho = json!({"general": {"orthogonalprojection": {"width": 3840.9, "height": 2160.2, "auto": false}}});
        assert_eq!(scene_auto_projection(&uhd_ortho, fallback), (false, [3840.0, 2160.0]));
        assert!(TextureResolution::Auto.should_halve_for([3840.0, 2160.0], [1920.0, 1080.0], false));
        assert!(!TextureResolution::Auto.should_halve_for([3840.0, 2160.0], [3840.0, 2160.0], false));

        let fhd_ortho = json!({"general": {"orthogonalprojection": {"width": 1920, "height": 1080}}});
        assert_eq!(scene_auto_projection(&fhd_ortho, fallback), (false, [1920.0, 1080.0]));
        assert!(!TextureResolution::Auto.should_halve_for([1920.0, 1080.0], [1280.0, 720.0], false));
    }

    #[test]
    fn texture_resolution_preserves_luts_masks_morph_slots_and_uv_space() {
        for kept in [
            "materials/lut/neutral.tex",
            "materials/lut/lutx32_amber.tex",
            "materials/masks/Universe_mask_806e3b20.tex",
            "materials/workshop/2125458920/shake_mask_glitch3.tex",
            "materials\\masks\\tint.tex",
            "materials/mask.tex",
            "materials/mask_edge.tex",
            "materials/layer_morph_map.tex",
        ] {
            assert!(keep_full_texture_path(kept), "{kept}");
        }
        for eligible in [
            "materials/flute_girl.tex",
            "materials/absolute_sky.tex",
            "materials/SOLOLEVELING.tex",
            "materials/v2-ebb156a92e48bee237c074286358a999_r.tex",
            "materials/workshop/2562725207/particle/Flare_01.tex",
        ] {
            assert!(!keep_full_texture_path(eligible), "{eligible}");
        }
        assert!(is_morph_slot("genericimage3", 5));
        assert!(is_morph_slot("genericimage4", 5));
        assert!(is_morph_slot("clippingmaskimage4", 5));
        assert!(!is_morph_slot("genericimage4", 0));
        assert!(!is_morph_slot("effects/blur", 5));

        assert_eq!(texture_uv_and_res(0, 4096, 4096, 4096, 4096, 3840.0, 2160.0), ([0.0, 0.0, 0.9375, 0.52734375], [4096.0, 4096.0, 3840.0, 2160.0]));
        assert_eq!(texture_uv_and_res(1, 2048, 2048, 4096, 4096, 3840.0, 2160.0), ([0.0, 0.0, 0.9375, 0.52734375], [2048.0, 2048.0, 1920.0, 1080.0]));
        assert_eq!(texture_uv_and_res(1, 1920, 1080, 3840, 2160, 3840.0, 2160.0), ([0.0, 0.0, 1.0, 1.0], [1920.0, 1080.0, 1920.0, 1080.0]));
        let (uv, res) = texture_uv_and_res(1, 500, 350, 1001, 701, 1000.0, 700.0);
        assert!((uv[2] - 1000.0 / 1001.0).abs() < 1e-6 && (uv[3] - 700.0 / 701.0).abs() < 1e-6);
        assert!((res[2] / res[0] - uv[2]).abs() < 1e-6 && (res[3] / res[1] - uv[3]).abs() < 1e-6);
    }

    #[test]
    fn rgba_mips_box_filter_down_to_one_pixel() {
        let px = [[0, 0, 0, 0], [255, 255, 255, 255], [255, 0, 0, 255], [0, 0, 255, 255]].concat();
        let m = rgba_mips(2, 2, &px);
        assert_eq!(m.len(), 2);
        assert_eq!(m[1], vec![128, 64, 128, 191]);
        assert_eq!(rgba_mips(5, 3, &[9; 60]).iter().map(|l| l.len() / 4).collect::<Vec<_>>(), vec![15, 2, 1]);
        assert_eq!(mip_count(2781, 1308), 12);
        assert_eq!(mip_count(1, 1), 1);
    }

    #[test]
    fn mip_map_info_and_screen_uniform_and_reflection_tex_routing() {
        assert_eq!(mip_count(1920, 1080), 11);
        assert_eq!(mip_map_info(mip_count(1920, 1080)), 10.0);
        assert_eq!(mip_map_info(1), 0.0);
        assert_eq!(mip_map_info(0), 0.0);

        assert_eq!(builtin_render_target_ref("_rt_FullFrameBuffer"), Some(TexRef::FullFb));
        assert_eq!(builtin_render_target_ref("_rt_MipMappedFrameBuffer"), Some(TexRef::MipMappedFb));
        assert_eq!(builtin_render_target_ref("_rt_Reflection"), Some(TexRef::Reflection));
        assert_eq!(builtin_render_target_ref("_rt_shadowAtlas"), Some(TexRef::ShadowAtlas));
        assert_eq!(builtin_render_target_ref(shader::RAW_ATLAS), Some(TexRef::ShadowAtlasRaw));
        assert_eq!(builtin_render_target_ref("_rt_QuarterCompoBuffer1"), None);

        let s = screen_uniform(1920, 1080);
        assert_eq!(s[0], 1920.0);
        assert_eq!(s[1], 1080.0);
        assert!((s[2] - 1920.0 / 1080.0).abs() < 1e-6);
        let degen = screen_uniform(0, 0);
        assert!(degen.iter().all(|v| v.is_finite() && *v > 0.0), "{degen:?}");

        let rect = vk::Rect2D {
            offset: vk::Offset2D { x: 10, y: 20 },
            extent: vk::Extent2D { width: 1280, height: 720 },
        };
        let (src, dst) = reflection_blit_offsets(rect, 1280, 720);
        assert_eq!((src[0].x, src[0].y, src[1].x, src[1].y), (10, 20, 1290, 740));
        assert_eq!((dst[0].x, dst[0].y, dst[1].x, dst[1].y), (0, 720, 1280, 0));

        assert_eq!(capture_old_layout(false), vk::ImageLayout::UNDEFINED);
        assert_eq!(capture_old_layout(true), vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);

        // Tiny uniformly scaled rotated models (det = 1e-12) must keep their normal rotation,
        // while singular/zero-scale transforms fall back cleanly to identity.
        let tiny_rot = Mat4::from_rotation_z(std::f32::consts::FRAC_PI_2) * Mat4::from_scale(Vec3::splat(1e-4));
        let nm = normal_matrix(tiny_rot);
        assert!((nm * Vec3::X - Vec3::Y).length() < 1e-5, "tiny uniform scale lost rotation: {nm:?}");
        assert_eq!(normal_matrix(Mat4::from_scale(Vec3::ZERO)), glam::Mat3::IDENTITY);
    }

    #[test]
    fn reflective_2d_vp_gives_meaningful_normal_offset_and_valid_depth() {
        let scene = [1920.0, 1080.0];
        let straight = cover(scene, scene);
        let vp_straight = reflective_ortho_vp(straight, scene);
        let n_flat = Vec3::Z;
        let n_tilt = Vec3::new(10.0f32.to_radians().sin(), 0.0, 10.0f32.to_radians().cos());
        let d_flat = (glam::Mat3::from_mat4(vp_straight) * n_flat).normalize();
        let d_tilt = (glam::Mat3::from_mat4(vp_straight) * n_tilt).normalize();
        assert!(d_flat.x.abs() < 1e-6 && d_flat.y.abs() < 1e-6, "flat normal must not displace: {d_flat:?}");
        assert!(d_tilt.x.abs() > 0.5, "10-deg normal tilt should displace strongly (not squashed by z=1): {d_tilt:?}");
        let clip_center = vp_straight * Vec4::new(960.0, 540.0, 0.0, 1.0);
        assert!((0.0..=1.0).contains(&clip_center.z), "straight clip z out of [0,1]: {clip_center:?}");
        // Parallax translation in `raw_vp = cover * par` must be preserved identically in XY, and Z matches `ortho_depth()`.
        let par = Mat4::from_translation(Vec3::new(120.0, -60.0, 0.0));
        let par_vp = straight * par;
        let rvp_par = reflective_ortho_vp(par_vp, scene);
        let p_world = Vec4::new(960.0, 540.0, 0.0, 1.0);
        let c_ref = flat_view(par_vp) * p_world;
        let c_got = rvp_par * p_world;
        assert!((c_got.x - c_ref.x).abs() < 1e-6 && (c_got.y - c_ref.y).abs() < 1e-6, "parallax XY lost: {c_got:?} vs {c_ref:?}");
        assert!((rvp_par - ortho_depth() * par_vp).abs_diff_eq(Mat4::ZERO, 1e-6), "straight reflective vp must match ortho_depth() * par_vp");

        // Tipped 2D camera (pitched 30 deg) on both 1080p and 4K keeps z in [0, 1] and preserves non-zero normal Z.
        for sc in [[1920.0, 1080.0], [3840.0, 2160.0]] {
            let cam = scene::Camera::new([sc[0] * 0.5, sc[1] * 0.5 - 300.0, 500.0], [sc[0] * 0.5, sc[1] * 0.5, 0.0], [0.0, 1.0, 0.0]).unwrap();
            let turn = ViewTurn::of(&cam).expect("pitched camera is tipped");
            let tipped_vp = cover(sc, sc) * turned_scene_camera(sc, 1.0, Some(&turn), [0.0, 0.0]);
            assert!(is_tipped(&tipped_vp));
            let rvp = reflective_ortho_vp(tipped_vp, sc);
            let dt = (glam::Mat3::from_mat4(rvp) * n_tilt).normalize();
            assert!(
                dt.truncate().length() > 0.5 && dt.x.abs() > 0.1 && dt.z.abs() > 0.1,
                "tipped normal must stay 3D and displace strongly in XY: {dt:?}"
            );
            for (x, y) in [(0.0, 0.0), (sc[0], 0.0), (0.0, sc[1]), (sc[0], sc[1])] {
                let c = rvp * Vec4::new(x, y, 0.0, 1.0);
                assert!((0.0..=1.0).contains(&c.z), "tipped clip z out of [0,1] for {sc:?} corner ({x},{y}): {c:?}");
            }
        }
    }

    #[test]
    fn reflection_prelighting_and_snapshot_tracker_dirty_transitions() {
        assert!(should_use_prelighting(0, false, false, &PassDst::Scratch(1920, 1080, 0), true, false, "genericimage4"));
        assert!(should_use_prelighting(0, false, false, &PassDst::Scratch(1920, 1080, 0), true, false, "shaders/genericimage2"));
        assert!(!should_use_prelighting(0, false, false, &PassDst::Scene, true, false, "genericimage4"));
        assert!(!should_use_prelighting(1, false, false, &PassDst::Scratch(1920, 1080, 0), true, false, "genericimage4"));
        assert!(!should_use_prelighting(0, true, false, &PassDst::Scratch(1920, 1080, 0), true, false, "generic4"));
        assert!(!should_use_prelighting(0, false, true, &PassDst::Scratch(1920, 1080, 0), true, false, "genericimage4"));
        assert!(!should_use_prelighting(0, false, false, &PassDst::Scratch(1920, 1080, 0), false, false, "genericimage4"));
        assert!(!should_use_prelighting(0, false, false, &PassDst::Scratch(1920, 1080, 0), true, true, "genericimage4"));

        let mut tr = SnapshotTracker::default();
        // Start of frame: first reflective layer must capture.
        assert!(tr.needs_capture(10));
        tr.mark_captured(10);
        // Sibling submesh of the same model (same draw_key) reuses the snapshot even after submesh 0 draws to scene.
        tr.on_scene_write(10, true);
        assert!(!tr.needs_capture(10));
        // Distinct back-to-back reflective layer (draw_key 20) MUST recapture so it sees layer 10's output.
        assert!(tr.needs_capture(20));
        tr.mark_captured(20);
        tr.on_scene_write(20, true);
        assert!(!tr.needs_capture(20));
        // Intervening non-reflective scene draw invalidates even for the same key.
        tr.on_scene_write(30, false);
        assert!(tr.needs_capture(20));
        assert!(tr.needs_capture(10));
    }

    #[test]
    fn scene_passes_build_mips_for_every_scratch_input() {
        let mut slots: [Option<TexRef>; super::FX_SLOTS] = Default::default();
        (slots[0], slots[2], slots[3]) = (Some(TexRef::Named("_rt_QuarterCompoBuffer1".into(), 960, 540, vk::Format::B8G8R8A8_UNORM)), Some(TexRef::Scratch(3840, 2160, 0)), Some(TexRef::Scratch(3840, 2160, 0)));
        assert_eq!(scene_scratch(&PassDst::Scene, &slots), vec![(3840, 2160, 0)]);
        assert!(scene_scratch(&PassDst::Scratch(3840, 2160, 1), &slots).is_empty());
    }

    #[test]
    fn screen_footprint_measures_the_drawn_quad_in_pixels() {
        let vp = cover([3840.0, 2160.0], [1920.0, 1080.0]);
        let m = vp * Mat4::from_translation(Vec3::new(500.0, 400.0, 0.0)) * Mat4::from_rotation_z(0.3) * Mat4::from_scale(Vec3::new(540.0, 82.0, 1.0));
        let f = screen_footprint(m, [1920.0, 1080.0]);
        assert!((f[0] - 270.0).abs() < 0.01 && (f[1] - 41.0).abs() < 0.01, "{f:?}");
    }

    #[test]
    fn cursor_events_enter_leave_and_capture_the_pressed_layer() {
        let mut c = Cursor::default();
        assert_eq!(cursor_events(&mut c, &[1], false, true), vec![("cursorEnter", 1), ("cursorMove", 1)]);
        assert_eq!(cursor_events(&mut c, &[1], true, false), vec![("cursorDown", 1)]);
        assert_eq!(cursor_events(&mut c, &[], true, true), vec![("cursorLeave", 1), ("cursorMove", 1)]);
        assert_eq!(cursor_events(&mut c, &[], false, false), vec![("cursorUp", 1)]);
        assert_eq!(cursor_events(&mut c, &[2], true, true), vec![("cursorEnter", 2), ("cursorMove", 2), ("cursorDown", 2)]);
        assert_eq!(cursor_events(&mut c, &[2], false, false), vec![("cursorUp", 2), ("cursorClick", 2)]);
        assert_eq!(cursor_events(&mut c, &[2], false, false), vec![]);
        assert_eq!(cursor_events(&mut c, &[3, 2], true, false), vec![("cursorEnter", 3), ("cursorDown", 3), ("cursorDown", 2)]);
        assert_eq!(cursor_events(&mut c, &[3], false, false), vec![("cursorLeave", 2), ("cursorUp", 3), ("cursorClick", 3), ("cursorUp", 2)]);
    }

    #[test]
    fn insets_measure_the_hidden_scene_and_anchors_follow_the_visible_edges() {
        let ins = |mode, out: [f32; 2]| {
            let (sz, _, n) = place(mode, Align::default(), [1920.0, 1080.0], out);
            scene_insets([1920.0, 1080.0], sz, n)
        };
        let close = |a: [f32; 4], b: [f32; 4]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.01);
        assert!(close(ins(Scaling::Fill, [2560.0, 1080.0]), [0.0, 135.0, 0.0, 135.0]), "{:?}", ins(Scaling::Fill, [2560.0, 1080.0]));
        assert!(close(ins(Scaling::Fit, [2560.0, 1080.0]), [0.0; 4]), "{:?}", ins(Scaling::Fit, [2560.0, 1080.0]));
        let (sz, _, n) = place(Scaling::Fill, Align { pos: 0.0, ..Align::default() }, [1920.0, 1080.0], [2560.0, 1080.0]);
        assert!(close(scene_insets([1920.0, 1080.0], sz, n), [0.0, 0.0, 0.0, 270.0]), "{:?}", scene_insets([1920.0, 1080.0], sz, n));
        assert!(close(ins(Scaling::Fill, [1920.0, 1080.0]), [0.0; 4]));
        let i = [10.0, 20.0, 30.0, 40.0];
        assert_eq!(anchor_offset("none", i), [0.0, 0.0]);
        assert_eq!(anchor_offset("topleft", i), [10.0, -20.0]);
        assert_eq!(anchor_offset("top", i), [-10.0, -20.0]);
        assert_eq!(anchor_offset("topright", i), [-30.0, -20.0]);
        assert_eq!(anchor_offset("left", i), [10.0, 10.0]);
        assert_eq!(anchor_offset("center", i), [-10.0, 10.0]);
        assert_eq!(anchor_offset("right", i), [-30.0, 10.0]);
        assert_eq!(anchor_offset("bottomleft", i), [10.0, 40.0]);
        assert_eq!(anchor_offset("bottom", i), [-10.0, 40.0]);
        assert_eq!(anchor_offset("bottomright", i), [-30.0, 40.0]);
    }

    #[test]
    fn cursor_world_inverts_the_scene_projection() {
        let w = cursor_world([0.0, 0.0], [1920.0, 1080.0], [1920.0, 1080.0], Mat4::IDENTITY);
        assert!((w[0]).abs() < 1e-3 && (w[1] - 1080.0).abs() < 1e-3, "{w:?}");
        let w = cursor_world([0.5, 0.5], [1920.0, 1080.0], [1920.0, 1080.0], Mat4::IDENTITY);
        assert!((w[0] - 960.0).abs() < 1e-3 && (w[1] - 540.0).abs() < 1e-3, "{w:?}");
        let w = cursor_world([0.0, 0.0], [1920.0, 1080.0], [2560.0, 1080.0], Mat4::IDENTITY);
        assert!((w[0]).abs() < 1e-3 && (w[1] - 945.0).abs() < 1e-3, "{w:?}");
        let w = cursor_world([0.0, 0.5], [1920.0, 1080.0], [1920.0, 1080.0], Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0)));
        assert!((w[0] - 1920.0).abs() < 1e-3 && (w[1] - 540.0).abs() < 1e-3, "{w:?}");
    }

    #[test]
    fn layer_hit_test_handles_scale_and_rotation() {
        let m = Mat4::from_translation(Vec3::new(100.0, 100.0, 0.0));
        assert_eq!(layer_local([110.0, 95.0], m, [40.0, 20.0]), Some([10.0, -5.0]));
        assert_eq!(layer_local([125.0, 100.0], m, [40.0, 20.0]), None);
        let r = m * Mat4::from_rotation_z(std::f32::consts::FRAC_PI_2);
        let l = layer_local([100.0, 108.0], r, [20.0, 4.0]).unwrap();
        assert!((l[0] - 8.0).abs() < 1e-4 && l[1].abs() < 1e-4, "{l:?}");
        assert_eq!(layer_local([108.0, 100.0], r, [20.0, 4.0]), None);
    }

    #[test]
    fn pointer_maps_into_the_drawn_rect_with_y_from_the_top() {
        assert_eq!(pointer_uv([960.0, 270.0], rect(0, 0, 1920, 1080)), [0.5, 0.25]);
        assert_eq!(pointer_uv([320.0, 1080.0], rect(320, 0, 1920, 1080)), [0.0, 1.0]);
        assert_eq!(pointer_uv([0.0, 0.0], rect(320, 0, 1920, 1080)), [-320.0 / 1920.0, 0.0]);
    }

    #[test]
    fn edge_blits_stretch_the_outer_pixels_into_the_bars() {
        let full = vk::Extent2D { width: 2560, height: 1080 };
        assert_eq!(edge_blits(full, rect(320, 0, 1920, 1080)), vec![([320, 0, 321, 1080], [0, 0, 320, 1080]), ([2239, 0, 2240, 1080], [2240, 0, 2560, 1080])]);
        let tall = vk::Extent2D { width: 1080, height: 1920 };
        assert_eq!(edge_blits(tall, rect(0, 656, 1080, 608)), vec![([0, 656, 1080, 657], [0, 0, 1080, 656]), ([0, 1263, 1080, 1264], [0, 1264, 1080, 1920])]);
        assert!(edge_blits(full, rect(0, 0, 2560, 1080)).is_empty());
    }

    #[test]
    fn edge_strip_fits_bars_on_all_four_sides() {
        // free scaling zoomed out: bars on every side (a 2 px strip lost the GPU device)
        let full = vk::Extent2D { width: 1920, height: 1080 };
        let blits = edge_blits(full, rect(900, 500, 120, 68));
        let (size, at) = strip_layout(&blits);
        assert_eq!((blits.len(), size), (4, [122, 68]));
        let boxes: Vec<[i32; 4]> = blits.iter().zip(&at).map(|((b, _), p)| [p[0], p[1], p[0] + b[2] - b[0], p[1] + b[3] - b[1]]).collect();
        for (i, a) in boxes.iter().enumerate() {
            assert!(a[0] >= 0 && a[1] >= 0 && a[2] <= size[0] as i32 && a[3] <= size[1] as i32, "{a:?} outside {size:?}");
            assert!(boxes[i + 1..].iter().all(|b| a[2] <= b[0] || b[2] <= a[0] || a[3] <= b[1] || b[3] <= a[1]), "{a:?} overlaps");
        }
        // one axis keeps the old 2 px strip
        assert_eq!(strip_layout(&edge_blits(vk::Extent2D { width: 2560, height: 1080 }, rect(320, 0, 1920, 1080))).0, [2, 1080]);
        assert_eq!(strip_layout(&edge_blits(vk::Extent2D { width: 1080, height: 1920 }, rect(0, 656, 1080, 608))).0, [1080, 2]);
    }

    #[test]
    fn perspective_maps_center_and_top_edge() {
        let x = Xform { origin: [960.0, 540.0, 0.0], scale: [1.0; 3], angle: 0.0, angles: [0.0; 3] };
        let m = persp_mvp([1920.0, 1080.0], [1920.0, 1080.0], 50.0, x);
        let c = m * Vec4::new(0.0, 0.0, 0.0, 1.0);
        assert!(c.x.abs() < 1e-5 && c.y.abs() < 1e-5 && c.z > 0.0 && c.z < c.w);
        let half_h = 1000.0 * (25.0f32.to_radians()).tan();
        let top = m * Vec4::new(0.0, half_h, 0.0, 1.0);
        assert!((top.y / top.w + 1.0).abs() < 1e-4, "top ndc y={}", top.y / top.w);
    }

    #[test]
    fn ubo_field_slice_packs_std140() {
        let mut buf = [0u8; 32];
        let fld = UboField { name: "g_Time".into(), ty: UniformTy::Float, offset: 8, size: 4, stride: 4 };
        write_field_slice(&mut buf, &fld, &[3.5]);
        assert_eq!(f32::from_ne_bytes(buf[8..12].try_into().unwrap()), 3.5);
    }

    #[test]
    fn broken_effect_is_dropped_and_layer_still_builds() {
        let mut built = vec![];
        let (r, skipped) = retry_without_failing_effects(&["blur", "sharpen", "tint"], |fx| {
            built.push(fx.to_vec());
            match fx.iter().position(|f| *f == "sharpen") {
                Some(i) => Err(Box::new(EffectFailed { fx: i, msg: "glslc failed".into() })),
                None => Ok(()),
            }
        });
        assert!(r.is_ok());
        assert_eq!(built.last().unwrap(), &["blur", "tint"]);
        assert_eq!(skipped.len(), 1);
        let (r, _) = retry_without_failing_effects(&["blur"], |_| Err("texture missing".into()));
        assert!(r.is_err());
    }

    #[test]
    fn effect_declared_fbos_are_render_targets() {
        let fbos = std::collections::HashMap::from([("_downscaled1".to_string(), 4u32)]);
        assert!(is_render_target("_downscaled1", &fbos));
        assert!(is_render_target("_rt_HalfCompoBuffer1", &fbos));
        assert!(!is_render_target("materials/noise.png", &fbos));
    }

    #[test]
    fn model_camera_matches_the_2d_camera_at_z0() {
        let scene = [7680.0, 4320.0];
        // and it follows the ortho camera's zoom and shake, as wallpaper64.exe derives it from the visible region
        for (out, zoom, shake) in [([1920.0, 1080.0], 1.0, [0.0; 2]), ([1024.0, 1024.0], 1.0, [0.0; 2]), ([1080.0, 1920.0], 1.0, [0.0; 2]), ([1920.0, 1080.0], 1.6, [40.0, -25.0])] {
            let (vp, _) = model_view_proj(scene, out, 21.0, zoom, shake);
            let flat = cover(scene, out) * scene_camera(scene, zoom, shake);
            for p in [Vec3::new(3840.0, 2160.0, 0.0), Vec3::new(100.0, 4000.0, 0.0), Vec3::new(7000.0, 300.0, 0.0)] {
                let c = vp * p.extend(1.0);
                let f = flat * p.extend(1.0);
                assert!((c.x / c.w - f.x).abs() < 1e-4 && (c.y / c.w - f.y).abs() < 1e-4, "{out:?} {p}");
            }
        }
    }

    #[test]
    fn model_camera_sits_where_its_fov_fills_the_view_with_wallpaper_engines_depth_range() {
        let (vp, eye) = model_view_proj([7680.0, 4320.0], [1920.0, 1080.0], 21.0, 1.0, [0.0; 2]);
        let d = 2160.0 / 10.5f32.to_radians().tan();
        assert!((eye - Vec3::new(3840.0, 2160.0, d)).length() < 1e-2, "{eye}");
        let depth = |z: f32| {
            let c = vp * Vec4::new(3840.0, 2160.0, d - z, 1.0);
            c.z / c.w
        };
        assert!(depth(5.0).abs() < 1e-4);
        assert!((depth(15000.0) - 1.0).abs() < 1e-4);
        let (vp, eye) = model_view_proj([1920.0, 1080.0], [1920.0, 1080.0], 2.0, 1.0, [0.0; 2]);
        let c = vp * Vec4::new(960.0, 540.0, eye.z - (eye.z + 1000.0), 1.0);
        assert!((c.z / c.w - 1.0).abs() < 1e-4);
    }

    #[test]
    fn front_face_follows_the_drawn_winding() {
        let (vp, _) = model_view_proj([1920.0, 1080.0], [1920.0, 1080.0], 50.0, 1.0, [0.0; 2]);
        assert_eq!(front_face(vp), vk::FrontFace::COUNTER_CLOCKWISE);
        assert_eq!(front_face(Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0)) * vp), vk::FrontFace::CLOCKWISE);
    }

    const PLAIN: ShadowMaps = ShadowMaps { quality: ShadowQuality::Medium, pcss: false, max_side: 4096 };

    #[test]
    fn the_shadow_settings_pick_the_shader_and_the_atlas() {
        let lights = [LightKind::Spot, LightKind::Directional].map(shadowed_light);
        let combos = |lights: &[Light], quality, pcss| {
            // a material cannot turn soft shadows on by itself
            let mut c = BTreeMap::from([("SHADOW_PCSS_ENABLED".to_string(), 1)]);
            add_light_combos(lights, &ShadowMaps { quality, pcss, max_side: 4096 }, &mut c);
            ["LIGHTS_SHADOW_MAPPING", "LIGHTS_SHADOW_MAPPING_QUALITY", "SHADOW_PCSS_ENABLED"].map(|k| c.get(k).copied())
        };
        for (quality, n, soft) in [(ShadowQuality::Low, 1, None), (ShadowQuality::Medium, 2, None), (ShadowQuality::High, 3, Some(1)), (ShadowQuality::Ultra, 4, Some(1))] {
            assert_eq!(combos(&lights, quality, true), [Some(1), Some(n), soft]);
            assert_eq!(combos(&lights, quality, false), [Some(1), Some(n), None]);
        }
        // off: the lights stay, their shadow maps and the atlas do not
        let off = shadow_lights(&lights, ShadowQuality::Off);
        assert_eq!((off.len(), shader::shadow_tiles(&off)), (2, 0));
        assert_eq!(combos(&off, ShadowQuality::Off, true), [None; 3]);
        assert_eq!(shader::shadow_tiles(&shadow_lights(&lights, ShadowQuality::Medium)), 4);
        assert_eq!([ShadowQuality::Medium, ShadowQuality::High, ShadowQuality::Ultra].map(caster_bias), [[1.25, 1.75], [0.0, 4.0], [0.0, 2.0]]);
    }

    fn shadowed_light(kind: LightKind) -> Light {
        Light {
            id: 0,
            kind,
            color: [1.0; 3],
            intensity: 1.0,
            radius: 900.0,
            exponent: 2.0,
            cones: [20.0, 40.0],
            origin: [100.0, 50.0, 400.0],
            axis: [0.3, -0.2, -1.0],
            up: [0.0, 1.0, 0.0],
            end: [0.0; 3],
            shadow: true,
            cookie: None,
            near: 0.05,
            penumbra: 1.0,
            cascades: [300.0, 1000.0, 5000.0],
        }
    }

    #[test]
    fn a_cookie_without_a_shadow_leaves_the_atlas_to_the_lights_that_cast() {
        let cookie = Light { shadow: false, cookie: Some("cookie/window".into()), ..shadowed_light(LightKind::Spot) };
        let spot = Light { origin: [0.0, 0.0, 500.0], ..shadowed_light(LightKind::Spot) };
        let cam = shader::ShadowCam { eye: Vec3::ZERO, forward: Vec3::NEG_Z, ortho: true };
        let draws = |lights: &[Light]| shadow_views(lights, &shader::shadow_projections(lights, &cam, &PLAIN), &PLAIN).iter().map(|v| (v.rect, v.vp)).collect::<Vec<_>>();
        let casts = [spot.clone(), shadowed_light(LightKind::Point)];
        assert_eq!(draws(&[cookie.clone(), casts[0].clone(), casts[1].clone()]), draws(&casts));
        assert_eq!(draws(&[cookie]), []);
    }

    #[test]
    fn the_cookie_alias_names_the_cookie_lights_texture() {
        let mut lights = vec![shadowed_light(LightKind::Point), shadowed_light(LightKind::Spot)];
        assert_eq!(light_cookie(&lights), None);
        lights[1].cookie = Some("cookie/window".into());
        assert_eq!(light_cookie(&lights), Some("cookie/window"));
    }

    #[test]
    fn shadow_casters_write_the_atlas_texel_receivers_read() {
        let lights = [LightKind::Spot, LightKind::Directional, LightKind::Point].map(shadowed_light);
        let cam = shader::ShadowCam { eye: Vec3::new(120.0, 40.0, 100.0), forward: Vec3::NEG_Z, ortho: false };
        // one row, and the grid of a GPU whose images reach 4096
        for maps in [PLAIN, ShadowMaps { quality: ShadowQuality::High, pcss: true, max_side: 16384 }, ShadowMaps { quality: ShadowQuality::Ultra, pcss: true, max_side: 4096 }] {
            let proj = shader::shadow_projections(&lights, &cam, &maps);
            let views = shadow_views(&lights, &proj, &maps);
            assert_eq!(views.len(), 1 + 3 + 6);
            let tiles = shader::shadow_tiles(&lights);
            let [aw, ah] = maps.atlas_size(tiles).map(|v| v as f32);
            let p = Vec3::new(150.0, 20.0, 0.0);
            // Vulkan's viewport transform over the view's rectangle, as atlas uv
            let cast = |v: &ShadowView| {
                let c = v.vp.project_point3(p);
                [(v.rect[0] + (c.x * 0.5 + 0.5) * v.rect[2]) / aw, (v.rect[1] + (c.y * 0.5 + 0.5) * v.rect[3]) / ah, c.z]
            };
            for (k, m) in proj.iter().enumerate() {
                // CalculateProjectedCoords or CalculateProjectedCoordsCascades, then the tile transform
                let (r, t) = (m.project_point3(p), maps.tile(k, tiles));
                let recv = [(r.x * 0.5 + 0.5) * t[2] + t[0], (r.y * -0.5 + 0.5) * t[3] + t[1]];
                let c = cast(&views[k]);
                assert!(recv.iter().zip(c).all(|(a, b)| (a - b).abs() < 1e-5), "{k}: {recv:?} {c:?}");
                // the caster is pushed away from the light a little, so a surface does not shadow itself
                assert!(c[2] > r.z && c[2] - r.z < 6e-4, "{k}: {} {}", c[2], r.z);
            }
            // the point light sees `p` through its -z face, the last one
            let (m, r, t) = (shader::point_shadow_matrices(&lights[2], &maps, tiles)[5], shader::point_shadow_face_rect(5), maps.tile(4, tiles));
            let n = m.project_point3(p);
            let recv = [t[0] + (r[0] + (n.x * 0.5 + 0.5) * r[2]) * t[2], t[1] + (r[1] + (n.y * -0.5 + 0.5) * r[3]) * t[3]];
            let c = cast(&views[9]);
            assert!(recv.iter().zip(c).all(|(a, b)| (a - b).abs() < 1e-5) && c[2] > n.z, "{recv:?} {c:?}");
        }
    }

    #[test]
    fn puppet_casters_read_their_bones_from_the_lit_pass_uniforms() {
        let f = |name: &str, ty, offset, size, stride| UboField { name: name.into(), ty, offset, size, stride };
        let bones = |n: usize, offset| f("g_Bones", UniformTy::Mat4x3Arr(n), offset, n * 64, 64);
        let alphas = |n: usize, offset| f("g_BonesAlpha", UniformTy::FloatArr(n), offset, n * 16, 16);
        assert_eq!(bone_slots(Some(&bones(25, 128)), Some(&alphas(25, 1728))), Some(BoneSlots { bones: 8, alphas: 108, count: 25 }));
        assert_eq!(bone_slots(Some(&bones(25, 128)), None), Some(BoneSlots { bones: 8, alphas: u32::MAX, count: 25 }));
        assert_eq!(bone_slots(None, None), None);
        // the shader's block holds 64 KB, all that D3D11 gives WE; a puppet past it must not read outside
        assert_eq!(bone_slots(Some(&bones(1022, 128)), None).map(|s| s.count), Some(1022));
        assert_eq!(bone_slots(Some(&bones(1023, 128)), None), None);
        assert_eq!(bone_slots(Some(&bones(1000, 128)), Some(&alphas(1000, 64128))), None);
        assert_eq!(bone_slots(Some(&bones(4, 120)), None), None, "unaligned offset");
        assert_eq!(bone_slots(Some(&bones(4, 128)), Some(&alphas(3, 512))), None, "alpha array shorter than bones");
        assert_eq!(bone_slots(Some(&f("g_Bones", UniformTy::Mat4x3Arr(4), 128, 64, 64)), None), None, "bones size too short");
        assert_eq!(bone_slots(Some(&f("g_Bones", UniformTy::Mat4x3Arr(4), usize::MAX - 16, 256, 64)), None), None, "overflow");
    }

    #[test]
    fn wallpaper_engines_puppet_shader_keeps_its_bones_where_casters_look() {
        let Some(g) = crate::ctl::assets().filter(|p| p.join("shaders/common.h").exists()) else { return };
        let a = scene::Assets::open(&std::env::temp_dir(), Some(g)).unwrap();
        for alphas in [false, true] {
            let mut combos = vec![("SKINNING".into(), 1), ("BONECOUNT".into(), 25), ("LIGHTING".into(), 1), ("LIGHTS_SPOT".into(), 1)];
            if alphas {
                // the shader tests it with #ifdef, so 0 would also declare g_BonesAlpha
                combos.push(("SKINNING_ALPHA".into(), 1));
            }
            let c = shader::compile_shader(&a, None, "genericimage4", &combos, &[(0, 0)], 0, 0).expect("genericimage4");
            let f = |n: &str| c.ubo_fields.iter().find(|f| f.name == n);
            let s = bone_slots(f("g_Bones"), f("g_BonesAlpha")).expect("bones in the uniform block");
            assert_eq!((s.count, s.alphas != u32::MAX), (25, alphas));
            // written as the lit pass writes them: a bone's columns are four vec4s from its slot
            let mut buf = vec![0u8; c.ubo_size];
            let bones: Vec<f32> = (0..25 * 12).map(|v| v as f32).collect();
            write_field_slice(&mut buf, f("g_Bones").unwrap(), &bones);
            let vec3 = |i: usize| [0, 1, 2].map(|k| f32::from_ne_bytes(buf[i * 16 + k * 4..][..4].try_into().unwrap()));
            for (bone, col) in [(0, 0), (3, 2), (24, 3)] {
                let v = (bone * 12 + col * 3) as f32;
                assert_eq!(vec3(s.bones as usize + bone * 4 + col), [v, v + 1.0, v + 2.0]);
            }
            if alphas {
                write_field_slice(&mut buf, f("g_BonesAlpha").unwrap(), &(0..25).map(|v| v as f32).collect::<Vec<_>>());
                let at = (s.alphas as usize + 24) * 16;
                assert_eq!(f32::from_ne_bytes(buf[at..at + 4].try_into().unwrap()), 24.0);
            }
        }
    }

    #[test]
    fn only_a_puppets_quad_carries_the_layer_scale() {
        let x = Xform { origin: [100.0, 50.0, -30.0], scale: [2.0, 3.0, 4.0], angle: 0.3, angles: [0.5, -0.2, 0.3] };
        let image = image_model(x, false, [400.0, 200.0], "left", [0.0; 2]);
        let full = |(m, s): (Mat4, [f32; 2])| m * Mat4::from_scale(Vec3::new(s[0], s[1], 1.0));
        for skinned in [false, true] {
            let t = pass_transform(true, skinned, x, image);
            assert_eq!((t.0, t.1), (x.matrix(), [1.0, 1.0]), "skinned {skinned}");
            // all three axes scale once, and x and y rotations stay
            assert!((full(t).determinant() - 24.0).abs() < 1e-3);
        }
        assert_eq!(pass_transform(false, true, x, image), (image.0, [2.0, 3.0]));
        assert_eq!(pass_transform(false, false, x, image), image);
        assert_eq!(image.1, [800.0, 600.0]);
    }

    #[test]
    fn orthographic_models_keep_their_2d_place_depth_order_and_winding() {
        let (scene, out) = ([1920.0, 1080.0], [1280.0, 720.0]);
        let (_, _, place_n) = place(Scaling::Fill, Align::default(), scene, out);
        let flat = place_n * cover(scene, out) * scene_camera(scene, 1.25, [7.0, -4.0]);
        let vp = ortho_depth() * flat;
        let at = |z: f32| vp.project_point3(Vec3::new(700.0, 300.0, z));
        let q = flat.project_point3(Vec3::new(700.0, 300.0, 0.0));
        for z in [-1999.0, -100.0, 0.0, 100.0, 1999.0] {
            let p = at(z);
            assert!((p.x - q.x).abs() < 1e-6 && (p.y - q.y).abs() < 1e-6, "z moves nothing sideways");
            assert!((0.0..=1.0).contains(&p.z), "{z} is clipped: {}", p.z);
        }
        assert!(at(100.0).z < at(0.0).z, "nearer the viewer passes LESS_OR_EQUAL");
        assert!(at(2001.0).z < 0.0 && at(-2001.0).z > 1.0);
        // the eye sits on the near plane over the middle of what the shaken camera shows
        let eye = ortho_eye(scene, [7.0, -4.0]);
        assert_eq!(eye.to_array(), [967.0, 536.0, 2000.0]);
        assert!(vp.project_point3(eye).abs_diff_eq(Vec3::ZERO, 1e-5), "{}", vp.project_point3(eye));
        // the same front faces as through the perspective camera, mirrored output and mirrored models included
        let (persp, _) = model_view_proj(scene, out, 50.0, 1.0, [0.0; 2]);
        let mirror = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
        for (flip, world) in [(Mat4::IDENTITY, Mat4::IDENTITY), (mirror, Mat4::IDENTITY), (Mat4::IDENTITY, mirror)] {
            assert_eq!(persp_front_face(flip * vp, world, true), persp_front_face(flip * persp, world, true));
        }
    }

    #[test]
    fn only_perspective_layers_draw_through_the_perspective_camera() {
        let (scene, out) = ([1920.0, 1080.0], [1920.0, 1080.0]);
        let (cam, eye) = model_view_proj(scene, out, 50.0, 1.0, [0.0; 2]);
        let persp = PerspView { vp: cam, proj: Mat4::IDENTITY, face: cam, eye, right: Vec3::X, up: Vec3::Y };
        let par = Mat4::from_translation(Vec3::new(12.0, -5.0, 0.0));
        let flat = cover(scene, out) * par;
        let near = ortho_eye(scene, [0.0; 2]);
        for is_model in [false, true] {
            assert_eq!(layer_view(true, is_model, flat, par, &persp, near), (cam * par, cam, eye), "model {is_model}");
        }
        assert_eq!(layer_view(false, true, flat, par, &persp, near), (ortho_depth() * flat, ortho_depth() * flat, near));
        // images keep the matrix they always had
        assert_eq!(layer_view(false, false, flat, par, &persp, near).0, flat);
    }

    #[test]
    fn blend_slots_past_the_skeleton_are_dropped() {
        let v = crate::mdl::Vertex { pos: [0.0; 3], norm: [0.0; 3], tan: [0.0; 4], indices: [1, 2, u32::MAX, 0], weights: [0.5, 0.25, 0.0, 0.25], uv: [0.0; 2] };
        let bad = crate::mdl::Vertex { pos: [0.0; 3], norm: [0.0; 3], tan: [0.0; 4], indices: [9, 9, 9, 9], weights: [0.5, 0.5, 0.0, 0.0], uv: [0.0; 2] };
        let mut verts = [v, bad];
        clear_stray_bones(&mut verts, 2);
        assert_eq!((verts[0].indices, verts[0].weights), ([1, 0, 0, 0], [2.0 / 3.0, 0.0, 0.0, 1.0 / 3.0]));
        assert_eq!((verts[1].indices, verts[1].weights), ([0, 0, 0, 0], [1.0, 0.0, 0.0, 0.0]));
    }

    #[test]
    fn wallpaper_engines_model_shader_compiles_skinned_and_lit() {
        let Some(g) = crate::ctl::assets().filter(|p| p.join("shaders/common.h").exists()) else { return };
        let a = scene::Assets::open(&std::env::temp_dir(), Some(g)).unwrap();
        for normal_map in [0, 1] {
            let combos = [("SKINNING", 1), ("BONECOUNT", 25), ("LIGHTING", 1), ("LIGHTS_POINT", 1), ("NORMALMAP", normal_map)].map(|(k, v)| (k.to_string(), v));
            let c = shader::compile_shader(&a, None, "generic4", &combos, &[(0, 0), (1, 0)], 0, 0).expect("skinned generic4");
            let f = |n: &str| c.ubo_fields.iter().find(|f| f.name == n);
            assert_eq!(f("g_Bones").map(|f| &f.ty), Some(&UniformTy::Mat4x3Arr(25)));
            for n in ["g_ModelMatrix", "g_NormalModelMatrix", "g_ViewProjectionMatrix", "g_EyePosition"] {
                assert!(f(n).is_some(), "{n}");
            }
            // every vertex input has a slot in the skinned layout
            assert!(c.attrs.iter().all(|(loc, _)| SKINNED_ATTRIBUTES.iter().any(|s| s.location == *loc as u32)), "{:?}", c.attrs);
            assert!(c.attrs.iter().any(|(_, n)| n == "a_BlendIndices") && c.attrs.iter().any(|(_, n)| n == "a_BlendWeights"));
        }
    }

    #[test]
    fn puppet_caster_shaders_match_the_data_bound_to_them() {
        // every value of one decoration (OpDecorate, OpMemberDecorate) in a SPIR-V module
        let decorations = |spv: &[u8], kind: u32| {
            let words: Vec<u32> = spv.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect();
            assert_eq!(words[0], 0x0723_0203);
            let (mut i, mut out) = (5, vec![]);
            while i < words.len() {
                let (len, op) = ((words[i] >> 16) as usize, words[i] & 0xffff);
                let at = match op { 71 => 2, 72 => 3, _ => 0 };
                if at > 0 && words[i + at] == kind && len > at + 1 {
                    out.push(words[i + at + 1]);
                }
                i += len;
            }
            out.sort_unstable();
            out
        };
        const LOCATION: u32 = 30;
        const OFFSET: u32 = 35;
        let push = |f: usize| f as u32;
        let slots = std::mem::offset_of!(CasterPush, bones);
        // the uniform block's array and `mvp` both sit at 0
        let want = [0, 0, std::mem::offset_of!(CasterPush, frame), slots, slots + 4, slots + 8, std::mem::offset_of!(CasterPush, opaque), std::mem::offset_of!(CasterPush, alpha)].map(push);
        assert_eq!(decorations(SHADOW_IMAGE_VERT, OFFSET), want);
        assert_eq!(decorations(SHADOW_IMAGE_FRAG, OFFSET), [push(std::mem::offset_of!(CasterPush, opaque))]);
        assert!(size_of::<CasterPush>() <= 128, "all that Vulkan guarantees");
        // inputs 0, 1, 4 and 5 are in the vertex layout; outputs are 0 and 1
        assert_eq!(decorations(SHADOW_IMAGE_VERT, LOCATION), [0, 0, 1, 1, 4, 5]);
        assert_eq!(SKINNED_ATTRIBUTES.map(|a| (a.location, a.offset)), [(0, 0), (1, 72), (2, 12), (3, 24), (4, 40), (5, 56)]);
    }

    #[test]
    fn puppet_casters_follow_the_layer_transform_frame_and_alpha() {
        let slots = BoneSlots { bones: 8, alphas: u32::MAX, count: 2 };
        let x = Xform { origin: [100.0, 50.0, -20.0], scale: [2.0, 3.0, 1.0], angle: 0.0, angles: [0.0, std::f32::consts::FRAC_PI_2, 0.0] };
        let (model, _) = image_model(x, true, [64.0, 64.0], "center", [0.0; 2]);
        let world = model * Mat4::from_scale(Vec3::new(x.scale[0], x.scale[1], 1.0));
        let light = shadowed_light(LightKind::Spot);
        let cam = shader::ShadowCam { eye: Vec3::ZERO, forward: Vec3::NEG_Z, ortho: true };
        let view = &shadow_views(&[light.clone()], &shader::shadow_projections(&[light], &cam, &PLAIN), &PLAIN)[0];
        let frame = [0.5, 0.25, 0.5, 0.125];
        let p = caster_push(view.vp * world, frame, slots, false, 0.75).unwrap();
        // turned a quarter about y, the puppet's x axis points along world -z
        let (got, want) = (Mat4::from_cols_array(&p.mvp).project_point3(Vec3::new(10.0, 4.0, 0.0)), view.vp.project_point3(Vec3::new(100.0, 62.0, -40.0)));
        assert!((got - want).length() < 1e-4, "{got} {want}");
        assert_eq!((p.frame, p.bones, p.opaque, p.alpha), (frame, slots, 0, 0.75));
        assert_eq!(caster_push(world, frame, slots, true, 1.0).unwrap().opaque, 1);
        // texture and bone alpha reach 1 at most, so a layer under WE's 0.5 threshold has no pixel left to cast
        assert!(caster_push(world, frame, slots, false, 0.5).is_some());
        for alpha in [0.49, 0.0, -1.0, f32::NAN] {
            assert!(caster_push(world, frame, slots, false, alpha).is_none(), "{alpha}");
        }
    }

    #[test]
    fn sprite_frame_follows_time_and_the_script_frame() {
        let frames = [([0.0, 0.0, 0.5, 1.0], 0.1, 0), ([0.5, 0.0, 0.5, 1.0], 0.2, 0), ([0.0, 0.0, 1.0, 1.0], 0.1, 1)];
        let at = |manual, t| tex_frame(&frames, manual, t);
        assert_eq!([0.05, 0.15, 0.35, 0.45].map(|t| at(None, t)), [frames[0], frames[1], frames[2], frames[0]]);
        assert_eq!((at(Some(2), 0.0), at(Some(4), 0.0)), (frames[2], frames[1]));
        // frames without a length do not divide by zero
        assert_eq!(tex_frame(&[([0.0; 4], 0.0, 0), ([1.0; 4], 0.0, 1)], None, 5.0), ([0.0; 4], 0.0, 0));
    }

    #[test]
    fn shadow_atlas_stays_small_however_many_lights_a_scene_has() {
        let mut lights: Vec<Light> = [LightKind::Point, LightKind::Spot, LightKind::Directional].iter().flat_map(|&k| std::iter::repeat_n(shadowed_light(k), 1000)).collect();
        scene::limit_shadows(&mut lights, true);
        let cam = shader::ShadowCam { eye: Vec3::ZERO, forward: Vec3::NEG_Z, ortho: false };
        // 3 spot tiles, 3 x 3 cascades and 3 point tiles; Vulkan guarantees 4096
        for (quality, size) in [(ShadowQuality::Medium, [15 * 256, 256]), (ShadowQuality::High, [4096, 1024]), (ShadowQuality::Ultra, [4096, 4096])] {
            let maps = ShadowMaps { quality, pcss: true, max_side: 4096 };
            let [w, h] = maps.atlas_size(shader::shadow_tiles(&lights));
            assert_eq!([w, h], size);
            let views = shadow_views(&lights, &shader::shadow_projections(&lights, &cam, &maps), &maps);
            assert_eq!(views.len(), 3 + 9 + 18);
            for (i, v) in views.iter().enumerate() {
                assert!(v.rect[0] >= 0.0 && v.rect[1] >= 0.0 && v.rect[0] + v.rect[2] <= w as f32 && v.rect[1] + v.rect[3] <= h as f32, "{:?}", v.rect);
                let a = shadow_scissor(v.rect);
                let end = |r: vk::Rect2D| (r.offset.x + r.extent.width as i32, r.offset.y + r.extent.height as i32);
                assert!(end(a).0 <= w as i32 && end(a).1 <= h as i32);
                for o in &views[..i] {
                    let b = shadow_scissor(o.rect);
                    assert!(end(a).0 <= b.offset.x || end(b).0 <= a.offset.x || end(a).1 <= b.offset.y || end(b).1 <= a.offset.y, "{a:?} overlaps {b:?}");
                }
            }
        }
        scene::limit_shadows(&mut lights, false);
        assert_eq!(shader::shadow_tiles(&lights), 0);
    }

    #[test]
    fn sprite_frames_use_their_own_atlas_size() {
        let atlases = [(8192, 8192), (8192, 4096)];
        let f = crate::tex::Frame { image: 1, time: 0.05, x: 1920.0, y: 1080.0, w: 1920.0, h: 1080.0 };
        assert_eq!(frame_uv(&f, &atlases), [1920.0 / 8192.0, 1080.0 / 4096.0, 1920.0 / 8192.0, 1080.0 / 4096.0]);
    }

    #[test]
    fn shape_quad_verts_maps_points_to_centered_quad_and_triangulates() {
        let pts = [[0.75, 0.25], [0.75, 0.75], [0.25, 0.75], [0.25, 0.25]];
        let verts = shape_quad_verts(pts);
        let v = |i: usize| PosTex { pos: [pts[i][0] - 0.5, 0.5 - pts[i][1], 0.0], uv: pts[i] };
        assert_eq!(verts, [v(0), v(1), v(2), v(0), v(2), v(3)]);
    }

    #[test]
    fn resolve_shape_quad_points_respects_precedence_and_completeness() {
        use serde_json::json;
        let p = |k: &str, d: Vec<f32>| shader::ParamMeta {
            glsl_name: format!("g_{k}"),
            material_key: k.to_string(),
            ty: shader::UniformTy::Vec2,
            default: d,
        };
        let params = vec![
            p("point0", vec![0.1, 0.1]),
            p("point1", vec![0.2, 0.2]),
            p("point2", vec![0.3, 0.3]),
            p("point3", vec![0.4, 0.4]),
        ];
        let mat = vec![("Point1".to_string(), json!("0.5 0.5")), ("point2".to_string(), json!("0.6 0.6"))];
        let ov = vec![(" point2 ".to_string(), json!("0.7 0.8"))];
        assert_eq!(
            resolve_shape_quad_points(&ov, &mat, &params),
            Some([[0.1, 0.1], [0.5, 0.5], [0.7, 0.8], [0.4, 0.4]]),
        );
        assert_eq!(resolve_shape_quad_points(&ov, &mat, &params[..3]), None);
    }

    #[test]
    fn perspective_image_model_rotates_in_3d_and_cursor_intersects_tilted_plane() {
        let xf = Xform { origin: [960.0, 540.0, 0.0], scale: [1.0; 3], angle: 0.0, angles: [0.0, 0.6, 0.0] };
        let (model, size) = image_model(xf, true, [400.0, 200.0], "left", [0.0, 0.0]);
        assert_eq!(size, [400.0, 200.0]);
        // left-aligned pivot: origin stays at (960, 540, 0); +x edge rotates away (-z via +y rotation)
        let left_edge = model * Vec4::new(-200.0, 0.0, 0.0, 1.0);
        assert!((left_edge.x - 960.0).abs() < 1e-3 && left_edge.z.abs() < 1e-3, "{left_edge:?}");
        let right_edge = model * Vec4::new(200.0, 0.0, 0.0, 1.0);
        assert!(right_edge.x < 1360.0 && right_edge.z < -100.0, "{right_edge:?}");
        // +x rotation rotates +y toward +z (closer to viewer)
        let (rx, _) = image_model(Xform { origin: [0.0; 3], scale: [1.0; 3], angle: 0.0, angles: [0.6, 0.0, 0.0] }, true, [200.0, 200.0], "center", [0.0, 0.0]);
        assert!((rx * Vec4::new(0.0, 100.0, 0.0, 1.0)).z > 50.0);

        // Under WE's perspective camera, an unrotated z=0 quad projects identically to 2D, and ray intersection hits the tilted plane
        let (cam, _) = model_view_proj([1920.0, 1080.0], [1920.0, 1080.0], 50.0, 1.0, [0.0, 0.0]);
        let world = model * Mat4::from_scale(Vec3::new(size[0], size[1], 1.0));
        let mvp = cam * model;
        let center_clip = mvp * Vec4::new(0.0, 0.0, 0.0, 1.0);
        let center_ndc = [center_clip.x / center_clip.w, center_clip.y / center_clip.w];
        let hit = layer_local_persp(center_ndc, mvp, size).expect("tilted plane center hit");
        assert!(hit[0].abs() < 0.05 && hit[1].abs() < 0.05, "{hit:?}");
        let edge_clip = world * Vec4::new(0.45, 0.0, 0.0, 1.0); // x = 0.45 * size.x = 180
        let p_clip = cam * edge_clip;
        let edge_ndc = [p_clip.x / p_clip.w, p_clip.y / p_clip.w];
        let edge_hit = layer_local_persp(edge_ndc, mvp, size).expect("tilted plane interior hit");
        assert!((edge_hit[0] - 180.0).abs() < 0.1 && edge_hit[1].abs() < 0.1, "{edge_hit:?}");
        assert_eq!(layer_local_persp([0.99, 0.99], mvp, size), None);

        // Back-face culling front_face ignores object rotation so 180° rotated quads get culled instead of flipping FrontFace
        let turned_back = Mat4::from_rotation_y(std::f32::consts::PI) * Mat4::from_scale(Vec3::new(300.0, 300.0, 1.0));
        assert_eq!(persp_front_face(cam, turned_back, false), vk::FrontFace::CLOCKWISE);
        assert_eq!(persp_front_face(cam, turned_back, true), vk::FrontFace::COUNTER_CLOCKWISE);
        let neg_scale = Mat4::from_scale(Vec3::new(-300.0, 300.0, 1.0));
        assert_eq!(persp_front_face(cam, neg_scale, false), vk::FrontFace::COUNTER_CLOCKWISE);
    }

    #[test]
    fn particle_cursor_local_round_trips_rotated_scaled_event_and_persp_spaces() {
        let scene = [1920.0, 1080.0];
        let out = [1920.0, 1080.0];
        let place_n = Mat4::IDENTITY;
        let vp = place_n * cover(scene, out);
        let to_uv = |m: Mat4, p: [f32; 3]| {
            let c = m * Vec4::new(p[0], p[1], p[2], 1.0);
            [(c.x / c.w + 1.0) * 0.5, (c.y / c.w + 1.0) * 0.5]
        };

        // Top-level local-space system with rotation and scale.
        let xf = Xform { origin: [1000.0, 500.0, 0.0], scale: [2.0, 2.0, 1.0], angle: std::f32::consts::FRAC_PI_2, angles: [0.0, 0.0, std::f32::consts::FRAC_PI_2] };
        let uv = to_uv(particle_mvp(scene, out, place_n, vp, 50.0, 0, xf, [0.0; 3]), [10.0, 20.0, 0.0]);
        let local = particle_cursor_local(uv, scene, out, place_n, vp, 50.0, 0, xf, None, [0.0; 3]).expect("local cursor");
        assert!((local[0] - 10.0).abs() < 0.05 && (local[1] - 20.0).abs() < 0.05, "{local:?}");

        // Rotated EventState local-space child (like 3566437475 matrix_trail_copy1 under matrix_code_copy1).
        let spawner = Xform { origin: [929.86, 600.0, 0.0], scale: [1.5, 1.5, 1.0], angle: 3.13627, angles: [0.0, 0.0, 3.13627] };
        let child_xf = Xform { origin: [5.0, -3.0, 0.0], scale: [1.0, 1.0, 1.0], angle: 0.4, angles: [0.0, 0.0, 0.4] };
        let anchor = [12.0, 140.0, 0.0];
        let pt = [17.0, -9.0, 0.0];
        let in_parent = event_to_parent(false, child_xf, anchor, pt);
        let ev_uv = to_uv(particle_mvp(scene, out, place_n, vp, 50.0, 0, spawner, [0.0; 3]), in_parent);
        let ev_local = particle_cursor_local(ev_uv, scene, out, place_n, vp, 50.0, 0, spawner, Some((false, child_xf, anchor)), [0.0; 3]).expect("event local cursor");
        assert!((ev_local[0] - pt[0]).abs() < 0.05 && (ev_local[1] - pt[1]).abs() < 0.05, "{ev_local:?}");

        // World-space EventState child ignores anchor/child_xf offset (already baked into origin_offset).
        let ws_uv = to_uv(particle_mvp(scene, out, place_n, vp, 50.0, 1, spawner, [0.0; 3]), pt);
        let ws_local = particle_cursor_local(ws_uv, scene, out, place_n, vp, 50.0, 1, spawner, Some((true, child_xf, anchor)), [0.0; 3]).expect("event ws cursor");
        assert!((ws_local[0] - pt[0]).abs() < 0.05 && (ws_local[1] - pt[1]).abs() < 0.05, "{ws_local:?}");

        // Zero Z scale remains invertible; zero X scale returns None instead of NaN.
        let flat_z = Xform { origin: [960.0, 540.0, 0.0], scale: [2.0, 2.0, 0.0], angle: 0.0, angles: [0.0; 3] };
        assert!(particle_cursor_local([0.5, 0.5], scene, out, place_n, vp, 50.0, 0, flat_z, None, [0.0; 3]).is_some());
        let zero_x = Xform { origin: [960.0, 540.0, 0.0], scale: [0.0, 2.0, 1.0], angle: 0.0, angles: [0.0; 3] };
        assert_eq!(particle_cursor_local([0.5, 0.5], scene, out, place_n, vp, 50.0, 0, zero_x, None, [0.0; 3]), None);

        // Perspective particle system (flags & 4) intersects z = 0 plane, including under 3D camera shake.
        let pxf = Xform { origin: [200.0, -100.0, 0.0], scale: [1.5, 1.5, 1.0], angle: 0.5, angles: [0.0, 0.0, 0.5] };
        let puv = to_uv(particle_mvp(scene, out, place_n, vp, 50.0, 4, pxf, [0.0; 3]), [40.0, -25.0, 0.0]);
        let plocal = particle_cursor_local(puv, scene, out, place_n, vp, 50.0, 4, pxf, None, [0.0; 3]).expect("persp cursor");
        assert!((plocal[0] - 40.0).abs() < 0.1 && (plocal[1] - -25.0).abs() < 0.1, "{plocal:?}");
        let pshake = [0.05, -0.04, 0.03];
        let psuv = to_uv(particle_mvp(scene, out, place_n, vp, 50.0, 4, pxf, pshake), [40.0, -25.0, 0.0]);
        let pslocal = particle_cursor_local(psuv, scene, out, place_n, vp, 50.0, 4, pxf, None, pshake).expect("shaken persp cursor");
        assert!((pslocal[0] - 40.0).abs() < 0.1 && (pslocal[1] - -25.0).abs() < 0.1, "{pslocal:?}");

        // Flipped output maps un-flipped screen UV back to exact particle local coordinate.
        let flip_n = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
        let flip_vp = flip_n * cover(scene, out);
        let fuv = to_uv(particle_mvp(scene, out, flip_n, flip_vp, 50.0, 0, xf, [0.0; 3]), [10.0, 20.0, 0.0]);
        let flocal = particle_cursor_local(fuv, scene, out, flip_n, flip_vp, 50.0, 0, xf, None, [0.0; 3]).expect("flipped cursor");
        assert!((flocal[0] - 10.0).abs() < 0.05 && (flocal[1] - 20.0).abs() < 0.05, "{flocal:?}");
    }

    #[test]
    fn normal_matrix_preserves_unit_normals_under_scale() {
        // Cloud_Cover is uniformly scaled by 65.1; chroma4.vert passes worldNormal straight into
        // ApplyAmbientLighting without normalizing it, so g_NormalModelMatrix must not shrink normals by 1/scale.
        let world = Mat4::from_translation(Vec3::new(3840.0, -4226.7, -3000.0))
            * Mat4::from_rotation_z(std::f32::consts::FRAC_PI_2)
            * Mat4::from_rotation_x(-0.01745)
            * Mat4::from_scale(Vec3::splat(65.1));
        let n = normal_matrix(world) * Vec3::Y;
        assert!((n.length() - 1.0).abs() < 1e-4, "expected unit normal, got len={} ({n:?})", n.length());

        // Non-uniform scale must keep normals perpendicular to transformed tangents.
        let non_uniform = Mat4::from_scale(Vec3::new(2.0, 1.0, 1.0));
        let nt = normal_matrix(non_uniform) * Vec3::new(1.0, 1.0, 0.0);
        let tt = (non_uniform * Vec4::new(-1.0, 1.0, 0.0, 0.0)).truncate();
        assert!(nt.dot(tt).abs() < 1e-4, "normal {nt:?} not perpendicular to tangent {tt:?}");
        assert!((nt.x.abs() - 0.5).abs() < 1e-4 || (nt.y.abs() - 1.0).abs() < 1e-4);
    }

    #[test]
    fn skinned_model_caster_shader_matches_its_push_constants_and_vertex_layout() {
        let decorations = |spv: &[u8], kind: u32| {
            let words: Vec<u32> = spv.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect();
            assert_eq!(words[0], 0x0723_0203);
            let (mut i, mut out) = (5, vec![]);
            while i < words.len() {
                let (len, op) = ((words[i] >> 16) as usize, words[i] & 0xffff);
                let at = match op { 71 => 2, 72 => 3, _ => 0 };
                if at > 0 && words[i + at] == kind && len > at + 1 {
                    out.push(words[i + at + 1]);
                }
                i += len;
            }
            out.sort_unstable();
            out
        };
        const LOCATION: u32 = 30;
        const OFFSET: u32 = 35;
        let want_offsets = [
            0u32,
            0,
            std::mem::offset_of!(SkinnedCasterPush, bones) as u32,
            std::mem::offset_of!(SkinnedCasterPush, bone_count) as u32,
        ];
        assert_eq!(decorations(SHADOW_SKINNED_VERT, OFFSET), want_offsets);
        assert!(size_of::<SkinnedCasterPush>() <= 128);
        assert_eq!(decorations(SHADOW_SKINNED_VERT, LOCATION), [0, 4, 5]);
        assert!(SKINNED_ATTRIBUTES.iter().any(|a| a.location == 0 && a.offset == 0));
        assert!(SKINNED_ATTRIBUTES.iter().any(|a| a.location == 4 && a.offset == 40));
        assert!(SKINNED_ATTRIBUTES.iter().any(|a| a.location == 5 && a.offset == 56));
    }

    #[test]
    fn skinned_model_caster_reads_generic4_bones_without_alpha_slots() {
        let slots = BoneSlots { bones: 12, alphas: u32::MAX, count: 19 };
        let world = Mat4::from_translation(Vec3::new(10.0, 20.0, -5.0));
        let p = skinned_caster_push(world, slots);
        assert_eq!((p.bones, p.bone_count), (12, 19));
        assert_eq!(p.mvp, world.to_cols_array());
        // Boneless 80-byte fallback (bone_count == 0) packs cleanly without panic.
        let p0 = skinned_caster_push(world, BoneSlots { bones: 0, alphas: u32::MAX, count: 0 });
        assert_eq!((p0.bones, p0.bone_count), (0, 0));

        let Some(g) = crate::ctl::assets().filter(|p| p.join("shaders/common.h").exists()) else { return };
        let a = scene::Assets::open(&std::env::temp_dir(), Some(g)).unwrap();
        let combos = [("SKINNING", 1), ("BONECOUNT", 25), ("LIGHTING", 1), ("LIGHTS_SPOT", 1)].map(|(k, v)| (k.to_string(), v));
        let c = shader::compile_shader(&a, None, "generic4", &combos, &[(0, 0)], 0, 0).expect("skinned generic4");
        let f_bones = c.ubo_fields.iter().find(|f| f.name == "g_Bones");
        let s = bone_slots(f_bones, None).expect("g_Bones in generic4 uniform block");
        assert_eq!((s.count, s.alphas), (25, u32::MAX));
        let mut buf = vec![0u8; c.ubo_size];
        let bones: Vec<f32> = (0..25 * 12).map(|v| v as f32).collect();
        write_field_slice(&mut buf, f_bones.unwrap(), &bones);
        let vec3 = |i: usize| [0, 1, 2].map(|k| f32::from_ne_bytes(buf[i * 16 + k * 4..][..4].try_into().unwrap()));
        for (bone, col) in [(0, 0), (5, 3), (24, 2)] {
            let v = (bone * 12 + col * 3) as f32;
            assert_eq!(vec3(s.bones as usize + bone * 4 + col), [v, v + 1.0, v + 2.0]);
        }
    }

    #[test]
    fn submesh_material_resolves_per_mesh_material_and_default_cull() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_submesh_mat_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("materials")).unwrap();
        std::fs::write(
            dir.join("materials/default_cull.json"),
            br#"{"passes":[{"shader":"generic4","depthtest":"enabled","depthwrite":"enabled","constantshadervalues":{"ui_editor_properties_overbright":2.5}}]}"#,
        ).unwrap();
        std::fs::write(
            dir.join("materials/nocull.json"),
            br#"{"passes":[{"shader":"generic4","cullmode":"nocull","blending":"additive"}]}"#,
        ).unwrap();
        std::fs::write(
            dir.join("materials/user_cull.json"),
            br#"{"passes":[{"shader":"generic4","cullmode":{"user":"cull_opt","value":"normal"}}]}"#,
        ).unwrap();
        let assets = scene::Assets::open(&dir, None).unwrap();
        let empty = std::collections::HashMap::new();

        let (m0, dt0, dw0, cull0) = submesh_material(&assets, "materials/default_cull.json", &empty).unwrap();
        assert_eq!((dt0, dw0, cull0, m0.overbright), (true, true, true, 2.5));

        let (m1, dt1, dw1, cull1) = submesh_material(&assets, "materials/nocull.json", &empty).unwrap();
        assert_eq!((dt1, dw1, cull1, m1.blend), (true, true, false, Blend::Additive));

        let (_, _, _, cull_default) = submesh_material(&assets, "materials/user_cull.json", &empty).unwrap();
        assert!(cull_default);
        let mut props = std::collections::HashMap::new();
        props.insert("cull_opt".into(), serde_json::Value::String("nocull".into()));
        let (_, _, _, cull_over) = submesh_material(&assets, "materials/user_cull.json", &props).unwrap();
        assert!(!cull_over);

        assert!(submesh_material(&assets, "materials/missing.json", &empty).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scene_model_budget_counts_submeshes_and_detects_skinned_casters() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_model_budget_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("models")).unwrap();
        // Build a 2-mesh MDLV0023 (static + skinned)
        let mut raw = b"MDLV0023\0".to_vec();
        for v in [0xfu32, 1, 2] {
            raw.extend(v.to_le_bytes());
        }
        for (mat, vflags, stride) in [("a.json", 0xfu32, 48usize), ("b.json", 0x180_000f, 80)] {
            raw.extend(mat.as_bytes());
            raw.push(0);
            raw.extend(0u32.to_le_bytes());
            raw.extend([0u8; 24]);
            raw.extend(vflags.to_le_bytes());
            raw.extend((stride as u32 * 3).to_le_bytes());
            raw.extend(vec![0u8; stride * 3]);
            raw.extend(6u32.to_le_bytes());
            for i in [0u16, 1, 2] {
                raw.extend(i.to_le_bytes());
            }
            raw.extend([0u8; 6]);
        }
        raw.push(0);
        std::fs::write(dir.join("models/multi.mdl"), &raw).unwrap();
        // Static-only 1-mesh model
        std::fs::write(dir.join("models/static.mdl"), crate::mdl::static_mdl_bytes("a.json")).unwrap();
        let assets = scene::Assets::open(&dir, None).unwrap();

        let make_layer = |path: &str, cast_shadow: bool| scene::Layer::Image(scene::Image {
            id: 1,
            parent: None,
            name: "m".into(),
            visible: true,
            xform: Xform { origin: [0.0; 3], scale: [1.0; 3], angle: 0.0, angles: [0.0; 3] },
            local_xform: Xform { origin: [0.0; 3], scale: [1.0; 3], angle: 0.0, angles: [0.0; 3] },
            size: [0.0; 2],
            fullscreen: false,
            passthrough: false,
            solidlayer: false,
            copy_background: false,
            alignment: "center".into(),
            alpha: 1.0,
            brightness: 1.0,
            color: [1.0; 3],
            color_blend: 0,
            material: scene::Material {
                shader: "generic4".into(),
                refract: false,
                refract_amount: 0.0,
                blend: Blend::Opaque,
                alpha_test: false,
                overbright: 1.0,
                depth_test: true,
                depth_write: true,
                cull: true,
                textures: vec![],
                combos: vec![],
                constants: vec![],
            },
            effects: vec![],
            puppet: None,
            anim_layers: vec![],
            model: Some(scene::Model { mesh: scene::ModelMesh::File(path.into()), depth_test: true, depth_write: true, cull: true, cast_shadow }),
            shape_quad: false,
            perspective: true,
            cast_shadow: false,
        });

        assert_eq!(
            scene_model_budget(&[make_layer("models/multi.mdl", false)], &assets),
            ModelBudget { extra_submeshes: 1, skinned_caster: false }
        );
        // soft blending on the second submesh alone also needs the depth buffer
        let reads_depth = |path: &str| layer_uses_full_depth(&make_layer(path, false), &assets, &std::collections::HashMap::new());
        std::fs::write(dir.join("a.json"), br#"{"passes":[{"shader":"generic4"}]}"#).unwrap();
        std::fs::write(dir.join("b.json"), br#"{"passes":[{"shader":"generic4","combos":{"SOFTBLENDING":1}}]}"#).unwrap();
        assert!(reads_depth("models/multi.mdl") && !reads_depth("models/static.mdl"));
        assert_eq!(
            scene_model_budget(&[make_layer("models/multi.mdl", true)], &assets),
            ModelBudget { extra_submeshes: 1, skinned_caster: true }
        );
        assert_eq!(
            scene_model_budget(&[make_layer("models/static.mdl", true)], &assets),
            ModelBudget { extra_submeshes: 0, skinned_caster: false }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lit_particle_shader_and_combo_selection_matches_we() {
        let mut mat = scene::Material {
            shader: "genericparticle".into(),
            refract: false,
            refract_amount: 0.05,
            blend: Blend::Translucent,
            alpha_test: false,
            overbright: 1.0,
            depth_test: false,
            depth_write: false,
            cull: false,
            textures: vec!["particle/halo".into()],
            combos: vec![],
            constants: vec![],
        };
        assert!(!particle_is_lit(&mat));
        mat.combos.push(("LIGHTING".into(), 0));
        assert!(!particle_is_lit(&mat));
        mat.combos = vec![("lighting".into(), 1)];
        assert!(particle_is_lit(&mat));

        assert_eq!(particle_shader_name("genericparticle", particles::Renderer::Sprite), "genericparticle");
        assert_eq!(
            particle_shader_name("genericparticle", particles::Renderer::SpriteTrail { length: 0.1, min_len: 0.0, max_len: 10.0 }),
            "genericparticle"
        );
        assert_eq!(
            particle_shader_name("genericparticle", particles::Renderer::Rope { subdiv: 2, uv_scale: 1.0 }),
            "genericropeparticle"
        );
        assert_eq!(
            particle_shader_name("", particles::Renderer::RopeTrail { length: 1.0, segments: 4, subdiv: 1, uv_scale: 1.0 }),
            "genericropeparticle"
        );
        assert_eq!(
            particle_shader_name("custom_particle", particles::Renderer::Rope { subdiv: 2, uv_scale: 1.0 }),
            "custom_particle"
        );

        mat.combos = vec![
            ("LIGHTING".into(), 1),
            ("AMBIENTLIGHTING".into(), 0),
            ("DOUBLESIDEDLIGHTING".into(), 1),
            ("CUTOUT".into(), 1),
            ("NORMALMAP".into(), 0),
            ("GS_ENABLED".into(), 1),
            ("SPRITESHEET".into(), 1),
            ("SPRITESHEETBLEND".into(), 1),
            ("SOFTBLENDING".into(), 1),
            ("DEPTHOFFSET".into(), 1),
        ];
        let mut lights = vec![
            Light { id: 1, kind: LightKind::Point, color: [1.0; 3], intensity: 2.0, radius: 400.0, exponent: 2.0, cones: [20.0, 30.0], origin: [0.0; 3], axis: [0.0, 0.0, -1.0], up: [0.0, 1.0, 0.0], end: [0.0; 3], shadow: true, cookie: None, near: 1.0, penumbra: 1.0, cascades: [3.0, 10.0, 100.0] },
            Light { id: 2, kind: LightKind::Spot, color: [1.0; 3], intensity: 1.0, radius: 500.0, exponent: 1.0, cones: [20.0, 35.0], origin: [10.0; 3], axis: [0.0, 0.0, -1.0], up: [0.0, 1.0, 0.0], end: [0.0; 3], shadow: true, cookie: Some("cookie/window".into()), near: 1.0, penumbra: 1.0, cascades: [3.0, 10.0, 100.0] },
            Light { id: 3, kind: LightKind::Directional, color: [1.0; 3], intensity: 1.0, radius: 0.0, exponent: 1.0, cones: [20.0, 30.0], origin: [0.0; 3], axis: [0.0, -1.0, 0.0], up: [0.0, 0.0, 1.0], end: [0.0; 3], shadow: false, cookie: None, near: 1.0, penumbra: 1.0, cascades: [3.0, 10.0, 100.0] },
        ];
        let combos: BTreeMap<String, i32> = particle_lit_combos(&mat, &lights, &PLAIN, true).into_iter().collect();
        assert_eq!(combos.get("LIGHTING"), Some(&1));
        assert_eq!(combos.get("AMBIENTLIGHTING"), Some(&0));
        assert_eq!(combos.get("DOUBLESIDEDLIGHTING"), Some(&1));
        assert_eq!(combos.get("CUTOUT"), Some(&1));
        assert_eq!(combos.get("HDR"), Some(&1));
        assert_eq!(combos.get("LIGHTS_POINT"), Some(&1));
        assert_eq!(combos.get("LIGHTS_POINT_SHADOW"), Some(&1));
        assert_eq!(combos.get("LIGHTS_SPOT"), Some(&1));
        assert_eq!(combos.get("LIGHTS_SPOT_SHADOW_COOKIE"), Some(&1));
        assert_eq!(combos.get("LIGHTS_DIRECTIONAL"), Some(&1));
        assert_eq!(combos.get("LIGHTS_SHADOW_MAPPING"), Some(&1));
        assert_eq!(combos.get("LIGHTS_SHADOW_MAPPING_QUALITY"), Some(&2));
        assert_eq!(combos.get("LIGHTS_COOKIE"), Some(&1));
        assert_eq!(combos.get("NORMALMAP"), Some(&0));
        for stripped in ["GS_ENABLED", "SPRITESHEET", "SPRITESHEETBLEND", "SOFTBLENDING", "DEPTHOFFSET", "SCENE_ORTHO"] {
            assert!(!combos.contains_key(stripped), "unexpected combo {stripped} in {combos:?}");
        }
        lights.clear();
        let no_hdr: BTreeMap<String, i32> = particle_lit_combos(&mat, &lights, &PLAIN, false).into_iter().collect();
        assert!(!no_hdr.contains_key("HDR"));
        assert!(!no_hdr.contains_key("LIGHTS_SHADOW_MAPPING"));
    }

    #[test]
    fn lit_particle_view_preserves_world_z_and_camera_spaces() {
        let scene = [1920.0, 1080.0];
        let out = [1920.0, 1080.0];
        let place_n = Mat4::IDENTITY;
        let vp = place_n * cover(scene, out);
        let par = Mat4::IDENTITY;
        let oeye = ortho_eye(scene, [0.0, 0.0]);
        let persp = PerspView {
            vp: model_view_proj_3d(scene, out, 50.0, 1.0, [0.0; 3]).0,
            proj: Mat4::IDENTITY,
            face: Mat4::IDENTITY,
            eye: Vec3::new(10.0, 20.0, 300.0),
            right: Vec3::new(0.0, 0.0, 1.0),
            up: Vec3::Y,
        };
        let xf = Xform { origin: [128.0, 319.0, 0.0], scale: [0.5, 0.5, 0.5], angle: 0.0, angles: [0.0; 3] };

        // 1. 2D ortho without depth test: world model keeps z, mvp matches particle_mvp, eye is ortho_eye.
        let v_flat = particle_lighting_view(true, scene, out, place_n, vp, par, &persp, oeye, 50.0, [0.0; 3], 0, xf, false, true);
        assert_eq!(v_flat.eye, oeye);
        assert!((v_flat.model.transform_point3(Vec3::new(0.0, 0.0, 200.0)).z - 100.0).abs() < 1e-4);
        assert_eq!(v_flat.mvp, particle_mvp(scene, out, place_n, vp, 50.0, 0, xf, [0.0; 3]));
        // CCW lwpe_corners in Vulkan y-down ortho maps +x right, +y down, so COUNTER_CLOCKWISE is front-facing.
        assert_eq!(persp_front_face(v_flat.face_vp, v_flat.face_model, true), vk::FrontFace::COUNTER_CLOCKWISE);

        // 2. 2D ortho with depth test: z maps through ortho_depth() matching ortho 3D models.
        let v_depth = particle_lighting_view(true, scene, out, place_n, vp, par, &persp, oeye, 50.0, [0.0; 3], 0, xf, true, true);
        let z0 = v_depth.mvp.project_point3(Vec3::ZERO).z;
        let z_front = v_depth.mvp.project_point3(Vec3::new(0.0, 0.0, 2000.0)).z; // world z = +1000
        let z_back = v_depth.mvp.project_point3(Vec3::new(0.0, 0.0, -2000.0)).z; // world z = -1000
        assert!((z0 - 0.5).abs() < 1e-4 && (z_front - 0.25).abs() < 1e-4 && (z_back - 0.75).abs() < 1e-4, "{z0} {z_front} {z_back}");

        // 3. 2D ortho perspective particle (flags & 4): eye sits at (scene/2 + shake.xy, 1000 + shake.z).
        let shake = [12.0, -8.0, 5.0];
        let v_p = particle_lighting_view(true, scene, out, place_n, vp, par, &persp, oeye, 50.0, shake, 4, xf, false, true);
        assert_eq!(v_p.eye, Vec3::new(972.0, 532.0, 1005.0));
        assert_eq!(v_p.mvp, particle_mvp(scene, out, place_n, vp, 50.0, 4, xf, shake));
        assert_eq!(v_p.face_model, Mat4::IDENTITY);

        // 4. 3D scene (ortho = false): sprites billboard into camera axes; trails/ropes keep local XY.
        let xf_rot = Xform { origin: [0.0; 3], scale: [1.0; 3], angle: std::f32::consts::FRAC_PI_2, angles: [0.0, 0.0, std::f32::consts::FRAC_PI_2] };
        let v_3d = particle_lighting_view(false, scene, out, place_n, vp, par, &persp, oeye, 50.0, [0.0; 3], 0, xf_rot, true, true);
        assert_eq!(v_3d.eye, persp.eye);
        assert_eq!(v_3d.view_right, persp.right);
        assert_eq!(v_3d.view_up, persp.up);
        assert_eq!(v_3d.face_model, Mat4::IDENTITY);
        let world_r = v_3d.model.transform_vector3(v_3d.orient_right).normalize();
        assert!((world_r - persp.right).length() < 1e-4, "world_r={world_r:?} vs persp.right={:?}", persp.right);

        let v_3d_trail = particle_lighting_view(false, scene, out, place_n, vp, par, &persp, oeye, 50.0, [0.0; 3], 0, xf_rot, true, false);
        assert_eq!((v_3d_trail.orient_right, v_3d_trail.orient_up), (Vec3::X, Vec3::Y));
        assert_eq!(v_3d_trail.face_model, v_3d_trail.model);

        // Untrusted LIGHTS_* combos from material files are stripped.
        let bad_mat = scene::Material {
            shader: "genericparticle".into(),
            refract: false,
            refract_amount: 0.05,
            blend: Blend::Translucent,
            alpha_test: false,
            overbright: 1.0,
            depth_test: false,
            depth_write: false,
            cull: false,
            textures: vec![],
            combos: vec![("LIGHTING".into(), 1), ("LIGHTS_POINT".into(), 100_000), ("LIGHTS_SHADOW_MAPPING".into(), 1), ("NORMALMAP".into(), 0)],
            constants: vec![],
        };
        let sanitized = particle_lit_combos(&bad_mat, &[], &PLAIN, false);
        assert!(!sanitized.iter().any(|(k, _)| k.starts_with("LIGHTS_")));
        assert!(sanitized.contains(&("NORMALMAP".into(), 0)));
    }

    #[test]
    fn lit_particle_static_uniforms_write_shadow_atlas_texel_slot4_and_overbright() {
        let Some(g) = crate::ctl::assets().filter(|p| p.join("shaders/common.h").exists()) else { return };
        let assets = Assets::open(&g, Some(g.clone())).unwrap();
        let lights = vec![Light {
            id: 28,
            kind: LightKind::Point,
            color: [6.44, 6.44, 6.44],
            intensity: 6.44,
            radius: 811.69,
            exponent: 2.0,
            cones: [20.0, 30.0],
            origin: [281.8, 315.2, 162.0],
            axis: [0.0, 0.0, -1.0],
            up: [0.0, 1.0, 0.0],
            end: [0.0; 3],
            shadow: true,
            cookie: None,
            near: 1.0,
            penumbra: 1.0,
            cascades: [3.0, 10.0, 100.0],
        }];
        let mat = scene::Material {
            shader: "genericparticle".into(),
            refract: false,
            refract_amount: 0.05,
            blend: Blend::Translucent,
            alpha_test: false,
            overbright: 2.5,
            depth_test: true,
            depth_write: false,
            cull: false,
            textures: vec!["particle/halo".into()],
            combos: vec![("LIGHTING".into(), 1)],
            constants: vec![("ui_editor_properties_overbright".into(), serde_json::json!(2.5))],
        };
        let combos = particle_lit_combos(&mat, &lights, &PLAIN, false);
        let sh = shader::compile_particle_shader(&assets, "genericparticle", &combos, &[(0, 0)], 0, 0).expect("compile");
        let mut buf = vec![0u8; sh.ubo_size];
        let mut slots: [Option<TexRef>; FX_SLOTS] = std::array::from_fn(|_| None);
        slots[4] = Some(TexRef::ShadowAtlas);
        write_particle_static_uniforms(&sh, &mut buf, [0.2, 0.3, 0.4], [0.1, 0.2, 0.3], &lights, &PLAIN, &mat.constants, [0.0, 0.0, 0.5, 0.5], &slots);

        let read_f32s = |name: &str, n: usize| -> Vec<f32> {
            let f = sh.ubo_fields.iter().find(|f| f.name == name).unwrap_or_else(|| panic!("missing {name}"));
            (0..n).map(|i| f32::from_ne_bytes(buf[f.offset + i * 4..f.offset + i * 4 + 4].try_into().unwrap())).collect()
        };
        assert_eq!(read_f32s("g_LightAmbientColor", 3), [0.2, 0.3, 0.4]);
        assert_eq!(read_f32s("g_Overbright", 1), [2.5]);
        assert_eq!(read_f32s("g_Texture0UvRect", 4), [0.0, 0.0, 0.5, 0.5]);
        let [w, h] = PLAIN.atlas_size(1).map(|v| v as f32);
        assert_eq!(read_f32s("g_Texture4Texel", 4), [1.0 / w, 1.0 / h, w, h]);
        assert_eq!(read_f32s("g_LPoint_Color", 4), [6.44, 6.44, 6.44, 811.69]);
        assert_eq!(read_f32s("g_LPoint_Origin", 4), [281.8, 315.2, 162.0, 2.0]);

        // Non-finite Workshop constant values must not poison valid defaults.
        let bad_consts = vec![("ui_editor_properties_overbright".into(), serde_json::json!("NaN"))];
        let mut buf2 = vec![0u8; sh.ubo_size];
        write_particle_static_uniforms(&sh, &mut buf2, [0.0; 3], [0.0; 3], &lights, &PLAIN, &bad_consts, [0.0, 0.0, 1.0, 1.0], &slots);
        let f = sh.ubo_fields.iter().find(|f| f.name == "g_Overbright").unwrap();
        let ob = f32::from_ne_bytes(buf2[f.offset..f.offset + 4].try_into().unwrap());
        assert_eq!(ob, 1.0);
    }

    #[test]
    fn we_collisionmodel_preview_lit_particle_scene_parses_and_compiles() {
        let Some(g) = crate::ctl::assets().filter(|p| p.join("shaders/common.h").exists()) else { return };
        let preview = g.join("scenes/particleelementpreviews/collisionmodel");
        if !preview.join("scene.json").exists() {
            return;
        }
        let assets = Assets::open(&preview, Some(g)).unwrap();
        let sc = scene::load(&assets).unwrap();
        let p = sc.layers.iter().find_map(|l| match l {
            scene::Layer::Particles(p) => Some(p),
            _ => None,
        }).expect("collisionmodel preview has a particle layer");
        let mat = p.material.as_ref().expect("particle material");
        assert!(particle_is_lit(mat));
        assert!(mat.depth_test && !mat.depth_write);
        assert_eq!(sc.lights.len(), 1);
        assert_eq!(sc.lights[0].kind, LightKind::Point);
        // collisionmodel's sphere does not set castshadow, so limit_shadows clears shadow.
        assert!(!sc.lights[0].shadow);

        let sim = particles::Sim::new(&p.system, &p.over, 1);
        let sh_name = particle_shader_name(&mat.shader, sim.renderer);
        assert_eq!(sh_name, "genericparticle");
        let combos = particle_lit_combos(mat, &sc.lights, &PLAIN, false);
        let sh = shader::compile_particle_shader(&assets, sh_name, &combos, &[(0, 0)], 0, 0)
            .expect("compile collisionmodel lit particle shader");
        assert!(sh.ubo_fields.iter().any(|f| f.name == "g_LPoint_Color"));
        assert!(sh.default_textures.iter().all(|(_, n)| n != "_rt_shadowAtlas"));

        // With a shadow caster present, the same lit particle material binds _rt_shadowAtlas on slot 4.
        let mut shadowed_lights = sc.lights.clone();
        shadowed_lights[0].shadow = true;
        let sh_combos = particle_lit_combos(mat, &shadowed_lights, &PLAIN, false);
        let sh_shadow = shader::compile_particle_shader(&assets, sh_name, &sh_combos, &[(0, 0)], 0, 0)
            .expect("compile shadowed collisionmodel lit particle shader");
        assert!(sh_shadow.default_textures.contains(&(4, "_rt_shadowAtlas".into())));
        assert!(sh_shadow.ubo_fields.iter().any(|f| f.name == "g_Texture4Texel"));
        assert!(sh_shadow.ubo_fields.iter().any(|f| f.name == "g_LFeature_ShadowPointProjection"));
    }

    #[test]
    fn fade_overlay_push_uses_scaled_schemecolor_and_skips_zero_or_nan_alpha() {
        let tint = crate::camera_path::fade_color([1.0, 0.5, 0.25]);
        assert!(super::fade_overlay_push(tint, 0.0).is_none());
        assert!(super::fade_overlay_push(tint, -0.2).is_none());
        assert!(super::fade_overlay_push(tint, f32::NAN).is_none());
        let p = super::fade_overlay_push(tint, 0.5).expect("positive alpha draws fade quad");
        assert_eq!(p.mvp, Mat4::IDENTITY.to_cols_array());
        assert_eq!(p.extra, [0.0, 2.0]);
        assert!((p.color[0] - 0.7).abs() < 1e-5 && (p.color[1] - 0.35).abs() < 1e-5 && (p.color[2] - 0.175).abs() < 1e-5 && (p.color[3] - 0.5).abs() < 1e-5);
        assert_eq!(super::fade_overlay_push(tint, 2.0).unwrap().color[3], 1.0);
    }

    #[test]
    fn srgb_to_linear_matches_iec_curve_and_clamps_invalid_values() {
        assert_eq!(super::srgb_to_linear_channel(0.0), 0.0);
        assert_eq!(super::srgb_to_linear_channel(-0.5), 0.0);
        assert_eq!(super::srgb_to_linear_channel(f32::NAN), 0.0);
        assert_eq!(super::srgb_to_linear_channel(f32::NEG_INFINITY), 0.0);
        assert!(super::srgb_to_linear_channel(f32::INFINITY).is_finite());
        assert!((super::srgb_to_linear_channel(0.04045) - (0.04045 / 12.92)).abs() < 1e-6);
        assert!((super::srgb_to_linear_channel(0.5) - 0.21404114).abs() < 1e-5);
        assert!((super::srgb_to_linear_channel(1.0) - 1.0).abs() < 1e-6);
        assert!(super::srgb_to_linear_channel(2.0) > 1.0);
    }

    #[test]
    fn linear_scrgb_to_pq2020_matches_st2084_reference_points_and_preserves_white() {
        // Exact 0 -> 0 black.
        assert_eq!(super::linear_scrgb_to_pq2020([0.0, 0.0, 0.0]), [0.0, 0.0, 0.0]);
        assert_eq!(super::linear_scrgb_to_pq2020([f32::NAN, -1.0, f32::NEG_INFINITY]), [0.0, 0.0, 0.0]);

        // 203 cd/m² SDR white (203/80 = 2.5375) -> PQ ≈ 0.5807, neutral across all 3 channels.
        let pq_203 = super::linear_scrgb_to_pq2020([203.0 / 80.0; 3]);
        for c in pq_203 {
            assert!((c - 0.5806888).abs() < 1e-4, "expected 203 nits -> PQ ~0.5807, got {c}");
        }
        assert!((pq_203[0] - pq_203[1]).abs() < 1e-5 && (pq_203[1] - pq_203[2]).abs() < 1e-5);

        // 1000 cd/m² white (1000/80 = 12.5) -> PQ ≈ 0.7518.
        let pq_1000 = super::linear_scrgb_to_pq2020([1000.0 / 80.0; 3]);
        for c in pq_1000 {
            assert!((c - 0.751827).abs() < 1e-4, "expected 1000 nits -> PQ ~0.7518, got {c}");
        }

        // 10000 cd/m² white and +inf saturate cleanly at 1.0.
        let pq_10000 = super::linear_scrgb_to_pq2020([10000.0 / 80.0; 3]);
        for c in pq_10000 {
            assert!((c - 1.0).abs() < 1e-5, "expected 10000 nits -> PQ 1.0, got {c}");
        }
        assert_eq!(super::linear_scrgb_to_pq2020([f32::INFINITY; 3]), [1.0, 1.0, 1.0]);

        // Rec.709 red primary maps strictly inside Rec.2020 gamut (R > G > B > 0).
        let pq_red = super::linear_scrgb_to_pq2020([203.0 / 80.0, 0.0, 0.0]);
        assert!(pq_red[0] > pq_red[1] && pq_red[1] > pq_red[2] && pq_red[2] > 0.0);
    }

    #[test]
    fn display_hdr_transfer_matches_we_white_scale_boost_and_sanitization() {
        let [sdr_white_scale, hdr_boost] = crate::wl::DEFAULT_HDR_PARAMS; // 203/80 = 2.5375, (1000-203)/80 = 9.9625
        let peak_scale = sdr_white_scale + hdr_boost; // 1000/80 = 12.5

        // SDR mid-gray linear scRGB scales by sdr_white_scale.
        let sdr_lin = super::display_hdr_linear_graded([0.5, 0.5, 0.5], [0.0; 3], sdr_white_scale, hdr_boost, None, None);
        for c in sdr_lin {
            assert!((c - 0.21404114 * sdr_white_scale).abs() < 1e-4);
        }

        // SDR white (albedo = 1.0, bloom = 0.0) produces 203 nits -> PQ ≈ 0.5807.
        let white_pq = super::display_hdr_transfer([1.0, 1.0, 1.0], [0.0; 3], sdr_white_scale, hdr_boost);
        for c in white_pq {
            assert!((c - 0.5806888).abs() < 1e-4, "expected SDR white PQ ~0.5807, got {c}");
        }

        // Bright >1.0 scene pixels preserve their excess above 1.0 (not clipped to SDR white).
        let bright_lin = super::display_hdr_linear_graded([2.0, 2.0, 2.0], [0.0; 3], sdr_white_scale, hdr_boost, None, None);
        let bright_pq = super::display_hdr_transfer([2.0, 2.0, 2.0], [0.0; 3], sdr_white_scale, hdr_boost);
        for i in 0..3 {
            assert!(bright_lin[i] > sdr_white_scale, "expected >1.0 scene pixel preserved above SDR white");
            assert!(bright_pq[i] > white_pq[i] && bright_pq[i] <= 1.0);
        }

        // Strong bloom lifts luma to >= 5.0 so hdr_factors reaches sdr_white_scale + hdr_boost (= 1000/80 = 12.5).
        let highlight_lin = super::display_hdr_linear_graded([1.0, 1.0, 1.0], [0.0, 7.0, 0.0], sdr_white_scale, hdr_boost, None, None);
        assert!((highlight_lin[0] - peak_scale).abs() < 1e-4, "expected peak scale {peak_scale}, got {}", highlight_lin[0]);
        assert!(highlight_lin[1].is_finite() && highlight_lin[1] > peak_scale && highlight_lin[1] <= super::HDR_MAX);
        let highlight_pq = super::display_hdr_transfer([1.0, 1.0, 1.0], [0.0, 7.0, 0.0], sdr_white_scale, hdr_boost);
        assert!(highlight_pq.iter().all(|c| c.is_finite() && *c >= 0.75 && *c <= 1.0));

        // Non-finite inputs (NaN, -inf, +inf) stay finite and clamped within [0.0, 1.0] PQ.
        let bad_base = super::display_hdr_transfer([f32::NAN, f32::NEG_INFINITY, f32::INFINITY], [0.0; 3], sdr_white_scale, hdr_boost);
        assert!(bad_base.iter().all(|c| c.is_finite() && (0.0..=1.0).contains(c)));
        assert!((bad_base[2] - 1.0).abs() < 1e-5);

        let inf_bloom = super::display_hdr_transfer([1.0; 3], [f32::INFINITY, f32::NEG_INFINITY, f32::NAN], sdr_white_scale, hdr_boost);
        assert!(inf_bloom.iter().all(|c| c.is_finite() && (0.0..=1.0).contains(c)));
        assert!((inf_bloom[0] - 1.0).abs() < 1e-5);
    }

    #[test]
    fn display_hdr_grading_matches_ultra_and_preserves_highlights_and_negative_hue() {
        let [sdr_white_scale, hdr_boost] = crate::wl::DEFAULT_HDR_PARAMS;
        let peak_scale = sdr_white_scale + hdr_boost;

        // GLSL fract(-0.25) == 0.75, so negative hue in hsv2rgb_cpu must match hue + 1.0.
        let neg = super::hsv2rgb_cpu([-0.25, 0.8, 0.9]);
        let pos = super::hsv2rgb_cpu([0.75, 0.8, 0.9]);
        for i in 0..3 {
            assert!((neg[i] - pos[i]).abs() < 1e-5, "negative hue mismatch on ch {i}: {neg:?} vs {pos:?}");
        }

        // Ultra-vs-DisplayHDR grading parity on SDR pixels (including negative hue and LUT).
        let invert_lut = |c: [f32; 3]| [1.0 - c[0], 1.0 - c[1], 1.0 - c[2]];
        let grade = Some([1.15, 1.25, 1.1, -0.25]);
        let lut = Some((0.4, invert_lut as fn([f32; 3]) -> [f32; 3]));
        let sample = [0.6, 0.3, 0.2];
        let ultra_srgb = super::ultra_sdr_transfer_graded(sample, [0.0; 3], grade, lut);
        let dhdr_lin = super::display_hdr_linear_graded(sample, [0.0; 3], sdr_white_scale, hdr_boost, grade, lut);
        for i in 0..3 {
            let expected = super::srgb_to_linear_channel(ultra_srgb[i]) * sdr_white_scale;
            assert!((dhdr_lin[i] - expected).abs() < 1e-4, "Ultra vs DisplayHDR parity failed on ch {i}: {dhdr_lin:?} vs {expected}");
        }

        // High contrast (> 1) on dark pixels produces negative intermediate values that sanitize cleanly to 0.
        let high_contrast = [1.0, 3.0, 1.0, 0.0];
        let dark = super::display_hdr_transfer_graded([0.1, 0.0, 0.2], [0.0; 3], sdr_white_scale, hdr_boost, Some(high_contrast), None);
        assert_eq!(dark, [0.0, 0.0, 0.0]);

        // Full-strength LUT grades the [0, 1] SDR base without clipping HDR bloom or >1.0 highlights above SDR white.
        let lut_hdr = super::display_hdr_linear_graded(
            [0.0, 0.0, 0.0],
            [0.0, 7.0, 0.0],
            sdr_white_scale,
            hdr_boost,
            None,
            Some((1.0, invert_lut)),
        );
        assert!((lut_hdr[0] - peak_scale).abs() < 1e-4);
        assert!(lut_hdr[1] > peak_scale && lut_hdr[1] <= super::HDR_MAX);
        assert!((lut_hdr[2] - peak_scale).abs() < 1e-4);
    }

    #[test]
    fn working_format_keeps_sdr_scenes_unorm_on_hdr_swapchain() {
        let sdr = vk::Format::B8G8R8A8_UNORM;
        let rgba = vk::Format::R8G8B8A8_UNORM;
        let pq10 = vk::Format::A2B10G10R10_UNORM_PACK32;
        let fp16 = super::HDR_FORMAT;

        assert_eq!(super::working_sdr_format(sdr, false), sdr);
        assert_eq!(super::working_sdr_format(rgba, false), rgba);
        assert_eq!(super::working_sdr_format(pq10, true), sdr);
        assert_eq!(super::working_sdr_format(fp16, true), sdr);
        // Non-HDR FP16 fallback swapchain keeps its own swapchain format when swapchain_hdr == false.
        assert_eq!(super::working_sdr_format(fp16, false), fp16);

        assert_eq!(super::scene_working_format(pq10, true, false), sdr);
        assert_eq!(super::scene_working_format(pq10, true, true), fp16);
        assert_eq!(super::scene_working_format(fp16, true, false), sdr);
        assert_eq!(super::scene_working_format(fp16, true, true), fp16);
        assert_eq!(super::scene_working_format(sdr, false, false), sdr);
        assert_eq!(super::scene_working_format(sdr, false, true), fp16);
    }

    #[test]
    fn hdr_linear_fade_blends_in_linear_light_before_pq2020_and_video_pipeline_writes_alpha() {
        let sdr_scale = crate::wl::DEFAULT_HDR_PARAMS[0];

        // Inactive/invalid fades encode [0.0; 4] so video.frag skips fade mixing.
        assert_eq!(super::hdr_fade_push_color([1.0, 1.0, 1.0], 0.0), [0.0; 4]);
        assert_eq!(super::hdr_fade_push_color([1.0, 1.0, 1.0], -0.25), [0.0; 4]);
        assert_eq!(super::hdr_fade_push_color([1.0, 1.0, 1.0], f32::NAN), [0.0; 4]);
        assert_eq!(super::hdr_fade_push_color([0.5, 0.25, 0.0], 1.5), [0.5, 0.25, 0.0, 1.0]);

        // 50% white fade over black blends in linear light to 101.5 nits (~0.5096 PQ),
        // NOT post-PQ alpha blending (0.5 * 0.5807 = 0.2903, ~8.9 nits).
        let half_white_pq = super::hdr_linear_fade_pq2020([0.0; 3], [1.0, 1.0, 1.0], 0.5, sdr_scale);
        let expected_101_5 = super::linear_scrgb_to_pq2020([101.5 / 80.0; 3]);
        for i in 0..3 {
            assert!((half_white_pq[i] - expected_101_5[i]).abs() < 1e-5, "ch {i}: {half_white_pq:?} vs {expected_101_5:?}");
            assert!(half_white_pq[i] > 0.50, "50% white fade must be ~0.5096 PQ (101.5 nits), not ~0.2903 (~8.9 nits): {half_white_pq:?}");
        }

        // 50% black fade over 203-nit white also hits 101.5 nits.
        let half_black_pq = super::hdr_linear_fade_pq2020([sdr_scale; 3], [0.0; 3], 0.5, sdr_scale);
        for i in 0..3 {
            assert!((half_black_pq[i] - expected_101_5[i]).abs() < 1e-5);
        }

        // 0% fade preserves 1000-nit highlights untouched; 100% white fade hits exact 203 nits.
        let peak_1000 = [1000.0 / 80.0; 3];
        assert_eq!(super::hdr_linear_fade_pq2020(peak_1000, [0.0; 3], 0.0, sdr_scale), super::linear_scrgb_to_pq2020(peak_1000));
        let full_white = super::hdr_linear_fade_pq2020(peak_1000, [1.0; 3], 1.0, sdr_scale);
        for c in full_white {
            assert!((c - 0.5806888).abs() < 1e-4, "100% white fade must hit 203 nits (~0.5807 PQ), got {c}");
        }

        // Video/post/transition pipelines must include the alpha write mask so transparent FP16 HDR outputs keep alpha = 1.0.
        for blend in [super::Blend::Opaque, super::Blend::Translucent, super::Blend::Additive] {
            let att = super::video_pipeline_blend_att(blend);
            assert!(att.color_write_mask.contains(vk::ColorComponentFlags::A), "blend {blend:?} must write alpha");
            assert_eq!(att.color_write_mask, vk::ColorComponentFlags::RGBA);
        }
    }

    #[test]
    fn hdr_transition_pq2020_ext_srgb_roundtrip_and_sdr_white_cap() {
        // Push constant signals HDR only when the swapchain is HDR.
        assert_eq!(super::transition_push(0.5, 8, 16.0 / 9.0, 0.25, true).size, [1.0, 0.0]);
        assert_eq!(super::transition_push(0.5, 8, 16.0 / 9.0, 0.25, false).size, [0.0, 0.0]);

        // Exact black round-trips to exact black.
        assert_eq!(super::pq2020_to_ext_srgb([0.0; 3]), [0.0; 3]);
        assert_eq!(super::ext_srgb_to_pq2020([0.0; 3]), [0.0; 3]);

        // SDR white constant 1.0 encodes to 203 nits (~0.5807 PQ), NOT 1.0 (10,000 nits).
        let pq_white = super::ext_srgb_to_pq2020([1.0, 1.0, 1.0]);
        for c in pq_white {
            assert!((c - 0.5806888).abs() < 1e-4, "expected ~0.5807 PQ for 203-nit white, got {c}");
        }
        let srgb_white = super::pq2020_to_ext_srgb(pq_white);
        for c in srgb_white {
            assert!((c - 1.0).abs() < 1e-4, "expected 1.0 ext sRGB for 203-nit white, got {c}");
        }
        let pq_white_rt = super::ext_srgb_to_pq2020(srgb_white);
        for i in 0..3 {
            assert!((pq_white_rt[i] - pq_white[i]).abs() < 1e-4);
        }

        // 1000-nit HDR highlight and saturated Rec.709 color round-trip cleanly.
        let pq_1000 = super::linear_scrgb_to_pq2020([1000.0 / 80.0; 3]);
        let ext_1000 = super::pq2020_to_ext_srgb(pq_1000);
        assert!(ext_1000[0] > 1.5, "1000-nit highlight stays > 1.0 in extended sRGB: {ext_1000:?}");
        let pq_1000_rt = super::ext_srgb_to_pq2020(ext_1000);
        for i in 0..3 {
            assert!((pq_1000_rt[i] - pq_1000[i]).abs() < 1e-4);
        }

        let pq_color = super::linear_scrgb_to_pq2020([5.0, 1.25, 0.25]);
        let pq_color_rt = super::ext_srgb_to_pq2020(super::pq2020_to_ext_srgb(pq_color));
        for i in 0..3 {
            assert!((pq_color_rt[i] - pq_color[i]).abs() < 1e-4, "channel {i}: {pq_color:?} vs {pq_color_rt:?}");
        }

        // NaN / negative inputs clamp to 0.0 and extreme values cap at 1.0 (10,000 nits).
        assert_eq!(super::ext_srgb_to_pq2020([f32::NAN, -1.0, -0.0]), [0.0; 3]);
        assert_eq!(super::ext_srgb_to_pq2020([1000.0; 3]), [1.0; 3]);
    }

    #[test]
    fn apply_light_patch_updates_color_orientation_and_hides_when_invisible() {
        let mut l = Light {
            id: 10,
            kind: LightKind::Point,
            color: [1.0, 1.0, 1.0],
            intensity: 1.0,
            radius: 100.0,
            exponent: 2.0,
            cones: [20.0, 30.0],
            origin: [0.0; 3],
            axis: [1.0, 0.0, 0.0],
            up: [0.0, 1.0, 0.0],
            end: [0.0; 3],
            shadow: true,
            cookie: None,
            near: 0.05,
            penumbra: 1.0,
            cascades: [3.0, 10.0, 100.0],
        };
        let lp = crate::script::LightPatch {
            id: 10,
            light: "lpoint".into(),
            visible: true,
            color: [0.5, 1.0, 0.25],
            origin: [1.0, 2.0, 3.0],
            angles: [0.0, 0.0, std::f32::consts::FRAC_PI_2],
            intensity: 4.0,
            radius: 250.0,
            exponent: 3.0,
            innercone: 15.0,
            outercone: 40.0,
            lightsourcesize: 1.5,
            controlpoint: [5.0, 0.0, 0.0],
            cascades: [5.0, 20.0, 200.0],
            density: 1.0,
            volumetricsscattering: 0.5,
            volumetricsexponent: 2.0,
            distance: 100.0,
            castvolumetrics: false,
        };
        let wxf = Xform { origin: lp.origin, scale: [1.0; 3], angle: lp.angles[2], angles: lp.angles };
        super::apply_light_patch(&mut l, &lp, true, wxf, false);
        assert_eq!(l.color, [2.0, 4.0, 1.0]);
        assert_eq!((l.intensity, l.radius, l.exponent, l.cones, l.origin, l.near, l.cascades), (4.0, 250.0, 3.0, [15.0, 40.0], [1.0, 2.0, 3.0], 1.5, [5.0, 20.0, 200.0]));
        assert!(l.axis[0].abs() < 1e-5 && (l.axis[1] - 1.0).abs() < 1e-5);
        assert!((l.end[0] - 1.0).abs() < 1e-4 && (l.end[1] - 7.0).abs() < 1e-4);

        // Parented light keeps parent world translation/rotation and hides when parent is invisible;
        // orthographic point light keeps its fixed near plane (1.0).
        let parent_xf = Xform { origin: [100.0, 200.0, 0.0], scale: [1.0; 3], angle: 0.0, angles: [0.0; 3] };
        let child_world = scene::fold_xform(parent_xf, wxf);
        l.near = 1.0;
        super::apply_light_patch(&mut l, &lp, true, child_world, true);
        assert_eq!(l.origin, [101.0, 202.0, 3.0], "parent translation preserved");
        assert_eq!(l.near, 1.0, "ortho point light keeps fixed near=1.0");
        super::apply_light_patch(&mut l, &lp, false, child_world, true);
        assert_eq!(l.color, [0.0, 0.0, 0.0], "hidden parent zeroes light color");
    }

    #[test]
    fn filter_cursor_hits_stops_behind_disable_propagation() {
        let mut block = std::collections::HashSet::new();
        block.insert(2);
        // Draw order bottom-to-top: 1, 2 (blocks when visible), 3
        let hits = super::filter_cursor_hits(&[1, 2, 3], &block, |_| true, |id| id != 3, |_| true);
        assert_eq!(hits, vec![2], "visible layer 2 absorbs cursor and hides layer 1 behind it");
        // Even if visible layer 2 has no cursor listener itself, disablepropagation shields layer 1 behind it.
        let shielded = super::filter_cursor_hits(&[1, 2], &block, |id| id == 1, |_| true, |_| true);
        assert!(shielded.is_empty());
        // A hidden layer with disablepropagation still receives its own cursor hits (like 2955378002)
        // but does NOT block layers behind it.
        let hidden_block = super::filter_cursor_hits(&[1, 2], &block, |_| true, |_| true, |id| id != 2);
        assert_eq!(hidden_block, vec![2, 1]);
        // If layer 2 does not cover the cursor, layer 1 still gets the hit.
        let miss = super::filter_cursor_hits(&[1, 2], &block, |_| true, |id| id == 1, |_| true);
        assert_eq!(miss, vec![1]);
    }

    #[test]
    fn filter_cursor_hits_skips_geometry_for_noninteractive_layers() {
        let block = std::collections::HashSet::new();
        let hits = super::filter_cursor_hits(
            &[1, 2],
            &block,
            |_| false,
            |_| panic!("noninteractive layers without disable-propagation must not call hit-box geometry"),
            |_| true,
        );
        assert!(hits.is_empty());
    }

    #[test]
    fn rate_zero_video_reopen_args_avoid_zero_rate_and_check_source() {
        assert!(super::video_reopen_allowed("video.mp4"));
        assert!(!super::video_reopen_allowed(""));
        let args = crate::video::texture_args_with_rate("video.mp4", [320, 180], 30.0, 2.5, 0.0, false);
        assert!(args.windows(2).any(|w| w == ["-ss", "2.5"]));
        assert!(!args.iter().any(|a| a.contains("setpts")), "rate 0 reopen must not emit setpts=PTS/0: {args:?}");
    }

    #[test]
    fn apply_anim_patch_supports_pause_stop_and_same_tick_restart() {
        let mut al = crate::mdl::AnimLayer { anim_id: 1, blend: 1.0, rate: 2.0, additive: false, visible: true, paused: false, elapsed: 0.0, clock_active: false };
        let base = |playing, reset| crate::script::AnimPatch { obj_id: 1, anim_idx: 0, rate: None, blend: None, visible: None, additive: None, playing, reset };
        // Pause freezes at scene_time * rate
        super::apply_anim_patch(&mut al, &base(Some(false), false), 3.0);
        assert_eq!((al.clock_active, al.paused, al.elapsed), (true, true, 6.0));
        // Same-tick stop() + play() resets elapsed to 0 and keeps playing (paused = false)
        super::apply_anim_patch(&mut al, &base(Some(true), true), 5.0);
        assert_eq!((al.clock_active, al.paused, al.elapsed), (true, false, 0.0));
        // Standalone stop() resets elapsed to 0 and pauses
        al.elapsed = 4.0;
        super::apply_anim_patch(&mut al, &base(Some(false), true), 7.0);
        assert_eq!((al.paused, al.elapsed), (true, 0.0));
    }

    #[test]
    fn ssao_extent_and_texel_matches_we_2_9_74_caps_and_strides() {
        // 1080p: half-res 960x540 fits inside 1280x720 cap -> stride 2.0 at every level.
        for q in [SsaoQuality::Medium, SsaoQuality::High, SsaoQuality::Ultra] {
            assert_eq!(ssao_extent_and_texel(1920, 1080, q), ([960, 540], [960.0, 540.0, 2.0, 2.0]));
        }
        // 4K landscape: Medium/High capped to 1280x720 with stride 3.0; Ultra stays uncapped half-res 1920x1080.
        for q in [SsaoQuality::Medium, SsaoQuality::High] {
            assert_eq!(ssao_extent_and_texel(3840, 2160, q), ([1280, 720], [1280.0, 720.0, 3.0, 3.0]));
        }
        assert_eq!(ssao_extent_and_texel(3840, 2160, SsaoQuality::Ultra), ([1920, 1080], [1920.0, 1080.0, 2.0, 2.0]));

        // 4K portrait (2160x3840): cap flips to 720x1280 below Ultra, uncapped half-res at Ultra.
        assert_eq!(ssao_extent_and_texel(2160, 3840, SsaoQuality::High), ([720, 1280], [720.0, 1280.0, 3.0, 3.0]));
        assert_eq!(ssao_extent_and_texel(2160, 3840, SsaoQuality::Ultra), ([1080, 1920], [1080.0, 1920.0, 2.0, 2.0]));

        // Ultrawide 3440x1440 below Ultra: width-limited to 1280, height round(1440 * 1280 / 3440) = 536, fractional stride.
        let ([w, h], texel) = ssao_extent_and_texel(3440, 1440, SsaoQuality::Medium);
        assert_eq!((w, h), (1280, 536));
        assert!((texel[2] - 3440.0 / 1280.0).abs() < 1e-5 && (texel[3] - 1440.0 / 536.0).abs() < 1e-5, "{texel:?}");

        // Tiny / degenerate viewports clamp dimensions to at least 2 and stride to <= depth - 1.
        assert_eq!(ssao_extent_and_texel(2, 2, SsaoQuality::Medium), ([2, 2], [2.0, 2.0, 1.0, 1.0]));
        assert_eq!(ssao_extent_and_texel(1, 1, SsaoQuality::Ultra), ([2, 2], [2.0, 2.0, 1.0, 1.0]));
    }

    #[test]
    fn depth_linearize_and_ssao_ray_reconstruction_match_vulkan_projection() {
        let near = 0.05f32;
        let far = 5000.0f32;
        let aspect = 16.0 / 9.0;
        let fov = 60.0f32;
        let proj = proj_3d(aspect, fov, near, far);
        let lin = depth_linearize_params(proj);
        let linearize = |d: f32| (d * lin[2] + lin[3]) / (d * lin[0] + lin[1]);

        for &eye_z in &[near, 1.0, 25.0, 500.0, far] {
            let clip = proj * Vec4::new(0.0, 0.0, -eye_z, 1.0);
            let raw_d = clip.z / clip.w;
            assert!((0.0..=1.0 + f32::EPSILON).contains(&raw_d), "raw depth out of [0,1]: {raw_d}");
            let recovered = linearize(raw_d);
            // One f32 step of depth is worth `EPSILON / denominator` of relative eye depth, which grows towards the far plane.
            let tol = 1e-5 + 2.0 * f32::EPSILON / (raw_d * lin[0] + lin[1]).abs();
            assert!((recovered - eye_z).abs() / eye_z < tol, "eye_z={eye_z} raw_d={raw_d} recovered={recovered}");
            // Exact algebraic check in f64 confirms the linearization coefficients have zero bias.
            let z64 = eye_z as f64;
            let raw_d64 = (proj.z_axis.z as f64 * -z64 + proj.w_axis.z as f64) / z64;
            let rec64 = (raw_d64 * lin[2] as f64 + lin[3] as f64) / (raw_d64 * lin[0] as f64 + lin[1] as f64);
            assert!((rec64 - z64).abs() / z64 < 1e-5, "f64 eye_z={eye_z} rec64={rec64}");
        }

        // Orthographic depth linearization matches ortho_depth().
        let olin = ortho_depth_linearize_params();
        let olin_eval = |d: f32| (d * olin[2] + olin[3]) / (d * olin[0] + olin[1]);
        assert!((olin_eval(0.5) - ORTHO_Z).abs() < 1e-3);
        assert!((olin_eval(1.0) - 2.0 * ORTHO_Z).abs() < 1e-3);

        // SSAO ray reconstruction in ssao.frag (GLSL=1) maps Vulkan top-down UV back to exact right-handed view space,
        // both unflipped and horizontally flipped (cloned display).
        for flip_x in [1.0f32, -1.0] {
            let p = Mat4::from_scale(Vec3::new(flip_x, 1.0, 1.0)) * proj;
            let rv0 = ssao_proj_params(p);
            let uv_to_view = [2.0 / rv0[0], 2.0 / rv0[1]];
            for v in [Vec3::new(0.0, 0.0, -10.0), Vec3::new(3.5, 2.2, -15.0), Vec3::new(-4.0, -1.8, -20.0)] {
                let clip = p * v.extend(1.0);
                let uv = [(clip.x / clip.w) * 0.5 + 0.5, (clip.y / clip.w) * 0.5 + 0.5];
                let ray = Vec3::new((uv[0] - 0.5) * uv_to_view[0] + rv0[2] / rv0[0], (uv[1] - 0.5) * uv_to_view[1] + rv0[3] / rv0[1], -1.0);
                let eye_depth = clip.w;
                let reconstructed = ray * eye_depth;
                assert!((reconstructed - v).length() < 1e-4, "flip={flip_x} v={v:?} got={reconstructed:?}");
            }
        }
    }

    #[test]
    fn only_solid_or_cut_out_surfaces_enter_the_depth_prepass() {
        let sh = |frag_writes_depth, frag_discards| CompiledShader {
            vert_spv: vec![],
            frag_spv: vec![],
            ubo_fields: vec![],
            ubo_size: 0,
            params: vec![],
            default_textures: vec![],
            attrs: vec![],
            world_normal_varying: None,
            tex_coord_varying: None,
            frag_writes_depth,
            frag_discards,
        };
        let plain = sh(false, false);
        let solid = Some((true, true, true));
        assert!(in_depth_prepass(solid, Blend::Opaque, false, &plain));
        assert!(in_depth_prepass(solid, Blend::Translucent, true, &plain), "alphatocoverage is cut out");
        assert!(in_depth_prepass(solid, Blend::Opaque, true, &sh(false, true)), "the prepass repeats the alpha test");
        assert!(!in_depth_prepass(solid, Blend::Translucent, false, &plain));
        assert!(!in_depth_prepass(solid, Blend::Additive, false, &plain));
        assert!(!in_depth_prepass(solid, Blend::Opaque, false, &sh(false, true)), "its holes would count as solid");
        assert!(!in_depth_prepass(solid, Blend::Opaque, false, &sh(true, false)));
        for depth_cull in [None, Some((true, false, true)), Some((false, true, true))] {
            assert!(!in_depth_prepass(depth_cull, Blend::Opaque, false, &plain), "{depth_cull:?}");
        }
    }

    #[test]
    fn octahedral_normal_encoding_round_trips_and_reserves_zero_sentinel() {
        let encode = |n: Vec3| -> [u8; 2] {
            let len = n.x.abs() + n.y.abs() + n.z.abs();
            if len <= 1e-8 {
                return [0, 0];
            }
            let n = n / len;
            let mut oct = [n.x, n.y];
            if n.z < 0.0 {
                let sx = if oct[0] >= 0.0 { 1.0 } else { -1.0 };
                let sy = if oct[1] >= 0.0 { 1.0 } else { -1.0 };
                oct = [(1.0 - oct[1].abs()) * sx, (1.0 - oct[0].abs()) * sy];
            }
            oct.map(|c| ((c * (127.0 / 255.0) + (128.0 / 255.0)) * 255.0).round().clamp(0.0, 255.0) as u8)
        };
        let decode = |rg: [u8; 2]| -> Option<Vec3> {
            if rg[0] == 0 || rg[1] == 0 {
                return None;
            }
            let ox = (rg[0] as f32 / 255.0) * (255.0 / 127.0) - (128.0 / 127.0);
            let oy = (rg[1] as f32 / 255.0) * (255.0 / 127.0) - (128.0 / 127.0);
            let oz = 1.0 - ox.abs() - oy.abs();
            let mut v = Vec3::new(ox, oy, oz);
            if v.z < 0.0 {
                let sx = if v.x >= 0.0 { 1.0 } else { -1.0 };
                let sy = if v.y >= 0.0 { 1.0 } else { -1.0 };
                let fold = (-v.z).clamp(0.0, 1.0);
                v.x -= sx * fold;
                v.y -= sy * fold;
            }
            Some(v.normalize())
        };

        assert_eq!(encode(Vec3::ZERO), [0, 0]);
        assert!(decode([0, 0]).is_none());

        for dir in [
            Vec3::X,
            Vec3::NEG_X,
            Vec3::Y,
            Vec3::NEG_Y,
            Vec3::Z,
            Vec3::NEG_Z,
            Vec3::new(0.4, 0.7, 0.5).normalize(),
            Vec3::new(-0.3, 0.8, -0.5).normalize(),
            Vec3::new(-0.7, -0.2, -0.6).normalize(),
        ] {
            let rg = encode(dir);
            assert!(rg[0] > 0 && rg[1] > 0, "valid normal {dir:?} must never hit zero sentinel: {rg:?}");
            let dec = decode(rg).expect("decoded normal");
            assert!(dec.dot(dir) > 0.999, "dir={dir:?} rg={rg:?} dec={dec:?}");
        }
    }

    #[test]
    fn vulkan_bilateral_ssao_upsample_slope_matches_tilted_plane_without_y_flip() {
        // A tilted floor plane y = -10.0 viewed from y = 0 along -Z: top-down Vulkan screen pixel y
        // increases downward (toward the viewer on the floor, so eye_depth decreases and 1/eye_depth increases).
        let proj = proj_3d(16.0 / 9.0, 60.0, 0.1, 1000.0);
        let h = 1080.0f32;
        let inv_depth_at_py = |py: f32| -> f32 {
            let uv_y = (py + 0.5) / h;
            let ray_y = (uv_y - 0.5) * (2.0 / proj.y_axis.y); // negative as py increases downward
            let eye_depth = -10.0 / ray_y; // floor y = ray_y * eye_depth = -10
            1.0 / eye_depth
        };
        let py = 800.0f32;
        let base_py = 798.0f32;
        let next_py = 802.0f32;
        // Vulkan dFdy(inv_depth) increases with +py (top-down framebuffer coordinate).
        let ddy_vk = inv_depth_at_py(py + 0.5) - inv_depth_at_py(py - 0.5);
        let offset_y = py - base_py;
        let inv_at_py = inv_depth_at_py(py);
        let true_next_depth = 1.0 / inv_depth_at_py(next_py);

        // Unflipped Vulkan slope predicts the neighbor AO sample's depth to < 1e-5 relative error.
        let pred_vk = (inv_at_py - ddy_vk * offset_y) + ddy_vk * (next_py - base_py);
        let err_vk = (true_next_depth * pred_vk - 1.0).abs();
        assert!(err_vk < 1e-5, "unflipped Vulkan slope should match plane depth, err={err_vk}");

        // Negating slope.y (as OpenGL common_scene_ssao.h does) fails the 0.001 tolerance on the same floor.
        let ddy_flipped = -ddy_vk;
        let pred_flipped = (inv_at_py - ddy_flipped * offset_y) + ddy_flipped * (next_py - base_py);
        let err_flipped = (true_next_depth * pred_flipped - 1.0).abs();
        assert!(err_flipped > 0.005, "flipped GL slope should diverge on tilted floor, err={err_flipped}");
    }
}
