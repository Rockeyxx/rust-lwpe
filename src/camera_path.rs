//! Camera paths and the camera fade of 3D scenes: parsing path files, choosing the path to play and
//! sampling the camera. Nothing here draws.

use crate::particles::rng_f32;
use crate::scene::{Camera, CameraLayer, Scene, Xform, b, f, val, vec};
use crate::timeline::Timeline;
use glam::{Mat4, Vec3};
use serde_json::{Value, json};

/// Limits on path files, which come from the Workshop. The longest installed path lasts 450 s and has 2 keyframes.
pub const MAX_PATHS: usize = 256;
const MAX_KEYFRAMES: usize = 4096;
const MAX_DURATION: f32 = 86400.0;
const MAX_GLOBAL_ANIMATIONS: usize = 256;
/// Markers on one path, and the JSON text of one: a script gets a copy of it each time the path passes it.
const MAX_EVENTS: usize = 256;
const MAX_EVENT_JSON: usize = 1024;
/// How many parents of a camera layer are followed. A scene file can make layers parents of each other.
const MAX_PARENTS: usize = 32;

/// Seconds the camera fade takes at each end of a path. Verified in WE 2.8.42 (`distribution/wallpaper64.exe`
/// `0x140172123..0x14017216a`: `xmm9 = 0.5`, `xmm6 = 1.0`, linear ramp `1 - 2*t` / `1 - 2*(duration - t)`).
const FADE_SECONDS: f32 = 0.5;

/// Default tint of WE's `assets/shaders/fade.frag` (`"default": "0.315, 0.135, 0.1125"`) when `schemecolor` is absent.
pub const DEFAULT_FADE_TINT: [f32; 3] = [0.315, 0.135, 0.1125];

/// Fade quad RGB color: `schemecolor * 0.7`, matching WE's `assets/shaders/fade.frag` (`gl_FragColor = vec4(color * 0.7, g_Alpha)`).
pub fn fade_color(schemecolor: [f32; 3]) -> [f32; 3] {
    std::array::from_fn(|i| {
        let c = schemecolor[i];
        let safe = if c.is_finite() { c.clamp(0.0, 1.0) } else { DEFAULT_FADE_TINT[i] };
        safe * 0.7
    })
}

/// Source of playback time for an authored `ICameraPath`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClockSource {
    #[default]
    Local,
    Global,
    TimeOfDay,
}

impl ClockSource {
    pub fn parse(s: Option<&str>) -> Self {
        match s.map(str::trim) {
            Some(v) if v.eq_ignore_ascii_case("timeofday") => Self::TimeOfDay,
            _ => Self::Local,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Global => "global",
            Self::TimeOfDay => "timeofday",
        }
    }
}

/// What a path does at its last frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Playback {
    /// Ends, so the next path of the sequence follows.
    #[default]
    Once,
    /// Starts over and never ends on its own.
    Loop,
    /// Runs back to the start and never ends on its own.
    Mirror,
}

impl Playback {
    fn parse(mode: Option<&str>) -> Self {
        match mode {
            Some("single") => Self::Once,
            Some("mirror") => Self::Mirror,
            _ => Self::Loop,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Loop => "loop",
            Self::Mirror => "mirror",
        }
    }
}

/// The camera at one moment of a path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraKeyframe {
    pub timestamp: f32,
    pub eye: [f32; 3],
    pub center: [f32; 3],
    pub up: [f32; 3],
    pub zoom: Option<f32>,
    pub fov: Option<f32>,
}

/// A marker on a path's timeline, which calls `animationEvent` of the camera's scripts.
#[derive(Clone, Debug, PartialEq)]
pub struct PathEvent {
    pub frame: f32,
    /// The event as the file has it; scripts get all of its keys (WE 2.9.74 `0x14029d050`).
    pub json: Value,
}

/// An entry of scene.json's `globalanimations`: a clock that camera paths share. It runs whether or not a camera uses it.
#[derive(Clone, Debug, PartialEq)]
pub struct GlobalAnimation {
    pub id: u64,
    /// Finite and above 0.
    pub fps: f32,
    /// Whole frames, at least 1; `length / fps` is at most `MAX_DURATION`.
    pub length: f32,
    pub rate: f32,
    pub playback: Playback,
    pub time_of_day: bool,
    pub start_paused: bool,
    wrap_loop: bool,
}

impl GlobalAnimation {
    pub fn duration(&self) -> f32 {
        self.length / self.fps
    }
}

/// Reads `globalanimations` as WE does (2.9.74 `0x1401a3600`, `0x1401a27d0`): an entry needs a positive `id` that no entry
/// before it has, and `options` with a positive `length` and `fps`.
pub fn parse_global_animations(v: Option<&Value>) -> Vec<GlobalAnimation> {
    let mut out: Vec<GlobalAnimation> = vec![];
    for e in v.and_then(Value::as_array).into_iter().flatten() {
        if out.len() >= MAX_GLOBAL_ANIMATIONS {
            break;
        }
        let Some(id) = e.get("id").and_then(Value::as_u64).filter(|id| *id != 0 && out.iter().all(|g| g.id != *id)) else { continue };
        let Some(opts) = e.get("options") else { continue };
        let Some((fps, length)) = frames_of(opts) else { continue };
        let rate = f(opts.get("rate"), 1.0);
        let mode = opts.get("mode").and_then(Value::as_str);
        out.push(GlobalAnimation {
            id,
            fps,
            length,
            rate: if rate.is_finite() { rate } else { 1.0 },
            playback: Playback::parse(mode),
            time_of_day: mode == Some("timeofday"),
            start_paused: b(opts.get("startpaused"), false),
            wrap_loop: b(opts.get("wraploop"), false),
        });
    }
    out
}

/// `fps` and `length` (whole frames) of an animation's `options`, when it lasts some time but no more than `MAX_DURATION`.
fn frames_of(opts: &Value) -> Option<(f32, f32)> {
    let positive = |k: &str| opts.get(k).map(|v| f(Some(v), 0.0)).filter(|v| v.is_finite() && *v > 0.0);
    let (fps, length) = (positive("fps")?, positive("length")?.trunc());
    let duration = length / fps;
    (length >= 1.0 && duration > 0.0 && duration <= MAX_DURATION).then_some((fps, length))
}

/// The running clock of a [`GlobalAnimation`].
#[derive(Clone, Debug)]
struct SharedClock {
    anim: GlobalAnimation,
    /// Seconds: up to the duration, or up to twice that in a mirrored animation, whose second half runs backwards.
    time: f64,
    /// A `single` animation that reached its end. Paths on it are over.
    finished: bool,
}

impl SharedClock {
    fn new(anim: &GlobalAnimation) -> Self {
        SharedClock { anim: anim.clone(), time: 0.0, finished: false }
    }

    fn advance(&mut self, dt: f32) {
        if self.anim.start_paused || self.finished || !dt.is_finite() || dt <= 0.0 {
            return;
        }
        let (step, duration) = (dt as f64 * self.anim.rate as f64, self.anim.duration() as f64);
        let time = self.time + step;
        match self.anim.playback {
            Playback::Once => {
                self.time = time.clamp(0.0, duration);
                self.finished = (step > 0.0 && time >= duration) || (step < 0.0 && time <= 0.0);
            }
            Playback::Loop => self.time = time.rem_euclid(duration),
            Playback::Mirror => self.time = time.rem_euclid(2.0 * duration),
        }
    }
}

/// One camera move. The fields are private because playback relies on what `new` checks.
#[derive(Clone, Debug, PartialEq)]
pub struct CameraPath {
    id: String,
    name: String,
    visible: bool,
    /// Finite, `0..=MAX_DURATION`.
    duration: f32,
    fps: f32,
    frame_count: f32,
    rate: f32,
    clock_source: ClockSource,
    /// Index of the `GlobalAnimation` it runs on.
    shared: Option<usize>,
    /// False for a path on a global animation the scene does not have. WE lists it but never plays it.
    playable: bool,
    playback: Playback,
    events: Vec<PathEvent>,
    /// Never empty, sorted by timestamp, every value finite.
    transforms: Vec<CameraKeyframe>,
    /// The axes of eye, center and up the path moves. The others come from the camera layer.
    keyed: [[bool; 3]; 3],
}

/// `ICamera.queuemode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QueueMode {
    #[default]
    Sequential,
    Random,
}

impl QueueMode {
    pub fn parse(s: Option<&str>) -> Self {
        match s.map(str::trim) {
            Some(v) if v.eq_ignore_ascii_case("random") => Self::Random,
            _ => Self::Sequential,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sequential => "sequential",
            Self::Random => "random",
        }
    }
}

/// The playback options of `ICamera` in lib.sceneScript.d.ts, with the defaults it documents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CameraQueueConfig {
    pub mode: QueueMode,
    /// When false, each path plays once and the last camera state is held.
    pub repeat_sequence: bool,
    /// Turn the camera off once a sequence that does not repeat is over.
    pub disable_after_completion: bool,
    /// Keep advancing while another camera is the selected one.
    pub background_play: bool,
}

impl Default for CameraQueueConfig {
    fn default() -> Self {
        CameraQueueConfig { mode: QueueMode::Sequential, repeat_sequence: true, disable_after_completion: false, background_play: true }
    }
}

/// What to draw a frame with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraSample {
    pub eye: [f32; 3],
    pub center: [f32; 3],
    pub up: [f32; 3],
    /// 1.0 when the path has no zoom.
    pub zoom: f32,
    /// Per-keyframe vertical FOV in degrees, when authored on the path.
    pub fov: Option<f32>,
    /// Opacity of the fade quad over the scene: 0 is clear, 1 covers it.
    pub fade_alpha: f32,
}

impl CameraPath {
    #[cfg(test)]
    pub fn sample(&self, t: f32) -> CameraSample {
        self.sample_from(t, &Camera::DEFAULT_3D)
    }

    /// Sorts the keyframes and drops those no camera can be built from. An unusable `up` becomes +Y and
    /// an unusable zoom/fov is ignored. None when no keyframe is left.
    pub fn new(name: String, duration: f32, transforms: Vec<CameraKeyframe>) -> Option<CameraPath> {
        let duration = if duration.is_finite() { duration.clamp(0.0, MAX_DURATION) } else { 0.0 };
        let mut transforms: Vec<_> = transforms
            .into_iter()
            .take(MAX_KEYFRAMES)
            .filter_map(|k| {
                let up = Vec3::from(k.up).normalize_or(Vec3::Y).to_array();
                Camera::new(k.eye, k.center, up)?;
                k.timestamp.is_finite().then_some(CameraKeyframe {
                    up,
                    zoom: k.zoom.filter(|z| z.is_finite() && *z > 0.0),
                    fov: k.fov.filter(|v| v.is_finite()).map(|v| v.clamp(1.0, 179.0)),
                    ..k
                })
            })
            .collect();
        transforms.sort_by(|a, b| a.timestamp.total_cmp(&b.timestamp));
        (!transforms.is_empty()).then_some(CameraPath {
            id: String::new(),
            name,
            visible: true,
            duration,
            fps: 30.0,
            frame_count: duration * 30.0,
            rate: 1.0,
            clock_source: ClockSource::Local,
            shared: None,
            playable: true,
            playback: Playback::Once,
            events: vec![],
            transforms,
            keyed: [[true; 3]; 3],
        })
    }

    pub fn id(&self) -> &str { &self.id }
    pub fn name(&self) -> &str { &self.name }
    pub fn visible(&self) -> bool { self.visible }
    pub fn duration(&self) -> f32 { self.duration }
    pub fn fps(&self) -> f32 { self.fps }
    pub fn frame_count(&self) -> f32 { self.frame_count }
    pub fn rate(&self) -> f32 { self.rate }
    pub fn clock_source(&self) -> ClockSource { self.clock_source }
    pub fn shared(&self) -> Option<usize> { self.shared }
    pub fn playable(&self) -> bool { self.playable }
    pub fn playback(&self) -> Playback { self.playback }
    pub fn events(&self) -> &[PathEvent] { &self.events }
    pub fn keyed(&self) -> &[[bool; 3]; 3] { &self.keyed }
    pub fn transforms(&self) -> &[CameraKeyframe] { &self.transforms }

    /// The camera `t` seconds in, without the fade. It holds the first keyframe before its timestamp and the
    /// last one after it: demon_core's paths last 300 s and more with their last keyframe at 40 s or earlier.
    /// Keyframes that share a timestamp are a cut to the last of them. Axes without keys come from `pose`.
    pub fn sample_from(&self, t: f32, pose: &Camera) -> CameraSample {
        let next = self.transforms.partition_point(|k| k.timestamp <= t);
        let a = &self.transforms[next.saturating_sub(1)];
        let b = self.transforms.get(next).unwrap_or(a);
        let span = b.timestamp - a.timestamp;
        let s = if span.is_finite() && span > 0.0 { ((t - a.timestamp) / span).clamp(0.0, 1.0) } else { 0.0 };
        // weighted, since `a + (b - a) * s` can overflow
        let mix = |a: f32, b: f32| a * (1.0 - s) + b * s;
        let mix3 = |a: [f32; 3], b: [f32; 3], keyed: [bool; 3], pose: [f32; 3]| std::array::from_fn(|i| if keyed[i] { mix(a[i], b[i]) } else { pose[i] });
        let [eye, center, up] = self.keyed;
        let fov = match (a.fov, b.fov) {
            (Some(fa), Some(fb)) => Some(mix(fa, fb)),
            (Some(fa), None) => Some(fa),
            (None, Some(fb)) => Some(fb),
            (None, None) => None,
        };
        CameraSample {
            eye: mix3(a.eye, b.eye, eye, pose.eye),
            center: mix3(a.center, b.center, center, pose.center),
            // opposite ups cancel out halfway
            up: Vec3::from(mix3(a.up, b.up, up, pose.up)).normalize_or(mix3(a.up, a.up, up, pose.up).into()).to_array(),
            zoom: mix(a.zoom.unwrap_or(1.0), b.zoom.unwrap_or(1.0)),
            fov,
            fade_alpha: 0.0,
        }
    }
}

fn parse_paths_inner(json: &Value, keep_hidden: bool) -> Vec<CameraPath> {
    fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
        v.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
    }
    let items = json.as_array().map(Vec::as_slice).unwrap_or_else(|| list(json, "paths"));
    let keyframe = |k: &Value| CameraKeyframe {
        timestamp: f(k.get("timestamp"), f32::NAN),
        eye: vec(k.get("eye"), [f32::NAN; 3]),
        center: vec(k.get("center"), [f32::NAN; 3]),
        up: vec(k.get("up"), [f32::NAN; 3]),
        zoom: k.get("zoom").map(|z| f(Some(z), f32::NAN)),
        fov: k.get("fov").map(|v| f(Some(v), f32::NAN)),
    };
    items
        .iter()
        .take(MAX_PATHS)
        .filter_map(|p| {
            let disabled = b(p.get("disabled"), false);
            if !keep_hidden && disabled {
                return None;
            }
            let visible = b(p.get("visible"), true) && !disabled;
            let name = p.get("name").map(val).and_then(Value::as_str).unwrap_or_default().to_string();
            let id = match p.get("id").map(val) {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            let opts = p.get("options");
            let fps_raw = f(opts.and_then(|o| o.get("fps")).or_else(|| p.get("fps")), 30.0);
            let fps = if fps_raw.is_finite() && fps_raw > 0.0 { fps_raw.clamp(0.001, 1000.0) } else { 30.0 };
            let length_raw = opts.and_then(|o| o.get("length")).or_else(|| p.get("frameCount")).map(|v| f(Some(v), f32::NAN));
            let length = length_raw.filter(|v| v.is_finite() && *v >= 0.0).map(|v| v.min(MAX_DURATION * fps));
            let dur_val = p.get("duration").map(|v| f(Some(v), f32::NAN));
            let duration = match dur_val {
                Some(d) => d,
                None => length.map_or(0.0, |l| l / fps),
            };
            let rate_raw = f(opts.and_then(|o| o.get("rate")).or_else(|| p.get("rate")), 1.0);
            let rate = if rate_raw.is_finite() { rate_raw.max(0.0) } else { 1.0 };
            let clock_source = ClockSource::parse(
                opts.and_then(|o| o.get("mode"))
                    .or_else(|| p.get("clockSource"))
                    .map(val)
                    .and_then(Value::as_str),
            );
            let mut path = CameraPath::new(name, duration, list(p, "transforms").iter().take(MAX_KEYFRAMES).map(keyframe).collect())?;
            path.id = id;
            path.visible = visible;
            path.fps = fps;
            path.frame_count = length.unwrap_or(path.duration * fps);
            path.rate = rate;
            path.clock_source = clock_source;
            Some(path)
        })
        .collect()
}

/// The paths of one file named by `camera.paths` in scene.json. Paths marked `"disabled": true`
/// (WE 2.8.42 `0x14018e1bd..0x14018e28e`) or without a usable keyframe are left out.
pub fn parse_path_file(json: &Value) -> Vec<CameraPath> {
    parse_paths_inner(json, false)
}

/// Paths for a camera layer in tests, written as keyframes. Real layers use [`parse_layer_path_file`].
#[cfg(test)]
pub fn parse_camera_paths(json: &Value) -> Vec<CameraPath> {
    parse_paths_inner(json, true)
}

/// The paths of the file a camera layer names in `path`: one keyframe curve per axis of `eye`, `center` and
/// `up` (`{"c0": [...], "c1": [...], "c2": [...]}`) and one for `zoom` and `fov` (WE 2.9.23 `0x14024fff0`, sampler
/// `0x140251b50`). A path with `scope: "global"` takes its whole timeline from the entry of `globals` it names.
/// Left out: paths without a positive `fps` and `length`.
pub fn parse_layer_path_file(json: &Value, globals: &[GlobalAnimation]) -> Vec<CameraPath> {
    let paths = json.get("paths").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    paths.iter().take(MAX_PATHS).enumerate().filter_map(|(i, p)| curve_path(p, i, globals)).collect()
}

/// The markers of a path, in the order of the file. Each needs a string `name` and a number `frame` (WE 2.9.74 `0x14029d050`).
fn parse_events(v: Option<&Value>) -> Vec<PathEvent> {
    let list = v.and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    list.iter()
        .filter_map(|e| {
            e.get("name")?.as_str()?;
            let frame = e.get("frame")?.as_f64()? as f32;
            (frame.is_finite() && e.to_string().len() <= MAX_EVENT_JSON).then(|| PathEvent { frame, json: e.clone() })
        })
        .take(MAX_EVENTS)
        .collect()
}

fn curve_path(p: &Value, index: usize, globals: &[GlobalAnimation]) -> Option<CameraPath> {
    let opts = p.get("options")?;
    let on_shared = opts.get("scope").and_then(Value::as_str) == Some("global");
    let id = opts.get("globalanimation").and_then(Value::as_u64);
    let shared = if on_shared { globals.iter().position(|g| Some(g.id) == id) } else { None };
    let global = shared.map(|i| &globals[i]);
    let (fps, length) = match global {
        Some(g) => (g.fps, g.length),
        // never plays, so any timeline will do for what scripts read
        None if on_shared => frames_of(opts).unwrap_or((30.0, 1.0)),
        None => frames_of(opts)?,
    };
    let mode = opts.get("mode").and_then(Value::as_str);
    let (playback, time_of_day) = global.map_or((Playback::parse(mode), mode == Some("timeofday")), |g| (g.playback, g.time_of_day));
    let wrap_loop = global.map_or(b(opts.get("wraploop"), false), |g| g.wrap_loop);
    let curve_opts = json!({"fps": fps, "length": length, "wraploop": wrap_loop, "mode": match playback {
        Playback::Once => "single",
        Playback::Loop => "loop",
        Playback::Mirror => "mirror",
    }});
    let has_keys = |c: Option<&Value>| c.and_then(Value::as_array).is_some_and(|k| k.iter().any(Value::is_object));
    let curves = |axes: [Option<&Value>; 3]| {
        let [c0, c1, c2] = axes.map(|a| a.filter(|a| a.is_array()).cloned().unwrap_or_else(|| json!([])));
        Timeline::parse(&json!({"animation": {"options": curve_opts, "c0": c0, "c1": c1, "c2": c2}}))
    };
    let axes = |k: &str| ["c0", "c1", "c2"].map(|c| p.get(k).and_then(|t| t.get(c)));
    let keyed = ["eye", "center", "up"].map(|k| axes(k).map(has_keys));
    let [eye, center, up] = ["eye", "center", "up"].map(|k| curves(axes(k)));
    let scalar = |k: &str| curves([p.get(k), None, None]);
    let (zoom, fov) = (scalar("zoom"), scalar("fov"));
    let at = |tl: &Option<Timeline>, frame: f32| {
        let [x, y, z, _] = tl.as_ref().map_or([0.0; 4], |tl| tl.value(frame, [0.0; 4], 3));
        [x, y, z]
    };
    let num = |tl: &Option<Timeline>, frame: f32| tl.as_ref().map(|tl| tl.value(frame, [0.0; 4], 1)[0]);
    let keyframe = |frame: f32| CameraKeyframe {
        timestamp: frame / fps,
        eye: at(&eye, frame),
        center: at(&center, frame),
        up: at(&up, frame),
        zoom: num(&zoom, frame).filter(|z| z.is_finite() && *z > 0.0),
        fov: num(&fov, frame).filter(|v| v.is_finite()).map(|v| v.clamp(1.0, 179.0)),
    };
    // WE reads the curves at whole frames and blends between two of them, as `CameraPath::sample_from` does
    let step = (length / (MAX_KEYFRAMES - 1) as f32).ceil() as usize;
    let frames = (0..length as usize).step_by(step).map(|i| i as f32).chain([length]);
    // whether a view can be built from a frame depends on the layer's pose, so only the numbers are checked here
    let transforms: Vec<CameraKeyframe> = frames.map(keyframe).filter(|k| k.eye.iter().chain(&k.center).chain(&k.up).all(|v| v.is_finite())).collect();
    if transforms.is_empty() {
        return None;
    }
    let id = match p.get("id").map(val) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => index.to_string(),
    };
    let rate = global.map_or(f(opts.get("rate"), 1.0), |g| g.rate);
    Some(CameraPath {
        id,
        name: p.get("name").map(val).and_then(Value::as_str).unwrap_or_default().to_string(),
        visible: b(p.get("visible"), true),
        duration: length / fps,
        fps,
        frame_count: length,
        rate: if rate.is_finite() { rate.max(0.0) } else { 1.0 },
        clock_source: match (time_of_day, on_shared) {
            (true, _) => ClockSource::TimeOfDay,
            (false, true) => ClockSource::Global,
            (false, false) => ClockSource::Local,
        },
        shared: shared.filter(|_| !time_of_day),
        playable: !on_shared || shared.is_some(),
        playback,
        events: parse_events(p.get("events")),
        transforms,
        keyed,
    })
}

/// Opacity of the camera fade (`general.camerafade`) `t` seconds into a path: 1 to 0 over the first
/// `FADE_SECONDS` (0.5 s), back to 1 over the last. A path too short for both gives each half of its length.
/// The quad's color is `schemecolor * 0.7` (Wallpaper Engine's `assets/shaders/fade.frag`).
/// Verified against WE 2.8.42 (`distribution/wallpaper64.exe` `0x140172123..0x14017216a`).
pub fn fade_alpha(t: f32, duration: f32, enabled: bool) -> f32 {
    let ramp = FADE_SECONDS.min(duration / 2.0);
    if !enabled || !t.is_finite() || !duration.is_finite() || ramp <= 0.0 {
        return 0.0;
    }
    (1.0 - t.min(duration - t) / ramp).clamp(0.0, 1.0)
}

/// Plays a camera's paths one after another.
#[derive(Clone, Debug)]
pub struct CameraPlayer {
    /// Never empty.
    paths: Vec<CameraPath>,
    config: CameraQueueConfig,
    rng: u64,
    current: usize,
    /// Paths this pass over the list has yet to play, in list order.
    pending: Vec<usize>,
    /// Seconds into the current path. f64, or frame times stop adding up hours into a long path.
    time: f64,
    finished: bool,
}

impl CameraPlayer {
    /// None without paths. The same seed gives the same random order.
    pub fn new(mut paths: Vec<CameraPath>, config: CameraQueueConfig, seed: u64) -> Option<CameraPlayer> {
        paths.truncate(MAX_PATHS);
        if paths.is_empty() {
            return None;
        }
        // spread small seeds over all bits; xorshift needs a nonzero state
        let rng = seed.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut player = CameraPlayer { paths, config, rng, current: 0, pending: vec![], time: 0.0, finished: false };
        player.restart();
        Some(player)
    }

    /// Moves playback on by `dt` seconds. `selected` says whether the scene is drawn through this camera.
    #[cfg(test)]
    pub fn advance(&mut self, dt: f32, selected: bool) {
        self.advance_with(dt, selected, None, &[]);
    }

    /// Moves playback on by `dt` seconds, honoring each path's `rate` and clock. `time_of_day` is 0 to 1 over the day,
    /// and `clocks` are the scene's shared clocks, already moved on to this frame.
    fn advance_with(&mut self, dt: f32, selected: bool, time_of_day: Option<f32>, clocks: &[SharedClock]) {
        if self.finished || !dt.is_finite() || dt <= 0.0 {
            return;
        }
        // clocks outside the camera run on, also while `background_play` holds the camera's own paths
        if self.follow(time_of_day, clocks) {
            if self.paths[self.current].shared.is_some_and(|i| clocks.get(i).is_some_and(|c| c.finished)) {
                self.next_path(clocks);
                self.follow(time_of_day, clocks);
            }
            return;
        }
        if !selected && !self.config.background_play {
            return;
        }
        // repeating paths that take no time would switch every frame
        if self.config.repeat_sequence && self.paths.iter().all(|p| p.duration == 0.0) {
            return;
        }
        let rate = self.paths[self.current].rate.max(0.0);
        if !rate.is_finite() || rate == 0.0 {
            return;
        }
        self.time += (dt * rate) as f64;
        match self.paths[self.current].playback {
            Playback::Once => {}
            Playback::Loop => return self.time %= self.duration(),
            Playback::Mirror => return self.time %= 2.0 * self.duration(),
        }
        // one pass at most, so a long pause does not replay hours of short paths
        for _ in 0..self.paths.len() {
            let left = self.time - self.duration();
            if left < 0.0 {
                return;
            }
            self.next_path(clocks);
            if self.finished || self.follow(time_of_day, clocks) {
                return;
            }
            self.time = left;
        }
        self.time = if self.duration() > 0.0 { self.time % self.duration() } else { 0.0 };
    }

    /// Takes the time of a path that runs on the time of day or a shared clock. False for a path with its own clock.
    fn follow(&mut self, time_of_day: Option<f32>, clocks: &[SharedClock]) -> bool {
        let path = &self.paths[self.current];
        if path.clock_source == ClockSource::TimeOfDay {
            if let Some(tod) = time_of_day.filter(|v| v.is_finite()) {
                self.time = tod.clamp(0.0, 1.0) as f64 * self.duration();
            }
            return true;
        }
        let Some(clock) = path.shared.and_then(|i| clocks.get(i)) else { return false };
        self.time = clock.time;
        true
    }

    /// False once the sequence is over and `disable_after_completion` turned the camera off.
    pub fn active(&self) -> bool {
        !(self.finished && self.config.disable_after_completion && !self.config.repeat_sequence)
    }

    /// The path being played, or held after the sequence is over.
    #[cfg(test)]
    pub fn current_path_index(&self) -> usize {
        self.current
    }

    /// Leaves the current path. A lone repeating path goes on uninterrupted, as `ICamera.skipPath` documents.
    #[cfg(test)]
    pub fn skip(&mut self) {
        if !self.finished && !(self.paths.len() == 1 && self.config.repeat_sequence) {
            self.next_path(&[]);
        }
    }

    /// Plays the sequence from its start again. A random one gets a new order.
    pub fn restart(&mut self) {
        self.finished = false;
        self.time = 0.0;
        self.pending = (0..self.paths.len()).collect();
        let at = self.pick(self.pending.len());
        self.current = self.pending.remove(at);
    }

    /// The camera now, on paths of keyframes, which set every axis. `fade` is `general.camerafade`.
    pub fn sample(&self, fade: bool) -> CameraSample {
        self.sample_from(fade, &Camera::DEFAULT_3D)
    }

    /// The camera now, with the axes the path leaves alone from `pose`.
    fn sample_from(&self, fade: bool, pose: &Camera) -> CameraSample {
        let path = &self.paths[self.current];
        let t = match path.playback {
            Playback::Mirror => path.duration - (path.duration - self.time as f32).abs(),
            _ => self.time as f32,
        };
        // the end of the last path stays in view, so that path does not fade out
        let held = !self.config.repeat_sequence && !self.config.disable_after_completion && self.pending.is_empty();
        let fade_t = if held { t.min(path.duration / 2.0) } else { t };
        CameraSample { fade_alpha: fade_alpha(fade_t, path.duration, fade), ..path.sample_from(t, pose) }
    }

    fn duration(&self) -> f64 {
        self.paths[self.current].duration as f64
    }

    /// Starts the next path, or finishes the sequence and holds the end of the current one.
    /// Both modes play every path once per pass. Whether WE's random mode can repeat a path sooner is not checked.
    /// Paths on a shared clock that reached its end are not played again (WE 2.9.74 `0x140251aff`).
    fn next_path(&mut self, clocks: &[SharedClock]) {
        let paths = &self.paths;
        let over = |i: usize| paths[i].shared.is_some_and(|c| clocks.get(c).is_some_and(|c| c.finished));
        self.pending.retain(|&i| !over(i));
        let new_pass = self.pending.is_empty();
        if new_pass && self.config.repeat_sequence {
            self.pending = (0..paths.len()).filter(|&i| !over(i)).collect();
        }
        if self.pending.is_empty() {
            self.finished = true;
            if self.paths[self.current].shared.is_none() {
                self.time = self.duration();
            }
            return;
        }
        let at = if new_pass {
            match (self.config.mode, self.pending.iter().position(|&i| i == self.current)) {
                // step over the path that just ended
                (QueueMode::Random, Some(ended)) if self.pending.len() > 1 => {
                    let at = self.pick(self.pending.len() - 1);
                    at + (at >= ended) as usize
                }
                (QueueMode::Random, None) => self.pick(self.pending.len()),
                _ => 0,
            }
        } else {
            self.pick(self.pending.len())
        };
        self.current = self.pending.remove(at);
        self.time = 0.0;
    }

    /// An index below `n`: the first, or any in random mode.
    fn pick(&mut self, n: usize) -> usize {
        match self.config.mode {
            QueueMode::Sequential => 0,
            QueueMode::Random => (rng_f32(&mut self.rng) * n as f32) as usize,
        }
    }
}

/// The fov of a camera layer's path without a `fov` track.
pub const PATH_FOV: f32 = 50.0;

/// Camera pose and fade overlay sampled for one frame. In a 2D scene `camera.eye` pans the view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraFrame {
    pub camera: Option<Camera>,
    pub fov: Option<f32>,
    pub zoom: Option<f32>,
    pub fade_alpha: f32,
}

#[derive(Clone, Debug)]
struct RigCamera {
    id: i64,
    parent: Option<i64>,
    visible: bool,
    disabled_by_completion: bool,
    has_vis_track: bool,
    fov: f32,
    zoom: f32,
    /// Where the layer sits in its parent.
    xform: Xform,
    /// The world matrix of the parent; None without one.
    parent_world: Option<Mat4>,
    player: Option<CameraPlayer>,
}

impl RigCamera {
    fn in_world(&self, c: Camera) -> Option<Camera> {
        self.parent_world.as_ref().map_or(Some(c), |p| c.in_parent(p))
    }

    /// The view along the layer itself.
    fn pose(&self) -> Option<Camera> {
        self.in_world(Camera::of_layer(&self.xform)?)
    }
}

/// What the renderer knows of each layer: parent, own visibility and place in the parent.
pub type LayerState = std::collections::HashMap<i64, (Option<i64>, bool, Xform)>;

/// Advances and selects camera layers and legacy top-level `camera.paths` for rendering.
/// Matches WE 2.8.42 selection order (`0x140170f43..0x140170fc6`): the last visible camera layer in
/// scene order wins; when none is visible, legacy `camera.paths` plays sequentially and repeats.
#[derive(Clone, Debug)]
pub struct CameraRig {
    ortho: bool,
    static_camera: Option<Camera>,
    scene_fov: f32,
    scene_zoom: f32,
    camera_fade: bool,
    legacy: Option<CameraPlayer>,
    cameras: Vec<RigCamera>,
    clocks: Vec<SharedClock>,
}

impl CameraRig {
    pub fn new(sc: &Scene) -> Option<Self> {
        let state: LayerState = sc.all_layers.iter().map(|m| (m.id, (m.parent, m.visible, m.xform))).collect();
        let vis_tracks: std::collections::HashSet<i64> = sc
            .timelines
            .iter()
            .filter_map(|t| match t.target {
                crate::scene::ScriptTarget::Visible(id) => Some(id),
                _ => None,
            })
            .collect();
        let has_vis_track = |cam: &CameraLayer| {
            let mut cur = Some(cam.id);
            for _ in 0..MAX_PARENTS {
                let Some(id) = cur else { break };
                if vis_tracks.contains(&id) {
                    return true;
                }
                cur = state.get(&id).and_then(|m| m.0);
            }
            false
        };
        let mut rig = Self::from_parts(sc.ortho, sc.camera.filter(|_| !sc.ortho), sc.fov, sc.zoom, sc.camera_fade, sc.camera_paths.clone(), &sc.cameras)?;
        for (rc, c) in rig.cameras.iter_mut().zip(&sc.cameras) {
            rc.has_vis_track = has_vis_track(c);
        }
        rig.clocks = sc.global_animations.iter().map(SharedClock::new).collect();
        rig.sync_layers(&state);
        Some(rig)
    }

    pub fn from_parts(
        ortho: bool,
        static_camera: Option<Camera>,
        scene_fov: f32,
        scene_zoom: f32,
        camera_fade: bool,
        camera_paths: Vec<CameraPath>,
        cameras: &[CameraLayer],
    ) -> Option<Self> {
        let legacy = CameraPlayer::new(camera_paths, CameraQueueConfig::default(), 0);
        let rig_cams: Vec<RigCamera> = cameras
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let visible_paths: Vec<CameraPath> = c.paths.iter().filter(|p| p.visible() && p.playable()).cloned().collect();
                let seed = (c.id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(i as u64);
                RigCamera {
                    id: c.id,
                    parent: c.parent,
                    visible: c.visible,
                    disabled_by_completion: false,
                    has_vis_track: false,
                    fov: c.fov,
                    zoom: c.zoom,
                    xform: c.xform,
                    parent_world: None,
                    player: CameraPlayer::new(visible_paths, c.config, seed),
                }
            })
            .collect();
        if legacy.is_none() && rig_cams.is_empty() {
            return None;
        }
        Some(CameraRig { ortho, static_camera, scene_fov, scene_zoom, camera_fade, legacy, cameras: rig_cams, clocks: vec![] })
    }

    pub fn has_animated_paths(&self) -> bool {
        self.legacy.is_some() || self.cameras.iter().any(|c| c.player.is_some() && (c.visible || c.has_vis_track))
    }

    /// Takes over where the layers are and which are shown this frame, so that a timeline on a camera layer or on a layer
    /// above it moves the view at once.
    pub fn sync_layers(&mut self, state: &LayerState) {
        for cam in &mut self.cameras {
            let Some(&(parent, mut visible, xform)) = state.get(&cam.id) else { continue };
            (cam.parent, cam.xform, cam.parent_world) = (parent, xform, None);
            let mut cur = parent;
            for _ in 0..MAX_PARENTS {
                let Some(&(next, shown, x)) = cur.and_then(|p| state.get(&p)) else { break };
                visible &= shown;
                cam.parent_world = Some(x.matrix() * cam.parent_world.unwrap_or(Mat4::IDENTITY));
                cur = next;
            }
            cam.visible = visible && !cam.disabled_by_completion;
        }
    }

    /// New `fov` and `zoom` values of a camera layer, from its timelines.
    pub fn set_lens(&mut self, id: i64, fov: Option<f32>, zoom: Option<f32>) {
        for cam in self.cameras.iter_mut().filter(|c| c.id == id) {
            if let Some(v) = fov.filter(|v| v.is_finite()) {
                cam.fov = v.clamp(1.0, 179.0);
            }
            if let Some(v) = zoom.filter(|v| v.is_finite() && *v > 0.0) {
                cam.zoom = v;
            }
        }
    }

    fn active_index(&self) -> Option<usize> {
        self.cameras.iter().rposition(|c| c.visible)
    }

    pub fn sample_current(&self) -> CameraFrame {
        if let Some(idx) = self.active_index() {
            let cam = &self.cameras[idx];
            if let (Some(p), Some(pose)) = (&cam.player, Camera::of_layer(&cam.xform)) {
                // WE fades only between the scene's own paths, never a camera layer's (2.9.23 `0x140171376`)
                let s = p.sample_from(false, &pose);
                return CameraFrame {
                    // a path moves the layer in its parent, so the parent carries the path along
                    camera: Camera::new(s.eye, s.center, s.up).and_then(|c| cam.in_world(c)).or_else(|| cam.pose()).or(self.static_camera),
                    // the path's fov and zoom replace the layer's, also when it has no track for them (`0x1401703f4`)
                    fov: (!self.ortho).then_some(s.fov.unwrap_or(PATH_FOV)),
                    zoom: self.ortho.then_some(self.scene_zoom * s.zoom),
                    fade_alpha: 0.0,
                };
            }
            return CameraFrame {
                camera: cam.pose().or(self.static_camera),
                fov: (!self.ortho).then_some(cam.fov),
                zoom: self.ortho.then_some(self.scene_zoom * cam.zoom),
                fade_alpha: 0.0,
            };
        }
        self.sample_legacy().unwrap_or(CameraFrame {
            camera: if self.ortho { None } else { self.static_camera },
            fov: (!self.ortho).then_some(self.scene_fov),
            zoom: self.ortho.then_some(self.scene_zoom),
            fade_alpha: 0.0,
        })
    }

    pub fn sample_legacy(&self) -> Option<CameraFrame> {
        let p = self.legacy.as_ref()?;
        let s = p.sample(self.camera_fade);
        Some(CameraFrame {
            camera: Camera::new(s.eye, s.center, s.up).or(self.static_camera),
            // Leave fov as None when the path does not override it so the renderer keeps live `thisScene.fov`.
            fov: if self.ortho { None } else { s.fov },
            zoom: self.ortho.then_some(self.scene_zoom * s.zoom),
            fade_alpha: s.fade_alpha,
        })
    }

    #[cfg(test)]
    pub fn step_legacy(&mut self, dt: f32) -> Option<CameraFrame> {
        self.step_legacy_with_tod(dt, None)
    }

    pub fn step_legacy_with_tod(&mut self, dt: f32, time_of_day: Option<f32>) -> Option<CameraFrame> {
        let p = self.legacy.as_mut()?;
        p.advance_with(dt, true, time_of_day, &[]);
        self.sample_legacy()
    }

    #[cfg(test)]
    pub fn step(&mut self, dt: f32) -> CameraFrame {
        self.step_with_tod(dt, None)
    }

    pub fn step_with_tod(&mut self, dt: f32, time_of_day: Option<f32>) -> CameraFrame {
        // shared clocks run also while no camera on them is shown (WE 2.9.74 `0x140170a42`)
        for clock in &mut self.clocks {
            clock.advance(dt);
        }
        let pre_active = self.active_index();
        if pre_active.is_some() {
            for (i, cam) in self.cameras.iter_mut().enumerate() {
                if !cam.visible {
                    continue;
                }
                if let Some(ref mut p) = cam.player {
                    p.advance_with(dt, pre_active == Some(i), time_of_day, &self.clocks);
                    if !p.active() {
                        cam.visible = false;
                        cam.disabled_by_completion = true;
                    }
                }
            }
            return self.sample_current();
        }
        if let Some(frame) = self.step_legacy_with_tod(dt, time_of_day) {
            return frame;
        }
        self.sample_current()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn key(timestamp: f32, x: f32) -> CameraKeyframe {
        CameraKeyframe { timestamp, eye: [x, 0.0, 5.0], center: [x, 0.0, 0.0], up: [0.0, 1.0, 0.0], zoom: None, fov: None }
    }

    /// A path whose camera stays at `x`, so a sample tells which path it came from.
    fn still(x: f32, duration: f32) -> CameraPath {
        CameraPath::new(String::new(), duration, vec![key(0.0, x)]).unwrap()
    }

    fn player(durations: &[f32], config: CameraQueueConfig, seed: u64) -> CameraPlayer {
        let paths = durations.iter().enumerate().map(|(i, d)| still(i as f32, *d)).collect();
        CameraPlayer::new(paths, config, seed).unwrap()
    }

    /// The paths `n` steps of 1 s go through, the first one included.
    fn order(p: &mut CameraPlayer, n: usize) -> Vec<usize> {
        (0..n)
            .map(|_| {
                let i = p.current_path_index();
                p.advance(1.0, true);
                i
            })
            .collect()
    }

    const ONCE: CameraQueueConfig = CameraQueueConfig { mode: QueueMode::Sequential, repeat_sequence: false, disable_after_completion: false, background_play: true };
    const RANDOM: CameraQueueConfig = CameraQueueConfig { mode: QueueMode::Random, repeat_sequence: true, ..ONCE };

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    fn finite(s: &CameraSample) -> bool {
        s.eye.iter().chain(&s.center).chain(&s.up).chain([&s.zoom, &s.fade_alpha]).all(|v| v.is_finite())
    }

    /// The camera file of an installed default project. None when Wallpaper Engine is not installed there.
    fn installed(project: &str) -> Option<Vec<CameraPath>> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        let file = [".var/app/com.valvesoftware.Steam/.local/share/Steam", ".local/share/Steam", ".steam/steam"]
            .iter()
            .map(|r| home.join(r).join("steamapps/common/wallpaper_engine/projects/defaultprojects").join(project).join("scripts/camera_00.json"))
            .find(|f| f.exists())?;
        Some(parse_path_file(&serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()))
    }

    #[test]
    fn installed_path_files() {
        let expected: [(&str, &[f32]); 6] = [
            ("arsenal", &[30.0, 40.0, 50.0, 45.0, 60.0]),
            ("neon_sunset", &[5.0]),
            ("dna_fragment", &[5.0]),
            ("ricepod", &[43.0, 35.0, 37.0, 43.0]),
            ("fantasticcar", &[26.0, 29.0, 26.0, 33.0, 29.0, 33.0]),
            ("demon_core", &[300.0, 450.0, 400.0, 350.0]),
        ];
        for (project, durations) in expected {
            let Some(paths) = installed(project) else {
                eprintln!("skipped {project}: Wallpaper Engine is not installed");
                continue;
            };
            assert_eq!(paths.iter().map(|p| p.duration).collect::<Vec<_>>(), durations, "{project}");
            for p in &paths {
                assert_eq!(p.transforms.len(), if project == "neon_sunset" { 1 } else { 2 }, "{project}");
                for i in 0..=100 {
                    let s = p.sample(p.duration * i as f32 / 100.0);
                    assert!(Camera::new(s.eye, s.center, s.up).is_some(), "{project} {i}: {s:?}");
                    assert_eq!(s.zoom, 1.0, "{project}");
                }
            }
        }
    }

    #[test]
    fn demon_core_holds_past_its_last_keyframe() {
        let path = |k: Value| parse_path_file(&json!({"paths": [{"duration": 300, "name": "", "transforms": k}]})).remove(0);
        // the first path of demon_core
        let p = path(json!([
            {"center": "2.802 1.628 4.437", "eye": "3.297 1.928 5.252", "timestamp": 0, "up": "0.432 0.875 -0.217"},
            {"center": "2.373 1.368 3.731", "eye": "2.868 1.668 4.546", "timestamp": 40, "up": "0.975 0.000 -0.224"}
        ]));
        assert!(near(p.sample(20.0).eye[0], (3.297 + 2.868) / 2.0));
        assert_ne!(p.sample(39.0), p.sample(40.0));
        for t in [40.0, 41.0, 299.0, 300.0] {
            assert_eq!(p.sample(t).eye, [2.868, 1.668, 4.546], "{t}");
            assert_eq!(p.sample(t), p.sample(40.0), "{t}");
        }
    }

    #[test]
    fn parses_names_zoom_and_wrapped_values() {
        let paths = parse_path_file(&json!({"paths": [
            {"duration": "2.5", "name": "intro", "transforms": [
                {"center": {"value": "0 0 0"}, "eye": "0 0 5", "up": "0 2 0", "timestamp": 1, "zoom": 3},
                {"center": "0 0 0", "eye": "0 0 4", "up": "0 1 0", "timestamp": 0, "zoom": 2.0}
            ]},
            {"duration": 1, "transforms": [{"center": "0 0 0", "eye": "0 0 5", "up": "0 1 0", "timestamp": 0}]}
        ]}));
        assert_eq!(paths.len(), 2);
        assert_eq!((paths[0].name.as_str(), paths[0].duration, paths[1].name.as_str()), ("intro", 2.5, ""));
        let k = &paths[0].transforms;
        assert_eq!((k[0].timestamp, k[1].timestamp, k[1].up), (0.0, 1.0, [0.0, 1.0, 0.0]), "sorted, up normalized");
        assert_eq!((k[0].zoom, k[1].zoom, paths[1].transforms[0].zoom), (Some(2.0), Some(3.0), None));
        assert!(near(paths[0].sample(0.5).zoom, 2.5));
        assert_eq!(paths[1].sample(0.5).zoom, 1.0);
    }

    #[test]
    fn broken_files() {
        for j in [json!(null), json!([]), json!({}), json!({"paths": 3}), json!({"paths": [null, 1, {}, {"duration": 5}, {"duration": 5, "transforms": []}, {"duration": 5, "transforms": [null, {}]}]})] {
            assert_eq!(parse_path_file(&j), vec![], "{j}");
        }
        let one = |k: &str, v: Value| {
            let mut t = json!({"center": "0 0 0", "eye": "0 0 5", "up": "0 1 0", "timestamp": 0});
            t[k] = v;
            parse_path_file(&json!({"paths": [{"duration": 5, "transforms": [t]}]}))
        };
        for (k, v) in [("eye", json!("0 0 nan")), ("eye", json!("0 0")), ("eye", json!("0 0 0")), ("center", json!("inf 0 0")), ("center", json!(null)), ("timestamp", json!("nan")), ("timestamp", json!(1e300))] {
            assert_eq!(one(k, v.clone()), vec![], "{k} {v}");
        }
        for v in [json!("0 0 0"), json!("nan 1 0"), json!("inf 1 0"), json!(null)] {
            assert_eq!(one("up", v.clone())[0].transforms[0].up, [0.0, 1.0, 0.0], "{v}");
        }
        for v in [json!(0), json!(-1), json!("nan"), json!(1e300)] {
            assert_eq!(one("zoom", v.clone())[0].transforms[0].zoom, None, "{v}");
        }
        for (d, want) in [(json!(-5), 0.0), (json!(0), 0.0), (json!("nan"), 0.0), (json!(null), 0.0), (json!(1e9), MAX_DURATION)] {
            let j = json!({"paths": [{"duration": d, "transforms": [{"center": "0 0 0", "eye": "0 0 5", "up": "0 1 0", "timestamp": 0}]}]});
            assert_eq!(parse_path_file(&j)[0].duration, want, "{d}");
        }
    }

    #[test]
    fn caps_counts() {
        let k = json!({"center": "0 0 0", "eye": "0 0 5", "up": "0 1 0", "timestamp": 0});
        let many = json!({"paths": vec![json!({"duration": 1, "transforms": [k.clone()]}); MAX_PATHS + 1]});
        assert_eq!(parse_path_file(&many).len(), MAX_PATHS);
        let long = json!({"paths": [{"duration": 1, "transforms": vec![k; MAX_KEYFRAMES + 1]}]});
        assert_eq!(parse_path_file(&long)[0].transforms.len(), MAX_KEYFRAMES);
        assert_eq!(CameraPlayer::new(vec![still(0.0, 1.0); MAX_PATHS + 1], CameraQueueConfig::default(), 0).unwrap().paths.len(), MAX_PATHS, "several files together");
        assert!(CameraPlayer::new(vec![], CameraQueueConfig::default(), 0).is_none());
    }

    #[test]
    fn interpolates_between_keyframes() {
        let p = CameraPath::new(String::new(), 10.0, vec![key(8.0, 6.0), key(2.0, 0.0), key(4.0, 4.0)]).unwrap();
        for (t, x) in [(-1.0, 0.0), (0.0, 0.0), (2.0, 0.0), (3.0, 2.0), (4.0, 4.0), (6.0, 5.0), (8.0, 6.0), (10.0, 6.0)] {
            let s = p.sample(t);
            assert!(near(s.eye[0], x) && near(s.center[0], x), "{t}: {s:?}");
        }
        for t in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(finite(&p.sample(t)), "{t}");
        }
        let up = |up| CameraKeyframe { up, ..key(0.0, 0.0) };
        let turn = |a, b| CameraPath::new(String::new(), 1.0, vec![up(a), CameraKeyframe { timestamp: 1.0, ..up(b) }]).unwrap().sample(0.5).up;
        assert!(turn([0.0, 1.0, 0.0], [1.0, 0.0, 0.0]).iter().zip([0.5f32.sqrt(), 0.5f32.sqrt(), 0.0]).all(|(a, b)| near(*a, b)));
        assert_eq!(turn([0.0, 1.0, 0.0], [0.0, -1.0, 0.0]), [0.0, 1.0, 0.0], "opposite ups cancel out");
        let far = |timestamp, x| CameraKeyframe { timestamp, eye: [x, 0.0, 5.0], center: [x, 1.0e18, 0.0], up: [0.0, 0.0, 1.0], zoom: None, fov: None };
        assert!(finite(&CameraPath::new(String::new(), 1.0, vec![far(0.0, -3.0e38), far(1.0, 3.0e38)]).unwrap().sample(0.5)));
    }

    #[test]
    fn shared_timestamps_cut() {
        let p = CameraPath::new(String::new(), 4.0, vec![key(0.0, 0.0), key(2.0, 2.0), key(2.0, 5.0), key(2.0, 10.0), key(4.0, 12.0)]).unwrap();
        assert!(near(p.sample(1.0).eye[0], 1.0));
        assert!(near(p.sample(1.999).eye[0], 1.999));
        assert_eq!(p.sample(2.0).eye[0], 10.0);
        assert!(near(p.sample(3.0).eye[0], 11.0));
    }

    #[test]
    fn sequential_repeats_in_order() {
        let mut p = player(&[1.0, 2.0, 1.0], CameraQueueConfig::default(), 0);
        assert_eq!(order(&mut p, 9), [0, 1, 1, 2, 0, 1, 1, 2, 0]);
        let mut p = player(&[1.0, 2.0], CameraQueueConfig::default(), 0);
        p.advance(1.5, true);
        assert_eq!((p.current_path_index(), p.time), (1, 0.5), "the rest of the step goes to the next path");
        p.restart();
        assert_eq!((p.current_path_index(), p.time), (0, 0.0));
    }

    #[test]
    fn random_plays_each_path_once_a_pass() {
        let picks = |seed| order(&mut player(&[1.0; 5], RANDOM, seed), 50);
        assert_eq!(picks(7), picks(7), "same seed, same order");
        assert!((0..20).any(|s| picks(s) != picks(7)));
        assert!((1..5).all(|first| (0..50).any(|s| picks(s)[0] == first)), "small seeds reach every path");
        for seed in 0..50 {
            let o = picks(seed);
            for pass in o.chunks(5) {
                let mut pass = pass.to_vec();
                pass.sort();
                assert_eq!(pass, [0, 1, 2, 3, 4], "seed {seed}");
            }
            assert!(o.windows(2).all(|w| w[0] != w[1]), "seed {seed}: {o:?}");
        }
        let mut lone = player(&[1.0], RANDOM, 3);
        assert_eq!(order(&mut lone, 3), [0, 0, 0]);
    }

    #[test]
    fn sequence_that_does_not_repeat() {
        for mode in [QueueMode::Sequential, QueueMode::Random] {
            let mut p = player(&[1.0, 1.0, 1.0], CameraQueueConfig { mode, ..ONCE }, 5);
            let mut seen = order(&mut p, 3);
            let last = seen[2];
            seen.sort();
            assert_eq!(seen, [0, 1, 2], "{mode:?}");
            for _ in 0..3 {
                assert!(p.finished && p.active());
                assert_eq!((p.current_path_index(), p.time), (last, 1.0), "{mode:?} holds the end");
                assert_eq!(p.sample(true).eye[0], last as f32);
                p.advance(10.0, true);
                p.skip();
            }
            p.restart();
            assert!(!p.finished);
            assert_eq!(p.time, 0.0);
        }
        let mut p = player(&[1.0, 1.0], ONCE, 0);
        p.advance(1000.0, true);
        assert!(p.finished && p.current_path_index() == 1, "one long step reaches the end");
    }

    #[test]
    fn disables_after_completion() {
        let mut p = player(&[1.0, 1.0], CameraQueueConfig { disable_after_completion: true, ..ONCE }, 0);
        p.advance(1.5, true);
        assert!(p.active());
        p.advance(0.5, true);
        assert!(!p.active());
        p.restart();
        assert!(p.active());
        let mut p = player(&[1.0], CameraQueueConfig { disable_after_completion: true, ..Default::default() }, 0);
        p.advance(10.0, true);
        assert!(p.active(), "a repeating sequence never completes");
    }

    #[test]
    fn skips() {
        let mut p = player(&[5.0, 5.0], CameraQueueConfig::default(), 0);
        p.advance(2.0, true);
        p.skip();
        assert_eq!((p.current_path_index(), p.time), (1, 0.0));
        p.skip();
        assert_eq!(p.current_path_index(), 0);
        let mut p = player(&[5.0], CameraQueueConfig::default(), 0);
        p.advance(2.0, true);
        p.skip();
        assert_eq!(p.time, 2.0, "a lone repeating path goes on");
        let mut p = player(&[5.0], ONCE, 0);
        p.skip();
        assert!(p.finished && p.time == 5.0);
    }

    #[test]
    fn background_play() {
        let mut p = player(&[5.0], CameraQueueConfig { background_play: false, ..Default::default() }, 0);
        p.advance(1.0, false);
        assert_eq!(p.time, 0.0);
        p.advance(1.0, true);
        assert_eq!(p.time, 1.0);
        let mut p = player(&[5.0], CameraQueueConfig::default(), 0);
        p.advance(1.0, false);
        assert_eq!(p.time, 1.0);
    }

    #[test]
    fn odd_steps_and_durations() {
        let mut p = player(&[5.0, 5.0], CameraQueueConfig::default(), 0);
        p.advance(1.0, true);
        for dt in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            p.advance(dt, true);
            assert_eq!((p.current_path_index(), p.time), (0, 1.0), "{dt}");
        }
        p.advance(f32::MAX, true);
        assert!((0.0..5.0).contains(&p.time));
        for config in [CameraQueueConfig::default(), RANDOM] {
            let mut p = player(&[0.0, 0.0, 0.0], config, 1);
            let first = p.current_path_index();
            assert_eq!(order(&mut p, 5), [first; 5], "paths that take no time do not flicker");
            assert!(finite(&p.sample(true)));
        }
        let mut p = player(&[0.0, 0.0], ONCE, 0);
        p.advance(0.01, true);
        assert!(p.finished && p.current_path_index() == 1);
        let mut p = player(&[0.0, 2.0], CameraQueueConfig::default(), 0);
        assert_eq!(order(&mut p, 5), [0, 1, 1, 1, 1]);
        // f32 seconds would swallow this step
        let mut p = player(&[MAX_DURATION], CameraQueueConfig::default(), 0);
        p.advance(80000.0, true);
        (0..1000).for_each(|_| p.advance(0.001, true));
        assert!((p.time - 80001.0).abs() < 1e-3, "{}", p.time);
    }

    #[test]
    fn fades_at_both_ends() {
        for (t, d, want) in [
            (0.0, 10.0, 1.0), (0.25, 10.0, 0.5), (0.5, 10.0, 0.0), (5.0, 10.0, 0.0), (9.5, 10.0, 0.0), (9.75, 10.0, 0.5), (10.0, 10.0, 1.0),
            (-1.0, 10.0, 1.0), (11.0, 10.0, 1.0),
            (0.0, 1.0, 1.0), (0.5, 1.0, 0.0), (1.0, 1.0, 1.0),
            (0.0, 0.2, 1.0), (0.05, 0.2, 0.5), (0.1, 0.2, 0.0), (0.15, 0.2, 0.5), (0.2, 0.2, 1.0),
            (0.0, 0.0, 0.0), (1.0, 0.0, 0.0), (0.0, -1.0, 0.0),
            (f32::NAN, 10.0, 0.0), (1.0, f32::NAN, 0.0), (1.0, f32::INFINITY, 0.0),
        ] {
            assert!(near(fade_alpha(t, d, true), want), "{t} of {d}: {}", fade_alpha(t, d, true));
            assert_eq!(fade_alpha(t, d, false), 0.0);
        }
    }

    #[test]
    fn a_held_camera_stays_in_view() {
        let alpha = |config, t| {
            let mut p = player(&[4.0], config, 0);
            p.advance(t, true);
            p.sample(true).fade_alpha
        };
        assert_eq!((alpha(CameraQueueConfig::default(), 0.0), alpha(ONCE, 0.0)), (1.0, 1.0));
        assert!(near(alpha(CameraQueueConfig::default(), 3.75), 0.5));
        assert_eq!((alpha(ONCE, 3.75), alpha(ONCE, 4.0), alpha(ONCE, 100.0)), (0.0, 0.0, 0.0));
        assert!(near(alpha(CameraQueueConfig { disable_after_completion: true, ..ONCE }, 3.75), 0.5));
        let mut two = player(&[4.0, 4.0], ONCE, 0);
        two.advance(3.75, true);
        assert!(near(two.sample(true).fade_alpha, 0.5), "another path follows");
        assert_eq!(two.sample(false).fade_alpha, 0.0);
    }

    #[test]
    fn disabled_paths_are_skipped_by_parse_path_file_and_kept_hidden_by_camera_paths() {
        let doc = json!({"paths": [
            {"id": "p_hidden", "name": "Hidden", "disabled": true, "duration": 10, "transforms": [
                {"timestamp": 0, "eye": "0 0 5", "center": "0 0 0", "up": "0 1 0"}
            ]},
            {"id": "p_live", "name": "Live", "duration": 8, "options": {"fps": 60, "length": 480, "mode": "timeofday", "rate": 2.0}, "transforms": [
                {"timestamp": 0, "eye": "0 0 5", "center": "0 0 0", "up": "0 1 0", "fov": 65.0},
                {"timestamp": 8, "eye": "0 0 10", "center": "0 0 0", "up": "0 1 0", "fov": 45.0}
            ]}
        ]});
        let legacy = parse_path_file(&doc);
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].name(), "Live");
        assert!(near(legacy[0].sample(4.0).fov.unwrap(), 55.0));

        let authored = parse_camera_paths(&doc);
        assert_eq!(authored.len(), 2);
        assert_eq!((authored[0].id(), authored[0].visible()), ("p_hidden", false));
        assert_eq!((authored[1].id(), authored[1].visible(), authored[1].clock_source()), ("p_live", true, ClockSource::TimeOfDay));
        assert!(near(authored[1].fps(), 60.0) && near(authored[1].frame_count(), 480.0) && near(authored[1].rate(), 2.0));
    }

    #[test]
    fn fade_color_scales_schemecolor_by_0_7_and_sanitizes_bad_floats() {
        let c = fade_color([1.0, 0.5, 0.0]);
        assert!(near(c[0], 0.7) && near(c[1], 0.35) && near(c[2], 0.0));
        let bad = fade_color([f32::NAN, f32::INFINITY, -1.0]);
        assert!(near(bad[0], DEFAULT_FADE_TINT[0] * 0.7));
        assert!(near(bad[1], DEFAULT_FADE_TINT[1] * 0.7));
        assert!(near(bad[2], 0.0));
    }

    #[test]
    fn camera_rig_prefers_last_visible_camera_layer_and_falls_back_to_legacy_paths() {
        let legacy = vec![still(10.0, 4.0), still(20.0, 4.0)];
        let cam1 = crate::scene::CameraLayer {
            id: 1, parent: None, visible: true, fov: 60.0, zoom: 1.0,
            config: CameraQueueConfig::default(), paths: vec![still(1.0, 4.0)], xform: HOME,
        };
        let cam2 = crate::scene::CameraLayer {
            id: 2, parent: None, visible: true, fov: 40.0, zoom: 2.0,
            config: CameraQueueConfig::default(), paths: vec![still(2.0, 4.0)], xform: HOME,
        };
        let cam3 = crate::scene::CameraLayer {
            id: 3, parent: None, visible: false, fov: 30.0, zoom: 3.0,
            config: CameraQueueConfig::default(), paths: vec![still(3.0, 4.0)], xform: HOME,
        };
        let mut rig = CameraRig::from_parts(false, Some(Camera::DEFAULT_3D), 50.0, 1.0, true, legacy.clone(), &[cam1, cam2, cam3]).unwrap();
        assert!(rig.has_animated_paths());
        let f0 = rig.step(0.0);
        // last visible camera layer (cam2) wins
        assert_eq!(f0.camera.unwrap().eye[0], 2.0);
        assert_eq!(f0.fov, Some(50.0), "a path without a fov track uses 50, not the layer's fov");
        assert_eq!(f0.fade_alpha, 0.0, "only the scene's own paths fade");

        // when no camera layer is visible, legacy paths play sequentially and fade
        let hidden_only = crate::scene::CameraLayer {
            id: 1, parent: None, visible: false, fov: 60.0, zoom: 1.0,
            config: CameraQueueConfig::default(), paths: vec![still(1.0, 4.0)], xform: HOME,
        };
        let mut fallback = CameraRig::from_parts(false, Some(Camera::DEFAULT_3D), 50.0, 1.0, true, legacy, &[hidden_only]).unwrap();
        let a = fallback.step(0.0);
        assert_eq!(a.camera.unwrap().eye[0], 10.0);
        assert!(near(a.fade_alpha, 1.0));
        let mid = fallback.step(2.0);
        assert_eq!(mid.camera.unwrap().eye[0], 10.0);
        assert!(near(mid.fade_alpha, 0.0));
        let second = fallback.step(2.25);
        assert_eq!(second.camera.unwrap().eye[0], 20.0);
        assert!(near(second.fade_alpha, 0.5));
    }

    #[test]
    fn a_2d_path_pans_and_its_zoom_replaces_the_layers() {
        let cam_with_path = crate::scene::CameraLayer {
            id: 1,
            parent: None,
            visible: true,
            fov: 50.0,
            zoom: 2.0,
            config: CameraQueueConfig::default(),
            paths: vec![CameraPath::new("p".into(), 10.0, vec![CameraKeyframe {
                timestamp: 0.0,
                eye: [300.0, 0.0, 5.0],
                center: [300.0, 0.0, 0.0],
                up: [0.0, 1.0, 0.0],
                zoom: Some(1.25),
                fov: None,
            }]).unwrap()],
            xform: HOME,
        };
        let rig = CameraRig::from_parts(true, None, 50.0, 1.5, false, vec![], &[cam_with_path]).unwrap();
        let frame = rig.sample_current();
        assert!(near(frame.zoom.unwrap(), 1.5 * 1.25));
        assert_eq!(frame.camera.unwrap().eye[0], 300.0);

        let cam_no_path = crate::scene::CameraLayer {
            id: 2,
            parent: None,
            visible: true,
            fov: 50.0,
            zoom: 2.0,
            config: CameraQueueConfig::default(),
            paths: vec![],
            xform: HOME,
        };
        let rig2 = CameraRig::from_parts(true, None, 50.0, 1.5, false, vec![], &[cam_no_path]).unwrap();
        assert!(near(rig2.sample_current().zoom.unwrap(), 1.5 * 2.0));
    }

    const HOME: Xform = Xform { origin: [0.0; 3], scale: [1.0; 3], angle: 0.0, angles: [0.0; 3] };
    const POSE: Camera = Camera { eye: [7.0, 8.0, 9.0], center: [7.0, 8.0, 4.0], up: [0.0, 1.0, 0.0] };

    /// One layer path: 10 fps, 20 frames, `eye.x` from 0 to 10 in a straight line.
    fn curve_doc(mode: &str, extra: Value) -> Value {
        let mut p = json!({"id": 3, "name": "Shot", "options": {"fps": 10, "length": 20, "mode": mode}, "eye": {"c0": [{"frame": 0, "value": 0}, {"frame": 20, "value": 10}]}});
        p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        json!({"paths": [p]})
    }

    #[test]
    fn layer_paths_read_a_curve_per_axis_and_keep_the_layers_pose_elsewhere() {
        let extra = json!({"center": {"c2": [{"frame": 0, "value": -1}]}, "zoom": [{"frame": 0, "value": 1}, {"frame": 10, "value": 3, "step": true}]});
        let p = parse_layer_path_file(&curve_doc("single", extra), &[]).remove(0);
        assert_eq!((p.id(), p.name(), p.visible(), p.duration(), p.frame_count(), p.playback()), ("3", "Shot", true, 2.0, 20.0, Playback::Once));
        let at = |t: f32| p.sample_from(t, &POSE);
        assert_eq!((at(0.0).eye, at(2.0).eye), ([0.0, 8.0, 9.0], [10.0, 8.0, 9.0]), "y and z have no keys");
        assert!(near(at(1.0).eye[0], 5.0));
        assert_eq!(at(1.0).center, [7.0, 8.0, -1.0]);
        assert_eq!((at(0.5).zoom, at(0.9).zoom, at(1.0).zoom), (1.0, 1.0, 3.0), "a step key cuts on its own frame");
        assert_eq!(at(1.0).fov, None);
        assert_eq!(p.sample_from(0.0, &Camera { eye: [1.0, 2.0, 3.0], ..POSE }).eye, [0.0, 2.0, 3.0], "the pose is read as it is now");
    }

    #[test]
    fn layer_paths_loop_mirror_or_end_as_their_mode_says() {
        let rig = |mode: &str| {
            let layer = CameraLayer {
                id: 1, parent: None, visible: true, fov: 40.0, zoom: 1.0, config: ONCE, xform: Xform { origin: [7.0, 8.0, 9.0], ..HOME },
                paths: [parse_layer_path_file(&curve_doc(mode, json!({})), &[]), vec![still(99.0, 5.0)]].concat(),
            };
            CameraRig::from_parts(false, None, 50.0, 1.0, true, vec![], &[layer]).unwrap()
        };
        let x = |r: &mut CameraRig, dt: f32| r.step(dt).camera.unwrap().eye[0];
        let (mut looping, mut mirror, mut single) = (rig("loop"), rig("mirror"), rig("single"));
        for (dt, l, m, s) in [(0.5, 2.5, 2.5, 2.5), (2.0, 2.5, 7.5, 99.0), (1.0, 7.5, 2.5, 99.0), (1.0, 2.5, 2.5, 99.0)] {
            let got = [x(&mut looping, dt), x(&mut mirror, dt), x(&mut single, dt)];
            assert!(near(got[0], l) && near(got[1], m) && near(got[2], s), "{got:?} want {l} {m} {s}");
        }
    }

    #[test]
    fn broken_layer_paths_are_left_out() {
        for options in [json!(null), json!({"fps": 10}), json!({"fps": 0, "length": 20}), json!({"fps": 10, "length": -1}), json!({"fps": 1e-9, "length": 20})] {
            assert!(parse_layer_path_file(&curve_doc("loop", json!({"options": options.clone()})), &[]).is_empty(), "{options}");
        }
        for doc in [json!(null), json!([]), json!({"paths": 3}), json!({"paths": [1, null, "x"]})] {
            assert!(parse_layer_path_file(&doc, &[]).is_empty(), "{doc}");
        }
        let long = curve_doc("loop", json!({"options": {"fps": 60, "length": 360_000}}));
        let p = parse_layer_path_file(&long, &[]).remove(0);
        assert!(p.transforms().len() <= MAX_KEYFRAMES && near(p.duration(), 6000.0), "{}", p.transforms().len());
    }

    fn globals(list: Value) -> Vec<GlobalAnimation> {
        parse_global_animations(Some(&list))
    }

    #[test]
    fn global_animations_need_an_id_of_their_own_and_a_timeline() {
        let g = globals(json!([
            {"id": 4, "name": "x", "options": {"fps": 10, "length": 20, "mode": "mirror", "rate": -0.5, "startpaused": true}},
            {"id": 4, "options": {"fps": 99, "length": 99}},
            {"id": 0, "options": {"fps": 10, "length": 20}},
            {"id": -1, "options": {"fps": 10, "length": 20}},
            {"id": "5", "options": {"fps": 10, "length": 20}},
            {"options": {"fps": 10, "length": 20}},
            {"id": 6}, 7, null,
            {"id": 7, "options": {"fps": 0, "length": 20}},
            {"id": 8, "options": {"fps": 10, "length": 0}},
            {"id": 9, "options": {"fps": 1e-9, "length": 20}},
            {"id": 10, "options": {"fps": 10, "length": 20, "mode": "single", "rate": "nan"}},
            {"id": 11, "options": {"fps": 10, "length": 20, "mode": "timeofday"}}
        ]));
        let seen: Vec<_> = g.iter().map(|g| (g.id, g.fps, g.rate, g.playback, g.time_of_day, g.start_paused)).collect();
        assert_eq!(seen, [(4, 10.0, -0.5, Playback::Mirror, false, true), (10, 10.0, 1.0, Playback::Once, false, false), (11, 10.0, 1.0, Playback::Loop, true, false)]);
        assert!(parse_global_animations(None).is_empty() && globals(json!({"id": 1})).is_empty());
        let many: Vec<Value> = (1..=MAX_GLOBAL_ANIMATIONS + 5).map(|i| json!({"id": i, "options": {"fps": 10, "length": 20}})).collect();
        assert_eq!(globals(json!(many)).len(), MAX_GLOBAL_ANIMATIONS);
    }

    /// A curve path on global animation `id`, whose own timeline says something else.
    fn shared_path(id: u64, globals: &[GlobalAnimation]) -> CameraPath {
        parse_layer_path_file(&curve_doc("loop", json!({"options": {"scope": "global", "globalanimation": id, "fps": 99, "length": 7, "rate": 9}})), globals).remove(0)
    }

    #[test]
    fn a_shared_path_takes_its_whole_timeline_from_the_global_animation() {
        let g = globals(json!([{"id": 3, "options": {"fps": 10, "length": 20, "mode": "mirror", "rate": 2}}, {"id": 4, "options": {"fps": 10, "length": 20, "mode": "timeofday"}}]));
        let p = shared_path(3, &g);
        assert_eq!((p.fps(), p.frame_count(), p.rate(), p.playback(), p.clock_source(), p.shared(), p.playable()), (10.0, 20.0, 2.0, Playback::Mirror, ClockSource::Global, Some(0), true));
        assert!(near(p.sample(1.0).eye[0], 5.0));
        let p = shared_path(4, &g);
        assert_eq!((p.clock_source(), p.shared(), p.playable()), (ClockSource::TimeOfDay, None, true));
        let p = shared_path(5, &g);
        assert!(!p.playable() && p.visible(), "listed, but nothing to play");
        // only the exact scope shares a clock
        let own = curve_doc("loop", json!({"options": {"scope": "local", "globalanimation": 3, "fps": 10, "length": 10}}));
        assert_eq!(parse_layer_path_file(&own, &g)[0].clock_source(), ClockSource::Local);
    }

    fn rig_on(globals: &[GlobalAnimation], layers: &[(i64, bool, Vec<CameraPath>)], config: CameraQueueConfig) -> CameraRig {
        let layers: Vec<CameraLayer> = layers
            .iter()
            .map(|(id, visible, paths)| CameraLayer { id: *id, parent: None, visible: *visible, fov: 40.0, zoom: 1.0, config, paths: paths.clone(), xform: HOME })
            .collect();
        let mut rig = CameraRig::from_parts(false, None, 50.0, 1.0, false, vec![], &layers).unwrap();
        rig.clocks = globals.iter().map(SharedClock::new).collect();
        rig
    }

    fn x(rig: &CameraRig) -> f32 {
        rig.sample_current().camera.unwrap().eye[0]
    }

    fn show(rig: &mut CameraRig, shown: &[i64]) {
        for c in &mut rig.cameras {
            c.visible = shown.contains(&c.id);
        }
    }

    #[test]
    fn shared_clocks_run_without_a_camera_and_keep_cameras_together() {
        let g = globals(json!([{"id": 1, "options": {"fps": 10, "length": 20, "mode": "loop"}}]));
        // background_play holds only a camera's own paths
        let config = CameraQueueConfig { background_play: false, ..Default::default() };
        let mut rig = rig_on(&g, &[(1, false, vec![shared_path(1, &g)]), (2, false, vec![shared_path(1, &g)])], config);
        rig.step(0.5);
        show(&mut rig, &[1, 2]);
        rig.step(0.5);
        assert!(near(x(&rig), 5.0), "half the second before any camera was on counts: {}", x(&rig));
        show(&mut rig, &[1]);
        rig.step(0.0001);
        assert!((x(&rig) - 5.0).abs() < 0.01, "both cameras were at the same frame: {}", x(&rig));
        rig.step(1.5);
        assert!((x(&rig) - 2.5).abs() < 0.01, "loops: {}", x(&rig));
        for dt in [f32::NAN, f32::INFINITY, -1.0] {
            rig.step(dt);
            assert!((x(&rig) - 2.5).abs() < 0.01, "{dt}");
        }
    }

    #[test]
    fn shared_clocks_mirror_run_backwards_or_wait() {
        let g = globals(json!([
            {"id": 1, "options": {"fps": 10, "length": 20, "mode": "mirror"}},
            {"id": 2, "options": {"fps": 10, "length": 20, "mode": "loop", "rate": -0.5}},
            {"id": 3, "options": {"fps": 10, "length": 20, "startpaused": true}}
        ]));
        for (id, want) in [(1, [7.5, 2.5]), (2, [3.75, 1.25]), (3, [0.0, 0.0])] {
            let mut rig = rig_on(&g, &[(1, true, vec![shared_path(id, &g)])], CameraQueueConfig::default());
            for (dt, want) in [2.5, 1.0].into_iter().zip(want) {
                rig.step(dt);
                assert!(near(x(&rig), want), "{id}: {} want {want}", x(&rig));
            }
        }
    }

    #[test]
    fn a_shared_path_that_ended_is_over_for_good() {
        let g = globals(json!([{"id": 1, "options": {"fps": 10, "length": 20, "mode": "single"}}]));
        let paths = vec![shared_path(1, &g), still(77.0, 1.0)];
        let mut rig = rig_on(&g, &[(1, true, paths)], CameraQueueConfig::default());
        rig.step(1.0);
        assert!(near(x(&rig), 5.0));
        rig.step(1.0);
        assert_eq!(x(&rig), 77.0);
        for _ in 0..3 {
            rig.step(1.0);
            assert_eq!(x(&rig), 77.0, "the other path repeats alone");
        }
        // with nothing else to play the camera holds the end and stays on
        let config = CameraQueueConfig { disable_after_completion: true, ..Default::default() };
        let mut rig = rig_on(&g, &[(1, true, vec![shared_path(1, &g)])], config);
        for _ in 0..3 {
            rig.step(1.5);
        }
        assert!(near(x(&rig), 10.0) && rig.cameras[0].visible);
    }

    #[test]
    fn path_events_keep_their_keys_and_are_bounded() {
        let parse = |events: Value| parse_layer_path_file(&curve_doc("loop", json!({"events": events})), &[]).remove(0);
        let p = parse(json!([{"name": "b", "frame": 7, "extra": {"k": 1}}, {"name": "a", "frame": 2.5}, {"name": 3, "frame": 1}, {"frame": 1}, {"name": "c"}, {"name": "c", "frame": "4"}, null, 5]));
        assert_eq!(p.events().iter().map(|e| e.frame).collect::<Vec<_>>(), [7.0, 2.5], "in the order of the file");
        assert_eq!(p.events()[0].json, json!({"name": "b", "frame": 7, "extra": {"k": 1}}));
        assert!(parse(json!({"name": "a", "frame": 1})).events().is_empty() && parse(json!(null)).events().is_empty());
        assert_eq!(parse(json!(vec![json!({"name": "a", "frame": 1}); MAX_EVENTS + 9])).events().len(), MAX_EVENTS);
        assert!(parse(json!([{"name": "a".repeat(MAX_EVENT_JSON), "frame": 1}])).events().is_empty(), "too long to copy for every script");
        assert!(parse(json!([{"name": "a", "frame": 1e300}])).events().is_empty());
    }

    #[test]
    fn a_camera_layer_and_its_parents_move_the_view_at_once() {
        let sc_layer = |id, parent, xform| (id, (parent, true, xform));
        let at = |x: f32, y: f32, z: f32| Xform { origin: [x, y, z], ..HOME };
        let camera = |paths| CameraLayer { id: 3, parent: Some(2), visible: true, fov: 40.0, zoom: 1.0, config: CameraQueueConfig::default(), paths, xform: HOME };
        // 1 holds 2, which holds the camera
        let mut state: LayerState = [sc_layer(1, None, at(100.0, 0.0, 0.0)), sc_layer(2, Some(1), at(0.0, 10.0, 0.0)), sc_layer(3, Some(2), at(1.0, 2.0, 3.0))].into();
        let mut free = CameraRig::from_parts(false, None, 50.0, 1.0, false, vec![], &[camera(vec![])]).unwrap();
        let mut on_path = CameraRig::from_parts(false, None, 50.0, 1.0, false, vec![], &[camera(parse_layer_path_file(&curve_doc("loop", json!({})), &[]))]).unwrap();
        free.sync_layers(&state);
        on_path.sync_layers(&state);
        assert_eq!((free.sample_current().camera.unwrap().eye, free.sample_current().fov), ([101.0, 12.0, 3.0], Some(40.0)));
        on_path.step(1.0);
        let c = on_path.sample_current().camera.unwrap();
        assert!(near(c.eye[0], 105.0) && c.eye[1..] == [12.0, 3.0], "x from the path, y and z from the layer, all in the parent: {c:?}");
        // both layers above turn, and the camera itself moves
        let turn = std::f32::consts::FRAC_PI_2;
        state.insert(1, (None, true, Xform { angle: turn, angles: [0.0, 0.0, turn], ..at(100.0, 0.0, 0.0) }));
        state.insert(3, (Some(2), true, at(1.0, 5.0, 3.0)));
        free.sync_layers(&state);
        let c = free.sample_current().camera.unwrap();
        assert!(near(c.eye[0], 85.0) && near(c.eye[1], 1.0) && near(c.up[0], -1.0), "{c:?}");
        on_path.sync_layers(&state);
        let c = on_path.sample_current().camera.unwrap();
        assert!(near(c.eye[0], 85.0) && near(c.eye[1], 5.0), "{c:?}");
        // a hidden parent hides it, and a loop of parents ends
        state.insert(1, (Some(3), false, HOME));
        free.sync_layers(&state);
        assert!(free.active_index().is_none());
    }

    #[test]
    fn timelines_set_the_lens_of_a_camera_layer_within_bounds() {
        let mut rig = rig_on(&[], &[(1, true, vec![])], CameraQueueConfig::default());
        rig.set_lens(1, Some(75.0), None);
        assert_eq!(rig.sample_current().fov, Some(75.0));
        rig.set_lens(1, Some(500.0), Some(-1.0));
        rig.set_lens(1, Some(f32::NAN), Some(f32::INFINITY));
        rig.set_lens(2, Some(10.0), Some(10.0));
        assert_eq!((rig.cameras[0].fov, rig.cameras[0].zoom), (179.0, 1.0));
        rig.ortho = true;
        rig.set_lens(1, None, Some(2.5));
        assert_eq!(rig.sample_current().zoom, Some(2.5));
    }
}
