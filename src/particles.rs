//! CPU particle simulation matching Wallpaper Engine's emitters, initializers,
//! operators, and sprite / spritetrail / ropetrail / rope renderers (see docs/formats/particles.md).

use crate::scene::{f, vec};
use serde_json::Value;
use std::f32::consts::{PI, TAU};

const TRAIL_DT: f32 = 1.0 / 30.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AnimMode {
    Sequence,
    Once,
    RandomFrame,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Renderer {
    Sprite,
    SpriteTrail { length: f32, min_len: f32, max_len: f32 },
    RopeTrail { length: f32, segments: usize, subdiv: usize, uv_scale: f32 },
    Rope { subdiv: usize, uv_scale: f32 },
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Inst {
    pub pos: [f32; 3],
    pub size: [f32; 2],
    pub rot: f32,
    pub color: [f32; 4],
    /// Normalized sequence position `0..1` (or `-(frame_idx + 1.0)` when fixed randomframe).
    pub frame: f32,
    /// Vertical UV sub-slice `[v0, dv]` inside a frame (used by rope ribbons).
    pub v_span: [f32; 2],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParticleEvent {
    pub id: u64,
    pub pos: [f32; 3],
}

#[derive(Clone, Default)]
struct P {
    id: u64,
    pos: [f32; 3],
    vel: [f32; 3],
    life: f32,
    age: f32,
    size: f32,
    size0: f32,
    rot: f32,
    angvel: f32,
    color: [f32; 3],
    color0: [f32; 3],
    alpha: f32,
    alpha0: f32,
    phase: f32,
    freq: f32,
    rand_frame: f32,
    osc_pos_freq: [f32; 3],
    osc_pos_scale: [f32; 3],
    osc_pos_phase: [f32; 3],
    trail: Vec<[f32; 3]>,
    trail_acc: f32,
}

#[derive(Clone, Copy, Default)]
struct ControlPoint {
    flags: u32,
    pos: [f32; 3],
    angle: [f32; 3],
    script_override: bool,
}

struct Emitter {
    kind: String,
    origin: [f32; 3],
    dmin: [f32; 3],
    dmax: [f32; 3],
    dirs: [f32; 3],
    sign: [f32; 3],
    speed_min: f32,
    speed_max: f32,
    cp: i32,
    rate: f32,
    instant: u32,
    flags: u32,
    delay: f32,
    delay0: f32,
    duration: f32,
    min_per_dur: f32,
    max_per_dur: f32,
    min_per_del: f32,
    max_per_del: f32,
    elapsed: f32,
    per_timer: f32,
    per_target: f32,
    emitting: bool,
    acc: f32,
    fired: bool,
}

struct TurbState {
    phase: f32,
    speed: f32,
}

pub struct Sim {
    ps: Vec<P>,
    max: usize,
    emitters: Vec<Emitter>,
    init: Vec<Value>,
    ops: Vec<Value>,
    cps: Vec<ControlPoint>,
    cursor_active: bool,
    turb_state: Vec<Option<TurbState>>,
    seq_cp_idx: usize,
    next_id: u64,
    id_prefix: u64,
    origin_offset: [f32; 3],
    spawn_scale: [f32; 3],
    emitters_stopped: bool,
    spawned_events: Vec<ParticleEvent>,
    dead_events: Vec<ParticleEvent>,
    warm: f32,
    rng: u64,
    time: f32,
    // instanceoverride multipliers
    o_rate: f32,
    o_count: f32,
    o_alpha: f32,
    o_size: f32,
    o_speed: f32,
    o_life: f32,
    o_color: Option<[f32; 3]>,
    o_colorn: [f32; 3],
    /// Multiplies the drawn color, in HDR scenes only as in WE.
    pub brightness: f32,
    pub flags: u32,
    pub seq_mul: f32,
    pub anim_mode: AnimMode,
    pub renderer: Renderer,
    pub unknown: Vec<String>,
}

fn known(name: &str) -> bool {
    matches!(
        name,
        "boxrandom"
            | "sphererandom"
            | "lifetimerandom"
            | "sizerandom"
            | "velocityrandom"
            | "colorrandom"
            | "alpharandom"
            | "rotationrandom"
            | "angularvelocityrandom"
            | "turbulentvelocityrandom"
            | "mapsequencearoundcontrolpoint"
            | "movement"
            | "alphafade"
            | "sizechange"
            | "alphachange"
            | "colorchange"
            | "angularmovement"
            | "oscillatealpha"
            | "oscillatesize"
            | "oscillateposition"
            | "turbulence"
            | "controlpointattract"
            | "vortex"
            | "vortex_v2"
            | "remapvalue"
            | "sprite"
            | "spritetrail"
            | "rope"
            | "ropetrail"
    )
}

impl Sim {
    pub fn new(sys: &Value, over: &Value, seed: u64) -> Sim {
        let arr = |k: &str| sys.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
        let o = |k: &str, d: f32| f(over.get(k), d);
        let flags = f(sys.get("flags"), 0.0) as u32;
        let mut unknown = vec![];

        let mut cps = vec![ControlPoint::default(); 8];
        for c in arr("controlpoint") {
            let id = f(c.get("id"), -1.0) as i32;
            if (0..8).contains(&id) {
                let off = vec(c.get("offset"), [0.0; 3]);
                let cflags = f(c.get("flags"), 0.0) as u32;
                cps[id as usize] = ControlPoint {
                    flags: cflags,
                    pos: if cflags & 1 != 0 { [0.0; 3] } else { off },
                    angle: [0.0; 3],
                    script_override: false,
                };
            }
        }
        for i in 0..8 {
            if let Some(v) = over.get(&format!("controlpoint{i}")) {
                let p = vec(Some(v), cps[i].pos);
                if p.iter().all(|c| c.is_finite()) {
                    cps[i].pos = p;
                    cps[i].script_override = true;
                }
            }
            if let Some(v) = over.get(&format!("controlpointangle{i}")) {
                let a = vec(Some(v), [0.0; 3]);
                if a.iter().all(|c| c.is_finite()) {
                    cps[i].angle = a;
                }
            }
        }

        let emitters = arr("emitter")
            .iter()
            .map(|e| {
                let kind = e.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let cp = f(e.get("controlpoint"), -1.0) as i32;
                let cp = if cp == -1 && (cps[0].flags & 1 != 0) { 0 } else { cp };
                Emitter {
                    origin: vec(e.get("origin"), [0.0; 3]),
                    dmin: vec(e.get("distancemin"), [0.0; 3]),
                    dmax: vec(e.get("distancemax"), [256.0; 3]),
                    dirs: vec(e.get("directions"), [1.0, 1.0, 0.0]),
                    sign: vec(e.get("sign"), [0.0; 3]),
                    speed_min: f(e.get("speedmin"), 0.0),
                    speed_max: f(e.get("speedmax"), 0.0),
                    cp,
                    rate: f(e.get("rate"), 5.0),
                    instant: f(e.get("instantaneous"), 0.0) as u32,
                    flags: f(e.get("flags"), 0.0) as u32,
                    delay: f(e.get("delay"), 0.0),
                    delay0: f(e.get("delay"), 0.0),
                    duration: f(e.get("duration"), 0.0),
                    min_per_dur: f(e.get("minperiodicduration"), 0.0),
                    max_per_dur: f(e.get("maxperiodicduration"), 0.0),
                    min_per_del: f(e.get("minperiodicdelay"), 0.0),
                    max_per_del: f(e.get("maxperiodicdelay"), 0.0),
                    elapsed: 0.0,
                    per_timer: 0.0,
                    per_target: 0.0,
                    emitting: false,
                    acc: 0.0,
                    fired: false,
                    kind,
                }
            })
            .collect::<Vec<_>>();

        let init = arr("initializer");
        let ops = arr("operator");
        let rends = arr("renderer");
        for b in emitters
            .iter()
            .map(|e| e.kind.clone())
            .chain(init.iter().chain(&ops).chain(&rends).filter_map(|v| v.get("name")?.as_str().map(String::from)))
        {
            if !known(&b) && !unknown.contains(&b) {
                unknown.push(b);
            }
        }

        let renderer = parse_renderer(&rends);
        let anim_mode = match sys.get("animationmode").and_then(Value::as_str) {
            Some("randomframe") => AnimMode::RandomFrame,
            Some("once") => AnimMode::Once,
            _ => AnimMode::Sequence,
        };

        let mut rng = seed | 1;
        let turb_state = ops
            .iter()
            .map(|op| {
                if op.get("name").and_then(Value::as_str) == Some("turbulence") {
                    let ph = rng_range(&mut rng, f(op.get("phasemin"), 0.0), f(op.get("phasemax"), 0.0));
                    let sp = rng_range(&mut rng, f(op.get("speedmin"), 500.0), f(op.get("speedmax"), 1000.0));
                    Some(TurbState { phase: ph, speed: sp })
                } else {
                    None
                }
            })
            .collect();

        let warm = f(sys.get("starttime"), 0.0).min(30.0);
        let max = (f(sys.get("maxcount"), 100.0).round().max(1.0) as usize).min(20_000);
        let mut s = Sim {
            ps: Vec::with_capacity(max),
            max,
            emitters,
            init,
            ops,
            cps,
            cursor_active: false,
            turb_state,
            seq_cp_idx: 0,
            next_id: 1,
            id_prefix: 0,
            origin_offset: [0.0; 3],
            spawn_scale: [1.0; 3],
            emitters_stopped: false,
            spawned_events: vec![],
            dead_events: vec![],
            warm,
            rng,
            time: 0.0,
            o_rate: o("rate", 1.0).max(0.0),
            o_count: o("count", 1.0).max(0.0),
            o_alpha: o("alpha", 1.0),
            o_size: o("size", 1.0),
            o_speed: o("speed", 1.0),
            o_life: o("lifetime", 1.0),
            o_color: over.get("color").map(|c| vec(Some(c), [1.0; 3])),
            brightness: o("brightness", 1.0),
            o_colorn: over.get("colorn").map_or([1.0; 3], |c| vec(Some(c), [1.0; 3])),
            flags,
            seq_mul: f(sys.get("sequencemultiplier"), 1.0).max(1e-3),
            anim_mode,
            renderer,
            unknown,
        };
        s.prewarm();
        s
    }

    fn prewarm(&mut self) {
        // Pre-warm: run `starttime` seconds before the first frame, unscaled by the rate override as in Wallpaper Engine.
        let mut t = 0.0;
        while t < self.warm {
            self.advance(0.1);
            t += 0.1;
        }
        self.spawned_events.clear();
        self.dead_events.clear();
    }

    fn rand(&mut self) -> f32 {
        rng_f32(&mut self.rng)
    }

    fn range(&mut self, a: f32, b: f32) -> f32 {
        a + (b - a) * self.rand()
    }

    fn range3(&mut self, a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
        [self.range(a[0], b[0]), self.range(a[1], b[1]), self.range(a[2], b[2])]
    }

    fn spawn(&mut self, e: usize) {
        let em = &self.emitters[e];
        let (kind, origin, dmin, dmax, dirs, sign, smin, smax, cp) =
            (em.kind.clone(), em.origin, em.dmin, em.dmax, em.dirs, em.sign, em.speed_min, em.speed_max, em.cp);
        let (cp_off, cp_angle) = if (0..self.cps.len() as i32).contains(&cp) {
            let c = self.cps[cp as usize];
            (c.pos, c.angle)
        } else {
            ([0.0; 3], [0.0; 3])
        };

        let mut offset = if kind == "sphererandom" {
            if self.flags & 4 != 0 {
                // 3D spherical distribution with cbrt volume weighting
                let theta = self.range(0.0, TAU);
                let cos_t = self.range(-1.0, 1.0);
                let sin_t = (1.0 - cos_t * cos_t).max(0.0).sqrt();
                let rmin3 = dmin[0].max(0.0).powi(3);
                let rmax3 = dmax[0].max(dmin[0]).powi(3);
                let r = self.range(rmin3, rmax3).cbrt();
                [sin_t * theta.cos() * r * dirs[0], sin_t * theta.sin() * r * dirs[1], cos_t * r * dirs[2]]
            } else {
                // 2D disk distribution with sqrt area weighting
                let a = self.range(0.0, TAU);
                let r2_min = dmin[0].max(0.0).powi(2);
                let r2_max = dmax[0].max(dmin[0]).powi(2);
                let rxy = self.range(r2_min, r2_max).sqrt();
                let rz = self.range(-dmax[0], dmax[0]);
                [a.cos() * rxy * dirs[0], a.sin() * rxy * dirs[1], rz * dirs[2]]
            }
        } else {
            let mut off = [0.0; 3];
            for i in 0..3 {
                let v = self.range(dmin[i].min(dmax[i]), dmax[i]);
                off[i] = (if self.rand() < 0.5 { -v } else { v }) * dirs[i];
            }
            off
        };

        for i in 0..3 {
            if sign[i] > 0.5 {
                offset[i] = offset[i].abs();
            } else if sign[i] < -0.5 {
                offset[i] = -offset[i].abs();
            }
        }
        if cp_angle != [0.0; 3] {
            offset = rot_euler3(offset, cp_angle);
        }

        let local_id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = (self.id_prefix << 32) | (local_id & 0xFFFF_FFFF);
        let ws = self.is_worldspace();
        let off = if ws {
            [offset[0] * self.spawn_scale[0], offset[1] * self.spawn_scale[1], offset[2] * self.spawn_scale[2]]
        } else {
            offset
        };
        let mut p = P {
            id,
            pos: [
                self.origin_offset[0] + origin[0] + cp_off[0] + off[0],
                self.origin_offset[1] + origin[1] + cp_off[1] + off[1],
                self.origin_offset[2] + origin[2] + cp_off[2] + off[2],
            ],
            vel: [0.0; 3],
            life: 1.0,
            age: 0.0,
            size: 20.0,
            size0: 20.0,
            rot: 0.0,
            angvel: 0.0,
            color: self.o_colorn,
            color0: self.o_colorn,
            alpha: 1.0,
            alpha0: 1.0,
            phase: self.range(0.0, TAU),
            freq: self.rand(),
            rand_frame: self.rand(),
            osc_pos_freq: [0.0; 3],
            osc_pos_scale: [0.0; 3],
            osc_pos_phase: [0.0; 3],
            trail: if matches!(self.renderer, Renderer::RopeTrail { .. }) { vec![[0.0; 3]; 0] } else { vec![] },
            trail_acc: 0.0,
        };
        if kind == "sphererandom" && (smax > 0.0 || smin != 0.0) {
            let len = (offset[0] * offset[0] + offset[1] * offset[1] + offset[2] * offset[2]).sqrt();
            let dir = if len > 1e-4 { [offset[0] / len, offset[1] / len, offset[2] / len] } else { [0.0, 1.0, 0.0] };
            let sp = self.range(smin, smax);
            p.vel = [dir[0] * sp, dir[1] * sp, dir[2] * sp];
        }

        let init = std::mem::take(&mut self.init);
        for i in &init {
            let mn = |d| i.get("min").map_or(d, |v| f(Some(v), d));
            let mx = |d| i.get("max").map_or(d, |v| f(Some(v), d));
            match i.get("name").and_then(Value::as_str).unwrap_or("") {
                "lifetimerandom" => p.life = self.range(mn(1.0), mx(1.0)),
                "sizerandom" => {
                    let exp = f(i.get("exponent"), 1.0);
                    let t = self.rand().powf(exp);
                    let lo = mn(20.0);
                    let hi = mx(20.0);
                    // CParticle::createSizeRandomInitializer scales JSON size by 0.5
                    p.size = (lo + t * (hi - lo)) * 0.5;
                }
                "alpharandom" => p.alpha = self.range(mn(1.0), mx(1.0)),
                "velocityrandom" => {
                    let v = self.range3(vec(i.get("min"), [-32.0, -32.0, 0.0]), vec(i.get("max"), [32.0, 32.0, 0.0]));
                    p.vel = [p.vel[0] + v[0], p.vel[1] + v[1], p.vel[2] + v[2]];
                }
                "colorrandom" => {
                    let c = self.range3(vec(i.get("min"), [255.0; 3]), vec(i.get("max"), [255.0; 3]));
                    p.color = [c[0] / 255.0 * self.o_colorn[0], c[1] / 255.0 * self.o_colorn[1], c[2] / 255.0 * self.o_colorn[2]];
                }
                "rotationrandom" => p.rot = self.range3(vec(i.get("min"), [0.0; 3]), vec(i.get("max"), [0.0, 0.0, TAU]))[2],
                "angularvelocityrandom" => {
                    let exp = f(i.get("exponent"), 1.0);
                    let lo = vec(i.get("min"), [0.0, 0.0, -5.0])[2];
                    let hi = vec(i.get("max"), [0.0, 0.0, 5.0])[2];
                    p.angvel = lo + self.rand().powf(exp) * (hi - lo);
                }
                "turbulentvelocityrandom" => {
                    let sp = self.range(f(i.get("speedmin"), 100.0), f(i.get("speedmax"), 250.0));
                    let scale = f(i.get("scale"), 1.0);
                    let offset_ang = f(i.get("offset"), 0.0);
                    let timescale = f(i.get("timescale"), 1.0);
                    let fwd = norm3(vec(i.get("forward"), [0.0, 1.0, 0.0]), [0.0, 1.0, 0.0]);
                    let right = norm3(vec(i.get("right"), [1.0, 0.0, 0.0]), [1.0, 0.0, 0.0]);
                    let ph = self.range(f(i.get("phasemin"), 0.0), f(i.get("phasemax"), 100.0));
                    let sp_pos = [
                        p.pos[0] * 0.1 + self.time * timescale + ph,
                        p.pos[1] * 0.1 + self.time * timescale + ph * 0.7,
                        p.pos[2] * 0.1 + self.time * timescale + ph * 1.3,
                    ];
                    let mut dir = norm3(curl_noise(sp_pos), fwd);
                    if scale < 2.0 {
                        let cos_a = dot3(dir, fwd).clamp(-1.0, 1.0);
                        let ang = cos_a.acos() / PI;
                        let max_ang = scale * 0.5;
                        if ang > max_ang && max_ang > 1e-4 {
                            let axis = norm3(cross3(dir, fwd), right);
                            dir = rot_axis3(dir, axis, (ang - max_ang) * PI);
                        }
                    }
                    if offset_ang.abs() > 1e-4 {
                        dir = rot_axis3(dir, right, -offset_ang);
                    }
                    if self.flags & 4 == 0 {
                        dir[2] = 0.0;
                        dir = norm3(dir, [0.0, 1.0, 0.0]);
                    }
                    p.vel = [p.vel[0] + dir[0] * sp, p.vel[1] + dir[1] * sp, p.vel[2] + dir[2] * sp];
                }
                "mapsequencearoundcontrolpoint" => {
                    let cp_i = f(i.get("controlpoint"), 0.0) as usize;
                    let cnt = (f(i.get("count"), 1.0) as usize).max(1);
                    let ang = (self.seq_cp_idx as f32 / cnt as f32) * TAU;
                    self.seq_cp_idx = (self.seq_cp_idx + 1) % cnt;
                    if let Some(c) = self.cps.get(cp_i) {
                        p.pos = c.pos;
                    }
                    let sv = self.range3(vec(i.get("speedmin"), [0.0; 3]), vec(i.get("speedmax"), [0.0; 3]));
                    let (sa, ca) = ang.sin_cos();
                    p.vel = [sv[0] * ca - sv[1] * sa, sv[0] * sa + sv[1] * ca, sv[2]];
                }
                _ => {}
            }
        }
        self.init = init;

        for k in 0..3 {
            p.osc_pos_freq[k] = self.rand();
            p.osc_pos_scale[k] = self.rand();
            p.osc_pos_phase[k] = self.range(0.0, TAU);
        }
        p.life = (p.life * self.o_life).max(1e-3);
        p.size *= self.o_size;
        p.vel = p.vel.map(|v| v * self.o_speed);
        p.alpha *= self.o_alpha;
        if let Some(c) = self.o_color {
            p.color = c;
        }
        p.size0 = p.size;
        p.alpha0 = p.alpha;
        p.color0 = p.color;
        if matches!(self.renderer, Renderer::RopeTrail { .. }) {
            p.trail.push(p.pos);
        }
        self.spawned_events.push(ParticleEvent { id: p.id, pos: p.pos });
        self.ps.push(p);
    }

    pub fn set_id_prefix(&mut self, prefix: u64) {
        self.id_prefix = prefix;
    }

    pub fn set_origin_offset(&mut self, off: [f32; 3]) {
        self.origin_offset = off;
    }

    pub fn set_spawn_scale(&mut self, scale: [f32; 3]) {
        self.spawn_scale = scale;
    }

    pub fn is_worldspace(&self) -> bool {
        self.flags & 1 != 0
    }

    pub fn uses_cursor(&self) -> bool {
        self.cps.iter().any(|c| c.flags & 1 != 0)
    }

    /// Update mouse-linked control points (`flags & 1`) with the cursor position in this sim's space.
    pub fn set_cursor(&mut self, pos: Option<[f32; 3]>) {
        self.cursor_active = pos.is_some();
        let target = pos.unwrap_or([0.0; 3]);
        for cp in &mut self.cps {
            if cp.flags & 1 != 0 && !cp.script_override {
                cp.pos = target;
            }
        }
    }

    /// Update a control point (`0..8`) position and/or Euler orientation (radians) from SceneScript
    /// (`IParticleSystemInstance.controlpoint0..7` / `controlpointangle0..7`).
    pub fn set_script_control_point(&mut self, index: usize, pos: Option<[f32; 3]>, angle: Option<[f32; 3]>) {
        let Some(cp) = self.cps.get_mut(index) else { return };
        if let Some(p) = pos && p.iter().all(|v| v.is_finite()) {
            cp.pos = p;
            cp.script_override = true;
        }
        if let Some(a) = angle && a.iter().all(|v| v.is_finite()) {
            cp.angle = a;
        }
    }

    /// Read a control point's current `(position, angle_radians)` by index (`0..8`).
    #[cfg(test)]
    pub fn control_point(&self, index: usize) -> Option<([f32; 3], [f32; 3])> {
        self.cps.get(index).map(|cp| (cp.pos, cp.angle))
    }

    /// Emit `count` particles per emitter immediately, even when stopped or paused (matching
    /// `IParticleSystem.emitParticles(count)`). Clamped to `10_000` per emitter and `maxcount`.
    pub fn emit_burst(&mut self, count: u32) {
        const MAX_BURST_PER_EMITTER: u32 = 10_000;
        let n = count.min(MAX_BURST_PER_EMITTER) as usize;
        if n == 0 || self.emitters.is_empty() {
            return;
        }
        for e in 0..self.emitters.len() {
            for _ in 0..n {
                if self.ps.len() >= self.max {
                    return;
                }
                self.spawn(e);
            }
        }
    }

    pub fn stop_emitting(&mut self) {
        self.emitters_stopped = true;
    }

    pub fn has_active_emitters(&self) -> bool {
        if self.emitters_stopped {
            return false;
        }
        self.emitters.iter().any(|em| {
            let within_dur = em.duration <= 0.0 || em.elapsed < em.duration;
            let can_emit = em.rate > 0.0 || (em.instant > 0 && !em.fired);
            within_dur && can_emit
        })
    }

    pub fn is_alive(&self) -> bool {
        !self.ps.is_empty() || self.has_active_emitters()
    }

    pub fn spawned_events(&self) -> &[ParticleEvent] {
        &self.spawned_events
    }

    pub fn dead_events(&self) -> &[ParticleEvent] {
        &self.dead_events
    }

    pub fn live_events(&self) -> Vec<ParticleEvent> {
        self.ps.iter().map(|p| ParticleEvent { id: p.id, pos: p.pos }).collect()
    }

    pub fn pos_of(&self, id: u64) -> Option<[f32; 3]> {
        self.ps.binary_search_by_key(&id, |p| p.id).ok().map(|i| self.ps[i].pos)
    }

    pub fn reset_for_reuse(&mut self, seed: u64) {
        self.ps.clear();
        self.spawned_events.clear();
        self.dead_events.clear();
        self.seq_cp_idx = 0;
        self.next_id = 1;
        self.origin_offset = [0.0; 3];
        self.spawn_scale = [1.0; 3];
        self.emitters_stopped = false;
        self.cursor_active = false;
        for cp in &mut self.cps {
            cp.angle = [0.0; 3];
            cp.script_override = false;
            if cp.flags & 1 != 0 {
                cp.pos = [0.0; 3];
            }
        }
        self.rng = seed | 1;
        self.time = 0.0;
        for em in &mut self.emitters {
            em.delay = em.delay0;
            em.elapsed = 0.0;
            em.per_timer = 0.0;
            em.per_target = 0.0;
            em.emitting = false;
            em.acc = 0.0;
            em.fired = false;
        }
        self.prewarm();
    }

    /// Set an `instanceoverride` value while running: `rate`, `count` and `brightness` act at once, the rest on particles spawned from now on.
    pub fn set_override(&mut self, name: &str, v: [f32; 4]) {
        match name {
            "alpha" => self.o_alpha = v[0],
            "size" => self.o_size = v[0],
            "speed" => self.o_speed = v[0],
            "lifetime" => self.o_life = v[0],
            "rate" => self.o_rate = v[0].max(0.0),
            "count" => self.o_count = v[0].max(0.0),
            "colorn" => self.o_colorn = [v[0], v[1], v[2]],
            "brightness" => self.brightness = v[0],
            _ => {}
        }
    }

    #[cfg(test)]
    pub fn positions(&self) -> Vec<[f32; 3]> {
        self.ps.iter().map(|p| p.pos).collect()
    }

    pub fn step(&mut self, dt: f32) {
        self.spawned_events.clear();
        self.dead_events.clear();
        self.advance(dt * self.o_rate);
    }

    fn advance(&mut self, dt: f32) {
        self.time += dt;
        if !self.emitters_stopped {
            for e in 0..self.emitters.len() {
                let em = &mut self.emitters[e];
                if em.delay > 0.0 {
                    em.delay -= dt;
                    continue;
                }
                em.elapsed += dt;
                if em.duration > 0.0 && em.elapsed >= em.duration {
                    continue;
                }
                if em.flags & 4 != 0 {
                    em.per_timer += dt;
                    if em.per_timer >= em.per_target {
                        em.emitting = !em.emitting;
                        em.per_timer = 0.0;
                        let (lo, hi) = if em.emitting { (em.min_per_dur, em.max_per_dur) } else { (em.min_per_del, em.max_per_del) };
                        em.per_target = lo + (hi - lo) * rng_f32(&mut self.rng);
                    }
                    if !em.emitting {
                        continue;
                    }
                }
                let n = if em.instant > 0 {
                    if em.fired { 0 } else { em.fired = true; em.instant as usize }
                } else if em.rate > 0.0 {
                    em.acc += em.rate * self.o_count * dt;
                    let mut n = em.acc.floor() as usize;
                    em.acc -= n as f32;
                    if em.flags & 2 != 0 && n > 1 {
                        n = 1;
                    }
                    n
                } else {
                    0
                };
                for _ in 0..n {
                    if self.ps.len() < self.max {
                        self.spawn(e);
                    }
                }
            }
        }

        let ops = std::mem::take(&mut self.ops);
        let max_trail = match self.renderer {
            Renderer::RopeTrail { segments, .. } => segments.clamp(4, 16),
            _ => 0,
        };
        let trail_step = match self.renderer {
            Renderer::RopeTrail { length, segments, .. } => (length / segments.max(2) as f32).max(1.0 / 60.0).min(TRAIL_DT),
            _ => 0.0,
        };

        for p in &mut self.ps {
            p.age += dt;
            let t = (p.age / p.life).min(1.0);
            let mut alpha_mul = 1.0;
            let mut size_mul = 1.0;
            let mut color_val = p.color0;
            let mut has_movement = false;
            let mut has_angular = false;

            for (oi, o) in ops.iter().enumerate() {
                match o.get("name").and_then(Value::as_str).unwrap_or("") {
                    "movement" => {
                        has_movement = true;
                        for k in 0..3 {
                            p.pos[k] += p.vel[k] * dt;
                        }
                        let g = vec(o.get("gravity"), [0.0; 3]);
                        let drag = (1.0 - f(o.get("drag"), 0.0) * dt).max(0.0);
                        for k in 0..3 {
                            p.vel[k] = (p.vel[k] + g[k] * dt * self.o_speed) * drag;
                        }
                    }
                    "angularmovement" => {
                        has_angular = true;
                        p.rot += p.angvel * dt;
                        let force = vec(o.get("force"), [0.0; 3])[2];
                        let drag = (1.0 - f(o.get("drag"), 0.0) * dt).max(0.0);
                        p.angvel = (p.angvel + force * dt * self.o_speed) * drag;
                    }
                    "alphafade" => {
                        let fi = f(o.get("fadeintime"), 0.5);
                        let fo = f(o.get("fadeouttime"), 0.5);
                        if t < fi {
                            alpha_mul *= t / fi.max(1e-4);
                        }
                        if t > fo {
                            alpha_mul *= (1.0 - (t - fo) / (1.0 - fo).max(1e-4)).max(0.0);
                        }
                    }
                    "alphachange" | "sizechange" => {
                        let (st, et) = (f(o.get("starttime"), 0.0), f(o.get("endtime"), 1.0));
                        let (sv, ev) = (f(o.get("startvalue"), 1.0), f(o.get("endvalue"), 0.0));
                        let k = ((t - st) / (et - st).max(1e-4)).clamp(0.0, 1.0);
                        let v = sv + (ev - sv) * k;
                        if o["name"] == "sizechange" {
                            size_mul *= v;
                        } else {
                            alpha_mul *= v;
                        }
                    }
                    "colorchange" => {
                        let (st, et) = (f(o.get("starttime"), 0.0), f(o.get("endtime"), 1.0));
                        let k = ((t - st) / (et - st).max(1e-4)).clamp(0.0, 1.0);
                        let sv = vec(o.get("startvalue"), [1.0; 3]);
                        let ev = vec(o.get("endvalue"), [1.0; 3]);
                        for i in 0..3 {
                            color_val[i] = p.color0[i] * (sv[i] + (ev[i] - sv[i]) * k);
                        }
                    }
                    "oscillatealpha" | "oscillatesize" => {
                        let lo_f = f(o.get("frequencymin"), 0.0);
                        let fr = lo_f + (f(o.get("frequencymax"), 10.0) - lo_f) * p.freq;
                        let is_sz = o["name"] == "oscillatesize";
                        let (lo, hi) = (f(o.get("scalemin"), if is_sz { 0.8 } else { 0.0 }), f(o.get("scalemax"), if is_sz { 1.2 } else { 1.0 }));
                        let v = lo + (hi - lo) * (0.5 + 0.5 * (p.age * fr + p.phase).cos());
                        if is_sz {
                            size_mul *= v;
                        } else {
                            alpha_mul *= v;
                        }
                    }
                    "oscillateposition" => {
                        let lo_f = f(o.get("frequencymin"), 0.0);
                        let hi_f = f(o.get("frequencymax"), 5.0);
                        let lo_s = f(o.get("scalemin"), 0.0);
                        let hi_s = f(o.get("scalemax"), 10.0);
                        let mask = vec(o.get("mask"), [1.0, 1.0, 0.0]);
                        for axis in 0..3 {
                            let fr = lo_f + (hi_f - lo_f) * p.osc_pos_freq[axis];
                            let sc = lo_s + (hi_s - lo_s) * p.osc_pos_scale[axis];
                            let mv = -sc * fr * (fr * p.age + p.osc_pos_phase[axis]).sin() * dt;
                            p.pos[axis] += mv * mask[axis] * self.o_speed;
                        }
                    }
                    "turbulence" => {
                        if let Some(Some(ts)) = self.turb_state.get(oi) {
                            if ts.speed > 1e-4 {
                                let nscale = f(o.get("scale"), 0.005) * 2.0;
                                let tscale = f(o.get("timescale"), 0.01);
                                let mask = vec(o.get("mask"), [1.0, 1.0, 0.0]);
                                let np = [(p.pos[0] + ts.phase + tscale * self.time) * nscale, p.pos[1] * nscale, p.pos[2] * nscale];
                                let c = curl_noise(np);
                                let len = (c[0] * c[0] + c[1] * c[1] + c[2] * c[2]).sqrt();
                                if len > 1e-4 {
                                    let fscale = ts.speed / len * dt * self.o_speed;
                                    for k in 0..3 {
                                        p.vel[k] += c[k] * fscale * mask[k];
                                    }
                                }
                            }
                        }
                    }
                    "controlpointattract" => {
                        let cp_i = f(o.get("controlpoint"), 0.0) as usize;
                        if let Some(cp) = self.cps.get(cp_i) {
                            if cp.flags & 1 != 0 && !self.cursor_active && !cp.script_override {
                                // `flags & 1` marks a mouse-linked control point in WE; without a live cursor
                                // position here, treating it as [0,0,0] traps local-space trails on the emitter.
                                continue;
                            }
                            let org = vec(o.get("origin"), [0.0; 3]);
                            let sc = f(o.get("scale"), 100.0);
                            let thr = f(o.get("threshold"), 1000.0) * 0.5;
                            let to = [cp.pos[0] + org[0] - p.pos[0], cp.pos[1] + org[1] - p.pos[1], cp.pos[2] + org[2] - p.pos[2]];
                            let d = (to[0] * to[0] + to[1] * to[1] + to[2] * to[2]).sqrt();
                            if d > 1e-3 && d < thr {
                                let k = sc * dt * self.o_speed / d;
                                for j in 0..3 {
                                    p.vel[j] += to[j] * k;
                                }
                            }
                        }
                    }
                    "vortex" | "vortex_v2" => {
                        let cp_i = f(o.get("controlpoint"), 0.0) as usize;
                        let vflags = f(o.get("flags"), 0.0) as u32;
                        let inf_axis = vflags & 1 != 0;
                        let maintain = vflags & 2 != 0;
                        let ring = vflags & 4 != 0;
                        let axis = norm3(vec(o.get("axis"), [0.0, 0.0, 1.0]), [0.0, 0.0, 1.0]);
                        let off = vec(o.get("offset"), [0.0; 3]);
                        let cp_p = match self.cps.get(cp_i) {
                            Some(c) if c.flags & 1 != 0 && !self.cursor_active && !c.script_override => continue,
                            Some(c) => c.pos,
                            None => [0.0; 3],
                        };
                        let to_p = [p.pos[0] - (cp_p[0] + off[0]), p.pos[1] - (cp_p[1] + off[1]), p.pos[2] - (cp_p[2] + off[2])];
                        let axial = if inf_axis { dot3(to_p, axis) } else { 0.0 };
                        let radial = [to_p[0] - axis[0] * axial, to_p[1] - axis[1] * axial, to_p[2] - axis[2] * axial];
                        let dist = (radial[0] * radial[0] + radial[1] * radial[1] + radial[2] * radial[2]).sqrt();
                        let tang = cross3(axis, radial);
                        let tlen = (tang[0] * tang[0] + tang[1] * tang[1] + tang[2] * tang[2]).sqrt();
                        if tlen > 1e-3 {
                            let tang = [tang[0] / tlen, tang[1] / tlen, tang[2] / tlen];
                            let (di, do_) = (f(o.get("distanceinner"), 500.0), f(o.get("distanceouter"), 650.0));
                            let (si, so) = (f(o.get("speedinner"), 2500.0), f(o.get("speedouter"), 0.0));
                            let mut radial_f = [0.0; 3];
                            let spin = if ring {
                                let (rr, rw) = (f(o.get("ringradius"), 300.0), f(o.get("ringwidth"), 50.0).max(1e-3));
                                let (rpd, rpf) = (f(o.get("ringpulldistance"), 50.0).max(1e-3), f(o.get("ringpullforce"), 10.0));
                                let (ri, ro) = (rr - rw * 0.5, rr + rw * 0.5);
                                if dist < ri {
                                    0.0
                                } else if dist <= ro {
                                    si + (so - si) * ((dist - ri) / rw)
                                } else if dist <= ro + rpd {
                                    let pt = (dist - ro) / rpd;
                                    if dist > 1e-3 {
                                        radial_f = [-radial[0] / dist * rpf * pt, -radial[1] / dist * rpf * pt, -radial[2] / dist * rpf * pt];
                                    }
                                    so * (1.0 - pt)
                                } else {
                                    0.0
                                }
                            } else {
                                let dm = do_ - di + 0.1;
                                if dm < 0.0 || dist < di {
                                    si
                                } else if dist > do_ {
                                    so
                                } else {
                                    si + (so - si) * ((dist - di) / dm)
                                }
                            };
                            let mul = dt * self.o_speed;
                            for j in 0..3 {
                                p.vel[j] += (tang[j] * spin + radial_f[j]) * mul;
                            }
                            if maintain && dist > 1e-3 {
                                let cf = f(o.get("centerforce"), 1.0) * mul / dist;
                                for j in 0..3 {
                                    p.vel[j] -= radial[j] * cf;
                                }
                            }
                        }
                    }
                    "remapvalue" => {
                        let scale_in = f(o.get("transforminputscale"), 1.0);
                        let x = p.age * scale_in + p.phase;
                        let is_fbm = o.get("transformfunction").and_then(Value::as_str) == Some("fbmnoise");
                        let sample = |off: f32| {
                            let v = if is_fbm {
                                0.5 * perlin(x + off, p.freq * 7.0, 0.3) + 0.25 * perlin((x + off) * 2.0, p.freq * 14.0, 1.3) + 0.125 * perlin((x + off) * 4.0, p.freq * 28.0, 2.3)
                            } else {
                                perlin(x + off, p.freq * 7.0, 0.3)
                            };
                            (v * 0.5 + 0.5).clamp(0.0, 1.0)
                        };
                        match o.get("output").and_then(Value::as_str).unwrap_or("") {
                            "velocity" => {
                                let lo = vec(o.get("outputrangemin"), [0.0; 3]);
                                let hi = vec(o.get("outputrangemax"), [0.0; 3]);
                                for j in 0..3 {
                                    p.vel[j] = (lo[j] + (hi[j] - lo[j]) * sample(j as f32 * 19.3)) * self.o_speed;
                                }
                            }
                            "speed" => {
                                let lo = f(o.get("outputrangemin"), 0.0);
                                let hi = f(o.get("outputrangemax"), 1.0);
                                let factor = lo + (hi - lo) * sample(31.7);
                                let sp = (p.vel[0] * p.vel[0] + p.vel[1] * p.vel[1] + p.vel[2] * p.vel[2]).sqrt();
                                if sp > 1e-4 {
                                    let s = factor / sp * self.o_speed;
                                    p.vel = [p.vel[0] * s, p.vel[1] * s, p.vel[2] * s];
                                }
                            }
                            "size" => {
                                let lo = f(o.get("outputrangemin"), 1.0);
                                let hi = f(o.get("outputrangemax"), 1.0);
                                size_mul *= lo + (hi - lo) * sample(11.1);
                            }
                            "alpha" => {
                                let lo = f(o.get("outputrangemin"), 1.0);
                                let hi = f(o.get("outputrangemax"), 1.0);
                                alpha_mul *= lo + (hi - lo) * sample(23.5);
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            let _ = (has_movement, has_angular);
            p.color = color_val;
            p.alpha = p.alpha0 * alpha_mul;
            p.size = p.size0 * size_mul;

            if max_trail > 0 {
                p.trail_acc += dt;
                if let Some(last) = p.trail.first().copied() {
                    let dx = p.pos[0] - last[0];
                    let dy = p.pos[1] - last[1];
                    let dz = p.pos[2] - last[2];
                    if p.trail_acc >= trail_step && (dx * dx + dy * dy + dz * dz) > 0.25 {
                        p.trail_acc = 0.0;
                        p.trail.insert(0, p.pos);
                        if p.trail.len() > max_trail {
                            p.trail.pop();
                        }
                    }
                }
            }
        }
        self.ops = ops;
        let dead = &mut self.dead_events;
        self.ps.retain(|p| {
            if p.age < p.life {
                true
            } else {
                dead.push(ParticleEvent { id: p.id, pos: p.pos });
                false
            }
        });
    }

    /// Legacy 2D tuple helper kept for unit tests.
    #[cfg(test)]
    pub fn instances(&self, out: &mut Vec<([f32; 4], [f32; 4], f32)>) {
        out.clear();
        out.extend(self.ps.iter().map(|p| {
            ([p.pos[0], p.pos[1], p.size, p.rot], [p.color[0], p.color[1], p.color[2], p.alpha], (p.age / p.life).min(1.0))
        }));
    }

    /// Emit 3D/trail render instances for the GPU vertex buffer.
    pub fn draw_instances(&self, tex_ratio: f32, tex_frames: usize, out: &mut Vec<Inst>) {
        out.clear();
        self.append_draw_instances(tex_ratio, tex_frames, [0.0; 3], [1.0; 3], 0.0, out);
    }

    /// Append 3D/trail render instances into `out`, applying `pos_offset` / `scale` / `rot_offset`
    /// for localspace child instances and `scale` for worldspace child instances.
    pub fn append_draw_instances(
        &self,
        tex_ratio: f32,
        tex_frames: usize,
        pos_offset: [f32; 3],
        scale: [f32; 3],
        rot_offset: f32,
        out: &mut Vec<Inst>,
    ) {
        let start = out.len();
        let frame_for = |p: &P| -> f32 {
            let t = (p.age / p.life).min(1.0);
            match self.anim_mode {
                AnimMode::RandomFrame if tex_frames > 0 => -(((p.rand_frame * tex_frames as f32).floor() as usize % tex_frames) as f32 + 1.0),
                AnimMode::Once if tex_frames > 0 => (t * (tex_frames.saturating_sub(1)) as f32) / tex_frames as f32,
                _ => (t * self.seq_mul).fract(),
            }
        };

        match self.renderer {
            Renderer::Sprite => {
                out.extend(self.ps.iter().map(|p| Inst {
                    pos: p.pos,
                    size: [p.size, p.size * tex_ratio],
                    rot: p.rot,
                    color: [p.color[0], p.color[1], p.color[2], p.alpha],
                    frame: frame_for(p),
                    v_span: [0.0, 1.0],
                }));
            }
            Renderer::SpriteTrail { length, min_len, max_len } => {
                out.extend(self.ps.iter().filter_map(|p| {
                    let sp = (p.vel[0] * p.vel[0] + p.vel[1] * p.vel[1]).sqrt();
                    if sp < 1e-4 {
                        return None;
                    }
                    let trail_len = (sp * length).clamp(min_len, max_len);
                    let rot = (-p.vel[0]).atan2(p.vel[1]);
                    Some(Inst {
                        pos: p.pos,
                        size: [p.size, p.size * trail_len * tex_ratio],
                        rot,
                        color: [p.color[0], p.color[1], p.color[2], p.alpha],
                        frame: frame_for(p),
                        v_span: [0.0, 1.0],
                    })
                }));
            }
            Renderer::RopeTrail { segments, subdiv, .. } => {
                let mut pts = Vec::with_capacity(segments * subdiv + 1);
                for p in &self.ps {
                    pts.clear();
                    pts.push(p.pos);
                    for &tp in &p.trail {
                        if pts.last().map_or(true, |&prev| dist2(prev, tp) > 0.25) {
                            pts.push(tp);
                        }
                    }
                    if pts.len() < 2 {
                        let sp = (p.vel[0] * p.vel[0] + p.vel[1] * p.vel[1] + p.vel[2] * p.vel[2]).sqrt();
                        if sp < 1.0 {
                            continue;
                        }
                        pts.push([p.pos[0] - p.vel[0] * 0.05, p.pos[1] - p.vel[1] * 0.05, p.pos[2] - p.vel[2] * 0.05]);
                    }
                    let mut spline = Vec::with_capacity((pts.len() - 1) * subdiv + 1);
                    for i in 0..pts.len() - 1 {
                        let p0 = if i > 0 { pts[i - 1] } else { pts[i] };
                        let p1 = pts[i];
                        let p2 = pts[i + 1];
                        let p3 = if i + 2 < pts.len() { pts[i + 2] } else { pts[i + 1] };
                        for k in 0..subdiv {
                            spline.push(catmull_rom(p0, p1, p2, p3, k as f32 / subdiv as f32));
                        }
                    }
                    spline.push(*pts.last().unwrap());
                    let nseg = spline.len().saturating_sub(1);
                    if nseg == 0 {
                        continue;
                    }
                    for s in 0..nseg {
                        let a = spline[s];
                        let b = spline[s + 1];
                        let d = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
                        let seg_len = (d[0] * d[0] + d[1] * d[1]).sqrt();
                        if seg_len < 0.1 {
                            continue;
                        }
                        let t0 = s as f32 / nseg as f32;
                        let t1 = (s + 1) as f32 / nseg as f32;
                        let fade = (1.0 - 0.5 * (t0 + t1)).max(0.0);
                        // Orient quad +Y toward the head (`a`) from the tail (`b`) so UV v=0 sits at the head.
                        let rot = (-(a[0] - b[0])).atan2(a[1] - b[1]);
                        out.push(Inst {
                            pos: [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5, (a[2] + b[2]) * 0.5],
                            size: [p.size * 2.0 * (1.0 - 0.35 * (t0 + t1)), seg_len * 1.1],
                            rot,
                            color: [p.color[0], p.color[1], p.color[2], p.alpha * fade],
                            frame: frame_for(p),
                            v_span: [t0, (t1 - t0).max(1e-3)],
                        });
                    }
                }
            }
            Renderer::Rope { subdiv, .. } => {
                if self.ps.len() < 2 {
                    return;
                }
                let n = self.ps.len();
                let total_segs = (n - 1) * subdiv;
                for i in 0..n - 1 {
                    let p0 = &self.ps[i.saturating_sub(1)];
                    let p1 = &self.ps[i];
                    let p2 = &self.ps[i + 1];
                    let p3 = &self.ps[(i + 2).min(n - 1)];
                    for k in 0..subdiv {
                        let t0 = k as f32 / subdiv as f32;
                        let t1 = (k + 1) as f32 / subdiv as f32;
                        let a = catmull_rom(p0.pos, p1.pos, p2.pos, p3.pos, t0);
                        let b = catmull_rom(p0.pos, p1.pos, p2.pos, p3.pos, t1);
                        let seg_len = ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2)).sqrt();
                        if seg_len < 0.1 {
                            continue;
                        }
                        let idx = i * subdiv + k;
                        let v0 = 1.0 - idx as f32 / total_segs as f32;
                        let v1 = 1.0 - (idx + 1) as f32 / total_segs as f32;
                        let rot = (-(b[0] - a[0])).atan2(b[1] - a[1]);
                        let w = ((p1.size + (p2.size - p1.size) * 0.5 * (t0 + t1)) * 2.0).max(0.5);
                        let c = lerp4([p1.color[0], p1.color[1], p1.color[2], p1.alpha], [p2.color[0], p2.color[1], p2.color[2], p2.alpha], 0.5 * (t0 + t1));
                        out.push(Inst {
                            pos: [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5, (a[2] + b[2]) * 0.5],
                            size: [w, seg_len * 1.1],
                            rot,
                            color: c,
                            frame: 0.0,
                            v_span: [v1, (v0 - v1).abs().max(1e-3)],
                        });
                    }
                }
            }
        }

        if pos_offset != [0.0; 3] || scale != [1.0; 3] || rot_offset != 0.0 {
            let ws = self.is_worldspace();
            let (s, c) = rot_offset.sin_cos();
            let (sx, sy) = (scale[0].abs(), scale[1].abs());
            for inst in &mut out[start..] {
                if !ws {
                    let (px, py) = (inst.pos[0] * scale[0], inst.pos[1] * scale[1]);
                    inst.pos = [
                        pos_offset[0] + px * c - py * s,
                        pos_offset[1] + px * s + py * c,
                        pos_offset[2] + inst.pos[2] * scale[2],
                    ];
                    inst.rot += rot_offset;
                }
                inst.size[0] *= sx;
                inst.size[1] *= sy;
            }
        }
    }

    pub fn capacity(&self) -> usize {
        match self.renderer {
            Renderer::RopeTrail { segments, subdiv, .. } => (self.max * segments * subdiv).min(32_768),
            Renderer::Rope { subdiv, .. } => (self.max * subdiv).min(32_768),
            _ => self.max,
        }
    }
}

fn parse_renderer(rends: &[Value]) -> Renderer {
    let Some(r) = rends.first() else { return Renderer::Sprite };
    match r.get("name").and_then(Value::as_str).unwrap_or("sprite") {
        "spritetrail" => Renderer::SpriteTrail {
            length: f(r.get("length"), 0.05),
            min_len: f(r.get("minlength"), 0.0),
            max_len: f(r.get("maxlength"), 10.0),
        },
        "ropetrail" => Renderer::RopeTrail {
            length: f(r.get("length"), 1.0).max(0.05),
            segments: (f(r.get("segments"), 4.0) as usize).clamp(4, 12),
            subdiv: (f(r.get("subdivision"), 1.0) as usize).clamp(1, 2),
            uv_scale: f(r.get("uvscale"), 1.0),
        },
        "rope" => Renderer::Rope {
            subdiv: (f(r.get("subdivision"), 4.0) as usize).clamp(1, 4),
            uv_scale: f(r.get("uvscale"), 1.0),
        },
        _ => Renderer::Sprite,
    }
}

pub fn rng_f32(rng: &mut u64) -> f32 {
    *rng ^= *rng << 13;
    *rng ^= *rng >> 7;
    *rng ^= *rng << 17;
    (*rng >> 40) as f32 / (1u64 << 24) as f32
}

fn rng_range(rng: &mut u64, a: f32, b: f32) -> f32 {
    a + (b - a) * rng_f32(rng)
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn norm3(v: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
    let l = dot3(v, v).sqrt();
    if l > 1e-4 { [v[0] / l, v[1] / l, v[2] / l] } else { fallback }
}

fn dist2(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)
}

fn lerp4(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t, a[3] + (b[3] - a[3]) * t]
}

fn rot_axis3(v: [f32; 3], axis: [f32; 3], angle: f32) -> [f32; 3] {
    let (s, c) = angle.sin_cos();
    let cr = cross3(axis, v);
    let dt = dot3(axis, v);
    [v[0] * c + cr[0] * s + axis[0] * dt * (1.0 - c), v[1] * c + cr[1] * s + axis[1] * dt * (1.0 - c), v[2] * c + cr[2] * s + axis[2] * dt * (1.0 - c)]
}

fn rot_euler3(v: [f32; 3], angles: [f32; 3]) -> [f32; 3] {
    let (sx, cx) = angles[0].sin_cos();
    let (sy, cy) = angles[1].sin_cos();
    let (sz, cz) = angles[2].sin_cos();
    // Rz * Ry * Rx matching scene::Xform::rotation
    let y1 = v[1] * cx - v[2] * sx;
    let z1 = v[1] * sx + v[2] * cx;
    let x2 = v[0] * cy + z1 * sy;
    let z2 = -v[0] * sy + z1 * cy;
    [x2 * cz - y1 * sz, x2 * sz + y1 * cz, z2]
}

fn catmull_rom(p0: [f32; 3], p1: [f32; 3], p2: [f32; 3], p3: [f32; 3], t: f32) -> [f32; 3] {
    let t2 = t * t;
    let t3 = t2 * t;
    let mut out = [0.0; 3];
    for i in 0..3 {
        out[i] = 0.5 * (2.0 * p1[i] + (-p0[i] + p2[i]) * t + (2.0 * p0[i] - 5.0 * p1[i] + 4.0 * p2[i] - p3[i]) * t2 + (-p0[i] + 3.0 * p1[i] - 3.0 * p2[i] + p3[i]) * t3);
    }
    out
}

const PERM: [u8; 256] = [
    151, 160, 137, 91, 90, 15, 131, 13, 201, 95, 96, 53, 194, 233, 7, 225, 140, 36, 103, 30, 69, 142, 8, 99, 37, 240, 21, 10, 23, 190, 6, 148,
    247, 120, 234, 75, 0, 26, 197, 62, 94, 252, 219, 203, 117, 35, 11, 32, 57, 177, 33, 88, 237, 149, 56, 87, 174, 20, 125, 136, 171, 168, 68, 175,
    74, 165, 71, 134, 139, 48, 27, 166, 77, 146, 158, 231, 83, 111, 229, 122, 60, 211, 133, 230, 220, 105, 92, 41, 55, 46, 245, 40, 244, 102, 143, 54,
    65, 25, 63, 161, 1, 216, 80, 73, 209, 76, 132, 187, 208, 89, 18, 169, 200, 196, 135, 130, 116, 188, 159, 86, 164, 100, 109, 198, 173, 186, 3, 64,
    52, 217, 226, 250, 124, 123, 5, 202, 38, 147, 118, 126, 255, 82, 85, 212, 207, 206, 59, 227, 47, 16, 58, 17, 182, 189, 28, 42, 223, 183, 170, 213,
    119, 248, 152, 2, 44, 154, 163, 70, 221, 153, 101, 155, 167, 43, 172, 9, 129, 22, 39, 253, 19, 98, 108, 110, 79, 113, 224, 232, 178, 185, 112, 104,
    218, 246, 97, 228, 251, 34, 242, 193, 238, 210, 144, 12, 191, 179, 162, 241, 81, 51, 145, 235, 249, 14, 239, 107, 49, 192, 214, 31, 181, 199, 106,
    157, 184, 84, 204, 176, 115, 121, 50, 45, 127, 4, 150, 254, 138, 236, 205, 93, 222, 114, 67, 29, 24, 72, 243, 141, 128, 195, 78, 66, 215, 61, 156, 180,
];

fn pperm(i: usize) -> usize { PERM[i & 255] as usize }

fn grad(h: usize, x: f32, y: f32, z: f32) -> f32 {
    match h & 15 {
        0 => x + y, 1 => -x + y, 2 => x - y, 3 => -x - y,
        4 => x + z, 5 => -x + z, 6 => x - z, 7 => -x - z,
        8 | 12 => y + z, 9 | 13 => -y + z, 10 | 14 => y - z, _ => -y - z,
    }
}

fn perlin(x: f32, y: f32, z: f32) -> f32 {
    let xi = x.floor() as i32 as usize & 255;
    let yi = y.floor() as i32 as usize & 255;
    let zi = z.floor() as i32 as usize & 255;
    let (x, y, z) = (x - x.floor(), y - y.floor(), z - z.floor());
    let ease = |t: f32| t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
    let lerp = |t: f32, a: f32, b: f32| a + t * (b - a);
    let (u, v, w) = (ease(x), ease(y), ease(z));
    let (a, b) = (pperm(xi) + yi, pperm(xi + 1) + yi);
    let (aa, ab, ba, bb) = (pperm(a) + zi, pperm(a + 1) + zi, pperm(b) + zi, pperm(b + 1) + zi);
    lerp(w,
        lerp(v, lerp(u, grad(pperm(aa), x, y, z), grad(pperm(ba), x - 1.0, y, z)),
                lerp(u, grad(pperm(ab), x, y - 1.0, z), grad(pperm(bb), x - 1.0, y - 1.0, z))),
        lerp(v, lerp(u, grad(pperm(aa + 1), x, y, z - 1.0), grad(pperm(ba + 1), x - 1.0, y, z - 1.0)),
                lerp(u, grad(pperm(ab + 1), x, y - 1.0, z - 1.0), grad(pperm(bb + 1), x - 1.0, y - 1.0, z - 1.0))),
    )
}

fn curl_noise(p: [f32; 3]) -> [f32; 3] {
    let e = 1e-3;
    let n3 = |q: [f32; 3]| [perlin(q[0], q[1], q[2]), perlin(q[0] + 89.2, q[1] + 33.1, q[2] + 57.3), perlin(q[0] + 100.3, q[1] + 120.1, q[2] + 142.2)];
    let x0 = n3([p[0] - e, p[1], p[2]]);
    let x1 = n3([p[0] + e, p[1], p[2]]);
    let y0 = n3([p[0], p[1] - e, p[2]]);
    let y1 = n3([p[0], p[1] + e, p[2]]);
    let z0 = n3([p[0], p[1], p[2] - e]);
    let z1 = n3([p[0], p[1], p[2] + e]);
    let d = 2.0 * e;
    [((y1[2] - y0[2]) - (z1[1] - z0[1])) / d, ((z1[0] - z0[0]) - (x1[2] - x0[2])) / d, ((x1[1] - x0[1]) - (y1[0] - y0[0])) / d]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn emits_ages_and_caps() {
        let sys = json!({
            "maxcount": 10, "starttime": 0,
            "emitter": [{"name": "boxrandom", "rate": 100, "distancemax": "10 10 0"}],
            "initializer": [{"name": "lifetimerandom", "min": 1, "max": 1}],
            "operator": [{"name": "movement", "gravity": "0 -100 0"}, {"name": "alphafade", "fadeintime": 0.5, "fadeouttime": 0.5}]
        });
        let mut s = Sim::new(&sys, &Value::Null, 7);
        let mut out = vec![];
        for _ in 0..90 {
            s.step(1.0 / 30.0);
        }
        s.instances(&mut out);
        assert!(!out.is_empty() && out.len() <= 10, "{}", out.len());
        assert!(out.iter().all(|(_, c, t)| *t < 1.0 && c[3] <= 1.0));
        assert!(s.unknown.is_empty());
    }

    /// One particle a second rising 60 px/s for 8 s, as in the scenes measured in Wallpaper Engine 2.9.23.
    fn column(maxcount: u32, starttime: f32, over: Value, secs: f32) -> Vec<f32> {
        let sys = json!({
            "maxcount": maxcount, "starttime": starttime,
            "emitter": [{"name": "boxrandom", "rate": 1, "distancemax": "0 0 0"}],
            "initializer": [{"name": "lifetimerandom", "min": 8, "max": 8}, {"name": "velocityrandom", "min": "0 60 0", "max": "0 60 0"}],
            "operator": [{"name": "movement"}]
        });
        let mut s = Sim::new(&sys, &over, 1);
        for _ in 0..(secs * 64.0) as usize {
            s.step(1.0 / 64.0);
        }
        s.positions().iter().map(|p| p[1]).collect()
    }

    fn spacing(ys: &[f32]) -> f32 {
        (ys[0] - ys[ys.len() - 1]) / (ys.len() - 1) as f32
    }

    #[test]
    fn rate_override_scales_the_whole_simulation_clock() {
        let ys = column(100, 0.0, json!({"rate": 2.0}), 3.0);
        assert_eq!(ys.len(), 6);
        assert!((spacing(&ys) - 60.0).abs() < 2.0, "{ys:?}");
        assert_eq!(column(100, 0.0, json!({"rate": 2.0}), 20.0).len(), 8, "particles age twice as fast too");
        assert_eq!(column(100, 0.0, json!({"rate": 0.4}), 8.2).len(), 3);
        assert_eq!(column(100, 4.0, json!({"rate": 2.0}), 0.0).len(), column(100, 4.0, Value::Null, 0.0).len(), "starttime is not scaled");
    }

    #[test]
    fn count_override_multiplies_emission_only() {
        let ys = column(100, 0.0, json!({"count": 2.0}), 4.0);
        assert_eq!(ys.len(), 8);
        assert!((spacing(&ys) - 30.0).abs() < 2.0, "{ys:?}");
        assert_eq!(column(5, 0.0, json!({"count": 2.0}), 7.0).len(), 5, "maxcount stays");
        let burst = json!({"maxcount": 100, "emitter": [{"name": "boxrandom", "instantaneous": 4, "rate": 0}]});
        let mut s = Sim::new(&burst, &json!({"count": 3.0}), 1);
        s.step(0.1);
        assert_eq!(s.positions().len(), 4, "one-shot emitters ignore it");
    }

    #[test]
    fn instance_brightness_is_read_and_set_while_running() {
        let sys = json!({"maxcount": 1});
        assert_eq!(Sim::new(&sys, &Value::Null, 1).brightness, 1.0);
        let mut s = Sim::new(&sys, &json!({"brightness": 1.5}), 1);
        assert_eq!(s.brightness, 1.5);
        s.set_override("brightness", [0.25, 0.0, 0.0, 0.0]);
        assert_eq!(s.brightness, 0.25);
    }

    #[test]
    fn live_overrides_change_new_particles_only() {
        let sys = json!({"maxcount": 100, "emitter": [{"name": "boxrandom", "rate": 1, "distancemax": "0 0 0"}],
                         "initializer": [{"name": "lifetimerandom", "min": 8, "max": 8}, {"name": "sizerandom", "min": 100, "max": 100}]});
        let mut s = Sim::new(&sys, &Value::Null, 1);
        s.step(1.0);
        for (k, v) in [("alpha", [0.25, 0.0, 0.0, 0.0]), ("size", [2.0, 0.0, 0.0, 0.0]), ("colorn", [1.0, 0.0, 0.0, 0.0]), ("unknown", [9.0; 4])] {
            s.set_override(k, v);
        }
        s.step(1.0);
        let mut out = vec![];
        s.instances(&mut out);
        assert_eq!(out.iter().map(|p| (p.0[2], p.1)).collect::<Vec<_>>(), vec![(50.0, [1.0; 4]), (100.0, [1.0, 0.0, 0.0, 0.25])]);
        s.set_override("rate", [0.0; 4]);
        s.step(5.0);
        assert_eq!(s.positions().len(), 2, "rate acts on the running simulation");
    }

    #[test]
    fn instantaneous_fires_once() {
        let sys = json!({"maxcount": 50, "emitter": [{"name": "sphererandom", "instantaneous": 5}],
                         "initializer": [{"name": "lifetimerandom", "min": 100, "max": 100}], "renderer": [{"name": "rope"}]});
        let mut s = Sim::new(&sys, &Value::Null, 1);
        for _ in 0..10 {
            s.step(0.1);
        }
        let mut out = vec![];
        s.instances(&mut out);
        assert_eq!(out.len(), 5);
        assert!(s.unknown.is_empty());
    }

    #[test]
    fn sizerandom_halves_and_colorn_multiplies() {
        let sys = json!({
            "maxcount": 4,
            "emitter": [{"name": "boxrandom", "instantaneous": 1, "distancemax": "0 0 0"}],
            "initializer": [
                {"name": "lifetimerandom", "min": 10, "max": 10},
                {"name": "sizerandom", "min": 100, "max": 100},
                {"name": "colorrandom", "min": "255 200 100", "max": "255 200 100"}
            ]
        });
        let mut s = Sim::new(&sys, &json!({"colorn": "0.5 0.5 1.0"}), 3);
        s.step(0.016);
        let mut out = vec![];
        s.instances(&mut out);
        assert_eq!(out.len(), 1);
        assert!((out[0].0[2] - 50.0).abs() < 1e-3, "got size {}", out[0].0[2]);
        assert!((out[0].1[0] - 0.5).abs() < 1e-3, "got r {}", out[0].1[0]);
        assert!((out[0].1[1] - (200.0 / 255.0) * 0.5).abs() < 1e-2, "got g {}", out[0].1[1]);
    }

    #[test]
    fn sphererandom_sign_and_emitter_speed() {
        let sys = json!({
            "maxcount": 16, "flags": 4,
            "emitter": [{"name": "sphererandom", "instantaneous": 10, "distancemin": 50, "distancemax": 100, "directions": "1 1 1", "sign": "0 0 1", "speedmin": 100, "speedmax": 100}],
            "initializer": [{"name": "lifetimerandom", "min": 10, "max": 10}]
        });
        let mut s = Sim::new(&sys, &Value::Null, 9);
        s.step(0.1);
        assert!(s.ps.iter().all(|p| p.pos[2] >= 0.0), "sign z=1 must force z >= 0");
        assert!(s.ps.iter().all(|p| {
            let sp = (p.vel[0] * p.vel[0] + p.vel[1] * p.vel[1] + p.vel[2] * p.vel[2]).sqrt();
            (sp - 100.0).abs() < 1e-2
        }), "emitter speed must initialize outward velocity");
    }

    #[test]
    fn mapsequence_turbulence_attract_vortex_remap_known_and_active() {
        let sys = json!({
            "maxcount": 8,
            "controlpoint": [{"id": 0, "flags": 0, "offset": "100 0 0"}],
            "emitter": [{"name": "sphererandom", "instantaneous": 5, "distancemin": 0, "distancemax": 0}],
            "initializer": [
                {"name": "lifetimerandom", "min": 10, "max": 10},
                {"name": "mapsequencearoundcontrolpoint", "controlpoint": 0, "count": 5, "speedmin": "0 100 0", "speedmax": "0 100 0"},
                {"name": "turbulentvelocityrandom", "speedmin": 10, "speedmax": 10, "scale": 0.5, "offset": 0}
            ],
            "operator": [
                {"name": "movement"},
                {"name": "turbulence", "speedmin": 50, "speedmax": 50, "scale": 0.01, "mask": "1 1 0"},
                {"name": "controlpointattract", "controlpoint": 0, "scale": 200, "threshold": 1000},
                {"name": "vortex", "controlpoint": 0, "speedinner": 100, "distanceouter": 500},
                {"name": "remapvalue", "output": "speed", "outputrangemin": 0.5, "outputrangemax": 1.5, "transformfunction": "simplexnoise", "transforminputscale": 5}
            ],
            "renderer": [{"name": "spritetrail", "length": 0.1, "maxlength": 50, "minlength": 2}]
        });
        let mut s = Sim::new(&sys, &Value::Null, 11);
        assert!(s.unknown.is_empty(), "unexpected unknown blocks: {:?}", s.unknown);
        s.step(0.1);
        assert_eq!(s.ps.len(), 5);
        let spread: f32 = s.ps.iter().map(|p| (p.pos[0] - 100.0).hypot(p.pos[1])).sum();
        assert!(spread > 20.0, "particles did not move around control point: {spread}");
    }

    #[test]
    fn ropetrail_records_history_per_particle() {
        let sys = json!({
            "maxcount": 4,
            "emitter": [{"name": "boxrandom", "instantaneous": 1, "distancemax": "0 0 0"}],
            "initializer": [
                {"name": "lifetimerandom", "min": 5, "max": 5},
                {"name": "velocityrandom", "min": "100 0 0", "max": "100 0 0"}
            ],
            "operator": [{"name": "movement"}],
            "renderer": [{"name": "ropetrail", "length": 0.5, "segments": 4}]
        });
        let mut s = Sim::new(&sys, &Value::Null, 4);
        for _ in 0..5 {
            s.step(0.1);
        }
        let mut draw = vec![];
        s.draw_instances(1.0, 0, &mut draw);
        assert!(draw.len() >= 2, "expected multiple ribbon segments for moving ropetrail, got {}", draw.len());
    }

    #[test]
    fn particle_events_track_spawn_live_pos_and_death() {
        let sys = json!({
            "maxcount": 4,
            "emitter": [{"name": "boxrandom", "instantaneous": 1, "rate": 0, "distancemax": "0 0 0"}],
            "initializer": [
                {"name": "lifetimerandom", "min": 1.0, "max": 1.0},
                {"name": "velocityrandom", "min": "100 0 0", "max": "100 0 0"}
            ],
            "operator": [{"name": "movement"}]
        });
        let mut s = Sim::new(&sys, &Value::Null, 1);
        s.step(0.25);
        let sp = s.spawned_events();
        assert_eq!(sp.len(), 1);
        assert!(s.dead_events().is_empty());
        let id = sp[0].id;
        assert!((s.pos_of(id).unwrap()[0] - 25.0).abs() < 1e-2);
        s.step(0.25);
        assert!(s.spawned_events().is_empty());
        assert!((s.pos_of(id).unwrap()[0] - 50.0).abs() < 1e-2);
        assert_eq!(s.live_events().len(), 1);
        s.step(0.6);
        assert_eq!(s.dead_events().len(), 1);
        assert_eq!(s.dead_events()[0].id, id);
        assert!(s.pos_of(id).is_none());
    }

    #[test]
    fn worldspace_origin_offset_affects_only_new_spawns() {
        let sys = json!({
            "maxcount": 4, "flags": 1,
            "emitter": [{"name": "boxrandom", "rate": 1, "distancemax": "0 0 0"}],
            "initializer": [{"name": "lifetimerandom", "min": 10.0, "max": 10.0}]
        });
        let mut s = Sim::new(&sys, &Value::Null, 2);
        assert!(s.is_worldspace());
        s.set_origin_offset([10.0, 20.0, 0.0]);
        s.step(1.0);
        s.set_origin_offset([100.0, 200.0, 0.0]);
        s.step(1.0);
        let ps = s.positions();
        assert_eq!(ps.len(), 2);
        assert_eq!(ps[0], [10.0, 20.0, 0.0]);
        assert_eq!(ps[1], [100.0, 200.0, 0.0]);
    }

    #[test]
    fn localspace_draw_instances_shift_and_scale_with_anchor() {
        let sys = json!({
            "maxcount": 2, "flags": 0,
            "emitter": [{"name": "boxrandom", "instantaneous": 1, "rate": 0, "distancemax": "0 0 0"}],
            "initializer": [
                {"name": "lifetimerandom", "min": 5.0, "max": 5.0},
                {"name": "sizerandom", "min": 20.0, "max": 20.0},
                {"name": "velocityrandom", "min": "0 100 0", "max": "0 100 0"}
            ],
            "operator": [{"name": "movement"}]
        });
        let mut s = Sim::new(&sys, &Value::Null, 3);
        assert!(!s.is_worldspace());
        s.step(0.5);
        let mut out = vec![];
        s.append_draw_instances(1.0, 0, [50.0, -50.0, 0.0], [2.0, 2.0, 1.0], 0.0, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].pos, [50.0, 50.0, 0.0]);
        assert_eq!(out[0].size, [20.0, 20.0]);
    }

    #[test]
    fn stop_emitting_and_is_alive_wait_for_particles_to_die() {
        let burst = json!({
            "maxcount": 2,
            "emitter": [{"name": "boxrandom", "instantaneous": 1, "rate": 0, "distancemax": "0 0 0"}],
            "initializer": [{"name": "lifetimerandom", "min": 1.0, "max": 1.0}]
        });
        let mut b = Sim::new(&burst, &Value::Null, 5);
        assert!(b.is_alive(), "unfired instantaneous emitter must keep child alive");
        b.step(0.5);
        assert!(b.is_alive());
        b.step(0.6);
        assert!(!b.is_alive());

        let cont = json!({
            "maxcount": 4,
            "emitter": [{"name": "boxrandom", "rate": 2, "distancemax": "0 0 0"}],
            "initializer": [{"name": "lifetimerandom", "min": 1.0, "max": 1.0}]
        });
        let mut c = Sim::new(&cont, &Value::Null, 6);
        c.step(0.5);
        assert!(c.is_alive());
        c.stop_emitting();
        c.step(0.25);
        assert_eq!(c.positions().len(), 1, "stopped emitter must not spawn new particles");
        assert!(c.is_alive());
        c.step(0.35);
        assert!(!c.is_alive());
    }

    #[test]
    fn mouse_linked_controlpoint_does_not_trap_local_trails_at_origin() {
        let sys = json!({
            "maxcount": 4,
            "controlpoint": [{"id": 0, "flags": 0, "offset": "0 0 0"}, {"id": 1, "flags": 1, "offset": "0 0 0"}],
            "emitter": [{"name": "sphererandom", "instantaneous": 1, "rate": 0, "distancemax": 0}],
            "initializer": [
                {"name": "lifetimerandom", "min": 5.0, "max": 5.0},
                {"name": "velocityrandom", "min": "0 100 0", "max": "0 100 0"}
            ],
            "operator": [
                {"name": "movement"},
                {"name": "controlpointattract", "controlpoint": 1, "origin": "0 0 0", "scale": 500, "threshold": 100}
            ]
        });
        let mut s = Sim::new(&sys, &Value::Null, 7);
        assert!(s.uses_cursor());
        s.step(1.0);
        let ps = s.positions();
        assert_eq!(ps.len(), 1);
        assert!((ps[0][1] - 100.0).abs() < 5.0, "trail particle should move freely without cursor: {:?}", ps[0]);
    }

    #[test]
    fn mouse_linked_controlpoint_attracts_on_target_and_ignores_off_target() {
        let sys = json!({
            "maxcount": 4,
            "controlpoint": [{"id": 0, "flags": 0, "offset": "0 0 0"}, {"id": 1, "flags": 1, "offset": "0 0 0"}],
            "emitter": [{"name": "sphererandom", "instantaneous": 1, "rate": 0, "distancemax": 0}],
            "initializer": [
                {"name": "lifetimerandom", "min": 5.0, "max": 5.0},
                {"name": "velocityrandom", "min": "0 100 0", "max": "0 100 0"}
            ],
            "operator": [
                {"name": "movement"},
                {"name": "controlpointattract", "controlpoint": 1, "origin": "0 0 0", "scale": 500, "threshold": 100}
            ]
        });

        let mut off = Sim::new(&sys, &Value::Null, 7);
        off.set_cursor(Some([200.0, 0.0, 0.0]));
        off.step(0.1);
        off.step(0.1);
        let po = off.positions()[0];
        assert!(po[0].abs() < 1e-3, "off-target cursor must not attract: {po:?}");
        assert!((po[1] - 20.0).abs() < 1.0, "off-target trail moves freely: {po:?}");

        let mut on = Sim::new(&sys, &Value::Null, 7);
        on.set_cursor(Some([30.0, 0.0, 0.0]));
        on.step(0.1);
        on.step(0.1);
        let pi = on.positions()[0];
        assert!(pi[0] > 4.0, "on-target cursor must attract toward +x: {pi:?}");

        let mut cleared = Sim::new(&sys, &Value::Null, 7);
        cleared.set_cursor(Some([30.0, 0.0, 0.0]));
        cleared.set_cursor(None);
        cleared.step(0.1);
        cleared.step(0.1);
        assert!(cleared.positions()[0][0].abs() < 1e-3, "clearing cursor must disable attraction");
    }

    #[test]
    fn mouse_linked_controlpoint_repels_dust_motes_within_threshold() {
        let sys = json!({
            "maxcount": 4,
            "controlpoint": [{"id": 0, "flags": 0, "offset": "0 0 0"}, {"id": 1, "flags": 1, "offset": "0 0 0"}],
            "emitter": [{"name": "sphererandom", "instantaneous": 1, "rate": 0, "distancemax": 0}],
            "initializer": [
                {"name": "lifetimerandom", "min": 5.0, "max": 5.0},
                {"name": "velocityrandom", "min": "0 0 0", "max": "0 0 0"}
            ],
            "operator": [
                {"name": "movement"},
                {"name": "controlpointattract", "controlpoint": 1, "origin": "0 0 0", "scale": -1024, "threshold": 32}
            ]
        });

        let mut near = Sim::new(&sys, &Value::Null, 11);
        near.set_cursor(Some([10.0, 0.0, 0.0]));
        near.step(0.05);
        near.step(0.05);
        assert!(near.positions()[0][0] < -2.0, "near cursor must repel toward -x: {:?}", near.positions()[0]);

        let mut far = Sim::new(&sys, &Value::Null, 11);
        far.set_cursor(Some([100.0, 0.0, 0.0]));
        far.step(0.05);
        far.step(0.05);
        assert!(far.positions()[0][0].abs() < 1e-3, "far cursor must not repel: {:?}", far.positions()[0]);
    }

    #[test]
    fn mouse_linked_controlpoint_emitter_and_vortex_follow_cursor() {
        let sys = json!({
            "maxcount": 4,
            "controlpoint": [{"id": 0, "flags": 1, "offset": "0 0 0"}],
            "emitter": [{"name": "sphererandom", "instantaneous": 1, "rate": 0, "distancemin": 0, "distancemax": 0}],
            "initializer": [
                {"name": "lifetimerandom", "min": 5.0, "max": 5.0},
                {"name": "velocityrandom", "min": "0 0 0", "max": "0 0 0"}
            ],
            "operator": [
                {"name": "movement"},
                {"name": "vortex", "distanceinner": 0, "distanceouter": 100, "speedinner": 300, "speedouter": 0}
            ]
        });
        let mut s = Sim::new(&sys, &Value::Null, 13);
        assert!(s.uses_cursor());
        s.set_cursor(Some([400.0, -150.0, 0.0]));
        s.step(0.1);
        let p = s.positions()[0];
        assert!((p[0] - 400.0).abs() < 1e-3 && (p[1] - -150.0).abs() < 1e-3, "emitter must spawn at cursor: {p:?}");
    }

    #[test]
    fn reset_for_reuse_clears_mouse_linked_cursor_state() {
        let sys = json!({
            "maxcount": 4,
            "controlpoint": [{"id": 0, "flags": 0, "offset": "0 0 0"}, {"id": 1, "flags": 1, "offset": "0 0 0"}],
            "emitter": [{"name": "sphererandom", "instantaneous": 1, "rate": 0, "distancemax": 0}],
            "initializer": [
                {"name": "lifetimerandom", "min": 5.0, "max": 5.0},
                {"name": "velocityrandom", "min": "0 100 0", "max": "0 100 0"}
            ],
            "operator": [
                {"name": "movement"},
                {"name": "controlpointattract", "controlpoint": 1, "origin": "0 0 0", "scale": 500, "threshold": 100}
            ]
        });
        let mut s = Sim::new(&sys, &Value::Null, 7);
        s.set_cursor(Some([30.0, 0.0, 0.0]));
        s.reset_for_reuse(7);
        s.step(0.1);
        s.step(0.1);
        assert!(s.positions()[0][0].abs() < 1e-3, "reset_for_reuse must clear stale cursor: {:?}", s.positions()[0]);
    }

    #[test]
    fn script_control_point_updates_pos_angle_and_drives_simulation() {
        let sys = json!({
            "maxcount": 8,
            "controlpoint": [{"id": 0, "flags": 0, "offset": "1 2 3"}, {"id": 1, "flags": 1, "offset": "0 0 0"}],
            "emitter": [{"name": "boxrandom", "controlpoint": 0, "rate": 0, "distancemin": "10 0 0", "distancemax": "10 0 0", "sign": "1 0 0"}],
            "initializer": [
                {"name": "lifetimerandom", "min": 5.0, "max": 5.0},
                {"name": "velocityrandom", "min": "0 0 0", "max": "0 0 0"}
            ],
            "operator": [
                {"name": "movement"},
                {"name": "controlpointattract", "controlpoint": 1, "origin": "0 0 0", "scale": 500, "threshold": 200}
            ]
        });
        let mut s = Sim::new(&sys, &json!({"controlpoint2": "7 8 9", "controlpointangle2": "0.1 0.2 0.3"}), 5);
        assert_eq!(s.control_point(0), Some(([1.0, 2.0, 3.0], [0.0; 3])));
        assert_eq!(s.control_point(2), Some(([7.0, 8.0, 9.0], [0.1, 0.2, 0.3])));
        assert_eq!(s.control_point(8), None);

        // Rotate cp0 by +90 deg around Z and move it to (100, 50, 0): offset (10, 0, 0) rotates to (0, 10, 0) -> (100, 60, 0)
        s.set_script_control_point(0, Some([100.0, 50.0, 0.0]), Some([0.0, 0.0, std::f32::consts::FRAC_PI_2]));
        assert_eq!(s.control_point(0), Some(([100.0, 50.0, 0.0], [0.0, 0.0, std::f32::consts::FRAC_PI_2])));

        // Non-finite inputs and out-of-range indices are ignored
        s.set_script_control_point(0, Some([f32::NAN, 0.0, 0.0]), Some([f32::INFINITY, 0.0, 0.0]));
        s.set_script_control_point(99, Some([1.0, 1.0, 1.0]), None);
        assert_eq!(s.control_point(0), Some(([100.0, 50.0, 0.0], [0.0, 0.0, std::f32::consts::FRAC_PI_2])));

        s.emit_burst(1);
        let p0 = s.positions()[0];
        assert!((p0[0] - 100.0).abs() < 1e-2 && (p0[1] - 60.0).abs() < 1e-2, "rotated spawn pos: {p0:?}");

        // Script-overridden cp1 attracts even without an active cursor
        s.set_script_control_point(1, Some([150.0, 60.0, 0.0]), None);
        s.step(0.1);
        s.step(0.1);
        assert!(s.positions()[0][0] > 102.0, "script cp1 should attract toward +x: {:?}", s.positions()[0]);
    }

    #[test]
    fn emit_burst_spawns_while_stopped_and_respects_caps() {
        let sys = json!({
            "maxcount": 6,
            "emitter": [
                {"name": "boxrandom", "rate": 0, "delay": 10.0, "distancemax": "0 0 0"},
                {"name": "boxrandom", "rate": 0, "distancemax": "0 0 0"}
            ],
            "initializer": [{"name": "lifetimerandom", "min": 5.0, "max": 5.0}]
        });
        let mut s = Sim::new(&sys, &Value::Null, 3);
        s.stop_emitting();
        s.set_override("rate", [0.0; 4]);
        s.emit_burst(0);
        assert_eq!(s.positions().len(), 0);

        // 2 emitters * 2 particles = 4 particles even when stopped and rate=0
        s.emit_burst(2);
        assert_eq!(s.positions().len(), 4);
        assert_eq!(s.spawned_events().len(), 4);

        // Huge burst is clamped to maxcount (6) safely
        s.emit_burst(u32::MAX);
        assert_eq!(s.positions().len(), 6);
    }
}
