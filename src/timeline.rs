//! Wallpaper Engine keyframe timelines on scene properties (`{"animation": {...}, "value": ...}`).
//! The curve follows WE's editor (`ui/dist/scripts/scripts.js`): one cubic Bezier per key pair,
//! handle x scaled by half the segment, `step` keys hold, `wraploop` bends the end back to the first key.

use crate::scene::{LayerMeta, ScriptTarget};
use crate::script::{CameraPatch, FxPatch, LayerPatch, ScriptPatch};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Loop,
    Single,
    Mirror,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cmd {
    Play,
    Pause,
    Stop,
    Frame(f32),
    Rate(f32),
}

#[derive(Clone, Copy, Debug)]
struct Key {
    frame: f32,
    value: f32,
    back: [f32; 2],
    front: [f32; 2],
    step: bool,
}

#[derive(Clone, Debug)]
pub struct Timeline {
    pub fps: f32,
    pub len: f32,
    pub mode: Mode,
    wrap: bool,
    relative: bool,
    pub paused: bool,
    pub name: String,
    pub parent: Option<String>,
    chans: Vec<Vec<Key>>,
}

#[derive(Clone, Debug)]
pub struct Track {
    pub target: ScriptTarget,
    pub tl: Timeline,
    pub base: [f32; 4],
    pub n: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Clock {
    pub frame: f32,
    pub playing: bool,
    pub rate: f32,
}

fn handle(k: &Value, side: &str) -> [f32; 2] {
    let h = &k[side];
    if h["enabled"].as_bool() == Some(true) {
        [finite_f32(&h["x"], 0.0), finite_f32(&h["y"], 0.0)]
    } else {
        [0.0; 2]
    }
}

fn bezier(p: [f32; 4], s: f32) -> f32 {
    let t = 1.0 - s;
    t * t * t * p[0] + 3.0 * t * t * s * p[1] + 3.0 * t * s * s * p[2] + s * s * s * p[3]
}

fn segment(a: &Key, b: &Key, f: f32) -> f32 {
    if b.step {
        return a.value;
    }
    let n = (b.frame - a.frame) / 2.0;
    let x = [a.frame, a.frame + a.front[0] * n, b.frame + b.back[0] * n, b.frame];
    let y = [a.value, a.value + a.front[1], b.value + b.back[1], b.value];
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..24 {
        let m = 0.5 * (lo + hi);
        if bezier(x, m) < f {
            lo = m;
        } else {
            hi = m;
        }
    }
    bezier(y, 0.5 * (lo + hi))
}

fn finite_f32(v: &Value, default: f32) -> f32 {
    v.as_f64().map(|x| x as f32).filter(|x| x.is_finite()).unwrap_or(default)
}

fn key_value(v: &Value) -> f32 {
    match v {
        Value::Bool(b) => *b as u8 as f32,
        _ => finite_f32(v, 0.0),
    }
}

impl Timeline {
    pub fn parse(v: &Value) -> Option<Timeline> {
        let a = v.get("animation")?;
        let o = a.get("options")?;
        let chans: Vec<Vec<Key>> = (0..4)
            .map_while(|i| a.get(format!("c{i}"))?.as_array())
            .map(|ks| {
                ks.iter()
                    .filter(|k| k.is_object())
                    .map(|k| Key {
                        frame: finite_f32(&k["frame"], 0.0),
                        value: key_value(&k["value"]),
                        back: handle(k, "back"),
                        front: handle(k, "front"),
                        step: k["step"].as_bool() == Some(true),
                    })
                    .collect()
            })
            .collect();
        let fps = o["fps"].as_f64().unwrap_or(30.0) as f32;
        let len = o["length"].as_f64().unwrap_or(60.0) as f32;
        if chans.iter().all(Vec::is_empty) || !fps.is_finite() || fps <= 0.0 || !len.is_finite() || len <= 0.0 {
            return None;
        }
        Some(Timeline {
            fps,
            len,
            mode: match o["mode"].as_str() {
                Some("single") => Mode::Single,
                Some("mirror") => Mode::Mirror,
                _ => Mode::Loop,
            },
            wrap: o["wraploop"].as_bool() == Some(true),
            relative: a["relative"].as_bool() == Some(true),
            paused: o["startpaused"].as_bool() == Some(true),
            name: o["name"].as_str().unwrap_or("").to_string(),
            parent: o["parent"]["key"].as_str().map(str::to_string),
            chans,
        })
    }

    fn channel(&self, keys: &[Key], f: f32) -> f32 {
        let (first, last) = (&keys[0], &keys[keys.len() - 1]);
        if f <= first.frame {
            return first.value;
        }
        if let Some(w) = keys.windows(2).find(|w| f < w[1].frame) {
            return segment(&w[0], &w[1], f);
        }
        if self.wrap && self.mode == Mode::Loop && self.len > last.frame {
            let end = Key { frame: self.len, value: first.value, back: [-first.front[0], -first.front[1]], front: first.front, step: first.step };
            return segment(last, &end, f);
        }
        last.value
    }

    pub fn value(&self, frame: f32, base: [f32; 4], n: usize) -> [f32; 4] {
        let mut out = base;
        for (c, keys) in self.chans.iter().enumerate().take(n) {
            if !keys.is_empty() {
                out[c] = self.channel(keys, frame) + if self.relative { base[c] } else { 0.0 };
            }
        }
        out
    }

    pub fn clock(&self) -> Clock {
        Clock { frame: 0.0, playing: !self.paused, rate: 1.0 }
    }

    pub fn shown(&self, c: &Clock) -> f32 {
        if self.mode == Mode::Mirror { self.len - (self.len - c.frame).abs() } else { c.frame }
    }

    pub fn advance(&self, c: &mut Clock, dt: f32) {
        if !c.playing {
            return;
        }
        c.frame += dt * self.fps * c.rate;
        match self.mode {
            Mode::Loop => c.frame = c.frame.rem_euclid(self.len),
            Mode::Mirror => c.frame = c.frame.rem_euclid(2.0 * self.len),
            Mode::Single => {
                if !(0.0..self.len).contains(&c.frame) {
                    c.frame = c.frame.clamp(0.0, self.len);
                    c.playing = false;
                }
            }
        }
    }

    pub fn apply(&self, c: &mut Clock, cmd: Cmd) {
        match cmd {
            Cmd::Play => c.playing = true,
            Cmd::Pause => c.playing = false,
            Cmd::Stop => *c = Clock { frame: 0.0, playing: false, rate: c.rate },
            Cmd::Frame(f) => c.frame = f.clamp(0.0, self.len),
            Cmd::Rate(r) => c.rate = r,
        }
    }
}

impl Track {
    pub fn parse(target: ScriptTarget, v: Option<&Value>, base: &[f32]) -> Option<Track> {
        let tl = Timeline::parse(v?)?;
        let mut b = [0.0; 4];
        b[..base.len().min(4)].copy_from_slice(&base[..base.len().min(4)]);
        Some(Track { target, tl, base: b, n: base.len().min(4) })
    }
}

/// Object, effect pass (effect, pass) and property a track animates.
pub type Addr<'a> = (i64, Option<(usize, usize)>, &'a str);

pub fn addr(t: &ScriptTarget) -> Option<Addr<'_>> {
    Some(match t {
        ScriptTarget::Visible(id) => (*id, None, "visible"),
        ScriptTarget::Alpha(id) => (*id, None, "alpha"),
        ScriptTarget::Color(id) => (*id, None, "color"),
        ScriptTarget::Origin(id) => (*id, None, "origin"),
        ScriptTarget::Scale(id) => (*id, None, "scale"),
        ScriptTarget::Angles(id) => (*id, None, "angles"),
        ScriptTarget::Fov(id) => (*id, None, "fov"),
        ScriptTarget::Zoom(id) => (*id, None, "zoom"),
        ScriptTarget::FxConst { obj_id, fx_idx, pass_idx, name } => (*obj_id, Some((*fx_idx, *pass_idx)), name.as_str()),
        _ => return None,
    })
}

/// Index of the track whose clock each track follows: its local group's owner, else itself.
pub fn owners(tracks: &[Track]) -> Vec<usize> {
    tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let (Some(p), Some((obj, fx, _))) = (&t.tl.parent, addr(&t.target)) else { return i };
            tracks.iter().position(|o| addr(&o.target) == Some((obj, fx, p.as_str()))).unwrap_or(i)
        })
        .collect()
}

pub struct Player {
    pub tracks: Vec<Track>,
    owner: Vec<usize>,
    clocks: Vec<Clock>,
    base: HashMap<i64, LayerPatch>,
}

impl Player {
    pub fn new(tracks: &[Track], layers: &[LayerMeta]) -> Option<Player> {
        if tracks.is_empty() {
            return None;
        }
        let base = layers
            .iter()
            .filter(|m| tracks.iter().any(|t| matches!(addr(&t.target), Some((id, None, _)) if id == m.id)))
            .map(|m| {
                let p = LayerPatch {
                    id: m.id,
                    visible: m.visible,
                    alpha: m.alpha,
                    color: m.color,
                    origin: m.xform.origin,
                    scale: m.xform.scale,
                    angles: m.xform.angles,
                    text: None,
                    tex_frame: None,
                };
                (m.id, p)
            })
            .collect();
        Some(Player {
            owner: owners(tracks),
            clocks: tracks.iter().map(|t| t.tl.clock()).collect(),
            tracks: tracks.to_vec(),
            base,
        })
    }

    /// Advance every clock by `dt` seconds and return each track's value.
    pub fn advance(&mut self, dt: f32) -> Vec<(usize, [f32; 4])> {
        for (i, t) in self.tracks.iter().enumerate() {
            if self.owner[i] == i {
                t.tl.advance(&mut self.clocks[i], dt);
            }
        }
        self.tracks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let o = self.owner[i];
                (i, t.tl.value(self.tracks[o].tl.shown(&self.clocks[o]), t.base, t.n))
            })
            .collect()
    }

    pub fn patch(&self, vals: &[(usize, [f32; 4])]) -> ScriptPatch {
        let mut out = ScriptPatch::default();
        let mut at: HashMap<i64, usize> = HashMap::new();
        for &(i, v) in vals {
            let t = &self.tracks[i];
            if let ScriptTarget::FxConst { obj_id, fx_idx, pass_idx, name } = &t.target {
                out.fx.push(FxPatch { obj_id: *obj_id, fx_idx: *fx_idx, pass_idx: *pass_idx, name: name.clone(), vals: v, len: t.n });
                continue;
            }
            match t.target {
                ScriptTarget::Fov(id) => {
                    out.cameras.push(CameraPatch { id, fov: Some(v[0]), zoom: None });
                    continue;
                }
                ScriptTarget::Zoom(id) => {
                    out.cameras.push(CameraPatch { id, fov: None, zoom: Some(v[0]) });
                    continue;
                }
                _ => {}
            }
            let Some((id, None, prop)) = addr(&t.target) else { continue };
            let Some(base) = self.base.get(&id) else { continue };
            let k = *at.entry(id).or_insert_with(|| {
                out.layers.push(base.clone());
                out.layers.len() - 1
            });
            let lp = &mut out.layers[k];
            let v3 = [v[0], v[1], v[2]];
            match prop {
                "visible" => lp.visible = v[0] >= 0.5,
                "alpha" => lp.alpha = v[0],
                "color" => lp.color = v3,
                "origin" => lp.origin = v3,
                "scale" => lp.scale = v3,
                _ => lp.angles = v3,
            }
        }
        out
    }

    pub fn command(&mut self, i: usize, cmd: Cmd) {
        if let Some(&o) = self.owner.get(i) {
            self.tracks[o].tl.apply(&mut self.clocks[o], cmd);
        }
    }

    /// Shown frame and play state of the clock track `i` follows.
    pub fn state(&self, i: usize) -> (f32, bool) {
        let o = self.owner[i];
        (self.tracks[o].tl.shown(&self.clocks[o]), self.clocks[o].playing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::Xform;
    use serde_json::json;

    fn key(frame: f32, value: f32, smooth: bool) -> Value {
        json!({"frame": frame, "value": value, "back": {"enabled": smooth, "x": -1, "y": 0}, "front": {"enabled": smooth, "x": 1, "y": 0}})
    }

    fn tl(options: Value, c0: Vec<Value>) -> Timeline {
        Timeline::parse(&json!({"animation": {"c0": c0, "options": options}, "value": 0})).expect("timeline")
    }

    fn at(t: &Timeline, f: f32) -> f32 {
        t.value(f, [0.0; 4], 1)[0]
    }

    #[test]
    fn keys_without_handles_interpolate_linearly() {
        let t = tl(json!({"fps": 30, "length": 20, "mode": "loop"}), vec![key(0.0, 0.0, false), key(10.0, 10.0, false)]);
        assert!((at(&t, 2.5) - 2.5).abs() < 1e-3);
        assert!((at(&t, 7.0) - 7.0).abs() < 1e-3);
    }

    #[test]
    fn default_handles_ease_in_and_out() {
        let t = tl(json!({"fps": 15, "length": 15, "mode": "single"}), vec![key(0.0, 1.0, true), key(15.0, 0.0, true)]);
        assert!((at(&t, 7.5) - 0.5).abs() < 1e-3);
        assert!((at(&t, 4.453_125) - 0.843_75).abs() < 1e-3, "{}", at(&t, 4.453_125));
    }

    #[test]
    fn a_step_key_holds_the_previous_value_until_its_own_frame() {
        let mut k = key(10.0, 10.0, false);
        k["step"] = json!(true);
        let t = tl(json!({"fps": 30, "length": 20}), vec![key(0.0, 0.0, false), k]);
        assert_eq!(at(&t, 9.0), 0.0);
        assert_eq!(at(&t, 9.99), 0.0);
        assert_eq!(at(&t, 10.0), 10.0, "WE 2.9.23 0x14029d276");
        assert_eq!(at(&t, 12.0), 10.0);
    }

    #[test]
    fn wraploop_bends_back_to_the_first_key_only_in_loop_mode() {
        let keys = vec![key(0.0, 0.0, false), key(10.0, 10.0, false)];
        assert_eq!(at(&tl(json!({"fps": 30, "length": 20, "mode": "loop", "wraploop": null}), keys.clone()), 15.0), 10.0);
        assert!((at(&tl(json!({"fps": 30, "length": 20, "mode": "loop", "wraploop": true}), keys.clone()), 15.0) - 5.0).abs() < 1e-3);
        assert_eq!(at(&tl(json!({"fps": 30, "length": 20, "mode": "single", "wraploop": true}), keys), 15.0), 10.0);
    }

    #[test]
    fn modes_wrap_hold_or_mirror_the_clock() {
        let keys = vec![key(0.0, 0.0, false), key(10.0, 10.0, false)];
        let run = |mode: &str, secs: f32| {
            let t = tl(json!({"fps": 10, "length": 10, "mode": mode}), keys.clone());
            let mut c = t.clock();
            t.advance(&mut c, secs);
            (t.shown(&c), c.playing)
        };
        assert!((run("loop", 1.5).0 - 5.0).abs() < 1e-3);
        assert_eq!(run("single", 1.5), (10.0, false));
        let (f, playing) = run("mirror", 1.5);
        assert!((f - 5.0).abs() < 1e-3 && playing);
    }

    #[test]
    fn relative_timelines_add_the_property_value() {
        let t = Timeline::parse(&json!({"animation": {"relative": true, "c0": [key(0.0, 0.0, false), key(10.0, 10.0, false)], "options": {"fps": 30, "length": 10}}})).unwrap();
        assert_eq!(t.value(5.0, [100.0, 7.0, 0.0, 0.0], 3), [105.0, 7.0, 0.0, 0.0]);
    }

    #[test]
    fn start_paused_waits_for_play_and_commands_move_the_clock() {
        let t = tl(json!({"fps": 10, "length": 10, "mode": "single", "startpaused": true}), vec![key(0.0, 1.0, false), key(10.0, 0.0, false)]);
        let mut c = t.clock();
        t.advance(&mut c, 0.5);
        assert_eq!(c.frame, 0.0);
        t.apply(&mut c, Cmd::Play);
        t.advance(&mut c, 0.5);
        assert!((c.frame - 5.0).abs() < 1e-3);
        t.apply(&mut c, Cmd::Stop);
        assert_eq!((c.frame, c.playing), (0.0, false));
        t.apply(&mut c, Cmd::Frame(4.0));
        t.apply(&mut c, Cmd::Rate(2.0));
        t.apply(&mut c, Cmd::Play);
        t.advance(&mut c, 0.1);
        assert!((c.frame - 6.0).abs() < 1e-3);
    }

    #[test]
    fn player_patches_layers_and_constants_and_children_follow_their_owner() {
        let opts = |parent: Option<&str>| match parent {
            Some(p) => json!({"fps": 10, "length": 10, "mode": "loop", "parent": {"key": p}}),
            None => json!({"fps": 10, "length": 10, "mode": "loop"}),
        };
        let anim = |o: Value| json!({"animation": {"relative": true, "c0": [key(0.0, 0.0, false), key(10.0, 10.0, false)], "options": o}});
        let tracks = vec![
            Track::parse(ScriptTarget::Origin(7), Some(&anim(opts(None))), &[1.0, 2.0, 3.0]).unwrap(),
            Track::parse(ScriptTarget::Alpha(7), Some(&json!({"animation": {"c0": [key(0.0, 1.0, false), key(10.0, 0.0, false)], "options": opts(Some("origin"))}})), &[1.0]).unwrap(),
            Track::parse(ScriptTarget::FxConst { obj_id: 7, fx_idx: 0, pass_idx: 0, name: "multiply".into() }, Some(&anim(opts(None))), &[0.5]).unwrap(),
        ];
        let meta = LayerMeta {
            id: 7,
            parent: None,
            name: "l".into(),
            visible: true,
            alpha: 1.0,
            color: [1.0; 3],
            xform: Xform { origin: [1.0, 2.0, 3.0], scale: [1.0; 3], angle: 0.0, angles: [0.0; 3] },
            size: [1.0; 2],
            text: None,
            depth: [0.0; 2],
            solid: true,
        };
        let mut p = Player::new(&tracks, &[meta]).unwrap();
        p.command(1, Cmd::Rate(2.0));
        let vals = p.advance(0.25);
        assert_eq!(p.state(1), (5.0, true));
        let patch = p.patch(&vals);
        assert_eq!(patch.layers.len(), 1);
        let l = &patch.layers[0];
        let near = |a: f32, b: f32| (a - b).abs() < 1e-4;
        assert!(near(l.origin[0], 6.0) && l.origin[1..] == [2.0, 3.0] && near(l.alpha, 0.5) && l.visible, "{l:?}");
        assert_eq!((patch.fx[0].name.as_str(), patch.fx[0].len), ("multiply", 1));
        assert!(near(patch.fx[0].vals[0], 3.0), "own clock at frame 2.5 plus 0.5: {:?}", patch.fx[0].vals);
    }

    #[test]
    fn visible_timeline_parses_bool_and_numeric_step_keys() {
        let bool_tl = tl(
            json!({"fps": 10, "length": 30, "mode": "loop"}),
            vec![
                json!({"frame": 0, "value": false}),
                json!({"frame": 10, "value": true, "step": true}),
                json!({"frame": 20, "value": false, "step": true}),
            ],
        );
        assert_eq!(at(&bool_tl, 0.0), 0.0);
        assert_eq!(at(&bool_tl, 9.0), 0.0);
        assert_eq!(at(&bool_tl, 10.0), 1.0);
        assert_eq!(at(&bool_tl, 11.0), 1.0);
        assert_eq!(at(&bool_tl, 19.0), 1.0);
        assert_eq!(at(&bool_tl, 20.0), 0.0);
        assert_eq!(at(&bool_tl, 21.0), 0.0);

        let num_tl = tl(
            json!({"fps": 10, "length": 20, "mode": "single"}),
            vec![json!({"frame": 0, "value": 0}), json!({"frame": 10, "value": 1})],
        );
        assert_eq!(at(&num_tl, 0.0), 0.0);
        assert!((at(&num_tl, 4.9) - 0.49).abs() < 1e-3);
        assert!((at(&num_tl, 5.0) - 0.5).abs() < 1e-3);
        assert!((at(&num_tl, 10.0) - 1.0).abs() < 1e-5);
    }

    #[test]
    fn player_advance_and_patch_flips_visible_and_shares_owner_clock() {
        let vis_anim = json!({
            "animation": {
                "c0": [
                    {"frame": 0, "value": false},
                    {"frame": 10, "value": true, "step": true},
                    {"frame": 20, "value": false, "step": true}
                ],
                "options": {"fps": 10, "length": 30, "mode": "loop"}
            },
            "value": false
        });
        let alpha_anim = json!({
            "animation": {
                "c0": [key(0.0, 0.0, false), key(30.0, 1.0, false)],
                "options": {"fps": 10, "length": 30, "mode": "loop", "parent": {"key": "visible"}}
            },
            "value": 0.0
        });
        let tracks = vec![
            Track::parse(ScriptTarget::Visible(9), Some(&vis_anim), &[0.0]).unwrap(),
            Track::parse(ScriptTarget::Alpha(9), Some(&alpha_anim), &[0.0]).unwrap(),
        ];
        assert_eq!(addr(&tracks[0].target), Some((9, None, "visible")));
        assert_eq!(owners(&tracks), vec![0, 0]);
        let meta = LayerMeta {
            id: 9,
            parent: None,
            name: "blink".into(),
            visible: false,
            alpha: 0.0,
            color: [1.0; 3],
            xform: Xform { origin: [0.0; 3], scale: [1.0; 3], angle: 0.0, angles: [0.0; 3] },
            size: [1.0; 2],
            text: None,
            depth: [0.0; 2],
            solid: true,
        };
        let mut p = Player::new(&tracks, &[meta]).unwrap();
        let vals = p.advance(0.5);
        assert!(!p.patch(&vals).layers[0].visible);
        let vals = p.advance(0.6);
        let l = &p.patch(&vals).layers[0];
        assert!(l.visible && (l.alpha - 11.0 / 30.0).abs() < 1e-3, "{l:?}");
        let vals = p.advance(1.0);
        assert!(!p.patch(&vals).layers[0].visible);
    }

    #[test]
    fn malformed_visible_timelines_do_not_panic() {
        for bad in [
            json!(false),
            json!(null),
            json!({"animation": {}}),
            json!({"animation": {"c0": "bad", "options": {"fps": 30, "length": 10}}}),
            json!({"animation": {"c0": [null, "bad", 42], "options": {"fps": 30, "length": 10}}}),
            json!({"animation": {"c0": [{"frame": 0, "value": true}], "options": {"fps": 1e300, "length": 10}}}),
            json!({"animation": {"c0": [{"frame": 0, "value": true}], "options": {"fps": 30, "length": 1e300}}}),
            json!({"animation": {"c0": [{"frame": 0, "value": true}], "options": {"fps": 0, "length": 10}}}),
        ] {
            assert!(Timeline::parse(&bad).is_none(), "expected None for {bad}");
        }
        let mixed = json!({
            "animation": {
                "c0": [null, {"frame": 1e300, "value": 1e300}, {"frame": 5, "value": true, "step": true}],
                "options": {"fps": 10, "length": 10}
            },
            "value": false
        });
        let t = Timeline::parse(&mixed).unwrap();
        assert_eq!(at(&t, 0.0), 0.0);
        assert_eq!(at(&t, 6.0), 1.0);
    }

    #[test]
    fn camera_lens_timelines_go_to_the_camera_and_not_to_the_layer() {
        let anim = json!({"animation": {"c0": [key(0.0, 40.0, false), key(10.0, 60.0, false)], "options": {"fps": 10, "length": 10}}});
        let tracks: Vec<Track> = [ScriptTarget::Fov(4), ScriptTarget::Zoom(4)].into_iter().map(|t| Track::parse(t, Some(&anim), &[50.0]).unwrap()).collect();
        assert_eq!(addr(&tracks[0].target), Some((4, None, "fov")));
        assert_eq!(addr(&tracks[1].target), Some((4, None, "zoom")));
        let mut p = Player::new(&tracks, &[]).unwrap();
        let vals = p.advance(0.5);
        let patch = p.patch(&vals);
        assert!(patch.layers.is_empty());
        assert_eq!((patch.cameras[0].id, patch.cameras[0].zoom, patch.cameras[1].fov), (4, None, None));
        assert!((patch.cameras[0].fov.unwrap() - 50.0).abs() < 1e-3 && (patch.cameras[1].zoom.unwrap() - 50.0).abs() < 1e-3);
    }
}
