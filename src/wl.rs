//! Wayland side: one wlr-layer-shell surface on the background layer of one output.

use std::error::Error;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_callback, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols_plasma::plasma_window_management::client::{org_kde_plasma_window as pwin, org_kde_plasma_window_management as pwins};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{zwlr_foreign_toplevel_handle_v1 as top, zwlr_foreign_toplevel_manager_v1 as tops};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1 as shell, zwlr_layer_surface_v1 as lsurf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerLevel {
    Background,
    Bottom,
}

impl LayerLevel {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "background" => Some(Self::Background),
            "bottom" => Some(Self::Bottom),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::Bottom => "bottom",
        }
    }

    fn to_shell(self) -> shell::Layer {
        match self {
            Self::Background => shell::Layer::Background,
            Self::Bottom => shell::Layer::Bottom,
        }
    }
}

pub struct State {
    outputs: Vec<(wl_output::WlOutput, String)>,
    pub configured: Option<(u32, u32)>,
    pub closed: bool,
    pub frame_done: bool,
    toplevels: Vec<(top::ZwlrForeignToplevelHandleV1, [bool; 3])>,
    plasma: Vec<(pwin::OrgKdePlasmaWindow, [bool; 3])>,
    wl_pointer: Option<wl_pointer::WlPointer>,
    pub pointer: Option<[f32; 2]>,
    pub pointer_down: bool,
    pub pointer_moved: bool,
}

impl State {
    pub fn window(&self) -> [bool; 3] {
        self.toplevels.iter().map(|t| t.1).chain(self.plasma.iter().map(|t| t.1)).fold([false; 3], |a, t| [a[0] | t[0], a[1] | t[1], a[2] | t[2]])
    }
}

fn window_state(states: &[u8]) -> [bool; 3] {
    let has = |v: top::State| states.as_chunks::<4>().0.iter().any(|b| u32::from_ne_bytes(*b) == v as u32);
    let focused = has(top::State::Activated);
    [focused, focused && has(top::State::Maximized), focused && has(top::State::Fullscreen)]
}

fn plasma_state(flags: u32) -> [bool; 3] {
    let focused = flags & 0x1 != 0;
    [focused, focused && flags & 0x4 != 0, focused && flags & 0x8 != 0]
}

pub struct Layer {
    pub conn: Connection,
    pub queue: EventQueue<State>,
    pub state: State,
    pub surface: wl_surface::WlSurface,
    _layer: lsurf::ZwlrLayerSurfaceV1,
    compositor: wl_compositor::WlCompositor,
    level: LayerLevel,
}

impl Layer {
    /// `output`: wl_output name (e.g. "eDP-1"); None lets the compositor choose.
    pub fn new(output: Option<&str>, level: LayerLevel) -> Result<Self, Box<dyn Error>> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 4..=6, ())?;
        let shell: shell::ZwlrLayerShellV1 = globals.bind(&qh, 1..=4, ())?;
        let tops: Option<tops::ZwlrForeignToplevelManagerV1> = globals.bind(&qh, 1..=3, ()).ok();
        let _pwins: Option<pwins::OrgKdePlasmaWindowManagement> = if tops.is_none() { globals.bind(&qh, 1..=16, ()).ok() } else { None };
        let _seat: Option<wl_seat::WlSeat> = globals.bind(&qh, 1..=5, ()).ok();
        let mut state = State { outputs: vec![], configured: None, closed: false, frame_done: true, toplevels: vec![], plasma: vec![], wl_pointer: None, pointer: None, pointer_down: false, pointer_moved: false };
        for g in globals.contents().clone_list() {
            if g.interface == "wl_output" && g.version >= 4 {
                let o: wl_output::WlOutput = globals.registry().bind(g.name, 4, &qh, ());
                state.outputs.push((o, String::new()));
            }
        }
        queue.roundtrip(&mut state)?;
        let wl_out = match output {
            None => None,
            Some(name) => Some(
                state
                    .outputs
                    .iter()
                    .find(|(_, n)| n == name)
                    .map(|(o, _)| o.clone())
                    .ok_or_else(|| {
                        let names: Vec<_> = state.outputs.iter().map(|(_, n)| n.as_str()).collect();
                        format!("output {name} not found (have {names:?})")
                    })?,
            ),
        };
        let surface = compositor.create_surface(&qh, ());
        let region = compositor.create_region(&qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        let layer = shell.get_layer_surface(&surface, wl_out.as_ref(), level.to_shell(), "rust-lwpe".into(), &qh, ());
        layer.set_anchor(lsurf::Anchor::all());
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(lsurf::KeyboardInteractivity::None);
        surface.commit();
        while state.configured.is_none() && !state.closed {
            queue.blocking_dispatch(&mut state)?;
        }
        if state.closed {
            return Err("layer surface closed by compositor".into());
        }
        Ok(Layer { conn, queue, state, surface, _layer: layer, compositor, level })
    }

    pub fn set_mouse(&mut self, on: bool) {
        if on && self.level == LayerLevel::Background {
            self.surface.set_input_region(None);
        } else {
            let region = self.compositor.create_region(&self.queue.handle(), ());
            self.surface.set_input_region(Some(&region));
            region.destroy();
        }
        self.surface.commit();
    }

    pub fn display_ptr(&self) -> *mut std::ffi::c_void {
        self.conn.backend().display_ptr() as _
    }

    pub fn surface_ptr(&self) -> *mut std::ffi::c_void {
        self.surface.id().as_ptr() as _
    }

    /// Ask for a frame callback; the compositor stops sending them while the output is hidden.
    pub fn request_frame(&mut self) {
        self.state.frame_done = false;
        self.surface.frame(&self.queue.handle(), ());
    }

    pub fn hide(&mut self) {
        self.surface.attach(None, 0, 0);
        self.surface.commit();
        self.state.frame_done = true;
        let _ = self.conn.flush();
    }

    pub fn show(&mut self) -> Result<(), Box<dyn Error>> {
        self.state.configured = None;
        self.surface.commit();
        while self.state.configured.is_none() && !self.state.closed {
            self.queue.blocking_dispatch(&mut self.state)?;
        }
        self.state.frame_done = true;
        Ok(())
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(s: &mut Self, o: &wl_output::WlOutput, e: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_output::Event::Name { name } = e
            && let Some(entry) = s.outputs.iter_mut().find(|(x, _)| x == o) {
                entry.1 = name;
            }
    }
}

impl Dispatch<lsurf::ZwlrLayerSurfaceV1, ()> for State {
    fn event(s: &mut Self, l: &lsurf::ZwlrLayerSurfaceV1, e: lsurf::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            lsurf::Event::Configure { serial, width, height } => {
                l.ack_configure(serial);
                s.configured = Some((width, height));
            }
            lsurf::Event::Closed => s.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(s: &mut Self, _: &wl_callback::WlCallback, e: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_callback::Event::Done { .. } = e {
            s.frame_done = true;
        }
    }
}

wayland_client::delegate_noop!(State: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(State: ignore wl_surface::WlSurface);

impl Dispatch<tops::ZwlrForeignToplevelManagerV1, ()> for State {
    fn event(s: &mut Self, _: &tops::ZwlrForeignToplevelManagerV1, e: tops::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let tops::Event::Toplevel { toplevel } = e {
            s.toplevels.push((toplevel, [false; 3]));
        }
    }

    wayland_client::event_created_child!(State, tops::ZwlrForeignToplevelManagerV1, [tops::EVT_TOPLEVEL_OPCODE => (top::ZwlrForeignToplevelHandleV1, ())]);
}

impl Dispatch<top::ZwlrForeignToplevelHandleV1, ()> for State {
    fn event(s: &mut Self, h: &top::ZwlrForeignToplevelHandleV1, e: top::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let top::Event::Closed = e {
            h.destroy();
            s.toplevels.retain(|t| &t.0 != h);
            return;
        }
        if let top::Event::State { state } = e
            && let Some(t) = s.toplevels.iter_mut().find(|t| &t.0 == h)
        {
            t.1 = window_state(&state);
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
        s.plasma.push((w, [false; 3]));
    }
}

impl Dispatch<pwin::OrgKdePlasmaWindow, ()> for State {
    fn event(s: &mut Self, w: &pwin::OrgKdePlasmaWindow, e: pwin::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            pwin::Event::Unmapped => {
                if w.version() >= 4 {
                    w.destroy();
                }
                s.plasma.retain(|t| &t.0 != w);
            }
            pwin::Event::StateChanged { flags } => {
                if let Some(t) = s.plasma.iter_mut().find(|t| &t.0 == w) {
                    t.1 = plasma_state(flags);
                }
            }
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
            wl_pointer::Event::Enter { surface_x, surface_y, .. } | wl_pointer::Event::Motion { surface_x, surface_y, .. } => s.pointer = Some([surface_x as f32, surface_y as f32]),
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
    }

    #[test]
    fn only_the_focused_window_counts() {
        let st = |v: &[u32]| v.iter().flat_map(|x| x.to_ne_bytes()).collect::<Vec<u8>>();
        assert_eq!(window_state(&st(&[2, 3])), [true, false, true]);
        assert_eq!(window_state(&st(&[3])), [false; 3]);
        assert_eq!(window_state(&st(&[0, 2])), [true, true, false]);
        assert_eq!(window_state(&[]), [false; 3]);
    }

    #[test]
    fn only_the_active_plasma_window_counts() {
        assert_eq!(plasma_state(0x1 | 0x8), [true, false, true]);
        assert_eq!(plasma_state(0x8 | 0x4), [false; 3]);
        assert_eq!(plasma_state(0x1 | 0x4 | 0x100), [true, true, false]);
        assert_eq!(plasma_state(0), [false; 3]);
    }
}
