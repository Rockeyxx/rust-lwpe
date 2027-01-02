//! Wayland side: one connection, every output with its place in the layout, and a wlr-layer-shell surface per screen.

use crate::screens::ScreenInfo;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_callback, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_output_v1 as cm_out,
    wp_color_manager_v1 as cm_mgr,
    wp_image_description_info_v1 as img_info,
    wp_image_description_v1 as img_desc,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1 as xmgr, zxdg_output_v1 as xout};
use wayland_protocols_plasma::dpms::client::{org_kde_kwin_dpms as kdpms, org_kde_kwin_dpms_manager as kdpms_mgr};
use wayland_protocols_plasma::plasma_window_management::client::{org_kde_plasma_window as pwin, org_kde_plasma_window_management as pwins};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{zwlr_foreign_toplevel_handle_v1 as top, zwlr_foreign_toplevel_manager_v1 as tops};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1 as shell, zwlr_layer_surface_v1 as lsurf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerLevel {
    Background,
    /// The bottom layer with no mouse input, so Plasma's desktop icons keep their clicks (Fix for KDE).
    Bottom,
    /// The bottom layer with mouse input: above the desktop's own wallpaper (Omarchy, swaybg, hyprpaper), which
    /// shares the background layer and covers us when it starts later, as at login.
    Above,
}

impl LayerLevel {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "background" => Some(Self::Background),
            "bottom" => Some(Self::Bottom),
            "above" => Some(Self::Above),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::Bottom => "bottom",
            Self::Above => "above",
        }
    }

    pub fn takes_mouse(self) -> bool {
        self != Self::Bottom
    }

    fn to_shell(self) -> shell::Layer {
        match self {
            Self::Background => shell::Layer::Background,
            Self::Bottom | Self::Above => shell::Layer::Bottom,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ColorCaps {
    parametric: bool,
    primaries_bt2020: bool,
    tf_st2084_pq: bool,
    done: bool,
}

impl ColorCaps {
    fn record_feature(&mut self, feature: cm_mgr::Feature) {
        if feature == cm_mgr::Feature::Parametric {
            self.parametric = true;
        }
    }

    fn record_tf(&mut self, tf: cm_mgr::TransferFunction) {
        if tf == cm_mgr::TransferFunction::St2084Pq {
            self.tf_st2084_pq = true;
        }
    }

    fn record_primaries(&mut self, primaries: cm_mgr::Primaries) {
        if primaries == cm_mgr::Primaries::Bt2020 {
            self.primaries_bt2020 = true;
        }
    }

    fn supports_hdr(self) -> bool {
        self.done && self.parametric && self.primaries_bt2020 && self.tf_st2084_pq
    }
}

pub const DEFAULT_HDR_MAX_LUM: f32 = 1000.0;
pub const DEFAULT_SDR_WHITE_NITS: f32 = 203.0;
pub const SCRGB_WHITE_NITS: f32 = 80.0;
pub const PQ_MAX_NITS: f32 = 10_000.0;
pub const DEFAULT_HDR_PARAMS: [f32; 2] = [
    DEFAULT_SDR_WHITE_NITS / SCRGB_WHITE_NITS,
    (DEFAULT_SDR_WHITE_NITS / SCRGB_WHITE_NITS) * (DEFAULT_HDR_MAX_LUM / DEFAULT_SDR_WHITE_NITS - 1.0),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct OutputColorInfo {
    tf_named: Option<u32>,
    max_lum: Option<u32>,
    reference_lum: Option<u32>,
    target_max_lum: Option<u32>,
}

impl OutputColorInfo {
    fn is_hdr(self) -> bool {
        matches!(
            self.tf_named,
            Some(v)
                if v == cm_mgr::TransferFunction::St2084Pq as u32
                    || v == cm_mgr::TransferFunction::Hlg as u32
        )
    }

    /// Display HDR `(sdr_white_scale, hdr_boost)` (`g_RenderVar0.xy`) in 80-nit linear units before PQ encoding.
    /// Keeps `sdr_white_scale = 203/80` constant (protocol PQ reference white = 203 cd/m²) and derives boost from
    /// the output's headroom ratio (`max_out / ref_out`) so compositors do not double-apply SDR brightness sliders.
    fn hdr_params(self) -> [f32; 2] {
        let sdr_white_scale = DEFAULT_SDR_WHITE_NITS / SCRGB_WHITE_NITS;
        let max_out = self
            .target_max_lum
            .filter(|&v| v > 0)
            .or_else(|| self.max_lum.filter(|&v| v > 0))
            .map(|v| v as f32)
            .unwrap_or(DEFAULT_HDR_MAX_LUM)
            .max(SCRGB_WHITE_NITS);
        let ref_out = self
            .reference_lum
            .filter(|&v| v > 0)
            .map(|v| v as f32)
            .unwrap_or(DEFAULT_SDR_WHITE_NITS)
            .clamp(SCRGB_WHITE_NITS, max_out);
        let headroom = (max_out / ref_out).clamp(1.0, PQ_MAX_NITS / DEFAULT_SDR_WHITE_NITS);
        let hdr_boost = sdr_white_scale * (headroom - 1.0);
        [sdr_white_scale, hdr_boost]
    }
}

struct CmOutputState {
    proxy: cm_out::WpColorManagementOutputV1,
    pending_desc: Option<(u64, img_desc::WpImageDescriptionV1)>,
    pending_info: OutputColorInfo,
    info: OutputColorInfo,
    query_gen: u64,
    hdr_supported: bool,
    needs_query: bool,
}

impl CmOutputState {
    fn new(proxy: cm_out::WpColorManagementOutputV1) -> Self {
        Self {
            proxy,
            pending_desc: None,
            pending_info: OutputColorInfo::default(),
            info: OutputColorInfo::default(),
            query_gen: 0,
            hdr_supported: false,
            needs_query: true,
        }
    }

    fn destroy(mut self) {
        if let Some((_, desc)) = self.pending_desc.take() {
            desc.destroy();
        }
        self.proxy.destroy();
    }
}

struct OutputDescId(u32, u64);
struct InfoOutputId(u32, u64);

struct DpmsState {
    proxy: kdpms::OrgKdeKwinDpms,
    supported: bool,
    pending_asleep: bool,
}

pub struct Output {
    pub wl: wl_output::WlOutput,
    pub info: ScreenInfo,
    got: [bool; 3],
    mode: [i32; 2],
    pub ready: bool,
    pub configured: Option<(u32, u32)>,
    pub frame_done: bool,
    pub closed: bool,
    /// Unmapped by `hide`: wlroots drops configures sent before the unmap, so acking one is a protocol error.
    hidden: bool,
    pub asleep: bool,
    dpms: Option<DpmsState>,
    cm: Option<CmOutputState>,
}

pub const WINDOW_ID: u32 = 0;
pub const MIN_WINDOW_SIZE: u32 = 64;
pub const MAX_WINDOW_SIZE: u32 = 8192;
pub const DEFAULT_WINDOW_SIZE: (u32, u32) = (1280, 720);

pub fn clamp_window_size(width: u32, height: u32) -> (u32, u32) {
    (width.clamp(MIN_WINDOW_SIZE, MAX_WINDOW_SIZE), height.clamp(MIN_WINDOW_SIZE, MAX_WINDOW_SIZE))
}

fn resolve_configure_size(current: (u32, u32), width: i32, height: i32) -> (u32, u32) {
    let w = if width > 0 { width as u32 } else { current.0 };
    let h = if height > 0 { height as u32 } else { current.1 };
    clamp_window_size(w, h)
}

struct WindowId;

pub struct WindowState {
    requested: (u32, u32),
    pending_size: Option<(u32, u32)>,
    pub configured: Option<(u32, u32)>,
    pub frame_done: bool,
    pub closed: bool,
    outputs: Vec<u32>,
}

impl WindowState {
    fn new(size: (u32, u32)) -> Self {
        Self {
            requested: clamp_window_size(size.0, size.1),
            pending_size: None,
            configured: None,
            frame_done: true,
            closed: false,
            outputs: Vec::new(),
        }
    }
}

fn window_enter_output(outputs: &mut Vec<u32>, id: u32) -> bool {
    if outputs.contains(&id) {
        return false;
    }
    outputs.push(id);
    true
}

fn window_leave_output(outputs: &mut Vec<u32>, id: u32) -> bool {
    let before = outputs.len();
    outputs.retain(|&o| o != id);
    outputs.len() != before
}

/// Window HDR requires at least one entered output and every entered output to support HDR.
fn window_outputs_support_hdr(entered: &[u32], output_hdr: impl Fn(u32) -> bool) -> bool {
    !entered.is_empty() && entered.iter().all(|&id| output_hdr(id))
}

fn reset_frame_done_state(is_window: bool, window: Option<&mut WindowState>, output_frame_done: Option<&mut bool>) {
    if is_window {
        if let Some(w) = window {
            w.frame_done = true;
        }
    } else if let Some(done) = output_frame_done {
        *done = true;
    }
}

fn mark_hdr_changed_outputs(changed: &mut HashSet<u32>, output_id: u32, window_outputs: Option<&[u32]>) {
    changed.insert(output_id);
    if output_id != WINDOW_ID && window_outputs.is_some_and(|outs| outs.contains(&output_id)) {
        changed.insert(WINDOW_ID);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WinState {
    pub focused: bool,
    pub maximized: bool,
    pub fullscreen: bool,
}

impl WinState {
    /// Focus-gated flags for global playback rules: maximized and fullscreen only count while focused.
    #[cfg(test)]
    pub fn focused_flags(self) -> [bool; 3] {
        [self.focused, self.focused && self.maximized, self.focused && self.fullscreen]
    }
}

struct Toplevel {
    handle: top::ZwlrForeignToplevelHandleV1,
    state: WinState,
    outputs: Vec<wl_output::WlOutput>,
    app_id: String,
}

struct PlasmaWindow {
    handle: pwin::OrgKdePlasmaWindow,
    state: WinState,
    geometry: [i32; 4],
    app_id: String,
}

pub struct State {
    pub outputs: HashMap<u32, Output>,
    xdg: Option<xmgr::ZxdgOutputManagerV1>,
    dpms: Option<kdpms_mgr::OrgKdeKwinDpmsManager>,
    cm_mgr: Option<cm_mgr::WpColorManagerV1>,
    cm_caps: ColorCaps,
    pub hdr_changed_outputs: HashSet<u32>,
    pub window: Option<WindowState>,
    pub changed: bool,
    toplevels: Vec<Toplevel>,
    plasma: Vec<PlasmaWindow>,
    wl_pointer: Option<wl_pointer::WlPointer>,
    pub pointer: Option<[f32; 2]>,
    pub pointer_on: Option<u32>,
    pub pointer_down: bool,
    pub pointer_moved: bool,
}

#[cfg(test)]
fn fold(it: impl Iterator<Item = [bool; 3]>) -> [bool; 3] {
    it.fold([false; 3], |a, t| [a[0] | t[0], a[1] | t[1], a[2] | t[2]])
}

fn overlaps(r: [i32; 4], s: &ScreenInfo) -> bool {
    r[2] > 0 && r[3] > 0 && r[0] < s.pos[0] + s.size[0] && s.pos[0] < r[0] + r[2] && r[1] < s.pos[1] + s.size[1] && s.pos[1] < r[1] + r[3]
}

impl State {
    /// Mapped windows as `(app_id, WinState)` with raw protocol state from every output (`None`)
    /// or only the windows on one output (`Some(id)`).
    pub fn windows(&self, on: Option<u32>) -> impl Iterator<Item = (&str, WinState)> {
        let out = on.map(|id| self.outputs.get(&id));
        let wlr = self.toplevels.iter().filter(move |t| match out {
            None => true,
            Some(Some(o)) => t.outputs.contains(&o.wl),
            Some(None) => false,
        }).map(|t| (t.app_id.as_str(), t.state));
        let plasma = self.plasma.iter().filter(move |t| match out {
            None => true,
            Some(Some(o)) => overlaps(t.geometry, &o.info),
            Some(None) => false,
        }).map(|t| (t.app_id.as_str(), t.state));
        wlr.chain(plasma)
    }

    pub fn dpms_supported(&self, id: u32) -> bool {
        self.outputs.get(&id).is_some_and(|o| !o.closed && o.dpms.as_ref().is_some_and(|d| d.supported))
    }

    pub fn asleep(&self, id: u32) -> bool {
        self.outputs.get(&id).is_some_and(|o| !o.closed && o.asleep)
    }

    pub fn supports_hdr(&self) -> bool {
        self.cm_mgr.is_some() && self.cm_caps.supports_hdr()
    }

    pub fn has_hdr_changes(&self) -> bool {
        !self.hdr_changed_outputs.is_empty()
    }

    pub fn take_hdr_changed_outputs(&mut self) -> HashSet<u32> {
        std::mem::take(&mut self.hdr_changed_outputs)
    }

    fn mark_hdr_changed(&mut self, output_id: u32) {
        mark_hdr_changed_outputs(
            &mut self.hdr_changed_outputs,
            output_id,
            self.window.as_ref().map(|w| w.outputs.as_slice()),
        );
    }

    pub fn output_supports_hdr(&self, id: u32) -> bool {
        if !self.supports_hdr() {
            return false;
        }
        let phys_hdr = |oid: u32| self.outputs.get(&oid).is_some_and(|o| !o.closed && o.cm.as_ref().is_some_and(|c| c.hdr_supported));
        if id == WINDOW_ID {
            return self.window.as_ref().is_some_and(|w| window_outputs_support_hdr(&w.outputs, phys_hdr));
        }
        phys_hdr(id)
    }

    pub fn output_hdr_params(&self, id: u32) -> [f32; 2] {
        let oid = if id == WINDOW_ID {
            self.window.as_ref().and_then(|w| w.outputs.first().copied())
        } else {
            Some(id)
        };
        oid.and_then(|oid| self.outputs.get(&oid))
            .filter(|o| !o.closed)
            .and_then(|o| o.cm.as_ref())
            .map(|c| c.info.hdr_params())
            .unwrap_or(DEFAULT_HDR_PARAMS)
    }

    fn has_pending_color_queries(&self) -> bool {
        self.outputs.values().any(|o| !o.closed && o.cm.as_ref().is_some_and(|c| c.pending_desc.is_some()))
    }

    fn start_output_color_query(&mut self, id: u32, qh: &QueueHandle<State>) {
        let Some(o) = self.outputs.get_mut(&id) else { return };
        if o.closed {
            return;
        }
        let Some(cm) = o.cm.as_mut() else { return };
        if let Some((_, desc)) = cm.pending_desc.take() {
            desc.destroy();
        }
        cm.query_gen = cm.query_gen.wrapping_add(1);
        cm.pending_info = OutputColorInfo::default();
        cm.needs_query = false;
        let desc = cm.proxy.get_image_description(qh, OutputDescId(id, cm.query_gen));
        cm.pending_desc = Some((cm.query_gen, desc));
    }

    fn start_pending_output_color_queries(&mut self, qh: &QueueHandle<State>) {
        let ids: Vec<u32> = self
            .outputs
            .iter()
            .filter(|(_, o)| !o.closed && o.cm.as_ref().is_some_and(|c| c.needs_query))
            .map(|(&id, _)| id)
            .collect();
        for id in ids {
            self.start_output_color_query(id, qh);
        }
    }

    pub fn ready(&self) -> Vec<ScreenInfo> {
        let mut v: Vec<ScreenInfo> = self.outputs.values().filter(|o| o.ready && !o.closed).map(|o| o.info.clone()).collect();
        v.sort_by_key(|i| i.id);
        v
    }

    fn check(&mut self, id: u32) {
        let has_xdg = self.xdg.is_some();
        if let Some(o) = self.outputs.get_mut(&id) {
            if !has_xdg && o.got[0] {
                o.info.size = o.mode;
                o.got[2] = true;
            }
            if o.got.iter().all(|&g| g) && !o.info.name.is_empty() {
                o.ready = true;
                self.changed = true;
            }
        }
    }
}

fn window_state(states: &[u8]) -> WinState {
    let has = |v: top::State| states.as_chunks::<4>().0.iter().any(|b| u32::from_ne_bytes(*b) == v as u32);
    WinState {
        focused: has(top::State::Activated),
        maximized: has(top::State::Maximized),
        fullscreen: has(top::State::Fullscreen),
    }
}

fn dpms_mode_asleep(mode: u32) -> bool {
    mode != 0
}

fn apply_dpms_done(supported: bool, pending_asleep: bool) -> bool {
    supported && pending_asleep
}

fn plasma_state(flags: u32) -> WinState {
    WinState {
        focused: flags & 0x1 != 0,
        maximized: flags & 0x4 != 0,
        fullscreen: flags & 0x8 != 0,
    }
}

enum SurfaceRole {
    Layer(lsurf::ZwlrLayerSurfaceV1),
    Window {
        toplevel: xdg_toplevel::XdgToplevel,
        xdg_surface: xdg_surface::XdgSurface,
    },
}

pub struct Surface {
    pub id: u32,
    pub wl: wl_surface::WlSurface,
    role: SurfaceRole,
}

impl Surface {
    pub fn ptr(&self) -> *mut std::ffi::c_void {
        self.wl.id().as_ptr() as _
    }

    pub fn is_window(&self) -> bool {
        matches!(self.role, SurfaceRole::Window { .. })
    }
}

pub struct Wl {
    pub conn: Connection,
    pub queue: EventQueue<State>,
    pub state: State,
    compositor: wl_compositor::WlCompositor,
    shell: Option<shell::ZwlrLayerShellV1>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    pub level: LayerLevel,
}

impl Drop for Wl {
    fn drop(&mut self) {
        if let Some(cm) = self.state.cm_mgr.take() {
            cm.destroy();
        }
        if self.state.window.is_none()
            && let Some(wm) = self.wm_base.take()
        {
            wm.destroy();
        }
        let _ = self.conn.flush();
    }
}

impl Wl {
    pub fn connect(level: LayerLevel) -> Result<Self, Box<dyn Error>> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 4..=6, ())?;
        let shell: shell::ZwlrLayerShellV1 = globals.bind(&qh, 1..=4, ())?;
        let xdg: Option<xmgr::ZxdgOutputManagerV1> = globals.bind(&qh, 1..=3, ()).ok();
        let dpms: Option<kdpms_mgr::OrgKdeKwinDpmsManager> = globals.bind(&qh, 1..=1, ()).ok();
        let cm_mgr: Option<cm_mgr::WpColorManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
        let tops: Option<tops::ZwlrForeignToplevelManagerV1> = globals.bind(&qh, 1..=3, ()).ok();
        let _pwins: Option<pwins::OrgKdePlasmaWindowManagement> = if tops.is_none() { globals.bind(&qh, 1..=16, ()).ok() } else { None };
        let _seat: Option<wl_seat::WlSeat> = globals.bind(&qh, 1..=5, ()).ok();
        let mut state = State {
            outputs: HashMap::new(),
            xdg,
            dpms,
            cm_mgr,
            cm_caps: ColorCaps::default(),
            hdr_changed_outputs: HashSet::new(),
            window: None,
            changed: true,
            toplevels: vec![],
            plasma: vec![],
            wl_pointer: None,
            pointer: None,
            pointer_on: None,
            pointer_down: false,
            pointer_moved: false,
        };
        for g in globals.contents().clone_list() {
            if g.interface == "wl_output" && g.version >= 4 {
                add_output(&mut state, globals.registry(), g.name, &qh);
            }
        }
        queue.roundtrip(&mut state)?;
        state.start_pending_output_color_queries(&qh);
        queue.roundtrip(&mut state)?;
        if state.has_pending_color_queries() {
            let _ = queue.roundtrip(&mut state);
        }
        Ok(Wl { conn, queue, state, compositor, shell: Some(shell), wm_base: None, level })
    }

    pub fn connect_window() -> Result<Self, Box<dyn Error>> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 4..=6, ())?;
        let wm_base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=6, ())?;
        let cm_mgr: Option<cm_mgr::WpColorManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
        let _seat: Option<wl_seat::WlSeat> = globals.bind(&qh, 1..=5, ()).ok();
        let mut state = State {
            outputs: HashMap::new(),
            xdg: None,
            dpms: None,
            cm_mgr,
            cm_caps: ColorCaps::default(),
            hdr_changed_outputs: HashSet::new(),
            window: None,
            changed: false,
            toplevels: vec![],
            plasma: vec![],
            wl_pointer: None,
            pointer: None,
            pointer_on: None,
            pointer_down: false,
            pointer_moved: false,
        };
        for g in globals.contents().clone_list() {
            if g.interface == "wl_output" && g.version >= 4 {
                add_output(&mut state, globals.registry(), g.name, &qh);
            }
        }
        queue.roundtrip(&mut state)?;
        state.start_pending_output_color_queries(&qh);
        queue.roundtrip(&mut state)?;
        if state.has_pending_color_queries() {
            let _ = queue.roundtrip(&mut state);
        }
        Ok(Wl { conn, queue, state, compositor, shell: None, wm_base: Some(wm_base), level: LayerLevel::Background })
    }

    pub fn supports_hdr(&self) -> bool {
        self.state.supports_hdr()
    }

    pub fn output_supports_hdr(&self, id: u32) -> bool {
        self.state.output_supports_hdr(id)
    }

    pub fn output_hdr_params(&self, id: u32) -> [f32; 2] {
        self.state.output_hdr_params(id)
    }

    /// The output named `name`, else the first screen.
    pub fn pick(&self, name: Option<&str>) -> Result<u32, Box<dyn Error>> {
        let ready = self.state.ready();
        match name {
            Some(n) => ready.iter().find(|s| s.name == n).map(|s| s.id).ok_or_else(|| {
                let names: Vec<_> = ready.iter().map(|s| s.name.as_str()).collect();
                format!("output {n} not found (have {names:?})").into()
            }),
            None => crate::screens::first(&ready).map(|i| ready[i].id).ok_or_else(|| "no outputs".into()),
        }
    }

    pub fn display_ptr(&self) -> *mut std::ffi::c_void {
        self.conn.backend().display_ptr() as _
    }

    /// A layer surface on output `id`, after its first configure; None if the compositor closed it at once.
    pub fn surface(&mut self, id: u32) -> Result<Option<Surface>, Box<dyn Error>> {
        let Some(shell) = self.shell.as_ref() else {
            return Err("layer shell not bound".into());
        };
        let qh = self.queue.handle();
        let Some(o) = self.state.outputs.get_mut(&id) else { return Ok(None) };
        (o.configured, o.frame_done, o.hidden) = (None, true, false);
        let wl = self.compositor.create_surface(&qh, id);
        let region = self.compositor.create_region(&qh, ());
        wl.set_input_region(Some(&region));
        region.destroy();
        let layer = shell.get_layer_surface(&wl, Some(&o.wl), self.level.to_shell(), "rust-lwpe".into(), &qh, id);
        layer.set_anchor(lsurf::Anchor::all());
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(lsurf::KeyboardInteractivity::None);
        wl.commit();
        let s = Surface { id, wl, role: SurfaceRole::Layer(layer) };
        while self.state.outputs.get(&id).is_some_and(|o| o.configured.is_none() && !o.closed) {
            self.queue.blocking_dispatch(&mut self.state)?;
        }
        if self.state.outputs.get(&id).is_none_or(|o| o.closed) {
            self.destroy(s);
            return Ok(None);
        }
        Ok(Some(s))
    }

    /// An xdg-shell toplevel window surface, after its first configure; None if the compositor closed it at once.
    pub fn window(&mut self, title: &str, size: (u32, u32)) -> Result<Option<Surface>, Box<dyn Error>> {
        let Some(wm_base) = self.wm_base.as_ref() else {
            return Err("xdg_wm_base not bound".into());
        };
        let size = clamp_window_size(size.0, size.1);
        let qh = self.queue.handle();
        self.state.window = Some(WindowState::new(size));
        let wl = self.compositor.create_surface(&qh, WindowId);
        let xdg_surface = wm_base.get_xdg_surface(&wl, &qh, WindowId);
        let toplevel = xdg_surface.get_toplevel(&qh, WindowId);
        toplevel.set_title(title.to_string());
        toplevel.set_app_id("rust-lwpe-window".to_string());
        toplevel.set_min_size(MIN_WINDOW_SIZE as i32, MIN_WINDOW_SIZE as i32);
        wl.commit();
        let s = Surface { id: WINDOW_ID, wl, role: SurfaceRole::Window { toplevel, xdg_surface } };
        while self.state.window.as_ref().is_some_and(|w| w.configured.is_none() && !w.closed) {
            if let Err(e) = self.queue.blocking_dispatch(&mut self.state) {
                self.destroy(s);
                return Err(e.into());
            }
        }
        if self.state.window.as_ref().is_none_or(|w| w.closed) {
            self.destroy(s);
            return Ok(None);
        }
        Ok(Some(s))
    }

    pub fn window_closed(&self) -> bool {
        self.state.window.as_ref().is_some_and(|w| w.closed)
    }

    pub fn destroy(&mut self, s: Surface) {
        match s.role {
            SurfaceRole::Layer(layer) => {
                layer.destroy();
            }
            SurfaceRole::Window { toplevel, xdg_surface } => {
                toplevel.destroy();
                xdg_surface.destroy();
                self.state.window = None;
            }
        }
        s.wl.destroy();
        let _ = self.conn.flush();
    }

    pub fn configured(&self, s: &Surface) -> Option<(u32, u32)> {
        if s.is_window() {
            self.state.window.as_ref().and_then(|w| w.configured)
        } else {
            self.state.outputs.get(&s.id).and_then(|o| o.configured)
        }
    }

    pub fn frame_done(&self, s: &Surface) -> bool {
        if s.is_window() {
            self.state.window.as_ref().is_some_and(|w| w.frame_done)
        } else {
            self.state.outputs.get(&s.id).is_some_and(|o| o.frame_done)
        }
    }

    pub fn reset_frame_done(&mut self, s: &Surface) {
        let out_done = self.state.outputs.get_mut(&s.id).map(|o| &mut o.frame_done);
        reset_frame_done_state(s.is_window(), self.state.window.as_mut(), out_done);
    }

    pub fn set_mouse(&mut self, s: &Surface, on: bool) {
        if s.is_window() {
            return;
        }
        if on && self.level.takes_mouse() {
            s.wl.set_input_region(None);
        } else {
            let region = self.compositor.create_region(&self.queue.handle(), ());
            s.wl.set_input_region(Some(&region));
            region.destroy();
        }
        s.wl.commit();
    }

    pub fn set_input_rects(&mut self, s: &Surface, rects: &[[u32; 4]]) {
        if s.is_window() {
            return;
        }
        let region = self.compositor.create_region(&self.queue.handle(), ());
        if self.level.takes_mouse() {
            for &[x, y, w, h] in rects {
                if w > 0 && h > 0 {
                    region.add(x as i32, y as i32, w as i32, h as i32);
                }
            }
        }
        s.wl.set_input_region(Some(&region));
        region.destroy();
        s.wl.commit();
    }

    pub fn set_opaque_rects(&mut self, s: &Surface, rects: Option<&[[u32; 4]]>) {
        if s.is_window() {
            return;
        }
        match rects {
            None => s.wl.set_opaque_region(None),
            Some(list) => {
                let region = self.compositor.create_region(&self.queue.handle(), ());
                for &[x, y, w, h] in list {
                    if w > 0 && h > 0 {
                        region.add(x as i32, y as i32, w as i32, h as i32);
                    }
                }
                s.wl.set_opaque_region(Some(&region));
                region.destroy();
            }
        }
        s.wl.commit();
    }

    pub fn is_hidden(&self, s: &Surface) -> bool {
        !s.is_window() && self.state.outputs.get(&s.id).is_some_and(|o| o.hidden)
    }

    /// Ask for a frame callback; the compositor stops sending them while the output is hidden.
    pub fn request_frame(&mut self, s: &Surface) {
        if s.is_window() {
            if let Some(w) = self.state.window.as_mut() {
                w.frame_done = false;
            }
            s.wl.frame(&self.queue.handle(), WindowId);
        } else {
            if let Some(o) = self.state.outputs.get_mut(&s.id) {
                o.frame_done = false;
            }
            s.wl.frame(&self.queue.handle(), s.id);
        }
    }

    pub fn hide(&mut self, s: &Surface) {
        if s.is_window() {
            return;
        }
        s.wl.attach(None, 0, 0);
        s.wl.commit();
        if let Some(o) = self.state.outputs.get_mut(&s.id) {
            (o.frame_done, o.hidden) = (true, true);
        }
        // Take in the configures sent before the compositor saw the unmap while `hidden` skips them.
        let _ = self.queue.roundtrip(&mut self.state);
    }

    pub fn show(&mut self, s: &Surface) -> Result<(), Box<dyn Error>> {
        if s.is_window() {
            return Ok(());
        }
        let Some(o) = self.state.outputs.get_mut(&s.id) else {
            return Ok(());
        };
        if !o.hidden {
            return Ok(());
        }
        (o.configured, o.hidden) = (None, false);
        s.wl.commit();
        while self.state.outputs.get(&s.id).is_some_and(|o| o.configured.is_none() && !o.closed) {
            self.queue.blocking_dispatch(&mut self.state)?;
        }
        if let Some(o) = self.state.outputs.get_mut(&s.id) {
            o.frame_done = true;
        }
        Ok(())
    }
}

fn add_output(s: &mut State, reg: &wl_registry::WlRegistry, name: u32, qh: &QueueHandle<State>) {
    let wl: wl_output::WlOutput = reg.bind(name, 4, qh, name);
    if let Some(m) = &s.xdg {
        m.get_xdg_output(&wl, qh, name);
    }
    let dpms = s.dpms.as_ref().map(|m| DpmsState { proxy: m.get(&wl, qh, name), supported: false, pending_asleep: false });
    let cm = s.cm_mgr.as_ref().map(|m| {
        let mut c = CmOutputState::new(m.get_output(&wl, qh, name));
        if s.cm_caps.done {
            c.query_gen = 1;
            c.needs_query = false;
            let desc = c.proxy.get_image_description(qh, OutputDescId(name, c.query_gen));
            c.pending_desc = Some((c.query_gen, desc));
        }
        c
    });
    let info = ScreenInfo { id: name, name: String::new(), make: String::new(), model: String::new(), pos: [0, 0], size: [0, 0] };
    s.outputs.insert(name, Output { wl, info, got: [false; 3], mode: [0, 0], ready: false, configured: None, frame_done: true, closed: false, hidden: false, asleep: false, dpms, cm });
}

fn close_output(o: &mut Output, id: u32, changed: &mut bool, hdr_changed_outputs: &mut HashSet<u32>) {
    if let Some(d) = o.dpms.take() {
        d.proxy.release();
    }
    if let Some(cm) = o.cm.take() {
        if cm.hdr_supported {
            hdr_changed_outputs.insert(id);
        }
        cm.destroy();
    }
    o.asleep = false;
    o.closed = true;
    *changed = true;
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(s: &mut Self, reg: &wl_registry::WlRegistry, e: wl_registry::Event, _: &GlobalListContents, _: &Connection, qh: &QueueHandle<Self>) {
        match e {
            wl_registry::Event::Global { name, interface, version } if interface == "wl_output" && version >= 4 => add_output(s, reg, name, qh),
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(o) = s.outputs.get_mut(&name) {
                    close_output(o, name, &mut s.changed, &mut s.hdr_changed_outputs);
                }
                if let Some(w) = s.window.as_mut()
                    && window_leave_output(&mut w.outputs, name)
                {
                    s.hdr_changed_outputs.insert(WINDOW_ID);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(s: &mut Self, _: &wl_output::WlOutput, e: wl_output::Event, id: &u32, _: &Connection, _: &QueueHandle<Self>) {
        let Some(o) = s.outputs.get_mut(id) else { return };
        match e {
            wl_output::Event::Name { name } => o.info.name = name,
            wl_output::Event::Geometry { x, y, make, model, .. } => {
                (o.info.make, o.info.model) = (make, model);
                if s.xdg.is_none() {
                    o.info.pos = [x, y];
                }
                o.got[0] = true;
            }
            wl_output::Event::Mode { flags: WEnum::Value(f), width, height, .. } if f.contains(wl_output::Mode::Current) => o.mode = [width, height],
            wl_output::Event::Done => {
                if s.xdg.is_none() {
                    o.got[1] = true;
                }
                if o.ready {
                    s.changed = true;
                }
                s.check(*id);
            }
            _ => {}
        }
    }
}

impl Dispatch<xout::ZxdgOutputV1, u32> for State {
    fn event(s: &mut Self, _: &xout::ZxdgOutputV1, e: xout::Event, id: &u32, _: &Connection, _: &QueueHandle<Self>) {
        let Some(o) = s.outputs.get_mut(id) else { return };
        match e {
            xout::Event::LogicalPosition { x, y } => (o.info.pos, o.got[1]) = ([x, y], true),
            xout::Event::LogicalSize { width, height } => (o.info.size, o.got[2]) = ([width, height], true),
            xout::Event::Done => s.check(*id),
            _ => {}
        }
    }
}

impl Dispatch<lsurf::ZwlrLayerSurfaceV1, u32> for State {
    fn event(s: &mut Self, l: &lsurf::ZwlrLayerSurfaceV1, e: lsurf::Event, id: &u32, _: &Connection, _: &QueueHandle<Self>) {
        let Some(o) = s.outputs.get_mut(id) else { return };
        match e {
            lsurf::Event::Configure { .. } if o.hidden => {}
            lsurf::Event::Configure { serial, width, height } => {
                l.ack_configure(serial);
                o.configured = Some((width, height));
            }
            lsurf::Event::Closed => close_output(o, *id, &mut s.changed, &mut s.hdr_changed_outputs),
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(_: &mut Self, wm: &xdg_wm_base::XdgWmBase, e: xdg_wm_base::Event, _: &(), conn: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = e {
            wm.pong(serial);
            let _ = conn.flush();
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, WindowId> for State {
    fn event(s: &mut Self, xdg: &xdg_surface::XdgSurface, e: xdg_surface::Event, _: &WindowId, _: &Connection, _: &QueueHandle<Self>) {
        if let (xdg_surface::Event::Configure { serial }, Some(w)) = (e, s.window.as_mut()) {
            xdg.ack_configure(serial);
            w.configured = Some(w.pending_size.take().unwrap_or(w.configured.unwrap_or(w.requested)));
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, WindowId> for State {
    fn event(s: &mut Self, _: &xdg_toplevel::XdgToplevel, e: xdg_toplevel::Event, _: &WindowId, _: &Connection, _: &QueueHandle<Self>) {
        let Some(w) = s.window.as_mut() else { return };
        match e {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                let current = w.configured.unwrap_or(w.requested);
                w.pending_size = Some(resolve_configure_size(current, width, height));
            }
            xdg_toplevel::Event::Close => w.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, WindowId> for State {
    fn event(s: &mut Self, _: &wl_surface::WlSurface, e: wl_surface::Event, _: &WindowId, _: &Connection, _: &QueueHandle<Self>) {
        let Some(w) = s.window.as_mut() else { return };
        match e {
            wl_surface::Event::Enter { output } => {
                if let Some(&id) = output.data::<u32>()
                    && window_enter_output(&mut w.outputs, id)
                {
                    s.hdr_changed_outputs.insert(WINDOW_ID);
                }
            }
            wl_surface::Event::Leave { output } => {
                if let Some(&id) = output.data::<u32>()
                    && window_leave_output(&mut w.outputs, id)
                {
                    s.hdr_changed_outputs.insert(WINDOW_ID);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, WindowId> for State {
    fn event(s: &mut Self, _: &wl_callback::WlCallback, e: wl_callback::Event, _: &WindowId, _: &Connection, _: &QueueHandle<Self>) {
        if let (wl_callback::Event::Done { .. }, Some(w)) = (e, s.window.as_mut()) {
            w.frame_done = true;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, u32> for State {
    fn event(s: &mut Self, _: &wl_callback::WlCallback, e: wl_callback::Event, id: &u32, _: &Connection, _: &QueueHandle<Self>) {
        if let (wl_callback::Event::Done { .. }, Some(o)) = (e, s.outputs.get_mut(id)) {
            o.frame_done = true;
        }
    }
}

wayland_client::delegate_noop!(State: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(State: ignore xmgr::ZxdgOutputManagerV1);
wayland_client::delegate_noop!(State: ignore kdpms_mgr::OrgKdeKwinDpmsManager);

impl Dispatch<kdpms::OrgKdeKwinDpms, u32> for State {
    fn event(s: &mut Self, _: &kdpms::OrgKdeKwinDpms, e: kdpms::Event, id: &u32, _: &Connection, _: &QueueHandle<Self>) {
        let Some(o) = s.outputs.get_mut(id) else { return };
        let Some(d) = o.dpms.as_mut() else { return };
        match e {
            kdpms::Event::Supported { supported } => d.supported = supported != 0,
            kdpms::Event::Mode { mode } => d.pending_asleep = dpms_mode_asleep(mode),
            kdpms::Event::Done => o.asleep = apply_dpms_done(d.supported, d.pending_asleep),
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, u32> for State {
    fn event(_: &mut Self, _: &wl_surface::WlSurface, _: wl_surface::Event, _: &u32, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<tops::ZwlrForeignToplevelManagerV1, ()> for State {
    fn event(s: &mut Self, _: &tops::ZwlrForeignToplevelManagerV1, e: tops::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let tops::Event::Toplevel { toplevel } = e {
            s.toplevels.push(Toplevel { handle: toplevel, state: WinState::default(), outputs: Vec::new(), app_id: String::new() });
        }
    }

    wayland_client::event_created_child!(State, tops::ZwlrForeignToplevelManagerV1, [tops::EVT_TOPLEVEL_OPCODE => (top::ZwlrForeignToplevelHandleV1, ())]);
}

impl Dispatch<top::ZwlrForeignToplevelHandleV1, ()> for State {
    fn event(s: &mut Self, h: &top::ZwlrForeignToplevelHandleV1, e: top::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let top::Event::Closed = e {
            h.destroy();
            s.toplevels.retain(|t| &t.handle != h);
            return;
        }
        let Some(t) = s.toplevels.iter_mut().find(|t| &t.handle == h) else { return };
        match e {
            top::Event::AppId { app_id } => t.app_id = app_id,
            top::Event::State { state } => t.state = window_state(&state),
            top::Event::OutputEnter { output } => t.outputs.push(output),
            top::Event::OutputLeave { output } => t.outputs.retain(|o| o != &output),
            _ => {}
        }
    }
}

impl Dispatch<pwins::OrgKdePlasmaWindowManagement, ()> for State {
    fn event(s: &mut Self, m: &pwins::OrgKdePlasmaWindowManagement, e: pwins::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        let w = match e {
            pwins::Event::Window { id } => m.get_window(id, qh, ()),
            pwins::Event::WindowWithUuid { uuid, .. } => m.get_window_by_uuid(uuid, qh, ()),
            _ => return,
        };
        s.plasma.push(PlasmaWindow { handle: w, state: WinState::default(), geometry: [0; 4], app_id: String::new() });
    }
}

impl Dispatch<pwin::OrgKdePlasmaWindow, ()> for State {
    fn event(s: &mut Self, w: &pwin::OrgKdePlasmaWindow, e: pwin::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let pwin::Event::Unmapped = e {
            if w.version() >= 4 {
                w.destroy();
            }
            s.plasma.retain(|t| &t.handle != w);
            return;
        }
        let Some(t) = s.plasma.iter_mut().find(|t| &t.handle == w) else { return };
        match e {
            pwin::Event::AppIdChanged { app_id } => t.app_id = app_id,
            pwin::Event::StateChanged { flags } => t.state = plasma_state(flags),
            pwin::Event::Geometry { x, y, width, height } => t.geometry = [x, y, width as i32, height as i32],
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(s: &mut Self, seat: &wl_seat::WlSeat, e: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(c) } = e
            && c.contains(wl_seat::Capability::Pointer)
            && s.wl_pointer.is_none()
        {
            s.wl_pointer = Some(seat.get_pointer(qh, ()));
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(s: &mut Self, _: &wl_pointer::WlPointer, e: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            wl_pointer::Event::Enter { surface, surface_x, surface_y, .. } => {
                s.pointer_on = surface.data::<u32>().copied().or_else(|| surface.data::<WindowId>().map(|_| WINDOW_ID));
                s.pointer = Some([surface_x as f32, surface_y as f32]);
            }
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => s.pointer = Some([surface_x as f32, surface_y as f32]),
            wl_pointer::Event::Leave { .. } => s.pointer_down = false,
            wl_pointer::Event::Button { button: 0x110, state: WEnum::Value(st), .. } => s.pointer_down = st == wl_pointer::ButtonState::Pressed,
            _ => return,
        }
        s.pointer_moved = true;
    }
}

impl Dispatch<cm_mgr::WpColorManagerV1, ()> for State {
    fn event(s: &mut Self, _: &cm_mgr::WpColorManagerV1, e: cm_mgr::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        match e {
            cm_mgr::Event::SupportedFeature { feature: WEnum::Value(f) } => s.cm_caps.record_feature(f),
            cm_mgr::Event::SupportedTfNamed { tf: WEnum::Value(tf) } => s.cm_caps.record_tf(tf),
            cm_mgr::Event::SupportedPrimariesNamed { primaries: WEnum::Value(p) } => s.cm_caps.record_primaries(p),
            cm_mgr::Event::Done => {
                s.cm_caps.done = true;
                s.start_pending_output_color_queries(qh);
            }
            _ => {}
        }
    }
}

impl Dispatch<cm_out::WpColorManagementOutputV1, u32> for State {
    fn event(s: &mut Self, _: &cm_out::WpColorManagementOutputV1, e: cm_out::Event, id: &u32, _: &Connection, qh: &QueueHandle<Self>) {
        if let cm_out::Event::ImageDescriptionChanged = e {
            s.start_output_color_query(*id, qh);
        }
    }
}

impl Dispatch<img_desc::WpImageDescriptionV1, OutputDescId> for State {
    fn event(s: &mut Self, desc: &img_desc::WpImageDescriptionV1, e: img_desc::Event, data: &OutputDescId, _: &Connection, qh: &QueueHandle<Self>) {
        let OutputDescId(id, query_gen) = *data;
        match e {
            img_desc::Event::Ready { .. } | img_desc::Event::Ready2 { .. } => {
                let current = s
                    .outputs
                    .get(&id)
                    .and_then(|o| o.cm.as_ref())
                    .is_some_and(|cm| cm.query_gen == query_gen && !o_closed(&s.outputs, id));
                if current {
                    desc.get_information(qh, InfoOutputId(id, query_gen));
                } else if let Some(cm) = s.outputs.get_mut(&id).and_then(|o| o.cm.as_mut())
                    && cm.pending_desc.as_ref().is_some_and(|(g, _)| *g == query_gen)
                    && let Some((_, pending)) = cm.pending_desc.take()
                {
                    pending.destroy();
                }
            }
            img_desc::Event::Failed { .. } => {
                let mut changed = false;
                if let Some(o) = s.outputs.get_mut(&id)
                    && let Some(cm) = o.cm.as_mut()
                {
                    if cm.pending_desc.as_ref().is_some_and(|(g, _)| *g == query_gen)
                        && let Some((_, pending)) = cm.pending_desc.take()
                    {
                        pending.destroy();
                    }
                    if cm.query_gen == query_gen {
                        cm.pending_info = OutputColorInfo::default();
                        if cm.hdr_supported || cm.info != OutputColorInfo::default() {
                            cm.hdr_supported = false;
                            cm.info = OutputColorInfo::default();
                            changed = true;
                        }
                    }
                }
                if changed {
                    s.mark_hdr_changed(id);
                }
            }
            _ => {}
        }
    }
}

fn o_closed(outputs: &HashMap<u32, Output>, id: u32) -> bool {
    outputs.get(&id).is_none_or(|o| o.closed)
}

impl Dispatch<img_info::WpImageDescriptionInfoV1, InfoOutputId> for State {
    fn event(s: &mut Self, _: &img_info::WpImageDescriptionInfoV1, e: img_info::Event, data: &InfoOutputId, _: &Connection, _: &QueueHandle<Self>) {
        let InfoOutputId(id, query_gen) = *data;
        let mut changed = false;
        {
            let Some(o) = s.outputs.get_mut(&id) else { return };
            let Some(cm) = o.cm.as_mut() else { return };
            if cm.query_gen != query_gen {
                return;
            }
            match e {
                img_info::Event::TfNamed { tf: WEnum::Value(tf) } => cm.pending_info.tf_named = Some(tf as u32),
                img_info::Event::Luminances { max_lum, reference_lum, .. } => {
                    cm.pending_info.max_lum = Some(max_lum);
                    cm.pending_info.reference_lum = Some(reference_lum);
                }
                img_info::Event::TargetLuminance { max_lum, .. } => cm.pending_info.target_max_lum = Some(max_lum),
                img_info::Event::Done => {
                    // wp_image_description_info_v1.done is a protocol destructor (no client destroy request).
                    let hdr = cm.pending_info.is_hdr();
                    let params_changed = cm.pending_info.hdr_params() != cm.info.hdr_params();
                    if hdr != cm.hdr_supported || params_changed {
                        cm.hdr_supported = hdr;
                        changed = true;
                    }
                    cm.info = cm.pending_info;
                    if let Some((g, desc)) = cm.pending_desc.take()
                        && g == query_gen
                    {
                        desc.destroy();
                    }
                }
                _ => {}
            }
        }
        if changed {
            s.mark_hdr_changed(id);
        }
    }
}

wayland_client::delegate_noop!(State: ignore wl_region::WlRegion);
wayland_client::delegate_noop!(State: ignore shell::ZwlrLayerShellV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_level_roundtrip_and_parse() {
        assert_eq!(LayerLevel::parse("background"), Some(LayerLevel::Background));
        assert_eq!(LayerLevel::parse("BOTTOM"), Some(LayerLevel::Bottom));
        assert_eq!(LayerLevel::parse("overlay"), None);
        assert_eq!(LayerLevel::Background.as_str(), "background");
        assert_eq!(LayerLevel::Bottom.as_str(), "bottom");
        assert_eq!(LayerLevel::parse("above"), Some(LayerLevel::Above));
        assert_eq!(LayerLevel::Above.as_str(), "above");
    }

    #[test]
    fn above_uses_the_bottom_layer_and_keeps_the_mouse() {
        assert_eq!(LayerLevel::Above.to_shell(), shell::Layer::Bottom);
        assert!(LayerLevel::Background.takes_mouse() && LayerLevel::Above.takes_mouse());
        assert!(!LayerLevel::Bottom.takes_mouse());
    }

    #[test]
    fn only_the_focused_window_counts() {
        let st = |v: &[u32]| v.iter().flat_map(|x| x.to_ne_bytes()).collect::<Vec<u8>>();
        assert_eq!(window_state(&st(&[2, 3])).focused_flags(), [true, false, true]);
        assert_eq!(window_state(&st(&[3])).focused_flags(), [false; 3]);
        assert_eq!(window_state(&st(&[0, 2])).focused_flags(), [true, true, false]);
        assert_eq!(window_state(&[]).focused_flags(), [false; 3]);
    }

    #[test]
    fn a_window_counts_on_the_outputs_its_rectangle_overlaps() {
        let s = ScreenInfo { id: 1, name: "DP-1".into(), make: String::new(), model: String::new(), pos: [1920, 0], size: [2560, 1440] };
        assert!(overlaps([1900, 10, 100, 100], &s));
        assert!(overlaps([2000, 1000, 50, 50], &s));
        assert!(!overlaps([0, 0, 1920, 1080], &s));
        assert!(!overlaps([1920, 0, 0, 0], &s));
        assert_eq!(fold([[true, false, false], [false, false, true]].into_iter()), [true, false, true]);
    }

    #[test]
    fn only_the_active_plasma_window_counts() {
        assert_eq!(plasma_state(0x1 | 0x8).focused_flags(), [true, false, true]);
        assert_eq!(plasma_state(0x8 | 0x4).focused_flags(), [false; 3]);
        assert_eq!(plasma_state(0x1 | 0x4 | 0x100).focused_flags(), [true, true, false]);
        assert_eq!(plasma_state(0).focused_flags(), [false; 3]);
    }

    #[test]
    fn unfocused_maximized_and_fullscreen_flags_are_preserved() {
        let st = |v: &[u32]| v.iter().flat_map(|x| x.to_ne_bytes()).collect::<Vec<u8>>();
        let wlr_max = window_state(&st(&[0]));
        assert_eq!(wlr_max, WinState { focused: false, maximized: true, fullscreen: false });
        assert_eq!(wlr_max.focused_flags(), [false; 3]);
        assert_eq!(window_state(&st(&[3])), WinState { focused: false, maximized: false, fullscreen: true });
        assert_eq!(window_state(&st(&[0, 3])), WinState { focused: false, maximized: true, fullscreen: true });
        assert_eq!(window_state(&st(&[0, 2, 3])), WinState { focused: true, maximized: true, fullscreen: true });

        let plasma_max = plasma_state(0x4);
        assert_eq!(plasma_max, WinState { focused: false, maximized: true, fullscreen: false });
        assert_eq!(plasma_max.focused_flags(), [false; 3]);
        assert_eq!(plasma_state(0x8), WinState { focused: false, maximized: false, fullscreen: true });
        assert_eq!(plasma_state(0x4 | 0x8), WinState { focused: false, maximized: true, fullscreen: true });
        assert_eq!(plasma_state(0x1 | 0x4 | 0x8), WinState { focused: true, maximized: true, fullscreen: true });
    }

    #[test]
    fn dpms_mode_treats_only_on_as_awake() {
        assert!(!dpms_mode_asleep(0));
        assert!(dpms_mode_asleep(1));
        assert!(dpms_mode_asleep(2));
        assert!(dpms_mode_asleep(3));
    }

    #[test]
    fn dpms_done_requires_support_and_asleep_mode() {
        assert!(!apply_dpms_done(false, false));
        assert!(!apply_dpms_done(false, true));
        assert!(!apply_dpms_done(true, false));
        assert!(apply_dpms_done(true, true));
    }

    #[test]
    fn window_size_clamps_to_safe_bounds() {
        assert_eq!(clamp_window_size(1280, 720), (1280, 720));
        assert_eq!(clamp_window_size(1, 10), (MIN_WINDOW_SIZE, MIN_WINDOW_SIZE));
        assert_eq!(clamp_window_size(20_000, 9999), (MAX_WINDOW_SIZE, MAX_WINDOW_SIZE));
        assert_eq!(clamp_window_size(MIN_WINDOW_SIZE, MAX_WINDOW_SIZE), (MIN_WINDOW_SIZE, MAX_WINDOW_SIZE));
    }

    #[test]
    fn configure_size_preserves_zero_or_negative_and_clamps() {
        assert_eq!(resolve_configure_size((1280, 720), 0, 0), (1280, 720));
        assert_eq!(resolve_configure_size((1280, 720), 800, 0), (800, 720));
        assert_eq!(resolve_configure_size((1280, 720), 0, 600), (1280, 600));
        assert_eq!(resolve_configure_size((1280, 720), -50, 900), (1280, 900));
        assert_eq!(resolve_configure_size((1280, 720), 10, 20_000), (MIN_WINDOW_SIZE, MAX_WINDOW_SIZE));
    }

    #[test]
    fn color_caps_require_done_and_hdr10_pq_support() {
        let mut caps = ColorCaps::default();
        assert!(!caps.supports_hdr());

        caps.record_feature(cm_mgr::Feature::Parametric);
        caps.record_tf(cm_mgr::TransferFunction::St2084Pq);
        caps.record_primaries(cm_mgr::Primaries::Bt2020);
        // Not ready until compositor sends `done`.
        assert!(!caps.supports_hdr());

        caps.done = true;
        assert!(caps.supports_hdr());

        // WindowsScrgb / ExtLinear / Srgb alone do not satisfy HDR10 PQ requirements.
        let mut scrgb_only = ColorCaps::default();
        scrgb_only.record_feature(cm_mgr::Feature::WindowsScrgb);
        scrgb_only.record_feature(cm_mgr::Feature::Parametric);
        scrgb_only.record_tf(cm_mgr::TransferFunction::ExtLinear);
        scrgb_only.record_primaries(cm_mgr::Primaries::Srgb);
        scrgb_only.done = true;
        assert!(!scrgb_only.supports_hdr());

        let missing_parametric = ColorCaps { parametric: false, primaries_bt2020: true, tf_st2084_pq: true, done: true };
        assert!(!missing_parametric.supports_hdr());

        let missing_tf = ColorCaps { parametric: true, primaries_bt2020: true, tf_st2084_pq: false, done: true };
        assert!(!missing_tf.supports_hdr());

        let missing_primaries = ColorCaps { parametric: true, primaries_bt2020: false, tf_st2084_pq: true, done: true };
        assert!(!missing_primaries.supports_hdr());
    }

    #[test]
    fn output_color_info_requires_explicit_hdr_transfer_function() {
        assert!(!OutputColorInfo::default().is_hdr());

        // KWin full-bright SDR, dimmed SDR, and EDR-dimmed SDR laptop panels must never classify as HDR.
        let kwin_full_sdr = OutputColorInfo {
            tf_named: Some(cm_mgr::TransferFunction::Gamma22 as u32),
            max_lum: Some(200),
            reference_lum: Some(200),
            target_max_lum: None,
        };
        assert!(!kwin_full_sdr.is_hdr());

        let kwin_dimmed_sdr = OutputColorInfo {
            tf_named: Some(cm_mgr::TransferFunction::Gamma22 as u32),
            max_lum: Some(200),
            reference_lum: Some(100),
            target_max_lum: None,
        };
        assert!(!kwin_dimmed_sdr.is_hdr());

        let kwin_edr_dimmed_sdr_laptop = OutputColorInfo {
            tf_named: Some(cm_mgr::TransferFunction::Gamma22 as u32),
            max_lum: Some(200),
            reference_lum: Some(150),
            target_max_lum: Some(600),
        };
        assert!(!kwin_edr_dimmed_sdr_laptop.is_hdr());

        let kwin_dimmed_srgb = OutputColorInfo {
            tf_named: Some(cm_mgr::TransferFunction::Srgb as u32),
            max_lum: Some(250),
            reference_lum: Some(100),
            target_max_lum: None,
        };
        assert!(!kwin_dimmed_srgb.is_hdr());

        // Real HDR transfer functions (PQ and HLG).
        for tf in [cm_mgr::TransferFunction::St2084Pq, cm_mgr::TransferFunction::Hlg] {
            let info = OutputColorInfo { tf_named: Some(tf as u32), ..Default::default() };
            assert!(info.is_hdr(), "expected HDR for {tf:?}");
        }

        // Non-PQ/HLG transfer functions or luminance-only descriptions do not classify as HDR.
        let ext_linear_hdr = OutputColorInfo {
            tf_named: Some(cm_mgr::TransferFunction::ExtLinear as u32),
            max_lum: Some(400),
            reference_lum: Some(203),
            target_max_lum: None,
        };
        assert!(!ext_linear_hdr.is_hdr());

        let target_lum_only = OutputColorInfo { target_max_lum: Some(600), reference_lum: Some(203), ..Default::default() };
        assert!(!target_lum_only.is_hdr());
    }

    #[test]
    fn reset_frame_done_restores_readiness_for_layer_and_window_surfaces() {
        let mut win = WindowState::new(DEFAULT_WINDOW_SIZE);
        win.frame_done = false;
        let mut layer_done = false;

        // Layer reset restores only layer output readiness.
        reset_frame_done_state(false, Some(&mut win), Some(&mut layer_done));
        assert!(layer_done);
        assert!(!win.frame_done);

        // Window reset restores only window readiness.
        layer_done = false;
        reset_frame_done_state(true, Some(&mut win), Some(&mut layer_done));
        assert!(win.frame_done);
        assert!(!layer_done);
    }

    #[test]
    fn mark_hdr_changed_outputs_tracks_only_affected_outputs_and_entered_window() {
        let mut changed = HashSet::new();
        mark_hdr_changed_outputs(&mut changed, 2, None);
        assert_eq!(changed, HashSet::from([2]));

        // When a window is on output 1 only, changing output 2 does not mark the window.
        changed.clear();
        mark_hdr_changed_outputs(&mut changed, 2, Some(&[1]));
        assert_eq!(changed, HashSet::from([2]));

        // Changing output 1 marks both output 1 and WINDOW_ID.
        changed.clear();
        mark_hdr_changed_outputs(&mut changed, 1, Some(&[1, 3]));
        assert_eq!(changed, HashSet::from([1, WINDOW_ID]));
    }

    #[test]
    fn output_color_info_hdr_params_uses_constant_pq_white_and_headroom_boost() {
        let [sdr, boost] = OutputColorInfo::default().hdr_params();
        assert!((sdr - 2.5375).abs() < 1e-5);
        assert!((boost - 9.9625).abs() < 1e-4);
        assert_eq!([sdr, boost], DEFAULT_HDR_PARAMS);

        // Raised Plasma SDR brightness slider (300 nits on a 1000-nit display):
        // sdr_white_scale stays constant 203/80 = 2.5375, headroom = 1000/300 -> boost = 5.920833 (peak 676.67 nits).
        let plasma_300 = OutputColorInfo { max_lum: Some(1000), reference_lum: Some(300), ..Default::default() };
        let [sdr, boost] = plasma_300.hdr_params();
        assert!((sdr - 2.5375).abs() < 1e-5);
        assert!((boost - 5.920833).abs() < 1e-4);
        assert!(((sdr + boost) * SCRGB_WHITE_NITS - 676.6667).abs() < 1e-2);

        // Target display max luminance wins over PQ container nominal max_lum.
        let pq_display = OutputColorInfo { max_lum: Some(10_000), target_max_lum: Some(800), reference_lum: Some(200), ..Default::default() };
        let [sdr, boost] = pq_display.hdr_params();
        assert!((sdr - 2.5375).abs() < 1e-5);
        assert!((boost - 2.5375 * 3.0).abs() < 1e-4);

        // Zero values fall back to defaults; low max_lum clamps headroom to 1.0 (no boost); huge headroom caps at 10000 nits.
        let zeros = OutputColorInfo { max_lum: Some(0), reference_lum: Some(0), target_max_lum: Some(0), tf_named: None };
        assert_eq!(zeros.hdr_params(), DEFAULT_HDR_PARAMS);
        let low = OutputColorInfo { max_lum: Some(40), reference_lum: Some(300), ..Default::default() };
        assert_eq!(low.hdr_params(), [203.0 / 80.0, 0.0]);
        let extreme = OutputColorInfo { max_lum: Some(100_000), reference_lum: Some(80), ..Default::default() };
        let [sdr, boost] = extreme.hdr_params();
        assert!(((sdr + boost) * SCRGB_WHITE_NITS - PQ_MAX_NITS).abs() < 1e-2);
    }

    #[test]
    fn window_output_tracking_requires_all_entered_outputs_hdr() {
        let is_hdr = |id: u32| matches!(id, 1 | 3);
        let mut entered = Vec::new();
        // Before Enter, window stays SDR.
        assert!(!window_outputs_support_hdr(&entered, is_hdr));

        // Entering an HDR output enables HDR; duplicate Enter is a no-op.
        assert!(window_enter_output(&mut entered, 1));
        assert!(!window_enter_output(&mut entered, 1));
        assert!(window_outputs_support_hdr(&entered, is_hdr));

        // Straddling an SDR output downgrades to SDR.
        assert!(window_enter_output(&mut entered, 2));
        assert!(!window_outputs_support_hdr(&entered, is_hdr));

        // Leaving the SDR output restores HDR.
        assert!(window_leave_output(&mut entered, 2));
        assert!(!window_leave_output(&mut entered, 2));
        assert!(window_outputs_support_hdr(&entered, is_hdr));

        // Straddling two HDR outputs keeps HDR.
        assert!(window_enter_output(&mut entered, 3));
        assert!(window_outputs_support_hdr(&entered, is_hdr));

        // Leaving all outputs falls back to SDR.
        assert!(window_leave_output(&mut entered, 1));
        assert!(window_leave_output(&mut entered, 3));
        assert!(!window_outputs_support_hdr(&entered, is_hdr));
    }
}
