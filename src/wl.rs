//! Wayland side: one connection, every output with its place in the layout, and a wlr-layer-shell surface per screen.

use crate::screens::ScreenInfo;
use std::collections::HashMap;
use std::error::Error;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_callback, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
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
}

impl WindowState {
    fn new(size: (u32, u32)) -> Self {
        Self {
            requested: clamp_window_size(size.0, size.1),
            pending_size: None,
            configured: None,
            frame_done: true,
            closed: false,
        }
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
    ignore_outputs: bool,
    xdg: Option<xmgr::ZxdgOutputManagerV1>,
    dpms: Option<kdpms_mgr::OrgKdeKwinDpmsManager>,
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
        if self.state.window.is_none()
            && let Some(wm) = self.wm_base.take()
        {
            wm.destroy();
            let _ = self.conn.flush();
        }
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
        let tops: Option<tops::ZwlrForeignToplevelManagerV1> = globals.bind(&qh, 1..=3, ()).ok();
        let _pwins: Option<pwins::OrgKdePlasmaWindowManagement> = if tops.is_none() { globals.bind(&qh, 1..=16, ()).ok() } else { None };
        let _seat: Option<wl_seat::WlSeat> = globals.bind(&qh, 1..=5, ()).ok();
        let mut state = State { outputs: HashMap::new(), ignore_outputs: false, xdg, dpms, window: None, changed: true, toplevels: vec![], plasma: vec![], wl_pointer: None, pointer: None, pointer_on: None, pointer_down: false, pointer_moved: false };
        for g in globals.contents().clone_list() {
            if g.interface == "wl_output" && g.version >= 4 {
                add_output(&mut state, globals.registry(), g.name, &qh);
            }
        }
        queue.roundtrip(&mut state)?;
        queue.roundtrip(&mut state)?;
        Ok(Wl { conn, queue, state, compositor, shell: Some(shell), wm_base: None, level })
    }

    pub fn connect_window() -> Result<Self, Box<dyn Error>> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 4..=6, ())?;
        let wm_base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=6, ())?;
        let _seat: Option<wl_seat::WlSeat> = globals.bind(&qh, 1..=5, ()).ok();
        let mut state = State { outputs: HashMap::new(), ignore_outputs: true, xdg: None, dpms: None, window: None, changed: false, toplevels: vec![], plasma: vec![], wl_pointer: None, pointer: None, pointer_on: None, pointer_down: false, pointer_moved: false };
        queue.roundtrip(&mut state)?;
        Ok(Wl { conn, queue, state, compositor, shell: None, wm_base: Some(wm_base), level: LayerLevel::Background })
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
            SurfaceRole::Layer(layer) => layer.destroy(),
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
    let info = ScreenInfo { id: name, name: String::new(), make: String::new(), model: String::new(), pos: [0, 0], size: [0, 0] };
    s.outputs.insert(name, Output { wl, info, got: [false; 3], mode: [0, 0], ready: false, configured: None, frame_done: true, closed: false, hidden: false, asleep: false, dpms });
}

fn close_output(o: &mut Output, changed: &mut bool) {
    if let Some(d) = o.dpms.take() {
        d.proxy.release();
    }
    o.asleep = false;
    o.closed = true;
    *changed = true;
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(s: &mut Self, reg: &wl_registry::WlRegistry, e: wl_registry::Event, _: &GlobalListContents, _: &Connection, qh: &QueueHandle<Self>) {
        match e {
            wl_registry::Event::Global { name, interface, version } if !s.ignore_outputs && interface == "wl_output" && version >= 4 => add_output(s, reg, name, qh),
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(o) = s.outputs.get_mut(&name) {
                    close_output(o, &mut s.changed);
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
            lsurf::Event::Closed => close_output(o, &mut s.changed),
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
    fn event(_: &mut Self, _: &wl_surface::WlSurface, _: wl_surface::Event, _: &WindowId, _: &Connection, _: &QueueHandle<Self>) {}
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
}
