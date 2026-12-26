//! Every screen on one Wayland connection and one Vulkan device; each group of screens shows one wallpaper.

use crate::render::Renderer;
use crate::scene::{self, Assets};
use crate::ctl::{Action, ApplicationRule, Rules};
use crate::playlist::{self, Playlist};
use crate::script::SoundCmd;
use crate::screens::{self, Group, Mode, ScreenInfo};
use crate::tex::TextureResolution;
use crate::vk::{Gpu, Msaa, R, Swapchain, Texture};
use crate::wl::{LayerLevel, Surface, Wl};
use ash::vk;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SIGCONT: i32 = 18;
const SIGSTOP: i32 = 19;
const VRAM_POLL_INTERVAL: Duration = Duration::from_secs(2);
const MIB: u64 = 1024 * 1024;
const VRAM_PAUSE_USED_PCT: u64 = 95;
const VRAM_RESUME_USED_PCT: u64 = 85;
const VRAM_PAUSE_MIN_FREE_BYTES: u64 = 256 * MIB;
const VRAM_RESUME_MIN_FREE_BYTES: u64 = 512 * MIB;

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
    fn malloc_trim(pad: usize) -> i32;
}

/// Give freed heap pages back to the system; a switched-out wallpaper leaves tens of MB free in glibc's arenas.
fn trim() {
    // SAFETY: plain libc call without pointers.
    unsafe { malloc_trim(0) };
}

struct Running {
    name: String,
    list: Playlist,
    at: usize,
    since: Instant,
}

fn descendants(pid: i32) -> Vec<i32> {
    let kids: Vec<i32> = std::fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok())
        .flat_map(|s| s.split_whitespace().filter_map(|p| p.parse().ok()).collect::<Vec<i32>>())
        .collect();
    kids.iter().flat_map(|&k| std::iter::once(k).chain(descendants(k))).collect()
}

fn signal_all(pids: &[i32], sig: i32) {
    for &p in pids {
        unsafe { kill(p, sig) };
    }
}

fn freeze(pids: &[i32], on: bool) -> Vec<i32> {
    let all: Vec<i32> = pids.iter().flat_map(|&p| std::iter::once(p).chain(descendants(p))).collect();
    signal_all(&all, if on { SIGSTOP } else { SIGCONT });
    all
}

struct Screen {
    surface: Surface,
    vk_surface: vk::SurfaceKHR,
    sc: Swapchain,
    cb: vk::CommandBuffer,
    fence: vk::Fence,
    acquired: vk::Semaphore,
    rendered: Vec<vk::Semaphore>,
}

impl Screen {
    fn new(gpu: &Gpu, wl: &mut Wl, surface: Surface, vk_surface: vk::SurfaceKHR, (w, h): (u32, u32)) -> R<Self> {
        let init = (|| -> R<(Swapchain, vk::CommandBuffer, vk::Fence, vk::Semaphore, Vec<vk::Semaphore>)> {
            let sc = Swapchain::new(gpu, vk_surface, w, h)?;
            let d = &gpu.device;
            unsafe {
                let cb = d.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(gpu.pool).command_buffer_count(1))?[0];
                let fence = d.create_fence(&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED), None)?;
                let acquired = d.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
                let rendered = semaphores(gpu, sc.images.len())?;
                Ok((sc, cb, fence, acquired, rendered))
            }
        })();
        match init {
            Ok((sc, cb, fence, acquired, rendered)) => Ok(Screen { surface, vk_surface, sc, cb, fence, acquired, rendered }),
            Err(e) => {
                gpu.destroy_surface(vk_surface);
                wl.destroy(surface);
                Err(e)
            }
        }
    }

    fn recreate(&mut self, gpu: &Gpu, (w, h): (u32, u32)) -> R<()> {
        unsafe { gpu.device.device_wait_idle()? };
        self.sc.destroy(gpu);
        self.sc = Swapchain::new(gpu, self.vk_surface, w, h)?;
        if self.rendered.len() != self.sc.images.len() {
            unsafe { self.rendered.drain(..).for_each(|s| gpu.device.destroy_semaphore(s, None)) };
            self.rendered = semaphores(gpu, self.sc.images.len())?;
        }
        Ok(())
    }

    fn destroy(self, gpu: &Gpu, wl: &mut Wl) {
        let d = &gpu.device;
        unsafe {
            let _ = d.device_wait_idle();
            self.sc.destroy(gpu);
            d.destroy_fence(self.fence, None);
            d.destroy_semaphore(self.acquired, None);
            self.rendered.iter().for_each(|&s| d.destroy_semaphore(s, None));
            d.free_command_buffers(gpu.pool, &[self.cb]);
        }
        gpu.destroy_surface(self.vk_surface);
        wl.destroy(self.surface);
    }

    fn extent(&self) -> [u32; 2] {
        [self.sc.extent.width, self.sc.extent.height]
    }
}

fn semaphores(gpu: &Gpu, n: usize) -> R<Vec<vk::Semaphore>> {
    Ok((0..n).map(|_| unsafe { gpu.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }).collect::<Result<_, _>>()?)
}

/// `RUST_LWPE_TEST_TIME=<seconds>`: every wallpaper runs on fixed 1/30 s steps and holds its frame at that time, so screenshots repeat exactly (tools/baseline.py).
fn test_time() -> Option<f32> {
    static T: std::sync::OnceLock<Option<f32>> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var("RUST_LWPE_TEST_TIME").ok()?.parse().ok())
}

/// The next test-clock step from `clock` toward `end`: 1/30 s, less at the end, 0 once there.
fn fixed_step(clock: f32, end: f32) -> f32 {
    if end - clock < 1e-4 { 0.0 } else { (end - clock).min(1.0 / 30.0) }
}

/// What one group has loaded: today's single-screen engine state, per group.
struct Wallpaper {
    renderer: Renderer,
    start: Instant,
    last: Instant,
    /// Seconds on the test clock (`test_time`).
    clock: f32,
    dirty: bool,
    web: Vec<std::process::Child>,
    web_muted: bool,
    mouse: bool,
    volume: f32,
    rate: f32,
    paused: bool,
    muted: bool,
    paused_at: Option<Instant>,
    frozen: Vec<i32>,
    loaded: Option<(PathBuf, Option<PathBuf>)>,
    stopped: bool,
    tracks: Vec<crate::sound::Track>,
    sound: Option<crate::sound::Player>,
    sound_on: HashMap<i64, Option<f32>>,
    current: Option<String>,
}

impl Wallpaper {
    fn new(renderer: Renderer) -> Self {
        let now = Instant::now();
        Wallpaper {
            renderer,
            start: now,
            last: now,
            clock: 0.0,
            dirty: true,
            web: Vec::new(),
            web_muted: false,
            mouse: false,
            volume: 0.5,
            rate: 1.0,
            paused: false,
            muted: false,
            paused_at: None,
            frozen: Vec::new(),
            loaded: None,
            stopped: false,
            tracks: Vec::new(),
            sound: None,
            sound_on: HashMap::new(),
            current: None,
        }
    }

    fn pids(&self) -> Vec<i32> {
        let web = self.web.iter().map(|c| c.id() as i32);
        self.renderer.pids().into_iter().chain(self.sound.iter().flat_map(crate::sound::Player::pids)).chain(web).collect()
    }

    fn set_paused(&mut self, paused: bool) {
        if paused {
            if self.paused_at.is_none() {
                self.paused_at = Some(Instant::now());
                self.frozen = freeze(&self.pids(), true);
            }
        } else if let Some(t) = self.paused_at.take() {
            freeze(&std::mem::take(&mut self.frozen), false);
            self.start += t.elapsed();
            self.last = Instant::now();
        }
    }

    fn drop_sound(&mut self) {
        self.sound = None;
        self.sound_on.clear();
        self.tracks.clear();
    }

    fn update_sound(&mut self, mute: bool, device: Option<&str>) -> bool {
        if self.sound.is_none() {
            self.sound = crate::sound::Player::start(&self.tracks, self.volume, &self.sound_on, device);
        }
        self.sound.as_ref().is_some_and(|p| !p.set_muted(mute) && mute)
    }

    fn sync_sound(&mut self) {
        for (id, c) in std::mem::take(&mut self.renderer.sound_cmds) {
            match c {
                SoundCmd::Play(v) => self.sound_on.insert(id, v),
                SoundCmd::Pause | SoundCmd::Stop => self.sound_on.remove(&id),
            };
            if let Some(p) = self.sound.as_mut() {
                match c {
                    SoundCmd::Play(v) => p.play(id, v),
                    SoundCmd::Pause => p.pause(id),
                    SoundCmd::Stop => p.stop(id),
                }
            }
        }
        let ended = self.sound.as_mut().map(crate::sound::Player::ended).unwrap_or_default();
        if !ended.is_empty() {
            ended.iter().for_each(|id| _ = self.sound_on.remove(id));
            self.renderer.sounds_ended(&ended);
        }
    }
}

struct GroupRun {
    group: Group,
    flipped: HashSet<u32>,
    w: Wallpaper,
    picture: Option<Texture>,
    playlist: Option<Running>,
}

pub struct Engine {
    wl: Wl,
    gpu: Option<Gpu>,
    screens: HashMap<u32, Screen>,
    groups: Vec<GroupRun>,
    spare: Vec<Renderer>,
    only_output: Option<String>,
    displays: HashMap<String, Mode>,
    flips: HashMap<String, bool>,
    muted_screens: HashMap<String, bool>,
    playback_each: bool,
    layer_level: LayerLevel,
    window_mode: bool,
    fps: f32,
    pub post_processing: scene::PostProcessing,
    pub texture_resolution: TextureResolution,
    pub msaa: Msaa,
    pub audio_output_device: Option<String>,
    pub audio_input: crate::audio::AudioInputSettings,
    muted: bool,
    rules: Rules,
    pub application_rules: Vec<ApplicationRule>,
    listener: Option<crate::sound::Listener>,
    battery: (Option<Instant>, bool),
    sleep: (Option<Instant>, HashMap<String, bool>),
    pub pause_vram: bool,
    vram_check: Option<Instant>,
    vram_paused: bool,
    assets: Option<PathBuf>,
    /// Monitor key -> wallpaper id, as saved in screens.json.
    pub saved: HashMap<String, String>,
    /// Monitor key -> playlist name, as saved in playlists.json.
    pub playlists: HashMap<String, String>,
    /// A playlist switched wallpaper: the state files need saving.
    pub changed: bool,
}

/// Which group plays a command aimed at screen `name` (None: the first screen), or the error to show.
fn target(infos: &[ScreenInfo], groups: &[Group], name: Option<&str>) -> Result<usize, String> {
    let id = match name {
        Some(n) => infos.iter().find(|s| s.name == n).map(|s| s.id).ok_or_else(|| {
            let names: Vec<_> = infos.iter().map(|s| s.name.as_str()).collect();
            format!("screen {n} not connected (have {names:?})")
        })?,
        None => screens::first(infos).map(|i| infos[i].id).ok_or("no screens connected")?,
    };
    let gi = groups.iter().position(|g| g.members.iter().any(|m| m.0 == id)).ok_or("no screens connected")?;
    if name.is_some() && groups[gi].members[0].0 != id {
        let anchor = infos.iter().find(|s| s.id == groups[gi].members[0].0).map(|s| s.name.as_str()).unwrap_or("?");
        return Err(format!("screen {} follows {anchor}; set it to Own in Displays", name.unwrap_or_default()));
    }
    Ok(gi)
}

/// The size a group's wallpaper is drawn at: its picture, or the lone screen's swapchain.
fn out_size(g: &Group, screens: &HashMap<u32, Screen>) -> [f32; 2] {
    let size = if g.shared { g.picture } else { screens.get(&g.members[0].0).map(Screen::extent).unwrap_or(g.picture) };
    [size[0] as f32, size[1] as f32]
}

/// Pointer position on a member's surface, in its group's picture.
fn to_picture(p: [f32; 2], rect: [f32; 4], surface: [u32; 2]) -> [f32; 2] {
    [rect[0] + p[0] * rect[2] / surface[0].max(1) as f32, rect[1] + p[1] * rect[3] / surface[1].max(1) as f32]
}

fn to_picture_flipped(p: [f32; 2], rect: [f32; 4], surface: [u32; 2], flip: bool) -> [f32; 2] {
    let x = if flip { surface[0] as f32 - p[0] } else { p[0] };
    to_picture([x, p[1]], rect, surface)
}

/// Effective mute state for a display group.
/// Global mute silences every group. Otherwise a shared/cloned group plays
/// audio unless its anchor display is muted or every member display is muted.
fn group_is_muted(global: bool, anchor_muted: bool, member_mutes: &[bool]) -> bool {
    global || anchor_muted || (!member_mutes.is_empty() && member_mutes.iter().all(|&m| m))
}

fn remove_aliases<T>(map: &mut HashMap<String, T>, key: &str, s: &ScreenInfo) {
    let plain = screens::plain_key(s);
    let suffixed = format!("{plain} ({})", s.name);
    for alias in [plain, suffixed] {
        if alias != key {
            map.remove(&alias);
        }
    }
}

fn effective_action(action: Action, manual_paused: bool, vram_paused: bool) -> Action {
    if manual_paused || vram_paused { action.max(Action::Pause) } else { action }
}

/// Hysteresis state machine for pausing playback under GPU memory pressure.
///
/// - Ignores `None` or zero-budget readings (keeps current state unchanged).
/// - Enters paused when `used >= 95%` of budget OR `remaining < 256 MiB`.
/// - Exits paused only when `used <= 85%` of budget AND (`remaining >= 512 MiB` or total budget `<= 512 MiB`).
pub(crate) fn next_vram_paused(currently_paused: bool, usage: Option<crate::vk::VramUsage>) -> bool {
    let Some(u) = usage.filter(|u| u.budget_bytes > 0) else {
        return currently_paused;
    };
    let remaining = u.budget_bytes.saturating_sub(u.used_bytes);
    let used = u128::from(u.used_bytes) * 100;
    let budget = u128::from(u.budget_bytes);
    if currently_paused {
        let pct_ok = used <= budget * u128::from(VRAM_RESUME_USED_PCT);
        let free_ok = remaining >= VRAM_RESUME_MIN_FREE_BYTES || u.budget_bytes <= VRAM_RESUME_MIN_FREE_BYTES;
        !(pct_ok && free_ok)
    } else {
        let pct_high = used >= budget * u128::from(VRAM_PAUSE_USED_PCT);
        let free_low = remaining < VRAM_PAUSE_MIN_FREE_BYTES;
        pct_high || free_low
    }
}

fn next_item<'a>(items: &'a [String], current: Option<&str>) -> Option<&'a str> {
    if items.is_empty() {
        return None;
    }
    let idx = current.and_then(|cur| items.iter().position(|id| id == cur)).map_or(0, |i| (i + 1) % items.len());
    Some(items[idx].as_str())
}

fn apply_pause(per_group: &mut [bool], target: Option<usize>, mode: crate::ctl::Switch) -> bool {
    match target {
        Some(gi) => {
            per_group[gi] = mode.apply(per_group[gi]);
            per_group[gi]
        }
        None => {
            let next = mode.apply(!per_group.is_empty() && per_group.iter().all(|&p| p));
            per_group.fill(next);
            next
        }
    }
}

fn apply_mute(global: &mut bool, per_group: &mut [bool], target: Option<usize>, mode: crate::ctl::Switch) -> bool {
    match target {
        Some(gi) => {
            let next = mode.apply(*global || per_group[gi]);
            if next {
                per_group[gi] = true;
            } else {
                if *global {
                    *global = false;
                    for (i, m) in per_group.iter_mut().enumerate() {
                        *m = i != gi;
                    }
                } else {
                    per_group[gi] = false;
                }
            }
            next
        }
        None => {
            let next = mode.apply(*global);
            *global = next;
            if !next {
                per_group.fill(false);
            }
            next
        }
    }
}

impl Engine {
    pub fn new(only_output: Option<&str>, layer_level: LayerLevel, displays: &serde_json::Value, playback_each: bool) -> R<Self> {
        let wl = Wl::connect(layer_level)?;
        let mut eng = Engine {
            wl,
            gpu: None,
            screens: HashMap::new(),
            groups: Vec::new(),
            spare: Vec::new(),
            only_output: only_output.map(str::to_string),
            displays: screens::parse_displays(displays),
            flips: screens::parse_flips(displays),
            muted_screens: screens::parse_muted(displays),
            playback_each,
            layer_level,
            window_mode: false,
            fps: 30.0,
            post_processing: Default::default(),
            texture_resolution: Default::default(),
            msaa: Default::default(),
            audio_output_device: None,
            audio_input: Default::default(),
            muted: true,
            rules: Rules { focused: Action::Run, maximized: Action::Run, fullscreen: Action::Run, audio: Action::Run, battery: Action::Run, sleep: Action::Run },
            application_rules: Vec::new(),
            listener: None,
            battery: (None, false),
            sleep: (None, HashMap::new()),
            pause_vram: false,
            vram_check: None,
            vram_paused: false,
            assets: None,
            saved: HashMap::new(),
            playlists: HashMap::new(),
            changed: false,
        };
        eng.wl.state.changed = false;
        eng.sync_screens()?;
        Ok(eng)
    }

    pub fn new_window(title: &str, size: (u32, u32)) -> R<Self> {
        let mut wl = Wl::connect_window()?;
        let Some(surface) = wl.window(title, size)? else {
            return Err("window closed by compositor".into());
        };
        let size = wl.configured(&surface).unwrap_or(size);
        let (gpu, vk_surface) = match Gpu::new(wl.display_ptr(), surface.ptr()) {
            Ok(v) => v,
            Err(e) => {
                wl.destroy(surface);
                return Err(e);
            }
        };
        eprintln!("rust-lwpe: gpu {} (window)", gpu.name);
        let screen = Screen::new(&gpu, &mut wl, surface, vk_surface, size)?;
        let mut screens = HashMap::new();
        screens.insert(crate::wl::WINDOW_ID, screen);
        let mut eng = Engine {
            wl,
            gpu: Some(gpu),
            screens,
            groups: Vec::new(),
            spare: Vec::new(),
            only_output: None,
            displays: HashMap::new(),
            flips: HashMap::new(),
            muted_screens: HashMap::new(),
            playback_each: false,
            layer_level: LayerLevel::Background,
            window_mode: true,
            fps: 30.0,
            post_processing: Default::default(),
            texture_resolution: Default::default(),
            msaa: Default::default(),
            audio_output_device: None,
            audio_input: Default::default(),
            muted: true,
            rules: Rules { focused: Action::Run, maximized: Action::Run, fullscreen: Action::Run, audio: Action::Run, battery: Action::Run, sleep: Action::Run },
            application_rules: Vec::new(),
            listener: None,
            battery: (None, false),
            sleep: (None, HashMap::new()),
            pause_vram: false,
            vram_check: None,
            vram_paused: false,
            assets: None,
            saved: HashMap::new(),
            playlists: HashMap::new(),
            changed: false,
        };
        eprintln!("rust-lwpe: window {}x{}", size.0, size.1);
        eng.regroup()?;
        Ok(eng)
    }

    pub fn window_closed(&self) -> bool {
        self.wl.window_closed()
    }

    pub fn set_fps(&mut self, fps: f32) {
        self.fps = fps;
    }

    pub fn set_sound(&mut self, muted: bool, rules: Rules) {
        (self.muted, self.rules) = (muted, rules);
        let listen = rules.audio > Action::Mute || (rules.audio == Action::Mute && !muted);
        self.listener = listen.then(crate::sound::Listener::start);
    }

    pub fn infos(&self) -> Vec<ScreenInfo> {
        if self.window_mode {
            return self
                .screens
                .get(&crate::wl::WINDOW_ID)
                .map(|sc| {
                    let [w, h] = sc.extent();
                    vec![ScreenInfo { id: crate::wl::WINDOW_ID, name: "window".into(), make: String::new(), model: String::new(), pos: [0, 0], size: [w as i32, h as i32] }]
                })
                .unwrap_or_default();
        }
        self.wl.state.ready().into_iter().filter(|s| self.screens.contains_key(&s.id)).collect()
    }

    /// Bring screens and groups in line with the connected outputs.
    fn sync_screens(&mut self) -> R<()> {
        if self.window_mode {
            return Ok(());
        }
        let gone: Vec<u32> = self.screens.keys().copied().filter(|id| self.wl.state.outputs.get(id).is_none_or(|o| o.closed)).collect();
        for id in gone {
            if let (Some(sc), Some(gpu)) = (self.screens.remove(&id), self.gpu.as_ref()) {
                sc.destroy(gpu, &mut self.wl);
            }
            eprintln!("rust-lwpe: screen {id} removed");
        }
        self.wl.state.outputs.retain(|_, o| {
            if o.closed {
                o.wl.release();
            }
            !o.closed
        });
        for info in self.wl.state.ready() {
            if self.screens.contains_key(&info.id) || self.only_output.as_ref().is_some_and(|n| *n != info.name) {
                continue;
            }
            let Some(surface) = self.wl.surface(info.id)? else { continue };
            let size = self.wl.configured(&surface).unwrap_or((1, 1));
            let vk_surface = match &self.gpu {
                Some(gpu) => gpu.surface(self.wl.display_ptr(), surface.ptr())?,
                None => {
                    let (gpu, vs) = Gpu::new(self.wl.display_ptr(), surface.ptr())?;
                    eprintln!("rust-lwpe: gpu {} ({})", gpu.name, self.layer_level.as_str());
                    self.gpu = Some(gpu);
                    vs
                }
            };
            let gpu = self.gpu.as_ref().unwrap();
            self.screens.insert(info.id, Screen::new(gpu, &mut self.wl, surface, vk_surface, size)?);
            eprintln!("rust-lwpe: screen {} ({}) {}x{} at {:?}", info.name, screens::plain_key(&info), size.0, size.1, info.pos);
        }
        self.regroup()
    }

    fn regroup(&mut self) -> R<()> {
        let infos = self.infos();
        let ks = screens::keys(&infos);
        let mut fresh = screens::resolve(&infos, &self.displays);
        let mut fresh_flips = screens::resolve_flips(&infos, &self.displays, &self.flips, &fresh);
        let mut old = std::mem::take(&mut self.groups);
        let mut kept: Vec<Option<GroupRun>> = fresh.iter().map(|g| old.iter().position(|o| o.group.members[0].0 == g.members[0].0).map(|i| old.remove(i))).collect();
        for run in old {
            self.drop_group(run);
        }
        for (run, g) in kept.iter_mut().zip(&fresh) {
            if run.is_none() {
                *run = Some(self.new_group(g.clone())?);
            }
        }
        for ((run, g), flipped) in kept.into_iter().zip(fresh.drain(..)).zip(fresh_flips.drain(..)) {
            let mut run = run.unwrap();
            let fresh = run.w.current.is_none() && run.w.loaded.is_none();
            let resized = out_size(&run.group, &self.screens) != out_size(&g, &self.screens);
            let moved = run.group.members.iter().map(|m| m.0).ne(g.members.iter().map(|m| m.0));
            let flip_changed = run.flipped != flipped;
            let web = !run.w.web.is_empty();
            run.group = g;
            run.flipped = flipped;
            if fresh
                && let Some(i) = infos.iter().position(|s| s.id == run.group.members[0].0)
            {
                run.w.muted = screens::lookup(&self.muted_screens, &ks[i], &infos[i]).copied().unwrap_or(false);
            }
            self.groups.push(run);
            let gi = self.groups.len() - 1;
            self.fit_picture(gi)?;
            let mouse = self.groups[gi].w.mouse;
            for &(id, _) in &self.groups[gi].group.members {
                if let Some(sc) = self.screens.get(&id) {
                    self.wl.set_mouse(&sc.surface, mouse);
                }
            }
            self.groups[gi].w.dirty = true;
            if fresh {
                self.restore(gi);
            } else if (resized || (web && (moved || flip_changed)))
                && let Some((dir, assets)) = self.groups[gi].w.loaded.clone()
                && let Err(e) = self.load_group(gi, &dir, assets.as_deref())
            {
                eprintln!("rust-lwpe: could not reload {}: {e}", dir.display());
            }
        }
        Ok(())
    }

    fn new_group(&mut self, group: Group) -> R<GroupRun> {
        let gpu = self.gpu.as_ref().ok_or("no gpu")?;
        let format = self.screens.get(&group.members[0].0).map(|s| s.sc.format).ok_or("anchor screen missing")?;
        let renderer = match self.spare.iter().position(|r| r.format() == format) {
            Some(i) => self.spare.swap_remove(i),
            None => Renderer::new(gpu, format)?,
        };
        Ok(GroupRun { group, flipped: HashSet::new(), w: Wallpaper::new(renderer), picture: None, playlist: None })
    }

    fn drop_group(&mut self, mut run: GroupRun) {
        let gpu = self.gpu.as_ref().expect("gpu");
        run.w.set_paused(false);
        kill_web(&mut run, &mut self.wl, &self.screens);
        run.w.drop_sound();
        run.w.renderer.unload(gpu);
        if let Some(t) = run.picture.take() {
            crate::render::destroy_tex(gpu, t);
        }
        self.spare.push(run.w.renderer);
    }

    /// Shared groups draw into an offscreen picture; a single screen draws straight into its swapchain.
    fn fit_picture(&mut self, gi: usize) -> R<()> {
        let gpu = self.gpu.as_ref().expect("gpu");
        let run = &mut self.groups[gi];
        let want = run.group.shared.then_some(run.group.picture);
        if run.picture.as_ref().map(|t| [t.width, t.height]) != want {
            if let Some(t) = run.picture.take() {
                unsafe { gpu.device.device_wait_idle()? };
                crate::render::destroy_tex(gpu, t);
            }
            if let Some([w, h]) = want {
                run.picture = Some(Texture::target(gpu, run.w.renderer.format(), w, h, 1)?);
            }
        }
        run.w.renderer.final_layout = if run.picture.is_some() { vk::ImageLayout::TRANSFER_SRC_OPTIMAL } else { vk::ImageLayout::PRESENT_SRC_KHR };
        Ok(())
    }

    fn restore(&mut self, gi: usize) {
        let g = &self.groups[gi].group;
        let Some(info) = self.infos().into_iter().find(|s| s.id == g.members[0].0) else { return };
        let saved = screens::lookup(&self.saved, &g.anchor_key, &info).cloned();
        if let Some(name) = screens::lookup(&self.playlists, &g.anchor_key, &info).cloned() {
            let resume = |list: &Playlist| saved.as_deref().and_then(|id| list.index_of(id));
            match playlist::load(&name).and_then(|list| self.start(gi, name.clone(), resume(&list), list)) {
                Ok(()) => return,
                Err(e) => eprintln!("rust-lwpe: could not restore playlist {name}: {e}"),
            }
        }
        let Some(id) = saved else { return };
        let assets = self.assets.clone();
        if let Err(e) = crate::ctl::resolve(&id).and_then(|d| self.load_group(gi, &d, assets.as_deref())) {
            eprintln!("rust-lwpe: could not restore {id}: {e}");
        }
    }

    /// Play what screens.json says on every group that shows nothing yet.
    pub fn restore_all(&mut self, assets: Option<&Path>) {
        self.assets = assets.map(Path::to_owned);
        for gi in 0..self.groups.len() {
            if self.groups[gi].w.current.is_none() {
                self.restore(gi);
            }
        }
    }

    fn out_size(&self, gi: usize) -> [f32; 2] {
        out_size(&self.groups[gi].group, &self.screens)
    }

    fn group_muted(&self, infos: &[ScreenInfo], ks: &[String], run: &GroupRun) -> bool {
        let member_mutes: Vec<bool> = run
            .group
            .members
            .iter()
            .filter_map(|&(id, _)| {
                let i = infos.iter().position(|s| s.id == id)?;
                Some(screens::lookup(&self.muted_screens, &ks[i], &infos[i]).copied().unwrap_or(false))
            })
            .collect();
        group_is_muted(self.muted, run.w.muted, &member_mutes)
    }

    /// Returns `(mode, flip, muted)` for monitor key `key` (using its effective mode if not saved yet).
    pub fn display_entry(&self, key: &str) -> (Mode, bool, bool) {
        let infos = self.infos();
        let ks = screens::keys(&infos);
        let first = screens::first(&infos);
        let screen = infos.iter().enumerate().find(|(i, _)| ks[*i] == key);
        let mode = match screen {
            Some((i, s)) => screens::lookup(&self.displays, key, s)
                .cloned()
                .unwrap_or_else(|| if Some(i) == first { Mode::Own } else { Mode::Duplicate(first.map(|f| ks[f].clone()).unwrap_or_default()) }),
            None => self.displays.get(key).cloned().unwrap_or(Mode::Own),
        };
        let flip = matches!(mode, Mode::Duplicate(_))
            && match screen {
                Some((_, s)) => screens::lookup(&self.flips, key, s).copied().unwrap_or(false),
                None => self.flips.get(key).copied().unwrap_or(false),
            };
        let muted = match screen {
            Some((_, s)) => screens::lookup(&self.muted_screens, key, s).copied().unwrap_or(false),
            None => self.muted_screens.get(key).copied().unwrap_or(false),
        };
        (mode, flip, muted)
    }

    fn load_group(&mut self, gi: usize, dir: &Path, global_assets: Option<&Path>) -> R<()> {
        let t0 = Instant::now();
        let out = self.out_size(gi);
        let (fps, level, post_processing, texture_resolution, msaa) = (self.fps, self.layer_level, self.post_processing, self.texture_resolution, self.msaa);
        let audio_output_device = self.audio_output_device.clone();
        let audio_input = self.audio_input.clone();
        let infos = self.infos();
        let ks = screens::keys(&infos);
        let muted = self.group_muted(&infos, &ks, &self.groups[gi]);
        let gpu = self.gpu.as_ref().ok_or("no gpu")?;
        let run = &mut self.groups[gi];
        run.w.set_paused(false);
        kill_web(run, &mut self.wl, &self.screens);
        run.w.drop_sound();
        let flipped = &run.flipped;
        let w = &mut run.w;
        let (kind, file, _) = crate::ctl::project_meta(dir);
        if self.window_mode && kind == "web" {
            return Err("--window is not supported for web wallpapers".into());
        }
        let content = crate::ctl::content_dir(dir);
        let overrides = crate::ctl::load_wallpaper_props(dir);
        w.volume = crate::ctl::volume(&overrides);
        w.rate = crate::ctl::rate(&overrides);
        (w.renderer.scaling, w.renderer.edge, w.renderer.align) = crate::ctl::scaling(&overrides);
        w.renderer.grade = crate::ctl::grade(&overrides, global_assets);
        w.mouse = kind != "video" && kind != "web" && crate::ctl::mouse(&overrides);
        let members: Vec<&Screen> = run.group.members.iter().filter_map(|m| self.screens.get(&m.0)).collect();
        for sc in &members {
            self.wl.set_mouse(&sc.surface, w.mouse);
        }
        let custom = crate::ctl::custom_sound(&overrides);
        match kind.as_str() {
            "video" => {
                let path = content.join(&file);
                if !path.is_file() {
                    return Err(format!("video file missing: {}", path.display()).into());
                }
                w.renderer.load_video(gpu, &path, fps, w.rate)?;
                w.renderer.load_grade(gpu)?;
                if !muted {
                    w.tracks = crate::sound::video_track(&path);
                }
                eprintln!("rust-lwpe: loaded video {} ({file}) in {:?}", dir.display(), t0.elapsed());
                w.dirty = true;
            }
            "web" => {
                let path = content.join(&file);
                if !path.is_file() {
                    return Err(format!("web file missing: {}", path.display()).into());
                }
                w.renderer.unload(gpu);
                let id = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let props_file = crate::shader::cache_dir("web").map(|d| d.join(format!("{id}.json"))).filter(|f| {
                    !overrides.is_empty() && std::fs::create_dir_all(f.parent().unwrap_or(f)).is_ok() && std::fs::write(f, serde_json::to_vec(&overrides).unwrap_or_default()).is_ok()
                });
                let dirs = crate::web::dir_props(&content, &overrides);
                w.web_muted = false;
                for (k, sc) in members.iter().enumerate() {
                    self.wl.hide(&sc.surface);
                    let name = self.wl.state.outputs.get(&sc.surface.id).map(|o| o.info.name.clone());
                    let volume = if custom.is_some() || k > 0 { 0.0 } else { w.volume };
                    let mut member_grade = w.renderer.grade.clone();
                    if flipped.contains(&sc.surface.id) {
                        member_grade.flip = !member_grade.flip;
                    }
                    w.web.push(crate::web::spawn(&path, name.as_deref(), level, props_file.as_deref(), volume, &member_grade, &dirs, audio_output_device.as_deref())?);
                }
                eprintln!("rust-lwpe: loaded web {} ({file}) in {:?}", dir.display(), t0.elapsed());
                w.dirty = false;
            }
            _ => {
                let assets = Assets::open(&content, global_assets.map(Path::to_owned))?;
                let sc = scene::load_with_props(&assets, &overrides, post_processing)?;
                w.renderer.texture_resolution = texture_resolution;
                w.renderer.msaa = msaa;
                w.renderer.audio_input = audio_input;
                w.renderer.load(gpu, &sc, &assets, out, fps)?;
                w.renderer.load_grade(gpu)?;
                if !muted {
                    w.tracks = crate::sound::tracks(&sc.sounds, &assets);
                }
                for n in &w.renderer.notes {
                    eprintln!("rust-lwpe: {n}");
                }
                eprintln!("rust-lwpe: loaded {} ({} layers) in {:?}", dir.display(), sc.layers.len(), t0.elapsed());
                w.dirty = true;
            }
        }
        if let Some(path) = custom.filter(|_| !muted) {
            w.tracks = crate::sound::video_track(&path);
        }
        w.start = Instant::now();
        w.last = w.start;
        w.clock = 0.0;
        w.current = Some(dir.file_name().unwrap_or_default().to_string_lossy().into_owned());
        w.loaded = Some((dir.to_owned(), global_assets.map(Path::to_owned)));
        w.stopped = false;
        trim();
        Ok(())
    }

    /// Show playlist item `at`, or the next playable one after it. Returns the item shown.
    fn show(&mut self, gi: usize, list: &Playlist, at: usize) -> R<usize> {
        let assets = self.assets.clone();
        let n = list.items.len();
        let mut last = String::new();
        for i in (0..n).map(|k| (at + k) % n) {
            match crate::ctl::resolve(&list.items[i]).and_then(|d| self.load_group(gi, &d, assets.as_deref())) {
                Ok(()) => return Ok(i),
                Err(e) => {
                    eprintln!("rust-lwpe: playlist item {}: {e}", list.items[i]);
                    last = e.to_string();
                }
            }
        }
        Err(format!("nothing in the playlist plays ({last})").into())
    }

    /// Run a playlist on a group, from item `resume` (timer mode) or from its first pick.
    fn start(&mut self, gi: usize, name: String, resume: Option<usize>, list: Playlist) -> R<()> {
        if list.items.is_empty() {
            return Err(format!("playlist {name} is empty").into());
        }
        self.groups[gi].playlist = None;
        let at = resume.filter(|_| !list.daytime).unwrap_or_else(|| list.pick(None, playlist::today(), playlist::random()));
        let at = self.show(gi, &list, at)?;
        self.groups[gi].playlist = Some(Running { name, list, at, since: Instant::now() });
        Ok(())
    }

    /// Play the saved playlist `pname` on screen `name` (None: the first screen).
    pub fn play_playlist(&mut self, name: Option<&str>, pname: &str) -> R<String> {
        let list = playlist::load(pname)?;
        let gi = self.target(name)?;
        self.start(gi, pname.to_string(), None, list)?;
        Ok(self.remember(gi))
    }

    fn advance(&mut self, gi: usize, day: f64) {
        let Some(mut p) = self.groups[gi].playlist.take() else { return };
        let next = p.list.pick(Some(p.at), day, playlist::random());
        if next != p.at {
            match self.show(gi, &p.list, next) {
                Ok(i) => p.at = i,
                Err(e) => eprintln!("rust-lwpe: playlist {}: {e}", p.name),
            }
        }
        p.since = Instant::now();
        self.groups[gi].playlist = Some(p);
        self.remember(gi);
        self.changed = true;
    }

    /// Save what a group shows (and its playlist) under its monitor key.
    fn remember(&mut self, gi: usize) -> String {
        let key = self.forget(gi);
        let run = &self.groups[gi];
        if let Some(id) = run.w.current.clone() {
            self.saved.insert(key.clone(), id);
        }
        if let Some(p) = &run.playlist {
            self.playlists.insert(key.clone(), p.name.clone());
        }
        key
    }

    fn target(&self, name: Option<&str>) -> R<usize> {
        let groups: Vec<Group> = self.groups.iter().map(|g| g.group.clone()).collect();
        Ok(target(&self.infos(), &groups, name)?)
    }

    pub fn all_paused(&self) -> bool {
        !self.groups.is_empty() && self.groups.iter().all(|g| g.w.paused)
    }

    pub fn is_muted(&self) -> bool {
        self.muted
    }

    pub fn is_vram_paused(&self) -> bool {
        self.pause_vram && self.vram_paused
    }

    pub fn set_paused(&mut self, name: Option<&str>, mode: crate::ctl::Switch) -> R<bool> {
        let gi = match name {
            Some(_) => Some(self.target(name)?),
            None if self.groups.is_empty() => return Err("no screens connected".into()),
            None => None,
        };
        let mut flags: Vec<bool> = self.groups.iter().map(|g| g.w.paused).collect();
        let paused = apply_pause(&mut flags, gi, mode);
        for (g, p) in self.groups.iter_mut().zip(flags) {
            g.w.paused = p;
        }
        Ok(paused)
    }

    /// Update global or per-display mute state.
    /// Returns `(new_muted_state, changed_display_keys)` where `changed_display_keys` is non-empty
    /// only when targeting a specific `--output` (so global `mute` stays runtime-only).
    pub fn set_muted(&mut self, name: Option<&str>, mode: crate::ctl::Switch) -> R<(bool, Vec<String>)> {
        let gi = match name {
            Some(_) => Some(self.target(name)?),
            None => None,
        };
        let mut flags: Vec<bool> = self.groups.iter().map(|g| g.w.muted).collect();
        let muted = apply_mute(&mut self.muted, &mut flags, gi, mode);
        let mut changed_keys = Vec::new();
        let infos = self.infos();
        for (i, (g, m)) in self.groups.iter_mut().zip(flags).enumerate() {
            let changed = g.w.muted != m;
            g.w.muted = m;
            if gi.is_some() && (changed || Some(i) == gi) {
                let key = g.group.anchor_key.clone();
                if let Some(info) = infos.iter().find(|s| s.id == g.group.members[0].0) {
                    remove_aliases(&mut self.muted_screens, &key, info);
                }
                if m {
                    self.muted_screens.insert(key.clone(), true);
                } else {
                    self.muted_screens.remove(&key);
                }
                changed_keys.push(key);
            }
        }
        if gi.is_none() && !self.muted {
            for g in &mut self.groups {
                let key = &g.group.anchor_key;
                if let Some(info) = infos.iter().find(|s| s.id == g.group.members[0].0)
                    && screens::lookup(&self.muted_screens, key, info).copied().unwrap_or(false)
                {
                    g.w.muted = true;
                }
            }
        }
        if !self.muted {
            if self.rules.audio >= Action::Mute && self.listener.is_none() {
                self.listener = Some(crate::sound::Listener::start());
            }
            for i in 0..self.groups.len() {
                if !self.groups[i].w.muted {
                    self.ensure_tracks(i);
                }
            }
        }
        Ok((muted, changed_keys))
    }

    fn ensure_tracks(&mut self, gi: usize) {
        let infos = self.infos();
        let ks = screens::keys(&infos);
        let is_muted = self.group_muted(&infos, &ks, &self.groups[gi]);
        let w = &self.groups[gi].w;
        if is_muted || w.stopped || !w.tracks.is_empty() {
            return;
        }
        let Some((dir, global_assets)) = w.loaded.clone() else { return };
        let (kind, file, _) = crate::ctl::project_meta(&dir);
        let content = crate::ctl::content_dir(&dir);
        let overrides = crate::ctl::load_wallpaper_props(&dir);
        let tracks = if let Some(path) = crate::ctl::custom_sound(&overrides) {
            crate::sound::video_track(&path)
        } else {
            match kind.as_str() {
                "video" => crate::sound::video_track(&content.join(&file)),
                "web" => Vec::new(),
                _ => Assets::open(&content, global_assets).ok().map(|a| crate::sound::tracks(&scene::load_sounds(&a, &overrides), &a)).unwrap_or_default(),
            }
        };
        self.groups[gi].w.tracks = tracks;
    }

    /// Toggle horizontal flip on a `duplicate` (clone) display.
    /// Rejects flipping an `own` / source display or an `extend` display.
    pub fn set_flip(&mut self, name: &str, mode: crate::ctl::Switch) -> R<(bool, String)> {
        let infos = self.infos();
        let groups: Vec<Group> = self.groups.iter().map(|g| g.group.clone()).collect();
        let (key, of) = screens::validate_flip(&infos, &self.displays, &groups, name)?;
        let idx = infos.iter().position(|s| s.name == name).ok_or("screen not connected")?;
        let id = infos[idx].id;
        let cur = screens::lookup(&self.flips, &key, &infos[idx]).copied().unwrap_or(false);
        let next = mode.apply(cur);
        remove_aliases(&mut self.flips, &key, &infos[idx]);
        if next {
            self.flips.insert(key.clone(), true);
        } else {
            self.flips.remove(&key);
        }
        remove_aliases(&mut self.displays, &key, &infos[idx]);
        self.displays.insert(key.clone(), Mode::Duplicate(of));
        let gi = self.groups.iter().position(|g| g.group.members.iter().any(|m| m.0 == id)).ok_or("screen not connected")?;
        if next {
            self.groups[gi].flipped.insert(id);
        } else {
            self.groups[gi].flipped.remove(&id);
        }
        self.groups[gi].w.dirty = true;
        if !self.groups[gi].w.web.is_empty()
            && let Some((dir, assets)) = self.groups[gi].w.loaded.clone()
        {
            self.load_group(gi, &dir, assets.as_deref())?;
        }
        Ok((next, key))
    }

    fn reload_group_from_state(&mut self, gi: usize) {
        let infos = self.infos();
        let Some(info) = infos.iter().find(|s| s.id == self.groups[gi].group.members[0].0) else { return };
        let key = self.groups[gi].group.anchor_key.clone();
        let has_wp = screens::lookup(&self.saved, &key, info).is_some();
        let has_pl = screens::lookup(&self.playlists, &key, info).is_some();
        if !has_wp && !has_pl {
            self.unload_group(gi);
            return;
        }
        self.groups[gi].playlist = None;
        self.groups[gi].w.paused = false;
        self.restore(gi);
    }

    /// Copy `from`'s wallpaper and playlist assignments to `to`.
    /// Switches `to` to `own` (clearing any clone flip) and returns the updated display key to persist.
    pub fn copy(&mut self, from: &str, to: &str) -> R<Vec<String>> {
        let infos = self.infos();
        let ks = screens::keys(&infos);
        let find = |n: &str| {
            infos.iter().position(|s| s.name == n).ok_or_else(|| {
                let names: Vec<_> = infos.iter().map(|s| s.name.as_str()).collect();
                format!("screen {n} not connected (have {names:?})")
            })
        };
        let src_idx = find(from)?;
        let dst_idx = find(to)?;
        if src_idx == dst_idx {
            return Err("cannot copy a display to itself".into());
        }
        let src_gi = self.groups.iter().position(|g| g.group.members.iter().any(|m| m.0 == infos[src_idx].id)).ok_or("no screens connected")?;
        let dst_gi = self.groups.iter().position(|g| g.group.members.iter().any(|m| m.0 == infos[dst_idx].id)).ok_or("no screens connected")?;
        let src_anchor_id = self.groups[src_gi].group.members[0].0;
        let dst_id = infos[dst_idx].id;
        if src_anchor_id == dst_id {
            return Err("cannot copy a display onto its own source display".into());
        }
        let src_anchor_key = self.groups[src_gi].group.anchor_key.clone();
        let dst_key = ks[dst_idx].clone();
        let dst_was_anchor = self.groups[dst_gi].group.members[0].0 == dst_id;
        let src_info = infos.iter().find(|s| s.id == src_anchor_id).ok_or("source screen missing")?;
        if let Some(wp) = screens::lookup(&self.saved, &src_anchor_key, src_info).cloned() {
            remove_aliases(&mut self.saved, &src_anchor_key, src_info);
            self.saved.insert(src_anchor_key.clone(), wp);
        }
        if let Some(pl) = screens::lookup(&self.playlists, &src_anchor_key, src_info).cloned() {
            remove_aliases(&mut self.playlists, &src_anchor_key, src_info);
            self.playlists.insert(src_anchor_key.clone(), pl);
        }
        let dst_muted = screens::lookup(&self.muted_screens, &dst_key, &infos[dst_idx]).copied().unwrap_or(false);
        remove_aliases(&mut self.saved, &dst_key, &infos[dst_idx]);
        remove_aliases(&mut self.playlists, &dst_key, &infos[dst_idx]);
        remove_aliases(&mut self.displays, &dst_key, &infos[dst_idx]);
        remove_aliases(&mut self.flips, &dst_key, &infos[dst_idx]);
        remove_aliases(&mut self.muted_screens, &dst_key, &infos[dst_idx]);
        if dst_muted {
            self.muted_screens.insert(dst_key.clone(), true);
        }
        screens::copy_assignments(&mut self.displays, &mut self.flips, &mut self.saved, &mut self.playlists, &src_anchor_key, &dst_key)?;
        self.regroup()?;
        if dst_was_anchor
            && let Some(new_dst_gi) = self.groups.iter().position(|g| g.group.members[0].0 == dst_id)
        {
            self.reload_group_from_state(new_dst_gi);
        }
        Ok(vec![dst_key])
    }

    /// Atomically swap the assigned wallpapers and playlists of two `own` displays.
    pub fn swap(&mut self, a: &str, b: &str) -> R<()> {
        if a == b {
            return Err("cannot swap a display with itself".into());
        }
        let gi_a = self.target(Some(a))?;
        let gi_b = self.target(Some(b))?;
        if gi_a == gi_b {
            return Err("cannot swap a display with itself".into());
        }
        let infos = self.infos();
        let (key_a, id_a) = (self.groups[gi_a].group.anchor_key.clone(), self.groups[gi_a].group.members[0].0);
        let (key_b, id_b) = (self.groups[gi_b].group.anchor_key.clone(), self.groups[gi_b].group.members[0].0);
        for (key, id) in [(&key_a, id_a), (&key_b, id_b)] {
            if let Some(info) = infos.iter().find(|s| s.id == id) {
                if let Some(wp) = screens::lookup(&self.saved, key, info).cloned() {
                    remove_aliases(&mut self.saved, key, info);
                    self.saved.insert(key.clone(), wp);
                }
                if let Some(pl) = screens::lookup(&self.playlists, key, info).cloned() {
                    remove_aliases(&mut self.playlists, key, info);
                    self.playlists.insert(key.clone(), pl);
                }
            }
        }
        screens::swap_assignments(&mut self.saved, &mut self.playlists, &key_a, &key_b)?;
        self.reload_group_from_state(gi_a);
        self.reload_group_from_state(gi_b);
        Ok(())
    }

    /// Advance to the next wallpaper in the active playlist, or in the supported Workshop library.
    pub fn next(&mut self, name: Option<&str>) -> R<String> {
        let gi = self.target(name)?;
        if let Some(mut p) = self.groups[gi].playlist.take() {
            if p.list.daytime {
                let pname = p.name.clone();
                self.groups[gi].playlist = Some(p);
                return Err(format!("playlist {pname} changes by time of day").into());
            }
            let next = p.list.pick(Some(p.at), 0.0, playlist::random());
            match self.show(gi, &p.list, next) {
                Ok(i) => {
                    p.at = i;
                    p.since = Instant::now();
                    self.groups[gi].w.paused = false;
                    let id = self.groups[gi].w.current.clone().unwrap_or_default();
                    self.groups[gi].playlist = Some(p);
                    self.remember(gi);
                    self.changed = true;
                    return Ok(id);
                }
                Err(e) => {
                    self.groups[gi].playlist = Some(p);
                    return Err(e);
                }
            }
        }
        let ids: Vec<String> = crate::ctl::items().into_iter().filter(crate::ctl::Item::supported).map(|i| i.id).collect();
        let next_id = next_item(&ids, self.groups[gi].w.current.as_deref()).ok_or("no supported wallpapers found")?.to_string();
        let dir = crate::ctl::resolve(&next_id)?;
        let assets = self.assets.clone();
        self.load_group(gi, &dir, assets.as_deref())?;
        self.groups[gi].w.paused = false;
        self.remember(gi);
        self.changed = true;
        Ok(next_id)
    }

    /// Apply a saved profile: replace display layout, saved wallpapers, and playlists, then regroup and reload screens.
    pub fn apply_profile(
        &mut self,
        displays: HashMap<String, Mode>,
        saved: HashMap<String, String>,
        playlists: HashMap<String, String>,
    ) -> R<()> {
        self.displays = displays;
        self.flips.clear();
        self.muted_screens.clear();
        self.saved = saved;
        self.playlists = playlists;
        for run in std::mem::take(&mut self.groups) {
            self.drop_group(run);
        }
        self.regroup()
    }

    /// Play a wallpaper folder on screen `name` (None: the first screen). Returns the monitor key it is saved under.
    pub fn load(&mut self, name: Option<&str>, dir: &Path, global_assets: Option<&Path>) -> R<String> {
        let gi = self.target(name)?;
        self.load_group(gi, dir, global_assets)?;
        self.groups[gi].w.paused = false;
        self.groups[gi].playlist = None;
        Ok(self.remember(gi))
    }

    fn unload_group(&mut self, gi: usize) {
        let gpu = self.gpu.as_ref().expect("gpu");
        let run = &mut self.groups[gi];
        run.w.set_paused(false);
        run.w.paused = false;
        kill_web(run, &mut self.wl, &self.screens);
        run.w.drop_sound();
        run.w.renderer.unload(gpu);
        run.w.mouse = false;
        for m in &run.group.members {
            if let Some(sc) = self.screens.get(&m.0) {
                self.wl.set_mouse(&sc.surface, false);
            }
        }
        (run.w.current, run.w.loaded, run.w.stopped, run.w.dirty) = (None, None, false, true);
        run.playlist = None;
        trim();
    }

    pub fn unload(&mut self, name: Option<&str>) -> R<String> {
        let gi = self.target(name)?;
        self.unload_group(gi);
        Ok(self.forget(gi))
    }

    /// Drop what screens.json and playlists.json hold for a group's anchor under its key or its connector-suffixed key.
    fn forget(&mut self, gi: usize) -> String {
        let key = self.groups[gi].group.anchor_key.clone();
        let suffixed = self.infos().into_iter().find(|s| s.id == self.groups[gi].group.members[0].0).map(|s| format!("{} ({})", screens::plain_key(&s), s.name));
        for m in [&mut self.saved, &mut self.playlists] {
            m.remove(&key);
            suffixed.as_ref().map(|k| m.remove(k));
        }
        key
    }

    /// One entry per screen for `status`.
    pub fn status(&self) -> Vec<serde_json::Value> {
        let infos = self.infos();
        let keys = screens::keys(&infos);
        let first = screens::first(&infos);
        let name = |id: u32| infos.iter().find(|s| s.id == id).map(|s| s.name.clone());
        infos
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let mode = screens::lookup(&self.displays, &keys[i], s).cloned();
                let mode = mode.unwrap_or(if Some(i) == first { Mode::Own } else { Mode::Duplicate(first.map(|f| keys[f].clone()).unwrap_or_default()) });
                let (mode, of) = match mode {
                    Mode::Own => ("own", None),
                    Mode::Duplicate(o) => ("duplicate", Some(o)),
                    Mode::Extend(o) => ("extend", Some(o)),
                };
                let g = self.groups.iter().find(|g| g.group.members.iter().any(|m| m.0 == s.id));
                let screen_muted = screens::lookup(&self.muted_screens, &keys[i], s).copied().unwrap_or(false);
                serde_json::json!({
                    "name": s.name,
                    "key": keys[i],
                    "mode": mode,
                    "of": of,
                    "anchor": g.and_then(|g| name(g.group.members[0].0)),
                    "playing": g.and_then(|g| g.w.current.clone()),
                    "playlist": g.and_then(|g| g.playlist.as_ref().map(|p| p.name.clone())),
                    "paused": g.is_some_and(|g| g.w.paused),
                    "vram_paused": self.is_vram_paused(),
                    "muted": g.is_some_and(|g| self.group_muted(&infos, &keys, g)),
                    "screen_muted": screen_muted,
                    "flip": g.is_some_and(|g| g.flipped.contains(&s.id)),
                    "size": s.size,
                    "position": s.pos,
                })
            })
            .collect()
    }

    /// The first screen's wallpaper and size, for older front ends.
    pub fn first(&self) -> (Option<String>, [u32; 2]) {
        let infos = self.infos();
        let Some(f) = screens::first(&infos).map(|i| infos[i].id) else { return (None, [0, 0]) };
        let playing = self.groups.iter().find(|g| g.group.members.iter().any(|m| m.0 == f)).and_then(|g| g.w.current.clone());
        (playing, self.screens.get(&f).map(Screen::extent).unwrap_or_default())
    }

    fn stop_group(&mut self, gi: usize) {
        let gpu = self.gpu.as_ref().expect("gpu");
        let run = &mut self.groups[gi];
        if !run.w.stopped && run.w.current.is_some() {
            kill_web(run, &mut self.wl, &self.screens);
            run.w.drop_sound();
            run.w.renderer.unload(gpu);
            run.w.stopped = true;
            trim();
        }
    }

    fn dispatch(&mut self) -> R<()> {
        self.wl.conn.flush()?;
        if let Some(guard) = self.wl.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.wl.queue.dispatch_pending(&mut self.wl.state)?;
        if std::mem::take(&mut self.wl.state.changed) {
            self.sync_screens()?;
        }
        Ok(())
    }

    /// Handle Wayland events, then run and draw every group. Returns how long the caller may sleep.
    pub fn tick(&mut self, fps: f32) -> R<Duration> {
        self.dispatch()?;
        if self.wl.window_closed() {
            return Ok(Duration::ZERO);
        }
        let Some(gpu) = self.gpu.as_ref() else { return Ok(Duration::from_millis(250)) };
        for (&id, sc) in self.screens.iter_mut() {
            if let Some(size) = self.wl.configured(&sc.surface)
                && [size.0, size.1] != sc.extent()
                && size.0 > 0
                && size.1 > 0
            {
                sc.recreate(gpu, size)?;
                self.groups.iter_mut().filter(|g| g.group.members.iter().any(|m| m.0 == id)).for_each(|g| g.w.dirty = true);
            }
        }
        if std::mem::take(&mut self.wl.state.pointer_moved)
            && let (Some(on), Some(p)) = (self.wl.state.pointer_on, self.wl.state.pointer)
            && let Some(sc) = self.screens.get(&on)
            && let Some(g) = self.groups.iter_mut().find(|g| g.group.members.iter().any(|m| m.0 == on))
            && (!self.window_mode || g.w.mouse)
        {
            let rect = g.group.members.iter().find(|m| m.0 == on).map(|m| m.1).unwrap_or_default();
            let p = if g.group.shared { to_picture_flipped(p, rect, sc.extent(), g.flipped.contains(&on)) } else { p };
            (g.w.renderer.pointer, g.w.renderer.pointer_down) = (Some(p), self.wl.state.pointer_down);
            g.w.dirty |= g.w.renderer.uses_pointer;
        }
        if self.rules.battery != Action::Run && self.battery.0.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
            self.battery = (Some(Instant::now()), crate::ctl::on_battery(Path::new("/sys/class/power_supply")));
        }
        let battery = self.rules.battery != Action::Run && self.battery.1;
        if self.rules.sleep != Action::Run && self.sleep.0.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            let names: Vec<&str> = self
                .wl
                .state
                .outputs
                .iter()
                .filter(|(id, o)| !o.closed && !o.info.name.is_empty() && !self.wl.state.dpms_supported(**id))
                .map(|(_, o)| o.info.name.as_str())
                .collect();
            if !names.is_empty()
                && let Some(map) = crate::ctl::poll_asleep_outputs(&names)
            {
                self.sleep.1 = map;
            }
            self.sleep.0 = Some(Instant::now());
        }
        if self.pause_vram && self.vram_check.is_none_or(|t| t.elapsed() >= VRAM_POLL_INTERVAL) {
            let usage = gpu.vram_usage();
            let next = next_vram_paused(self.vram_paused, usage);
            if next != self.vram_paused {
                self.vram_paused = next;
                match (next, usage) {
                    (true, Some(u)) => eprintln!(
                        "rust-lwpe: warning: VRAM exhausted ({} / {} MiB); pausing wallpapers until memory frees up",
                        u.used_bytes / MIB,
                        u.budget_bytes / MIB
                    ),
                    (false, Some(u)) => eprintln!(
                        "rust-lwpe: VRAM recovered ({} / {} MiB); resuming wallpapers",
                        u.used_bytes / MIB,
                        u.budget_bytes / MIB
                    ),
                    (true, None) => eprintln!("rust-lwpe: warning: VRAM exhausted; pausing wallpapers until memory frees up"),
                    (false, None) => eprintln!("rust-lwpe: VRAM recovered; resuming wallpapers"),
                }
            }
            self.vram_check = Some(Instant::now());
        }
        let loud = self.listener.as_ref().and_then(|l| l.loud());
        let mut sleep = Duration::from_millis(250);
        for gi in 0..self.groups.len() {
            let action = self.groups[gi]
                .group
                .members
                .iter()
                .map(|m| {
                    let asleep = self.rules.sleep != Action::Run
                        && if self.wl.state.dpms_supported(m.0) {
                            self.wl.state.asleep(m.0)
                        } else {
                            self.wl.state.outputs.get(&m.0).is_some_and(|o| self.sleep.1.get(&o.info.name).copied().unwrap_or(false))
                        };
                    let on = self.playback_each.then_some(m.0);
                    crate::ctl::action_with_apps(self.rules, &self.application_rules, self.wl.state.windows(on), loud, battery, asleep)
                })
                .min()
                .unwrap_or(Action::Run);
            sleep = sleep.min(self.tick_group(gi, action, fps)?);
        }
        Ok(sleep)
    }

    fn tick_group(&mut self, gi: usize, action: Action, fps: f32) -> R<Duration> {
        let idle = Duration::from_millis(250);
        let vram_paused = self.pause_vram && self.vram_paused;
        let infos = self.infos();
        let ks = screens::keys(&infos);
        let base_muted = self.group_muted(&infos, &ks, &self.groups[gi]);
        let w = &mut self.groups[gi].w;
        let effective = effective_action(action, w.paused, vram_paused);
        let group_muted = base_muted || effective >= Action::Mute;
        if let Some(ch) = w.web.first_mut()
            && group_muted != w.web_muted
        {
            crate::web::set_muted(ch, group_muted);
            w.web_muted = group_muted;
        }
        let fading = w.update_sound(group_muted, self.audio_output_device.as_deref());
        if effective >= Action::Pause {
            match (fading, effective) {
                (true, _) => {}
                (_, Action::Stop) => self.stop_group(gi),
                _ => w.set_paused(true),
            }
            return Ok(idle);
        }
        w.set_paused(false);
        if let Some(p) = &self.groups[gi].playlist {
            let day = if p.list.daytime { playlist::today() } else { 0.0 };
            if p.list.due(p.at, p.since.elapsed().as_secs(), day) {
                self.advance(gi, day);
            }
        }
        let w = &mut self.groups[gi].w;
        if w.stopped
            && let Some((dir, assets)) = w.loaded.clone()
            && let Err(e) = self.load_group(gi, &dir, assets.as_deref())
        {
            eprintln!("rust-lwpe: could not restart {}: {e}", dir.display());
            self.groups[gi].w.stopped = false;
        }
        let w = &mut self.groups[gi].w;
        if !w.web.is_empty() {
            w.web.retain_mut(|ch| match ch.try_wait() {
                Ok(Some(st)) => {
                    eprintln!("rust-lwpe: web helper exited unexpectedly ({st})");
                    false
                }
                _ => true,
            });
            return Ok(idle);
        }
        let animated = w.renderer.animated;
        let ready = self.groups[gi].group.members.iter().any(|m| self.screens.get(&m.0).is_some_and(|sc| self.wl.frame_done(&sc.surface)));
        let w = &mut self.groups[gi].w;
        if (animated || w.dirty) && ready {
            let now = Instant::now();
            let dt = match test_time() {
                Some(end) => fixed_step(w.clock, end),
                None => (now - w.last).as_secs_f32().min(0.25),
            };
            w.clock += dt;
            w.last = now;
            if animated {
                let gpu = self.gpu.as_ref().expect("gpu");
                w.renderer.update(gpu, dt * w.rate);
            }
            self.draw(gi)?;
            let w = &mut self.groups[gi].w;
            w.sync_sound();
            w.dirty = false;
        }
        Ok(if animated { Duration::from_secs_f32(1.0 / fps.max(1.0)) } else { idle })
    }

    fn draw(&mut self, gi: usize) -> R<()> {
        let gpu = self.gpu.as_ref().expect("gpu");
        let d = &gpu.device;
        let run = &mut self.groups[gi];
        let Some(anchor) = self.screens.get(&run.group.members[0].0) else { return Ok(()) };
        let time = if test_time().is_some() { run.w.clock } else { run.w.start.elapsed().as_secs_f32() } * run.w.rate;
        unsafe {
            d.wait_for_fences(&[anchor.fence], true, u64::MAX)?;
            let mut targets = Vec::new();
            let acquire = |sc: &Screen| match gpu.swap_fn.acquire_next_image(sc.sc.swapchain, u64::MAX, sc.acquired, vk::Fence::null()) {
                Ok((i, _)) => Some(i),
                Err(e) => {
                    if e != vk::Result::ERROR_OUT_OF_DATE_KHR {
                        eprintln!("rust-lwpe: acquire failed: {e}");
                    }
                    None
                }
            };
            match &run.picture {
                None => match acquire(anchor) {
                    Some(i) => targets.push((anchor, i)),
                    None => return Ok(()),
                },
                Some(_) => {
                    for &(id, _) in &run.group.members {
                        if let Some(sc) = self.screens.get(&id).filter(|sc| self.wl.frame_done(&sc.surface))
                            && let Some(i) = acquire(sc)
                        {
                            targets.push((sc, i));
                        }
                    }
                }
            }
            d.reset_fences(&[anchor.fence])?;
            d.reset_command_buffer(anchor.cb, vk::CommandBufferResetFlags::empty())?;
            d.begin_command_buffer(anchor.cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
            match &run.picture {
                None => {
                    let (sc, i) = (targets[0].0, targets[0].1 as usize);
                    run.w.renderer.record(gpu, anchor.cb, sc.sc.images[i], sc.sc.views[i], sc.sc.extent, time);
                }
                Some(pic) => {
                    run.w.renderer.record(gpu, anchor.cb, pic.image, pic.rt_view, vk::Extent2D { width: pic.width, height: pic.height }, time);
                    for &(sc, i) in &targets {
                        let rect = run.group.members.iter().find(|m| m.0 == sc.surface.id).map(|m| m.1).unwrap_or_default();
                        crate::vk::blit_to_swapchain(d, anchor.cb, pic.image, rect, sc.sc.images[i as usize], sc.sc.extent, run.flipped.contains(&sc.surface.id));
                    }
                }
            }
            d.end_command_buffer(anchor.cb)?;
            let waits: Vec<_> = targets.iter().map(|t| t.0.acquired).collect();
            let stage = if run.picture.is_some() { vk::PipelineStageFlags::TRANSFER } else { vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT };
            let stages = vec![stage; waits.len()];
            let sigs: Vec<_> = targets.iter().map(|t| t.0.rendered[t.1 as usize]).collect();
            let cbs = [anchor.cb];
            d.queue_submit(gpu.queue, &[vk::SubmitInfo::default().wait_semaphores(&waits).wait_dst_stage_mask(&stages).command_buffers(&cbs).signal_semaphores(&sigs)], anchor.fence)?;
            for (sc, _) in &targets {
                self.wl.request_frame(&sc.surface);
            }
            if !targets.is_empty() {
                let scs: Vec<_> = targets.iter().map(|t| t.0.sc.swapchain).collect();
                let idxs: Vec<_> = targets.iter().map(|t| t.1).collect();
                match gpu.swap_fn.queue_present(gpu.queue, &vk::PresentInfoKHR::default().wait_semaphores(&sigs).swapchains(&scs).image_indices(&idxs)) {
                    Ok(_) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) | Err(vk::Result::SUBOPTIMAL_KHR) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            // A swapchain image the compositor hasn't released yet stays ours; wait here so the
            // command buffer and acquire semaphores are free for the next frame.
            d.wait_for_fences(&[anchor.fence], true, u64::MAX)?;
        }
        Ok(())
    }
}

fn kill_web(run: &mut GroupRun, wl: &mut Wl, screens: &HashMap<u32, Screen>) {
    if run.w.web.is_empty() {
        return;
    }
    for mut child in run.w.web.drain(..) {
        let _ = child.kill();
        let _ = child.wait();
    }
    for m in &run.group.members {
        if let Some(sc) = screens.get(&m.0).filter(|sc| wl.state.outputs.get(&sc.surface.id).is_some_and(|o| !o.closed)) {
            let _ = wl.show(&sc.surface);
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(gpu) = self.gpu.as_ref() {
            for run in &mut self.groups {
                run.w.set_paused(false);
                kill_web(run, &mut self.wl, &self.screens);
                run.w.renderer.unload(gpu);
            }
            for (_, sc) in self.screens.drain() {
                sc.destroy(gpu, &mut self.wl);
            }
        } else {
            for (_, sc) in self.screens.drain() {
                self.wl.destroy(sc.surface);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(pid: i32) -> char {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap().rsplit(')').next().unwrap().trim().chars().next().unwrap()
    }

    fn scr(id: u32, name: &str, x: i32) -> ScreenInfo {
        ScreenInfo { id, name: name.into(), make: "Acme".into(), model: name.into(), pos: [x, 0], size: [1920, 1080] }
    }

    #[test]
    fn test_clock_steps_to_the_end_and_holds() {
        let (mut clock, mut steps) = (0.0, 0);
        while fixed_step(clock, 0.1) > 0.0 {
            clock += fixed_step(clock, 0.1);
            steps += 1;
        }
        assert!((clock - 0.1f32).abs() < 1e-6 && steps == 3, "{clock} {steps}");
        assert_eq!(fixed_step(5.0, 5.0), 0.0);
    }

    #[test]
    fn commands_go_to_the_first_screen_or_a_named_anchor() {
        let infos = [scr(7, "DP-1", 1920), scr(3, "eDP-1", 0), scr(9, "HDMI-A-1", 3840)];
        let groups = [
            Group { anchor_key: "Acme eDP-1".into(), members: vec![(3, [0.0; 4]), (7, [0.0; 4])], picture: [1920, 1080], shared: true },
            Group { anchor_key: "Acme HDMI-A-1".into(), members: vec![(9, [0.0; 4])], picture: [1920, 1080], shared: false },
        ];
        assert_eq!(target(&infos, &groups, None), Ok(0));
        assert_eq!(target(&infos, &groups, Some("HDMI-A-1")), Ok(1));
        assert_eq!(target(&infos, &groups, Some("DP-1")), Err("screen DP-1 follows eDP-1; set it to Own in Displays".into()));
        assert_eq!(target(&infos, &groups, Some("DP-9")), Err(r#"screen DP-9 not connected (have ["DP-1", "eDP-1", "HDMI-A-1"])"#.into()));
        assert_eq!(target(&[], &[], None), Err("no screens connected".into()));
    }

    #[test]
    fn the_pointer_maps_into_the_members_slice_of_the_picture() {
        assert_eq!(to_picture([100.0, 50.0], [1920.0, 0.0, 2560.0, 1440.0], [2560, 1440]), [2020.0, 50.0]);
        assert_eq!(to_picture([960.0, 540.0], [0.0, 135.0, 1920.0, 810.0], [2560, 1080]), [720.0, 540.0]);
    }

    #[test]
    fn freezing_stops_every_descendant_and_thawing_resumes_them() {
        let mut sh = std::process::Command::new("sh").args(["-c", "sh -c 'sleep 30 & wait' & wait"]).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let pids = descendants(sh.id() as i32);
        assert_eq!(pids.len(), 2);
        signal_all(&pids, SIGSTOP);
        std::thread::sleep(Duration::from_millis(100));
        assert!(pids.iter().all(|&p| state(p) == 'T'));
        signal_all(&pids, SIGCONT);
        std::thread::sleep(Duration::from_millis(100));
        assert!(pids.iter().all(|&p| state(p) != 'T'));
        signal_all(&pids, 9);
        let _ = sh.wait();
    }

    #[test]
    fn freezing_one_list_leaves_other_processes_running() {
        let mut a = std::process::Command::new("sh").args(["-c", "sleep 30 & wait"]).spawn().unwrap();
        let mut b = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let frozen = freeze(&[a.id() as i32], true);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(frozen.len(), 2);
        assert!(frozen.iter().all(|&p| state(p) == 'T'));
        assert_ne!(state(b.id() as i32), 'T');
        freeze(&frozen, false);
        std::thread::sleep(Duration::from_millis(100));
        assert!(frozen.iter().all(|&p| state(p) != 'T'));
        signal_all(&frozen, 9);
        let _ = b.kill();
        let _ = (a.wait(), b.wait());
    }

    #[test]
    fn effective_action_respects_manual_and_vram_pause() {
        assert_eq!(effective_action(Action::Run, false, false), Action::Run);
        assert_eq!(effective_action(Action::Mute, false, false), Action::Mute);
        assert_eq!(effective_action(Action::Pause, false, false), Action::Pause);
        assert_eq!(effective_action(Action::Stop, false, false), Action::Stop);
        assert_eq!(effective_action(Action::Run, true, false), Action::Pause);
        assert_eq!(effective_action(Action::Mute, true, false), Action::Pause);
        assert_eq!(effective_action(Action::Pause, true, false), Action::Pause);
        assert_eq!(effective_action(Action::Stop, true, false), Action::Stop);
        assert_eq!(effective_action(Action::Run, false, true), Action::Pause);
        assert_eq!(effective_action(Action::Mute, false, true), Action::Pause);
        assert_eq!(effective_action(Action::Pause, false, true), Action::Pause);
        assert_eq!(effective_action(Action::Stop, false, true), Action::Stop);
    }

    #[test]
    fn vram_hysteresis_handles_enter_exit_and_edge_cases() {
        use crate::vk::VramUsage;
        let u = |used_mib: u64, budget_mib: u64| {
            Some(VramUsage { used_bytes: used_mib * MIB, budget_bytes: budget_mib * MIB })
        };

        // Missing or zero budget never pauses falsely and preserves paused state.
        assert!(!next_vram_paused(false, None));
        assert!(next_vram_paused(true, None));
        assert!(!next_vram_paused(false, u(0, 0)));
        assert!(!next_vram_paused(false, u(500, 0)));
        assert!(next_vram_paused(true, u(0, 0)));

        // Large GPU (10000 MiB): percentage rule triggers at 95%, resumes at <= 85%.
        assert!(!next_vram_paused(false, u(9499, 10_000)));
        assert!(next_vram_paused(false, u(9500, 10_000)));
        assert!(next_vram_paused(true, u(8501, 10_000)));
        assert!(!next_vram_paused(true, u(8500, 10_000)));

        // Over-budget readings enter and stay paused safely.
        assert!(next_vram_paused(false, u(10_500, 10_000)));
        assert!(next_vram_paused(true, u(10_500, 10_000)));

        // Small GPU (2048 MiB): remaining < 256 MiB triggers even below 95%.
        assert!(!next_vram_paused(false, u(1792, 2048))); // 256 MiB free (87.5% used)
        assert!(next_vram_paused(false, u(1793, 2048)));  // 255 MiB free (< 256 MiB)

        // Recovery requires BOTH <= 85% AND >= 512 MiB free.
        assert!(next_vram_paused(true, u(1600, 2048)));   // 78.1% used, but only 448 MiB free
        assert!(next_vram_paused(true, u(1537, 2048)));   // 511 MiB free
        assert!(!next_vram_paused(true, u(1536, 2048)));  // 75.0% used and 512 MiB free

        // Tiny budget (<= 512 MiB) can still recover once usage drops to <= 85%.
        assert!(next_vram_paused(true, u(436, 512)));
        assert!(!next_vram_paused(true, u(435, 512)));

        // Huge u64 values do not overflow percentage arithmetic.
        let huge = Some(VramUsage { used_bytes: u64::MAX / 2, budget_bytes: u64::MAX });
        assert!(!next_vram_paused(false, huge));
        let full = Some(VramUsage { used_bytes: u64::MAX, budget_bytes: u64::MAX });
        assert!(next_vram_paused(false, full));
    }

    #[test]
    fn next_item_cycles_and_wraps_around_library() {
        let ids: Vec<String> = ["100", "200", "300"].into_iter().map(String::from).collect();
        assert_eq!(next_item(&ids, None), Some("100"));
        assert_eq!(next_item(&ids, Some("100")), Some("200"));
        assert_eq!(next_item(&ids, Some("300")), Some("100"));
        assert_eq!(next_item(&ids, Some("999")), Some("100"));
        assert_eq!(next_item(&[], None), None);
        assert_eq!(next_item(&["100".into()], Some("100")), Some("100"));
    }

    #[test]
    fn pause_state_tracks_global_and_per_screen_toggles() {
        let mut s = [false, false];
        assert!(apply_pause(&mut s, None, crate::ctl::Switch::Toggle));
        assert_eq!(s, [true, true]);
        assert!(!apply_pause(&mut s, Some(1), crate::ctl::Switch::Toggle));
        assert_eq!(s, [true, false]);
        assert!(apply_pause(&mut s, None, crate::ctl::Switch::Toggle));
        assert_eq!(s, [true, true]);
        assert!(!apply_pause(&mut s, None, crate::ctl::Switch::Toggle));
        assert_eq!(s, [false, false]);
        assert!(apply_pause(&mut s, Some(0), crate::ctl::Switch::On));
        assert_eq!(s, [true, false]);
        assert!(!apply_pause(&mut s, None, crate::ctl::Switch::Off));
        assert_eq!(s, [false, false]);
    }

    #[test]
    fn mute_state_tracks_global_and_per_screen_toggles() {
        let (mut global, mut per) = (true, [false]);
        assert!(!apply_mute(&mut global, &mut per, None, crate::ctl::Switch::Toggle));
        assert_eq!((global, per), (false, [false]));
        assert!(apply_mute(&mut global, &mut per, None, crate::ctl::Switch::Toggle));
        assert_eq!((global, per), (true, [false]));

        let (mut global, mut per) = (false, [false, false]);
        assert!(apply_mute(&mut global, &mut per, Some(0), crate::ctl::Switch::Toggle));
        assert_eq!((global, per), (false, [true, false]));
        assert!(!apply_mute(&mut global, &mut per, Some(0), crate::ctl::Switch::Toggle));
        assert_eq!((global, per), (false, [false, false]));

        let (mut global, mut per) = (true, [false, false]);
        assert!(!apply_mute(&mut global, &mut per, Some(0), crate::ctl::Switch::Toggle));
        assert_eq!((global, per), (false, [false, true]));
        assert!(apply_mute(&mut global, &mut per, None, crate::ctl::Switch::Toggle));
        assert_eq!((global, per), (true, [false, true]));
        assert!(!apply_mute(&mut global, &mut per, None, crate::ctl::Switch::Toggle));
        assert_eq!((global, per), (false, [false, false]));

        assert!(apply_mute(&mut global, &mut per, Some(1), crate::ctl::Switch::On));
        assert_eq!((global, per), (false, [false, true]));
        assert!(!apply_mute(&mut global, &mut per, Some(1), crate::ctl::Switch::Off));
        assert_eq!((global, per), (false, [false, false]));
    }

    #[test]
    fn group_mute_silences_when_global_anchor_or_all_members_are_muted() {
        assert!(!group_is_muted(false, false, &[false, false]));
        assert!(group_is_muted(true, false, &[false, false]));
        assert!(group_is_muted(false, true, &[true, false]));
        // Muting only a clone does not silence the shared anchor's audio.
        assert!(!group_is_muted(false, false, &[false, true]));
        assert!(group_is_muted(false, false, &[true, true]));
        assert!(group_is_muted(false, true, &[]));
        assert!(!group_is_muted(false, false, &[]));
    }

    #[test]
    fn flipped_clone_maps_pointer_x_mirrored_into_picture() {
        assert_eq!(to_picture_flipped([100.0, 50.0], [0.0, 0.0, 1920.0, 1080.0], [1920, 1080], false), [100.0, 50.0]);
        assert_eq!(to_picture_flipped([100.0, 50.0], [0.0, 0.0, 1920.0, 1080.0], [1920, 1080], true), [1820.0, 50.0]);
        assert_eq!(to_picture_flipped([960.0, 540.0], [1920.0, 0.0, 1920.0, 1080.0], [1920, 1080], true), [2880.0, 540.0]);
    }
}
