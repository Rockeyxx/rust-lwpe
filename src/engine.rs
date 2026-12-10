//! One output, one wallpaper: Wayland layer + Vulkan swapchain + renderer + frame pacing.

use crate::render::Renderer;
use crate::scene::{self, Assets};
use crate::ctl::{Action, Rules};
use crate::script::SoundCmd;
use crate::vk::{Gpu, R, Swapchain};
use crate::wl::{LayerLevel, Surface, Wl};
use ash::vk;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SIGCONT: i32 = 18;
const SIGSTOP: i32 = 19;

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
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

pub struct Engine {
    wl: Wl,
    screen: Surface,
    gpu: Gpu,
    surface: vk::SurfaceKHR,
    sc: Swapchain,
    renderer: Renderer,
    cb: vk::CommandBuffer,
    fence: vk::Fence,
    acquired: vk::Semaphore,
    rendered: Vec<vk::Semaphore>,
    start: Instant,
    last: Instant,
    dirty: bool,
    output: Option<String>,
    layer_level: LayerLevel,
    fps: f32,
    web_child: Option<std::process::Child>,
    web_muted: bool,
    muted: bool,
    rules: Rules,
    volume: f32,
    rate: f32,
    paused_at: Option<Instant>,
    frozen: Vec<i32>,
    loaded: Option<(PathBuf, Option<PathBuf>)>,
    stopped: bool,
    tracks: Vec<crate::sound::Track>,
    sound: Option<crate::sound::Player>,
    sound_on: HashMap<i64, Option<f32>>,
    listener: Option<crate::sound::Listener>,
    battery: (Option<Instant>, bool),
    pub current: Option<String>,
}

impl Engine {
    pub fn new(output: Option<&str>, layer_level: LayerLevel) -> R<Self> {
        let mut wl = Wl::connect(layer_level)?;
        let id = wl.pick(output)?;
        let screen = wl.surface(id)?.ok_or("layer surface closed by compositor")?;
        let (w, h) = wl.configured(&screen).unwrap();
        let (gpu, surface) = Gpu::new(wl.display_ptr(), screen.ptr())?;
        eprintln!("rust-lwpe: gpu {} ({}) surface {w}x{h}", gpu.name, layer_level.as_str());
        let sc = Swapchain::new(&gpu, surface, w, h)?;
        let renderer = Renderer::new(&gpu, sc.format)?;
        let d = &gpu.device;
        unsafe {
            let cb = d.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(gpu.pool).command_buffer_count(1))?[0];
            let fence = d.create_fence(&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED), None)?;
            let acquired = d.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
            let rendered = sc.images.iter().map(|_| d.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)).collect::<Result<_, _>>()?;
            Ok(Engine {
                wl,
                screen,
                gpu,
                surface,
                sc,
                renderer,
                cb,
                fence,
                acquired,
                rendered,
                start: Instant::now(),
                last: Instant::now(),
                dirty: true,
                output: output.map(str::to_string),
                layer_level,
                fps: 30.0,
                web_child: None,
                web_muted: false,
                muted: true,
                volume: 0.5,
                rate: 1.0,
                rules: Rules { focused: Action::Run, maximized: Action::Run, fullscreen: Action::Run, audio: Action::Run, battery: Action::Run },
                paused_at: None,
                frozen: Vec::new(),
                loaded: None,
                stopped: false,
                tracks: Vec::new(),
                sound: None,
                sound_on: HashMap::new(),
                listener: None,
                battery: (None, false),
                current: None,
            })
        }
    }

    pub fn set_fps(&mut self, fps: f32) {
        self.fps = fps;
    }

    pub fn set_sound(&mut self, muted: bool, rules: Rules) {
        (self.muted, self.rules) = (muted, rules);
        let listen = rules.audio > Action::Mute || (rules.audio == Action::Mute && !muted);
        self.listener = listen.then(crate::sound::Listener::start);
    }

    fn stop(&mut self) {
        if !self.stopped && self.current.is_some() {
            self.kill_web();
            self.drop_sound();
            self.renderer.unload(&self.gpu);
            self.stopped = true;
        }
    }

    fn pids(&self) -> Vec<i32> {
        let web = self.web_child.iter().map(|c| c.id() as i32);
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

    fn update_sound(&mut self, mute: bool) -> bool {
        if self.sound.is_none() {
            self.sound = crate::sound::Player::start(&self.tracks, self.volume, &self.sound_on);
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

    fn kill_web(&mut self) {
        if let Some(mut child) = self.web_child.take() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = self.wl.show(&self.screen);
        }
    }

    /// Load a wallpaper folder (Workshop item). Textures go to the GPU; CPU copies are dropped.
    pub fn screen(&self) -> [u32; 2] {
        [self.sc.extent.width, self.sc.extent.height]
    }

    pub fn load(&mut self, dir: &Path, global_assets: Option<&Path>) -> R<()> {
        let t0 = Instant::now();
        self.set_paused(false);
        self.kill_web();
        self.drop_sound();
        let (kind, file, _) = crate::ctl::project_meta(dir);
        let content = crate::ctl::content_dir(dir);
        let overrides = crate::ctl::load_wallpaper_props(dir);
        self.volume = crate::ctl::volume(&overrides);
        self.rate = crate::ctl::rate(&overrides);
        (self.renderer.scaling, self.renderer.edge, self.renderer.align) = crate::ctl::scaling(&overrides);
        self.renderer.grade = crate::ctl::grade(&overrides, global_assets);
        self.wl.set_mouse(&self.screen, kind != "video" && kind != "web" && crate::ctl::mouse(&overrides));
        let custom = crate::ctl::custom_sound(&overrides);
        match kind.as_str() {
            "video" => {
                let path = content.join(&file);
                if !path.is_file() {
                    return Err(format!("video file missing: {}", path.display()).into());
                }
                self.renderer.load_video(&self.gpu, &path, self.fps)?;
                self.renderer.load_grade(&self.gpu)?;
                if !self.muted {
                    self.tracks = crate::sound::video_track(&path);
                }
                eprintln!("rust-lwpe: loaded video {} ({file}) in {:?}", dir.display(), t0.elapsed());
                self.dirty = true;
            }
            "web" => {
                let path = content.join(&file);
                if !path.is_file() {
                    return Err(format!("web file missing: {}", path.display()).into());
                }
                self.renderer.unload(&self.gpu);
                self.wl.hide(&self.screen);
                let id = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let props_file = crate::shader::cache_dir("web").map(|d| d.join(format!("{id}.json"))).filter(|f| {
                    !overrides.is_empty() && std::fs::create_dir_all(f.parent().unwrap_or(f)).is_ok() && std::fs::write(f, serde_json::to_vec(&overrides).unwrap_or_default()).is_ok()
                });
                self.web_muted = false;
                self.web_child = Some(crate::web::spawn(&path, self.output.as_deref(), self.layer_level, props_file.as_deref(), if custom.is_some() { 0.0 } else { self.volume }, &self.renderer.grade)?);
                eprintln!("rust-lwpe: loaded web {} ({file}) in {:?}", dir.display(), t0.elapsed());
                self.dirty = false;
            }
            _ => {
                let assets = Assets::open(&content, global_assets.map(Path::to_owned))?;
                let sc = scene::load_with_props(&assets, &overrides)?;
                let out = [self.sc.extent.width as f32, self.sc.extent.height as f32];
                self.renderer.load(&self.gpu, &sc, &assets, out, self.fps)?;
                self.renderer.load_grade(&self.gpu)?;
                if !self.muted {
                    self.tracks = crate::sound::tracks(&sc.sounds, &assets);
                }
                for n in &self.renderer.notes {
                    eprintln!("rust-lwpe: {n}");
                }
                eprintln!("rust-lwpe: loaded {} ({} layers) in {:?}", dir.display(), sc.layers.len(), t0.elapsed());
                self.dirty = true;
            }
        }
        if let Some(path) = custom.filter(|_| !self.muted) {
            self.tracks = crate::sound::video_track(&path);
        }
        self.start = Instant::now();
        self.last = self.start;
        self.current = Some(dir.file_name().unwrap_or_default().to_string_lossy().into_owned());
        self.loaded = Some((dir.to_owned(), global_assets.map(Path::to_owned)));
        self.stopped = false;
        Ok(())
    }

    pub fn unload(&mut self) {
        self.set_paused(false);
        self.kill_web();
        self.drop_sound();
        self.renderer.unload(&self.gpu);
        self.wl.set_mouse(&self.screen, false);
        self.current = None;
        self.stopped = false;
        self.dirty = true;
    }

    /// Handle Wayland events and draw if needed. Returns how long the caller may sleep,
    /// or None when the compositor closed the surface.
    pub fn tick(&mut self, fps: f32) -> R<Option<Duration>> {
        self.wl.conn.flush()?;
        if let Some(guard) = self.wl.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.wl.queue.dispatch_pending(&mut self.wl.state)?;
        if self.wl.state.outputs.get(&self.screen.id).is_none_or(|o| o.closed) {
            return Ok(None);
        }
        if std::mem::take(&mut self.wl.state.pointer_moved) {
            (self.renderer.pointer, self.renderer.pointer_down) = (self.wl.state.pointer, self.wl.state.pointer_down);
            self.dirty |= self.renderer.uses_pointer;
        }
        if let Some((w, h)) = self.wl.configured(&self.screen)
            && (w, h) != (self.sc.extent.width, self.sc.extent.height)
            && w > 0
        {
            self.recreate()?;
        }
        if self.rules.battery != Action::Run && self.battery.0.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
            self.battery = (Some(Instant::now()), crate::ctl::on_battery(std::path::Path::new("/sys/class/power_supply")));
        }
        let battery = self.rules.battery != Action::Run && self.battery.1;
        let action = crate::ctl::action(self.rules, self.wl.state.window(None), self.listener.as_ref().and_then(|l| l.loud()), battery);
        let web_muted = self.muted || action >= Action::Mute;
        if let Some(ch) = self.web_child.as_mut()
            && web_muted != self.web_muted
        {
            crate::web::set_muted(ch, web_muted);
            self.web_muted = web_muted;
        }
        let fading = self.update_sound(action >= Action::Mute);
        if action >= Action::Pause {
            match (fading, action) {
                (true, _) => {}
                (_, Action::Stop) => self.stop(),
                _ => self.set_paused(true),
            }
            return Ok(Some(Duration::from_millis(250)));
        }
        self.set_paused(false);
        if self.stopped
            && let Some((dir, assets)) = self.loaded.clone()
            && let Err(e) = self.load(&dir, assets.as_deref())
        {
            eprintln!("rust-lwpe: could not restart {}: {e}", dir.display());
            self.stopped = false;
        }
        let frame = Duration::from_secs_f32(1.0 / fps.max(1.0));
        if let Some(ref mut ch) = self.web_child {
            if let Ok(Some(st)) = ch.try_wait() {
                eprintln!("rust-lwpe: web helper exited unexpectedly ({st})");
                self.web_child = None;
            }
            return Ok(Some(Duration::from_millis(250)));
        }
        let animated = self.renderer.animated;
        if (animated || self.dirty) && self.wl.frame_done(&self.screen) {
            let now = Instant::now();
            let dt = (now - self.last).as_secs_f32().min(0.25);
            self.last = now;
            if animated {
                self.renderer.update(dt * self.rate);
            }
            self.draw()?;
            self.sync_sound();
            self.dirty = false;
        }
        Ok(Some(if animated { frame } else { Duration::from_millis(250) }))
    }

    fn recreate(&mut self) -> R<()> {
        unsafe { self.gpu.device.device_wait_idle()? };
        self.sc.destroy(&self.gpu);
        let (w, h) = self.wl.configured(&self.screen).unwrap();
        self.sc = Swapchain::new(&self.gpu, self.surface, w, h)?;
        self.dirty = true;
        Ok(())
    }

    fn draw(&mut self) -> R<()> {
        let d = &self.gpu.device;
        unsafe {
            d.wait_for_fences(&[self.fence], true, u64::MAX)?;
            let idx = match self.gpu.swap_fn.acquire_next_image(self.sc.swapchain, u64::MAX, self.acquired, vk::Fence::null()) {
                Ok((i, _)) => i,
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => return self.recreate(),
                Err(e) => return Err(e.into()),
            };
            d.reset_fences(&[self.fence])?;
            d.reset_command_buffer(self.cb, vk::CommandBufferResetFlags::empty())?;
            d.begin_command_buffer(self.cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
            let i = idx as usize;
            self.renderer.record(&self.gpu, self.cb, self.sc.images[i], self.sc.views[i], self.sc.extent, self.start.elapsed().as_secs_f32() * self.rate);
            d.end_command_buffer(self.cb)?;
            let (waits, stages, cbs, sigs) = ([self.acquired], [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT], [self.cb], [self.rendered[i]]);
            d.queue_submit(
                self.gpu.queue,
                &[vk::SubmitInfo::default().wait_semaphores(&waits).wait_dst_stage_mask(&stages).command_buffers(&cbs).signal_semaphores(&sigs)],
                self.fence,
            )?;
            self.wl.request_frame(&self.screen);
            let (scs, idxs) = ([self.sc.swapchain], [idx]);
            match self.gpu.swap_fn.queue_present(self.gpu.queue, &vk::PresentInfoKHR::default().wait_semaphores(&sigs).swapchains(&scs).image_indices(&idxs)) {
                Ok(_) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) | Err(vk::Result::SUBOPTIMAL_KHR) => {}
                Err(e) => return Err(e.into()),
            }
            // A swapchain image the compositor hasn't released yet stays ours; wait here so the
            // single command buffer and acquire semaphore are free for the next frame.
            d.wait_for_fences(&[self.fence], true, u64::MAX)?;
        }
        Ok(())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.set_paused(false);
        self.kill_web();
        self.renderer.unload(&self.gpu);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(pid: i32) -> char {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap().rsplit(')').next().unwrap().trim().chars().next().unwrap()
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
}
