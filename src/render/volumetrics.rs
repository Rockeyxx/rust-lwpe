//! Volumetric lighting: the glow lights with `castvolumetrics` leave in the air, as wallpaper64.exe 2.9.74 draws it.
//!
//! Each light's volume (a sphere, a cone or a cookie's frustum) is drawn at low resolution: first how deep its far side
//! lies, then its near side, where WE's shader walks the view ray through the light and its shadow map. A directional
//! light fills the whole screen instead. The sum is blurred and blended over the scene when the next layer comes up.

use super::*;
use crate::scene::VolumetricsQuality;
use crate::shader::ShadowCam;
use std::ops::Range;

/// Half floats: a sum of several lights passes 1, and steps of 1/255 show in a faint glow.
const LIGHT_FORMAT: vk::Format = vk::Format::R16G16B16A16_SFLOAT;
/// Segments around and along the sphere, and around the cone.
const BALL_SEGMENTS: usize = 24;
const CONE_SEGMENTS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Ball,
    Cone,
    /// What a cookie light's square projection covers.
    Frustum,
    /// A directional light reaches everything.
    Screen,
}

fn shape(l: &Light) -> Shape {
    match l.kind {
        LightKind::Directional => Shape::Screen,
        LightKind::Spot if l.cookie.is_some() => Shape::Frustum,
        LightKind::Spot => Shape::Cone,
        _ => Shape::Ball,
    }
}

struct VolumePass {
    pipe: vk::Pipeline,
    ubo_off: usize,
    ubo_size: usize,
    fields: Vec<UboField>,
}

impl VolumePass {
    fn put(&self, ubo: *mut u8, name: &str, vals: &[f32]) {
        if let Some(f) = self.fields.iter().find(|f| f.name == name).filter(|_| !ubo.is_null()) {
            write_field_slice(unsafe { std::slice::from_raw_parts_mut(ubo.add(self.ubo_off), self.ubo_size) }, f, vals);
        }
    }

    unsafe fn bind(&self, d: &ash::Device, cb: vk::CommandBuffer, layout: vk::PipelineLayout, sets: [vk::DescriptorSet; 2]) {
        unsafe {
            d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, self.pipe);
            d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, layout, 0, &sets, &[self.ubo_off as u32]);
        }
    }
}

struct LightVolume {
    /// Index into `Renderer::lights`, and that light's id.
    light: usize,
    id: i64,
    /// The draw this light comes before in the scene's order.
    at: usize,
    shape: Shape,
    /// Its vertices in `Volumes::verts`.
    verts: Range<u32>,
    cookie: Option<usize>,
    set: vk::DescriptorSet,
    /// The far side's depth and the near side. A `Shape::Screen` has neither.
    sides: Option<[VolumePass; 2]>,
    /// Covers the screen: for a directional light, or a camera inside the volume.
    full: VolumePass,
    /// What this frame draws: None when the light is off.
    frame: Option<Frame>,
}

#[derive(Clone, Copy)]
struct Frame {
    inside: bool,
    /// The winding of triangles that face the camera.
    front: vk::FrontFace,
}

struct Targets {
    /// How deep the far side of one light's volume lies.
    far: Texture,
    light: Texture,
    /// The blur's other side. High has no blur.
    blur: Option<Texture>,
}

pub(super) struct Volumes {
    quality: VolumetricsQuality,
    lights: Vec<LightVolume>,
    verts: (vk::Buffer, vk::DeviceMemory),
    blur: Vec<(VolumePass, vk::DescriptorSet)>,
    combine: (VolumePass, vk::DescriptorSet),
    targets: Option<Targets>,
    /// The `target_gen` and scene depth the descriptor sets were written for.
    bound: Option<(u64, vk::ImageView)>,
}

/// The camera volumes are drawn with.
pub(super) struct View {
    pub vp: Mat4,
    pub eye: Vec3,
    pub forward: Vec3,
    pub depth_lin: [f32; 4],
    pub cam: ShadowCam,
}

/// The lights of a scene that glow at this setting, or may once a script turns `castvolumetrics` on. WE has no volumes
/// for tube lights.
pub(super) fn wanted(sc: &Scene, quality: VolumetricsQuality) -> Vec<usize> {
    if quality == VolumetricsQuality::Disabled {
        return vec![];
    }
    let scripted = sc.scripts.iter().any(|s| s.source.contains("castvolumetrics"));
    (0..sc.lights.len()).filter(|&i| sc.lights[i].kind != LightKind::Tube && (sc.lights[i].volume.cast || scripted)).collect()
}

/// The draw a light at place `pos` of the scene's order comes before, `starts` being each layer's place and first draw.
fn draw_after(pos: usize, starts: &[(usize, usize)], draws: usize) -> usize {
    starts.iter().find(|s| s.0 > pos).map_or(draws, |s| s.1)
}

/// The combos WE compiles a light's volume with.
fn volume_combos(l: &Light, shape: Shape, quality: VolumetricsQuality, maps: &ShadowMaps) -> Vec<(String, i32)> {
    let mut c = vec![("QUALITY", quality as i32)];
    if l.shadow {
        c.extend([("SHADOW", 1), ("LIGHTS_SHADOW_MAPPING_QUALITY", maps.quality as i32)]);
    }
    match shape {
        Shape::Ball => c.push(("POINTLIGHT", 1)),
        // the shader tests it with #ifdef too, so it is only defined when there is a cookie
        Shape::Frustum => c.push(("COOKIE", 1)),
        Shape::Cone | Shape::Screen => {}
    }
    c.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// Whether a light adds anything to the air this frame.
fn glows(l: &Light) -> bool {
    let v = &l.volume;
    let reach = if l.kind == LightKind::Directional { v.distance } else { l.radius };
    v.cast
        && v.density > 0.0
        && v.scattering > 0.0
        && reach > 0.0
        && l.origin.iter().chain(&l.axis).chain(&l.color).chain(&l.cones).chain([&reach]).all(|x| x.is_finite())
        && l.color.iter().any(|c| *c > 0.0)
}

const RENDER_VARS: [&str; 5] = ["g_RenderVar0", "g_RenderVar1", "g_RenderVar2", "g_RenderVar3", "g_RenderVar4"];

/// The `RENDER_VARS` of one of `glowing` lights. `tile`: its place in the shadow atlas.
fn render_vars(l: &Light, glowing: usize, tile: [f32; 4]) -> Vec<[f32; 4]> {
    // `Light::color` holds the intensity already. The lights add up in half floats, which end at 65504; the glow hides the
    // scene long before that.
    let peak = l.color.into_iter().fold(f32::MIN_POSITIVE, |m, c| m.max(c.abs()));
    let [r, g, b] = l.color.map(|c| c * (6e4 / glowing as f32 / peak).min(l.volume.scattering));
    if l.kind == LightKind::Directional {
        return vec![[r, g, b, l.volume.density], [l.volume.distance, l.shadow as u8 as f32, 0.0, 0.0]];
    }
    let [inner, outer] = l.cones.map(|a| a.to_radians().cos());
    let [x, y, z] = l.origin;
    let forward = match l.kind {
        LightKind::Spot => Vec3::from(l.axis).normalize_or(Vec3::NEG_Z).extend(0.0).to_array(),
        _ => shader::point_shadow_projection(l),
    };
    vec![
        if l.shadow { tile } else { [0.0, 0.0, 1.0, 1.0] },
        // a cone as wide inside as outside would give smoothstep two equal edges
        [l.radius * 0.99, inner.max(outer + 1e-4), outer, 1.0],
        [x, y, z, l.volume.density],
        forward,
        // pow(0, 0) is undefined, and the volume's edge has that 0
        [r, g, b, l.volume.exponent.max(1e-4)],
    ]
}

/// Appends a triangle that is counter-clockwise seen from outside a convex shape around `center`.
fn push_outward(out: &mut Vec<Vec3>, [a, b, c]: [Vec3; 3], center: Vec3) {
    let n = (b - a).cross(c - a);
    if n.length_squared() > 1e-12 {
        out.extend(if n.dot(a - center) > 0.0 { [a, b, c] } else { [a, c, b] });
    }
}

fn push_quad(out: &mut Vec<Vec3>, p: [Vec3; 4], center: Vec3) {
    push_outward(out, [p[0], p[1], p[2]], center);
    push_outward(out, [p[0], p[2], p[3]], center);
}

/// The triangles of a unit sphere, or of what a spot light covers in its own clip space: a cylinder, or a box for a cookie.
fn shape_mesh(shape: Shape) -> Vec<Vec3> {
    let mut out: Vec<Vec3> = vec![];
    let ring = |i: usize, n: usize| {
        let (s, c) = ((i % n) as f32 * std::f32::consts::TAU / n as f32).sin_cos();
        Vec3::new(c, s, 0.0)
    };
    let middle = Vec3::new(0.0, 0.0, 0.5);
    match shape {
        Shape::Ball => {
            let at = |i: usize, j: usize| {
                let (s, c) = (j as f32 * std::f32::consts::PI / BALL_SEGMENTS as f32).sin_cos();
                ring(i, BALL_SEGMENTS) * s + Vec3::Z * c
            };
            for i in 0..BALL_SEGMENTS {
                for j in 0..BALL_SEGMENTS {
                    push_quad(&mut out, [at(i, j), at(i + 1, j), at(i + 1, j + 1), at(i, j + 1)], Vec3::ZERO);
                }
            }
        }
        Shape::Cone => {
            for i in 0..CONE_SEGMENTS {
                let (a, b) = (ring(i, CONE_SEGMENTS), ring(i + 1, CONE_SEGMENTS));
                push_quad(&mut out, [a, b, b + Vec3::Z, a + Vec3::Z], middle);
                for z in [Vec3::ZERO, Vec3::Z] {
                    push_outward(&mut out, [z, a + z, b + z], middle);
                }
            }
        }
        Shape::Frustum => {
            let p = |x: f32, y: f32, z: f32| Vec3::new(x, y, z);
            let (l, h) = (-1.0, 1.0);
            push_quad(&mut out, [p(l, l, 0.0), p(h, l, 0.0), p(h, h, 0.0), p(l, h, 0.0)], middle);
            push_quad(&mut out, [p(l, l, 1.0), p(h, l, 1.0), p(h, h, 1.0), p(l, h, 1.0)], middle);
            for s in [l, h] {
                push_quad(&mut out, [p(s, l, 0.0), p(s, h, 0.0), p(s, h, 1.0), p(s, l, 1.0)], middle);
                push_quad(&mut out, [p(l, s, 0.0), p(h, s, 0.0), p(h, s, 1.0), p(l, s, 1.0)], middle);
            }
        }
        Shape::Screen => {}
    }
    out
}

/// Takes a shape's mesh to the world.
fn mesh_world(l: &Light, shape: Shape) -> Mat4 {
    match shape {
        Shape::Cone | Shape::Frustum => shader::spot_shadow_matrix(l).inverse(),
        _ => Mat4::from_translation(l.origin.into()) * Mat4::from_scale(Vec3::splat(l.radius)),
    }
}

/// The winding of a closed mesh's near side after `m`. Vulkan's clip space (x right, y down, z ahead) is right-handed, so a
/// map that keeps handedness keeps outward triangles counter-clockwise.
fn near_side(m: Mat4) -> vk::FrontFace {
    if m.determinant() > 0.0 { vk::FrontFace::COUNTER_CLOCKWISE } else { vk::FrontFace::CLOCKWISE }
}

fn opposite(f: vk::FrontFace) -> vk::FrontFace {
    if f == vk::FrontFace::CLOCKWISE { vk::FrontFace::COUNTER_CLOCKWISE } else { vk::FrontFace::CLOCKWISE }
}

/// Whether the camera is in the volume, where no near side is left to draw. WE looks a little ahead of the eye. A near
/// side that only crosses the near plane is cut off there, as in WE, whose rasterizer states all clip depth (0x140099132).
fn camera_inside(l: &Light, shape: Shape, eye: Vec3, forward: Vec3) -> bool {
    let to = eye + forward * 0.2 - Vec3::from(l.origin);
    match shape {
        Shape::Ball => to.length() < l.radius,
        Shape::Cone => {
            let axis = Vec3::from(l.axis).normalize_or(Vec3::NEG_Z);
            let along = to.dot(axis);
            let side = (to - axis * along).length();
            (0.0..=l.radius).contains(&along) && side < along * l.cones[1].clamp(0.1, 89.0).to_radians().tan()
        }
        Shape::Frustum => {
            let c = shader::spot_shadow_matrix(l) * (eye + forward * 0.1).extend(1.0);
            c.w > 0.0 && c.x.abs() <= c.w && c.y.abs() <= c.w && (0.0..=c.w).contains(&c.z)
        }
        Shape::Screen => true,
    }
}

/// The sides of the light buffer.
fn light_size(extent: vk::Extent2D, quality: VolumetricsQuality) -> [u32; 2] {
    let by = if quality >= VolumetricsQuality::High { 4 } else { 8 };
    [extent.width, extent.height].map(|v| (v / by).max(1))
}

impl Renderer {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_volumes(
        &mut self,
        gpu: &Gpu,
        sc: &Scene,
        assets: &Assets,
        cache: &mut HashMap<String, usize>,
        ubo: &mut Vec<u8>,
        wanted: &[usize],
        starts: &[(usize, usize)],
    ) -> R<Option<Volumes>> {
        let quality = self.volumetrics;
        let (blurs, aware): (&[(&str, i32)], i32) = match quality {
            VolumetricsQuality::High => (&[], 1),
            VolumetricsQuality::Ultra => (&[("DEPTHAWARE", 1)], 1),
            VolumetricsQuality::Medium => (&[("VERTICAL", 0), ("VERTICAL", 1)], 1),
            _ => (&[("VERTICAL", 0), ("VERTICAL", 1)], 0),
        };
        let one = vk::SampleCountFlags::TYPE_1;
        let mut blur = vec![];
        for (k, v) in blurs {
            let sh = shader::compile_stock_pass(assets, "blur_k3", &[(k.to_string(), *v)], &[(0, 0), (1, 0)], false)?;
            let pipe = self.fx_pipeline(gpu, LIGHT_FORMAT, &sh.vert_spv, &sh.frag_spv, Blend::Opaque, true, VertexLayout::Quad, None, one)?;
            blur.push((volume_pass(gpu, sh, pipe, ubo), self.volume_set(gpu)?));
        }
        let sh = shader::compile_stock_pass(assets, "volumetricscombine", &[("DEPTHAWARE".into(), aware)], &[(0, 0), (1, 0)], false)?;
        let pipe = self.fx_pipeline(gpu, self.scene_format, &sh.vert_spv, &sh.frag_spv, Blend::Translucent, false, VertexLayout::Quad, None, self.msaa_samples)?;
        let combine = (volume_pass(gpu, sh, pipe, ubo), self.volume_set(gpu)?);

        let mut verts: Vec<PosTex> = vec![];
        let mut made: Vec<(Shape, Range<u32>)> = vec![];
        let mut lights = vec![];
        for &i in wanted {
            let mut l = self.lights[i].clone();
            let cookie = l.cookie.clone().and_then(|c| {
                self.texture(gpu, assets, cache, &c).or_else(|| self.texture(gpu, assets, cache, scene::DEFAULT_COOKIE))
            });
            if cookie.is_none() {
                l.cookie = None;
            }
            let shape = shape(&l);
            let range = match made.iter().find(|m| m.0 == shape) {
                Some(m) => m.1.clone(),
                None => {
                    let from = verts.len() as u32;
                    verts.extend(shape_mesh(shape).iter().map(|p| PosTex { pos: p.to_array(), uv: [0.0; 2] }));
                    made.push((shape, from..verts.len() as u32));
                    from..verts.len() as u32
                }
            };
            match self.light_passes(gpu, assets, &l, shape, ubo) {
                Ok((sides, full)) => {
                    let pos = sc.all_layers.iter().position(|m| m.id == l.id).unwrap_or(usize::MAX);
                    let at = draw_after(pos, starts, self.draws.len());
                    lights.push(LightVolume { light: i, id: l.id, at, shape, verts: range, cookie, set: self.volume_set(gpu)?, sides, full, frame: None });
                }
                Err(e) => self.notes.push(format!("volumetric light {}: {e}", l.id)),
            }
        }
        if lights.is_empty() {
            return Ok(None);
        }
        lights.sort_by_key(|l| l.at);
        // directional lights alone need no mesh, but a buffer cannot be empty
        verts.resize(verts.len().max(1), PosTex { pos: [0.0; 3], uv: [0.0; 2] });
        let verts = gpu.buffer(bytes(&verts), vk::BufferUsageFlags::VERTEX_BUFFER)?;
        Ok(Some(Volumes { quality, lights, verts, blur, combine, targets: None, bound: None }))
    }

    /// The far and near side passes of a light's volume, and the one that covers the screen.
    fn light_passes(&mut self, gpu: &Gpu, assets: &Assets, l: &Light, shape: Shape, ubo: &mut Vec<u8>) -> R<(Option<[VolumePass; 2]>, VolumePass)> {
        let one = vk::SampleCountFlags::TYPE_1;
        let mut combos = volume_combos(l, shape, self.volumetrics, &self.shadow_maps);
        let slots: &[(usize, u32)] = if shape == Shape::Frustum { &[(0, 0), (1, 0), (2, 0), (3, 0)] } else { &[(0, 0), (1, 0), (3, 0)] };
        let quad = VertexLayout::Quad;
        if shape == Shape::Screen {
            let sh = shader::compile_stock_pass(assets, "volumetricsdirectional", &combos, slots, false)?;
            let pipe = self.fx_pipeline(gpu, LIGHT_FORMAT, &sh.vert_spv, &sh.frag_spv, Blend::Additive, true, quad, None, one)?;
            return Ok((None, volume_pass(gpu, sh, pipe, ubo)));
        }
        let back = shader::compile_stock_pass(assets, "volumetricsback", &[], &[], false)?;
        let back_pipe = self.depth_prepass_pipeline(gpu, &back.vert_spv, None, quad, true, false, one)?;
        let back = volume_pass(gpu, back, back_pipe, ubo);
        let sh = shader::compile_stock_pass(assets, "volumetricsfront", &combos, slots, false)?;
        let pipe = self.fx_pipeline(gpu, LIGHT_FORMAT, &sh.vert_spv, &sh.frag_spv, Blend::Additive, true, VertexLayout::Quad, Some((false, false, true)), one)?;
        let front = volume_pass(gpu, sh, pipe, ubo);
        combos.push(("FULLSCREEN".into(), 1));
        let sh = shader::compile_stock_pass(assets, "volumetricsfront", &combos, slots, false)?;
        let pipe = self.fx_pipeline(gpu, LIGHT_FORMAT, &sh.vert_spv, &sh.frag_spv, Blend::Additive, true, VertexLayout::Quad, None, one)?;
        Ok((Some([back, front]), volume_pass(gpu, sh, pipe, ubo)))
    }

    fn volume_set(&self, gpu: &Gpu) -> R<vk::DescriptorSet> {
        let info = vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.pool).set_layouts(std::slice::from_ref(&self.fx_set_layout));
        let set = unsafe { gpu.device.allocate_descriptor_sets(&info)?[0] };
        for b in 0..FX_SLOTS as u32 {
            self.write_set(gpu, set, b, self.dummy.view);
        }
        Ok(set)
    }
}

fn volume_pass(gpu: &Gpu, sh: CompiledShader, pipe: vk::Pipeline, ubo: &mut Vec<u8>) -> VolumePass {
    let ubo_off = ubo.len();
    ubo.resize(ubo_off + sh.ubo_size.next_multiple_of(gpu.ubo_align as usize), 0);
    VolumePass { pipe, ubo_off, ubo_size: sh.ubo_size, fields: sh.ubo_fields }
}

fn resolution(t: &Texture) -> [f32; 4] {
    let (w, h) = (t.width as f32, t.height as f32);
    [w, h, w, h]
}

impl Volumes {
    pub(super) fn max_ubo(&self) -> usize {
        let lights = self.lights.iter().flat_map(|l| l.sides.iter().flatten().chain([&l.full]));
        self.blur.iter().map(|b| &b.0).chain([&self.combine.0]).chain(lights).map(|p| p.ubo_size).max().unwrap_or(0)
    }

    pub(super) fn destroy(mut self, gpu: &Gpu) {
        self.drop_targets(gpu);
        unsafe {
            gpu.device.destroy_buffer(self.verts.0, None);
            gpu.device.free_memory(self.verts.1, None);
        }
    }

    pub(super) fn has_targets(&self) -> bool {
        self.targets.is_some()
    }

    pub(super) fn drop_targets(&mut self, gpu: &Gpu) {
        if let Some(t) = self.targets.take() {
            [t.far, t.light].into_iter().chain(t.blur).for_each(|t| destroy_tex(gpu, t));
        }
    }

    pub(super) fn ensure_targets(&mut self, gpu: &Gpu, extent: vk::Extent2D) -> R<()> {
        if self.targets.is_some() {
            return Ok(());
        }
        let [w, h] = light_size(extent, self.quality);
        let far = Texture::depth(gpu, w, h, true)?;
        let light = match Texture::target(gpu, LIGHT_FORMAT, w, h, 1) {
            Ok(t) => t,
            Err(e) => {
                destroy_tex(gpu, far);
                return Err(e);
            }
        };
        let blur = match (!self.blur.is_empty()).then(|| Texture::target(gpu, LIGHT_FORMAT, w, h, 1)).transpose() {
            Ok(t) => t,
            Err(e) => {
                destroy_tex(gpu, far);
                destroy_tex(gpu, light);
                return Err(e);
            }
        };
        self.targets = Some(Targets { far, light, blur });
        Ok(())
    }

    /// Follows a script's new layer order: `rank` holds the place in `order` of each draw's layer, before they are sorted.
    pub(super) fn reorder(&mut self, order: &[i64], rank: &[usize]) {
        for l in &mut self.lights {
            if let Some(r) = order.iter().position(|id| *id == l.id) {
                l.at = rank.iter().filter(|&&k| k < r).count();
            }
        }
        self.lights.sort_by_key(|l| l.at);
    }

    /// Works out what each light draws this frame and writes its uniforms. Runs before anything binds the sets.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare(
        &mut self,
        d: &ash::Device,
        ubo: *mut u8,
        lights: &[Light],
        maps: &ShadowMaps,
        view: &View,
        generation: u64,
        depth: vk::ImageView,
        shadow: Option<(vk::ImageView, vk::Sampler)>,
        texs: &[GpuTex],
        samplers: &[vk::Sampler; 4],
    ) {
        let Some(t) = &self.targets else {
            self.lights.iter_mut().for_each(|l| l.frame = None);
            return;
        };
        let (smooth, nearest) = (samplers[2], samplers[3]);
        if self.bound != Some((generation, depth)) {
            let write = |set, slot: u32, view, sampler| {
                let info = [vk::DescriptorImageInfo::default().sampler(sampler).image_view(view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
                let w = [vk::WriteDescriptorSet::default().dst_set(set).dst_binding(slot).descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(&info)];
                unsafe { d.update_descriptor_sets(&w, &[]) };
            };
            for l in &self.lights {
                if let Some((atlas, compare)) = shadow {
                    write(l.set, 0, atlas, compare);
                }
                write(l.set, 1, depth, nearest);
                if let Some(c) = l.cookie.map(|i| &texs[i]) {
                    write(l.set, 2, c.images[0].view, samplers[c.sampler]);
                }
                write(l.set, 3, t.far.view, nearest);
            }
            let sides = [Some(&t.light), t.blur.as_ref()];
            for (i, (_, set)) in self.blur.iter().enumerate() {
                write(*set, 0, sides[i % 2].unwrap_or(&t.light).view, smooth);
                write(*set, 1, depth, nearest);
            }
            write(self.combine.1, 0, sides[self.blur.len() % 2].unwrap_or(&t.light).view, smooth);
            write(self.combine.1, 1, depth, nearest);
            self.bound = Some((generation, depth));
        }
        let size = resolution(&t.light);
        for p in self.blur.iter().map(|b| &b.0).chain([&self.combine.0]) {
            p.put(ubo, "g_Texture0Resolution", &size);
            p.put(ubo, "g_DepthLinearizeParams", &view.depth_lin);
        }
        let unproject = view.vp.inverse().to_cols_array();
        let tiles = shader::shadow_tiles(lights);
        let glowing = self.lights.iter().filter(|v| glows(&lights[v.light])).count();
        for v in &mut self.lights {
            let l = &lights[v.light];
            if !glows(l) {
                v.frame = None;
                continue;
            }
            let tile = |k: usize| maps.tile(k, tiles);
            let first = if l.shadow { shader::shadow_tile(lights, v.light) } else { 0 };
            let vars = render_vars(l, glowing, tile(first));
            for p in v.sides.iter().flatten().chain([&v.full]) {
                p.put(ubo, "g_EffectModelMatrix", &unproject);
                RENDER_VARS.iter().zip(&vars).for_each(|(name, x)| p.put(ubo, name, x));
            }
            let Some([back, front]) = &v.sides else {
                if l.shadow {
                    let proj = shader::cascade_matrices(l, &view.cam, maps.tile_side(tiles)).map(|m| m.to_cols_array());
                    v.full.put(ubo, "g_LFeature_ShadowProjection", proj.as_flattened());
                    v.full.put(ubo, "g_LFeature_ShadowProjectionTransform", [0, 1, 2].map(|k| tile(first + k)).as_flattened());
                }
                v.frame = Some(Frame { inside: true, front: vk::FrontFace::CLOCKWISE });
                continue;
            };
            let world = mesh_world(l, v.shape);
            let light_vp = if v.shape == Shape::Ball {
                let [x, y] = maps.point_scale(l, tiles);
                Mat4::from_diagonal(Vec4::new(x, y, 1.0, 1.0))
            } else {
                shader::spot_shadow_matrix(l)
            };
            for p in [back, front, &v.full] {
                p.put(ubo, "g_ViewProjectionMatrix", &view.vp.to_cols_array());
                p.put(ubo, "g_AltViewProjectionMatrix", &world.to_cols_array());
                p.put(ubo, "g_AltModelMatrix", &light_vp.to_cols_array());
                p.put(ubo, "g_Texture3Resolution", &size);
            }
            v.frame = Some(Frame { inside: camera_inside(l, v.shape, view.eye, view.forward), front: near_side(view.vp * world) });
        }
    }

    /// The lights from `next` on that come before draw `di`, and moves `next` past them. None when none of them glows.
    pub(super) fn reached(&self, next: &mut usize, di: usize) -> Option<Range<usize>> {
        let from = *next;
        *next += self.lights[from..].iter().take_while(|l| l.at <= di).count();
        self.lights[from..*next].iter().any(|l| l.frame.is_some()).then_some(from..*next)
    }

    /// Adds these lights into a cleared light buffer and blurs it.
    pub(super) unsafe fn draw_lights(&self, d: &ash::Device, cb: vk::CommandBuffer, layout: vk::PipelineLayout, ubo_set: vk::DescriptorSet, quad: vk::Buffer, lights: Range<usize>) {
        let Some(t) = &self.targets else { return };
        let extent = vk::Extent2D { width: t.light.width, height: t.light.height };
        let area = vk::Rect2D { offset: vk::Offset2D::default(), extent };
        let mut load = vk::AttachmentLoadOp::CLEAR;
        for (l, f) in self.lights[lights].iter().filter_map(|l| Some((l, l.frame?))) {
            unsafe {
                if let Some([back, _]) = &l.sides {
                    gvk::depth_layout(d, cb, t.far.image, vk::ImageLayout::UNDEFINED, vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL);
                    let att = vk::RenderingAttachmentInfo::default()
                        .image_view(t.far.view)
                        .image_layout(vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL)
                        .load_op(vk::AttachmentLoadOp::CLEAR)
                        .store_op(vk::AttachmentStoreOp::STORE)
                        .clear_value(vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } });
                    d.cmd_begin_rendering(cb, &vk::RenderingInfo::default().render_area(area).layer_count(1).depth_attachment(&att));
                    d.cmd_set_viewport(cb, 0, &[viewport(area)]);
                    d.cmd_set_scissor(cb, 0, &[area]);
                    d.cmd_set_front_face(cb, opposite(f.front));
                    // its shaders read no texture, so any set that is not being drawn to will do
                    back.bind(d, cb, layout, [self.combine.1, ubo_set]);
                    d.cmd_bind_vertex_buffers(cb, 0, &[self.verts.0], &[0]);
                    d.cmd_draw(cb, l.verts.len() as u32, 1, l.verts.start, 0);
                    d.cmd_end_rendering(cb);
                    gvk::depth_layout(d, cb, t.far.image, vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                }
                begin_offscreen(d, cb, &t.light, extent, load);
                load = vk::AttachmentLoadOp::LOAD;
                match &l.sides {
                    Some([_, front]) if !f.inside => {
                        front.bind(d, cb, layout, [l.set, ubo_set]);
                        d.cmd_set_front_face(cb, f.front);
                        d.cmd_bind_vertex_buffers(cb, 0, &[self.verts.0], &[0]);
                        d.cmd_draw(cb, l.verts.len() as u32, 1, l.verts.start, 0);
                    }
                    _ => {
                        l.full.bind(d, cb, layout, [l.set, ubo_set]);
                        d.cmd_bind_vertex_buffers(cb, 0, &[quad], &[0]);
                        d.cmd_draw(cb, 6, 1, 0, 0);
                    }
                }
                end_offscreen(d, cb, t.light.image);
            }
        }
        for (i, (p, set)) in self.blur.iter().enumerate() {
            let Some(dst) = (if i % 2 == 0 { t.blur.as_ref() } else { Some(&t.light) }) else { return };
            unsafe {
                begin_offscreen(d, cb, dst, extent, vk::AttachmentLoadOp::CLEAR);
                p.bind(d, cb, layout, [*set, ubo_set]);
                d.cmd_bind_vertex_buffers(cb, 0, &[quad], &[0]);
                d.cmd_draw(cb, 6, 1, 0, 0);
                end_offscreen(d, cb, dst.image);
            }
        }
    }

    /// Blends the light buffer over the scene, which is being drawn to.
    pub(super) unsafe fn combine(&self, d: &ash::Device, cb: vk::CommandBuffer, layout: vk::PipelineLayout, ubo_set: vk::DescriptorSet, quad: vk::Buffer) {
        unsafe {
            self.combine.0.bind(d, cb, layout, [self.combine.1, ubo_set]);
            d.cmd_bind_vertex_buffers(cb, 0, &[quad], &[0]);
            d.cmd_draw(cb, 6, 1, 0, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn light(kind: LightKind) -> Light {
        Light {
            id: 1,
            kind,
            color: [1.0; 3],
            intensity: 1.0,
            radius: 4.0,
            exponent: 2.0,
            cones: [20.0, 30.0],
            origin: [1.0, 2.0, -10.0],
            axis: [0.3, -1.0, 0.2],
            up: [1.0, 0.0, 0.0],
            end: [0.0; 3],
            shadow: false,
            cookie: None,
            near: 0.05,
            penumbra: 1.0,
            cascades: [3.0, 10.0, 100.0],
            volume: scene::Volume { cast: true, ..scene::Volume::DEFAULT },
        }
    }

    fn cookie() -> Light {
        Light { cookie: Some("cookie/window".into()), ..light(LightKind::Spot) }
    }

    #[test]
    fn meshes_are_closed_and_face_outward() {
        for (s, center, tris) in [(Shape::Ball, Vec3::ZERO, 24 * 22 * 2 + 48), (Shape::Cone, Vec3::Z * 0.5, 32 * 4), (Shape::Frustum, Vec3::Z * 0.5, 12)] {
            let m = shape_mesh(s);
            assert_eq!(m.len(), tris * 3, "{s:?}");
            let mut edges = HashMap::new();
            let key = |p: Vec3| p.to_array().map(|v| (v * 1e4).round() as i32);
            for t in m.chunks(3) {
                assert!((t[1] - t[0]).cross(t[2] - t[0]).dot(t[0] - center) > 0.0, "{s:?}: {t:?}");
                for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
                    *edges.entry((key(a), key(b))).or_insert(0) += 1;
                }
            }
            // each edge runs once each way: no hole, and no triangle turned over
            assert!(edges.iter().all(|((a, b), n)| *n == 1 && edges.get(&(*b, *a)) == Some(&1)), "{s:?}");
        }
        assert!(shape_mesh(Shape::Ball).iter().all(|p| (p.length() - 1.0).abs() < 1e-5));
    }

    /// Whether Vulkan calls a clip space triangle counter-clockwise: a positive area with y down.
    fn ccw(t: [Vec3; 3]) -> bool {
        let x = |a: Vec3, b: Vec3| a.x * b.y - b.x * a.y;
        -0.5 * (x(t[0], t[1]) + x(t[1], t[2]) + x(t[2], t[0])) > 0.0
    }

    #[test]
    fn near_side_winding_holds_for_every_shape_and_a_mirrored_screen() {
        let camera = scene::Camera { eye: [1.0, 3.0, 12.0], center: [0.5, 0.0, -10.0], up: [0.0, 1.0, 0.0] };
        let vp = custom_view_proj_3d(&camera, 1.5, 50.0, 0.1, 500.0, [0.0; 3]).vp;
        let mirror = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
        let flat = ortho_depth() * Mat4::from_scale(Vec3::new(0.1, -0.1, 1.0));
        for vp in [vp, mirror * vp, flat, mirror * flat] {
            for l in [light(LightKind::Point), light(LightKind::Spot), cookie()] {
                let m = vp * mesh_world(&l, shape(&l));
                let clip: Vec<[Vec3; 3]> = shape_mesh(shape(&l)).chunks(3).map(|t| [0, 1, 2].map(|i| m.project_point3(t[i]))).collect();
                let front = near_side(m) == vk::FrontFace::COUNTER_CLOCKWISE;
                let depth = |near: bool| {
                    let side: Vec<f32> = clip.iter().filter(|t| (ccw(**t) == front) == near).map(|t| (t[0].z + t[1].z + t[2].z) / 3.0).collect();
                    side.iter().sum::<f32>() / side.len() as f32
                };
                assert!(depth(true) < depth(false), "{:?}: {} {}", l.kind, depth(true), depth(false));
            }
        }
    }

    #[test]
    fn a_cone_mesh_covers_the_light_and_ends_at_its_radius() {
        let l = light(LightKind::Spot);
        let (o, axis) = (Vec3::from(l.origin), Vec3::from(l.axis).normalize());
        let m = mesh_world(&l, Shape::Cone);
        for p in shape_mesh(Shape::Cone).iter().filter(|p| p.truncate().length() > 0.5) {
            let to = m.project_point3(*p) - o;
            assert!((to.normalize().dot(axis) - 30f32.to_radians().cos()).abs() < 1e-3, "{to}");
            let along = if p.z > 0.5 { l.radius } else { l.near };
            assert!((to.dot(axis) - along).abs() < 1e-2, "{} {along}", to.dot(axis));
        }
    }

    #[test]
    fn the_camera_is_inside_only_within_the_lit_space() {
        let fwd = Vec3::NEG_Z;
        let inside = |l: &Light, p: Vec3| camera_inside(l, shape(l), p - fwd * 0.2, fwd);
        let (ball, cone, frustum) = (light(LightKind::Point), light(LightKind::Spot), cookie());
        let (o, axis) = (Vec3::from(ball.origin), Vec3::from(ball.axis).normalize());
        let side = axis.any_orthonormal_vector();
        assert!(inside(&ball, o + side * 3.9) && !inside(&ball, o + side * 4.1));
        for l in [&cone, &frustum] {
            assert!(inside(l, o + axis * 2.0), "{:?}", l.cookie);
            assert!(!inside(l, o + axis * 4.5) && !inside(l, o - axis) && !inside(l, o + axis * 2.0 + side * 2.5), "{:?}", l.cookie);
        }
        assert!(inside(&cone, o + axis * 2.0 + side * 1.1) && !inside(&cone, o + axis * 2.0 + side * 1.2));
        assert!(camera_inside(&light(LightKind::Directional), Shape::Screen, Vec3::ZERO, fwd));
    }

    #[test]
    fn only_lights_that_add_something_glow() {
        for kind in [LightKind::Point, LightKind::Spot, LightKind::Directional] {
            let l = light(kind);
            assert!(glows(&l));
            let with = |f: fn(&mut Light)| {
                let mut l = l.clone();
                f(&mut l);
                glows(&l)
            };
            assert!(!with(|l| l.volume.cast = false) && !with(|l| l.volume.density = 0.0) && !with(|l| l.volume.scattering = 0.0));
            assert!(!with(|l| l.color = [0.0; 3]), "a hidden light is black");
            assert!(!with(|l| l.origin[1] = f32::NAN) && !with(|l| (l.radius, l.volume.distance) = (0.0, 0.0)));
            assert!(!with(|l| l.cones[1] = f32::NAN));
        }
    }

    #[test]
    fn each_light_hands_the_shader_its_own_numbers() {
        let set = |l: Light| Light { color: [2.0, 1.0, 0.0], volume: scene::Volume { cast: true, density: 0.3, scattering: 0.5, exponent: 7.0, distance: 90.0 }, ..l };
        let tile = [0.5, 0.25, 0.5, 0.25];
        let near = |a: Vec<[f32; 4]>, b: &[[f32; 4]]| {
            assert_eq!(a.len(), b.len());
            assert!(a.iter().flatten().zip(b.iter().flatten()).all(|(x, y)| (x - y).abs() < 1e-4), "{a:?} {b:?}");
        };
        let axis = Vec3::new(0.3, -1.0, 0.2).normalize().extend(0.0).to_array();
        let (cos20, cos30) = (0.939_692_6, 0.866_025_4);
        let (place, color) = ([1.0, 2.0, -10.0, 0.3], [1.0, 0.5, 0.0, 7.0]);
        for spot in [light(LightKind::Spot), cookie()] {
            near(render_vars(&set(Light { shadow: true, ..spot }), 1, tile), &[tile, [3.96, cos20, cos30, 1.0], place, axis, color]);
        }
        let ball = set(light(LightKind::Point));
        near(render_vars(&ball, 1, tile), &[[0.0, 0.0, 1.0, 1.0], [3.96, cos20, cos30, 1.0], place, shader::point_shadow_projection(&ball), color]);
        near(render_vars(&set(light(LightKind::Directional)), 1, tile), &[[1.0, 0.5, 0.0, 0.3], [90.0, 0.0, 0.0, 0.0]]);
        // a color no half float holds keeps its hue, and six such lights share the range
        let [r, g, b, _] = render_vars(&Light { color: [-3e38, 1.5e38, 0.0], ..ball.clone() }, 6, tile)[4];
        assert!((r + 1e4).abs() < 1.0 && (g - 5e3).abs() < 1.0 && b == 0.0, "{r} {g} {b}");
        let flat = Light { volume: scene::Volume { exponent: 0.0, ..ball.volume }, ..ball };
        assert!(render_vars(&flat, 1, tile)[4][3] > 0.0, "pow(0, 0) is undefined");
    }

    #[test]
    fn lights_keep_their_place_between_layers() {
        // the scene's objects: 0 light, 1 layer with two draws, 2 light, 3 a layer that draws nothing, 4 layer, 5 light
        let starts = [(1, 0), (3, 2), (4, 2)];
        assert_eq!([0, 2, 5].map(|pos| draw_after(pos, &starts, 3)), [0, 2, 3]);
        let pass = || VolumePass { pipe: vk::Pipeline::null(), ubo_off: 0, ubo_size: 0, fields: vec![] };
        let on = Some(Frame { inside: true, front: vk::FrontFace::CLOCKWISE });
        let vol = |id, at, frame| LightVolume { light: 0, id, at, shape: Shape::Screen, verts: 0..0, cookie: None, set: vk::DescriptorSet::null(), sides: None, full: pass(), frame };
        let mut v = Volumes {
            quality: VolumetricsQuality::Medium,
            lights: vec![vol(10, 0, on), vol(12, 2, None), vol(15, 3, on)],
            verts: (vk::Buffer::null(), vk::DeviceMemory::null()),
            blur: vec![],
            combine: (pass(), vk::DescriptorSet::null()),
            targets: None,
            bound: None,
        };
        let walk = |v: &Volumes| {
            let mut next = 0;
            [0, 1, 2, usize::MAX].map(|di| v.reached(&mut next, di))
        };
        assert_eq!(walk(&v), [Some(0..1), None, None, Some(2..3)], "a light that is off is passed over");
        // a script moves light 15 to the front and light 10 to the end; layer 11 has draws 0 and 1, layer 14 draw 2
        let order = [15, 11, 12, 13, 14, 10];
        v.reorder(&order, &[1, 1, 4]);
        assert_eq!(v.lights.iter().map(|l| (l.id, l.at)).collect::<Vec<_>>(), [(15, 0), (12, 2), (10, 3)]);
        assert_eq!(walk(&v), [Some(0..1), None, None, Some(2..3)]);
    }

    #[test]
    fn the_light_buffer_is_an_eighth_or_a_quarter_of_the_screen() {
        let e = vk::Extent2D { width: 1920, height: 1080 };
        use VolumetricsQuality::*;
        assert_eq!([Low, Medium, High, Ultra].map(|q| light_size(e, q)), [[240, 135], [240, 135], [480, 270], [480, 270]]);
        assert_eq!(light_size(vk::Extent2D { width: 3, height: 1 }, Medium), [1, 1]);
    }

    /// Compiles the volume shaders at one quality for every kind of light, with the uniforms `prepare` fills.
    fn compiles_at(quality: VolumetricsQuality) {
        let Some(g) = crate::ctl::assets().filter(|p| p.join("shaders/common.h").exists()) else { return };
        let a = Assets::open(&g, Some(g.clone())).unwrap();
        let maps = ShadowMaps::default();
        for l in [light(LightKind::Point), light(LightKind::Spot), cookie(), light(LightKind::Directional)] {
            for shadow in [false, true] {
                let l = Light { shadow, ..l.clone() };
                let s = shape(&l);
                let name = if s == Shape::Screen { "volumetricsdirectional" } else { "volumetricsfront" };
                let sh = shader::compile_stock_pass(&a, name, &volume_combos(&l, s, quality, &maps), &[(0, 0), (1, 0), (2, 0), (3, 0)], false).unwrap_or_else(|e| panic!("{s:?} shadow {shadow}: {e}"));
                let mut want = vec!["g_EffectModelMatrix", "g_RenderVar0", "g_RenderVar1"];
                if s == Shape::Screen {
                    want.extend(if shadow { &["g_LFeature_ShadowProjection", "g_LFeature_ShadowProjectionTransform"][..] } else { &[] });
                } else {
                    want.extend(["g_ViewProjectionMatrix", "g_AltViewProjectionMatrix", "g_AltModelMatrix", "g_RenderVar2", "g_RenderVar3", "g_RenderVar4", "g_Texture3Resolution"]);
                }
                for u in want {
                    assert!(sh.ubo_fields.iter().any(|f| f.name == u), "{s:?} shadow {shadow}: no {u}");
                }
            }
        }
    }

    #[test]
    fn volume_shaders_compile_at_medium() {
        compiles_at(VolumetricsQuality::Medium);
    }

    #[test]
    fn volume_shaders_compile_at_ultra() {
        compiles_at(VolumetricsQuality::Ultra);
    }

    #[test]
    fn blur_and_combine_shaders_compile() {
        let Some(g) = crate::ctl::assets().filter(|p| p.join("shaders/common.h").exists()) else { return };
        let a = Assets::open(&g, Some(g.clone())).unwrap();
        for (name, k, v) in [("volumetricsback", "QUALITY", 2), ("volumetricscombine", "DEPTHAWARE", 0), ("volumetricscombine", "DEPTHAWARE", 1), ("blur_k3", "VERTICAL", 0), ("blur_k3", "VERTICAL", 1), ("blur_k3", "DEPTHAWARE", 1)] {
            let sh = shader::compile_stock_pass(&a, name, &[(k.into(), v)], &[(0, 0), (1, 0)], false).unwrap_or_else(|e| panic!("{name} {k}={v}: {e}"));
            assert_eq!(sh.ubo_fields.iter().any(|f| f.name == "g_DepthLinearizeParams"), (k, v) == ("DEPTHAWARE", 1), "{name} {k}={v}");
        }
    }
}
