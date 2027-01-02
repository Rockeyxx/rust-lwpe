//! Lazy QuickJS SceneScript runtime (`rquickjs`) for dynamic WE properties, time-of-day, and text.

use crate::audio::Spectrum;
use crate::media::{self, MediaEvent};
use crate::scene::{self, Assets, Image, Layer, Scene, ScriptTarget, ScriptVal};
use crate::text::{HAlign, TextSpec, VAlign};
use crate::timeline::{self, Cmd, Player};
use rquickjs::{Array, Context, Ctx, Object, Runtime, TypedArray, Value};
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

#[derive(Clone, Debug)]
pub struct LayerPatch {
    pub id: i64,
    pub visible: bool,
    pub alpha: f32,
    pub color: [f32; 3],
    pub origin: [f32; 3],
    pub scale: [f32; 3],
    pub angles: [f32; 3],
    pub text: Option<String>,
    pub tex_frame: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct FxPatch {
    pub obj_id: i64,
    pub fx_idx: usize,
    pub pass_idx: usize,
    pub name: String,
    pub vals: [f32; 4],
    pub len: usize,
}

#[derive(Clone, Debug)]
pub struct AnimPatch {
    pub obj_id: i64,
    pub anim_idx: usize,
    pub rate: Option<f32>,
    pub blend: Option<f32>,
    pub visible: Option<bool>,
    pub additive: Option<bool>,
    /// `Some(true)` = play, `Some(false)` = pause; combined with `reset = true` for `stop()`.
    pub playing: Option<bool>,
    pub reset: bool,
}

/// A new `fov` or `zoom` of a camera layer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraPatch {
    pub id: i64,
    pub fov: Option<f32>,
    pub zoom: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SoundCmd {
    Play(Option<f32>),
    Pause,
    Stop,
}

/// How a text layer is laid out after a script changed it. Lengths are bounded, whatever the script wrote.
#[derive(Clone, Debug)]
pub struct TextPatch {
    pub id: i64,
    spec: TextSpec,
    anchor: String,
}

impl TextPatch {
    /// Puts the script's values in place of the layer's own; only `font_path` stays.
    pub fn apply(&self, spec: &mut TextSpec, anchor: &mut String) {
        let font_path = std::mem::take(&mut spec.font_path);
        *spec = TextSpec { font_path, ..self.spec.clone() };
        anchor.clone_from(&self.anchor);
    }
}

/// A sound layer's `playbackmode`, `mintime` and `maxtime` (seconds) after a script changed one of them. Wallpaper Engine
/// reads them when a sound ends, so a change leaves what plays alone.
#[derive(Clone, Debug, PartialEq)]
pub struct SoundPatch {
    pub id: i64,
    pub mode: String,
    pub mintime: f32,
    pub maxtime: f32,
}

/// Floats per vertex of the one format script geometry may use: POSITION (3), then UV_VEC4 (4).
pub const MODEL_VERTEX_FLOATS: usize = 7;
/// Limits on what a scene's scripts may create; the vertex limit keeps one model under 2 MB.
const MAX_MODEL_VERTS: usize = 65_536;
const MAX_MODELS: usize = 32;
const MAX_MODEL_LAYERS: usize = 64;
/// Animations that run or wait at once, and `then` callbacks of one animation.
const MAX_TWEENS: usize = 1024;
const MAX_TWEEN_LISTENERS: usize = 256;
/// Material values scripts add by name, over all effects and passes.
const MAX_SCRIPT_FX: usize = 4096;
/// Maximum layers created via `thisScene.duplicateLayer` in one scene session.
const MAX_DUPLICATED_LAYERS: usize = 256;
/// Maximum particles emitted per emitter by `emitParticles(count)` in one tick (matching `lib.sceneScript.d.ts`).
const MAX_PARTICLE_EMIT: u32 = 10_000;
/// Maximum queued `IEffect.executeMaterialFunction` calls per tick.
const MAX_MAT_FN_CALLS: usize = 64;
const MAX_LAYER_PROPS: usize = 1024;
const MAX_LIGHTS: usize = 256;
const MAX_MAT_STATES: usize = 4096;

/// A layer created by `thisScene.duplicateLayer(layer)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicatedLayer {
    pub source_id: i64,
    pub id: i64,
    pub parent: Option<i64>,
}

/// Fog settings on `thisScene` (`ISceneProperties`) after a script changed any fog parameter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SceneFogPatch {
    pub distance_enabled: bool,
    pub distance_color: [f32; 3],
    pub distance_start: f32,
    pub distance_end: f32,
    pub distance_start_density: f32,
    pub distance_end_density: f32,
    pub height_enabled: bool,
    pub height_color: [f32; 3],
    pub height_start: f32,
    pub height_end: f32,
    pub height_start_density: f32,
    pub height_end_density: f32,
}

/// Live light layer properties after a script mutated an `ILightLayer`.
#[derive(Clone, Debug, PartialEq)]
pub struct LightPatch {
    pub id: i64,
    pub light: String,
    pub visible: bool,
    pub color: [f32; 3],
    pub origin: [f32; 3],
    /// Euler angles in radians, matching `LayerPatch.angles` and `scene::Xform.angles`.
    pub angles: [f32; 3],
    pub intensity: f32,
    pub radius: f32,
    pub exponent: f32,
    pub innercone: f32,
    pub outercone: f32,
    pub lightsourcesize: f32,
    pub controlpoint: [f32; 3],
    pub cascades: [f32; 3],
    pub density: f32,
    pub volumetricsscattering: f32,
    pub volumetricsexponent: f32,
    pub distance: f32,
    pub castvolumetrics: bool,
}

/// Script update to a particle system's `controlpoint0..7` or `controlpointangle0..7`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParticleCpPatch {
    pub id: i64,
    pub index: usize,
    pub pos: Option<[f32; 3]>,
    pub angle: Option<[f32; 3]>,
}

/// Material render-state properties changed on an `IMaterial` (`getMaterial()` / `thisObject`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaterialStatePatch {
    pub obj_id: i64,
    pub fx_idx: usize,
    pub pass_idx: usize,
    pub blending: String,
    pub colorwrite: bool,
    pub depthtest: bool,
    pub depthwrite: bool,
    pub cullmode: String,
}

/// A custom effect render function call from `IEffect.executeMaterialFunction(functionName)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaterialFnCall {
    pub obj_id: i64,
    pub fx_idx: usize,
    pub function_name: String,
}

/// Extended text rendering/style properties changed on an `ITextLayer`.
#[derive(Clone, Debug, PartialEq)]
pub struct TextStylePatch {
    pub id: i64,
    pub depthtest: bool,
    pub font: String,
    pub backgroundbrightness: f32,
    pub spacing: [f32; 2],
    pub msdf: bool,
    pub outline: bool,
    pub blur: bool,
    pub dropshadow: bool,
    pub outlinethickness: f32,
    pub outlinecolor: [f32; 3],
    pub blursize: f32,
    pub dropshadowsize: f32,
    pub dropshadowopacity: f32,
    pub dropshadowcolor: [f32; 3],
    pub dropshadowoffset: [f32; 2],
}

/// Sprite layer properties changed on an `ISpriteLayer`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpritePatch {
    pub id: i64,
    pub size: f32,
    pub pivot: [f32; 2],
    pub brightness: f32,
    pub orientation: i32,
    pub axis: [f32; 3],
    pub rotation: f32,
    pub occlusiontestscale: f32,
}

/// Playback/seek command sent to an `IVideoTexture`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VideoCmd {
    Play,
    Pause,
    Stop,
    Seek(f32),
    Rate(f32),
    Loop(bool),
}

/// Path-follow settings on an `ILayerBase` after a script mutated `pathfollow`, `pathprogress`, or `pathalign`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PathFollowPatch {
    pub id: i64,
    pub follow: bool,
    pub progress: f32,
    pub align: bool,
}

/// State-machine target request sent via `IAnimationLayer.requestTarget(target, options)`.
#[derive(Clone, Debug, PartialEq)]
pub struct AnimTargetRequest {
    pub obj_id: i64,
    pub anim_idx: usize,
    pub target: String,
    pub policy: String,
    pub blend: Option<f32>,
}

/// Geometry a script made with `thisScene.createModelData`: whole triangles of finite floats.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelData {
    pub id: i64,
    pub material: String,
    pub verts: Vec<f32>,
}

/// A layer a script made with `thisScene.createLayer({ model })`. Its properties follow as a `LayerPatch`.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelLayer {
    pub id: i64,
    pub name: String,
    /// The `ModelData` it draws.
    pub model: i64,
    /// How many of the scene's own layers come before it.
    pub index: usize,
}

#[derive(Clone, Debug, Default)]
pub struct ScriptPatch {
    pub layers: Vec<LayerPatch>,
    pub fx: Vec<FxPatch>,
    pub anims: Vec<AnimPatch>,
    pub sounds: Vec<(i64, SoundCmd)>,
    /// Layers that changed parents, and the new one.
    pub parents: Vec<(i64, Option<i64>)>,
    pub fx_vis: Vec<(i64, usize, bool)>,
    /// Commands scripts sent to keyframe timelines: (track index, command).
    pub timeline: Vec<(usize, Cmd)>,
    /// The camera a script set with `thisScene.setCameraTransforms`.
    pub camera: Option<scene::Camera>,
    /// A new `thisScene.fov`, in degrees.
    pub fov: Option<f32>,
    /// Active `ICamera` layer frame when a visible camera layer drives the view this tick.
    pub camera_layer: Option<crate::camera_path::CameraFrame>,
    /// Values timelines give camera layers. With scripts in the scene, `camera_layer` has them already.
    pub cameras: Vec<CameraPatch>,
    /// Only the first tick, which runs while the scene loads, creates models and their layers. Layers come in draw order.
    pub models: Vec<ModelData>,
    pub model_layers: Vec<ModelLayer>,
    /// New vertices from `IModelData.applyData` or `replaceData`, by model id. Only `replaceData` sends more than the model had.
    pub model_verts: Vec<(i64, Vec<f32>)>,
    /// Models `thisScene.destroyModelData` ended and no layer uses any more.
    pub freed_models: Vec<i64>,
    /// After `thisScene.sortLayer`: the ids of all layers, script-made ones too, in draw order.
    pub order: Option<Vec<i64>>,
    pub texts: Vec<TextPatch>,
    pub sound_props: Vec<SoundPatch>,
    /// Image layers with a new `alignment`.
    pub alignments: Vec<(i64, String)>,
    /// Layers created by `thisScene.duplicateLayer`.
    pub duplicated_layers: Vec<DuplicatedLayer>,
    /// `thisScene.clearenabled` when changed by a script.
    pub scene_clear_enabled: Option<bool>,
    /// `(windenabled, winddirection, windstrength)` when changed by a script.
    pub scene_wind: Option<(bool, [f32; 3], f32)>,
    /// `(gravitydirection, gravitystrength)` when changed by a script.
    pub scene_gravity: Option<([f32; 3], f32)>,
    /// Scene fog parameters when changed by a script.
    pub scene_fog: Option<SceneFogPatch>,
    /// `thisScene.transparentsorting` when changed by a script.
    pub scene_transparent_sorting: Option<bool>,
    /// Light layers mutated by scripts.
    pub lights: Vec<LightPatch>,
    /// Particle control point position/angle overrides from `IParticleSystemInstance`.
    pub particle_cps: Vec<ParticleCpPatch>,
    /// Burst particle emission requests `(layer_id, count)` from `IParticleSystem.emitParticles`.
    pub particle_emits: Vec<(i64, u32)>,
    /// Render-state changes on `IMaterial` objects.
    pub material_states: Vec<MaterialStatePatch>,
    /// `IEffect.executeMaterialFunction` invocations.
    pub material_fn_calls: Vec<MaterialFnCall>,
    /// Spatial sound updates `(id, attenuation, mindistance)` from `ISoundLayer`.
    pub sound_spatial: Vec<(i64, f32, f32)>,
    /// Extended text style updates from `ITextLayer`.
    pub text_styles: Vec<TextStylePatch>,
    /// Sprite layer property updates from `ISpriteLayer`.
    pub sprites: Vec<SpritePatch>,
    /// Layers whose `disablepropagation` changed.
    pub disable_propagation: Vec<(i64, bool)>,
    /// Layers whose `pathfollow`, `pathprogress`, or `pathalign` changed.
    pub path_follows: Vec<PathFollowPatch>,
    /// Video texture commands `(layer_id, cmd)` from `IVideoTexture`.
    pub video_cmds: Vec<(i64, VideoCmd)>,
    /// State-machine animation target requests from `IAnimationLayer.requestTarget`.
    pub anim_target_requests: Vec<AnimTargetRequest>,
}

pub struct ScriptRuntime {
    _rt: Runtime,
    ctx: Context,
    has_audio: bool,
    pub cursor_ids: HashSet<i64>,
    not_solid: HashSet<i64>,
    pub uses_media: bool,
    /// Layers JS snapshots every tick.
    watched: HashSet<i64>,
    /// Per timeline track: the JS value it writes (gated on the layer being watched), if scripts can see it.
    tl_dst: Vec<Option<(Option<i64>, String)>>,
    /// Timeline tracks scripts hold an IAnimation for.
    anims: Vec<usize>,
    /// Some script reads `input`, so the cursor goes to JS every frame, not only with cursor events.
    pub reads_input: bool,
    /// The `engine.screenResolution` JS holds.
    screen: [f32; 2],
    /// The renderer has set `screen`, so a new size is a change scripts hear about.
    sized: bool,
    /// Some script calls createModelData, so `tick` looks for models.
    makes_models: bool,
    /// No tick has run yet.
    loading: bool,
}

const PRELUDE_JS: &str = r#"
if (typeof Vec3 !== 'undefined') {
  for (const [alias, target] of [['r','x'],['g','y'],['b','z']]) {
    Object.defineProperty(Vec3.prototype, alias, {
      get() { return this[target]; },
      set(v) { this[target] = v; },
      configurable: true
    });
  }
}
if (typeof Vec4 !== 'undefined') {
  for (const [alias, target] of [['r','x'],['g','y'],['b','z'],['a','w']]) {
    Object.defineProperty(Vec4.prototype, alias, {
      get() { return this[target]; },
      set(v) { this[target] = v; },
      configurable: true
    });
  }
}
// ILocalStorage as scenescript64.dll does it: keys must be strings, values are kept as JSON, a missing key reads
// undefined, and set(key, undefined) removes the key from the screen location whatever its location argument says.
globalThis.__globalScope = false;
globalThis.localStorage = globalThis.localstorage = (function() {
  const LIMIT = 100000; // bytes of serialized values per location (lib.sceneScript.d.ts); the same again for keys
  const empty = () => ({ items: new Map(), values: 0, keys: 0 });
  const stores = { screen: empty(), global: empty() };
  const bucket = loc => loc === 'global' ? 'global' : 'screen';
  const key = k => {
    if (typeof k !== 'string') throw new TypeError('LocalStorage key not a string.');
    return k;
  };
  // UTF-8 length, counted only as far as needed to know it is over LIMIT
  const bytes = s => {
    let n = 0;
    for (let i = 0; i < s.length && n <= LIMIT; i++) {
      const c = s.charCodeAt(i);
      if (c >= 0xd800 && c <= 0xdbff && i + 1 < s.length && (s.charCodeAt(i + 1) & 0xfc00) === 0xdc00) {
        n += 4;
        i++;
      } else {
        n += c < 0x80 ? 1 : c < 0x800 ? 2 : 3;
      }
    }
    return n;
  };
  const drop = (s, k) => {
    const e = s.items.get(k);
    if (!e) return false;
    s.items.delete(k);
    s.values -= e.size;
    s.keys -= e.keySize;
    return true;
  };
  return {
    get(k, loc) {
      const e = stores[bucket(loc)].items.get(key(k));
      return e ? JSON.parse(e.json) : undefined;
    },
    set(k, v, loc) {
      if (globalThis.__globalScope) throw new Error('LocalStorageSet cannot be called from global scope.');
      k = key(k);
      if (v === undefined) { drop(stores[bucket(loc)], k); return; }
      const json = JSON.stringify(v) ?? 'null';
      const s = stores[bucket(loc)], old = s.items.get(k);
      const size = bytes(json), keySize = old ? old.keySize : bytes(k);
      const values = s.values - (old ? old.size : 0) + size, keys = s.keys + (old ? 0 : keySize);
      if (values > LIMIT || keys > LIMIT) throw new Error('LocalStorageSet failed: over 100000 bytes.');
      s.items.set(k, { json, size, keySize });
      s.values = values;
      s.keys = keys;
    },
    delete(k, loc) { return drop(stores[bucket(loc)], key(k)); },
    remove(k, loc) { return this.delete(k, loc); },
    clear(loc) { stores[bucket(loc)] = empty(); return true; }
  };
})();
Object.defineProperties(globalThis.localStorage, {
  LOCATION_GLOBAL: { value: 'global', writable: false, enumerable: true, configurable: false },
  LOCATION_SCREEN: { value: 'screen', writable: false, enumerable: true, configurable: false }
});
globalThis.MediaPlaybackEvent = globalThis.MediaPlaybackEvent || { PLAYBACK_STOPPED: 0, PLAYBACK_PLAYING: 1, PLAYBACK_PAUSED: 2 };
globalThis.console = globalThis.console || { log() {}, info() {}, warn() {}, error() {}, debug() {} };
globalThis.shared = globalThis.shared || Object.create(null);
globalThis.__modules = Object.create(null);
globalThis.__layers = Object.create(null);
globalThis.__order = [];
globalThis.__orderDirty = false; // sortLayer changed it
globalThis.__layersByName = Object.create(null);
globalThis.__layerOf = new WeakMap(); // layers, and the proxies scripts hold of them, to the layer
globalThis.__watchedSet = new Set();
globalThis.__watchedIds = [];
globalThis.__validObjects = new WeakSet();
globalThis.__markValid = function(o) {
  if (o !== null && typeof o === 'object') globalThis.__validObjects.add(o);
  return o;
};
globalThis.__watchId = function(id) {
  if (!globalThis.__watchedSet.has(id)) {
    globalThis.__watchedSet.add(id);
    globalThis.__watchedIds.push(id);
  }
};
// Watch a listed layer only once a script writes to it, so listing a whole scene stays cheap.
globalThis.__watchOnWrite = function(l) {
  if (globalThis.__watchedSet.has(l.id) || l.__lazy) return l;
  const vals = {};
  Object.defineProperty(l, '__lazy', { value: true, configurable: true });
  for (const k of ['visible', 'alpha', 'color', 'origin', 'scale', 'angles', 'text']) {
    vals[k] = l[k];
    Object.defineProperty(l, k, {
      get() { return vals[k]; },
      set(v) {
        vals[k] = v;
        for (const n in vals) Object.defineProperty(l, n, { value: vals[n], writable: true, enumerable: true, configurable: true });
        delete l.__lazy;
        globalThis.__watchId(l.id);
      },
      enumerable: true, configurable: true
    });
  }
  return l;
};
// The layer a script means by an index, a name, an ID string or the layer itself, or null.
globalThis.__findLayer = function(which) {
  if (typeof which === 'number') return Number.isInteger(which) && which >= 0 && which < globalThis.__order.length ? __alive(globalThis.__order[which]) : null;
  if (typeof which === 'string') return __alive(globalThis.__layersByName[which]) || __alive(globalThis.__layers[which]);
  return __alive(globalThis.__layerOf.get(which));
};
// destroyLayer hides a layer from lookups at once; those in __doomed keep their place until the frame's scripts have run.
globalThis.__gone = new WeakSet();
globalThis.__doomed = [];
function __alive(l) { return l && !globalThis.__gone.has(l) ? l : null; }
// `thisObject` of a script on a layer property: the layer, with a getAnimation() that means that property.
globalThis.__boundLayer = function(l, getAnimation) {
  const p = globalThis.__markValid(new Proxy(l, { get(t, k) { return k === 'getAnimation' ? getAnimation : t[k]; } }));
  if (globalThis.__layerOf.has(l)) globalThis.__layerOf.set(p, l);
  return p;
};
globalThis.__fxSlots = Object.create(null);
globalThis.__fxList = [];
// One value of an effect pass, of a model's own material (fxIdx -1) or of a particle instance (fxIdx -2).
globalThis.__fxKey = (objId, fxIdx, passIdx, name) => objId + ':' + fxIdx + ':' + passIdx + ':' + name.toLowerCase();
globalThis.__fxSlot = function(objId, fxIdx, passIdx, name, val) {
  const k = __fxKey(objId, fxIdx, passIdx, name);
  return __fxSlots[k] || (__fxSlots[k] = __fxList[__fxList.push({ objId, fxIdx, passIdx, name, isVec: typeof val === 'object', val, dirty: false }) - 1]);
};
// The same for a name a script picked, or null when that is new and scripts have added too many.
globalThis.__fxAdded = 0;
globalThis.__scriptFxSlot = function(objId, fxIdx, passIdx, name, val) {
  if (!__fxSlots[__fxKey(objId, fxIdx, passIdx, name)]) {
    if (globalThis.__fxAdded >= globalThis.__limits.fx) return null;
    globalThis.__fxAdded += 1;
  }
  return __fxSlot(objId, fxIdx, passIdx, name, val);
};
// IMaterial render-state validators and tracking (blending, colorwrite, depthtest, depthwrite, cullmode).
globalThis.__matPropSpec = {
  blending: (v, old) => typeof v !== 'string' ? old : (['normal', 'translucent', 'additive', 'alphatocoverage', 'screen', 'multiply', 'subtractive', 'exclusion', 'lighten', 'darken', 'modulate2x', 'negativetint', 'inversemultiply', 'modulatedadditive'].includes(v) ? v : 'normal'),
  colorwrite: (v, old) => typeof v !== 'string' ? old : (v === 'disabled' || v === 'enabled' ? v : 'disabled'),
  depthtest: (v, old) => typeof v !== 'string' ? old : (v === 'disabled' || v === 'enabled' ? v : 'disabled'),
  depthwrite: (v, old) => typeof v !== 'string' ? old : (v === 'disabled' || v === 'enabled' ? v : 'disabled'),
  cullmode: (v, old) => typeof v !== 'string' ? old : (v === 'normal' || v === 'nocull' ? v : 'normal')
};
globalThis.__matStates = Object.create(null);
globalThis.__matStateDirty = new Set();
globalThis.__fxFnCalls = [];
globalThis.__getMatState = function(objId, fxIdx, passIdx, init) {
  const k = objId + ':' + fxIdx + ':' + passIdx;
  if (!globalThis.__matStates[k]) {
    const s = init || {};
    globalThis.__matStates[k] = {
      objId, fxIdx, passIdx,
      blending: globalThis.__matPropSpec.blending(s.blending, 'translucent'),
      colorwrite: globalThis.__matPropSpec.colorwrite(s.colorwrite, 'enabled'),
      depthtest: globalThis.__matPropSpec.depthtest(s.depthtest, 'disabled'),
      depthwrite: globalThis.__matPropSpec.depthwrite(s.depthwrite, 'disabled'),
      cullmode: globalThis.__matPropSpec.cullmode(s.cullmode, 'nocull')
    };
  }
  return globalThis.__matStates[k];
};
globalThis.__takeMatStates = function() {
  if (globalThis.__matStateDirty.size === 0) return null;
  const out = [];
  for (const m of globalThis.__matStateDirty) {
    if (out.length >= 4096) break;
    out.push([m.objId, m.fxIdx, m.passIdx, m.blending, m.colorwrite, m.depthtest, m.depthwrite, m.cullmode]);
    globalThis.__matStateDirty.delete(m);
  }
  return out.length > 0 ? JSON.stringify(out) : null;
};
// IMaterial or IParticleSystemInstance: those values as properties. `bound` is the property getAnimation() means without a name.
globalThis.__fxObject = function(objId, fxIdx, passIdx, vals, bound, matState) {
  for (const n in vals) __fxSlot(objId, fxIdx, passIdx, n, vals[n]);
  const isMat = fxIdx !== -2;
  const ms = isMat ? globalThis.__getMatState(objId, fxIdx, passIdx, matState) : null;
  const own = { getAnimation(n) { return globalThis.__tlFind(n === undefined ? bound : n, objId, fxIdx, passIdx); } };
  return globalThis.__markValid(new Proxy(own, {
    get(t, n) {
      if (n in t || typeof n !== 'string') return t[n];
      if (isMat && Object.prototype.hasOwnProperty.call(globalThis.__matPropSpec, n)) return ms[n];
      const s = __fxSlots[__fxKey(objId, fxIdx, passIdx, n)];
      return s && s.val;
    },
    set(t, n, v) {
      if (isMat && typeof n === 'string' && Object.prototype.hasOwnProperty.call(globalThis.__matPropSpec, n)) {
        const next = globalThis.__matPropSpec[n](v, ms[n]);
        if (next !== ms[n]) {
          ms[n] = next;
          globalThis.__matStateDirty.add(ms);
        }
        return true;
      }
      if (v === undefined || v === null) return true;
      const s = __scriptFxSlot(objId, fxIdx, passIdx, String(n), typeof v === 'object' ? new Vec3(0, 0, 0) : 0);
      if (s) __writeFx(s, v);
      return true;
    }
  }));
};
globalThis.__fxvList = [];
globalThis.__fxByName = Object.create(null); // no Object.prototype here or in its entries: effects can be called `toString`
globalThis.__fxvByKey = {};
globalThis.__fxPasses = {}; // how many passes each effect of an object has
globalThis.__setMaterialProperty = function(e, name, v) {
  const val = __constantValue(v);
  if (typeof name !== 'string' || val === undefined) return;
  // scripts can call this on anything
  const passes = Object.hasOwn(globalThis.__fxPasses, e?.objId) ? (globalThis.__fxPasses[e.objId]?.[e?.fxIdx] | 0) : 0;
  // the renderer skips the passes whose material has no such value
  for (let pass = 0; pass < passes; pass++) {
    const s = __scriptFxSlot(e.objId, e.fxIdx, pass, name, val);
    if (s) Object.assign(s, { val, isVec: typeof val === 'object', dirty: true });
  }
};
// A copy of a finite number, Vec2, Vec3 or Vec4; undefined for anything else.
function __constantValue(v) {
  if (typeof v === 'number') return Number.isFinite(v) ? v : undefined;
  const T = [Vec2, Vec3, Vec4].find(T => v instanceof T);
  if (!T) return undefined;
  const c = __components(v, T);
  return c.every(Number.isFinite) ? new T(...c) : undefined;
}
function __components(v, T) { return ['x', 'y', 'z', 'w'].slice(0, T === Vec2 ? 2 : T === Vec3 ? 3 : 4).map(k => v[k]); }
// The passes of each effect of an object as { path, vals(), state } of their material, or null for a copy; only when a script calls getMaterial.
globalThis.__fxMaterials = {};
globalThis.__fxMaterial = function(objId, fxIdx, which) {
  const all = globalThis.__fxMaterials[objId]?.[fxIdx] || [];
  const i = typeof which === 'string' ? all.findLastIndex(m => m && m.path.toLowerCase() === which.toLowerCase()) : which;
  const m = Number.isInteger(i) ? all[i] : null;
  return m ? m.object || (m.object = globalThis.__fxObject(objId, fxIdx, i, m.vals(), undefined, m.state)) : null;
};
globalThis.__fxVis = (objId, fxIdx, v, name) => globalThis.__fxvByKey[objId + ':' + fxIdx] || (globalThis.__fxvByKey[objId + ':' + fxIdx] = globalThis.__fxvList[globalThis.__fxvList.push(globalThis.__markValid({ objId, fxIdx, name, _v: v, dirty: false,
  get visible() { return this._v; }, set visible(x) { if (typeof x === 'boolean' && x !== this._v) { this._v = x; this.dirty = true; } },
  setMaterialProperty(name, v) { globalThis.__setMaterialProperty(this, name, v); },
  executeMaterialFunction(fnName) {
    if (typeof fnName !== 'string' || fnName.length === 0 || fnName.length > 128) return;
    if (globalThis.__fxFnCalls.length >= globalThis.__limits.matFnCalls) return;
    globalThis.__fxFnCalls.push([this.objId, this.fxIdx, fnName]);
  },
  getMaterialCount() { return globalThis.__fxPasses[objId]?.[fxIdx] | 0; },
  getMaterial(which) { return globalThis.__fxMaterial(objId, fxIdx, which); },
  setShaderConstantValue() {}, getShaderConstantValue() { return 0; } })) - 1]);
globalThis.__fxInfo = {}; // [name, visible] of each effect of an object; visible is null when the renderer cannot switch it off
globalThis.__fxAt = function(objId, i) {
  const info = globalThis.__fxInfo[objId]?.[i];
  if (!info) return null;
  const e = globalThis.__fxVis(objId, i, info[1] ?? true, info[0]);
  if (info[1] === null) Object.defineProperty(e, 'visible', { get() { return true; }, set() {}, enumerable: true, configurable: true });
  return e;
};
globalThis.__animSlots = Object.create(null);
globalThis.__animList = [];
globalThis.__scripts = [];
globalThis.__soundCmds = [];
globalThis.__timers = [];
globalThis.__audioCache = Object.create(null);
globalThis.engine = {
  runtime: 0,
  frametime: 0.016,
  // ScriptRuntime::new does not receive the real output resolution, so this starts at the scene resolution;
  // the renderer then sets the render area's size every frame (set_screen).
  screenResolution: new Vec2(1920, 1080),
  canvasSize: new Vec2(1920, 1080),
  userProperties: Object.create(null),
  AUDIO_RESOLUTION_16: 16,
  AUDIO_RESOLUTION_32: 32,
  AUDIO_RESOLUTION_64: 64,
  isRunningInEditor() { return false; },
  isWallpaper() { return true; },
  isDesktopDevice() { return true; },
  isMobileDevice() { return false; },
  isPortrait() { return globalThis.engine.screenResolution.y > globalThis.engine.screenResolution.x; },
  isLandscape() { return globalThis.engine.screenResolution.x >= globalThis.engine.screenResolution.y; },
  isScreensaver() { return false; },
  isObjectValid(object) {
    return object !== null && typeof object === 'object' && [object, globalThis.__layerOf.get(object) || object].every(o => globalThis.__validObjects.has(o));
  },
  openUserShortcut() {},
  // IAssetHandle is the registered path (lib.sceneScript.d.ts)
  registerAsset(path) {
    return typeof path === 'string' && path !== '' && !path.startsWith('/') && !path.includes('..') && !path.includes('\\') && !/[\x00-\x1f\x7f]/.test(path) ? path : null;
  },
  registerAudioBuffers(res) {
    res = Number(res) || 16;
    if (!globalThis.__audioCache[res]) {
      globalThis.__audioCache[res] = {
        left: new Float32Array(res),
        right: new Float32Array(res),
        average: new Float32Array(res)
      };
    }
    return globalThis.__audioCache[res];
  },
  setInterval(fn, ms) {
    ms = Number(ms);
    return (typeof fn === 'function' && ms > 0) ? globalThis.__addTimer(fn, true, ms / 1000) : null;
  },
  setTimeout(fn, ms) {
    return typeof fn === 'function' ? globalThis.__addTimer(fn, false, Math.max(0, Number(ms) || 0) / 1000) : null;
  },
  clearInterval(cancel) { if (typeof cancel === 'function') cancel(); },
  clearTimeout(cancel) { if (typeof cancel === 'function') cancel(); }
};
globalThis.__addTimer = function(fn, interval, period) {
  const t = { fn, interval, period, next: globalThis.engine.runtime + period, dead: false };
  globalThis.__timers.push(t);
  return () => { t.dead = true; };
};
Object.defineProperty(globalThis.engine, 'timeOfDay', {
  get() {
    const d = new Date();
    return (d.getHours() * 3600 + d.getMinutes() * 60 + d.getSeconds() + d.getMilliseconds() / 1000) / 86400;
  },
  configurable: true
});
globalThis.thisScene = {
  getLayer(which) {
    const l = typeof which === 'string' || typeof which === 'number' ? globalThis.__findLayer(which) : null;
    if (l) globalThis.__watchId(l.id);
    return l;
  },
  getLayerByID(id) {
    const l = typeof id === 'string' || typeof id === 'number' ? __alive(globalThis.__layers[id]) : null;
    if (!l) return null;
    globalThis.__watchId(l.id);
    return l;
  },
  getLayerIndex(which) { return globalThis.__order.indexOf(globalThis.__findLayer(which)); },
  getLayerCount() {
    return globalThis.__order.length - globalThis.__doomed.length;
  },
  enumerateLayers() {
    return globalThis.__order.filter(__alive).map(l => globalThis.__watchOnWrite(l));
  },
  destroyLayer(which) {
    if (globalThis.__globalScope) throw new Error('destroyLayer cannot be called from global scope.');
    const l = globalThis.__findLayer(which);
    if (!l) return false;
    globalThis.__gone.add(l);
    globalThis.__doomed.push(l);
    return true;
  },
  duplicateLayer(which) {
    if (globalThis.__globalScope) throw new Error('duplicateLayer cannot be called from global scope.');
    if (globalThis.__dupCount >= globalThis.__limits.duplicates) return null;
    const root = globalThis.__findLayer(which);
    if (!root) return null;
    // Collect root and live descendant subtree with cycle protection and early cap exit.
    const nodes = [];
    const seen = new Set();
    const queue = [root];
    const remaining = globalThis.__limits.duplicates - globalThis.__dupCount;
    while (queue.length > 0) {
      const cur = queue.shift();
      if (!cur || seen.has(cur) || !__alive(cur)) continue;
      seen.add(cur);
      nodes.push(cur);
      if (nodes.length > remaining) return null;
      for (const child of globalThis.__order) {
        if (child.__parent === cur.id && __alive(child) && !seen.has(child)) queue.push(child);
      }
    }
    const idMap = new Map();
    const created = [];
    for (const src of nodes) {
      let id = globalThis.__nextSynthId--;
      while (id in globalThis.__layers) id = globalThis.__nextSynthId--;
      idMap.set(src.id, id);
      const newParent = src === root ? src.__parent : (idMap.has(src.__parent) ? idMap.get(src.__parent) : null);
      const c = __toVec3(src.color, new Vec3(1, 1, 1));
      const o = __toVec3(src.origin, new Vec3(0, 0, 0));
      const s = __toVec3(src.scale, new Vec3(1, 1, 1));
      const a = __toVec3(src.angles, new Vec3(0, 0, 0));
      const sz = src.size && typeof src.size === 'object' ? [Number(src.size.x) || 0, Number(src.size.y) || 0] : [0, 0];
      const pd = src.parallaxDepth ? [src.parallaxDepth.x, src.parallaxDepth.y] : [0, 0];
      const dup = globalThis.__makeLayer(
        id, src.name, !!src.visible, typeof src.alpha === 'number' ? src.alpha : 1,
        [c.x, c.y, c.z], [o.x, o.y, o.z], [s.x, s.y, s.z], [a.x, a.y, a.z],
        sz, typeof src.text === 'string' ? src.text : '', !!src.solid, pd, newParent
      );
      dup.__pathfollow = !!src.__pathfollow;
      dup.__pathprogress = Number.isFinite(src.__pathprogress) ? src.__pathprogress : 0;
      dup.__pathalign = !!src.__pathalign;
      dup.__sortorder = Number.isFinite(src.__sortorder) ? src.__sortorder : 0;
      dup.__disablepropagation = !!src.__disablepropagation;
      dup.__attachments = Array.isArray(src.__attachments)
        ? src.__attachments.map(at => ({ name: at.name, origin: at.origin.slice(), angles: at.angles.slice() }))
        : [];
      if (src.__props) {
        const cloned = {};
        for (const [k, v] of Object.entries(src.__props.vals)) cloned[k] = Array.isArray(v) ? v.slice() : v;
        globalThis.__giveProps(id, src.__props.kind, cloned);
      }
      if (typeof src.volume === 'number') {
        dup.volume = src.volume;
        dup.__playing = false;
      }
      if (src.__isParticle && src.instance) {
        const pvals = {};
        for (const k of ['alpha', 'size', 'count', 'speed', 'lifetime', 'rate', 'brightness', 'colorn']) {
          const v = src.instance[k];
          if (v !== undefined) pvals[k] = v instanceof Vec3 ? new Vec3(v.x, v.y, v.z) : v;
        }
        for (let i = 0; i < 8; i++) {
          for (const k of ['controlpoint' + i, 'controlpointangle' + i]) {
            const v = src.instance[k];
            if (v instanceof Vec3) pvals[k] = new Vec3(v.x, v.y, v.z);
          }
        }
        globalThis.__setupParticle(id, pvals);
      }
      if (src.__vtState) globalThis.__setupVideoTexture(id, src.__vtState.duration);
      if (dup.__sortorder !== 0) __applySortOrder();
      else globalThis.__orderDirty = true;
      globalThis.__watchId(id);
      globalThis.__dupCount += 1;
      globalThis.__dupLayers.push([src.id, id, newParent]);
      created.push(dup);
    }
    return created[0] || null;
  },
  // As wallpaper64.exe: the layer comes out first, then goes in at the index as a 32-bit integer; one past the end, or a
  // negative one, means the end.
  sortLayer(which, index) {
    if (globalThis.__globalScope) throw new Error('sortLayer cannot be called from global scope.');
    const l = globalThis.__findLayer(which), order = globalThis.__order;
    if (!l || typeof index !== 'number') return false;
    const from = order.indexOf(l), to = Math.min(index >>> 0, order.length - 1);
    order.splice(from, 1);
    order.splice(to, 0, l);
    if (to !== from) globalThis.__orderDirty = true;
    return true;
  },
  getAnimation(n) { return globalThis.__tlFind(n); },
  getInitialLayerConfig(name) {
    return globalThis.__layersByName[name] || null;
  },
  // `self` is the calling script's layer, which its own thisScene fills in for BEFORE and AFTER
  createLayer(cfg, where, self) {
    const m = cfg !== null && typeof cfg === 'object' ? globalThis.__modelOf.get(cfg) || globalThis.__modelOf.get(cfg.model) : undefined;
    if (m) return globalThis.__createModelLayer(m, cfg, where, self);
    return {
      visible: true, alpha: 1, color: new Vec3(1,1,1), origin: new Vec3(0,0,0),
      scale: new Vec3(1,1,1), angles: new Vec3(0,0,0), size: new Vec2(1,1), text: '',
      getEffect() { return null; },
      getEffectCount() { return 0; },
      getTextureAnimation() { return { pause(){}, play(){}, stop(){}, setFrame(){}, getFrame(){ return 0; } }; },
      play(){}, stop(){}, isPlaying(){ return false; }
    };
  },
  createModelData(cfg) {
    const limits = globalThis.__limits;
    if (!globalThis.__loading) throw new Error('createModelData only works while the scene loads.');
    if (globalThis.__models.length >= limits.models) throw new Error('Too many models.');
    const shapes = cfg !== null && typeof cfg === 'object' ? cfg.shapes : null;
    if (!Array.isArray(shapes) || shapes.length === 0) throw new Error('Shapes missing.');
    const s = shapes[0];
    if (s === null || typeof s !== 'object') throw new Error('Shapes missing.');
    if (shapes.length > 1 || (s.indexBuffer !== undefined && s.indexBuffer !== null)) throw new Error('Only one shape without an index buffer is supported.');
    if (!Array.isArray(s.vertexFormat) || s.vertexFormat.length === 0) throw new Error('Vertex format missing.');
    if (String(s.vertexFormat) !== globalThis.__modelFormat) throw new Error('Only the vertex format POSITION, UV_VEC4 is supported.');
    if (typeof s.material !== 'string' || s.material === '') throw new Error('Material missing.');
    const first = globalThis.__modelVerts(s.vertexBuffer, limits.floats);
    const md = typeof IModelData === 'function' ? new IModelData() : {};
    const m = { id: ++globalThis.__modelCount, md, material: s.material, size: first.length, dynamic: !!s.isVertexBufferDynamic, first, next: null, destroyed: false, freed: false };
    Object.defineProperty(md, 'id', { value: m.id, enumerable: true });
    Object.defineProperty(md, 'applyData', { value: shapes => globalThis.__applyData(m, shapes) });
    Object.defineProperty(md, 'replaceData', { value: shapes => globalThis.__replaceData(m, shapes) });
    globalThis.__models.push(m);
    globalThis.__modelOf.set(md, m);
    return globalThis.__markValid(md);
  },
  destroyModelData(md) {
    if (globalThis.__globalScope) throw new Error('destroyModelData cannot be called from global scope.');
    const m = globalThis.__modelOf.get(md);
    if (!m) return;
    m.destroyed = true;
    globalThis.__freeModel(m);
  },
  getActiveCamera() {
    const c = globalThis.__camActive;
    if (!c || !__alive(c)) return null;
    globalThis.__watchId(c.id);
    return c;
  },
  setActiveCamera(camera) {
    if (camera === null) {
      globalThis.__camOverride = null;
      return true;
    }
    let l = null;
    if (typeof camera === 'string') {
      l = globalThis.__order.find(o => o.name === camera && __alive(o) && globalThis.__camStates.has(o)) || null;
    } else if (camera !== null && typeof camera === 'object') {
      const raw = globalThis.__findLayer(camera);
      if (raw && globalThis.__camStates.has(raw)) l = raw;
    }
    if (!l || !__isWorldVisible(l)) return false;
    globalThis.__camOverride = l;
    return true;
  },
  // CameraTransforms (lib.sceneScript.d.ts): copies, so writing to one changes nothing until setCameraTransforms
  getCameraTransforms() {
    const c = globalThis.__cam;
    return { eye: new Vec3(c.eye[0], c.eye[1], c.eye[2]), center: new Vec3(c.center[0], c.center[1], c.center[2]), up: new Vec3(c.up[0], c.up[1], c.up[2]), zoom: c.zoom };
  },
  setCameraTransforms(t) {
    const v = k => {
      const x = t !== null && typeof t === 'object' ? t[k] : null;
      if (x === null || typeof x !== 'object') return null;
      const a = [x.x, x.y, x.z];
      return a.every(n => typeof n === 'number' && Number.isFinite(n) && Math.abs(n) <= 1e18) ? a.map(Math.fround) : null;
    };
    const eye = v('eye'), center = v('center'), up = v('up');
    if (!eye || !center || !up || !globalThis.__camOk(eye, center, up)) return false;
    const c = globalThis.__cam;
    c.eye = eye; c.center = center; c.up = up;
    const z = typeof t.zoom === 'number' ? t.zoom : NaN;
    if (Number.isFinite(z) && z > 0) c.zoom = z;
    c.dirty = true;
    return true;
  }
};
// Script geometry (IModelData), with the errors scenescript64.dll throws. `first` and `next` are vertices the renderer
// has not picked up yet; `tick` checks everything here again, as scripts can reach these objects.
globalThis.__loading = true;
globalThis.__models = [];
globalThis.__modelCount = 0;
globalThis.__freedModels = []; // what the renderer can let go of
globalThis.__modelOf = new WeakMap();
globalThis.__modelLayers = new Map(); // layers made from a model, to that model
globalThis.__modelFormat = 'position,uvVec4';
globalThis.__modelVerts = function(buf, max) {
  if (!(buf instanceof Float32Array) && !Array.isArray(buf)) throw new Error('Vertex buffer missing.');
  if (buf.length === 0 || buf.length % 7 !== 0) throw new Error('Inconsistent vertex buffer size');
  if (buf.length > max) throw new Error('Vertex buffer size cannot increase over ' + max + ' floats');
  return new Float32Array(buf);
};
globalThis.__modelShapes = arg => Array.isArray(arg) ? arg : arg !== null && typeof arg === 'object' && Array.isArray(arg.shapes) ? arg.shapes : [arg];
// Destroyed data stays in use while a layer draws it, as in wallpaper64.exe.
globalThis.__freeModel = function(m) {
  if (!m.destroyed || m.freed || [...globalThis.__modelLayers.values()].includes(m)) return;
  globalThis.__models.splice(globalThis.__models.indexOf(m), 1);
  globalThis.__validObjects.delete(m.md);
  if (!m.first) globalThis.__freedModels.push(m.id); // else the renderer never saw it
  m.freed = true;
  m.first = m.next = null;
};
globalThis.__applyData = function(m, arg) {
  if (m.freed) throw new Error('Invalid model data token');
  const shapes = __modelShapes(arg);
  if (shapes.length > 1) throw new Error('Cannot add shapes in IModelData.applyData');
  const s = shapes[0];
  if (s === undefined) return;
  if (s === null || s.vertexBuffer === null) throw new Error('Cannot delete shape or buffers in IModelData.applyData');
  if (s.material !== undefined && s.material !== m.material) throw new Error('Material cannot be changed in IModelData.applyData');
  if (s.vertexFormat !== undefined && String(s.vertexFormat) !== globalThis.__modelFormat) throw new Error('Vertex format cannot be changed in IModelData.applyData');
  if (s.vertexBuffer === undefined) return;
  if (m.size === 0) throw new Error('Cannot add shapes in IModelData.applyData');
  if (!m.dynamic) throw new Error('Model data not created as dynamic');
  m.next = globalThis.__modelVerts(s.vertexBuffer, m.size);
};
// Unlike applyData this may change the vertex count and the dynamic flag, and null deletes the shape. The renderer builds the
// material's pipeline once, so only data it has not picked up yet can change its material.
globalThis.__replaceData = function(m, arg) {
  if (globalThis.__updating) throw new Error('IModelData.replace cannot be called in update.');
  if (m.freed) throw new Error('Invalid model data token');
  const [s, ...more] = __modelShapes(arg);
  if (s === undefined || typeof s !== 'object') throw new Error('Shapes missing.');
  if (more.some(x => x !== null) || (s && s.indexBuffer !== undefined && s.indexBuffer !== null)) throw new Error('Only one shape without an index buffer is supported.');
  let verts = null;
  if (s) {
    if (s.vertexFormat !== undefined && String(s.vertexFormat) !== globalThis.__modelFormat) throw new Error('Only the vertex format POSITION, UV_VEC4 is supported.');
    if (s.material !== undefined && s.material !== m.material) {
      if (!m.first) throw new Error('Material cannot be changed once the scene has loaded.');
      if (typeof s.material !== 'string' || s.material === '') throw new Error('Material missing.');
    }
    if (s.vertexBuffer !== undefined || m.size === 0) verts = globalThis.__modelVerts(s.vertexBuffer, globalThis.__limits.floats);
    if (s.material !== undefined) m.material = s.material;
    if (s.isVertexBufferDynamic !== undefined) m.dynamic = !!s.isVertexBufferDynamic;
    if (!verts) return;
  }
  m.size = verts ? verts.length : 0;
  if (!verts) verts = new Float32Array(21); // a deleted shape: one triangle without an area, which draws nothing
  m.next = null;
  if (m.first) m.first = verts;
  else m.next = verts;
};
globalThis.__nextSynthId = -2;
globalThis.__dupCount = 0;
globalThis.__dupLayers = [];
globalThis.__createModelLayer = function(m, cfg, where, self) {
  const order = globalThis.__order;
  if (m.freed || !globalThis.__loading || globalThis.__modelLayers.size >= globalThis.__limits.layers) return null;
  let at = order.length;
  if (where === 'before' || where === 'after') {
    at = order.indexOf(self);
    if (at < 0) return null;
    if (where === 'after') at += 1;
  } else if (typeof where === 'number' && where >= 0 && where < at) {
    at = Math.floor(where);
  }
  let id = globalThis.__nextSynthId--; // -1 stands for a scene object without an id
  while (id in globalThis.__layers) id = globalThis.__nextSynthId--;
  const v3 = (v, def) => { const r = __toVec3(v, new Vec3(def, def, def)); return [r.x, r.y, r.z]; };
  const l = globalThis.__makeLayer(id, typeof cfg.name === 'string' ? cfg.name : '', cfg.visible === undefined || __toBool(cfg.visible),
    typeof cfg.alpha === 'number' ? cfg.alpha : 1, v3(cfg.color, 1), v3(cfg.origin, 0), v3(cfg.scale, 1), v3(cfg.angles, 0), [0, 0], '', true, [1, 1]);
  order.splice(at, 0, order.pop());
  globalThis.__watchId(id);
  globalThis.__modelLayers.set(l, m);
  return l;
};
// [id, material or null, vertices] for each new model, then for each applyData.
globalThis.__takeModels = function() {
  const out = [];
  for (const m of globalThis.__models) {
    if (m.first) { out.push([m.id, m.material, m.first]); m.first = null; }
    if (m.next) { out.push([m.id, null, m.next]); m.next = null; }
  }
  return out;
};
// Ends loading: [id, name, model id, scene layers before it] for each layer made, in draw order.
globalThis.__takeModelLayers = function() {
  globalThis.__loading = false;
  const out = [];
  let index = 0;
  for (const l of globalThis.__order) {
    const model = globalThis.__modelLayers.get(l);
    if (model === undefined) index += 1;
    else out.push([l.id, l.name, model.id, index]);
  }
  return out;
};
// Camera layers (ICamera / ICameraPath / CameraEvent / AnimationEvent) matching WE 2.9.23.
// Attach any static constants missing from an older WE baseclasses.js without overwriting existing ones.
function __ensureStatics(target, statics) {
  if (!target || !Object.isExtensible(target)) return target;
  for (const [k, v] of Object.entries(statics)) {
    if (target[k] === undefined) target[k] = v;
  }
  return target;
}
if (typeof AnimationEvent === 'undefined') {
  globalThis.AnimationEvent = class AnimationEvent {};
}
__ensureStatics(AnimationEvent, { LIFECYCLE_ENTER: 'enter', LIFECYCLE_EXIT: 'exit' });
if (typeof CameraEvent === 'undefined') {
  globalThis.CameraEvent = class CameraEvent {};
}
__ensureStatics(CameraEvent, {
  TYPE_PATH_STARTED: 'pathstarted', TYPE_PATH_COMPLETED: 'pathcompleted',
  TYPE_ALL_PATHS_COMPLETED: 'allpathscompleted',
  TYPE_CAMERA_ACTIVATED: 'cameraactivated', TYPE_CAMERA_DEACTIVATED: 'cameradeactivated'
});
if (typeof ICamera === 'undefined') globalThis.ICamera = {};
__ensureStatics(ICamera, { QUEUE_RANDOM: 'random', QUEUE_SEQUENTIAL: 'sequential' });
if (typeof IMaterial === 'undefined') globalThis.IMaterial = {};
__ensureStatics(IMaterial, {
  BLEND_NORMAL: 'normal', BLEND_TRANSLUCENT: 'translucent', BLEND_ADDITIVE: 'additive',
  BLEND_ALPHA_TO_COVERAGE: 'alphatocoverage', BLEND_SCREEN: 'screen', BLEND_MULTIPLY: 'multiply',
  BLEND_SUBTRACTIVE: 'subtractive', BLEND_EXCLUSION: 'exclusion', BLEND_LIGHTEN: 'lighten',
  BLEND_DARKEN: 'darken', BLEND_MODULATE_2X: 'modulate2x', BLEND_NEGATIVE_TINT: 'negativetint',
  BLEND_INVERSE_MULTIPLY: 'inversemultiply', BLEND_MODULATED_ADDITIVE: 'modulatedadditive',
  COLOR_WRITE_DISABLED: 'disabled', COLOR_WRITE_ENABLED: 'enabled',
  DEPTH_TEST_DISABLED: 'disabled', DEPTH_TEST_ENABLED: 'enabled',
  DEPTH_WRITE_DISABLED: 'disabled', DEPTH_WRITE_ENABLED: 'enabled',
  CULL_NORMAL: 'normal', CULL_NO_CULL: 'nocull'
});
if (typeof IAnimationLayer === 'undefined') globalThis.IAnimationLayer = {};
__ensureStatics(IAnimationLayer, { REQUEST_POLICY_QUEUE: 'queue', REQUEST_POLICY_FORCE: 'force' });
if (typeof ISoundLayer === 'undefined') globalThis.ISoundLayer = {};
__ensureStatics(ISoundLayer, { PLAYBACK_LOOP: 'loop', PLAYBACK_RANDOM: 'random', PLAYBACK_SINGLE: 'single' });
if (typeof ITextLayer === 'undefined') globalThis.ITextLayer = {};
__ensureStatics(ITextLayer, {
  DEPTH_TEST_DISABLED: 'disabled', DEPTH_TEST_ENABLED: 'enabled',
  HORIZONTAL_ALIGN_LEFT: 'left', HORIZONTAL_ALIGN_CENTER: 'center', HORIZONTAL_ALIGN_RIGHT: 'right',
  VERTICAL_ALIGN_CENTER: 'center', VERTICAL_ALIGN_TOP: 'top', VERTICAL_ALIGN_BOTTOM: 'bottom',
  ANCHOR_NONE: 'none', ANCHOR_CENTER: 'center', ANCHOR_TOP: 'top', ANCHOR_TOP_RIGHT: 'topright',
  ANCHOR_RIGHT: 'right', ANCHOR_BOTTOM_RIGHT: 'bottomright', ANCHOR_BOTTOM: 'bottom',
  ANCHOR_BOTTOM_LEFT: 'bottomleft', ANCHOR_LEFT: 'left', ANCHOR_TOP_LEFT: 'topleft'
});
if (typeof IImageLayer === 'undefined') globalThis.IImageLayer = {};
__ensureStatics(IImageLayer, {
  ALIGN_CENTER: 'center', ALIGN_TOP: 'top', ALIGN_TOP_RIGHT: 'topright', ALIGN_RIGHT: 'right',
  ALIGN_BOTTOM_RIGHT: 'bottomright', ALIGN_BOTTOM: 'bottom', ALIGN_BOTTOM_LEFT: 'bottomleft',
  ALIGN_LEFT: 'left', ALIGN_TOP_LEFT: 'topleft'
});
if (typeof ILightLayer === 'undefined') globalThis.ILightLayer = {};
__ensureStatics(ILightLayer, {
  TYPE_POINT: 'lpoint', TYPE_SPOT: 'lspot', TYPE_TUBE: 'ltube', TYPE_DIRECTIONAL: 'ldirectional'
});
globalThis.__camStates = new Map();
globalThis.__camActive = null;
globalThis.__camOverride = null;
globalThis.__camOut = null;
// The clocks of scene.json's `globalanimations`, by their place in the list. `from` and `delta` are this frame's step.
globalThis.__sharedClocks = [];
function __isWorldVisible(l) {
  let cur = l;
  for (let i = 0; i < 32 && cur; i++) {
    if (!__alive(cur) || !cur.visible) return false;
    cur = cur.__parent === null ? null : (globalThis.__layers[cur.__parent] || null);
  }
  return true;
}
function __camRng(st) {
  let x = st.rng >>> 0;
  x ^= (x << 13) >>> 0;
  x ^= x >>> 17;
  x ^= (x << 5) >>> 0;
  st.rng = (x >>> 0) || 1;
  return (st.rng >>> 8) / 16777216;
}
// The view along a layer's own -Z, in the space of its parent, as scene::Camera::of_layer has it.
function __layerView(l) {
  const r = __layerRotation(l), o = __toVec3(l.origin, new Vec3(0, 0, 0));
  return { eye: [o.x, o.y, o.z], center: [o.x - 5 * r[6], o.y - 5 * r[7], o.z - 5 * r[8]], up: [r[3], r[4], r[5]] };
}
// A view of a layer carried along by the layer's parents, as scene::Camera::in_parent does it. Null when it points nowhere.
function __viewInWorld(l, v) {
  const parent = l.__parent === null ? null : globalThis.__layers[l.__parent];
  if (!parent) return v;
  const m = globalThis.__worldMatrix(parent).m;
  const unit = a => { const n = Math.hypot(a[0], a[1], a[2]); return n > 1e-12 && Number.isFinite(n) ? a.map(c => c / n) : null; };
  const turned = a => unit([0, 1, 2].map(i => m[i] * a[0] + m[4 + i] * a[1] + m[8 + i] * a[2]));
  const ahead = unit(v.center.map((c, i) => c - v.eye[i])), right = ahead && unit(__cross(ahead, v.up));
  const f = right && turned(ahead), up = right && turned(__cross(right, ahead));
  if (!f || !up) return null;
  const pt = a => [0, 1, 2].map(i => m[i] * a[0] + m[4 + i] * a[1] + m[8 + i] * a[2] + m[12 + i]);
  const eye = pt(v.eye), center = pt(v.center);
  if (!unit(center.map((c, i) => c - eye[i]))) return null;
  return { eye, center, up };
}
// The path at `t` seconds. Axes it has no keys for come from `pose`.
function __sampleCamPath(p, t, pose) {
  const tr = p.transforms;
  if (!tr || tr.length === 0) return null;
  let next = 0;
  while (next < tr.length && tr[next].timestamp <= t) next++;
  const a = tr[Math.max(0, next - 1)], b = tr[next] || a;
  const span = b.timestamp - a.timestamp;
  const s = Number.isFinite(span) && span > 0 ? Math.max(0, Math.min(1, (t - a.timestamp) / span)) : 0;
  const mix = (x, y) => x * (1 - s) + y * s;
  const mix3 = (x, y, keyed, own) => [0, 1, 2].map(i => keyed[i] ? mix(x[i], y[i]) : own[i]);
  const u = mix3(a.up, b.up, p.keyed[2], pose.up), ul = Math.hypot(u[0], u[1], u[2]);
  const up = ul > 1e-6 && Number.isFinite(ul) ? [u[0] / ul, u[1] / ul, u[2] / ul] : mix3(a.up, a.up, p.keyed[2], pose.up);
  const fov = a.fov !== null && b.fov !== null ? mix(a.fov, b.fov) : (a.fov ?? b.fov);
  return { eye: mix3(a.eye, b.eye, p.keyed[0], pose.eye), center: mix3(a.center, b.center, p.keyed[1], pose.center), up, zoom: mix(a.zoom ?? 1, b.zoom ?? 1), fov };
}
function __camPathTime(p) {
  if (p.clockSource === 'timeofday') return globalThis.engine.timeOfDay * p.duration;
  const t = p.clock.time;
  return p.playback === 'mirror' ? p.duration - Math.abs(p.duration - t) : t;
}
// Moves the clock `c` by `delta` seconds through the timeline `p` and returns where it would be without an end. A mirrored
// clock runs to twice the duration, its second half backwards; back at the start it reads twice the duration, not 0, so that
// the marker there, which fired on arrival, does not fire again.
function __camStepClock(c, p, delta) {
  const raw = c.time + delta;
  if (p.playback === 'once') {
    c.time = Math.max(0, Math.min(p.duration, raw));
  } else {
    const n = p.playback === 'mirror' ? 2 * p.duration : p.duration, r = raw % n;
    c.time = r < 0 ? r + n : r === 0 && raw > 0 && p.playback === 'mirror' ? n : r;
  }
  return raw;
}
function __stepSharedClocks(dt) {
  for (const c of globalThis.__sharedClocks) {
    c.from = c.time;
    c.delta = dt > 0 && c.playing && !c.finished ? dt * c.rate : 0;
    if (c.delta === 0) continue;
    const raw = __camStepClock(c, c, c.delta);
    c.finished = c.playback === 'once' && (c.delta > 0 ? raw >= c.duration : raw <= 0);
  }
}
// The markers a step of `delta` seconds from `from` passed, in that order (WE 2.9.74 `0x14029ec20`). One marker fires when the
// step leaves its frame, so one under setFrame() fires on the next step; markers where the path ends, starts over or turns
// fire on arrival, once.
const __MAX_CAM_MARKS = 1024;
function __camCrossed(p, from, delta) {
  const out = [], d = p.duration;
  if (p.events.length === 0 || !(d > 0) || !Number.isFinite(delta) || delta === 0) return out;
  const mirror = p.playback === 'mirror', period = mirror ? 2 * d : d, back = delta < 0;
  const marks = [];
  for (const e of p.events) {
    marks.push([back && !mirror ? d - e.time : e.time, e]);
    if (mirror && e.time > 0 && e.time < d) marks.push([period - e.time, e]);
  }
  marks.sort((a, b) => a[0] - b[0]);
  if (back) from = period - from;
  const to = from + Math.abs(delta);
  for (let k = 0; p.playback !== 'once' || k === 0; k++) {
    for (const [t, e] of marks) {
      const at = k * period + t, arrival = t === d || (mirror && t === 0 && k > 0);
      if (arrival ? at > to : at >= to) return out;
      if (arrival ? at > from : at >= from) out.push(e);
      if (out.length >= __MAX_CAM_MARKS) return out;
    }
  }
  return out;
}
function __fireCameraEvent(layer, type, pathState) {
  const ev = { type };
  if (type === 'pathstarted' || type === 'pathcompleted') {
    ev.path = pathState ? pathState.name : '';
    ev.pathid = pathState ? pathState.id : '';
  }
  for (const s of globalThis.__scripts) {
    if (s.layer === layer && s.mod._cameraEvent) {
      try {
        const r = s.mod._cameraEvent(ev, __readSlot(s));
        if (r !== undefined && r !== null) __writeSlot(s, r);
      } catch(_) {}
    }
  }
}
// Markers call animationEvent with all the keys the file gives them.
function __fireMarkers(layer, marks) {
  for (const e of marks) {
    for (const s of globalThis.__scripts) {
      if (s.layer === layer && s.mod._animationEvent) {
        try {
          const r = s.mod._animationEvent(Object.assign(new AnimationEvent(), JSON.parse(e.json)), __readSlot(s));
          if (r !== undefined && r !== null) __writeSlot(s, r);
        } catch(_) {}
      }
    }
  }
}
function __camCanPlay(p) { return p.visible && p.playable; }
// A path on a shared clock that reached its end is not picked again (WE 2.9.74 `0x140251aff`).
function __camEligible(st) { return st.paths.filter(p => __camCanPlay(p) && !(p.clockSource === 'global' && p.clock.finished)); }
function __camRemaining(st) { return __camEligible(st).filter(p => !st.visited.has(p)); }
// Lets the path's clock run; an animation that is over starts again.
function __camResume(p) {
  const c = p.clock;
  if (p.playback === 'once' && p.duration > 0 && (c.finished || c.time >= p.duration)) c.time = 0;
  c.finished = false;
  c.playing = true;
}
function __camPickNext(st, allowNewPass) {
  if (st.queued && __camCanPlay(st.queued)) {
    const q = st.queued;
    st.queued = null;
    st.visited.add(q);
    return q;
  }
  st.queued = null;
  let rem = __camRemaining(st);
  if (rem.length === 0) {
    if (!allowNewPass || !st.repeatsequence) return null;
    st.visited.clear();
    rem = __camEligible(st);
    if (rem.length === 0) return null;
    if (st.queuemode === 'random' && rem.length > 1 && st.current) {
      const others = rem.filter(p => p !== st.current);
      if (others.length > 0) rem = others;
    }
  }
  const chosen = st.queuemode === 'random' ? rem[Math.floor(__camRng(st) * rem.length) % rem.length] : rem[0];
  st.visited.add(chosen);
  return chosen;
}
function __camResolveSelector(st, sel) {
  if (typeof sel === 'number') return Number.isInteger(sel) && sel >= 0 && sel < st.paths.length ? st.paths[sel] : null;
  if (typeof sel === 'string') return st.paths.find(p => p.name === sel) || st.paths.find(p => p.id === sel) || null;
  if (sel !== null && typeof sel === 'object') {
    const byObj = st.paths.find(p => p.obj === sel);
    if (byObj) return byObj;
    if (typeof sel.id === 'string') return st.paths.find(p => p.id === sel.id) || null;
  }
  return null;
}
function __makeCamPath(st, raw, idx) {
  const p = {
    id: String(raw.id ?? idx),
    name: String(raw.name ?? ''),
    visible: raw.visible !== false,
    clockSource: raw.clockSource || 'local',
    playback: raw.playback || 'once',
    fps: Number.isFinite(raw.fps) && raw.fps > 0 ? raw.fps : 30,
    frameCount: Number.isFinite(raw.frameCount) && raw.frameCount >= 0 ? raw.frameCount : (Number(raw.duration) || 0) * 30,
    duration: Number.isFinite(raw.duration) && raw.duration >= 0 ? raw.duration : 0,
    rate: Number.isFinite(raw.rate) ? Math.max(0, raw.rate) : 1,
    transforms: raw.transforms || [],
    keyed: raw.keyed,
    events: (raw.events || []).filter(e => e.time >= 0 && e.time <= raw.duration),
    playable: raw.playable !== false,
    time: 0,
    playing: true,
    finished: false,
    lastTod: null,
    obj: null
  };
  p.clock = Number.isInteger(raw.shared) ? globalThis.__sharedClocks[raw.shared] : p;
  const obj = {
    get id() { return p.id; },
    get name() { return p.name; },
    set name(v) { p.name = String(v); },
    get visible() { return p.visible; },
    set visible(v) { p.visible = !!v; },
    get clockSource() { return p.clockSource; },
    get fps() { return p.fps; },
    get frameCount() { return p.frameCount; },
    get duration() { return p.duration; },
    get rate() { return p.rate; },
    set rate(v) { const n = Number(v); if (Number.isFinite(n)) p.rate = Math.max(0, n); },
    play() {
      st.finished = false;
      __camResume(p);
      st.pendingPlay = p;
    },
    pause() { p.clock.playing = false; },
    stop() { Object.assign(p.clock, { playing: false, time: 0, finished: false }); },
    reset() { Object.assign(p.clock, { time: 0, finished: false }); },
    restart() {
      st.finished = false;
      Object.assign(p.clock, { playing: true, time: 0, finished: false });
      st.pendingPlay = p;
    },
    isPlaying() { return p.clockSource === 'timeofday' ? true : p.clock.playing && !p.clock.finished; },
    getFrame() {
      if (p.clockSource === 'timeofday') return globalThis.engine.timeOfDay * p.frameCount;
      return __camPathTime(p) * p.fps;
    },
    setFrame(frame) {
      const n = Number(frame);
      if (!Number.isFinite(n)) return;
      const clamped = Math.max(0, Math.min(p.frameCount, n));
      p.clock.time = p.fps > 0 ? Math.min(p.duration, Math.fround(clamped / p.fps)) : 0;
      p.clock.finished = false;
    }
  };
  p.obj = globalThis.__markValid(obj);
  return p;
}
globalThis.__setupCamera = function(id, cfg) {
  const l = globalThis.__layers[id];
  if (!l || globalThis.__camStates.has(l)) return;
  const st = {
    layer: l,
    fov: Number.isFinite(cfg.fov) ? Math.min(179, Math.max(1, cfg.fov)) : 50,
    zoom: Number.isFinite(cfg.zoom) && cfg.zoom > 0 ? cfg.zoom : 1,
    queuemode: cfg.queuemode === 'random' ? 'random' : 'sequential',
    repeatsequence: cfg.repeatsequence !== false,
    disableaftercompletion: !!cfg.disableaftercompletion,
    backgroundplay: cfg.backgroundplay !== false,
    paths: [],
    current: null,
    pendingPlay: null,
    queued: null,
    visited: new Set(),
    finished: false,
    startedCurrent: false,
    pendingAllDone: false,
    restartedInEvent: false,
    rng: ((Math.abs(id) + 1) * 2654435761) >>> 0 || 1
  };
  st.paths = (cfg.paths || []).map((raw, idx) => __makeCamPath(st, raw, idx));
  Object.defineProperties(l, {
    fov: {
      get() { return st.fov; },
      set(v) { const n = typeof v === 'number' ? v : typeof v === 'string' && v.trim() !== '' ? Number(v) : NaN; if (Number.isFinite(n)) st.fov = Math.min(179, Math.max(1, n)); },
      enumerable: true, configurable: true
    },
    zoom: {
      get() { return st.zoom; },
      set(v) { const n = typeof v === 'number' ? v : typeof v === 'string' && v.trim() !== '' ? Number(v) : NaN; if (Number.isFinite(n) && n > 0) st.zoom = n; },
      enumerable: true, configurable: true
    },
    queuemode: {
      get() { return st.queuemode; },
      set(v) { if (v === 'random' || v === 'sequential') st.queuemode = v; },
      enumerable: true, configurable: true
    },
    repeatsequence: {
      get() { return st.repeatsequence; },
      set(v) { st.repeatsequence = !!v; },
      enumerable: true, configurable: true
    },
    disableaftercompletion: {
      get() { return st.disableaftercompletion; },
      set(v) { st.disableaftercompletion = !!v; },
      enumerable: true, configurable: true
    },
    backgroundplay: {
      get() { return st.backgroundplay; },
      set(v) { st.backgroundplay = !!v; },
      enumerable: true, configurable: true
    }
  });
  l.getPathCount = () => st.paths.length;
  l.getPath = nameOrIndex => {
    if (typeof nameOrIndex === 'number') return Number.isInteger(nameOrIndex) && nameOrIndex >= 0 && nameOrIndex < st.paths.length ? st.paths[nameOrIndex].obj : null;
    if (typeof nameOrIndex === 'string') { const p = st.paths.find(x => x.name === nameOrIndex); return p ? p.obj : null; }
    return null;
  };
  l.getCurrentPath = () => st.current ? st.current.obj : null;
  l.playPath = sel => {
    const p = __camResolveSelector(st, sel);
    if (!p || !__camCanPlay(p)) return false;
    st.finished = false;
    st.pendingAllDone = false;
    __camResume(p);
    st.pendingPlay = p;
    return true;
  };
  l.queuePath = sel => {
    if (st.finished) return false;
    const p = __camResolveSelector(st, sel);
    if (!p || !__camCanPlay(p)) return false;
    st.queued = p;
    return true;
  };
  l.skipPath = () => {
    if (st.finished) return;
    const eligible = __camEligible(st);
    if (eligible.length === 0) return;
    if (eligible.length === 1 && st.repeatsequence && (!st.queued || st.queued === st.current)) return;
    const next = __camPickNext(st, true);
    if (!next) {
      st.finished = true;
      if (st.current && st.current.clockSource === 'local') st.current.time = st.current.duration;
      st.pendingAllDone = true;
      return;
    }
    st.current = next;
    if (next.clockSource === 'local') { next.time = 0; next.playing = true; }
    st.startedCurrent = false;
  };
  l.restartSequence = () => {
    st.finished = false;
    st.pendingAllDone = false;
    st.restartedInEvent = true;
    st.visited.clear();
    st.queued = null;
    st.pendingPlay = null;
    st.current = null;
    st.startedCurrent = false;
    for (const p of st.paths) {
      if (p.clockSource === 'local') { p.time = 0; p.playing = true; }
    }
  };
  l.isSequenceFinished = () => st.finished;
  globalThis.__camStates.set(l, st);
};
function __pickActiveCamera() {
  if (globalThis.__camOverride && (!__alive(globalThis.__camOverride) || !__isWorldVisible(globalThis.__camOverride) || !globalThis.__camStates.has(globalThis.__camOverride))) {
    globalThis.__camOverride = null;
  }
  if (globalThis.__camOverride) return globalThis.__camOverride;
  const order = globalThis.__order;
  for (let i = order.length - 1; i >= 0; i--) {
    const o = order[i];
    if (globalThis.__camStates.has(o) && __isWorldVisible(o)) return o;
  }
  return null;
}
function __finishSequence(st) {
  st.finished = true;
  st.pendingAllDone = false;
  if (st.repeatsequence) return; // nothing left to repeat: the camera holds its view, but the sequence did not complete
  st.restartedInEvent = false;
  __fireCameraEvent(st.layer, 'allpathscompleted', null);
  if (st.restartedInEvent) {
    st.restartedInEvent = false;
    const next = __camPickNext(st, true);
    if (next) {
      st.current = next;
      if (next.clockSource === 'local') { next.time = 0; next.playing = true; }
      st.startedCurrent = true;
      __fireCameraEvent(st.layer, 'pathstarted', next);
    }
  } else if (st.pendingPlay && __camCanPlay(st.pendingPlay)) {
    st.current = st.pendingPlay;
    st.pendingPlay = null;
    st.visited.add(st.current);
    st.startedCurrent = true;
    __fireCameraEvent(st.layer, 'pathstarted', st.current);
  } else if (st.finished && st.disableaftercompletion) {
    st.layer.visible = false;
    globalThis.__watchId(st.layer.id);
  }
}
// The current path `cur` reached its end, `overflow` seconds ago.
function __camPathOver(st, cur, overflow) {
  const l = st.layer;
  __fireCameraEvent(l, 'pathcompleted', cur);
  if (st.pendingPlay && __camCanPlay(st.pendingPlay)) {
    st.current = st.pendingPlay;
    st.pendingPlay = null;
    st.visited.add(st.current);
    st.startedCurrent = true;
    __fireCameraEvent(l, 'pathstarted', st.current);
  } else if (st.current !== cur) {
    // Callback already switched paths (e.g. skipPath / restartSequence).
    if (st.pendingAllDone) {
      __finishSequence(st);
    } else if (st.current && !st.startedCurrent) {
      st.startedCurrent = true;
      __fireCameraEvent(l, 'pathstarted', st.current);
    }
  } else {
    const next = __camPickNext(st, true);
    if (next) {
      st.current = next;
      if (next.clockSource === 'local') {
        next.time = next.duration > 0 ? Math.min(overflow, next.duration) : 0;
        next.playing = true;
      }
      st.startedCurrent = true;
      const from = next.time;
      __fireCameraEvent(l, 'pathstarted', next);
      // the time left over from `cur` already passed markers of this path, unless the script moved it
      if (next.clockSource === 'local' && st.current === next && next.time === from) __fireMarkers(l, __camCrossed(next, 0, from));
    } else {
      __finishSequence(st);
    }
  }
}
globalThis.__stepCameras = function(dt) {
  if (globalThis.__camStates.size === 0) { globalThis.__camOut = null; return; }
  // shared clocks run also while no camera on them is shown (WE 2.9.74 `0x140170a42`)
  __stepSharedClocks(dt);
  const preSelected = __pickActiveCamera();
  for (const l of globalThis.__order.slice()) {
    const st = globalThis.__camStates.get(l);
    if (!st) continue;
    if (!__isWorldVisible(l)) continue;
    const isSelected = l === preSelected;
    if (st.pendingPlay) {
      const target = st.pendingPlay;
      st.pendingPlay = null;
      if (__camCanPlay(target)) {
        st.current = target;
        st.visited.add(target);
        st.startedCurrent = false;
      }
    }
    if (!st.current && !st.finished) {
      const first = __camPickNext(st, true);
      if (first) {
        st.current = first;
        if (first.clockSource === 'local') { first.time = 0; first.playing = true; }
        st.startedCurrent = false;
      }
    }
    if (st.pendingAllDone) {
      __finishSequence(st);
      continue;
    }
    if (!st.current) continue;
    if (!st.startedCurrent) {
      st.startedCurrent = true;
      __fireCameraEvent(l, 'pathstarted', st.current);
    }
    const cur = st.current;
    if (!cur || st.finished || !(dt > 0)) continue;
    let marks = [], over = false, overflow = 0;
    if (cur.clockSource === 'timeofday') {
      const now = globalThis.engine.timeOfDay * cur.duration, half = cur.duration / 2;
      // the short way round midnight; the first look at the clock passes nothing (WE 2.9.74 `0x14029edd0`)
      let delta = cur.lastTod === null ? 0 : now - cur.lastTod;
      if (delta > half) delta -= cur.duration;
      else if (delta < -half) delta += cur.duration;
      if (delta !== 0) marks = __camCrossed(cur, cur.lastTod, delta);
      cur.lastTod = now;
    } else if (cur.clockSource === 'global') {
      marks = __camCrossed(cur, cur.clock.from, cur.clock.delta);
      over = cur.clock.finished;
    } else if (cur.playing && (isSelected || st.backgroundplay)) {
      if (st.repeatsequence && __camEligible(st).every(p => p.duration <= 0)) continue;
      const from = cur.time, delta = dt * cur.rate;
      if (cur.playback === 'once' || cur.duration > 0) {
        const raw = __camStepClock(cur, cur, delta);
        over = cur.playback === 'once' && raw >= cur.duration;
        overflow = cur.duration > 0 ? Math.max(0, raw - cur.duration) : 0;
      }
      marks = __camCrossed(cur, from, delta);
    }
    __fireMarkers(l, marks);
    // a script that skipped the path in animationEvent has ended it already
    if (over && st.current === cur && !st.pendingAllDone) __camPathOver(st, cur, overflow);
  }
  const nextActive = __pickActiveCamera();
  if (nextActive !== globalThis.__camActive) {
    const prev = globalThis.__camActive;
    globalThis.__camActive = nextActive;
    if (prev && __alive(prev)) __fireCameraEvent(prev, 'cameradeactivated', null);
    if (nextActive && __alive(nextActive)) __fireCameraEvent(nextActive, 'cameraactivated', null);
  }
  const active = globalThis.__camActive && __alive(globalThis.__camActive) && __isWorldVisible(globalThis.__camActive) ? globalThis.__camActive : null;
  if (!active) { globalThis.__camOut = null; return; }
  const st = globalThis.__camStates.get(active);
  if (!st) { globalThis.__camOut = null; return; }
  const own = __layerView(active);
  const s = st.current ? __sampleCamPath(st.current, __camPathTime(st.current), own) : null;
  // the path's fov and zoom replace the layer's, and a view that points nowhere the layer's own, as in CameraRig::sample_current
  const local = s && __camOk(s.eye, s.center, s.up) ? s : own;
  const { eye, center, up } = __viewInWorld(active, local) ?? { eye: null, center: null, up: null };
  globalThis.__camOut = {
    eye, center, up,
    fov: s ? s.fov ?? 50 : st.fov,
    zoom: globalThis.__cam.zoom * (s ? s.zoom : st.zoom)
  };
};
// The scene camera scripts see; `dirty` and `fovDirty` mark what the renderer has not picked up yet.
globalThis.__cam = { eye: [0, 0, 0], center: [0, 0, -1], up: [0, 1, 0], zoom: 1, fov: 50, dirty: false, fovDirty: false };
globalThis.__camInit = function(eye, center, up, zoom, fov) {
  Object.assign(globalThis.__cam, { eye, center, up, zoom, fov, dirty: false, fovDirty: false });
};
// The same test as scene::Camera::new: the eye off the center, and up not along the view.
globalThis.__camOk = function(eye, center, up) {
  const unit = v => { const l = Math.hypot(v[0], v[1], v[2]); return l > 1e-6 && Number.isFinite(l) ? v.map(c => c / l) : null; };
  const f = unit([center[0] - eye[0], center[1] - eye[1], center[2] - eye[2]]), u = unit(up);
  if (!f || !u) return false;
  return Math.hypot(f[1] * u[2] - f[2] * u[1], f[2] * u[0] - f[0] * u[2], f[0] * u[1] - f[1] * u[0]) > 1e-4;
};
Object.defineProperty(globalThis.thisScene, 'fov', {
  get() { return globalThis.__cam.fov; },
  set(v) {
    // numbers and numeric strings only: Number() would read null, '', false and [] as 0
    const n = typeof v === 'number' ? v : typeof v === 'string' && v.trim() !== '' ? Number(v) : NaN;
    if (!Number.isFinite(n)) return;
    const f = Math.min(179, Math.max(1, n));
    if (f !== globalThis.__cam.fov) { globalThis.__cam.fov = f; globalThis.__cam.fovDirty = true; }
  },
  enumerable: true, configurable: true
});
// Extended ISceneProperties (clear, fog, transparent sorting, gravity, wind) with validation and dirty tracking.
globalThis.__sceneProps = {
  clearenabled: true,
  fogdistance: false,
  fogdistancecolor: [0.5, 0.5, 0.5],
  fogdistancestart: 0,
  fogdistanceend: 100,
  fogdistancestartdensity: 0,
  fogdistanceenddensity: 1,
  fogheight: false,
  fogheightcolor: [0.5, 0.5, 0.5],
  fogheightstart: 0,
  fogheightend: 100,
  fogheightstartdensity: 0,
  fogheightenddensity: 1,
  transparentsorting: false,
  gravitydirection: [0, -1, 0],
  gravitystrength: 1,
  windenabled: false,
  winddirection: [0.707, 0.707, 0],
  windstrength: 1,
  dirty: { clear: false, fog: false, sort: false, gravity: false, wind: false }
};
globalThis.__initSceneProps = function(cfg) {
  const s = globalThis.__sceneProps;
  const v3 = (x, d) => Array.isArray(x) && x.length === 3 && x.every(n => typeof n === 'number' && Number.isFinite(n)) ? x.map(Math.fround) : d;
  const fn = (x, d) => typeof x === 'number' && Number.isFinite(x) ? Math.fround(x) : d;
  s.clearenabled = cfg.clearenabled !== undefined ? !!cfg.clearenabled : true;
  s.fogdistance = !!cfg.fogdistance;
  s.fogdistancecolor = v3(cfg.fogdistancecolor, [0.5, 0.5, 0.5]);
  s.fogdistancestart = fn(cfg.fogdistancestart, 0);
  s.fogdistanceend = fn(cfg.fogdistanceend, 100);
  s.fogdistancestartdensity = fn(cfg.fogdistancestartdensity, 0);
  s.fogdistanceenddensity = fn(cfg.fogdistanceenddensity, 1);
  s.fogheight = !!cfg.fogheight;
  s.fogheightcolor = v3(cfg.fogheightcolor, [0.5, 0.5, 0.5]);
  s.fogheightstart = fn(cfg.fogheightstart, 0);
  s.fogheightend = fn(cfg.fogheightend, 100);
  s.fogheightstartdensity = fn(cfg.fogheightstartdensity, 0);
  s.fogheightenddensity = fn(cfg.fogheightenddensity, 1);
  s.transparentsorting = !!cfg.transparentsorting;
  s.gravitydirection = v3(cfg.gravitydirection, [0, -1, 0]);
  s.gravitystrength = fn(cfg.gravitystrength, 1);
  s.windenabled = !!cfg.windenabled;
  s.winddirection = v3(cfg.winddirection, [0.707, 0.707, 0]);
  s.windstrength = fn(cfg.windstrength, 1);
  s.dirty = { clear: false, fog: false, sort: false, gravity: false, wind: false };
};
globalThis.__takeSceneProps = function() {
  const s = globalThis.__sceneProps, d = s.dirty;
  if (!d.clear && !d.fog && !d.sort && !d.gravity && !d.wind) return null;
  const out = {};
  if (d.clear) { out.clearenabled = s.clearenabled; d.clear = false; }
  if (d.sort) { out.transparentsorting = s.transparentsorting; d.sort = false; }
  if (d.wind) { out.wind = [s.windenabled, s.winddirection, s.windstrength]; d.wind = false; }
  if (d.gravity) { out.gravity = [s.gravitydirection, s.gravitystrength]; d.gravity = false; }
  if (d.fog) {
    out.fog = [
      s.fogdistance, s.fogdistancecolor, s.fogdistancestart, s.fogdistanceend, s.fogdistancestartdensity, s.fogdistanceenddensity,
      s.fogheight, s.fogheightcolor, s.fogheightstart, s.fogheightend, s.fogheightstartdensity, s.fogheightenddensity
    ];
    d.fog = false;
  }
  return JSON.stringify(out);
};
for (const [k, kind, group] of [
  ['clearenabled', 'bool', 'clear'],
  ['fogdistance', 'ro_bool', null],
  ['fogdistancecolor', 'vec3', 'fog'],
  ['fogdistancestart', 'num', 'fog'],
  ['fogdistanceend', 'num', 'fog'],
  ['fogdistancestartdensity', 'num', 'fog'],
  ['fogdistanceenddensity', 'num', 'fog'],
  ['fogheight', 'ro_bool', null],
  ['fogheightcolor', 'vec3', 'fog'],
  ['fogheightstart', 'num', 'fog'],
  ['fogheightend', 'num', 'fog'],
  ['fogheightstartdensity', 'num', 'fog'],
  ['fogheightenddensity', 'num', 'fog'],
  ['transparentsorting', 'bool', 'sort'],
  ['gravitydirection', 'vec3', 'gravity'],
  ['gravitystrength', 'num', 'gravity'],
  ['windenabled', 'bool', 'wind'],
  ['winddirection', 'vec3', 'wind'],
  ['windstrength', 'num', 'wind']
]) {
  if (kind === 'ro_bool') {
    Object.defineProperty(globalThis.thisScene, k, {
      get() { return globalThis.__sceneProps[k]; },
      enumerable: true, configurable: true
    });
  } else {
    Object.defineProperty(globalThis.thisScene, k, {
      get() {
        const v = globalThis.__sceneProps[k];
        return kind === 'vec3' ? new Vec3(v[0], v[1], v[2]) : v;
      },
      set(v) {
        const s = globalThis.__sceneProps, old = s[k];
        let next = old;
        if (kind === 'bool') next = __toBool(v);
        else if (kind === 'num') next = __numProp(v, old);
        else if (kind === 'vec3') {
          const p = __toVec3(v, null);
          if (p) {
            const c = [Math.fround(p.x), Math.fround(p.y), Math.fround(p.z)];
            if (c.every(Number.isFinite)) next = c;
          }
        }
        if (String(next) === String(old)) return;
        s[k] = next;
        s.dirty[group] = true;
      },
      enumerable: true, configurable: true
    });
  }
}
globalThis.__markValid(globalThis.thisScene);
globalThis.createScriptProperties = function() {
  const vars = {};
  const seed = globalThis.__seedProps || null;
  function mergeSeed(name, defVal) {
    if (seed && Object.prototype.hasOwnProperty.call(seed, name)) {
      const sv = seed[name];
      if (defVal instanceof Vec3 && typeof sv === 'string') return new Vec3(sv);
      if (defVal instanceof Vec2 && typeof sv === 'string') return new Vec2(sv);
      return sv;
    }
    return defVal;
  }
  const b = {
    addSlider(o) { vars[o.name] = mergeSeed(o.name, o.value); return b; },
    addCheckbox(o) { vars[o.name] = mergeSeed(o.name, o.value); return b; },
    addText(o) { vars[o.name] = mergeSeed(o.name, o.value); return b; },
    addCombo(o) { vars[o.name] = mergeSeed(o.name, (o.options && o.options[0]) ? o.options[0].value : ''); return b; },
    addColor(o) { vars[o.name] = mergeSeed(o.name, o.value); return b; },
    addFile(o) { vars[o.name] = mergeSeed(o.name, o.value || ''); return b; },
    addDirectory(o) { vars[o.name] = mergeSeed(o.name, o.value || ''); return b; },
    finish() { return vars; }
  };
  return b;
};
// Properties that only one kind of layer has and that reach the renderer apart from the watched ones. Each has a function from what
// a script writes, and the value before, to the value kept. As in wallpaper64.exe, numbers are 32-bit, a name that is not one of the
// property's means the first of them, vectors are handed out as copies, and writing the same value again changes nothing.
function __numProp(v, old) { const n = typeof v === 'number' ? Math.fround(v) : NaN; return Number.isFinite(n) ? n : old; }
function __strProp(maxLen) { return (v, old) => typeof v === 'string' && v.length <= maxLen ? v : (old ?? ''); }
function __nameProp(...names) { return (v, old) => typeof v !== 'string' ? old : names.includes(v) ? v : names[0]; }
function __vecProp(size) {
  return (v, old) => {
    const p = __toVec3(v, null), c = p ? [p.x, p.y, p.z].slice(0, size).map(Math.fround) : [NaN];
    return c.every(Number.isFinite) ? c : old;
  };
}
globalThis.__layerProps = {
  text: {
    pointsize: __numProp, padding: __vecProp(2), horizontalalign: __nameProp('left', 'center', 'right'), verticalalign: __nameProp('center', 'top', 'bottom'),
    anchor: __nameProp('none', 'center', 'top', 'topright', 'right', 'bottomright', 'bottom', 'bottomleft', 'left', 'topleft'),
    limitwidth: __toBool, maxwidth: __numProp, limitrows: __toBool, maxrows: (v, old) => Math.trunc(__numProp(v, old)), limituseellipsis: __toBool,
    blockalign: __toBool, opaquebackground: __toBool, backgroundcolor: __vecProp(3),
    depthtest: __nameProp('disabled', 'enabled'), font: __strProp(260), backgroundbrightness: __numProp, spacing: __vecProp(2),
    msdf: __toBool, outline: __toBool, blur: __toBool, dropshadow: __toBool,
    outlinethickness: __numProp, outlinecolor: __vecProp(3), blursize: __numProp,
    dropshadowsize: __numProp, dropshadowopacity: __numProp, dropshadowcolor: __vecProp(3), dropshadowoffset: __vecProp(2)
  },
  sound: {
    playbackmode: __nameProp('loop', 'random', 'single'), mintime: __numProp, maxtime: __numProp,
    attenuation: __numProp, mindistance: __numProp
  },
  image: { alignment: __nameProp('center', 'top', 'topright', 'right', 'bottomright', 'bottom', 'bottomleft', 'left', 'topleft') },
  light: {
    light: __nameProp('lpoint', 'lspot', 'ltube', 'ldirectional'),
    intensity: __numProp, radius: __numProp, exponent: __numProp, innercone: __numProp, outercone: __numProp,
    density: __numProp, volumetricsscattering: __numProp, volumetricsexponent: __numProp, distance: __numProp,
    cascadedistance0: __numProp, cascadedistance1: __numProp, cascadedistance2: __numProp,
    lightsourcesize: __numProp, controlpoint: __vecProp(3), castvolumetrics: __toBool
  },
  sprite: {
    size: __numProp, pivot: __vecProp(2), brightness: __numProp,
    orientation: (v, old) => Math.trunc(__numProp(v, old)),
    axis: __vecProp(3), rotation: __numProp, occlusiontestscale: __numProp
  }
};
globalThis.__changedProps = new Set();
globalThis.__lightIds = [];
globalThis.__lightDirty = new Set();
globalThis.__registerLight = function(l) {
  if (!l || l.__isLight) return;
  l.__isLight = true;
  const c = __toVec3(l.color, new Vec3(1, 1, 1));
  const o = __toVec3(l.origin, new Vec3(0, 0, 0));
  const a = __toVec3(l.angles, new Vec3(0, 0, 0));
  l.__lightSnap = [!!l.visible, c.x, c.y, c.z, o.x, o.y, o.z, a.x, a.y, a.z];
  globalThis.__lightIds.push(l.id);
};
globalThis.__takeLights = function() {
  if (globalThis.__lightIds.length === 0) return null;
  const out = [];
  for (const id of globalThis.__lightIds) {
    const l = globalThis.__layers[id];
    if (!l || !l.__props || l.__props.kind !== 'light') continue;
    const c = __toVec3(l.color, new Vec3(1, 1, 1));
    const o = __toVec3(l.origin, new Vec3(0, 0, 0));
    const a = __toVec3(l.angles, new Vec3(0, 0, 0));
    const snap = [!!l.visible, c.x, c.y, c.z, o.x, o.y, o.z, a.x, a.y, a.z];
    const prev = l.__lightSnap || [];
    let changed = globalThis.__lightDirty.has(id);
    if (!changed) {
      for (let i = 0; i < snap.length; i++) {
        if (snap[i] !== prev[i]) { changed = true; break; }
      }
    }
    if (changed) {
      if (out.length >= 256) {
        globalThis.__lightDirty.add(id);
        continue;
      }
      l.__lightSnap = snap;
      globalThis.__lightDirty.delete(id);
      const pv = l.__props.vals;
      out.push({
        id,
        light: pv.light,
        visible: snap[0],
        color: [snap[1], snap[2], snap[3]],
        origin: [snap[4], snap[5], snap[6]],
        angles: [snap[7], snap[8], snap[9]],
        intensity: pv.intensity,
        radius: pv.radius,
        exponent: pv.exponent,
        innercone: pv.innercone,
        outercone: pv.outercone,
        lightsourcesize: pv.lightsourcesize,
        controlpoint: pv.controlpoint,
        cascades: [pv.cascadedistance0, pv.cascadedistance1, pv.cascadedistance2],
        density: pv.density,
        volumetricsscattering: pv.volumetricsscattering,
        volumetricsexponent: pv.volumetricsexponent,
        distance: pv.distance,
        castvolumetrics: pv.castvolumetrics
      });
    }
  }
  return out.length > 0 ? JSON.stringify(out) : null;
};
// One prototype per kind, so that a layer only holds its values.
globalThis.__layerProtos = {};
for (const kind in __layerProps) {
  __layerProtos[kind] = {};
  for (const [name, keep] of Object.entries(__layerProps[kind])) {
    Object.defineProperty(__layerProtos[kind], name, {
      get() { const v = this.__props.vals[name]; return Array.isArray(v) ? new (v.length === 2 ? Vec2 : Vec3)(...v) : v; },
      set(v) {
        const p = this.__props, old = p.vals[name];
        v = keep(v, old);
        if (String(v) === String(old)) return;
        p.vals[name] = v;
        p.dirty.add(name);
        if (p.kind === 'light') globalThis.__lightDirty.add(p.id);
        else globalThis.__changedProps.add(p);
      },
      enumerable: true, configurable: true
    });
  }
}
globalThis.__giveProps = function(id, kind, vals) {
  const l = globalThis.__layers[id];
  if (!l || l.__props) return; // objects of a scene can share an id
  for (const n in vals) if (typeof vals[n] === 'string' && __layerProps[kind][n]) vals[n] = __layerProps[kind][n](vals[n]);
  if (kind === 'sprite') delete l.size;
  Object.defineProperty(l, '__props', { value: { id, kind, vals, dirty: new Set() } });
  Object.setPrototypeOf(l, __layerProtos[kind]);
  if (kind === 'light') globalThis.__registerLight(l);
};
globalThis.__takeProps = function() {
  if (globalThis.__changedProps.size === 0) return null;
  const out = [];
  for (const p of globalThis.__changedProps) {
    if (out.length >= 1024) break;
    const d = [...p.dirty];
    p.dirty.clear();
    globalThis.__changedProps.delete(p);
    out.push([p.id, p.kind, p.vals, d]);
  }
  return out.length > 0 ? JSON.stringify(out) : null;
};
globalThis.__particleEmits = new Map();
globalThis.__setupParticle = function(id, vals) {
  const l = globalThis.__layers[id];
  if (!l) return;
  l.__isParticle = true;
  if (l.__playing === undefined) l.__playing = true;
  let inst = null;
  Object.defineProperty(l, 'instance', {
    get() {
      if (!inst) inst = globalThis.__fxObject(id, -2, 0, typeof vals === 'function' ? vals() : vals);
      return inst;
    },
    enumerable: true,
    configurable: true
  });
  l.emitParticles = function(count) {
    const raw = count === undefined ? 1 : Number(count);
    if (!Number.isFinite(raw) || raw <= 0) return;
    const n = Math.min(globalThis.__limits.particleEmit, Math.trunc(raw));
    if (n <= 0) return;
    const prev = globalThis.__particleEmits.get(l.id) || 0;
    if (prev === 0 && globalThis.__particleEmits.size >= 256) return;
    globalThis.__particleEmits.set(l.id, Math.min(globalThis.__limits.particleEmit, prev + n));
  };
};
globalThis.__videos = [];
globalThis.__videoCmds = [];
function __pushVideoCmd(id, op, val) {
  if (globalThis.__videoCmds.length < 64) globalThis.__videoCmds.push([id, op, val]);
}
globalThis.__setupVideoTexture = function(id, duration, synced = false) {
  const l = globalThis.__layers[id];
  if (!l) return;
  const dur = Number.isFinite(duration) && duration >= 0 ? duration : 0;
  if (l.__vtState) {
    l.__vtState.duration = dur;
    if (synced) l.__vtState.synced = true;
    return;
  }
  const st = { id, duration: dur, rate: 1, loop: true, playing: true, time: 0, synced: !!synced, endedCbs: [] };
  const vt = {
    get duration() { return st.duration; },
    get rate() { return st.rate; },
    set rate(v) {
      const n = Number(v);
      if (!Number.isFinite(n) || n < 0) return;
      const clamped = Math.min(100, n);
      if (clamped !== st.rate) { st.rate = clamped; __pushVideoCmd(id, 4, clamped); }
    },
    get loop() { return st.loop; },
    set loop(v) {
      const b = !!v;
      if (b !== st.loop) { st.loop = b; __pushVideoCmd(id, 5, b ? 1 : 0); }
    },
    play() {
      if (!st.playing && st.duration > 0 && st.time >= st.duration) st.time = 0;
      st.playing = true;
      __pushVideoCmd(id, 0, 0);
    },
    pause() { st.playing = false; __pushVideoCmd(id, 1, 0); },
    stop() { st.playing = false; st.time = 0; __pushVideoCmd(id, 2, 0); },
    isPlaying() { return st.playing; },
    getCurrentTime() { return st.time; },
    setCurrentTime(t) {
      const n = Number(t);
      if (!Number.isFinite(n)) return;
      st.time = st.duration > 0 ? Math.max(0, Math.min(st.duration, n)) : Math.max(0, n);
      __pushVideoCmd(id, 3, st.time);
    },
    addEndedCallback(cb) {
      if (typeof cb === 'function' && st.endedCbs.length < 64) st.endedCbs.push(cb);
    }
  };
  st.obj = globalThis.__markValid(vt);
  l.__vt = st.obj;
  l.__vtState = st;
  globalThis.__videos.push(st);
};
globalThis.__stepVideos = function(dt) {
  if (!(dt > 0)) return;
  for (const st of globalThis.__videos) {
    if (st.synced) continue;
    const l = globalThis.__layers[st.id];
    if (!l || !__alive(l)) continue;
    if (!st.playing || !(st.duration > 0) || !(st.rate > 0)) continue;
    st.time += dt * st.rate;
    if (st.time >= st.duration) {
      if (st.loop) {
        st.time = st.time % st.duration;
      } else {
        st.time = st.duration;
        st.playing = false;
      }
      for (const cb of st.endedCbs.slice()) { try { cb(); } catch(_) {} }
    }
  }
};
globalThis.__syncVideo = function(id, time, ended) {
  const l = globalThis.__layers[id];
  if (!l || !l.__vtState) return;
  const st = l.__vtState;
  st.synced = true;
  if (Number.isFinite(time)) st.time = st.duration > 0 ? Math.max(0, Math.min(st.duration, time)) : Math.max(0, time);
  if (ended) {
    if (!st.loop) st.playing = false;
    for (const cb of st.endedCbs.slice()) { try { cb(); } catch(_) {} }
  }
};
globalThis.__fireStateLifecycle = function(layer, statemachine, state, lifecycle) {
  if (!layer) return;
  const ev = Object.assign(new AnimationEvent(), { name: String(state || ''), lifecycle, statemachine: String(statemachine || ''), state: String(state || '') });
  for (const s of globalThis.__scripts) {
    if (s.layer === layer && s.mod._animationEvent) {
      try {
        const r = s.mod._animationEvent(ev, __readSlot(s));
        if (r !== undefined && r !== null) __writeSlot(s, r);
      } catch(_) {}
    }
  }
};
globalThis.__animTargetReqs = [];
globalThis.__animLayerDirty = new Map();
globalThis.__setupAnimLayers = function(id, rawLayers) {
  const l = globalThis.__layers[id];
  if (!l || !Array.isArray(rawLayers)) return;
  l.__animLayers = rawLayers.map((raw, idx) => {
    const smName = typeof raw.statemachine === 'string' ? raw.statemachine : '';
    const targets = Array.isArray(raw.targets) ? raw.targets.filter(x => typeof x === 'string') : [];
    const params = Object.create(null);
    const paramDefaults = Object.create(null);
    if (raw.blendparameters && typeof raw.blendparameters === 'object') {
      for (const [k, v] of Object.entries(raw.blendparameters)) {
        const n = Number(v);
        if (Number.isFinite(n)) { params[k] = n; paramDefaults[k] = n; }
      }
    }
    const st = {
      idx,
      name: String(raw.name || ''),
      fps: Number.isFinite(raw.fps) && raw.fps > 0 ? raw.fps : 30,
      frameCount: Number.isFinite(raw.frameCount) && raw.frameCount >= 0 ? raw.frameCount : 0,
      duration: Number.isFinite(raw.duration) && raw.duration >= 0 ? raw.duration : 0,
      rate: Number.isFinite(raw.rate) ? raw.rate : 1,
      blend: Number.isFinite(raw.blend) ? raw.blend : 1,
      visible: raw.visible !== false,
      additive: !!raw.additive,
      blendin: !!raw.blendin,
      blendout: !!raw.blendout,
      blendtime: Number.isFinite(raw.blendtime) && raw.blendtime >= 0 ? raw.blendtime : 0,
      playing: true,
      frame: 0,
      statemachine: smName,
      targets,
      state: typeof raw.state === 'string' ? raw.state : (targets[0] || ''),
      target: typeof raw.state === 'string' ? raw.state : (targets[0] || ''),
      reqDepth: 0,
      endedCbs: []
    };
    const markAnim = (playCmd = null, reset = false) => {
      const k = id + ':' + idx;
      if (globalThis.__animLayerDirty.size < 256 || globalThis.__animLayerDirty.has(k)) {
        const prev = globalThis.__animLayerDirty.get(k);
        const effPlay = playCmd !== null ? playCmd : (prev ? prev[6] : null);
        const effReset = reset || (prev ? prev[7] : false);
        globalThis.__animLayerDirty.set(k, [id, idx, st.rate, st.blend, st.visible, st.additive, effPlay, effReset]);
      }
    };
    const al = {
      get fps() { return st.fps; },
      get frameCount() { return st.frameCount; },
      get duration() { return st.duration; },
      get name() { return st.name; }, set name(v) { st.name = String(v); },
      get rate() { return st.rate; }, set rate(v) { const n = Number(v); if (Number.isFinite(n) && n !== st.rate) { st.rate = n; markAnim(); } },
      get blend() { return st.blend; }, set blend(v) { const n = Number(v); if (Number.isFinite(n) && n !== st.blend) { st.blend = n; markAnim(); } },
      get visible() { return st.visible; }, set visible(v) { const b = !!v; if (b !== st.visible) { st.visible = b; markAnim(); } },
      get additive() { return st.additive; }, set additive(v) { const b = !!v; if (b !== st.additive) { st.additive = b; markAnim(); } },
      get blendin() { return st.blendin; }, set blendin(v) { st.blendin = !!v; },
      get blendout() { return st.blendout; }, set blendout(v) { st.blendout = !!v; },
      get blendtime() { return st.blendtime; }, set blendtime(v) { const n = Number(v); if (Number.isFinite(n) && n >= 0) st.blendtime = n; },
      play() { st.playing = true; markAnim(true, false); },
      pause() { st.playing = false; markAnim(false, false); },
      stop() { st.playing = false; st.frame = 0; markAnim(false, true); },
      isPlaying() { return st.playing; },
      getFrame() { return st.frame; },
      setFrame(f) { const n = Number(f); if (Number.isFinite(n)) st.frame = Math.max(0, Math.min(st.frameCount, n)); },
      getAnimation(n) { return globalThis.__tlFind(n, id, -1, -1); },
      setBlendParameter(p, v) {
        if (typeof p !== 'string' || !Object.prototype.hasOwnProperty.call(params, p)) return false;
        const n = Number(v);
        if (!Number.isFinite(n)) return false;
        params[p] = n;
        return true;
      },
      getBlendParameter(p) {
        if (typeof p !== 'string' || !Object.prototype.hasOwnProperty.call(params, p)) throw new Error('Blend parameter unavailable.');
        return params[p];
      },
      resetBlendParameter(p) {
        if (typeof p !== 'string' || !Object.prototype.hasOwnProperty.call(paramDefaults, p)) return false;
        params[p] = paramDefaults[p];
        return true;
      },
      resetBlendParameters() {
        if (!st.statemachine && Object.keys(paramDefaults).length === 0) return false;
        for (const k in paramDefaults) params[k] = paramDefaults[k];
        return true;
      },
      requestTarget(target, options) {
        if (!st.statemachine || typeof target !== 'string' || !st.targets.includes(target)) return false;
        let policy = 'queue', blend = null;
        if (options !== undefined) {
          if (options === null || typeof options !== 'object') return false;
          if (options.policy !== undefined) {
            if (options.policy !== 'queue' && options.policy !== 'force') return false;
            policy = options.policy;
          }
          if (options.blend !== undefined) {
            if (typeof options.blend !== 'number' || !Number.isFinite(options.blend) || options.blend < 0) return false;
            blend = Math.fround(options.blend);
          }
        }
        if (globalThis.__animTargetReqs.length >= 64 || st.reqDepth >= 4) return false;
        const prev = st.state;
        st.target = target;
        globalThis.__animTargetReqs.push([id, st.idx, target, policy, blend]);
        if (prev !== target) {
          st.state = target;
          st.reqDepth += 1;
          try {
            if (prev) globalThis.__fireStateLifecycle(l, st.statemachine, prev, AnimationEvent.LIFECYCLE_EXIT);
            globalThis.__fireStateLifecycle(l, st.statemachine, target, AnimationEvent.LIFECYCLE_ENTER);
          } finally {
            st.reqDepth -= 1;
          }
        }
        return true;
      },
      getTarget() { return st.statemachine ? st.target : ''; },
      getState() { return st.statemachine ? st.state : ''; },
      getAvailableTargetRequests(target) {
        if (!st.statemachine) return [];
        if (target !== undefined && (typeof target !== 'string' || !st.targets.includes(target))) return [];
        return st.targets.slice();
      },
      addEndedCallback(cb) { if (typeof cb === 'function' && st.endedCbs.length < 64) st.endedCbs.push(cb); }
    };
    return globalThis.__markValid(al);
  });
};
globalThis.__propDisableDirty = new Map();
globalThis.__pathFollowDirty = new Set();
globalThis.__takePathFollow = function() {
  if (!globalThis.__pathFollowDirty.size) return null;
  const out = [];
  for (const id of globalThis.__pathFollowDirty) {
    const l = globalThis.__layers[id];
    if (l) out.push([id, !!l.__pathfollow, l.__pathprogress, !!l.__pathalign]);
  }
  globalThis.__pathFollowDirty.clear();
  return out.length ? JSON.stringify(out) : null;
};
globalThis.__setupLayerExtras = function(id, cfg) {
  const l = globalThis.__layers[id];
  if (!l || !cfg) return;
  if (cfg.pathfollow !== undefined) l.__pathfollow = !!cfg.pathfollow;
  if (typeof cfg.pathprogress === 'number' && Number.isFinite(cfg.pathprogress)) l.__pathprogress = Math.fround(cfg.pathprogress);
  if (cfg.pathalign !== undefined) l.__pathalign = !!cfg.pathalign;
  if (typeof cfg.sortorder === 'number' && Number.isFinite(cfg.sortorder)) {
    l.__sortorder = Math.fround(cfg.sortorder);
    if (l.__sortorder !== 0) __applySortOrder();
  }
  if (cfg.disablepropagation !== undefined) {
    l.__disablepropagation = !!cfg.disablepropagation;
    if (l.__disablepropagation) globalThis.__propDisableDirty.set(l.id, true);
  }
  if (Array.isArray(cfg.attachments)) l.__attachments = cfg.attachments;
};
function __findAttachment(l, which) {
  const list = l.__attachments;
  if (!Array.isArray(list) || list.length === 0) return null;
  if (typeof which === 'string') return list.find(a => a && a.name === which) || null;
  if (typeof which === 'number' && Number.isInteger(which) && which >= 0 && which < list.length) return list[which];
  return null;
}
function __mat4ExtractAngles(m) {
  let sx = Math.hypot(m[0], m[1], m[2]);
  const sy = Math.hypot(m[4], m[5], m[6]);
  const sz = Math.hypot(m[8], m[9], m[10]);
  const det3 = m[0] * (m[5] * m[10] - m[9] * m[6]) - m[4] * (m[1] * m[10] - m[9] * m[2]) + m[8] * (m[1] * m[6] - m[5] * m[2]);
  if (det3 < 0) sx = -sx;
  const r0 = sx !== 0 ? [m[0] / sx, m[1] / sx, m[2] / sx] : [1, 0, 0];
  const r1 = sy !== 0 ? [m[4] / sy, m[5] / sy, m[6] / sy] : [0, 1, 0];
  const r2 = sz !== 0 ? [m[8] / sz, m[9] / sz, m[10] / sz] : [0, 0, 1];
  const r = [...r0, ...r1, ...r2];
  const z = Math.atan2(r[1], r[0]);
  const y = Math.atan2(-r[2], Math.hypot(r[5], r[8]));
  const x = Math.atan2(Math.sin(z) * r[6] - Math.cos(z) * r[7], Math.cos(z) * r[4] - Math.sin(z) * r[3]);
  const deg = 180 / Math.PI;
  return [x, y, z].every(Number.isFinite) ? new Vec3(x * deg, y * deg, z * deg) : new Vec3(0, 0, 0);
}
function __applySortOrder() {
  const order = globalThis.__order;
  const before = order.slice();
  order.sort((a, b) => (a.__sortorder || 0) - (b.__sortorder || 0));
  for (let i = 0; i < order.length; i++) {
    if (order[i] !== before[i]) { globalThis.__orderDirty = true; break; }
  }
}
globalThis.__solidDirty = false;
globalThis.__notSolid = () => __scripts.filter(s => s.layer.solid === false && Object.values(s.mod._on).some(Boolean)).map(s => s.layer.id);
globalThis.__makeLayer = function(id, name, visible, alpha, c, o, s, a, sz, text, solid, pd, parent = null) {
  const l = {
    id, name, visible, alpha,
    color: new Vec3(c[0], c[1], c[2]),
    origin: new Vec3(o[0], o[1], o[2]),
    scale: new Vec3(s[0], s[1], s[2]),
    angles: new Vec3(a[0], a[1], a[2]),
    size: new Vec2(sz[0], sz[1]),
    text: text,
    __lastText: text,
    __texFrame: -1,
    __texDur: [],
    __parent: parent,
    __pathfollow: false,
    __pathprogress: 0,
    __pathalign: false,
    __sortorder: 0,
    __disablepropagation: false,
    __attachments: [],
    __animLayers: [],
    get pathfollow() { return l.__pathfollow; },
    set pathfollow(v) {
      const b = __toBool(v);
      if (b !== l.__pathfollow) { l.__pathfollow = b; globalThis.__pathFollowDirty.add(l.id); }
    },
    get pathprogress() { return l.__pathprogress; },
    set pathprogress(v) {
      const next = __numProp(v, l.__pathprogress);
      if (next !== l.__pathprogress) { l.__pathprogress = next; globalThis.__pathFollowDirty.add(l.id); }
    },
    get pathalign() { return l.__pathalign; },
    set pathalign(v) {
      const b = __toBool(v);
      if (b !== l.__pathalign) { l.__pathalign = b; globalThis.__pathFollowDirty.add(l.id); }
    },
    get sortorder() { return l.__sortorder; },
    set sortorder(v) {
      const next = __numProp(v, l.__sortorder);
      if (next !== l.__sortorder) {
        l.__sortorder = next;
        __applySortOrder();
      }
    },
    get disablepropagation() { return l.__disablepropagation; },
    set disablepropagation(v) {
      const b = __toBool(v);
      if (b !== l.__disablepropagation) {
        l.__disablepropagation = b;
        globalThis.__propDisableDirty.set(l.id, b);
      }
    },
    getAttachmentIndex(attName) {
      if (typeof attName !== 'string' || !Array.isArray(l.__attachments)) return -1;
      return l.__attachments.findIndex(a => a && a.name === attName);
    },
    getAttachmentMatrix(att) {
      const wm = globalThis.__worldMatrix(l);
      const a = __findAttachment(l, att);
      if (!a) return wm;
      const rad = Math.PI / 180;
      const ang = a.angles || [0, 0, 0], org = a.origin || [0, 0, 0];
      const r = __rotation(ang[0] * rad, ang[1] * rad, ang[2] * rad);
      const am = [r[0], r[1], r[2], 0, r[3], r[4], r[5], 0, r[6], r[7], r[8], 0, org[0], org[1], org[2], 1];
      const w = wm.m;
      const res = new Array(16);
      for (let i = 0; i < 16; i++) {
        const c = i - i % 4, k = i % 4;
        res[i] = w[k] * am[c] + w[4 + k] * am[c + 1] + w[8 + k] * am[c + 2] + w[12 + k] * am[c + 3];
      }
      return new Mat4(res);
    },
    getAttachmentOrigin(att) {
      const m = l.getAttachmentMatrix(att).m;
      return new Vec3(m[12], m[13], m[14]);
    },
    getAttachmentAngles(att) {
      return __mat4ExtractAngles(l.getAttachmentMatrix(att).m);
    },
    getParent() {
      const p = l.__parent === null ? null : __alive(globalThis.__layers[l.__parent]);
      return p ? globalThis.__watchOnWrite(p) : null;
    },
    getChildren() { return globalThis.__order.filter(c => c.__parent === l.id && __alive(c)).map(globalThis.__watchOnWrite); },
    // rust-lwpe reads no attachments, so naming one does what it does in Wallpaper Engine on a parent without it
    setParent(parent, attachment, adjustTransforms) {
      if (!__attach(l, globalThis.__findLayer(parent), attachment === true || adjustTransforms === true)) throw new Error('Invalid parent configuration.');
    },
    getTransformMatrix() { return globalThis.__worldMatrix(l); },
    rotateObjectSpace(angles) {
      const a = __xyz(angles);
      if (a) __setRotation(l, __mul3(__layerRotation(l), __rotation(a[0], a[1], a[2])));
    },
    lookAt(center, up) { __setRotation(l, __aim(l, center, up, false)); },
    lookAtSmooth(center, turnSpeed, up) { __turn(l, turnSpeed, __aim(l, center, up, false)); },
    lookAtYaw(center, up) { __setRotation(l, __aim(l, center, up, true)); },
    lookAtYawSmooth(center, turnSpeed, up) { __turn(l, turnSpeed, __aim(l, center, up, true)); },
    getEffect(n) {
      if (typeof n === 'number') return globalThis.__fxAt(l.id, n);
      const e = globalThis.__fxByName[l.id]?.[n];
      return e ? globalThis.__fxVis(l.id, e[0], e[1], n) : { visible: true, setMaterialProperty(){}, executeMaterialFunction(){}, getMaterialCount(){ return 0; }, getMaterial(){ return null; }, setShaderConstantValue(){}, getShaderConstantValue(){ return 0; } };
    },
    getEffectCount() { return globalThis.__fxInfo[l.id]?.length ?? 0; },
    getTextureAnimation() {
      return l.__ta || (l.__ta = globalThis.__texAnim(l));
    },
    getVideoTexture() { return l.__vt || null; },
    getAnimationLayerCount() { return l.__animLayers.length; },
    getAnimationLayer(which) {
      if (typeof which === 'number') return Number.isInteger(which) && which >= 0 && which < l.__animLayers.length ? l.__animLayers[which] : null;
      if (typeof which === 'string') return l.__animLayers.find(a => a.name === which) || null;
      return null;
    },
    getAnimation(n) { return globalThis.__tlFind(n, l.id, -1, -1); },
    play() { l.__playing = true; globalThis.__soundCmds.push([l.id, 0, typeof l.volume === 'number' ? l.volume : -1]); },
    pause() { l.__playing = false; globalThis.__soundCmds.push([l.id, 1, 0]); },
    stop() { l.__playing = false; globalThis.__soundCmds.push([l.id, 2, 0]); },
    isPlaying() { return !!l.__playing; }
  };
  const parallaxDepth = Object.freeze(new Vec2(pd[0], pd[1]));
  Object.defineProperty(l, 'parallaxDepth', { value: parallaxDepth, writable: false, enumerable: true, configurable: false });
  Object.defineProperty(l, 'solid', { get() { return solid; }, set(v) { solid = !!v; globalThis.__solidDirty = true; }, enumerable: true });
  globalThis.__markValid(l);
  globalThis.__layerOf.set(l, l);
  globalThis.__layers[id] = l;
  globalThis.__order.push(l);
  if (name && !globalThis.__layersByName[name]) globalThis.__layersByName[name] = l;
  return l;
};
// Layer rotations as wallpaper64.exe computes them: Rz * Ry * Rx, here as the 9 values of a column-major 3x3 matrix.
function __xyz(v) {
  const a = v !== null && typeof v === 'object' ? [v.x, v.y, v.z] : [];
  return a.length === 3 && a.every(Number.isFinite) ? a : null;
}
function __rotation(x, y, z) {
  const cx = Math.cos(x), sx = Math.sin(x), cy = Math.cos(y), sy = Math.sin(y), cz = Math.cos(z), sz = Math.sin(z);
  return [cy * cz, cy * sz, -sy, sx * sy * cz - cx * sz, sx * sy * sz + cx * cz, sx * cy, cx * sy * cz + sx * sz, cx * sy * sz - sx * cz, cx * cy];
}
function __layerRotation(l) {
  const a = __toVec3(l.angles, new Vec3(0, 0, 0)), rad = Math.PI / 180;
  return __rotation(a.x * rad, a.y * rad, a.z * rad);
}
function __mul3(a, b) {
  return b.map((_, i) => { const c = i - i % 3, r = i % 3; return a[r] * b[c] + a[3 + r] * b[c + 1] + a[6 + r] * b[c + 2]; });
}
function __dot(a, b) { return a[0] * b[0] + a[1] * b[1] + a[2] * b[2]; }
function __cross(a, b) { return [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]; }
function __setRotation(l, r) {
  if (!r) return;
  const z = Math.atan2(r[1], r[0]), y = Math.atan2(-r[2], Math.hypot(r[5], r[8]));
  const x = Math.atan2(Math.sin(z) * r[6] - Math.cos(z) * r[7], Math.cos(z) * r[4] - Math.sin(z) * r[3]);
  if (![x, y, z].every(Number.isFinite)) return;
  const deg = 180 / Math.PI;
  l.angles = new Vec3(x * deg, y * deg, z * deg);
  globalThis.__watchId(l.id);
}
// The rotation that points the layer's +Z axis from its origin to `center`, or null when there is none.
function __aim(l, center, up, yawOnly) {
  const c = __xyz(center), u = up === undefined ? [0, 1, 0] : __xyz(up);
  if (!c || !u) return null;
  const unit = v => { const n = Math.hypot(v[0], v[1], v[2]); return n > 1e-6 ? v.map(x => x / n) : null; };
  const n = unit(u);
  if (!n) return null;
  const o = __toVec3(l.origin, new Vec3(0, 0, 0));
  let d = [c[0] - o.x, c[1] - o.y, c[2] - o.z];
  if (yawOnly) { const k = __dot(n, d); d = d.map((x, i) => x - n[i] * k); }
  if (!(__dot(d, d) > 1.1920929e-7)) return null;
  const z = unit(d), x = z && unit(__cross(n, z));
  return x && [...x, ...__cross(z, x), ...z];
}
// Turns towards rotation `to` by at most `speed` degrees a second, the short way round.
function __turn(l, speed = 360, to) {
  if (!Number.isFinite(speed) || speed < 0) throw new Error('Turn speed must be a finite non-negative number.');
  const most = speed * Math.PI / 180 * globalThis.engine.frametime;
  if (!to || !(most > 0)) return;
  const a = __quat(__layerRotation(l));
  let b = __quat(to), dot = a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
  if (dot < 0) { dot = -dot; b = b.map(v => -v); }
  if (!(dot < 1)) return; // already there
  const half = Math.acos(dot), t = most / (2 * half);
  if (!(t < 1)) { __setRotation(l, to); return; }
  // close together the arc is a straight line, and sin(half) too small to divide by
  const [ka, kb] = dot > 0.9995 ? [1 - t, t] : [Math.sin((1 - t) * half) / Math.sin(half), Math.sin(t * half) / Math.sin(half)];
  const q = a.map((v, i) => ka * v + kb * b[i]), n = Math.hypot(...q);
  const [x, y, z, w] = q.map(v => v / n);
  __setRotation(l, [1 - 2 * (y * y + z * z), 2 * (x * y + z * w), 2 * (x * z - y * w), 2 * (x * y - z * w), 1 - 2 * (x * x + z * z), 2 * (y * z + x * w),
    2 * (x * z + y * w), 2 * (y * z - x * w), 1 - 2 * (x * x + y * y)]);
}
// The rotation as a quaternion [x, y, z, w], from its largest component so nothing small is divided by.
function __quat(r) {
  const [xx, xy, xz, yx, yy, yz, zx, zy, zz] = r;
  const all = [
    [1 + xx - yy - zz, yx + xy, zx + xz, yz - zy],
    [yx + xy, 1 + yy - xx - zz, zy + yz, zx - xz],
    [zx + xz, zy + yz, 1 + zz - xx - yy, xy - yx],
    [yz - zy, zx - xz, xy - yx, 1 + xx + yy + zz]
  ];
  const q = all.reduce((best, v, i) => v[i] > best[0] ? [v[i], v] : best, [-1, null])[1], n = Math.hypot(...q);
  return q.map(v => v / n);
}
// The layer, its parent and so on to the top; a scene file can make layers parents of each other.
function __lineage(l) {
  const out = [];
  for (; l && !out.includes(l); l = l.__parent === null ? null : globalThis.__layers[l.__parent]) out.push(l);
  return out;
}
// Gives the layer the parent `p`, or none for null, as wallpaper64.exe does. `keep` changes its own transform so that it stays
// where it is. A layer that would sit inside itself ends up without a parent, and the result is false.
globalThis.__reparented = new Set();
function __attach(l, p, keep) {
  const ok = !__lineage(p).includes(l), old = l.__parent === null ? null : (globalThis.__layers[l.__parent] || null);
  if (!ok) p = null;
  if (p === old) return ok;
  const turn = l => __lineage(l).map(__layerRotation).reduce((m, r) => __mul3(r, m), [1, 0, 0, 0, 1, 0, 0, 0, 1]);
  const world = l => globalThis.__worldMatrix(l).m, col = (m, i) => m.slice(4 * i, 4 * i + 3);
  keep = keep && ok && { at: col(world(l), 3), cols: [0, 1, 2].map(i => col(world(l), i)), turn: turn(l) };
  l.__parent = p ? p.id : null;
  globalThis.__reparented.add(l);
  globalThis.__watchId(l.id);
  if (!keep) return ok;
  const m = p ? world(p) : new Mat4().m, r = turn(p), [a, b, c] = [0, 1, 2].map(i => col(m, i));
  const d = keep.at.map((v, i) => v - m[12 + i]), det = __dot(a, __cross(b, c));
  const vol = Math.hypot(...a) * Math.hypot(...b) * Math.hypot(...c);
  if (vol > 1e-12 && Math.abs(det) > 1e-6 * vol) {
    const at = [__dot(d, __cross(b, c)), __dot(a, __cross(d, c)), __dot(a, __cross(b, d))].map(v => v / det);
    if (at.every(Number.isFinite)) l.origin = new Vec3(...at);
  }
  __setRotation(l, __mul3([r[0], r[3], r[6], r[1], r[4], r[7], r[2], r[5], r[8]], keep.turn));
  l.scale = new Vec3(1, 1, 1);
  const now = world(l);
  l.scale = new Vec3(...[0, 1, 2].map(i => { const nc = col(now, i), den = __dot(nc, nc); return den > 1e-12 ? __dot(keep.cols[i], nc) / den : 1; }));
  return ok;
}
// The product of the layer's and its parents' transforms, as a Mat4 (column-major, moves points from the layer to the world).
globalThis.__worldMatrix = function(layer) {
  let m = null;
  for (const l of __lineage(layer)) {
    globalThis.__watchId(l.id); // keyframe timelines only write to watched layers
    const r = __layerRotation(l), s = __toVec3(l.scale, new Vec3(1, 1, 1)), o = __toVec3(l.origin, new Vec3(0, 0, 0));
    const own = [r[0] * s.x, r[1] * s.x, r[2] * s.x, 0, r[3] * s.y, r[4] * s.y, r[5] * s.y, 0, r[6] * s.z, r[7] * s.z, r[8] * s.z, 0, o.x, o.y, o.z, 1];
    m = m ? m.map((_, i) => { const c = i - i % 4, k = i % 4; return own[k] * m[c] + own[4 + k] * m[c + 1] + own[8 + k] * m[c + 2] + own[12 + k] * m[c + 3]; }) : own;
  }
  return new Mat4(m);
};
// Keyframe timelines as [obj, fx, pass, prop, name, fps, length, owner, startpaused], filled only when a script calls getAnimation.
globalThis.__tl = [];
globalThis.__animObjs = Object.create(null);
globalThis.__animCmds = [];
globalThis.__animNew = [];
globalThis.__anim = function(i) {
  if (i < 0) return null;
  i = __tl[i][7];
  if (__animObjs[i]) return __animObjs[i];
  const [, , , , name, fps, len, , paused] = __tl[i];
  const cmd = (c, v) => { __animCmds.push(i, c, v); };
  __animNew.push(i);
  return globalThis.__markValid(__animObjs[i] = {
    _f: 0, _p: !paused, _r: 1, fps, name: name || '', frameCount: len, duration: len / fps,
    get rate() { return this._r; },
    set rate(v) { v = Number(v); if (Number.isFinite(v)) { this._r = v; cmd(4, v); } },
    play() { this._p = true; cmd(0, 0); },
    pause() { this._p = false; cmd(1, 0); },
    stop() { this._p = false; this._f = 0; cmd(2, 0); },
    isPlaying() { return this._p; },
    getFrame() { return this._f; },
    setFrame(f) { f = Number(f); if (Number.isFinite(f)) { this._f = Math.max(0, Math.min(len, f)); cmd(3, this._f); } }
  });
};
// By animation name, then property name; on one object (fx/pass -1 for the layer itself), or on any layer when obj is undefined.
globalThis.__tlFind = function(n, obj, fx, pass) {
  const on = t => obj === undefined || (t[0] === obj && t[1] === fx && t[2] === pass);
  let i = __tl.findIndex(t => on(t) && t[4] === n);
  if (i < 0) i = __tl.findIndex(t => on(t) && t[3] === n);
  return __anim(i);
};
globalThis.__animSet = function(s) {
  for (let k = 0; k < s.length; k += 3) { const a = __animObjs[s[k]]; a._f = s[k + 1]; a._p = !!s[k + 2]; }
};
globalThis.__texOwn = [];
function __texIndex(d, t) {
  const total = d.reduce((x, y) => x + y, 0);
  if (!(total > 0)) return 0;
  let at = t % total;
  if (at < 0) at += total;
  for (let i = 0; i < d.length; i++) { at -= d[i]; if (at < 0) return i; }
  return 0;
}
globalThis.__texAnim = function(l) {
  const ta = {
    _own: false, _t: 0, _r: 1, _p: true,
    get frameCount() { return l.__texDur.length; },
    get duration() { return l.__texDur.reduce((x, y) => x + y, 0); },
    get rate() { return this._r; },
    set rate(v) { v = Number(v); if (!Number.isFinite(v)) return; if (v !== 1) this._leave(); this._r = v; },
    _leave() {
      if (this._own) return;
      this._own = true;
      this._t = globalThis.engine.runtime;
      globalThis.__texOwn.push(this);
      globalThis.__watchId(l.id);
    },
    _show() { l.__texFrame = __texIndex(l.__texDur, this._t); },
    _tick(dt) { if (this._p) this._t += dt * this._r; this._show(); },
    play() { this._p = true; },
    pause() { this._leave(); this._p = false; this._show(); },
    stop() { this._leave(); this._p = false; this._t = 0; this._show(); },
    isPlaying() { return !this._own || this._p; },
    getFrame() { return __texIndex(l.__texDur, this._own ? this._t : globalThis.engine.runtime); },
    setFrame(f) {
      this._leave();
      const n = Math.max(0, Math.min(l.__texDur.length - 1, Number(f) | 0));
      this._t = l.__texDur.slice(0, n).reduce((x, y) => x + y, 0);
      this._show();
    },
    join() {
      this._own = false; this._r = 1; this._p = true; l.__texFrame = -1;
      globalThis.__texOwn = globalThis.__texOwn.filter(x => x !== this);
    }
  };
  return globalThis.__markValid(ta);
};
function __toBool(v) {
  if (typeof v === 'boolean') return v;
  if (typeof v === 'number') return Number.isFinite(v) && Math.abs(v) > 1e-6;
  return Boolean(v);
}
function __toVec3(v, cur) {
  if (typeof v === 'number') return Number.isFinite(v) ? new Vec3(v, v, v) : cur;
  if (typeof v === 'string') return new Vec3(v);
  if (v && typeof v === 'object') {
    const x = Number(v.x ?? v.r ?? 0);
    const y = Number(v.y ?? v.g ?? x);
    const z = Number(v.z ?? v.b ?? y);
    if (Number.isFinite(x) && Number.isFinite(y) && Number.isFinite(z)) return new Vec3(x, y, z);
  }
  return cur;
}
function __readSlot(s) {
  if (s.kind === 0) return s.layer[s.prop];
  if (s.kind === 1) return s.fx.val;
  if (s.kind === 2) return s.anim[s.prop];
  if (s.kind === 3) return s.fxv.visible;
  return undefined;
}
function __writeFx(fx, v) {
  if (fx.isVec || (typeof v === 'object')) {
    const next = __toVec3(v, null);
    if (!next) return;
    fx.val = next;
  } else {
    const n = Number(v);
    if (!Number.isFinite(n)) return;
    fx.val = n;
  }
  fx.dirty = true;
}
function __writeSlot(s, v) {
  if (v === undefined || v === null) return;
  if (s.kind === 0) {
    const p = s.prop;
    if (p === 'visible') s.layer.visible = __toBool(v);
    else if (p === 'alpha') { const n = Number(v); if (Number.isFinite(n)) s.layer.alpha = n; }
    else if (p === 'fov' || p === 'zoom') s.layer[p] = v;
    else if (p === 'text') s.layer.text = String(v);
    else s.layer[p] = __toVec3(v, s.layer[p]);
  } else if (s.kind === 1) {
    __writeFx(s.fx, v);
  } else if (s.kind === 3) {
    s.fxv.visible = v;
  } else if (s.kind === 2) {
    const n = Number(v);
    if (Number.isFinite(n)) { s.anim[s.prop] = n; s.anim.dirty = true; }
  }
}
// engine.animate, with the errors and the order of events of scenescript64.dll. A tween is 'active', then 'cancelled', or
// 'completing' until its callbacks have run and 'completed' after. `held` ones were made since the last shown frame.
globalThis.__tweens = [];
globalThis.__tweenCalls = [];
globalThis.__easings = Object.assign(Object.create(null), {
  linear: p => p, easeIn: p => p * p, easeOut: p => (2 - p) * p, easeInOut: p => p < 0.5 ? 2 * p * p : 1 - 2 * (1 - p) * (1 - p)
});
// A value as its vector class (null for a number) and a copy of its components.
function __tweenValue(v) {
  if (typeof v === 'number') {
    if (!Number.isFinite(v)) throw new Error('Animation values must be finite.');
    return { T: null, c: [v] };
  }
  const T = [Vec2, Vec3, Vec4].find(T => v instanceof T);
  if (!T) throw new Error('Animation values must be numbers or Vec2, Vec3 or Vec4 objects.');
  const c = __components(v, T);
  if (!c.every(Number.isFinite)) throw new Error('Animation vector components must be finite numbers.');
  return { T, c };
}
function __tweenRead(t) {
  const v = __tweenValue(t.read());
  if (v.T !== t.to.T) throw new Error("Animation endpoints must match the target property's numeric or vector type.");
  return v;
}
function __tweenWrite(t, p) {
  const c = p >= 1 ? t.to.c : t.start.c.map((v, i) => v + (t.to.c[i] - v) * p);
  t.write(t.to.T ? new t.to.T(...c) : c[0]);
}
function __tweenEnd(t, state) {
  if (t.state !== 'active') return false;
  t.state = state;
  globalThis.__tweens.splice(globalThis.__tweens.indexOf(t), 1);
  globalThis.__tweenCalls.push(t);
  return true;
}
function __tweenStep(t, dt) {
  if (t.held && (t.from || t.duration > 0 || t.wait > 0)) return;
  if (t.wait > 0) {
    if (!(dt > 0)) return;
    t.wait = Math.max(t.wait - dt, 0);
    if (t.wait > 0) return;
    t.start = t.from || __tweenRead(t);
    if (t.from || t.duration > 0) { __tweenWrite(t, 0); return; }
  }
  t.elapsed = Math.min(t.elapsed + (dt > 0 ? dt : 0), t.duration);
  const p = t.duration > 0 ? t.elapsed / t.duration : 1;
  __tweenWrite(t, t.easing(p));
  if (p >= 1) __tweenEnd(t, 'completing');
}
globalThis.__runTweens = function(each) {
  for (const t of globalThis.__tweens.slice()) {
    if (t.state !== 'active') continue;
    try { each(t); } catch(_) { __tweenEnd(t, 'cancelled'); }
  }
  for (const t of globalThis.__tweenCalls.splice(0)) {
    if (t.state === 'cancelled') { try { t.onCancelled?.(); } catch(_) {} continue; }
    try { t.onComplete?.(); } catch(_) {}
    for (let i = 0; i < t.then.length; i++) { try { t.then[i](); } catch(_) {} }
    t.state = 'completed';
  }
};
// Takes the layers destroyLayer marked out of the scene; their children stay, without a parent. The renderer still holds what it
// loaded for them, so they stay watched: hidden, black (so that a lamp goes out) and silent, whatever writes to them.
globalThis.__bury = function() {
  const names = globalThis.__layersByName, order = globalThis.__order;
  for (const l of globalThis.__doomed.splice(0)) {
    for (const s of globalThis.__scripts) {
      if (s.layer === l && s.mod._destroy) { try { s.mod._destroy(); } catch(_) {} }
    }
    globalThis.__scripts = globalThis.__scripts.filter(s => s.layer !== l);
    for (const t of globalThis.__tweens.filter(t => t.target === l)) __tweenEnd(t, 'cancelled');
    for (const c of [...order.filter(c => c.__parent === l.id), l]) __attach(c, null, false);
    order.splice(order.indexOf(l), 1);
    const model = globalThis.__modelLayers.get(l);
    globalThis.__modelLayers.delete(l);
    if (model) globalThis.__freeModel(model);
    const camSt = globalThis.__camStates.get(l);
    if (camSt) {
      for (const p of camSt.paths) globalThis.__validObjects.delete(p.obj);
      if (globalThis.__camOverride === l) globalThis.__camOverride = null;
      if (globalThis.__camActive === l) globalThis.__camActive = null;
      globalThis.__camStates.delete(l);
    }
    for (const n of Object.keys(names).filter(n => names[n] === l)) {
      names[n] = order.find(o => o.name === n);
    }
    globalThis.__validObjects.delete(l);
    l.stop();
    l.play = () => {};
    l.visible = false; // ends __watchOnWrite's stand-ins
    Object.defineProperty(l, 'visible', { get() { return false; }, set() {} });
    Object.defineProperty(l, 'color', { get() { return new Vec3(0, 0, 0); }, set() {} });
    globalThis.__watchId(l.id);
  }
};
globalThis.engine.animate = function(target, key, ...rest) {
  if (globalThis.__globalScope) throw new Error('engine.animate must be called from a running script event or callback.');
  if (rest.length !== 2 && rest.length !== 3) throw new Error('engine.animate requires a target and property, or getter and setter, followed by [from,] to and options.');
  const byCall = typeof target === 'function' && typeof key === 'function';
  if (!byCall && (target === null || typeof target !== 'object' || typeof key !== 'string')) throw new Error('engine.animate requires an object and property name, or getter and setter functions.');
  const options = rest.pop() ?? {};
  // the first member that is set, in seconds
  const seconds = (what, members) => {
    const m = members.find(m => options[m[0]] !== undefined);
    if (m && !(Number.isFinite(options[m[0]]) && options[m[0]] >= 0)) throw new Error(`Animation ${what} must be a finite, nonnegative number.`);
    return m && options[m[0]] * m[1];
  };
  const duration = seconds('duration', [['milliseconds', 0.001], ['seconds', 1], ['duration', 0.001]]);
  if (duration === undefined) throw new Error('Animation options require milliseconds, seconds or duration.');
  const wait = seconds('delay', [['delaymilliseconds', 0.001], ['delayseconds', 1], ['delay', 0.001]]) ?? 0;
  const { onComplete, onCancelled } = options;
  const easing = globalThis.__easings[options.easing === undefined ? 'linear' : options.easing];
  if (!easing) throw new Error('Animation easing must be linear, easeIn, easeOut or easeInOut.');
  if ([onComplete, onCancelled].some(f => f !== undefined && typeof f !== 'function')) throw new Error('Animation callbacks must be functions.');
  const to = __tweenValue(rest.pop()), from = rest.length ? __tweenValue(rest[0]) : null;
  if (from && from.T !== to.T) throw new Error('Animation endpoints must have the same numeric or vector type.');

  const layer = byCall ? null : globalThis.__findLayer(target);
  if (layer) target = layer;
  if (!byCall) {
    let o = target, d;
    while (o !== null && !(d = Object.getOwnPropertyDescriptor(o, key))) o = Object.getPrototypeOf(o);
    if (d ? !d.writable && !d.set : !Object.isExtensible(target)) throw new Error('The animation property is not writable.');
  }
  const t = {
    target, key, from, to, duration, wait, easing, onComplete, onCancelled, state: 'active', held: true, elapsed: 0, then: [], start: from,
    read: byCall ? target : () => target[key], write: byCall ? key : v => { target[key] = v; }
  };
  if (wait === 0 && !(from && byCall)) {
    const now = __tweenRead(t);
    t.start = from || now;
  }
  const running = () => globalThis.__tweens.find(o => o.target === target && o.key === key);
  if (globalThis.__tweens.length >= globalThis.__limits.tweens && !running()) throw new Error('Too many animations.');
  if (from && wait === 0) __tweenWrite(t, 0); // when this throws, the one already running goes on
  const old = running(); // looked up again, as a setter can start or cancel animations
  if (old) __tweenEnd(old, 'cancelled');
  else if (globalThis.__tweens.length >= globalThis.__limits.tweens) throw new Error('Too many animations.');
  if (layer) globalThis.__watchId(layer.id);
  globalThis.__tweens.push(t);
  const handle = () => {
    if (globalThis.__globalScope) throw new Error('Animations can only be cancelled from a running script event or callback.');
    return __tweenEnd(t, 'cancelled');
  };
  handle.then = f => {
    if (globalThis.__globalScope) throw new Error('Animation completion callbacks must be registered from a running script event or callback.');
    if (typeof f !== 'function') throw new Error('Animation then requires one callback function.');
    if (t.state === 'completed') { try { f(); } catch(_) {} }
    else if (t.state !== 'cancelled') {
      if (t.then.length >= globalThis.__limits.listeners) throw new Error('Too many animation callbacks.');
      t.then.push(f);
    }
    return handle;
  };
  return handle;
};
globalThis.__startupScripts = function() {
  for (const s of globalThis.__scripts) {
    if (s.mod._init) {
      try {
        const r = s.mod._init(__readSlot(s));
        if (r !== undefined && r !== null) __writeSlot(s, r);
      } catch(_) {}
    }
  }
  for (const s of globalThis.__scripts) {
    if (s.mod._applyUser) {
      try { s.mod._applyUser(Object.assign({}, globalThis.engine.userProperties || {}, s.mod._sp || {})); } catch(_) {}
    }
  }
  for (const s of globalThis.__scripts) {
    if (s.mod._applyGeneral) {
      try { s.mod._applyGeneral({ language: globalThis.__language }); } catch(_) {}
    }
  }
  globalThis.__media('mediaStatusChanged', { enabled: true }); // rust-lwpe has no setting to switch it off
};
globalThis.__resize = function(w, h, changed) {
  globalThis.engine.screenResolution = new Vec2(w, h);
  if (!changed) return;
  for (const s of globalThis.__scripts) {
    if (s.mod._resize) { try { s.mod._resize(new Vec2(w, h)); } catch(_) {} }
  }
};
globalThis.input = { cursorWorldPosition: new Vec3(0, 0, 0), cursorScreenPosition: new Vec2(0, 0), cursorLeftDown: false };
globalThis.__cursor = function(wx, wy, sx, sy, down, evs) {
  globalThis.input = { cursorWorldPosition: new Vec3(wx, wy, 0), cursorScreenPosition: new Vec2(sx, sy), cursorLeftDown: down };
  for (const [name, id, lx, ly, hitBox] of evs) {
    for (const s of globalThis.__scripts) {
      const f = s.layer.id === id && s.mod._on[name];
      if (f) {
        const ev = { worldPosition: new Vec3(wx, wy, 0), localPosition: new Vec3(lx, ly, 0) };
        if (typeof hitBox === 'string' && hitBox.length > 0) ev.hitBox = hitBox;
        try { f(ev); } catch(_) {}
      }
    }
  }
};
globalThis.__media = function(name, ev) {
  for (const s of globalThis.__scripts) {
    const f = s.mod._media[name];
    if (f) { try { f(ev); } catch(_) {} }
  }
};
globalThis.__tickAll = function(time, dt, loading) {
  globalThis.engine.runtime = time;
  globalThis.engine.frametime = dt;
  const keep = [];
  for (const t of globalThis.__timers) {
    if (t.dead) continue;
    if (time >= t.next) {
      try { t.fn(); } catch(_) {}
      if (t.interval && !t.dead) {
        t.next = time + t.period;
        keep.push(t);
      }
    } else {
      keep.push(t);
    }
  }
  globalThis.__timers = keep;
  for (const ta of globalThis.__texOwn) ta._tick(dt);
  globalThis.__stepVideos(dt);
  globalThis.__updating = true;
  try {
    for (const s of globalThis.__scripts) {
      if (s.mod._update) {
        try {
          const r = s.mod._update(__readSlot(s));
          if (r !== undefined && r !== null) __writeSlot(s, r);
        } catch(_) {}
      }
    }
  } finally {
    globalThis.__updating = false;
  }
  globalThis.__runTweens(t => __tweenStep(t, dt));
  // the load tick is not shown, so what it holds stays held for the first frame that is
  if (!loading) {
    globalThis.__runTweens(t => {
      if (t.held && t.from && t.wait === 0) __tweenWrite(t, 0); // update() may have overwritten the start value
      t.held = false;
    });
    globalThis.__bury();
  }
  globalThis.__stepCameras(dt);
};
"#;

const FALLBACK_WEMATH: &str = r#"
export let deg2rad = Math.PI / 180;
export let rad2deg = 180 / Math.PI;
export function smoothStep(min, max, v) {
  let x = Math.max(0, Math.min(1, (v - min) / (max - min)));
  return x * x * (3 - 2 * x);
}
export function mix(a, b, v) { return a + (b - a) * v; }
"#;

const FALLBACK_WECOLOR: &str = r#"
export function normalizeColor(c) { return new Vec3(c.x / 255, c.y / 255, c.z / 255); }
export function expandColor(c) { return new Vec3(c.x * 255, c.y * 255, c.z * 255); }
export function rgb2hsv(r) {
  var g = r.y, b = r.z; r = r.x;
  var max = Math.max(r,g,b), min = Math.min(r,g,b), d = max - min, h = 0, s = max === 0 ? 0 : d / max, v = max;
  if (max !== min) {
    if (max === r) h = ((g - b) + d * (g < b ? 6 : 0)) / (6 * d);
    else if (max === g) h = ((b - r) + d * 2) / (6 * d);
    else h = ((r - g) + d * 4) / (6 * d);
  }
  return new Vec3(h, s, v);
}
export function hsv2rgb(h) {
  var r = 0, g = 0, b = 0, s = h.y, v = h.z; h = h.x;
  var i = Math.floor(h * 6), f = h * 6 - i, p = v * (1 - s), q = v * (1 - f * s), t = v * (1 - (1 - f) * s);
  switch (i % 6) {
    case 0: r=v; g=t; b=p; break; case 1: r=q; g=v; b=p; break; case 2: r=p; g=v; b=t; break;
    case 3: r=p; g=q; b=v; break; case 4: r=t; g=p; b=v; break; case 5: r=v; g=p; b=q; break;
  }
  return new Vec3(r, g, b);
}
"#;

const FALLBACK_WEVECTOR: &str = r#"
import * as WEMath from 'WEMath';
export function angleVector2(a) { a *= WEMath.deg2rad; return new Vec2(Math.cos(a), Math.sin(a)); }
export function vectorAngle2(d) { return Math.atan2(d.y, d.x) * WEMath.rad2deg; }
"#;

const FALLBACK_BASECLASSES: &str = r#"
class Vec2 {
  constructor(x, y) { this.x = Number(x) || 0; this.y = Number(y ?? x) || 0; }
  add(f) { return typeof f === 'number' ? new Vec2(this.x+f, this.y+f) : new Vec2(this.x+f.x, this.y+f.y); }
  subtract(f) { return typeof f === 'number' ? new Vec2(this.x-f, this.y-f) : new Vec2(this.x-f.x, this.y-f.y); }
  multiply(f) { return typeof f === 'number' ? new Vec2(this.x*f, this.y*f) : new Vec2(this.x*f.x, this.y*f.y); }
  divide(f) { return typeof f === 'number' ? new Vec2(this.x/f, this.y/f) : new Vec2(this.x/f.x, this.y/f.y); }
  copy() { return new Vec2(this.x, this.y); }
}
class Vec3 {
  constructor(x, y, z) {
    if (typeof x === 'string') { const p = x.trim().split(/\s+/); this.x = parseFloat(p[0])||0; this.y = parseFloat(p[1])||0; this.z = parseFloat(p[2])||0; }
    else if (x && typeof x === 'object') { this.x = Number(x.x)||0; this.y = Number(x.y)||0; this.z = Number(x.z)||0; }
    else { this.x = Number(x)||0; this.y = Number(y ?? x)||0; this.z = Number(z ?? (y !== undefined ? 0 : x))||0; }
  }
  add(f) { return typeof f === 'number' ? new Vec3(this.x+f, this.y+f, this.z+f) : new Vec3(this.x+f.x, this.y+f.y, this.z+f.z); }
  subtract(f) { return typeof f === 'number' ? new Vec3(this.x-f, this.y-f, this.z-f) : new Vec3(this.x-f.x, this.y-f.y, this.z-f.z); }
  multiply(f) { return typeof f === 'number' ? new Vec3(this.x*f, this.y*f, this.z*f) : new Vec3(this.x*f.x, this.y*f.y, this.z*f.z); }
  divide(f) { return typeof f === 'number' ? new Vec3(this.x/f, this.y/f, this.z/f) : new Vec3(this.x/f.x, this.y/f.y, this.z/f.z); }
  copy() { return new Vec3(this.x, this.y, this.z); }
}
class Vec4 {
  constructor(x, y, z, w) { this.x = Number(x)||0; this.y = Number(y)||0; this.z = Number(z)||0; this.w = Number(w)||0; }
}
class Mat4 {
  constructor(m) { this.m = Array.isArray(m) && m.length === 16 ? m.slice() : [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1]; }
}
class CameraEvent {
  static TYPE_PATH_STARTED = 'pathstarted';
  static TYPE_PATH_COMPLETED = 'pathcompleted';
  static TYPE_ALL_PATHS_COMPLETED = 'allpathscompleted';
  static TYPE_CAMERA_ACTIVATED = 'cameraactivated';
  static TYPE_CAMERA_DEACTIVATED = 'cameradeactivated';
}
Object.freeze(CameraEvent);
class AnimationEvent {
  static LIFECYCLE_ENTER = 'enter';
  static LIFECYCLE_EXIT = 'exit';
}
Object.freeze(AnimationEvent);
globalThis.ICamera = Object.freeze({ QUEUE_RANDOM: 'random', QUEUE_SEQUENTIAL: 'sequential' });
globalThis.IMaterial = Object.freeze({
  BLEND_NORMAL: 'normal', BLEND_TRANSLUCENT: 'translucent', BLEND_ADDITIVE: 'additive',
  BLEND_ALPHA_TO_COVERAGE: 'alphatocoverage', BLEND_SCREEN: 'screen', BLEND_MULTIPLY: 'multiply',
  BLEND_SUBTRACTIVE: 'subtractive', BLEND_EXCLUSION: 'exclusion', BLEND_LIGHTEN: 'lighten',
  BLEND_DARKEN: 'darken', BLEND_MODULATE_2X: 'modulate2x', BLEND_NEGATIVE_TINT: 'negativetint',
  BLEND_INVERSE_MULTIPLY: 'inversemultiply', BLEND_MODULATED_ADDITIVE: 'modulatedadditive',
  COLOR_WRITE_DISABLED: 'disabled', COLOR_WRITE_ENABLED: 'enabled',
  DEPTH_TEST_DISABLED: 'disabled', DEPTH_TEST_ENABLED: 'enabled',
  DEPTH_WRITE_DISABLED: 'disabled', DEPTH_WRITE_ENABLED: 'enabled',
  CULL_NORMAL: 'normal', CULL_NO_CULL: 'nocull'
});
globalThis.IAnimationLayer = Object.freeze({ REQUEST_POLICY_QUEUE: 'queue', REQUEST_POLICY_FORCE: 'force' });
globalThis.ISoundLayer = Object.freeze({ PLAYBACK_LOOP: 'loop', PLAYBACK_RANDOM: 'random', PLAYBACK_SINGLE: 'single' });
globalThis.ITextLayer = Object.freeze({
  DEPTH_TEST_DISABLED: 'disabled', DEPTH_TEST_ENABLED: 'enabled',
  HORIZONTAL_ALIGN_LEFT: 'left', HORIZONTAL_ALIGN_CENTER: 'center', HORIZONTAL_ALIGN_RIGHT: 'right',
  VERTICAL_ALIGN_CENTER: 'center', VERTICAL_ALIGN_TOP: 'top', VERTICAL_ALIGN_BOTTOM: 'bottom',
  ANCHOR_NONE: 'none', ANCHOR_CENTER: 'center', ANCHOR_TOP: 'top', ANCHOR_TOP_RIGHT: 'topright',
  ANCHOR_RIGHT: 'right', ANCHOR_BOTTOM_RIGHT: 'bottomright', ANCHOR_BOTTOM: 'bottom',
  ANCHOR_BOTTOM_LEFT: 'bottomleft', ANCHOR_LEFT: 'left', ANCHOR_TOP_LEFT: 'topleft'
});
globalThis.IImageLayer = Object.freeze({
  ALIGN_CENTER: 'center', ALIGN_TOP: 'top', ALIGN_TOP_RIGHT: 'topright', ALIGN_RIGHT: 'right',
  ALIGN_BOTTOM_RIGHT: 'bottomright', ALIGN_BOTTOM: 'bottom', ALIGN_BOTTOM_LEFT: 'bottomleft',
  ALIGN_LEFT: 'left', ALIGN_TOP_LEFT: 'topleft'
});
globalThis.ILightLayer = Object.freeze({
  TYPE_POINT: 'lpoint', TYPE_SPOT: 'lspot', TYPE_TUBE: 'ltube', TYPE_DIRECTIONAL: 'ldirectional'
});
globalThis.IEngineAnimationOptions = Object.freeze({ EASING_LINEAR: 'linear', EASING_EASE_IN: 'easeIn', EASING_EASE_OUT: 'easeOut', EASING_EASE_IN_OUT: 'easeInOut' });
globalThis.MediaPropertiesEvent = Object.freeze({ CONTENT_TYPE_UNKNOWN: '', CONTENT_TYPE_MUSIC: 'music', CONTENT_TYPE_VIDEO: 'video', CONTENT_TYPE_IMAGE: 'image' });
globalThis.IScene = Object.freeze({ BEFORE: 'before', AFTER: 'after' });
globalThis.IModelData = Object.freeze({ POSITION: 'position', NORMAL: 'normal', TANGENT_SIGNED: 'tangentSigned', UV: 'uv', UV_VEC4: 'uvVec4', COLOR: 'color' });
"#;

/// Length of the JS name, keyword or number at the start of `s`.
fn word_len(s: &str) -> usize {
    s.find(|c: char| !c.is_alphanumeric() && c != '_' && c != '$').unwrap_or(s.len())
}

/// Length of the string, comment or, where one can stand, regular expression at the start of `s`; 0 for anything else.
/// A string without its end stops at the line's end, so that it only spoils its own line.
fn literal_len(s: &str, regex: bool) -> usize {
    let b = s.as_bytes();
    let line = || s.find(['\n', '\r']).unwrap_or(s.len());
    match (b.first(), b.get(1)) {
        (Some(b'/'), Some(b'/')) => line(),
        (Some(b'/'), Some(b'*')) => s[2..].find("*/").map_or(s.len(), |i| i + 4),
        (Some(&q @ (b'"' | b'\'' | b'/')), _) if q != b'/' || regex => {
            let (mut i, mut class) = (1, false);
            while let Some(&c) = b.get(i) {
                match c {
                    b'\n' | b'\r' => return if q == b'/' { 0 } else { i },
                    b'\\' if q != b'/' && b[i + 1..].starts_with(b"\r\n") => i += 2,
                    b'\\' if q != b'/' || !matches!(b.get(i + 1), Some(b'\n' | b'\r')) => i += 1,
                    b'[' if q == b'/' => class = true,
                    b']' => class = false,
                    _ if c == q && !class => return i + 1,
                    _ => {}
                }
                i += 1;
            }
            if q == b'/' { 0 } else { s.len() }
        }
        _ => 0,
    }
}

/// Length of template text up to and including the closing backtick or the next `${`.
fn template_len(s: &str) -> usize {
    let b = s.as_bytes();
    let mut i = 0;
    while let Some(&c) = b.get(i) {
        match c {
            b'`' => return i + 1,
            b'$' if b.get(i + 1) == Some(&b'{') => return i + 2,
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
    s.len()
}

/// `s` without the whitespace and comments at its start.
fn skip_space(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if !s.starts_with("//") && !s.starts_with("/*") {
            return s;
        }
        s = &s[literal_len(s, false)..];
    }
}

/// The name a function or class declaration such as `async function* f` makes.
fn declared_name(mut s: &str) -> Option<&str> {
    loop {
        let (word, rest) = s.split_at(word_len(s));
        match word {
            "async" | "function" | "class" => s = skip_space(skip_space(rest).trim_start_matches('*')),
            _ => return (!word.is_empty()).then_some(word),
        }
    }
}

/// What follows the expression at the start of `s`: a `,` or `;`, a bracket that it did not open, or the end of its line.
fn skip_value(mut s: &str) -> &str {
    let mut open = vec![]; // the brackets around this place; true for a template's `${`
    let mut last = '='; // the character before, without spaces; a word is `a` and a string or the like `)`
    while let Some(c) = s.chars().next() {
        let regex = last != 'a' && !matches!(last, ')' | ']' | '}');
        let comment = s.starts_with("//") || s.starts_with("/*");
        let mut len = word_len(s);
        if len > 0 {
            last = 'a';
        } else if literal_len(s, regex) > 0 {
            len = literal_len(s, regex);
            if !comment {
                last = ')';
            }
        } else {
            len = c.len_utf8();
            let mut template = c == '`';
            match c {
                ',' | ';' if open.is_empty() => return s,
                // a line's end ends the expression, unless an operator before or after it goes on
                '\n' if open.is_empty() && matches!(last, 'a' | ')' | ']' | '}') && !skip_space(s).starts_with(|c| ",.+-*/%&|^<>?:=([`".contains(c)) => return s,
                '(' | '[' | '{' => open.push(false),
                ')' | ']' | '}' => match open.pop() {
                    Some(hole) => template = hole,
                    None => return s,
                },
                _ => {}
            }
            if template {
                len += template_len(&s[len..]);
                if s[..len].ends_with("${") {
                    open.push(true);
                }
                last = if s[..len].ends_with("${") { '(' } else { ')' };
            } else if !c.is_whitespace() {
                last = if matches!(c, '+' | '-') && last == c { ')' } else { c };
            }
        }
        s = &s[len..];
    }
    s
}

/// The names that what follows `let`, `var` or `const` declares, those in `{ a, b: c }` and `[d]` patterns too.
fn bound_names(mut s: &str) -> Vec<&str> {
    let mut names = vec![];
    let mut open = vec![]; // the brackets of the patterns around this place
    let mut value = false; // after the `:` of a pattern's member
    loop {
        s = skip_space(s);
        s = s.strip_prefix("...").map_or(s, skip_space);
        let key = open.last() == Some(&'{') && !std::mem::take(&mut value);
        let mut name = "";
        match s.chars().next() {
            Some('}' | ']') if open.pop().is_some() => s = &s[1..],
            Some(',') if !open.is_empty() => {}
            Some('[') if key => s = skip_value(&s[1..]).strip_prefix(']').unwrap_or(""),
            Some(c @ ('{' | '[')) => {
                open.push(c);
                s = &s[1..];
                continue;
            }
            _ => {
                let len = word_len(s);
                name = &s[..len];
                s = &s[if len > 0 { len } else { literal_len(s, false) }..];
            }
        }
        s = skip_space(s);
        if key && let Some(rest) = s.strip_prefix(':') {
            value = true;
            s = rest;
            continue;
        }
        if !name.is_empty() && !name.starts_with(|c: char| c.is_ascii_digit()) {
            names.push(name);
        }
        if let Some(rest) = s.strip_prefix('=') {
            s = skip_space(skip_value(rest));
        }
        if let Some(rest) = s.strip_prefix(',') {
            s = rest;
        } else if open.is_empty() || !s.starts_with(['}', ']']) {
            return names;
        }
    }
}

/// `s` up to the first of `ends`, without comments, and what starts at that character.
fn until<'a>(mut s: &'a str, ends: &[char]) -> Option<(String, &'a str)> {
    let mut out = String::new();
    loop {
        let c = s.chars().next()?;
        if ends.contains(&c) {
            return Some((out, s));
        }
        if s.starts_with("//") || s.starts_with("/*") {
            out.push(' ');
            s = &s[literal_len(s, false)..];
        } else {
            out.push(c);
            s = &s[c.len_utf8()..];
        }
    }
}

/// The `a as b` pairs of an import or export list; without `as` both names are the same.
fn module_names(list: &str) -> impl Iterator<Item = (&str, &str)> {
    list.split(',').filter_map(|item| match item.split_whitespace().collect::<Vec<_>>()[..] {
        [a] => Some((a, a)),
        [a, "as", b] => Some((a, b)),
        _ => None,
    })
}

/// The module that the string at the start of `s` names, as the code that reads it, and what follows the string.
fn module_of(s: &str) -> Option<(String, &str)> {
    let s = skip_space(s);
    let quote = s.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    let (name, rest) = s[1..].split_once(quote)?;
    Some((format!("(globalThis.__modules[{}] || {{}})", serde_json::Value::from(name)), rest))
}

/// What follows the keyword `export`: the rest of the script and what to write in place of the module syntax before it.
/// `renamed` collects the names an export list gives, to be set when the script has run. None when this is no export.
fn strip_export<'a>(s: &'a str, exports: &mut Vec<String>, renamed: &mut String) -> Option<(&'a str, String)> {
    let s = skip_space(s);
    if let Some(list) = s.strip_prefix('{') {
        let (list, rest) = until(list, &['}'])?;
        let rest = &rest[1..];
        let (module, rest) = match skip_space(rest).strip_prefix("from").and_then(module_of) {
            Some((module, rest)) => (Some(module), rest),
            None => (None, rest),
        };
        let mut inline = Vec::new();
        for (from, to) in module_names(&list).filter(|n| n.1 != "default") {
            if module.is_some() {
                inline.push(format!("{from}: {to}"));
            } else if from != to {
                let _ = write!(renamed, "\nvar {to} = {from};");
            }
            exports.push(to.to_string());
        }
        let js = match module {
            Some(m) if !inline.is_empty() => format!("const {{ {} }} = {m};", inline.join(", ")),
            _ => ";".into(),
        };
        return Some((rest, js));
    }
    let (word, rest) = s.split_at(word_len(s));
    let default = word == "default";
    let decl = if default { skip_space(rest) } else { s };
    let (keyword, after) = decl.split_at(word_len(decl));
    let names = match keyword {
        "let" | "var" | "const" => bound_names(after),
        "async" | "function" | "class" => declared_name(decl).into_iter().collect(),
        _ if default => vec![],
        _ => return None,
    };
    if default && names.is_empty() {
        return Some((decl, "var __default = ".into()));
    }
    exports.extend(names.into_iter().map(str::to_string));
    Some((decl, String::new()))
}

/// The same for the keyword `import`. Wallpaper Engine's modules have no default export, so importing one makes nothing.
fn strip_import(s: &str) -> Option<(&str, String)> {
    let s = skip_space(s);
    let (clause, from) = until(s, &['\'', '"'])?;
    if clause.contains(|c: char| !c.is_alphanumeric() && !c.is_whitespace() && !"_$*{},".contains(c)) {
        return None;
    }
    let (module, rest) = module_of(from)?;
    let clause = clause.trim();
    let mut what = if clause.is_empty() { "" } else { clause.strip_suffix("from")?.trim() };
    // Strip a leading default import binding before `* as` or `{ ... }` (e.g. `import d, { a } from 'm'`).
    if let Some((head, tail)) = what.split_once(',') {
        let head = head.trim();
        if word_len(head) == head.len() && !head.is_empty() {
            what = tail.trim();
        }
    }
    let names = if let Some(all) = what.strip_prefix('*') {
        all.trim_start().strip_prefix("as")?.trim().to_string()
    } else if let Some(list) = what.strip_prefix('{').and_then(|l| l.strip_suffix('}')) {
        format!("{{ {} }}", module_names(list).map(|(from, to)| format!("{from}: {to}")).collect::<Vec<_>>().join(", "))
    } else {
        return Some((rest, String::new()));
    };
    Some((rest, format!("const {names} = {module};")))
}

/// The script as code for a function body: `import` reads `__modules`, and `export` goes, with the exported names in `mod_exports`.
/// Reads just enough JavaScript to leave strings, templates, regular expressions and comments alone.
fn strip_es_module(src: &str, mod_exports: Option<&mut Vec<String>>) -> String {
    let mut s = src.strip_prefix('\u{feff}').unwrap_or(src);
    let mut out = String::with_capacity(s.len() + 64);
    let (mut exports, mut renamed) = (Vec::new(), String::new());
    let mut open = vec![]; // for each `${` around this place, how many `{` are open in it
    let mut parens = vec![]; // true if the matching `(` followed if/while/for/with (so `)` allows a regex)
    let mut last_word = "";
    let mut regex = true; // a `/` here starts a regular expression
    let mut member = false; // after a `.`
    while let Some(c) = s.chars().next() {
        let word = word_len(s);
        if word > 0 {
            let (name, rest) = s.split_at(word);
            let module = match name {
                "export" if !member => strip_export(rest, &mut exports, &mut renamed),
                "import" if !member => strip_import(rest),
                _ => None,
            };
            let operator = matches!(name, "return" | "typeof" | "case" | "in" | "of" | "delete" | "void" | "throw" | "new" | "else" | "do" | "instanceof" | "yield" | "await");
            regex = module.is_some() || (operator && !member);
            last_word = if module.is_some() { "" } else { name };
            member = false;
            s = match module {
                Some((rest, js)) => {
                    out.push_str(&js);
                    rest
                }
                None => {
                    out.push_str(name);
                    rest
                }
            };
            continue;
        }
        let comment = s.starts_with("//") || s.starts_with("/*");
        let mut len = literal_len(s, regex);
        if len > 0 && !comment {
            (regex, member, last_word) = (false, false, "");
        } else if len == 0 {
            len = c.len_utf8();
            let mut template = c == '`';
            match (c, open.last_mut()) {
                ('{', Some(n)) => *n += 1,
                ('}', Some(0)) => {
                    open.pop();
                    template = true;
                }
                ('}', Some(n)) => *n -= 1,
                _ => {}
            }
            if template {
                len += template_len(&s[len..]);
                if s[..len].ends_with("${") {
                    open.push(0);
                }
            }
            if !c.is_whitespace() {
                let postfix = matches!(c, '+' | '-') && out.ends_with(c);
                regex = if template {
                    s[..len].ends_with("${")
                } else if c == '(' {
                    parens.push(matches!(last_word, "if" | "while" | "for" | "with"));
                    true
                } else if c == ')' {
                    parens.pop().unwrap_or(false)
                } else {
                    !matches!(c, ']') && !postfix
                };
                member = c == '.';
                last_word = "";
            }
        }
        out.push_str(&s[..len]);
        s = &s[len..];
    }
    out.push_str(&renamed);
    if let Some(dst) = mod_exports {
        *dst = exports;
    }
    out
}

fn load_module_js(assets: &Assets, asset_path: &str, fallback: &str, mod_name: &str) -> String {
    let raw = assets
        .read(asset_path)
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_else(|| fallback.to_string());
    let mut exports = Vec::new();
    let body = strip_es_module(&raw, Some(&mut exports));
    let fields: Vec<String> = exports.iter().map(|e| format!("{e}")).collect();
    format!("globalThis.__modules['{mod_name}'] = (function() {{\n{body}\nreturn {{ {} }};\n}})();", fields.join(", "))
}

/// Wallpaper Engine's interface languages (its `locale/core_*.json` files).
const LANGUAGES: &[&str] = &[
    "ar-sa", "be-by", "bg-bg", "cs-cz", "da-dk", "de-de", "el-gr", "en-us", "es-419", "es-es", "fa-ir", "fi-fi", "fil-ph", "fr-fr", "he-il",
    "hu-hu", "id-id", "it-it", "ja-jp", "ko-kr", "lt-lt", "ms-my", "nb-no", "nl-nl", "pl-pl", "pt-br", "pt-pt", "ro-ro", "ru-ru", "sk-sk",
    "sl-si", "sv-se", "th-th", "tr-tr", "uk-ua", "vi-vn", "zh-chs", "zh-cht",
];

/// The Wallpaper Engine language closest to a POSIX locale such as `de_AT.UTF-8`; English when there is none.
fn we_language(locale: &str) -> &'static str {
    let tag = locale.split(['.', '@']).next().unwrap_or("").replace('_', "-").to_ascii_lowercase();
    let (lang, region) = tag.split_once('-').unwrap_or((tag.as_str(), ""));
    let want = match (lang, region) {
        ("zh", r) if r.split('-').any(|s| matches!(s, "hant" | "tw" | "hk" | "mo")) => "zh-cht",
        ("zh", _) => "zh-chs",
        ("es", "es" | "") => "es-es",
        ("es", _) => "es-419",
        ("pt", "br") => "pt-br",
        ("pt", _) => "pt-pt",
        ("no" | "nn", _) => "nb-no",
        _ => lang,
    };
    LANGUAGES.iter().find(|l| **l == want || l.split('-').next() == Some(want)).copied().unwrap_or("en-us")
}

/// The `language` general setting, from the locale variables in POSIX order.
fn system_language() -> &'static str {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()));
    we_language(locale.as_deref().unwrap_or(""))
}

/// The `ISceneProperties` the scene carries; colors and tints are arrays. What the scene does not keep
/// (the strengths of a switched-off effect) stays undefined.
fn scene_properties(sc: &Scene) -> serde_json::Value {
    // a color like "inf 0 0" or scalar like "nan" in scene.json must still give numbers
    let num = |n: f32| if n.is_finite() { n } else { 0.0 };
    let color = |v: [f32; 3]| v.map(num);
    let mut p = serde_json::json!({
        "clearcolor": color(sc.clear), "ambientcolor": color(sc.ambient), "skylightcolor": color(sc.skylight),
        "nearz": num(sc.nearz), "farz": num(sc.farz),
        "camerashake": sc.camera_shake.is_some(), "cameraparallax": sc.parallax.is_some(),
    });
    if sc.ortho {
        p["perspectiveoverridefov"] = num(sc.persp_fov).into();
    }
    if let Some([speed, amplitude, roughness]) = sc.camera_shake {
        p["camerashakespeed"] = num(speed).into();
        p["camerashakeamplitude"] = num(amplitude).into();
        p["camerashakeroughness"] = num(roughness).into();
    }
    if let Some([amount, delay, mouse]) = sc.parallax {
        p["cameraparallaxamount"] = num(amount).into();
        p["cameraparallaxdelay"] = num(delay).into();
        p["cameraparallaxmouseinfluence"] = num(mouse).into();
    }
    // no bloom here can also mean Post-processing is off, so `bloom` is left undefined rather than false
    match sc.bloom {
        Some(scene::Bloom::Standard { strength, threshold, tint }) => {
            p["bloom"] = true.into();
            p["bloomstrength"] = num(strength).into();
            p["bloomthreshold"] = num(threshold).into();
            p["bloomtint"] = serde_json::json!(color(tint));
        }
        Some(scene::Bloom::Hdr(h)) => {
            p["bloom"] = true.into();
            p["bloomhdrstrength"] = num(h.strength).into();
            p["bloomhdrthreshold"] = num(h.threshold).into();
            p["bloomhdrfeather"] = num(h.feather).into();
            p["bloomhdrscatter"] = num(h.scatter).into();
            p["bloomhdriterations"] = h.iterations.into();
            p["bloomtint"] = serde_json::json!(color(h.tint));
        }
        None => {}
    }
    p
}

fn prop_str<'a>(obj: &Object<'a>, k: &str) -> Option<String> {
    obj.get::<_, Value>(k).ok()?.into_string().and_then(|s| s.to_string().ok())
}

fn prop_f32<'a>(obj: &Object<'a>, k: &str, def: f32) -> f32 {
    obj.get::<_, f64>(k).map(|v| if v.is_finite() { v as f32 } else { def }).unwrap_or(def)
}

fn prop_vec3<'a>(obj: &Object<'a>, k: &str, def: [f32; 3]) -> [f32; 3] {
    let Ok(v) = obj.get::<_, Object>(k) else { return def };
    [prop_f32(&v, "x", def[0]), prop_f32(&v, "y", def[1]), prop_f32(&v, "z", def[2])]
}

/// A script's vertex buffer as whole triangles, or None when its size is wrong. A triangle with a value that is not
/// finite collapses to a point, so it draws nothing.
fn model_triangles(raw: &[u8]) -> Option<Vec<f32>> {
    const FLOAT: usize = size_of::<f32>();
    const TRIANGLE: usize = 3 * MODEL_VERTEX_FLOATS;
    let vertex = MODEL_VERTEX_FLOATS * FLOAT;
    if raw.is_empty() || !raw.len().is_multiple_of(vertex) || raw.len() > MAX_MODEL_VERTS * vertex {
        return None;
    }
    let floats = raw.len() / FLOAT / TRIANGLE * TRIANGLE;
    let mut verts: Vec<f32> = raw.as_chunks::<FLOAT>().0[..floats].iter().map(|b| f32::from_ne_bytes(*b)).collect();
    for t in verts.as_chunks_mut::<TRIANGLE>().0 {
        if !t.iter().all(|v| v.is_finite()) {
            t.fill(0.0);
        }
    }
    Some(verts)
}

/// Scripts may only name a material file of the wallpaper or of Wallpaper Engine.
fn is_material_path(p: &str) -> bool {
    p.len() <= 260
        && p.starts_with("materials/")
        && p.ends_with(".json")
        && !p.contains("..")
        && !p.contains(['\\', '\0'])
        && !p.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Scripts may only name a system font alias (`systemfont_*`) or a safe asset font path.
fn is_font_path(p: &str) -> bool {
    if p.is_empty() {
        return true;
    }
    if p.len() > 260
        || p.starts_with('/')
        || p.contains("..")
        || p.contains(['\\', '\0'])
        || p.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return false;
    }
    if let Some(rest) = p.strip_prefix("systemfont_") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    }
    let low = p.to_ascii_lowercase();
    [".ttf", ".otf", ".ttc", ".woff", ".woff2", ".fon", ".fnt"].iter().any(|ext| low.ends_with(ext))
}

/// Extended `ISceneProperties` initialized from `scene.json`'s `general` object with WE defaults.
fn extended_scene_properties(scene_doc: &serde_json::Value) -> serde_json::Value {
    let g = scene_doc.get("general").unwrap_or(&serde_json::Value::Null);
    let num = |n: f32| if n.is_finite() { n } else { 0.0 };
    let f3 = |k: &str, d: [f32; 3]| scene::vec(g.get(k), d).map(num);
    let f1 = |k: &str, d: f32| num(scene::f(g.get(k), d));
    serde_json::json!({
        "clearenabled": scene::b(g.get("clearenabled"), true),
        "fogdistance": scene::b(g.get("fogdistance"), false),
        "fogdistancecolor": f3("fogdistancecolor", [0.5, 0.5, 0.5]),
        "fogdistancestart": f1("fogdistancestart", 0.0),
        "fogdistanceend": f1("fogdistanceend", 100.0),
        "fogdistancestartdensity": f1("fogdistancestartdensity", 0.0),
        "fogdistanceenddensity": f1("fogdistanceenddensity", 1.0),
        "fogheight": scene::b(g.get("fogheight"), false),
        "fogheightcolor": f3("fogheightcolor", [0.5, 0.5, 0.5]),
        "fogheightstart": f1("fogheightstart", 0.0),
        "fogheightend": f1("fogheightend", 100.0),
        "fogheightstartdensity": f1("fogheightstartdensity", 0.0),
        "fogheightenddensity": f1("fogheightenddensity", 1.0),
        "transparentsorting": scene::b(g.get("transparentsorting"), false),
        "gravitydirection": f3("gravitydirection", [0.0, -1.0, 0.0]),
        "gravitystrength": f1("gravitystrength", 1.0),
        "windenabled": scene::b(g.get("windenabled"), false),
        "winddirection": f3("winddirection", [0.707, 0.707, 0.0]),
        "windstrength": f1("windstrength", 1.0),
    })
}

/// Render-state properties for an `IMaterial` object, initialized from raw pass JSON when available or `scene::Material`.
fn material_state_json(mat: &scene::Material, assets: Option<&Assets>, subdir: Option<&str>, path: Option<&str>) -> serde_json::Value {
    let raw_pass = assets
        .and_then(|a| a.json_in(subdir, path?))
        .and_then(|j| j.get("passes")?.get(0).cloned());
    let raw_str = |k: &str| raw_pass.as_ref().and_then(|p| p.get(k)).and_then(serde_json::Value::as_str);
    let blending = raw_str("blending").unwrap_or(match mat.blend {
        scene::Blend::Opaque => "normal",
        scene::Blend::Translucent => "translucent",
        scene::Blend::Additive => "additive",
    });
    let colorwrite = raw_str("colorwrite").unwrap_or("enabled");
    let depthtest = raw_str("depthtest").unwrap_or(if mat.depth_test { "enabled" } else { "disabled" });
    let depthwrite = raw_str("depthwrite").unwrap_or(if mat.depth_write { "enabled" } else { "disabled" });
    let cullmode = raw_str("cullmode").unwrap_or(if mat.cull { "normal" } else { "nocull" });
    serde_json::json!({
        "blending": blending,
        "colorwrite": colorwrite,
        "depthtest": depthtest,
        "depthwrite": depthwrite,
        "cullmode": cullmode,
    })
}

/// Look up the `scene::Material` and optional raw `(effect_dir, material_path)` for a script bound to `ScriptTarget::FxConst`.
fn material_for_fx<'a>(sc: &'a Scene, assets: &Assets, obj_id: i64, fx_idx: usize, pass_idx: usize) -> Option<(&'a scene::Material, Option<&'a str>, Option<String>)> {
    let find_in = |mat: &'a scene::Material, effects: &'a [scene::EffectSpec]| -> Option<(&'a scene::Material, Option<&'a str>, Option<String>)> {
        if fx_idx == scene::MATERIAL_PASS {
            return Some((mat, None, None));
        }
        let fx = effects.get(fx_idx)?;
        let pass = fx.passes.get(pass_idx)?;
        let subdir = (!fx.effect_dir.is_empty()).then_some(fx.effect_dir.as_str());
        let path = material_paths(assets, fx).into_iter().nth(pass_idx).flatten();
        Some((&pass.material, subdir, path))
    };
    for l in &sc.layers {
        match l {
            Layer::Image(img) if img.id == obj_id => return find_in(&img.material, &img.effects),
            Layer::Text(t) if t.id == obj_id => return find_in(&t.material, &t.effects),
            _ => {}
        }
    }
    None
}

fn give_props(out: &mut String, id: i64, kind: &str, vals: serde_json::Value) {
    let _ = write!(out, "__giveProps({id}, '{kind}', {vals});");
}

/// Gives the layers the properties of their kind (`__layerProps`), extras (`ILayerBase`), and animation layers,
/// using the scene's resolved `scene.json`.
fn layer_props(sc: &Scene, scene_doc: &serde_json::Value) -> String {
    use serde_json::json;
    let reads = |name: &str| sc.scripts.iter().any(|b| b.source.contains(name));
    let num = |v: f32| if v.is_finite() { v } else { 0.0 };
    let aligns = reads("alignment"); // a scene can have thousands of images
    let objects = scene_doc.get("objects").and_then(serde_json::Value::as_array);
    let mut obj_by_id: HashMap<i64, &serde_json::Value> = HashMap::new();
    for o in objects.into_iter().flatten() {
        if let Some(id) = o.get("id").and_then(serde_json::Value::as_i64) {
            obj_by_id.entry(id).or_insert(o);
        }
    }
    let mut out = String::new();
    for l in &sc.layers {
        match l {
            Layer::Text(t) => {
                let s = &t.spec;
                let o = obj_by_id.get(&t.id).copied();
                let of = |k: &str, d: f32| num(scene::f(o.and_then(|v| v.get(k)), d));
                let ob = |k: &str, d: bool| scene::b(o.and_then(|v| v.get(k)), d);
                let ov2 = |k: &str, d: [f32; 2]| scene::vec(o.and_then(|v| v.get(k)), d).map(num);
                let ov3 = |k: &str, d: [f32; 3]| scene::vec(o.and_then(|v| v.get(k)), d).map(num);
                let depthtest = o.and_then(|v| v.get("depthtest")).map(scene::val).and_then(serde_json::Value::as_str).unwrap_or("disabled");
                let raw_max_rows = of("maxrows", 1.0).trunc();
                give_props(&mut out, t.id, "text", json!({
                    "pointsize": num(s.point_size), "padding": s.padding.map(num),
                    "horizontalalign": match s.halign { HAlign::Left => "left", HAlign::Center => "center", HAlign::Right => "right" },
                    "verticalalign": match s.valign { VAlign::Top => "top", VAlign::Center => "center", VAlign::Bottom => "bottom" },
                    "anchor": t.anchor, "limitwidth": s.limit_width, "maxwidth": num(s.max_width), "limitrows": s.max_rows.is_some(),
                    "maxrows": s.max_rows.map_or(raw_max_rows, |n| n as f32),
                    "limituseellipsis": s.ellipsis, "blockalign": s.block_align, "opaquebackground": s.opaque_bg, "backgroundcolor": s.bg_color.map(num),
                    "depthtest": depthtest, "font": s.font_path, "backgroundbrightness": of("backgroundbrightness", 1.0),
                    "spacing": ov2("spacing", [0.0; 2]), "msdf": ob("msdf", false),
                    "outline": ob("outline", false), "blur": ob("blur", false), "dropshadow": ob("dropshadow", false),
                    "outlinethickness": of("outlinethickness", 1.0), "outlinecolor": ov3("outlinecolor", [0.0; 3]),
                    "blursize": of("blursize", 0.0), "dropshadowsize": of("dropshadowsize", 0.0),
                    "dropshadowopacity": of("dropshadowopacity", 1.0), "dropshadowcolor": ov3("dropshadowcolor", [0.0; 3]),
                    "dropshadowoffset": ov2("dropshadowoffset", [0.0; 2]),
                }));
            }
            Layer::Image(i) if aligns && i.model.is_none() => give_props(&mut out, i.id, "image", json!({ "alignment": i.alignment })),
            _ => {}
        }
    }
    for s in &sc.sounds {
        let o = obj_by_id.get(&s.id).copied();
        give_props(&mut out, s.id, "sound", json!({
            "playbackmode": s.mode,
            "mintime": num(s.mintime),
            "maxtime": num(s.maxtime),
            "attenuation": num(scene::f(o.and_then(|v| v.get("attenuation")), 0.0)),
            "mindistance": num(scene::f(o.and_then(|v| v.get("mindistance")), 0.0)),
        }));
    }
    // Initialize ILightLayer, ISpriteLayer, ILayerBase extras, and IAnimationLayer from scene.json objects.
    let mut seen_ids = HashSet::new();
    for o in objects.into_iter().flatten() {
        let id = o.get("id").and_then(serde_json::Value::as_i64).unwrap_or(-1);
        if !seen_ids.insert(id) {
            continue;
        }
        if let Some(ltype) = o.get("light").map(scene::val).and_then(serde_json::Value::as_str) {
            let lf = |k: &str, d: f32| num(scene::f(o.get(k), d));
            let volume = scene::Volume::DEFAULT;
            give_props(&mut out, id, "light", json!({
                "light": ltype,
                "intensity": lf("intensity", 1.0),
                "radius": lf("radius", 1.0),
                "exponent": lf("exponent", 2.0),
                "innercone": lf("innercone", 20.0),
                "outercone": lf("outercone", 30.0),
                "density": lf("density", volume.density),
                "volumetricsscattering": lf("volumetricsscattering", volume.scattering),
                "volumetricsexponent": lf("volumetricsexponent", volume.exponent),
                "distance": lf("distance", volume.distance),
                "cascadedistance0": lf("cascadedistance0", 3.0),
                "cascadedistance1": lf("cascadedistance1", 10.0),
                "cascadedistance2": lf("cascadedistance2", 100.0),
                "lightsourcesize": lf("lightsourcesize", 0.0),
                "controlpoint": scene::vec(o.get("controlpoint"), [0.0; 3]).map(num),
                "castvolumetrics": scene::b(o.get("castvolumetrics"), false),
            }));
        } else if o.get("sprite").is_some() {
            let sf = |k: &str, d: f32| num(scene::f(o.get(k), d));
            give_props(&mut out, id, "sprite", json!({
                "size": sf("size", 100.0),
                "pivot": scene::vec(o.get("pivot"), [0.5, 0.5]).map(num),
                "brightness": sf("brightness", 1.0),
                "orientation": sf("orientation", 0.0).trunc(),
                "axis": scene::vec(o.get("axis"), [0.0, 1.0, 0.0]).map(num),
                "rotation": sf("rotation", 0.0),
                "occlusiontestscale": sf("occlusiontestscale", 1.0),
            }));
        }
        // ILayerBase extras (only emit when any field is present on the object)
        let has_extras = ["pathfollow", "pathprogress", "pathalign", "sortorder", "disablepropagation", "attachments"]
            .iter()
            .any(|k| o.get(*k).is_some());
        if has_extras {
            let mut ex = serde_json::Map::new();
            if o.get("pathfollow").is_some() {
                ex.insert("pathfollow".into(), scene::b(o.get("pathfollow"), false).into());
            }
            if o.get("pathprogress").is_some() {
                ex.insert("pathprogress".into(), num(scene::f(o.get("pathprogress"), 0.0)).into());
            }
            if o.get("pathalign").is_some() {
                ex.insert("pathalign".into(), scene::b(o.get("pathalign"), false).into());
            }
            if o.get("sortorder").is_some() {
                ex.insert("sortorder".into(), num(scene::f(o.get("sortorder"), 0.0)).into());
            }
            if o.get("disablepropagation").is_some() {
                ex.insert("disablepropagation".into(), scene::b(o.get("disablepropagation"), false).into());
            }
            if let Some(atts) = o.get("attachments").and_then(serde_json::Value::as_array) {
                let parsed: Vec<serde_json::Value> = atts
                    .iter()
                    .take(128)
                    .filter_map(|a| {
                        let name = a.get("name").and_then(serde_json::Value::as_str)?;
                        let origin = scene::vec(a.get("origin"), [0.0; 3]).map(num);
                        let angles = scene::vec(a.get("angles"), [0.0; 3]).map(|r| num(r.to_degrees()));
                        Some(json!({ "name": name, "origin": origin, "angles": angles }))
                    })
                    .collect();
                ex.insert("attachments".into(), serde_json::Value::Array(parsed));
            }
            let _ = write!(out, "__setupLayerExtras({id}, {});", serde_json::Value::Object(ex));
        }
        if let Some(als) = o.get("animationlayers").and_then(serde_json::Value::as_array) {
            let parsed: Vec<serde_json::Value> = als
                .iter()
                .take(64)
                .map(|al| {
                    let fps = num(scene::f(al.get("fps"), 30.0)).max(1.0);
                    let fc = num(scene::f(al.get("frameCount").or_else(|| al.get("length")), 0.0)).max(0.0);
                    let dur = num(scene::f(al.get("duration"), if fc > 0.0 { fc / fps } else { 0.0 })).max(0.0);
                    let mut entry = json!({
                        "name": al.get("name").and_then(serde_json::Value::as_str).unwrap_or(""),
                        "fps": fps,
                        "frameCount": fc,
                        "duration": dur,
                        "rate": num(scene::f(al.get("rate"), 1.0)),
                        "blend": num(scene::f(al.get("blend"), 1.0)),
                        "visible": scene::b(al.get("visible"), true),
                        "additive": scene::b(al.get("additive"), false),
                        "blendin": scene::b(al.get("blendin"), false),
                        "blendout": scene::b(al.get("blendout"), false),
                        "blendtime": num(scene::f(al.get("blendtime"), 0.0)).max(0.0),
                    });
                    if let Some(sm) = al.get("statemachine").and_then(serde_json::Value::as_str) {
                        entry["statemachine"] = sm.into();
                    }
                    if let Some(t) = al.get("targets").and_then(serde_json::Value::as_array) {
                        entry["targets"] = serde_json::Value::Array(t.clone());
                    }
                    if let Some(s) = al.get("state").and_then(serde_json::Value::as_str) {
                        entry["state"] = s.into();
                    }
                    if let Some(bp) = al.get("blendparameters").and_then(serde_json::Value::as_object) {
                        entry["blendparameters"] = serde_json::Value::Object(bp.clone());
                    }
                    entry
                })
                .collect();
            let _ = write!(out, "__setupAnimLayers({id}, {});", serde_json::Value::Array(parsed));
        }
    }
    out
}

/// Moves the layer properties scripts changed, as `__takeProps` gives them, into `out`. A script can reach the values behind the
/// properties, so nothing about them is certain.
fn take_layer_props(json: &str, out: &mut ScriptPatch) {
    use serde_json::Value;
    const TEXT_CORE_KEYS: &[&str] = &[
        "pointsize", "padding", "horizontalalign", "verticalalign", "anchor",
        "limitwidth", "maxwidth", "limitrows", "maxrows", "limituseellipsis",
        "blockalign", "opaquebackground", "backgroundcolor",
    ];
    const TEXT_STYLE_KEYS: &[&str] = &[
        "depthtest", "font", "backgroundbrightness", "spacing", "msdf",
        "outline", "blur", "dropshadow", "outlinethickness", "outlinecolor",
        "blursize", "dropshadowsize", "dropshadowopacity", "dropshadowcolor", "dropshadowoffset",
    ];
    const SOUND_CORE_KEYS: &[&str] = &["playbackmode", "mintime", "maxtime"];
    const SOUND_SPATIAL_KEYS: &[&str] = &["attenuation", "mindistance"];
    for (id, kind, v, dirty) in serde_json::from_str::<Vec<(i64, String, Value, Vec<String>)>>(json).unwrap_or_default().into_iter().take(MAX_LAYER_PROPS) {
        let bounded = |n: Option<&Value>, lo: f32, hi: f32| n.and_then(Value::as_f64).map_or(lo, |n| if n.is_finite() { (n as f32).clamp(lo, hi) } else { lo });
        let num = |k: &str, lo: f32, hi: f32| bounded(v.get(k), lo, hi);
        let on = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
        let name = |k: &str, def: &str| v.get(k).and_then(Value::as_str).unwrap_or(def).to_string();
        let part = |k: &str, i: usize, lo: f32, hi: f32| bounded(v.get(k).and_then(|a| a.get(i)), lo, hi);
        let any_dirty = |keys: &[&str]| dirty.iter().any(|k| keys.contains(&k.as_str()));
        match kind.as_str() {
            "text" => {
                if any_dirty(TEXT_CORE_KEYS) {
                    out.texts.push(TextPatch {
                        id,
                        anchor: name("anchor", "none"),
                        // `text::rasterize` draws no text larger than 512 pixels and no picture over 4096
                        spec: TextSpec {
                            font_path: String::new(),
                            point_size: num("pointsize", 0.0, 512.0),
                            halign: match name("horizontalalign", "").as_str() { "left" => HAlign::Left, "right" => HAlign::Right, _ => HAlign::Center },
                            valign: match name("verticalalign", "").as_str() { "top" => VAlign::Top, "bottom" => VAlign::Bottom, _ => VAlign::Center },
                            padding: [0, 1].map(|i| part("padding", i, 0.0, 4096.0)),
                            limit_width: on("limitwidth"),
                            max_width: num("maxwidth", 0.0, 65536.0),
                            max_rows: on("limitrows").then(|| num("maxrows", 1.0, 65536.0) as usize),
                            ellipsis: on("limituseellipsis"),
                            opaque_bg: on("opaquebackground"),
                            bg_color: [0, 1, 2].map(|i| part("backgroundcolor", i, 0.0, 1.0)),
                            block_align: on("blockalign"),
                        },
                    });
                }
                if any_dirty(TEXT_STYLE_KEYS) {
                    let raw_font = name("font", "");
                    let font = if is_font_path(&raw_font) { raw_font } else { String::new() };
                    out.text_styles.push(TextStylePatch {
                        id,
                        depthtest: name("depthtest", "disabled") == "enabled",
                        font,
                        backgroundbrightness: num("backgroundbrightness", 0.0, 100.0),
                        spacing: [0, 1].map(|i| part("spacing", i, -4096.0, 4096.0)),
                        msdf: on("msdf"),
                        outline: on("outline"),
                        blur: on("blur"),
                        dropshadow: on("dropshadow"),
                        outlinethickness: num("outlinethickness", 0.0, 256.0),
                        outlinecolor: [0, 1, 2].map(|i| part("outlinecolor", i, 0.0, 1.0)),
                        blursize: num("blursize", 0.0, 256.0),
                        dropshadowsize: num("dropshadowsize", 0.0, 256.0),
                        dropshadowopacity: num("dropshadowopacity", 0.0, 1.0),
                        dropshadowcolor: [0, 1, 2].map(|i| part("dropshadowcolor", i, 0.0, 1.0)),
                        dropshadowoffset: [0, 1].map(|i| part("dropshadowoffset", i, -4096.0, 4096.0)),
                    });
                }
            }
            "sound" => {
                if any_dirty(SOUND_CORE_KEYS) {
                    out.sound_props.push(SoundPatch {
                        id,
                        mode: name("playbackmode", "loop"),
                        mintime: num("mintime", 0.0, 86400.0),
                        maxtime: num("maxtime", 0.0, 86400.0),
                    });
                }
                if any_dirty(SOUND_SPATIAL_KEYS) {
                    out.sound_spatial.push((id, num("attenuation", 0.0, 1e6), num("mindistance", 0.0, 1e6)));
                }
            }
            "sprite" => out.sprites.push(SpritePatch {
                id,
                size: num("size", 0.0, 1e6),
                pivot: [0, 1].map(|i| part("pivot", i, -100.0, 100.0)),
                brightness: num("brightness", 0.0, 1e4),
                orientation: num("orientation", 0.0, 2.0) as i32,
                axis: [0, 1, 2].map(|i| part("axis", i, -1e6, 1e6)),
                rotation: num("rotation", -1e6, 1e6),
                occlusiontestscale: num("occlusiontestscale", 0.0, 1e4),
            }),
            _ => {
                let raw = name("alignment", "center");
                let align = match raw.as_str() {
                    "center" | "top" | "topright" | "right" | "bottomright" | "bottom" | "bottomleft" | "left" | "topleft" => raw,
                    _ => "center".to_string(),
                };
                out.alignments.push((id, align));
            }
        }
    }
}

/// Moves mutated `ISceneProperties` (`__takeSceneProps`) into `out`.
fn take_scene_props(json: &str, out: &mut ScriptPatch) {
    use serde_json::Value;
    let Ok(v) = serde_json::from_str::<Value>(json) else { return };
    let f1 = |x: Option<&Value>, d: f32| x.and_then(Value::as_f64).map(|n| n as f32).filter(|n| n.is_finite()).unwrap_or(d);
    let v3 = |x: Option<&Value>, d: [f32; 3]| [0, 1, 2].map(|i| f1(x.and_then(|a| a.get(i)), d[i]));
    if let Some(b) = v.get("clearenabled").and_then(Value::as_bool) {
        out.scene_clear_enabled = Some(b);
    }
    if let Some(b) = v.get("transparentsorting").and_then(Value::as_bool) {
        out.scene_transparent_sorting = Some(b);
    }
    if let Some(arr) = v.get("wind").and_then(Value::as_array) {
        let enabled = arr.first().and_then(Value::as_bool).unwrap_or(false);
        let dir = v3(arr.get(1), [0.707, 0.707, 0.0]);
        let strength = f1(arr.get(2), 1.0).clamp(0.0, 1e6);
        out.scene_wind = Some((enabled, dir, strength));
    }
    if let Some(arr) = v.get("gravity").and_then(Value::as_array) {
        let dir = v3(arr.first(), [0.0, -1.0, 0.0]);
        let strength = f1(arr.get(1), 1.0).clamp(0.0, 1e6);
        out.scene_gravity = Some((dir, strength));
    }
    if let Some(arr) = v.get("fog").and_then(Value::as_array) {
        out.scene_fog = Some(SceneFogPatch {
            distance_enabled: arr.first().and_then(Value::as_bool).unwrap_or(false),
            distance_color: v3(arr.get(1), [0.5; 3]).map(|c| c.clamp(0.0, 100.0)),
            distance_start: f1(arr.get(2), 0.0).clamp(-1e7, 1e7),
            distance_end: f1(arr.get(3), 100.0).clamp(-1e7, 1e7),
            distance_start_density: f1(arr.get(4), 0.0).clamp(0.0, 100.0),
            distance_end_density: f1(arr.get(5), 1.0).clamp(0.0, 100.0),
            height_enabled: arr.get(6).and_then(Value::as_bool).unwrap_or(false),
            height_color: v3(arr.get(7), [0.5; 3]).map(|c| c.clamp(0.0, 100.0)),
            height_start: f1(arr.get(8), 0.0).clamp(-1e7, 1e7),
            height_end: f1(arr.get(9), 100.0).clamp(-1e7, 1e7),
            height_start_density: f1(arr.get(10), 0.0).clamp(0.0, 100.0),
            height_end_density: f1(arr.get(11), 1.0).clamp(0.0, 100.0),
        });
    }
}

/// Moves mutated `ILightLayer` states (`__takeLights`) into `out`.
fn take_lights(json: &str, out: &mut ScriptPatch) {
    use serde_json::Value;
    let Ok(arr) = serde_json::from_str::<Vec<Value>>(json) else { return };
    for v in arr.into_iter().take(MAX_LIGHTS) {
        let Some(id) = v.get("id").and_then(Value::as_i64) else { continue };
        let f1 = |k: &str, lo: f32, hi: f32, d: f32| {
            v.get(k).and_then(Value::as_f64).map(|n| n as f32).filter(|n| n.is_finite()).unwrap_or(d).clamp(lo, hi)
        };
        let v3 = |k: &str, d: [f32; 3]| {
            [0, 1, 2].map(|i| v.get(k).and_then(|a| a.get(i)).and_then(Value::as_f64).map(|n| n as f32).filter(|n| n.is_finite()).unwrap_or(d[i]))
        };
        let mut cascades = v3("cascades", [3.0, 10.0, 100.0]).map(|c| c.clamp(1e-3, 1e7));
        cascades[1] = cascades[1].max(cascades[0]);
        cascades[2] = cascades[2].max(cascades[1]);
        let innercone = f1("innercone", 0.0, 180.0, 20.0);
        let outercone = f1("outercone", 0.0, 180.0, 30.0).max(innercone);
        let light = match v.get("light").and_then(Value::as_str).unwrap_or("lpoint") {
            "lspot" => "lspot",
            "ltube" => "ltube",
            "ldirectional" => "ldirectional",
            _ => "lpoint",
        }
        .to_string();
        let volume = scene::Volume::DEFAULT;
        out.lights.push(LightPatch {
            id,
            light,
            visible: v.get("visible").and_then(Value::as_bool).unwrap_or(true),
            color: v3("color", [1.0; 3]).map(|c| c.clamp(0.0, 1e4)),
            origin: v3("origin", [0.0; 3]).map(|c| c.clamp(-1e7, 1e7)),
            angles: v3("angles", [0.0; 3]).map(f32::to_radians),
            intensity: f1("intensity", 0.0, 1e6, 1.0),
            radius: f1("radius", 0.0, 1e7, 1.0),
            exponent: f1("exponent", 0.0, 1e4, 2.0),
            innercone,
            outercone,
            lightsourcesize: f1("lightsourcesize", 0.0, 1e6, 0.0),
            controlpoint: v3("controlpoint", [0.0; 3]).map(|c| c.clamp(-1e7, 1e7)),
            cascades,
            density: f1("density", 0.0, 1e4, volume.density),
            volumetricsscattering: f1("volumetricsscattering", 0.0, 1e4, volume.scattering),
            volumetricsexponent: f1("volumetricsexponent", 0.0, 1e4, volume.exponent),
            distance: f1("distance", 0.0, 1e7, volume.distance),
            castvolumetrics: v.get("castvolumetrics").and_then(Value::as_bool).unwrap_or(false),
        });
    }
}

/// Moves mutated `IMaterial` render states (`__takeMatStates`) into `out`.
fn take_mat_states(json: &str, out: &mut ScriptPatch) {
    const BLENDS: &[&str] = &[
        "normal", "translucent", "additive", "alphatocoverage", "screen", "multiply",
        "subtractive", "exclusion", "lighten", "darken", "modulate2x", "negativetint",
        "inversemultiply", "modulatedadditive",
    ];
    for (obj_id, fx_idx, pass_idx, blending, colorwrite, depthtest, depthwrite, cullmode) in
        serde_json::from_str::<Vec<(i64, i64, usize, String, String, String, String, String)>>(json).unwrap_or_default().into_iter().take(MAX_MAT_STATES)
    {
        let blending = if BLENDS.contains(&blending.as_str()) { blending } else { "normal".to_string() };
        let cullmode = if cullmode == "nocull" { "nocull" } else { "normal" }.to_string();
        out.material_states.push(MaterialStatePatch {
            obj_id,
            fx_idx: fx_idx as usize,
            pass_idx,
            blending,
            colorwrite: colorwrite == "enabled",
            depthtest: depthtest == "enabled",
            depthwrite: depthwrite == "enabled",
            cullmode,
        });
    }
}

/// Moves the geometry scripts made or changed since the last tick into `out`; layers only on the first tick.
fn take_models(ctx: &Ctx, loading: bool, out: &mut ScriptPatch) -> rquickjs::Result<()> {
    let mut seen_models = std::collections::HashSet::new();
    for m in ctx.eval::<Array, _>("__takeModels()")?.iter::<Array>().flatten().take(2 * MAX_MODELS) {
        let (Ok(id), Ok(material), Ok(buf)) = (m.get::<i64>(0), m.get::<Option<String>>(1), m.get::<TypedArray<f32>>(2)) else { continue };
        // Safety: the bytes are copied before any more JavaScript runs.
        let Some(verts) = unsafe { buf.as_bytes() }.and_then(model_triangles) else { continue };
        match material {
            None => out.model_verts.push((id, verts)),
            Some(material) if loading && is_material_path(&material) && out.models.len() < MAX_MODELS && seen_models.insert(id) => out.models.push(ModelData { id, material, verts }),
            Some(_) => {}
        }
    }
    out.freed_models = ctx.eval("__freedModels.splice(0)").unwrap_or_default();
    if loading {
        for l in ctx.eval::<Array, _>("__takeModelLayers()")?.iter::<Array>().flatten().take(MAX_MODEL_LAYERS) {
            if let (Ok(id), Ok(model), Ok(index)) = (l.get(0), l.get(2), l.get(3)) {
                out.model_layers.push(ModelLayer { id, name: l.get(1).unwrap_or_default(), model, index });
            }
        }
    }
    Ok(())
}

/// The values a script can read on an effect pass, a model's own material or a particle instance, as a JS object.
fn fx_values(sc: &Scene, obj_id: i64, fx_idx: usize, pass_idx: usize) -> String {
    let mut vals: Vec<(&str, &serde_json::Value)> = vec![];
    let mut defaults = String::new();
    for l in &sc.layers {
        match l {
            Layer::Particles(p) if p.id == obj_id && fx_idx == scene::INSTANCE_PASS => {
                defaults.push_str("alpha: 1, size: 1, count: 1, speed: 1, lifetime: 1, rate: 1, brightness: 1, colorn: new Vec3(1, 1, 1),");
                let mut cps = [[0.0f32; 3]; 8];
                for c in p.system.get("controlpoint").and_then(serde_json::Value::as_array).into_iter().flatten() {
                    let cid = scene::f(c.get("id"), -1.0) as i32;
                    if (0..8).contains(&cid) {
                        let off = scene::vec(c.get("offset"), [0.0; 3]);
                        let flags = scene::f(c.get("flags"), 0.0) as u32;
                        cps[cid as usize] = if flags & 1 != 0 { [0.0; 3] } else { off.map(|v| if v.is_finite() { v } else { 0.0 }) };
                    }
                }
                for (ci, [x, y, z]) in cps.iter().enumerate() {
                    let _ = write!(defaults, "controlpoint{ci}: new Vec3({x}, {y}, {z}), controlpointangle{ci}: new Vec3(0, 0, 0),");
                }
                vals.extend(p.over.as_object().into_iter().flatten().filter(|(k, _)| *k != "id").map(|(k, v)| (k.as_str(), scene::val(v))));
            }
            Layer::Image(Image { id, effects, material, .. }) if *id == obj_id => {
                let pass = effects.get(fx_idx).and_then(|e| e.passes.get(pass_idx));
                let mats = if fx_idx == scene::MATERIAL_PASS { Some(material) } else { pass.map(|p| &p.material) };
                let consts = pass.into_iter().flat_map(|p| &p.constants).chain(mats.into_iter().flat_map(|m| &m.constants));
                vals.extend(consts.map(|(k, v)| (k.as_str(), v)));
            }
            Layer::Text(t) if t.id == obj_id => {
                let pass = t.effects.get(fx_idx).and_then(|e| e.passes.get(pass_idx));
                vals.extend(pass.into_iter().flat_map(|p| p.constants.iter().chain(&p.material.constants)).map(|(k, v)| (k.as_str(), v)));
            }
            _ => {}
        }
    }
    let mut out = format!("{{{defaults}");
    for (i, &(k, v)) in vals.iter().enumerate() {
        // the scene's value comes before the material file's
        if vals[..i].iter().any(|(n, _)| n.eq_ignore_ascii_case(k)) {
            continue;
        }
        let _ = match v.as_f64() {
            Some(n) if n.is_finite() => write!(out, "{}: {n},", serde_json::Value::from(k)),
            Some(_) => write!(out, "{}: 0,", serde_json::Value::from(k)),
            None => {
                let [x, y, z] = scene::vec(Some(v), [0.0; 3]).map(|c| if c.is_finite() { c } else { 0.0 });
                write!(out, "{}: new Vec3({x}, {y}, {z}),", serde_json::Value::from(k))
            }
        };
    }
    out.push('}');
    out
}

/// The material file of each pass `scene::load` kept of an effect, None for a copy pass. Empty when the file does not match the passes.
fn material_paths(assets: &Assets, fx: &scene::EffectSpec) -> Vec<Option<String>> {
    let j = assets.json_in(Some(&fx.effect_dir), &format!("{}/effect.json", fx.effect_dir));
    let str_of = |p: &serde_json::Value, k: &str| p.get(k).and_then(serde_json::Value::as_str).map(str::to_string);
    let passes = j.as_ref().and_then(|j| j.get("passes")).and_then(serde_json::Value::as_array);
    let paths: Vec<_> = passes.into_iter().flatten().map(|p| str_of(p, "material")).zip(passes.into_iter().flatten()).filter(|(m, p)| m.is_some() || str_of(p, "command").as_deref() == Some("copy")).map(|(m, _)| m).collect();
    if paths.len() == fx.passes.len() { paths } else { vec![] }
}

impl ScriptRuntime {
    pub fn new(sc: &Scene, assets: &Assets) -> Result<Self, String> {
        let rt = Runtime::new().map_err(|e| format!("quickjs runtime: {e}"))?;
        let ctx = Context::full(&rt).map_err(|e| format!("quickjs context: {e}"))?;

        let base_js = assets
            .read("scripts/jsclasses/baseclasses.js")
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_else(|| FALLBACK_BASECLASSES.to_string());
        let mod_math = load_module_js(assets, "scripts/jsmodules/wemath.js", FALLBACK_WEMATH, "WEMath");
        let mod_color = load_module_js(assets, "scripts/jsmodules/wecolor.js", FALLBACK_WECOLOR, "WEColor");
        let mod_vec = load_module_js(assets, "scripts/jsmodules/wevector.js", FALLBACK_WEVECTOR, "WEVector");

        let mut has_audio = false;
        let mut cursor_ids = HashSet::new();
        let mut uses_media = false;
        ctx.with(|ctx| -> Result<(), String> {
            let eval_str = |code: &str, tag: &str| -> Result<(), String> {
                ctx.eval::<Value, _>(code).map(|_| ()).map_err(|e| format!("{tag}: {e}"))
            };
            eval_str(&base_js, "baseclasses.js")?;
            eval_str(PRELUDE_JS, "prelude")?;
            eval_str(
                &format!(
                    "globalThis.__limits = Object.freeze({{ models: {MAX_MODELS}, layers: {MAX_MODEL_LAYERS}, floats: {}, tweens: {MAX_TWEENS}, listeners: {MAX_TWEEN_LISTENERS}, fx: {MAX_SCRIPT_FX}, duplicates: {MAX_DUPLICATED_LAYERS}, particleEmit: {MAX_PARTICLE_EMIT}, matFnCalls: {MAX_MAT_FN_CALLS} }});",
                    MAX_MODEL_VERTS * MODEL_VERTEX_FLOATS
                ),
                "limits",
            )?;
            eval_str(&mod_math, "WEMath")?;
            eval_str(&mod_color, "WEColor")?;
            eval_str(&mod_vec, "WEVector")?;
            let mut scene_doc = assets.json(&assets.scene_file).unwrap_or_default();
            scene::apply_user_props(&mut scene_doc, &sc.user_props);
            let uprops_json = serde_json::to_string(&sc.user_props).unwrap_or_else(|_| "{}".into());
            let fx_layers = || {
                sc.layers.iter().filter_map(|l| match l {
                    Layer::Image(i) => Some((i.id, &i.effects)),
                    Layer::Text(t) => Some((t.id, &t.effects)),
                    _ => None,
                })
            };
            let fx_names: HashMap<i64, HashMap<&str, (usize, bool)>> = fx_layers()
                .map(|(id, fx)| (id, fx.iter().enumerate().filter_map(|(k, e)| Some((e.name.as_str(), (k, e.visible?)))).collect()))
                .collect();
            // parsed, as in an object literal the key `__proto__` would set the prototype
            let names_json = serde_json::to_string(&fx_names).unwrap_or_else(|_| "{}".into());
            eval_str(&format!("for (const [id, names] of Object.entries(JSON.parse({}))) __fxByName[id] = Object.assign(Object.create(null), names);", serde_json::Value::from(names_json)), "fx names")?;
            let fx_info: HashMap<i64, Vec<(&str, Option<bool>)>> = fx_layers().map(|(id, fx)| (id, fx.iter().map(|e| (e.name.as_str(), e.visible)).collect())).collect();
            eval_str(&format!("globalThis.__fxInfo = {};", serde_json::to_string(&fx_info).unwrap_or_else(|_| "{}".into())), "fx info")?;
            let fx_passes: HashMap<i64, Vec<usize>> = fx_layers().map(|(id, fx)| (id, fx.iter().map(|e| e.passes.len()).collect())).collect();
            eval_str(&format!("globalThis.__fxPasses = {};", serde_json::to_string(&fx_passes).unwrap_or_else(|_| "{}".into())), "fx passes")?;
            if sc.scripts.iter().any(|b| b.source.contains("getMaterial")) {
                for (id, fx) in fx_layers() {
                    let mut all = String::new();
                    for (k, e) in fx.iter().enumerate() {
                        all.push('[');
                        let subdir = (!e.effect_dir.is_empty()).then_some(e.effect_dir.as_str());
                        for (i, path) in material_paths(assets, e).into_iter().enumerate() {
                            let _ = match path {
                                Some(p) => {
                                    let st = e
                                        .passes
                                        .get(i)
                                        .map(|ep| material_state_json(&ep.material, Some(assets), subdir, Some(&p)))
                                        .unwrap_or_else(|| serde_json::json!({}));
                                    write!(all, "{{ path: {}, vals: () => ({}), state: {st} }},", serde_json::Value::from(p), fx_values(sc, id, k, i))
                                }
                                None => write!(all, "null,"),
                            };
                        }
                        all.push_str("],");
                    }
                    eval_str(&format!("__fxMaterials[{id}] = [{all}];"), "fx materials")?;
                }
            }
            // a 3D scene has no 2D canvas, so canvasSize is (0, 0) there (lib.sceneScript.d.ts)
            let canvas = if sc.ortho { [sc.width, sc.height] } else { [0.0; 2] };
            let cam = sc.camera.unwrap_or(scene::Camera { eye: [0.0; 3], center: [0.0, 0.0, -1.0], up: [0.0, 1.0, 0.0] });
            let v3 = |v: [f32; 3]| format!("[{}, {}, {}]", v[0], v[1], v[2]);
            // Rust prints infinity as `inf`, which is no JS number
            let (zoom, fov) = (if sc.zoom.is_finite() { sc.zoom } else { 1.0 }, if sc.fov.is_finite() { sc.fov } else { 50.0 });
            eval_str(
                &format!(
                    "engine.userProperties = Object.assign(Object.create(null), {uprops_json}); engine.canvasSize = new Vec2({}, {}); engine.screenResolution = new Vec2({}, {}); __camInit({}, {}, {}, {}, {}); __initSceneProps({}); for (const [k, v] of Object.entries({})) thisScene[k] = Array.isArray(v) ? new Vec3(v[0], v[1], v[2]) : v; globalThis.__language = '{}';",
                    canvas[0], canvas[1], sc.width, sc.height, v3(cam.eye), v3(cam.center), v3(cam.up), zoom, fov, extended_scene_properties(&scene_doc), scene_properties(sc), system_language()
                ),
                "scene init",
            )?;

            for m in &sc.all_layers {
                let nj = serde_json::to_string(&m.name).unwrap_or_else(|_| "\"\"".into());
                let tj = serde_json::to_string(m.text.as_deref().unwrap_or("")).unwrap_or_else(|_| "\"\"".into());
                let call = format!(
                    "__makeLayer({}, {nj}, {}, {}, [{},{},{}], [{},{},{}], [{},{},{}], [{},{},{}], [{},{}], {tj}, {}, [{},{}], {});",
                    m.id,
                    m.visible,
                    m.alpha,
                    m.color[0], m.color[1], m.color[2],
                    m.xform.origin[0], m.xform.origin[1], m.xform.origin[2],
                    m.xform.scale[0], m.xform.scale[1], m.xform.scale[2],
                    m.xform.angles[0].to_degrees(), m.xform.angles[1].to_degrees(), m.xform.angles[2].to_degrees(),
                    m.size[0], m.size[1],
                    m.solid,
                    m.depth[0], m.depth[1],
                    m.parent.map_or("null".into(), |p| p.to_string())
                );
                let _ = eval_str(&call, "layer reg");
            }
            for s in &sc.sounds {
                let volume = if s.volume.is_finite() { s.volume } else { 1.0 };
                let _ = eval_str(&format!("if (__layers[{0}]) Object.assign(__layers[{0}], {{ volume: {volume}, __playing: {1} }});", s.id, !s.silent), "sound state");
            }
            let clocks: Vec<serde_json::Value> = sc
                .global_animations
                .iter()
                .map(|g| {
                    serde_json::json!({
                        "duration": g.duration(), "rate": g.rate, "playback": g.playback.as_str(), "playing": !g.start_paused,
                        "time": 0, "finished": false, "from": 0, "delta": 0,
                    })
                })
                .collect();
            eval_str(&format!("globalThis.__sharedClocks = {};", serde_json::Value::from(clocks)), "global animations")?;
            for c in &sc.cameras {
                let paths: Vec<serde_json::Value> = c
                    .paths
                    .iter()
                    .map(|p| {
                        let transforms: Vec<serde_json::Value> = p
                            .transforms()
                            .iter()
                            .map(|k| serde_json::json!({ "timestamp": k.timestamp, "eye": k.eye, "center": k.center, "up": k.up, "zoom": k.zoom, "fov": k.fov }))
                            .collect();
                        serde_json::json!({
                            "id": p.id(),
                            "name": p.name(),
                            "visible": p.visible(),
                            "clockSource": p.clock_source().as_str(),
                            "playback": p.playback().as_str(),
                            "fps": p.fps(),
                            "frameCount": p.frame_count(),
                            "duration": p.duration(),
                            "rate": p.rate(),
                            "shared": p.shared(),
                            "playable": p.playable(),
                            "keyed": p.keyed(),
                            // a JSON text, so that each script gets its own copy
                            "events": p.events().iter().map(|e| serde_json::json!({ "time": e.frame / p.fps(), "json": e.json.to_string() })).collect::<Vec<_>>(),
                            "transforms": transforms,
                        })
                    })
                    .collect();
                let cfg = serde_json::json!({
                    "fov": c.fov,
                    "zoom": c.zoom,
                    "queuemode": c.config.mode.as_str(),
                    "repeatsequence": c.config.repeat_sequence,
                    "disableaftercompletion": c.config.disable_after_completion,
                    "backgroundplay": c.config.background_play,
                    "paths": paths,
                });
                let _ = eval_str(&format!("__setupCamera({}, {});", c.id, cfg), "camera setup");
            }
            // Watch any camera layer or ancestor with a timeline of its own, so sync_timelines delivers what moves the view.
            let tl_ids: HashSet<i64> = sc.timelines.iter().filter_map(|t| timeline::addr(&t.target)).filter(|a| a.1.is_none()).map(|a| a.0).collect();
            let parent_by_id: HashMap<i64, Option<i64>> = sc.all_layers.iter().map(|m| (m.id, m.parent)).collect();
            let mut cam_watch: Vec<i64> = vec![];
            for c in &sc.cameras {
                let mut cur = Some(c.id);
                for _ in 0..32 {
                    let Some(cid) = cur else { break };
                    if tl_ids.contains(&cid) {
                        cam_watch.push(cid);
                    }
                    cur = parent_by_id.get(&cid).copied().flatten();
                }
            }
            for cid in &cam_watch {
                let _ = eval_str(&format!("globalThis.__watchId({cid});"), "camera timeline watch");
            }
            eval_str(&layer_props(sc, &scene_doc), "layer properties")?;

            if sc.scripts.iter().any(|b| b.source.contains("getAnimation")) && !sc.timelines.is_empty() {
                let owner = timeline::owners(&sc.timelines);
                let reg: Vec<serde_json::Value> = sc
                    .timelines
                    .iter()
                    .zip(owner)
                    .filter_map(|(t, o)| {
                        let (obj, fx, prop) = timeline::addr(&t.target)?;
                        let (f, p) = fx.map_or((-1, -1), |(f, p)| (f as i64, p as i64));
                        let name = (!t.tl.name.is_empty()).then_some(&t.tl.name);
                        Some(serde_json::json!([obj, f, p, prop, name, t.tl.fps, t.tl.len, o, t.tl.paused]))
                    })
                    .collect();
                eval_str(&format!("globalThis.__tl = {};", serde_json::Value::from(reg)), "timelines")?;
            }
            let wants_video_tex = sc.scripts.iter().any(|b| b.source.contains("getVideoTexture"));
            for l in &sc.layers {
                match l {
                    Layer::Particles(p) => {
                        let vals = fx_values(sc, p.id, scene::INSTANCE_PASS, 0);
                        eval_str(&format!("__setupParticle({0}, () => ({vals}));", p.id), "particle instance")?;
                    }
                    Layer::Image(img) => {
                        if let Some(tex) = img.material.textures.first() {
                            let low = tex.to_ascii_lowercase();
                            let is_vid_ext = low.ends_with(".mp4") || low.ends_with(".webm") || low.ends_with(".mov") || low.ends_with(".mkv");
                            let is_vid_tex = !is_vid_ext
                                && wants_video_tex
                                && !tex.is_empty()
                                && !tex.starts_with("_rt_")
                                && assets
                                    .read(&scene::tex_path(tex))
                                    .and_then(|raw| crate::tex::video_range(&raw).ok().flatten())
                                    .is_some();
                            if is_vid_ext || is_vid_tex {
                                eval_str(&format!("__setupVideoTexture({}, 0, {is_vid_tex});", img.id), "video texture")?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            let mut watched: HashSet<i64> = cam_watch.into_iter().collect();
            for b in &sc.scripts {
                let body = strip_es_module(&b.source, None);
                let seed_json = if b.props.is_object() { b.props.to_string() } else { "null".into() };
                let (kind, layer_id, prop_setup) = match &b.target {
                    ScriptTarget::Visible(id) => {
                        watched.insert(*id);
                        (0, *id, "prop: 'visible'".to_string())
                    }
                    ScriptTarget::Alpha(id) => {
                        watched.insert(*id);
                        (0, *id, "prop: 'alpha'".to_string())
                    }
                    ScriptTarget::Color(id) => {
                        watched.insert(*id);
                        (0, *id, "prop: 'color'".to_string())
                    }
                    ScriptTarget::Origin(id) => {
                        watched.insert(*id);
                        (0, *id, "prop: 'origin'".to_string())
                    }
                    ScriptTarget::Scale(id) => {
                        watched.insert(*id);
                        (0, *id, "prop: 'scale'".to_string())
                    }
                    ScriptTarget::Angles(id) => {
                        watched.insert(*id);
                        (0, *id, "prop: 'angles'".to_string())
                    }
                    ScriptTarget::Fov(id) => (0, *id, "prop: 'fov'".to_string()),
                    ScriptTarget::Zoom(id) => (0, *id, "prop: 'zoom'".to_string()),
                    ScriptTarget::Text(id) => {
                        watched.insert(*id);
                        (0, *id, "prop: 'text'".to_string())
                    }
                    ScriptTarget::FxConst { obj_id, fx_idx, pass_idx, name } => {
                        let init_expr = match b.initial {
                            ScriptVal::Num(n) => format!("{n}"),
                            ScriptVal::Vec3(v) => format!("new Vec3({}, {}, {})", v[0], v[1], v[2]),
                            _ => "0".into(),
                        };
                        (1, *obj_id, format!("fx: __fxSlot({obj_id}, {}, {pass_idx}, {}, {init_expr})", *fx_idx as i64, serde_json::Value::from(name.as_str())))
                    }
                    ScriptTarget::FxVisible { obj_id, fx_idx } => {
                        let iv = matches!(b.initial, ScriptVal::Num(n) if n != 0.0);
                        let name = fx_layers().find(|(id, _)| id == obj_id).and_then(|(_, fx)| fx.get(*fx_idx)).map_or("", |e| &e.name);
                        (3, *obj_id, format!("fxv: __fxVis({obj_id}, {fx_idx}, {iv}, {})", serde_json::Value::from(name)))
                    }
                    ScriptTarget::AnimRate { obj_id, anim_idx } => {
                        let iv = match b.initial { ScriptVal::Num(n) => n, _ => 1.0 };
                        let kj = format!("'{obj_id}:{anim_idx}'");
                        (
                            2,
                            *obj_id,
                            format!(
                                "prop: 'rate', anim: (__animSlots[{kj}] || (__animSlots[{kj}] = globalThis.__animList[globalThis.__animList.push({{ objId: {obj_id}, animIdx: {anim_idx}, rate: {iv}, blend: null, dirty: false }}) - 1]))"
                            ),
                        )
                    }
                    ScriptTarget::AnimBlend { obj_id, anim_idx } => {
                        let iv = match b.initial { ScriptVal::Num(n) => n, _ => 1.0 };
                        let kj = format!("'{obj_id}:{anim_idx}'");
                        (
                            2,
                            *obj_id,
                            format!(
                                "prop: 'blend', anim: (__animSlots[{kj}] || (__animSlots[{kj}] = globalThis.__animList[globalThis.__animList.push({{ objId: {obj_id}, animIdx: {anim_idx}, rate: null, blend: {iv}, dirty: false }}) - 1]))"
                            ),
                        )
                    }
                };

                if kind == 0 {
                    let _ = eval_str(&format!("__watchId({layer_id});"), "watch");
                }
                // getAnimation() with no name means the bound property
                let this_obj = match (&b.target, timeline::addr(&b.target)) {
                    (ScriptTarget::FxConst { obj_id, fx_idx, pass_idx, name }, _) if b.source.contains("thisObject") => {
                        let vals = fx_values(sc, *obj_id, *fx_idx, *pass_idx);
                        let st = if *fx_idx == scene::INSTANCE_PASS {
                            "null".to_string()
                        } else {
                            material_for_fx(sc, assets, *obj_id, *fx_idx, *pass_idx)
                                .map(|(m, subdir, path)| material_state_json(m, Some(assets), subdir, path.as_deref()).to_string())
                                .unwrap_or_else(|| "null".to_string())
                        };
                        format!("__fxObject({obj_id}, {}, {pass_idx}, {vals}, {}, {st})", *fx_idx as i64, serde_json::Value::from(name.as_str()))
                    }
                    (_, Some((obj, fx, prop))) if b.source.contains("getAnimation") => {
                        let (f, p) = fx.map_or((-1, -1), |(f, p)| (f as i64, p as i64));
                        let pj = serde_json::to_string(prop).unwrap_or_default();
                        format!("__boundLayer(__layer, n => __tlFind(n === undefined ? {pj} : n, {obj}, {f}, {p}))")
                    }
                    _ => "__slot.fxv || __layer".into(),
                };
                // createLayer places BEFORE and AFTER by the script's own layer
                let (scene_param, scene_arg) = if b.source.contains("createLayer") {
                    (", thisScene", ", globalThis.__markValid(new Proxy(globalThis.thisScene, { get(t, k) { return k === 'createLayer' ? ((c, w) => t.createLayer(c, w, __layer)) : t[k]; } }))")
                } else {
                    ("", "")
                };
                let reg = format!(
                    "try {{
  globalThis.__seedProps = {seed_json};
  const __layer = __layers[{layer_id}] || thisScene.createLayer();
  const __slot = {{ {prop_setup} }};
  globalThis.__globalScope = true;
  let __mod;
  try {{
    __mod = (function(thisLayer, thisObject, __sp{scene_param}) {{
{body}
    return {{
      _init: (typeof init === 'function') ? init : null,
      _update: (typeof update === 'function') ? update : null,
      _applyUser: (typeof applyUserProperties === 'function') ? applyUserProperties : null,
      _applyGeneral: (typeof applyGeneralSettings === 'function') ? applyGeneralSettings : null,
      _destroy: (typeof destroy === 'function') ? destroy : null,
      _resize: (typeof resizeScreen === 'function') ? resizeScreen : null,
      _cameraEvent: (typeof cameraEvent === 'function') ? cameraEvent : null,
      _animationEvent: (typeof animationEvent === 'function') ? animationEvent : null,
      _on: {{ cursorEnter: typeof cursorEnter === 'function' && cursorEnter, cursorLeave: typeof cursorLeave === 'function' && cursorLeave,
        cursorMove: typeof cursorMove === 'function' && cursorMove, cursorDown: typeof cursorDown === 'function' && cursorDown,
        cursorUp: typeof cursorUp === 'function' && cursorUp, cursorClick: typeof cursorClick === 'function' && cursorClick }},
      _media: {{ mediaPlaybackChanged: typeof mediaPlaybackChanged === 'function' && mediaPlaybackChanged,
        mediaPropertiesChanged: typeof mediaPropertiesChanged === 'function' && mediaPropertiesChanged,
        mediaTimelineChanged: typeof mediaTimelineChanged === 'function' && mediaTimelineChanged,
        mediaThumbnailChanged: typeof mediaThumbnailChanged === 'function' && mediaThumbnailChanged,
        mediaStatusChanged: typeof mediaStatusChanged === 'function' && mediaStatusChanged }},
      _sp: (typeof scriptProperties !== 'undefined') ? scriptProperties : (__sp || {{}})
    }};
    }})(__layer, {this_obj}, globalThis.__seedProps{scene_arg});
  }} finally {{ globalThis.__globalScope = false; }}
  globalThis.__seedProps = null;
  globalThis.__scripts.push({{ kind: {kind}, layer: __layer, ...__slot, mod: __mod }});
  if (Object.values(__mod._on).some(Boolean)) __watchId(__layer.id);
}} catch(_) {{ globalThis.__seedProps = null; }}"
                );
                let _ = ctx.eval::<Value, _>(reg);
            }
            eval_str("__startupScripts();", "startup")?;
            has_audio = ctx.eval::<bool, _>("Object.keys(globalThis.__audioCache).length > 0").unwrap_or(false);
            cursor_ids = ctx
                .eval::<Vec<i64>, _>("__scripts.filter(s => Object.values(s.mod._on).some(Boolean)).map(s => s.layer.id)")
                .unwrap_or_default()
                .into_iter()
                .collect();
            uses_media = ctx.eval::<bool, _>("__scripts.some(s => Object.values(s.mod._media).some(Boolean))").unwrap_or(false);
            Ok(())
        })?;

        let not_solid = ctx.with(|ctx| ctx.eval::<Vec<i64>, _>("__notSolid()")).unwrap_or_default().into_iter().collect();
        let watched = ctx.with(|ctx| ctx.eval::<Vec<i64>, _>("__watchedIds")).unwrap_or_default().into_iter().collect();
        let bound: HashSet<&ScriptTarget> = sc.scripts.iter().map(|b| &b.target).collect();
        let tl_dst = sc
            .timelines
            .iter()
            .map(|t| match &t.target {
                ScriptTarget::FxConst { obj_id, fx_idx, pass_idx, name } if bound.contains(&t.target) => {
                    Some((None, format!("__fxSlots[__fxKey({obj_id}, {}, {pass_idx}, {})].val", *fx_idx as i64, serde_json::Value::from(name.as_str()))))
                }
                tg => timeline::addr(tg).filter(|a| a.1.is_none()).map(|(id, _, prop)| (Some(id), format!("__layers[{id}].{prop}"))),
            })
            .collect();
        let reads_input = sc.scripts.iter().any(|b| b.source.contains("input."));
        let makes_models = sc.scripts.iter().any(|b| b.source.contains("createModelData"));
        Ok(ScriptRuntime { _rt: rt, ctx, has_audio, cursor_ids, not_solid, uses_media, watched, tl_dst, anims: vec![], reads_input, screen: [sc.width, sc.height], sized: false, makes_models, loading: true })
    }

    /// `engine.screenResolution`: the pixel size of the area the wallpaper is drawn in. Every size after the first calls `resizeScreen`.
    pub fn set_screen(&mut self, px: [f32; 2]) {
        if !px.iter().all(|v| v.is_finite() && *v > 0.0) {
            return;
        }
        let changed = std::mem::replace(&mut self.sized, true);
        if px == self.screen {
            return;
        }
        self.screen = px;
        let _ = self.ctx.with(|ctx| ctx.eval::<Value, _>(format!("__resize({}, {}, {changed});", px[0], px[1])).map(|_| ()));
    }

    pub fn media(&mut self, ev: &MediaEvent) {
        let js = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "''".into());
        let v3 = |c: &[f32; 3]| format!("new Vec3({}, {}, {})", c[0], c[1], c[2]);
        let (name, obj) = match ev {
            MediaEvent::Playback(s) => ("mediaPlaybackChanged", format!("{{ state: {s} }}")),
            // MPRIS has no subtitle or content type, which WE reports as empty strings
            MediaEvent::Properties { title, artist, album, album_artist, genres } => (
                "mediaPropertiesChanged",
                format!(
                    "{{ title: {}, artist: {}, subTitle: '', albumTitle: {}, albumArtist: {}, genres: {}, contentType: '' }}",
                    js(title), js(artist), js(album), js(album_artist), js(genres)
                ),
            ),
            MediaEvent::Timeline { position, duration } => ("mediaTimelineChanged", format!("{{ position: {position}, duration: {duration} }}")),
            MediaEvent::Thumbnail { primary, secondary, tertiary } => ("mediaThumbnailChanged", format!("{{ hasThumbnail: true, primaryColor: {}, secondaryColor: {}, tertiaryColor: {}, textColor: {}, highContrastColor: {} }}", v3(primary), v3(secondary), v3(tertiary), v3(&media::text_color(*primary, *secondary, *tertiary)), v3(&media::high_contrast(*primary)))),
        };
        let _ = self.ctx.with(|ctx| ctx.eval::<Value, _>(format!("__media('{name}', {obj});")).map(|_| ()));
    }

    pub fn cursor(&mut self, world: [f32; 2], screen: [f32; 2], down: bool, events: &[(&str, i64, [f32; 2])]) {
        let with_hb: Vec<(&str, i64, [f32; 2], Option<&str>)> = events.iter().map(|&(n, id, l)| (n, id, l, None)).collect();
        self.cursor_with_hitbox(world, screen, down, &with_hb);
    }

    /// Deliver cursor state and events with optional `CursorEvent.hitBox` bone/index string.
    pub fn cursor_with_hitbox(&mut self, world: [f32; 2], screen: [f32; 2], down: bool, events: &[(&str, i64, [f32; 2], Option<&str>)]) {
        let evs: Vec<String> = events
            .iter()
            .map(|(n, id, l, hb)| match hb {
                Some(h) => format!("['{n}', {id}, {}, {}, {}]", l[0], l[1], serde_json::Value::from(*h)),
                None => format!("['{n}', {id}, {}, {}]", l[0], l[1]),
            })
            .collect();
        let code = format!("__cursor({}, {}, {}, {}, {down}, [{}]);", world[0], world[1], screen[0], screen[1], evs.join(","));
        let _ = self.ctx.with(|ctx| ctx.eval::<Value, _>(code).map(|_| ()));
    }

    /// Register renderer-backed video texture layers `(layer_id, duration_seconds)` with `synced = true` so the
    /// renderer owns the clock and ended callbacks do not double-fire.
    pub fn set_video_textures_managed(&mut self, videos: &[(i64, f32)]) {
        let code: String = videos
            .iter()
            .map(|(id, dur)| format!("__setupVideoTexture({id}, {}, true);", if dur.is_finite() && *dur >= 0.0 { *dur } else { 0.0 }))
            .collect();
        if !code.is_empty() {
            let _ = self.ctx.with(|ctx| ctx.eval::<Value, _>(code).map(|_| ()));
        }
    }

    /// Register standalone video textures `(layer_id, duration_seconds)` (JS clock active; used by unit tests).
    #[cfg(test)]
    pub fn set_video_textures(&mut self, videos: &[(i64, f32)]) {
        let code: String = videos
            .iter()
            .map(|(id, dur)| format!("__setupVideoTexture({id}, {}, false);", if dur.is_finite() && *dur >= 0.0 { *dur } else { 0.0 }))
            .collect();
        let _ = self.ctx.with(|ctx| ctx.eval::<Value, _>(code).map(|_| ()));
    }

    /// Sync current playback time and end-of-stream notification for a video texture layer.
    pub fn sync_video_time(&mut self, id: i64, time: f32, ended: bool) {
        let t = if time.is_finite() && time >= 0.0 { time } else { 0.0 };
        let _ = self.ctx.with(|ctx| ctx.eval::<Value, _>(format!("__syncVideo({id}, {t}, {ended});")).map(|_| ()));
    }

    /// Fire a state-machine `AnimationEvent` lifecycle (`enter`/`exit`) on `layer_id`.
    #[allow(dead_code)]
    pub fn fire_animation_lifecycle(&mut self, layer_id: i64, statemachine: &str, state: &str, enter: bool) {
        let lc = if enter { "enter" } else { "exit" };
        let code = format!(
            "if (__layers[{layer_id}]) __fireStateLifecycle(__layers[{layer_id}], {}, {}, '{lc}');",
            serde_json::Value::from(statemachine),
            serde_json::Value::from(state)
        );
        let _ = self.ctx.with(|ctx| ctx.eval::<Value, _>(code).map(|_| ()));
    }

    pub fn takes_cursor(&self, id: i64) -> bool {
        self.cursor_ids.contains(&id) && !self.not_solid.contains(&id)
    }

    pub fn has_audio_buffers(&self) -> bool {
        self.has_audio
    }

    pub fn set_audio(&mut self, sp: &Spectrum) {
        if !self.has_audio {
            return;
        }
        let _ = self.ctx.with(|ctx| -> rquickjs::Result<()> {
            let Ok(cache) = ctx.globals().get::<_, Object>("__audioCache") else { return Ok(()) };
            for (res, ls, rs) in [
                ("16", &sp.l16[..], &sp.r16[..]),
                ("32", &sp.l32[..], &sp.r32[..]),
                ("64", &sp.l64[..], &sp.r64[..]),
            ] {
                if let Ok(buf) = cache.get::<_, Object>(res)
                    && let (Ok(la), Ok(ra), Ok(aa)) =
                        (buf.get::<_, Object>("left"), buf.get::<_, Object>("right"), buf.get::<_, Object>("average"))
                {
                    for i in 0..ls.len() {
                        let k = i as u32;
                        let _ = la.set(k, ls[i]);
                        let _ = ra.set(k, rs[i]);
                        let _ = aa.set(k, 0.5 * (ls[i] + rs[i]));
                    }
                }
            }
            Ok(())
        });
    }

    /// Sprite frame durations (seconds) of layers whose first texture is animated.
    pub fn set_tex_frames(&mut self, frames: &[(i64, Vec<f32>)]) {
        let code: String = frames.iter().map(|(id, d)| format!("if (__layers[{id}]) __layers[{id}].__texDur = {d:?};")).collect();
        let _ = self.ctx.with(|ctx| ctx.eval::<Value, _>(code).map(|_| ()));
    }

    /// The pixel sizes the renderer gave text layers, padding included, for `ITextLayer.size`.
    pub fn set_text_sizes(&mut self, sizes: &[(i64, [f32; 2])]) {
        let code: String = sizes
            .iter()
            .filter(|(_, s)| s.iter().all(|v| v.is_finite()))
            .map(|(id, [w, h])| format!("if (__layers[{id}]) __layers[{id}].size = new Vec2({w}, {h});"))
            .collect();
        let _ = self.ctx.with(|ctx| ctx.eval::<Value, _>(code).map(|_| ()));
    }

    /// Hand this frame's timeline values to the scripts that can see them, before `tick`:
    /// watched layers then reach the renderer through their JS snapshot, so they leave `patch`.
    pub fn sync_timelines(&mut self, player: &Player, vals: &[(usize, [f32; 4])], patch: &mut ScriptPatch) {
        let mut code = String::new();
        for &(i, v) in vals {
            let Some(Some((gate, dst))) = self.tl_dst.get(i) else { continue };
            if gate.is_some_and(|id| !self.watched.contains(&id)) {
                continue;
            }
            // scripts see layer angles in degrees and visible as a JS boolean (rquickjs rejects numeric bool reads)
            if matches!(player.tracks[i].target, ScriptTarget::Visible(_)) {
                let _ = write!(code, "{dst} = {};", v[0] >= 0.5);
            } else {
                let v = if matches!(player.tracks[i].target, ScriptTarget::Angles(_)) { v.map(f32::to_degrees) } else { v };
                let _ = if player.tracks[i].n == 1 { write!(code, "{dst} = {};", v[0]) } else { write!(code, "{dst} = new Vec3({}, {}, {});", v[0], v[1], v[2]) };
            }
        }
        patch.layers.retain(|l| !self.watched.contains(&l.id));
        if !self.anims.is_empty() {
            code.push_str("__animSet([");
            for &i in &self.anims {
                let (f, p) = player.state(i);
                let _ = write!(code, "{i},{f},{},", p as u8);
            }
            code.push_str("]);");
        }
        if !code.is_empty() {
            let _ = self.ctx.with(|ctx| ctx.eval::<Value, _>(code).map(|_| ()));
        }
    }

    pub fn sounds_ended(&mut self, ids: &[i64]) {
        let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
        let code = format!("for (const id of [{}]) if (__layers[id]) __layers[id].__playing = false;", ids.join(","));
        let _ = self.ctx.with(|ctx| ctx.eval::<Value, _>(code).map(|_| ()));
    }

    pub fn tick(&mut self, time: f32, dt: f32) -> ScriptPatch {
        let mut out = ScriptPatch::default();
        let loading = std::mem::replace(&mut self.loading, false);
        let _ = self.ctx.with(|ctx| -> rquickjs::Result<()> {
            let code = format!("__tickAll({}, {}, {loading});", time as f64, dt as f64);
            let _ = ctx.eval::<Value, _>(code);
            if let Ok(Some(ids)) = ctx.eval::<Option<Vec<i64>>, _>("__solidDirty ? (__solidDirty = false, __notSolid()) : null") {
                self.not_solid = ids.into_iter().collect();
            }
            let cmds: Vec<f64> = ctx.eval("__soundCmds.splice(0).flat()").unwrap_or_default();
            out.sounds = cmds
                .as_chunks::<3>().0.iter()
                .map(|c| (c[0] as i64, match c[1] as u8 { 0 => SoundCmd::Play((c[2] >= 0.0).then_some(c[2] as f32)), 1 => SoundCmd::Pause, _ => SoundCmd::Stop }))
                .collect();

            let moved: Vec<Vec<Option<i64>>> = ctx.eval("(() => { const r = [...__reparented].map(l => [l.id, l.__parent]); __reparented.clear(); return r; })()").unwrap_or_default();
            out.parents = moved.iter().filter_map(|m| Some(((*m.first()?)?, *m.get(1)?))).collect();

            if let Ok(Some(json)) = ctx.eval::<Option<String>, _>("__takeProps()") {
                take_layer_props(&json, &mut out);
            }
            if let Ok(Some(json)) = ctx.eval::<Option<String>, _>("__takeSceneProps()") {
                take_scene_props(&json, &mut out);
            }
            if let Ok(Some(json)) = ctx.eval::<Option<String>, _>("__takeLights()") {
                take_lights(&json, &mut out);
            }
            if let Ok(Some(json)) = ctx.eval::<Option<String>, _>("__takeMatStates()") {
                take_mat_states(&json, &mut out);
            }
            if let Ok(Some(json)) = ctx.eval::<Option<String>, _>("__fxFnCalls.length ? JSON.stringify(__fxFnCalls.splice(0)) : null") {
                for (obj_id, fx_idx, function_name) in serde_json::from_str::<Vec<(i64, usize, String)>>(&json).unwrap_or_default().into_iter().take(MAX_MAT_FN_CALLS) {
                    if !function_name.is_empty() && function_name.len() <= 128 && !function_name.bytes().any(|b| b < 0x20 || b == 0x7f) {
                        out.material_fn_calls.push(MaterialFnCall { obj_id, fx_idx, function_name });
                    }
                }
            }
            if let Ok(Some(json)) = ctx.eval::<Option<String>, _>("__dupLayers.length ? JSON.stringify(__dupLayers.splice(0)) : null") {
                for (source_id, id, parent) in serde_json::from_str::<Vec<(i64, i64, Option<i64>)>>(&json).unwrap_or_default().into_iter().take(MAX_DUPLICATED_LAYERS) {
                    out.duplicated_layers.push(DuplicatedLayer { source_id, id, parent });
                }
            }
            if let Ok(Some(json)) = ctx.eval::<Option<String>, _>("__particleEmits.size ? JSON.stringify((() => { const r = [...__particleEmits.entries()]; __particleEmits.clear(); return r; })()) : null") {
                for (id, count) in serde_json::from_str::<Vec<(i64, u32)>>(&json).unwrap_or_default().into_iter().take(256) {
                    let count = count.min(MAX_PARTICLE_EMIT);
                    if count > 0 {
                        out.particle_emits.push((id, count));
                    }
                }
            }
            if let Ok(Some(json)) = ctx.eval::<Option<String>, _>("__propDisableDirty.size ? JSON.stringify((() => { const r = [...__propDisableDirty.entries()]; __propDisableDirty.clear(); return r; })()) : null") {
                out.disable_propagation = serde_json::from_str::<Vec<(i64, bool)>>(&json).unwrap_or_default();
            }
            if let Ok(Some(json)) = ctx.eval::<Option<String>, _>("__takePathFollow()") {
                for (id, follow, progress, align) in serde_json::from_str::<Vec<(i64, bool, f64, bool)>>(&json).unwrap_or_default() {
                    let progress = if progress.is_finite() { (progress as f32).clamp(-1e6, 1e6) } else { 0.0 };
                    out.path_follows.push(PathFollowPatch { id, follow, progress, align });
                }
            }
            if let Ok(Some(json)) = ctx.eval::<Option<String>, _>("__videoCmds.length ? JSON.stringify(__videoCmds.splice(0)) : null") {
                for (id, op, val) in serde_json::from_str::<Vec<(i64, u8, f64)>>(&json).unwrap_or_default().into_iter().take(64) {
                    let cmd = match op {
                        0 => VideoCmd::Play,
                        1 => VideoCmd::Pause,
                        2 => VideoCmd::Stop,
                        3 => VideoCmd::Seek(if val.is_finite() { val.clamp(0.0, 1e9) as f32 } else { 0.0 }),
                        4 => VideoCmd::Rate(if val.is_finite() { (val as f32).clamp(0.0, 100.0) } else { 1.0 }),
                        _ => VideoCmd::Loop(val != 0.0),
                    };
                    out.video_cmds.push((id, cmd));
                }
            }
            if let Ok(Some(json)) = ctx.eval::<Option<String>, _>("__animTargetReqs.length ? JSON.stringify(__animTargetReqs.splice(0)) : null") {
                for (obj_id, anim_idx, target, policy, blend) in serde_json::from_str::<Vec<(i64, usize, String, String, Option<f32>)>>(&json).unwrap_or_default().into_iter().take(64) {
                    if target.is_empty() || target.len() > 128 || target.bytes().any(|b| b < 0x20 || b == 0x7f) {
                        continue;
                    }
                    let policy = if policy == "force" { "force" } else { "queue" }.to_string();
                    out.anim_target_requests.push(AnimTargetRequest {
                        obj_id,
                        anim_idx,
                        target,
                        policy,
                        blend: blend.filter(|b| b.is_finite() && *b >= 0.0),
                    });
                }
            }

            out.order = ctx.eval("__orderDirty ? (__orderDirty = false, __order.map(l => l.id)) : null").unwrap_or_default();

            let cmds: Vec<f64> = ctx.eval("__animCmds.splice(0)").unwrap_or_default();
            out.timeline = cmds
                .as_chunks::<3>().0.iter()
                .map(|c| (c[0] as usize, match c[1] as u8 { 0 => Cmd::Play, 1 => Cmd::Pause, 2 => Cmd::Stop, 3 => Cmd::Frame(c[2] as f32), _ => Cmd::Rate(c[2] as f32) }))
                .collect();
            self.anims.extend(ctx.eval::<Vec<usize>, _>("__animNew.splice(0)").unwrap_or_default());

            if let Ok(Some(co)) = ctx.eval::<Option<Object>, _>("__camOut") {
                let camera = if let (Ok(eye), Ok(center), Ok(up)) = (co.get::<_, Vec<f64>>("eye"), co.get::<_, Vec<f64>>("center"), co.get::<_, Vec<f64>>("up"))
                    && let (&[ex, ey, ez], &[cx, cy, cz], &[ux, uy, uz]) = (eye.as_slice(), center.as_slice(), up.as_slice())
                {
                    let v = |x: f64, y: f64, z: f64| [x as f32, y as f32, z as f32];
                    scene::Camera::new(v(ex, ey, ez), v(cx, cy, cz), v(ux, uy, uz))
                } else {
                    None
                };
                let fov = co.get::<_, f64>("fov").ok().filter(|f| f.is_finite()).map(|f| (f as f32).clamp(1.0, 179.0));
                let zoom = co.get::<_, f64>("zoom").ok().filter(|z| z.is_finite() && *z > 0.0).map(|z| z as f32);
                out.camera_layer = Some(crate::camera_path::CameraFrame { camera, fov, zoom, fade_alpha: 0.0 });
            }
            if let Ok(Some(c)) = ctx.eval::<Option<Vec<f64>>, _>("__cam.dirty ? (__cam.dirty = false, __cam.eye.concat(__cam.center, __cam.up)) : null")
                && let &[ex, ey, ez, cx, cy, cz, ux, uy, uz] = c.as_slice()
            {
                let v = |x: f64, y: f64, z: f64| [x as f32, y as f32, z as f32];
                out.camera = scene::Camera::new(v(ex, ey, ez), v(cx, cy, cz), v(ux, uy, uz));
            }
            if let Ok(Some(f)) = ctx.eval::<Option<f64>, _>("__cam.fovDirty ? (__cam.fovDirty = false, __cam.fov) : null")
                && f.is_finite()
            {
                out.fov = Some((f as f32).clamp(1.0, 179.0));
            }
            if self.makes_models {
                let _ = take_models(&ctx, loading, &mut out);
            }

            let g = ctx.globals();
            if let Ok(wids) = g.get::<_, Array>("__watchedIds") {
                if let Ok(layers) = g.get::<_, Object>("__layers") {
                    for i in 0..wids.len() {
                        if let Ok(id) = wids.get::<i64>(i) {
                            self.watched.insert(id);
                            let id_key = id.to_string();
                            if let Ok(l) = layers.get::<_, Object>(&id_key) {
                                let visible = l.get::<_, bool>("visible").unwrap_or(true);
                                let alpha = prop_f32(&l, "alpha", 1.0);
                                let color = prop_vec3(&l, "color", [1.0; 3]);
                                let origin = prop_vec3(&l, "origin", [0.0; 3]);
                                let scale = prop_vec3(&l, "scale", [1.0; 3]);
                                // SceneScript layer angles are degrees (lib.sceneScript.d.ts); scene.json and rendering use radians
                                let angles = prop_vec3(&l, "angles", [0.0; 3]).map(f32::to_radians);
                                let cur_text = prop_str(&l, "text");
                                let last_text = prop_str(&l, "__lastText");
                                let text = match (cur_text, last_text) {
                                    (Some(c), Some(prev)) if c != prev => {
                                        let _ = l.set("__lastText", c.as_str());
                                        Some(c)
                                    }
                                    (Some(c), None) => {
                                        let _ = l.set("__lastText", c.as_str());
                                        Some(c)
                                    }
                                    _ => None,
                                };
                                let tf_raw = l.get::<_, i32>("__texFrame").unwrap_or(-1);
                                let tex_frame = (tf_raw >= 0).then_some(tf_raw as usize);
                                out.layers.push(LayerPatch {
                                    id,
                                    visible,
                                    alpha,
                                    color,
                                    origin,
                                    scale,
                                    angles,
                                    text,
                                    tex_frame,
                                });
                            }
                        }
                    }
                }
            }

            if let Ok(fx_list) = g.get::<_, Array>("__fxList") {
                for i in 0..fx_list.len() {
                    if let Ok(fx) = fx_list.get::<Object>(i) {
                        if !fx.get::<_, bool>("dirty").unwrap_or(false) {
                            continue;
                        }
                        let _ = fx.set("dirty", false);
                        let mut vals = [0.0f32; 4];
                        let len = if let Ok(v) = fx.get::<_, Object>("val") {
                            let n = ["x", "y", "z", "w"].iter().take_while(|k| v.contains_key(**k).unwrap_or(false)).count();
                            for (dst, k) in vals.iter_mut().zip(["x", "y", "z", "w"]).take(n) {
                                *dst = prop_f32(&v, k, 0.0);
                            }
                            n
                        } else {
                            vals[0] = prop_f32(&fx, "val", 0.0);
                            1
                        };
                        let obj_id = fx.get::<_, i64>("objId").unwrap_or(-1);
                        let fx_idx = fx.get::<_, i64>("fxIdx").unwrap_or(0) as usize;
                        let pass_idx = fx.get::<_, usize>("passIdx").unwrap_or(0);
                        let name = prop_str(&fx, "name").unwrap_or_default();
                        if fx_idx == scene::INSTANCE_PASS {
                            let low = name.to_ascii_lowercase();
                            if let Some(idx) = low.strip_prefix("controlpointangle").and_then(|s| s.parse::<usize>().ok()).filter(|&i| i < 8) {
                                let angle = [vals[0], vals[1], vals[2]];
                                if let Some(existing) = out.particle_cps.iter_mut().find(|c| c.id == obj_id && c.index == idx) {
                                    existing.angle = Some(angle);
                                } else {
                                    out.particle_cps.push(ParticleCpPatch { id: obj_id, index: idx, pos: None, angle: Some(angle) });
                                }
                                continue;
                            }
                            if let Some(idx) = low.strip_prefix("controlpoint").and_then(|s| s.parse::<usize>().ok()).filter(|&i| i < 8) {
                                let pos = [vals[0], vals[1], vals[2]];
                                if let Some(existing) = out.particle_cps.iter_mut().find(|c| c.id == obj_id && c.index == idx) {
                                    existing.pos = Some(pos);
                                } else {
                                    out.particle_cps.push(ParticleCpPatch { id: obj_id, index: idx, pos: Some(pos), angle: None });
                                }
                                continue;
                            }
                        }
                        out.fx.push(FxPatch {
                            obj_id,
                            fx_idx,
                            pass_idx,
                            name,
                            vals,
                            len,
                        });
                    }
                }
            }

            if let Ok(list) = g.get::<_, Array>("__fxvList") {
                for fv in list.iter::<Object>().flatten() {
                    if fv.get::<_, bool>("dirty").unwrap_or(false) {
                        let _ = fv.set("dirty", false);
                        out.fx_vis.push((fv.get("objId").unwrap_or(-1), fv.get("fxIdx").unwrap_or(0), fv.get("_v").unwrap_or(true)));
                    }
                }
            }

            if let Ok(anim_list) = g.get::<_, Array>("__animList") {
                for i in 0..anim_list.len() {
                    if let Ok(an) = anim_list.get::<Object>(i) {
                        if !an.get::<_, bool>("dirty").unwrap_or(false) {
                            continue;
                        }
                        let _ = an.set("dirty", false);
                        // null for the one no script is on, which keeps the scene's value
                        let num = |k: &str| an.get::<_, Option<f64>>(k).ok().flatten().map(|v| v as f32).filter(|v| v.is_finite());
                        out.anims.push(AnimPatch {
                            obj_id: an.get::<_, i64>("objId").unwrap_or(-1),
                            anim_idx: an.get::<_, usize>("animIdx").unwrap_or(0),
                            rate: num("rate"),
                            blend: num("blend"),
                            visible: None,
                            additive: None,
                            playing: None,
                            reset: false,
                        });
                    }
                }
            }
            if let Ok(Some(json)) = ctx.eval::<Option<String>, _>("__animLayerDirty.size ? JSON.stringify((() => { const r = [...__animLayerDirty.values()]; __animLayerDirty.clear(); return r; })()) : null") {
                for (obj_id, anim_idx, rate, blend, visible, additive, playing, reset) in
                    serde_json::from_str::<Vec<(i64, usize, f64, f64, bool, bool, Option<bool>, bool)>>(&json).unwrap_or_default().into_iter().take(256)
                {
                    out.anims.push(AnimPatch {
                        obj_id,
                        anim_idx,
                        rate: rate.is_finite().then_some((rate as f32).clamp(-100.0, 100.0)),
                        blend: blend.is_finite().then_some((blend as f32).clamp(0.0, 10.0)),
                        visible: Some(visible),
                        additive: Some(additive),
                        playing,
                        reset,
                    });
                }
            }

            Ok(())
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::Cmd;

    fn load_ws(wid: &str) -> Option<(Scene, Assets)> {
        let dir = crate::ctl::workshop().unwrap_or_default().join(wid);
        let we = crate::ctl::assets().unwrap_or_default();
        if !dir.exists() {
            return None;
        }
        let a = Assets::open(&dir, we.exists().then_some(we)).ok()?;
        let sc = scene::load(&a).ok()?;
        Some((sc, a))
    }

    fn fixture(tag: &str, objects: serde_json::Value) -> (Scene, Assets) {
        fixture_with(tag, &[], objects)
    }

    fn fixture_with(tag: &str, files: &[(&str, &str)], objects: serde_json::Value) -> (Scene, Assets) {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_script_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (path, text) in files {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        std::fs::write(dir.join("project.json"), r#"{"type": "scene", "file": "scene.json"}"#).unwrap();
        std::fs::write(dir.join("scene.json"), serde_json::json!({"general": {}, "objects": objects}).to_string()).unwrap();
        let a = Assets::open(&dir, None).unwrap();
        let sc = scene::load(&a).unwrap();
        (sc, a)
    }

    fn js<T: for<'js> rquickjs::FromJs<'js>>(rt: &ScriptRuntime, code: &str) -> T {
        rt.ctx.with(|ctx| ctx.eval(code)).unwrap()
    }

    #[test]
    fn timers_return_a_cancel_function() {
        let (sc, a) = fixture("timers", serde_json::json!([{"id": 1, "name": "t", "text": {"value": "x", "script": "
            export function init(v) {
                shared.n = 0;
                engine.setTimeout(() => { shared.n += 1; }, 10)();
                engine.setInterval(() => { shared.n += 10; }, 10)();
                let late;
                engine.setTimeout(() => { late(); }, 10);
                late = engine.setTimeout(() => { shared.n += 1000; }, 10);
                engine.setTimeout(() => { shared.n += 100; }, 10);
                shared.noDelay = engine.setInterval(() => {});
                return v;
            }"}}]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        rt.tick(1.0, 1.0);
        assert_eq!(js::<i32>(&rt, "shared.n"), 100);
        assert!(js::<bool>(&rt, "shared.noDelay === null"));
    }

    #[test]
    fn only_solid_layers_take_cursor_events() {
        let (sc, a) = fixture("solid", serde_json::json!([
            {"id": 1, "name": "a", "text": {"value": "x", "script": "export function cursorClick() {}\nexport function update(v) { thisLayer.solid = !shared.hide; return v; }"}},
            {"id": 2, "name": "b", "solid": false, "text": {"value": "y", "script": "export function cursorClick() {}"}}
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert!(!rt.takes_cursor(2));
        assert!(!rt.takes_cursor(2));
        assert_eq!(rt.cursor_ids, HashSet::from([1, 2]));
        js::<bool>(&rt, "shared.hide = true");
        rt.tick(0.1, 0.1);
        assert!(!rt.takes_cursor(1));
        js::<bool>(&rt, "thisScene.getLayer('b').solid = true");
        rt.tick(0.2, 0.1);
        assert!(rt.takes_cursor(2));
    }

    #[test]
    fn enumerated_layers_come_in_scene_order_and_their_writes_reach_the_renderer() {
        let (sc, a) = fixture("enum", serde_json::json!([
            {"id": 9, "name": "first", "text": {"value": "x", "script": "
                let all;
                export function init(v) { all = thisScene.enumerateLayers(); shared.names = all.map(l => l.name).join(); return v; }
                export function update(v) { if (shared.go) { all[1].alpha = 0.25; all[1].scale = new Vec3(1, 2, 1); } return v; }"}},
            {"id": 5, "name": "second", "alpha": 0.5, "origin": "3 4 0", "text": {"value": "y"}},
            {"id": 7, "name": "third", "text": {"value": "z"}}
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert_eq!(js::<String>(&rt, "shared.names"), "first,second,third");
        let ids = |p: &ScriptPatch| p.layers.iter().map(|l| l.id).collect::<Vec<_>>();
        assert_eq!(ids(&rt.tick(0.1, 0.1)), vec![9], "listing layers alone costs no patches");
        js::<bool>(&rt, "shared.go = true");
        let p = rt.tick(0.2, 0.1);
        assert_eq!(ids(&p), vec![9, 5]);
        let l = &p.layers[1];
        assert_eq!((l.alpha, l.scale, l.origin, l.visible), (0.25, [1.0, 2.0, 1.0], [3.0, 4.0, 0.0], true));
        assert!(js::<bool>(&rt, "thisScene.enumerateLayers()[1] === thisScene.getLayer('second') && thisScene.getLayer('second').alpha === 0.25"));
    }

    #[test]
    fn this_object_of_a_constant_script_is_the_material() {
        let (sc, a) = fixture_with("material", &[
            ("effects/t/effect.json", r#"{"passes": [{"material": "materials/t.json"}]}"#),
            ("materials/t.json", r#"{"passes": [{"shader": "t", "constantshadervalues": {"Alpha": 0.9}}]}"#),
            ("models/i.json", r#"{"material": "materials/t.json"}"#),
        ], serde_json::json!([{"id": 1, "name": "i", "image": "models/i.json", "size": "8 8", "effects": [{"file": "effects/t/effect.json", "passes": [{"constantshadervalues": {
            "alpha": 0.5,
            "color": {"value": "1 0 0", "script": "
                export function init(v) { shared.s = c => [c.x, c.y, c.z].join(' '); shared.seen = [shared.s(thisObject.color), thisObject.alpha, thisObject === thisLayer, typeof thisObject.nope].join('|'); }
                export function update(v) { shared.value = shared.s(v); if (shared.go) { thisObject.color = new Vec3(0, 1, 0); thisObject.Alpha = 0.25; thisObject.speed = 3; shared.go = false; } }"}
        }}]}]}]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert_eq!(js::<String>(&rt, "shared.seen"), "1 0 0|0.5|false|undefined");
        rt.tick(0.1, 0.1);
        js::<bool>(&rt, "shared.go = true");
        let p = rt.tick(0.2, 0.1);
        let mut got: Vec<_> = p.fx.iter().map(|f| (f.obj_id, f.fx_idx, f.pass_idx, f.name.to_lowercase(), f.vals, f.len)).collect();
        got.sort_by(|a, b| a.3.cmp(&b.3));
        assert_eq!(got, vec![
            (1, 0, 0, "alpha".into(), [0.25, 0.0, 0.0, 0.0], 1),
            (1, 0, 0, "color".into(), [0.0, 1.0, 0.0, 0.0], 3),
            (1, 0, 0, "speed".into(), [3.0, 0.0, 0.0, 0.0], 1),
        ]);
        assert!(p.layers.iter().all(|l| l.color == [1.0; 3]), "the layer keeps its color");
        rt.tick(0.3, 0.1);
        assert_eq!(js::<String>(&rt, "shared.value"), "0 1 0", "update() gets the written value");
    }

    #[test]
    fn particle_instance_overrides_take_scripts_and_timelines() {
        let fade = serde_json::json!({"c0": [{"frame": 0, "value": 0}, {"frame": 10, "value": 1}], "options": {"fps": 10, "length": 10, "mode": "single"}});
        let (sc, a) = fixture_with("instance", &[("particles/p.json", "{}")], serde_json::json!([
            {"id": 1, "name": "p", "particle": "particles/p.json", "instanceoverride": {"id": 2, "size": 1.5,
                "alpha": {"value": 0.5, "script": "
                    export function init(v) { shared.seen = [v, thisObject.alpha, thisObject.size, thisObject.rate, thisLayer.instance.size].join(); return v; }
                    export function update(v) { return engine.runtime > 4 ? 0.25 : 1; }"}}},
            {"id": 3, "name": "q", "particle": "particles/p.json", "instanceoverride": {"alpha": {"value": 1, "animation": fade}}},
            {"id": 4, "name": "w", "text": {"value": "x", "script": "export function update(v) { if (engine.runtime > 4) thisScene.getLayer('q').instance.colorn = new Vec3(1, 0, 0); return v; }"}}
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert_eq!(js::<String>(&rt, "shared.seen"), "0.5,0.5,1.5,1,1.5");
        let inst = |p: &ScriptPatch| p.fx.iter().map(|f| { assert_eq!((f.fx_idx, f.pass_idx), (scene::INSTANCE_PASS, 0)); (f.obj_id, f.name.clone(), f.vals[0], f.len) }).collect::<Vec<_>>();
        assert_eq!(inst(&rt.tick(1.0, 0.1)), vec![(1, "alpha".into(), 1.0, 1)]);
        assert_eq!(inst(&rt.tick(5.0, 0.1)), vec![(1, "alpha".into(), 0.25, 1), (3, "colorn".into(), 1.0, 3)]);
        let mut player = Player::new(&sc.timelines, &sc.all_layers).unwrap();
        let vals = player.advance(0.5);
        let p = player.patch(&vals);
        assert_eq!(inst(&p), vec![(3, "alpha".into(), vals[0].1[0], 1)]);
        assert!(vals[0].1[0] > 0.0 && vals[0].1[0] < 1.0);
    }

    #[test]
    fn material_constant_scripts_of_a_model_reach_its_own_pass() {
        let (sc, a) = fixture_with("ownmat", &[], serde_json::json!([{"id": 1, "name": "t", "text": {"value": "x"}}]));
        let mut sc = sc;
        sc.scripts.push(crate::scene::ScriptBinding {
            target: ScriptTarget::FxConst { obj_id: 1, fx_idx: scene::MATERIAL_PASS, pass_idx: 0, name: "glow".into() },
            initial: ScriptVal::Num(1.0),
            source: "export function update(v) { return 2; }".into(),
            props: serde_json::Value::Null,
        });
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert_eq!(rt.tick(0.1, 0.1).fx.iter().map(|f| f.fx_idx).collect::<Vec<_>>(), vec![scene::MATERIAL_PASS]);
    }

    #[test]
    fn texture_animation_reports_frames_and_runs_its_own_clock() {
        let (sc, a) = fixture("texanim", serde_json::json!([{"id": 1, "name": "s", "text": {"value": "x", "script": "export function init(v) { shared.ta = thisLayer.getTextureAnimation(); return v; }"}}]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        rt.set_tex_frames(&[(1, vec![0.1; 4])]);
        let frame = |rt: &mut ScriptRuntime, t: f32, dt: f32| rt.tick(t, dt).layers.iter().find(|l| l.id == 1).expect("layer 1 patched").tex_frame;
        assert_eq!(frame(&mut rt, 0.25, 0.05), None, "on the shared texture timer");
        assert_eq!(js::<i32>(&rt, "shared.ta.frameCount"), 4);
        assert!((js::<f64>(&rt, "shared.ta.duration") - 0.4).abs() < 1e-6);
        assert_eq!(js::<i32>(&rt, "shared.ta.getFrame()"), 2);
        assert!(js::<bool>(&rt, "shared.ta.rate = 2, shared.ta.isPlaying()"));
        assert_eq!(frame(&mut rt, 0.30, 0.05), Some(3), "rate 2 leaves the shared timer and runs twice as fast");
        js::<bool>(&rt, "shared.ta.pause(), true");
        assert_eq!(frame(&mut rt, 0.40, 0.10), Some(3));
        assert!(!js::<bool>(&rt, "shared.ta.isPlaying()"));
        js::<bool>(&rt, "shared.ta.stop(), true");
        assert_eq!(frame(&mut rt, 0.45, 0.05), Some(0));
        js::<bool>(&rt, "shared.ta.play(), true");
        assert_eq!(frame(&mut rt, 0.55, 0.10), Some(2));
        js::<bool>(&rt, "shared.ta.setFrame(1), true");
        assert_eq!(js::<i32>(&rt, "shared.ta.getFrame()"), 1);
        js::<bool>(&rt, "shared.ta.join(), true");
        assert_eq!(frame(&mut rt, 0.65, 0.10), None);
        assert_eq!(js::<i32>(&rt, "shared.ta.getFrame()"), 2);
    }

    #[test]
    fn get_animation_finds_timelines_and_drives_them() {
        let tl = |v: serde_json::Value, opts: serde_json::Value, script: Option<&str>| {
            let mut j = serde_json::json!({"animation": {"c0": [{"frame": 0, "value": 0}, {"frame": 10, "value": 1}], "options": opts}, "value": v});
            if let Some(s) = script {
                j["script"] = s.into();
            }
            j
        };
        let script = "export function init(v) { shared.a = thisObject.getAnimation(); shared.s = thisLayer.getAnimation('scale'); shared.f = thisScene.getAnimation('fade'); shared.none = thisLayer.getAnimation('nope'); return v; }\nexport function update(v) { shared.seen = v; return v; }";
        let (sc, a) = fixture("getanim", serde_json::json!([
            {"id": 1, "name": "a", "text": {"value": "x"}, "alpha": tl(0.5.into(), serde_json::json!({"fps": 10, "length": 10, "mode": "single", "startpaused": true, "name": "fade"}), Some(script)),
                "scale": tl("1 1 1".into(), serde_json::json!({"fps": 10, "length": 10, "parent": {"key": "alpha"}}), None)},
            {"id": 2, "name": "b", "text": {"value": "y"}, "origin": tl("0 0 0".into(), serde_json::json!({"fps": 10, "length": 10}), None)}
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let mut player = crate::timeline::Player::new(&sc.timelines, &sc.all_layers).unwrap();
        assert!(js::<bool>(&rt, "shared.a !== null && shared.a === shared.f && shared.a === shared.s && shared.none === null"));
        assert!(js::<bool>(&rt, "shared.a.fps === 10 && shared.a.frameCount === 10 && shared.a.duration === 1 && shared.a.name === 'fade' && !shared.a.isPlaying()"));

        js::<bool>(&rt, "shared.a.play(), shared.a.setFrame(5), shared.a.rate = 2, true");
        let p = rt.tick(0.0, 0.0);
        assert_eq!(p.timeline, vec![(0, Cmd::Play), (0, Cmd::Frame(5.0)), (0, Cmd::Rate(2.0))]);
        for &(i, c) in &p.timeline {
            player.command(i, c);
        }
        let vals = player.advance(0.1);
        let mut tp = player.patch(&vals);
        rt.sync_timelines(&player, &vals, &mut tp);
        assert_eq!(tp.layers.iter().map(|l| l.id).collect::<Vec<_>>(), vec![2], "the script's layer takes its timeline values through JS");
        let p = rt.tick(0.1, 0.1);
        let want = vals[0].1[0];
        assert!((js::<f64>(&rt, "shared.seen") as f32 - want).abs() < 1e-5, "update() sees the timeline value {want}");
        assert!((p.layers.iter().find(|l| l.id == 1).unwrap().alpha - want).abs() < 1e-5);
        assert!((js::<f64>(&rt, "shared.a.getFrame()") - 7.0).abs() < 1e-4 && js::<bool>(&rt, "shared.a.isPlaying()"));
    }

    #[test]
    fn album_cover_change_restarts_its_fade_timeline() {
        let Some((sc, a)) = load_ws("3451208575") else { return };
        let multiply: Vec<usize> = sc.timelines.iter().enumerate().filter(|(_, t)| matches!(&t.target, ScriptTarget::FxConst { name, .. } if name == "multiply")).map(|(i, _)| i).collect();
        assert_eq!(multiply.len(), 4);
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        rt.tick(0.0, 0.0);
        rt.media(&MediaEvent::Thumbnail { primary: [1.0; 3], secondary: [0.0; 3], tertiary: [0.0; 3] });
        let cmds = rt.tick(0.1, 0.1).timeline;
        let want: Vec<(usize, Cmd)> = multiply.iter().flat_map(|&i| [(i, Cmd::Stop), (i, Cmd::Play)]).collect();
        let mut got = cmds.clone();
        got.sort_by_key(|c| c.0);
        assert_eq!(got, want);
    }

    #[test]
    fn persona_outline_animation_stops_on_its_last_frame() {
        let Some((sc, a)) = load_ws("2955378002") else { return };
        let mut rt = ScriptRuntime::new(&sc, &a).expect("2955378002");
        let outline = js::<i64>(&rt, "thisScene.getLayer('playeroutlineanim').id");
        rt.set_tex_frames(&[(outline, vec![1.0 / 30.0; 20])]);
        let mut shown = None;
        for i in 1..=40 {
            shown = rt.tick(i as f32 / 30.0 + 0.001, 1.0 / 30.0).layers.iter().find(|l| l.id == outline).and_then(|l| l.tex_frame);
        }
        assert_eq!(shown, Some(0));
        assert!(!js::<bool>(&rt, "thisScene.getLayer('playeroutlineanim').getTextureAnimation().isPlaying()"));
    }

    #[test]
    fn persona_hidden_player_buttons_stop_taking_cursor_events() {
        let Some((sc, a)) = load_ws("2955378002") else { return };
        let mut rt = ScriptRuntime::new(&sc, &a).expect("2955378002");
        let (skip, back, play) = (2442, 2454, 2377);
        assert!([skip, back, play].iter().all(|&id| rt.takes_cursor(id)));
        js::<bool>(&rt, "shared.enablePlayer = false");
        for i in 1..=60 {
            rt.tick(i as f32 * 0.05, 0.05);
        }
        assert!(js::<bool>(&rt, "!thisScene.getLayer('playerplay').visible"));
        assert!(![skip, back, play].iter().any(|&id| rt.takes_cursor(id)));
    }

    #[test]
    fn clock_and_date_scripts_evaluate_live() {
        for wid in ["2818536820", "3701356561", "3740847613", "3451208575"] {
            let Some((sc, a)) = load_ws(wid) else { continue };
            assert!(!sc.scripts.is_empty(), "{wid} should collect scripts");
            let mut rt = ScriptRuntime::new(&sc, &a).unwrap_or_else(|e| panic!("{wid}: {e}"));
            let patch = rt.tick(0.1, 0.016);
            let texts: Vec<&str> = patch.layers.iter().filter_map(|l| l.text.as_deref()).collect();
            assert!(!texts.is_empty(), "{wid} produced no script text updates");
            assert!(!texts.iter().any(|t| *t == "<Date>"), "{wid} left <Date> placeholder: {texts:?}");
        }
        // 3803482159 disables its clock/date texts via user setting dateandclock=false
        if let Some((sc, _)) = load_ws("3803482159") {
            assert!(sc.scripts.is_empty());
        }
    }

    #[test]
    fn persona5_all_scripts_init_and_tick() {
        let Some((sc, a)) = load_ws("2955378002") else { return };
        assert!(sc.scripts.len() > 1000);
        let mut rt = ScriptRuntime::new(&sc, &a).expect("2955378002 scripts");
        let patch = rt.tick(1.0, 0.016);
        assert!(!patch.layers.is_empty());
        assert!(!patch.fx.is_empty() || patch.layers.iter().any(|l| l.text.is_some()));
        let text_count = sc.layers.iter().filter(|l| matches!(l, Layer::Text(_))).count();
        assert!(text_count >= 5);
    }

    #[test]
    fn cursor_drag_moves_a_persona_layer() {
        let Some((sc, a)) = load_ws("2955378002") else { return };
        let mut rt = ScriptRuntime::new(&sc, &a).expect("2955378002");
        assert!(rt.cursor_ids.contains(&2215), "{:?}", rt.cursor_ids);
        rt.cursor([0.0, 0.0], [0.0; 2], true, &[("cursorDown", 2215, [0.0; 2])]);
        rt.cursor([100.0, 50.0], [0.0; 2], true, &[("cursorMove", 2215, [0.0; 2])]);
        let p = rt.tick(1.0, 0.016);
        let o = p.layers.iter().find(|l| l.id == 2215).expect("2215 patched").origin;
        assert!((o[0] - 147.4).abs() < 0.1 && (o[1] + 355.5).abs() < 0.1, "{o:?}");
    }

    #[test]
    fn init_runs_before_apply_user_properties() {
        let Some((sc, a)) = load_ws("2955378002") else { return };
        let rt = ScriptRuntime::new(&sc, &a).expect("2955378002");
        let on: bool = rt.ctx.with(|ctx| ctx.eval("shared.enablePlayer === true")).unwrap();
        assert!(on, "applyUserProperties threw because init had not defined shared.playTrack yet");
    }

    #[test]
    fn scripts_show_and_hide_effects() {
        let Some((sc, a)) = load_ws("3451208575") else { return };
        let fx0 = sc.layers.iter().find_map(|l| match l { Layer::Image(i) if i.id == 460 => i.effects.first().map(|e| e.visible), _ => None });
        assert_eq!(fx0, Some(Some(false)));
        let mut rt = ScriptRuntime::new(&sc, &a).expect("3451208575");
        let _ = rt.tick(0.0, 0.0);
        rt.media(&MediaEvent::Thumbnail { primary: [1.0; 3], secondary: [0.0; 3], tertiary: [0.0; 3] });
        let p = rt.tick(0.1, 0.1);
        assert!(p.fx_vis.contains(&(460, 0, true)), "{:?}", p.fx_vis);
        assert!(p.fx_vis.contains(&(460, 1, true)), "{:?}", p.fx_vis);
        assert!(rt.tick(1.2, 1.1).fx_vis.contains(&(460, 1, false)));
        rt.media(&MediaEvent::Thumbnail { primary: [0.0; 3], secondary: [1.0; 3], tertiary: [1.0; 3] });
        let p = rt.tick(1.3, 0.1);
        assert!(p.fx_vis.contains(&(460, 1, true)), "second cover change: {:?}", p.fx_vis);
    }

    #[test]
    fn get_effect_by_name_toggles_that_effect() {
        let Some((sc, a)) = load_ws("3566437475") else { return };
        let fx = sc.layers.iter().find_map(|l| match l { Layer::Image(i) if i.id == 1355 => i.effects.first().map(|e| (e.name.clone(), e.visible)), _ => None });
        assert_eq!(fx, Some(("Shake_Glitch_3".into(), Some(true))));
        let mut rt = ScriptRuntime::new(&sc, &a).expect("3566437475");
        let seen: Vec<_> = (0..300).flat_map(|i| rt.tick(i as f32 * 0.1, 0.1).fx_vis).collect();
        assert!(seen.contains(&(1355, 0, true)) && seen.contains(&(1355, 0, false)), "{seen:?}");
    }

    #[test]
    fn non_boolean_script_results_leave_effect_visibility_alone() {
        let Some((sc, a)) = load_ws("3740847613") else { return };
        let mut rt = ScriptRuntime::new(&sc, &a).expect("3740847613");
        let mut seen = rt.tick(0.0, 0.0).fx_vis;
        seen.extend(rt.tick(0.1, 0.1).fx_vis);
        assert!(!seen.iter().any(|v| v.0 == 17), "{seen:?}");
    }

    #[test]
    fn media_events_reach_persona_player() {
        let Some((sc, a)) = load_ws("2955378002") else { return };
        let mut rt = ScriptRuntime::new(&sc, &a).expect("2955378002");
        assert!(rt.uses_media);
        rt.media(&MediaEvent::Playback(1));
        let on: bool = rt.ctx.with(|ctx| ctx.eval("shared.mediaSesPlaying === true && shared.mediaState === MediaPlaybackEvent.PLAYBACK_PLAYING")).unwrap();
        assert!(on);
    }

    #[test]
    fn scripts_drive_sound_layers() {
        let Some((sc, a)) = load_ws("2955378002") else { return };
        let mut rt = ScriptRuntime::new(&sc, &a).expect("2955378002");
        let _ = rt.tick(0.0, 0.0);
        let id: i64 = rt.ctx.with(|ctx| ctx.eval("const d = thisScene.getLayer('dial.wav'); d.volume = 0.3; d.play(); d.id")).unwrap();
        let playing = |rt: &ScriptRuntime| -> bool { rt.ctx.with(|ctx| ctx.eval("thisScene.getLayer('dial.wav').isPlaying()")).unwrap() };
        assert!(playing(&rt));
        assert!(rt.tick(0.1, 0.1).sounds.contains(&(id, SoundCmd::Play(Some(0.3)))));
        rt.sounds_ended(&[id]);
        assert!(!playing(&rt));
        let _: () = rt.ctx.with(|ctx| ctx.eval("thisScene.getLayer('dial.wav').pause()")).unwrap();
        assert_eq!(rt.tick(0.2, 0.1).sounds, vec![(id, SoundCmd::Pause)]);
    }

    #[test]
    fn unused_script_val_helper() {
        assert!(matches!(ScriptVal::Str, ScriptVal::Str));
    }

    #[test]
    fn take_layer_props_take_lights_take_mat_states_are_capped() {
        let mut patch = ScriptPatch::default();
        let props = (0..MAX_LAYER_PROPS + 32)
            .map(|id| format!(r#"[{id},"sprite",{{"size":1}},[{}]]"#, "\"size\""))
            .collect::<Vec<_>>()
            .join(",");
        take_layer_props(&format!("[{props}]"), &mut patch);
        assert_eq!(patch.sprites.len(), MAX_LAYER_PROPS);

        patch = ScriptPatch::default();
        let lights = (0..MAX_LIGHTS + 32)
            .map(|id| format!(r#"{{"id":{id}}}"#))
            .collect::<Vec<_>>()
            .join(",");
        take_lights(&format!("[{lights}]"), &mut patch);
        assert_eq!(patch.lights.len(), MAX_LIGHTS);

        patch = ScriptPatch::default();
        let states = (0..MAX_MAT_STATES + 32)
            .map(|id| format!(r#"[{id},0,0,"normal","enabled","enabled","enabled","normal"]"#))
            .collect::<Vec<_>>()
            .join(",");
        take_mat_states(&format!("[{states}]"), &mut patch);
        assert_eq!(patch.material_states.len(), MAX_MAT_STATES);
    }

    #[test]
    fn set_audio_updates_registered_buffers() {
        let Some((sc, a)) = load_ws("2955378002") else { return };
        let mut rt = ScriptRuntime::new(&sc, &a).expect("2955378002");
        assert!(rt.has_audio_buffers());
        let mut sp = Spectrum::default();
        sp.l16[0] = 0.8;
        sp.r16[0] = 0.4;
        rt.set_audio(&sp);
        let avg0: f32 = rt.ctx.with(|ctx| ctx.eval("globalThis.__audioCache['16'].average[0]")).unwrap();
        assert!((avg0 - 0.6).abs() < 1e-4, "expected 0.6, got {avg0}");
    }

    #[test]
    fn user_props_populate_engine_user_properties() {
        let dir = crate::ctl::workshop().unwrap_or_default().join("2818536820");
        let global = crate::ctl::assets().unwrap_or_default();
        if !dir.join("scene.pkg").exists() || !global.exists() {
            return;
        }
        let a = Assets::open(&dir, Some(global)).unwrap();
        let mut ov = std::collections::HashMap::new();
        ov.insert("use24hclock".into(), serde_json::json!(true));
        let sc = crate::scene::load_with_props(&a, &ov, Default::default()).unwrap();
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        let val: bool = rt.ctx.with(|ctx| ctx.eval("Boolean(engine.userProperties.use24hclock)")).unwrap();
        assert!(val);
    }

    #[test]
    fn scripts_see_layer_angles_in_degrees() {
        let global = crate::ctl::assets().unwrap_or_default();
        if !global.exists() {
            return;
        }
        let dir = std::env::temp_dir().join("rust_lwpe_script_degrees");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::create_dir_all(dir.join("materials")).unwrap();
        std::fs::write(dir.join("models/m.mdl"), crate::mdl::static_mdl_bytes("materials/m.json")).unwrap();
        std::fs::write(dir.join("materials/m.json"), r#"{"passes":[{"shader":"generic4"}]}"#).unwrap();
        std::fs::write(
            dir.join("scene.json"),
            r#"{"objects":[{"id":1,"name":"ball","model":"models/m.mdl","perspective":true,"angles":{"script":"export function update(v){ v.y = v.z + 90; return v; }","value":"0 0 1.5707964"}}]}"#,
        )
        .unwrap();
        let a = Assets::open(&dir, Some(global)).unwrap();
        let sc = crate::scene::load(&a).unwrap();
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let patch = rt.tick(0.0, 0.016);
        let _ = std::fs::remove_dir_all(&dir);
        let l = patch.layers.iter().find(|l| l.id == 1).expect("angles patch");
        assert!((l.angles[1] - std::f32::consts::PI).abs() < 1e-4 && (l.angles[2] - std::f32::consts::FRAC_PI_2).abs() < 1e-4, "{:?}", l.angles);
    }

    /// A scene laid out like 3860990311: no orthogonalprojection, a top-level camera, and a bare transform object carrying the camera script.
    fn camera_scene(tag: &str, script: &str) -> (Scene, Assets) {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_script_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("project.json"), r#"{"type": "scene", "file": "scene.json"}"#).unwrap();
        let doc = serde_json::json!({
            "camera": {"center": "0 0 -1", "eye": "0 0 0", "up": "0 1 0"},
            "general": {"fov": 73.650589, "nearz": 0.050000001, "farz": 5000.0, "clearcolor": "0.45 0.62 0.8", "camerashake": false},
            "objects": [{"id": 999, "name": "Câmera", "origin": "0 0 0", "scale": {"script": script, "value": "1 1 1"}, "solid": true}]
        });
        std::fs::write(dir.join("scene.json"), doc.to_string()).unwrap();
        let a = Assets::open(&dir, None).unwrap();
        let sc = scene::load(&a).unwrap();
        (sc, a)
    }

    #[test]
    fn camera_transforms_seed_from_the_scene_and_scripts_move_the_camera() {
        let script = "'use strict';
let asp = 0;
export function update(v) {
  const m = input.cursorScreenPosition, R = engine.screenResolution;
  if (R.x > 0 && R.y > 0 && R.x / R.y !== asp) { asp = R.x / R.y; thisScene.fov = 2 * Math.atan(Math.min(0.72789, 1.31733 / asp)) * 180 / Math.PI; }
  const T = thisScene.getCameraTransforms();
  shared.before = [T.eye.x, T.eye.y, T.eye.z, T.center.z, T.up.y, T.zoom];
  T.eye = new Vec3(m.x / R.x, 2, 10); T.center = new Vec3(0, 2, 0); T.up = new Vec3(0, 1, 0);
  shared.ok = thisScene.setCameraTransforms(T);
  return v;
}";
        let (sc, a) = camera_scene("camera_move", script);
        assert!(sc.scripts.iter().any(|b| b.target == ScriptTarget::Scale(999)), "a bare transform object's script runs");
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert!(rt.reads_input);
        assert!(js::<bool>(&rt, "engine.canvasSize.x === 0 && engine.canvasSize.y === 0"), "a 3D scene has no 2D canvas");
        assert!(js::<bool>(&rt, "(() => { const t = thisScene.getCameraTransforms(); return t.eye instanceof Vec3 && t.eye.x === 0 && t.eye.z === 0 && t.center.z === -1 && t.up.y === 1 && t.zoom === 1; })()"));
        assert!(js::<bool>(&rt, "Math.abs(thisScene.fov - 73.650589) < 1e-4"));
        assert!(js::<bool>(&rt, "(() => { thisScene.getCameraTransforms().eye.x = 5; return thisScene.getCameraTransforms().eye.x === 0; })()"), "copies, not the camera itself");

        rt.set_screen([2560.0, 1080.0]);
        rt.cursor([0.0; 2], [1280.0, 540.0], false, &[]);
        let p = rt.tick(0.0, 0.016);
        assert!(js::<bool>(&rt, "shared.ok === true && shared.before[0] === 0 && shared.before[3] === -1 && shared.before[5] === 1"));
        assert_eq!(p.camera, Some(scene::Camera { eye: [0.5, 2.0, 10.0], center: [0.0, 2.0, 0.0], up: [0.0, 1.0, 0.0] }));
        let want = 2.0 * 0.72789f64.min(1.31733 / (2560.0 / 1080.0)).atan().to_degrees();
        assert!((p.fov.unwrap() as f64 - want).abs() < 1e-3, "{:?} vs {want}", p.fov);

        // the next frame reads back what it set; an unchanged fov sends nothing
        let p = rt.tick(0.016, 0.016);
        assert!(js::<bool>(&rt, "shared.before[0] === 0.5 && shared.before[1] === 2 && shared.before[2] === 10"));
        assert_eq!(p.fov, None);
        assert!(p.camera.is_some());
        let _ = std::fs::remove_dir_all(a.dir.clone());
    }

    #[test]
    fn set_camera_transforms_rejects_broken_cameras_and_fov_stays_in_range() {
        let (sc, a) = camera_scene("camera_reject", "export function update(v) { return v; }");
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert!(!rt.reads_input);
        for bad in [
            "null",
            "42",
            "{}",
            "{ eye: new Vec3(0, 0, 0), center: new Vec3(0, 0, -1) }",
            "{ eye: new Vec3(1, 2, 3), center: new Vec3(1, 2, 3), up: new Vec3(0, 1, 0) }",
            "{ eye: new Vec3(0, 0, 0), center: new Vec3(0, 0, -1), up: new Vec3(0, 0, 3) }",
            "{ eye: new Vec3(0, 0, 0), center: new Vec3(0, 0, -1), up: new Vec3(0, 0, 0) }",
            "{ eye: { x: NaN, y: 0, z: 0 }, center: new Vec3(0, 0, -1), up: new Vec3(0, 1, 0) }",
            "{ eye: { x: Infinity, y: 0, z: 0 }, center: new Vec3(0, 0, -1), up: new Vec3(0, 1, 0) }",
            "{ eye: { x: '1', y: 0, z: 0 }, center: new Vec3(0, 0, -1), up: new Vec3(0, 1, 0) }",
            "{ eye: { x: 1e30, y: 0, z: 0 }, center: new Vec3(0, 0, -1), up: new Vec3(0, 1, 0) }",
        ] {
            assert!(js::<bool>(&rt, &format!("thisScene.setCameraTransforms({bad}) === false")), "{bad}");
        }
        assert!(js::<bool>(&rt, "thisScene.getCameraTransforms().center.z === -1"), "a rejected camera changes nothing");
        let p = rt.tick(0.0, 0.016);
        assert_eq!((p.camera, p.fov), (None, None));

        for (v, want) in [("NaN", None), ("'wide'", None), ("500", Some(179.0)), ("0", Some(1.0)), ("1", None), ("'60'", Some(60.0))] {
            assert!(js::<bool>(&rt, &format!("(thisScene.fov = {v}, true)")));
            assert_eq!(rt.tick(0.0, 0.016).fov, want, "fov = {v}");
        }
        assert!(js::<bool>(&rt, "thisScene.fov === 60"));

        // a valid camera goes through, zoom included for scripts that read it back
        assert!(js::<bool>(&rt, "thisScene.setCameraTransforms({ eye: new Vec3(1, 2, 3), center: new Vec3(1, 2, 0), up: new Vec3(0.1, 1, 0), zoom: 2 })"));
        assert!(js::<bool>(&rt, "thisScene.getCameraTransforms().zoom === 2"));
        assert_eq!(rt.tick(0.0, 0.016).camera, Some(scene::Camera { eye: [1.0, 2.0, 3.0], center: [1.0, 2.0, 0.0], up: [0.1, 1.0, 0.0] }));
        let _ = std::fs::remove_dir_all(a.dir.clone());
    }

    #[test]
    fn screen_resolution_follows_the_render_area_and_2d_scenes_keep_their_canvas() {
        let (sc, a) = camera_scene("camera_screen", "export function update(v) { return v; }");
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert!(js::<bool>(&rt, "engine.screenResolution.x === 1920 && engine.screenResolution.y === 1080"));
        rt.set_screen([1280.0, 1024.0]);
        assert!(js::<bool>(&rt, "engine.screenResolution.x === 1280 && engine.screenResolution.y === 1024"));
        rt.set_screen([f32::NAN, 0.0]);
        assert!(js::<bool>(&rt, "engine.screenResolution.x === 1280"), "a broken size is ignored");
        let _ = std::fs::remove_dir_all(a.dir.clone());

        // like 3437487219: a 2D scene that also saves a camera keeps its canvas and shows scripts that camera
        let (mut sc, a) = fixture("camera_2d", serde_json::json!([]));
        (sc.ortho, sc.width, sc.height) = (true, 3840.0, 2160.0);
        sc.camera = Some(scene::Camera { eye: [-783.5, -454.25, 0.0], center: [-783.5, -454.25, -1.0], up: [0.0, 1.0, 0.0] });
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert!(js::<bool>(&rt, "engine.canvasSize.x === 3840 && engine.canvasSize.y === 2160"));
        assert!(js::<bool>(&rt, "(() => { const t = thisScene.getCameraTransforms(); return t.eye.x === -783.5 && t.eye.y === -454.25 && t.center.z === -1; })()"));
        let _ = std::fs::remove_dir_all(a.dir.clone());
    }

    #[test]
    fn engine_environment_and_resolution_helpers() {
        let anim = serde_json::json!({"c0": [{"frame": 0, "value": 0}, {"frame": 10, "value": 1}], "options": {"fps": 10, "length": 10}});
        let (mut sc, a) = fixture("engine_core", serde_json::json!([
            {
                "id": 1,
                "name": "probe",
                "alpha": {"value": 1.0, "animation": anim, "script": "
                    export function init(v) {
                        shared.thisLayerValid = engine.isObjectValid(thisLayer);
                        shared.thisObjValid = engine.isObjectValid(thisObject);
                        shared.animValid = engine.isObjectValid(thisObject.getAnimation());
                        shared.texAnimValid = engine.isObjectValid(thisLayer.getTextureAnimation());
                        return v;
                    }"
                },
                "text": {"value": "x"}
            }
        ]));
        sc.width = 1920.0;
        sc.height = 1080.0;
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert!(js::<bool>(&rt, "engine.isRunningInEditor() === false"));
        assert!(js::<bool>(&rt, "engine.isWallpaper() === true"));
        assert!(js::<bool>(&rt, "engine.isDesktopDevice() === true"));
        assert!(js::<bool>(&rt, "engine.isMobileDevice() === false"));
        assert!(js::<bool>(&rt, "engine.screenResolution instanceof Vec2 && engine.screenResolution.x === 1920 && engine.screenResolution.y === 1080"));
        assert!(js::<bool>(&rt, "engine.isLandscape() === true && engine.isPortrait() === false"));
        assert!(js::<bool>(&rt, "shared.thisLayerValid && shared.thisObjValid && shared.animValid && shared.texAnimValid"));
        assert!(js::<bool>(&rt, "engine.isObjectValid(thisScene) && engine.isObjectValid(thisScene.getLayer('probe')) && engine.isObjectValid(thisScene.enumerateLayers()[0])"));
        assert!(js::<bool>(&rt, "!engine.isObjectValid(null) && !engine.isObjectValid(undefined) && !engine.isObjectValid(42) && !engine.isObjectValid('probe')"));
        assert!(js::<bool>(&rt, "!engine.isObjectValid({}) && !engine.isObjectValid({ id: 1 }) && !engine.isObjectValid(new Vec3(1, 2, 3))"));
        assert!(js::<bool>(&rt, "!engine.isObjectValid(thisScene.createLayer()) && !engine.isObjectValid(thisScene.getLayer('probe').getEffect('missing'))"));

        sc.width = 1080.0;
        sc.height = 1920.0;
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert!(js::<bool>(&rt, "engine.screenResolution.x === 1080 && engine.screenResolution.y === 1920"));
        assert!(js::<bool>(&rt, "engine.isPortrait() === true && engine.isLandscape() === false"));

        sc.width = 1080.0;
        sc.height = 1080.0;
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert!(js::<bool>(&rt, "engine.isPortrait() === false && engine.isLandscape() === true"));
    }

    #[test]
    fn local_storage_locations_and_delete() {
        let (sc, a) = fixture("storage_core", serde_json::json!([{"id": 1, "name": "s", "text": {"value": "x"}}]));
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert!(js::<bool>(&rt, "localStorage.LOCATION_GLOBAL === 'global' && localStorage.LOCATION_SCREEN === 'screen'"));
        assert!(js::<bool>(&rt, "(() => { 'use strict'; try { localStorage.LOCATION_GLOBAL = 'x'; return false; } catch (_) { return localStorage.LOCATION_GLOBAL === 'global'; } })()"));
        assert!(js::<bool>(&rt, "localStorage.set('k', 'screen_val'); localStorage.get('k') === 'screen_val' && localStorage.get('k', localStorage.LOCATION_SCREEN) === 'screen_val' && localStorage.get('k', localStorage.LOCATION_GLOBAL) === undefined"));
        assert!(js::<bool>(&rt, "localStorage.set('k', 'global_val', localStorage.LOCATION_GLOBAL); localStorage.get('k', localStorage.LOCATION_SCREEN) === 'screen_val' && localStorage.get('k', localStorage.LOCATION_GLOBAL) === 'global_val'"));
        assert!(js::<bool>(&rt, "localStorage.delete('k', localStorage.LOCATION_SCREEN) === true && localStorage.get('k') === undefined && localStorage.get('k', localStorage.LOCATION_GLOBAL) === 'global_val'"));
        assert!(js::<bool>(&rt, "localStorage.delete('missing') === false && localStorage.delete('k', localStorage.LOCATION_SCREEN) === false"));
        assert!(js::<bool>(&rt, "localStorage.delete('k', localStorage.LOCATION_GLOBAL) === true && localStorage.get('k', localStorage.LOCATION_GLOBAL) === undefined"));
        assert!(js::<bool>(&rt, "localStorage.set('a', '1'); localStorage.set('b', '2', localStorage.LOCATION_GLOBAL); localStorage.clear() === true && localStorage.get('a') === undefined && localStorage.get('b', localStorage.LOCATION_GLOBAL) === '2'"));
        assert!(js::<bool>(&rt, "localStorage.clear(localStorage.LOCATION_GLOBAL) === true && localStorage.get('b', localStorage.LOCATION_GLOBAL) === undefined"));
    }

    #[test]
    fn local_storage_keeps_values_as_json() {
        let (sc, a) = fixture("storage_json", serde_json::json!([]));
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert!(js::<bool>(&rt, "localStorage.get('nope') === undefined"));
        assert!(js::<bool>(&rt, "localStorage.set('n', 5); localStorage.set('b', false); localStorage.set('s', ''); localStorage.get('n') === 5 && localStorage.get('b') === false && localStorage.get('s') === ''"));
        assert!(js::<bool>(&rt, "localStorage.set('z', null); localStorage.get('z') === null"));
        assert!(js::<bool>(&rt, "localStorage.set('f', function () {}); localStorage.get('f') === null"));
        assert!(js::<bool>(&rt, "const o = { a: [1, 'x', { b: true }] }; localStorage.set('o', o); o.a[0] = 9; localStorage.get('o').a[0] = 8; JSON.stringify(localStorage.get('o')) === '{\"a\":[1,\"x\",{\"b\":true}]}'"), "copies");
        assert!(js::<bool>(&rt, "localStorage.set('v', new Vec3(1, 2, 3)); const v = localStorage.get('v'); v.x === 1 && v.y === 2 && v.z === 3"));
        for call in ["localStorage.get(1)", "localStorage.get()", "localStorage.set(1, 'x')", "localStorage.set(null, 'x')", "localStorage.delete({})"] {
            assert!(js::<bool>(&rt, &format!("(() => {{ try {{ {call}; return false; }} catch (e) {{ return e instanceof TypeError; }} }})()")), "{call}");
        }
        // verified in live WE 2.9.23: set(key, undefined, 'global') does not delete the screen key
        assert!(js::<bool>(&rt, "localStorage.set('u', 1); localStorage.set('u', 2, 'global'); localStorage.set('u', undefined, 'global'); localStorage.get('u') === 1 && localStorage.get('u', 'global') === undefined"));
    }

    #[test]
    fn local_storage_set_throws_from_global_scope() {
        let script = r#"'use strict';
let log = [];
try { localStorage.set('top', 1); log.push('TOP=OK'); } catch (e) { log.push('TOP=' + e.message); }
export function init() { localStorage.set('i', 1); log.push('INIT'); return log.join('|'); }
export function applyUserProperties() { localStorage.set('u', 1); log.push('USER'); }
export function applyGeneralSettings() { localStorage.set('g', 1); log.push('GEN'); }
export function update() { localStorage.set('up', 1); return log.join('|'); }"#;
        let (sc, a) = fixture("storage_global_scope", serde_json::json!([{ "id": 1, "text": { "value": "", "script": script } }]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let out = rt.tick(0.0, 0.0).layers.into_iter().find(|l| l.id == 1).and_then(|l| l.text).unwrap_or_default();
        assert_eq!(out, "TOP=LocalStorageSet cannot be called from global scope.|INIT|USER|GEN");
        assert!(js::<bool>(&rt, "localStorage.get('top') === undefined && localStorage.get('i') === 1 && localStorage.get('u') === 1 && localStorage.get('g') === 1 && localStorage.get('up') === 1"));
    }

    #[test]
    fn local_storage_is_bounded_per_location() {
        let (sc, a) = fixture("storage_bounds", serde_json::json!([]));
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        js::<bool>(&rt, "globalThis.full = (k, v, loc) => { try { localStorage.set(k, v, loc); return false; } catch (_) { return true; } }, true");
        // a string serializes with its two quotes
        assert!(js::<bool>(&rt, "!full('a', 'x'.repeat(99998)) && full('b', 1) && localStorage.get('b') === undefined"));
        assert!(js::<bool>(&rt, "full('a', 'x'.repeat(99999)) && localStorage.get('a').length === 99998"), "a rejected write keeps the old value");
        assert!(js::<bool>(&rt, "!full('b', 1, 'global')"), "each location has its own limit");
        assert!(js::<bool>(&rt, "!full('a', 1) && !full('b', 'y'.repeat(99997))"), "replacing frees the old value");
        assert!(js::<bool>(&rt, "localStorage.delete('b') && !full('c', 'y'.repeat(99997))"), "so does deleting");
        assert!(js::<bool>(&rt, "localStorage.clear(); full('e', '\\u00e9'.repeat(50000)) && !full('e', '\\u00e9'.repeat(49999))"), "bytes, not characters");
        assert!(js::<bool>(&rt, "localStorage.clear(); full('k'.repeat(100001), 1) && !full('k'.repeat(100000), 1) && full('j', 1)"), "keys are bounded too");
    }

    #[test]
    fn scene_and_model_data_constants() {
        let check = "IScene.BEFORE === 'before' && IScene.AFTER === 'after' && IModelData.POSITION === 'position' && IModelData.NORMAL === 'normal' && IModelData.TANGENT_SIGNED === 'tangentSigned' && IModelData.UV === 'uv' && IModelData.UV_VEC4 === 'uvVec4' && IModelData.COLOR === 'color'";
        let (sc, a) = fixture("constants", serde_json::json!([]));
        assert!(js::<bool>(&ScriptRuntime::new(&sc, &a).unwrap(), check));
        // WE's own baseclasses.js defines them too
        let global = crate::ctl::assets().unwrap_or_default();
        if global.exists() {
            let a = Assets::open(&a.dir, Some(global)).unwrap();
            assert!(js::<bool>(&ScriptRuntime::new(&sc, &a).unwrap(), check));
        }
    }

    fn general_scene(tag: &str, general: serde_json::Value, level: scene::PostProcessing) -> ScriptRuntime {
        let (_, a) = fixture(tag, serde_json::json!([]));
        std::fs::write(a.dir.join("scene.json"), serde_json::json!({"general": general, "objects": []}).to_string()).unwrap();
        let sc = scene::load_with_props(&a, &Default::default(), level).unwrap();
        ScriptRuntime::new(&sc, &a).unwrap()
    }

    #[test]
    fn this_scene_reports_the_general_settings_the_scene_carries() {
        let general = serde_json::json!({
            "orthogonalprojection": {"width": 1920, "height": 1080}, "perspectiveoverridefov": 60,
            "clearcolor": "0.5 0.25 1", "ambientcolor": "0.5 0.5 0.5", "skylightcolor": "inf 0.25 0",
            "nearz": 0.5, "farz": 500, "bloom": true, "hdr": true, "bloomstrength": 1.5, "bloomthreshold": 0.5, "bloomtint": "1 0.5 0.25",
            "bloomhdrstrength": 0.5, "bloomhdrthreshold": 0.75, "bloomhdrfeather": 0.25, "bloomhdrscatter": 1.5, "bloomhdriterations": 5,
            "camerashake": true, "camerashakespeed": 2, "camerashakeamplitude": 0.5, "camerashakeroughness": 0.25,
            "cameraparallax": true, "cameraparallaxamount": 0.75, "cameraparallaxdelay": 0.5, "cameraparallaxmouseinfluence": 0.25,
        });
        let rt = general_scene("general_on", general.clone(), scene::PostProcessing::Enabled);
        for want in [
            "thisScene.clearcolor instanceof Vec3 && thisScene.clearcolor.x === 0.5 && thisScene.clearcolor.y === 0.25 && thisScene.clearcolor.z === 1",
            "thisScene.ambientcolor.x === 0.5 && thisScene.skylightcolor.x === 0 && thisScene.skylightcolor.y === 0.25",
            "thisScene.nearz === 0.5 && thisScene.farz === 500 && thisScene.perspectiveoverridefov === 60",
            "thisScene.bloom === true && thisScene.bloomstrength === 1.5 && thisScene.bloomthreshold === 0.5 && thisScene.bloomtint.y === 0.5 && thisScene.bloomhdrstrength === undefined",
            "thisScene.camerashake === true && thisScene.camerashakespeed === 2 && thisScene.camerashakeamplitude === 0.5 && thisScene.camerashakeroughness === 0.25",
            "thisScene.cameraparallax === true && thisScene.cameraparallaxamount === 0.75 && thisScene.cameraparallaxdelay === 0.5 && thisScene.cameraparallaxmouseinfluence === 0.25",
            "(() => { 'use strict'; thisScene.bloomstrength = 3; return thisScene.bloomstrength === 3; })()",
        ] {
            assert!(js::<bool>(&rt, want), "{want}");
        }
        let rt = general_scene("general_hdr", general, scene::PostProcessing::Ultra);
        assert!(js::<bool>(&rt, "thisScene.bloom === true && thisScene.bloomhdrstrength === 0.5 && thisScene.bloomhdrthreshold === 0.75 && thisScene.bloomhdrfeather === 0.25 && thisScene.bloomhdrscatter === 1.5 && thisScene.bloomhdriterations === 5 && thisScene.bloomtint.z === 0.25 && thisScene.bloomstrength === undefined"));

        let rt = general_scene("general_off", serde_json::json!({}), scene::PostProcessing::Enabled);
        assert!(js::<bool>(&rt, "thisScene.camerashake === false && thisScene.cameraparallax === false && thisScene.ambientcolor.x === Math.fround(0.3)"));
        for absent in ["bloom", "bloomstrength", "camerashakespeed", "cameraparallaxamount", "perspectiveoverridefov"] {
            assert!(js::<bool>(&rt, &format!("thisScene.{absent} === undefined")), "{absent}");
        }
    }

    #[test]
    fn fov_takes_only_numbers_and_numeric_strings() {
        let (sc, a) = camera_scene("camera_fov_types", "export function update(v) { return v; }");
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        for v in ["null", "undefined", "''", "'  '", "false", "true", "[]", "[60]", "({})", "Infinity"] {
            assert!(js::<bool>(&rt, &format!("(thisScene.fov = {v}, Math.abs(thisScene.fov - 73.650589) < 1e-4)")), "fov = {v}");
            assert_eq!(rt.tick(0.0, 0.016).fov, None, "fov = {v}");
        }
        let _ = std::fs::remove_dir_all(a.dir.clone());
    }

    #[test]
    fn apply_general_settings_gets_the_language_once_at_load() {
        let (sc, a) = fixture("general_settings", serde_json::json!([{"id": 1, "name": "t", "text": {"value": "x", "script": "
            export function applyUserProperties() { shared.order = 'user'; }
            export function applyGeneralSettings(g) { shared.lang = g.hasOwnProperty('language') && g.language; shared.order += ',general'; shared.calls = (shared.calls || 0) + 1; }"}}]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        rt.tick(0.1, 0.1);
        assert_eq!(js::<String>(&rt, "shared.lang"), system_language());
        assert_eq!(js::<String>(&rt, "shared.order + ',' + shared.calls"), "user,general,1");
    }

    #[test]
    fn locales_map_to_wallpaper_engine_languages() {
        for (locale, want) in [
            ("de_DE.UTF-8", "de-de"), ("de_AT", "de-de"), ("en_GB.UTF-8", "en-us"), ("fil_PH", "fil-ph"),
            ("zh_CN.UTF-8", "zh-chs"), ("zh_TW.UTF-8", "zh-cht"), ("zh_HK", "zh-cht"), ("es_ES@euro", "es-es"), ("es_MX.UTF-8", "es-419"),
            ("pt_BR", "pt-br"), ("pt_PT", "pt-pt"), ("nn_NO", "nb-no"), ("C", "en-us"), ("POSIX", "en-us"), ("", "en-us"), ("'); evil(", "en-us"),
        ] {
            assert_eq!(we_language(locale), want, "{locale}");
        }
    }

    #[test]
    fn scene_layer_count_and_parallax_depth() {
        let (sc, a) = fixture("scene_layer_core", serde_json::json!([
            {"id": 1, "name": "bg", "parallaxDepth": "0.25 0.5", "text": {"value": "a"}},
            {"id": 2, "name": "fg", "text": {"value": "b"}}
        ]));
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert_eq!(js::<i32>(&rt, "thisScene.getLayerCount()"), 2);
        assert!(js::<bool>(&rt, "(() => { const d = thisScene.getLayer('bg').parallaxDepth; return d instanceof Vec2 && d.x === 0.25 && d.y === 0.5; })()"));
        assert!(js::<bool>(&rt, "(() => { const d = thisScene.getLayer('fg').parallaxDepth; return d instanceof Vec2 && d.x === 0 && d.y === 0; })()"));
        assert!(js::<bool>(&rt, "(() => { 'use strict'; const l = thisScene.getLayer('bg'); let a = false, b = false; try { l.parallaxDepth = new Vec2(9, 9); } catch (_) { a = true; } try { l.parallaxDepth.x = 9; } catch (_) { b = true; } return a && b && l.parallaxDepth.x === 0.25 && l.parallaxDepth.y === 0.5; })()"));
    }

    #[test]
    fn visible_timeline_syncs_bool_to_watched_layer() {
        let global = crate::ctl::assets().unwrap_or_default();
        if !global.exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("rust_lwpe_vis_tl_script_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::create_dir_all(dir.join("materials")).unwrap();
        std::fs::write(dir.join("models/m.mdl"), crate::mdl::static_mdl_bytes("materials/m.json")).unwrap();
        std::fs::write(dir.join("materials/m.json"), r#"{"passes":[{"shader":"generic4"}]}"#).unwrap();
        std::fs::write(
            dir.join("scene.json"),
            r#"{"objects":[{"id":1,"name":"ball","model":"models/m.mdl","perspective":true,"angles":{"script":"export function update(v){ return v; }","value":"0 0 0"},"visible":{"value":true,"animation":{"options":{"fps":10,"length":10,"mode":"loop"},"c0":[{"frame":0,"value":true,"step":true},{"frame":5,"value":false,"step":true}]}}}]}"#,
        )
        .unwrap();
        let a = Assets::open(&dir, Some(global)).unwrap();
        let sc = crate::scene::load(&a).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let mut player = Player::new(&sc.timelines, &sc.all_layers).expect("visible timeline");
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        // Prime `watched` on tick 0 so subsequent frames flow through the JS snapshot.
        let _ = rt.tick(0.0, 0.0);
        let vals = player.advance(0.6); // frame 6 -> visible false
        let mut tl_patch = player.patch(&vals);
        rt.sync_timelines(&player, &vals, &mut tl_patch);
        assert!(!tl_patch.layers.iter().any(|l| l.id == 1), "watched layer should flow via JS snapshot");
        let patch = rt.tick(0.6, 0.6);
        let l = patch.layers.iter().find(|l| l.id == 1).expect("watched layer patch");
        assert!(!l.visible, "expected JS bool false from visible timeline");
        let is_bool: bool = rt.ctx.with(|ctx| ctx.eval("typeof __layers['1'].visible === 'boolean' && __layers['1'].visible === false")).unwrap();
        assert!(is_bool);
    }

    /// A script that paints a clock on a wall, as Workshop scenes do: geometry made in init, rewritten when the text changes.
    const WALL_CLOCK: &str = "'use strict';
        const mat = engine.registerAsset('materials/clock.json', true);
        const V = new Float32Array(2 * 42);
        let md = null, layer = null, before = -1;
        function build(n) {
            V.fill(0);
            for (let i = 0; i < n * 42; i++) V[i] = n + i / 64;
        }
        function refresh() {
            const n = shared.glyphs === undefined ? 1 : shared.glyphs;
            if (n !== before) {
                before = n;
                build(n);
                if (md) md.applyData({ vertexBuffer: V });
            }
            if (!md) {
                md = thisScene.createModelData({
                    shapes: [{ vertexBuffer: V, vertexFormat: [IModelData.POSITION, IModelData.UV_VEC4], material: mat, isVertexBufferDynamic: true }],
                    boundingBoxMins: new Vec3(-20, -20, -20), boundingBoxMaxs: new Vec3(20, 20, 20)
                });
                layer = thisScene.createLayer({ model: md, name: 'clock on the wall' }, IScene.AFTER);
                shared.md = md; shared.layer = layer;
            }
            layer.visible = !shared.off && n > 0;
        }
        export function init(v) { refresh(); return v; }
        export function update(v) { refresh(); return v; }";

    fn wall_clock_scene(tag: &str) -> (Scene, Assets) {
        fixture(tag, serde_json::json!([
            {"id": 7, "name": "wall", "text": {"value": "a"}},
            {"id": 1000, "name": "clock (script)", "scale": {"script": WALL_CLOCK, "value": "1 1 1"}},
            {"id": 8, "name": "front", "text": {"value": "b"}}
        ]))
    }

    #[test]
    fn script_geometry_reaches_the_renderer_and_follows_apply_data() {
        let (sc, a) = wall_clock_scene("wall_clock");
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let load = rt.tick(0.0, 0.0);
        let _ = std::fs::remove_dir_all(&a.dir);

        let [model] = &load.models[..] else { panic!("one model expected: {:?}", load.models) };
        assert_eq!((model.material.as_str(), model.verts.len()), ("materials/clock.json", 84));
        assert_eq!((model.verts[0], model.verts[41], model.verts[42]), (1.0, 1.0 + 41.0 / 64.0, 0.0));
        let [layer] = &load.model_layers[..] else { panic!("one layer expected: {:?}", load.model_layers) };
        assert_eq!((layer.name.as_str(), layer.model, layer.index), ("clock on the wall", model.id, 2), "right after the script's own layer");
        assert!(sc.all_layers.iter().all(|m| m.id != layer.id));
        let visible = |p: &ScriptPatch| p.layers.iter().find(|l| l.id == layer.id).map(|l| l.visible);
        assert_eq!(visible(&load), Some(true));
        assert!(js::<bool>(&rt, "engine.isObjectValid(shared.md) && engine.isObjectValid(shared.layer) && Number.isInteger(shared.md.id)"));
        assert!(js::<bool>(&rt, "thisScene.getLayer('clock on the wall') === shared.layer && thisScene.enumerateLayers()[2] === shared.layer && thisScene.getLayerCount() === 4"));

        let idle = rt.tick(0.1, 0.1);
        assert!(idle.models.is_empty() && idle.model_layers.is_empty() && idle.model_verts.is_empty(), "nothing changed, nothing is uploaded");

        js::<i32>(&rt, "shared.glyphs = 2");
        let changed = rt.tick(0.2, 0.1);
        let [(id, verts)] = &changed.model_verts[..] else { panic!("one update expected") };
        assert_eq!((*id, verts.len(), verts[0], verts[83]), (model.id, 84, 2.0, 2.0 + 83.0 / 64.0));
        assert!(changed.models.is_empty() && changed.model_layers.is_empty());

        js::<bool>(&rt, "shared.off = true");
        assert_eq!(visible(&rt.tick(0.3, 0.1)), Some(false));
        js::<bool>(&rt, "shared.layer.origin = new Vec3(1, 2, 3); shared.layer.alpha = 0.5; true");
        let moved = rt.tick(0.4, 0.1);
        let l = moved.layers.iter().find(|l| l.id == layer.id).unwrap();
        assert_eq!((l.origin, l.alpha), ([1.0, 2.0, 3.0], 0.5));
    }

    /// Runs `code` in a layer script's init with `make(shape)` and `layer(...)` helpers.
    fn model_script(tag: &str, code: &str) -> (ScriptRuntime, ScriptPatch) {
        let script = format!(
            "const tri = n => new Float32Array(21 * n);
             const make = shape => thisScene.createModelData({{ shapes: [Object.assign({{ vertexBuffer: tri(1), vertexFormat: [IModelData.POSITION, IModelData.UV_VEC4], material: 'materials/m.json', isVertexBufferDynamic: true }}, shape)] }});
             const throws = f => {{ try {{ f(); }} catch (e) {{ return e.message; }} return 'no error'; }};
             export function init(v) {{ {code}; return v; }}"
        );
        let (sc, a) = fixture(tag, serde_json::json!([
            {"id": 1, "name": "first", "text": {"value": "a"}},
            {"id": 2, "name": "own", "scale": {"script": script, "value": "1 1 1"}},
            {"id": 3, "name": "last", "text": {"value": "b"}}
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let patch = rt.tick(0.0, 0.0);
        let _ = std::fs::remove_dir_all(&a.dir);
        (rt, patch)
    }

    #[test]
    fn bad_script_geometry_is_refused() {
        for (i, (call, want)) in [
            ("thisScene.createModelData()", "Shapes missing."),
            ("thisScene.createModelData({ shapes: [] })", "Shapes missing."),
            ("thisScene.createModelData({ shapes: [{}, {}] })", "Only one shape"),
            ("make({ indexBuffer: new Uint16Array(3) })", "Only one shape"),
            ("make({ vertexFormat: undefined })", "Vertex format missing."),
            ("make({ vertexFormat: [IModelData.POSITION, IModelData.UV] })", "Only the vertex format"),
            ("make({ vertexFormat: [IModelData.UV_VEC4, IModelData.POSITION] })", "Only the vertex format"),
            ("make({ material: undefined })", "Material missing."),
            ("make({ material: engine.registerAsset('../../etc/passwd') })", "Material missing."),
            ("make({ vertexBuffer: undefined })", "Vertex buffer missing."),
            ("make({ vertexBuffer: new Float32Array(0) })", "Inconsistent vertex buffer size"),
            ("make({ vertexBuffer: new Float32Array(20) })", "Inconsistent vertex buffer size"),
            ("make({ vertexBuffer: new Float32Array(7 * 65537) })", "Vertex buffer size cannot increase"),
            ("make({}).applyData({ vertexBuffer: tri(2) })", "Vertex buffer size cannot increase"),
            ("make({}).applyData({ vertexBuffer: null })", "Cannot delete shape"),
            ("make({}).applyData([{}, {}])", "Cannot add shapes"),
            ("make({}).applyData({ material: 'materials/other.json' })", "Material cannot be changed"),
            ("make({ isVertexBufferDynamic: false }).applyData({ vertexBuffer: tri(1) })", "Model data not created as dynamic"),
        ]
        .into_iter()
        .enumerate()
        {
            let (rt, patch) = model_script(&format!("bad_geometry_{i}"), &format!("shared.error = throws(() => {call})"));
            let got = js::<String>(&rt, "shared.error");
            assert!(got.starts_with(want), "{call}: {got}");
            assert!(patch.model_verts.is_empty(), "{call}");
        }
        // what the script side lets through is checked again on the way out
        let (_, patch) = model_script("forged_geometry", "for (const material of ['/etc/passwd', 'materials/../../x.json', 'm.json']) make({ material }); make({}); __models[3].first = new Float32Array(20)");
        assert!(patch.models.is_empty(), "{:?}", patch.models);
    }

    #[test]
    fn script_geometry_and_its_layers_are_capped_and_made_only_while_loading() {
        let (mut rt, patch) = model_script("geometry_caps", "
            shared.models = 0;
            shared.error = throws(() => { for (;;) { shared.md = make({}); shared.models++; } });
            shared.layers = 0;
            while (shared.layers < 1000 && thisScene.createLayer({ model: shared.md })) shared.layers++;");
        assert_eq!((patch.models.len(), patch.model_layers.len()), (MAX_MODELS, MAX_MODEL_LAYERS));
        assert_eq!((js::<usize>(&rt, "shared.models"), js::<usize>(&rt, "shared.layers")), (MAX_MODELS, MAX_MODEL_LAYERS));
        assert_eq!(js::<String>(&rt, "shared.error"), "Too many models.");
        let ids: HashSet<i64> = patch.model_layers.iter().map(|l| l.id).chain([1, 2, 3]).collect();
        assert_eq!(ids.len(), MAX_MODEL_LAYERS + 3);
        assert!(js::<bool>(&rt, "thisScene.createLayer({ model: shared.md }) === null"));
        let later = rt.tick(0.1, 0.1);
        assert!(later.models.is_empty() && later.model_layers.is_empty());
    }

    #[test]
    fn script_layers_go_where_create_layer_says() {
        let (rt, patch) = model_script("layer_places", "
            const md = make({});
            for (const [name, where] of [['end'], ['after', IScene.AFTER], ['before', IScene.BEFORE], ['start', 0], ['beyond', 99]]) thisScene.createLayer({ model: md, name }, where);
            shared.direct = engine.isObjectValid(thisScene.createLayer(md));
            shared.plain = thisScene.createLayer({ name: 'plain' }).visible === true");
        let places: Vec<_> = patch.model_layers.iter().map(|l| (l.name.as_str(), l.index)).collect();
        assert_eq!(places, [("start", 0), ("before", 1), ("after", 2), ("end", 3), ("beyond", 3), ("", 3)]);
        assert!(js::<bool>(&rt, "shared.direct && shared.plain"));
        assert!(js::<bool>(&rt, "engine.isObjectValid(thisScene)"));
        // the shared scene object has no layer of its own to insert beside
        let (rt, _) = model_script("layer_no_self", "shared.none = globalThis.thisScene.createLayer({ model: make({}) }, IScene.AFTER) === null");
        assert!(js::<bool>(&rt, "shared.none"));
    }

    #[test]
    fn script_vertices_become_whole_finite_triangles() {
        let raw = |v: &[f32]| v.iter().flat_map(|f| f.to_ne_bytes()).collect::<Vec<u8>>();
        assert_eq!(model_triangles(&[]), None);
        assert_eq!(model_triangles(&raw(&[1.0; 22])), None);
        assert_eq!(model_triangles(&raw(&vec![0.0; (MAX_MODEL_VERTS + 1) * MODEL_VERTEX_FLOATS])), None);
        assert_eq!(model_triangles(&raw(&[1.0; 35])).unwrap().len(), 21, "two spare vertices draw nothing");
        let mut v = [1.0; 63];
        (v[25], v[62]) = (f32::NAN, f32::INFINITY);
        let t = model_triangles(&raw(&v)).unwrap();
        assert!(t[..21].iter().all(|f| *f == 1.0) && t[21..].iter().all(|f| *f == 0.0));
    }

    /// Layers `a` (2D text, its script exposes `shared.layer`), `b` turned a quarter around Z and twice the size, `c` in `b`, `d` in `c`.
    fn family(tag: &str, script: &str) -> ScriptRuntime {
        let (sc, a) = fixture(tag, serde_json::json!([
            {"id": 11, "name": "a", "text": {"value": "x", "script": script}},
            {"id": 5, "name": "b", "origin": "10 0 0", "angles": "0 0 1.5707964", "scale": "2 2 2", "text": {"value": "b"}},
            {"id": 7, "name": "c", "parent": 5, "origin": "1 2 3", "angles": "0.3 -0.4 0.5", "scale": "1 3 0.5", "text": {"value": "c"}},
            {"id": 8, "name": "d", "parent": 7, "origin": "-4 5 6", "angles": "1 0.2 -2", "text": {"value": "d"}},
            {"id": 9, "name": "7", "parent": 404, "text": {"value": "e"}}
        ]));
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        rt
    }

    const KEEP: &str = "export function init(v) { shared.layer = thisLayer; shared.throws = f => { try { f(); } catch (e) { return e.message; } return 'no error'; }; return v; }";

    /// A runtime past its load tick, with `L` as layer `a` and `log` for callbacks.
    fn tweens(tag: &str) -> ScriptRuntime {
        let mut rt = family(tag, KEEP);
        rt.tick(0.0, 0.0);
        js::<bool>(&rt, "globalThis.L = shared.layer; globalThis.log = []; true");
        rt
    }

    fn near(a: &[f64], b: &[f64]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-4)
    }

    #[test]
    fn animate_keeps_an_explicit_start_for_one_frame_then_interpolates_and_completes_once() {
        let mut rt = tweens("tween_from");
        js::<bool>(&rt, "shared.h = engine.animate(L, 'alpha', 1, 3, { seconds: 1, onComplete() { log.push('complete'); } }); shared.same = shared.h.then(() => log.push('then')) === shared.h; true");
        assert!(js::<bool>(&rt, "shared.same && typeof shared.h === 'function' && L.alpha === 1"), "the start value is set before animate returns");
        let alpha = |rt: &mut ScriptRuntime, dt: f32| rt.tick(1.0, dt).layers.iter().find(|l| l.id == 11).expect("layer a is watched").alpha;
        assert_eq!(alpha(&mut rt, 0.5), 1.0, "one frame shows the start value");
        assert_eq!(alpha(&mut rt, 0.5), 2.0);
        assert_eq!(js::<i32>(&rt, "log.length"), 0);
        assert_eq!(alpha(&mut rt, 0.75), 3.0, "the end is exact");
        assert_eq!(js::<String>(&rt, "log.join()"), "complete,then");
        assert!(!js::<bool>(&rt, "shared.h()"), "a finished animation cannot be cancelled");
        assert!(js::<bool>(&rt, "shared.h.then(() => log.push('late')); log.pop() === 'late'"), "late callbacks run at once");
        js::<bool>(&rt, "L.alpha = 9; true");
        assert_eq!(alpha(&mut rt, 1.0), 9.0, "nothing writes after the end");
        assert_eq!(js::<i32>(&rt, "log.length"), 2);
    }

    #[test]
    fn animate_easing_curves() {
        for (easing, want) in [("linear", [0.25, 0.75]), ("easeIn", [0.0625, 0.5625]), ("easeOut", [0.4375, 0.9375]), ("easeInOut", [0.125, 0.875])] {
            let mut rt = tweens(&format!("tween_{easing}"));
            js::<bool>(&rt, &format!("shared.o = {{ x: 0 }}; engine.animate(shared.o, 'x', 1, {{ milliseconds: 1000, easing: '{easing}' }}); true"));
            rt.tick(0.0, 0.25);
            let mut got = vec![];
            for _ in 0..2 {
                rt.tick(0.0, if got.is_empty() { 0.25 } else { 0.5 });
                got.push(js::<f64>(&rt, "shared.o.x"));
            }
            assert!(near(&got, &want), "{easing}: {got:?}");
        }
        assert!(js::<bool>(&tweens("tween_consts"), "IEngineAnimationOptions.EASING_EASE_IN_OUT === 'easeInOut'"));
    }

    #[test]
    fn animate_waits_for_the_delay_then_reads_the_current_value() {
        let mut rt = tweens("tween_delay");
        js::<bool>(&rt, "shared.o = { x: 0 }; engine.animate(shared.o, 'x', 20, { seconds: 1, delay: 500 });
            shared.reads = 0; shared.v = new Vec2(1, 2); engine.animate(() => { shared.reads++; return shared.v; }, v => { shared.v = v; }, new Vec2(3, 4), { delayseconds: 0.5, delay: 9000, duration: 0 });
            shared.s = { x: 7 }; engine.animate(shared.s, 'x', 1, 2, { delaymilliseconds: 500, delayseconds: 9, seconds: 0 }); true");
        rt.tick(0.0, 0.1);
        rt.tick(0.0, 0.4);
        assert!(js::<bool>(&rt, "shared.reads === 0 && shared.o.x === 0 && shared.s.x === 7"), "a waiting animation neither reads nor writes");
        js::<bool>(&rt, "shared.o.x = 10; true");
        rt.tick(0.0, 0.3);
        assert!(js::<bool>(&rt, "shared.reads === 1 && shared.v instanceof Vec2 && shared.v.x === 3 && shared.v.y === 4"), "zero duration ends right after the delay");
        assert_eq!((js::<f64>(&rt, "shared.o.x"), js::<f64>(&rt, "shared.s.x")), (10.0, 1.0), "time past the delay is not carried over");
        rt.tick(0.0, 0.5);
        assert_eq!((js::<f64>(&rt, "shared.o.x"), js::<f64>(&rt, "shared.s.x")), (15.0, 2.0));
    }

    #[test]
    fn animate_zero_duration() {
        let mut rt = tweens("tween_zero");
        js::<bool>(&rt, "shared.a = { x: 0 }; shared.b = { x: 0 };
            engine.animate(shared.a, 'x', 5, { duration: 0, onComplete() { log.push('a'); } });
            engine.animate(shared.b, 'x', 1, 5, { duration: 0, onComplete() { log.push('b'); } }); true");
        assert!(js::<bool>(&rt, "shared.a.x === 0 && shared.b.x === 1"));
        rt.tick(0.0, 0.1);
        assert!(js::<bool>(&rt, "shared.a.x === 5 && shared.b.x === 1 && log.join() === 'a'"));
        rt.tick(0.0, 0.1);
        assert!(js::<bool>(&rt, "shared.b.x === 5 && log.join() === 'a,b'"));
    }

    #[test]
    fn animate_replaces_and_cancels() {
        let mut rt = tweens("tween_cancel");
        js::<bool>(&rt, "shared.o = { x: 0, y: 0 }; const opt = n => ({ seconds: 1, onComplete() { log.push(n + ' complete'); }, onCancelled() { log.push(n + ' cancelled'); } });
            shared.first = engine.animate(shared.o, 'x', 0, 10, opt('first'));
            shared.other = engine.animate(shared.o, 'y', 0, 10, opt('other'));
            shared.second = engine.animate(shared.o, 'x', 0, 100, Object.assign(opt('second'), { delay: 500 }));
            shared.second.then(() => log.push('never'));
            const get = () => 0, set = () => {};
            shared.g1 = engine.animate(get, set, 1, opt('g1')); shared.g2 = engine.animate(get, set, 1, opt('g2')); shared.g3 = engine.animate(get, () => {}, 1, opt('g3')); true");
        assert!(js::<bool>(&rt, "shared.first() === false && log.length === 0"), "a delayed animation replaces at once, and its callback waits");
        rt.tick(0.0, 0.1);
        assert_eq!(js::<String>(&rt, "log.join()"), "first cancelled,g1 cancelled");
        assert!(js::<bool>(&rt, "shared.second() === true && shared.second() === false && shared.o.x === 0"));
        rt.tick(0.0, 0.5);
        assert!(js::<bool>(&rt, "shared.o.x === 0 && shared.o.y === 5"));
        rt.tick(0.0, 0.5);
        assert_eq!(js::<String>(&rt, "log.slice(2).join()"), "second cancelled,other complete,g2 complete,g3 complete");
        assert!(js::<bool>(&rt, "shared.second.then(() => log.push('ignored')) === shared.second && !log.includes('ignored')"));
    }

    #[test]
    fn animate_failures_cancel_only_that_animation() {
        let mut rt = tweens("tween_fail");
        js::<bool>(&rt, "shared.o = { x: 0 }; shared.n = 0;
            engine.animate(() => 0, () => { throw new Error('setter'); }, 1, { seconds: 1, onComplete() { log.push('bad'); }, onCancelled() { log.push('cancelled'); throw new Error('callback'); } });
            engine.animate(shared.o, 'x', 0, 1, { seconds: 0, onComplete() { log.push('complete'); } });
            shared.late = { x: 0 }; engine.animate(shared.late, 'x', 1, { seconds: 1, delay: 100, onCancelled() { log.push('late cancelled'); } }); shared.late.x = 'text'; true");
        rt.tick(0.0, 0.1);
        rt.tick(0.0, 0.1);
        rt.tick(0.0, 0.1);
        assert_eq!(js::<String>(&rt, "log.join()"), "cancelled,complete,late cancelled");
        assert_eq!(js::<String>(&rt, "shared.late.x"), "text");
    }

    #[test]
    fn animate_vectors_start_from_copies_and_reach_the_renderer() {
        let mut rt = tweens("tween_vec");
        js::<bool>(&rt, "shared.from = new Vec3(0, 0, 0); shared.to = new Vec3(10, 20, 30);
            shared.list = thisScene.enumerateLayers()[2]; engine.animate(shared.list, 'origin', shared.from, shared.to, { seconds: 1 }); shared.from.x = 99; shared.to.x = 99; true");
        rt.tick(0.0, 0.1);
        let p = rt.tick(0.0, 0.5);
        assert_eq!(p.layers.iter().find(|l| l.id == 7).expect("the animated layer is watched").origin, [5.0, 10.0, 15.0]);
        assert!(js::<bool>(&rt, "shared.list.origin instanceof Vec3"));
        js::<bool>(&rt, "shared.q = { v: new Vec4(0, 0, 0, 0) }; engine.animate(shared.q, 'v', new Vec4(1, 2, 3, 4), { seconds: 0 }); true");
        rt.tick(0.0, 0.1);
        assert!(js::<bool>(&rt, "shared.q.v.w === 4 && shared.q.v.z === 3"));
    }

    #[test]
    fn animate_started_in_init_waits_for_the_first_shown_frame() {
        let mut rt = family("tween_init", "export function init(v) { engine.animate(thisLayer, 'alpha', 0, 1, { seconds: 1 }); return v; }");
        let alphas: Vec<f32> = [0.0, 0.5, 0.5].iter().map(|&dt| rt.tick(0.0, dt).layers.iter().find(|l| l.id == 11).unwrap().alpha).collect();
        assert_eq!(alphas, [0.0, 0.0, 0.5]);
    }

    #[test]
    fn animate_wins_over_the_value_update_returns() {
        let (sc, a) = fixture("tween_update", serde_json::json!([{"id": 1, "name": "t", "text": {"value": "x"}, "alpha": {"value": 1, "script": "
            export function update(v) { if (shared.go) { engine.animate(thisLayer, 'alpha', 0, 1, { seconds: 1 }); shared.go = false; } return 0.75; }"}}]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        rt.tick(0.0, 0.0);
        js::<bool>(&rt, "shared.go = true");
        let alphas: Vec<f32> = [0.25, 0.25, 0.25, 0.5, 0.25].iter().map(|&dt| rt.tick(0.0, dt).layers[0].alpha).collect();
        assert_eq!(alphas, [0.0, 0.25, 0.5, 1.0, 0.75]);
    }

    #[test]
    fn animate_refuses_bad_calls() {
        let rt = tweens("tween_errors");
        js::<bool>(&rt, "globalThis.o = { x: 0, v: new Vec3(0, 0, 0), t: 'text' }; Object.defineProperty(o, 'ro', { value: 1 }); globalThis.s = { seconds: 1 }; true");
        for (call, want) in [
            ("engine.animate()", "engine.animate requires a target and property, or getter and setter, followed by [from,] to and options."),
            ("engine.animate(o, 'x', 1)", "engine.animate requires a target and property, or getter and setter, followed by [from,] to and options."),
            ("engine.animate(null, 'x', 1, s)", "engine.animate requires an object and property name, or getter and setter functions."),
            ("engine.animate(() => 0, 'x', 1, s)", "engine.animate requires an object and property name, or getter and setter functions."),
            ("engine.animate(o, 'x', 1, undefined)", "Animation options require milliseconds, seconds or duration."),
            ("engine.animate(o, 'x', 1, {})", "Animation options require milliseconds, seconds or duration."),
            ("engine.animate(o, 'x', 1, { seconds: -1 })", "Animation duration must be a finite, nonnegative number."),
            ("engine.animate(o, 'x', 1, { milliseconds: NaN, seconds: 1 })", "Animation duration must be a finite, nonnegative number."),
            ("engine.animate(o, 'x', 1, { seconds: 1, delay: Infinity })", "Animation delay must be a finite, nonnegative number."),
            ("engine.animate(o, 'x', 1, { seconds: 1, easing: 'bounce' })", "Animation easing must be linear, easeIn, easeOut or easeInOut."),
            ("engine.animate(o, 'x', 1, { seconds: 1, onComplete: 1 })", "Animation callbacks must be functions."),
            ("engine.animate(o, 'x', NaN, s)", "Animation values must be finite."),
            ("engine.animate(o, 'x', '1', s)", "Animation values must be numbers or Vec2, Vec3 or Vec4 objects."),
            ("engine.animate(o, 'v', Object.assign(new Vec3(0, 0, 0), { y: NaN }), s)", "Animation vector components must be finite numbers."),
            ("engine.animate(o, 'x', 0, new Vec3(1, 1, 1), s)", "Animation endpoints must have the same numeric or vector type."),
            ("engine.animate(o, 'v', 1, s)", "Animation endpoints must match the target property's numeric or vector type."),
            ("engine.animate(o, 'v', 1, 2, s)", "Animation endpoints must match the target property's numeric or vector type."),
            ("engine.animate(o, 't', 1, s)", "Animation values must be numbers or Vec2, Vec3 or Vec4 objects."),
            ("engine.animate(o, 'ro', 2, s)", "The animation property is not writable."),
            ("engine.animate(L, 'parallaxDepth', new Vec2(1, 1), s)", "The animation property is not writable."),
            ("engine.animate(o, 'x', 1, s).then(1)", "Animation then requires one callback function."),
        ] {
            assert_eq!(js::<String>(&rt, &format!("shared.throws(() => {{ {call}; }})")), want, "{call}");
        }
        assert!(js::<bool>(&rt, "o.x === 0 && o.v.x === 0"));
        let rt = family("tween_global", "let e = ''; try { engine.animate({ x: 0 }, 'x', 1, { seconds: 1 }); } catch (x) { e = x.message; } shared.e = e;\nexport function init(v) { shared.h = engine.animate({ x: 0 }, 'x', 1, { seconds: 1 }); }");
        assert_eq!(js::<String>(&rt, "shared.e"), "engine.animate must be called from a running script event or callback.");
        assert_eq!(js::<String>(&rt, "typeof shared.h"), "function");
    }

    #[test]
    fn animate_that_throws_on_its_start_value_leaves_the_running_one_alone() {
        let mut rt = tweens("tween_start_throws");
        js::<bool>(&rt, "shared.o = { v: 0, bad: false, get x() { return this.v; }, set x(v) { if (this.bad) throw new Error('setter'); this.v = v; } };
            engine.animate(shared.o, 'x', 0, 10, { seconds: 1, onCancelled() { log.push('old cancelled'); } }); true");
        rt.tick(0.0, 0.1);
        let msg = js::<String>(&rt, "shared.o.bad = true; shared.throws(() => engine.animate(shared.o, 'x', 5, 6, { seconds: 1, onCancelled() { log.push('new cancelled'); } }))");
        assert_eq!(msg, "setter");
        js::<bool>(&rt, "shared.o.bad = false; true");
        rt.tick(0.0, 0.5);
        assert_eq!((js::<String>(&rt, "log.join()"), js::<f64>(&rt, "shared.o.x")), (String::new(), 5.0));
        // a setter that starts an animation of the same property: the outer call still wins
        js::<bool>(&rt, "shared.p = { v: 0, get x() { return this.v; }, set x(v) { this.v = v; if (!this.once) { this.once = true; shared.inner = engine.animate(this, 'x', 50, { seconds: 1 }); } } };
            shared.outer = engine.animate(shared.p, 'x', 1, 2, { seconds: 1 }); true");
        assert!(js::<bool>(&rt, "shared.inner() === false && shared.outer() === true"));
    }

    #[test]
    fn animate_survives_a_frame_time_that_is_not_a_number() {
        let mut rt = tweens("tween_nan");
        js::<bool>(&rt, "shared.o = { x: 0 }; engine.animate(shared.o, 'x', 0, 10, { seconds: 1, onComplete() { log.push('complete'); } }); true");
        for (dt, want) in [(0.1, 0.0), (0.25, 2.5), (f32::NAN, 2.5), (-1.0, 2.5), (0.25, 5.0), (0.5, 10.0)] {
            rt.tick(0.0, dt);
            assert_eq!(js::<f64>(&rt, "shared.o.x"), want, "after {dt}");
        }
        assert_eq!(js::<String>(&rt, "log.join()"), "complete");
    }

    #[test]
    fn animate_limits_how_many_run_and_how_many_callbacks_each_has() {
        let mut rt = tweens("tween_limits");
        js::<bool>(&rt, &format!("shared.o = {{ x: 0 }}; const add = o => engine.animate(o, 'x', 5, 6, {{ seconds: 1 }});
            globalThis.add = add; shared.h = add(shared.o); for (let i = 1; i < {MAX_TWEENS}; i++) add({{ x: 0 }}); true"));
        assert_eq!(js::<String>(&rt, "shared.extra = { x: 0 }; shared.throws(() => add(shared.extra))"), "Too many animations.");
        assert!(js::<bool>(&rt, "shared.extra.x === 0"), "a refused animation writes nothing");
        assert_eq!(js::<String>(&rt, "shared.throws(() => { shared.h = add(shared.o); })"), "no error", "a replacement needs no room");
        // each callback adds itself again, which must end
        js::<bool>(&rt, &format!("shared.n = 0; const again = () => {{ if (++shared.n < 5000) shared.h.then(again); }}; shared.h.then(again); for (let i = 1; i < {MAX_TWEEN_LISTENERS}; i++) shared.h.then(() => {{ shared.n++; }}); true"));
        assert_eq!(js::<String>(&rt, "shared.throws(() => shared.h.then(() => {}))"), "Too many animation callbacks.");
        rt.tick(0.0, 0.1);
        rt.tick(0.0, 1.0);
        assert_eq!(js::<usize>(&rt, "shared.n"), MAX_TWEEN_LISTENERS);
        assert_eq!(js::<String>(&rt, "shared.throws(() => add(shared.extra))"), "no error", "finished animations make room");
    }

    #[test]
    fn copies_of_a_layer_are_not_the_layer() {
        let mut rt = family("copies", "export function init(v) { shared.copy = { ...thisLayer }; shared.child = Object.create(thisLayer); shared.fake = { getEffect: thisLayer.getEffect }; shared.layer = thisLayer; return v; }");
        rt.tick(0.0, 0.0);
        assert_eq!(js::<String>(&rt, "[shared.layer, shared.copy, shared.child, shared.fake].map(x => thisScene.getLayerIndex(x)).join()"), "0,-1,-1,-1");
        js::<bool>(&rt, "engine.animate(shared.copy, 'alpha', 0, 0.5, { seconds: 0 }); engine.animate(shared.child, 'alpha', 0, 0.25, { seconds: 0 }); true");
        rt.tick(0.0, 0.1);
        rt.tick(0.0, 0.1);
        assert!(js::<bool>(&rt, "shared.copy.alpha === 0.5 && shared.child.alpha === 0.25 && shared.layer.alpha === 1"));
    }

    #[test]
    fn this_object_of_an_animated_property_is_the_layer() {
        let (sc, a) = fixture("bound", serde_json::json!([{"id": 1, "name": "z", "text": {"value": "z"}}, {"id": 2, "name": "t", "text": {"value": "x"}, "alpha": {"value": 1, "script": "
            export function init(v) { shared.obj = thisObject; shared.layer = thisLayer; shared.anim = thisObject.getAnimation(); }"}}]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        rt.tick(0.0, 0.0);
        assert!(js::<bool>(&rt, "shared.obj !== shared.layer && shared.anim === null && thisScene.getLayerIndex(shared.obj) === 1 && thisScene.getLayerIndex({ ...shared.obj }) === -1"));
        js::<bool>(&rt, "shared.old = engine.animate(shared.obj, 'alpha', 0, 1, { seconds: 1 }); engine.animate(shared.layer, 'alpha', 0.5, 1, { seconds: 1 }); true");
        assert!(js::<bool>(&rt, "shared.old() === false"), "both names mean the same layer");
    }

    #[test]
    fn layers_are_found_by_name_index_and_id() {
        let rt = family("lookup", KEEP);
        assert!(js::<bool>(&rt, "thisScene.getLayer('b').name === 'b' && thisScene.getLayer(1).name === 'b' && thisScene.getLayer('5').name === 'b' && thisScene.getLayer(0) === shared.layer"));
        assert!(js::<bool>(&rt, "thisScene.getLayer('7').text === 'e'"), "a name wins over an id");
        assert!(js::<bool>(&rt, "thisScene.getLayerByID('7').name === 'c' && thisScene.getLayerByID('b') === null && thisScene.getLayerByID('404') === null && thisScene.getLayerByID() === null"));
        assert!(js::<bool>(&rt, "[-1, 5, 0.5, NaN, Infinity, 'nope', '', null, undefined, {}, 'constructor'].every(x => thisScene.getLayer(x) === null && thisScene.getLayerIndex(x) === -1)"));
        assert_eq!(js::<String>(&rt, "['a', 'c', '5', '7', 3, thisScene.getLayer('d'), shared.layer, 'nope', 5, -1, null, undefined, {}, thisScene.createLayer()].map(x => thisScene.getLayerIndex(x)).join()"), "0,2,1,4,3,3,0,-1,-1,-1,-1,-1,-1,-1");
        let mut rt = rt;
        js::<bool>(&rt, "thisScene.getLayerByID('5').alpha = 0.5; true");
        assert!(rt.tick(0.0, 0.0).layers.iter().any(|l| l.id == 5 && l.alpha == 0.5));
    }

    #[test]
    fn layer_index_follows_script_made_layers() {
        let (rt, _) = model_script("lookup_models", "const md = make({}); shared.made = thisScene.createLayer({ model: md, name: 'made' }, IScene.BEFORE); shared.md = md");
        assert_eq!(js::<String>(&rt, "['first', 'made', shared.made, 'own', 'last', shared.md].map(x => thisScene.getLayerIndex(x)).join()"), "0,1,1,2,3,-1");
        assert!(js::<bool>(&rt, "thisScene.getLayer(1) === shared.made && shared.made.getParent() === null && shared.made.getChildren().length === 0"));
    }

    #[test]
    fn layers_know_their_parent_and_children() {
        let mut rt = family("parents", KEEP);
        assert!(js::<bool>(&rt, "const n = x => thisScene.getLayer(x); n('c').getParent() === n('b') && n('d').getParent() === n('c') && n('b').getParent() === null && n(4).getParent() === null"));
        assert_eq!(js::<String>(&rt, "thisScene.enumerateLayers().map(l => l.getChildren().map(c => c.name).join('+')).join()"), ",c,d,,");
        let ids = |p: &ScriptPatch| p.layers.iter().map(|l| l.id).collect::<HashSet<_>>();
        let mut rt2 = family("parents_watch", KEEP);
        js::<bool>(&rt2, "shared.kid = __layers[5].getChildren()[0]; shared.mum = __layers[8].getParent(); true");
        assert_eq!(ids(&rt2.tick(0.0, 0.0)), HashSet::from([11]), "looking up relatives costs no patches");
        js::<bool>(&rt2, "shared.kid.alpha = 0.5; true");
        assert_eq!(ids(&rt2.tick(0.0, 0.0)), HashSet::from([11, 7]));
        rt.tick(0.0, 0.0);
    }

    #[test]
    fn transform_matrix_is_the_world_matrix() {
        let (sc, a) = fixture("matrix", serde_json::json!([
            {"id": 5, "name": "b", "origin": "10 0 0", "angles": "0 0 1.5707964", "scale": "2 2 2", "text": {"value": "b"}},
            {"id": 7, "name": "c", "parent": 5, "origin": "1 2 3", "angles": "0.3 -0.4 0.5", "scale": "1 3 0.5", "text": {"value": "c", "script": "export function update(v) { return v; }"}},
            {"id": 8, "name": "d", "parent": 7, "origin": "-4 5 6", "angles": "1 0.2 -2", "text": {"value": "d"}}
        ]));
        let meta = |id: i64| sc.all_layers.iter().find(|m| m.id == id).unwrap().xform.matrix();
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        let get = |rt: &ScriptRuntime, id: i64| js::<Vec<f64>>(rt, &format!("(() => {{ const m = __layers[{id}].getTransformMatrix(); return m instanceof Mat4 ? m.m : []; }})()"));
        for (id, want) in [(5, meta(5)), (7, meta(5) * meta(7)), (8, meta(5) * meta(7) * meta(8))] {
            let want: Vec<f64> = want.to_cols_array().iter().map(|v| *v as f64).collect();
            assert!(near(&get(&rt, id), &want), "{id}: {:?} != {want:?}", get(&rt, id));
        }
        js::<bool>(&rt, "thisScene.getLayer('b').origin = new Vec3(0, 0, 50); true");
        assert!((get(&rt, 7)[14] - 56.0).abs() < 1e-4, "a write to the parent shows at once");
        // parents in a circle end instead of hanging
        let mut sc = sc;
        sc.all_layers[0].parent = Some(8);
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        assert_eq!(get(&rt, 5).len(), 16);
        assert!(get(&rt, 5).iter().all(|v| v.is_finite()));
        let _ = std::fs::remove_dir_all(&a.dir);
    }

    /// Runs `code` on layer `a` as `L` and returns its angles in degrees as the renderer gets them.
    fn turned(rt: &mut ScriptRuntime, dt: f32, code: &str) -> [f64; 3] {
        js::<bool>(rt, &format!("{code}; true"));
        rt.tick(0.0, dt).layers.iter().find(|l| l.id == 11).unwrap().angles.map(|a| a.to_degrees() as f64)
    }

    #[test]
    fn rotate_object_space_turns_around_the_layers_own_axes() {
        let mut rt = tweens("rotate");
        assert!(near(&turned(&mut rt, 0.0, "L.rotateObjectSpace(new Vec3(0, 0, Math.PI / 2))"), &[0.0, 0.0, 90.0]));
        // around the layer's own X, which now points along the parent's Y
        let got = turned(&mut rt, 0.0, "L.rotateObjectSpace(new Vec3(Math.PI / 6, 0, 0))");
        assert!(near(&got, &[30.0, 0.0, 90.0]), "{got:?}");
        let got = turned(&mut rt, 0.0, "L.angles = new Vec3(10, 20, 30); L.rotateObjectSpace(new Vec3(0.1, -0.2, 0.3))");
        let xf = |a: [f32; 3]| scene::Xform { origin: [0.0; 3], angle: a[2], angles: a, scale: [1.0; 3] }.rotation();
        let want = xf([10f32, 20.0, 30.0].map(f32::to_radians)) * xf([0.1, -0.2, 0.3]);
        assert!(xf(got.map(|v| v.to_radians() as f32)).abs_diff_eq(want, 1e-4), "{got:?}");
        let same = turned(&mut rt, 0.0, "L.rotateObjectSpace(Object.assign(new Vec3(0, 0, 0), { x: NaN })); L.rotateObjectSpace(); L.rotateObjectSpace(null)");
        assert!(near(&same, &got), "a broken angle changes nothing");
    }

    #[test]
    fn look_at_points_the_layers_z_axis_at_the_target() {
        let mut rt = tweens("lookat");
        let z_up = |a: [f64; 3]| {
            let a = a.map(|v| v.to_radians() as f32);
            let r = scene::Xform { origin: [0.0; 3], angle: a[2], angles: a, scale: [1.0; 3] }.rotation();
            (r.transform_vector3(glam::Vec3::Z), r.transform_vector3(glam::Vec3::Y))
        };
        let v = glam::Vec3::new;
        let (z, y) = z_up(turned(&mut rt, 0.0, "L.origin = new Vec3(1, 2, 3); L.lookAt(new Vec3(4, 6, 3))"));
        assert!(z.abs_diff_eq(v(0.6, 0.8, 0.0), 1e-4) && y.abs_diff_eq(v(-0.8, 0.6, 0.0), 1e-4), "{z} {y}");
        let (z, y) = z_up(turned(&mut rt, 0.0, "L.lookAtYaw(new Vec3(4, 60, 7))"));
        assert!(z.abs_diff_eq(v(0.6, 0.0, 0.8), 1e-4) && y.abs_diff_eq(v(0.0, 1.0, 0.0), 1e-4), "yaw keeps the layer level: {z} {y}");
        for up in ["0, 7, 0", "0, 0.01, 0"] {
            let (z, y) = z_up(turned(&mut rt, 0.0, &format!("L.angles = new Vec3(0, 0, 0); L.lookAtYaw(new Vec3(4, 60, 7), new Vec3({up}))")));
            assert!(z.abs_diff_eq(v(0.6, 0.0, 0.8), 1e-4) && y.abs_diff_eq(v(0.0, 1.0, 0.0), 1e-4), "the length of up does not matter: {z} {y}");
        }
        let (z, y) = z_up(turned(&mut rt, 0.0, "L.lookAt(new Vec3(5, 2, 3), new Vec3(0, 0, 2))"));
        assert!(z.abs_diff_eq(v(1.0, 0.0, 0.0), 1e-4) && y.abs_diff_eq(v(0.0, 0.0, 1.0), 1e-4), "{z} {y}");
        let before = turned(&mut rt, 0.0, "");
        for bad in ["L.origin", "new Vec3(1, 2, 9), new Vec3(0, 0, 1)", "", "null", "new Vec3(5, 5, 5), new Vec3(0, 0, 0)", "Object.assign(new Vec3(1, 1, 1), { y: Infinity })"] {
            for f in ["lookAt", "lookAtYaw"] {
                assert!(near(&turned(&mut rt, 0.0, &format!("L.{f}({bad})")), &before), "{f}({bad})");
            }
        }
    }

    #[test]
    fn smooth_look_at_turns_at_most_the_given_speed() {
        let mut rt = tweens("lookat_smooth");
        rt.tick(0.0, 0.5);
        // from +Z to +X is a quarter turn around Y
        let turn = "L.lookAtSmooth(new Vec3(10, 0, 0), 60)";
        assert!(near(&turned(&mut rt, 0.5, turn), &[0.0, 30.0, 0.0]));
        assert!(near(&turned(&mut rt, 0.5, turn), &[0.0, 60.0, 0.0]));
        let done = turned(&mut rt, 0.5, turn);
        assert!((done[1] - 90.0).abs() < 0.05, "{done:?}");
        assert!((turned(&mut rt, 0.5, turn)[1] - 90.0).abs() < 0.05, "it stays there");
        let got = turned(&mut rt, 0.5, "L.angles = new Vec3(0, 0, 0); L.lookAtSmooth(new Vec3(10, 0, 0), 0)");
        assert!(near(&got, &[0.0; 3]));
        let got = turned(&mut rt, 0.1, "L.lookAtYawSmooth(new Vec3(10, 50, 0), 90)");
        assert!(near(&got, &[0.0, 45.0, 0.0]), "{got:?}");
        let got = turned(&mut rt, 0.1, "L.angles = new Vec3(0, 0, 0); L.lookAtYawSmooth(new Vec3(10, 50, 0), 90, new Vec3(0, 3, 0))");
        assert!(near(&got, &[0.0, 9.0, 0.0]), "{got:?}");
        let got = turned(&mut rt, 0.0, "L.angles = new Vec3(0, 0, 0); L.lookAtYawSmooth(new Vec3(10, 50, 0))");
        assert!(near(&got, &[0.0, 36.0, 0.0]), "360 degrees a second by default: {got:?}");
        assert!(near(&turned(&mut rt, 0.0, "L.lookAtSmooth(new Vec3(-10, 0, 0))"), &got), "no time, no turn");
        for bad in ["-1", "NaN", "Infinity", "'fast'"] {
            for f in ["lookAtSmooth", "lookAtYawSmooth"] {
                assert_eq!(js::<String>(&rt, &format!("shared.throws(() => L.{f}(new Vec3(1, 0, 0), {bad}))")), "Turn speed must be a finite non-negative number.");
            }
        }
    }

    #[test]
    fn smooth_look_at_leaves_an_aligned_layer_untouched() {
        let mut rt = tweens("lookat_aligned");
        rt.tick(0.0, 0.1);
        js::<bool>(&rt, "globalThis.E = __layers[9]; shared.angles = E.angles; E.lookAtSmooth(new Vec3(0, 0, 10)); E.lookAtYawSmooth(new Vec3(0, 5, 10)); true");
        assert!(js::<bool>(&rt, "E.angles === shared.angles"));
        assert!(rt.tick(0.0, 0.1).layers.iter().all(|l| l.id != 9));
    }

    #[test]
    fn set_material_property_reaches_every_pass_of_the_effect() {
        let (sc, a) = fixture_with("matprop", &[
            ("effects/t/effect.json", r#"{"passes": [{"material": "materials/t.json"}, {"material": "materials/t.json"}]}"#),
            ("effects/u/effect.json", r#"{"passes": [{"material": "materials/t.json"}]}"#),
            ("materials/t.json", r#"{"passes": [{"shader": "t"}]}"#),
            ("models/i.json", r#"{"material": "materials/t.json"}"#),
        ], serde_json::json!([{"id": 1, "name": "i", "image": "models/i.json", "size": "8 8", "effects": [
            {"file": "effects/u/effect.json", "name": "first"},
            {"file": "effects/t/effect.json", "name": "fx", "passes": [{"constantshadervalues": {"alpha": {"value": 0.5, "script": "export function init(v) { shared.fx = thisLayer.getEffect('fx'); }\nexport function update(v) { shared.seen = v; }"}}}]}
        ]}]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        rt.tick(0.0, 0.0);
        let fx = |rt: &mut ScriptRuntime, call: &str| {
            js::<bool>(rt, &format!("shared.fx.setMaterialProperty({call}); true"));
            rt.tick(0.1, 0.1).fx.iter().map(|f| (f.obj_id, f.fx_idx, f.pass_idx, f.name.to_lowercase(), f.vals, f.len)).collect::<Vec<_>>()
        };
        let both = |name: &str, vals: [f32; 4], len: usize| vec![(1, 1, 0, name.to_string(), vals, len), (1, 1, 1, name.to_string(), vals, len)];
        assert_eq!(fx(&mut rt, "'tint', new Vec4(1, 2, 3, 4)"), both("tint", [1.0, 2.0, 3.0, 4.0], 4));
        assert_eq!(fx(&mut rt, "'size', new Vec2(5, 6)"), both("size", [5.0, 6.0, 0.0, 0.0], 2));
        assert_eq!(fx(&mut rt, "'color', new Vec3(7, 8, 9)"), both("color", [7.0, 8.0, 9.0, 0.0], 3));
        assert_eq!(fx(&mut rt, "'color', 2"), both("color", [2.0, 0.0, 0.0, 0.0], 1), "the type follows the last value");
        assert_eq!(fx(&mut rt, "'Alpha', 0.25"), both("alpha", [0.25, 0.0, 0.0, 0.0], 1));
        rt.tick(0.2, 0.1);
        assert_eq!(js::<f64>(&rt, "shared.seen"), 0.25, "a script on that constant sees the new value");
        for bad in ["'tint', NaN", "'tint', 'red'", "'tint', null", "'tint', {}", "'tint'", "undefined, 1", "'tint', Object.assign(new Vec3(1, 1, 1), { z: Infinity })"] {
            assert!(fx(&mut rt, bad).is_empty(), "{bad}");
        }
        let safe = |rt: &ScriptRuntime, call: &str| assert_eq!(js::<String>(rt, &format!("globalThis.throws = f => {{ try {{ f(); }} catch (e) {{ return e.message; }} return 'no error'; }}; throws(() => {{ {call}; }})")), "no error", "{call}");
        for call in ["__layers[1].getEffect('missing').setMaterialProperty('x', 1)", "shared.fx.setMaterialProperty.call({}, 'x', 1)", "(0, shared.fx.setMaterialProperty)('x', 1)", "shared.fx.setMaterialProperty.call({ objId: 1, fxIdx: 9 }, 'x', 1)"] {
            safe(&rt, call);
        }
        assert!(rt.tick(0.3, 0.1).fx.is_empty());
        // new names run out, the ones in use keep working
        safe(&rt, &format!("for (let i = 0; i < {MAX_SCRIPT_FX}; i++) shared.fx.setMaterialProperty('n' + i, 1)"));
        let used = rt.tick(0.4, 0.1).fx.len();
        assert!((MAX_SCRIPT_FX - 16..=MAX_SCRIPT_FX).contains(&used), "{used}");
        assert!(fx(&mut rt, "'another', 1").is_empty());
        assert_eq!(fx(&mut rt, "'Alpha', 0.75"), both("alpha", [0.75, 0.0, 0.0, 0.0], 1));
    }

    #[test]
    fn resize_screen_is_called_on_changes_but_not_for_the_first_size() {
        let mut rt = family("resize", "export function init(v) { shared.sizes = []; return v; }\nexport function resizeScreen(size) { shared.sizes.push(size instanceof Vec2, size.x, size.y, engine.screenResolution.x); }");
        let sizes = |rt: &ScriptRuntime| js::<String>(rt, "shared.sizes.join()");
        rt.set_screen([1280.0, 1024.0]);
        rt.set_screen([1280.0, 1024.0]);
        rt.set_screen([f32::NAN, 0.0]);
        assert_eq!(sizes(&rt), "");
        rt.set_screen([800.0, 600.0]);
        rt.set_screen([800.0, 600.0]);
        assert_eq!(sizes(&rt), "true,800,600,800");
        // the first size may be the one the scene already has
        let mut rt = family("resize_same", "export function init(v) { shared.sizes = []; return v; }\nexport function resizeScreen(size) { shared.sizes.push(size.x); throw new Error('ignored'); }");
        let first = rt.screen;
        rt.set_screen(first);
        rt.set_screen([800.0, 600.0]);
        assert_eq!(sizes(&rt), "800");
    }

    #[test]
    fn media_status_comes_once_after_init_and_properties_carry_a_content_type() {
        let mut rt = family("media_status", "export function init(v) { shared.log = ['init']; return v; }
            export function mediaStatusChanged(e) { shared.log.push('status', e.enabled); }
            export function mediaPropertiesChanged(e) { shared.log.push(typeof e.contentType, e.contentType.length, e.title); }");
        assert!(rt.uses_media);
        rt.tick(0.0, 0.0);
        rt.media(&MediaEvent::Properties { title: "song".into(), artist: String::new(), album: String::new(), album_artist: String::new(), genres: String::new() });
        assert_eq!(js::<String>(&rt, "shared.log.join()"), "init,status,true,string,0,song");
        assert_eq!(js::<String>(&rt, "['UNKNOWN', 'MUSIC', 'VIDEO', 'IMAGE'].map(k => MediaPropertiesEvent['CONTENT_TYPE_' + k]).join()"), ",music,video,image");
        assert!(js::<bool>(&rt, "Object.isFrozen(MediaPropertiesEvent)"));
        assert!(family("media_status_only", "export function mediaStatusChanged() {}").uses_media);
        assert!(!family("media_status_none", KEEP).uses_media);
    }

    #[test]
    fn media_properties_carry_every_field_as_a_string() {
        let mut rt = family("media_props", "export function init(v) { return v; }
            export function mediaPropertiesChanged(e) { shared.e = e; shared.n = (shared.n || 0) + 1; }");
        rt.tick(0.0, 0.0);
        let keys = ["title", "artist", "subTitle", "albumTitle", "albumArtist", "genres", "contentType"];
        let read = |rt: &ScriptRuntime| keys.map(|k| js::<String>(rt, &format!("typeof shared.e.{k} === 'string' ? shared.e.{k} : 'not a string'")));
        rt.media(&MediaEvent::Properties { title: "T".into(), artist: "A".into(), album: "L".into(), album_artist: "C, D".into(), genres: "Rock,Jazz".into() });
        assert_eq!(read(&rt), ["T", "A", "", "L", "C, D", "Rock,Jazz", ""]);
        assert_eq!(js::<usize>(&rt, "Object.keys(shared.e).length"), keys.len());
        // player text stays text, whatever it holds
        let nasty = "'\"`\\ ${shared.n = 9} \n\r\t\0\u{2028}\u{2029} '}); shared.n = 9; ({x: ' </script> \u{1f3b5}é";
        rt.media(&MediaEvent::Properties { title: nasty.into(), artist: nasty.into(), album: nasty.into(), album_artist: nasty.into(), genres: nasty.into() });
        assert_eq!(read(&rt), [nasty, nasty, "", nasty, nasty, nasty, ""]);
        assert_eq!(js::<i32>(&rt, "shared.n"), 2);
        rt.media(&MediaEvent::Properties { title: String::new(), artist: String::new(), album: String::new(), album_artist: String::new(), genres: String::new() });
        assert_eq!(read(&rt), [""; 7]);
    }

    #[test]
    fn media_thumbnail_carries_a_high_contrast_color() {
        let mut rt = family("media_thumb", "export function init(v) { return v; }
            export function mediaThumbnailChanged(e) { const c = e.highContrastColor; shared.c = [c instanceof Vec3, c.x, c.y, c.z].join(); }");
        rt.tick(0.0, 0.0);
        for (primary, want) in [([1.0, 1.0, 0.0], "true,0,0,0"), ([0.0, 0.0, 0.5], "true,1,1,1")] {
            rt.media(&MediaEvent::Thumbnail { primary, secondary: [0.5; 3], tertiary: [0.5; 3] });
            assert_eq!(js::<String>(&rt, "shared.c"), want);
        }
    }

    #[test]
    fn media_thumbnail_carries_tertiary_and_text_colors() {
        let mut rt = family("media_thumb_text", "export function init(v) { return v; }
            export function mediaThumbnailChanged(e) { shared.c = [e.tertiaryColor, e.textColor].map(c => [c instanceof Vec3, c.x, c.y, c.z].join()).join(';'); }");
        rt.tick(0.0, 0.0);
        rt.media(&MediaEvent::Thumbnail { primary: [0.0; 3], secondary: [0.125; 3], tertiary: [1.0, 1.0, 0.5] });
        assert_eq!(js::<String>(&rt, "shared.c"), "true,1,1,0.5;true,1,1,0.5");
    }

    #[test]
    fn animate_stays_within_its_limit_when_a_setter_swaps_the_replaced_animation_for_another() {
        let rt = tweens("tween_limit_setter");
        js::<bool>(&rt, &format!("shared.s = {{ seconds: 1 }};
            shared.o = {{ v: 0, get x() {{ return this.v; }}, set x(v) {{ this.v = v; if (shared.old) {{ const old = shared.old; shared.old = null; old(); engine.animate({{ x: 0 }}, 'x', 1, shared.s); }} }} }};
            const first = engine.animate(shared.o, 'x', 1, shared.s); for (let i = 1; i < {MAX_TWEENS}; i++) engine.animate({{ x: 0 }}, 'x', 1, shared.s); shared.old = first; true"));
        assert_eq!(js::<usize>(&rt, "__tweens.length"), MAX_TWEENS);
        assert_eq!(js::<String>(&rt, "shared.throws(() => engine.animate(shared.o, 'x', 5, 6, shared.s))"), "Too many animations.");
        assert_eq!(js::<usize>(&rt, "__tweens.length"), MAX_TWEENS);
    }

    #[test]
    fn sound_layers_start_with_the_scenes_volume_and_playing_state() {
        let (sc, a) = fixture("sound_state", serde_json::json!([
            {"id": 1, "name": "t", "text": {"value": "x", "script": "export function init(v) { shared.init = thisScene.getLayer('loud').isPlaying(); return v; }"}},
            {"id": 2, "name": "loud", "sound": ["sounds/a.mp3"], "volume": 0.25},
            {"id": 3, "name": "quiet", "sound": ["sounds/a.mp3"], "volume": 0.5, "startsilent": true}
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        assert!(js::<bool>(&rt, "shared.init === true && __layers[2].isPlaying() && !__layers[3].isPlaying()"));
        assert_eq!(js::<String>(&rt, "[2, 3].map(i => __layers[i].volume).join()"), "0.25,0.5");
        js::<bool>(&rt, "__layers[3].play(); true");
        assert_eq!(rt.tick(0.0, 0.0).sounds, vec![(3, SoundCmd::Play(Some(0.5)))]);
    }

    #[test]
    fn a_script_on_an_animations_rate_leaves_its_blend_alone() {
        let files = [("models/i.json", r#"{"material": "materials/t.json"}"#), ("materials/t.json", r#"{"passes": [{"shader": "t"}]}"#)];
        let two = |v: f32| serde_json::json!({"value": v, "script": "export function update(v) { return 2; }"});
        let (sc, a) = fixture_with("anim_rate", &files, serde_json::json!([{"id": 1, "name": "i", "image": "models/i.json", "size": "8 8", "animationlayers": [
            {"animation": 7, "rate": two(1.0), "blend": 0.25}, {"animation": 8, "rate": 0.5, "blend": two(0.25)}, {"animation": 9, "rate": two(1.0), "blend": two(0.25)}
        ]}]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        let mut got: Vec<_> = rt.tick(0.0, 0.0).anims.iter().map(|a| (a.anim_idx, a.rate, a.blend)).collect();
        got.sort_by_key(|a| a.0);
        assert_eq!(got, [(0, Some(2.0), None), (1, None, Some(2.0)), (2, Some(2.0), Some(2.0))]);
    }

    #[test]
    fn effects_hand_out_their_materials() {
        let (sc, a) = fixture_with("materials", &[
            ("effects/t/effect.json", r#"{"passes": [{"material": "materials/a.json"}, {"command": "copy", "source": "x", "target": "y"}, {"material": "materials/B.json"}]}"#),
            ("materials/a.json", r#"{"passes": [{"shader": "t", "constantshadervalues": {"speed": 3}}]}"#),
            ("materials/B.json", r#"{"passes": [{"shader": "t", "constantshadervalues": {"speed": 4, "tint": "1 2 3"}}]}"#),
            ("models/i.json", r#"{"material": "materials/a.json"}"#),
        ], serde_json::json!([{"id": 1, "name": "i", "image": "models/i.json", "size": "8 8", "alpha": {"value": 1, "script": "export function init(v) { shared.fx = thisLayer.getEffect('fx'); shared.m = shared.fx.getMaterial(2); }"},
            "effects": [{"file": "effects/t/effect.json", "name": "fx", "passes": [{"constantshadervalues": {"speed": 5}}]}]}]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        rt.tick(0.0, 0.0);
        assert!(js::<bool>(&rt, "shared.fx.name === 'fx' && shared.fx.getMaterialCount() === 3"));
        assert!(js::<bool>(&rt, "shared.fx.getMaterial(0).speed === 5 && shared.m.speed === 4 && shared.m.tint.z === 3"), "the scene's value comes before the material file's");
        assert!(js::<bool>(&rt, "engine.isObjectValid(shared.m) && shared.fx.getMaterial(2) === shared.m && shared.fx.getMaterial('materials/b.JSON') === shared.m && shared.fx.getMaterial('materials/a.json') === shared.fx.getMaterial(0)"));
        assert!(js::<bool>(&rt, "[1, 3, -1, 0.5, NaN, 'nope', '2', null, undefined, {}].every(x => shared.fx.getMaterial(x) === null)"), "a copy pass has no material");
        js::<bool>(&rt, "shared.m.speed = 9; true");
        let got: Vec<_> = rt.tick(0.1, 0.1).fx.iter().map(|f| (f.obj_id, f.fx_idx, f.pass_idx, f.name.clone(), f.vals[0], f.len)).collect();
        assert_eq!(got, [(1, 0, 2, "speed".to_string(), 9.0, 1)]);
        js::<bool>(&rt, "shared.fx.setMaterialProperty('speed', 6); true");
        assert_eq!(js::<f64>(&rt, "shared.m.speed"), 6.0);
    }

    fn world(rt: &ScriptRuntime, id: i64) -> Vec<f64> {
        js(rt, &format!("__layers[{id}].getTransformMatrix().m"))
    }

    #[test]
    fn set_parent_moves_a_layer_in_the_hierarchy() {
        let mut rt = tweens("set_parent");
        js::<bool>(&rt, "globalThis.n = x => thisScene.getLayer(x); true");
        let kept = js::<String>(&rt, "JSON.stringify([n('d').origin, n('d').angles, n('d').scale])");
        js::<bool>(&rt, "n('d').setParent('b'); true");
        assert_eq!(js::<String>(&rt, "[n('d').getParent(), ...n('b').getChildren()].map(l => l.name).join()"), "b,c,d", "children stay in scene order");
        assert!(js::<bool>(&rt, "n('c').getChildren().length === 0"));
        assert_eq!(js::<String>(&rt, "JSON.stringify([n('d').origin, n('d').angles, n('d').scale])"), kept, "the local transform stays");
        let p = rt.tick(0.0, 0.0);
        assert_eq!(p.parents, [(8, Some(5))]);
        assert!(p.layers.iter().any(|l| l.id == 8), "the renderer updates its place");
        assert!(rt.tick(0.0, 0.0).parents.is_empty());
        for (code, want) in [("n('d').setParent(n('c'))", Some(7)), ("n('d').setParent(0)", Some(11)), ("n('d').setParent('5')", Some(5)), ("n('d').setParent('nope')", None), ("n('d').setParent('b'); n('d').setParent(null)", None), ("n('d').setParent('b'); n('d').setParent()", None)] {
            js::<bool>(&rt, &format!("{code}; true"));
            assert_eq!(rt.tick(0.0, 0.0).parents.last(), Some(&(8, want)), "{code}");
            assert_eq!(js::<Option<i64>>(&rt, "n('d').getParent()?.id ?? null"), want, "{code}");
        }
        js::<bool>(&rt, "n('d').setParent(null); true");
        assert!(rt.tick(0.0, 0.0).parents.is_empty(), "nothing changed");
    }

    #[test]
    fn set_parent_can_keep_the_layer_in_place() {
        for (tag, setup, call, parent) in [
            ("detach", "", "n('d').setParent(null, true)", None),
            ("up", "", "n('d').setParent('b', true)", Some(5)),
            ("attachment", "", "n('d').setParent('b', 'hand', true)", Some(5)),
            ("in", "", "n('a').setParent('b', true)", Some(5)),
        ] {
            let mut rt = tweens(&format!("adjust_{tag}"));
            // uneven scales under a rotation shear, which origin, angles and scale cannot hold
            js::<bool>(&rt, &format!("globalThis.n = x => thisScene.getLayer(x); n('c').scale = new Vec3(3, 3, 3); n('a').origin = new Vec3(4, 5, 6); n('a').scale = new Vec3(1, 2, 3); {setup}; true"));
            let id = if tag == "in" { 11 } else { 8 };
            let before = world(&rt, id);
            js::<bool>(&rt, &format!("{call}; true"));
            assert!(near(&world(&rt, id), &before), "{tag}: {:?} != {before:?}", world(&rt, id));
            assert_eq!(rt.tick(0.0, 0.0).parents, [(id, parent)], "{tag}");
        }
        // a parent squashed flat has no inverse: the values stay finite
        let rt = tweens("adjust_flat");
        js::<bool>(&rt, "globalThis.n = x => thisScene.getLayer(x); n('b').scale = new Vec3(0, 0, 0); n('a').setParent('b', true); true");
        assert!(world(&rt, 11).iter().all(|v| v.is_finite()));
        assert!(js::<bool>(&rt, "['origin', 'angles', 'scale'].every(k => [n('a')[k].x, n('a')[k].y, n('a')[k].z].every(Number.isFinite))"));
        // a parent with negative scale keeps the child's world orientation by flipping local scale
        let rt = tweens("adjust_neg_scale");
        js::<bool>(&rt, "globalThis.n = x => thisScene.getLayer(x); n('b').scale = new Vec3(-1, 1, 1); n('b').angles = new Vec3(0, 0, 0); n('a').origin = new Vec3(4, 5, 6); n('a').angles = new Vec3(0, 0, 0); n('a').scale = new Vec3(1, 2, 3); true");
        let before = world(&rt, 11);
        js::<bool>(&rt, "n('a').setParent('b', true); true");
        assert!(near(&world(&rt, 11), &before), "neg scale: {:?} != {before:?}", world(&rt, 11));
    }

    #[test]
    fn set_parent_refuses_circles() {
        for (tag, call, id) in [("self", "n('b').setParent('b')", 5), ("child", "n('b').setParent('c')", 5), ("grandchild", "n('b').setParent('d', true)", 5), ("nested", "n('c').setParent('d')", 7)] {
            let mut rt = tweens(&format!("circle_{tag}"));
            js::<bool>(&rt, "globalThis.n = x => thisScene.getLayer(x); true");
            assert_eq!(js::<String>(&rt, &format!("shared.throws(() => {call})")), "Invalid parent configuration.", "{tag}");
            assert!(js::<bool>(&rt, &format!("__layers[{id}].getParent() === null")), "{tag} detaches the layer");
            assert_eq!(rt.tick(0.0, 0.0).parents, if id == 7 { vec![(7, None)] } else { vec![] }, "{tag}");
        }
    }

    #[test]
    fn destroy_layer_removes_the_layer_after_the_frame() {
        let (sc, a) = fixture("destroy", serde_json::json!([
            {"id": 1, "name": "a", "text": {"value": "x", "script": "let l;\nexport function init(v) { shared.log = []; shared.layer = thisLayer; }
                export function update(v) { if (!shared.go) return; shared.go = false; l = thisScene.getLayer('b');
                    shared.seen = [thisScene.destroyLayer('b'), thisScene.destroyLayer(l), thisScene.destroyLayer('nope'), thisScene.getLayer('b') === null, thisScene.getLayerByID('2') === null, thisScene.getLayerIndex(l), thisScene.getLayerCount(), thisScene.enumerateLayers().length, engine.isObjectValid(l), thisScene.getLayer('c').getParent() === null].join(); }"}},
            {"id": 2, "name": "b", "alpha": {"value": 1, "script": "export function update(v) { shared.log.push('update'); }\nexport function destroy() { shared.log.push('destroy ' + thisLayer.name + ' ' + engine.isObjectValid(thisLayer)); }"}, "text": {"value": "y"}},
            {"id": 3, "name": "c", "parent": 2, "origin": "1 2 3", "text": {"value": "z"}},
            {"id": 4, "name": "b", "text": {"value": "second"}}
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        rt.tick(0.0, 0.0);
        js::<bool>(&rt, "shared.b = __layers[2]; shared.fade = engine.animate(shared.b, 'alpha', 0, { seconds: 1 }); shared.log.length = 0; shared.go = true; true");
        let p = rt.tick(0.1, 0.1);
        assert_eq!(js::<String>(&rt, "shared.seen"), "true,false,false,true,true,-1,3,3,true,true", "it is gone for lookups and getParent at once");
        assert_eq!(js::<String>(&rt, "shared.log.join()"), "update,destroy b true", "its scripts finish the frame");
        assert!(!p.layers.iter().find(|l| l.id == 2).unwrap().visible);
        assert_eq!(p.parents, [(3, None)], "children stay, detached");
        assert!(p.sounds.contains(&(2, SoundCmd::Stop)));
        assert!(js::<bool>(&rt, "!engine.isObjectValid(shared.b) && __layers[3].getParent() === null && thisScene.getLayer('b').id === 4 && thisScene.getLayerIndex('b') === 2 && shared.fade() === false"));
        js::<bool>(&rt, "shared.b.visible = true; shared.b.color = new Vec3(1, 1, 1); shared.b.play(); true");
        let p = rt.tick(0.2, 0.1);
        let dead = p.layers.iter().find(|l| l.id == 2).unwrap();
        assert!(!dead.visible && dead.color == [0.0; 3], "nothing brings it back, and a light stays dark");
        assert!(p.sounds.is_empty() && p.parents.is_empty());
        assert_eq!(js::<String>(&rt, "shared.log.join()"), "update,destroy b true");
        assert_eq!(js::<String>(&rt, "globalThis.__globalScope = true; const e = (() => { try { thisScene.destroyLayer('c'); } catch (e) { return e.message; } })(); globalThis.__globalScope = false; e"), "destroyLayer cannot be called from global scope.");
    }

    #[test]
    fn a_layer_destroyed_while_loading_is_gone_before_the_first_shown_frame() {
        let (mut rt, patch) = model_script("destroy_loading", "shared.md = make({}); shared.made = thisScene.createLayer({ model: shared.md }); shared.kept = thisScene.createLayer({ model: shared.md }, 0); thisScene.destroyLayer('first'); thisScene.destroyLayer(shared.made)");
        assert_eq!(patch.model_layers.iter().map(|l| l.index).collect::<Vec<_>>(), [0, 3], "indexes still count the scene's layers");
        let hidden: Vec<_> = rt.tick(0.0, 0.1).layers.iter().filter(|l| !l.visible).map(|l| l.id).collect();
        assert_eq!(hidden.len(), 2, "{hidden:?}");
        assert_eq!(js::<usize>(&rt, "thisScene.getLayerCount()"), 3);
    }

    #[test]
    fn a_listed_layer_stays_hidden_once_destroyed_and_its_timeline_cannot_show_it() {
        let mut rt = tweens("destroy_listed");
        js::<bool>(&rt, "shared.d = thisScene.enumerateLayers()[3]; thisScene.destroyLayer(shared.d); true");
        assert!(js::<bool>(&rt, "thisScene.getLayer('c').getChildren().length === 0"), "doomed child hidden from getChildren immediately");
        assert!(rt.tick(0.0, 0.1).layers.iter().any(|l| l.id == 8 && !l.visible));
        js::<bool>(&rt, "shared.d.alpha = 0.5; __layers[8].visible = true; true");
        assert!(rt.tick(0.0, 0.1).layers.iter().any(|l| l.id == 8 && !l.visible));
    }

    /// Loads `script` on a layer and returns what it left in `shared.r`.
    fn run_script(tag: &str, script: &str) -> String {
        let (sc, a) = fixture(tag, serde_json::json!([{"id": 1, "name": "t", "text": {"value": "x", "script": script}}]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        rt.tick(0.0, 0.0);
        js(&rt, "String(shared.r)")
    }

    #[test]
    fn exports_and_imports_work_anywhere_on_a_line() {
        for (i, (script, want)) in [
            ("let l; export function init(v) { l = 1; shared.r = l; }", "1"),
            ("let l=2;export let k=3;export function init(v){shared.r=l+k}export function update(v){shared.r+='u'}", "5u"),
            ("'use strict';import * as M from 'WEMath';import{mix as m}from\"WEMath\";export function init(v){shared.r=m(0,4,0.5)+(M.deg2rad>0?1:0)}", "3"),
            ("import {\n  mix,\n  smoothStep as s\n} from 'WEMath';\nexport function init(v) { shared.r = mix(1, 3, s(0, 1, 1)); }", "3"),
            ("var p = 1; export var scriptProperties = createScriptProperties().addSlider({ name: 's', value: 7 }).finish(); export function init(v) { shared.r = scriptProperties.s; }", "7"),
            ("/* a */ export /* b */ function // c\n init(v) { shared.r = 8; }", "8"),
            ("let go = v => { shared.r = 9; }; function up(v) { shared.r += 1; } export { go as init, up as update, go as default };", "10"),
            ("function init(v) { shared.r = 11; }\nexport { init }", "11"),
            ("let a = 1; export default function init(v) { shared.r = 12; }", "12"),
            ("export default { a: 1, b: [2] }; export function init(v) { shared.r = 13; }", "13"),
            ("let i = 8; i++ / 2; let q = '/'; export function init(v) { shared.r = i + q; }", "9/"),
            ("export{mix as go,smoothStep}from'WEMath';export function init(v){shared.r=go(0,2,1)}", "2"),
            ("export { a as update } from 'missing'; export function init(v) { shared.r = 1; }", "1"),
            ("export default () => {}\nexport function init(v) { shared.r = 14; }", "14"),
            ("\u{a0}export function init(v) { shared.r = 15; }\r\n\u{a0}export function update(v) { shared.r += 1; }", "16"),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(run_script(&format!("export_{i}"), script), want, "{script}");
        }
        let mut names = vec![];
        strip_es_module("export let a = 1; export const b = 2;export function* c() {} export async function d() {} class E {} export { E as F };export class G {}", Some(&mut names));
        assert_eq!(names, ["a", "b", "c", "d", "F", "G"]);
    }

    #[test]
    fn export_and_import_in_text_are_left_alone() {
        let script = r#"
            // it's; export function init(v) { shared.r = 'comment'; }
            /* don't
            export function init(v) { shared.r = 'block'; }
            */
            const s = "; export let a = 'x'", q = '\'; import b from "c"; export { d }', re = /["'`/]export let [/`]+/g;
            const t = `
            export function init(v) {} ${ [1, 2].map(n => { return `${n}; export var e`; }).join("}") } import * as f from 'g'`;
            const o = { export: 1, import: 2 }, half = (o.export + o.import) / 2 / 1; const more = o . export;
            export function init(v) { shared.r = [s, q, re.source, t.split('\n')[1].trim(), half, more].join('|'); }"#;
        assert_eq!(
            run_script("export_text", script),
            r#"; export let a = 'x'|'; import b from "c"; export { d }|["'`/]export let [/`]+|export function init(v) {} 1; export var e}2; export var e import * as f from 'g'|1.5|1"#
        );
        // nothing here is module syntax, broken code included
        for same in [
            "", "'export let a", "\"export let a\\", "`export let a", "`${export", "`${`", "/* export let a", "// export let a", "/export let a/", "/[/]export let a/", "a / b; c /export", "export", "import", "export +", "import(", "import('x')",
            "import.meta", "import x from y", "import {a} from", "import 'x", "export {", "exports let a", "reexport let a", "$export let a", "\u{e9}export let a", "x.export let", "}}}} `", "\u{1f600} '\u{1f600}\\\u{1f600}' `\u{1f600}` /\u{1f600}\\\u{1f600}/",
        ] {
            assert_eq!(strip_es_module(same, None), same);
        }
        // a lone quote only spoils its own line
        assert_eq!(strip_es_module("it's\nexport let a = 1;", None), "it's\nlet a = 1;");
    }

    #[test]
    fn effects_are_counted_and_found_by_index() {
        let (sc, a) = fixture_with("fxcount", &[
            ("effects/t/effect.json", r#"{"passes": [{"material": "materials/t.json"}]}"#),
            ("materials/t.json", r#"{"passes": [{"shader": "t"}]}"#),
            ("models/i.json", r#"{"material": "materials/t.json"}"#),
        ], serde_json::json!([
            {"id": 1, "name": "i", "image": "models/i.json", "size": "8 8", "alpha": {"value": 1, "script": "export function init(v) { shared.l = thisLayer; shared.b = thisLayer.getEffect('b'); }"}, "effects": [
                {"file": "effects/t/effect.json", "name": "a"}, {"file": "effects/t/effect.json", "name": "b"}, {"file": "effects/t/effect.json"}]},
            {"id": 2, "name": "plain", "text": {"value": "x"}}
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        rt.tick(0.0, 0.0);
        assert_eq!(js::<String>(&rt, "[shared.l, thisScene.getLayer('plain'), thisScene.createLayer()].map(l => l.getEffectCount()).join()"), "3,0,0");
        assert_eq!(js::<String>(&rt, "[0, 1, 2].map(i => shared.l.getEffect(i)).map(e => e.name + e.getMaterialCount() + e.visible).join()"), "a1true,b1true,1true");
        assert!(js::<bool>(&rt, "shared.l.getEffect(1) === shared.b && shared.l.getEffect(0) === shared.l.getEffect(0)"));
        assert!(js::<bool>(&rt, "[3, -1, 0.5, NaN, Infinity].every(i => shared.l.getEffect(i) === null) && thisScene.getLayer('plain').getEffect(0) === null"));
        js::<bool>(&rt, "for (let i = 0; i < shared.l.getEffectCount(); i++) { const e = shared.l.getEffect(i); e.setMaterialProperty('x', i); e.visible = false; } true");
        let p = rt.tick(0.1, 0.1);
        assert_eq!(p.fx.iter().map(|f| (f.obj_id, f.fx_idx, f.vals[0])).collect::<Vec<_>>(), [(1, 0, 0.0), (1, 1, 1.0), (1, 2, 2.0)]);
        // the renderer can only take out effects the scene loader found a script for
        assert_eq!(p.fx_vis, [(1, 1, false)]);
        assert_eq!(js::<String>(&rt, "[0, 1, 2].map(i => shared.l.getEffect(i).visible).join()"), "true,false,true");
    }

    #[test]
    fn effects_named_like_object_members_are_only_themselves() {
        let names = ["__proto__", "toString"];
        let fx: Vec<_> = names.iter().map(|n| serde_json::json!({"file": "effects/t/effect.json", "name": n})).collect();
        let (sc, a) = fixture_with("fxproto", &[
            ("effects/t/effect.json", r#"{"passes": [{"material": "materials/t.json"}]}"#),
            ("materials/t.json", r#"{"passes": [{"shader": "t"}]}"#),
            ("models/i.json", r#"{"material": "materials/t.json"}"#),
        ], serde_json::json!([
            {"id": 1, "name": "i", "image": "models/i.json", "size": "8 8", "alpha": {"value": 1, "script": "export function init(v) { shared.l = thisLayer; shared.fx = [thisLayer.getEffect('__proto__'), thisLayer.getEffect('toString')]; }"}, "effects": fx},
            {"id": 2, "name": "plain", "text": {"value": "x"}}
        ]));
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        assert!(js::<bool>(&rt, "['__proto__', 'toString'].every((n, i) => shared.l.getEffect(n) === shared.l.getEffect(i) && shared.l.getEffect(n).getMaterialCount() === 1)"));
        // the stand-in for a missing effect has no materials, on a layer without effects too
        for n in ["constructor", "valueOf", "hasOwnProperty", "0", "missing"] {
            assert!(js::<bool>(&rt, &format!("[shared.l, thisScene.getLayer('plain'), __layers[2]].every(l => {{ const e = l.getEffect('{n}'); return e.visible === true && e.getMaterialCount() === 0 && e.getMaterial(0) === null && e.getMaterial('x') === null; }})")), "{n}");
        }
        assert!(js::<bool>(&rt, "thisScene.getLayer('plain').getEffect('__proto__').getMaterialCount() === 0 && ({}).fxIdx === undefined"));
    }

    #[test]
    fn a_failed_update_loop_does_not_leave_update_running() {
        let (mut rt, _) = model_script("updating", "shared.md = make({}); shared.throws = throws; shared.tri = tri");
        js::<bool>(&rt, "globalThis.kept = __scripts; globalThis.__scripts = null; true");
        rt.tick(0.1, 0.1);
        js::<bool>(&rt, "globalThis.__scripts = kept; true");
        assert_eq!(js::<String>(&rt, "shared.throws(() => shared.md.replaceData({ vertexBuffer: shared.tri(1) }))"), "no error");
    }

    /// A 2D text layer `t` with every layout property set, `plain` with none, two sounds, an image and a particle system.
    fn props_scene(tag: &str, script: &str) -> ScriptRuntime {
        let (sc, a) = fixture_with(tag, &[
            ("materials/t.json", r#"{"passes": [{"shader": "t"}]}"#),
            ("models/i.json", r#"{"material": "materials/t.json"}"#),
            ("particles/p.json", "{}"),
        ], serde_json::json!([
            {"id": 1, "name": "t", "pointsize": 14, "padding": "24 8", "horizontalalign": "right", "verticalalign": "top", "anchor": "topright", "limitwidth": true, "maxwidth": 300.5,
                "limitrows": false, "maxrows": 3, "limituseellipsis": true, "blockalign": true, "opaquebackground": true, "backgroundcolor": "0.25 0.5 1",
                "text": {"value": "x", "script": script}},
            {"id": 2, "name": "plain", "text": {"value": "y"}},
            {"id": 3, "name": "loop", "sound": ["sounds/a.mp3"]},
            {"id": 4, "name": "random", "sound": ["sounds/a.mp3"], "playbackmode": "random", "mintime": 2, "maxtime": 6.5},
            {"id": 5, "name": "image", "image": "models/i.json", "size": "8 8", "alignment": "topleft"},
            {"id": 6, "name": "particle", "particle": "particles/p.json", "instanceoverride": {"id": 9, "size": 2}}
        ]));
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        js::<bool>(&rt, "globalThis.T = __layers[1]; globalThis.P = __layers[2]; globalThis.S = __layers[3]; globalThis.R = __layers[4]; globalThis.I = __layers[5]; globalThis.text = l => [l.pointsize, l.padding.x, l.padding.y, l.horizontalalign, l.verticalalign, l.anchor, l.limitwidth, l.maxwidth, l.limitrows, l.maxrows, l.limituseellipsis, l.blockalign, l.opaquebackground, l.backgroundcolor.x, l.backgroundcolor.y, l.backgroundcolor.z].join(); true");
        rt
    }

    const KEEP_ALIGNMENT: &str = "export function init(v) { shared.unused = l => [l.alignment, l.maxrows]; return v; }";

    fn text_spec() -> (TextSpec, String) {
        let spec = TextSpec { font_path: "fonts/own.ttf".into(), point_size: 1.0, halign: HAlign::Left, valign: VAlign::Top, padding: [0.0; 2], limit_width: false, max_width: 1.0, max_rows: None, ellipsis: false, opaque_bg: false, bg_color: [0.0; 3], block_align: false };
        (spec, String::new())
    }

    #[test]
    fn text_layers_start_with_the_scenes_layout() {
        let mut rt = props_scene("text_read", KEEP_ALIGNMENT);
        assert_eq!(js::<String>(&rt, "text(T)"), "14,24,8,right,top,topright,true,300.5,false,3,true,true,true,0.25,0.5,1");
        assert_eq!(js::<String>(&rt, "text(P)"), "24,32,32,center,center,none,false,500,false,1,false,false,false,0,0,0");
        assert!(js::<bool>(&rt, "T.padding instanceof Vec2 && T.backgroundcolor instanceof Vec3 && T.playbackmode === undefined && S.pointsize === undefined && I.pointsize === undefined && T.alignment === undefined"));
        // reading changes nothing, and neither does writing to the copy a vector property hands out
        js::<bool>(&rt, "T.padding.x = 99; T.backgroundcolor.x = 0; true");
        assert_eq!(js::<String>(&rt, "[T.padding.x, T.backgroundcolor.x].join()"), "24,0.25");
        let p = rt.tick(0.0, 0.0);
        assert!(p.texts.is_empty() && p.sound_props.is_empty() && p.alignments.is_empty());
    }

    #[test]
    fn objects_that_share_an_id_do_not_stop_the_scripts() {
        let (sc, a) = fixture("props_dup", serde_json::json!([
            {"name": "a", "text": {"value": "x", "script": "export function init(v) { shared.r = thisLayer.pointsize; return v; }"}},
            {"name": "b", "pointsize": 9, "text": {"value": "y"}},
            {"name": "c", "sound": ["sounds/a.mp3"]}
        ]));
        let rt = ScriptRuntime::new(&sc, &a);
        let _ = std::fs::remove_dir_all(&a.dir);
        assert!(js::<bool>(&rt.unwrap(), "typeof shared.r === 'number'"));
    }

    #[test]
    fn scripts_change_how_text_is_laid_out() {
        let mut rt = props_scene("text_write", KEEP_ALIGNMENT);
        js::<bool>(&rt, "T.pointsize = 20; T.padding = new Vec2(1, 2); T.horizontalalign = 'left'; T.verticalalign = 'bottom'; T.anchor = 'bottom'; T.limitwidth = false; T.maxwidth = 64; T.limitrows = true; T.limituseellipsis = false; T.blockalign = false; T.opaquebackground = false; T.backgroundcolor = new Vec3(1, 0, 0.5); true");
        let p = rt.tick(0.1, 0.1);
        assert_eq!(p.texts.iter().map(|t| t.id).collect::<Vec<_>>(), [1], "one patch for all of a layer's changes");
        let (mut spec, mut anchor) = text_spec();
        p.texts[0].apply(&mut spec, &mut anchor);
        assert_eq!((spec.font_path.as_str(), anchor.as_str()), ("fonts/own.ttf", "bottom"));
        assert_eq!((spec.point_size, spec.padding, spec.halign, spec.valign), (20.0, [1.0, 2.0], HAlign::Left, VAlign::Bottom));
        assert_eq!((spec.limit_width, spec.max_width, spec.max_rows), (false, 64.0, Some(3)), "limitrows brings back the scene's maxrows");
        assert_eq!((spec.ellipsis, spec.block_align, spec.opaque_bg, spec.bg_color), (false, false, false, [1.0, 0.0, 0.5]));
        assert!(rt.tick(0.2, 0.1).texts.is_empty());
        js::<bool>(&rt, "T.pointsize = 20; T.padding = new Vec2(1, 2); T.anchor = 'bottom'; T.limitrows = 1; true");
        assert!(rt.tick(0.3, 0.1).texts.is_empty(), "the same value again is no change");
        js::<bool>(&rt, "T.limitrows = false; T.maxrows = 7.9; true");
        let p = rt.tick(0.4, 0.1);
        p.texts[0].apply(&mut spec, &mut anchor);
        assert_eq!((spec.max_rows, js::<f64>(&rt, "T.maxrows")), (None, 7.0));
    }

    #[test]
    fn bad_text_layout_values_do_no_harm() {
        let mut rt = props_scene("text_bad", KEEP_ALIGNMENT);
        let before = js::<String>(&rt, "text(T)");
        js::<bool>(&rt, "for (const v of [NaN, Infinity, -Infinity, 1e300, undefined, null, {}, 'big', [], () => 1]) { T.pointsize = v; T.maxwidth = v; T.maxrows = v; } for (const v of [undefined, null, { x: NaN, y: 1 }, { x: 1, y: Infinity }, 1e300]) { T.padding = v; T.backgroundcolor = v; } for (const v of [undefined, null, 7, {}, true]) { T.horizontalalign = v; T.verticalalign = v; T.anchor = v; } true");
        assert_eq!(js::<String>(&rt, "text(T)"), before);
        assert!(rt.tick(0.1, 0.1).texts.is_empty());
        // wallpaper64.exe takes a name it does not know as the first of that property's names
        js::<bool>(&rt, "T.horizontalalign = 'RIGHT'; T.verticalalign = 'constructor'; T.anchor = ''; true");
        assert_eq!(js::<String>(&rt, "[T.horizontalalign, T.verticalalign, T.anchor].join()"), "left,center,none");
        // numbers out of range stay readable, but the renderer gets ones it can draw
        js::<bool>(&rt, "T.pointsize = -5; T.padding = new Vec2(1e30, -1); T.maxwidth = 1e30; T.limitrows = true; T.maxrows = -2; T.backgroundcolor = new Vec3(9, -9, 0.5); true");
        assert_eq!(js::<String>(&rt, "[T.pointsize, T.maxrows, T.backgroundcolor.x].join()"), "-5,-2,9");
        let (mut spec, mut anchor) = text_spec();
        rt.tick(0.2, 0.1).texts[0].apply(&mut spec, &mut anchor);
        assert_eq!((spec.point_size, spec.padding, spec.max_width, spec.max_rows, spec.bg_color), (0.0, [4096.0, 0.0], 65536.0, Some(1), [1.0, 0.0, 0.5]));
        // a script that reaches the values behind the properties cannot send anything else either
        js::<bool>(&rt, "Object.assign(T.__props.vals, { pointsize: 'x', padding: 7, horizontalalign: {}, anchor: 5, maxrows: null, backgroundcolor: [1] }); T.limitwidth = false; true");
        rt.tick(0.3, 0.1).texts[0].apply(&mut spec, &mut anchor);
        assert_eq!((spec.point_size, spec.padding, spec.halign, anchor.as_str(), spec.max_rows, spec.bg_color), (0.0, [0.0; 2], HAlign::Center, "none", Some(1), [1.0, 0.0, 0.0]));
    }

    #[test]
    fn text_layout_changes_work_wherever_scripts_run() {
        let mut rt = props_scene("text_places", "
            export function init(v) { thisLayer.pointsize = 15; return v; }
            export function update(v) { if (engine.runtime === 1) { thisObject.getAnimation(); thisObject.pointsize = 16; } return v; }");
        let size = |p: ScriptPatch| p.texts.iter().map(|t| (t.id, t.spec.point_size)).collect::<Vec<_>>();
        assert_eq!(size(rt.tick(0.0, 0.0)), [(1, 15.0)], "init's change comes with the load tick");
        assert_eq!(size(rt.tick(1.0, 0.1)), [(1, 16.0)], "through the thisObject of a script that uses getAnimation");
        js::<bool>(&rt, "thisScene.enumerateLayers()[1].pointsize = 30; true");
        assert_eq!(size(rt.tick(2.0, 0.1)), [(2, 30.0)]);
        js::<bool>(&rt, "engine.animate(T, 'pointsize', 0, 20, { seconds: 1 }); true");
        rt.tick(3.0, 0.5);
        assert_eq!(size(rt.tick(3.5, 0.5)), [(1, 10.0)]);
    }

    #[test]
    fn text_layers_report_the_size_they_are_drawn_at() {
        let mut rt = props_scene("text_size", KEEP_ALIGNMENT);
        rt.set_text_sizes(&[(1, [312.0, 40.0]), (404, [1.0, 1.0]), (2, [f32::NAN, 5.0])]);
        assert_eq!(js::<String>(&rt, "[T.size.x, T.size.y, Number.isFinite(P.size.x), T.size instanceof Vec2].join()"), "312,40,true,true");
    }

    #[test]
    fn long_names_shrink_to_fit_in_an_installed_scene() {
        let Some((_, a)) = load_ws("3860990311") else { return };
        // its script only runs with the name switched on
        let sc = scene::load_with_props(&a, &HashMap::from([("nickligado".to_string(), true.into())]), Default::default()).unwrap();
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        rt.tick(0.0, 0.0);
        let id = js::<i64>(&rt, "thisScene.getLayer('Nick').id");
        assert_eq!(js::<f64>(&rt, "thisScene.getLayer('Nick').pointsize"), 14.0);
        // 2048 px of text at size 14, 740 allowed
        rt.set_text_sizes(&[(id, [2048.0, 100.0])]);
        let p = rt.tick(0.1, 0.1);
        assert_eq!(p.texts.iter().filter(|t| t.id == id).map(|t| t.spec.point_size).collect::<Vec<_>>(), [5.0]);
    }

    #[test]
    fn scripts_change_how_sounds_repeat() {
        let mut rt = props_scene("sound_props", KEEP_ALIGNMENT);
        assert_eq!(js::<String>(&rt, "[S, R].map(s => [s.playbackmode, s.mintime, s.maxtime]).join()"), "loop,1,5,random,2,6.5");
        js::<bool>(&rt, "S.playbackmode = 'random'; S.mintime = 0.5; S.maxtime = 2; R.maxtime = 6.5; true");
        assert_eq!(rt.tick(0.1, 0.1).sound_props, [SoundPatch { id: 3, mode: "random".into(), mintime: 0.5, maxtime: 2.0 }]);
        js::<bool>(&rt, "R.playbackmode = 'shuffle'; for (const v of [NaN, '3', null, undefined, Infinity]) R.mintime = v; R.maxtime = -4; true");
        assert_eq!(js::<String>(&rt, "[R.playbackmode, R.mintime, R.maxtime].join()"), "loop,2,-4");
        assert_eq!(rt.tick(0.2, 0.1).sound_props, [SoundPatch { id: 4, mode: "loop".into(), mintime: 2.0, maxtime: 0.0 }], "a wait is never negative");
        js::<bool>(&rt, "R.maxtime = 1e30; true");
        assert_eq!(rt.tick(0.3, 0.1).sound_props[0].maxtime, 86400.0);
        assert!(rt.tick(0.4, 0.1).sound_props.is_empty());
    }

    #[test]
    fn scripts_change_an_images_alignment() {
        let mut rt = props_scene("alignment", KEEP_ALIGNMENT);
        assert_eq!(js::<String>(&rt, "I.alignment"), "topleft");
        js::<bool>(&rt, "I.alignment = 'bottomright'; true");
        assert_eq!(rt.tick(0.1, 0.1).alignments, [(5, "bottomright".to_string())]);
        js::<bool>(&rt, "I.alignment = 'bottomright'; I.alignment = null; true");
        assert!(rt.tick(0.2, 0.1).alignments.is_empty());
        js::<bool>(&rt, "I.alignment = 'middle'; true");
        assert_eq!(rt.tick(0.3, 0.1).alignments, [(5, "center".to_string())]);
    }

    #[test]
    fn particle_brightness_starts_at_one() {
        let mut rt = props_scene("particle_brightness", "export function init(v) { shared.i = thisScene.getLayer('particle').instance; shared.seen = [shared.i.brightness, shared.i.size].join(); return v; }");
        assert_eq!(js::<String>(&rt, "shared.seen"), "1,2");
        js::<bool>(&rt, "shared.i.brightness *= 3; true");
        assert_eq!(rt.tick(0.1, 0.1).fx.iter().map(|f| (f.obj_id, f.fx_idx, f.name.as_str(), f.vals[0])).collect::<Vec<_>>(), [(6, scene::INSTANCE_PASS, "brightness", 3.0)]);
    }

    #[test]
    fn exports_of_whole_declarations_and_commented_lists() {
        for (script, want) in [
            ("export let a = 1, b = 2;", "a b"),
            ("export const { a, b: c, d = f(1, 2), ...e } = o, g = 1;", "a c d e g"),
            ("export var [a, , { b: [c = [1, 2]] = [] }, ...d] = o;", "a c d"),
            ("export const { ['x' + y]: a, 'b c': d, 1: e } = o;", "a d e"),
            ("export let a = f(1, [2, 3], { x: 4, y }), b = `,${ [1, `}`, 2] },`, c = ', d', e = /[,/], f/g, g;", "a b c e g"),
            ("export let a = (1, 2) / 3, b = x => { let q, r; }, c", "a b c"),
            ("export let a = 1\nlet x = 2, y = 3;", "a"),
            ("export let a\nf(), y", "a"),
            ("export let a = 1 // one, two\n , b = 2 +\n 3, c = o\n .p, d /* e, f */ = i++\nx, y", "a b c d"),
            ("export let a = () => {}\nx, y", "a"),
            ("export async function* a(b, c) {} export class D extends E {}", "a D"),
            ("export { a, // not this, nor }\n b as c /* as d } */, e /* x */ as /* y */ f };", "a c f"),
            ("export let", ""), ("export const {", ""), ("export const { a", "a"), ("export let a = '", "a"), ("export let a = `${", "a"), ("export const { a: 1 } = o", ""),
        ] {
            let mut names = vec![];
            strip_es_module(script, Some(&mut names));
            assert_eq!(names.join(" "), want, "{script}");
        }
        // patterns are walked, not recursed into
        strip_es_module(&format!("export const {}", "[{a:".repeat(200_000)), Some(&mut vec![]));
        assert_eq!(run_script("export_const", "export const { x, y } = { x: 1, y: 2 }; export let a = 3, b = 4; export function init(v) { shared.r = [x, y, a, b].join(); }"), "1,2,3,4");
        assert_eq!(run_script("export_comment", "function go(v) { shared.r = 5; }\nexport { /* } */ go as init // , x }\n};"), "5");
        assert_eq!(run_script("import_comment", "import { mix /* it's \"it\" */ as m } from 'WEMath'; export function init(v) { shared.r = m(0, 4, 0.5); }"), "2");
    }

    #[test]
    fn modules_hand_out_every_name_a_declaration_makes() {
        let (sc, a) = fixture_with("module_names", &[("scripts/jsmodules/wemath.js", "export const deg2rad = 2, { rad2deg, mix: lerp } = { rad2deg: 3, mix: () => 4 };\nexport { lerp as /* the old name */ mix };")],
            serde_json::json!([{"id": 1, "name": "t", "text": {"value": "x", "script": "import * as M from 'WEMath'; export function init(v) { shared.r = [M.deg2rad, M.rad2deg, M.lerp(), M.mix()].join(); }"}}]));
        let rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        assert_eq!(js::<String>(&rt, "shared.r"), "2,3,4,4");
    }

    #[test]
    fn sort_layer_moves_a_layer_to_an_index() {
        let mut rt = tweens("sort");
        let order = |rt: &ScriptRuntime| js::<String>(rt, "thisScene.enumerateLayers().map(l => l.name).join('')");
        assert_eq!(order(&rt), "abcd7");
        for (call, want, ids) in [
            ("L, 2", "bcad7", Some(vec![5, 7, 11, 8, 9])),
            ("'d', 0", "dbca7", Some(vec![8, 5, 7, 11, 9])),
            ("'5', 3", "dcab7", Some(vec![8, 7, 11, 5, 9])),
            ("0, 1", "cdab7", Some(vec![7, 8, 11, 5, 9])),
            ("'c', 99", "dab7c", Some(vec![8, 11, 5, 9, 7])),
            ("'d', -1", "ab7cd", Some(vec![11, 5, 9, 7, 8])),
            ("'b', 0.9", "ba7cd", Some(vec![5, 11, 9, 7, 8])),
            ("'c', NaN", "cba7d", Some(vec![7, 5, 11, 9, 8])),
            ("'b', 1", "cba7d", None),
        ] {
            assert!(js::<bool>(&rt, &format!("thisScene.sortLayer({call})")), "{call}");
            assert_eq!(order(&rt), want, "{call}");
            assert_eq!(rt.tick(0.0, 0.1).order, ids, "{call}");
        }
        assert!(js::<bool>(&rt, "thisScene.getLayerIndex('d') === 4 && thisScene.getLayer(0).name === 'c'"));
        assert!(js::<bool>(&rt, "[['nope', 0], [null, 0], [{}, 0], [-1, 0], [0.5, 0], [L], [L, '0'], [L, null], [L, {}], []].every(a => thisScene.sortLayer(...a) === false)"));
        assert_eq!(order(&rt), "cba7d");
        assert_eq!(rt.tick(0.0, 0.1).order, None);
        assert_eq!(js::<String>(&rt, "globalThis.__globalScope = true; const e = shared.throws(() => thisScene.sortLayer(L, 0)); globalThis.__globalScope = false; e"), "sortLayer cannot be called from global scope.");
        // a destroyed layer is out of the order, and cannot be sorted
        assert!(js::<bool>(&rt, "thisScene.sortLayer('d', 0); shared.gone = thisScene.getLayer('d'); thisScene.destroyLayer('d'); !thisScene.sortLayer(shared.gone, 1)"));
        assert_eq!(rt.tick(0.0, 0.1).order, Some(vec![7, 5, 11, 9]));
    }

    #[test]
    fn layers_sorted_while_loading_reach_the_renderer_with_the_layers_scripts_made() {
        let (mut rt, patch) = model_script("sort_loading", "const made = thisScene.createLayer({ model: make({}), name: 'made' }); thisScene.sortLayer(made, 0); thisScene.sortLayer('first', 99)");
        let made = patch.model_layers[0].id;
        assert_eq!((patch.model_layers[0].index, patch.order), (0, Some(vec![made, 2, 3, 1])));
        assert_eq!(rt.tick(0.0, 0.1).order, None);
    }

    #[test]
    fn replace_data_swaps_the_geometry() {
        let (mut rt, _) = model_script("replace", "shared.md = make({}); shared.fixed = make({ isVertexBufferDynamic: false }); shared.fill = (n, x) => tri(n).fill(x); shared.throws = throws");
        // more vertices than the buffer had, on data that is not dynamic, in each way to pass a shape
        for (arg, len) in [("{ vertexBuffer: shared.fill(3, 1) }", 63), ("[{ vertexBuffer: shared.fill(1, 1), vertexFormat: ['position', 'uvVec4'], material: 'materials/m.json', indexBuffer: null }]", 21), ("{ shapes: [{ vertexBuffer: shared.fill(2, 1) }, null] }", 42)] {
            js::<bool>(&rt, &format!("shared.fixed.replaceData({arg}); true"));
            assert_eq!(rt.tick(0.1, 0.1).model_verts, [(2, vec![1.0; len])], "{arg}");
        }
        // the new size and flag count from here on
        assert_eq!(js::<String>(&rt, "shared.throws(() => shared.fixed.applyData({ vertexBuffer: shared.fill(1, 1) }))"), "Model data not created as dynamic");
        js::<bool>(&rt, "shared.fixed.replaceData({ vertexBuffer: shared.fill(2, 1), isVertexBufferDynamic: true }); shared.fixed.applyData({ vertexBuffer: shared.fill(2, 5) }); true");
        assert_eq!(rt.tick(0.1, 0.1).model_verts, [(2, vec![5.0; 42])]);
        assert!(js::<String>(&rt, "shared.throws(() => shared.fixed.applyData({ vertexBuffer: shared.fill(3, 1) }))").starts_with("Vertex buffer size cannot increase"));
        // a refused call changes nothing
        for (arg, want) in [
            ("", "Shapes missing."), ("[]", "Shapes missing."), ("{ shapes: [] }", "Shapes missing."), ("7", "Shapes missing."),
            ("[{}, {}]", "Only one shape"), ("{ indexBuffer: new Uint16Array(3) }", "Only one shape"),
            ("{ vertexFormat: ['position'], vertexBuffer: shared.fill(1, 1) }", "Only the vertex format"),
            ("{ material: 'materials/other.json', isVertexBufferDynamic: false }", "Material cannot be changed"),
            ("{ vertexBuffer: null }", "Vertex buffer missing."), ("{ vertexBuffer: new Float32Array(8), isVertexBufferDynamic: false }", "Inconsistent vertex buffer size"),
            ("{ vertexBuffer: new Float32Array(7 * 65537) }", "Vertex buffer size cannot increase"),
        ] {
            let got = js::<String>(&rt, &format!("shared.throws(() => shared.fixed.replaceData({arg}))"));
            assert!(got.starts_with(want), "{arg}: {got}");
        }
        assert!(rt.tick(0.1, 0.1).model_verts.is_empty());
        assert_eq!(js::<String>(&rt, "shared.throws(() => shared.fixed.applyData({ vertexBuffer: shared.fill(1, 1) }))"), "no error");
        // null deletes the shape: nothing is left to draw or to update until it is replaced again
        js::<bool>(&rt, "shared.md.replaceData([null]); true");
        assert!(rt.tick(0.1, 0.1).model_verts.iter().any(|(id, v)| *id == 1 && v.iter().all(|f| *f == 0.0)));
        assert_eq!(js::<String>(&rt, "shared.throws(() => shared.md.applyData({ vertexBuffer: shared.fill(1, 1) }))"), "Cannot add shapes in IModelData.applyData");
        assert_eq!(js::<String>(&rt, "shared.throws(() => shared.md.replaceData({}))"), "Vertex buffer missing.");
        js::<bool>(&rt, "shared.md.replaceData({ vertexBuffer: shared.fill(1, 3) }); true");
        assert_eq!(rt.tick(0.1, 0.1).model_verts, [(1, vec![3.0; 21])]);
    }

    #[test]
    fn replace_data_while_loading_changes_what_is_created_and_update_may_not_call_it() {
        let (_, patch) = model_script("replace_loading", "const md = make({}); md.applyData({ vertexBuffer: tri(1) }); md.replaceData({ vertexBuffer: tri(2).fill(4), material: 'materials/n.json' }); thisScene.createLayer(md)");
        assert_eq!(patch.models, [ModelData { id: 1, material: "materials/n.json".into(), verts: vec![4.0; 42] }]);
        assert!(patch.model_verts.is_empty());
        // while loading any material can be named, so only a missing one is refused; afterwards none can
        let (rt, _) = model_script("replace_material", "shared.md = make({}); shared.throws = throws; shared.r = ['', null, 7].map(material => throws(() => shared.md.replaceData({ material }))).join('|')");
        assert_eq!(js::<String>(&rt, "shared.r"), ["Material missing."; 3].join("|"));
        assert_eq!(js::<String>(&rt, "['', null, 'materials/n.json'].map(material => shared.throws(() => shared.md.replaceData({ material }))).join('|')"), ["Material cannot be changed once the scene has loaded."; 3].join("|"));

        let (sc, a) = fixture("replace_update", serde_json::json!([{"id": 1, "name": "t", "text": {"value": "x", "script": "
            let md; const shape = () => ({ vertexBuffer: new Float32Array(21), vertexFormat: ['position', 'uvVec4'], material: 'materials/m.json' });
            export function init(v) { md = thisScene.createModelData({ shapes: [shape()] }); engine.setTimeout(() => { md.replaceData(shape()); shared.timer = 'ok'; }, 10); }
            export function update(v) { try { md.replaceData(shape()); } catch (e) { shared.error = e.message; } }"}}]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        rt.tick(0.0, 0.0);
        assert!(rt.tick(1.0, 0.1).model_verts.len() == 1);
        assert_eq!(js::<String>(&rt, "shared.error + shared.timer"), "IModelData.replace cannot be called in update.ok");
    }

    #[test]
    fn destroyed_model_data_goes_once_no_layer_uses_it() {
        let (mut rt, patch) = model_script("destroy_model", "
            shared.throws = throws; shared.tri = tri; shared.free = make({}); shared.used = make({}); shared.never = make({});
            shared.one = thisScene.createLayer(shared.used); shared.two = thisScene.createLayer({ model: shared.used });
            thisScene.destroyModelData(shared.never); shared.none = thisScene.createLayer({ model: shared.never }) === null && thisScene.createLayer(shared.never) === null;
            thisScene.destroyModelData(shared.used); shared.three = thisScene.createLayer(shared.used) !== null");
        assert_eq!(patch.models.iter().map(|m| m.id).collect::<Vec<_>>(), [1, 2], "what was destroyed at once never reaches the renderer");
        assert!(patch.freed_models.is_empty() && patch.model_layers.len() == 3);
        assert!(js::<bool>(&rt, "shared.none && shared.three && !engine.isObjectValid(shared.never)"));

        js::<bool>(&rt, "shared.free.applyData({ vertexBuffer: shared.tri(1) }); shared.r = thisScene.destroyModelData(shared.free); thisScene.destroyModelData(shared.free); shared.r === undefined");
        let p = rt.tick(0.1, 0.1);
        assert_eq!((p.freed_models, p.model_verts.len()), (vec![1], 0));
        for call in ["applyData({ vertexBuffer: shared.tri(1) })", "applyData()", "replaceData({ vertexBuffer: shared.tri(1) })"] {
            assert_eq!(js::<String>(&rt, &format!("shared.throws(() => shared.free.{call})")), "Invalid model data token", "{call}");
        }
        assert!(js::<bool>(&rt, "!engine.isObjectValid(shared.free)"));

        // as in Wallpaper Engine, data a layer still uses keeps working until that layer is gone
        js::<bool>(&rt, "shared.used.applyData({ vertexBuffer: shared.tri(1) }); thisScene.destroyLayer(shared.one); thisScene.destroyLayer(shared.two); true");
        let p = rt.tick(0.1, 0.1);
        assert!(p.freed_models.is_empty() && p.model_verts.len() == 1);
        js::<bool>(&rt, "thisScene.destroyLayer(thisScene.getLayer(3)); true");
        assert_eq!(rt.tick(0.1, 0.1).freed_models, [2]);
        assert_eq!(js::<String>(&rt, "shared.throws(() => shared.used.applyData({ vertexBuffer: shared.tri(1) }))"), "Invalid model data token");
        assert!(rt.tick(0.1, 0.1).freed_models.is_empty());

        assert_eq!(js::<String>(&rt, "[undefined, null, 1, 'x', {}, shared.one].map(x => shared.throws(() => thisScene.destroyModelData(x))).join()"), ["no error"; 6].join(","));
        assert_eq!(js::<String>(&rt, "globalThis.__globalScope = true; const e = shared.throws(() => thisScene.destroyModelData(shared.used)); globalThis.__globalScope = false; e"), "destroyModelData cannot be called from global scope.");
    }

    #[test]
    fn destroyed_model_data_makes_room_for_more() {
        let (rt, patch) = model_script("destroy_room", &format!("shared.n = 0; for (let i = 0; i < 3 * {MAX_MODELS}; i++) {{ const md = make({{}}); shared.n++; thisScene.destroyModelData(md); }} make({{}})"));
        assert_eq!(js::<usize>(&rt, "shared.n"), 3 * MAX_MODELS);
        assert_eq!(patch.models.len(), 1);
    }

    #[test]
    fn strip_es_module_handles_inline_reexports_if_regex_and_commented_imports() {
        let mut ex = Vec::new();
        let re = strip_es_module("export { mix as go } from 'WEMath'; const x = go(0, 2, 1);", Some(&mut ex));
        assert_eq!(ex, vec!["go"]);
        assert!(re.starts_with("const { mix: go } = (globalThis.__modules[\"WEMath\"] || {});"), "{re}");
        assert!(re.contains("const x = go(0, 2, 1);") && !re.contains("var go ="), "{re}");

        let mut ex2 = Vec::new();
        let rx = strip_es_module("if (x) /export \"/.test(s); export function init() {}", Some(&mut ex2));
        assert_eq!(ex2, vec!["init"]);
        assert!(rx.contains("function init() {}") && !rx.contains("export function"), "{rx}");

        let ci = strip_es_module("import { /* c */ a } from 'WEMath'; import def, { b } from 'WEMath';", None);
        assert!(ci.contains("const { a: a } =") && ci.contains("const { b: b } =") && !ci.contains("import "), "{ci}");
    }

    /// The scene, with the keyframes `doc` lists under camera layers as the paths of those layers.
    fn load_with_camera_paths(a: &Assets, doc: &serde_json::Value) -> Scene {
        let mut sc = scene::load(a).unwrap();
        for c in &mut sc.cameras {
            let layer = doc["objects"].as_array().unwrap().iter().find(|o| o["id"] == c.id).unwrap();
            if let Some(paths) = layer.get("paths") {
                c.paths = crate::camera_path::parse_camera_paths(paths);
            }
        }
        sc
    }

    #[test]
    fn icamera_selection_override_and_activation_events() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_icamera_sel_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("project.json"), r#"{"type": "scene", "file": "scene.json"}"#).unwrap();
        let ev_script = |tag: &str| {
            format!(
                "'use strict';\nexport function cameraEvent(ev, v) {{\n  shared.log = shared.log || [];\n  shared.log.push({{ cam: '{tag}', type: ev.type, path: ev.path, pathid: ev.pathid, hasPath: 'path' in ev, hasId: 'pathid' in ev }});\n  return v;\n}}"
            )
        };
        let doc = serde_json::json!({
            "general": {"fov": 50, "camerafade": true},
            "objects": [
                {
                    "id": 1, "name": "cam1", "camera": "", "visible": true, "fov": 60,
                    "origin": {"value": "0 0 0", "script": ev_script("cam1")},
                    "paths": [{"id": "c1p0", "name": "Shot1", "duration": 4, "transforms": [{"timestamp": 0, "eye": "1 0 5", "center": "1 0 0", "up": "0 1 0"}]}]
                },
                {
                    "id": 2, "name": "cam2", "camera": "", "visible": true, "fov": 45,
                    "origin": {"value": "0 0 0", "script": ev_script("cam2")},
                    "paths": [{"id": "c2p0", "name": "Shot2", "duration": 4, "transforms": [{"timestamp": 0, "eye": "2 0 5", "center": "2 0 0", "up": "0 1 0"}]}]
                },
                {
                    "id": 3, "name": "cam3", "camera": "", "visible": false, "fov": 30,
                    "paths": [{"id": "c3p0", "name": "Shot3", "duration": 4, "transforms": [{"timestamp": 0, "eye": "3 0 5", "center": "3 0 0", "up": "0 1 0"}]}]
                }
            ]
        });
        std::fs::write(dir.join("scene.json"), doc.to_string()).unwrap();
        let a = Assets::open(&dir, None).unwrap();
        let sc = load_with_camera_paths(&a, &doc);
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();

        // Constants exist and are frozen
        assert!(js::<bool>(&rt, "CameraEvent.TYPE_PATH_STARTED === 'pathstarted' && CameraEvent.TYPE_PATH_COMPLETED === 'pathcompleted' && CameraEvent.TYPE_ALL_PATHS_COMPLETED === 'allpathscompleted' && CameraEvent.TYPE_CAMERA_ACTIVATED === 'cameraactivated' && CameraEvent.TYPE_CAMERA_DEACTIVATED === 'cameradeactivated' && ICamera.QUEUE_RANDOM === 'random' && ICamera.QUEUE_SEQUENTIAL === 'sequential'"));

        // Initial tick picks last visible camera (cam2); pathstarted precedes cameraactivated
        let p0 = rt.tick(0.0, 0.0);
        let c0 = p0.camera_layer.expect("cam2 active");
        assert_eq!(c0.camera.unwrap().eye[0], 2.0);
        assert_eq!(c0.fov, Some(50.0), "a path without a fov track uses 50, not the layer fov of 45");
        assert_eq!(c0.fade_alpha, 0.0);
        assert!(js::<bool>(&rt, "thisScene.getActiveCamera() === thisScene.getLayer('cam2')"));
        assert!(js::<bool>(&rt, "shared.log.map(e => e.cam + ':' + e.type).join(',') === 'cam1:pathstarted,cam2:pathstarted,cam2:cameraactivated'"));
        assert!(js::<bool>(&rt, "shared.log[1].path === 'Shot2' && shared.log[1].pathid === 'c2p0' && !shared.log[2].hasPath && !shared.log[2].hasId"));

        // setActiveCamera rejects hidden camera, accepts visible camera by name
        assert!(js::<bool>(&rt, "thisScene.setActiveCamera('cam3') === false && thisScene.setActiveCamera('cam1') === true"));
        js::<bool>(&rt, "shared.log.length = 0; true");
        let p1 = rt.tick(0.25, 0.25);
        let c1 = p1.camera_layer.expect("cam1 active");
        assert_eq!(c1.camera.unwrap().eye[0], 1.0);
        assert_eq!(c1.fov, Some(50.0));
        assert_eq!(c1.fade_alpha, 0.0);
        assert!(js::<bool>(&rt, "thisScene.getActiveCamera() === thisScene.getLayer('cam1')"));
        assert!(js::<bool>(&rt, "shared.log.map(e => e.cam + ':' + e.type).join(',') === 'cam2:cameradeactivated,cam1:cameraactivated'"));

        // Releasing override via null returns to cam2; destroying cam2 invalidates its paths and falls back to cam1
        assert!(js::<bool>(&rt, "thisScene.setActiveCamera(null) === true"));
        let p2 = rt.tick(0.5, 0.25);
        assert_eq!(p2.camera_layer.unwrap().camera.unwrap().eye[0], 2.0);
        assert!(js::<bool>(&rt, "shared.p2 = thisScene.getLayer('cam2').getPath(0); engine.isObjectValid(shared.p2) && thisScene.destroyLayer('cam2')"));
        let p3 = rt.tick(0.75, 0.25);
        assert_eq!(p3.camera_layer.unwrap().camera.unwrap().eye[0], 1.0);
        assert!(js::<bool>(&rt, "!engine.isObjectValid(shared.p2) && thisScene.getActiveCamera() === thisScene.getLayer('cam1')"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn icamera_path_methods_queue_skip_and_lifecycle_events() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_icamera_life_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("project.json"), r#"{"type": "scene", "file": "scene.json"}"#).unwrap();
        let script = "'use strict';
export function cameraEvent(ev, v) {
  shared.events = shared.events || [];
  shared.events.push(ev.type + (ev.pathid ? ':' + ev.pathid : ''));
  if (ev.type === CameraEvent.TYPE_ALL_PATHS_COMPLETED && shared.restartOnce) {
    shared.restartOnce = false;
    thisLayer.restartSequence();
    return 0.5;
  }
  return v;
}";
        let doc = serde_json::json!({
            "general": {"fov": 50, "camerafade": false},
            "objects": [{
                "id": 10, "name": "HeroCam", "camera": "", "visible": true, "fov": 55,
                "repeatsequence": false, "disableaftercompletion": true, "queuemode": "sequential",
                "alpha": {"value": 1.0, "script": script},
                "paths": [
                    {"id": "p0", "name": "ShotA", "duration": 2, "options": {"fps": 30, "length": 60}, "transforms": [{"timestamp": 0, "eye": "0 0 5", "center": "0 0 0", "up": "0 1 0"}]},
                    {"id": "p1", "name": "Hidden", "visible": false, "duration": 2, "transforms": [{"timestamp": 0, "eye": "9 0 5", "center": "9 0 0", "up": "0 1 0"}]},
                    {"id": "p2", "name": "ShotB", "duration": 2, "options": {"fps": 30, "length": 60}, "transforms": [{"timestamp": 0, "eye": "4 0 5", "center": "4 0 0", "up": "0 1 0"}]}
                ]
            }]
        });
        std::fs::write(dir.join("scene.json"), doc.to_string()).unwrap();
        let a = Assets::open(&dir, None).unwrap();
        let sc = load_with_camera_paths(&a, &doc);
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        js::<bool>(&rt, "shared.restartOnce = true; true");

        rt.tick(0.0, 0.0);
        assert!(js::<bool>(&rt, "(() => { const c = thisScene.getLayer('HeroCam'); const p0 = c.getPath(0); return c.getPathCount() === 3 && c.getPath('ShotB').id === 'p2' && c.getCurrentPath() === p0 && p0.fps === 30 && p0.frameCount === 60 && p0.duration === 2 && p0.clockSource === 'local' && p0.isPlaying() && c.playPath('Hidden') === false && c.queuePath({ id: 'p2' }) === true; })()"));

        // Pause / setFrame / getFrame / play
        assert!(js::<bool>(&rt, "(() => { const p = thisScene.getLayer('HeroCam').getCurrentPath(); p.pause(); p.setFrame(15); return !p.isPlaying() && Math.abs(p.getFrame() - 15) < 1e-4; })()"));
        rt.tick(0.5, 0.5);
        assert!(js::<bool>(&rt, "Math.abs(thisScene.getLayer('HeroCam').getCurrentPath().getFrame() - 15) < 1e-4"), "paused path does not advance");
        assert!(js::<bool>(&rt, "thisScene.getLayer('HeroCam').getCurrentPath().play(); true"));

        // Finish p0 (1.5s left) -> transitions to p2 -> finish p2 (2.0s) -> allpathscompleted triggers restartSequence & returns alpha=0.5!
        rt.tick(2.1, 1.6);
        assert!(js::<bool>(&rt, "thisScene.getLayer('HeroCam').getCurrentPath().id === 'p2'"));
        rt.tick(4.2, 2.1);
        assert!(js::<bool>(&rt, "thisScene.getLayer('HeroCam').visible === true && !thisScene.getLayer('HeroCam').isSequenceFinished() && thisScene.getLayer('HeroCam').alpha === 0.5"), "restartSequence inside allpathscompleted cancels disableaftercompletion and applies return value");

        // Now let sequence complete without restarting -> camera disables itself and deactivates
        rt.tick(6.3, 2.1);
        let end = rt.tick(8.4, 2.1);
        assert!(end.camera_layer.is_none());
        assert!(js::<bool>(&rt, "thisScene.getLayer('HeroCam').isSequenceFinished() === true && thisScene.getLayer('HeroCam').visible === false && thisScene.getActiveCamera() === null"));
        assert!(js::<bool>(&rt, "shared.events.includes('allpathscompleted') && shared.events.lastIndexOf('cameradeactivated') > shared.events.lastIndexOf('allpathscompleted')"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn icamera_backgroundplay_skip_stop_reset_parent_visibility_and_2d_zoom() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_icamera_edge_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("project.json"), r#"{"type": "scene", "file": "scene.json"}"#).unwrap();
        let doc = serde_json::json!({
            "general": {"orthogonalprojection": {"width": 1920, "height": 1080}, "camerafade": false},
            "objects": [
                {"id": 1, "name": "Group", "visible": true, "origin": {"value": "0 0 0", "script": "export function update(v) { return v; }"}},
                {
                    "id": 2, "name": "BgCam", "parent": 1, "camera": "", "visible": true, "zoom": 1.25, "backgroundplay": false,
                    "paths": [
                        {"id": "a", "name": "A", "duration": 4, "options": {"fps": 10, "length": 40}, "transforms": [{"timestamp": 0, "eye": "0 0 5", "center": "0 0 0", "up": "0 1 0", "zoom": 2.0}]},
                        {"id": "b", "name": "B", "duration": 4, "options": {"fps": 10, "length": 40}, "transforms": [{"timestamp": 0, "eye": "1 0 5", "center": "1 0 0", "up": "0 1 0", "zoom": 3.0}]}
                    ]
                },
                {
                    "id": 3, "name": "TopCam", "camera": "", "visible": true, "zoom": 2.0,
                    "paths": [{"id": "t0", "name": "Only", "duration": 5, "options": {"fps": 10, "length": 50}, "transforms": [{"timestamp": 0, "eye": "2 0 5", "center": "2 0 0", "up": "0 1 0"}]}]
                }
            ]
        });
        std::fs::write(dir.join("scene.json"), doc.to_string()).unwrap();
        let a = Assets::open(&dir, None).unwrap();
        let sc = load_with_camera_paths(&a, &doc);
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();

        // TopCam is active; BgCam has backgroundplay=false so its local clock stays paused
        let p0 = rt.tick(0.0, 0.0);
        assert_eq!(p0.camera_layer.unwrap().zoom, Some(1.0), "a path without a zoom track uses 1, not the layer's zoom");
        rt.tick(1.0, 1.0);
        assert!(js::<bool>(&rt, "Math.abs(thisScene.getLayer('TopCam').getCurrentPath().getFrame() - 10) < 1e-4 && thisScene.getLayer('BgCam').getCurrentPath().getFrame() === 0"));

        // Sole repeating path on TopCam continues uninterrupted on skipPath()
        assert!(js::<bool>(&rt, "thisScene.getLayer('TopCam').skipPath(); Math.abs(thisScene.getLayer('TopCam').getCurrentPath().getFrame() - 10) < 1e-4"));

        // Select BgCam -> advances and applies the path's 2D zoom (2.0); skipPath advances to B (3.0)
        assert!(js::<bool>(&rt, "thisScene.setActiveCamera('BgCam') === true"));
        let p1 = rt.tick(1.5, 0.5);
        assert_eq!(p1.camera_layer.unwrap().zoom, Some(2.0));
        assert!(js::<bool>(&rt, "Math.abs(thisScene.getLayer('BgCam').getCurrentPath().getFrame() - 5) < 1e-4"));
        assert!(js::<bool>(&rt, "(() => { const p = thisScene.getLayer('BgCam').getCurrentPath(); p.reset(); return p.getFrame() === 0 && p.isPlaying(); })()"));
        assert!(js::<bool>(&rt, "(() => { const p = thisScene.getLayer('BgCam').getCurrentPath(); p.stop(); return p.getFrame() === 0 && !p.isPlaying(); })()"));
        assert!(js::<bool>(&rt, "thisScene.getLayer('BgCam').skipPath(); true"));
        let p2 = rt.tick(2.0, 0.5);
        assert_eq!(p2.camera_layer.unwrap().zoom, Some(3.0));
        assert!(js::<bool>(&rt, "thisScene.getLayer('BgCam').getCurrentPath().id === 'b'"));

        // Hiding parent Group hides BgCam and releases override back to TopCam
        assert!(js::<bool>(&rt, "thisScene.getLayer('Group').visible = false; true"));
        let p3 = rt.tick(2.5, 0.5);
        assert_eq!(p3.camera_layer.unwrap().zoom, Some(1.0));
        assert!(js::<bool>(&rt, "thisScene.getActiveCamera() === thisScene.getLayer('TopCam')"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn icamera_global_clock_playpath_rewind_skip_in_callback_and_reshown_camera() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_icamera_rev_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("cameras")).unwrap();
        std::fs::write(
            dir.join("cameras/g.json"),
            serde_json::json!({"paths": [{"id": "g0", "name": "G", "options": {"scope": "global", "globalanimation": 5}, "eye": {"c2": [{"frame": 0, "value": 5}]}}]}).to_string(),
        )
        .unwrap();
        std::fs::write(dir.join("project.json"), r#"{"type": "scene", "file": "scene.json"}"#).unwrap();
        let cb = "export function cameraEvent(ev, v) {
  shared.ev = shared.ev || [];
  shared.ev.push(ev.type + (ev.pathid ? ':' + ev.pathid : ''));
  if (ev.type === CameraEvent.TYPE_PATH_COMPLETED && ev.pathid === 'a' && shared.skipInCb) {
    shared.skipInCb = false;
    thisLayer.skipPath();
  }
  if (ev.type === CameraEvent.TYPE_ALL_PATHS_COMPLETED && shared.playInDone) {
    shared.playInDone = false;
    thisLayer.playPath('a');
  }
  return v;
}";
        let doc = serde_json::json!({
            "general": {"fov": 50, "camerafade": true},
            "globalanimations": [{"id": 5, "options": {"fps": 30, "length": 60, "mode": "loop"}}],
            "objects": [
                {"id": 1, "name": "GlobalCam", "camera": "", "visible": true, "repeatsequence": true, "path": "cameras/g.json"},
                {
                    "id": 2, "name": "SeqCam", "camera": "", "visible": false, "repeatsequence": false, "disableaftercompletion": true,
                    "alpha": {"value": 1.0, "script": cb},
                    "paths": [
                        {"id": "a", "name": "A", "duration": 2.0, "transforms": [{"timestamp": 0, "eye": "1 0 5", "center": "1 0 0", "up": "0 1 0"}]},
                        {"id": "b", "name": "B", "duration": 2.0, "transforms": [{"timestamp": 0, "eye": "2 0 5", "center": "2 0 0", "up": "0 1 0"}]},
                        {"id": "c", "name": "C", "duration": 2.0, "transforms": [{"timestamp": 0, "eye": "3 0 5", "center": "3 0 0", "up": "0 1 0"}]}
                    ]
                }
            ]
        });
        std::fs::write(dir.join("scene.json"), doc.to_string()).unwrap();
        let a = Assets::open(&dir, None).unwrap();
        let sc = load_with_camera_paths(&a, &doc);
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();

        // Global clock wraps cleanly instead of getting stuck at the end
        rt.tick(0.0, 0.0);
        rt.tick(2.1, 2.1);
        let p_mid = rt.tick(2.9, 0.8);
        assert!(p_mid.camera_layer.is_some());
        assert!(js::<bool>(&rt, "Math.abs(thisScene.getLayer('GlobalCam').getCurrentPath().getFrame() - 27) < 1e-3"), "2.9 s into a 2 s path at 30 fps");

        // Negative rate is clamped to 0 and never drives time negative
        assert!(js::<bool>(&rt, "const gp = thisScene.getLayer('GlobalCam').getPath(0); gp.rate = -5; gp.rate === 0"));

        // Switch to SeqCam: skipPath inside pathcompleted('a') advances to 'b', not 'c'
        assert!(js::<bool>(&rt, "shared.skipInCb = true; shared.playInDone = true; thisScene.getLayer('SeqCam').visible = true; true"));
        rt.tick(3.0, 0.0);
        rt.tick(5.1, 2.1);
        assert!(js::<bool>(&rt, "thisScene.getLayer('SeqCam').getCurrentPath().id === 'b'"), "skipPath in pathcompleted must not double-skip");

        // Finish b and c -> playPath('a') inside allpathscompleted cancels disableaftercompletion and rewinds 'a'
        rt.tick(7.2, 2.1);
        rt.tick(9.3, 2.1);
        assert!(js::<bool>(&rt, "thisScene.getLayer('SeqCam').visible === true && thisScene.getLayer('SeqCam').getCurrentPath().id === 'a'"));
        rt.tick(10.1, 0.8);
        assert!(js::<bool>(&rt, "thisScene.getLayer('SeqCam').getCurrentPath().getFrame() < 60"), "playPath rewound 'a' so it did not end immediately");

        // Let sequence finish and disable, then re-show the finished camera: it holds the last path
        rt.tick(11.5, 1.4);
        rt.tick(13.6, 2.1);
        rt.tick(15.7, 2.1);
        assert!(js::<bool>(&rt, "thisScene.getLayer('SeqCam').visible === false && thisScene.getLayer('SeqCam').isSequenceFinished()"));
        assert!(js::<bool>(&rt, "thisScene.getLayer('SeqCam').visible = true; true"));
        let p_reshown = rt.tick(16.0, 0.3);
        assert_eq!(p_reshown.camera_layer.unwrap().camera.unwrap().eye[0], 1.0, "path a, which playPath played last");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn camera_layers_never_fade_and_a_2d_path_pans_with_its_own_zoom() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_icamera_wevm_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("project.json"), r#"{"type": "scene", "file": "scene.json"}"#).unwrap();
        let stop_scr = "export function update(v) { const p = thisScene.getLayer('Cam').getCurrentPath(); if (p && shared.stop) p.stop(); return v; }";
        let doc = serde_json::json!({
            "general": {"orthogonalprojection": {"width": 1920, "height": 1080}, "zoom": 1.5, "camerafade": true},
            "objects": [
                {"id": 1, "name": "Host", "visible": {"value": true, "script": stop_scr}},
                {
                    "id": 2, "name": "Cam", "camera": "", "visible": true, "zoom": 2.0,
                    "paths": [{"id": "p0", "name": "P", "duration": 6.0, "transforms": [{"timestamp": 0, "eye": "300 0 5", "center": "300 0 0", "up": "0 1 0", "zoom": 1.0}]}]
                }
            ]
        });
        std::fs::write(dir.join("scene.json"), doc.to_string()).unwrap();
        let a = Assets::open(&dir, None).unwrap();
        let sc = load_with_camera_paths(&a, &doc);
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let p0 = rt.tick(0.0, 0.0).camera_layer.unwrap();
        assert!((p0.zoom.unwrap() - 1.5).abs() < 1e-4, "general.zoom 1.5 * path zoom 1.0, got {:?}", p0.zoom);
        assert_eq!(p0.camera.unwrap().eye[0], 300.0);
        let playing = rt.tick(0.1, 0.1).camera_layer.unwrap();
        assert_eq!(playing.fade_alpha, 0.0, "playing");
        assert!(js::<bool>(&rt, "shared.stop = true; thisScene.getLayer('Cam').getCurrentPath().isPlaying()"));
        let stopped = rt.tick(0.2, 0.1).camera_layer.unwrap();
        assert!(js::<bool>(&rt, "!thisScene.getLayer('Cam').getCurrentPath().isPlaying()"));
        assert_eq!(stopped, p0, "stopped: back on frame 0, same view, no fade");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mirror_camera_path_resumes_in_reverse_half_after_pause_and_play() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_icamera_mirror_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("cameras")).unwrap();
        std::fs::write(dir.join("project.json"), r#"{"type": "scene", "file": "scene.json"}"#).unwrap();
        std::fs::write(
            dir.join("cameras/m.json"),
            serde_json::json!({"paths": [{
                "id": "m0", "name": "M",
                "options": {"fps": 10, "length": 20, "mode": "mirror"},
                "eye": {"c0": [{"frame": 0, "value": 0}, {"frame": 20, "value": 10}]}
            }]})
            .to_string(),
        )
        .unwrap();
        let doc = serde_json::json!({
            "general": {},
            "objects": [
                {"id": 1, "name": "Host", "visible": {"value": true, "script": "export function update(v) { return v; }"}},
                {"id": 2, "name": "Cam", "camera": "", "path": "cameras/m.json", "visible": true}
            ]
        });
        std::fs::write(dir.join("scene.json"), doc.to_string()).unwrap();
        let a = Assets::open(&dir, None).unwrap();
        let sc = scene::load(&a).unwrap();
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();

        // Advance into the reverse half: t = 2.5 s of a 2.0 s mirror path -> mirrored t = 1.5 s (frame 15, eye.x = 7.5)
        rt.tick(0.0, 0.0);
        let rev = rt.tick(2.5, 2.5).camera_layer.unwrap();
        assert!((rev.camera.unwrap().eye[0] - 7.5).abs() < 1e-3, "reverse half eye.x = {:?}", rev.camera);

        // Pause then play() must keep going backwards from frame 15 -> 13 (eye.x = 6.5), not jump to 0
        assert!(js::<bool>(&rt, "(() => { const p = thisScene.getLayer('Cam').getCurrentPath(); p.pause(); p.play(); return p.isPlaying(); })()"));
        let after_play = rt.tick(2.7, 0.2).camera_layer.unwrap();
        assert!((after_play.camera.unwrap().eye[0] - 6.5).abs() < 1e-3, "play() reset mirror path: {:?}", after_play.camera);

        // playPath() on the same mirror path must also keep its reverse position (frame 13 -> 11, eye.x = 5.5)
        assert!(js::<bool>(&rt, "thisScene.getLayer('Cam').playPath('M')"));
        let after_play_path = rt.tick(2.9, 0.2).camera_layer.unwrap();
        assert!((after_play_path.camera.unwrap().eye[0] - 5.5).abs() < 1e-3, "playPath() reset mirror path: {:?}", after_play_path.camera);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A wallpaper with camera path files, and its script runtime. The folder goes when it is dropped.
    struct CameraScene {
        dir: std::path::PathBuf,
        rt: ScriptRuntime,
        sc: Scene,
        time: f32,
    }

    impl CameraScene {
        fn new(name: &str, files: &[(&str, serde_json::Value)], doc: serde_json::Value) -> Self {
            let dir = std::env::temp_dir().join(format!("rust_lwpe_{name}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("cameras")).unwrap();
            std::fs::write(dir.join("project.json"), r#"{"type": "scene", "file": "scene.json"}"#).unwrap();
            for (f, v) in files {
                std::fs::write(dir.join("cameras").join(f), v.to_string()).unwrap();
            }
            std::fs::write(dir.join("scene.json"), doc.to_string()).unwrap();
            let a = Assets::open(&dir, None).unwrap();
            let sc = scene::load(&a).unwrap();
            let rt = ScriptRuntime::new(&sc, &a).unwrap();
            let mut s = CameraScene { dir, rt, sc, time: 0.0 };
            s.step(0.0);
            s
        }

        fn step(&mut self, dt: f32) -> Option<crate::camera_path::CameraFrame> {
            self.time += dt;
            self.rt.tick(self.time, dt).camera_layer
        }

        fn view(&mut self, dt: f32) -> scene::Camera {
            self.step(dt).expect("a camera layer is on").camera.expect("a usable view")
        }

        fn run(&self, code: &str) {
            js::<bool>(&self.rt, &format!("{{ {code} }} true"));
        }

        /// What the scripts logged since the last call, joined by spaces.
        fn log(&self) -> String {
            js(&self.rt, "(() => { const l = (shared.log || []).join(' '); shared.log = []; return l; })()")
        }
    }

    impl Drop for CameraScene {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    const LOG_EVENTS: &str = "export function animationEvent(e, v) {
  (shared.log ??= []).push(e.name + '@' + e.frame + (e.extra ? '+' + e.extra : ''));
  shared.isEvent = e instanceof AnimationEvent;
  if (shared.onMarker) shared.onMarker(e);
}
export function cameraEvent(e, v) { (shared.log ??= []).push(e.type.replace('path', '') + ':' + e.pathid); }";

    fn camera_keys(from: f32, to: f32) -> serde_json::Value {
        serde_json::json!([{"frame": 0, "value": from}, {"frame": 20, "value": to}])
    }

    fn near3(a: [f32; 3], b: [f32; 3]) -> bool {
        a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-3)
    }

    #[test]
    fn path_markers_call_animation_event_once_in_order() {
        let path = |id: &str, mode: &str, events: serde_json::Value| serde_json::json!({"id": id, "name": id, "options": {"fps": 10, "length": 20, "mode": mode}, "eye": {"c2": camera_keys(5.0, 6.0)}, "events": events});
        // the file is not in order, and two markers share a frame
        let marks = serde_json::json!([{"name": "end", "frame": 20}, {"name": "mid", "frame": 5, "extra": "x"}, {"name": "start", "frame": 0}, {"name": "mid2", "frame": 5}, {"name": "past", "frame": 21}, {"name": "before", "frame": -1}]);
        let scene = |name: &str, paths: Vec<serde_json::Value>| {
            let doc = serde_json::json!({"general": {}, "objects": [{"id": 1, "name": "Cam", "camera": "", "path": "cameras/p.json", "repeatsequence": false, "origin": {"value": "0 0 0", "script": LOG_EVENTS}}]});
            CameraScene::new(name, &[("p.json", serde_json::json!({"paths": paths}))], doc)
        };

        // start, markers, end; the next path's markers follow its own start, also those the leftover time passes
        let mut s = scene("cam_ev_once", vec![path("a", "single", marks.clone()), path("b", "single", marks.clone())]);
        assert_eq!(s.log(), "started:a cameraactivated:undefined");
        s.step(0.5);
        assert_eq!(s.log(), "start@0", "a marker fires when the path leaves its frame");
        assert!(js::<bool>(&s.rt, "shared.isEvent"));
        s.step(0.25);
        assert_eq!(s.log(), "mid@5+x mid2@5");
        s.step(1.5);
        assert_eq!(s.log(), "end@20 completed:a started:b start@0");
        s.step(2.0);
        assert_eq!(s.log(), "mid@5+x mid2@5 end@20 completed:b allscompleted:undefined");
        s.step(2.0);
        assert_eq!(s.log(), "", "a held path is silent");

        let mut s = scene("cam_ev_loop", vec![path("a", "loop", marks.clone())]);
        s.log();
        s.step(2.0);
        assert_eq!(s.log(), "start@0 mid@5+x mid2@5 end@20", "the end fires on arrival");
        s.step(0.25);
        assert_eq!(s.log(), "start@0", "and the first frame of the next round on its own");
        s.step(4.0);
        assert_eq!(s.log(), "mid@5+x mid2@5 end@20 start@0 mid@5+x mid2@5 end@20 start@0", "a long step misses no round");

        let mut s = scene("cam_ev_mirror", vec![path("a", "mirror", marks)]);
        s.log();
        s.step(2.0);
        assert_eq!(s.log(), "start@0 mid@5+x mid2@5 end@20");
        s.step(2.0);
        assert_eq!(s.log(), "mid@5+x mid2@5 start@0", "no second marker at the turn");
        s.step(1.0);
        assert_eq!(s.log(), "mid@5+x mid2@5");

        // seeking is silent, and the marker under the new frame fires with the next step
        s.run("globalThis.__p = thisScene.getLayer('Cam').getCurrentPath(); __p.setFrame(19)");
        assert_eq!(s.log(), "");
        s.run("__p.setFrame(5)");
        s.step(0.1);
        assert_eq!(s.log(), "mid@5+x mid2@5");
        s.run("__p.pause()");
        s.step(5.0);
        assert_eq!(s.log(), "", "paused");
        s.run("__p.play(); __p.rate = 0");
        s.step(5.0);
        assert!(!s.log().contains('@'), "standing still");
    }

    #[test]
    fn scripts_may_steer_the_path_from_a_marker_and_floods_are_capped() {
        let path = |id: &str, length: u32, events: serde_json::Value| serde_json::json!({"id": id, "name": id, "options": {"fps": 1000, "length": length, "mode": if id == "a" { "single" } else { "loop" }}, "events": events});
        let doc = serde_json::json!({"general": {}, "objects": [{"id": 1, "name": "Cam", "camera": "", "path": "cameras/p.json", "origin": {"value": "0 0 0", "script": LOG_EVENTS}}]});
        let files = [("p.json", serde_json::json!({"paths": [path("a", 2000, serde_json::json!([{"name": "skip", "frame": 1000}])), path("b", 1, serde_json::json!([{"name": "tick", "frame": 1}]))]}))];
        let mut s = CameraScene::new("cam_ev_steer", &files, doc);
        s.log();
        s.run("shared.onMarker = e => { if (e.name === 'skip') thisScene.getLayer('Cam').skipPath(); }");
        s.step(1.5);
        assert_eq!(s.log(), "skip@1000", "the skipped path does not complete");
        s.step(0.0);
        assert_eq!(s.log(), "started:b");
        s.step(3600.0);
        assert_eq!(js::<usize>(&s.rt, "shared.log.length"), 1024);
    }

    #[test]
    fn cameras_share_global_animations_and_scripts_drive_the_shared_clock() {
        let shared_path = |id: &str, global: u32, to: f32| serde_json::json!({"id": id, "name": id, "options": {"scope": "global", "globalanimation": global}, "eye": {"c0": camera_keys(0.0, to)}, "center": {"c0": camera_keys(0.0, to)}, "events": [{"name": id, "frame": 10}]});
        let files = [
            ("one.json", serde_json::json!({"paths": [shared_path("one", 1, 10.0), shared_path("gone", 9, 1.0)]})),
            ("two.json", serde_json::json!({"paths": [shared_path("two", 1, 100.0)]})),
            ("once.json", serde_json::json!({"paths": [shared_path("once", 2, 10.0)]})),
        ];
        let log = |v: &str| serde_json::json!({"value": v, "script": LOG_EVENTS});
        let doc = serde_json::json!({
            "general": {},
            "globalanimations": [{"id": 1, "options": {"fps": 10, "length": 20, "mode": "loop"}}, {"id": 2, "options": {"fps": 10, "length": 20, "mode": "single", "startpaused": true}}],
            "objects": [
                {"id": 3, "name": "Once", "camera": "", "path": "cameras/once.json", "visible": false, "repeatsequence": false, "origin": log("0 0 0")},
                {"id": 1, "name": "One", "camera": "", "path": "cameras/one.json", "origin": log("0 0 0")},
                {"id": 2, "name": "Two", "camera": "", "path": "cameras/two.json", "backgroundplay": false, "visible": false}
            ]
        });
        let mut s = CameraScene::new("cam_shared", &files, doc);
        assert!(near3(s.view(0.5).eye, [2.5, 0.0, 0.0]));
        // the camera that was off is at the same frame when it comes on
        s.run("thisScene.getLayer('Two').visible = true");
        assert!(near3(s.view(0.5).eye, [50.0, 0.0, 0.0]));
        s.run("globalThis.__one = thisScene.getLayer('One').getPath(0); globalThis.__two = thisScene.getLayer('Two').getPath(0)");
        assert!(js::<bool>(&s.rt, "__one.clockSource === 'global' && __one.fps === 10 && __one.frameCount === 20 && Math.abs(__one.getFrame() - 10) < 1e-4 && __one.getFrame() === __two.getFrame()"));
        // seeking and pausing one of them does it for both, and the rate of a path is not the clock's
        s.run("__one.setFrame(4); __two.rate = 50; __one.pause()");
        assert!(near3(s.view(0.5).eye, [20.0, 0.0, 0.0]));
        assert!(js::<bool>(&s.rt, "!__two.isPlaying()"));
        s.log();
        s.run("__two.play()");
        assert!(near3(s.view(0.7).eye, [55.0, 0.0, 0.0]));
        assert_eq!(s.log(), "one@10", "the camera behind hears its own marker");
        s.run("thisScene.getLayer('One').restartSequence()");
        assert!(js::<bool>(&s.rt, "Math.abs(__two.getFrame() - 11) < 1e-4"), "shared clocks keep their time");

        // a path on a global animation the scene lacks is there, but never plays
        assert!(js::<bool>(&s.rt, "(() => { const c = thisScene.getLayer('One'); return c.getPathCount() === 2 && c.getPath('gone') !== null && !c.playPath('gone') && !c.queuePath('gone'); })()"));

        // a shared animation that ends ends the path on it
        s.run("thisScene.getLayer('One').visible = false; thisScene.getLayer('Two').visible = false; thisScene.getLayer('Once').visible = true; shared.log = []");
        s.step(5.0);
        assert!(js::<bool>(&s.rt, "(() => { const p = thisScene.getLayer('Once').getCurrentPath(); return p.getFrame() === 0 && !p.isPlaying(); })()"), "it starts paused");
        s.run("thisScene.getLayer('Once').getCurrentPath().play(); shared.log = []");
        s.step(1.5);
        assert!(s.log().ends_with("once@10"));
        assert!(near3(s.view(1.0).eye, [10.0, 0.0, 0.0]));
        assert_eq!(s.log(), "completed:once allscompleted:undefined");
        assert!(js::<bool>(&s.rt, "thisScene.getLayer('Once').isSequenceFinished() && thisScene.getLayer('Once').visible"));
        // and playing it again starts over
        s.run("thisScene.getLayer('Once').playPath('once')");
        assert!(near3(s.view(0.5).eye, [2.5, 0.0, 0.0]));
    }

    #[test]
    fn scripts_move_and_turn_camera_layers_and_their_parents_at_once() {
        let files = [("p.json", serde_json::json!({"paths": [{"id": "a", "options": {"fps": 10, "length": 20}, "eye": {"c0": camera_keys(0.0, 10.0)}}]}))];
        let host = serde_json::json!({"value": true, "script": "export function update(v) { return v; }"});
        let doc = serde_json::json!({"general": {}, "objects": [
            {"id": 1, "name": "Host", "visible": host},
            {"id": 2, "name": "Arm", "origin": "0 0 0"},
            {"id": 3, "name": "Free", "camera": "", "parent": 2, "origin": "1 2 3", "fov": 40},
            {"id": 4, "name": "OnPath", "camera": "", "parent": 2, "path": "cameras/p.json", "origin": "0 2 3", "visible": false}
        ]});
        let mut s = CameraScene::new("cam_move", &files, doc);
        let c = s.view(0.1);
        assert_eq!((c.eye, c.center, c.up), ([1.0, 2.0, 3.0], [1.0, 2.0, -2.0], [0.0, 1.0, 0.0]));
        s.run("const c = thisScene.getLayer('Free'); c.origin = new Vec3(4, 5, 6); c.angles = new Vec3(0, 90, 0); c.fov = 70");
        let f = s.step(0.1).unwrap();
        assert_eq!(f.fov, Some(70.0));
        assert!(near3(f.camera.unwrap().eye, [4.0, 5.0, 6.0]) && near3(f.camera.unwrap().center, [-1.0, 5.0, 6.0]), "{f:?}");
        // the parent carries the camera along, and turns its view
        s.run("const a = thisScene.getLayer('Arm'); a.origin = new Vec3(100, 0, 0); a.angles = new Vec3(0, 0, 90)");
        let c = s.view(0.1);
        assert!(near3(c.eye, [95.0, 4.0, 6.0]) && near3(c.up, [-1.0, 0.0, 0.0]), "{c:?}");
        // a path moves only the axes it has keys for; the others stay with the layer
        s.run("thisScene.getLayer('OnPath').visible = true; thisScene.getLayer('Arm').angles = new Vec3(0, 0, 0); thisScene.getLayer('OnPath').origin = new Vec3(0, 7, 3)");
        let c = s.view(1.0);
        assert!(near3(c.eye, [105.0, 7.0, 3.0]), "{c:?}");
        // without a usable place the scene's own camera stays
        s.run("thisScene.getLayer('OnPath').visible = false; thisScene.getLayer('Arm').scale = new Vec3(0, 0, 0)");
        assert_eq!(s.step(0.1).unwrap().camera, None);
    }

    #[test]
    fn timelines_move_scripted_cameras_and_their_parents_at_once() {
        let anim = |v: serde_json::Value, axis: &str, to: f32| {
            let mut a = serde_json::json!({"options": {"fps": 10, "length": 20, "mode": "single"}, "c0": [], "c1": [], "c2": []});
            a[axis] = camera_keys(0.0, to);
            serde_json::json!({"value": v, "animation": a})
        };
        let zero = || serde_json::json!("0 0 0");
        let doc = serde_json::json!({"general": {"orthogonalprojection": {"width": 1920, "height": 1080}}, "objects": [
            {"id": 1, "name": "Host", "visible": {"value": true, "script": "export function update(v) { return v; }"}},
            {"id": 2, "name": "Arm", "origin": anim(zero(), "c0", 100.0)},
            {"id": 3, "name": "Cam", "camera": "", "parent": 2, "origin": anim(zero(), "c1", 10.0), "angles": anim(zero(), "c2", std::f32::consts::PI), "zoom": anim(serde_json::json!(1), "c0", 4.0)}
        ]});
        let mut s = CameraScene::new("cam_timeline", &[], doc);
        let mut player = Player::new(&s.sc.timelines, &s.sc.all_layers).unwrap();
        for (dt, [x, y, turn, zoom]) in [(1.0, [50.0, 5.0, 0.5, 2.0]), (1.0, [100.0, 10.0, 1.0, 4.0])] {
            let vals = player.advance(dt);
            let mut patch = player.patch(&vals);
            s.rt.sync_timelines(&player, &vals, &mut patch);
            let f = s.step(dt).unwrap();
            let (c, (sin, cos)) = (f.camera.unwrap(), (turn * std::f32::consts::PI).sin_cos());
            assert!(near3(c.eye, [x, y, 0.0]) && near3(c.up, [-sin, cos, 0.0]), "{c:?}");
            assert!((f.zoom.unwrap() - zoom).abs() < 1e-3, "{f:?}");
        }
        // a script's bound value reaches the lens too, within its limits
        s.run("const c = thisScene.getLayer('Cam'); c.zoom = 2.5; c.fov = 1000; c.zoom = -1; c.zoom = 'x'");
        assert!(js::<bool>(&s.rt, "thisScene.getLayer('Cam').fov === 179"));
        assert_eq!(s.step(0.0).unwrap().zoom, Some(2.5));
    }

    #[test]
    fn scripts_bound_to_fov_and_zoom_set_the_lens() {
        let doc = serde_json::json!({"general": {}, "objects": [{"id": 1, "name": "Cam", "camera": "", "fov": {"value": 40, "script": "export function update(v) { return v + 1; }"}, "zoom": {"value": 2, "script": "export function update(v) { return v * 2; }"}}]});
        let mut s = CameraScene::new("cam_lens", &[], doc);
        assert_eq!(s.step(0.1).unwrap().fov, Some(42.0), "once at load and once for the frame");
        assert!(js::<bool>(&s.rt, "thisScene.getLayer('Cam').zoom === 8"));
    }

    #[test]
    fn duplicate_layer_clones_hierarchy_and_respects_cap() {
        let (sc, a) = fixture("dup_layer", serde_json::json!([
            {"id": 10, "name": "root", "origin": "1 2 3", "alpha": 0.75, "text": {"value": "hello"}},
            {"id": 11, "name": "child", "parent": 10, "origin": "4 5 6", "text": {"value": "world"}}
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        assert!(js::<bool>(&rt, "thisScene.duplicateLayer('missing') === null && thisScene.duplicateLayer(null) === null"));
        assert!(js::<bool>(&rt, "(() => { globalThis.__globalScope = true; try { thisScene.duplicateLayer('root'); return false; } catch (e) { return e.message.includes('global scope'); } finally { globalThis.__globalScope = false; } })()"));

        assert!(js::<bool>(&rt, "(() => {
            const orig = thisScene.getLayer('root');
            orig.origin = new Vec3(9, 8, 7);
            const dup = thisScene.duplicateLayer(orig);
            if (!dup || dup === orig || dup.id >= 0) return false;
            const kids = dup.getChildren();
            if (kids.length !== 1 || kids[0].id >= 0 || kids[0].getParent() !== dup) return false;
            shared.dupId = dup.id;
            shared.dupChildId = kids[0].id;
            return engine.isObjectValid(dup) && dup.origin.x === 9 && dup.alpha === 0.75 && dup.text === 'hello' && kids[0].text === 'world' && thisScene.getLayerCount() === 4;
        })()"));
        let p = rt.tick(0.0, 0.016);
        let dup_id = js::<i64>(&rt, "shared.dupId");
        let child_id = js::<i64>(&rt, "shared.dupChildId");
        assert_eq!(p.duplicated_layers, vec![
            DuplicatedLayer { source_id: 10, id: dup_id, parent: None },
            DuplicatedLayer { source_id: 11, id: child_id, parent: Some(dup_id) },
        ]);

        // Cap enforcement: MAX_DUPLICATED_LAYERS total duplicated nodes
        let ok_count = js::<usize>(&rt, &format!("(() => {{ let n = 0; for (let i = 0; i < {MAX_DUPLICATED_LAYERS} + 20; i++) {{ if (thisScene.duplicateLayer('child') !== null) n++; }} return n; }})()"));
        assert_eq!(ok_count, MAX_DUPLICATED_LAYERS - 2);
        assert!(js::<bool>(&rt, "thisScene.duplicateLayer('child') === null"));
    }

    #[test]
    fn extended_scene_properties_fog_gravity_wind_clear_and_sorting() {
        let general = serde_json::json!({
            "clearenabled": false,
            "fogdistance": true,
            "fogdistancecolor": "0.1 0.2 0.3",
            "fogdistancestart": 10.0,
            "fogdistanceend": 250.0,
            "fogdistancestartdensity": 0.1,
            "fogdistanceenddensity": 0.9,
            "fogheight": true,
            "fogheightcolor": "0.4 0.5 0.6",
            "fogheightstart": -5.0,
            "fogheightend": 50.0,
            "fogheightstartdensity": 0.2,
            "fogheightenddensity": 0.8,
            "transparentsorting": true,
            "gravitydirection": "0 -2 0",
            "gravitystrength": 9.8,
            "windenabled": true,
            "winddirection": "1 0 0",
            "windstrength": 2.5
        });
        let mut rt = general_scene("ext_scene_props", general, scene::PostProcessing::Enabled);
        for check in [
            "thisScene.clearenabled === false",
            "thisScene.fogdistance === true && thisScene.fogheight === true",
            "thisScene.fogdistancecolor instanceof Vec3 && Math.abs(thisScene.fogdistancecolor.x - 0.1) < 1e-4 && Math.abs(thisScene.fogdistancecolor.z - 0.3) < 1e-4",
            "thisScene.fogdistancestart === 10 && thisScene.fogdistanceend === 250 && Math.abs(thisScene.fogdistancestartdensity - 0.1) < 1e-4 && Math.abs(thisScene.fogdistanceenddensity - 0.9) < 1e-4",
            "thisScene.fogheightcolor instanceof Vec3 && Math.abs(thisScene.fogheightcolor.y - 0.5) < 1e-4 && thisScene.fogheightstart === -5 && thisScene.fogheightend === 50",
            "Math.abs(thisScene.fogheightstartdensity - 0.2) < 1e-4 && Math.abs(thisScene.fogheightenddensity - 0.8) < 1e-4",
            "thisScene.transparentsorting === true",
            "thisScene.gravitydirection instanceof Vec3 && thisScene.gravitydirection.y === -2 && Math.abs(thisScene.gravitystrength - 9.8) < 1e-4",
            "thisScene.windenabled === true && thisScene.winddirection instanceof Vec3 && thisScene.winddirection.x === 1 && thisScene.windstrength === 2.5",
            "(() => { 'use strict'; try { thisScene.fogdistance = false; return false; } catch (_) { return thisScene.fogdistance === true; } })()",
            "(() => { 'use strict'; try { thisScene.fogheight = false; return false; } catch (_) { return thisScene.fogheight === true; } })()",
        ] {
            assert!(js::<bool>(&rt, check), "{check}");
        }
        // No patches before writes
        let idle = rt.tick(0.0, 0.016);
        assert_eq!(idle.scene_clear_enabled, None);
        assert_eq!(idle.scene_wind, None);
        assert_eq!(idle.scene_gravity, None);
        assert_eq!(idle.scene_fog, None);
        assert_eq!(idle.scene_transparent_sorting, None);

        // Mutate properties and reject NaN/invalid inputs
        js::<bool>(&rt, "thisScene.clearenabled = true; thisScene.transparentsorting = false; thisScene.windenabled = false; thisScene.winddirection = new Vec3(0, 1, 0); thisScene.windstrength = 4; thisScene.windstrength = NaN; thisScene.gravitydirection = new Vec3(0, -1, 0); thisScene.gravitystrength = 3; thisScene.fogdistanceend = 500; thisScene.fogheightcolor = new Vec3(1, 0, 0); true");
        let p = rt.tick(0.1, 0.016);
        assert_eq!(p.scene_clear_enabled, Some(true));
        assert_eq!(p.scene_transparent_sorting, Some(false));
        assert_eq!(p.scene_wind, Some((false, [0.0, 1.0, 0.0], 4.0)));
        assert_eq!(p.scene_gravity, Some(([0.0, -1.0, 0.0], 3.0)));
        let fog = p.scene_fog.expect("fog patch");
        assert!(fog.distance_enabled && fog.height_enabled);
        assert_eq!(fog.distance_end, 500.0);
        assert_eq!(fog.height_color, [1.0, 0.0, 0.0]);
    }

    #[test]
    fn light_layers_initialize_all_properties_and_emit_light_patches() {
        let (sc, a) = fixture("light_layer", serde_json::json!([
            {
                "id": 20, "name": "Sun", "light": "lspot", "visible": true,
                "color": "0.8 0.6 0.4", "origin": "1 2 3", "angles": "0 0 0",
                "intensity": 4.5, "radius": 120.0, "exponent": 3.0,
                "innercone": 15.0, "outercone": 45.0, "density": 2.5,
                "volumetricsscattering": 0.75, "volumetricsexponent": 4.0, "distance": 250.0,
                "cascadedistance0": 5.0, "cascadedistance1": 25.0, "cascadedistance2": 150.0,
                "lightsourcesize": 0.5, "controlpoint": "2 3 4", "castvolumetrics": true
            }
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        assert!(js::<bool>(&rt, "ILightLayer.TYPE_POINT === 'lpoint' && ILightLayer.TYPE_SPOT === 'lspot' && ILightLayer.TYPE_TUBE === 'ltube' && ILightLayer.TYPE_DIRECTIONAL === 'ldirectional'"));
        assert!(js::<bool>(&rt, "(() => {
            const L = thisScene.getLayer('Sun');
            return L.light === 'lspot' && L.intensity === 4.5 && L.radius === 120 && L.exponent === 3
                && L.innercone === 15 && L.outercone === 45 && L.density === 2.5
                && Math.abs(L.volumetricsscattering - 0.75) < 1e-4 && L.volumetricsexponent === 4 && L.distance === 250
                && L.cascadedistance0 === 5 && L.cascadedistance1 === 25 && L.cascadedistance2 === 150
                && L.lightsourcesize === 0.5 && L.controlpoint instanceof Vec3 && L.controlpoint.x === 2 && L.controlpoint.z === 4
                && L.castvolumetrics === true;
        })()"));
        assert!(rt.tick(0.0, 0.016).lights.is_empty(), "untouched light emits no patch");

        // Mutate light properties & transform -> emits LightPatch with angles in radians
        js::<bool>(&rt, "const L = thisScene.getLayer('Sun'); L.intensity = 8; L.radius = 200; L.innercone = 10; L.outercone = 60; L.color = new Vec3(1, 0.5, 0); L.origin = new Vec3(10, 20, 30); L.angles = new Vec3(0, 90, 0); L.castvolumetrics = false; L.intensity = NaN; true");
        let p = rt.tick(0.1, 0.016);
        assert_eq!(p.lights.len(), 1);
        let lp = &p.lights[0];
        assert_eq!(lp.id, 20);
        assert_eq!((lp.intensity, lp.radius, lp.innercone, lp.outercone, lp.castvolumetrics), (8.0, 200.0, 10.0, 60.0, false));
        assert_eq!((lp.color, lp.origin), ([1.0, 0.5, 0.0], [10.0, 20.0, 30.0]));
        assert!((lp.angles[1] - std::f32::consts::FRAC_PI_2).abs() < 1e-4);
        assert!(rt.tick(0.2, 0.016).lights.is_empty());
    }

    #[test]
    fn particle_control_points_and_emit_particles_patch() {
        let (sc, a) = fixture_with("particle_cp_emit", &[
            ("particles/p.json", r#"{"maxcount": 100, "controlpoint": [{"id": 0, "flags": 0, "offset": "5 6 7"}]}"#),
        ], serde_json::json!([
            {"id": 30, "name": "sparks", "particle": "particles/p.json", "instanceoverride": {"controlpoint1": "10 20 30", "controlpointangle1": "0.1 0.2 0.3"}}
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        assert!(js::<bool>(&rt, "(() => {
            const p = thisScene.getLayer('sparks');
            const i = p.instance;
            return i.controlpoint0 instanceof Vec3 && i.controlpoint0.x === 5 && i.controlpoint0.z === 7
                && i.controlpoint1.x === 10 && i.controlpoint1.y === 20 && i.controlpoint1.z === 30
                && Math.abs(i.controlpointangle1.x - 0.1) < 1e-4 && i.controlpoint7.x === 0 && i.controlpointangle7.z === 0;
        })()"));
        js::<bool>(&rt, "const p = thisScene.getLayer('sparks'); p.instance.controlpoint0 = new Vec3(1, 2, 3); p.instance.controlpointangle0 = new Vec3(0, 0, 1.5); p.instance.controlpoint2 = { x: NaN, y: 0, z: 0 }; p.emitParticles(); p.emitParticles(25); p.emitParticles(-5); p.emitParticles(NaN); true");
        let p = rt.tick(0.1, 0.016);
        assert_eq!(p.particle_cps, vec![ParticleCpPatch { id: 30, index: 0, pos: Some([1.0, 2.0, 3.0]), angle: Some([0.0, 0.0, 1.5]) }]);
        assert_eq!(p.particle_emits, vec![(30, 26)]);
        assert!(p.fx.is_empty(), "control points route to particle_cps rather than fx");

        // Cap check on emitParticles
        js::<bool>(&rt, "thisScene.getLayer('sparks').emitParticles(999999); true");
        assert_eq!(rt.tick(0.2, 0.016).particle_emits, vec![(30, MAX_PARTICLE_EMIT)]);
    }

    #[test]
    fn material_render_states_and_execute_material_function() {
        let (sc, a) = fixture_with("mat_states_fn", &[
            ("effects/fluid/effect.json", r#"{"passes": [{"material": "materials/fluid.json"}]}"#),
            ("materials/fluid.json", r#"{"passes": [{"shader": "t", "blending": "screen", "colorwrite": "disabled", "depthtest": "enabled", "depthwrite": "enabled", "cullmode": "normal", "constantshadervalues": {"speed": 2}}]}"#),
            ("models/i.json", r#"{"material": "materials/fluid.json"}"#),
        ], serde_json::json!([
            {"id": 40, "name": "img", "image": "models/i.json", "size": "8 8",
                "alpha": {"value": 1, "script": "export function init(v) { shared.fx = thisLayer.getEffect('fluid'); shared.m = shared.fx.getMaterial(0); return v; }"},
                "effects": [{"file": "effects/fluid/effect.json", "name": "fluid"}]}
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        assert!(js::<bool>(&rt, "IMaterial.BLEND_ADDITIVE === 'additive' && IMaterial.COLOR_WRITE_DISABLED === 'disabled' && IMaterial.DEPTH_TEST_ENABLED === 'enabled' && IMaterial.DEPTH_WRITE_DISABLED === 'disabled' && IMaterial.CULL_NO_CULL === 'nocull'"));
        assert!(js::<bool>(&rt, "shared.m.blending === 'screen' && shared.m.colorwrite === 'disabled' && shared.m.depthtest === 'enabled' && shared.m.depthwrite === 'enabled' && shared.m.cullmode === 'normal'"));
        js::<bool>(&rt, "shared.m.blending = IMaterial.BLEND_ADDITIVE; shared.m.colorwrite = IMaterial.COLOR_WRITE_ENABLED; shared.m.depthtest = IMaterial.DEPTH_TEST_DISABLED; shared.m.depthwrite = IMaterial.DEPTH_WRITE_DISABLED; shared.m.cullmode = IMaterial.CULL_NO_CULL; shared.m.blending = 123; shared.fx.executeMaterialFunction('clearVelocity'); shared.fx.executeMaterialFunction(''); shared.fx.executeMaterialFunction(42); true");
        let p = rt.tick(0.1, 0.016);
        assert!(p.fx.is_empty(), "IMaterial state writes must not leak into fx constants");
        assert_eq!(p.material_states, vec![MaterialStatePatch {
            obj_id: 40, fx_idx: 0, pass_idx: 0,
            blending: "additive".into(), colorwrite: true, depthtest: false, depthwrite: false, cullmode: "nocull".into(),
        }]);
        assert_eq!(p.material_fn_calls, vec![MaterialFnCall { obj_id: 40, fx_idx: 0, function_name: "clearVelocity".into() }]);
    }

    #[test]
    fn sound_layer_spatial_properties_attenuation_and_mindistance() {
        let (sc, a) = fixture("sound_spatial", serde_json::json!([
            {"id": 50, "name": "sfx", "sound": ["sounds/a.mp3"], "attenuation": 0.25, "mindistance": 150.0}
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        assert!(js::<bool>(&rt, "ISoundLayer.PLAYBACK_LOOP === 'loop' && ISoundLayer.PLAYBACK_RANDOM === 'random' && ISoundLayer.PLAYBACK_SINGLE === 'single'"));
        assert!(js::<bool>(&rt, "(() => { const s = thisScene.getLayer('sfx'); return s.attenuation === 0.25 && s.mindistance === 150; })()"));
        js::<bool>(&rt, "const s = thisScene.getLayer('sfx'); s.attenuation = 0.75; s.mindistance = 300; s.attenuation = NaN; true");
        let p = rt.tick(0.1, 0.016);
        assert!(p.sound_props.is_empty(), "spatial changes do not emit core SoundPatch");
        assert_eq!(p.sound_spatial, vec![(50, 0.75, 300.0)]);
    }

    #[test]
    fn text_layer_extended_style_properties() {
        let (sc, a) = fixture("text_style", serde_json::json!([
            {
                "id": 60, "name": "title", "text": {"value": "Hi"},
                "font": "fonts/custom.ttf", "depthtest": "enabled", "backgroundbrightness": 1.5,
                "spacing": "2 4", "msdf": true, "outline": true, "blur": true, "dropshadow": true,
                "outlinethickness": 3.0, "outlinecolor": "1 0 0", "blursize": 2.5,
                "dropshadowsize": 4.0, "dropshadowopacity": 0.75, "dropshadowcolor": "0 0 1", "dropshadowoffset": "5 -3"
            }
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        assert!(js::<bool>(&rt, "ITextLayer.DEPTH_TEST_ENABLED === 'enabled' && ITextLayer.HORIZONTAL_ALIGN_LEFT === 'left' && ITextLayer.ANCHOR_TOP_LEFT === 'topleft'"));
        assert!(js::<bool>(&rt, "(() => {
            const t = thisScene.getLayer('title');
            return t.depthtest === 'enabled' && t.font === 'fonts/custom.ttf' && t.backgroundbrightness === 1.5
                && t.spacing instanceof Vec2 && t.spacing.x === 2 && t.spacing.y === 4
                && t.msdf === true && t.outline === true && t.blur === true && t.dropshadow === true
                && t.outlinethickness === 3 && t.outlinecolor instanceof Vec3 && t.outlinecolor.x === 1
                && t.blursize === 2.5 && t.dropshadowsize === 4 && t.dropshadowopacity === 0.75
                && t.dropshadowcolor instanceof Vec3 && t.dropshadowcolor.z === 1
                && t.dropshadowoffset instanceof Vec2 && t.dropshadowoffset.x === 5 && t.dropshadowoffset.y === -3;
        })()"));
        js::<bool>(&rt, "const t = thisScene.getLayer('title'); t.outline = false; t.outlinethickness = 6; t.outlinecolor = new Vec3(0, 1, 0); t.dropshadowoffset = new Vec2(1, 2); t.font = 'fonts/new.ttf'; true");
        let p = rt.tick(0.1, 0.016);
        assert!(p.texts.is_empty(), "style-only edits do not trigger layout TextPatch");
        assert_eq!(p.text_styles.len(), 1);
        let ts = &p.text_styles[0];
        assert_eq!((ts.id, ts.outline, ts.outlinethickness, ts.outlinecolor, ts.dropshadowoffset, ts.font.as_str()), (60, false, 6.0, [0.0, 1.0, 0.0], [1.0, 2.0], "fonts/new.ttf"));
    }

    #[test]
    fn layer_base_attachments_path_sortorder_and_disablepropagation() {
        let (sc, a) = fixture("layer_base_ext", serde_json::json!([
            {
                "id": 70, "name": "a", "origin": "10 20 30", "angles": "0 0 1.5707964", "scale": "2 2 2",
                "pathfollow": true, "pathprogress": 0.25, "pathalign": true, "sortorder": 0, "disablepropagation": false,
                "attachments": [{"name": "tip", "origin": "5 0 0", "angles": "0 0 0"}],
                "text": {"value": "a"}
            },
            {"id": 71, "name": "b", "sortorder": 0, "text": {"value": "b"}},
            {"id": 72, "name": "c", "sortorder": 0, "text": {"value": "c"}}
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        assert!(js::<bool>(&rt, "(() => {
            const a = thisScene.getLayer('a');
            const tipOrigin = a.getAttachmentOrigin('tip');
            const missOrigin = a.getAttachmentOrigin('missing');
            const missAngles = a.getAttachmentAngles('missing');
            return a.getAttachmentIndex('tip') === 0 && a.getAttachmentIndex('missing') === -1
                && a.getAttachmentMatrix('tip') instanceof Mat4
                && Math.abs(tipOrigin.x - 10) < 1e-3 && Math.abs(tipOrigin.y - 30) < 1e-3 && Math.abs(tipOrigin.z - 30) < 1e-3
                && Math.abs(missOrigin.x - 10) < 1e-3 && Math.abs(missOrigin.y - 20) < 1e-3
                && Math.abs(missAngles.z - 90) < 1e-2
                && a.pathfollow === true && a.pathprogress === 0.25 && a.pathalign === true && a.disablepropagation === false;
        })()"));
        js::<bool>(&rt, "const a = thisScene.getLayer('a'); a.sortorder = 10; a.pathprogress = 0.75; a.pathfollow = false; a.disablepropagation = true; true");
        let p = rt.tick(0.1, 0.016);
        assert_eq!(p.order, Some(vec![71, 72, 70]), "sortorder syncs layer draw order");
        assert_eq!(p.disable_propagation, vec![(70, true)]);
        assert_eq!(p.path_follows, vec![PathFollowPatch { id: 70, follow: false, progress: 0.75, align: true }]);
        assert_eq!(js::<i32>(&rt, "thisScene.getLayerIndex('a')"), 2);
        // Reject untrusted font paths in Rust TextStylePatch parsing.
        assert!(is_font_path("fonts/new.ttf") && is_font_path("systemfont_arial") && is_font_path(""));
        assert!(!is_font_path("../etc/passwd") && !is_font_path("/etc/passwd") && !is_font_path("fonts/bad.sh") && !is_font_path("fonts/a\0.ttf"));
    }

    #[test]
    fn sprite_layer_properties_and_patch() {
        let (sc, a) = fixture("sprite_layer", serde_json::json!([
            {
                "id": 80, "name": "glow", "sprite": "materials/glow.json",
                "size": 64.0, "pivot": "0.25 0.75", "brightness": 2.0,
                "orientation": 1, "axis": "0 0 1", "rotation": 45.0, "occlusiontestscale": 1.5
            }
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);
        assert!(js::<bool>(&rt, "(() => {
            const sp = thisScene.getLayer('glow');
            return sp.size === 64 && sp.pivot instanceof Vec2 && sp.pivot.x === 0.25 && sp.pivot.y === 0.75
                && sp.brightness === 2 && sp.orientation === 1 && sp.axis instanceof Vec3 && sp.axis.z === 1
                && sp.rotation === 45 && sp.occlusiontestscale === 1.5;
        })()"));
        js::<bool>(&rt, "const sp = thisScene.getLayer('glow'); sp.pivot = new Vec2(0.5, 0.5); sp.brightness = 3.5; sp.orientation = 2; sp.occlusiontestscale = 0.5; true");
        let p = rt.tick(0.1, 0.016);
        assert_eq!(p.sprites, vec![SpritePatch {
            id: 80, size: 64.0, pivot: [0.5, 0.5], brightness: 3.5, orientation: 2, axis: [0.0, 0.0, 1.0], rotation: 45.0, occlusiontestscale: 0.5,
        }]);
    }

    #[test]
    fn bonus_cursor_hitbox_animation_lifecycle_policy_and_video_texture() {
        let (sc, a) = fixture("bonus_apis", serde_json::json!([
            {
                "id": 90, "name": "hero",
                "text": {"value": "x", "script": "
                    export function cursorDown(e) { shared.hb = e.hitBox; }
                    export function animationEvent(e, v) { (shared.animLog ??= []).push([e.name, e.lifecycle, e.statemachine, 'frame' in e].join(':')); return v; }
                "},
                "animationlayers": [{
                    "name": "locomotion", "fps": 30, "frameCount": 60,
                    "statemachine": "MainSM", "state": "idle", "targets": ["idle", "run"]
                }]
            }
        ]));
        let mut rt = ScriptRuntime::new(&sc, &a).unwrap();
        let _ = std::fs::remove_dir_all(&a.dir);

        // CursorEvent.hitBox
        rt.cursor_with_hitbox([1.0, 2.0], [10.0, 20.0], true, &[("cursorDown", 90, [0.5, 0.5], Some("head_bone"))]);
        assert_eq!(js::<String>(&rt, "shared.hb"), "head_bone");

        // IAnimationTargetRequestOptions.policy & AnimationEvent.lifecycle/statemachine
        assert!(js::<bool>(&rt, "IAnimationLayer.REQUEST_POLICY_QUEUE === 'queue' && IAnimationLayer.REQUEST_POLICY_FORCE === 'force'"));
        assert!(js::<bool>(&rt, "(() => {
            const al = thisScene.getLayer('hero').getAnimationLayer('locomotion');
            if (!al) return false;
            const bad = al.requestTarget('run', { policy: 'invalid' });
            const ok = al.requestTarget('run', { policy: IAnimationLayer.REQUEST_POLICY_FORCE, blend: 0.25 });
            return bad === false && ok === true && al.getState() === 'run' && al.getTarget() === 'run';
        })()"));
        assert_eq!(js::<String>(&rt, "shared.animLog.join('|')"), "idle:exit:MainSM:false|run:enter:MainSM:false");
        let p = rt.tick(0.0, 0.016);
        assert_eq!(p.anim_target_requests, vec![AnimTargetRequest {
            obj_id: 90, anim_idx: 0, target: "run".into(), policy: "force".into(), blend: Some(0.25),
        }]);

        // IVideoTexture: getCurrentTime, setCurrentTime, addEndedCallback
        rt.set_video_textures(&[(90, 2.0)]);
        assert!(js::<bool>(&rt, "(() => {
            const vt = thisScene.getLayer('hero').getVideoTexture();
            shared.ended = 0;
            vt.addEndedCallback(() => { shared.ended += 1; });
            vt.loop = false;
            vt.setCurrentTime(1.5);
            return vt.duration === 2 && Math.abs(vt.getCurrentTime() - 1.5) < 1e-4 && vt.isPlaying();
        })()"));
        let p2 = rt.tick(0.6, 0.6);
        assert!(p2.video_cmds.contains(&(90, VideoCmd::Loop(false))));
        assert!(p2.video_cmds.contains(&(90, VideoCmd::Seek(1.5))));
        assert_eq!(js::<i32>(&rt, "shared.ended"), 1);
        assert!(js::<bool>(&rt, "!thisScene.getLayer('hero').getVideoTexture().isPlaying() && thisScene.getLayer('hero').getVideoTexture().getCurrentTime() === 2"));

        // IAnimationLayer rate/blend/visible/additive/pause/play/stop emit AnimPatch cleanly without zeroing rate.
        assert!(js::<bool>(&rt, "(() => {
            const al = thisScene.getLayer('hero').getAnimationLayer(0);
            al.rate = 2.5; al.blend = 0.5; al.visible = false; al.additive = true; al.pause();
            return !al.isPlaying() && al.rate === 2.5 && al.blend === 0.5;
        })()"));
        let p_anim = rt.tick(0.7, 0.016);
        assert_eq!(p_anim.anims.len(), 1);
        assert_eq!(
            (p_anim.anims[0].obj_id, p_anim.anims[0].anim_idx, p_anim.anims[0].rate, p_anim.anims[0].blend, p_anim.anims[0].visible, p_anim.anims[0].additive, p_anim.anims[0].playing, p_anim.anims[0].reset),
            (90, 0, Some(2.5), Some(0.5), Some(false), Some(true), Some(false), false)
        );
        assert!(js::<bool>(&rt, "thisScene.getLayer('hero').getAnimationLayer(0).play(); true"));
        let p_play = rt.tick(0.8, 0.016);
        assert_eq!((p_play.anims[0].rate, p_play.anims[0].playing, p_play.anims[0].reset), (Some(2.5), Some(true), false));
        assert!(js::<bool>(&rt, "thisScene.getLayer('hero').getAnimationLayer(0).stop(); true"));
        let p_stop = rt.tick(0.9, 0.016);
        assert_eq!((p_stop.anims[0].playing, p_stop.anims[0].reset), (Some(false), true));
        // Same-tick stop() + play() restart idiom must emit reset=true AND playing=true.
        assert!(js::<bool>(&rt, "const al = thisScene.getLayer('hero').getAnimationLayer(0); al.stop(); al.play(); al.isPlaying()"));
        let p_restart = rt.tick(1.0, 0.016);
        assert_eq!((p_restart.anims[0].playing, p_restart.anims[0].reset), (Some(true), true));

        // Renderer-managed video clock does not double-fire ended callbacks across tick() + sync_video_time().
        rt.set_video_textures_managed(&[(90, 2.0)]);
        assert!(js::<bool>(&rt, "(() => {
            const vt = thisScene.getLayer('hero').getVideoTexture();
            shared.managedEnded = 0;
            vt.addEndedCallback(() => { shared.managedEnded += 1; });
            vt.play();
            return vt.isPlaying();
        })()"));
        let _ = rt.tick(3.0, 2.5);
        assert_eq!(js::<i32>(&rt, "shared.managedEnded"), 0, "JS clock must not fire while renderer-managed");
        rt.sync_video_time(90, 2.0, true);
        assert_eq!(js::<i32>(&rt, "shared.managedEnded"), 1, "renderer sync fires ended callback exactly once");
    }
}
