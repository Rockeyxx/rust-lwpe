//! Lazy QuickJS SceneScript runtime (`rquickjs`) for dynamic WE properties, time-of-day, and text.

use crate::audio::Spectrum;
use crate::media::MediaEvent;
use crate::scene::{self, Assets, Image, Layer, Scene, ScriptTarget, ScriptVal};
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
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SoundCmd {
    Play(Option<f32>),
    Pause,
    Stop,
}

/// Floats per vertex of the one format script geometry may use: POSITION (3), then UV_VEC4 (4).
pub const MODEL_VERTEX_FLOATS: usize = 7;
/// Limits on what a scene's scripts may create; the vertex limit keeps one model under 2 MB.
const MAX_MODEL_VERTS: usize = 65_536;
const MAX_MODELS: usize = 32;
const MAX_MODEL_LAYERS: usize = 64;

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
    pub fx_vis: Vec<(i64, usize, bool)>,
    /// Commands scripts sent to keyframe timelines: (track index, command).
    pub timeline: Vec<(usize, Cmd)>,
    /// The camera a script set with `thisScene.setCameraTransforms`.
    pub camera: Option<scene::Camera>,
    /// A new `thisScene.fov`, in degrees.
    pub fov: Option<f32>,
    /// Only the first tick, which runs while the scene loads, creates models and their layers. Layers come in draw order.
    pub models: Vec<ModelData>,
    pub model_layers: Vec<ModelLayer>,
    /// New vertices from `IModelData.applyData`, by model id.
    pub model_verts: Vec<(i64, Vec<f32>)>,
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
globalThis.__layersByName = Object.create(null);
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
globalThis.__fxSlots = Object.create(null);
globalThis.__fxList = [];
// One value of an effect pass, of a model's own material (fxIdx -1) or of a particle instance (fxIdx -2).
globalThis.__fxKey = (objId, fxIdx, passIdx, name) => objId + ':' + fxIdx + ':' + passIdx + ':' + name.toLowerCase();
globalThis.__fxSlot = function(objId, fxIdx, passIdx, name, val) {
  const k = __fxKey(objId, fxIdx, passIdx, name);
  return __fxSlots[k] || (__fxSlots[k] = __fxList[__fxList.push({ objId, fxIdx, passIdx, name, isVec: typeof val === 'object', val, dirty: false }) - 1]);
};
// IMaterial or IParticleSystemInstance: those values as properties. `bound` is the property getAnimation() means without a name.
globalThis.__fxObject = function(objId, fxIdx, passIdx, vals, bound) {
  for (const n in vals) __fxSlot(objId, fxIdx, passIdx, n, vals[n]);
  const own = { getAnimation(n) { return globalThis.__tlFind(n === undefined ? bound : n, objId, fxIdx, passIdx); } };
  return globalThis.__markValid(new Proxy(own, {
    get(t, n) {
      if (n in t || typeof n !== 'string') return t[n];
      const s = __fxSlots[__fxKey(objId, fxIdx, passIdx, n)];
      return s && s.val;
    },
    set(t, n, v) {
      if (v !== undefined && v !== null) __writeFx(__fxSlot(objId, fxIdx, passIdx, String(n), typeof v === 'object' ? new Vec3(0, 0, 0) : 0), v);
      return true;
    }
  }));
};
globalThis.__fxvList = [];
globalThis.__fxByName = {};
globalThis.__fxvByKey = {};
globalThis.__fxVis = (objId, fxIdx, v) => globalThis.__fxvByKey[objId + ':' + fxIdx] || (globalThis.__fxvByKey[objId + ':' + fxIdx] = globalThis.__fxvList[globalThis.__fxvList.push(globalThis.__markValid({ objId, fxIdx, _v: v, dirty: false,
  get visible() { return this._v; }, set visible(x) { if (typeof x === 'boolean' && x !== this._v) { this._v = x; this.dirty = true; } },
  setShaderConstantValue() {}, getShaderConstantValue() { return 0; } })) - 1]);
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
  // in a 3D scene the renderer then sets the render area's size every frame (set_screen).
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
    return object !== null && typeof object === 'object' && globalThis.__validObjects.has(object);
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
  getLayer(name) {
    const l = globalThis.__layersByName[name];
    if (l) { globalThis.__watchId(l.id); return l; }
    return null;
  },
  getLayerCount() {
    return globalThis.__order.length;
  },
  enumerateLayers() {
    return globalThis.__order.map(l => globalThis.__watchOnWrite(l));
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
      getTextureAnimation() { return { pause(){}, play(){}, stop(){}, setFrame(){}, getFrame(){ return 0; } }; },
      play(){}, stop(){}, isPlaying(){ return false; }
    };
  },
  createModelData(cfg) {
    const limits = globalThis.__modelLimits;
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
    const m = { id: globalThis.__models.length + 1, material: s.material, size: first.length, dynamic: !!s.isVertexBufferDynamic, first, next: null };
    const md = typeof IModelData === 'function' ? new IModelData() : {};
    Object.defineProperty(md, 'id', { value: m.id, enumerable: true });
    Object.defineProperty(md, 'applyData', { value: shapes => globalThis.__applyData(m, shapes) });
    globalThis.__models.push(m);
    globalThis.__modelOf.set(md, m);
    return globalThis.__markValid(md);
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
globalThis.__modelOf = new WeakMap();
globalThis.__modelLayers = new Map();
globalThis.__modelFormat = 'position,uvVec4';
globalThis.__modelVerts = function(buf, max) {
  if (!(buf instanceof Float32Array) && !Array.isArray(buf)) throw new Error('Vertex buffer missing.');
  if (buf.length === 0 || buf.length % 7 !== 0) throw new Error('Inconsistent vertex buffer size');
  if (buf.length > max) throw new Error('Vertex buffer size cannot increase over ' + max + ' floats');
  return new Float32Array(buf);
};
globalThis.__applyData = function(m, arg) {
  const shapes = Array.isArray(arg) ? arg : arg !== null && typeof arg === 'object' && Array.isArray(arg.shapes) ? arg.shapes : [arg];
  if (shapes.length > 1) throw new Error('Cannot add shapes in IModelData.applyData');
  const s = shapes[0];
  if (s === undefined) return;
  if (s === null || s.vertexBuffer === null) throw new Error('Cannot delete shape or buffers in IModelData.applyData');
  if (s.material !== undefined && s.material !== m.material) throw new Error('Material cannot be changed in IModelData.applyData');
  if (s.vertexFormat !== undefined && String(s.vertexFormat) !== globalThis.__modelFormat) throw new Error('Vertex format cannot be changed in IModelData.applyData');
  if (s.vertexBuffer === undefined) return;
  if (!m.dynamic) throw new Error('Model data not created as dynamic');
  m.next = globalThis.__modelVerts(s.vertexBuffer, m.size);
};
globalThis.__createModelLayer = function(m, cfg, where, self) {
  const order = globalThis.__order;
  if (!globalThis.__loading || globalThis.__modelLayers.size >= globalThis.__modelLimits.layers) return null;
  let at = order.length;
  if (where === 'before' || where === 'after') {
    at = order.indexOf(self);
    if (at < 0) return null;
    if (where === 'after') at += 1;
  } else if (typeof where === 'number' && where >= 0 && where < at) {
    at = Math.floor(where);
  }
  let id = -2; // -1 stands for a scene object without an id
  while (id in globalThis.__layers) id -= 1;
  const v3 = (v, def) => { const r = __toVec3(v, new Vec3(def, def, def)); return [r.x, r.y, r.z]; };
  const l = globalThis.__makeLayer(id, typeof cfg.name === 'string' ? cfg.name : '', cfg.visible === undefined || __toBool(cfg.visible),
    typeof cfg.alpha === 'number' ? cfg.alpha : 1, v3(cfg.color, 1), v3(cfg.origin, 0), v3(cfg.scale, 1), v3(cfg.angles, 0), [0, 0], '', true, [1, 1]);
  order.splice(at, 0, order.pop());
  globalThis.__watchId(id);
  globalThis.__modelLayers.set(l, m.id);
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
    else out.push([l.id, l.name, model, index]);
  }
  return out;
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
globalThis.__solidDirty = false;
globalThis.__notSolid = () => __scripts.filter(s => s.layer.solid === false && Object.values(s.mod._on).some(Boolean)).map(s => s.layer.id);
globalThis.__makeLayer = function(id, name, visible, alpha, c, o, s, a, sz, text, solid, pd) {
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
    getEffect(n) {
      const e = (globalThis.__fxByName[l.id] || {})[n];
      return e ? globalThis.__fxVis(l.id, e[0], e[1]) : { visible: true, setShaderConstantValue(){}, getShaderConstantValue(){ return 0; } };
    },
    getTextureAnimation() {
      return l.__ta || (l.__ta = globalThis.__texAnim(l));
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
  globalThis.__layers[id] = l;
  globalThis.__order.push(l);
  if (name && !globalThis.__layersByName[name]) globalThis.__layersByName[name] = l;
  return l;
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
  if (fx.isVec || (typeof v === 'object')) fx.val = __toVec3(v, fx.val);
  else { const n = Number(v); if (Number.isFinite(n)) fx.val = n; }
  fx.dirty = true;
}
function __writeSlot(s, v) {
  if (v === undefined || v === null) return;
  if (s.kind === 0) {
    const p = s.prop;
    if (p === 'visible') s.layer.visible = __toBool(v);
    else if (p === 'alpha') { const n = Number(v); if (Number.isFinite(n)) s.layer.alpha = n; }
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
};
globalThis.input = { cursorWorldPosition: new Vec3(0, 0, 0), cursorScreenPosition: new Vec2(0, 0), cursorLeftDown: false };
globalThis.__cursor = function(wx, wy, sx, sy, down, evs) {
  globalThis.input = { cursorWorldPosition: new Vec3(wx, wy, 0), cursorScreenPosition: new Vec2(sx, sy), cursorLeftDown: down };
  for (const [name, id, lx, ly] of evs) {
    for (const s of globalThis.__scripts) {
      const f = s.layer.id === id && s.mod._on[name];
      if (f) { try { f({ worldPosition: new Vec3(wx, wy, 0), localPosition: new Vec3(lx, ly, 0) }); } catch(_) {} }
    }
  }
};
globalThis.__media = function(name, ev) {
  for (const s of globalThis.__scripts) {
    const f = s.mod._media[name];
    if (f) { try { f(ev); } catch(_) {} }
  }
};
globalThis.__tickAll = function(time, dt) {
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
  for (const s of globalThis.__scripts) {
    if (s.mod._update) {
      try {
        const r = s.mod._update(__readSlot(s));
        if (r !== undefined && r !== null) __writeSlot(s, r);
      } catch(_) {}
    }
  }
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
globalThis.IScene = Object.freeze({ BEFORE: 'before', AFTER: 'after' });
globalThis.IModelData = Object.freeze({ POSITION: 'position', NORMAL: 'normal', TANGENT_SIGNED: 'tangentSigned', UV: 'uv', UV_VEC4: 'uvVec4', COLOR: 'color' });
"#;

fn strip_es_module(src: &str, mod_exports: Option<&mut Vec<String>>) -> String {
    let mut out = String::with_capacity(src.len() + 64);
    let mut exports = Vec::new();
    let s = src.strip_prefix('\u{feff}').unwrap_or(src);
    for line in s.lines() {
        let trimmed = line.trim_start();
        let indent = &line[..line.len() - trimmed.len()];
        if let Some(rest) = trimmed.strip_prefix("import ") {
            if let Some(after_star) = rest.strip_prefix("* as ") {
                if let Some((alias, from_part)) = after_star.split_once(" from ") {
                    let mod_name = from_part.trim().trim_end_matches(';').trim().trim_matches(|c| c == '\'' || c == '"');
                    out.push_str(&format!("{indent}const {} = globalThis.__modules['{mod_name}'] || {{}};\n", alias.trim()));
                    continue;
                }
            } else if let Some(after_brace) = rest.strip_prefix('{') {
                if let Some((names, from_part)) = after_brace.split_once("} from ") {
                    let mod_name = from_part.trim().trim_end_matches(';').trim().trim_matches(|c| c == '\'' || c == '"');
                    let bindings = names.replace(" as ", ": ");
                    out.push_str(&format!("{indent}const {{ {bindings} }} = globalThis.__modules['{mod_name}'] || {{}};\n"));
                    continue;
                }
            }
            out.push_str("// ");
            out.push_str(line);
            out.push('\n');
        } else if let Some(after_exp) = trimmed.strip_prefix("export ") {
            let body = after_exp.strip_prefix("default ").unwrap_or(after_exp);
            for kw in ["function ", "let ", "var ", "const "] {
                if let Some(decl) = body.strip_prefix(kw) {
                    let name: String = decl.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$').collect();
                    if !name.is_empty() {
                        exports.push(name);
                    }
                    break;
                }
            }
            out.push_str(indent);
            out.push_str(body);
            out.push('\n');
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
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
    let mut defaults = "";
    for l in &sc.layers {
        match l {
            Layer::Particles(p) if p.id == obj_id && fx_idx == scene::INSTANCE_PASS => {
                defaults = "alpha: 1, size: 1, count: 1, speed: 1, lifetime: 1, rate: 1, colorn: new Vec3(1, 1, 1),";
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
            Some(n) => write!(out, "{}: {n},", serde_json::Value::from(k)),
            None => {
                let [x, y, z] = scene::vec(Some(v), [0.0; 3]);
                write!(out, "{}: new Vec3({x}, {y}, {z}),", serde_json::Value::from(k))
            }
        };
    }
    out.push('}');
    out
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
                &format!("globalThis.__modelLimits = Object.freeze({{ models: {MAX_MODELS}, layers: {MAX_MODEL_LAYERS}, floats: {} }});", MAX_MODEL_VERTS * MODEL_VERTEX_FLOATS),
                "model limits",
            )?;
            eval_str(&mod_math, "WEMath")?;
            eval_str(&mod_color, "WEColor")?;
            eval_str(&mod_vec, "WEVector")?;
            let uprops_json = serde_json::to_string(&sc.user_props).unwrap_or_else(|_| "{}".into());
            let fx_names: HashMap<i64, HashMap<&str, (usize, bool)>> = sc
                .layers
                .iter()
                .filter_map(|l| match l {
                    Layer::Image(i) => Some((i.id, &i.effects)),
                    Layer::Text(t) => Some((t.id, &t.effects)),
                    _ => None,
                })
                .map(|(id, fx)| (id, fx.iter().enumerate().filter_map(|(k, e)| Some((e.name.as_str(), (k, e.visible?)))).collect()))
                .collect();
            eval_str(&format!("globalThis.__fxByName = {};", serde_json::to_string(&fx_names).unwrap_or_else(|_| "{}".into())), "fx names")?;
            // a 3D scene has no 2D canvas, so canvasSize is (0, 0) there (lib.sceneScript.d.ts)
            let canvas = if sc.ortho { [sc.width, sc.height] } else { [0.0; 2] };
            let cam = sc.camera.unwrap_or(scene::Camera { eye: [0.0; 3], center: [0.0, 0.0, -1.0], up: [0.0, 1.0, 0.0] });
            let v3 = |v: [f32; 3]| format!("[{}, {}, {}]", v[0], v[1], v[2]);
            // Rust prints infinity as `inf`, which is no JS number
            let (zoom, fov) = (if sc.zoom.is_finite() { sc.zoom } else { 1.0 }, if sc.fov.is_finite() { sc.fov } else { 50.0 });
            eval_str(
                &format!(
                    "engine.userProperties = Object.assign(Object.create(null), {uprops_json}); engine.canvasSize = new Vec2({}, {}); engine.screenResolution = new Vec2({}, {}); __camInit({}, {}, {}, {}, {}); for (const [k, v] of Object.entries({})) thisScene[k] = Array.isArray(v) ? new Vec3(v[0], v[1], v[2]) : v; globalThis.__language = '{}';",
                    canvas[0], canvas[1], sc.width, sc.height, v3(cam.eye), v3(cam.center), v3(cam.up), zoom, fov, scene_properties(sc), system_language()
                ),
                "scene init",
            )?;

            for s in sc.sounds.iter().filter(|s| !s.silent) {
                let _ = eval_str(&format!("if (__layers[{0}]) __layers[{0}].__playing = true;", s.id), "sound state");
            }
            for m in &sc.all_layers {
                let nj = serde_json::to_string(&m.name).unwrap_or_else(|_| "\"\"".into());
                let tj = serde_json::to_string(m.text.as_deref().unwrap_or("")).unwrap_or_else(|_| "\"\"".into());
                let call = format!(
                    "__makeLayer({}, {nj}, {}, {}, [{},{},{}], [{},{},{}], [{},{},{}], [{},{},{}], [{},{}], {tj}, {}, [{},{}]);",
                    m.id,
                    m.visible,
                    m.alpha,
                    m.color[0], m.color[1], m.color[2],
                    m.xform.origin[0], m.xform.origin[1], m.xform.origin[2],
                    m.xform.scale[0], m.xform.scale[1], m.xform.scale[2],
                    m.xform.angles[0].to_degrees(), m.xform.angles[1].to_degrees(), m.xform.angles[2].to_degrees(),
                    m.size[0], m.size[1],
                    m.solid,
                    m.depth[0], m.depth[1]
                );
                let _ = eval_str(&call, "layer reg");
            }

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
            if sc.scripts.iter().any(|b| b.source.contains(".instance")) {
                for l in &sc.layers {
                    let Layer::Particles(p) = l else { continue };
                    let vals = fx_values(sc, p.id, scene::INSTANCE_PASS, 0);
                    eval_str(&format!("__layers[{0}].instance = __fxObject({0}, {1}, 0, {vals});", p.id, scene::INSTANCE_PASS as i64), "particle instance")?;
                }
            }
            let mut watched = HashSet::new();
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
                        (3, *obj_id, format!("fxv: __fxVis({obj_id}, {fx_idx}, {iv})"))
                    }
                    ScriptTarget::AnimRate { obj_id, anim_idx } => {
                        let iv = match b.initial { ScriptVal::Num(n) => n, _ => 1.0 };
                        let kj = format!("'{obj_id}:{anim_idx}'");
                        (
                            2,
                            *obj_id,
                            format!(
                                "prop: 'rate', anim: (__animSlots[{kj}] || (__animSlots[{kj}] = globalThis.__animList[globalThis.__animList.push({{ objId: {obj_id}, animIdx: {anim_idx}, rate: {iv}, blend: 1.0, dirty: false }}) - 1]))"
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
                                "prop: 'blend', anim: (__animSlots[{kj}] || (__animSlots[{kj}] = globalThis.__animList[globalThis.__animList.push({{ objId: {obj_id}, animIdx: {anim_idx}, rate: 1.0, blend: {iv}, dirty: false }}) - 1]))"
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
                        format!("__fxObject({obj_id}, {}, {pass_idx}, {vals}, {})", *fx_idx as i64, serde_json::Value::from(name.as_str()))
                    }
                    (_, Some((obj, fx, prop))) if b.source.contains("getAnimation") => {
                        let (f, p) = fx.map_or((-1, -1), |(f, p)| (f as i64, p as i64));
                        let pj = serde_json::to_string(prop).unwrap_or_default();
                        format!("globalThis.__markValid(new Proxy(__layer, {{ get(t, k) {{ return k === 'getAnimation' ? (n => __tlFind(n === undefined ? {pj} : n, {obj}, {f}, {p})) : t[k]; }} }}))")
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
      _on: {{ cursorEnter: typeof cursorEnter === 'function' && cursorEnter, cursorLeave: typeof cursorLeave === 'function' && cursorLeave,
        cursorMove: typeof cursorMove === 'function' && cursorMove, cursorDown: typeof cursorDown === 'function' && cursorDown,
        cursorUp: typeof cursorUp === 'function' && cursorUp, cursorClick: typeof cursorClick === 'function' && cursorClick }},
      _media: {{ mediaPlaybackChanged: typeof mediaPlaybackChanged === 'function' && mediaPlaybackChanged,
        mediaPropertiesChanged: typeof mediaPropertiesChanged === 'function' && mediaPropertiesChanged,
        mediaTimelineChanged: typeof mediaTimelineChanged === 'function' && mediaTimelineChanged,
        mediaThumbnailChanged: typeof mediaThumbnailChanged === 'function' && mediaThumbnailChanged }},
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
        Ok(ScriptRuntime { _rt: rt, ctx, has_audio, cursor_ids, not_solid, uses_media, watched, tl_dst, anims: vec![], reads_input, screen: [sc.width, sc.height], makes_models, loading: true })
    }

    /// `engine.screenResolution`: the pixel size of the area the wallpaper is drawn in.
    pub fn set_screen(&mut self, px: [f32; 2]) {
        if px == self.screen || !px.iter().all(|v| v.is_finite() && *v > 0.0) {
            return;
        }
        self.screen = px;
        let _ = self.ctx.with(|ctx| ctx.eval::<Value, _>(format!("engine.screenResolution = new Vec2({}, {});", px[0], px[1])).map(|_| ()));
    }

    pub fn media(&mut self, ev: &MediaEvent) {
        let js = |s: &str| serde_json::to_string(s).unwrap_or_default();
        let v3 = |c: &[f32; 3]| format!("new Vec3({}, {}, {})", c[0], c[1], c[2]);
        let (name, obj) = match ev {
            MediaEvent::Playback(s) => ("mediaPlaybackChanged", format!("{{ state: {s} }}")),
            MediaEvent::Properties { title, artist, album } => ("mediaPropertiesChanged", format!("{{ title: {}, artist: {}, albumTitle: {} }}", js(title), js(artist), js(album))),
            MediaEvent::Timeline { position, duration } => ("mediaTimelineChanged", format!("{{ position: {position}, duration: {duration} }}")),
            MediaEvent::Thumbnail { primary, secondary } => ("mediaThumbnailChanged", format!("{{ hasThumbnail: true, primaryColor: {}, secondaryColor: {} }}", v3(primary), v3(secondary))),
        };
        let _ = self.ctx.with(|ctx| ctx.eval::<Value, _>(format!("__media('{name}', {obj});")).map(|_| ()));
    }

    pub fn cursor(&mut self, world: [f32; 2], screen: [f32; 2], down: bool, events: &[(&str, i64, [f32; 2])]) {
        let evs: Vec<String> = events.iter().map(|(n, id, l)| format!("['{n}', {id}, {}, {}]", l[0], l[1])).collect();
        let code = format!("__cursor({}, {}, {}, {}, {down}, [{}]);", world[0], world[1], screen[0], screen[1], evs.join(","));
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
            let code = format!("__tickAll({}, {});", time as f64, dt as f64);
            let _ = ctx.eval::<Value, _>(code);
            if let Ok(Some(ids)) = ctx.eval::<Option<Vec<i64>>, _>("__solidDirty ? (__solidDirty = false, __notSolid()) : null") {
                self.not_solid = ids.into_iter().collect();
            }
            let cmds: Vec<f64> = ctx.eval("__soundCmds.splice(0).flat()").unwrap_or_default();
            out.sounds = cmds
                .as_chunks::<3>().0.iter()
                .map(|c| (c[0] as i64, match c[1] as u8 { 0 => SoundCmd::Play((c[2] >= 0.0).then_some(c[2] as f32)), 1 => SoundCmd::Pause, _ => SoundCmd::Stop }))
                .collect();

            let cmds: Vec<f64> = ctx.eval("__animCmds.splice(0)").unwrap_or_default();
            out.timeline = cmds
                .as_chunks::<3>().0.iter()
                .map(|c| (c[0] as usize, match c[1] as u8 { 0 => Cmd::Play, 1 => Cmd::Pause, 2 => Cmd::Stop, 3 => Cmd::Frame(c[2] as f32), _ => Cmd::Rate(c[2] as f32) }))
                .collect();
            self.anims.extend(ctx.eval::<Vec<usize>, _>("__animNew.splice(0)").unwrap_or_default());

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
                        let is_vec = fx.get::<_, bool>("isVec").unwrap_or(false);
                        let mut vals = [0.0f32; 4];
                        let len = if is_vec {
                            let v = prop_vec3(&fx, "val", [0.0; 3]);
                            vals[0] = v[0];
                            vals[1] = v[1];
                            vals[2] = v[2];
                            3
                        } else {
                            vals[0] = prop_f32(&fx, "val", 0.0);
                            1
                        };
                        out.fx.push(FxPatch {
                            obj_id: fx.get::<_, i64>("objId").unwrap_or(-1),
                            fx_idx: fx.get::<_, i64>("fxIdx").unwrap_or(0) as usize,
                            pass_idx: fx.get::<_, usize>("passIdx").unwrap_or(0),
                            name: prop_str(&fx, "name").unwrap_or_default(),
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
                        out.anims.push(AnimPatch {
                            obj_id: an.get::<_, i64>("objId").unwrap_or(-1),
                            anim_idx: an.get::<_, usize>("animIdx").unwrap_or(0),
                            rate: Some(prop_f32(&an, "rate", 1.0)),
                            blend: Some(prop_f32(&an, "blend", 1.0)),
                        });
                    }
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
        rt.media(&MediaEvent::Thumbnail { primary: [1.0; 3], secondary: [0.0; 3] });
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
        rt.media(&MediaEvent::Thumbnail { primary: [1.0; 3], secondary: [0.0; 3] });
        let p = rt.tick(0.1, 0.1);
        assert!(p.fx_vis.contains(&(460, 0, true)), "{:?}", p.fx_vis);
        assert!(p.fx_vis.contains(&(460, 1, true)), "{:?}", p.fx_vis);
        assert!(rt.tick(1.2, 1.1).fx_vis.contains(&(460, 1, false)));
        rt.media(&MediaEvent::Thumbnail { primary: [0.0; 3], secondary: [1.0; 3] });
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
}
