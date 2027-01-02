//! Every screen on one Wayland connection and one Vulkan device; each group of screens shows one wallpaper.

use crate::render::Renderer;
use crate::scene::{self, Assets};
use crate::ctl::{Action, ApplicationRule, LoadTarget, RuleAction, Rules};
use crate::playlist::{self, DayNightPeriod, DayNightSource, Playlist};
use crate::script::SoundCmd;
use crate::screens::{self, Group, Mode, Region, ScreenInfo};
use crate::split::{self, Edit, Renumber, Split, Target};
use crate::tex::TextureResolution;
use crate::vk::{Gpu, Msaa, R, Swapchain, Texture, VramUsage};
use crate::wl::{LayerLevel, Surface, Wl};
use ash::vk;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

const SIGCONT: i32 = 18;
const SIGSTOP: i32 = 19;
const VRAM_POLL_INTERVAL: Duration = Duration::from_secs(2);
const MIB: u64 = 1024 * 1024;
const VRAM_PAUSE_USED_PCT: u64 = 95;
const VRAM_RESUME_USED_PCT: u64 = 85;
const VRAM_PAUSE_MIN_FREE_BYTES: u64 = 256 * MIB;
const VRAM_RESUME_MIN_FREE_BYTES: u64 = 512 * MIB;
/// Polls in a row below the resume limits before wallpapers are loaded without knowing they fit (10 s).
const VRAM_RETRY_POLLS: u32 = 5;
/// The longest wait between such retries while they keep running out (about 21 minutes).
const VRAM_MAX_RETRY_POLLS: u32 = 640;
/// Running out within this many polls of loading (1 minute) is the same shortage: no new notification.
const VRAM_SETTLED_POLLS: u32 = 30;
const THEME_POLL_INTERVAL: Duration = Duration::from_secs(15);
const DAYNIGHT_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const PROC_POLL_INTERVAL: Duration = Duration::from_secs(2);
const SWAPCHAIN_BACKOFF_INITIAL: Duration = Duration::from_millis(250);
const SWAPCHAIN_BACKOFF_MAX: Duration = Duration::from_secs(10);

/// Per-screen bounded exponential backoff after swapchain recreation fails.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
struct SwapchainBackoff {
    delay: Duration,
    next_retry: Option<Instant>,
}

impl SwapchainBackoff {
    fn record_failure(&mut self, now: Instant) -> Duration {
        self.delay = if self.delay.is_zero() {
            SWAPCHAIN_BACKOFF_INITIAL
        } else {
            self.delay.saturating_mul(2).min(SWAPCHAIN_BACKOFF_MAX)
        };
        self.next_retry = Some(now + self.delay);
        self.delay
    }

    fn reset(&mut self) {
        self.delay = Duration::ZERO;
        self.next_retry = None;
    }

    fn can_retry(&self, now: Instant) -> bool {
        self.next_retry.is_none_or(|deadline| now >= deadline)
    }

    fn remaining(&self, now: Instant) -> Option<Duration> {
        self.next_retry.map(|deadline| deadline.saturating_duration_since(now))
    }

    fn is_active(&self) -> bool {
        self.next_retry.is_some()
    }
}

/// Fatal Vulkan errors that cannot be recovered by retrying swapchain creation on the same
/// device/surface (`ERROR_SURFACE_LOST_KHR` during swapchain creation means `vk_surface` is dead;
/// propagating it exits `tick()` so systemd restarts cleanly, matching `main`).
fn is_fatal_swapchain_error(err: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        err.downcast_ref::<vk::Result>(),
        Some(&vk::Result::ERROR_DEVICE_LOST | &vk::Result::ERROR_SURFACE_LOST_KHR)
    )
}

fn should_poll_procs(has_running_rule: bool, last_poll: Option<Instant>, now: Instant) -> bool {
    has_running_rule && last_poll.is_none_or(|t| now.saturating_duration_since(t) >= PROC_POLL_INTERVAL)
}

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
    /// Active item index in `list.items`, or `None` when a `daynight` playlist is armed in an empty half.
    at: Option<usize>,
    since: Instant,
    /// The day or night group a `daynight` playlist is on.
    period: DayNightPeriod,
    /// When a `daynight` playlist last looked for a change between day and night.
    checked: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DaylightStep {
    /// Period did not change, or the active item already belongs to the new group.
    Keep,
    /// The new period's group is empty: clear any active wallpaper and stay armed with `at: None`.
    Clear { had_item: bool },
    /// The new period's group is non-empty and differs from `at`: load an item from it.
    Advance,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NextStep {
    /// Already showing the only item in the playlist or active day/night group.
    Keep,
    /// Load item `idx`.
    Show(usize),
    /// Current day/night half has no items; keep playlist armed and report an error.
    EmptyHalf { had_item: bool },
}

impl Running {
    /// Apply a newly observed day/night `period` and decide what the engine must do.
    fn apply_period(&mut self, period: DayNightPeriod, now: Instant) -> DaylightStep {
        if period == self.period {
            return DaylightStep::Keep;
        }
        self.period = period;
        let group = playlist::group_indices(&self.list, period);
        if group.is_empty() {
            let had_item = self.at.take().is_some();
            self.since = now;
            return DaylightStep::Clear { had_item };
        }
        if self.at.is_some_and(|at| group.contains(&at)) {
            return DaylightStep::Keep;
        }
        DaylightStep::Advance
    }

    /// Decide how `Engine::next` handles this running playlist for the current `period`.
    fn next_step(&mut self, has_shown: bool, now: Instant, r: u64) -> NextStep {
        let Some(next) = self.list.next_index(self.at, 0.0, 0, self.period, r) else {
            let had_item = self.at.take().is_some();
            self.since = now;
            return NextStep::EmptyHalf { had_item };
        };
        if Some(next) == self.at && has_shown {
            NextStep::Keep
        } else {
            NextStep::Show(next)
        }
    }
}

/// The desktop's light or dark preference for `daynight` playlists that follow it.
#[derive(Default)]
struct Theme {
    period: Option<DayNightPeriod>,
    asked: Option<Instant>,
    reply: Option<Receiver<Option<Option<DayNightPeriod>>>>,
}

impl Theme {
    /// Ask and wait. For playlist starts, which stop to load a wallpaper anyway.
    fn read_now(&mut self) {
        if let Some(period) = playlist::system_theme_period() {
            self.period = period;
        }
        self.asked = Some(Instant::now());
        self.reply = None;
    }

    /// Take an answer that has arrived, or ask again when the last one is old. The portal is
    /// asked on a thread so a slow one does not stall the screens.
    fn poll(&mut self) {
        if let Some(reply) = &self.reply {
            match reply.try_recv() {
                Ok(Some(period)) => (self.period, self.reply) = (period, None),
                Ok(None) => self.reply = None,
                Err(TryRecvError::Disconnected) => self.reply = None,
                Err(TryRecvError::Empty) => {}
            }
        } else if self.asked.is_none_or(|t| t.elapsed() >= THEME_POLL_INTERVAL) {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || tx.send(playlist::system_theme_period()));
            self.asked = Some(Instant::now());
            self.reply = Some(rx);
        }
    }

    /// Day or night for `list` right now.
    fn period_for(&mut self, list: &Playlist) -> DayNightPeriod {
        if list.daynight_source == DayNightSource::Theme {
            self.poll();
        }
        list.period_now(self.period)
    }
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
    sc: Option<Swapchain>,
    /// Cached dimensions, format, and transparency from the last valid swapchain (or pending target)
    /// so retries after a failed swapchain recreation preserve them without holding a retired handle.
    extent: vk::Extent2D,
    format: vk::Format,
    transparent: bool,
    hdr_requested: bool,
    /// True when Vulkan WSI fell back to an SDR swapchain despite `hdr_requested == true`.
    hdr_fallback: bool,
    /// True when `hdr_fallback` happened only because a transparent surface could not get FP16+PQ.
    hdr_transparent_fallback: bool,
    /// Last `hdr_params` sent via `VK_EXT_hdr_metadata` for the current HDR swapchain.
    last_hdr_metadata_params: Option<[f32; 2]>,
    recreate_backoff: SwapchainBackoff,
    cb: vk::CommandBuffer,
    fence: vk::Fence,
    acquired: vk::Semaphore,
    rendered: Vec<vk::Semaphore>,
    dirty: bool,
}

fn hdr_stack_supported(wl_hdr: bool, vk_colorspace: bool) -> bool {
    wl_hdr && vk_colorspace
}

/// Updates `(hdr_fallback, hdr_transparent_fallback)` after swapchain creation/recreation succeeds.
/// Preserves fallback across SDR recreates; transparent-only fallbacks clear when returning to opaque.
fn next_hdr_fallback_state(
    prev_fallback: bool,
    prev_transparent_fallback: bool,
    want_transparent: bool,
    want_hdr: bool,
    actual_hdr: bool,
) -> (bool, bool) {
    if want_hdr {
        let fallback = !actual_hdr;
        let sticky_opaque = prev_fallback && !prev_transparent_fallback;
        (fallback, fallback && want_transparent && !sticky_opaque)
    } else if !want_transparent && prev_transparent_fallback {
        (false, false)
    } else {
        (prev_fallback, prev_transparent_fallback)
    }
}

fn next_wallpaper_dirty(was_dirty: bool, presented: bool) -> bool {
    was_dirty && !presented
}

/// Resets HDR fallback flags and recreate backoff only on outputs whose Wayland color state actually changed.
fn reset_fallback_for_changed_output(
    output_id: u32,
    changed_outputs: &HashSet<u32>,
    hdr_fallback: &mut bool,
    hdr_transparent_fallback: &mut bool,
    backoff: &mut SwapchainBackoff,
) {
    if changed_outputs.contains(&output_id) {
        *hdr_fallback = false;
        *hdr_transparent_fallback = false;
        backoff.reset();
    }
}

/// Whether a screen's swapchain must be recreated (either missing/invalid or mismatched with `want_hdr`).
fn screen_needs_hdr_recreate(sc_valid: bool, want_hdr: bool, sc_hdr: bool, hdr_requested: bool, hdr_fallback: bool) -> bool {
    if !sc_valid {
        return true;
    }
    if !want_hdr && !sc_hdr {
        return false;
    }
    hdr_requested != want_hdr || (sc_hdr && !want_hdr) || (want_hdr && !sc_hdr && !hdr_fallback)
}

/// Whether a screen should attempt HDR/swapchain recreation now, respecting its recreate backoff.
fn screen_should_attempt_hdr_recreate(
    sc_valid: bool,
    want_hdr: bool,
    sc_hdr: bool,
    hdr_requested: bool,
    hdr_fallback: bool,
    backoff: &SwapchainBackoff,
    now: Instant,
) -> bool {
    screen_needs_hdr_recreate(sc_valid, want_hdr, sc_hdr, hdr_requested, hdr_fallback) && backoff.can_retry(now)
}

/// Remaining backoff wait for a screen, or `None` when the screen does not need recreation.
/// A backoff that no longer guards a pending recreation is cleared, so a later failure starts at the initial delay.
fn screen_backoff_remaining(
    sc_valid: bool,
    want_hdr: bool,
    sc_hdr: bool,
    hdr_requested: bool,
    hdr_fallback: bool,
    backoff: &mut SwapchainBackoff,
    now: Instant,
) -> Option<Duration> {
    if !screen_needs_hdr_recreate(sc_valid, want_hdr, sc_hdr, hdr_requested, hdr_fallback) {
        backoff.reset();
        return None;
    }
    backoff.remaining(now)
}

/// Clamps the tick sleep duration so the loop wakes in time for the earliest pending swapchain retry.
fn clamp_sleep_for_backoff(sleep: Duration, backoffs: impl IntoIterator<Item = Option<Duration>>) -> Duration {
    backoffs.into_iter().flatten().fold(sleep, Duration::min)
}

/// How long a group sleeps: one frame while it moves and has a swapchain to draw to, else `idle`.
fn group_sleep(moving: bool, has_swapchain: bool, fps: f32, idle: Duration) -> Duration {
    if moving && has_swapchain { Duration::from_secs_f32(1.0 / fps.max(1.0)) } else { idle }
}

/// Computes `(has_swapchain, ready)` for a group's draw mode:
/// - Composite groups (`has_picture == true`) can draw if any member screen has a swapchain.
/// - Direct-drawn groups (`has_picture == false`) present only to the anchor screen (`member_states[0]`).
fn group_draw_readiness(has_picture: bool, member_states: &[(bool, bool)]) -> (bool, bool) {
    if has_picture {
        let has_swapchain = member_states.iter().any(|&(sc, _)| sc);
        let ready = member_states.iter().any(|&(sc, frame_done)| sc && frame_done);
        (has_swapchain, ready)
    } else {
        member_states.first().map_or((false, false), |&(sc, frame_done)| (sc, sc && frame_done))
    }
}

/// Whether a live swapchain matches the screen's target `extent` and `transparent` mode.
fn swapchain_target_matches(
    live: Option<(vk::Extent2D, bool)>,
    target_extent: vk::Extent2D,
    target_transparent: bool,
) -> bool {
    live == Some((target_extent, target_transparent))
}

/// Selects `(format, swapchain_hdr)` for a group's renderer:
/// - Direct-drawn groups (`has_picture == false`) use only the anchor screen (`member_states[0]`).
/// - Composite groups (`has_picture == true`) prefer the anchor's live swapchain state if present,
///   otherwise fall back to the first member screen with a live swapchain.
fn select_group_swapchain_state(
    has_picture: bool,
    member_states: &[Option<(vk::Format, bool)>],
) -> Option<(vk::Format, bool)> {
    if has_picture {
        member_states.iter().copied().flatten().next()
    } else {
        member_states.first().copied().flatten()
    }
}

type OutputLayoutKey = (Vec<([i32; 2], [i32; 2], String)>, Vec<(String, Vec<u32>)>);

fn output_layout_key_from_parts<'a>(
    output_id: u32,
    regions: &[Region],
    groups: impl IntoIterator<Item = &'a Group>,
) -> OutputLayoutKey {
    let out_regions = regions
        .iter()
        .filter(|r| r.output_id == output_id)
        .map(|r| (r.info.pos, r.info.size, r.key.clone()))
        .collect();
    let out_groups = groups
        .into_iter()
        .filter_map(|g| {
            let outs = member_outputs(g, regions);
            outs.contains(&output_id).then(|| (g.anchor_key.clone(), outs))
        })
        .collect();
    (out_regions, out_groups)
}

fn output_layout_key(output_id: u32, regions: &[Region], groups: &[GroupRun]) -> OutputLayoutKey {
    output_layout_key_from_parts(output_id, regions, groups.iter().map(|g| &g.group))
}

/// Resets `backoff` only when an output's layout key changed (or was newly added).
fn reset_backoff_if_layout_changed<T: PartialEq>(before: Option<&T>, after: &T, backoff: &mut SwapchainBackoff) {
    if before != Some(after) {
        backoff.reset();
    }
}

/// Computes the connected component of physical outputs reachable from `start` through shared display groups.
fn output_hdr_component(start: u32, group_outputs: &[Vec<u32>]) -> Vec<u32> {
    let mut visited = HashSet::from([start]);
    let mut queue = std::collections::VecDeque::from([start]);
    while let Some(cur) = queue.pop_front() {
        for outs in group_outputs {
            if outs.contains(&cur) {
                for &peer in outs {
                    if visited.insert(peer) {
                        queue.push_back(peer);
                    }
                }
            }
        }
    }
    let mut comp: Vec<u32> = visited.into_iter().collect();
    comp.sort_unstable();
    comp
}

/// Resolves which outputs should enable HDR:
/// - All outputs stay SDR unless `post_processing.is_display_hdr()` and `stack_hdr_supported`.
/// - Physical outputs linked transitively by shared display groups (`duplicate`/`extend`/split chains)
///   enable HDR ONLY if every output in their connected component is HDR-capable and none fell back to SDR.
fn resolve_hdr_outputs(
    post_processing: scene::PostProcessing,
    stack_hdr_supported: bool,
    outputs: &[u32],
    group_outputs: &[Vec<u32>],
    capable: impl Fn(u32) -> bool,
    sdr_fallback: &HashSet<u32>,
) -> HashMap<u32, bool> {
    let mut result = HashMap::with_capacity(outputs.len());
    if !post_processing.is_display_hdr() || !stack_hdr_supported {
        for &id in outputs {
            result.insert(id, false);
        }
        return result;
    }
    for &id in outputs {
        if result.contains_key(&id) {
            continue;
        }
        let comp = output_hdr_component(id, group_outputs);
        let enable = comp.iter().all(|&o| capable(o) && !sdr_fallback.contains(&o));
        for o in comp {
            result.insert(o, enable);
        }
    }
    result
}

/// Logs a best-effort wallpaper reload failure without crashing the daemon.
fn handle_reload_result(dir: &Path, res: R<()>, on_err: impl FnOnce()) -> bool {
    match res {
        Ok(()) => true,
        Err(e) => {
            eprintln!("rust-lwpe: could not reload {}: {e}", dir.display());
            on_err();
            false
        }
    }
}

impl Screen {
    fn new(gpu: &Gpu, wl: &mut Wl, surface: Surface, vk_surface: vk::SurfaceKHR, (w, h): (u32, u32)) -> R<Self> {
        Self::new_with_hdr(gpu, wl, surface, vk_surface, (w, h), false, crate::wl::DEFAULT_HDR_PARAMS)
    }

    fn new_with_hdr(
        gpu: &Gpu,
        wl: &mut Wl,
        surface: Surface,
        vk_surface: vk::SurfaceKHR,
        (w, h): (u32, u32),
        want_hdr: bool,
        hdr_params: [f32; 2],
    ) -> R<Self> {
        let init = (|| -> R<(Swapchain, vk::CommandBuffer, vk::Fence, vk::Semaphore, Vec<vk::Semaphore>)> {
            let sc = match Swapchain::new_with_options(gpu, vk_surface, w, h, false, want_hdr, vk::SwapchainKHR::null()) {
                Ok(sc) => sc,
                Err(e) if want_hdr => {
                    eprintln!("rust-lwpe: HDR swapchain creation failed ({e}); falling back to SDR");
                    Swapchain::new_with_options(gpu, vk_surface, w, h, false, false, vk::SwapchainKHR::null())?
                }
                Err(e) => return Err(e),
            };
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
            Ok((sc, cb, fence, acquired, rendered)) => {
                let hdr_fallback = want_hdr && !sc.hdr;
                let (extent, format, transparent) = (sc.extent, sc.format, sc.transparent);
                let mut screen = Screen {
                    surface,
                    vk_surface,
                    sc: Some(sc),
                    extent,
                    format,
                    transparent,
                    hdr_requested: want_hdr,
                    hdr_fallback,
                    hdr_transparent_fallback: false,
                    last_hdr_metadata_params: None,
                    recreate_backoff: SwapchainBackoff::default(),
                    cb,
                    fence,
                    acquired,
                    rendered,
                    dirty: true,
                };
                screen.sync_hdr_metadata(gpu, hdr_params);
                Ok(screen)
            }
            Err(e) => {
                gpu.destroy_surface(vk_surface);
                wl.destroy(surface);
                Err(e)
            }
        }
    }

    fn has_swapchain(&self) -> bool {
        self.sc.is_some()
    }

    fn swapchain_matches_target(&self) -> bool {
        swapchain_target_matches(
            self.sc.as_ref().map(|s| (s.extent, s.transparent)),
            self.extent,
            self.transparent,
        )
    }

    fn is_hdr(&self) -> bool {
        self.sc.as_ref().is_some_and(|sc| sc.hdr)
    }

    fn swapchain_state(&self) -> Option<(vk::Format, bool)> {
        self.sc.as_ref().map(|sc| (sc.format, sc.hdr))
    }

    fn sync_hdr_metadata(&mut self, gpu: &Gpu, hdr_params: [f32; 2]) {
        let Some(sc) = self.sc.as_ref().filter(|sc| sc.hdr) else {
            self.last_hdr_metadata_params = None;
            return;
        };
        if self.last_hdr_metadata_params != Some(hdr_params) {
            gpu.set_hdr_metadata(sc.swapchain, hdr_params);
            self.last_hdr_metadata_params = Some(hdr_params);
            self.dirty = true;
        }
    }

    /// Attempts swapchain recreation. Returns `Ok(true)` on success, `Ok(false)` on a transient
    /// failure (logged and backed off), or `Err(e)` on a fatal Vulkan error.
    fn try_recreate_with_options(
        &mut self,
        gpu: &Gpu,
        output_id: u32,
        size: (u32, u32),
        want_transparent: bool,
        want_hdr: bool,
        hdr_params: [f32; 2],
    ) -> R<bool> {
        match self.recreate_with_options(gpu, size, want_transparent, want_hdr, hdr_params) {
            Ok(()) => Ok(true),
            Err(e) if is_fatal_swapchain_error(e.as_ref()) => Err(e),
            Err(e) => {
                let delay = self.recreate_backoff.delay;
                eprintln!(
                    "rust-lwpe: swapchain recreate failed on output {output_id} ({e}); retrying in {} ms",
                    delay.as_millis()
                );
                Ok(false)
            }
        }
    }

    fn recreate_with_options(
        &mut self,
        gpu: &Gpu,
        (w, h): (u32, u32),
        want_transparent: bool,
        want_hdr: bool,
        hdr_params: [f32; 2],
    ) -> R<()> {
        let res = self.recreate_with_options_inner(gpu, (w, h), want_transparent, want_hdr, hdr_params);
        match &res {
            Ok(()) => self.recreate_backoff.reset(),
            Err(e) if !is_fatal_swapchain_error(e.as_ref()) => {
                self.recreate_backoff.record_failure(Instant::now());
            }
            Err(_) => {}
        }
        res
    }

    fn recreate_with_options_inner(
        &mut self,
        gpu: &Gpu,
        (w, h): (u32, u32),
        want_transparent: bool,
        want_hdr: bool,
        hdr_params: [f32; 2],
    ) -> R<()> {
        self.extent = vk::Extent2D { width: w, height: h };
        self.transparent = want_transparent;
        unsafe { gpu.device.device_wait_idle()? };
        let old_handle = self.sc.as_ref().map_or(vk::SwapchainKHR::null(), |sc| sc.swapchain);
        let res = Swapchain::new_with_options(gpu, self.vk_surface, w, h, want_transparent, want_hdr, old_handle);
        // Vulkan retires non-null `old_swapchain` even when `vkCreateSwapchainKHR` or subsequent image/view setup fails.
        if let Some(mut old) = self.sc.take() {
            old.destroy(gpu);
        }
        self.last_hdr_metadata_params = None;
        let mut new_sc = match res {
            Ok(sc) => sc,
            Err(e) if want_hdr => {
                if is_fatal_swapchain_error(e.as_ref()) {
                    return Err(e);
                }
                eprintln!("rust-lwpe: HDR swapchain creation failed ({e}); falling back to SDR");
                match Swapchain::new_with_options(gpu, self.vk_surface, w, h, want_transparent, false, vk::SwapchainKHR::null()) {
                    Ok(sc) => sc,
                    Err(sdr_err) => {
                        // Preserve prior fallback flags on double failure so transient errors neither
                        // downgrade healthy HDR peers nor permanently lock out HDR retries.
                        return Err(sdr_err);
                    }
                }
            }
            Err(e) => return Err(e),
        };
        let img_count = new_sc.images.len();
        if self.rendered.len() != img_count {
            let new_rendered = match semaphores(gpu, img_count) {
                Ok(sems) => sems,
                Err(e) => {
                    new_sc.destroy(gpu);
                    return Err(e);
                }
            };
            unsafe { self.rendered.drain(..).for_each(|s| gpu.device.destroy_semaphore(s, None)) };
            self.rendered = new_rendered;
        }
        let actual_hdr = new_sc.hdr;
        self.extent = new_sc.extent;
        self.format = new_sc.format;
        self.transparent = new_sc.transparent;
        self.sc = Some(new_sc);
        self.hdr_requested = want_hdr;
        (self.hdr_fallback, self.hdr_transparent_fallback) =
            next_hdr_fallback_state(self.hdr_fallback, self.hdr_transparent_fallback, want_transparent, want_hdr, actual_hdr);
        self.sync_hdr_metadata(gpu, hdr_params);
        Ok(())
    }

    fn destroy(mut self, gpu: &Gpu, wl: &mut Wl) {
        let d = &gpu.device;
        unsafe {
            let _ = d.device_wait_idle();
            if let Some(mut sc) = self.sc.take() {
                sc.destroy(gpu);
            }
            d.destroy_fence(self.fence, None);
            d.destroy_semaphore(self.acquired, None);
            self.rendered.iter().for_each(|&s| d.destroy_semaphore(s, None));
            d.free_command_buffers(gpu.pool, &[self.cb]);
        }
        gpu.destroy_surface(self.vk_surface);
        wl.destroy(self.surface);
    }

    fn extent(&self) -> [u32; 2] {
        [self.extent.width, self.extent.height]
    }
}

fn semaphores(gpu: &Gpu, n: usize) -> R<Vec<vk::Semaphore>> {
    let mut created = Vec::with_capacity(n);
    for _ in 0..n {
        match unsafe { gpu.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) } {
            Ok(s) => created.push(s),
            Err(e) => {
                unsafe { created.drain(..).for_each(|s| gpu.device.destroy_semaphore(s, None)) };
                return Err(e.into());
            }
        }
    }
    Ok(created)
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

type Overrides = HashMap<String, serde_json::Value>;

/// What a group plays. It outlives its GPU resources: a stop, or GPU memory running out, frees those
/// and sets `stopped`, and what is here by the time it ends is loaded.
#[derive(Default)]
struct Shown {
    current: Option<String>,
    loaded: Option<(PathBuf, Option<PathBuf>)>,
    /// `loaded`'s type in project.json: `video`, `web`, or a scene.
    kind: String,
    /// Transient preset overrides for the active playlist entry (not written to disk).
    preset_overrides: Option<Overrides>,
    stopped: bool,
}

impl Shown {
    fn set(&mut self, dir: &Path, kind: String, assets: Option<&Path>, preset: Option<&Overrides>, stopped: bool) {
        self.current = Some(dir.file_name().unwrap_or_default().to_string_lossy().into_owned());
        self.loaded = Some((dir.to_owned(), assets.map(Path::to_owned)));
        self.kind = kind;
        self.preset_overrides = preset.cloned();
        self.stopped = stopped;
    }

    /// Also true without a helper, when the last layout had no place for the page: the next one may.
    fn plays_web(&self) -> bool {
        self.kind == "web" && !self.stopped
    }

    /// The wallpaper to load to end a stop.
    fn to_restart(&self) -> Option<(PathBuf, Option<PathBuf>, Option<Overrides>)> {
        let (dir, assets) = self.loaded.clone().filter(|_| self.stopped)?;
        Some((dir, assets, self.preset_overrides.clone()))
    }
}

/// What one group has loaded: today's single-screen engine state, per group.
struct Wallpaper {
    renderer: Renderer,
    start: Instant,
    last: Instant,
    /// Seconds on the test clock (`test_time`).
    clock: f32,
    dirty: bool,
    web: Vec<Child>,
    /// What the first of `web`, the one with the sound, was last told.
    web_muted: bool,
    mouse: bool,
    volume: f32,
    rate: f32,
    paused: bool,
    muted: bool,
    paused_at: Option<Instant>,
    frozen: Vec<i32>,
    shown: Shown,
    /// Whether video wallpapers loop (false when a playlist enables `videosequence`).
    video_loop: bool,
    tracks: Vec<crate::sound::Track>,
    sound: Option<crate::sound::Player>,
    sound_on: HashMap<i64, Option<f32>>,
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
            shown: Shown::default(),
            video_loop: true,
            tracks: Vec::new(),
            sound: None,
            sound_on: HashMap::new(),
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

    fn reap_web(&mut self) -> bool {
        let exited = reap_web_helpers(&mut self.web, &mut self.frozen);
        if exited {
            self.drop_sound();
        }
        exited
    }

    fn drop_sound(&mut self) {
        self.sound = None;
        self.sound_on.clear();
        self.tracks.clear();
    }

    fn update_sound(&mut self, mute: bool, device: Option<&str>) -> bool {
        if self.sound.is_none() && self.paused_at.is_none() {
            self.sound = crate::sound::Player::start(&self.tracks, self.volume, &self.sound_on, device);
        }
        self.sound.as_ref().is_some_and(|p| !p.set_muted(mute) && mute)
    }

    fn sync_sound(&mut self) {
        for sp in std::mem::take(&mut self.renderer.sound_props) {
            for (s, _) in self.tracks.iter_mut().filter(|t| t.0.id == sp.id) {
                (s.mode, s.mintime, s.maxtime) = (sp.mode.clone(), sp.mintime, sp.maxtime);
            }
            if let Some(p) = self.sound.as_mut() {
                p.set_props(sp);
            }
        }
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

/// How a `load*` application rule stands in one scope: every screen for `loadprofile` (`B` is
/// `ProfileBase`), one group for `loadwallpaper` and `loadplaylist` (`B` is `Base`).
///
/// | `target` | `base` | |
/// |---|---|---|
/// | None | None | no rule matches |
/// | Some | Some | the rule's target is on screen and `base` is what comes back when the rule ends |
/// | Some | None | the target failed to load or a user command replaced it: left alone until the rule ends |
///
/// Nothing here is saved: screens.json, playlists.json and settings.json keep the user's own choice.
struct LoadState<B> {
    target: Option<LoadTarget>,
    base: Option<B>,
}

impl<B> Default for LoadState<B> {
    fn default() -> Self {
        LoadState { target: None, base: None }
    }
}

#[derive(Debug, PartialEq)]
enum LoadStep {
    Keep,
    Forget,
    Restore,
    Load,
}

impl<B> LoadState<B> {
    /// What to do now that the rules want `want`. While `held` (paused or stopped) the screen keeps
    /// what it has, so a wallpaper is never loaded only to stay unseen or be freed at once.
    fn step(&self, want: Option<&LoadTarget>, held: impl Fn() -> bool) -> LoadStep {
        match want {
            _ if want == self.target.as_ref() => LoadStep::Keep,
            None if self.base.is_none() => LoadStep::Forget,
            _ if held() => LoadStep::Keep,
            None => LoadStep::Restore,
            Some(_) => LoadStep::Load,
        }
    }
}

/// What a group showed before a `load*` rule took it over.
struct Base {
    loaded: Option<(PathBuf, Option<PathBuf>)>,
    preset_overrides: Option<HashMap<String, serde_json::Value>>,
    video_loop: bool,
    playlist: Option<Running>,
}

/// The part of the engine that a profile replaces.
#[derive(Default)]
struct Layout {
    displays: HashMap<String, Mode>,
    splits: HashMap<String, Split>,
    flips: HashMap<String, bool>,
    muted_screens: HashMap<String, bool>,
    saved: HashMap<String, String>,
    playlists: HashMap<String, String>,
}

/// What every screen showed before a `loadprofile` rule took over.
struct ProfileBase {
    layout: Layout,
    /// By the group's anchor key.
    groups: HashMap<String, Base>,
}

struct GroupRun {
    group: Group,
    flipped: HashSet<u32>,
    w: Wallpaper,
    picture: Option<Texture>,
    pic_ready: bool,
    playlist: Option<Running>,
    load: LoadState<Base>,
}

pub struct Engine {
    wl: Wl,
    gpu: Option<Gpu>,
    screens: HashMap<u32, Screen>,
    regions: Vec<Region>,
    region_ids: HashMap<(u32, usize), u32>,
    next_region_id: u32,
    groups: Vec<GroupRun>,
    spare: Vec<Renderer>,
    only_output: Option<String>,
    displays: HashMap<String, Mode>,
    splits: HashMap<String, Split>,
    flips: HashMap<String, bool>,
    muted_screens: HashMap<String, bool>,
    playback_each: bool,
    layer_level: LayerLevel,
    window_mode: bool,
    fps: f32,
    pub post_processing: scene::PostProcessing,
    pub texture_resolution: TextureResolution,
    pub msaa: Msaa,
    pub shadow_quality: crate::scene::ShadowQuality,
    pub shadow_pcss: bool,
    pub reflection: bool,
    pub audio_output_device: Option<String>,
    pub audio_input: crate::audio::AudioInputSettings,
    recording_enabled: bool,
    muted: bool,
    rules: Rules,
    pub application_rules: Vec<ApplicationRule>,
    profile_load: LoadState<ProfileBase>,
    /// Wallpaper options of the profile a rule loaded, in place of the saved ones.
    profile_options: BTreeMap<String, serde_json::Value>,
    /// Groups to put back as they were, by anchor key, while a rule's profile is being left.
    returning: HashMap<String, Base>,
    /// Rule targets whose failure was reported, so a rule that comes and goes reports it once.
    load_warned: HashSet<LoadTarget>,
    listener: Option<crate::sound::Listener>,
    battery: (Option<Instant>, bool),
    sleep: (Option<Instant>, HashMap<String, bool>),
    running_procs: (Option<Instant>, Vec<crate::ctl::RunningProcess>),
    pub pause_vram: bool,
    vram_check: Option<Instant>,
    vram: VramGuard,
    assets: Option<PathBuf>,
    /// Monitor key -> wallpaper id, as saved in screens.json.
    pub saved: HashMap<String, String>,
    /// Monitor key -> playlist name, as saved in playlists.json.
    pub playlists: HashMap<String, String>,
    /// `(region key, playlist name)` pairs whose `logon` startup advance already ran this session.
    logon_done: HashSet<(String, String)>,
    theme: Theme,
    /// A playlist switched wallpaper: the state files need saving.
    pub changed: bool,
}

/// A monitor's new split, for the files that keep it.
pub struct SplitChange {
    pub key: String,
    pub output: String,
    /// Connected twin monitor keys sharing the same plain key (non-empty when `key` carries a connector suffix).
    pub twins: Vec<String>,
    pub split: Split,
    /// How what is saved for its regions moves.
    pub renumber: Option<Renumber>,
    /// Whether the saved wallpapers or playlists changed.
    pub state_changed: bool,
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

/// The size a group's wallpaper is drawn at: its picture, or the lone screen's swapchain/region extent.
fn out_size(g: &Group, regions: &[Region], screens: &HashMap<u32, Screen>) -> [f32; 2] {
    let size = if g.shared {
        g.picture
    } else if let Some(r) = regions.iter().find(|r| r.info.id == g.members[0].0) {
        let ext = screens.get(&r.output_id).map(Screen::extent).unwrap_or(g.picture);
        if r.split.is_active() {
            let [_, _, w, h] = r.rect(ext);
            [w, h]
        } else {
            ext
        }
    } else {
        screens.get(&g.members[0].0).map(Screen::extent).unwrap_or(g.picture)
    };
    [size[0] as f32, size[1] as f32]
}

fn group_needs_picture(g: &Group, regions: &[Region], is_web: bool) -> bool {
    !is_web && (g.shared || g.members.iter().any(|m| regions.iter().any(|r| r.info.id == m.0 && r.split.is_active())))
}

fn group_member_rects(g: &Group, regions: &[Region], screens: &HashMap<u32, Screen>) -> Vec<(u32, [u32; 4])> {
    g.members
        .iter()
        .filter_map(|m| {
            let r = regions.iter().find(|r| r.info.id == m.0)?;
            let ext = screens.get(&r.output_id).map(Screen::extent).unwrap_or(g.picture);
            Some((r.output_id, r.rect(ext)))
        })
        .collect()
}

/// Where one web helper of a group shows the page.
#[derive(Clone, Debug, PartialEq)]
struct WebPage {
    /// The member whose clone flip applies.
    region: u32,
    output: u32,
    /// Part of the output in logical pixels. None is all of it.
    rect: Option<[u32; 4]>,
}

/// The web helpers a group needs: one for the regions its picture is spread over, and one per other member.
/// A helper cannot show a crop of another's page, so a mirror shows the page whole, laid out for its own
/// size. So does every screen of a group extended across unsplit monitors.
fn web_pages(g: &Group, regions: &[Region]) -> Result<Vec<WebPage>, String> {
    let find = |id: u32| regions.iter().find(|r| r.info.id == id);
    let joined = g.span.len() > 1 && g.span.iter().any(|&id| find(id).is_some_and(|r| r.split.is_active()));
    let mut pages = Vec::new();
    for r in g.members.iter().filter_map(|m| find(m.0)) {
        let id = r.info.id;
        let rect = if joined && id == g.span[0] {
            Some(screens::web_split_rect(&g.span, regions)?)
        } else if joined && g.span.contains(&id) {
            continue;
        } else if r.split.is_active() {
            Some(screens::web_split_rect(&[id], regions)?)
        } else {
            None
        };
        pages.push(WebPage { region: id, output: r.output_id, rect });
    }
    Ok(pages)
}

/// The outputs a group is on, each once however many of its regions share it.
fn member_outputs(g: &Group, regions: &[Region]) -> Vec<u32> {
    let mut outputs = Vec::new();
    for r in g.members.iter().filter_map(|m| regions.iter().find(|r| r.info.id == m.0)) {
        if !outputs.contains(&r.output_id) {
            outputs.push(r.output_id);
        }
    }
    outputs
}

/// Whether a group needs `composite_output` on its outputs: for its picture, or to paint black where its
/// web page was, as nothing else draws there.
fn needs_composite(has_picture: bool, kind: &str, helpers: usize) -> bool {
    has_picture || (kind == "web" && helpers == 0)
}

fn group_picture_size(g: &Group, regions: &[Region], screens: &HashMap<u32, Screen>) -> [u32; 2] {
    let [w, h] = out_size(g, regions, screens);
    [(w.round() as u32).max(1), (h.round() as u32).max(1)]
}

/// The size a group's picture should have now. While its output waits for a swapchain of the new size (`live` is false),
/// a picture keeps its old one: a GPU that had no memory for the swapchain has none for a larger picture either.
fn picture_size_now(current: Option<[u32; 2]>, want: Option<[u32; 2]>, live: bool) -> Option<[u32; 2]> {
    if live { want } else { want.and(current).or(want) }
}

fn blit_src_rect(g: &Group, member_idx: usize, pic: &Texture) -> [f32; 4] {
    if !g.shared && g.members.len() == 1 {
        [0.0, 0.0, pic.width as f32, pic.height as f32]
    } else {
        g.members[member_idx].1
    }
}

/// Maps a physical-output pointer position into whichever split region contains it.
fn pointer_to_region<'a>(p: [f32; 2], extent: [u32; 2], output_regions: &[&'a Region]) -> Option<(&'a Region, [f32; 2], [u32; 2])> {
    for &r in output_regions {
        let [x, y, w, h] = r.rect(extent);
        let (x0, y0, x1, y1) = (x as f32, y as f32, (x + w) as f32, (y + h) as f32);
        if p[0] >= x0 && p[0] <= x1 && p[1] >= y0 && p[1] <= y1 {
            return Some((r, [p[0] - x0, p[1] - y0], [w, h]));
        }
    }
    let &r = output_regions.first()?;
    let [x, y, w, h] = r.rect(extent);
    Some((r, [(p[0] - x as f32).clamp(0.0, w as f32), (p[1] - y as f32).clamp(0.0, h as f32)], [w, h]))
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

fn apply_split_map(splits: &mut HashMap<String, Split>, phys_key: &str, info: &ScreenInfo, split: Split) {
    for alias in split::owned_key_forms(phys_key, &info.name) {
        if alias != phys_key {
            splits.remove(&alias);
        }
    }
    if split.is_active() {
        splits.insert(phys_key.to_string(), split);
    } else {
        splits.remove(phys_key);
    }
}

/// Copies plain monitor state (`plain` and `plain#1..#N`) onto each connected twin in `twins` that does
/// not already have its own entry, rewrites `"of"` references so twins stay self-consistent and external
/// followers do not dangle, and removes the plain entries. Returns whether `saved` or `playlists` changed.
#[allow(clippy::too_many_arguments)]
fn materialize_plain_state(
    plain: &str,
    twins: &[String],
    splits: &mut HashMap<String, Split>,
    saved: &mut HashMap<String, String>,
    playlists: &mut HashMap<String, String>,
    displays: &mut HashMap<String, Mode>,
    flips: &mut HashMap<String, bool>,
    muted_screens: &mut HashMap<String, bool>,
    logon_done: &mut HashSet<(String, String)>,
) -> bool {
    if !twins.iter().any(|t| t.as_str() != plain) {
        return false;
    }
    split::materialize_plain_map(splits, plain, twins, false);
    let saved_changed = split::materialize_plain_map(saved, plain, twins, true);
    let pl_changed = split::materialize_plain_map(playlists, plain, twins, true);
    split::materialize_plain_map(flips, plain, twins, true);
    split::materialize_plain_map(muted_screens, plain, twins, true);

    if let Some(plain_mode) = displays.remove(plain) {
        for twin in twins {
            if twin != plain {
                displays.entry(twin.clone()).or_insert_with(|| plain_mode.clone());
            }
        }
    }
    for n in 1..=split::MAX_REGIONS {
        let plain_region = format!("{plain}#{n}");
        if let Some(plain_mode) = displays.remove(&plain_region) {
            for twin in twins {
                if twin != plain {
                    displays.entry(format!("{twin}#{n}")).or_insert_with(|| plain_mode.clone());
                }
            }
        }
    }
    for (key, mode) in displays.iter_mut() {
        if let Mode::Duplicate(of) | Mode::Extend(of) = mode
            && let Some(new_of) = split::rewrite_plain_ref_for_key(of, key, plain, twins)
        {
            *of = new_of;
        }
    }

    let plain_logon: Vec<(String, String)> = logon_done
        .iter()
        .filter(|(k, _)| split::rewrite_plain_ref(k, plain, plain).is_some())
        .cloned()
        .collect();
    for (k, list) in plain_logon {
        logon_done.remove(&(k.clone(), list.clone()));
        for twin in twins {
            if twin != plain
                && let Some(new_k) = split::rewrite_plain_ref(&k, plain, twin)
            {
                logon_done.insert((new_k, list.clone()));
            }
        }
    }

    saved_changed || pl_changed
}

#[allow(clippy::too_many_arguments)]
fn renumber_state(
    output: u32,
    r: &Renumber,
    saved: &mut HashMap<String, String>,
    playlists: &mut HashMap<String, String>,
    displays: &mut HashMap<String, Mode>,
    flips: &mut HashMap<String, bool>,
    muted_screens: &mut HashMap<String, bool>,
    logon_done: &mut HashSet<(String, String)>,
    region_ids: &mut HashMap<(u32, usize), u32>,
) {
    r.entries(saved);
    r.entries(playlists);
    r.entries(displays);
    r.entries(flips);
    r.entries(muted_screens);
    if r.joins_all() && !displays.contains_key(r.monitor_key()) {
        displays.insert(r.monitor_key().to_string(), Mode::Own);
    }
    for key in r.promoted_keys() {
        displays.entry(key).or_insert(Mode::Own);
    }
    for (key, mode) in displays.iter_mut() {
        if let Mode::Duplicate(of) | Mode::Extend(of) = mode
            && let Some(new) = r.rename(of)
        {
            if new == *key {
                *mode = Mode::Own;
                flips.remove(key);
            } else {
                *of = new;
            }
        }
    }
    *logon_done = logon_done.drain().map(|(key, list)| (r.rename(&key).unwrap_or(key), list)).collect();
    *region_ids = region_ids.drain().filter_map(|((out, i), id)| Some(((out, if out == output { r.index(i)? } else { i }), id))).collect();
}

/// A web wallpaper without helpers has nothing to render: `composite_output` draws its screens black.
fn should_render_picture(has_picture: bool, has_wallpaper: bool, web: bool) -> bool {
    !web && (!has_picture || has_wallpaper)
}

fn effective_action(action: Action, manual_paused: bool, vram_paused: bool) -> Action {
    if manual_paused || vram_paused { action.max(Action::Pause) } else { action }
}

fn playlist_should_tick(paused: bool, list: &Playlist, cur: Option<usize>, elapsed_secs: u64, day: f64, weekday: u8) -> bool {
    let Some(cur) = cur else { return false };
    (!paused || list.update_on_pause) && list.due_at(cur, elapsed_secs, day, weekday)
}

/// The item a due playlist changes to from `at`, or None when it stays on `at` (a Time of day or
/// Day of week slot that has not moved, a one-item list or group, or an empty day/night group).
fn playlist_step(list: &Playlist, at: Option<usize>, day: f64, weekday: u8, period: DayNightPeriod, r: u64) -> Option<usize> {
    let next = list.next_index(at, day, weekday, period, r)?;
    (Some(next) != at).then_some(next)
}

/// Hysteresis state machine for pausing playback under GPU memory pressure.
///
/// - Ignores `None` or zero-budget readings (keeps current state unchanged).
/// - Enters paused when `used >= 95%` of budget OR `remaining < 256 MiB`.
/// - Exits paused only when `used <= 85%` of budget AND (`remaining >= 512 MiB` or total budget `<= 512 MiB`).
pub(crate) fn next_vram_paused(currently_paused: bool, usage: Option<VramUsage>) -> bool {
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

/// What a GPU memory reading asks of the engine.
#[derive(Clone, Copy, Debug, PartialEq)]
enum VramStep {
    Keep,
    /// `notify` is false when loading again ran out at once: the user was told already.
    Unload { notify: bool },
    Reload,
}

/// Whether GPU memory ran out and every wallpaper is unloaded.
///
/// They load again at once when what they freed fits back within the resume limits. That amount is
/// only an estimate, as other programs use the same memory, so it never decides alone: after `wait`
/// polls in a row within the limits they are tried anyway. A try that runs out again doubles `wait`.
#[derive(Default)]
struct VramGuard {
    exhausted: bool,
    /// What unloading freed, None when unknown.
    freed: Option<u64>,
    /// While exhausted, polls in a row within the resume limits; otherwise polls since loading again.
    polls: u32,
    /// 0 until memory first runs out.
    wait: u32,
}

impl VramGuard {
    fn step(&mut self, enabled: bool, usage: Option<VramUsage>) -> VramStep {
        if !enabled {
            return if std::mem::take(self).exhausted { VramStep::Reload } else { VramStep::Keep };
        }
        if !self.exhausted {
            self.polls = self.polls.saturating_add(1);
            if !next_vram_paused(false, usage) {
                return VramStep::Keep;
            }
            let again = self.wait > 0 && self.polls <= VRAM_SETTLED_POLLS;
            let wait = if again { (self.wait * 2).min(VRAM_MAX_RETRY_POLLS) } else { VRAM_RETRY_POLLS };
            *self = VramGuard { exhausted: true, wait, ..Default::default() };
            return VramStep::Unload { notify: !again };
        }
        if next_vram_paused(true, usage) {
            self.polls = 0;
            return VramStep::Keep;
        }
        self.polls = self.polls.saturating_add(1);
        let reloaded = usage.zip(self.freed).map(|(u, freed)| VramUsage { used_bytes: u.used_bytes.saturating_add(freed), ..u });
        let fits = !next_vram_paused(true, reloaded);
        // Right after a failed try, even a good estimate waits a little.
        let wait = match (fits, self.wait > VRAM_RETRY_POLLS) {
            (true, false) => 1,
            (true, true) => VRAM_RETRY_POLLS,
            (false, _) => self.wait,
        };
        if self.polls < wait {
            return VramStep::Keep;
        }
        *self = VramGuard { wait: self.wait, ..Default::default() };
        VramStep::Reload
    }

    /// Note what the unload freed, from the readings around it. A killed web helper (`web`) gives its
    /// memory back some time later, so with one the amount is unknown.
    fn unloaded(&mut self, before: Option<VramUsage>, after: Option<VramUsage>, web: bool) {
        // A driver may show it as less use or, when it counts only this process's use, as more budget.
        let free = |u: VramUsage| u.budget_bytes.saturating_sub(u.used_bytes);
        let freed = before.zip(after).map(|(b, a)| b.used_bytes.saturating_sub(a.used_bytes).max(free(a).saturating_sub(free(b))));
        self.freed = freed.filter(|_| !web);
    }
}

/// Wallpaper Engine's `ui_browse_alert_vram_exhausted`, as a desktop notification.
fn vram_notification() -> std::process::Command {
    let mut cmd = std::process::Command::new("notify-send");
    cmd.args([
        "--app-name=rust-lwpe",
        "--urgency=critical",
        "--",
        "Video memory exhausted",
        "Your video memory is exhausted and the wallpapers have been disabled until your system has enough resources again. This feature can be turned off in the settings.",
    ]);
    cmd
}

/// Set while a notification is being sent.
static NOTIFYING: AtomicBool = AtomicBool::new(false);

/// Run `cmd` without waiting for it, on a thread that reaps it and clears `busy`. Does nothing while
/// `busy` is set, so a notification daemon that hangs holds one thread at most.
fn run_detached(mut cmd: std::process::Command, busy: &'static AtomicBool) -> Option<std::thread::JoinHandle<()>> {
    use std::process::Stdio;
    if busy.swap(true, Ordering::AcqRel) {
        return None;
    }
    let spawned = std::thread::Builder::new().name("vram-notify".into()).spawn(move || {
        if let Some(e) = notify_error(cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status()) {
            warn_notify(&e);
        }
        busy.store(false, Ordering::Release);
    });
    if let Err(e) = &spawned {
        warn_notify(&e.to_string());
        busy.store(false, Ordering::Release);
    }
    spawned.ok()
}

/// Why a notification was not sent. A system without `notify-send` is not an error.
fn notify_error(res: std::io::Result<std::process::ExitStatus>) -> Option<String> {
    match res {
        Ok(status) => (!status.success()).then(|| status.to_string()),
        Err(e) => (e.kind() != std::io::ErrorKind::NotFound).then(|| e.to_string()),
    }
}

fn warn_notify(why: &str) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| eprintln!("rust-lwpe: warning: could not send a desktop notification: {why}"));
}

/// Whether a wallpaper loads as soon as GPU memory recovers, though the rules ask for `effective`. A
/// paused web wallpaper does not: its helper would hide the last frame and freeze before drawing one.
fn loads_on_recovery(kind: &str, effective: Action) -> bool {
    effective < Action::Pause || (effective == Action::Pause && kind != "web")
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
            regions: Vec::new(),
            region_ids: HashMap::new(),
            next_region_id: 0x8000_0000,
            groups: Vec::new(),
            spare: Vec::new(),
            only_output: only_output.map(str::to_string),
            displays: screens::parse_displays(displays),
            splits: screens::parse_splits(displays),
            flips: screens::parse_flips(displays),
            muted_screens: screens::parse_muted(displays),
            playback_each,
            layer_level,
            window_mode: false,
            fps: 30.0,
            post_processing: Default::default(),
            texture_resolution: Default::default(),
            msaa: Default::default(),
            shadow_quality: Default::default(),
            shadow_pcss: false,
            reflection: true,
            audio_output_device: None,
            audio_input: Default::default(),
            recording_enabled: true,
            muted: true,
            rules: Rules { focused: Action::Run, maximized: Action::Run, fullscreen: Action::Run, audio: Action::Run, battery: Action::Run, sleep: Action::Run },
            application_rules: Vec::new(),
            profile_load: LoadState::default(),
            profile_options: BTreeMap::new(),
            returning: HashMap::new(),
            load_warned: HashSet::new(),
            listener: None,
            battery: (None, false),
            sleep: (None, HashMap::new()),
            running_procs: (None, Vec::new()),
            pause_vram: false,
            vram_check: None,
            vram: VramGuard::default(),
            assets: None,
            saved: HashMap::new(),
            playlists: HashMap::new(),
            logon_done: HashSet::new(),
            theme: Theme::default(),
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
            regions: Vec::new(),
            region_ids: HashMap::new(),
            next_region_id: 0x8000_0000,
            groups: Vec::new(),
            spare: Vec::new(),
            only_output: None,
            displays: HashMap::new(),
            splits: HashMap::new(),
            flips: HashMap::new(),
            muted_screens: HashMap::new(),
            playback_each: false,
            layer_level: LayerLevel::Background,
            window_mode: true,
            fps: 30.0,
            post_processing: Default::default(),
            texture_resolution: Default::default(),
            msaa: Default::default(),
            shadow_quality: Default::default(),
            shadow_pcss: false,
            reflection: true,
            audio_output_device: None,
            audio_input: Default::default(),
            recording_enabled: true,
            muted: true,
            rules: Rules { focused: Action::Run, maximized: Action::Run, fullscreen: Action::Run, audio: Action::Run, battery: Action::Run, sleep: Action::Run },
            application_rules: Vec::new(),
            profile_load: LoadState::default(),
            profile_options: BTreeMap::new(),
            returning: HashMap::new(),
            load_warned: HashSet::new(),
            listener: None,
            battery: (None, false),
            sleep: (None, HashMap::new()),
            running_procs: (None, Vec::new()),
            pause_vram: false,
            vram_check: None,
            vram: VramGuard::default(),
            assets: None,
            saved: HashMap::new(),
            playlists: HashMap::new(),
            logon_done: HashSet::new(),
            theme: Theme::default(),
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
        self.listener = listen.then(|| crate::sound::Listener::start_with(true, &self.application_rules));
    }

    pub fn set_application_rules(&mut self, rules: Vec<ApplicationRule>) {
        self.application_rules = rules;
        if let Some(l) = &self.listener {
            l.set_rules(&self.application_rules);
        }
    }

    pub fn physical_infos(&self) -> Vec<ScreenInfo> {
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

    pub fn infos(&self) -> Vec<ScreenInfo> {
        self.regions.iter().map(|r| r.info.clone()).collect()
    }

    fn region_by_id(&self, id: u32) -> Option<&Region> {
        self.regions.iter().find(|r| r.info.id == id)
    }

    fn region_output_id(&self, id: u32) -> Option<u32> {
        self.region_by_id(id).map(|r| r.output_id)
    }

    fn mark_group_outputs_dirty(&mut self, gi: usize) {
        for out_id in member_outputs(&self.groups[gi].group, &self.regions) {
            if let Some(sc) = self.screens.get_mut(&out_id) {
                sc.dirty = true;
            }
        }
    }

    fn sync_output_surfaces(&mut self, output_id: u32) -> R<()> {
        if self.window_mode {
            return Ok(());
        }
        let out_regions: Vec<&Region> = self.regions.iter().filter(|r| r.output_id == output_id).collect();
        let mut has_web = false;
        let mut has_non_web = false;
        let mut non_web_rects = Vec::new();
        let mut mouse_rects = Vec::new();
        let mut want_mouse = false;
        let Some(ext) = self.screens.get(&output_id).map(Screen::extent) else { return Ok(()) };
        for r in &out_regions {
            let group = self.groups.iter().find(|g| g.group.members.iter().any(|m| m.0 == r.info.id));
            let is_web = group.is_some_and(|g| !g.w.web.is_empty());
            if is_web {
                has_web = true;
            } else {
                has_non_web = true;
                let rect = r.rect(ext);
                non_web_rects.push(rect);
                if group.is_some_and(|g| g.w.mouse) {
                    want_mouse = true;
                    mouse_rects.push(rect);
                }
            }
        }
        if has_web && !has_non_web {
            if let Some(sc) = self.screens.get(&output_id) {
                self.wl.hide(&sc.surface);
            }
            return Ok(());
        }
        let mut format_changed = false;
        let mut hdr_sync_needed = false;
        let mut recreated = false;
        let want_transparent = has_web && has_non_web;
        let transparent_changed = self.screens.get(&output_id).is_some_and(|sc| sc.transparent != want_transparent);
        let now = Instant::now();
        let needs_recreate = self.screens.get(&output_id).is_some_and(|sc| {
            transparent_changed || (!sc.swapchain_matches_target() && sc.recreate_backoff.can_retry(now))
        });
        if needs_recreate && self.gpu.is_some() {
            // Only clear `hdr_transparent_fallback` once opaque recreation succeeds (via
            // `next_hdr_fallback_state`), so a transient failure does not flap HDR peers.
            let retrying_opaque_hdr = self.screens.get_mut(&output_id).is_some_and(|sc| {
                if transparent_changed {
                    sc.recreate_backoff.reset();
                }
                !want_transparent && sc.hdr_transparent_fallback
            });
            let want_hdr = self.want_hdr_for_output(output_id, retrying_opaque_hdr);
            let hdr_params = self.wl.output_hdr_params(output_id);
            if let (Some(gpu), Some(sc)) = (self.gpu.as_ref(), self.screens.get_mut(&output_id)) {
                let old_state = sc.swapchain_state();
                let old_fallback = sc.hdr_fallback;
                if sc.try_recreate_with_options(gpu, output_id, (ext[0], ext[1]), want_transparent, want_hdr, hdr_params)? {
                    sc.dirty = true;
                    recreated = true;
                    format_changed = sc.swapchain_state() != old_state;
                    let newly_fell_back = !old_fallback && sc.hdr_fallback;
                    let cleared_fallback = retrying_opaque_hdr && !sc.hdr_fallback;
                    hdr_sync_needed = newly_fell_back || cleared_fallback;
                }
            }
        }
        if hdr_sync_needed {
            self.sync_hdr_states()?;
        } else if format_changed {
            self.rebuild_group_renderers_for_output(output_id)?;
        }
        if recreated {
            self.refit_groups_on(&HashSet::from([output_id]))?;
        }
        let Some(sc) = self.screens.get(&output_id) else { return Ok(()) };
        self.wl.show(&sc.surface)?;
        if want_transparent {
            self.wl.set_opaque_rects(&sc.surface, Some(&non_web_rects));
            self.wl.set_input_rects(&sc.surface, &mouse_rects);
        } else {
            self.wl.set_opaque_rects(&sc.surface, None);
            self.wl.set_mouse(&sc.surface, want_mouse);
        }
        Ok(())
    }

    fn sync_output_mouse(&mut self, output_id: u32) {
        if let Err(e) = self.sync_output_surfaces(output_id) {
            eprintln!("rust-lwpe: could not update output surface: {e}");
        }
    }

    fn sync_output_mouse_or_fatal(&mut self, output_id: u32) -> R<()> {
        if let Err(e) = self.sync_output_surfaces(output_id) {
            if is_fatal_swapchain_error(e.as_ref()) {
                return Err(e);
            }
            eprintln!("rust-lwpe: could not update output surface: {e}");
        }
        Ok(())
    }

    /// Group `gi`'s web helpers are gone and nothing else plays: take its screens back and have them drawn black.
    fn reclaim_screens(&mut self, gi: usize) {
        if let Err(e) = self.fit_picture(gi) {
            eprintln!("rust-lwpe: could not take a web wallpaper's screens back: {e}");
        }
        for out_id in member_outputs(&self.groups[gi].group, &self.regions) {
            self.sync_output_mouse(out_id);
        }
        self.mark_group_outputs_dirty(gi);
    }

    fn output_needs_composite(&self, output_id: u32) -> bool {
        self.groups.iter().any(|g| {
            needs_composite(g.picture.is_some(), &g.w.shown.kind, g.w.web.len()) && g.group.members.iter().any(|m| self.region_output_id(m.0) == Some(output_id))
        })
    }

    /// Bring screens and groups in line with the connected outputs.
    fn sync_screens(&mut self) -> R<()> {
        if self.window_mode {
            self.wl.state.outputs.retain(|_, o| {
                if o.closed {
                    o.wl.release();
                }
                !o.closed
            });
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
            let want_hdr = self.want_hdr_for_output(info.id, false);
            let hdr_params = self.wl.output_hdr_params(info.id);
            self.screens.insert(info.id, Screen::new_with_hdr(gpu, &mut self.wl, surface, vk_surface, size, want_hdr, hdr_params)?);
            eprintln!("rust-lwpe: screen {} ({}) {}x{} at {:?}", info.name, screens::plain_key(&info), size.0, size.1, info.pos);
        }
        self.regroup()
    }

    fn regroup(&mut self) -> R<()> {
        let prev_layouts: HashMap<u32, OutputLayoutKey> = self
            .screens
            .keys()
            .copied()
            .map(|id| (id, output_layout_key(id, &self.regions, &self.groups)))
            .collect();
        let phys = self.physical_infos();
        let used_phys: HashSet<u32> = phys.iter().map(|p| p.id).collect();
        let mut active_pairs = HashSet::new();
        let splits = self.splits.clone();
        let mut region_ids = std::mem::take(&mut self.region_ids);
        let mut next_region_id = self.next_region_id;
        let regions = screens::expand_splits(&phys, &splits, &mut |out_id, idx| {
            active_pairs.insert((out_id, idx));
            if let Some(&id) = region_ids.get(&(out_id, idx))
                && !used_phys.contains(&id)
            {
                return id;
            }
            let mut id = next_region_id;
            while used_phys.contains(&id) || region_ids.values().any(|&v| v == id) {
                id = id.wrapping_add(1).max(0x8000_0000);
            }
            next_region_id = id.wrapping_add(1).max(0x8000_0000);
            region_ids.insert((out_id, idx), id);
            id
        });
        region_ids.retain(|k, _| active_pairs.contains(k));
        self.region_ids = region_ids;
        self.next_region_id = next_region_id;
        let old_regions = std::mem::replace(&mut self.regions, regions);
        let mut fresh = screens::resolve_regions(&self.regions, &self.displays);
        let mut fresh_flips = screens::resolve_flips_regions(&self.regions, &self.displays, &self.flips, &fresh);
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
            let fresh = run.w.shown.current.is_none() && run.w.shown.loaded.is_none() && run.playlist.is_none();
            let resized = out_size(&run.group, &old_regions, &self.screens) != out_size(&g, &self.regions, &self.screens);
            let moved = group_member_rects(&run.group, &old_regions, &self.screens) != group_member_rects(&g, &self.regions, &self.screens)
                || web_pages(&run.group, &old_regions) != web_pages(&g, &self.regions);
            let flip_changed = run.flipped != flipped;
            let web = run.w.shown.plays_web();
            run.group = g;
            run.flipped = flipped;
            if fresh
                && let Some(r) = self.regions.iter().find(|r| r.info.id == run.group.members[0].0)
            {
                run.w.muted = r.lookup_in(&self.muted_screens).copied().unwrap_or(false);
            }
            self.groups.push(run);
            let gi = self.groups.len() - 1;
            self.fit_picture(gi)?;
            self.groups[gi].w.dirty = true;
            self.mark_group_outputs_dirty(gi);
            if fresh {
                self.restore(gi, true);
            } else if (resized || (web && (moved || flip_changed)))
                && let Some((dir, assets)) = self.groups[gi].w.shown.loaded.clone()
            {
                let preset = self.groups[gi].w.shown.preset_overrides.clone();
                if let Err(e) = self.load_group(gi, &dir, assets.as_deref(), preset.as_ref()) {
                    eprintln!("rust-lwpe: could not reload {}: {e}", dir.display());
                    // Its web helper still covers the screens as they were, a new split's other regions too.
                    let run = &mut self.groups[gi];
                    if !run.w.web.is_empty() {
                        run.w.set_paused(false);
                        kill_web(run);
                    }
                }
            }
        }
        let out_ids: Vec<u32> = self.screens.keys().copied().collect();
        for &id in &out_ids {
            let next_layout = output_layout_key(id, &self.regions, &self.groups);
            if let Some(sc) = self.screens.get_mut(&id) {
                reset_backoff_if_layout_changed(prev_layouts.get(&id), &next_layout, &mut sc.recreate_backoff);
            }
        }
        for out_id in out_ids {
            self.sync_output_mouse_or_fatal(out_id)?;
        }
        self.sync_hdr_states()?;
        Ok(())
    }

    pub fn hdr_supported(&self) -> bool {
        let vk_ok = self.gpu.as_ref().is_some_and(|g| g.has_swapchain_colorspace);
        hdr_stack_supported(self.wl.supports_hdr(), vk_ok)
    }

    fn resolved_hdr_outputs(&self) -> HashMap<u32, bool> {
        let outputs: Vec<u32> = self.screens.keys().copied().collect();
        let group_outputs: Vec<Vec<u32>> = self.groups.iter().map(|g| member_outputs(&g.group, &self.regions)).collect();
        let fallback: HashSet<u32> = self.screens.iter().filter(|(_, s)| s.hdr_fallback).map(|(&id, _)| id).collect();
        resolve_hdr_outputs(
            self.post_processing,
            self.hdr_supported(),
            &outputs,
            &group_outputs,
            |id| self.wl.output_supports_hdr(id),
            &fallback,
        )
    }

    fn want_hdr_for_output(&self, output_id: u32, ignore_self_fallback: bool) -> bool {
        let mut outputs: Vec<u32> = self.screens.keys().copied().collect();
        if !outputs.contains(&output_id) {
            outputs.push(output_id);
        }
        let group_outputs: Vec<Vec<u32>> = self.groups.iter().map(|g| member_outputs(&g.group, &self.regions)).collect();
        let fallback: HashSet<u32> = self
            .screens
            .iter()
            .filter(|(id, s)| s.hdr_fallback && !(ignore_self_fallback && **id == output_id))
            .map(|(&id, _)| id)
            .collect();
        resolve_hdr_outputs(
            self.post_processing,
            self.hdr_supported(),
            &outputs,
            &group_outputs,
            |id| self.wl.output_supports_hdr(id),
            &fallback,
        )
        .get(&output_id)
        .copied()
        .unwrap_or(false)
    }

    fn group_swapchain_state(&self, group: &Group, has_picture: bool) -> Option<(vk::Format, bool)> {
        let member_states: Vec<Option<(vk::Format, bool)>> = group
            .members
            .iter()
            .map(|m| self.region_output_id(m.0).and_then(|out| self.screens.get(&out)).and_then(Screen::swapchain_state))
            .collect();
        select_group_swapchain_state(has_picture, &member_states)
    }

    fn rebuild_group_renderer(&mut self, gi: usize, format: vk::Format, swapchain_hdr: bool) -> R<()> {
        let gpu = self.gpu.as_ref().ok_or("no gpu")?;
        if self.groups[gi].w.renderer.format() == format && self.groups[gi].w.renderer.swapchain_hdr() == swapchain_hdr {
            return Ok(());
        }
        let fresh = match self.spare.iter().position(|r| r.format() == format && r.swapchain_hdr() == swapchain_hdr) {
            Some(i) => self.spare.swap_remove(i),
            None => Renderer::new(gpu, format, swapchain_hdr)?,
        };
        let mut old = std::mem::replace(&mut self.groups[gi].w.renderer, fresh);
        let new_r = &mut self.groups[gi].w.renderer;
        new_r.scaling = old.scaling;
        new_r.edge = old.edge;
        new_r.align = old.align;
        new_r.grade = old.grade.clone();
        new_r.hdr_params = old.hdr_params;
        new_r.texture_resolution = old.texture_resolution;
        new_r.msaa = old.msaa;
        new_r.shadow_quality = old.shadow_quality;
        new_r.shadow_pcss = old.shadow_pcss;
        new_r.audio_input = old.audio_input.clone();
        old.unload(gpu);
        self.spare.push(old);
        if let Some(t) = self.groups[gi].picture.take() {
            unsafe { gpu.device.device_wait_idle()? };
            crate::render::destroy_tex(gpu, t);
            self.groups[gi].pic_ready = false;
        }
        self.fit_picture(gi)?;
        let exhausted = self.is_vram_paused();
        let stopped = self.groups[gi].w.shown.stopped;
        if !exhausted
            && !stopped
            && let Some((dir, assets)) = self.groups[gi].w.shown.loaded.clone()
        {
            let preset = self.groups[gi].w.shown.preset_overrides.clone();
            let res = self.load_group(gi, &dir, assets.as_deref(), preset.as_ref());
            handle_reload_result(&dir, res, || {
                let run = &mut self.groups[gi];
                if !run.w.web.is_empty() {
                    run.w.set_paused(false);
                    kill_web(run);
                }
            });
        }
        self.groups[gi].w.dirty = true;
        self.mark_group_outputs_dirty(gi);
        Ok(())
    }

    fn rebuild_group_renderers_for_output(&mut self, output_id: u32) -> R<()> {
        let affected: Vec<(usize, vk::Format, bool)> = self
            .groups
            .iter()
            .enumerate()
            .filter_map(|(i, g)| {
                let uses_output = g.group.members.iter().any(|m| self.region_output_id(m.0) == Some(output_id));
                if !uses_output {
                    return None;
                }
                let (format, swapchain_hdr) = self.group_swapchain_state(&g.group, g.picture.is_some())?;
                (g.w.renderer.format() != format || g.w.renderer.swapchain_hdr() != swapchain_hdr)
                    .then_some((i, format, swapchain_hdr))
            })
            .collect();
        for (gi, format, swapchain_hdr) in affected {
            self.rebuild_group_renderer(gi, format, swapchain_hdr)?;
        }
        Ok(())
    }

    fn sync_hdr_states(&mut self) -> R<()> {
        self.sync_hdr_states_inner(true)
    }

    fn sync_hdr_states_inner(&mut self, allow_reset_fallback: bool) -> R<()> {
        if allow_reset_fallback {
            let changed_outputs = self.wl.state.take_hdr_changed_outputs();
            for (&id, sc) in &mut self.screens {
                reset_fallback_for_changed_output(
                    id,
                    &changed_outputs,
                    &mut sc.hdr_fallback,
                    &mut sc.hdr_transparent_fallback,
                    &mut sc.recreate_backoff,
                );
            }
        }
        let Some(gpu) = self.gpu.as_ref() else { return Ok(()) };
        let now = Instant::now();
        let out_ids: Vec<u32> = self.screens.keys().copied().collect();
        let want = self.resolved_hdr_outputs();
        let mut any_new_fallback = false;
        let mut recreated_outputs = HashSet::new();
        for &id in &out_ids {
            let want_hdr = want.get(&id).copied().unwrap_or(false);
            let hdr_params = self.wl.output_hdr_params(id);
            let Some(sc) = self.screens.get_mut(&id) else { continue };
            if screen_should_attempt_hdr_recreate(
                sc.swapchain_matches_target(),
                want_hdr,
                sc.is_hdr(),
                sc.hdr_requested,
                sc.hdr_fallback,
                &sc.recreate_backoff,
                now,
            ) {
                let size = (sc.extent.width, sc.extent.height);
                let transparent = sc.transparent;
                let old_fallback = sc.hdr_fallback;
                if sc.try_recreate_with_options(gpu, id, size, transparent, want_hdr, hdr_params)? {
                    sc.dirty = true;
                    recreated_outputs.insert(id);
                    if sc.hdr_fallback && !old_fallback {
                        any_new_fallback = true;
                    }
                }
            } else if sc.swapchain_matches_target() && !want_hdr && !sc.is_hdr() {
                sc.hdr_requested = false;
                sc.last_hdr_metadata_params = None;
            } else if sc.is_hdr() {
                sc.sync_hdr_metadata(gpu, hdr_params);
            }
        }
        if any_new_fallback {
            let now = Instant::now();
            let downgraded = self.resolved_hdr_outputs();
            for &id in &out_ids {
                let want_hdr = downgraded.get(&id).copied().unwrap_or(false);
                let hdr_params = self.wl.output_hdr_params(id);
                let Some(sc) = self.screens.get_mut(&id) else { continue };
                if !want_hdr {
                    if (sc.is_hdr() || !sc.swapchain_matches_target()) && sc.recreate_backoff.can_retry(now) {
                        let size = (sc.extent.width, sc.extent.height);
                        let transparent = sc.transparent;
                        if sc.try_recreate_with_options(gpu, id, size, transparent, false, hdr_params)? {
                            sc.dirty = true;
                            recreated_outputs.insert(id);
                        }
                    } else if sc.swapchain_matches_target() && !sc.is_hdr() {
                        sc.hdr_requested = false;
                        sc.last_hdr_metadata_params = None;
                    }
                } else if sc.is_hdr() {
                    sc.sync_hdr_metadata(gpu, hdr_params);
                }
            }
        }
        for gi in 0..self.groups.len() {
            let Some(anchor_out) = self.region_output_id(self.groups[gi].group.members[0].0) else { continue };
            let params = self.wl.output_hdr_params(anchor_out);
            if self.groups[gi].w.renderer.hdr_params != params {
                self.groups[gi].w.renderer.hdr_params = params;
                self.groups[gi].w.dirty = true;
                self.mark_group_outputs_dirty(gi);
            }
            if let Some((format, swapchain_hdr)) = self.group_swapchain_state(&self.groups[gi].group, self.groups[gi].picture.is_some())
                && (self.groups[gi].w.renderer.format() != format || self.groups[gi].w.renderer.swapchain_hdr() != swapchain_hdr)
            {
                self.rebuild_group_renderer(gi, format, swapchain_hdr)?;
            }
        }
        self.refit_groups_on(&recreated_outputs)
    }

    fn handle_hdr_surface_lost(&mut self, output_id: u32) -> R<()> {
        let display_ptr = self.wl.display_ptr();
        if let Some(sc) = self.screens.get_mut(&output_id) {
            self.wl.reset_frame_done(&sc.surface);
            if !sc.hdr_fallback {
                eprintln!("rust-lwpe: HDR surface lost on output {output_id}; falling back to SDR");
                sc.hdr_fallback = true;
            }
            sc.hdr_transparent_fallback = false;
            sc.last_hdr_metadata_params = None;
            sc.recreate_backoff.reset();
            if let Some(gpu) = self.gpu.as_ref() {
                unsafe { gpu.device.device_wait_idle()? };
                if let Some(mut old) = sc.sc.take() {
                    old.destroy(gpu);
                }
                let new_vk_surface = gpu.surface(display_ptr, sc.surface.ptr())?;
                gpu.destroy_surface(sc.vk_surface);
                sc.vk_surface = new_vk_surface;
            }
            sc.dirty = true;
        }
        self.sync_hdr_states_inner(false)
    }

    fn new_group(&mut self, group: Group) -> R<GroupRun> {
        let gpu = self.gpu.as_ref().ok_or("no gpu")?;
        let anchor_out = self.region_output_id(group.members[0].0).ok_or("anchor region missing")?;
        let (format, swapchain_hdr) = self
            .group_swapchain_state(&group, group_needs_picture(&group, &self.regions, false))
            .or_else(|| self.screens.get(&anchor_out).map(|s| (s.format, s.is_hdr())))
            .ok_or("anchor screen missing")?;
        let mut renderer = match self.spare.iter().position(|r| r.format() == format && r.swapchain_hdr() == swapchain_hdr) {
            Some(i) => self.spare.swap_remove(i),
            None => Renderer::new(gpu, format, swapchain_hdr)?,
        };
        renderer.hdr_params = self.wl.output_hdr_params(anchor_out);
        Ok(GroupRun { group, flipped: HashSet::new(), w: Wallpaper::new(renderer), picture: None, pic_ready: false, playlist: None, load: LoadState::default() })
    }

    fn drop_group(&mut self, mut run: GroupRun) {
        let gpu = self.gpu.as_ref().expect("gpu");
        run.w.set_paused(false);
        kill_web(&mut run);
        run.w.drop_sound();
        run.w.renderer.unload(gpu);
        if let Some(t) = run.picture.take() {
            crate::render::destroy_tex(gpu, t);
        }
        self.spare.push(run.w.renderer);
    }

    /// Shared groups and split regions draw into an offscreen picture; an unsplit lone screen draws straight into its swapchain.
    /// While GPU memory is exhausted no group has a picture; recovery fits them all again.
    fn fit_picture(&mut self, gi: usize) -> R<()> {
        let exhausted = self.is_vram_paused();
        let gpu = self.gpu.as_ref().expect("gpu");
        let group = &self.groups[gi].group;
        // only an unshared group's picture follows the size of its output
        let live = group.shared
            || self.region_output_id(group.members[0].0).and_then(|o| self.screens.get(&o)).is_none_or(Screen::swapchain_matches_target);
        let run = &mut self.groups[gi];
        let is_web = run.w.shown.kind == "web";
        let want = (!exhausted && group_needs_picture(&run.group, &self.regions, is_web)).then(|| group_picture_size(&run.group, &self.regions, &self.screens));
        let size = run.picture.as_ref().map(|t| [t.width, t.height]);
        let want = picture_size_now(size, want, live);
        if size != want {
            if let Some(t) = run.picture.take() {
                unsafe { gpu.device.device_wait_idle()? };
                crate::render::destroy_tex(gpu, t);
            }
            run.pic_ready = false;
            if let Some([w, h]) = want {
                run.picture = Some(Texture::target(gpu, run.w.renderer.format(), w, h, 1)?);
            }
        }
        run.w.renderer.final_layout = if run.picture.is_some() { vk::ImageLayout::TRANSFER_SRC_OPTIMAL } else { vk::ImageLayout::PRESENT_SRC_KHR };
        Ok(())
    }

    /// Fits and redraws the groups on `outputs`, whose swapchains were just recreated. A failed recreate leaves its
    /// groups alone until the retry works, so a GPU out of memory is not asked for a larger picture as well.
    fn refit_groups_on(&mut self, outputs: &HashSet<u32>) -> R<()> {
        for gi in 0..self.groups.len() {
            if self.groups[gi].group.members.iter().any(|m| self.region_output_id(m.0).is_some_and(|o| outputs.contains(&o))) {
                self.fit_picture(gi)?;
                self.groups[gi].w.dirty = true;
                self.mark_group_outputs_dirty(gi);
            }
        }
        Ok(())
    }

    fn restore(&mut self, gi: usize, startup: bool) {
        if let Some(base) = self.returning.remove(&self.groups[gi].group.anchor_key) {
            return self.put_back(gi, base);
        }
        let g = &self.groups[gi].group;
        let Some(region) = self.region_by_id(g.members[0].0) else { return };
        let region_key = region.key.clone();
        let saved = region.lookup_in(&self.saved).cloned();
        if let Some(name) = region.lookup_in(&self.playlists).cloned() {
            let resume = |list: &Playlist| saved.as_deref().and_then(|id| list.index_of(id));
            let session_id = playlist::login_session_id();
            let marker_path = playlist::logon_state_path();
            let advance_logon = startup
                && self.profile_load.base.is_none()
                && !self.logon_done.contains(&(region_key.clone(), name.clone()))
                && session_id
                    .as_deref()
                    .is_none_or(|sid| playlist::should_advance_logon(&marker_path, sid, &region_key, &name));
            match playlist::load(&name).and_then(|list| {
                let is_logon = list.advances_at_logon();
                let is_daynight = list.mode == playlist::Mode::DayNight;
                let res = resume(&list);
                let picked = self.start(gi, name.clone(), res, list, advance_logon)?;
                Ok((is_logon && advance_logon, is_daynight, res, picked))
            }) {
                Ok((did_logon, is_daynight, res, picked)) => {
                    if did_logon {
                        if let Some(sid) = session_id.as_deref() {
                            playlist::mark_logon_done(&marker_path, sid, &region_key, &name);
                        }
                        self.logon_done.insert((region_key, name));
                    }
                    if (did_logon || is_daynight) && (res != picked || (saved.is_some() && picked.is_none())) {
                        self.save_shown(gi);
                    }
                    return;
                }
                Err(e) => eprintln!("rust-lwpe: could not restore playlist {name}: {e}"),
            }
        }
        let Some(id) = saved else { return };
        let assets = self.assets.clone();
        self.groups[gi].w.video_loop = true;
        if let Err(e) = crate::ctl::resolve(&id).and_then(|d| self.load_group(gi, &d, assets.as_deref(), None)) {
            eprintln!("rust-lwpe: could not restore {id}: {e}");
        }
    }

    /// Play what screens.json says on every group that shows nothing yet.
    pub fn restore_all(&mut self, assets: Option<&Path>) {
        self.assets = assets.map(Path::to_owned);
        if let Err(e) = self.sync_hdr_states() {
            eprintln!("rust-lwpe: could not sync HDR state: {e}");
        }
        for gi in 0..self.groups.len() {
            if self.groups[gi].w.shown.current.is_none() && self.groups[gi].playlist.is_none() {
                self.restore(gi, true);
            }
        }
    }

    fn out_size(&self, gi: usize) -> [f32; 2] {
        out_size(&self.groups[gi].group, &self.regions, &self.screens)
    }

    fn group_muted(&self, run: &GroupRun) -> bool {
        let member_mutes: Vec<bool> = run
            .group
            .members
            .iter()
            .filter_map(|&(id, _)| {
                let r = self.region_by_id(id)?;
                Some(r.lookup_in(&self.muted_screens).copied().unwrap_or(false))
            })
            .collect();
        group_is_muted(self.muted, run.w.muted, &member_mutes)
    }

    /// Returns `(mode, flip, muted)` for monitor/region key `key` (using its effective mode if not saved yet).
    pub fn display_entry(&self, key: &str) -> (Mode, bool, bool) {
        let infos = self.infos();
        let first = screens::first(&infos);
        let region = self.regions.iter().enumerate().find(|(_, r)| r.key == key);
        let mode = match region {
            Some((i, r)) => r.lookup_in(&self.displays).cloned().unwrap_or_else(|| {
                if Some(i) == first || r.split.is_active() {
                    Mode::Own
                } else {
                    Mode::Duplicate(first.map(|f| self.regions[f].key.clone()).unwrap_or_default())
                }
            }),
            None => self.displays.get(key).cloned().unwrap_or(Mode::Own),
        };
        let flip = matches!(mode, Mode::Duplicate(_))
            && match region {
                Some((_, r)) => r.lookup_in(&self.flips).copied().unwrap_or(false),
                None => self.flips.get(key).copied().unwrap_or(false),
            };
        let muted = match region {
            Some((_, r)) => r.lookup_in(&self.muted_screens).copied().unwrap_or(false),
            None => self.muted_screens.get(key).copied().unwrap_or(false),
        };
        (mode, flip, muted)
    }

    /// The helpers for a web wallpaper on group `gi`; none for other kinds, which have no pages.
    fn start_web(&self, gi: usize, dir: &Path, global_assets: Option<&Path>, play: &Playable, overrides: &Overrides, muted: bool) -> R<Vec<Child>> {
        if play.pages.is_empty() {
            return Ok(Vec::new());
        }
        let id = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let props_file = if overrides.is_empty() {
            None
        } else {
            let mut keys: Vec<_> = overrides.iter().collect();
            keys.sort_by_key(|(k, _)| *k);
            let hash_bytes = serde_json::to_vec(&keys).unwrap_or_default();
            let json_bytes = serde_json::to_vec(overrides).unwrap_or_default();
            let mut h = std::collections::hash_map::DefaultHasher::new();
            std::hash::Hasher::write(&mut h, &hash_bytes);
            let hash = std::hash::Hasher::finish(&h);
            crate::shader::cache_dir("web").map(|d| d.join(format!("{id}-{hash:016x}.json"))).filter(|f| {
                let parent = f.parent().unwrap_or(f);
                let tmp = parent.join(format!(".{id}-{hash:016x}-{}.tmp", std::process::id()));
                std::fs::create_dir_all(parent).is_ok()
                    && std::fs::write(&tmp, &json_bytes).is_ok()
                    && std::fs::rename(&tmp, f).is_ok()
            })
        };
        let dirs = crate::web::dir_props(&play.content, overrides);
        let grade = crate::ctl::grade(overrides, global_assets);
        let volume = if crate::ctl::custom_sound(overrides).is_some() { 0.0 } else { crate::ctl::volume(overrides) };
        let (level, device) = (self.layer_level, self.audio_output_device.as_deref());
        start_helpers(&play.pages, muted, |page, has_sound| {
            let Some(sc) = self.screens.get(&page.output) else { return Ok(None) };
            let name = self.wl.state.outputs.get(&sc.surface.id).map(|o| o.info.name.as_str());
            let volume = if has_sound { volume } else { 0.0 };
            let mut member_grade = grade.clone();
            if self.groups[gi].flipped.contains(&page.region) {
                member_grade.flip = !member_grade.flip;
            }
            match page.rect {
                Some(rect) => crate::web::spawn_rect(&play.path, name, level, rect, props_file.as_deref(), volume, &member_grade, &dirs, device),
                None => crate::web::spawn(&play.path, name, level, props_file.as_deref(), volume, &member_grade, &dirs, device),
            }
            .map(Some)
        })
    }

    /// Show a wallpaper on group `gi`. One that fails `check_playable`, or whose web helpers do not all
    /// start, leaves the group as it was.
    /// While GPU memory is exhausted this only checks it and notes it, stopped, for recovery to load.
    fn load_group(&mut self, gi: usize, dir: &Path, global_assets: Option<&Path>, preset_overrides: Option<&HashMap<String, serde_json::Value>>) -> R<()> {
        let t0 = Instant::now();
        let exhausted = self.is_vram_paused();
        let out = self.out_size(gi);
        let (fps, post_processing, texture_resolution, msaa, shadow_quality, shadow_pcss, reflection) = (self.fps, self.post_processing, self.texture_resolution, self.msaa, self.shadow_quality, self.shadow_pcss, self.reflection);
        let audio_input = self.audio_input.clone();
        let props = self.wallpaper_props(dir);
        let muted = self.group_muted(&self.groups[gi]);
        let pages = web_pages(&self.groups[gi].group, &self.regions);
        let out_ids = member_outputs(&self.groups[gi].group, &self.regions);
        let gpu = self.gpu.as_ref().ok_or("no gpu")?;
        let overrides = playlist::merge_overrides(props, preset_overrides);
        let play = check_playable(dir, global_assets, &overrides, self.window_mode, pages, post_processing)?;
        // Before the group changes, as this can fail too.
        let web = if exhausted { Vec::new() } else { self.start_web(gi, dir, global_assets, &play, &overrides, muted)? };
        let Playable { kind, file, path, scene, .. } = play;
        let recording_enabled = self.recording_enabled;
        let run = &mut self.groups[gi];
        run.w.set_paused(false);
        kill_web(run);
        run.w.drop_sound();
        let w = &mut run.w;
        w.volume = crate::ctl::volume(&overrides);
        w.rate = crate::ctl::rate(&overrides);
        (w.renderer.scaling, w.renderer.edge, w.renderer.align) = crate::ctl::scaling(&overrides);
        w.renderer.grade = crate::ctl::grade(&overrides, global_assets);
        w.mouse = kind != "video" && kind != "web" && crate::ctl::mouse(&overrides);
        let custom = crate::ctl::custom_sound(&overrides);
        match (kind.as_str(), scene) {
            _ if exhausted => {}
            (_, Some((assets, sc))) => {
                w.renderer.texture_resolution = texture_resolution;
                w.renderer.msaa = msaa;
                w.renderer.shadow_quality = shadow_quality;
                w.renderer.shadow_pcss = shadow_pcss;
                w.renderer.reflection = reflection;
                w.renderer.audio_input = audio_input;
                w.renderer.set_audio_recording(recording_enabled);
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
            ("video", None) => {
                w.renderer.load_video_with_loop(gpu, &path, fps, w.rate, w.video_loop)?;
                w.renderer.load_grade(gpu)?;
                if !muted {
                    w.tracks = crate::sound::video_track(&path);
                }
                eprintln!("rust-lwpe: loaded video {} ({file}) in {:?}", dir.display(), t0.elapsed());
                w.dirty = true;
            }
            (_, None) => {
                w.renderer.unload(gpu);
                (w.web, w.web_muted) = (web, muted);
                eprintln!("rust-lwpe: loaded web {} ({file}) in {:?}", dir.display(), t0.elapsed());
                w.dirty = false;
            }
        }
        if let Some(path) = custom.filter(|_| !muted && !exhausted) {
            w.tracks = crate::sound::video_track(&path);
        }
        w.start = Instant::now();
        w.last = w.start;
        w.clock = 0.0;
        w.shown.set(dir, kind, global_assets, preset_overrides, exhausted);
        run.pic_ready = false;
        self.fit_picture(gi)?;
        for out_id in out_ids {
            self.sync_output_mouse_or_fatal(out_id)?;
        }
        if self.groups[gi].w.shown.kind == "web" && self.groups[gi].w.web.is_empty() {
            self.mark_group_outputs_dirty(gi);
        }
        trim();
        Ok(())
    }

    /// A wallpaper's options: those of the profile a rule loaded, else the saved ones.
    fn wallpaper_props(&self, dir: &Path) -> HashMap<String, serde_json::Value> {
        match dir.file_name().and_then(|id| self.profile_options.get(id.to_str()?)) {
            Some(options) => crate::ctl::wallpaper_props_with(dir, Some(options.clone())),
            None => crate::ctl::load_wallpaper_props(dir),
        }
    }

    /// The size group `gi` draws at: its picture, or its screen's swapchain.
    fn draw_extent(&self, gi: usize) -> Option<vk::Extent2D> {
        let run = &self.groups[gi];
        if let Some(pic) = &run.picture {
            return Some(vk::Extent2D { width: pic.width, height: pic.height });
        }
        let out = self.region_output_id(run.group.members[0].0)?;
        self.screens.get(&out).map(|sc| sc.extent)
    }

    /// The frame a playlist change of group `gi` transitions from, and the transition. None switches
    /// at once: no transition set, a paused or stopped group, or nothing drawn by the renderer (a web
    /// wallpaper runs in its own process).
    fn transition_from(&mut self, gi: usize, list: &Playlist) -> Option<(Texture, u8)> {
        let mode = playlist::resolve_transition(list, playlist::random())?;
        if self.is_vram_paused() || self.groups[gi].w.paused_at.is_some() {
            return None;
        }
        let extent = self.draw_extent(gi)?;
        let gpu = self.gpu.as_ref()?;
        match self.groups[gi].w.renderer.snapshot(gpu, extent) {
            Ok(prev) => prev.map(|t| (t, mode)),
            Err(e) => {
                eprintln!("rust-lwpe: transition skipped: {e}");
                None
            }
        }
    }

    /// Start the transition from `from` (see `transition_from`) to what group `gi` just loaded.
    fn begin_transition(&mut self, gi: usize, from: Option<(Texture, u8)>, ms: u32) {
        let Some((prev, mode)) = from else { return };
        let gpu = self.gpu.as_ref().expect("gpu");
        let seed = (playlist::random() >> 40) as f32 / (1u64 << 24) as f32;
        let w = &mut self.groups[gi].w;
        match w.renderer.start_transition(gpu, prev, mode, ms as f32 / 1000.0, seed) {
            Ok(()) => w.dirty = true,
            Err(e) => eprintln!("rust-lwpe: transition skipped: {e}"),
        }
    }

    /// Show playlist item `at`, or the next playable one after it. Returns the item shown.
    fn show(&mut self, gi: usize, list: &Playlist, at: usize, period: DayNightPeriod) -> R<usize> {
        let assets = self.assets.clone();
        let mut last = String::new();
        let from = self.transition_from(gi, list);
        for i in list.load_order(at, period) {
            match crate::ctl::resolve(&list.items[i]).and_then(|d| {
                let id = d.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let preset = list.entry_overrides_from(&playlist::presets_dir(), i, &id);
                // With nothing to change to, a video keeps looping instead of ending on its last frame.
                self.groups[gi].w.video_loop = !(list.video_sequence && list.has_other_item(period));
                self.load_group(gi, &d, assets.as_deref(), preset.as_ref())
            }) {
                Ok(()) => {
                    self.begin_transition(gi, from, list.transition_ms);
                    return Ok(i);
                }
                Err(e) => {
                    eprintln!("rust-lwpe: playlist item {}: {e}", list.items[i]);
                    last = e.to_string();
                }
            }
        }
        if let (Some((prev, _)), Some(gpu)) = (from, self.gpu.as_ref()) {
            crate::render::destroy_tex(gpu, prev);
        }
        Err(format!("nothing in the playlist plays ({last})").into())
    }

    /// Run a playlist on a group, from item `resume` or from its initial pick.
    /// `startup` is true only on initial daemon restore so `logon` advances once.
    /// Returns the loaded item index, or `None` when a `daynight` playlist's active half is empty.
    fn start(&mut self, gi: usize, name: String, resume: Option<usize>, list: Playlist, startup: bool) -> R<Option<usize>> {
        if list.items.is_empty() {
            return Err(format!("playlist {name} is empty").into());
        }
        self.groups[gi].playlist = None;
        let (day, weekday) = match list.mode {
            playlist::Mode::Daytime => (playlist::today(), 0),
            playlist::Mode::DayOfWeek => (0.0, playlist::today_weekday()),
            _ => (0.0, 0),
        };
        let (period, initial) = if list.mode == playlist::Mode::DayNight {
            if list.daynight_source == DayNightSource::Theme {
                self.theme.read_now();
            }
            let period = self.theme.period_for(&list);
            (period, list.start_in_period(resume, startup, period, playlist::random()))
        } else {
            (DayNightPeriod::default(), Some(list.start_index(resume, startup, day, weekday, playlist::random())))
        };
        let at = match initial {
            Some(idx) => Some(self.show(gi, &list, idx, period)?),
            None => {
                self.clear_group_wallpaper(gi);
                if self.groups[gi].load.base.is_none() && self.profile_load.base.is_none() {
                    self.changed = true;
                }
                None
            }
        };
        let now = Instant::now();
        self.groups[gi].playlist = Some(Running { name, list, at, since: now, period, checked: now });
        Ok(at)
    }

    /// Play the saved playlist `pname` on screen `name` (None: the first screen).
    pub fn play_playlist(&mut self, name: Option<&str>, pname: &str) -> R<String> {
        let list = playlist::load(pname)?;
        self.dismiss_profile()?;
        let gi = self.target(name)?;
        self.start(gi, pname.to_string(), None, list, false)?;
        self.dismiss(gi);
        Ok(self.remember(gi))
    }

    fn advance(&mut self, gi: usize, day: f64, weekday: u8) {
        let Some(mut p) = self.groups[gi].playlist.take() else { return };
        let mut moved = false;
        if let Some(next) = playlist_step(&p.list, p.at, day, weekday, p.period, playlist::random()) {
            match self.show(gi, &p.list, next, p.period) {
                Ok(i) => {
                    moved = Some(i) != p.at;
                    p.at = Some(i);
                }
                Err(e) => eprintln!("rust-lwpe: playlist {}: {e}", p.name),
            }
        }
        p.since = Instant::now();
        self.groups[gi].playlist = Some(p);
        // A wallpaper that stays needs no saving (a finished video under Time of day asks every frame).
        if moved {
            self.save_shown(gi);
        }
    }

    /// Move a `daynight` playlist to the other group when day has turned to night or back.
    /// Returns whether the wallpaper had to change.
    fn follow_daylight(&mut self, gi: usize, paused: bool) -> bool {
        let Some(p) = &mut self.groups[gi].playlist else { return false };
        if p.list.mode != playlist::Mode::DayNight || (paused && !p.list.update_on_pause) || p.checked.elapsed() < DAYNIGHT_CHECK_INTERVAL {
            return false;
        }
        let now = Instant::now();
        p.checked = now;
        let period = self.theme.period_for(&p.list);
        match p.apply_period(period, now) {
            DaylightStep::Keep => false,
            DaylightStep::Clear { had_item } => {
                self.clear_group_wallpaper(gi);
                if had_item {
                    self.save_shown(gi);
                }
                true
            }
            DaylightStep::Advance => {
                self.advance(gi, 0.0, 0);
                true
            }
        }
    }

    fn tick_playlist(&mut self, gi: usize, paused: bool) {
        if self.follow_daylight(gi, paused) {
            if paused {
                self.groups[gi].w.set_paused(true);
            }
            return;
        }
        let Some(p) = &self.groups[gi].playlist else { return };
        let (day, weekday) = match p.list.mode {
            playlist::Mode::Daytime => (playlist::today(), 0),
            playlist::Mode::DayOfWeek => (0.0, playlist::today_weekday()),
            _ => (0.0, 0),
        };
        if playlist_should_tick(paused, &p.list, p.at, p.since.elapsed().as_secs(), day, weekday) {
            self.advance(gi, day, weekday);
            if paused {
                self.groups[gi].w.set_paused(true);
            }
        }
    }

    /// Save what a group shows (and its playlist) under its monitor key.
    fn remember(&mut self, gi: usize) -> String {
        let key = self.forget(gi);
        let run = &self.groups[gi];
        if let Some(id) = run.w.shown.current.clone() {
            self.saved.insert(key.clone(), id);
        }
        if let Some(p) = &run.playlist {
            self.playlists.insert(key.clone(), p.name.clone());
        }
        key
    }

    /// Save what a playlist moved a group to, unless an application rule put that playlist there.
    fn save_shown(&mut self, gi: usize) {
        if self.groups[gi].load.base.is_none() && self.profile_load.base.is_none() {
            self.remember(gi);
            self.changed = true;
        }
    }

    fn audio_apps(&self) -> Vec<String> {
        self.listener.as_ref().map(crate::sound::Listener::playing_apps).unwrap_or_default()
    }

    /// The profile the application rules want: the first `load*` rule matching on any screen, when
    /// that is a `loadprofile` rule. A profile covers every screen, so **Apply to** does not limit it.
    fn wanted_profile(&self, audio_apps: &[String]) -> Option<LoadTarget> {
        let first = crate::ctl::matching_load_rule_with_procs(&self.application_rules, self.wl.state.windows(None), audio_apps, &self.running_procs.1);
        first.filter(|t| matches!(t, LoadTarget::Profile(_))).cloned()
    }

    /// The wallpaper or playlist the application rules want on group `gi`: the first `load*` rule
    /// matching on one of its screens, or on any screen when **Apply to** is All screens.
    fn wanted_on(&self, gi: usize, audio_apps: &[String]) -> Option<LoadTarget> {
        if self.wanted_profile(audio_apps).is_some() {
            return None;
        }
        let outputs = self.groups[gi].group.members.iter().filter_map(|m| self.region_output_id(m.0));
        let windows = outputs.flat_map(|out| self.wl.state.windows(self.playback_each.then_some(out)));
        let first = crate::ctl::matching_load_rule_with_procs(&self.application_rules, windows, audio_apps, &self.running_procs.1);
        first.filter(|t| !matches!(t, LoadTarget::Profile(_))).cloned()
    }

    /// Bring every screen in line with the `load*` application rules.
    fn follow_load_rules(&mut self, audio_apps: &[String], loud: Option<bool>, battery: bool) -> R<()> {
        let held = |eng: &Self, gi: usize| {
            let action = eng.group_action(gi, audio_apps, loud, battery);
            effective_action(action, eng.groups[gi].w.paused, eng.is_vram_paused()) >= Action::Pause
        };
        let want = self.wanted_profile(audio_apps);
        let step = self.profile_load.step(want.as_ref(), || (0..self.groups.len()).all(|gi| held(self, gi)));
        if step != LoadStep::Keep {
            self.profile_load.target = want.clone();
        }
        match (step, want) {
            (LoadStep::Restore, _) => self.leave_profile()?,
            (LoadStep::Load, Some(LoadTarget::Profile(name))) => {
                let res = crate::profile::load(&name).map_err(Into::into).and_then(|p| self.enter_profile(p));
                let failed = res.is_err();
                self.report_load(LoadTarget::Profile(name), res);
                if failed {
                    self.leave_profile()?;
                }
            }
            _ => {}
        }
        for gi in 0..self.groups.len() {
            let want = self.wanted_on(gi, audio_apps);
            let step = self.groups[gi].load.step(want.as_ref(), || held(self, gi));
            if step != LoadStep::Keep {
                self.groups[gi].load.target = want.clone();
            }
            match (step, want) {
                (LoadStep::Restore, _) => self.leave_target(gi),
                (LoadStep::Load, Some(target)) => {
                    let res = self.enter_target(gi, &target);
                    if res.is_err() {
                        self.leave_target(gi);
                    }
                    self.report_load(target, res);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn report_load(&mut self, target: LoadTarget, res: R<()>) {
        match res {
            Ok(()) => _ = self.load_warned.remove(&target),
            Err(e) => {
                if !self.load_warned.contains(&target) {
                    eprintln!("rust-lwpe: application rule could not load {target}: {e}");
                    self.load_warned.insert(target);
                }
            }
        }
    }

    /// Take what the user has on group `gi`: what a rule set aside, else what it shows.
    fn take_base(&mut self, gi: usize) -> Base {
        let run = &mut self.groups[gi];
        run.load.base.take().unwrap_or_else(|| Base {
            loaded: run.w.shown.loaded.clone(),
            preset_overrides: run.w.shown.preset_overrides.clone(),
            video_loop: run.w.video_loop,
            playlist: run.playlist.take(),
        })
    }

    fn put_back(&mut self, gi: usize, base: Base) {
        self.groups[gi].playlist = None;
        self.groups[gi].w.video_loop = base.video_loop;
        let restored = match &base.loaded {
            Some((dir, assets)) => match self.load_group(gi, dir, assets.as_deref(), base.preset_overrides.as_ref()) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("rust-lwpe: could not restore {}: {e}", dir.display());
                    self.unload_group(gi);
                    false
                }
            },
            None => {
                self.unload_group(gi);
                true
            }
        };
        if restored {
            self.groups[gi].playlist = base.playlist;
        }
    }

    /// Show a rule's wallpaper or playlist on group `gi`. A target that cannot be found fails before
    /// anything changes; after a later failure, `leave_target` brings the user's wallpaper back.
    fn enter_target(&mut self, gi: usize, target: &LoadTarget) -> R<()> {
        match target {
            LoadTarget::Wallpaper(file) => {
                let dir = crate::ctl::resolve(file)?;
                let assets = self.assets.clone();
                let base = self.take_base(gi);
                let run = &mut self.groups[gi];
                run.load.base = Some(base);
                run.playlist = None;
                run.w.video_loop = true;
                self.load_group(gi, &dir, assets.as_deref(), None)
            }
            LoadTarget::Playlist(name) => {
                let list = playlist::load(name)?;
                if list.items.is_empty() {
                    return Err("it is empty".into());
                }
                let base = self.take_base(gi);
                self.groups[gi].load.base = Some(base);
                self.start(gi, name.clone(), None, list, false).map(drop)
            }
            LoadTarget::Profile(_) => Err("a profile covers every screen".into()),
        }
    }

    fn leave_target(&mut self, gi: usize) {
        if let Some(base) = self.groups[gi].load.base.take() {
            self.put_back(gi, base);
        }
    }

    fn swap_layout(&mut self, with: &mut Layout) {
        std::mem::swap(&mut self.displays, &mut with.displays);
        std::mem::swap(&mut self.splits, &mut with.splits);
        std::mem::swap(&mut self.flips, &mut with.flips);
        std::mem::swap(&mut self.muted_screens, &mut with.muted_screens);
        std::mem::swap(&mut self.saved, &mut with.saved);
        std::mem::swap(&mut self.playlists, &mut with.playlists);
    }

    /// Drop every group and build them again from the current layout.
    fn rebuild_groups(&mut self) -> R<()> {
        for run in std::mem::take(&mut self.groups) {
            self.drop_group(run);
        }
        self.regroup()
    }

    fn enter_profile(&mut self, profile: crate::profile::Profile) -> R<()> {
        let mut layout = Layout {
            displays: profile.displays,
            splits: profile.splits,
            saved: profile.screens,
            playlists: profile.playlists,
            ..Default::default()
        };
        self.swap_layout(&mut layout);
        // From one rule's profile to another, the user's layout is already set aside.
        if self.profile_load.base.is_none() {
            let groups = (0..self.groups.len()).map(|gi| (self.groups[gi].group.anchor_key.clone(), self.take_base(gi))).collect();
            self.profile_load.base = Some(ProfileBase { layout, groups });
        }
        self.profile_options = profile.options;
        self.rebuild_groups()
    }

    fn leave_profile(&mut self) -> R<()> {
        let Some(mut base) = self.profile_load.base.take() else { return Ok(()) };
        self.swap_layout(&mut base.layout);
        self.profile_options.clear();
        self.returning = base.groups;
        let res = self.rebuild_groups();
        self.returning.clear();
        res
    }

    /// A user command replaced what group `gi` shows: keep it, also after the rule that matches now ends.
    fn dismiss(&mut self, gi: usize) {
        let target = self.wanted_on(gi, &self.audio_apps());
        self.groups[gi].load = LoadState { target, base: None };
    }

    /// Before a user command that saves screens, playlists or displays: go back to the user's own
    /// layout, so the command changes and saves that, and leave the rule's profile until it matches anew.
    fn dismiss_profile(&mut self) -> R<()> {
        self.profile_load.target = self.wanted_profile(&self.audio_apps());
        self.leave_profile()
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

    pub fn is_recording(&self) -> bool {
        self.recording_enabled
    }

    pub fn set_recording(&mut self, mode: crate::ctl::Switch) -> bool {
        let on = mode.apply(self.recording_enabled);
        self.recording_enabled = on;
        for g in &mut self.groups {
            if !on {
                if let Some(pid) = g.w.renderer.audio_pid() {
                    g.w.frozen.retain(|&p| p != pid);
                }
                g.w.renderer.set_audio_recording(false);
                g.w.dirty = true;
            } else if g.w.paused_at.is_none() {
                g.w.renderer.set_audio_recording(true);
                g.w.dirty = true;
            }
        }
        on
    }

    pub fn is_vram_paused(&self) -> bool {
        self.pause_vram && self.vram.exhausted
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
        if name.is_some() {
            self.dismiss_profile()?;
        }
        let gi = match name {
            Some(_) => Some(self.target(name)?),
            None => None,
        };
        let mut flags: Vec<bool> = self.groups.iter().map(|g| g.w.muted).collect();
        let muted = apply_mute(&mut self.muted, &mut flags, gi, mode);
        let mut changed_keys = Vec::new();
        for (i, (g, m)) in self.groups.iter_mut().zip(flags).enumerate() {
            let changed = g.w.muted != m;
            g.w.muted = m;
            if gi.is_some() && (changed || Some(i) == gi) {
                let key = g.group.anchor_key.clone();
                if let Some(r) = self.regions.iter().find(|r| r.info.id == g.group.members[0].0) {
                    r.remove_aliases_from(&mut self.muted_screens);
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
                if let Some(r) = self.regions.iter().find(|r| r.info.id == g.group.members[0].0)
                    && r.lookup_in(&self.muted_screens).copied().unwrap_or(false)
                {
                    g.w.muted = true;
                }
            }
        }
        if !self.muted {
            if self.rules.audio >= Action::Mute && self.listener.is_none() {
                self.listener = Some(crate::sound::Listener::start_with(true, &self.application_rules));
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
        let is_muted = self.group_muted(&self.groups[gi]);
        let w = &self.groups[gi].w;
        if is_muted || w.shown.stopped || !w.tracks.is_empty() {
            return;
        }
        let Some((dir, global_assets)) = w.shown.loaded.clone() else { return };
        let (kind, file, _) = crate::ctl::project_meta(&dir);
        let content = crate::ctl::content_dir(&dir);
        let overrides = playlist::merge_overrides(self.wallpaper_props(&dir), w.shown.preset_overrides.as_ref());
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
        self.dismiss_profile()?;
        let groups: Vec<Group> = self.groups.iter().map(|g| g.group.clone()).collect();
        let (key, of) = screens::validate_flip_regions(&self.regions, &self.displays, &groups, name)?;
        let region = self.regions.iter().find(|r| r.info.name == name).ok_or("screen not connected")?.clone();
        let id = region.info.id;
        let cur = region.lookup_in(&self.flips).copied().unwrap_or(false);
        let next = mode.apply(cur);
        region.remove_aliases_from(&mut self.flips);
        if next {
            self.flips.insert(key.clone(), true);
        } else {
            self.flips.remove(&key);
        }
        region.remove_aliases_from(&mut self.displays);
        self.displays.insert(key.clone(), Mode::Duplicate(of));
        let gi = self.groups.iter().position(|g| g.group.members.iter().any(|m| m.0 == id)).ok_or("screen not connected")?;
        if next {
            self.groups[gi].flipped.insert(id);
        } else {
            self.groups[gi].flipped.remove(&id);
        }
        self.groups[gi].w.dirty = true;
        self.mark_group_outputs_dirty(gi);
        if !self.groups[gi].w.web.is_empty()
            && let Some((dir, assets)) = self.groups[gi].w.shown.loaded.clone()
        {
            let preset = self.groups[gi].w.shown.preset_overrides.clone();
            self.load_group(gi, &dir, assets.as_deref(), preset.as_ref())?;
        }
        Ok((next, key))
    }

    fn reload_group_from_state(&mut self, gi: usize) {
        self.dismiss(gi);
        let Some(region) = self.region_by_id(self.groups[gi].group.members[0].0) else { return };
        let has_wp = region.lookup_in(&self.saved).is_some();
        let has_pl = region.lookup_in(&self.playlists).is_some();
        if !has_wp && !has_pl {
            self.unload_group(gi);
            return;
        }
        self.groups[gi].playlist = None;
        self.groups[gi].w.paused = false;
        self.restore(gi, false);
    }

    /// Copy `from`'s wallpaper and playlist assignments to `to`.
    /// Switches `to` to `own` (clearing any clone flip) and returns the updated display key to persist.
    pub fn copy(&mut self, from: &str, to: &str) -> R<Vec<String>> {
        self.dismiss_profile()?;
        let find = |n: &str| {
            self.regions.iter().position(|r| r.info.name == n).ok_or_else(|| {
                let names: Vec<_> = self.regions.iter().map(|r| r.info.name.as_str()).collect();
                format!("screen {n} not connected (have {names:?})")
            })
        };
        let src_idx = find(from)?;
        let dst_idx = find(to)?;
        if src_idx == dst_idx {
            return Err("cannot copy a display to itself".into());
        }
        let src_id = self.regions[src_idx].info.id;
        let dst_region = self.regions[dst_idx].clone();
        let dst_id = dst_region.info.id;
        let src_gi = self.groups.iter().position(|g| g.group.members.iter().any(|m| m.0 == src_id)).ok_or("no screens connected")?;
        let dst_gi = self.groups.iter().position(|g| g.group.members.iter().any(|m| m.0 == dst_id)).ok_or("no screens connected")?;
        let src_anchor_id = self.groups[src_gi].group.members[0].0;
        if src_anchor_id == dst_id {
            return Err("cannot copy a display onto its own source display".into());
        }
        let src_anchor_key = self.groups[src_gi].group.anchor_key.clone();
        let dst_key = dst_region.key.clone();
        let dst_was_anchor = self.groups[dst_gi].group.members[0].0 == dst_id;
        if let Some(src_region) = self.region_by_id(src_anchor_id).cloned() {
            if let Some(wp) = src_region.lookup_in(&self.saved).cloned() {
                src_region.remove_aliases_from(&mut self.saved);
                self.saved.insert(src_anchor_key.clone(), wp);
            }
            if let Some(pl) = src_region.lookup_in(&self.playlists).cloned() {
                src_region.remove_aliases_from(&mut self.playlists);
                self.playlists.insert(src_anchor_key.clone(), pl);
            }
        }
        let dst_muted = dst_region.lookup_in(&self.muted_screens).copied().unwrap_or(false);
        dst_region.remove_aliases_from(&mut self.saved);
        dst_region.remove_aliases_from(&mut self.playlists);
        dst_region.remove_aliases_from(&mut self.displays);
        dst_region.remove_aliases_from(&mut self.flips);
        dst_region.remove_aliases_from(&mut self.muted_screens);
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
        self.dismiss_profile()?;
        let gi_a = self.target(Some(a))?;
        let gi_b = self.target(Some(b))?;
        if gi_a == gi_b {
            return Err("cannot swap a display with itself".into());
        }
        let (key_a, id_a) = (self.groups[gi_a].group.anchor_key.clone(), self.groups[gi_a].group.members[0].0);
        let (key_b, id_b) = (self.groups[gi_b].group.anchor_key.clone(), self.groups[gi_b].group.members[0].0);
        for (key, id) in [(&key_a, id_a), (&key_b, id_b)] {
            if let Some(region) = self.region_by_id(id).cloned() {
                if let Some(wp) = region.lookup_in(&self.saved).cloned() {
                    region.remove_aliases_from(&mut self.saved);
                    self.saved.insert(key.clone(), wp);
                }
                if let Some(pl) = region.lookup_in(&self.playlists).cloned() {
                    region.remove_aliases_from(&mut self.playlists);
                    self.playlists.insert(key.clone(), pl);
                }
            }
        }
        screens::swap_assignments(&mut self.saved, &mut self.playlists, &key_a, &key_b)?;
        self.reload_group_from_state(gi_a);
        self.reload_group_from_state(gi_b);
        Ok(())
    }

    /// Split a monitor (`DP-1`) into a grid or unsplit it, or add, move or remove a split line there or at one of
    /// its regions (`DP-1#2`) or lines (`DP-1/L`). What the other regions show and have saved stays with them.
    pub fn edit_split(&mut self, target: &str, edit: &Edit) -> R<SplitChange> {
        self.dismiss_profile()?;
        let phys = self.physical_infos();
        let (idx, at) = match phys.iter().position(|s| s.name == target) {
            Some(i) => (i, Target::Monitor),
            None => Target::parse(target)
                .and_then(|(name, at)| Some((phys.iter().position(|s| s.name == name)?, at)))
                .ok_or_else(|| format!("screen {target} not connected (have {:?})", phys.iter().map(|s| s.name.as_str()).collect::<Vec<_>>()))?,
        };
        let phys_keys = screens::keys(&phys);
        let (info, key) = (&phys[idx], phys_keys[idx].clone());
        let before = screens::lookup(&self.splits, &key, info).cloned().unwrap_or_default();
        let (split, moved) = before.edit(&at, edit).map_err(|e| format!("cannot split {target}: {e}"))?;
        let (twins, materialized_state) = if let Some(plain) = split::plain_key_of(&key, &info.name) {
            let twins: Vec<String> = phys
                .iter()
                .zip(&phys_keys)
                .filter(|(s, k)| split::plain_key_of(k, &s.name) == Some(plain))
                .map(|(_, k)| k.clone())
                .collect();
            let changed = materialize_plain_state(
                plain,
                &twins,
                &mut self.splits,
                &mut self.saved,
                &mut self.playlists,
                &mut self.displays,
                &mut self.flips,
                &mut self.muted_screens,
                &mut self.logon_done,
            );
            (twins, changed)
        } else {
            (Vec::new(), false)
        };
        let renumber = Renumber::new(&key, &info.name, &before, moved, |i| {
            let r = self.regions.iter().find(|r| r.output_id == info.id && r.index == i)?;
            match r.lookup_in(&self.displays)? {
                Mode::Own => None,
                Mode::Duplicate(of) | Mode::Extend(of) => Some(of.clone()),
            }
        });
        let state_changed = materialized_state || renumber.is_some();
        if let Some(r) = &renumber {
            self.renumber_regions(info.id, r);
        }
        apply_split_map(&mut self.splits, &key, info, split.clone());
        let output = info.name.clone();
        self.regroup()?;
        Ok(SplitChange { key, output, twins, split, renumber, state_changed })
    }

    /// Give the regions of `output` their new numbers. They keep their ids, so what they show plays on.
    fn renumber_regions(&mut self, output: u32, r: &Renumber) {
        renumber_state(
            output,
            r,
            &mut self.saved,
            &mut self.playlists,
            &mut self.displays,
            &mut self.flips,
            &mut self.muted_screens,
            &mut self.logon_done,
            &mut self.region_ids,
        );
    }

    /// Advance to the next wallpaper in the active playlist, or in the supported Workshop library.
    /// A playlist that an application rule put there moves on without being saved; a rule's wallpaper
    /// makes way for the user's own playlist or wallpaper, which then moves on.
    pub fn next(&mut self, name: Option<&str>) -> R<String> {
        let mut gi = self.target(name)?;
        if self.groups[gi].playlist.is_none() {
            self.dismiss_profile()?;
            gi = self.target(name)?;
            self.leave_target(gi);
            self.dismiss(gi);
        }
        if let Some(mut p) = self.groups[gi].playlist.take() {
            if p.list.is_scheduled() {
                let pname = p.name.clone();
                let why = if p.list.mode == playlist::Mode::DayOfWeek { "day of week" } else { "time of day" };
                self.groups[gi].playlist = Some(p);
                return Err(format!("playlist {pname} changes by {why}").into());
            }
            let now = Instant::now();
            if p.list.mode == playlist::Mode::DayNight {
                // Paused playback does not follow day and night, so look before choosing.
                if p.list.daynight_source == playlist::DayNightSource::Theme && self.groups[gi].w.paused {
                    self.theme.read_now();
                }
                p.period = self.theme.period_for(&p.list);
                p.checked = now;
            }
            let has_shown = self.groups[gi].w.shown.current.is_some();
            match p.next_step(has_shown, now, playlist::random()) {
                NextStep::EmptyHalf { had_item } => {
                    self.groups[gi].playlist = Some(p);
                    if had_item {
                        self.clear_group_wallpaper(gi);
                        self.save_shown(gi);
                    }
                    return Err("no wallpaper in the current day/night half".into());
                }
                NextStep::Keep => {
                    let id = self.groups[gi].w.shown.current.clone().unwrap_or_default();
                    self.groups[gi].playlist = Some(p);
                    return Ok(id);
                }
                NextStep::Show(next) => match self.show(gi, &p.list, next, p.period) {
                    Ok(i) => {
                        p.at = Some(i);
                        p.since = Instant::now();
                        self.groups[gi].w.paused = false;
                        let id = self.groups[gi].w.shown.current.clone().unwrap_or_default();
                        self.groups[gi].playlist = Some(p);
                        self.save_shown(gi);
                        return Ok(id);
                    }
                    Err(e) => {
                        self.groups[gi].playlist = Some(p);
                        return Err(e);
                    }
                },
            }
        }
        let ids: Vec<String> = crate::ctl::items().into_iter().filter(crate::ctl::Item::supported).map(|i| i.id).collect();
        let next_id = next_item(&ids, self.groups[gi].w.shown.current.as_deref()).ok_or("no supported wallpapers found")?.to_string();
        let dir = crate::ctl::resolve(&next_id)?;
        let assets = self.assets.clone();
        self.groups[gi].w.video_loop = true;
        self.load_group(gi, &dir, assets.as_deref(), None)?;
        self.groups[gi].w.paused = false;
        self.remember(gi);
        self.changed = true;
        Ok(next_id)
    }

    /// Apply a saved profile: replace display layout, splits, saved wallpapers, and playlists, then regroup and reload screens.
    /// It replaces whatever an application rule loaded, and what that rule would have restored.
    pub fn apply_profile(
        &mut self,
        displays: HashMap<String, Mode>,
        splits: HashMap<String, Split>,
        saved: HashMap<String, String>,
        playlists: HashMap<String, String>,
    ) -> R<()> {
        self.swap_layout(&mut Layout { displays, splits, saved, playlists, ..Default::default() });
        self.profile_load = LoadState { target: self.wanted_profile(&self.audio_apps()), base: None };
        self.profile_options.clear();
        self.rebuild_groups()?;
        for gi in 0..self.groups.len() {
            self.dismiss(gi);
        }
        Ok(())
    }

    /// Play a wallpaper folder on screen `name` (None: the first screen). Returns the monitor key it is saved under.
    pub fn load(&mut self, name: Option<&str>, dir: &Path, global_assets: Option<&Path>) -> R<String> {
        self.dismiss_profile()?;
        self.assets = global_assets.map(Path::to_owned);
        self.sync_hdr_states()?;
        let gi = self.target(name)?;
        self.groups[gi].w.video_loop = true;
        self.load_group(gi, dir, global_assets, None)?;
        self.groups[gi].w.paused = false;
        self.groups[gi].playlist = None;
        self.dismiss(gi);
        Ok(self.remember(gi))
    }

    /// Release any loaded wallpaper on group `gi` and clear its screens to black,
    /// keeping any active playlist and manual pause flag intact.
    fn clear_group_wallpaper(&mut self, gi: usize) {
        let gpu = self.gpu.as_ref().expect("gpu");
        let run = &mut self.groups[gi];
        run.w.set_paused(false);
        kill_web(run);
        run.w.drop_sound();
        run.w.renderer.unload(gpu);
        run.w.mouse = false;
        run.pic_ready = false;
        (run.w.shown, run.w.dirty) = (Shown::default(), true);
        self.reclaim_screens(gi);
        trim();
    }

    fn unload_group(&mut self, gi: usize) {
        self.clear_group_wallpaper(gi);
        self.groups[gi].w.paused = false;
        self.groups[gi].playlist = None;
    }

    pub fn unload(&mut self, name: Option<&str>) -> R<String> {
        self.dismiss_profile()?;
        let gi = self.target(name)?;
        self.unload_group(gi);
        self.dismiss(gi);
        Ok(self.forget(gi))
    }

    /// Drop what screens.json and playlists.json hold for a group's anchor under its key or aliases.
    fn forget(&mut self, gi: usize) -> String {
        let key = self.groups[gi].group.anchor_key.clone();
        let region = self.region_by_id(self.groups[gi].group.members[0].0).cloned();
        for m in [&mut self.saved, &mut self.playlists] {
            m.remove(&key);
            if let Some(r) = &region {
                r.remove_aliases_from(m);
            }
        }
        key
    }

    /// One entry per logical screen/region for `status`.
    pub fn status(&self) -> Vec<serde_json::Value> {
        let infos = self.infos();
        let first = screens::first(&infos);
        let name = |id: u32| self.region_by_id(id).map(|r| r.info.name.clone());
        self.regions
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let mode = r.lookup_in(&self.displays).cloned().unwrap_or_else(|| {
                    if Some(i) == first || r.split.is_active() {
                        Mode::Own
                    } else {
                        Mode::Duplicate(first.map(|f| self.regions[f].key.clone()).unwrap_or_default())
                    }
                });
                let (mode, of) = match mode {
                    Mode::Own => ("own", None),
                    Mode::Duplicate(o) => ("duplicate", Some(o)),
                    Mode::Extend(o) => ("extend", Some(o)),
                };
                let g = self.groups.iter().find(|g| g.group.members.iter().any(|m| m.0 == r.info.id));
                let screen_muted = r.lookup_in(&self.muted_screens).copied().unwrap_or(false);
                let mut entry = serde_json::json!({
                    "name": r.info.name,
                    "key": r.key,
                    "physical_name": r.physical_name,
                    "physical_key": r.physical_key,
                    "mode": mode,
                    "of": of,
                    "anchor": g.and_then(|g| name(g.group.members[0].0)),
                    "playing": g.and_then(|g| g.w.shown.current.clone()),
                    "playlist": g.and_then(|g| g.playlist.as_ref().map(|p| p.name.clone())),
                    "paused": g.is_some_and(|g| g.w.paused),
                    "vram_paused": self.is_vram_paused(),
                    "muted": g.is_some_and(|g| self.group_muted(g)),
                    "screen_muted": screen_muted,
                    "flip": g.is_some_and(|g| g.flipped.contains(&r.info.id)),
                    "hdr": self.screens.get(&r.output_id).is_some_and(Screen::is_hdr),
                    "hdr_supported": hdr_stack_supported(
                        self.wl.output_supports_hdr(r.output_id),
                        self.gpu.as_ref().is_some_and(|g| g.has_swapchain_colorspace),
                    ),
                    "size": r.info.size,
                    "position": r.info.pos,
                });
                if r.split.is_active() {
                    let origin = self.regions.iter().find(|o| o.output_id == r.output_id).map_or(r.info.pos, |o| o.info.pos);
                    entry["split"] = r.split.to_json();
                    entry["region"] = serde_json::json!(r.index + 1);
                    entry["region_path"] = serde_json::json!(r.split.path(r.index));
                    entry["region_rect"] = serde_json::json!([r.info.pos[0] - origin[0], r.info.pos[1] - origin[1], r.info.size[0], r.info.size[1]]);
                }
                entry
            })
            .collect()
    }

    /// The first screen's wallpaper and size, for older front ends.
    pub fn first(&self) -> (Option<String>, [u32; 2]) {
        let infos = self.infos();
        let Some(fi) = screens::first(&infos) else { return (None, [0, 0]) };
        let r = &self.regions[fi];
        let playing = self.groups.iter().find(|g| g.group.members.iter().any(|m| m.0 == r.info.id)).and_then(|g| g.w.shown.current.clone());
        let ext = self.screens.get(&r.output_id).map(Screen::extent).unwrap_or_default();
        let size = if r.split.is_active() {
            let [_, _, w, h] = r.rect(ext);
            [w, h]
        } else {
            ext
        };
        (playing, size)
    }

    fn stop_group(&mut self, gi: usize) {
        let gpu = self.gpu.as_ref().expect("gpu");
        let run = &mut self.groups[gi];
        if !run.w.shown.stopped && run.w.shown.current.is_some() {
            let had_web = !run.w.web.is_empty();
            // Thaw first: a frozen helper's children would outlive it.
            run.w.set_paused(false);
            kill_web(run);
            run.w.drop_sound();
            run.w.renderer.unload(gpu);
            run.pic_ready = false;
            run.w.shown.stopped = true;
            if had_web {
                for out_id in member_outputs(&self.groups[gi].group, &self.regions) {
                    self.sync_output_mouse(out_id);
                }
            }
            self.mark_group_outputs_dirty(gi);
            trim();
        }
    }

    /// Load a stopped group's wallpaper again. Returns whether it did; a failure is reported once and not retried.
    fn restart(&mut self, gi: usize) -> bool {
        let Some((dir, assets, preset)) = self.groups[gi].w.shown.to_restart() else { return false };
        let res = self.load_group(gi, &dir, assets.as_deref(), preset.as_ref());
        if let Err(e) = &res {
            eprintln!("rust-lwpe: could not restart {}: {e}", dir.display());
            self.groups[gi].w.shown.stopped = false;
        }
        res.is_ok()
    }

    /// Every `VRAM_POLL_INTERVAL`, look whether GPU memory ran out, and if so unload every wallpaper.
    /// Returns whether it just recovered, or the setting was turned off, so the wallpapers have to load again.
    fn check_vram(&mut self) -> R<bool> {
        if !self.pause_vram && !self.vram.exhausted {
            self.vram = VramGuard::default();
            return Ok(false);
        }
        let due = if self.pause_vram { self.vram_check.is_none_or(|t| t.elapsed() >= VRAM_POLL_INTERVAL) } else { true };
        if !due {
            return Ok(false);
        }
        self.vram_check = Some(Instant::now());
        let usage = self.gpu.as_ref().and_then(Gpu::vram_usage);
        let mib = usage.map(|u| format!(" ({} / {} MiB)", u.used_bytes / MIB, u.budget_bytes / MIB)).unwrap_or_default();
        match self.vram.step(self.pause_vram, usage) {
            VramStep::Keep => Ok(false),
            VramStep::Unload { notify } => {
                eprintln!("rust-lwpe: warning: VRAM exhausted{mib}; unloading wallpapers until memory frees up");
                if notify {
                    run_detached(vram_notification(), &NOTIFYING);
                }
                // Thaw first: a frozen helper's children would outlive it.
                self.groups.iter_mut().for_each(|g| g.w.set_paused(false));
                let web = self.groups.iter().any(|g| !g.w.web.is_empty());
                // Read again right around the unload, to count as little as possible of what others do.
                let before = self.gpu.as_ref().and_then(Gpu::vram_usage);
                for gi in 0..self.groups.len() {
                    self.stop_group(gi);
                    self.fit_picture(gi)?;
                }
                // The screens keep the last frame shown.
                self.screens.values_mut().for_each(|sc| sc.dirty = false);
                let after = self.gpu.as_ref().and_then(Gpu::vram_usage);
                self.vram.unloaded(before, after, web);
                Ok(false)
            }
            VramStep::Reload => {
                let why = if self.pause_vram { "VRAM recovered" } else { "VRAM is no longer watched" };
                eprintln!("rust-lwpe: {why}{mib}; loading wallpapers again");
                for gi in 0..self.groups.len() {
                    self.fit_picture(gi)?;
                }
                Ok(true)
            }
        }
    }

    /// After GPU memory recovered, load what group `gi` is to show. A paused group gets its textures
    /// back and stays paused; see `loads_on_recovery` for those that stay unloaded.
    fn reload(&mut self, gi: usize, action: Action) -> R<()> {
        let effective = effective_action(action, self.groups[gi].w.paused, false);
        let video = self.groups[gi].w.shown.kind == "video";
        if !loads_on_recovery(&self.groups[gi].w.shown.kind, effective) || !self.restart(gi) || effective < Action::Pause {
            return Ok(());
        }
        let run = &mut self.groups[gi];
        // Its picture is new. Without a frame in it, a split screen would show the group black. A video
        // has no frame yet.
        if !video && run.picture.is_some() {
            if run.w.renderer.animated {
                run.w.renderer.update(self.gpu.as_ref().expect("gpu"), 0.0);
            }
            self.draw_picture(gi)?;
        }
        self.groups[gi].w.set_paused(true);
        Ok(())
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
        if self.gpu.is_none() {
            return Ok(Duration::from_millis(250));
        }
        let now = Instant::now();
        let hdr_changed = self.wl.state.has_hdr_changes();
        let need_hdr_sync = hdr_changed || {
            let want = self.resolved_hdr_outputs();
            self.screens.iter().any(|(&id, sc)| {
                let w = want.get(&id).copied().unwrap_or(false);
                screen_should_attempt_hdr_recreate(
                    sc.swapchain_matches_target(),
                    w,
                    sc.is_hdr(),
                    sc.hdr_requested,
                    sc.hdr_fallback,
                    &sc.recreate_backoff,
                    now,
                ) || (sc.is_hdr() && sc.last_hdr_metadata_params != Some(self.wl.output_hdr_params(id)))
            })
        };
        if need_hdr_sync {
            self.sync_hdr_states()?;
        }
        let to_resize: Vec<(u32, (u32, u32))> = self
            .screens
            .iter()
            .filter_map(|(&id, sc)| {
                let size = self.wl.configured(&sc.surface)?;
                ([size.0, size.1] != sc.extent() && size.0 > 0 && size.1 > 0).then_some((id, size))
            })
            .collect();
        let mut resized_outputs = HashSet::new();
        let mut format_changed = Vec::new();
        let mut any_resize_fallback = false;
        let want_resize = if to_resize.is_empty() { HashMap::new() } else { self.resolved_hdr_outputs() };
        if let Some(gpu) = self.gpu.as_ref() {
            for (id, size) in to_resize {
                let want_hdr = want_resize.get(&id).copied().unwrap_or(false);
                let hdr_params = self.wl.output_hdr_params(id);
                let Some(sc) = self.screens.get_mut(&id) else { continue };
                let old_state = sc.swapchain_state();
                let old_fallback = sc.hdr_fallback;
                let transparent = sc.transparent;
                sc.recreate_backoff.reset();
                if sc.try_recreate_with_options(gpu, id, size, transparent, want_hdr, hdr_params)? {
                    sc.dirty = true;
                    resized_outputs.insert(id);
                    if sc.swapchain_state() != old_state {
                        format_changed.push(id);
                    }
                    if sc.hdr_fallback && !old_fallback {
                        any_resize_fallback = true;
                    }
                }
            }
        }
        if any_resize_fallback {
            self.sync_hdr_states()?;
        } else {
            for id in format_changed {
                self.rebuild_group_renderers_for_output(id)?;
            }
        }
        self.refit_groups_on(&resized_outputs)?;
        if std::mem::take(&mut self.wl.state.pointer_moved)
            && let (Some(on), Some(p)) = (self.wl.state.pointer_on, self.wl.state.pointer)
            && let Some(sc) = self.screens.get(&on)
        {
            let extent = sc.extent();
            let out_regions: Vec<&Region> = self.regions.iter().filter(|r| r.output_id == on).collect();
            if let Some((region, local_p, reg_ext)) = pointer_to_region(p, extent, &out_regions) {
                let target_id = region.info.id;
                let down = self.wl.state.pointer_down;
                if !down {
                    for g in &mut self.groups {
                        if g.group.members.iter().any(|m| out_regions.iter().any(|r| r.info.id == m.0)) {
                            g.w.renderer.pointer_down = false;
                        }
                    }
                }
                if let Some(g) = self.groups.iter_mut().find(|g| g.group.members.iter().any(|m| m.0 == target_id))
                    && (!self.window_mode || g.w.mouse)
                {
                    let rect = g.group.members.iter().find(|m| m.0 == target_id).map(|m| m.1).unwrap_or_default();
                    let mapped = if g.group.shared {
                        to_picture_flipped(local_p, rect, reg_ext, g.flipped.contains(&target_id))
                    } else if g.flipped.contains(&target_id) {
                        [reg_ext[0] as f32 - local_p[0], local_p[1]]
                    } else {
                        local_p
                    };
                    (g.w.renderer.pointer, g.w.renderer.pointer_down) = (Some(mapped), down);
                    g.w.dirty |= g.w.renderer.uses_pointer;
                }
            }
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
        let recovered = self.check_vram()?;
        let need_loud = self.rules.audio > Action::Mute || (self.rules.audio == Action::Mute && !self.muted);
        if self.listener.is_none() && self.application_rules.iter().any(|r| r.condition == crate::ctl::AppCondition::Audio) {
            self.listener = Some(crate::sound::Listener::start_with(need_loud, &self.application_rules));
        }
        if let Some(l) = &self.listener {
            l.set_sample_loudness(need_loud);
        }
        let audio_apps = self.audio_apps();
        let loud = self.listener.as_ref().and_then(|l| l.loud());
        let has_running_rule = crate::ctl::has_running_rule(&self.application_rules);
        let now = Instant::now();
        if should_poll_procs(has_running_rule, self.running_procs.0, now) {
            self.running_procs = (Some(now), crate::ctl::poll_running_processes(&self.application_rules));
        } else if !has_running_rule && !self.running_procs.1.is_empty() {
            self.running_procs = (None, Vec::new());
        }
        if self.application_rules.iter().any(|r| matches!(r.action, RuleAction::Load(_))) {
            self.follow_load_rules(&audio_apps, loud, battery)?;
        }
        let mut sleep = Duration::from_millis(250);
        for gi in 0..self.groups.len() {
            let action = self.group_action(gi, &audio_apps, loud, battery);
            if recovered {
                self.reload(gi, action)?;
            }
            sleep = sleep.min(self.tick_group(gi, action, fps)?);
        }
        let pic_outputs: Vec<u32> = self
            .screens
            .keys()
            .copied()
            .filter(|&id| self.output_needs_composite(id))
            .collect();
        for out_id in pic_outputs {
            if self.screens.get(&out_id).is_some_and(|sc| sc.dirty && self.wl.frame_done(&sc.surface)) {
                self.composite_output(out_id)?;
            }
        }
        let sleep = if self.screens.values().any(|sc| sc.recreate_backoff.is_active()) {
            let end = Instant::now();
            let want = self.resolved_hdr_outputs();
            clamp_sleep_for_backoff(
                sleep,
                self.screens.iter_mut().map(|(&id, sc)| {
                    let w = want.get(&id).copied().unwrap_or(false);
                    screen_backoff_remaining(
                        sc.swapchain_matches_target(),
                        w,
                        sc.is_hdr(),
                        sc.hdr_requested,
                        sc.hdr_fallback,
                        &mut sc.recreate_backoff,
                        end,
                    )
                }),
            )
        } else {
            sleep
        };
        Ok(sleep)
    }

    /// What the playback rules ask of group `gi`: the weakest action over its screens.
    fn group_action(&self, gi: usize, audio_apps: &[String], loud: Option<bool>, battery: bool) -> Action {
        self.groups[gi]
            .group
            .members
            .iter()
            .map(|m| {
                let Some(out_id) = self.region_output_id(m.0) else { return Action::Run };
                let asleep = self.rules.sleep != Action::Run
                    && if self.wl.state.dpms_supported(out_id) {
                        self.wl.state.asleep(out_id)
                    } else {
                        self.wl.state.outputs.get(&out_id).is_some_and(|o| self.sleep.1.get(&o.info.name).copied().unwrap_or(false))
                    };
                let on = self.playback_each.then_some(out_id);
                crate::ctl::action_with_apps_audio_and_procs(self.rules, &self.application_rules, self.wl.state.windows(on), audio_apps, &self.running_procs.1, loud, battery, asleep)
            })
            .min()
            .unwrap_or(Action::Run)
    }

    fn tick_group(&mut self, gi: usize, action: Action, fps: f32) -> R<Duration> {
        let idle = Duration::from_millis(250);
        let vram_paused = self.is_vram_paused();
        let base_muted = self.group_muted(&self.groups[gi]);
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
            // A paused group does not hold a transition's frames: it shows the new wallpaper on resume.
            if w.renderer.in_transition() {
                w.renderer.end_transition(self.gpu.as_ref().expect("gpu"));
                w.dirty = true;
            }
            match (fading, effective) {
                (true, _) => {}
                (_, Action::Stop) => self.stop_group(gi),
                _ => {
                    w.set_paused(true);
                    if !self.groups[gi].w.web.is_empty() && self.groups[gi].w.reap_web() {
                        self.reclaim_screens(gi);
                    }
                    if !vram_paused {
                        self.tick_playlist(gi, true);
                    }
                }
            }
            return Ok(idle);
        }
        w.set_paused(false);
        w.renderer.set_audio_recording(self.recording_enabled);
        self.tick_playlist(gi, false);
        self.restart(gi);
        if !self.groups[gi].w.web.is_empty() {
            if self.groups[gi].w.reap_web() {
                self.reclaim_screens(gi);
            }
            return Ok(idle);
        }
        let w = &mut self.groups[gi].w;
        let animated = w.renderer.animated;
        let transitioning = w.renderer.in_transition();
        let has_picture = self.groups[gi].picture.is_some();
        let member_states: Vec<(bool, bool)> = self.groups[gi]
            .group
            .members
            .iter()
            .map(|m| {
                self.region_output_id(m.0)
                    .and_then(|out| self.screens.get(&out))
                    .map_or((false, false), |sc| (sc.has_swapchain(), self.wl.frame_done(&sc.surface)))
            })
            .collect();
        let (has_swapchain, ready) = group_draw_readiness(has_picture, &member_states);
        let has_wallpaper = self.groups[gi].w.shown.current.is_some();
        let web = self.groups[gi].w.shown.kind == "web";
        let w = &mut self.groups[gi].w;
        if (animated || transitioning || w.dirty) && ready {
            if !should_render_picture(has_picture, has_wallpaper, web) {
                self.groups[gi].pic_ready = false;
                self.groups[gi].w.dirty = false;
                self.mark_group_outputs_dirty(gi);
                return Ok(idle);
            }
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
            let presented = if has_picture {
                self.draw_picture(gi)?;
                true
            } else {
                self.draw_direct(gi)?
            };
            let w = &mut self.groups[gi].w;
            w.sync_sound();
            w.dirty = next_wallpaper_dirty(w.dirty, presented);
        }
        if self.groups[gi].playlist.as_ref().is_some_and(|p| p.list.video_sequence)
            && self.groups[gi].w.renderer.video_ended()
        {
            let (day, weekday) = match self.groups[gi].playlist.as_ref().map(|p| p.list.mode) {
                Some(playlist::Mode::Daytime) => (playlist::today(), 0),
                Some(playlist::Mode::DayOfWeek) => (0.0, playlist::today_weekday()),
                _ => (0.0, 0),
            };
            self.advance(gi, day, weekday);
            return Ok(group_sleep(true, has_swapchain, fps, idle));
        }
        Ok(group_sleep(animated || transitioning, has_swapchain, fps, idle))
    }

    fn draw_picture(&mut self, gi: usize) -> R<()> {
        let gpu = self.gpu.as_ref().expect("gpu");
        let d = &gpu.device;
        let anchor_out = self.region_output_id(self.groups[gi].group.members[0].0);
        let Some(anchor) = anchor_out.and_then(|id| self.screens.get(&id)) else { return Ok(()) };
        let run = &mut self.groups[gi];
        let Some(pic) = run.picture.as_ref() else { return Ok(()) };
        let time = if test_time().is_some() { run.w.clock } else { run.w.start.elapsed().as_secs_f32() } * run.w.rate;
        unsafe {
            d.wait_for_fences(&[anchor.fence], true, u64::MAX)?;
            d.reset_fences(&[anchor.fence])?;
            d.reset_command_buffer(anchor.cb, vk::CommandBufferResetFlags::empty())?;
            d.begin_command_buffer(anchor.cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
            run.w.renderer.record(gpu, anchor.cb, pic.image, pic.rt_view, vk::Extent2D { width: pic.width, height: pic.height }, time);
            d.end_command_buffer(anchor.cb)?;
            let cbs = [anchor.cb];
            d.queue_submit(gpu.queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], anchor.fence)?;
            d.wait_for_fences(&[anchor.fence], true, u64::MAX)?;
        }
        run.pic_ready = true;
        self.mark_group_outputs_dirty(gi);
        Ok(())
    }

    fn draw_direct(&mut self, gi: usize) -> R<bool> {
        let gpu = self.gpu.as_ref().expect("gpu");
        let d = &gpu.device;
        let anchor_out = self.region_output_id(self.groups[gi].group.members[0].0);
        let Some(anchor_id) = anchor_out else { return Ok(false) };
        let Some(anchor) = self.screens.get(&anchor_id) else { return Ok(false) };
        if self.wl.is_hidden(&anchor.surface) {
            return Ok(false);
        }
        let Some(swap) = anchor.sc.as_ref() else { return Ok(false) };
        let is_hdr = swap.hdr;
        let run = &mut self.groups[gi];
        let time = if test_time().is_some() { run.w.clock } else { run.w.start.elapsed().as_secs_f32() } * run.w.rate;
        let mut hdr_surface_lost = false;
        let mut presented = false;
        unsafe {
            d.wait_for_fences(&[anchor.fence], true, u64::MAX)?;
            let i = match gpu.swap_fn.acquire_next_image(swap.swapchain, u64::MAX, anchor.acquired, vk::Fence::null()) {
                Ok((i, _)) => i,
                Err(vk::Result::ERROR_SURFACE_LOST_KHR) if is_hdr => {
                    hdr_surface_lost = true;
                    0
                }
                Err(e) => {
                    if e != vk::Result::ERROR_OUT_OF_DATE_KHR {
                        eprintln!("rust-lwpe: acquire failed: {e}");
                    }
                    return Ok(false);
                }
            };
            if !hdr_surface_lost {
                d.reset_fences(&[anchor.fence])?;
                d.reset_command_buffer(anchor.cb, vk::CommandBufferResetFlags::empty())?;
                d.begin_command_buffer(anchor.cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
                run.w.renderer.record(gpu, anchor.cb, swap.images[i as usize], swap.views[i as usize], swap.extent, time);
                d.end_command_buffer(anchor.cb)?;
                let waits = [anchor.acquired];
                let stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
                let sigs = [anchor.rendered[i as usize]];
                let cbs = [anchor.cb];
                d.queue_submit(gpu.queue, &[vk::SubmitInfo::default().wait_semaphores(&waits).wait_dst_stage_mask(&stages).command_buffers(&cbs).signal_semaphores(&sigs)], anchor.fence)?;
                self.wl.request_frame(&anchor.surface);
                let scs = [swap.swapchain];
                let idxs = [i];
                let present_res = gpu.swap_fn.queue_present(gpu.queue, &vk::PresentInfoKHR::default().wait_semaphores(&sigs).swapchains(&scs).image_indices(&idxs));
                d.wait_for_fences(&[anchor.fence], true, u64::MAX)?;
                match present_res {
                    Ok(_) | Err(vk::Result::SUBOPTIMAL_KHR) => presented = true,
                    Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                        self.wl.reset_frame_done(&anchor.surface);
                    }
                    Err(vk::Result::ERROR_SURFACE_LOST_KHR) if is_hdr => hdr_surface_lost = true,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        if hdr_surface_lost {
            self.handle_hdr_surface_lost(anchor_id)?;
            return Ok(false);
        }
        if presented && let Some(sc) = self.screens.get_mut(&anchor_id) {
            sc.dirty = false;
        }
        Ok(presented)
    }

    fn composite_output(&mut self, out_id: u32) -> R<()> {
        let gpu = self.gpu.as_ref().expect("gpu");
        let d = &gpu.device;
        let Some(sc) = self.screens.get(&out_id) else { return Ok(()) };
        if self.wl.is_hidden(&sc.surface) {
            return Ok(());
        }
        let Some(swap) = sc.sc.as_ref() else { return Ok(()) };
        let is_hdr = swap.hdr;
        let out_regions: Vec<Region> = self.regions.iter().filter(|r| r.output_id == out_id).cloned().collect();
        let non_web_regions: Vec<&Region> = out_regions
            .iter()
            .filter(|r| !self.groups.iter().any(|g| !g.w.web.is_empty() && g.group.members.iter().any(|m| m.0 == r.info.id)))
            .collect();
        let all_ready = !non_web_regions.is_empty()
            && non_web_regions.iter().all(|r| {
                self.groups.iter().any(|g| g.pic_ready && g.picture.is_some() && g.group.members.iter().any(|m| m.0 == r.info.id))
            });
        let transparent = swap.transparent;
        let mut hdr_surface_lost = false;
        unsafe {
            d.wait_for_fences(&[sc.fence], true, u64::MAX)?;
            let i = match gpu.swap_fn.acquire_next_image(swap.swapchain, u64::MAX, sc.acquired, vk::Fence::null()) {
                Ok((i, _)) => i,
                Err(vk::Result::ERROR_SURFACE_LOST_KHR) if is_hdr => {
                    hdr_surface_lost = true;
                    0
                }
                Err(e) => {
                    if e != vk::Result::ERROR_OUT_OF_DATE_KHR {
                        eprintln!("rust-lwpe: acquire failed: {e}");
                    }
                    return Ok(());
                }
            };
            if !hdr_surface_lost {
                let dst = swap.images[i as usize];
                let dst_view = swap.views[i as usize];
                d.reset_fences(&[sc.fence])?;
                d.reset_command_buffer(sc.cb, vk::CommandBufferResetFlags::empty())?;
                d.begin_command_buffer(sc.cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
                crate::vk::barrier(d, sc.cb, dst, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, 1);
                if transparent {
                    crate::vk::clear_dst_transparent(d, sc.cb, dst);
                    for r in &non_web_regions {
                        let dst_rect = r.rect([swap.extent.width, swap.extent.height]);
                        crate::vk::clear_dst_rect_black(d, sc.cb, dst_view, dst, dst_rect);
                    }
                } else if !all_ready {
                    crate::vk::clear_dst_black(d, sc.cb, dst);
                }
                for r in &non_web_regions {
                    let Some(run) = self.groups.iter().find(|g| g.group.members.iter().any(|m| m.0 == r.info.id)) else { continue };
                    let (Some(pic), true) = (run.picture.as_ref(), run.pic_ready) else { continue };
                    let Some(mi) = run.group.members.iter().position(|m| m.0 == r.info.id) else { continue };
                    let dst_rect = r.rect([swap.extent.width, swap.extent.height]);
                    let src_rect = blit_src_rect(&run.group, mi, pic);
                    let flip = run.flipped.contains(&r.info.id);
                    crate::vk::blit_region(d, sc.cb, pic.image, src_rect, dst, dst_rect, flip);
                }
                crate::vk::barrier(d, sc.cb, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::PRESENT_SRC_KHR, 1);
                d.end_command_buffer(sc.cb)?;
                let waits = [sc.acquired];
                let stages = [vk::PipelineStageFlags::TRANSFER];
                let sigs = [sc.rendered[i as usize]];
                let cbs = [sc.cb];
                d.queue_submit(gpu.queue, &[vk::SubmitInfo::default().wait_semaphores(&waits).wait_dst_stage_mask(&stages).command_buffers(&cbs).signal_semaphores(&sigs)], sc.fence)?;
                self.wl.request_frame(&sc.surface);
                let scs = [swap.swapchain];
                let idxs = [i];
                let present_res = gpu.swap_fn.queue_present(gpu.queue, &vk::PresentInfoKHR::default().wait_semaphores(&sigs).swapchains(&scs).image_indices(&idxs));
                d.wait_for_fences(&[sc.fence], true, u64::MAX)?;
                match present_res {
                    Ok(_) | Err(vk::Result::SUBOPTIMAL_KHR) => {}
                    Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                        self.wl.reset_frame_done(&sc.surface);
                        return Ok(());
                    }
                    Err(vk::Result::ERROR_SURFACE_LOST_KHR) if is_hdr => hdr_surface_lost = true,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        if hdr_surface_lost {
            return self.handle_hdr_surface_lost(out_id);
        }
        if let Some(sc) = self.screens.get_mut(&out_id) {
            sc.dirty = false;
        }
        Ok(())
    }
}

/// A wallpaper that `check_playable` passed. `scene` is None for a video or web wallpaper.
struct Playable {
    kind: String,
    file: String,
    content: PathBuf,
    /// The wallpaper's main file.
    path: PathBuf,
    scene: Option<(Assets, scene::Scene)>,
    /// Where a web wallpaper's helpers go; empty for other kinds.
    pages: Vec<WebPage>,
}

/// Everything about a wallpaper that can be found wrong without touching a group or the GPU.
/// `pages` is the group's `web_pages`, whose error only concerns a web wallpaper.
fn check_playable(dir: &Path, global_assets: Option<&Path>, overrides: &Overrides, window_mode: bool, pages: Result<Vec<WebPage>, String>, post_processing: scene::PostProcessing) -> R<Playable> {
    let (kind, file, _) = crate::ctl::project_meta(dir);
    if window_mode && kind == "web" {
        return Err("--window is not supported for web wallpapers".into());
    }
    let pages = if kind == "web" { pages? } else { Vec::new() };
    let content = crate::ctl::content_dir(dir);
    let (path, scene) = if kind == "web" {
        (crate::web::resolve_web_html(dir)?, None)
    } else if kind == "video" {
        let p = content.join(&file);
        if !p.is_file() {
            return Err(format!("video file missing: {}", p.display()).into());
        }
        (p, None)
    } else {
        let assets = Assets::open(&content, global_assets.map(Path::to_owned))?;
        let sc = scene::load_with_props(&assets, overrides, post_processing)?;
        (content.join(&file), Some((assets, sc)))
    };
    Ok(Playable { kind, file, content, path, scene, pages })
}

/// Start a web helper per page: all of them, or on an error none. `spawn` is told whether the helper is
/// the one that plays the sound, and returns None for a page whose screen is gone. A helper starts
/// unmuted, so `muted` is sent to the one with the sound.
fn start_helpers<T>(pages: &[T], muted: bool, mut spawn: impl FnMut(&T, bool) -> R<Option<Child>>) -> R<Vec<Child>> {
    let mut started: Vec<Child> = Vec::new();
    for page in pages {
        match spawn(page, started.is_empty()) {
            Ok(child) => started.extend(child),
            Err(e) => {
                end_helpers(&mut started);
                return Err(e);
            }
        }
    }
    if let Some(first) = started.first_mut().filter(|_| muted) {
        crate::web::set_muted(first, true);
    }
    Ok(started)
}

/// Check every web helper with `try_wait` and remove any that exited. Returns whether any exited.
fn reap_exited_helpers(helpers: &mut Vec<Child>) -> bool {
    let mut exited = false;
    helpers.retain_mut(|ch| match ch.try_wait() {
        Ok(Some(st)) => {
            eprintln!("rust-lwpe: web helper exited unexpectedly ({st})");
            exited = true;
            false
        }
        Err(e) => {
            eprintln!("rust-lwpe: web helper status check failed ({e})");
            true
        }
        Ok(None) => true,
    });
    exited
}

/// Reap any exited web helper. If any helper in a group exits unexpectedly, thaw any frozen
/// processes and stop and reap all remaining siblings so the group does not leave a dead
/// helper's screen hidden or leak siblings. Returns whether the group lost its helpers.
fn reap_web_helpers(helpers: &mut Vec<Child>, frozen: &mut Vec<i32>) -> bool {
    if helpers.is_empty() || !reap_exited_helpers(helpers) {
        return false;
    }
    if !frozen.is_empty() {
        freeze(&std::mem::take(frozen), false);
    }
    end_helpers(helpers);
    true
}

fn end_helpers(helpers: &mut Vec<Child>) {
    for mut child in helpers.drain(..) {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn kill_web(run: &mut GroupRun) {
    end_helpers(&mut run.w.web);
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(gpu) = self.gpu.as_ref() {
            for run in &mut self.groups {
                run.w.set_paused(false);
                kill_web(run);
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
            Group { anchor_key: "Acme eDP-1".into(), members: vec![(3, [0.0; 4]), (7, [0.0; 4])], picture: [1920, 1080], shared: true, span: vec![3] },
            Group { anchor_key: "Acme HDMI-A-1".into(), members: vec![(9, [0.0; 4])], picture: [1920, 1080], shared: false, span: vec![9] },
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

    /// A reading of a 10000 MiB budget.
    fn used(mib: u64) -> Option<VramUsage> {
        Some(VramUsage { used_bytes: mib * MIB, budget_bytes: 10_000 * MIB })
    }

    const RAN_OUT: VramStep = VramStep::Unload { notify: true };

    /// How many polls in a row at `usage` it takes to load the wallpapers again.
    fn polls_to_reload(g: &mut VramGuard, usage: Option<VramUsage>) -> u32 {
        (1..10_000).find(|_| g.step(true, usage) == VramStep::Reload).expect("stuck exhausted")
    }

    #[test]
    fn running_out_of_vram_unloads_once_and_recovery_reloads_once() {
        let mut g = VramGuard::default();
        assert_eq!(g.step(true, used(5000)), VramStep::Keep);
        assert_eq!(g.step(true, used(9500)), RAN_OUT);
        g.unloaded(used(9500), used(9000), false);
        for mib in [9900, 9500, 8501] {
            assert_eq!(g.step(true, used(mib)), VramStep::Keep, "{mib}: still exhausted");
        }
        assert_eq!(g.step(true, None), VramStep::Keep);
        assert!(g.exhausted);
        assert_eq!(g.step(true, used(8000)), VramStep::Reload);
        assert_eq!(g.step(true, used(8500)), VramStep::Keep);
        assert!(!g.exhausted);
    }

    #[test]
    fn the_user_is_notified_once_per_time_vram_runs_out() {
        let mut g = VramGuard::default();
        assert_eq!(g.step(true, used(9600)), RAN_OUT);
        g.unloaded(used(9600), used(9000), false);
        assert_eq!(g.step(true, used(5000)), VramStep::Reload);
        // Running out again right after loading is still the same time.
        assert_eq!(g.step(true, used(9600)), VramStep::Unload { notify: false });
        g.unloaded(used(9600), used(9000), false);
        polls_to_reload(&mut g, used(5000));
        for _ in 0..VRAM_SETTLED_POLLS {
            assert_eq!(g.step(true, used(5000)), VramStep::Keep);
        }
        assert_eq!(g.step(true, used(9600)), RAN_OUT);
    }

    #[test]
    fn vram_running_out_is_ignored_while_the_setting_is_off() {
        let mut g = VramGuard::default();
        for mib in [5000, 9500, 10_000, 12_000, 5000] {
            assert_eq!(g.step(false, used(mib)), VramStep::Keep, "{mib}");
        }
        assert!(!g.exhausted);
    }

    #[test]
    fn turning_the_setting_off_while_vram_is_out_brings_the_wallpapers_back_once() {
        let mut g = VramGuard::default();
        assert_eq!(g.step(true, used(9600)), RAN_OUT);
        g.unloaded(used(9600), used(9550), false);
        assert_eq!(g.step(false, used(9550)), VramStep::Reload);
        assert!(!g.exhausted);
        assert_eq!(g.step(false, used(9600)), VramStep::Keep);
        // Turned on again, it starts afresh.
        assert_eq!(g.step(true, used(9600)), RAN_OUT);
    }

    #[test]
    fn wallpapers_come_back_at_once_only_when_they_fit_with_room_to_spare() {
        let mut g = VramGuard::default();
        assert_eq!(g.step(true, used(9600)), RAN_OUT);
        g.unloaded(used(9600), used(8000), false);
        // With the wallpapers' 1600 MiB: 96%, 94% (below the pause limit, a hair from the next unload), 85.01%.
        for mib in [8000, 7800, 6901] {
            assert_eq!(g.step(true, used(mib)), VramStep::Keep, "{mib}");
        }
        assert_eq!(g.step(true, used(6900)), VramStep::Reload);

        // 512 MiB must stay free too: 75% used here, but only 511 MiB free.
        let r = |used, budget| Some(VramUsage { used_bytes: used * MIB, budget_bytes: budget * MIB });
        let mut g = VramGuard::default();
        assert_eq!(g.step(true, r(1900, 2048)), RAN_OUT);
        g.unloaded(r(1900, 2048), r(900, 2048), false);
        assert_eq!(g.step(true, r(537, 2048)), VramStep::Keep);
        assert_eq!(g.step(true, r(536, 2048)), VramStep::Reload);
    }

    #[test]
    fn memory_another_program_freed_during_the_unload_does_not_keep_the_wallpapers_away() {
        let mut g = VramGuard::default();
        assert_eq!(g.step(true, used(9600)), RAN_OUT);
        // A game closed while the wallpapers unloaded: no reading can leave room for 9500 MiB more.
        g.unloaded(used(9600), used(100), false);
        for _ in 1..VRAM_RETRY_POLLS {
            assert_eq!(g.step(true, used(100)), VramStep::Keep);
        }
        // Only an unbroken run of good readings counts.
        assert_eq!(g.step(true, used(9000)), VramStep::Keep);
        assert_eq!(polls_to_reload(&mut g, used(100)), VRAM_RETRY_POLLS);
        assert_eq!(g.step(true, used(1700)), VramStep::Keep);
    }

    #[test]
    fn retries_that_run_out_again_come_ever_more_rarely_and_do_not_notify() {
        let mut g = VramGuard::default();
        assert_eq!(g.step(true, used(9600)), RAN_OUT);
        for wait in [5, 10, 20, 40, 80, 160, 320, 640, 640] {
            g.unloaded(used(9600), used(8000), false);
            assert_eq!(polls_to_reload(&mut g, used(8000)), wait);
            assert_eq!(g.step(true, used(9600)), VramStep::Unload { notify: false });
        }
        // Memory for them that another program really gives up is not kept waiting for that.
        g.unloaded(used(9600), used(8000), false);
        assert_eq!(polls_to_reload(&mut g, used(5000)), VRAM_RETRY_POLLS);
    }

    #[test]
    fn a_budget_that_shrinks_during_the_unload_does_not_hide_or_strand_what_was_freed() {
        let r = |used, budget| Some(VramUsage { used_bytes: used * MIB, budget_bytes: budget * MIB });
        let ran_out = |after| {
            let mut g = VramGuard::default();
            assert_eq!(g.step(true, r(600, 800)), RAN_OUT);
            g.unloaded(r(600, 800), after, false);
            g
        };
        // Free memory grew by 90 MiB only, but the wallpapers took 590.
        let mut g = ran_out(r(10, 300));
        assert_eq!(g.step(true, r(10, 1111)), VramStep::Keep);
        assert_eq!(g.step(true, r(10, 1112)), VramStep::Reload);
        // 590 MiB can never fit a 300 MiB budget.
        let mut g = ran_out(r(10, 300));
        assert_eq!(polls_to_reload(&mut g, r(10, 300)), VRAM_RETRY_POLLS);
    }

    #[test]
    fn what_a_killed_web_helper_freed_is_unknown_so_its_memory_gets_time_to_come_back() {
        for (after, web) in [(used(9600), true), (used(9000), true), (None, false)] {
            let mut g = VramGuard::default();
            assert_eq!(g.step(true, used(9600)), RAN_OUT);
            g.unloaded(used(9600), after, web);
            assert_eq!(polls_to_reload(&mut g, used(6000)), VRAM_RETRY_POLLS, "{after:?} {web}");
        }
    }

    #[test]
    fn a_paused_web_wallpaper_waits_for_the_pause_to_end_to_load() {
        for kind in ["scene", "video", "web"] {
            assert!(loads_on_recovery(kind, Action::Run) && loads_on_recovery(kind, Action::Mute), "{kind}");
            assert_eq!(loads_on_recovery(kind, Action::Pause), kind != "web", "{kind}");
            assert!(!loads_on_recovery(kind, Action::Stop), "{kind}");
        }
    }

    #[test]
    fn a_wallpaper_that_cannot_play_is_refused_before_the_group_changes() {
        let ws = std::env::temp_dir().join(format!("rust_lwpe_playable_{}", std::process::id()));
        let gap = || Err("a web wallpaper can only extend across split regions that form a rectangle".to_string());
        let page = page(1, 1, Some([0, 0, 960, 1080]));
        let check = |id: &str, project: &str, window: bool, split: bool| {
            let pages = if split { gap() } else { Ok(vec![page.clone()]) };
            let dir = ws.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("project.json"), project).unwrap();
            check_playable(&dir, None, &HashMap::new(), window, pages, Default::default()).map(|p| (p.kind, p.scene.is_some(), p.pages.len())).map_err(|e| e.to_string())
        };
        std::fs::create_dir_all(ws.join("web")).unwrap();
        std::fs::write(ws.join("web/index.html"), "").unwrap();
        std::fs::create_dir_all(ws.join("scene")).unwrap();
        std::fs::write(ws.join("scene/scene.json"), r#"{"general":{},"objects":[]}"#).unwrap();
        let web = r#"{"type":"web","file":"index.html"}"#;
        assert_eq!(check("web", web, false, false), Ok(("web".into(), false, 1)));
        assert!(check("web", web, true, false).unwrap_err().contains("--window"));
        assert_eq!(check("web", web, false, true), Err(gap().unwrap_err()));
        assert!(check("gone", r#"{"type":"video","file":"v.mp4"}"#, false, false).unwrap_err().starts_with("video file missing"));
        assert_eq!(check("scene", r#"{"type":"scene","file":"scene.json"}"#, false, true), Ok(("scene".into(), true, 0)));
        assert!(check("empty", r#"{"type":"scene","file":"scene.json"}"#, false, false).unwrap_err().contains("scene.json missing"));
        std::fs::remove_dir_all(&ws).unwrap();
    }

    /// Regions 100.. of monitor A (id 1) and 200.. of B (id 2, to its right), and the groups they form. An unsplit monitor keeps its id.
    fn split_groups(a: &Split, b: &Split, displays: serde_json::Value) -> (Vec<Region>, Vec<Group>) {
        let info = |id: u32, name: &str, x: i32| ScreenInfo { id, name: name.into(), make: String::new(), model: String::new(), pos: [x, 0], size: [1920, 1080] };
        let splits = HashMap::from([("A".to_string(), a.clone()), ("B".to_string(), b.clone())]);
        let regions = screens::expand_splits(&[info(1, "A", 0), info(2, "B", 1920)], &splits, &mut |out, i| out * 100 + i as u32);
        let groups = screens::resolve_regions(&regions, &screens::parse_displays(&displays));
        (regions, groups)
    }

    fn page(region: u32, output: u32, rect: Option<[u32; 4]>) -> WebPage {
        WebPage { region, output, rect }
    }

    #[test]
    fn a_web_page_extended_over_split_regions_gets_one_helper() {
        let ext = || serde_json::json!({"mode": "extend", "of": "A#1"});
        let dup = |of: &str| serde_json::json!({"mode": "duplicate", "of": of});
        let own = || serde_json::json!({"mode": "own"});
        let pages = |a: &Split, b: &Split, displays| {
            let (regions, groups) = split_groups(a, b, displays);
            web_pages(&groups[0], &regions)
        };
        let (off, halves, quarters) = (&Split::unsplit(), &Split::Grid { cols: 2, rows: 1 }, &Split::Grid { cols: 2, rows: 2 });
        let (left, right) = ([0, 0, 960, 1080], [960, 0, 960, 1080]);

        assert_eq!(pages(quarters, off, serde_json::json!({"A#2": ext(), "B": own()})), Ok(vec![page(100, 1, Some([0, 0, 1920, 540]))]));
        // Mirrors get a helper of their own, on the same monitor or another one, split or not.
        assert_eq!(pages(quarters, off, serde_json::json!({"A#2": ext(), "A#3": dup("A#2"), "B": own()})), Ok(vec![page(100, 1, Some([0, 0, 1920, 540])), page(102, 1, Some([0, 540, 960, 540]))]));
        assert_eq!(pages(halves, off, serde_json::json!({"A#2": ext()})), Ok(vec![page(100, 1, Some([0, 0, 1920, 1080])), page(2, 2, None)]));
        assert_eq!(pages(halves, off, serde_json::json!({"A#2": dup("A#1")})), Ok(vec![page(100, 1, Some(left)), page(101, 1, Some(right)), page(2, 2, None)]));
        assert_eq!(pages(off, halves, serde_json::json!({"B#2": dup("A")})), Ok(vec![page(1, 1, None), page(201, 2, Some(right))]));

        let err = |a, b, displays| pages(a, b, displays).unwrap_err();
        assert!(err(quarters, off, serde_json::json!({"A#2": ext(), "A#3": ext(), "B": own()})).contains("rectangle"));
        assert!(err(halves, halves, serde_json::json!({"A#2": ext(), "B#1": ext(), "B#2": ext()})).contains("more than one monitor"));
        assert!(err(halves, off, serde_json::json!({"B": ext()})).contains("more than one monitor"));
        assert!(err(off, halves, serde_json::json!({"B#1": {"mode": "extend", "of": "A"}})).contains("more than one monitor"));
        // Regions of any size, as long as they form a rectangle.
        let uneven = &Split::from_json(&serde_json::json!({"direction": "vertical", "position": 0.3, "second": {"direction": "horizontal", "position": 0.6}})).unwrap();
        let of2 = || serde_json::json!({"mode": "extend", "of": "A#2"});
        let (regions, groups) = split_groups(uneven, off, serde_json::json!({"A#3": of2(), "B": own()}));
        assert_eq!(web_pages(&groups[1], &regions), Ok(vec![page(101, 1, Some([576, 0, 1344, 1080]))]));
        assert_eq!(pages(uneven, off, serde_json::json!({"A#2": ext(), "A#3": ext(), "B": own()})), Ok(vec![page(100, 1, Some([0, 0, 1920, 1080]))]));
        assert!(err(uneven, off, serde_json::json!({"A#2": ext(), "B": own()})).contains("rectangle"));
        // Unsplit monitors keep a helper each.
        assert_eq!(pages(off, off, serde_json::json!({"B": {"mode": "extend", "of": "A"}})), Ok(vec![page(1, 1, None), page(2, 2, None)]));
    }

    fn piped(cmd: &str, arg: &str) -> Child {
        std::process::Command::new(cmd).arg(arg).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap()
    }

    #[test]
    fn a_web_helper_that_fails_to_start_takes_the_others_down() {
        let mut pids = Vec::new();
        let res = start_helpers(&[1, 2, 3], false, |&page, _| {
            if page == 3 {
                return Err("no helper".into());
            }
            let child = piped("sleep", "60");
            pids.push(child.id() as i32);
            Ok(Some(child))
        });
        let running: Vec<i32> = pids.iter().copied().filter(|p| Path::new(&format!("/proc/{p}")).exists()).collect();
        signal_all(&running, 9);
        assert_eq!(res.unwrap_err().to_string(), "no helper");
        assert_eq!((pids.len(), running), (2, vec![]));
    }

    #[test]
    fn the_first_web_helper_that_starts_has_the_sound_and_the_groups_mute() {
        // Which pages were to have sound, and what each helper started was told on stdin.
        let start = |muted: bool, gone: &[u32]| {
            let mut sound = Vec::new();
            let helpers = start_helpers(&[1, 2, 3], muted, |&page, has_sound| {
                if gone.contains(&page) {
                    return Ok(None);
                }
                sound.extend(has_sound.then_some(page));
                Ok(Some(piped("cat", "-")))
            });
            let told: Vec<String> = helpers.unwrap().into_iter().map(|c| String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap()).collect();
            (sound, told.join(","))
        };
        assert_eq!(start(false, &[]), (vec![1], ",,".into()));
        assert_eq!(start(true, &[]), (vec![1], "1,,".into()));
        assert_eq!(start(false, &[1]), (vec![2], ",".into()));
        assert_eq!(start(true, &[1, 2]), (vec![3], "1".into()));
        assert_eq!(start(true, &[1, 2, 3]), (vec![], "".into()));
    }

    #[test]
    fn a_group_over_several_cells_of_a_monitor_is_on_it_once() {
        let ext = || serde_json::json!({"mode": "extend", "of": "A#1"});
        let outputs = |displays| {
            let (regions, groups) = split_groups(&Split::Grid { cols: 2, rows: 2 }, &Split::unsplit(), displays);
            member_outputs(&groups[0], &regions)
        };
        assert_eq!(outputs(serde_json::json!({"A#2": ext(), "A#3": ext(), "A#4": ext(), "B": {"mode": "own"}})), vec![1]);
        assert_eq!(outputs(serde_json::json!({"A#2": ext(), "B": {"mode": "duplicate", "of": "A#1"}})), vec![1, 2]);
    }

    #[test]
    fn a_web_wallpaper_without_a_helper_is_painted_black() {
        assert!(needs_composite(false, "web", 0));
        assert!(!needs_composite(false, "web", 1));
        // Others draw straight into the screen, or have a picture; a stopped one keeps its last frame.
        assert!(!needs_composite(false, "scene", 0));
        assert!(!needs_composite(false, "", 0));
        assert!(needs_composite(true, "scene", 0));
    }

    #[test]
    fn a_changed_span_moves_the_web_page() {
        let quarters = Split::Grid { cols: 2, rows: 2 };
        let layout = |cells: &[&str]| {
            let mut displays = serde_json::json!({"B": {"mode": "own"}});
            for c in cells {
                displays[*c] = serde_json::json!({"mode": "extend", "of": "A#1"});
            }
            let (regions, groups) = split_groups(&quarters, &Split::unsplit(), displays);
            (web_pages(&groups[0], &regions), groups[0].picture)
        };
        let (one, two, bent, all) = (layout(&[]), layout(&["A#2"]), layout(&["A#2", "A#3"]), layout(&["A#2", "A#3", "A#4"]));
        assert_ne!(one.0, two.0);
        assert_ne!(two.0, bent.0);
        assert_eq!(two.0, layout(&["A#2"]).0);
        // From an L shape to the full grid the picture's size stays, so only the pages tell.
        assert_eq!(bent.1, all.1);
        assert!(bent.0.is_err());
        assert_eq!(all.0, Ok(vec![page(100, 1, Some([0, 0, 1920, 1080]))]));

        // The helper that the L shape ended comes back with the next layout, unless the group is stopped.
        let mut shown = Shown::default();
        assert!(!shown.plays_web());
        shown.set(Path::new("/w/1"), "web".into(), None, None, false);
        assert!(shown.plays_web());
        shown.stopped = true;
        assert!(!shown.plays_web());
        shown.set(Path::new("/w/2"), "scene".into(), None, None, false);
        assert!(!shown.plays_web());
    }

    #[test]
    fn a_notification_that_hangs_does_not_pile_up_threads() {
        static BUSY: AtomicBool = AtomicBool::new(false);
        let cmd = |program: &str, arg: &str| {
            let mut c = std::process::Command::new(program);
            c.arg(arg);
            c
        };
        let first = run_detached(cmd("sleep", "0.3"), &BUSY).expect("runs");
        assert_eq!(first.thread().name(), Some("vram-notify"));
        assert!(run_detached(cmd("sleep", "0"), &BUSY).is_none(), "one at a time");
        first.join().unwrap();
        // A missing program frees the slot too.
        run_detached(cmd("rust-lwpe-no-such-program", ""), &BUSY).expect("runs").join().unwrap();
        assert!(!BUSY.load(Ordering::Acquire));
    }

    #[test]
    fn only_a_missing_notify_send_is_silent() {
        use std::io::{Error, ErrorKind};
        use std::os::unix::process::ExitStatusExt;
        let exit = |code: i32| Ok(std::process::ExitStatus::from_raw(code << 8));
        assert_eq!(notify_error(exit(0)), None);
        assert_eq!(notify_error(Err(Error::from(ErrorKind::NotFound))), None);
        assert_eq!(notify_error(exit(1)).as_deref(), Some("exit status: 1"));
        assert!(notify_error(Err(Error::from(ErrorKind::PermissionDenied))).is_some());
    }

    #[test]
    fn what_is_asked_for_while_vram_is_out_is_what_recovery_loads() {
        let preset: Overrides = HashMap::from([("speed".to_string(), serde_json::json!(2))]);
        let mut shown = Shown::default();
        assert!(shown.to_restart().is_none(), "nothing to bring back on an idle screen");
        shown.set(Path::new("/w/1"), "scene".into(), None, None, false);
        assert!(shown.to_restart().is_none(), "loaded");
        // What `stop_group` leaves behind: the wallpaper is still the group's.
        shown.stopped = true;
        assert_eq!(shown.to_restart(), Some(("/w/1".into(), None, None)));
        shown.set(Path::new("/w/2"), "video".into(), None, None, true);
        shown.set(Path::new("/w/3"), "web".into(), Some(Path::new("/assets")), Some(&preset), true);
        assert_eq!(shown.current.as_deref(), Some("3"), "status names the latest");
        assert_eq!(shown.kind, "web");
        assert_eq!(shown.to_restart(), Some(("/w/3".into(), Some("/assets".into()), Some(preset))));
        shown.set(Path::new("/w/3"), "web".into(), None, None, false);
        assert!(shown.to_restart().is_none());
    }

    #[test]
    fn the_vram_notification_says_what_wallpaper_engine_says() {
        let cmd = vram_notification();
        assert_eq!(cmd.get_program(), "notify-send");
        let args: Vec<&str> = cmd.get_args().filter_map(|a| a.to_str()).collect();
        assert_eq!(args[..3], ["--app-name=rust-lwpe", "--urgency=critical", "--"]);
        assert_eq!(args[3], "Video memory exhausted");
        assert_eq!(args[4], "Your video memory is exhausted and the wallpapers have been disabled until your system has enough resources again. This feature can be turned off in the settings.");
        assert_eq!(args.len(), 5);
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

    #[test]
    fn pointer_to_region_maps_into_split_cells() {
        let phys = [ScreenInfo { id: 1, name: "DP-1".into(), make: "Acme".into(), model: "UW".into(), pos: [0, 0], size: [3840, 1080] }];
        let splits = HashMap::from([("Acme UW".to_string(), Split::Grid { cols: 2, rows: 1 })]);
        let mut next = 100u32;
        let regions = screens::expand_splits(&phys, &splits, &mut |_, _| {
            let id = next;
            next += 1;
            id
        });
        let refs: Vec<&Region> = regions.iter().collect();

        let (r1, p1, e1) = pointer_to_region([200.0, 150.0], [3840, 1080], &refs).unwrap();
        assert_eq!((r1.info.name.as_str(), p1, e1), ("DP-1#1", [200.0, 150.0], [1920, 1080]));

        let (r2, p2, e2) = pointer_to_region([2120.0, 300.0], [3840, 1080], &refs).unwrap();
        assert_eq!((r2.info.name.as_str(), p2, e2), ("DP-1#2", [200.0, 300.0], [1920, 1080]));
    }

    #[test]
    fn apply_split_map_clears_key_and_aliases_when_unsplit() {
        let info = ScreenInfo { id: 1, name: "DP-1".into(), make: "Acme".into(), model: "UW".into(), pos: [0, 0], size: [3840, 1080] };
        let mut splits = HashMap::from([
            ("Acme UW".to_string(), Split::Grid { cols: 2, rows: 1 }),
            ("Acme UW (DP-1)".to_string(), Split::Grid { cols: 3, rows: 1 }),
        ]);
        apply_split_map(&mut splits, "Acme UW", &info, Split::Grid { cols: 2, rows: 2 });
        assert_eq!(splits.get("Acme UW"), Some(&Split::Grid { cols: 2, rows: 2 }));
        assert!(!splits.contains_key("Acme UW (DP-1)"));

        apply_split_map(&mut splits, "Acme UW", &info, Split::unsplit());
        assert!(splits.is_empty());

        // Defense-in-depth: editing a suffixed twin key via apply_split_map must not delete bare plain "Acme UW".
        let mut twin_splits = HashMap::from([
            ("Acme UW".to_string(), Split::Grid { cols: 2, rows: 1 }),
            ("Acme UW (DP-1)".to_string(), Split::Grid { cols: 2, rows: 1 }),
        ]);
        apply_split_map(&mut twin_splits, "Acme UW (DP-1)", &info, Split::Grid { cols: 3, rows: 1 });
        assert_eq!(twin_splits.get("Acme UW"), Some(&Split::Grid { cols: 2, rows: 1 }));
        assert_eq!(twin_splits.get("Acme UW (DP-1)"), Some(&Split::Grid { cols: 3, rows: 1 }));

        assert!(should_render_picture(false, false, false));
        assert!(should_render_picture(true, true, false));
        assert!(!should_render_picture(true, false, false));
        // drawn straight into the swapchain, a split's dead web cell would cover the other cells
        assert!(!should_render_picture(false, true, true));
    }

    #[test]
    fn renumber_state_migrates_unsplit_resplit_and_clears_flip_on_self_follow() {
        let grid2 = Split::Grid { cols: 2, rows: 1 };
        let mut saved = HashMap::from([
            ("Acme UW#1".into(), "wp1".into()),
            ("Acme UW#2".into(), "wp2".into()),
            ("Acme B".into(), "other".into()),
        ]);
        let mut playlists = HashMap::from([("Acme UW#2".into(), "Night".into())]);
        let mut displays = HashMap::from([
            ("Acme UW#1".into(), Mode::Duplicate("Acme UW#2".into())),
            ("Acme UW#2".into(), Mode::Own),
            ("Acme B".into(), Mode::Extend("Acme UW#1".into())),
        ]);
        let mut flips = HashMap::from([("Acme UW#1".into(), true)]);
        let mut muted = HashMap::from([("Acme UW#2".into(), true)]);
        let mut logon_done = HashSet::from([("Acme UW#2".into(), "Night".into())]);
        let mut region_ids = HashMap::from([((1, 0), 100), ((1, 1), 101), ((2, 0), 200)]);

        // 2 -> 1: #1 follows #2, so #2 promotes to Acme UW, all stale #1/#2 entries are purged, and Acme B follows Acme UW.
        let r_down = Renumber::new("Acme UW", "DP-1", &grid2, crate::split::Moved::Removed { first: 0, count: 2 }, |i| (i == 0).then(|| "Acme UW#2".into())).unwrap();
        renumber_state(1, &r_down, &mut saved, &mut playlists, &mut displays, &mut flips, &mut muted, &mut logon_done, &mut region_ids);
        assert_eq!(saved, HashMap::from([("Acme UW".into(), "wp2".into()), ("Acme B".into(), "other".into())]));
        assert_eq!(playlists, HashMap::from([("Acme UW".into(), "Night".into())]));
        assert_eq!(displays, HashMap::from([("Acme UW".into(), Mode::Own), ("Acme B".into(), Mode::Extend("Acme UW".into()))]));
        assert!(flips.is_empty());
        assert_eq!(muted, HashMap::from([("Acme UW".into(), true)]));
        assert_eq!(logon_done, HashSet::from([("Acme UW".into(), "Night".into())]));
        assert_eq!(region_ids, HashMap::from([((2, 0), 200)]));

        // 2 -> 1 -> 2 round-trip: Acme UW moves into Acme UW#1, Acme UW#2 is fresh, and Acme B follows Acme UW#1.
        let r_up = Renumber::new("Acme UW", "DP-1", &Split::unsplit(), crate::split::Moved::Added { region: 0 }, |_| None).unwrap();
        renumber_state(1, &r_up, &mut saved, &mut playlists, &mut displays, &mut flips, &mut muted, &mut logon_done, &mut region_ids);
        assert_eq!(saved, HashMap::from([("Acme UW#1".into(), "wp2".into()), ("Acme B".into(), "other".into())]));
        assert_eq!(playlists, HashMap::from([("Acme UW#1".into(), "Night".into())]));
        assert_eq!(displays, HashMap::from([("Acme UW#1".into(), Mode::Own), ("Acme B".into(), Mode::Extend("Acme UW#1".into()))]));
        assert!(flips.is_empty());
        assert_eq!(muted, HashMap::from([("Acme UW#1".into(), true)]));
        assert_eq!(logon_done, HashSet::from([("Acme UW#1".into(), "Night".into())]));

        // Self-follow collapse on 3 -> 2 clears stale flip entry as well as collapsing to Mode::Own.
        let grid3 = Split::Grid { cols: 3, rows: 1 };
        let mut d_loop = HashMap::from([
            ("Acme UW#1".into(), Mode::Duplicate("Acme UW#2".into())),
            ("Acme UW#2".into(), Mode::Extend("Acme UW#1".into())),
        ]);
        let mut f_loop = HashMap::from([("Acme UW#1".into(), true)]);
        let r_collapse = Renumber::new("Acme UW", "DP-1", &grid3, crate::split::Moved::Removed { first: 0, count: 2 }, |i| ["Acme UW#2", "Acme UW#1"].get(i).map(|s| s.to_string())).unwrap();
        renumber_state(1, &r_collapse, &mut HashMap::new(), &mut HashMap::new(), &mut d_loop, &mut f_loop, &mut HashMap::new(), &mut HashSet::new(), &mut HashMap::new());
        assert_eq!(d_loop, HashMap::from([("Acme UW#1".into(), Mode::Own)]));
        assert!(f_loop.is_empty());

        // Grid shrink 2x2 -> 2x1 purges #3/#4, preserves #1/#2 region_ids, re-points followers to #1, and clears self-follow flip.
        let grid22 = Split::Grid { cols: 2, rows: 2 };
        let mut s_shrink = HashMap::from([("Acme UW#1".into(), "w1".into()), ("Acme UW#2".into(), "w2".into()), ("Acme UW#3".into(), "w3".into()), ("Acme UW#4".into(), "w4".into())]);
        let mut pl_shrink = HashMap::from([("Acme UW#3".into(), "Old".into())]);
        let mut d_shrink = HashMap::from([
            ("Acme UW#1".into(), Mode::Duplicate("Acme UW#3".into())),
            ("Acme UW#3".into(), Mode::Own),
            ("Acme B".into(), Mode::Extend("Acme UW#4".into())),
        ]);
        let mut f_shrink = HashMap::from([("Acme UW#1".into(), true), ("Acme UW#4".into(), true)]);
        let mut m_shrink = HashMap::from([("Acme UW#2".into(), true), ("Acme UW#3".into(), true)]);
        let mut rids = HashMap::from([((1, 0), 100), ((1, 1), 101), ((1, 2), 102), ((1, 3), 103)]);
        let r_shrink = Renumber::new("Acme UW", "DP-1", &grid22, crate::split::Moved::Resized { regions: 2 }, |_| None).unwrap();
        renumber_state(1, &r_shrink, &mut s_shrink, &mut pl_shrink, &mut d_shrink, &mut f_shrink, &mut m_shrink, &mut HashSet::new(), &mut rids);
        assert_eq!(s_shrink, HashMap::from([("Acme UW#1".into(), "w1".into()), ("Acme UW#2".into(), "w2".into())]));
        assert!(pl_shrink.is_empty());
        assert_eq!(d_shrink, HashMap::from([("Acme UW#1".into(), Mode::Own), ("Acme B".into(), Mode::Extend("Acme UW#1".into()))]));
        assert!(f_shrink.is_empty());
        assert_eq!(m_shrink, HashMap::from([("Acme UW#2".into(), true)]));
        assert_eq!(rids, HashMap::from([((1, 0), 100), ((1, 1), 101)]));

        // Grid shrink 2x2 -> 2x1 where #1 follows #3 promotes #3's wallpaper, playlist, mute, logon_done, and region_id onto #1.
        let mut s_p = HashMap::from([("Acme UW#2".into(), "w2".into()), ("Acme UW#3".into(), "w3".into()), ("Acme UW#4".into(), "w4".into())]);
        let mut pl_p = HashMap::from([("Acme UW#3".into(), "Night".into())]);
        let mut d_p = HashMap::from([
            ("Acme UW#1".into(), Mode::Duplicate("Acme UW#3".into())),
            ("Acme UW#3".into(), Mode::Own),
            ("Acme B".into(), Mode::Extend("Acme UW#3".into())),
        ]);
        let mut f_p = HashMap::from([("Acme UW#1".into(), true)]);
        let mut m_p = HashMap::from([("Acme UW#3".into(), true)]);
        let mut l_p = HashSet::from([("Acme UW#3".into(), "Night".into())]);
        let mut rids_p = HashMap::from([((1, 0), 100), ((1, 1), 101), ((1, 2), 102), ((1, 3), 103)]);
        let r_promote = Renumber::new("Acme UW", "DP-1", &grid22, crate::split::Moved::Resized { regions: 2 }, |i| (i == 0).then(|| "Acme UW#3".into())).unwrap();
        renumber_state(1, &r_promote, &mut s_p, &mut pl_p, &mut d_p, &mut f_p, &mut m_p, &mut l_p, &mut rids_p);
        assert_eq!(s_p, HashMap::from([("Acme UW#1".into(), "w3".into()), ("Acme UW#2".into(), "w2".into())]));
        assert_eq!(pl_p, HashMap::from([("Acme UW#1".into(), "Night".into())]));
        assert_eq!(d_p, HashMap::from([("Acme UW#1".into(), Mode::Own), ("Acme B".into(), Mode::Extend("Acme UW#1".into()))]));
        assert!(f_p.is_empty());
        assert_eq!(m_p, HashMap::from([("Acme UW#1".into(), true)]));
        assert_eq!(l_p, HashSet::from([("Acme UW#1".into(), "Night".into())]));
        assert_eq!(rids_p, HashMap::from([((1, 0), 102), ((1, 1), 101)]));
    }

    #[test]
    fn twin_plain_split_materializes_on_dp1_off_and_add_line() {
        let grid2 = Split::Grid { cols: 2, rows: 1 };
        let dp1 = ScreenInfo { id: 1, name: "DP-1".into(), make: "Acme".into(), model: "UW".into(), pos: [0, 0], size: [3440, 1440] };
        let twins = vec!["Acme UW (DP-1)".to_string(), "Acme UW (DP-2)".to_string()];

        // Scenario 1: Plain "Acme UW" has 2x1 split; turn DP-1 Off.
        let mut splits = HashMap::from([("Acme UW".into(), grid2.clone())]);
        let mut saved = HashMap::from([("Acme UW#1".into(), "wp1".into()), ("Acme UW#2".into(), "wp2".into())]);
        let mut playlists = HashMap::from([("Acme UW#1".into(), "pl1".into())]);
        let mut displays = HashMap::from([("Acme UW#1".into(), Mode::Own), ("Acme UW#2".into(), Mode::Own)]);
        let mut flips = HashMap::new();
        let mut muted = HashMap::from([("Acme UW#1".into(), true)]);
        let mut logon = HashSet::from([("Acme UW#1".into(), "pl1".into())]);
        let mut rids = HashMap::from([((1, 0), 100), ((1, 1), 101), ((2, 0), 200), ((2, 1), 201)]);

        assert!(materialize_plain_state("Acme UW", &twins, &mut splits, &mut saved, &mut playlists, &mut displays, &mut flips, &mut muted, &mut logon));
        let (next, moved) = grid2.edit(&crate::split::Target::Monitor, &crate::split::Edit::Set(Split::unsplit())).unwrap();
        let r_off = Renumber::new("Acme UW (DP-1)", "DP-1", &grid2, moved, |_| None).unwrap();
        renumber_state(1, &r_off, &mut saved, &mut playlists, &mut displays, &mut flips, &mut muted, &mut logon, &mut rids);
        apply_split_map(&mut splits, "Acme UW (DP-1)", &dp1, next);

        assert_eq!(splits, HashMap::from([("Acme UW (DP-2)".into(), grid2.clone())]));
        assert_eq!(saved.get("Acme UW (DP-1)").map(String::as_str), Some("wp1"));
        assert_eq!(saved.get("Acme UW (DP-1)#1"), None);
        assert_eq!(saved.get("Acme UW (DP-1)#2"), None);
        assert_eq!(saved.get("Acme UW (DP-2)#1").map(String::as_str), Some("wp1"));
        assert_eq!(saved.get("Acme UW (DP-2)#2").map(String::as_str), Some("wp2"));
        assert_eq!(saved.get("Acme UW#1"), None);
        assert_eq!(playlists.get("Acme UW (DP-1)").map(String::as_str), Some("pl1"));
        assert_eq!(playlists.get("Acme UW (DP-2)#1").map(String::as_str), Some("pl1"));
        assert_eq!(muted.get("Acme UW (DP-1)"), Some(&true));
        assert_eq!(muted.get("Acme UW (DP-2)#1"), Some(&true));
        assert!(logon.contains(&("Acme UW (DP-1)".into(), "pl1".into())));
        assert!(logon.contains(&("Acme UW (DP-2)#1".into(), "pl1".into())));

        // Scenario 2: Plain "Acme UW" has 2x1 split; add line at DP-1#1.
        let mut splits2 = HashMap::from([("Acme UW".into(), grid2.clone())]);
        let mut saved2 = HashMap::from([("Acme UW#1".into(), "wp1".into()), ("Acme UW#2".into(), "wp2".into())]);
        let mut playlists2 = HashMap::from([("Acme UW#2".into(), "pl2".into())]);
        let mut displays2 = HashMap::from([
            ("Acme UW#1".into(), Mode::Duplicate("Acme UW#2".into())),
            ("Acme UW#2".into(), Mode::Own),
            ("Dell B".into(), Mode::Extend("Acme UW#2".into())),
        ]);
        let mut flips2 = HashMap::from([("Acme UW#1".into(), true)]);
        let mut muted2 = HashMap::from([("Acme UW#2".into(), true)]);
        let mut logon2 = HashSet::new();
        let mut rids2 = HashMap::from([((1, 0), 100), ((1, 1), 101), ((2, 0), 200), ((2, 1), 201)]);

        assert!(materialize_plain_state("Acme UW", &twins, &mut splits2, &mut saved2, &mut playlists2, &mut displays2, &mut flips2, &mut muted2, &mut logon2));
        let (next2, moved2) = grid2.edit(&crate::split::Target::Region(0), &crate::split::Edit::Add(crate::split::Direction::Horizontal, 0.5)).unwrap();
        let r_add = Renumber::new("Acme UW (DP-1)", "DP-1", &grid2, moved2, |_| None).unwrap();
        renumber_state(1, &r_add, &mut saved2, &mut playlists2, &mut displays2, &mut flips2, &mut muted2, &mut logon2, &mut rids2);
        apply_split_map(&mut splits2, "Acme UW (DP-1)", &dp1, next2.clone());

        assert_eq!(splits2.get("Acme UW (DP-1)"), Some(&next2));
        assert_eq!(splits2.get("Acme UW (DP-2)"), Some(&grid2));
        assert!(!splits2.contains_key("Acme UW"));
        assert_eq!(saved2.get("Acme UW (DP-1)#1").map(String::as_str), Some("wp1"));
        assert_eq!(saved2.get("Acme UW (DP-1)#2"), None);
        assert_eq!(saved2.get("Acme UW (DP-1)#3").map(String::as_str), Some("wp2"));
        assert_eq!(saved2.get("Acme UW (DP-2)#1").map(String::as_str), Some("wp1"));
        assert_eq!(saved2.get("Acme UW (DP-2)#2").map(String::as_str), Some("wp2"));
        assert_eq!(saved2.get("Acme UW#2"), None);
        assert_eq!(displays2.get("Acme UW (DP-1)#1"), Some(&Mode::Duplicate("Acme UW (DP-1)#3".into())));
        assert_eq!(displays2.get("Acme UW (DP-2)#1"), Some(&Mode::Duplicate("Acme UW (DP-2)#2".into())));
        assert_eq!(displays2.get("Dell B"), Some(&Mode::Extend("Acme UW (DP-1)#3".into())));
        assert_eq!(playlists2.get("Acme UW (DP-1)#3").map(String::as_str), Some("pl2"));
        assert_eq!(muted2.get("Acme UW (DP-1)#3"), Some(&true));

        // Scenario 3: Hand-edited twin entry pointing at the plain key retargets to the other twin instead of self-linking.
        let mut splits3 = HashMap::new();
        let mut saved3 = HashMap::new();
        let mut playlists3 = HashMap::new();
        let mut displays3 = HashMap::from([
            ("Acme UW (DP-2)".into(), Mode::Duplicate("Acme UW".into())),
            ("Acme UW (DP-1)".into(), Mode::Extend("Acme UW#2".into())),
            ("Acme UW (DP-2)#1".into(), Mode::Duplicate("Acme UW#1".into())),
            ("Acme UW (DP-1)#1".into(), Mode::Duplicate("Acme UW#2".into())),
        ]);
        let mut flips3 = HashMap::new();
        let mut muted3 = HashMap::new();
        let mut logon3 = HashSet::new();
        materialize_plain_state("Acme UW", &twins, &mut splits3, &mut saved3, &mut playlists3, &mut displays3, &mut flips3, &mut muted3, &mut logon3);
        assert_eq!(displays3.get("Acme UW (DP-2)"), Some(&Mode::Duplicate("Acme UW (DP-1)".into())));
        assert_eq!(displays3.get("Acme UW (DP-1)"), Some(&Mode::Extend("Acme UW (DP-2)#2".into())));
        assert_eq!(displays3.get("Acme UW (DP-2)#1"), Some(&Mode::Duplicate("Acme UW (DP-1)#1".into())));
        assert_eq!(displays3.get("Acme UW (DP-1)#1"), Some(&Mode::Duplicate("Acme UW (DP-1)#2".into())));
    }

    #[test]
    fn a_playlist_that_stays_on_its_item_is_no_change() {
        let list = |v: serde_json::Value| playlist::parse(&v);
        let (day, night) = (DayNightPeriod::Day, DayNightPeriod::Night);
        let sorted = list(serde_json::json!({"settings": {"order": "sorted"}, "items": ["a", "b", "c"]}));
        assert_eq!(playlist_step(&sorted, Some(0), 0.0, 0, day, 0), Some(1));
        assert_eq!(playlist_step(&sorted, Some(2), 0.0, 0, day, 0), Some(0));
        let one = list(serde_json::json!({"items": ["a"]}));
        assert_eq!(playlist_step(&one, Some(0), 0.0, 0, day, 5), None, "one item: nothing to save");
        let daytime = list(serde_json::json!({"settings": {"mode": "daytime"}, "items": [{"file": "a", "daytimeend": 0.5}, "b"]}));
        assert_eq!(playlist_step(&daytime, Some(0), 0.25, 0, day, 0), None, "a finished video inside its time slot stays");
        assert_eq!(playlist_step(&daytime, Some(0), 0.75, 0, day, 0), Some(1));
        let week = list(serde_json::json!({"settings": {"mode": "dayofweek"}, "items": ["a", "b"]}));
        assert_eq!(playlist_step(&week, Some(0), 0.0, 1, day, 0), None);
        assert_eq!(playlist_step(&week, Some(0), 0.0, 6, day, 0), Some(1));
        let daynight = list(serde_json::json!({"settings": {"mode": "daynight"}, "items": ["a", {"file": "b", "tag": "night"}]}));
        assert_eq!(playlist_step(&daynight, Some(0), 0.0, 0, day, 3), None, "a one-item group stays");
        assert_eq!(playlist_step(&daynight, None, 0.0, 0, night, 3), Some(1), "empty half enters populated group");

        let day_only = list(serde_json::json!({"settings": {"mode": "daynight", "order": "sorted"}, "items": ["a", "b"]}));
        assert_eq!(playlist_step(&day_only, Some(0), 0.0, 0, night, 0), None, "empty night half has no next item");
        assert_eq!(playlist_step(&day_only, None, 0.0, 0, night, 0), None);
        assert_eq!(playlist_step(&day_only, None, 0.0, 0, day, 0), Some(0), "leaving empty half picks first day item");
        assert_eq!(playlist_step(&day_only, Some(0), 0.0, 0, day, 0), Some(1));
    }

    #[test]
    fn playlist_tick_respects_update_on_pause_and_mode() {
        let mut p = playlist::parse(&serde_json::json!({
            "settings": {"mode": "timer", "delay": 1, "updateonpause": false},
            "items": ["1", "2"]
        }));
        assert!(!playlist_should_tick(true, &p, Some(0), 120, 0.0, 0));
        assert!(playlist_should_tick(false, &p, Some(0), 120, 0.0, 0));
        assert!(!playlist_should_tick(false, &p, Some(0), 30, 0.0, 0));

        p.update_on_pause = true;
        assert!(playlist_should_tick(true, &p, Some(0), 120, 0.0, 0));

        let dow = playlist::parse(&serde_json::json!({
            "settings": {"mode": "dayofweek", "updateonpause": true},
            "items": ["1", "2", "3", "4", "5", "6", "7"]
        }));
        assert!(playlist_should_tick(true, &dow, Some(6), 0, 0.0, 0));
        assert!(!playlist_should_tick(true, &dow, Some(6), 99999, 0.0, 6));

        let logon = playlist::parse(&serde_json::json!({
            "settings": {"mode": "logon", "updateonpause": true},
            "items": ["1", "2"]
        }));
        assert!(!playlist_should_tick(false, &logon, Some(0), 99999, 0.0, 0));
        assert!(!playlist_should_tick(true, &logon, Some(0), 99999, 0.0, 0));
    }

    #[test]
    fn daynight_tick_follows_its_timing_and_pause_setting() {
        let list = |timing: &str, on_pause: bool| {
            playlist::parse(&serde_json::json!({
                "settings": {"mode": "daynight", "daynighttiming": timing, "delay": 1, "updateonpause": on_pause},
                "items": ["1", "2"]
            }))
        };
        assert!(playlist_should_tick(false, &list("timer", false), Some(0), 60, 0.0, 0));
        assert!(!playlist_should_tick(false, &list("timer", false), Some(0), 59, 0.0, 0));
        assert!(!playlist_should_tick(true, &list("timer", false), Some(0), 60, 0.0, 0));
        assert!(playlist_should_tick(true, &list("timer", true), Some(0), 60, 0.0, 0));
        assert!(!playlist_should_tick(false, &list("timer", false), None, 99999, 0.0, 0), "empty half never ticks");
        assert!(!playlist_should_tick(true, &list("timer", true), None, 99999, 0.0, 0), "empty half never ticks while paused");
        for timing in ["logon", "never"] {
            assert!(!playlist_should_tick(false, &list(timing, true), Some(0), 99999, 0.0, 0), "{timing}");
        }
    }

    #[test]
    fn daynight_empty_half_start_arms_without_an_active_item() {
        let (day, night) = (DayNightPeriod::Day, DayNightPeriod::Night);
        let list = playlist::parse(&serde_json::json!({
            "settings": {"mode": "daynight", "order": "sorted", "delay": 1, "updateonpause": true},
            "items": ["1", "2"]
        }));
        assert_eq!(list.start_in_period(None, false, night, 0), None);
        assert_eq!(list.start_in_period(Some(0), false, night, 0), None, "resume from opposite half does not load");
        assert_eq!(list.start_in_period(Some(1), true, night, 0), None);
        assert_eq!(list.start_in_period(Some(1), false, day, 0), Some(1));

        let now = Instant::now();
        let running = Running { name: "day-only".into(), list, at: None, since: now, period: night, checked: now };
        assert!(!playlist_should_tick(false, &running.list, running.at, 3600, 0.0, 0));
        assert!(!playlist_should_tick(true, &running.list, running.at, 3600, 0.0, 0));
    }

    #[test]
    fn daynight_flips_from_populated_to_empty_and_back_to_populated() {
        let (day, night) = (DayNightPeriod::Day, DayNightPeriod::Night);
        let list = playlist::parse(&serde_json::json!({
            "settings": {"mode": "daynight", "order": "sorted"},
            "items": ["1", "2"]
        }));
        let now = Instant::now();
        let mut p = Running { name: "day-only".into(), list, at: Some(0), since: now, period: day, checked: now };

        assert_eq!(p.apply_period(day, now), DaylightStep::Keep);
        assert_eq!(p.at, Some(0));

        assert_eq!(p.apply_period(night, now), DaylightStep::Clear { had_item: true });
        assert_eq!((p.period, p.at), (night, None));

        assert_eq!(p.apply_period(night, now), DaylightStep::Keep);
        assert_eq!(p.at, None);

        assert_eq!(p.apply_period(day, now), DaylightStep::Advance);
        assert_eq!((p.period, p.at), (day, None));
        let next = playlist_step(&p.list, p.at, 0.0, 0, p.period, 0);
        assert_eq!(next, Some(0));
        p.at = next;

        assert_eq!(p.apply_period(night, now), DaylightStep::Clear { had_item: true });
        assert_eq!((p.period, p.at), (night, None));
    }

    #[test]
    fn daynight_next_on_empty_half_keeps_playlist_armed_and_reports_empty() {
        let (day, night) = (DayNightPeriod::Day, DayNightPeriod::Night);
        let list = playlist::parse(&serde_json::json!({
            "settings": {"mode": "daynight", "order": "sorted"},
            "items": ["1", "2"]
        }));
        let now = Instant::now();
        let mut p = Running { name: "day-only".into(), list, at: None, since: now, period: night, checked: now };

        assert_eq!(p.next_step(false, now, 0), NextStep::EmptyHalf { had_item: false });
        assert_eq!(p.at, None);

        // Paused in populated day, then night arrives before `next` runs: clears item and reports empty.
        p.period = night;
        p.at = Some(0);
        assert_eq!(p.next_step(true, now, 0), NextStep::EmptyHalf { had_item: true });
        assert_eq!(p.at, None);

        // Period flips back to day before `next` runs: loads first day item.
        p.period = day;
        assert_eq!(p.next_step(false, now, 0), NextStep::Show(0));
        p.at = Some(0);
        assert_eq!(p.next_step(true, now, 0), NextStep::Show(1));

        // Single-item day group stays on its item.
        let one = playlist::parse(&serde_json::json!({
            "settings": {"mode": "daynight", "order": "sorted"},
            "items": ["1"]
        }));
        let mut single = Running { name: "one".into(), list: one, at: Some(0), since: now, period: day, checked: now };
        assert_eq!(single.next_step(true, now, 0), NextStep::Keep);
    }

    /// Drives a `LoadState` whose base is the wallpaper the user had. Returns the step taken.
    fn follow(load: &mut LoadState<&'static str>, shown: &mut &'static str, want: Option<&LoadTarget>, loads_as: Option<&'static str>, held: bool) -> LoadStep {
        let step = load.step(want, || held);
        if step != LoadStep::Keep {
            load.target = want.cloned();
        }
        if step == LoadStep::Load
            && let Some(id) = loads_as
        {
            load.base.get_or_insert(*shown);
            *shown = id;
        } else if matches!(step, LoadStep::Load | LoadStep::Restore)
            && let Some(base) = load.base.take()
        {
            *shown = base;
        }
        step
    }

    #[test]
    fn a_load_rule_loads_once_and_the_users_wallpaper_returns_when_it_ends() {
        let (x, y) = (LoadTarget::Wallpaper("x".into()), LoadTarget::Playlist("y".into()));
        let (mut load, mut shown) = (LoadState::default(), "own");
        assert_eq!(follow(&mut load, &mut shown, None, None, false), LoadStep::Keep);
        assert_eq!((follow(&mut load, &mut shown, Some(&x), Some("x"), false), shown), (LoadStep::Load, "x"));
        assert_eq!((follow(&mut load, &mut shown, Some(&x), Some("again"), false), shown), (LoadStep::Keep, "x"));
        // From one rule to another, the wallpaper to return to stays the user's.
        assert_eq!((follow(&mut load, &mut shown, Some(&y), Some("y"), false), shown), (LoadStep::Load, "y"));
        assert_eq!((follow(&mut load, &mut shown, None, None, false), shown), (LoadStep::Restore, "own"));
        assert_eq!(follow(&mut load, &mut shown, None, None, false), LoadStep::Keep);
    }

    #[test]
    fn a_load_that_fails_is_not_retried_until_the_rule_matches_anew() {
        let (x, gone) = (LoadTarget::Wallpaper("x".into()), LoadTarget::Profile("gone".into()));
        let (mut load, mut shown) = (LoadState::default(), "own");
        assert_eq!((follow(&mut load, &mut shown, Some(&gone), None, false), shown), (LoadStep::Load, "own"));
        assert_eq!(follow(&mut load, &mut shown, Some(&gone), None, false), LoadStep::Keep);
        assert_eq!((follow(&mut load, &mut shown, None, None, false), shown), (LoadStep::Forget, "own"));
        assert_eq!(follow(&mut load, &mut shown, Some(&gone), None, false), LoadStep::Load);
        // Failing over a rule that had loaded brings the user's wallpaper back.
        follow(&mut load, &mut shown, Some(&x), Some("x"), false);
        assert_eq!((follow(&mut load, &mut shown, Some(&gone), None, false), shown), (LoadStep::Load, "own"));
    }

    #[test]
    fn a_paused_or_stopped_screen_changes_only_when_it_plays_again() {
        let x = LoadTarget::Wallpaper("x".into());
        let (mut load, mut shown) = (LoadState::default(), "own");
        assert_eq!((follow(&mut load, &mut shown, Some(&x), Some("x"), true), shown), (LoadStep::Keep, "own"));
        assert_eq!((follow(&mut load, &mut shown, Some(&x), Some("x"), false), shown), (LoadStep::Load, "x"));
        assert_eq!((follow(&mut load, &mut shown, None, None, true), shown), (LoadStep::Keep, "x"));
        assert_eq!((follow(&mut load, &mut shown, None, None, false), shown), (LoadStep::Restore, "own"));
    }

    #[test]
    fn what_the_user_plays_over_a_load_rule_stays_after_the_rule_ends() {
        let x = LoadTarget::Wallpaper("x".into());
        let (mut load, mut shown) = (LoadState::default(), "own");
        follow(&mut load, &mut shown, Some(&x), Some("x"), false);
        // What `Engine::dismiss` leaves after `play`.
        shown = "picked";
        load = LoadState { target: Some(x.clone()), base: None };
        assert_eq!((follow(&mut load, &mut shown, Some(&x), Some("x"), false), shown), (LoadStep::Keep, "picked"));
        assert_eq!((follow(&mut load, &mut shown, None, None, false), shown), (LoadStep::Forget, "picked"));
        assert_eq!((follow(&mut load, &mut shown, Some(&x), Some("x"), false), shown), (LoadStep::Load, "x"));
        assert_eq!((follow(&mut load, &mut shown, None, None, false), shown), (LoadStep::Restore, "picked"));
    }

    #[test]
    fn proc_poll_only_runs_when_running_rule_exists_and_is_rate_limited() {
        let t0 = Instant::now();
        assert!(!should_poll_procs(false, None, t0));
        assert!(!should_poll_procs(false, Some(t0), t0 + PROC_POLL_INTERVAL));
        assert!(should_poll_procs(true, None, t0));
        assert!(!should_poll_procs(true, Some(t0), t0));
        assert!(!should_poll_procs(true, Some(t0), t0 + PROC_POLL_INTERVAL - Duration::from_millis(1)));
        assert!(should_poll_procs(true, Some(t0), t0 + PROC_POLL_INTERVAL));
    }

    #[test]
    fn live_web_helpers_stay_running_without_reclaiming() {
        let mut helpers = vec![piped("sleep", "60"), piped("sleep", "60")];
        let pids: Vec<i32> = helpers.iter().map(|c| c.id() as i32).collect();
        let mut frozen = Vec::new();
        assert!(!reap_web_helpers(&mut helpers, &mut frozen));
        assert_eq!(helpers.len(), 2);
        assert!(pids.iter().all(|p| Path::new(&format!("/proc/{p}")).exists()));
        end_helpers(&mut helpers);
    }

    #[test]
    fn partial_web_helper_exit_kills_siblings_and_reclaims_screens() {
        for kill_idx in [0, 1, 2] {
            let mut helpers = vec![piped("sleep", "60"), piped("sleep", "60"), piped("sleep", "60")];
            let pids: Vec<i32> = helpers.iter().map(|c| c.id() as i32).collect();
            let _ = helpers[kill_idx].kill();
            // Wait briefly for the killed child to exit so try_wait observes it.
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && state(pids[kill_idx]) != 'Z' {
                std::thread::sleep(Duration::from_millis(10));
            }
            let mut frozen = Vec::new();
            let reclaimed = reap_web_helpers(&mut helpers, &mut frozen);
            let alive: Vec<i32> = pids.iter().copied().filter(|p| Path::new(&format!("/proc/{p}")).exists()).collect();
            end_helpers(&mut helpers);
            signal_all(&alive, 9);
            assert!(reclaimed, "kill_idx={kill_idx}: partial helper exit must trigger screen reclaim");
            assert!(helpers.is_empty(), "kill_idx={kill_idx}: remaining helpers must be cleared");
            assert!(alive.is_empty(), "kill_idx={kill_idx}: sibling helpers leaked: {alive:?}");
            assert!(needs_composite(false, "web", helpers.len()));
        }
    }

    #[test]
    fn partial_web_helper_exit_while_frozen_thaws_and_reaps_siblings() {
        let a = std::process::Command::new("sh").args(["-c", "sleep 30 & wait"]).spawn().unwrap();
        let b = piped("sleep", "60");
        std::thread::sleep(Duration::from_millis(150));
        let (a_pid, b_pid) = (a.id() as i32, b.id() as i32);
        let grandkids = descendants(a_pid);
        assert_eq!(grandkids.len(), 1);
        let mut frozen = freeze(&[a_pid, b_pid], true);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(state(a_pid), 'T');
        assert_eq!(state(grandkids[0]), 'T');

        let mut helpers = vec![a, b];
        let _ = helpers[1].kill();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && state(b_pid) != 'Z' {
            std::thread::sleep(Duration::from_millis(10));
        }

        let reclaimed = reap_web_helpers(&mut helpers, &mut frozen);
        std::thread::sleep(Duration::from_millis(80));
        let gk_stopped = Path::new(&format!("/proc/{}", grandkids[0])).exists() && state(grandkids[0]) == 'T';
        let sibling_alive = Path::new(&format!("/proc/{a_pid}")).exists();
        // Clean up any test leftovers before asserting.
        if !frozen.is_empty() {
            freeze(&frozen, false);
        }
        end_helpers(&mut helpers);
        signal_all(&grandkids, 9);
        assert!(reclaimed);
        assert!(helpers.is_empty());
        assert!(frozen.is_empty());
        assert!(!sibling_alive, "sibling helper leaked");
        assert!(!gk_stopped, "sibling descendant stayed frozen (SIGSTOP)");
    }

    #[test]
    fn resolve_hdr_outputs_enforces_connected_components_and_fallback_downgrade() {
        use scene::PostProcessing::{DisplayHdr, Enabled, Ultra};
        let empty = HashSet::new();

        // Disabled / Ultra / missing Vulkan colorspace never enable HDR.
        assert!(!resolve_hdr_outputs(Enabled, true, &[1], &[vec![1]], |_| true, &empty)[&1]);
        assert!(!resolve_hdr_outputs(Ultra, true, &[1], &[vec![1]], |_| true, &empty)[&1]);
        assert!(!resolve_hdr_outputs(DisplayHdr, false, &[1], &[vec![1]], |_| true, &empty)[&1]);
        assert!(!hdr_stack_supported(true, false));
        assert!(!hdr_stack_supported(false, true));
        assert!(hdr_stack_supported(true, true));

        // 3-monitor split chain A(1) -- B(2) -- C(3, SDR) plus independent HDR monitor D(4):
        // A and B are transitively connected to SDR monitor C, so A, B, C all stay SDR while D stays HDR.
        let chain_groups = vec![vec![1, 2], vec![2, 3], vec![4]];
        let chain = resolve_hdr_outputs(DisplayHdr, true, &[1, 2, 3, 4], &chain_groups, |id| id != 3, &empty);
        assert_eq!((chain[&1], chain[&2], chain[&3], chain[&4]), (false, false, false, true));

        // Swapchain fallback downgrade: A(1) -- B(2) -- C(3) are all HDR-capable, but C falls back to SDR swapchain;
        // the entire connected component {1, 2, 3} downgrades to SDR while independent D(4) stays HDR.
        let all_hdr = resolve_hdr_outputs(DisplayHdr, true, &[1, 2, 3, 4], &chain_groups, |_| true, &empty);
        assert_eq!((all_hdr[&1], all_hdr[&2], all_hdr[&3], all_hdr[&4]), (true, true, true, true));

        let fallback = HashSet::from([3]);
        let downgraded = resolve_hdr_outputs(DisplayHdr, true, &[1, 2, 3, 4], &chain_groups, |_| true, &fallback);
        assert_eq!((downgraded[&1], downgraded[&2], downgraded[&3], downgraded[&4]), (false, false, false, true));
    }

    #[test]
    fn handle_reload_result_absorbs_missing_wallpaper_error_and_runs_cleanup() {
        let mut cleaned = false;
        assert!(handle_reload_result(Path::new("/tmp/ok"), Ok(()), || cleaned = true));
        assert!(!cleaned);

        let err: R<()> = Err("missing scene.json".into());
        assert!(!handle_reload_result(Path::new("/tmp/missing"), err, || cleaned = true));
        assert!(cleaned);
    }

    #[test]
    fn hdr_fallback_persists_for_opaque_but_clears_transparent_only_fallback() {
        // Opaque HDR failure persists across SDR resize and transparency changes.
        let (fb, tfb) = next_hdr_fallback_state(false, false, false, true, false);
        assert_eq!((fb, tfb), (true, false));
        assert_eq!(next_hdr_fallback_state(fb, tfb, false, false, false), (true, false));
        assert_eq!(next_hdr_fallback_state(fb, tfb, true, false, false), (true, false));
        assert_eq!(next_hdr_fallback_state(fb, tfb, false, false, false), (true, false));

        // Transparent-only HDR failure (FP16+PQ unavailable) persists while transparent (e.g. resize),
        // but clears when switching back to opaque so 10-bit PQ HDR can be restored.
        let (fb, tfb) = next_hdr_fallback_state(false, false, true, true, false);
        assert_eq!((fb, tfb), (true, true));
        assert_eq!(next_hdr_fallback_state(fb, tfb, true, false, false), (true, true));
        assert_eq!(next_hdr_fallback_state(fb, tfb, false, false, false), (false, false));

        // An HDR request that succeeds clears both flags.
        assert_eq!(next_hdr_fallback_state(true, true, false, true, true), (false, false));
        assert_eq!(next_hdr_fallback_state(true, false, false, true, true), (false, false));
        assert_eq!(next_hdr_fallback_state(false, false, false, false, false), (false, false));
    }

    #[test]
    fn wallpaper_dirty_stays_set_when_direct_draw_does_not_present() {
        assert!(next_wallpaper_dirty(true, false));
        assert!(!next_wallpaper_dirty(true, true));
        assert!(!next_wallpaper_dirty(false, false));
        assert!(!next_wallpaper_dirty(false, true));
    }

    #[test]
    fn hotplug_fallback_and_hdr_changed_retry_converge_connected_components() {
        use scene::PostProcessing::DisplayHdr;

        // Hotplugged output 2 joins existing HDR output 1 in a shared group and fell back at creation:
        // screen 1 (sc_hdr = true) must downgrade to SDR while screen 2 stays SDR and keeps fallback.
        let groups = vec![vec![1, 2]];
        let fallback = HashSet::from([2]);
        let want = resolve_hdr_outputs(DisplayHdr, true, &[1, 2], &groups, |_| true, &fallback);
        assert_eq!((want[&1], want[&2]), (false, false));
        assert!(screen_needs_hdr_recreate(true, want[&1], true, true, false));
        assert!(!screen_needs_hdr_recreate(true, want[&2], false, true, true));

        // After hdr_changed clears fallback on screen 2 (which still has hdr_requested = true, sc_hdr = false),
        // screen_needs_hdr_recreate must trigger a retry so screen 2 does not stay stuck in SDR while screen 1 is HDR.
        let want_retry = resolve_hdr_outputs(DisplayHdr, true, &[1, 2], &groups, |_| true, &HashSet::new());
        assert_eq!((want_retry[&1], want_retry[&2]), (true, true));
        assert!(screen_needs_hdr_recreate(true, want_retry[&2], false, true, false));

        // If screen 2 falls back again, the second pass downgrades screen 1 back to SDR cleanly.
        assert!(!screen_needs_hdr_recreate(true, true, false, true, true));
        assert!(!screen_needs_hdr_recreate(true, true, true, true, false));

        // A missing/failed swapchain (sc_valid == false) ALWAYS triggers recreation even in SDR fallback state.
        assert!(screen_needs_hdr_recreate(false, false, false, false, false));
        assert!(screen_needs_hdr_recreate(false, false, false, true, true));
        assert!(screen_needs_hdr_recreate(false, true, false, true, true));
    }

    #[test]
    fn hdr_changed_resets_fallback_only_for_changed_outputs() {
        let changed = HashSet::from([2]);
        let (mut fb1, mut tfb1) = (true, false);
        let (mut fb2, mut tfb2) = (true, true);
        let t0 = Instant::now();
        let mut b1 = SwapchainBackoff::default();
        let mut b2 = SwapchainBackoff::default();
        b1.record_failure(t0);
        b2.record_failure(t0);

        reset_fallback_for_changed_output(1, &changed, &mut fb1, &mut tfb1, &mut b1);
        reset_fallback_for_changed_output(2, &changed, &mut fb2, &mut tfb2, &mut b2);

        // Unrelated output 1 keeps its fallback and backoff; changed output 2 resets both.
        assert_eq!((fb1, tfb1), (true, false));
        assert!(!b1.can_retry(t0 + Duration::from_millis(10)));
        assert_eq!((fb2, tfb2), (false, false));
        assert!(b2.can_retry(t0 + Duration::from_millis(10)));
        assert_eq!(b2.remaining(t0 + Duration::from_millis(10)), None);
    }

    #[test]
    fn swapchain_backoff_doubles_caps_skips_while_cooling_and_resets() {
        let t0 = Instant::now();
        let mut backoff = SwapchainBackoff::default();

        // Initially ready to retry with no pending wait.
        assert!(backoff.can_retry(t0));
        assert_eq!(backoff.remaining(t0), None);
        assert!(screen_should_attempt_hdr_recreate(false, false, false, true, true, &backoff, t0));

        // Exponential progression: 250ms -> 500ms -> 1s -> 2s -> 4s -> 8s -> 10s -> 10s.
        let expected_ms = [250, 500, 1_000, 2_000, 4_000, 8_000, 10_000, 10_000];
        let mut now = t0;
        for &ms in &expected_ms {
            let delay = backoff.record_failure(now);
            assert_eq!(delay, Duration::from_millis(ms));
            // Cooling down right after failure and 1 ms before deadline.
            assert!(!backoff.can_retry(now));
            assert!(!screen_should_attempt_hdr_recreate(false, false, false, true, true, &backoff, now));
            let almost = now + Duration::from_millis(ms - 1);
            assert!(!backoff.can_retry(almost));
            assert!(!screen_should_attempt_hdr_recreate(false, true, false, true, false, &backoff, almost));
            assert_eq!(backoff.remaining(almost), Some(Duration::from_millis(1)));
            // Retries right when deadline is reached.
            let due = now + Duration::from_millis(ms);
            assert!(backoff.can_retry(due));
            assert!(screen_should_attempt_hdr_recreate(false, false, false, true, true, &backoff, due));
            assert_eq!(backoff.remaining(due), Some(Duration::ZERO));
            now = due;
        }

        // Reset on success or reconfigure clears deadline and restarts at 250ms on a future failure.
        backoff.reset();
        assert!(backoff.can_retry(now));
        assert_eq!(backoff.remaining(now), None);
        assert_eq!(backoff.record_failure(now), SWAPCHAIN_BACKOFF_INITIAL);
    }

    #[test]
    fn clamp_sleep_for_backoff_respects_earliest_deadline_without_oversleeping() {
        let idle = Duration::from_millis(250);
        let anim = Duration::from_millis(16);
        assert_eq!(clamp_sleep_for_backoff(idle, [None, None]), idle);
        assert_eq!(clamp_sleep_for_backoff(idle, [Some(Duration::from_secs(4))]), idle);
        assert_eq!(clamp_sleep_for_backoff(idle, [Some(Duration::from_millis(80)), Some(Duration::from_millis(200))]), Duration::from_millis(80));
        assert_eq!(clamp_sleep_for_backoff(anim, [Some(Duration::from_millis(80))]), anim);
        assert_eq!(clamp_sleep_for_backoff(idle, [Some(Duration::ZERO)]), Duration::ZERO);

        // A screen with a valid swapchain that does not need recreation must NOT shorten sleep
        // even if it holds an expired backoff deadline.
        let t0 = Instant::now();
        let mut stale = SwapchainBackoff::default();
        stale.record_failure(t0);
        let after = t0 + Duration::from_secs(1);
        assert_eq!(stale.remaining(after), Some(Duration::ZERO));
        let rem = screen_backoff_remaining(true, false, false, false, false, &mut stale, after);
        assert_eq!(rem, None);
        assert_eq!(clamp_sleep_for_backoff(idle, [rem]), idle);
        // When the swapchain is missing, the expired deadline still yields Duration::ZERO.
        assert!(!stale.is_active());
        stale.record_failure(t0);
        let missing = screen_backoff_remaining(false, false, false, false, false, &mut stale, after);
        assert_eq!(missing, Some(Duration::ZERO));
        assert_eq!(clamp_sleep_for_backoff(idle, [missing]), Duration::ZERO);
    }

    #[test]
    fn swapchain_target_mismatch_triggers_retry_and_sleep_clamping_until_matched() {
        let t0 = Instant::now();
        let target_ext = vk::Extent2D { width: 2560, height: 1440 };
        let old_ext = vk::Extent2D { width: 1920, height: 1080 };
        let mut backoff = SwapchainBackoff::default();
        backoff.record_failure(t0);

        // Live swapchain with stale extent or transparency does not match target -> retries after backoff.
        assert!(!swapchain_target_matches(None, target_ext, false));
        let extent_mismatch = swapchain_target_matches(Some((old_ext, false)), target_ext, false);
        assert!(!extent_mismatch);
        assert!(!screen_should_attempt_hdr_recreate(extent_mismatch, false, false, false, false, &backoff, t0 + Duration::from_millis(100)));
        assert_eq!(
            screen_backoff_remaining(extent_mismatch, false, false, false, false, &mut backoff, t0 + Duration::from_millis(100)),
            Some(Duration::from_millis(150))
        );
        assert!(screen_should_attempt_hdr_recreate(extent_mismatch, false, false, false, false, &backoff, t0 + Duration::from_millis(250)));

        let alpha_mismatch = swapchain_target_matches(Some((target_ext, false)), target_ext, true);
        assert!(!alpha_mismatch);
        assert!(screen_should_attempt_hdr_recreate(alpha_mismatch, false, false, false, false, &backoff, t0 + Duration::from_millis(250)));

        // Once live swapchain matches both extent and transparency, retries and sleep clamping stop.
        let matched = swapchain_target_matches(Some((target_ext, true)), target_ext, true);
        assert!(matched);
        assert!(!screen_should_attempt_hdr_recreate(matched, false, false, false, false, &backoff, t0 + Duration::from_secs(1)));
        assert_eq!(screen_backoff_remaining(matched, false, false, false, false, &mut backoff, t0 + Duration::from_secs(1)), None);
    }

    #[test]
    fn backoff_clears_once_the_screen_needs_no_recreate() {
        let t0 = Instant::now();
        let mut backoff = SwapchainBackoff::default();
        for _ in 0..4 {
            backoff.record_failure(t0);
        }
        assert_eq!(screen_backoff_remaining(true, false, false, false, false, &mut backoff, t0), None);
        assert!(!backoff.is_active());
        assert_eq!(backoff.record_failure(t0), SWAPCHAIN_BACKOFF_INITIAL);
        // Still needed: the deadline stays.
        assert_eq!(screen_backoff_remaining(false, false, false, false, false, &mut backoff, t0), Some(SWAPCHAIN_BACKOFF_INITIAL));
        assert!(backoff.is_active());
    }

    #[test]
    fn a_group_without_a_swapchain_sleeps_idle() {
        let idle = Duration::from_millis(250);
        assert_eq!(group_sleep(true, false, 50.0, idle), idle);
        assert_eq!(group_sleep(true, true, 50.0, idle), Duration::from_millis(20));
        assert_eq!(group_sleep(false, true, 50.0, idle), idle);
    }

    #[test]
    fn select_group_swapchain_state_falls_back_to_live_member_only_for_composite() {
        let sdr = (vk::Format::B8G8R8A8_UNORM, false);
        let hdr = (vk::Format::A2B10G10R10_UNORM_PACK32, true);

        // Composite group: prefers anchor when live, falls back to first live member when anchor is None.
        assert_eq!(select_group_swapchain_state(true, &[Some(hdr), Some(sdr)]), Some(hdr));
        assert_eq!(select_group_swapchain_state(true, &[None, Some(sdr), Some(hdr)]), Some(sdr));
        assert_eq!(select_group_swapchain_state(true, &[None, None]), None);

        // Direct-drawn group: uses anchor only.
        assert_eq!(select_group_swapchain_state(false, &[None, Some(sdr)]), None);
        assert_eq!(select_group_swapchain_state(false, &[Some(hdr), Some(sdr)]), Some(hdr));
        assert_eq!(select_group_swapchain_state(false, &[]), None);
    }

    #[test]
    fn a_picture_waits_for_its_outputs_new_swapchain() {
        let (old, new) = (Some([1920, 1080]), Some([3840, 2160]));
        assert_eq!(picture_size_now(old, new, false), old);
        assert_eq!(picture_size_now(old, new, true), new);
        assert_eq!(picture_size_now(None, new, false), new, "a group that has none yet still needs one to draw into");
        assert_eq!(picture_size_now(old, None, false), None, "one that is no longer needed goes");
    }

    #[test]
    fn only_a_completed_sdr_fallback_downgrades_hdr_peers() {
        use scene::PostProcessing::DisplayHdr;
        let groups = vec![vec![1, 2]];

        // With no output marked as fallen back, both want HDR.
        let want = resolve_hdr_outputs(DisplayHdr, true, &[1, 2], &groups, |_| true, &HashSet::new());
        assert_eq!((want[&1], want[&2]), (true, true));

        // Only when SDR fallback actually succeeds does next_hdr_fallback_state mark fallback = true
        // and cause connected peer output 2 to downgrade to SDR.
        let (fb, tfb) = next_hdr_fallback_state(false, false, false, true, false);
        assert_eq!((fb, tfb), (true, false));
        let fallback_set = HashSet::from([1]);
        let want_after_sdr_fallback = resolve_hdr_outputs(DisplayHdr, true, &[1, 2], &groups, |_| true, &fallback_set);
        assert_eq!((want_after_sdr_fallback[&1], want_after_sdr_fallback[&2]), (false, false));

        // Returning from transparent fallback to opaque:
        // - If recreate fails transiently, fallback flags remain (true, true) -> peers do not flap to HDR.
        // - When opaque recreate succeeds (HDR or SDR), next_hdr_fallback_state updates them cleanly.
        assert_eq!(resolve_hdr_outputs(DisplayHdr, true, &[1, 2], &groups, |_| true, &fallback_set)[&2], false);
        // Probing want_hdr while ignoring output 1's own transparent fallback sees HDR is desired:
        assert!(resolve_hdr_outputs(DisplayHdr, true, &[1, 2], &groups, |_| true, &HashSet::new())[&1]);
        // Successful opaque HDR recreate clears both flags:
        assert_eq!(next_hdr_fallback_state(true, true, false, true, true), (false, false));
        // Successful opaque SDR fallback promotes transparent fallback to sticky opaque fallback:
        assert_eq!(next_hdr_fallback_state(true, true, false, true, false), (true, false));
        // Successful opaque SDR recreate (when want_hdr == false) clears transparent-only fallback:
        assert_eq!(next_hdr_fallback_state(true, true, false, false, false), (false, false));
    }

    #[test]
    fn is_fatal_swapchain_error_distinguishes_fatal_and_transient_errors() {
        let err = |r: vk::Result| Box::<dyn std::error::Error>::from(r);
        assert!(is_fatal_swapchain_error(err(vk::Result::ERROR_DEVICE_LOST).as_ref()));
        assert!(is_fatal_swapchain_error(err(vk::Result::ERROR_SURFACE_LOST_KHR).as_ref()));
        assert!(!is_fatal_swapchain_error(err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY).as_ref()));
        assert!(!is_fatal_swapchain_error(err(vk::Result::ERROR_OUT_OF_HOST_MEMORY).as_ref()));
        assert!(!is_fatal_swapchain_error(err(vk::Result::ERROR_INITIALIZATION_FAILED).as_ref()));
        let msg: Box<dyn std::error::Error> = "surface has no formats".into();
        assert!(!is_fatal_swapchain_error(msg.as_ref()));
    }

    #[test]
    fn group_draw_readiness_checks_anchor_for_direct_and_any_member_for_composite() {
        // Direct draw checks only anchor (index 0): missing anchor swapchain is never ready/active.
        assert_eq!(group_draw_readiness(false, &[(false, true), (true, true)]), (false, false));
        assert_eq!(group_draw_readiness(false, &[(true, false), (true, true)]), (true, false));
        assert_eq!(group_draw_readiness(false, &[(true, true), (false, false)]), (true, true));
        assert_eq!(group_draw_readiness(false, &[]), (false, false));

        // Composite draw checks any member screen.
        assert_eq!(group_draw_readiness(true, &[(false, true), (true, true)]), (true, true));
        assert_eq!(group_draw_readiness(true, &[(false, true), (true, false)]), (true, false));
        assert_eq!(group_draw_readiness(true, &[(false, true), (false, true)]), (false, false));
    }

    #[test]
    fn layout_change_resets_backoff_only_for_affected_outputs() {
        let make_region = |id: u32, name: &str, pos: [i32; 2], size: [i32; 2]| Region {
            info: ScreenInfo { id, name: name.into(), make: "M".into(), model: name.into(), pos, size },
            key: name.into(),
            output_id: id,
            physical_name: name.into(),
            physical_key: name.into(),
            physical_plain: name.into(),
            split: Split::unsplit(),
            index: 0,
        };
        let r1 = make_region(1, "DP-1", [0, 0], [1920, 1080]);
        let r2 = make_region(2, "DP-2", [1920, 0], [1920, 1080]);
        let r3 = make_region(3, "DP-3", [3840, 0], [1920, 1080]);
        let g1 = Group { anchor_key: "DP-1".into(), members: vec![(1, [0.0, 0.0, 1.0, 1.0])], picture: [1920, 1080], shared: false, span: vec![1] };
        let g2 = Group { anchor_key: "DP-2".into(), members: vec![(2, [0.0, 0.0, 1.0, 1.0])], picture: [1920, 1080], shared: false, span: vec![2] };
        let g12 = Group {
            anchor_key: "DP-1".into(),
            members: vec![(1, [0.0, 0.0, 1.0, 1.0]), (2, [0.0, 0.0, 1.0, 1.0])],
            picture: [1920, 1080],
            shared: true,
            span: vec![1],
        };
        let g3 = Group { anchor_key: "DP-3".into(), members: vec![(3, [0.0, 0.0, 1.0, 1.0])], picture: [1920, 1080], shared: false, span: vec![3] };

        let before_regions = vec![r1.clone(), r2.clone(), r3.clone()];
        let after_regions = vec![r1, r2, r3];
        let k1_before = output_layout_key_from_parts(1, &before_regions, [&g1, &g2, &g3]);
        let k3_before = output_layout_key_from_parts(3, &before_regions, [&g1, &g2, &g3]);
        // Output 2 joins output 1's group while unrelated output 3 stays unchanged.
        let k1_after = output_layout_key_from_parts(1, &after_regions, [&g12, &g3]);
        let k3_after = output_layout_key_from_parts(3, &after_regions, [&g12, &g3]);

        let t0 = Instant::now();
        let mut b1 = SwapchainBackoff::default();
        let mut b3 = SwapchainBackoff::default();
        let mut b_new = SwapchainBackoff::default();
        b1.record_failure(t0);
        b3.record_failure(t0);
        b_new.record_failure(t0);

        reset_backoff_if_layout_changed(Some(&k1_before), &k1_after, &mut b1);
        reset_backoff_if_layout_changed(Some(&k3_before), &k3_after, &mut b3);
        reset_backoff_if_layout_changed(None, &k3_after, &mut b_new);

        assert!(b1.can_retry(t0 + Duration::from_millis(10)));
        assert!(!b3.can_retry(t0 + Duration::from_millis(10)));
        assert!(b_new.can_retry(t0 + Duration::from_millis(10)));
    }
}
