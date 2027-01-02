//! Scene description: `scene.json` plus the model/material/particle JSON it points to
//! (see docs/formats/scene.md). Pure data; the renderer turns it into GPU work.

use crate::pkg::Pkg;
use crate::text::{HAlign, TextSpec, VAlign};
use crate::timeline::Track;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Where wallpaper files come from: the package, then the wallpaper folder,
/// then Wallpaper Engine's own `assets/` folder.
pub struct Assets {
    pub pkg: Option<Pkg>,
    /// Scene description file named by project.json "file" (usually scene.json).
    pub scene_file: String,
    pub dir: PathBuf,
    pub global: Option<PathBuf>,
}

impl Assets {
    pub fn open(dir: &Path, global: Option<PathBuf>) -> std::io::Result<Self> {
        let scene_file = scene_file(dir);
        // gifscene.json lives in gifscene.pkg, scene.json in scene.pkg
        let p = dir.join(Path::new(&scene_file).with_extension("pkg"));
        let pkg = if p.exists() { Some(Pkg::open(&p)?) } else { None };
        Ok(Assets { pkg, scene_file, dir: dir.to_owned(), global })
    }

    /// Wallpaper Engine's own files alone, for the renderer's passes: a wallpaper's file of the same name must not replace them.
    pub fn stock(&self) -> Option<Self> {
        let global = self.global.clone()?;
        Some(Assets { pkg: None, scene_file: String::new(), dir: global.clone(), global: Some(global) })
    }

    pub fn read(&self, path: &str) -> Option<Vec<u8>> {
        if path.contains("..") {
            return None; // stay inside the wallpaper and assets folders
        }
        if let Some(b) = self.pkg.as_ref().and_then(|p| p.read(path).ok()) {
            return Some(b);
        }
        std::fs::read(self.dir.join(path))
            .ok()
            .or_else(|| self.global.as_ref().and_then(|g| std::fs::read(g.join(path)).ok()))
    }

    pub fn locate(&self, path: &str) -> Option<(PathBuf, u64)> {
        if path.contains("..") {
            return None;
        }
        if let Some(l) = self.pkg.as_ref().and_then(|p| p.locate(path)) {
            return Some(l);
        }
        [Some(&self.dir), self.global.as_ref()].into_iter().flatten().map(|d| d.join(path)).find(|p| p.is_file()).map(|p| (p, 0))
    }

    pub fn read_in(&self, subdir: Option<&str>, path: &str) -> Option<Vec<u8>> {
        if path.contains("..") {
            return None;
        }
        if let Some(b) = self.read(path) {
            return Some(b);
        }
        let g = self.global.as_ref()?;
        if let Some(sub) = subdir {
            if let Ok(b) = std::fs::read(g.join(sub).join(path)) {
                return Some(b);
            }
        }
        std::fs::read_dir(g.join("effects")).ok()?.flatten().find_map(|e| std::fs::read(e.path().join(path)).ok())
    }

    pub fn json(&self, path: &str) -> Option<Value> {
        let b = self.read(path)?;
        serde_json::from_slice(b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&b)).ok()
    }

    pub fn json_in(&self, subdir: Option<&str>, path: &str) -> Option<Value> {
        let b = self.read_in(subdir, path)?;
        serde_json::from_slice(b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&b)).ok()
    }
}

/// The scene file a project names (`"file"` in project.json), default scene.json.
pub fn scene_file(dir: &Path) -> String {
    std::fs::read(dir.join("project.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&b)).ok())
        .and_then(|j| j.get("file")?.as_str().map(String::from))
        .filter(|f| f.ends_with(".json") && !f.contains('/') && !f.contains(".."))
        .unwrap_or_else(|| "scene.json".into())
}

/// Unwrap user-bound properties (`{"user": "...", "value": X}`) to X.
pub fn val(v: &Value) -> &Value {
    match v {
        Value::Object(m) if m.contains_key("value") => &m["value"],
        _ => v,
    }
}

pub fn f(v: Option<&Value>, d: f32) -> f32 {
    match v.map(val) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(d as f64) as f32,
        Some(Value::String(s)) => s.trim().parse().unwrap_or(d),
        Some(Value::Bool(b)) => *b as u8 as f32,
        _ => d,
    }
}

pub fn b(v: Option<&Value>, d: bool) -> bool {
    match v.map(val) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        _ => d,
    }
}

/// "x y z" or "x, y" strings or plain numbers (broadcast) to a vector.
pub fn vec<const N: usize>(v: Option<&Value>, d: [f32; N]) -> [f32; N] {
    match v.map(val) {
        Some(Value::String(s)) => {
            let mut out = d;
            for (i, p) in s.split(|c: char| c.is_whitespace() || c == ',').filter(|p| !p.is_empty()).take(N).enumerate() {
                out[i] = p.parse().unwrap_or(d[i]);
            }
            out
        }
        Some(Value::Number(n)) => [n.as_f64().unwrap_or(0.0) as f32; N],
        _ => d,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Blend {
    Opaque,
    Translucent,
    Additive,
}

impl Blend {
    fn parse(s: Option<&str>) -> Blend {
        match s {
            Some("additive") => Blend::Additive,
            Some("normal") | Some("disabled") => Blend::Opaque,
            _ => Blend::Translucent,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Material {
    pub shader: String,
    pub refract: bool,
    pub refract_amount: f32,
    pub blend: Blend,
    pub alpha_test: bool,
    pub overbright: f32,
    pub depth_test: bool,
    pub depth_write: bool,
    pub cull: bool,
    pub textures: Vec<String>,
    pub combos: Vec<(String, i32)>,
    pub constants: Vec<(String, Value)>,
}

fn parse_combos(v: Option<&Value>) -> Vec<(String, i32)> {
    v.and_then(Value::as_object)
        .map(|o| o.iter().filter_map(|(k, x)| val(x).as_i64().map(|n| (k.clone(), n as i32))).collect())
        .unwrap_or_default()
}

fn parse_constants(v: Option<&Value>) -> Vec<(String, Value)> {
    v.and_then(Value::as_object)
        .map(|o| o.iter().map(|(k, x)| (k.clone(), val(x).clone())).collect())
        .unwrap_or_default()
}

pub fn material_in(a: &Assets, subdir: Option<&str>, path: &str, props: &HashMap<String, Value>) -> Option<Material> {
    let mut j = a.json_in(subdir, path)?;
    apply_user_props(&mut j, props);
    let pass = j.get("passes")?.get(0)?;
    let combos = parse_combos(pass.get("combos"));
    let mut constants = parse_constants(pass.get("constantshadervalues"));
    // {"option name": "material key"}: the wallpaper's option value replaces the material's saved one
    for (prop, key) in pass.get("usershadervalues").and_then(Value::as_object).into_iter().flatten() {
        if let (Some(key), Some(v)) = (key.as_str(), props.get(prop)) {
            constants.retain(|(k, _)| !k.trim().eq_ignore_ascii_case(key.trim()));
            constants.push((key.into(), v.clone()));
        }
    }
    let blending_str = pass.get("blending").and_then(Value::as_str);
    Some(Material {
        shader: pass.get("shader").and_then(Value::as_str).unwrap_or("").into(),
        refract: combos.iter().any(|(k, v)| k == "REFRACT" && *v != 0),
        refract_amount: f(pass.get("constantshadervalues").and_then(|c| c.get("ui_editor_properties_refract_amount")), 0.05),
        blend: Blend::parse(blending_str),
        alpha_test: blending_str == Some("alphatocoverage"),
        overbright: f(pass.get("constantshadervalues").and_then(|c| c.get("ui_editor_properties_overbright")), 1.0),
        depth_test: pass.get("depthtest").and_then(Value::as_str) == Some("enabled"),
        depth_write: pass.get("depthwrite").and_then(Value::as_str) == Some("enabled"),
        cull: pass.get("cullmode").and_then(Value::as_str) == Some("normal"),
        textures: pass_textures(pass),
        combos,
        constants,
    })
}

fn pass_textures(pass: &Value) -> Vec<String> {
    let mut t: Vec<String> = pass.get("textures").and_then(Value::as_array).map(|t| t.iter().map(|x| x.as_str().unwrap_or("").to_string()).collect()).unwrap_or_default();
    for (i, u) in pass.get("usertextures").and_then(Value::as_array).into_iter().flatten().enumerate() {
        if let Some(n) = u.get("name").and_then(Value::as_str).filter(|n| n.starts_with("$media") && u.get("type").and_then(Value::as_str) == Some("system")) {
            t.resize(t.len().max(i + 1), String::new());
            t[i] = n.into();
        }
    }
    t
}

pub fn material(a: &Assets, path: &str, props: &HashMap<String, Value>) -> Option<Material> {
    material_in(a, None, path, props)
}

#[derive(Clone, Debug)]
pub struct EffectFbo {
    pub name: String,
    pub scale: u32,
    /// Takes the screen's format (16-bit float in an HDR scene); the others stay 8-bit.
    pub wide: bool,
}

#[derive(Clone, Debug)]
pub struct EffectPassSpec {
    pub material: Material,
    pub target: Option<String>,
    pub binds: Vec<(usize, String)>,
    pub combos: Vec<(String, i32)>,
    pub constants: Vec<(String, Value)>,
    pub textures: Vec<(usize, String)>,
}

#[derive(Clone, Debug)]
pub struct EffectSpec {
    pub effect_dir: String,
    pub fbos: Vec<EffectFbo>,
    pub passes: Vec<EffectPassSpec>,
    pub visible: Option<bool>,
    pub name: String,
}

fn script_of(v: Option<&Value>) -> Option<(&str, Option<&Value>)> {
    let o = v?.as_object()?;
    let s = o.get("script").and_then(Value::as_str)?;
    Some((s, o.get("scriptproperties")))
}

/// Script options with each `{"user": .., "value": v}` binding (nested ones too) replaced by `v`, as scripts expect plain values.
fn plain_values(props: &Value) -> Value {
    let Some(m) = props.as_object() else { return props.clone() };
    m.iter()
        .map(|(k, mut v)| {
            while let Some(inner) = v.as_object().and_then(|o| o.get("value")) {
                v = inner;
            }
            (k.clone(), v.clone())
        })
        .collect()
}

/// `FxConst` effect index for scripts on the constants of a layer's own material.
pub const MATERIAL_PASS: usize = usize::MAX;

/// `FxConst` effect index for a particle object's `instanceoverride` values.
pub const INSTANCE_PASS: usize = usize::MAX - 1;

fn collect_const_scripts(scripts: &mut Vec<ScriptBinding>, timelines: &mut Vec<Track>, csv: Option<&Value>, obj_id: i64, fx_idx: usize, pass_idx: usize) {
    for (ck, cv) in csv.and_then(Value::as_object).into_iter().flatten() {
        let v = val(cv);
        let init_val = if let Some(num) = v.as_f64() { ScriptVal::Num(num as f32) } else { ScriptVal::Vec3(vec(Some(v), [0.0; 3])) };
        let target = ScriptTarget::FxConst { obj_id, fx_idx, pass_idx, name: ck.clone() };
        let base: Vec<f32> = v.as_f64().map(|n| vec![n as f32]).unwrap_or_else(|| v.as_str().unwrap_or("").split_whitespace().filter_map(|x| x.parse().ok()).collect());
        timelines.extend(Track::parse(target.clone(), Some(cv), &base));
        collect_script(scripts, target, Some(cv), init_val);
    }
}

fn collect_script(scripts: &mut Vec<ScriptBinding>, target: ScriptTarget, v: Option<&Value>, initial: ScriptVal) {
    if let Some((src, props)) = script_of(v) {
        scripts.push(ScriptBinding {
            target,
            initial,
            source: src.to_string(),
            props: props.map(plain_values).unwrap_or(Value::Null),
        });
    }
}

fn parse_anim_layers(obj: &Value, obj_id: i64, scripts: &mut Vec<ScriptBinding>) -> Vec<crate::mdl::AnimLayer> {
    let Some(arr) = obj.get("animationlayers").and_then(Value::as_array) else {
        return vec![];
    };
    arr.iter()
        .enumerate()
        .filter_map(|(ai, al)| {
            let av = val(al.get("animation")?);
            let anim_id = av.as_u64().or_else(|| av.as_i64().map(|x| x as u64))?;
            let rate = f(al.get("rate"), 1.0);
            let blend = f(al.get("blend"), 1.0);
            collect_script(scripts, ScriptTarget::AnimRate { obj_id, anim_idx: ai }, al.get("rate"), ScriptVal::Num(rate));
            collect_script(scripts, ScriptTarget::AnimBlend { obj_id, anim_idx: ai }, al.get("blend"), ScriptVal::Num(blend));
            Some(crate::mdl::AnimLayer {
                anim_id,
                blend,
                rate,
                additive: b(al.get("additive"), false),
                visible: b(al.get("visible"), true),
                paused: false,
                elapsed: 0.0,
                clock_active: false,
            })
        })
        .collect()
}

fn wide_fbo(fbo: &Value) -> bool {
    fbo.get("format").and_then(Value::as_str).is_none_or(|f| f.contains("backbuffer") || f.ends_with("16f") || f.ends_with("32f") || f.contains("16161616"))
}

fn parse_effects_scripts(a: &Assets, props: &HashMap<String, Value>, obj: &Value, obj_id: i64, scene_src: &str, mut scripts: Option<(&mut Vec<ScriptBinding>, &mut Vec<Track>)>) -> Vec<EffectSpec> {
    let mut out = vec![];
    for fx in obj.get("effects").and_then(Value::as_array).into_iter().flatten() {
        let name = fx.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let by_name = !name.is_empty() && [format!("getEffect('{name}')"), format!("getEffect(\\\"{name}\\\")")].iter().any(|p| scene_src.contains(p.as_str()));
        let visible = (by_name || script_of(fx.get("visible")).is_some()).then(|| b(fx.get("visible"), true));
        if visible.is_none() && !b(fx.get("visible"), true) {
            continue;
        }
        let fx_idx = out.len();
        let Some(fx_path) = fx.get("file").and_then(Value::as_str) else { continue };
        let effect_dir = Path::new(fx_path).parent().and_then(|p| p.to_str()).unwrap_or("").to_string();
        let Some(fx_json) = a.json_in((!effect_dir.is_empty()).then_some(effect_dir.as_str()), fx_path) else {
            continue;
        };
        let fbos = fx_json
            .get("fbos")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|fb| {
                        Some(EffectFbo {
                            name: fb.get("name").and_then(Value::as_str)?.to_string(),
                            scale: (f(fb.get("scale"), 1.0).round() as u32).max(1),
                            wide: wide_fbo(fb),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let pass_ovs = fx.get("passes").and_then(Value::as_array);
        let mut ov_idx = 0usize;
        let mut passes = vec![];
        for ep in fx_json.get("passes").and_then(Value::as_array).into_iter().flatten() {
            if let Some(mp) = ep.get("material").and_then(Value::as_str) {
                let ov = pass_ovs.and_then(|v| v.get(ov_idx));
                ov_idx += 1;
                let Some(mat) = material_in(a, (!effect_dir.is_empty()).then_some(effect_dir.as_str()), mp, props) else {
                    continue;
                };
                let binds = ep
                    .get("bind")
                    .and_then(Value::as_array)
                    .map(|b| {
                        b.iter()
                            .filter_map(|item| {
                                Some((item.get("index")?.as_u64()? as usize, item.get("name")?.as_str()?.to_string()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let textures = ov.map(pass_textures).unwrap_or_default().into_iter().enumerate().filter(|(_, s)| !s.is_empty()).collect();
                let pass_idx = passes.len();
                let constants = ov.map(|o| parse_constants(o.get("constantshadervalues"))).unwrap_or_default();
                if let Some((sc_vec, tl_vec)) = scripts.as_mut() {
                    collect_const_scripts(sc_vec, tl_vec, ov.and_then(|o| o.get("constantshadervalues")), obj_id, fx_idx, pass_idx);
                }
                passes.push(EffectPassSpec {
                    material: mat,
                    target: ep.get("target").and_then(Value::as_str).map(str::to_string),
                    binds,
                    combos: ov.map(|o| parse_combos(o.get("combos"))).unwrap_or_default(),
                    constants,
                    textures,
                });
            } else if ep.get("command").and_then(Value::as_str) == Some("copy") {
                if let (Some(src), Some(dst)) = (ep.get("source").and_then(Value::as_str), ep.get("target").and_then(Value::as_str)) {
                    passes.push(EffectPassSpec {
                        material: Material {
                            shader: "passthrough".into(),
                            refract: false,
                            refract_amount: 0.0,
                            blend: Blend::Opaque,
                            alpha_test: false,
                            overbright: 1.0,
                            depth_test: false,
                            depth_write: false,
                            cull: false,
                            textures: vec![],
                            combos: vec![],
                            constants: vec![],
                        },
                        target: Some(dst.to_string()),
                        binds: vec![(0, src.to_string())],
                        combos: vec![],
                        constants: vec![],
                        textures: vec![],
                    });
                }
            }
        }
        if let Some((sc, _)) = scripts.as_mut() {
            collect_script(sc, ScriptTarget::FxVisible { obj_id, fx_idx }, fx.get("visible"), ScriptVal::Num(visible.unwrap_or(true) as u8 as f32));
        }
        out.push(EffectSpec { effect_dir, fbos, passes, visible, name });
    }
    out
}

/// `.tex` path for a material texture name.
pub fn tex_path(name: &str) -> String {
    format!("materials/{name}.tex")
}

#[derive(Clone, Copy, Debug)]
pub struct Xform {
    pub origin: [f32; 3],
    pub scale: [f32; 3],
    pub angle: f32,
    pub angles: [f32; 3],
}

impl Xform {
    /// Right-handed ZYX rotation matching wallpaper64.exe (X first, then Y, then Z; verified in WE 2.9.3/2.9.23).
    pub fn rotation(&self) -> glam::Mat4 {
        use glam::Mat4;
        Mat4::from_rotation_z(self.angle) * Mat4::from_rotation_y(self.angles[1]) * Mat4::from_rotation_x(self.angles[0])
    }

    /// World matrix using `Self::rotation` so 3D models, lights, and perspective image layers share one convention.
    pub fn matrix(&self) -> glam::Mat4 {
        use glam::{Mat4, Vec3};
        Mat4::from_translation(Vec3::from(self.origin)) * self.rotation() * Mat4::from_scale(Vec3::from(self.scale))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LightKind {
    Point,
    Spot,
    Tube,
    Directional,
}

/// Wallpaper Engine's Shadows setting (`shadows` in `config.json`), numbered as wallpaper64.exe 2.9.74 reads it at
/// 0x14012a530: shaders get the number as `LIGHTS_SHADOW_MAPPING_QUALITY`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum ShadowQuality {
    Off = 0,
    Low = 1,
    #[default]
    Medium = 2,
    High = 3,
    Ultra = 4,
}

impl ShadowQuality {
    /// WE's own names; anything else is its default.
    pub fn parse(v: Option<&Value>) -> Self {
        match v.and_then(Value::as_str) {
            Some("disabled") => Self::Off,
            Some("low") => Self::Low,
            Some("high") => Self::High,
            Some("ultra") => Self::Ultra,
            _ => Self::Medium,
        }
    }
}

/// Wallpaper Engine's Ambient occlusion (SSAO) setting (`ssao` in `config.json`), numbered as
/// `wallpaper64.exe` 2.9.74 reads it (`0x14013029a` -> `0x14012a530`, default `0` = `"disabled"`).
/// WE's UI omits `"low"` (`ssaoOptions` filters it out) and every runtime gate checks `ssao >= 2`
/// (`0x1401747e2`, `0x1401c81a5`, `0x14017dc89`), so `"low"` and unrecognized values disable SSAO.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum SsaoQuality {
    #[default]
    Disabled = 0,
    Medium = 2,
    High = 3,
    Ultra = 4,
}

impl SsaoQuality {
    /// WE's own names; `"low"` and unrecognized values disable SSAO.
    pub fn parse(v: Option<&Value>) -> Self {
        match v.and_then(Value::as_str) {
            Some("medium") => Self::Medium,
            Some("high") => Self::High,
            Some("ultra") => Self::Ultra,
            _ => Self::Disabled,
        }
    }

    pub fn enabled(self) -> bool {
        self != Self::Disabled
    }

    pub fn uses_normals(self) -> bool {
        self == Self::Ultra
    }

    pub fn combo_value(self) -> i32 {
        self as i32
    }
}

/// Wallpaper Engine's Volumetric lighting setting (`volumetrics` in `config.json`), numbered as wallpaper64.exe 2.9.74
/// reads it: the volume shaders get the number as `QUALITY`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum VolumetricsQuality {
    Disabled = 0,
    Low = 1,
    #[default]
    Medium = 2,
    High = 3,
    Ultra = 4,
}

impl VolumetricsQuality {
    /// WE's own names; anything else is its default.
    pub fn parse(v: Option<&Value>) -> Self {
        match v.and_then(Value::as_str) {
            Some("disabled") => Self::Disabled,
            Some("low") => Self::Low,
            Some("high") => Self::High,
            Some("ultra") => Self::Ultra,
            _ => Self::Medium,
        }
    }
}

/// The glow a light with `castvolumetrics` leaves in the air.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Volume {
    pub cast: bool,
    /// The editor's Volume thickness.
    pub density: f32,
    /// The editor's Volume brightness.
    pub scattering: f32,
    /// How fast the glow fades towards the light's radius.
    pub exponent: f32,
    /// How far from the camera a directional light's glow reaches.
    pub distance: f32,
}

impl Volume {
    /// The values wallpaper64.exe 2.9.74's light constructor sets (light offsets 0x318 to 0x324).
    pub const DEFAULT: Volume = Volume { cast: false, density: 2.0, scattering: 0.5, exponent: 1.0, distance: 100.0 };
}

/// A scene light with the values wallpaper64.exe hands to the lighting shader.
#[derive(Clone, Debug)]
pub struct Light {
    pub id: i64,
    pub kind: LightKind,
    /// Color times intensity.
    pub color: [f32; 3],
    pub intensity: f32,
    pub radius: f32,
    pub exponent: f32,
    /// Spot cone half-angles in degrees: inner, outer.
    pub cones: [f32; 2],
    pub origin: [f32; 3],
    /// The light's world +X axis: the way a spot or directional light shines.
    pub axis: [f32; 3],
    /// The light's world +Y axis, which orients its shadow map.
    pub up: [f32; 3],
    /// A tube light's far end: its control point in world space.
    pub end: [f32; 3],
    /// The light has `castshadow`, some model or puppet casts one, and `limit_shadows` gave it a shadow map.
    pub shadow: bool,
    /// The texture a spot light with `usecookie` projects instead of its cone, a name for `tex_path`.
    pub cookie: Option<String>,
    /// The near plane of a point or spot light's shadow map: a point light's `lightsourcesize`.
    pub near: f32,
    /// How far soft shadows (PCSS) blur, 0 for hard edges.
    pub penumbra: f32,
    /// `cascadedistance0..2`: how far ahead of the camera each of a directional light's shadow maps reaches.
    pub cascades: [f32; 3],
    pub volume: Volume,
}

#[derive(Clone, Debug)]
pub struct Image {
    pub id: i64,
    pub parent: Option<i64>,
    pub name: String,
    pub visible: bool,
    pub xform: Xform,
    pub local_xform: Xform,
    pub size: [f32; 2],
    pub fullscreen: bool,
    pub passthrough: bool,
    pub solidlayer: bool,
    pub copy_background: bool,
    pub alignment: String,
    pub alpha: f32,
    pub brightness: f32,
    pub color: [f32; 3],
    pub color_blend: i32,
    pub material: Material,
    pub effects: Vec<EffectSpec>,
    pub puppet: Option<String>,
    pub anim_layers: Vec<crate::mdl::AnimLayer>,
    pub model: Option<Model>,
    pub shape_quad: bool,
    pub perspective: bool,
    /// A puppet that draws into the shadow atlas (`image_casts_shadow`). Models have their own flag.
    pub cast_shadow: bool,
}

fn collect_layer_scripts(
    scripts: &mut Vec<ScriptBinding>,
    id: i64,
    o: &Value,
    alpha: f32,
    color: [f32; 3],
    local_xf: &Xform,
) {
    collect_script(scripts, ScriptTarget::Visible(id), o.get("visible"), ScriptVal::Bool);
    collect_script(scripts, ScriptTarget::Alpha(id), o.get("alpha"), ScriptVal::Num(alpha));
    collect_script(scripts, ScriptTarget::Color(id), o.get("color"), ScriptVal::Vec3(color));
    collect_script(scripts, ScriptTarget::Origin(id), o.get("origin"), ScriptVal::Vec3(local_xf.origin));
    collect_script(scripts, ScriptTarget::Scale(id), o.get("scale"), ScriptVal::Vec3(local_xf.scale));
    collect_script(scripts, ScriptTarget::Angles(id), o.get("angles"), ScriptVal::Vec3(local_xf.angles));
}

/// A 3D scene's camera, as scene.json's top-level `camera` and SceneScript's `CameraTransforms` hold it:
/// the eye, the point it looks at and the up direction, in world units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    pub eye: [f32; 3],
    pub center: [f32; 3],
    pub up: [f32; 3],
}

impl Camera {
    /// The camera WE gives a scene before it reads `camera` (wallpaper64.exe 2.9.74 `0x140179f66..0x14017a008`).
    pub const DEFAULT_3D: Camera = Camera { eye: [2.0, 2.0, 2.0], center: [0.0, 0.0, 0.0], up: [0.0, 1.0, 0.0] };

    /// None when a value is not finite, the eye sits on the center, or up is parallel to the view direction.
    pub fn new(eye: [f32; 3], center: [f32; 3], up: [f32; 3]) -> Option<Camera> {
        if !eye.iter().chain(&center).chain(&up).all(|v| v.is_finite()) {
            return None;
        }
        let unit = |v: [f32; 3]| {
            let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
            (len.is_finite() && len > 1e-6).then(|| v.map(|c| c / len))
        };
        let f = unit([center[0] - eye[0], center[1] - eye[1], center[2] - eye[2]])?;
        let u = unit(up)?;
        let c = [f[1] * u[2] - f[2] * u[1], f[2] * u[0] - f[0] * u[2], f[0] * u[1] - f[1] * u[0]];
        ((c[0] * c[0] + c[1] * c[1] + c[2] * c[2]).sqrt() > 1e-4).then_some(Camera { eye, center, up })
    }

    /// The view of a camera layer: from its origin along its own -Z, +Y up.
    pub fn of_layer(x: &Xform) -> Option<Camera> {
        let (at, rot) = (glam::Vec3::from(x.origin), x.rotation());
        // 5 units ahead, where WE puts the target of a path without a `center` track
        let center = at - rot.transform_vector3(glam::Vec3::Z) * 5.0;
        Camera::new(x.origin, center.to_array(), rot.transform_vector3(glam::Vec3::Y).to_array())
    }

    /// This camera carried along by a parent whose world matrix is `parent`. Transforms both `eye` and
    /// `center` through `parent` so authored target distances are preserved, and orthogonalizes `up`
    /// without bending the camera axes (WE 2.9.74 `0x140252430`).
    pub fn in_parent(&self, parent: &glam::Mat4) -> Option<Camera> {
        use glam::Vec3;
        let eye_local = Vec3::from(self.eye);
        let ahead = (Vec3::from(self.center) - eye_local).normalize_or_zero();
        let up = ahead.cross(Vec3::from(self.up)).normalize_or_zero().cross(ahead);
        let turned = |v: Vec3| parent.transform_vector3(v).normalize_or_zero();
        let eye = parent.transform_point3(eye_local);
        let center = parent.transform_point3(Vec3::from(self.center));
        Camera::new(eye.to_array(), center.to_array(), turned(up).to_array())
    }

    /// Scene.json's `camera`. Each of `eye`, `center` and `up` replaces only its own default, and only as a string, in
    /// which a missing number is 0 (wallpaper64.exe 2.9.74 `0x14017a7bb..0x14017aa76`). None when no view can be built from them.
    fn parse(v: Option<&Value>) -> Option<Camera> {
        let get = |k: &str, default: [f32; 3]| match v.and_then(|v| v.get(k)).map(val) {
            Some(s @ Value::String(_)) => vec(Some(s), [0.0; 3]),
            _ => default,
        };
        let d = Camera::DEFAULT_3D;
        Camera::new(get("eye", d.eye), get("center", d.center), get("up", d.up))
    }
}

/// `general.nearz` and `general.farz` of a 3D scene. Missing or broken values take WE's defaults, 0.1 and 10000
/// (wallpaper64.exe 2.9.74 `0x140179f66..0x14017a008`); far stays above near and both stay finite in f32 math.
fn clip_planes(g: &Value) -> (f32, f32) {
    const MAX_FAR: f32 = 1.0e7;
    const NEAR: f32 = 0.1;
    let near = f(g.get("nearz"), NEAR);
    let near = if near.is_finite() && near > 0.0 { near.clamp(1.0e-4, MAX_FAR / 2.0) } else { NEAR };
    let far = f(g.get("farz"), 10000.0);
    let far = if far.is_finite() && far > near { far.min(MAX_FAR) } else { (near * 2.0).clamp(10000.0, MAX_FAR) };
    (near, far)
}

/// Where a model layer's geometry comes from.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelMesh {
    /// A .mdl file.
    File(String),
    /// The `script::ModelData` with this id.
    Script(i64),
}

/// A model object's mesh, and its material's depth and cull state.
#[derive(Clone, Debug)]
pub struct Model {
    pub mesh: ModelMesh,
    pub depth_test: bool,
    pub depth_write: bool,
    pub cull: bool,
    pub cast_shadow: bool,
}

#[derive(Clone, Debug)]
pub struct TextLayer {
    pub id: i64,
    pub parent: Option<i64>,
    pub name: String,
    pub visible: bool,
    pub xform: Xform,
    pub local_xform: Xform,
    pub anchor: String,
    pub alignment: String,
    pub alpha: f32,
    pub brightness: f32,
    pub color: [f32; 3],
    pub color_blend: i32,
    pub material: Material,
    pub effects: Vec<EffectSpec>,
    pub spec: TextSpec,
    pub text: String,
    pub perspective: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParticleChildKind {
    Static,
    EventFollow,
    EventSpawn,
    EventDeath,
}

pub struct ParticleChild {
    pub system: Value,
    pub material: Option<Material>,
    pub kind: ParticleChildKind,
    pub xform: Xform,
    /// For event children: max concurrent child system instances (WE default: 10).
    pub maxcount: u32,
    /// Spawn probability in 0..=1 (WE default: 1.0).
    pub probability: f32,
    pub children: Vec<ParticleChild>,
}

pub struct Particles {
    pub id: i64,
    pub parent: Option<i64>,
    pub name: String,
    pub visible: bool,
    pub xform: Xform,
    pub local_xform: Xform,
    pub system: Value,
    pub material: Option<Material>,
    pub children: Vec<ParticleChild>,
    pub over: Value,
}

pub enum Layer {
    Image(Image),
    Text(TextLayer),
    Particles(Particles),
}

impl Layer {
    pub fn id(&self) -> i64 {
        match self {
            Layer::Image(l) => l.id,
            Layer::Text(l) => l.id,
            Layer::Particles(l) => l.id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ScriptTarget {
    Visible(i64),
    Alpha(i64),
    Color(i64),
    Origin(i64),
    Scale(i64),
    Angles(i64),
    /// `fov` and `zoom` of a camera layer.
    Fov(i64),
    Zoom(i64),
    Text(i64),
    FxConst { obj_id: i64, fx_idx: usize, pass_idx: usize, name: String },
    FxVisible { obj_id: i64, fx_idx: usize },
    AnimRate { obj_id: i64, anim_idx: usize },
    AnimBlend { obj_id: i64, anim_idx: usize },
}

#[derive(Clone, Debug)]
pub enum ScriptVal {
    Bool,
    Num(f32),
    Vec3([f32; 3]),
    Str,
}

#[derive(Clone, Debug)]
pub struct ScriptBinding {
    pub target: ScriptTarget,
    pub initial: ScriptVal,
    pub source: String,
    pub props: Value,
}

#[derive(Clone, Debug)]
pub struct LayerMeta {
    pub id: i64,
    pub parent: Option<i64>,
    pub name: String,
    pub visible: bool,
    pub alpha: f32,
    pub color: [f32; 3],
    pub xform: Xform,
    pub size: [f32; 2],
    pub text: Option<String>,
    pub depth: [f32; 2],
    pub solid: bool,
}

#[derive(Clone, Debug)]
pub struct Sound {
    pub id: i64,
    pub silent: bool,
    pub files: Vec<String>,
    pub volume: f32,
    pub mode: String,
    pub mintime: f32,
    pub maxtime: f32,
}

pub fn parse_sound(o: &Value) -> Option<Sound> {
    let files: Vec<String> = o.get("sound")?.as_array()?.iter().filter_map(Value::as_str).map(str::to_string).collect();
    if files.is_empty() {
        return None;
    }
    Some(Sound {
        id: o.get("id").and_then(Value::as_i64).unwrap_or(-1),
        silent: b(o.get("startsilent"), false),
        files,
        volume: f(o.get("volume"), 1.0),
        mode: o.get("playbackmode").and_then(Value::as_str).unwrap_or("loop").to_string(),
        // NaN too becomes a length the sound thread can sleep for
        mintime: f(o.get("mintime"), 1.0).max(0.0).min(86400.0),
        maxtime: f(o.get("maxtime"), 5.0).max(0.0).min(86400.0),
    })
}

/// A camera layer object (`"camera"` in `scene.json`'s `objects[]`).
#[derive(Clone, Debug)]
pub struct CameraLayer {
    pub id: i64,
    pub parent: Option<i64>,
    pub visible: bool,
    pub fov: f32,
    pub zoom: f32,
    pub config: crate::camera_path::CameraQueueConfig,
    pub paths: Vec<crate::camera_path::CameraPath>,
    /// Where the layer sits in its parent; the camera looks along its own -Z.
    pub xform: Xform,
}

/// True for relative asset paths inside the wallpaper or WE assets folder (no traversal, absolute or control chars).
pub fn is_safe_asset_path(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.contains("..")
        && !p.contains('\\')
        && !p.bytes().any(|b| b < 0x20 || b == 0x7f)
}

const MAX_SCENE_CAMERA_PATHS: usize = 256;
const MAX_SCENE_CAMERA_KEYFRAMES: usize = 65_536;
const MAX_SCENE_CAMERA_EVENTS: usize = 4096;

struct CameraPathBudget {
    /// Parsed files, as one list may name a file many times.
    cache: HashMap<String, Vec<crate::camera_path::CameraPath>>,
    /// The same for the files camera layers name in `path`, which have another form.
    layer_cache: HashMap<String, Vec<crate::camera_path::CameraPath>>,
    paths: usize,
    keyframes: usize,
    events: usize,
}

impl CameraPathBudget {
    fn new() -> Self {
        Self { cache: HashMap::new(), layer_cache: HashMap::new(), paths: 0, keyframes: 0, events: 0 }
    }

    fn take(&mut self, parsed: &[crate::camera_path::CameraPath], out: &mut Vec<crate::camera_path::CameraPath>) {
        for p in parsed {
            if out.len() >= crate::camera_path::MAX_PATHS || self.paths >= MAX_SCENE_CAMERA_PATHS {
                break;
            }
            let (kf, ev) = (p.transforms().len(), p.events().len());
            if self.keyframes.saturating_add(kf) > MAX_SCENE_CAMERA_KEYFRAMES || self.events.saturating_add(ev) > MAX_SCENE_CAMERA_EVENTS {
                break;
            }
            self.paths += 1;
            self.keyframes += kf;
            self.events += ev;
            out.push(p.clone());
        }
    }
}

/// The scene's own paths: `camera.paths` lists files of keyframes.
fn load_camera_paths(a: &Assets, v: Option<&Value>, budget: &mut CameraPathBudget) -> Vec<crate::camera_path::CameraPath> {
    let mut out = vec![];
    for path in v.and_then(Value::as_array).into_iter().flatten().take(crate::camera_path::MAX_PATHS).filter_map(Value::as_str).filter(|p| is_safe_asset_path(p)) {
        if !budget.cache.contains_key(path) {
            let parsed = a.json(path).map_or_else(Vec::new, |j| crate::camera_path::parse_path_file(&j));
            budget.cache.insert(path.to_string(), parsed);
        }
        let parsed = budget.cache[path].clone();
        budget.take(&parsed, &mut out);
    }
    out
}

pub struct Scene {
    pub width: f32,
    pub height: f32,
    pub fov: f32,
    /// The fov perspective objects use in a 2D scene: perspectiveoverridefov, as wallpaper64.exe picks it.
    pub persp_fov: f32,
    /// True when `general.orthogonalprojection` is present as an object (2D orthographic scene).
    pub ortho: bool,
    pub clear: [f32; 3],
    pub clear_enabled: bool,
    pub layers: Vec<Layer>,
    pub all_layers: Vec<LayerMeta>,
    pub scripts: Vec<ScriptBinding>,
    /// Keyframe timelines on layer properties and effect constants, in scene order.
    pub timelines: Vec<Track>,
    pub user_props: HashMap<String, Value>,
    /// Object kinds rust-lwpe does not draw yet, for the log: (kind, name).
    pub skipped: Vec<(&'static str, String)>,
    pub sounds: Vec<Sound>,
    pub parallax: Option<[f32; 3]>,
    pub lights: Vec<Light>,
    pub ambient: [f32; 3],
    pub skylight: [f32; 3],
    pub bloom: Option<Bloom>,
    /// Camera shake parameters: [speed, amplitude, roughness].
    pub camera_shake: Option<[f32; 3]>,
    pub zoom: f32,
    /// scene.json's top-level `camera`; the renderer draws a 3D scene (`!ortho`) through it.
    pub camera: Option<Camera>,
    /// Paths loaded from top-level `camera.paths`.
    pub camera_paths: Vec<crate::camera_path::CameraPath>,
    /// `general.camerafade` (defaults to `true` in WE 2.8.42 `0x140179f40`).
    pub camera_fade: bool,
    /// `schemecolor` from project/user properties or `general.schemecolor`, defaulting to `fade.frag`'s tint.
    pub scheme_color: [f32; 3],
    /// Camera layers (`"camera"` objects in `scene.json`), in scene order.
    pub cameras: Vec<CameraLayer>,
    /// The top-level `globalanimations`: clocks that camera paths with `scope: "global"` share.
    pub global_animations: Vec<crate::camera_path::GlobalAnimation>,
    /// The 3D camera's clip planes, `general.nearz` and `general.farz`.
    pub nearz: f32,
    pub farz: f32,
}

/// Wallpaper Engine's Post-processing setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PostProcessing {
    /// No bloom at all.
    Disabled,
    #[default]
    Enabled,
    /// HDR bloom in the scenes made for it.
    Ultra,
    /// HDR bloom and an HDR10 PQ display output when the compositor supports it.
    DisplayHdr,
}

impl PostProcessing {
    pub fn parse(v: Option<&Value>) -> Self {
        match v.and_then(Value::as_str) {
            Some("disabled") => Self::Disabled,
            Some("ultra") => Self::Ultra,
            Some("displayhdr") => Self::DisplayHdr,
            _ => Self::Enabled,
        }
    }

    pub fn is_hdr(self) -> bool { matches!(self, Self::Ultra | Self::DisplayHdr) }
    pub fn is_display_hdr(self) -> bool { self == Self::DisplayHdr }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Bloom {
    Standard { strength: f32, threshold: f32, tint: [f32; 3] },
    /// The scene is drawn in 16-bit float and shaders get the `HDR` combo.
    Hdr(HdrBloom),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HdrBloom {
    pub strength: f32,
    pub threshold: f32,
    pub feather: f32,
    pub scatter: f32,
    pub iterations: u32,
    pub tint: [f32; 3],
}

/// What wallpaper64.exe 2.8.42 (0x14025d080) projects when a light has `usecookie` but no `cookie` it can load.
pub(crate) const DEFAULT_COOKIE: &str = "cookie/flashlight1";

/// A light object as wallpaper64.exe packs it for the shader; missing values take its light constructor's defaults.
fn parse_light(o: &Value, world: &Xform, id: i64) -> Option<Light> {
    let kind = match o.get("light").map(val).and_then(Value::as_str)? {
        "lpoint" => LightKind::Point,
        "lspot" => LightKind::Spot,
        "ltube" => LightKind::Tube,
        "ldirectional" => LightKind::Directional,
        _ => return None,
    };
    let m = world.matrix();
    let intensity = f(o.get("intensity"), 1.0);
    let clamp_nan = |x: f32, lo: f32, hi: f32| if x.is_nan() { lo } else { x.clamp(lo, hi) };
    Some(Light {
        id,
        kind,
        color: vec(o.get("color"), [1.0; 3]).map(|c| c * intensity),
        intensity,
        radius: f(o.get("radius"), 1.0),
        exponent: f(o.get("exponent"), 2.0),
        cones: [f(o.get("innercone"), 20.0), f(o.get("outercone"), 30.0)],
        origin: world.origin,
        axis: m.x_axis.truncate().into(),
        up: m.y_axis.truncate().into(),
        end: m.transform_point3(vec(o.get("controlpoint"), [0.0; 3]).into()).into(),
        shadow: kind != LightKind::Tube && b(o.get("castshadow"), false),
        cookie: (kind == LightKind::Spot && b(o.get("usecookie"), false))
            .then(|| o.get("cookie").map(val).and_then(Value::as_str).filter(|c| !c.is_empty()).unwrap_or(DEFAULT_COOKIE).to_string()),
        near: if kind == LightKind::Point { clamp_nan(f(o.get("lightsourcesize"), 0.0), 0.05, 1e6) } else { 0.05 },
        // past a few dozen the shader's own radius limits apply, so the cap only keeps the math finite
        penumbra: clamp_nan(f(o.get("penumbra"), 1.0), 0.0, 1e6),
        cascades: {
            let mut c = [("cascadedistance0", 3.0), ("cascadedistance1", 10.0), ("cascadedistance2", 100.0)].map(|(k, d)| clamp_nan(f(o.get(k), d), 1e-3, 1e7));
            c[1] = c[1].max(c[0]);
            c[2] = c[2].max(c[1]);
            c
        },
        volume: {
            let d = Volume::DEFAULT;
            Volume {
                cast: b(o.get("castvolumetrics"), d.cast),
                density: clamp_nan(f(o.get("density"), d.density), 0.0, 1e4),
                scattering: clamp_nan(f(o.get("volumetricsscattering"), d.scattering), 0.0, 1e4),
                exponent: clamp_nan(f(o.get("volumetricsexponent"), d.exponent), 0.0, 1e4),
                distance: clamp_nan(f(o.get("distance"), d.distance), 0.0, 1e7),
            }
        },
    })
}

/// wallpaper64.exe 0x140190dee packs each kind's shadowed light count into two bits.
const MAX_SHADOWED: usize = 3;

/// Keeps shadow maps for the first lights of each kind, or for none when no layer casts a shadow: an empty shadow map
/// lights every pixel, so the plain shader is the same picture. Only the first cookie light keeps its cookie, the limit
/// of WE's editor. The lights then sort as wallpaper64.exe's shader loops number them (2.8.42 0x140169e76): shadowed
/// cookie, cookie, shadowed, plain.
pub(crate) fn limit_shadows(lights: &mut [Light], casters: bool) {
    let mut left = [MAX_SHADOWED; 4];
    for l in lights.iter_mut().filter(|l| l.shadow) {
        let n = &mut left[l.kind as usize];
        l.shadow = casters && *n > 0;
        *n = n.saturating_sub(1);
    }
    lights.iter_mut().filter(|l| l.cookie.is_some()).skip(1).for_each(|l| l.cookie = None);
    lights.sort_by_key(|l| (l.cookie.is_none(), !l.shadow));
}

/// Whether an image layer with `castshadow` can cast. wallpaper64.exe 2.9.23 (0x14026f660) takes only skinned puppets drawn
/// with `genericimage4`, the shader whose shadow pass skins them, in 2D and 3D scenes alike: a plain image casts nothing.
fn image_casts_shadow(a: &Assets, model: &Value, mat: &Material) -> bool {
    mat.shader == "genericimage4"
        && mat.textures.first().is_some_and(|t| !t.is_empty())
        && !["fullscreen", "passthrough", "projectlayer"].iter().any(|k| b(model.get(*k), false))
        && model
            .get("puppet")
            .and_then(Value::as_str)
            .and_then(|p| crate::mdl::parse(&a.read(p)?).ok())
            .is_some_and(|m| !m.bones.is_empty() && m.meshes.iter().any(|m| !m.verts.is_empty() && !m.indices.is_empty()))
}

fn prop_matches(val: &Value, cond: &Value) -> bool {
    let as_str = |x: &Value| -> Option<String> {
        match x {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    };
    if val == cond {
        return true;
    }
    match (as_str(val), as_str(cond)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

pub fn apply_user_props(v: &mut Value, user_props: &HashMap<String, Value>) {
    match v {
        Value::Object(m) => {
            for child in m.values_mut() {
                apply_user_props(child, user_props);
            }
            if m.contains_key("value") {
                match m.get("user").cloned() {
                    Some(Value::String(key)) => {
                        if let Some(ov) = user_props.get(&key) {
                            m.insert("value".into(), ov.clone());
                        }
                    }
                    Some(Value::Object(cond)) => {
                        if let (Some(Value::String(key)), Some(expected)) = (cond.get("name"), cond.get("condition"))
                            && let Some(ov) = user_props.get(key)
                        {
                            m.insert("value".into(), Value::Bool(prop_matches(ov, expected)));
                        }
                    }
                    _ => {}
                }
            }
        }
        Value::Array(arr) => {
            for child in arr {
                apply_user_props(child, user_props);
            }
        }
        _ => {}
    }
}

pub fn project_default_props(dir: &Path) -> HashMap<String, Value> {
    let Ok(bytes) = std::fs::read(dir.join("project.json")) else {
        return HashMap::new();
    };
    let clean = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let Ok(j) = serde_json::from_slice::<Value>(clean) else {
        return HashMap::new();
    };
    let Some(props) = j.get("general").and_then(|g| g.get("properties")).and_then(Value::as_object) else {
        return HashMap::new();
    };
    props
        .iter()
        .filter_map(|(k, v)| v.get("value").map(|val| (k.clone(), val.clone())))
        .collect()
}

fn local(o: &Value) -> Xform {
    let angles = vec(o.get("angles"), [0.0; 3]);
    Xform {
        origin: vec(o.get("origin"), [0.0; 3]),
        scale: vec(o.get("scale"), [1.0; 3]),
        angle: angles[2],
        angles,
    }
}

const MAX_PARTICLE_CHILD_DEPTH: usize = 8;

fn norm_asset_path(p: &str) -> String {
    p.replace('\\', "/").to_ascii_lowercase()
}

fn load_particle_children(
    a: &Assets,
    sys: &Value,
    user_props: &HashMap<String, Value>,
    ancestors: &mut Vec<String>,
) -> Vec<ParticleChild> {
    if ancestors.len() >= MAX_PARTICLE_CHILD_DEPTH {
        return vec![];
    }
    let Some(list) = sys.get("children").and_then(Value::as_array) else {
        return vec![];
    };
    list.iter()
        .filter_map(|ch| {
            let path = ch.get("name").or_else(|| ch.get("particle")).and_then(Value::as_str)?;
            let norm = norm_asset_path(path);
            if ancestors.contains(&norm) {
                return None;
            }
            let s = a.json(path)?;
            let m = s.get("material").and_then(Value::as_str).and_then(|m| material(a, m, user_props));
            // wallpaper64.exe ChildDesc ctor (0x1401d1530) & parser (0x1401d1354..0x1401d13ad):
            // static=1 (default), eventfollow=2, eventspawn=3, eventdeath=4; probability=1.0; maxcount=10.
            let kind = match ch.get("type").and_then(Value::as_str) {
                Some("eventfollow") => ParticleChildKind::EventFollow,
                Some("eventspawn") => ParticleChildKind::EventSpawn,
                Some("eventdeath") => ParticleChildKind::EventDeath,
                _ => ParticleChildKind::Static,
            };
            let maxcount = ch.get("maxcount").and_then(Value::as_u64).map(|v| v as u32).unwrap_or(10).clamp(1, 2000);
            let probability = f(ch.get("probability"), 1.0).clamp(0.0, 1.0);
            ancestors.push(norm);
            let children = load_particle_children(a, &s, user_props, ancestors);
            ancestors.pop();
            Some(ParticleChild { system: s, material: m, kind, xform: local(ch), maxcount, probability, children })
        })
        .collect()
}

/// Fold parent transforms (same rule as the reference renderer's resolveTransform).
fn resolve(objs: &[Value], o: &Value) -> Xform {
    let mut chain = vec![o];
    let mut cur = o;
    while let Some(pid) = cur.get("parent").and_then(Value::as_i64) {
        if chain.len() > 32 {
            break;
        }
        match objs.iter().find(|x| x.get("id").and_then(Value::as_i64) == Some(pid)) {
            Some(p) => {
                chain.push(p);
                cur = p;
            }
            None => break,
        }
    }
    let mut r = local(chain.pop().unwrap());
    while let Some(c) = chain.pop() {
        let l = local(c);
        let (s, co) = r.angle.sin_cos();
        let (ox, oy) = (l.origin[0] * r.scale[0], l.origin[1] * r.scale[1]);
        r = Xform {
            origin: [r.origin[0] + ox * co - oy * s, r.origin[1] + ox * s + oy * co, r.origin[2] + l.origin[2] * r.scale[2]],
            scale: [l.scale[0] * r.scale[0], l.scale[1] * r.scale[1], l.scale[2] * r.scale[2]],
            angle: l.angle + r.angle,
            angles: [r.angles[0] + l.angles[0], r.angles[1] + l.angles[1], l.angle + r.angle],
        };
    }
    r
}

pub fn fold_xform(parent: Xform, child: Xform) -> Xform {
    let (s, co) = parent.angle.sin_cos();
    let (ox, oy) = (child.origin[0] * parent.scale[0], child.origin[1] * parent.scale[1]);
    Xform {
        origin: [parent.origin[0] + ox * co - oy * s, parent.origin[1] + ox * s + oy * co, parent.origin[2] + child.origin[2] * parent.scale[2]],
        scale: [child.scale[0] * parent.scale[0], child.scale[1] * parent.scale[1], child.scale[2] * parent.scale[2]],
        angle: parent.angle + child.angle,
        angles: [parent.angles[0] + child.angles[0], parent.angles[1] + child.angles[1], parent.angle + child.angle],
    }
}

fn referenced_layer_names(v: &Value, out: &mut HashSet<String>) {
    match v {
        Value::Object(m) => {
            if let Some(s) = m.get("script").and_then(Value::as_str) {
                for pat in ["getLayer(\"", "getLayer('", "setActiveCamera(\"", "setActiveCamera('"] {
                    let mut rest = s;
                    while let Some(i) = rest.find(pat) {
                        rest = &rest[i + pat.len()..];
                        let q = pat.chars().last().unwrap();
                        if let Some(end) = rest.find(q) {
                            out.insert(rest[..end].to_string());
                        }
                    }
                }
            }
            for x in m.values() {
                referenced_layer_names(x, out);
            }
        }
        Value::Array(a) => {
            for x in a {
                referenced_layer_names(x, out);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
pub fn load(a: &Assets) -> Result<Scene, String> {
    load_with_props(a, &HashMap::new(), PostProcessing::Enabled)
}

pub fn uses(a: &Assets) -> (bool, bool, Option<f32>, bool, bool) {
    let Some(raw) = a.read(&a.scene_file) else { return (false, false, None, false, false) };
    let text = String::from_utf8_lossy(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw)).into_owned();
    let Ok(j) = serde_json::from_str::<Value>(&text) else { return (false, false, None, false, false) };
    let aspect = j["general"].get("orthogonalprojection").filter(|o| o.is_object()).map(|o| f(o.get("width"), 1920.0) / f(o.get("height"), 1080.0));
    let sound = j["objects"].as_array().is_some_and(|o| o.iter().any(|o| parse_sound(o).is_some()));
    let particles = j["objects"].as_array().is_some_and(|o| o.iter().any(|o| o.get("particle").is_some()));
    let mut shaders = a.pkg.iter().flat_map(|p| &p.entries).filter(|e| e.name.ends_with(".frag") || e.name.ends_with(".vert"));
    let mouse = parallax(&j["general"]).is_some() || text.contains("cursor") || shaders.clone().any(|e| a.read(&e.name).is_some_and(|b| b.windows(9).any(|w| w == b"g_Pointer")));
    // shortcut: only packaged shaders are scanned, so an audio effect from WE's shared assets/ is missed; scan referenced effects if that shows up.
    let audio = text.contains("registerAudioBuffers") || shaders.any(|e| a.read(&e.name).is_some_and(|b| shader_reads_audio(&b, &text)));
    (sound, mouse, aspect, particles, audio)
}

/// WE's shared effects (shake, pulse) read audio only behind `#if AUDIOPROCESSING`, which the scene turns on per pass.
fn shader_reads_audio(src: &[u8], scene: &str) -> bool {
    let has = |s: &[u8], pat: &[u8]| s.windows(pat.len()).any(|w| w == pat);
    has(src, b"g_AudioSpectrum") && (!has(src, b"AUDIOPROCESSING") || scene.match_indices("\"AUDIOPROCESSING\"").any(|(i, m)| scene[i + m.len()..].trim_start().trim_start_matches(':').trim_start().starts_with(|c: char| c.is_ascii_digit() && c != '0')))
}

fn parallax(g: &Value) -> Option<[f32; 3]> {
    b(g.get("cameraparallax"), false).then(|| [f(g.get("cameraparallaxamount"), 0.5), f(g.get("cameraparallaxdelay"), 0.1), f(g.get("cameraparallaxmouseinfluence"), 0.5)])
}

/// `general.zoom` magnifies orthographic scenes about their center; WE ignores it in perspective scenes.
fn ortho_zoom(g: &Value) -> f32 {
    if g.get("orthogonalprojection").is_some_and(Value::is_object) { f(g.get("zoom"), 1.0) } else { 1.0 }
}

/// `general.camerashake`: [speed, amplitude, roughness], defaults from wallpaper64.exe's scene loader.
fn camera_shake(g: &Value) -> Option<[f32; 3]> {
    b(g.get("camerashake"), false).then(|| [f(g.get("camerashakespeed"), 3.0), f(g.get("camerashakeamplitude"), 0.5), f(g.get("camerashakeroughness"), 1.0)])
}

/// The bloom WE draws at this Post-processing level; defaults from `downsample_quarter_bloom` and wallpaper64.exe's scene constructor.
fn bloom(g: &Value, level: PostProcessing) -> Option<Bloom> {
    if level == PostProcessing::Disabled || !b(g.get("bloom"), false) {
        return None;
    }
    let tint = vec(g.get("bloomtint"), [1.0; 3]);
    let v = |k: &str, d: f32| f(g.get(k), d);
    Some(if level.is_hdr() && b(g.get("hdr"), false) {
        Bloom::Hdr(HdrBloom { strength: v("bloomhdrstrength", 2.0), threshold: v("bloomhdrthreshold", 1.0), feather: v("bloomhdrfeather", 0.1), scatter: v("bloomhdrscatter", 1.619), iterations: v("bloomhdriterations", 8.0) as u32, tint })
    } else {
        Bloom::Standard { strength: v("bloomstrength", 2.0), threshold: v("bloomthreshold", 0.65), tint }
    })
}

pub fn load_sounds(a: &Assets, overrides: &HashMap<String, Value>) -> Vec<Sound> {
    let Some(mut j) = a.json(&a.scene_file) else { return Vec::new() };
    let mut user_props = project_default_props(&a.dir);
    for (k, v) in overrides {
        user_props.insert(k.clone(), v.clone());
    }
    apply_user_props(&mut j, &user_props);
    let Some(objs) = j.get("objects").and_then(Value::as_array) else { return Vec::new() };
    let mut referenced = HashSet::new();
    for o in objs {
        referenced_layer_names(o, &mut referenced);
    }
    objs.iter()
        .filter(|o| {
            let name = o.get("name").and_then(Value::as_str).unwrap_or("");
            b(o.get("visible"), true) || script_of(o.get("visible")).is_some() || referenced.contains(name)
        })
        .filter_map(parse_sound)
        .collect()
}

pub fn load_with_props(a: &Assets, overrides: &HashMap<String, Value>, level: PostProcessing) -> Result<Scene, String> {
    let mut j = a.json(&a.scene_file).ok_or_else(|| format!("{} missing or not JSON", a.scene_file))?;
    let mut user_props = project_default_props(&a.dir);
    for (k, v) in overrides {
        user_props.insert(k.clone(), v.clone());
    }
    // the saved values in scene.json can be stale; the option values win, as in Wallpaper Engine
    apply_user_props(&mut j, &user_props);
    let scene_src = j.to_string();
    let g = j.get("general").cloned().unwrap_or(Value::Null);
    let ortho = g.get("orthogonalprojection");
    let is_ortho = ortho.is_some_and(Value::is_object);
    let width = f(ortho.and_then(|o| o.get("width")), 1920.0);
    let height = f(ortho.and_then(|o| o.get("height")), 1080.0);
    let fov = f(g.get("fov"), 50.0);
    let persp_fov = f(g.get("perspectiveoverridefov"), if is_ortho { 95.0 } else { fov });
    let clear_enabled = b(g.get("clearenabled"), true);
    let clear = vec(g.get("clearcolor"), [0.0; 3]);
    // a scene without `orthogonalprojection` is always 3D
    let camera = if is_ortho { j.get("camera").filter(|c| c.is_object()).and_then(|c| Camera::parse(Some(c))) } else { Camera::parse(j.get("camera")).or(Some(Camera::DEFAULT_3D)) };
    let global_animations = crate::camera_path::parse_global_animations(j.get("globalanimations"));
    let mut cam_budget = CameraPathBudget::new();
    let camera_paths = load_camera_paths(a, j.get("camera").and_then(|c| c.get("paths")), &mut cam_budget);
    // WE 2.8.42 scene constructor (`0x140179f40`) initializes general.camerafade (bit 2 of +0xe8) to true.
    let camera_fade = b(g.get("camerafade"), true);
    let scheme_color = {
        let raw = vec(user_props.get("schemecolor").or_else(|| g.get("schemecolor")), crate::camera_path::DEFAULT_FADE_TINT);
        std::array::from_fn(|i| if raw[i].is_finite() { raw[i].clamp(0.0, 1.0) } else { crate::camera_path::DEFAULT_FADE_TINT[i] })
    };
    let scene_3d = !is_ortho;
    let empty = vec![];
    let objs = j.get("objects").and_then(Value::as_array).unwrap_or(&empty);
    let mut referenced = HashSet::new();
    for o in objs {
        referenced_layer_names(o, &mut referenced);
    }
    let mut layers = vec![];
    let mut all_layers = vec![];
    let mut scripts = vec![];
    let mut timelines = vec![];
    let mut skipped = vec![];
    let particles = overrides.get("_particles").and_then(Value::as_bool).unwrap_or(true);
    let mut sounds = vec![];
    let mut lights = vec![];
    let mut cameras = vec![];
    for o in objs {
        let name = o.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let id = o.get("id").and_then(Value::as_i64).unwrap_or(-1);
        let parent = o.get("parent").and_then(Value::as_i64);
        let vis = b(o.get("visible"), true);
        let local_xf = local(o);
        let alpha = f(o.get("alpha"), 1.0);
        let color = vec(o.get("color"), [1.0; 3]);
        let obj_size = vec(o.get("size"), [0.0; 2]);
        let obj_text = o.get("text").map(|v| val(v).as_str().unwrap_or("").to_string());
        all_layers.push(LayerMeta {
            id,
            parent,
            name: name.clone(),
            visible: vis,
            alpha,
            color,
            xform: local_xf,
            size: obj_size,
            text: obj_text.clone(),
            depth: vec(o.get("parallaxDepth"), [0.0; 2]),
            solid: b(o.get("solid"), true),
        });

        // Keep sound and light objects on existing visibility semantics until their runtimes gate on `visible`.
        let is_sound_or_light = o.get("sound").is_some() || o.get("light").is_some();
        let is_camera = o.get("camera").is_some_and(|v| !v.is_null());
        let vis_track = if is_sound_or_light { None } else { Track::parse(ScriptTarget::Visible(id), o.get("visible"), &[vis as u8 as f32]) };
        let has_vis_anim = script_of(o.get("visible")).is_some() || vis_track.is_some();
        if !vis && !has_vis_anim && !referenced.contains(&name) && !is_camera {
            continue;
        }
        let world_xf = resolve(objs, o);
        let xf = &local_xf;
        timelines.extend(vis_track);
        for (target, key, base) in [
            (ScriptTarget::Alpha(id), "alpha", &[alpha][..]),
            (ScriptTarget::Color(id), "color", &color[..]),
            (ScriptTarget::Origin(id), "origin", &xf.origin[..]),
            (ScriptTarget::Scale(id), "scale", &xf.scale[..]),
            (ScriptTarget::Angles(id), "angles", &xf.angles[..]),
        ] {
            timelines.extend(Track::parse(target, o.get(key), base));
        }

        if let Some(img) = o.get("image").and_then(Value::as_str) {
            let Some(model) = a.json(img) else {
                skipped.push(("image (model missing)", name));
                continue;
            };
            let Some(mat) = model.get("material").and_then(Value::as_str).and_then(|m| material(a, m, &user_props)) else {
                skipped.push(("image (material missing)", name));
                continue;
            };
            let mut size = obj_size;
            if size == [0.0; 2] {
                size = [f(model.get("width"), 0.0), f(model.get("height"), 0.0)];
            }
            collect_layer_scripts(&mut scripts, id, o, alpha, color, &local_xf);
            let effects = parse_effects_scripts(a, &user_props, o, id, &scene_src, Some((&mut scripts, &mut timelines)));
            let anim_layers = parse_anim_layers(o, id, &mut scripts);
            let fullscreen = b(model.get("fullscreen"), false);
            let cast_shadow = b(o.get("castshadow"), false) && image_casts_shadow(a, &model, &mat);
            layers.push(Layer::Image(Image {
                id,
                parent,
                name,
                visible: vis,
                xform: world_xf,
                local_xform: local_xf,
                size,
                fullscreen,
                passthrough: b(model.get("passthrough"), false),
                solidlayer: b(model.get("solidlayer"), false),
                copy_background: b(o.get("copybackground"), false),
                alignment: o.get("alignment").and_then(Value::as_str).unwrap_or("center").into(),
                alpha,
                brightness: f(o.get("brightness"), 1.0),
                color,
                color_blend: o.get("colorBlendMode").and_then(|v| val(v).as_i64()).unwrap_or(0) as i32,
                material: mat,
                effects,
                puppet: model.get("puppet").and_then(Value::as_str).map(str::to_string),
                anim_layers,
                model: None,
                shape_quad: false,
                // a 3D scene has no 2D canvas: its layers sit in world space, seen through the scene camera
                perspective: b(o.get("perspective"), false) || (scene_3d && !fullscreen),
                cast_shadow,
            }));
        } else if let Some(txt) = obj_text {
            collect_layer_scripts(&mut scripts, id, o, alpha, color, &local_xf);
            collect_script(&mut scripts, ScriptTarget::Text(id), o.get("text"), ScriptVal::Str);
            let effects = parse_effects_scripts(a, &user_props, o, id, &scene_src, Some((&mut scripts, &mut timelines)));
            let halign = match o.get("horizontalalign").and_then(Value::as_str) {
                Some("left") => HAlign::Left,
                Some("right") => HAlign::Right,
                _ => HAlign::Center,
            };
            let valign = match o.get("verticalalign").and_then(Value::as_str) {
                Some("top") => VAlign::Top,
                Some("bottom") => VAlign::Bottom,
                _ => VAlign::Center,
            };
            let spec = TextSpec {
                font_path: o.get("font").and_then(Value::as_str).unwrap_or("").to_string(),
                point_size: f(o.get("pointsize"), 24.0),
                halign,
                valign,
                padding: vec(o.get("padding"), [32.0; 2]),
                limit_width: b(o.get("limitwidth"), false),
                max_width: f(o.get("maxwidth"), 500.0),
                max_rows: b(o.get("limitrows"), false).then(|| f(o.get("maxrows"), 1.0).max(1.0) as usize),
                ellipsis: b(o.get("limituseellipsis"), false),
                opaque_bg: b(o.get("opaquebackground"), false),
                bg_color: vec(o.get("backgroundcolor"), [0.0; 3]),
                block_align: b(o.get("blockalign"), false),
            };
            layers.push(Layer::Text(TextLayer {
                id,
                parent,
                name,
                visible: vis,
                xform: world_xf,
                local_xform: local_xf,
                anchor: o.get("anchor").and_then(|v| val(v).as_str()).unwrap_or("none").into(),
                alignment: o.get("alignment").and_then(Value::as_str).unwrap_or("center").into(),
                alpha,
                brightness: f(o.get("brightness"), 1.0),
                color,
                color_blend: o.get("colorBlendMode").and_then(|v| val(v).as_i64()).unwrap_or(0) as i32,
                material: Material {
                    shader: "genericimage2".into(),
                    refract: false,
                    refract_amount: 0.0,
                    blend: Blend::Translucent,
                    alpha_test: false,
                    overbright: 1.0,
                    depth_test: false,
                    depth_write: false,
                    cull: false,
                    textures: vec![],
                    combos: vec![("VERSION".into(), 2)],
                    constants: vec![],
                },
                effects,
                spec,
                text: txt,
                perspective: b(o.get("perspective"), false) || scene_3d,
            }));
        } else if let Some(p) = o.get("particle").and_then(Value::as_str) {
            if !particles {
                continue;
            }
            let Some(sys) = a.json(p) else {
                skipped.push(("particle (file missing)", name));
                continue;
            };
            collect_script(&mut scripts, ScriptTarget::Visible(id), o.get("visible"), ScriptVal::Bool);
            collect_script(&mut scripts, ScriptTarget::Origin(id), o.get("origin"), ScriptVal::Vec3(local_xf.origin));
            collect_script(&mut scripts, ScriptTarget::Scale(id), o.get("scale"), ScriptVal::Vec3(local_xf.scale));
            collect_script(&mut scripts, ScriptTarget::Angles(id), o.get("angles"), ScriptVal::Vec3(local_xf.angles));
            collect_const_scripts(&mut scripts, &mut timelines, o.get("instanceoverride"), id, INSTANCE_PASS, 0);
            let mat = sys.get("material").and_then(Value::as_str).and_then(|m| material(a, m, &user_props));
            let mut ancestors = vec![norm_asset_path(p)];
            let children = load_particle_children(a, &sys, &user_props, &mut ancestors);
            layers.push(Layer::Particles(Particles {
                id,
                parent,
                name,
                visible: vis,
                xform: world_xf,
                local_xform: local_xf,
                system: sys,
                material: mat,
                children,
                over: o.get("instanceoverride").cloned().unwrap_or(Value::Null),
            }));
        } else if o.get("sound").is_some() {
            sounds.extend(parse_sound(o));
        } else if o.get("light").is_some() {
            match parse_light(o, &world_xf, id) {
                Some(mut l) => {
                    if is_ortho {
                        // wallpaper64.exe 0x14025d9c1, for scenes with an orthographic camera
                        l.near = 1.0;
                    }
                    if !vis && !has_vis_anim {
                        // off until a script shows it, which takes its colour from the script's copy
                        l.color = [0.0; 3];
                    }
                    collect_script(&mut scripts, ScriptTarget::Color(id), o.get("color"), ScriptVal::Vec3(color));
                    lights.push(l);
                }
                None => skipped.push(("light", name)),
            }
        } else if let Some(path) = o.get("model").and_then(Value::as_str) {
            let Some(meshes) = a.read(path).and_then(|raw| crate::mdl::parse(&raw).ok()).map(|mut m| crate::mdl::usable_meshes(&mut m)).filter(|v| !v.is_empty()) else {
                skipped.push(("model (no usable mesh)", name));
                continue;
            };
            let any_skinned = meshes.iter().any(|m| !m.verts.is_empty());
            let resolved = meshes.iter().find_map(|m| {
                let mp = m.materials.first().map(String::as_str).unwrap_or(m.material.as_str());
                let mat = material(a, mp, &user_props)?;
                let mut pass = a.json(mp).and_then(|j| j.get("passes")?.get(0).cloned()).unwrap_or(Value::Null);
                apply_user_props(&mut pass, &user_props);
                Some((mat, pass))
            });
            let Some((mat, pass)) = resolved else {
                skipped.push(("model (material missing)", name));
                continue;
            };
            // WE 2.8.42 defaults depthtest and depthwrite to enabled on 3D models (wallpaper64.exe 0x140151680 / 0x140158024).
            let enabled = |k: &str| pass.get(k).and_then(Value::as_str) != Some("disabled");
            collect_script(&mut scripts, ScriptTarget::Visible(id), o.get("visible"), ScriptVal::Bool);
            collect_script(&mut scripts, ScriptTarget::Origin(id), o.get("origin"), ScriptVal::Vec3(local_xf.origin));
            collect_script(&mut scripts, ScriptTarget::Scale(id), o.get("scale"), ScriptVal::Vec3(local_xf.scale));
            collect_script(&mut scripts, ScriptTarget::Angles(id), o.get("angles"), ScriptVal::Vec3(local_xf.angles));
            collect_const_scripts(&mut scripts, &mut timelines, pass.get("constantshadervalues"), id, MATERIAL_PASS, 0);
            let anim_layers = if any_skinned { parse_anim_layers(o, id, &mut scripts) } else { vec![] };
            layers.push(Layer::Image(Image {
                id,
                parent,
                name,
                visible: vis,
                xform: world_xf,
                local_xform: local_xf,
                size: [0.0; 2],
                fullscreen: false,
                passthrough: false,
                solidlayer: false,
                copy_background: false,
                alignment: "center".into(),
                alpha,
                brightness: f(o.get("brightness"), 1.0),
                color,
                color_blend: 0,
                material: mat,
                effects: vec![],
                puppet: None,
                anim_layers,
                model: Some(Model {
                    mesh: ModelMesh::File(path.into()),
                    depth_test: enabled("depthtest"),
                    depth_write: enabled("depthwrite"),
                    cull: pass.get("cullmode").and_then(Value::as_str) != Some("nocull"),
                    cast_shadow: b(o.get("castshadow"), false),
                }),
                shape_quad: false,
                // a 3D scene draws every model through its own camera, `perspective` or not
                perspective: scene_3d || b(o.get("perspective"), false),
                cast_shadow: false,
            }));
        } else if let Some(shape) = o.get("shape").and_then(Value::as_str) {
            if shape != "quad" {
                skipped.push(("shape (unsupported)", name));
                continue;
            }
            collect_layer_scripts(&mut scripts, id, o, alpha, color, &local_xf);
            let mut effects = parse_effects_scripts(a, &user_props, o, id, &scene_src, Some((&mut scripts, &mut timelines)));
            // WE ShapeLayer forces DIRECTDRAW=1 on every effect pass (presets omit it).
            for fx in &mut effects {
                for ep in &mut fx.passes {
                    ep.combos.retain(|(k, _)| !k.eq_ignore_ascii_case("DIRECTDRAW"));
                    ep.combos.push(("DIRECTDRAW".into(), 1));
                }
            }
            layers.push(Layer::Image(Image {
                id,
                parent,
                name,
                visible: vis,
                xform: world_xf,
                local_xform: local_xf,
                size: [height, height],
                fullscreen: false,
                passthrough: false,
                solidlayer: false,
                copy_background: false,
                alignment: "center".into(),
                alpha,
                brightness: f(o.get("brightness"), 1.0),
                color,
                color_blend: 0,
                material: Material {
                    shader: String::new(),
                    refract: false,
                    refract_amount: 0.0,
                    blend: Blend::Additive,
                    alpha_test: false,
                    overbright: 1.0,
                    depth_test: false,
                    depth_write: false,
                    cull: false,
                    textures: vec![],
                    combos: vec![],
                    constants: vec![],
                },
                effects,
                puppet: None,
                anim_layers: vec![],
                model: None,
                shape_quad: true,
                perspective: b(o.get("perspective"), false),
                cast_shadow: false,
            }));
        } else if let Some(cam_val) = o.get("camera").filter(|v| !v.is_null()) {
            collect_layer_scripts(&mut scripts, id, o, alpha, color, &local_xf);
            if cameras.len() < crate::camera_path::MAX_PATHS {
                let mut file_json = cam_val
                    .as_str()
                    .filter(|p| is_safe_asset_path(p))
                    .and_then(|p| a.json(p));
                if let Some(ref mut fj) = file_json {
                    apply_user_props(fj, &user_props);
                }
                let field = |k: &str| o.get(k).or_else(|| file_json.as_ref().and_then(|j| j.get(k)));
                let raw_fov = f(field("fov"), fov);
                let cam_fov = if raw_fov.is_finite() { raw_fov.clamp(1.0, 179.0) } else { fov.clamp(1.0, 179.0) };
                let raw_zoom = f(field("zoom"), 1.0);
                let cam_zoom = if raw_zoom.is_finite() && raw_zoom > 0.0 { raw_zoom } else { 1.0 };
                let config = crate::camera_path::CameraQueueConfig {
                    mode: crate::camera_path::QueueMode::parse(field("queuemode").map(val).and_then(Value::as_str)),
                    repeat_sequence: b(field("repeatsequence"), true),
                    disable_after_completion: b(field("disableaftercompletion"), false),
                    background_play: b(field("backgroundplay"), true),
                };
                for (target, key, base) in [(ScriptTarget::Fov(id), "fov", cam_fov), (ScriptTarget::Zoom(id), "zoom", cam_zoom)] {
                    collect_script(&mut scripts, target.clone(), field(key), ScriptVal::Num(base));
                    timelines.extend(Track::parse(target, field(key), &[base]));
                }
                let mut paths = vec![];
                if let Some(path) = o.get("path").and_then(Value::as_str).filter(|p| is_safe_asset_path(p)) {
                    if !cam_budget.layer_cache.contains_key(path) {
                        let parsed = a.json(path).map_or_else(Vec::new, |j| crate::camera_path::parse_layer_path_file(&j, &global_animations));
                        cam_budget.layer_cache.insert(path.to_string(), parsed);
                    }
                    let parsed = cam_budget.layer_cache[path].clone();
                    cam_budget.take(&parsed, &mut paths);
                }
                cameras.push(CameraLayer { id, parent, visible: vis, fov: cam_fov, zoom: cam_zoom, config, paths, xform: local_xf });
            }
        } else if !["image", "model", "particle", "shape"].iter().any(|k| o.get(*k).is_some()) {
            // a transform layer draws nothing, but its scripts run and move the layers parented to it
            collect_layer_scripts(&mut scripts, id, o, alpha, color, &local_xf);
        }
    }
    let casters = layers.iter().any(|l| matches!(l, Layer::Image(i) if i.cast_shadow || i.model.as_ref().is_some_and(|m| m.cast_shadow)));
    limit_shadows(&mut lights, casters);
    let (ambient, skylight) = (vec(g.get("ambientcolor"), [0.3; 3]), vec(g.get("skylightcolor"), [0.3; 3]));
    let (nearz, farz) = clip_planes(&g);
    Ok(Scene { width, height, fov, persp_fov, ortho: is_ortho, clear, clear_enabled, layers, all_layers, scripts, timelines, user_props, skipped, sounds, parallax: parallax(&g), lights, ambient, skylight, bloom: bloom(&g, level), camera_shake: camera_shake(&g), zoom: ortho_zoom(&g), camera, camera_paths, camera_fade, scheme_color, cameras, global_animations, nearz, farz })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn system_user_textures_replace_pass_textures() {
        let p = json!({"textures": [null, "cover", "cover"], "usertextures": [null, {"name": "$mediaPreviousThumbnail", "type": "system"}, {"name": "$mediaThumbnail", "type": "system"}]});
        assert_eq!(pass_textures(&p), ["", "$mediaPreviousThumbnail", "$mediaThumbnail"]);
        assert_eq!(pass_textures(&json!({"textures": ["a"], "usertextures": [{"name": "$unknown", "type": "system"}]})), ["a"]);
    }

    #[test]
    fn audio_counts_only_when_the_shader_reads_it_unconditionally_or_the_combo_is_on() {
        let gated = b"#if AUDIOPROCESSING\nuniform float g_AudioSpectrum16Left[16];\n#endif";
        assert!(shader_reads_audio(b"uniform float g_AudioSpectrum64Left[64];", r#"{}"#));
        assert!(!shader_reads_audio(gated, r#"{"combos":{"AUDIOPROCESSING":0}}"#));
        assert!(!shader_reads_audio(gated, r#"{"effects":[{"file":"effects/shake/effect.json"}]}"#));
        assert!(shader_reads_audio(gated, r#"{"combos":{"AUDIOPROCESSING" : 3}}"#));
        assert!(!shader_reads_audio(b"uniform vec2 g_Pointer;", "{}"));
    }

    #[test]
    fn perspective_models_load_as_mesh_layers_with_their_scripts() {
        let dir = std::env::temp_dir().join("rust_lwpe_models");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::create_dir_all(dir.join("materials")).unwrap();
        std::fs::write(dir.join("models/m.mdl"), crate::mdl::static_mdl_bytes("materials/m.json")).unwrap();
        std::fs::write(dir.join("materials/m.json"), r#"{"passes":[{"shader":"chroma4","depthtest":"enabled","constantshadervalues":{"tintback":{"script":"export function update(v){return v;}","value":"1 1 1"}}}]}"#).unwrap();
        std::fs::write(
            dir.join("scene.json"),
            r#"{"general":{"orthogonalprojection":{"width":1920,"height":1080}},"objects":[
                {"id":1,"name":"ball","model":"models/m.mdl","perspective":true,"origin":"1 2 -3","angles":{"script":"export function update(v){return v;}","value":"0 0 0"}},
                {"id":2,"name":"flat","model":"models/m.mdl"}]}"#,
        )
        .unwrap();
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let [Layer::Image(img), Layer::Image(flat)] = &sc.layers[..] else { panic!("two model layers expected") };
        assert_eq!((img.name.as_str(), img.model.as_ref().map(|m| &m.mesh), img.material.shader.as_str()), ("ball", Some(&ModelMesh::File("models/m.mdl".into())), "chroma4"));
        assert_eq!(img.xform.origin, [1.0, 2.0, -3.0]);
        let m = img.model.as_ref().unwrap();
        assert_eq!((m.depth_test, m.depth_write, m.cull), (true, true, true));
        // in a 2D scene only `perspective` picks the perspective camera; without it the model keeps the 2D one
        assert_eq!((img.perspective, flat.perspective, flat.model.is_some()), (true, false, true));
        assert_eq!(sc.skipped, []);
        assert!(sc.scripts.iter().any(|s| s.target == ScriptTarget::Angles(1)));
        assert!(sc.scripts.iter().any(|s| s.target == ScriptTarget::FxConst { obj_id: 1, fx_idx: MATERIAL_PASS, pass_idx: 0, name: "tintback".into() }));
    }

    #[test]
    fn lights_cast_shadows_only_onto_scenes_with_a_caster() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_shadows_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::create_dir_all(dir.join("materials")).unwrap();
        std::fs::write(dir.join("models/m.mdl"), crate::mdl::static_mdl_bytes("materials/m.json")).unwrap();
        std::fs::write(dir.join("materials/m.json"), r#"{"passes":[{"shader":"generic4","depthtest":"enabled"}]}"#).unwrap();
        let lights = |caster: bool| {
            std::fs::write(
                dir.join("scene.json"),
                format!(
                    r#"{{"objects":[
                    {{"id":1,"name":"plain","light":"lspot","castshadow":false}},
                    {{"id":2,"name":"tube","light":"ltube","castshadow":true}},
                    {{"id":3,"name":"spot","light":"lspot","castshadow":true}},
                    {{"id":5,"name":"sun","light":"ldirectional","castshadow":true}},
                    {{"id":6,"name":"lamp","light":"lpoint","castshadow":true}},
                    {{"id":7,"name":"dim","light":"lpoint"}},
                    {{"id":4,"name":"ball","model":"models/m.mdl","perspective":true,"castshadow":{caster}}}]}}"#
                ),
            )
            .unwrap();
            let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
            let Layer::Image(img) = &sc.layers[0] else { panic!("model layer expected") };
            assert_eq!(img.model.as_ref().map(|m| m.cast_shadow), Some(caster));
            sc.lights.iter().map(|l| (l.id, l.shadow)).collect::<Vec<_>>()
        };
        // shadowed lights come first, as each kind's shadow loop reads its arrays from 0; WE's tube lights have no shadow variant
        assert_eq!(lights(true), [(3, true), (5, true), (6, true), (1, false), (2, false), (7, false)]);
        // without a caster the atlas would stay empty and every pixel lit, so the lights keep the plain shader
        assert_eq!(lights(false).iter().filter(|l| l.1).count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One skinned triangle, on one bone when `skeleton`.
    fn puppet_mdl_bytes(skeleton: bool) -> Vec<u8> {
        let ints = |v: &[u32]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        let vert: Vec<u8> = [[0u8; 56].to_vec(), [1.0f32, 0.0, 0.0, 0.0, 0.5, 0.5].iter().flat_map(|v| v.to_le_bytes()).collect()].concat();
        let mut m = [b"MDLV0014\0".to_vec(), ints(&[0x180_000f, 1, 1]), b"materials/p.json\0".to_vec(), ints(&[0, 0x180_000f, 240])].concat();
        m.extend([vert.clone(), vert.clone(), vert, ints(&[6]), vec![0, 0, 1, 0, 2, 0]].concat());
        if skeleton {
            let bone = [ints(&[1]), b"root\0".to_vec(), ints(&[0, u32::MAX, 0]), b"\0".to_vec()].concat();
            let end = m.len() + 9 + 4 + bone.len();
            m.extend([b"MDLS0001\0".to_vec(), ints(&[end as u32]), bone].concat());
        }
        m
    }


    #[test]
    fn skinned_models_load_with_their_animation_layers() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_skinned_model_{}", std::process::id()));
        for d in ["models", "materials"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let write = |f: &str, b: &[u8]| std::fs::write(dir.join(f), b).unwrap();
        let whole = puppet_mdl_bytes(true);
        write("models/s.mdl", &whole);
        write("models/cut.mdl", &whole[..60]);
        // the last index of the only triangle names a vertex the file does not have
        let at = whole.windows(6).position(|w| w == [0, 0, 1, 0, 2, 0]).unwrap();
        let mut stray = whole.clone();
        stray[at + 4] = 3;
        write("models/stray.mdl", &stray);
        write("materials/p.json", br#"{"passes":[{"shader":"generic4","depthtest":"enabled","depthwrite":"enabled"}]}"#);
        write(
            "scene.json",
            br#"{"general":{"orthogonalprojection":{"width":1920,"height":1080}},"objects":[
                {"id":1,"name":"walker","model":"models/s.mdl","castshadow":true,"animationlayers":[
                    {"animation":7,"rate":{"script":"export function update(v){return v;}","value":2},"blend":0.5,"additive":true}]},
                {"id":2,"name":"deep","model":"models/s.mdl","perspective":true},
                {"id":3,"name":"cut","model":"models/cut.mdl"},
                {"id":4,"name":"stray","model":"models/stray.mdl"},
                {"id":5,"name":"spot","light":"lspot","castshadow":true}]}"#,
        );
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let [Layer::Image(walker), Layer::Image(deep)] = &sc.layers[..] else { panic!("two model layers expected, skipped {:?}", sc.skipped) };
        assert_eq!((walker.perspective, deep.perspective), (false, true));
        let m = walker.model.as_ref().unwrap();
        assert_eq!((&m.mesh, m.depth_test, m.depth_write), (&ModelMesh::File("models/s.mdl".into()), true, true));
        assert!(walker.puppet.is_none(), "a model, not a puppet image layer");
        let [al] = &walker.anim_layers[..] else { panic!("one animation layer expected") };
        assert_eq!((al.anim_id, al.rate, al.blend, al.additive, al.visible), (7, 2.0, 0.5, true, true));
        assert!(sc.scripts.iter().any(|s| s.target == ScriptTarget::AnimRate { obj_id: 1, anim_idx: 0 }));
        assert_eq!(sc.skipped, [("model (no usable mesh)", "cut".to_string()), ("model (no usable mesh)", "stray".to_string())]);
        // skinned models now cast shadows, so the spot light gets a shadow atlas tile
        assert!(m.cast_shadow && sc.lights[0].shadow);
    }

    #[test]
    fn only_skinned_genericimage4_puppets_cast_image_shadows() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_image_shadows_{}", std::process::id()));
        for d in ["models", "materials"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let write = |f: &str, b: &[u8]| std::fs::write(dir.join(f), b).unwrap();
        write("models/p.mdl", &puppet_mdl_bytes(true));
        write("models/boneless.mdl", &puppet_mdl_bytes(false));
        write("models/broken.mdl", &puppet_mdl_bytes(true)[..60]);
        for (name, body) in [
            ("puppet", json!({"material": "materials/p.json", "puppet": "models/p.mdl"})),
            ("quad", json!({"material": "materials/p.json"})),
            ("oldshader", json!({"material": "materials/old.json", "puppet": "models/p.mdl"})),
            ("untextured", json!({"material": "materials/bare.json", "puppet": "models/p.mdl"})),
            ("boneless", json!({"material": "materials/p.json", "puppet": "models/boneless.mdl"})),
            ("broken", json!({"material": "materials/p.json", "puppet": "models/broken.mdl"})),
            ("missing", json!({"material": "materials/p.json", "puppet": "models/none.mdl"})),
            ("fullscreen", json!({"material": "materials/p.json", "puppet": "models/p.mdl", "fullscreen": true})),
            ("passthrough", json!({"material": "materials/p.json", "puppet": "models/p.mdl", "passthrough": true})),
            ("projectlayer", json!({"material": "materials/p.json", "puppet": "models/p.mdl", "projectlayer": true})),
        ] {
            write(&format!("models/{name}.json"), body.to_string().as_bytes());
        }
        write("materials/p.json", br#"{"passes":[{"shader":"genericimage4","textures":["p"]}]}"#);
        write("materials/old.json", br#"{"passes":[{"shader":"genericimage2","textures":["p"]}]}"#);
        write("materials/bare.json", br#"{"passes":[{"shader":"genericimage4"}]}"#);
        // whether the layer casts, and whether the light keeps its shadow map
        let casts = |image: &str, ortho: bool, extra: Value| {
            let mut o = json!({"id": 1, "name": "l", "image": format!("models/{image}.json")});
            o.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let mut sc = json!({"objects": [{"id": 2, "name": "spot", "light": "lspot", "castshadow": true}, o]});
            if ortho {
                sc["general"] = json!({"orthogonalprojection": {"width": 1920, "height": 1080}});
            }
            write("scene.json", sc.to_string().as_bytes());
            let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
            assert_eq!(sc.ortho, ortho);
            let Layer::Image(img) = &sc.layers[0] else { panic!("image layer expected") };
            (img.cast_shadow, sc.lights[0].shadow)
        };
        for ortho in [true, false] {
            for perspective in [true, false] {
                let on = casts("puppet", ortho, json!({"castshadow": true, "perspective": perspective}));
                assert_eq!(on, (true, true), "ortho {ortho}, perspective {perspective}");
            }
        }
        assert_eq!(casts("puppet", true, json!({"castshadow": {"user": "s", "value": true}})), (true, true));
        // no caster leaves the light without a shadow map, so the scene gets no atlas
        assert_eq!(casts("puppet", true, json!({"castshadow": false})), (false, false));
        assert_eq!(casts("puppet", true, json!({})), (false, false), "off when missing");
        for image in ["quad", "oldshader", "untextured", "boneless", "broken", "missing", "fullscreen", "passthrough", "projectlayer"] {
            assert_eq!(casts(image, true, json!({"castshadow": true})), (false, false), "{image}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn light_shadow_ranges_take_wallpaper_engine_defaults_and_survive_broken_values() {
        let light = |o: Value| parse_light(&o, &Xform { origin: [0.0; 3], scale: [1.0; 3], angle: 0.0, angles: [0.0; 3] }, 1).unwrap();
        let sun = light(json!({"light": "ldirectional", "castshadow": true}));
        assert_eq!((sun.shadow, sun.cascades), (true, [3.0, 10.0, 100.0]));
        let sun = light(json!({"light": "ldirectional", "cascadedistance0": 5.0, "cascadedistance1": 50, "cascadedistance2": "500"}));
        assert_eq!((sun.shadow, sun.cascades), (false, [5.0, 50.0, 500.0]));
        let bad = light(json!({"light": "ldirectional", "cascadedistance0": 0, "cascadedistance1": "nan", "cascadedistance2": 1e300}));
        assert!(bad.cascades.iter().all(|c| c.is_finite() && *c > 0.0), "{:?}", bad.cascades);
        let inv = light(json!({"light": "ldirectional", "cascadedistance0": 100, "cascadedistance1": 10, "cascadedistance2": 3}));
        assert_eq!(inv.cascades, [100.0, 100.0, 100.0]);
        // a point light's near plane is its source size, at least 0.05; other lights ignore the size
        assert_eq!(light(json!({"light": "lpoint"})).near, 0.05);
        assert_eq!(light(json!({"light": "lpoint", "lightsourcesize": 2.5})).near, 2.5);
        assert_eq!(light(json!({"light": "lspot", "lightsourcesize": 2.5})).near, 0.05);
        for (v, want) in [(json!(-3), 0.05), (json!("nan"), 0.05), (json!(1e300), 1e6)] {
            assert_eq!(light(json!({"light": "lpoint", "lightsourcesize": v})).near, want);
        }
        // every kind has a penumbra, 1 when the scene leaves it out (wallpaper64.exe 2.9.74 0x14028da54)
        for kind in ["lpoint", "lspot", "ldirectional"] {
            assert_eq!(light(json!({"light": kind})).penumbra, 1.0);
            for (v, want) in [(json!(0), 0.0), (json!("2.5"), 2.5), (json!(-3), 0.0), (json!("nan"), 0.0), (json!("inf"), 1e6), (json!(1e300), 1e6)] {
                assert_eq!(light(json!({"light": kind, "penumbra": v})).penumbra, want);
            }
        }
        assert!(light(json!({"light": "lpoint", "castshadow": true})).shadow);
        assert!(!light(json!({"light": "ltube", "castshadow": true})).shadow);
    }

    #[test]
    fn at_most_three_lights_of_a_kind_cast_shadows() {
        let mut lights: Vec<Light> = ["lpoint", "lspot", "ldirectional"]
            .iter()
            .flat_map(|k| (0..1000).map(move |i| (k, i)))
            .map(|(k, i)| parse_light(&json!({"light": k, "castshadow": true}), &Xform { origin: [0.0; 3], scale: [1.0; 3], angle: 0.0, angles: [0.0; 3] }, i).unwrap())
            .collect();
        limit_shadows(&mut lights, true);
        for kind in [LightKind::Point, LightKind::Spot, LightKind::Directional] {
            let ids: Vec<i64> = lights.iter().filter(|l| l.kind == kind && l.shadow).map(|l| l.id).collect();
            assert_eq!(ids, [0, 1, 2], "{kind:?}");
        }
        assert_eq!(lights.len(), 3000);
        assert!(lights[..9].iter().all(|l| l.shadow));
    }

    fn light_at_origin(o: Value, id: i64) -> Light {
        parse_light(&o, &Xform { origin: [0.0; 3], scale: [1.0; 3], angle: 0.0, angles: [0.0; 3] }, id).unwrap()
    }

    #[test]
    fn only_spot_lights_with_usecookie_project_a_texture() {
        let cookie = |o: Value| light_at_origin(o, 1).cookie;
        let own = json!({"light": "lspot", "usecookie": true, "cookie": "cookie/window"});
        assert_eq!(cookie(own.clone()).as_deref(), Some("cookie/window"));
        for (key, v) in [("usecookie", json!({"user": "c", "value": true})), ("cookie", json!({"user": "t", "value": "cookie/window"}))] {
            let mut o = own.clone();
            o[key] = v;
            assert_eq!(cookie(o).as_deref(), Some("cookie/window"), "user-bound {key}");
        }
        assert_eq!(cookie(json!({"light": "lspot", "cookie": "cookie/window"})), None, "off when missing");
        assert_eq!(cookie(json!({"light": "lspot", "usecookie": false, "cookie": "cookie/window"})), None);
        for kind in ["lpoint", "ltube", "ldirectional"] {
            assert_eq!(cookie(json!({"light": kind, "usecookie": true, "cookie": "cookie/window"})), None, "{kind}");
        }
        for missing in [Value::Null, json!(""), json!(3)] {
            assert_eq!(cookie(json!({"light": "lspot", "usecookie": true, "cookie": missing})).as_deref(), Some(DEFAULT_COOKIE), "{missing}");
        }
        assert_eq!(cookie(json!({"light": "lspot", "usecookie": true})).as_deref(), Some(DEFAULT_COOKIE));
    }

    #[test]
    fn one_spot_light_keeps_its_cookie_and_spot_lights_sort_as_the_shader_loops_do() {
        let spot = |id: i64, shadow: bool, cookie: bool| light_at_origin(json!({"light": "lspot", "castshadow": shadow, "usecookie": cookie}), id);
        let order = |mut lights: Vec<Light>, casters: bool| {
            limit_shadows(&mut lights, casters);
            lights.iter().map(|l| (l.id, l.shadow, l.cookie.is_some())).collect::<Vec<_>>()
        };
        let plain_shadow_cookie = || vec![spot(1, false, false), spot(2, true, false), spot(3, false, true), spot(4, true, true)];
        // the first cookie light in scene order wins, the others turn into normal lights
        assert_eq!(order(plain_shadow_cookie(), true), [(3, false, true), (2, true, false), (4, true, false), (1, false, false)]);
        let mut lights = plain_shadow_cookie();
        lights.swap(2, 3);
        assert_eq!(order(lights.clone(), true), [(4, true, true), (2, true, false), (1, false, false), (3, false, false)]);
        // without a caster the cookie stays and its shadow goes
        assert_eq!(order(lights, false), [(4, false, true), (1, false, false), (2, false, false), (3, false, false)]);
        assert_eq!(order((0..1000).map(|i| spot(i, true, true)).collect(), true).iter().filter(|l| l.2).count(), 1);
    }

    #[test]
    fn cookie_paths_stay_inside_the_wallpaper_and_assets() {
        let root = std::env::temp_dir().join(format!("rust_lwpe_cookie_{}", std::process::id()));
        let wallpaper = root.join("wallpaper");
        std::fs::create_dir_all(wallpaper.join("materials/cookie")).unwrap();
        std::fs::write(wallpaper.join("materials/cookie/window.tex"), b"inside").unwrap();
        std::fs::write(root.join("secret.tex"), b"outside").unwrap();
        let a = Assets::open(&wallpaper, None).unwrap();
        let read = |cookie: &str| {
            let name = light_at_origin(json!({"light": "lspot", "usecookie": true, "cookie": cookie}), 1).cookie.unwrap();
            a.read(&tex_path(&name))
        };
        let absolute = root.join("secret").to_str().unwrap().to_string();
        assert_eq!(read("cookie/window").as_deref(), Some(&b"inside"[..]));
        for escape in ["../../secret", "cookie/../../../secret", absolute.as_str()] {
            assert_eq!(read(escape), None, "{escape}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scene_camera_parses_eye_center_up_and_rejects_broken_values() {
        let cam = |v: Value| Camera::parse(Some(&v));
        assert_eq!(cam(json!({"center": "0 0 -1", "eye": "0 0 0", "up": "0 1 0"})), Some(Camera { eye: [0.0; 3], center: [0.0, 0.0, -1.0], up: [0.0, 1.0, 0.0] }));
        // user-property wrapped values resolve like every other scene value
        assert_eq!(cam(json!({"center": {"value": "1 2 3"}, "eye": "1 2 4", "up": "0 1 0"})).map(|c| c.center), Some([1.0, 2.0, 3.0]));
        // each part that is missing or not a string keeps its own default
        let d = Camera::DEFAULT_3D;
        assert_eq!((d.eye, d.center, d.up), ([2.0; 3], [0.0; 3], [0.0, 1.0, 0.0]));
        for v in [json!(null), json!({}), json!([]), json!({"eye": null, "center": 3, "up": [1, 0, 0]})] {
            assert_eq!(cam(v.clone()), Some(d), "{v}");
        }
        assert_eq!(Camera::parse(None), Some(d));
        assert_eq!(cam(json!({"eye": "0 0 9"})), Some(Camera { eye: [0.0, 0.0, 9.0], ..d }));
        assert_eq!(cam(json!({"center": "1 0 0"})), Some(Camera { center: [1.0, 0.0, 0.0], ..d }));
        assert_eq!(cam(json!({"up": "1 0 0"})), Some(Camera { up: [1.0, 0.0, 0.0], ..d }));
        assert_eq!(cam(json!({"center": "0 1", "eye": "3", "up": "0 1 0"})), Some(Camera { eye: [3.0, 0.0, 0.0], center: [0.0, 1.0, 0.0], ..d }), "missing numbers are 0");
        assert_eq!(cam(json!({"center": "0 0 NaN", "eye": "0 0 0", "up": "0 1 0"})), None);
        assert_eq!(cam(json!({"center": "0 0 -1", "eye": "0 0 inf", "up": "0 1 0"})), None);
        assert_eq!(cam(json!({"center": "1 2 3", "eye": "1 2 3", "up": "0 1 0"})), None, "eye on the center");
        assert_eq!(cam(json!({"center": "0 0 -1", "eye": "0 0 0", "up": "0 0 0"})), None, "zero up");
        assert_eq!(cam(json!({"center": "0 0 -1", "eye": "0 0 0", "up": "0 0 5"})), None, "up along the view");
        assert_eq!(cam(json!({"center": "0 0 -1", "eye": "0 0 0", "up": "0 0 -2"})), None, "up against the view");
        assert_eq!(Camera::new([0.0; 3], [3e38, 0.0, 0.0], [0.0, 1.0, 0.0]), None, "length overflows f32");
        assert!(Camera::new([0.0; 3], [0.0, 0.0, -1.0], [0.3, 1.0, 0.2]).is_some(), "a tilted up is fine");
    }

    #[test]
    fn shadow_quality_reads_wallpaper_engines_names() {
        let q = |v: Value| ShadowQuality::parse(Some(&v));
        assert_eq!(["disabled", "low", "medium", "high", "ultra"].map(|n| q(json!(n)) as i32), [0, 1, 2, 3, 4]);
        assert_eq!([q(json!("off")), q(json!(4)), ShadowQuality::parse(None)], [ShadowQuality::Medium; 3]);
    }

    #[test]
    fn volumetrics_quality_reads_wallpaper_engines_names() {
        let q = |v: Value| VolumetricsQuality::parse(Some(&v));
        assert_eq!(["disabled", "low", "medium", "high", "ultra"].map(|n| q(json!(n)) as i32), [0, 1, 2, 3, 4]);
        assert_eq!([q(json!("off")), q(json!(4)), VolumetricsQuality::parse(None)], [VolumetricsQuality::Medium; 3]);
    }

    #[test]
    fn lights_read_their_volume_and_default_like_wallpaper_engine() {
        assert_eq!(light_at_origin(json!({"light": "lpoint"}), 1).volume, Volume { cast: false, density: 2.0, scattering: 0.5, exponent: 1.0, distance: 100.0 });
        let set = json!({"light": "lspot", "castvolumetrics": {"value": true}, "density": 3, "volumetricsscattering": 1.5, "volumetricsexponent": 4, "distance": 60});
        assert_eq!(light_at_origin(set, 1).volume, Volume { cast: true, density: 3.0, scattering: 1.5, exponent: 4.0, distance: 60.0 });
        let bad = light_at_origin(json!({"light": "lspot", "density": -1, "volumetricsexponent": 1e9}), 1).volume;
        assert_eq!((bad.density, bad.exponent), (0.0, 1e4));
    }

    #[test]
    fn ssao_quality_reads_we_2_9_74_levels_and_disables_low_or_unknown() {
        let q = |v: Value| SsaoQuality::parse(Some(&v));
        assert_eq!(SsaoQuality::default(), SsaoQuality::Disabled);
        assert_eq!(["disabled", "medium", "high", "ultra"].map(|n| q(json!(n)).combo_value()), [0, 2, 3, 4]);
        assert_eq!(
            [q(json!("low")), q(json!("off")), q(json!("HIGH")), q(json!(4)), SsaoQuality::parse(None)],
            [SsaoQuality::Disabled; 5]
        );
        assert!(!SsaoQuality::Disabled.enabled() && !SsaoQuality::Disabled.uses_normals());
        assert!(SsaoQuality::Medium.enabled() && !SsaoQuality::Medium.uses_normals());
        assert!(SsaoQuality::High.enabled() && !SsaoQuality::High.uses_normals());
        assert!(SsaoQuality::Ultra.enabled() && SsaoQuality::Ultra.uses_normals());
    }

    #[test]
    fn clip_planes_read_nearz_farz_and_keep_far_beyond_near() {
        let (n, fr) = clip_planes(&json!({"nearz": 0.050000001, "farz": 5000.0}));
        assert!((n - 0.05).abs() < 1e-7 && fr == 5000.0, "{n} {fr}");
        assert_eq!(clip_planes(&Value::Null), (0.1, 10000.0));
        assert_eq!(clip_planes(&json!({"nearz": "nan", "farz": "inf"})), (0.1, 10000.0));
        assert_eq!(clip_planes(&json!({"nearz": 0.0, "farz": -3.0})), (0.1, 10000.0));
        assert_eq!(clip_planes(&json!({"nearz": 1e-9})).0, 1e-4);
        assert_eq!(clip_planes(&json!({"nearz": 5.0, "farz": 5.0})), (5.0, 10000.0));
        assert_eq!(clip_planes(&json!({"nearz": 20000.0, "farz": 100.0})), (20000.0, 40000.0));
        assert_eq!(clip_planes(&json!({"nearz": 1.0, "farz": 1e30})), (1.0, 1.0e7));
        let (n, fr) = clip_planes(&json!({"nearz": 1e30, "farz": 1e31}));
        assert!(n.is_finite() && fr.is_finite() && fr > n && (n * fr).is_finite());
    }

    #[test]
    fn scenes_3d_draw_every_model_and_layer_through_the_camera_and_2d_scenes_keep_their_rules() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_scene_3d_{}", std::process::id()));
        for d in ["models", "materials"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let w = |p: &str, v: &str| std::fs::write(dir.join(p), v).unwrap();
        std::fs::write(dir.join("models/m.mdl"), crate::mdl::static_mdl_bytes("materials/m.json")).unwrap();
        w("materials/m.json", r#"{"passes":[{"shader":"malha","cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled"}]}"#);
        w("models/icon.json", r#"{"material":"materials/i.json","width":320,"height":128}"#);
        w("models/fs.json", r#"{"material":"materials/i.json","fullscreen":true}"#);
        w("materials/i.json", r#"{"passes":[{"shader":"genericimage2"}]}"#);
        let objects = r#"[
            {"id":1,"name":"sky","model":"models/m.mdl","origin":"0 0 0","scale":"1 1 1","angles":"0 0 0"},
            {"id":2,"name":"icon","image":"models/icon.json","origin":"-0.06 0.865 -9.03","scale":"0.0046 0.0046 0.0046"},
            {"id":3,"name":"post","image":"models/fs.json"},
            {"id":4,"name":"nick","text":"x","origin":"0 120 0"}]"#;
        // like 3860990311: no orthogonalprojection, a camera at the origin looking down -z, its own clip planes
        w("scene.json", &format!(r#"{{"camera":{{"center":"0 0 -1","eye":"0 0 0","up":"0 1 0"}},"general":{{"fov":73.650589,"nearz":0.050000001,"farz":5000.0,"clearcolor":"0.45 0.62 0.8"}},"objects":{objects}}}"#));
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        assert!(!sc.ortho);
        assert_eq!(sc.camera, Some(Camera { eye: [0.0; 3], center: [0.0, 0.0, -1.0], up: [0.0, 1.0, 0.0] }));
        assert!((sc.fov - 73.650589).abs() < 1e-4 && (sc.nearz - 0.05).abs() < 1e-7 && sc.farz == 5000.0, "{} {} {}", sc.fov, sc.nearz, sc.farz);
        assert!(sc.skipped.is_empty(), "{:?}", sc.skipped);
        let persp: Vec<(&str, bool, bool)> = sc
            .layers
            .iter()
            .filter_map(|l| match l {
                Layer::Image(i) => Some((i.name.as_str(), i.perspective, i.model.is_some())),
                Layer::Text(t) => Some((t.name.as_str(), t.perspective, false)),
                Layer::Particles(_) => None,
            })
            .collect();
        assert_eq!(persp, [("sky", true, true), ("icon", true, false), ("post", false, false), ("nick", true, false)]);

        // a perspective scene with null or unusable camera falls back to DEFAULT_3D and stays 3D
        for cam_json in [r#"null"#, r#"{}"#, r#"{"center":"0 0 0","eye":"0 0 0","up":"0 1 0"}"#] {
            w("scene.json", &format!(r#"{{"camera":{cam_json},"general":{{}},"objects":{objects}}}"#));
            let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
            assert_eq!((sc.fov, sc.nearz, sc.farz, sc.zoom), (50.0, 0.1, 10000.0, 1.0));
            assert!(!sc.ortho && sc.camera == Some(Camera::DEFAULT_3D));
            assert!(sc.skipped.is_empty());
            assert!(sc.layers.iter().any(|l| match l {
                Layer::Image(i) => i.perspective,
                Layer::Text(t) => t.perspective,
                Layer::Particles(_) => false,
            }));
        }

        // like 3437487219: a 2D scene that also saves a camera keeps drawing flat models and layers through its 2D camera
        w("scene.json", &format!(r#"{{"camera":{{"center":"-783.5 -454.3 -1","eye":"-783.5 -454.3 0","up":"0 1 0"}},"general":{{"orthogonalprojection":{{"width":1920,"height":1080}},"nearz":0.0099999998,"farz":10000.0}},"objects":{objects}}}"#));
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(sc.ortho);
        assert!(sc.camera.is_some(), "parsed for scripts, but a 2D scene draws through its 2D camera");
        assert!(sc.skipped.is_empty());
        assert!(sc.layers.iter().any(|l| matches!(l, Layer::Image(i) if i.model.is_some())), "the flat model loads");
        assert!(sc.layers.iter().all(|l| match l {
            Layer::Image(i) => !i.perspective,
            Layer::Text(t) => !t.perspective,
            Layer::Particles(_) => true,
        }));
    }

    #[test]
    fn perspective_objects_in_2d_scenes_use_the_override_fov() {
        let dir = std::env::temp_dir().join("rust_lwpe_persp_fov");
        std::fs::create_dir_all(&dir).unwrap();
        let fovs = |general: &str| {
            std::fs::write(dir.join("scene.json"), format!(r#"{{"general":{general},"objects":[]}}"#)).unwrap();
            let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
            (sc.fov, sc.persp_fov)
        };
        assert_eq!(fovs(r#"{"fov":50,"perspectiveoverridefov":21,"orthogonalprojection":{"width":1920,"height":1080}}"#), (50.0, 21.0));
        assert_eq!(fovs(r#"{"fov":40,"orthogonalprojection":{"width":1920,"height":1080}}"#), (40.0, 95.0));
        assert_eq!(fovs(r#"{"fov":40}"#), (40.0, 40.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn particles_off_skips_particle_objects_quietly() {
        let dir = std::env::temp_dir().join("rust_lwpe_particles_off");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("scene.json"), r#"{"objects":[{"id":1,"name":"snow","particle":"particles/snow.json"}]}"#).unwrap();
        let a = Assets::open(&dir, None).unwrap();
        assert!(uses(&a).3);
        assert_eq!(load(&a).unwrap().skipped, [("particle (file missing)", "snow".to_string())]);
        let off = HashMap::from([("_particles".to_string(), json!(false))]);
        assert!(load_with_props(&a, &off, PostProcessing::Enabled).unwrap().skipped.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn particle_children_load_recursively_with_we_defaults_and_cycle_guard() {
        let dir = std::env::temp_dir().join("rust_lwpe_particle_children");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("particles")).unwrap();
        std::fs::write(
            dir.join("scene.json"),
            r#"{"objects":[{"id":1,"name":"spawner","particle":"particles/root.json"}]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("particles/root.json"),
            json!({
                "maxcount": 10,
                "children": [
                    {"name": "particles/branch.json", "origin": "60 0 0"},
                    {"name": "particles/branch.json", "origin": "120 0 0"},
                    {"name": "particles/burst.json", "type": "eventspawn", "maxcount": 500, "probability": 0.4, "scale": "1.8 1.8 1.8"},
                    {"name": "particles/poof.json", "type": "eventdeath"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("particles/branch.json"),
            json!({
                "maxcount": 1,
                "children": [
                    {"name": "particles/trail.json", "type": "eventfollow"},
                    {"name": "particles/root.json", "type": "static"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(dir.join("particles/trail.json"), json!({"maxcount": 4}).to_string()).unwrap();
        std::fs::write(dir.join("particles/burst.json"), json!({"maxcount": 1}).to_string()).unwrap();
        std::fs::write(dir.join("particles/poof.json"), json!({"maxcount": 2}).to_string()).unwrap();

        let a = Assets::open(&dir, None).unwrap();
        let sc = load(&a).unwrap();
        let Layer::Particles(p) = &sc.layers[0] else { panic!("expected particles layer") };
        assert_eq!(p.children.len(), 4);
        assert_eq!(p.children[0].kind, ParticleChildKind::Static);
        assert_eq!(p.children[0].xform.origin, [60.0, 0.0, 0.0]);
        assert_eq!(p.children[1].xform.origin, [120.0, 0.0, 0.0], "sibling reuse must not be dropped by cycle guard");
        // Cycle back to root.json must be skipped while eventfollow child loads.
        assert_eq!(p.children[0].children.len(), 1);
        assert_eq!(p.children[0].children[0].kind, ParticleChildKind::EventFollow);
        assert_eq!(p.children[0].children[0].maxcount, 10);
        assert_eq!(p.children[0].children[0].probability, 1.0);
        assert_eq!(p.children[2].kind, ParticleChildKind::EventSpawn);
        assert_eq!(p.children[2].maxcount, 500);
        assert!((p.children[2].probability - 0.4).abs() < 1e-5);
        assert_eq!(p.children[2].xform.scale, [1.8, 1.8, 1.8]);
        assert_eq!(p.children[3].kind, ParticleChildKind::EventDeath);
        assert_eq!(p.children[3].maxcount, 10);
        assert_eq!(p.children[3].probability, 1.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn camera_parallax_reads_amount_delay_influence_only_when_on() {
        let g = json!({"cameraparallax": true, "cameraparallaxamount": 0.5, "cameraparallaxdelay": 0.1, "cameraparallaxmouseinfluence": 0.25});
        assert_eq!(parallax(&g), Some([0.5, 0.1, 0.25]));
        assert_eq!(parallax(&json!({"cameraparallax": {"user": "p", "value": false}, "cameraparallaxamount": 0.5})), None);
        assert_eq!(parallax(&Value::Null), None);
    }

    #[test]
    fn camera_shake_reads_speed_amplitude_and_roughness_only_when_on() {
        let g = json!({"camerashake": {"user": "s", "value": true}, "camerashakespeed": 0.92, "camerashakeamplitude": {"user": "a", "value": 0.6}, "camerashakeroughness": 1.1});
        assert_eq!(camera_shake(&g), Some([0.92, 0.6, 1.1]));
        assert_eq!(camera_shake(&json!({"camerashake": true})), Some([3.0, 0.5, 1.0]));
        assert_eq!(camera_shake(&json!({"camerashake": false, "camerashakespeed": 2.0})), None);
        assert_eq!(camera_shake(&Value::Null), None);
        assert_eq!(ortho_zoom(&json!({"zoom": 1.013, "orthogonalprojection": {"width": 3840, "height": 2160}})), 1.013);
        assert_eq!(ortho_zoom(&json!({"zoom": 2.0})), 1.0);
    }

    #[test]
    fn perspective_scenes_retain_camera_shake_and_mark_ortho_false() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_shake_persp_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let load_general = |general: &str| {
            std::fs::write(dir.join("scene.json"), format!(r#"{{"general":{general},"objects":[]}}"#)).unwrap();
            let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
            (sc.ortho, sc.camera_shake, sc.zoom)
        };
        assert_eq!(load_general(r#"{"camerashake":true,"camerashakespeed":1.5,"camerashakeamplitude":0.7,"camerashakeroughness":1.2}"#), (false, Some([1.5, 0.7, 1.2]), 1.0));
        assert_eq!(load_general(r#"{"camerashake":false,"camerashakespeed":1.5}"#), (false, None, 1.0));
        assert_eq!(load_general(r#"{"camerashake":true,"zoom":1.05,"orthogonalprojection":{"width":1920,"height":1080}}"#), (true, Some([3.0, 0.5, 1.0]), 1.05));
        assert_eq!(load_general(r#"{"camerashake":true,"zoom":2.0}"#), (false, Some([3.0, 0.5, 1.0]), 1.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bloom_reads_strength_threshold_and_tint_only_when_on() {
        let g = json!({"bloom": {"user": "b", "value": true}, "bloomstrength": 0.5, "bloomthreshold": {"user": "t", "value": 0.0}, "bloomtint": "1.00000 0.77647 0.63137"});
        let on = |g: &Value| bloom(g, PostProcessing::Enabled);
        assert_eq!(on(&g), Some(Bloom::Standard { strength: 0.5, threshold: 0.0, tint: [1.0, 0.77647, 0.63137] }));
        assert_eq!(on(&json!({"bloom": true})), Some(Bloom::Standard { strength: 2.0, threshold: 0.65, tint: [1.0; 3] }));
        assert_eq!(on(&json!({"bloom": false, "bloomstrength": 10.0})), None);
        assert_eq!(on(&Value::Null), None);
        let hdr = json!({"bloom": true, "hdr": true});
        assert!(matches!(bloom(&hdr, PostProcessing::DisplayHdr), Some(Bloom::Hdr(_))));
        assert_eq!(PostProcessing::parse(Some(&json!("displayhdr"))), PostProcessing::DisplayHdr);
        assert!(PostProcessing::DisplayHdr.is_hdr());
        assert!(PostProcessing::DisplayHdr.is_display_hdr());
        assert!(PostProcessing::Ultra.is_hdr());
        assert!(!PostProcessing::Ultra.is_display_hdr());
    }

    #[test]
    fn hdr_bloom_needs_ultra_and_a_scene_with_bloom_and_hdr() {
        let hdr = json!({"bloom": true, "hdr": true});
        assert_eq!(bloom(&hdr, PostProcessing::Ultra), Some(Bloom::Hdr(HdrBloom { strength: 2.0, threshold: 1.0, feather: 0.1, scatter: 1.619, iterations: 8, tint: [1.0; 3] })));
        assert!(matches!(bloom(&hdr, PostProcessing::Enabled), Some(Bloom::Standard { .. })));
        assert_eq!(bloom(&hdr, PostProcessing::Disabled), None, "WE's Disabled turns bloom off");
        assert!(matches!(bloom(&json!({"bloom": true}), PostProcessing::Ultra), Some(Bloom::Standard { .. })));
        assert_eq!(bloom(&json!({"bloom": false, "hdr": true}), PostProcessing::Ultra), None);
        let set = json!({"bloom": true, "hdr": true, "bloomhdrstrength": {"user": "h", "value": 0.5}, "bloomhdrthreshold": 0.75, "bloomhdrfeather": 0.9, "bloomhdrscatter": 1, "bloomhdriterations": 5, "bloomtint": "1 0.5 0.25"});
        assert_eq!(bloom(&set, PostProcessing::Ultra), Some(Bloom::Hdr(HdrBloom { strength: 0.5, threshold: 0.75, feather: 0.9, scatter: 1.0, iterations: 5, tint: [1.0, 0.5, 0.25] })));
        let bad = json!({"bloom": true, "hdr": true, "bloomhdriterations": -3});
        assert!(matches!(bloom(&bad, PostProcessing::Ultra), Some(Bloom::Hdr(HdrBloom { iterations: 0, .. }))));
    }

    #[test]
    fn effect_buffers_follow_the_screen_format_unless_they_name_an_8_bit_one() {
        for f in ["rgba_backbuffer", "rgb_backbuffer", "r16f", "rg1616f", "rgba16161616f"] {
            assert!(wide_fbo(&json!({"format": f})), "{f}");
        }
        for f in ["rgba8888", "r8", "rg88", "rg88n", "normalmap"] {
            assert!(!wide_fbo(&json!({"format": f})), "{f}");
        }
        assert!(wide_fbo(&json!({"name": "a"})));
    }

    #[test]
    fn sound_objects_parse_and_silent_ones_are_marked() {
        let s = parse_sound(&json!({"sound": ["sounds/a.mp3", "sounds/b.mp3"], "volume": {"user": "v", "value": 0.4}, "playbackmode": "random", "mintime": 2.0, "maxtime": 6.0, "startsilent": false})).unwrap();
        assert_eq!(s.files, ["sounds/a.mp3", "sounds/b.mp3"]);
        assert_eq!((s.volume, s.mode.as_str(), s.mintime, s.maxtime), (0.4, "random", 2.0, 6.0));
        let silent = parse_sound(&json!({"id": 7, "sound": ["x.mp3"], "startsilent": true})).unwrap();
        assert!(silent.silent && silent.id == 7);
        assert!(!s.silent);
        assert!(parse_sound(&json!({"sound": []})).is_none());
        let waits = parse_sound(&json!({"sound": ["x.mp3"], "playbackmode": "random", "mintime": -4.0, "maxtime": 1e300})).unwrap();
        assert_eq!((waits.mintime, waits.maxtime), (0.0, 86400.0), "waits the sound thread can sleep for");
        assert_eq!(parse_sound(&json!({"sound": ["x.mp3"], "mintime": "nan"})).unwrap().mintime, 0.0);
    }

    #[test]
    fn user_bound_values_unwrap() {
        let o = json!({"visible": {"user": "x", "value": false}, "alpha": {"user": "a", "value": 0.5}, "origin": "1 2 3"});
        assert!(!b(o.get("visible"), true));
        assert_eq!(f(o.get("alpha"), 1.0), 0.5);
        assert_eq!(vec(o.get("origin"), [0.0; 3]), [1.0, 2.0, 3.0]);
        assert_eq!(vec(Some(&json!(2.0)), [0.0; 2]), [2.0, 2.0]);
    }

    #[test]
    fn parent_transform_folds() {
        let objs = vec![
            json!({"id": 1, "origin": "100 100 0", "scale": "2 2 1", "angles": "0 0 0"}),
            json!({"id": 2, "parent": 1, "origin": "10 0 0", "scale": "1 1 1"}),
        ];
        let x = resolve(&objs, &objs[1]);
        assert_eq!(x.origin[..2], [120.0, 100.0]);
        assert_eq!(x.scale[..2], [2.0, 2.0]);
    }

    #[test]
    fn parses_visible_effects_and_overrides() {
        let dir = crate::ctl::workshop().unwrap_or_default().join("3701356561");
        let global = crate::ctl::assets().unwrap_or_default();
        if !dir.join("scene.pkg").exists() || !global.exists() {
            return;
        }
        let a = Assets::open(&dir, Some(global)).unwrap();
        let sc = load(&a).unwrap();
        let post = sc.layers.iter().find_map(|l| match l {
            Layer::Image(im) if im.name == "Couche de post-traitement" => Some(im),
            _ => None,
        }).expect("post layer");
        assert!(post.fullscreen && post.passthrough);
        assert_eq!(post.effects.len(), 2, "expected 2 effects on post layer");
        assert_eq!(post.effects[1].passes.len(), 4);
    }

    #[test]
    fn user_props_override_direct_nested_and_conditional() {
        let mut sc = json!({
            "visible": {"user": "smoke", "value": true},
            "conditional": {"user": {"name": "weather", "condition": "3"}, "value": false},
            "nested": {"user": "_12hformat", "value": {"user": "show12h", "value": false}}
        });
        let mut ov = HashMap::new();
        ov.insert("smoke".into(), json!(false));
        ov.insert("weather".into(), json!("3"));
        ov.insert("_12hformat".into(), json!(true));
        apply_user_props(&mut sc, &ov);
        assert!(!b(sc.get("visible"), true));
        assert!(b(sc.get("conditional"), false));
        assert!(b(sc.get("nested"), false));

        ov.insert("weather".into(), json!("1"));
        apply_user_props(&mut sc, &ov);
        assert!(!b(sc.get("conditional"), true));
    }

    #[test]
    fn user_shader_values_take_the_option_over_the_saved_constant() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_user_shader_values_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("materials")).unwrap();
        std::fs::write(
            dir.join("materials/m.json"),
            r#"{"passes":[{"shader":"clock","constantshadervalues":{"Paint":"0 0 0","size":2},"usershadervalues":{"clockcolor":"paint","missing":"size","broken":3}}]}"#,
        )
        .unwrap();
        let a = Assets::open(&dir, None).unwrap();
        let props = HashMap::from([("clockcolor".to_string(), json!("1 0.99 0.96")), ("broken".to_string(), json!(1))]);
        let consts = material(&a, "materials/m.json", &props).unwrap().constants;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(consts, [("size".to_string(), json!(2)), ("paint".to_string(), json!("1 0.99 0.96"))]);
    }

    #[test]
    fn bound_script_options_get_plain_values_from_the_project_defaults() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_script_opts_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = json!({"type": "scene", "file": "scene.json", "general": {"properties": {
            "ampm": {"type": "bool", "value": true},
            "colour": {"type": "combo", "value": 2},
            "_12hformat": {"type": "bool", "value": true}
        }}});
        // saved values are stale on purpose: Wallpaper Engine uses the option values instead
        let scene = json!({"general": {}, "objects": [{"id": 1, "name": "t", "text": {"value": "x", "script": "export function update(v) { return v; }",
            "scriptproperties": {
                "useAmpm": {"user": "ampm", "value": false},
                "useOrange": {"user": {"name": "colour", "condition": "1"}, "value": true},
                "use12h": {"user": "_12hformat", "value": {"user": "show12h", "value": false}},
                "delimiter": ":"
            }}}]});
        std::fs::write(dir.join("project.json"), project.to_string()).unwrap();
        std::fs::write(dir.join("scene.json"), scene.to_string()).unwrap();
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(sc.scripts[0].props, json!({"useAmpm": true, "useOrange": false, "use12h": true, "delimiter": ":"}));
    }

    #[test]
    fn user_options_reach_material_files() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_matprops_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::create_dir_all(dir.join("materials")).unwrap();
        let w = |p: &str, v: Value| std::fs::write(dir.join(p), v.to_string()).unwrap();
        w("project.json", json!({"type": "scene", "file": "scene.json", "general": {"properties": {"stars": {"type": "slider", "value": 1}}}}));
        w("models/a.json", json!({"material": "materials/a.json", "width": 8, "height": 8}));
        w("materials/a.json", json!({"passes": [{"shader": "genericimage4", "constantshadervalues": {"emissivebrightness": {"user": "stars", "value": 2.3}}}]}));
        w("scene.json", json!({"general": {}, "objects": [{"id": 1, "name": "a", "image": "models/a.json"}]}));
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let [Layer::Image(img)] = &sc.layers[..] else { panic!("one image layer expected") };
        assert_eq!(img.material.constants, vec![("emissivebrightness".to_string(), json!(1))]);
    }

    #[test]
    fn timelines_on_layer_properties_groups_and_effect_constants() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_timelines_{}", std::process::id()));
        for d in ["models", "materials/effects", "effects/tint"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let w = |p: &str, v: Value| std::fs::write(dir.join(p), v.to_string()).unwrap();
        w("project.json", json!({"type": "scene", "file": "scene.json"}));
        w("models/a.json", json!({"material": "materials/a.json", "width": 8, "height": 8}));
        w("materials/a.json", json!({"passes": [{"shader": "genericimage2"}]}));
        w("effects/tint/effect.json", json!({"passes": [{"material": "materials/effects/tint.json"}]}));
        w("materials/effects/tint.json", json!({"passes": [{"shader": "tint"}]}));
        let tl = |v: Value, opts: Value| json!({"animation": {"c0": [{"frame": 0, "value": 0}, {"frame": 10, "value": 1}], "options": opts}, "value": v});
        let scene = json!({"general": {}, "objects": [
            {"id": 1, "name": "g", "origin": tl(json!("1 2 3"), json!({"fps": 30, "length": 20, "name": "spin"}))},
            {"id": 2, "name": "a", "image": "models/a.json", "solid": false, "alpha": tl(json!(0.5), json!({"fps": 15, "length": 15, "mode": "single", "startpaused": true})),
                "scale": tl(json!("2 2 2"), json!({"fps": 30, "length": 20, "parent": {"key": "alpha"}})),
                "effects": [{"file": "effects/tint/effect.json", "passes": [{"constantshadervalues": {"multiply": tl(json!(1), json!({"fps": 15, "length": 15})), "plain": 2}}]}]}
        ]});
        w("scene.json", scene);
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!sc.all_layers[1].solid && sc.all_layers[0].solid);
        let got: Vec<_> = sc.timelines.iter().map(|t| (crate::timeline::addr(&t.target).map(|(o, fx, p)| (o, fx, p.to_string())), t.n, t.base)).collect();
        assert_eq!(got, vec![
            (Some((1, None, "origin".into())), 3, [1.0, 2.0, 3.0, 0.0]),
            (Some((2, None, "alpha".into())), 1, [0.5, 0.0, 0.0, 0.0]),
            (Some((2, None, "scale".into())), 3, [2.0, 2.0, 2.0, 0.0]),
            (Some((2, Some((0, 0)), "multiply".into())), 1, [1.0, 0.0, 0.0, 0.0]),
        ]);
        assert_eq!(sc.timelines[0].tl.name, "spin");
        assert!(sc.timelines[1].tl.paused && sc.timelines[1].tl.mode == crate::timeline::Mode::Single);
        assert_eq!(crate::timeline::owners(&sc.timelines), vec![0, 1, 1, 3]);
    }

    #[test]
    fn hidden_layer_with_visible_timeline_stays_loaded_and_collects_track() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_visible_timelines_{}", std::process::id()));
        for d in ["models", "materials", "particles"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let w = |p: &str, v: Value| std::fs::write(dir.join(p), v.to_string()).unwrap();
        w("project.json", json!({"type": "scene", "file": "scene.json"}));
        w("models/a.json", json!({"material": "materials/a.json", "width": 8, "height": 8}));
        w("materials/a.json", json!({"passes": [{"shader": "genericimage2"}]}));
        w("particles/p.json", json!({}));
        let vis_bool = json!({
            "animation": {
                "c0": [{"frame": 0, "value": false}, {"frame": 10, "value": true, "step": true}],
                "options": {"fps": 10, "length": 20, "mode": "loop"}
            },
            "value": false
        });
        let vis_num = json!({
            "animation": {
                "c0": [{"frame": 0, "value": 0}, {"frame": 5, "value": 1, "step": true}],
                "options": {"fps": 10, "length": 10, "mode": "loop"}
            },
            "value": false
        });
        let vis_bad = json!({
            "animation": {"c0": [null, "bad"], "options": {"fps": 10, "length": 10}},
            "value": false
        });
        let scene = json!({"general": {}, "objects": [
            {"id": 1, "name": "hidden_img", "image": "models/a.json", "visible": vis_bool},
            {"id": 2, "name": "hidden_fx_p", "particle": "particles/p.json", "visible": vis_num},
            {"id": 3, "name": "hidden_bad", "image": "models/a.json", "visible": vis_bad},
            {"id": 4, "name": "hidden_plain", "image": "models/a.json", "visible": false},
            {"id": 5, "name": "hidden_txt", "text": "hi", "visible": vis_num}
        ]});
        w("scene.json", scene);
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let loaded_ids: Vec<i64> = sc.layers.iter().map(|l| match l {
            Layer::Image(i) => i.id,
            Layer::Text(t) => t.id,
            Layer::Particles(p) => p.id,
        }).collect();
        assert_eq!(loaded_ids, vec![1, 2, 5]);
        assert!(!sc.all_layers[0].visible && !sc.all_layers[1].visible && !sc.all_layers[4].visible);

        let got: Vec<_> = sc.timelines.iter().map(|t| (crate::timeline::addr(&t.target).map(|(o, fx, p)| (o, fx, p.to_string())), t.n, t.base)).collect();
        assert_eq!(got, vec![
            (Some((1, None, "visible".into())), 1, [0.0; 4]),
            (Some((2, None, "visible".into())), 1, [0.0; 4]),
            (Some((5, None, "visible".into())), 1, [0.0; 4]),
        ]);
    }

    #[test]
    fn lights_get_world_placement_and_color_times_intensity() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_lights_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = json!({"type": "scene", "file": "scene.json", "general": {"properties": {"backlight": {"type": "slider", "value": 0.25}}}});
        let scene = json!({"general": {"ambientcolor": "0.1 0.2 0.3", "skylightcolor": "0.4 0.5 0.6"}, "objects": [
            {"id": 1, "name": "sun", "light": "ldirectional", "origin": "100 200 0", "angles": "0 1.5707964 0",
                "color": "0.8 0.9 1", "intensity": {"user": "backlight", "value": 0.5}},
            {"id": 2, "name": "lamp", "light": "lspot", "parent": 3, "origin": "10 0 -5", "color": "1 1 1", "intensity": 2,
                "radius": 600, "exponent": 0.5, "innercone": 20, "outercone": 30},
            {"id": 3, "name": "holder", "light": "lpoint", "origin": "1000 500 0", "angles": "0 0 1.5707964"}
        ]});
        std::fs::write(dir.join("project.json"), project.to_string()).unwrap();
        std::fs::write(dir.join("scene.json"), scene.to_string()).unwrap();
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let near = |a: [f32; 3], b: [f32; 3]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-3);
        assert_eq!((sc.ambient, sc.skylight), ([0.1, 0.2, 0.3], [0.4, 0.5, 0.6]));
        assert!(sc.skipped.is_empty(), "{:?}", sc.skipped);
        let [sun, lamp, holder] = &sc.lights[..] else { panic!("{} lights", sc.lights.len()) };
        assert_eq!((sun.kind, lamp.kind, holder.kind), (LightKind::Directional, LightKind::Spot, LightKind::Point));
        // the option value wins over the saved intensity, and the light shines along its rotated +X axis:
        // positive Euler Y = +90 degrees maps +X to -Z (so -axis = +Z, shining from the camera onto Earth's front side, matching WE 2.9.23)
        assert!(near(sun.color, [0.2, 0.225, 0.25]) && near(sun.axis, [0.0, 0.0, -1.0]), "{sun:?}");
        assert!(near(lamp.origin, [1000.0, 510.0, -5.0]) && near(lamp.axis, [0.0, 1.0, 0.0]), "{lamp:?}");
        assert_eq!((lamp.color, lamp.radius, lamp.exponent, lamp.cones), ([2.0; 3], 600.0, 0.5, [20.0, 30.0]));
    }

    #[test]
    fn xform_matrix_uses_positive_euler_angles_matching_image_model() {
        let near = |a: [f32; 3], b: [f32; 3]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4);
        let q = std::f32::consts::FRAC_PI_2;
        let xf_y = Xform { origin: [0.0; 3], scale: [1.0; 3], angle: 0.0, angles: [0.0, q, 0.0] };
        let xf_x = Xform { origin: [0.0; 3], scale: [1.0; 3], angle: 0.0, angles: [q, 0.0, 0.0] };
        let v = |m: glam::Mat4, p: [f32; 3]| m.transform_vector3(glam::Vec3::from(p)).to_array();
        assert!(near(v(xf_y.matrix(), [1.0, 0.0, 0.0]), [0.0, 0.0, -1.0]), "{:?}", v(xf_y.matrix(), [1.0, 0.0, 0.0]));
        assert!(near(v(xf_x.matrix(), [0.0, 1.0, 0.0]), [0.0, 0.0, 1.0]), "{:?}", v(xf_x.matrix(), [0.0, 1.0, 0.0]));
    }

    #[test]
    fn tube_light_controlpoint_uses_positive_x_angle_matching_we() {
        let near = |a: [f32; 3], b: [f32; 3]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-3);
        let a = std::f32::consts::FRAC_PI_3;
        let obj = json!({"light": "ltube", "controlpoint": "0 200 0", "radius": 500.0});
        // WE 2.9.23 lg_gi3_tubex / lg_gi4_tubex: +60 deg moves end away (+Z), -60 deg moves end closer (-Z)
        let pos = parse_light(&obj, &Xform { origin: [560.0, 440.0, 220.0], scale: [1.0; 3], angle: 0.0, angles: [a, 0.0, 0.0] }, 1).unwrap();
        let neg = parse_light(&obj, &Xform { origin: [1360.0, 440.0, 220.0], scale: [1.0; 3], angle: 0.0, angles: [-a, 0.0, 0.0] }, 2).unwrap();
        let dz = 200.0 * a.sin();
        assert!(near(pos.end, [560.0, 540.0, 220.0 + dz]), "{:?}", pos.end);
        assert!(near(neg.end, [1360.0, 540.0, 220.0 - dz]), "{:?}", neg.end);
    }

    #[test]
    fn dateandclock_override_enables_hidden_clock_in_3803482159() {
        let dir = crate::ctl::workshop().unwrap_or_default().join("3803482159");
        let global = crate::ctl::assets().unwrap_or_default();
        if !dir.join("scene.pkg").exists() || !global.exists() {
            return;
        }
        let a = Assets::open(&dir, Some(global)).unwrap();
        let sc_default = load(&a).unwrap();
        assert!(sc_default.scripts.is_empty());

        let mut ov = HashMap::new();
        ov.insert("dateandclock".into(), json!(true));
        let sc_on = load_with_props(&a, &ov, PostProcessing::Enabled).unwrap();
        assert!(!sc_on.scripts.is_empty());
    }

    #[test]
    fn shape_quad_layers_use_scene_height_inject_directdraw_and_collect_scripts() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_shape_{}", std::process::id()));
        for d in ["effects/lightshafts", "materials/effects"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let w = |p: &str, v: Value| std::fs::write(dir.join(p), v.to_string()).unwrap();
        w("project.json", json!({"type": "scene", "file": "scene.json"}));
        w("effects/lightshafts/effect.json", json!({"passes": [{"material": "materials/effects/lightshafts.json"}]}));
        w("materials/effects/lightshafts.json", json!({"passes": [{"shader": "effects/lightshafts", "blending": "normal"}]}));
        let tl = |v: Value| json!({"animation": {"c0": [{"frame": 0, "value": 0.1}, {"frame": 5, "value": 0.5}], "options": {"fps": 10, "length": 10}}, "value": v});
        w("scene.json", json!({
            "general": {"orthogonalprojection": {"width": 1920, "height": 1080}},
            "objects": [
                {
                    "id": 10, "name": "rays", "shape": "quad",
                    "origin": "100 200 0", "scale": "2 2 1", "angles": "0 0 -0.25",
                    "color": "0.5 0.6 0.7",
                    "alpha": {"script": "'use strict'; export function update() { return 0.5; }", "value": 0.8},
                    "effects": [
                        {"file": "effects/lightshafts/effect.json", "visible": true, "passes": [{"combos": {"RAYMODE": 1, "DIRECTDRAW": 0}, "constantshadervalues": {"point0": "0.1 0.2", "rayradius": tl(json!(0.2))}}]},
                        {"file": "effects/lightshafts/effect.json", "visible": true}
                    ]
                },
                {"id": 11, "name": "bad", "shape": "sphere"}
            ]
        }));
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(sc.skipped, vec![("shape (unsupported)", "bad".to_string())]);
        let [Layer::Image(img)] = &sc.layers[..] else { panic!("one shape layer expected, got {:?}", sc.layers.len()) };
        assert!(img.shape_quad);
        assert_eq!(img.size, [1080.0, 1080.0]);
        assert_eq!(img.effects.len(), 2);
        for fx in &img.effects {
            let combos = &fx.passes[0].combos;
            assert_eq!(combos.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case("DIRECTDRAW")).map(|(_, v)| *v), Some(1));
        }
        assert!(img.effects[0].passes[0].combos.contains(&("RAYMODE".to_string(), 1)));
        assert_eq!(sc.scripts.len(), 1);
        assert_eq!(sc.timelines.len(), 1);
        assert_eq!(crate::timeline::addr(&sc.timelines[0].target), Some((10, Some((0, 0)), "rayradius")));
    }

    #[test]
    fn perspective_image_layers_parse_perspective_and_material_depth_cull() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_persp_img_{}", std::process::id()));
        for d in ["models", "materials", "effects/blur", "materials/effects"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let w = |p: &str, v: Value| std::fs::write(dir.join(p), v.to_string()).unwrap();
        w("project.json", json!({"type": "scene", "file": "scene.json"}));
        w("models/card.json", json!({"material": "materials/card.json", "width": 400, "height": 300}));
        w("materials/card.json", json!({"passes": [{"shader": "genericimage2", "depthtest": "enabled", "depthwrite": "disabled", "cullmode": "normal"}]}));
        w("models/flat.json", json!({"material": "materials/flat.json", "width": 200, "height": 100}));
        w("materials/flat.json", json!({"passes": [{"shader": "genericimage2"}]}));
        w("effects/blur/effect.json", json!({"passes": [{"material": "materials/effects/blur.json"}]}));
        w("materials/effects/blur.json", json!({"passes": [{"shader": "effects/blur"}]}));
        w("scene.json", json!({
            "general": {"orthogonalprojection": {"width": 1920, "height": 1080}},
            "objects": [
                {"id": 1, "name": "card", "image": "models/card.json", "perspective": true, "origin": "960 540 -200", "angles": "0.3 0.4 0.1"},
                {"id": 2, "name": "flat", "image": "models/flat.json"},
                {"id": 3, "name": "rays", "shape": "quad", "perspective": true, "effects": [{"file": "effects/blur/effect.json", "visible": true}]}
            ]
        }));
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let [Layer::Image(card), Layer::Image(flat), Layer::Image(rays)] = &sc.layers[..] else {
            panic!("three layers expected");
        };
        assert!(card.perspective);
        assert_eq!(card.xform.origin, [960.0, 540.0, -200.0]);
        assert_eq!(card.xform.angles, [0.3, 0.4, 0.1]);
        assert!((card.material.depth_test, card.material.depth_write, card.material.cull) == (true, false, true));
        assert!(!flat.perspective);
        assert!((flat.material.depth_test, flat.material.depth_write, flat.material.cull) == (false, false, false));
        assert!(rays.perspective);
    }

    #[test]
    fn text_layer_parses_blockalign() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_blockalign_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let w = |p: &str, v: Value| std::fs::write(dir.join(p), v.to_string()).unwrap();
        w("project.json", json!({"type": "scene", "file": "scene.json"}));
        w("scene.json", json!({
            "general": {"orthogonalprojection": {"width": 1920, "height": 1080}},
            "objects": [
                {"id": 1, "name": "default_text", "text": "hello world", "limitwidth": true, "maxwidth": 300},
                {"id": 2, "name": "justified_text", "text": "hello world", "limitwidth": true, "maxwidth": 300, "blockalign": true}
            ]
        }));
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let [Layer::Text(t1), Layer::Text(t2)] = &sc.layers[..] else {
            panic!("two text layers expected");
        };
        assert!(!t1.spec.block_align);
        assert!(t2.spec.block_align);
    }

    #[test]
    fn a_hidden_light_a_script_names_starts_dark() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_hidden_light_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = "export function cursorClick() { thisScene.getLayer('Lamp').visible = true; }";
        let scene = json!({"objects": [
            {"id": 1, "name": "Lamp", "light": "lpoint", "intensity": 3.0, "visible": false},
            {"id": 2, "name": "Sun", "light": "ldirectional", "intensity": 3.0, "color": {"script": script, "value": "1 1 1"}}
        ]});
        std::fs::write(dir.join("project.json"), json!({"type": "scene", "file": "scene.json"}).to_string()).unwrap();
        std::fs::write(dir.join("scene.json"), scene.to_string()).unwrap();
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(sc.lights.iter().map(|l| (l.id, l.color, l.intensity)).collect::<Vec<_>>(), [(1, [0.0; 3], 3.0), (2, [3.0; 3], 3.0)]);
    }

    #[test]
    fn light_color_scripts_are_collected_with_id_and_intensity() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_light_script_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let scene = json!({"objects": [{
            "id": 84,
            "name": "Tube",
            "light": "lspot",
            "intensity": 3.0,
            "color": {"script": "export function update(v) { return new Vec3(0.784, 0.784, 1.0); }", "value": "1 1 1"}
        }]});
        std::fs::write(dir.join("project.json"), json!({"type": "scene", "file": "scene.json"}).to_string()).unwrap();
        std::fs::write(dir.join("scene.json"), scene.to_string()).unwrap();
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(sc.lights.len(), 1);
        assert_eq!(sc.lights[0].id, 84);
        assert_eq!(sc.lights[0].intensity, 3.0);
        assert!(sc.scripts.iter().any(|s| s.target == ScriptTarget::Color(84)), "light color script must be collected");
    }

    #[test]
    fn load_sounds_applies_overrides_and_skips_invisible_unscripted() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_sounds_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let scene = json!({"objects": [
            {"id": 1, "name": "bgm", "sound": ["sounds/bgm.mp3"], "volume": {"user": "vol", "value": 0.2}},
            {"id": 2, "name": "hidden", "visible": false, "sound": ["sounds/hidden.mp3"]},
            {"id": 3, "name": "scripted_hidden", "visible": {"script": "export function update(v) { return v; }", "value": false}, "sound": ["sounds/s.mp3"]},
            {"id": 4, "name": "empty", "sound": []}
        ]});
        std::fs::write(dir.join("project.json"), json!({"type": "scene", "file": "scene.json", "general": {"properties": {"vol": {"value": 0.3}}}}).to_string()).unwrap();
        std::fs::write(dir.join("scene.json"), scene.to_string()).unwrap();
        let overrides = HashMap::from([("vol".into(), json!(0.8))]);
        let sounds = load_sounds(&Assets::open(&dir, None).unwrap(), &overrides);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(sounds.len(), 2);
        assert_eq!(sounds[0].id, 1);
        assert!((sounds[0].volume - 0.8).abs() < 1e-6, "got {}", sounds[0].volume);
        assert_eq!(sounds[1].id, 3);
    }

    #[test]
    fn scene_loads_camera_paths_camerafade_default_and_schemecolor() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_cam_paths_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(
            dir.join("scripts/camera_00.json"),
            json!({"paths": [
                {"name": "shot0", "duration": 10, "transforms": [
                    {"timestamp": 0, "eye": "0 0 5", "center": "0 0 0", "up": "0 1 0"},
                    {"timestamp": 10, "eye": "2 0 5", "center": "0 0 0", "up": "0 1 0"}
                ]},
                {"name": "disabled_shot", "disabled": true, "duration": 5, "transforms": [
                    {"timestamp": 0, "eye": "0 0 9", "center": "0 0 0", "up": "0 1 0"}
                ]}
            ]}).to_string(),
        ).unwrap();
        std::fs::write(
            dir.join("project.json"),
            json!({"type": "scene", "file": "scene.json", "general": {"properties": {"schemecolor": {"value": "0.2 0.4 0.6"}}}}).to_string(),
        ).unwrap();
        std::fs::write(
            dir.join("scene.json"),
            json!({
                "camera": {
                    "eye": "0 0 5", "center": "0 0 0", "up": "0 1 0",
                    "paths": ["../escape.json", "/etc/passwd", "scripts\\bad.json", "scripts/camera_00.json"]
                },
                "general": {"fov": 50},
                "objects": []
            }).to_string(),
        ).unwrap();
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        assert!(sc.camera_fade, "WE 2.8.42 defaults general.camerafade to true");
        assert_eq!(sc.camera_paths.len(), 1);
        assert_eq!(sc.camera_paths[0].name(), "shot0");
        assert!((sc.scheme_color[0] - 0.2).abs() < 1e-5 && (sc.scheme_color[1] - 0.4).abs() < 1e-5 && (sc.scheme_color[2] - 0.6).abs() < 1e-5);

        // user override of schemecolor and explicit camerafade: false
        std::fs::write(
            dir.join("scene.json"),
            json!({"camera": {"eye": "0 0 5", "center": "0 0 0", "up": "0 1 0"}, "general": {"camerafade": false}, "objects": []}).to_string(),
        ).unwrap();
        let ov = HashMap::from([("schemecolor".into(), json!("0.8 0.2 0.1"))]);
        let sc2 = load_with_props(&Assets::open(&dir, None).unwrap(), &ov, PostProcessing::Enabled).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!sc2.camera_fade);
        assert!((sc2.scheme_color[0] - 0.8).abs() < 1e-5 && (sc2.scheme_color[1] - 0.2).abs() < 1e-5 && (sc2.scheme_color[2] - 0.1).abs() < 1e-5);
    }

    #[test]
    fn scene_loads_camera_layers_including_hidden_ones_and_scripts() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_cam_layers_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("cameras")).unwrap();
        std::fs::write(
            dir.join("cameras/main.json"),
            json!({"paths": [
                {"id": "a", "name": "Intro", "options": {"fps": 30, "length": 120}},
                {"name": "Hidden", "visible": false, "options": {"fps": 30, "length": 60}}
            ]}).to_string(),
        ).unwrap();
        std::fs::write(dir.join("project.json"), json!({"type": "scene", "file": "scene.json"}).to_string()).unwrap();
        std::fs::write(
            dir.join("scene.json"),
            json!({
                "general": {"fov": 55},
                "objects": [
                    {
                        "id": 10, "name": "MainCam", "camera": "", "path": "cameras/main.json", "visible": true,
                        "fov": 62, "zoom": 1.5, "queuemode": "random", "repeatsequence": false,
                        "disableaftercompletion": true, "backgroundplay": false,
                        "origin": {"value": "0 0 0", "script": "export function cameraEvent(e, v) { return v; }"}
                    },
                    {
                        "id": 11, "name": "AltCam", "camera": "", "visible": false,
                        "paths": [{"id": "alt0", "name": "AltShot", "duration": 3, "transforms": [{"timestamp": 0, "eye": "3 0 5", "center": "0 0 0", "up": "0 1 0"}]}]
                    }
                ]
            }).to_string(),
        ).unwrap();
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(sc.cameras.len(), 2, "hidden camera layers must still load");
        assert_eq!(sc.cameras[0].id, 10);
        assert_eq!(sc.cameras[0].fov, 62.0);
        assert_eq!(sc.cameras[0].zoom, 1.5);
        assert_eq!(sc.cameras[0].config.mode, crate::camera_path::QueueMode::Random);
        assert!(!sc.cameras[0].config.repeat_sequence);
        assert!(sc.cameras[0].config.disable_after_completion);
        assert!(!sc.cameras[0].config.background_play);
        assert_eq!(sc.cameras[0].paths.iter().map(|p| (p.id(), p.visible())).collect::<Vec<_>>(), [("a", true), ("1", false)], "a path without an id is named by its index");
        assert_eq!(sc.cameras[1].id, 11);
        assert!(!sc.cameras[1].visible);
        assert!(sc.cameras[1].paths.is_empty(), "WE reads a layer path only from the file in `path`");
        assert!(sc.scripts.iter().any(|s| s.target == ScriptTarget::Origin(10)));
    }

    #[test]
    fn a_camera_layer_loads_its_path_file_and_looks_where_the_layer_points() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_cam_path_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("cameras")).unwrap();
        std::fs::write(dir.join("cameras/p.json"), json!({"paths": [{"id": 1, "options": {"fps": 30, "length": 30, "mode": "loop"}, "eye": {"c0": [{"frame": 0, "value": 40}]}}]}).to_string()).unwrap();
        std::fs::write(dir.join("project.json"), json!({"type": "scene", "file": "scene.json"}).to_string()).unwrap();
        std::fs::write(
            dir.join("scene.json"),
            json!({"general": {}, "objects": [
                {"id": 1, "name": "Rig", "origin": "0 0 2"},
                {"id": 2, "name": "Cam", "parent": 1, "camera": "", "path": "cameras/p.json", "origin": "1 2 3", "angles": format!("0 {} 0", std::f32::consts::FRAC_PI_2)},
                {"id": 3, "name": "Cam2", "camera": "", "path": "cameras/p.json", "origin": "9 10 11"}
            ]}).to_string(),
        ).unwrap();
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let world = |i: usize| crate::camera_path::CameraRig::new(&Scene { cameras: vec![sc.cameras[i].clone()], ..load(&Assets::open(&dir, None).unwrap()).unwrap() }).unwrap().sample_current().camera.unwrap();
        // the path moves the layer inside its parent, and the axes without keys are the layer's own
        let pose = Camera::of_layer(&sc.cameras[0].xform).unwrap();
        assert_eq!(pose.eye, [1.0, 2.0, 3.0]);
        assert_eq!(sc.cameras[0].paths.len(), 1);
        assert_eq!(sc.cameras[0].paths[0].sample_from(0.5, &pose).eye, [40.0, 2.0, 3.0]);
        let c = world(0);
        assert_eq!(c.eye, [40.0, 2.0, 5.0], "parent included");
        assert_eq!(world(1).eye, [40.0, 10.0, 11.0], "one file gives each layer its own pose");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_camera_turned_by_its_parent_looks_where_the_parent_turns_it() {
        use glam::{Mat4, Vec3};
        let near = |a: [f32; 3], b: [f32; 3]| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-3);
        let cam = Camera { eye: [1.0, 2.0, 3.0], center: [1.0, 2.0, 0.0], up: [0.0, 1.0, 0.0] };
        let moved = cam.in_parent(&Mat4::from_translation(Vec3::new(10.0, 0.0, -1.0))).unwrap();
        assert_eq!((moved.eye, moved.center, moved.up), ([11.0, 2.0, 2.0], [11.0, 2.0, -1.0], [0.0, 1.0, 0.0]), "preserves authored target distance");
        let quarter = cam.in_parent(&Mat4::from_rotation_y(std::f32::consts::FRAC_PI_2)).unwrap();
        assert!(near(quarter.eye, [3.0, 2.0, -1.0]) && near(quarter.center, [0.0, 2.0, -1.0]), "{quarter:?}");
        let rolled = cam.in_parent(&Mat4::from_rotation_z(std::f32::consts::FRAC_PI_2)).unwrap();
        assert!(near(rolled.eye, [-2.0, 1.0, 3.0]) && near(rolled.up, [-1.0, 0.0, 0.0]), "{rolled:?}");
        let scaled = cam.in_parent(&Mat4::from_scale(Vec3::new(2.0, 3.0, 4.0))).unwrap();
        assert!(near(scaled.eye, [2.0, 6.0, 12.0]) && near(scaled.center, [2.0, 6.0, 0.0]), "{scaled:?}");
        for broken in [Mat4::from_scale(Vec3::ZERO), Mat4::from_translation(Vec3::new(f32::INFINITY, 0.0, 0.0))] {
            assert_eq!(cam.in_parent(&broken), None);
        }
    }

    #[test]
    fn camera_layers_take_global_animations_and_scripts_and_timelines_on_every_value() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_cam_global_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("cameras")).unwrap();
        let path = |global: i64| json!({"id": global, "options": {"scope": "global", "globalanimation": global}, "events": [{"name": "a", "frame": 1}]});
        std::fs::write(dir.join("cameras/p.json"), json!({"paths": [path(7), path(8)]}).to_string()).unwrap();
        std::fs::write(dir.join("project.json"), json!({"type": "scene", "file": "scene.json"}).to_string()).unwrap();
        let keys = json!({"options": {"fps": 10, "length": 10}, "c0": [{"frame": 0, "value": 1}, {"frame": 10, "value": 2}]});
        let script = "export function update(v) { return v; }";
        std::fs::write(
            dir.join("scene.json"),
            json!({"globalanimations": [{"id": 7, "options": {"fps": 20, "length": 40}}], "objects": [
                {"id": 1, "name": "Cam", "camera": "", "path": "cameras/p.json", "origin": {"value": "0 0 0", "animation": keys}, "fov": {"value": 40, "animation": keys}, "zoom": {"value": 2, "animation": keys}},
                {"id": 2, "name": "Cam2", "camera": "", "fov": {"value": 70, "script": script}, "zoom": {"value": 3, "script": script}}
            ]}).to_string(),
        ).unwrap();
        let sc = load(&Assets::open(&dir, None).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(sc.global_animations.iter().map(|g| g.id).collect::<Vec<_>>(), [7]);
        let p = &sc.cameras[0].paths;
        assert_eq!((p[0].fps(), p[0].duration(), p[0].playable(), p[0].events().len()), (20.0, 2.0, true, 1));
        assert!(!p[1].playable(), "the scene has no global animation 8");
        assert_eq!(sc.timelines.iter().map(|t| t.target.clone()).collect::<Vec<_>>(), [ScriptTarget::Origin(1), ScriptTarget::Fov(1), ScriptTarget::Zoom(1)]);
        assert_eq!(sc.scripts.iter().map(|s| s.target.clone()).collect::<Vec<_>>(), [ScriptTarget::Fov(2), ScriptTarget::Zoom(2)]);
        assert_eq!((sc.cameras[1].fov, sc.cameras[1].zoom), (70.0, 3.0));
    }
}
