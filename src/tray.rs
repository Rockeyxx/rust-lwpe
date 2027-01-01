//! The tray icon and its menu: a StatusNotifierItem with a `com.canonical.dbusmenu` menu, on its own
//! thread. Menu entries use the daemon's control socket, as the CLI does.

use crate::ctl;
use crate::dbus::{BUS, BUS_PATH, Connection, Kind, Message, Value};
use crate::vk::R;
use serde_json::Value as Json;
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const ITEM: &str = "org.kde.StatusNotifierItem";
const ITEM_PATH: &str = "/StatusNotifierItem";
const MENU: &str = "com.canonical.dbusmenu";
const MENU_PATH: &str = "/MenuBar";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";
const PEER: &str = "org.freedesktop.DBus.Peer";

/// How often the thread looks at its flags while the bus is quiet.
const POLL: Duration = Duration::from_millis(250);
const BUS_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the daemon may take to answer. Its loop sleeps up to 250 ms, and loading a wallpaper
/// takes longer than is worth waiting for.
const DAEMON_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_REPLY_BYTES: u64 = 256 * 1024;
const STACK_BYTES: usize = 512 * 1024;
/// `systemd-run` that ends with an error this soon never started the app.
const SCOPE_GRACE: Duration = Duration::from_secs(2);
const MAX_LABEL_CHARS: usize = 80;
const ICON_SIZE: i32 = 32;

// Menu ids. Entries that do something count up from FIRST_ACTION.
const ROOT: i32 = 0;
const RECENT: i32 = 1;
const PLAYLISTS: i32 = 2;
const PROFILES: i32 = 3;
const FIRST_SEPARATOR: i32 = 10;
const FIRST_ACTION: i32 = 100;

const ITEM_XML: &str = r#"<node><interface name="org.kde.StatusNotifierItem">
<property name="Category" type="s" access="read"/>
<property name="Id" type="s" access="read"/>
<property name="Title" type="s" access="read"/>
<property name="Status" type="s" access="read"/>
<property name="IconName" type="s" access="read"/>
<property name="IconPixmap" type="a(iiay)" access="read"/>
<property name="ToolTip" type="(sa(iiay)ss)" access="read"/>
<property name="ItemIsMenu" type="b" access="read"/>
<property name="Menu" type="o" access="read"/>
<method name="Activate"><arg name="x" type="i" direction="in"/><arg name="y" type="i" direction="in"/></method>
<method name="SecondaryActivate"><arg name="x" type="i" direction="in"/><arg name="y" type="i" direction="in"/></method>
<method name="ContextMenu"><arg name="x" type="i" direction="in"/><arg name="y" type="i" direction="in"/></method>
<method name="Scroll"><arg name="delta" type="i" direction="in"/><arg name="orientation" type="s" direction="in"/></method>
<signal name="NewToolTip"/>
</interface>"#;

const MENU_XML: &str = r#"<node><interface name="com.canonical.dbusmenu">
<property name="Version" type="u" access="read"/>
<property name="TextDirection" type="s" access="read"/>
<property name="Status" type="s" access="read"/>
<property name="IconThemePath" type="as" access="read"/>
<method name="GetLayout"><arg name="parentId" type="i" direction="in"/><arg name="recursionDepth" type="i" direction="in"/><arg name="propertyNames" type="as" direction="in"/><arg name="revision" type="u" direction="out"/><arg name="layout" type="(ia{sv}av)" direction="out"/></method>
<method name="GetGroupProperties"><arg name="ids" type="ai" direction="in"/><arg name="propertyNames" type="as" direction="in"/><arg name="properties" type="a(ia{sv})" direction="out"/></method>
<method name="GetProperty"><arg name="id" type="i" direction="in"/><arg name="name" type="s" direction="in"/><arg name="value" type="v" direction="out"/></method>
<method name="Event"><arg name="id" type="i" direction="in"/><arg name="eventId" type="s" direction="in"/><arg name="data" type="v" direction="in"/><arg name="timestamp" type="u" direction="in"/></method>
<method name="EventGroup"><arg name="events" type="a(isvu)" direction="in"/><arg name="idErrors" type="ai" direction="out"/></method>
<method name="AboutToShow"><arg name="id" type="i" direction="in"/><arg name="needUpdate" type="b" direction="out"/></method>
<method name="AboutToShowGroup"><arg name="ids" type="ai" direction="in"/><arg name="updatesNeeded" type="ai" direction="out"/><arg name="idErrors" type="ai" direction="out"/></method>
<signal name="LayoutUpdated"><arg name="revision" type="u"/><arg name="parent" type="i"/></signal>
</interface>"#;

const COMMON_XML: &str = r#"<interface name="org.freedesktop.DBus.Properties">
<method name="Get"><arg name="interface" type="s" direction="in"/><arg name="name" type="s" direction="in"/><arg name="value" type="v" direction="out"/></method>
<method name="GetAll"><arg name="interface" type="s" direction="in"/><arg name="properties" type="a{sv}" direction="out"/></method>
</interface>
<interface name="org.freedesktop.DBus.Introspectable"><method name="Introspect"><arg name="xml" type="s" direction="out"/></method></interface>
</node>"#;

const ROOT_XML: &str = r#"<node><node name="StatusNotifierItem"/><node name="MenuBar"/></node>"#;

/// What choosing a menu entry does.
#[derive(Clone, Debug, PartialEq)]
enum Action {
    OpenApp,
    OpenSettings,
    /// A line for the daemon's control socket.
    Daemon(String),
    ClearRecent,
}

/// What the menu and tooltip show.
#[derive(Clone, Debug, Default, PartialEq)]
struct State {
    paused: bool,
    muted: bool,
    /// Title of the wallpaper on the first screen.
    playing: Option<String>,
    /// Workshop id and title, newest first.
    recent: Vec<(String, String)>,
    playlists: Vec<String>,
    profiles: Vec<String>,
}

impl State {
    /// Read the saved lists and ask the daemon for the rest. What the daemon does not answer, and
    /// titles already known, come from `old`.
    fn read(socket: &Path, old: &State) -> Self {
        let workshop = ctl::workshop();
        let title = |id: &str| {
            if let Some((_, known)) = old.recent.iter().find(|r| r.0 == id) {
                return known.clone();
            }
            let dir = workshop.as_ref().filter(|_| crate::profile::valid_wallpaper_id(id)).map(|w| w.join(id));
            dir.map(|d| ctl::project_meta(&d).2).filter(|t| !t.trim().is_empty()).unwrap_or_else(|| id.to_string())
        };
        let (paused, muted, playing) = match ask(socket, "status", DAEMON_TIMEOUT) {
            Ok(s) => (s["paused"] == true, s["muted"] == true, s["playing"].as_str().map(title)),
            Err(_) => (old.paused, old.muted, old.playing.clone()),
        };
        let config = ctl::config_dir();
        Self {
            paused,
            muted,
            playing,
            recent: ctl::load_recent().into_iter().map(|id| (id.clone(), title(&id))).collect(),
            playlists: saved_names(&config.join("playlists"), crate::playlist::valid_name),
            profiles: saved_names(&config.join("profiles"), crate::profile::valid_name),
        }
    }
}

/// Sorted names of the `<name>.json` files in `dir` that the daemon would accept.
fn saved_names(dir: &Path, valid: fn(&str) -> bool) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_file())
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".json").map(str::to_string))
        // The daemon trims the line it reads, so it cannot find a name with spaces around it.
        .filter(|n| valid(n) && n == n.trim())
        .collect();
    names.sort();
    names
}

/// Send one line to the daemon and read its answer.
fn ask(socket: &Path, line: &str, timeout: Duration) -> R<Json> {
    if line.contains(['\n', '\r']) {
        return Err(format!("{line:?} is not one line").into());
    }
    let mut s = UnixStream::connect(socket)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    writeln!(s, "{line}")?;
    let mut reply = String::new();
    BufReader::new(s.take(MAX_REPLY_BYTES)).read_line(&mut reply)?;
    Ok(serde_json::from_str(&reply)?)
}

/// A wallpaper title or saved name as a menu label: one short line, with `_` doubled because a
/// single one marks the next letter as a shortcut.
fn label(text: &str) -> String {
    let mut chars = text.trim().chars().filter(|c| !c.is_control());
    let mut out: String = chars.by_ref().take(MAX_LABEL_CHARS).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out.replace('_', "__")
}

#[derive(Debug, PartialEq)]
struct Node {
    id: i32,
    props: Vec<(&'static str, Value)>,
    children: Vec<Node>,
}

impl Node {
    fn separator(n: i32) -> Self {
        Self { id: FIRST_SEPARATOR + n, props: vec![("type", Value::Str("separator".into()))], children: vec![] }
    }

    fn item(id: i32, label: String) -> Self {
        // `enabled` is always sent: libdbusmenu keeps an old value that a new layout leaves out.
        Self { id, props: vec![("label", Value::Str(label)), ("enabled", Value::Bool(true))], children: vec![] }
    }

    fn submenu(id: i32, label: &str, children: Vec<Node>) -> Self {
        let props = vec![("label", Value::Str(label.into())), ("enabled", Value::Bool(!children.is_empty())), ("children-display", Value::Str("submenu".into()))];
        Self { id, props, children }
    }

    fn find(&self, id: i32) -> Option<&Node> {
        if self.id == id { Some(self) } else { self.children.iter().find_map(|c| c.find(id)) }
    }

    /// This entry's properties, or only those in `names` when it has any.
    fn properties(&self, names: &[&str]) -> Value {
        Value::dict(self.props.iter().filter(|(k, _)| names.is_empty() || names.contains(k)).cloned())
    }

    /// The `(ia{sv}av)` of a layout, with `depth` levels of children; all of them when negative.
    fn layout(&self, depth: i32, names: &[&str]) -> Value {
        let children: &[Node] = if depth == 0 { &[] } else { self.children.as_slice() };
        let children = children.iter().map(|c| Value::variant(c.layout(depth.saturating_sub(1).max(-1), names))).collect();
        Value::Struct(vec![Value::I32(self.id), self.properties(names), Value::Array("v".into(), children)])
    }

    fn collect_ids(&self, out: &mut Vec<i32>) {
        out.push(self.id);
        self.children.iter().for_each(|c| c.collect_ids(out));
    }
}

struct Menu {
    state: State,
    root: Node,
    revision: u32,
    /// Entry `FIRST_ACTION + n` does `actions[n]`. Actions are only added, so a click on an entry of
    /// a layout that has since changed still does what that entry said.
    actions: Vec<Action>,
}

impl Menu {
    fn new(state: State) -> Self {
        let mut actions = Vec::new();
        Self { root: build(&state, &mut actions), state, revision: 1, actions }
    }

    /// Show `state`. Returns whether the menu changed.
    fn update(&mut self, state: State) -> bool {
        let root = build(&state, &mut self.actions);
        self.state = state;
        if root == self.root {
            return false;
        }
        self.root = root;
        self.revision = self.revision.wrapping_add(1);
        true
    }

    fn action(&self, id: i32) -> Option<&Action> {
        self.actions.get(usize::try_from(id.checked_sub(FIRST_ACTION)?).ok()?)
    }

    fn tooltip(&self) -> String {
        let playing = self.state.playing.as_deref().unwrap_or("No wallpaper");
        let text = if self.state.paused { format!("Paused: {playing}") } else { playing.to_string() };
        // Hosts read the text as markup.
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }

    fn item_properties(&self) -> Vec<(&'static str, Value)> {
        let s = |text: &str| Value::Str(text.into());
        let tooltip = vec![s(""), Value::Array("(iiay)".into(), vec![]), s("rust-lwpe"), Value::Str(self.tooltip())];
        let pixmap = Value::Struct(vec![Value::I32(ICON_SIZE), Value::I32(ICON_SIZE), Value::Bytes(icon())]);
        vec![
            ("Category", s("ApplicationStatus")),
            ("Id", s("rust-lwpe")),
            ("Title", s("rust-lwpe")),
            ("Status", s("Active")),
            ("IconName", s("")),
            ("IconPixmap", Value::Array("(iiay)".into(), vec![pixmap])),
            ("ToolTip", Value::Struct(tooltip)),
            ("ItemIsMenu", Value::Bool(false)),
            ("Menu", Value::Path(MENU_PATH.into())),
        ]
    }

    /// The properties of `interface` on the object at `path`.
    fn properties(&self, path: &str, interface: &str) -> Option<Vec<(&'static str, Value)>> {
        match (path, interface) {
            (ITEM_PATH, ITEM) => Some(self.item_properties()),
            (MENU_PATH, MENU) => Some(vec![
                ("Version", Value::U32(3)),
                ("TextDirection", Value::Str("ltr".into())),
                ("Status", Value::Str("normal".into())),
                ("IconThemePath", Value::strings([])),
            ]),
            _ => None,
        }
    }

    /// The values a method call returns and the actions it asks for, or None when it is not a call
    /// this item has. `AboutToShow` is not here: it needs the daemon.
    fn answer(&self, call: &Message) -> Option<(Vec<Value>, Vec<Action>)> {
        let path = call.path.as_deref()?;
        let member = call.member.as_deref()?;
        // A call may leave its interface out.
        let of = |interface: &str| call.interface.as_deref().is_none_or(|i| i == interface);
        let body = match (path, member, call.body.as_slice()) {
            (_, "Ping", []) if of(PEER) => vec![],
            (_, "Introspect", []) if of(INTROSPECTABLE) => vec![Value::Str(match path {
                ITEM_PATH => format!("{ITEM_XML}{COMMON_XML}"),
                MENU_PATH => format!("{MENU_XML}{COMMON_XML}"),
                "/" => ROOT_XML.into(),
                _ => return None,
            })],
            (_, "Get", [Value::Str(interface), Value::Str(name)]) if of(PROPERTIES) => {
                let (_, value) = self.properties(path, interface)?.into_iter().find(|(k, _)| k == name)?;
                vec![Value::variant(value)]
            }
            (_, "GetAll", [Value::Str(interface)]) if of(PROPERTIES) => vec![Value::dict(self.properties(path, interface)?)],
            (ITEM_PATH, "Activate", _) if of(ITEM) => return Some((vec![], vec![Action::OpenApp])),
            (ITEM_PATH, "SecondaryActivate", _) if of(ITEM) => return Some((vec![], vec![Action::Daemon("pause toggle".into())])),
            (ITEM_PATH, "ContextMenu" | "Scroll", _) if of(ITEM) => vec![],
            (MENU_PATH, "GetLayout", [Value::I32(parent), Value::I32(depth), names]) if of(MENU) => {
                vec![Value::U32(self.revision), self.root.find(*parent)?.layout(*depth, &texts(names))]
            }
            (MENU_PATH, "GetGroupProperties", [ids, names]) if of(MENU) => {
                let mut ids: Vec<i32> = ids.items().iter().filter_map(Value::as_i32).collect();
                if ids.is_empty() {
                    self.root.collect_ids(&mut ids);
                }
                let names = texts(names);
                let found = ids.iter().filter_map(|&id| self.root.find(id));
                vec![Value::Array("(ia{sv})".into(), found.map(|n| Value::Struct(vec![Value::I32(n.id), n.properties(&names)])).collect())]
            }
            (MENU_PATH, "GetProperty", [Value::I32(id), Value::Str(name)]) if of(MENU) => {
                let (_, value) = self.root.find(*id)?.props.iter().find(|(k, _)| k == name)?;
                vec![Value::variant(value.clone())]
            }
            (MENU_PATH, "Event", event) if of(MENU) => return Some((vec![], self.clicked(event).into_iter().collect())),
            (MENU_PATH, "EventGroup", [events]) if of(MENU) => {
                let actions = events.items().iter().filter_map(|e| self.clicked(e.items())).collect();
                let ids = events.items().iter().filter_map(|e| e.items().first()?.as_i32());
                let unknown = ids.filter(|&id| self.root.find(id).is_none() && self.action(id).is_none()).map(Value::I32).collect();
                return Some((vec![Value::Array("i".into(), unknown)], actions));
            }
            _ => return None,
        };
        Some((body, vec![]))
    }

    /// The action of an `(isvu)` menu event, when it is a click on an entry that has one.
    fn clicked(&self, event: &[Value]) -> Option<Action> {
        match event {
            [Value::I32(id), Value::Str(kind), ..] if kind == "clicked" => self.action(*id).cloned(),
            _ => None,
        }
    }
}

fn texts(list: &Value) -> Vec<&str> {
    list.items().iter().filter_map(Value::as_str).collect()
}

fn build(state: &State, actions: &mut Vec<Action>) -> Node {
    let mut item = |label: String, action: Action| {
        let n = actions.iter().position(|a| *a == action).unwrap_or_else(|| {
            actions.push(action);
            actions.len() - 1
        });
        Node::item(FIRST_ACTION + n as i32, label)
    };
    let daemon = Action::Daemon;
    let mut recent: Vec<Node> = state.recent.iter().map(|(id, title)| item(label(title), daemon(format!("play {id}")))).collect();
    if !recent.is_empty() {
        recent.push(Node::separator(0));
        recent.push(item("Clear list".into(), Action::ClearRecent));
    }
    // `-` stands for the default screen.
    let playlists = state.playlists.iter().map(|n| item(label(n), daemon(format!("playlist - {n}")))).collect();
    let profiles = state.profiles.iter().map(|n| item(label(n), daemon(format!("profile {n}")))).collect();
    let children = vec![
        item("Change Wallpaper".into(), Action::OpenApp),
        item("Settings".into(), Action::OpenSettings),
        Node::separator(1),
        item(if state.paused { "Unpause" } else { "Pause" }.into(), daemon("pause toggle".into())),
        item(if state.muted { "Unmute" } else { "Mute" }.into(), daemon("mute toggle".into())),
        item("Next Wallpaper".into(), daemon("next".into())),
        Node::separator(2),
        Node::submenu(RECENT, "Recent Wallpapers", recent),
        Node::submenu(PLAYLISTS, "Saved Playlists", playlists),
        Node::submenu(PROFILES, "Saved Profiles", profiles),
        Node::separator(3),
        item("Quit".into(), daemon("quit".into())),
    ];
    Node { id: ROOT, props: vec![("children-display", Value::Str("submenu".into()))], children }
}

/// Color of `contrib/rust-lwpe.svg` at a point of its 64x64 view box; None outside its rounded corners.
fn icon_color(x: f32, y: f32) -> Option<[u8; 3]> {
    const CORNER: f32 = 12.0;
    const MOUNTAINS: [(f32, f32); 7] = [(8.0, 46.0), (22.0, 30.0), (32.0, 40.0), (40.0, 32.0), (56.0, 46.0), (56.0, 52.0), (8.0, 52.0)];
    let beyond = |v: f32| (CORNER - v).max(v - (64.0 - CORNER)).max(0.0);
    if beyond(x).hypot(beyond(y)) > CORNER {
        return None;
    }
    if (x - 46.0).hypot(y - 18.0) <= 6.0 {
        return Some([0xf9, 0xd6, 0x5f]);
    }
    let mut inside = false;
    for (i, &(ax, ay)) in MOUNTAINS.iter().enumerate() {
        let (bx, by) = MOUNTAINS[(i + 1) % MOUNTAINS.len()];
        if (ay > y) != (by > y) && x < ax + (y - ay) / (by - ay) * (bx - ax) {
            inside = !inside;
        }
    }
    Some(if inside { [0x5f, 0xb3, 0xf9] } else { [0x1e, 0x2a, 0x3a] })
}

/// The icon as the `IconPixmap` format wants it: ARGB, 8 bits each, alpha first. Edges are smoothed
/// with 4x4 samples per pixel.
fn icon() -> Vec<u8> {
    const SAMPLES: i32 = 4;
    let at = |pixel: i32, sample: i32| (pixel as f32 + (sample as f32 + 0.5) / SAMPLES as f32) * 64.0 / ICON_SIZE as f32;
    let mut out = Vec::with_capacity((ICON_SIZE * ICON_SIZE * 4) as usize);
    for (y, x) in (0..ICON_SIZE).flat_map(|y| (0..ICON_SIZE).map(move |x| (y, x))) {
        let (mut sum, mut hits) = ([0u32; 3], 0u32);
        for (sy, sx) in (0..SAMPLES).flat_map(|sy| (0..SAMPLES).map(move |sx| (sy, sx))) {
            if let Some(color) = icon_color(at(x, sx), at(y, sy)) {
                hits += 1;
                sum.iter_mut().zip(color).for_each(|(s, c)| *s += u32::from(c));
            }
        }
        out.push((hits * 255 / (SAMPLES * SAMPLES) as u32) as u8);
        out.extend(sum.map(|s| (s / hits.max(1)) as u8));
    }
    out
}

/// Where the desktop app is: beside this program, else on `PATH`.
pub fn gui_path(exe: Option<&Path>) -> PathBuf {
    exe.map(|e| e.with_file_name("rust-lwpe-gui")).filter(|p| p.is_file()).unwrap_or_else(|| "rust-lwpe-gui".into())
}

/// Command line of the desktop app. An AppImage is started again from its own file, because this
/// one's mount goes away with the daemon.
fn gui_argv(settings: bool, appimage: Option<OsString>, exe: Option<&Path>) -> Vec<OsString> {
    let mut argv = vec![appimage.unwrap_or_else(|| gui_path(exe).into())];
    if settings {
        argv.push("--settings".into());
    }
    argv
}

/// Whether `/proc/self/cgroup` places this process in a systemd service, which kills everything it
/// started when the daemon ends.
fn in_service(cgroup: &str) -> bool {
    cgroup.lines().any(|l| l.ends_with(".service"))
}

fn parse_environ(raw: &[u8]) -> Vec<(OsString, OsString)> {
    raw.split(|&b| b == 0)
        .filter_map(|var| {
            let eq = var.iter().position(|&b| b == b'=').filter(|&at| at > 0)?;
            Some((OsString::from_vec(var[..eq].to_vec()), OsString::from_vec(var[eq + 1..].to_vec())))
        })
        .collect()
}

fn run_gui(argv: &[OsString]) -> std::io::Result<ExitStatus> {
    let mut cmd = Command::new(&argv[0]);
    // The environment the daemon was started with. It has since set variables that pick the GPU, and
    // a daemon the app starts after a change in Settings must not find them.
    if let Ok(raw) = std::fs::read("/proc/self/environ") {
        cmd.env_clear().envs(parse_environ(&raw));
    }
    cmd.args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0).status()
}

/// Start the desktop app on a thread that waits for it to end.
fn launch_gui(settings: bool) {
    let argv = gui_argv(settings, std::env::var_os("APPIMAGE").filter(|a| !a.is_empty()), std::env::current_exe().ok().as_deref());
    let spawned = std::thread::Builder::new().name("tray-gui".into()).stack_size(STACK_BYTES).spawn(move || {
        if in_service(&std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default()) {
            let mut scoped: Vec<OsString> = ["systemd-run", "--user", "--scope", "--quiet", "--collect", "--"].map(OsString::from).into();
            scoped.extend_from_slice(&argv);
            let started = Instant::now();
            if run_gui(&scoped).is_ok_and(|s| s.success()) || started.elapsed() > SCOPE_GRACE {
                return;
            }
        }
        if let Err(e) = run_gui(&argv) {
            eprintln!("rust-lwpe: tray: cannot start {}: {e}", OsStr::display(&argv[0]));
        }
    });
    if let Err(e) = spawned {
        eprintln!("rust-lwpe: tray: cannot start the desktop app: {e}");
    }
}

#[derive(Default)]
struct Flags {
    stop: AtomicBool,
    changed: AtomicBool,
}

/// The running tray thread, if any. Dropping it removes the icon and waits for the thread.
pub struct Tray(Option<(Arc<Flags>, JoinHandle<()>)>);

impl Tray {
    /// The daemon is ready, or what it shows, pauses or mutes changed: show that.
    pub fn changed(&self) {
        if let Some((flags, thread)) = &self.0 {
            flags.changed.store(true, Ordering::Release);
            thread.thread().unpark();
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if let Some((flags, thread)) = self.0.take() {
            flags.stop.store(true, Ordering::Release);
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// Start the tray thread, which waits for the first [`Tray::changed`] before it does anything.
/// Without a session bus there is no tray, and that is not an error.
pub fn start(enabled: bool, socket: PathBuf) -> Tray {
    if !enabled || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none_or(|a| a.is_empty()) {
        return Tray(None);
    }
    let flags = Arc::new(Flags::default());
    let shared = flags.clone();
    let thread = std::thread::Builder::new().name("tray".into()).stack_size(STACK_BYTES).spawn(move || {
        while !shared.changed.swap(false, Ordering::AcqRel) {
            if shared.stop.load(Ordering::Acquire) {
                return;
            }
            std::thread::park();
        }
        // An error means the bus is missing or gone, and the icon with it.
        let _ = Connection::session().and_then(|conn| Service::new(conn, socket).run(&shared));
    });
    Tray(thread.ok().map(|t| (flags, t)))
}

struct Service {
    conn: Connection,
    socket: PathBuf,
    menu: Menu,
}

impl Service {
    fn new(conn: Connection, socket: PathBuf) -> Self {
        let menu = Menu::new(State::read(&socket, &State::default()));
        Self { conn, socket, menu }
    }

    fn run(mut self, flags: &Flags) -> R<()> {
        const DO_NOT_QUEUE: u32 = 4;
        // Watch before registering, so a watcher that starts in between is not missed.
        let rule = format!("type='signal',sender='{BUS}',path='{BUS_PATH}',interface='{BUS}',member='NameOwnerChanged',arg0='{WATCHER}'");
        self.conn.call(&Message::call(BUS, BUS_PATH, BUS, "AddMatch", vec![Value::Str(rule)]), BUS_TIMEOUT)?;
        let name = format!("{ITEM}-{}-1", std::process::id());
        self.conn.call(&Message::call(BUS, BUS_PATH, BUS, "RequestName", vec![Value::Str(name.clone()), Value::U32(DO_NOT_QUEUE)]), BUS_TIMEOUT)?;
        self.register(&name)?;
        while !flags.stop.load(Ordering::Acquire) {
            if let Some(msg) = self.conn.recv(POLL)? {
                match msg.kind {
                    Kind::Call => self.serve(&msg)?,
                    Kind::Signal if watcher_appeared(&msg) => self.register(&name)?,
                    _ => {}
                }
            }
            if flags.changed.swap(false, Ordering::AcqRel) {
                self.refresh()?;
            }
        }
        Ok(())
    }

    /// Put the icon in the tray. Without a watcher the bus drops this, and the watcher's arrival
    /// brings us back here.
    fn register(&mut self, name: &str) -> R<()> {
        let call = Message::call(WATCHER, WATCHER_PATH, WATCHER, "RegisterStatusNotifierItem", vec![Value::Str(name.into())]);
        self.conn.send(&call.without_reply())?;
        Ok(())
    }

    fn serve(&mut self, call: &Message) -> R<()> {
        let about_to_show = call.path.as_deref() == Some(MENU_PATH) && call.interface.as_deref().is_none_or(|i| i == MENU);
        let answer = match (call.member.as_deref(), call.body.as_slice()) {
            (Some("AboutToShow"), [Value::I32(_)]) if about_to_show => Some((vec![Value::Bool(self.refresh()?)], vec![])),
            (Some("AboutToShowGroup"), [ids @ Value::Array(..)]) if about_to_show => {
                let updated = if self.refresh()? { ids.clone() } else { Value::Array("i".into(), vec![]) };
                Some((vec![updated, Value::Array("i".into(), vec![])], vec![]))
            }
            _ => self.menu.answer(call),
        };
        let (reply, actions) = match answer {
            Some((body, actions)) => (call.reply(body), actions),
            None => (call.reply_error("org.freedesktop.DBus.Error.UnknownMethod", "no such method, property or menu entry"), vec![]),
        };
        // Answer first: what follows may take a while.
        if call.wants_reply() {
            self.conn.send(&reply)?;
        }
        actions.iter().try_for_each(|a| self.act(a))
    }

    fn act(&mut self, action: &Action) -> R<()> {
        match action {
            Action::OpenApp => launch_gui(false),
            Action::OpenSettings => launch_gui(true),
            Action::Daemon(line) => {
                // No answer in time is normal, a wallpaper can take seconds to load.
                if let Ok(reply) = ask(&self.socket, line, DAEMON_TIMEOUT)
                    && let Some(e) = reply["error"].as_str()
                {
                    eprintln!("rust-lwpe: tray: {e}");
                }
            }
            Action::ClearRecent => {
                ctl::clear_recent();
                self.refresh()?;
            }
        }
        Ok(())
    }

    /// Read the state again and tell the tray what changed. Returns whether the menu did.
    fn refresh(&mut self) -> R<bool> {
        let state = State::read(&self.socket, &self.menu.state);
        self.show(state)
    }

    fn show(&mut self, state: State) -> R<bool> {
        let tooltip = self.menu.tooltip();
        let changed = self.menu.update(state);
        if changed {
            self.conn.send(&Message::signal(MENU_PATH, MENU, "LayoutUpdated", vec![Value::U32(self.menu.revision), Value::I32(ROOT)]))?;
        }
        if self.menu.tooltip() != tooltip {
            self.conn.send(&Message::signal(ITEM_PATH, ITEM, "NewToolTip", vec![]))?;
        }
        Ok(changed)
    }
}

/// Whether `signal` is the bus saying that a StatusNotifierWatcher now runs.
fn watcher_appeared(signal: &Message) -> bool {
    signal.sender.as_deref() == Some(BUS)
        && signal.member.as_deref() == Some("NameOwnerChanged")
        && matches!(signal.body.as_slice(), [Value::Str(name), Value::Str(_), Value::Str(owner)] if name == WATCHER && !owner.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn state() -> State {
        State {
            playing: Some("Rain & <b>Snow</b>".into()),
            recent: vec![("42".into(), "My_Title".into()), ("7".into(), "Seven".into())],
            playlists: vec!["Night mix".into()],
            profiles: vec!["Work".into()],
            ..State::default()
        }
    }

    fn prop<'a>(node: &'a Node, name: &str) -> Option<&'a Value> {
        node.props.iter().find(|p| p.0 == name).map(|p| &p.1)
    }

    /// Labels of a menu level, `-` for a separator.
    fn labels(node: &Node) -> Vec<&str> {
        node.children.iter().map(|c| prop(c, "label").map_or("-", |l| l.as_str().unwrap())).collect()
    }

    fn submenu<'a>(menu: &'a Menu, name: &str) -> &'a Node {
        menu.root.children.iter().find(|c| prop(c, "label").and_then(Value::as_str) == Some(name)).unwrap()
    }

    fn id_of(node: &Node, name: &str) -> i32 {
        node.children.iter().find(|c| prop(c, "label").and_then(Value::as_str) == Some(name)).unwrap().id
    }

    fn menu_call(member: &str, body: Vec<Value>) -> Message {
        Message::call(ITEM, MENU_PATH, MENU, member, body)
    }

    fn click(id: i32) -> Vec<Value> {
        vec![Value::I32(id), Value::Str("clicked".into()), Value::variant(Value::I32(0)), Value::U32(0)]
    }

    /// The bus saying that `owner` now has `name`.
    fn owner_changed(name: &str, owner: &str) -> Message {
        let body = [name, "", owner].map(|s| Value::Str(s.into())).to_vec();
        let mut signal = Message::signal(BUS_PATH, BUS, "NameOwnerChanged", body);
        signal.sender = Some(BUS.into());
        signal
    }

    fn daemon(line: &str) -> Action {
        Action::Daemon(line.into())
    }

    #[test]
    fn menu_follows_wallpaper_engine() {
        let menu = Menu::new(state());
        assert_eq!(
            labels(&menu.root),
            ["Change Wallpaper", "Settings", "-", "Pause", "Mute", "Next Wallpaper", "-", "Recent Wallpapers", "Saved Playlists", "Saved Profiles", "-", "Quit"]
        );
        assert_eq!(labels(submenu(&menu, "Recent Wallpapers")), ["My__Title", "Seven", "-", "Clear list"]);
        assert_eq!(labels(submenu(&menu, "Saved Playlists")), ["Night mix"]);
        assert_eq!(labels(submenu(&menu, "Saved Profiles")), ["Work"]);
        let menu = Menu::new(State { paused: true, muted: true, ..State::default() });
        assert_eq!(labels(&menu.root)[3..5], ["Unpause", "Unmute"]);
        for name in ["Recent Wallpapers", "Saved Playlists", "Saved Profiles"] {
            let empty = submenu(&menu, name);
            assert!(empty.children.is_empty());
            assert_eq!(prop(empty, "enabled"), Some(&Value::Bool(false)));
        }
    }

    #[test]
    fn every_entry_has_its_own_id() {
        let mut ids = Vec::new();
        Menu::new(state()).root.collect_ids(&mut ids);
        let count = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), count);
    }

    #[test]
    fn clicks_map_to_actions() {
        let menu = Menu::new(state());
        let action = |node: &Node, name: &str| menu.answer(&menu_call("Event", click(id_of(node, name)))).unwrap().1;
        for (name, want) in [
            ("Change Wallpaper", Action::OpenApp),
            ("Settings", Action::OpenSettings),
            ("Pause", daemon("pause toggle")),
            ("Mute", daemon("mute toggle")),
            ("Next Wallpaper", daemon("next")),
            ("Quit", daemon("quit")),
        ] {
            assert_eq!(action(&menu.root, name), [want], "{name}");
        }
        assert_eq!(action(submenu(&menu, "Recent Wallpapers"), "My__Title"), [daemon("play 42")]);
        assert_eq!(action(submenu(&menu, "Recent Wallpapers"), "Clear list"), [Action::ClearRecent]);
        assert_eq!(action(submenu(&menu, "Saved Playlists"), "Night mix"), [daemon("playlist - Night mix")]);
        assert_eq!(action(submenu(&menu, "Saved Profiles"), "Work"), [daemon("profile Work")]);

        let mut hovered = click(id_of(&menu.root, "Quit"));
        hovered[1] = Value::Str("hovered".into());
        assert!(menu.answer(&menu_call("Event", hovered)).unwrap().1.is_empty());
        for id in [ROOT, RECENT, FIRST_SEPARATOR, FIRST_ACTION - 1, 9999, i32::MIN, i32::MAX] {
            assert!(menu.answer(&menu_call("Event", click(id))).unwrap().1.is_empty(), "{id}");
        }
        let group = [id_of(&menu.root, "Mute"), 9999].map(|id| Value::Struct(click(id))).to_vec();
        let (body, actions) = menu.answer(&menu_call("EventGroup", vec![Value::Array("(isvu)".into(), group)])).unwrap();
        assert_eq!(body, [Value::Array("i".into(), vec![Value::I32(9999)])]);
        assert_eq!(actions, [daemon("mute toggle")]);
    }

    #[test]
    fn a_click_on_a_replaced_layout_keeps_its_meaning() {
        let mut menu = Menu::new(state());
        let seven = id_of(submenu(&menu, "Recent Wallpapers"), "Seven");
        let quit = id_of(&menu.root, "Quit");
        assert!(!menu.update(state()));
        assert_eq!(menu.revision, 1);
        assert!(menu.update(State { recent: vec![("9".into(), "Nine".into())], ..state() }));
        assert_eq!(menu.revision, 2);
        assert_eq!(menu.action(seven), Some(&daemon("play 7")));
        assert_eq!(id_of(&menu.root, "Quit"), quit);
        assert_ne!(id_of(submenu(&menu, "Recent Wallpapers"), "Nine"), seven);
    }

    #[test]
    fn get_layout_honours_parent_depth_and_names() {
        let menu = Menu::new(state());
        let layout = |parent: i32, depth: i32, names: &[&str]| {
            let args = vec![Value::I32(parent), Value::I32(depth), Value::strings(names.iter().copied())];
            menu.answer(&menu_call("GetLayout", args)).map(|(body, _)| body)
        };
        let all = layout(ROOT, -1, &[]).unwrap();
        assert_eq!(all[0], Value::U32(1));
        let [Value::I32(ROOT), _, children] = all[1].items() else { panic!("{all:?}") };
        assert_eq!(children.items().len(), menu.root.children.len());
        assert_eq!(all[1], menu.root.layout(-1, &[]));

        let children_of = |layout: &[Value]| layout[1].items()[2].items().to_vec();
        assert!(children_of(&layout(ROOT, 0, &[]).unwrap()).is_empty());
        let one = children_of(&layout(ROOT, 1, &[]).unwrap());
        let recent = one.iter().map(|v| if let Value::Variant(v) = v { &**v } else { panic!("{v:?}") }).find(|v| v.items()[0] == Value::I32(RECENT)).unwrap();
        assert!(recent.items()[2].items().is_empty());
        assert_eq!(children_of(&layout(RECENT, -1, &[]).unwrap()).len(), 4);

        let only = layout(RECENT, 0, &["label", "nope"]).unwrap();
        assert_eq!(only[1].items()[1], Value::dict([("label", Value::Str("Recent Wallpapers".into()))]));
        assert!(layout(9999, -1, &[]).is_none());
    }

    #[test]
    fn group_properties_filter_ids_and_names() {
        let menu = Menu::new(state());
        let get = |ids: &[i32], names: &[&str]| {
            let ids = Value::Array("i".into(), ids.iter().copied().map(Value::I32).collect());
            menu.answer(&menu_call("GetGroupProperties", vec![ids, Value::strings(names.iter().copied())])).unwrap().0.remove(0)
        };
        let label = Value::dict([("label", Value::Str("Saved Profiles".into()))]);
        assert_eq!(get(&[PROFILES, 9999], &["label"]), Value::Array("(ia{sv})".into(), vec![Value::Struct(vec![Value::I32(PROFILES), label])]));
        let mut ids = Vec::new();
        menu.root.collect_ids(&mut ids);
        assert_eq!(get(&[], &[]).items().len(), ids.len());

        let property = |name: &str| menu.answer(&menu_call("GetProperty", vec![Value::I32(PROFILES), Value::Str(name.into())])).map(|a| a.0);
        assert_eq!(property("label"), Some(vec![Value::variant(Value::Str("Saved Profiles".into()))]));
        assert_eq!(property("nope"), None);
    }

    #[test]
    fn item_properties_and_methods() {
        let menu = Menu::new(state());
        let call = |path: &str, interface: &str, member: &str, body: &[&str]| {
            menu.answer(&Message::call(ITEM, path, interface, member, body.iter().map(|s| Value::Str(s.to_string())).collect()))
        };
        let get = |path: &str, interface: &str, name: &str| call(path, PROPERTIES, "Get", &[interface, name]).map(|a| a.0);
        assert_eq!(get(ITEM_PATH, ITEM, "Id"), Some(vec![Value::variant(Value::Str("rust-lwpe".into()))]));
        assert_eq!(get(ITEM_PATH, ITEM, "Menu"), Some(vec![Value::variant(Value::Path(MENU_PATH.into()))]));
        assert_eq!(get(MENU_PATH, MENU, "Version"), Some(vec![Value::variant(Value::U32(3))]));
        assert_eq!(get(MENU_PATH, ITEM, "Id"), None);
        assert_eq!(get(ITEM_PATH, ITEM, "Nope"), None);
        assert_eq!(call(ITEM_PATH, PROPERTIES, "GetAll", &[ITEM]).unwrap().0[0].items().len(), 9);
        assert_eq!(call(MENU_PATH, PROPERTIES, "GetAll", &[MENU]).unwrap().0[0].items().len(), 4);

        let item = |member: &str| menu.answer(&Message::call(ITEM, ITEM_PATH, ITEM, member, vec![Value::I32(1), Value::I32(2)])).map(|a| a.1);
        assert_eq!(item("Activate"), Some(vec![Action::OpenApp]));
        assert_eq!(item("SecondaryActivate"), Some(vec![daemon("pause toggle")]));
        assert_eq!(item("ContextMenu"), Some(vec![]));
        assert_eq!(item("Nope"), None);
        assert!(call(ITEM_PATH, MENU, "Activate", &[]).is_none());

        for (path, interface) in [(ITEM_PATH, ITEM), (MENU_PATH, MENU)] {
            let xml = call(path, INTROSPECTABLE, "Introspect", &[]).unwrap().0.remove(0);
            let xml = xml.as_str().unwrap();
            assert!(xml.contains(&format!("<interface name=\"{interface}\">")) && xml.ends_with("</node>"));
        }
        assert!(call("/nope", INTROSPECTABLE, "Introspect", &[]).is_none());
    }

    #[test]
    fn tooltip_says_what_plays_as_escaped_markup() {
        let tip = |state: State| Menu::new(state).tooltip();
        assert_eq!(tip(state()), "Rain &amp; &lt;b&gt;Snow&lt;/b&gt;");
        assert_eq!(tip(State { paused: true, playing: Some("A".into()), ..State::default() }), "Paused: A");
        assert_eq!(tip(State::default()), "No wallpaper");
    }

    #[test]
    fn labels_are_one_short_line_without_shortcuts() {
        assert_eq!(label(" a_b\n\0c "), "a__bc");
        assert_eq!(label(&"x".repeat(MAX_LABEL_CHARS)), "x".repeat(MAX_LABEL_CHARS));
        assert_eq!(label(&"é".repeat(MAX_LABEL_CHARS + 1)), "é".repeat(MAX_LABEL_CHARS) + "…");
    }

    #[test]
    fn icon_matches_the_svg() {
        let px = icon();
        assert_eq!(px.len(), (ICON_SIZE * ICON_SIZE * 4) as usize);
        let at = |x: usize, y: usize| &px[(y * ICON_SIZE as usize + x) * 4..][..4];
        assert_eq!(at(0, 0)[0], 0);
        assert_eq!(at(16, 2), [255, 0x1e, 0x2a, 0x3a]);
        assert_eq!(at(22, 8), [255, 0xf9, 0xd6, 0x5f]);
        assert_eq!(at(16, 23), [255, 0x5f, 0xb3, 0xf9]);
        // The rounded corner is smoothed.
        assert!(px.chunks(4).any(|p| !matches!(p[0], 0 | 255)));
    }

    #[test]
    fn saved_names_skip_what_the_daemon_would_refuse() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_tray_names_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("folder.json")).unwrap();
        for name in ["b.json", "a b.json", ".hidden.json", "bad\nquit.json", " edge.json", "notes.txt"] {
            std::fs::write(dir.join(name), "{}").unwrap();
        }
        assert_eq!(saved_names(&dir, crate::playlist::valid_name), ["a b", "b"]);
        assert_eq!(saved_names(&dir, crate::profile::valid_name), ["a b", "b"]);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(saved_names(&dir, crate::profile::valid_name).is_empty());
    }

    #[test]
    fn ask_sends_one_line_and_gives_up_in_time() {
        let path = std::env::temp_dir().join(format!("rust_lwpe_tray_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let daemon = UnixListener::bind(&path).unwrap();
        // Refused before connecting: the daemon reads one command per line.
        for bad in ["play 1\nquit", "play 1\rquit"] {
            assert!(ask(&path, bad, DAEMON_TIMEOUT).is_err());
        }
        // Nobody answers.
        let started = Instant::now();
        assert!(ask(&path, "status", Duration::from_millis(20)).is_err());
        assert!(started.elapsed() < DAEMON_TIMEOUT);
        drop(daemon.accept().unwrap());

        let answering = std::thread::spawn(move || {
            let (mut s, _) = daemon.accept().unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
            writeln!(s, "{{\"ok\":true}}").unwrap();
            line
        });
        assert_eq!(ask(&path, "next", DAEMON_TIMEOUT).unwrap()["ok"], true);
        assert_eq!(answering.join().unwrap(), "next\n");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn gui_command_prefers_the_appimage_then_the_sibling() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_tray_gui_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (exe, gui) = (dir.join("rust-lwpe"), dir.join("rust-lwpe-gui"));
        let _ = std::fs::remove_file(&gui);
        assert_eq!(gui_argv(false, None, Some(&exe)), ["rust-lwpe-gui"]);
        std::fs::write(&gui, "").unwrap();
        assert_eq!(gui_argv(false, None, Some(&exe)), [gui.as_os_str()]);
        assert_eq!(gui_argv(true, None, Some(&exe)), [gui.as_os_str(), OsStr::new("--settings")]);
        assert_eq!(gui_argv(true, Some("/a b/x.AppImage".into()), Some(&exe)), ["/a b/x.AppImage", "--settings"]);
        assert_eq!(gui_argv(false, None, None), ["rust-lwpe-gui"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn service_cgroups_and_start_environment_are_read() {
        assert!(in_service("0::/user.slice/user-1000.slice/user@1000.service/app.slice/rust-lwpe.service\n"));
        assert!(!in_service("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-foot-1.scope\n"));
        assert!(!in_service("0::/user.slice/user-1000.slice/session-1.scope\n"));
        let vars = parse_environ(b"A=1\0B=x=y\0C=\0broken\0=odd\0");
        let want = [("A", "1"), ("B", "x=y"), ("C", "")].map(|(k, v)| (OsString::from(k), OsString::from(v)));
        assert_eq!(vars, want);
    }

    #[test]
    fn a_disabled_tray_starts_no_thread() {
        let tray = start(false, PathBuf::from("/nonexistent"));
        assert!(tray.0.is_none());
        tray.changed();
    }

    #[test]
    fn a_new_watcher_registers_the_icon_again() {
        let mut signal = owner_changed(WATCHER, ":1.9");
        assert!(watcher_appeared(&signal));
        assert!(!watcher_appeared(&owner_changed(WATCHER, "")));
        assert!(!watcher_appeared(&owner_changed("org.other", ":1.9")));
        // Anyone can send a signal that looks like the bus's own.
        signal.sender = Some(":1.3".into());
        assert!(!watcher_appeared(&signal));
    }

    /// The thread's whole life against a stand-in for the bus.
    #[test]
    fn service_registers_answers_and_stops() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut bus = Connection::over(theirs);
        let flags = Arc::new(Flags::default());
        let shared = flags.clone();
        let service = Service { conn: Connection::over(ours), socket: "/nonexistent".into(), menu: Menu::new(state()) };
        let thread = std::thread::spawn(move || service.run(&shared).map_err(|e| e.to_string()));
        for member in ["AddMatch", "RequestName"] {
            let call = bus.recv(BUS_TIMEOUT).unwrap().unwrap();
            assert_eq!(call.member.as_deref(), Some(member));
            bus.send(&call.reply(vec![])).unwrap();
        }
        let registered = |bus: &mut Connection| {
            let call = bus.recv(BUS_TIMEOUT).unwrap().unwrap();
            assert_eq!(call.member.as_deref(), Some("RegisterStatusNotifierItem"));
            assert!(!call.wants_reply());
            assert_eq!(call.body, [Value::Str(format!("{ITEM}-{}-1", std::process::id()))]);
        };
        registered(&mut bus);
        bus.send(&owner_changed(WATCHER, ":1.9")).unwrap();
        registered(&mut bus);

        let layout = bus.call(&menu_call("GetLayout", vec![Value::I32(0), Value::I32(-1), Value::strings([])]), BUS_TIMEOUT).unwrap();
        assert_eq!(layout, [Value::U32(1), build(&state(), &mut vec![]).layout(-1, &[])]);
        assert!(bus.call(&menu_call("Nope", vec![]), BUS_TIMEOUT).unwrap_err().to_string().contains("UnknownMethod"));

        flags.stop.store(true, Ordering::Release);
        assert_eq!(thread.join().unwrap(), Ok(()));
    }

    #[test]
    fn a_change_announces_the_layout_and_the_tooltip() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut bus = Connection::over(theirs);
        let mut service = Service { conn: Connection::over(ours), socket: "/nonexistent".into(), menu: Menu::new(state()) };
        assert!(!service.show(state()).unwrap());
        assert!(service.show(State { paused: true, ..state() }).unwrap());
        let layout = bus.recv(BUS_TIMEOUT).unwrap().unwrap();
        assert_eq!((layout.member.as_deref(), layout.body), (Some("LayoutUpdated"), vec![Value::U32(2), Value::I32(0)]));
        assert_eq!(bus.recv(BUS_TIMEOUT).unwrap().unwrap().member.as_deref(), Some("NewToolTip"));
        assert_eq!(bus.recv(Duration::from_millis(1)).unwrap(), None);
    }
}
