//! Wallpaper Engine's global hotkeys through the desktop's `GlobalShortcuts` portal, on their own
//! thread. A hotkey uses the daemon's control socket, as the CLI and the tray do. Without a saved
//! hotkey nothing here runs, so the portal never shows a dialog nobody asked for.

use crate::ctl;
use crate::dbus::{self, BUS, BUS_PATH, Connection, Kind, Message, Value};
use crate::tray;
use crate::vk::R;
use serde_json::Value as Json;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// The daemon's app id, which names its desktop entry and, on Hyprland, its shortcuts.
pub const APP_ID: &str = "rust-lwpe";

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";
const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";
const REGISTRY: &str = "org.freedesktop.host.portal.Registry";

/// How often the thread looks at its stop flag while the bus is quiet.
const POLL: Duration = Duration::from_millis(250);
/// How long the portal may take to return from a call, which can include starting it.
const CALL_TIMEOUT: Duration = Duration::from_secs(25);
/// How long the portal gets to notice a desktop entry that was just written.
const ENTRY_GRACE: Duration = Duration::from_secs(1);
const STACK_BYTES: usize = 512 * 1024;
/// Most hotkeys used.
const MAX_HOTKEYS: usize = 64;
/// Longest playlist or profile name in a hotkey.
const MAX_NAME_BYTES: usize = 200;
const MAX_TITLE_CHARS: usize = 80;

/// Modifier names in settings.json, and what the XDG shortcuts specification calls them.
const MODIFIERS: [(&[&str], &str); 4] = [(&["ctrl", "control"], "CTRL"), (&["shift"], "SHIFT"), (&["alt"], "ALT"), (&["super", "logo", "meta", "win"], "LOGO")];

/// Keys by the app's name for them, and their xkbcommon keysym. Letters, digits and F1 to F35 are not here.
const KEYS: [(&str, &str); 33] = [
    ("Down", "Down"),
    ("Left", "Left"),
    ("Right", "Right"),
    ("Up", "Up"),
    ("Escape", "Escape"),
    ("Tab", "Tab"),
    ("Backspace", "BackSpace"),
    ("Enter", "Return"),
    ("Space", "space"),
    ("Insert", "Insert"),
    ("Delete", "Delete"),
    ("Home", "Home"),
    ("End", "End"),
    ("PageUp", "Page_Up"),
    ("PageDown", "Page_Down"),
    ("Colon", "colon"),
    ("Comma", "comma"),
    ("Backslash", "backslash"),
    ("Slash", "slash"),
    ("Pipe", "bar"),
    ("Questionmark", "question"),
    ("Exclamationmark", "exclam"),
    ("OpenBracket", "bracketleft"),
    ("CloseBracket", "bracketright"),
    ("OpenCurlyBracket", "braceleft"),
    ("CloseCurlyBracket", "braceright"),
    ("Backtick", "grave"),
    ("Minus", "minus"),
    ("Period", "period"),
    ("Plus", "plus"),
    ("Equals", "equal"),
    ("Semicolon", "semicolon"),
    ("Quote", "apostrophe"),
];

/// What a hotkey does.
#[derive(Clone, Debug, PartialEq)]
enum Action {
    /// A line for the daemon's control socket.
    Daemon(String),
    OpenApp,
    OpenSettings,
}

/// The action of a hotkey id, or None when there is none. The ids are `pause`, `stop`, `mute`,
/// `recording`, `next`, `browser`, `settings`, `wallpaper:<id>`, `playlist:<name>` and `profile:<name>`.
fn action(id: &str) -> Option<Action> {
    let line: String = match id {
        "pause" => "pause toggle".into(),
        "stop" => "stop".into(),
        "mute" => "mute toggle".into(),
        "recording" => "recording toggle".into(),
        "next" => "next".into(),
        "browser" => return Some(Action::OpenApp),
        "settings" => return Some(Action::OpenSettings),
        _ => match id.split_once(':')? {
            ("wallpaper", id) if ctl::valid_workshop_id(id) => format!("play {id}"),
            // `-` stands for the default screen. The daemon trims the name it reads.
            ("playlist", name) if crate::playlist::valid_name(name) && name == name.trim() && name.len() <= MAX_NAME_BYTES => format!("playlist - {name}"),
            ("profile", name) if crate::profile::valid_name(name) && name.len() <= MAX_NAME_BYTES => format!("profile {name}"),
            _ => return None,
        },
    };
    Some(Action::Daemon(line))
}

/// What the desktop shows for a hotkey: Wallpaper Engine's name for it, and its target.
fn description(id: &str, workshop: Option<&Path>) -> String {
    let clean_description = |text: &str| text.chars().filter(|&c| {
        !c.is_control()
            && !matches!(c,
                '\u{200e}' | '\u{200f}' | '\u{061c}' |
                '\u{202a}'..='\u{202e}' |
                '\u{2066}'..='\u{2069}'
            )
    }).take(MAX_TITLE_CHARS).collect::<String>();
    match id {
        "pause" => "Pause wallpapers".into(),
        "stop" => "Stop wallpapers".into(),
        "mute" => "Mute wallpapers".into(),
        "recording" => "Toggle audio recording".into(),
        "next" => "Next wallpaper".into(),
        "browser" => "Browse wallpapers".into(),
        "settings" => "Settings".into(),
        _ => match id.split_once(':') {
            Some(("wallpaper", id)) => {
                let title = clean_description(&ctl::wallpaper_title(workshop, id));
                format!("Choose wallpaper: {title}")
            }
            Some((kind, name)) => {
                let clean = clean_description(name);
                format!("Choose {kind}: {clean}")
            }
            None => id.into(),
        },
    }
}

fn keysym(name: &str) -> Option<String> {
    if let [c] = name.as_bytes()
        && c.is_ascii_alphanumeric()
    {
        return Some(name.to_ascii_lowercase());
    }
    if let Some((_, keysym)) = KEYS.iter().find(|k| k.0.eq_ignore_ascii_case(name)) {
        return Some((*keysym).into());
    }
    let digits = name.strip_prefix(['F', 'f'])?;
    let n: u8 = digits.parse().ok()?;
    (matches!(n, 1..=35) && n.to_string() == digits).then(|| format!("F{n}"))
}

/// `Ctrl+Alt+P` as the XDG shortcuts specification writes it, `CTRL+ALT+p`. None without a known key
/// or without a modifier, which Wallpaper Engine asks for too.
fn xdg_trigger(text: &str) -> Option<String> {
    let (modifiers, key) = text.rsplit_once('+')?;
    let mut held = [false; MODIFIERS.len()];
    for name in modifiers.split('+') {
        let name = name.trim_matches(' ');
        held[MODIFIERS.iter().position(|(names, _)| names.iter().any(|n| n.eq_ignore_ascii_case(name)))?] = true;
    }
    let mut out = String::new();
    for ((_, xdg), _) in MODIFIERS.iter().zip(held).filter(|m| m.1) {
        out.push_str(xdg);
        out.push('+');
    }
    Some(out + &keysym(key.trim_matches(' '))?)
}

/// One saved hotkey. [`parse`] makes only valid ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotkeyBinding {
    pub id: String,
    /// Its keys as the XDG shortcuts specification writes them.
    pub trigger: String,
}

/// `hotkeys` in settings.json. Entries without an action or keys are skipped, as are duplicate ids
/// or duplicate normalized triggers (for example `Ctrl+Alt+P` and `Alt+Ctrl+P`).
pub fn parse(saved: Option<&Json>) -> Vec<HotkeyBinding> {
    let mut out: Vec<HotkeyBinding> = Vec::new();
    for entry in saved.and_then(Json::as_array).into_iter().flatten() {
        if out.len() == MAX_HOTKEYS {
            break;
        }
        let text = |key: &str| entry.get(key).and_then(Json::as_str);
        let (Some(id), Some(trigger)) = (text("id"), text("trigger").and_then(xdg_trigger)) else { continue };
        if action(id).is_none() || out.iter().any(|b| b.id == id) {
            continue;
        }
        if out.iter().any(|b| b.trigger == trigger) {
            eprintln!("rust-lwpe: skipping duplicate global hotkey trigger {trigger} for {id}");
            continue;
        }
        out.push(HotkeyBinding { id: id.into(), trigger });
    }
    out
}

/// The `a(sa{sv})` that `BindShortcuts` takes.
fn shortcuts(bindings: &[HotkeyBinding], workshop: Option<&Path>) -> Value {
    let shortcut = |b: &HotkeyBinding| {
        let about = [("description", Value::Str(description(&b.id, workshop))), ("preferred_trigger", Value::Str(b.trigger.clone()))];
        Value::Struct(vec![Value::Str(b.id.clone()), Value::dict(about)])
    };
    Value::Array("(sa{sv})".into(), bindings.iter().map(shortcut).collect())
}

/// What the portal tells this thread.
#[derive(Debug, PartialEq)]
enum Event {
    /// A request is done: its path, 0 for success, and its results.
    Response(String, u32, Value),
    /// A hotkey was pressed: its session and id.
    Activated(String, String),
    /// The desktop ended this session.
    Closed(String),
    /// The portal process disappeared from the bus.
    PortalLost,
}

fn event(signal: &Message) -> Option<Event> {
    let path = signal.path.as_deref()?;
    match (signal.interface.as_deref()?, signal.member.as_deref()?, signal.body.as_slice()) {
        (REQUEST, "Response", [Value::U32(code), results]) => Some(Event::Response(path.into(), *code, results.clone())),
        (SHORTCUTS, "Activated", [Value::Path(session), Value::Str(id), Value::U64(_), ..]) if path == PORTAL_PATH => Some(Event::Activated(session.clone(), id.clone())),
        (SESSION, "Closed", _) => Some(Event::Closed(path.into())),
        _ => None,
    }
}

/// The portal's new bus name when `signal` is the bus saying that it changed; empty when it is gone.
fn new_owner(signal: &Message) -> Option<&str> {
    match signal.body.as_slice() {
        [Value::Str(name), Value::Str(_), Value::Str(owner)] if signal.sender.as_deref() == Some(BUS) && signal.member.as_deref() == Some("NameOwnerChanged") && name == PORTAL => Some(owner),
        _ => None,
    }
}

/// A name for a request or session that others on the bus cannot guess, as the portals ask for.
fn token() -> String {
    format!("rust_lwpe_{:016x}", std::hash::RandomState::new().build_hasher().finish())
}

#[derive(Default)]
struct Flags {
    stop: AtomicBool,
    ready: AtomicBool,
}

impl Flags {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

/// The running hotkey thread, if any. Dropping it releases the hotkeys and waits for the thread.
pub struct Hotkeys(Option<(Arc<Flags>, JoinHandle<()>)>);

impl Hotkeys {
    /// The daemon answers commands from now on.
    pub fn ready(&self) {
        if let Some((flags, thread)) = &self.0 {
            flags.ready.store(true, Ordering::Release);
            thread.thread().unpark();
        }
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        if let Some((flags, thread)) = self.0.take() {
            flags.stop.store(true, Ordering::Release);
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// Start the hotkey thread, which waits for [`Hotkeys::ready`] before it does anything. Without a
/// saved hotkey or a session bus there is no thread, and that is not an error.
pub fn start(bindings: &[HotkeyBinding], socket: PathBuf) -> Hotkeys {
    if bindings.is_empty() || !dbus::has_session_bus() {
        return Hotkeys(None);
    }
    let bindings = bindings.to_vec();
    let flags = Arc::new(Flags::default());
    let shared = flags.clone();
    let thread = std::thread::Builder::new().name("hotkeys".into()).stack_size(STACK_BYTES).spawn(move || {
        while !shared.ready.load(Ordering::Acquire) {
            if shared.stopped() {
                return;
            }
            std::thread::park();
        }
        let _ = adopt_legacy_app_entry();
        let entry_is_new = ctl::refresh_app_entry().unwrap_or(false);
        let served = Connection::session().and_then(|conn| Service { conn, socket, bindings, owner: String::new(), entry_is_new }.run(&shared));
        if let Err(e) = served
            && !shared.stopped()
        {
            eprintln!("rust-lwpe: global hotkeys are off: {e}");
        }
    });
    Hotkeys(thread.ok().map(|t| (flags, t)))
}

fn adopt_legacy_app_entry() -> std::io::Result<()> {
    use std::io::{Error, ErrorKind, Read, Write};
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|h| h.join(".local/share"))
        });
    let Some(data) = data else { return Ok(()) };
    let file = data.join("applications").join(format!("{APP_ID}.desktop"));
    let dir = file.parent().ok_or_else(|| Error::new(ErrorKind::InvalidInput, "desktop entry path has no parent"))?;
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_symlink() => return Err(Error::new(ErrorKind::PermissionDenied, "refusing symlinked applications directory")),
        Ok(m) if !m.is_dir() => return Err(Error::new(ErrorKind::PermissionDenied, "applications path is not a directory")),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    match std::fs::symlink_metadata(&file) {
        Ok(m) if m.file_type().is_symlink() => return Err(Error::new(ErrorKind::PermissionDenied, "refusing symlinked desktop entry")),
        Ok(m) if !m.file_type().is_file() => return Err(Error::new(ErrorKind::PermissionDenied, "desktop entry path is not a regular file")),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    let f = std::fs::File::open(&file)?;
    let mut cur = String::new();
    f.take(8193).read_to_string(&mut cur)?;
    if cur.len() > 8192 || cur.lines().any(|l| l == "X-Rust-Lwpe-Managed=true") || !legacy_entry_belongs_to_rust_lwpe(&cur) {
        return Ok(());
    }
    let mut marked = cur;
    if !marked.ends_with('\n') {
        marked.push('\n');
    }
    marked.push_str("X-Rust-Lwpe-Managed=true\n");
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{APP_ID}.desktop.adopt.{}.{seq}.tmp", std::process::id()));
    let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    if let Err(e) = out.write_all(marked.as_bytes()).and_then(|()| out.sync_all()) {
        drop(out);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(out);
    if let Err(e) = std::fs::rename(&tmp, &file) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Only adopt an exact unmarked legacy daemon entry (matching `ctl::autostart_entry`'s 6 lines,
/// allowing only a different executable path in `Exec=... daemon` such as a moved AppImage).
/// Any user-customized entry (icons, extra keys, non-hidden, GUI launcher, extra sections) is preserved untouched.
fn legacy_entry_belongs_to_rust_lwpe(entry: &str) -> bool {
    let lines: Vec<&str> = entry.lines().collect();
    if lines.len() != 6 {
        return false;
    }
    lines[0] == "[Desktop Entry]"
        && lines[1] == "Type=Application"
        && lines[2] == "Name=rust-lwpe"
        && lines[3] == "Comment=Wallpaper Engine daemon"
        && lines[5] == "NoDisplay=true"
        && lines[4].strip_prefix("Exec=").is_some_and(|exec| {
            let Some(prog) = exec.strip_suffix(" daemon") else { return false };
            let prog = prog.trim().trim_matches('"');
            let base = prog.rsplit('/').next().unwrap_or(prog).to_ascii_lowercase();
            base == "rust-lwpe"
                || base.starts_with("rust-lwpe.")
                || (base.starts_with("rust-lwpe-") && base.ends_with(".appimage"))
                || base.starts_with("rustlwpe")
        })
}

struct Service {
    conn: Connection,
    socket: PathBuf,
    bindings: Vec<HotkeyBinding>,
    /// The portal's unique bus name, empty while it is gone. Only its signals count: anyone on the
    /// bus can send one that looks the same.
    owner: String,
    /// The desktop entry was just written, so the portal may not know it yet.
    entry_is_new: bool,
}

impl Service {
    /// Hold the hotkeys until the daemon stops, again for each portal process that replaces the last.
    fn run(mut self, flags: &Flags) -> R<()> {
        let us = dbus::path_element(self.conn.name());
        // Before the first call to the portal, so that no answer is missed.
        for rule in [
            format!("type='signal',sender='{BUS}',path='{BUS_PATH}',interface='{BUS}',member='NameOwnerChanged',arg0='{PORTAL}'"),
            format!("type='signal',sender='{PORTAL}',interface='{REQUEST}',member='Response',path_namespace='{PORTAL_PATH}/request/{us}'"),
            format!("type='signal',sender='{PORTAL}',interface='{SESSION}',member='Closed',path_namespace='{PORTAL_PATH}/session/{us}'"),
            format!("type='signal',sender='{PORTAL}',interface='{SHORTCUTS}',member='Activated',path='{PORTAL_PATH}'"),
        ] {
            self.conn.add_match(&rule)?;
        }
        let mut wait_for_portal = false;
        let mut tried_start = false;
        while !flags.stopped() {
            if wait_for_portal {
                // The portal died or is starting late; wait for a new portal owner to appear.
                let waited = self.next(flags, None)?;
                if waited.is_some() {
                    continue;
                }
                if flags.stopped() {
                    break;
                }
                if !self.owner.is_empty() {
                    wait_for_portal = false;
                    tried_start = false;
                }
            }
            let named = Message::call(BUS, BUS_PATH, BUS, "GetNameOwner", vec![Value::Str(PORTAL.into())]);
            let owner = match self.conn.call_while(&named, CALL_TIMEOUT, || !flags.stopped()) {
                Ok(owner) => owner,
                Err(_) if flags.stopped() => break,
                Err(e) if e.to_string().contains("org.freedesktop.DBus.Error.NameHasNoOwner") => {
                    self.owner.clear();
                    if !tried_start {
                        tried_start = true;
                        let start = Message::call(BUS, BUS_PATH, BUS, "StartServiceByName", vec![Value::Str(PORTAL.into()), Value::U32(0)]);
                        match self.conn.call_while(&start, CALL_TIMEOUT, || !flags.stopped()) {
                            Ok(_) => continue,
                            Err(_) if flags.stopped() => break,
                            Err(se) => {
                                eprintln!("rust-lwpe: global hotkeys waiting for {PORTAL} ({se})");
                                wait_for_portal = true;
                                continue;
                            }
                        }
                    }
                    wait_for_portal = true;
                    continue;
                }
                Err(e) => return Err(e),
            };
            self.owner = owner.first().and_then(Value::as_str).unwrap_or_default().into();
            // Discard any NameOwnerChanged queued before GetNameOwner so service startup never double-registers.
            self.conn.retain_pending(|m| new_owner(m).is_none());
            if self.owner.is_empty() {
                wait_for_portal = true;
                continue;
            }
            let registered = self.register(flags);
            // If the portal restarted while Register was in flight, re-acquire its new owner and re-register.
            let mut restarted = false;
            self.conn.retain_pending(|m| {
                if let Some(next_owner) = new_owner(m) {
                    if next_owner != self.owner {
                        self.owner = next_owner.into();
                        restarted = true;
                    }
                    return false;
                }
                true
            });
            if restarted {
                wait_for_portal = self.owner.is_empty();
                continue;
            }
            let session = match (self.create_session(flags), registered) {
                (Ok(Some(session)), _) => session,
                (Ok(None), _) => {
                    wait_for_portal = self.owner.is_empty();
                    continue;
                }
                (Err(e), Ok(())) => return Err(e),
                // A portal without the registry is fine until it refuses an app without an id.
                (Err(e), Err(why)) => return Err(format!("{e} ({why})").into()),
            };
            let held = self.hold(&session, flags);
            if flags.stopped() || held.is_err() {
                // The daemon is ending or the portal failed; the bus closes what this does not.
                let _ = self.conn.send(&Message::call(PORTAL, &session, SESSION, "Close", vec![]).without_reply());
            }
            held?;
            wait_for_portal = self.owner.is_empty();
        }
        Ok(())
    }

    /// Give this connection the daemon's app id. It must be the first call to a portal process.
    fn register(&mut self, flags: &Flags) -> R<()> {
        let call = Message::call(PORTAL, PORTAL_PATH, REGISTRY, "Register", vec![Value::Str(APP_ID.into()), Value::dict([])]).starting_service();
        let mut result = self.conn.call_while(&call, CALL_TIMEOUT, || !flags.stopped());
        if result.is_err() && std::mem::take(&mut self.entry_is_new) && !flags.stopped() {
            std::thread::park_timeout(ENTRY_GRACE);
            result = self.conn.call_while(&call, CALL_TIMEOUT, || !flags.stopped());
        }
        result.map(drop)
    }

    /// The path of a new session, or None like [`Self::next`].
    fn create_session(&mut self, flags: &Flags) -> R<Option<String>> {
        let Some(results) = self.request("CreateSession", vec![], vec![("session_handle_token", Value::Str(token()))], flags, Some(CALL_TIMEOUT))? else { return Ok(None) };
        // The portal documents this one as a string by mistake; take a path as well.
        match results.get("session_handle") {
            Some(Value::Str(path) | Value::Path(path)) if Value::path(path).is_some() => Ok(Some(path.clone())),
            _ => Err("the portal gave no session".into()),
        }
    }

    /// Bind the hotkeys and do what they say until the daemon stops or another portal process takes over.
    fn hold(&mut self, session: &str, flags: &Flags) -> R<()> {
        let args = vec![Value::Path(session.into()), shortcuts(&self.bindings, ctl::workshop().as_deref()), Value::Str(String::new())];
        // The desktop may ask the user first, so this can take as long as they do; still exits on portal loss or session close.
        let Some(results) = self.request("BindShortcuts", args, vec![], flags, None)? else { return Ok(()) };
        let bound = results.get("shortcuts").map_or(0, |s| s.items().len());
        if bound < self.bindings.len() {
            eprintln!("rust-lwpe: the desktop bound {bound} of {} global hotkeys", self.bindings.len());
        }
        while let Some(event) = self.next(flags, None)? {
            match event {
                Event::Activated(from, id) if from == session && self.bindings.iter().any(|b| b.id == id) => self.act(&id),
                Event::Closed(path) if path == session => return Err("the desktop ended the session".into()),
                Event::PortalLost => return Ok(()),
                _ => {}
            }
        }
        Ok(())
    }

    /// Call a portal method that answers later, through a request, and wait for that answer. None like
    /// [`Self::next`].
    fn request(&mut self, member: &str, mut args: Vec<Value>, mut options: Vec<(&str, Value)>, flags: &Flags, timeout: Option<Duration>) -> R<Option<Value>> {
        options.push(("handle_token", Value::Str(token())));
        args.push(Value::dict(options));
        // The answer can come before the call returns; the connection keeps it for `next`.
        let reply = match self.conn.call_while(&Message::call(PORTAL, PORTAL_PATH, SHORTCUTS, member, args), CALL_TIMEOUT, || !flags.stopped()) {
            Ok(reply) => reply,
            Err(_) if flags.stopped() => return Ok(None),
            Err(e) => return Err(e),
        };
        let [Value::Path(handle)] = reply.as_slice() else { return Err(format!("{member} returned no request").into()) };
        let deadline = timeout.map(|t| std::time::Instant::now() + t);
        while let Some(event) = self.next(flags, deadline)? {
            match event {
                Event::Response(path, 0, results) if path == *handle => return Ok(Some(results)),
                Event::Response(path, 1, _) if path == *handle => return Err("they were not allowed".into()),
                Event::Response(path, ..) if path == *handle => return Err(format!("{member} failed").into()),
                Event::Closed(_) => return Err("the desktop ended the session".into()),
                Event::PortalLost => return Ok(None),
                _ => {}
            }
        }
        Ok(None)
    }

    /// The portal's next event. None when the daemon stops, or when another portal process took over and
    /// everything starts again with it.
    fn next(&mut self, flags: &Flags, deadline: Option<std::time::Instant>) -> R<Option<Event>> {
        while !flags.stopped() {
            let wait = match deadline {
                Some(d) => match d.checked_duration_since(std::time::Instant::now()) {
                    Some(rem) => POLL.min(rem),
                    None => return Err("portal request timed out".into()),
                },
                None => POLL,
            };
            let Some(signal) = self.conn.recv(wait)?.filter(|m| m.kind == Kind::Signal) else { continue };
            if let Some(owner) = new_owner(&signal) {
                let lost = owner.is_empty() && !self.owner.is_empty();
                let took_over = !owner.is_empty() && owner != self.owner;
                self.owner = owner.into();
                if took_over {
                    return Ok(None);
                }
                if lost {
                    return Ok(Some(Event::PortalLost));
                }
            } else if !self.owner.is_empty()
                && signal.sender.as_deref() == Some(self.owner.as_str())
                && let Some(event) = event(&signal)
            {
                return Ok(Some(event));
            }
        }
        Ok(None)
    }

    fn act(&self, id: &str) {
        match action(id) {
            Some(Action::OpenApp) => tray::launch_gui(false),
            Some(Action::OpenSettings) => tray::launch_gui(true),
            Some(Action::Daemon(line)) => {
                // No answer in time is normal, a wallpaper can take seconds to load.
                if let Ok(reply) = tray::ask(&self.socket, &line, tray::DAEMON_TIMEOUT)
                    && let Some(e) = reply["error"].as_str()
                {
                    eprintln!("rust-lwpe: hotkey {id}: {e}");
                }
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    const OWNER: &str = ":1.7";
    const WAIT: Duration = Duration::from_secs(5);

    fn s(text: &str) -> Value {
        Value::Str(text.into())
    }

    fn binding(id: &str, trigger: &str) -> HotkeyBinding {
        HotkeyBinding { id: id.into(), trigger: trigger.into() }
    }

    fn from(sender: &str, mut signal: Message) -> Message {
        signal.sender = Some(sender.into());
        signal
    }

    fn owner_changed(name: &str, owner: &str) -> Message {
        from(BUS, Message::signal(BUS_PATH, BUS, "NameOwnerChanged", vec![s(name), s(""), s(owner)]))
    }

    fn activated(session: &str, id: &str) -> Message {
        Message::signal(PORTAL_PATH, SHORTCUTS, "Activated", vec![Value::Path(session.into()), s(id), Value::U64(u64::MAX), Value::dict([])])
    }

    #[test]
    fn triggers_become_the_xdg_form() {
        for (text, want) in [
            ("Ctrl+Alt+P", "CTRL+ALT+p"),
            ("Alt+Ctrl+p", "CTRL+ALT+p"),
            ("CTRL+ALT+p", "CTRL+ALT+p"),
            ("Shift+F1", "SHIFT+F1"),
            ("super + shift + n", "SHIFT+LOGO+n"),
            ("LOGO+Enter", "LOGO+Return"),
            ("Ctrl+PageUp", "CTRL+Page_Up"),
            ("Ctrl+Plus", "CTRL+plus"),
            ("Ctrl+Quote", "CTRL+apostrophe"),
            ("Ctrl+f35", "CTRL+F35"),
            ("Ctrl+Ctrl+1", "CTRL+1"),
        ] {
            assert_eq!(xdg_trigger(text).as_deref(), Some(want), "{text}");
        }
    }

    #[test]
    fn triggers_need_a_modifier_and_one_known_key() {
        for bad in ["", "P", "F1", "Ctrl", "Ctrl+", "+P", "Ctrl++P", "Ctrl++", "Ctrl+Alt", "P+Ctrl", "Hyper+P", "Ctrl+PP", "Ctrl+F0", "Ctrl+F36", "Ctrl+F01", "Ctrl+F+1", "Ctrl+é", "Ctrl+P\n", "Ctrl\n+P", "Ctrl+\0", "Ctrl+P\rquit"] {
            assert_eq!(xdg_trigger(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn ids_map_to_one_daemon_line_or_the_app() {
        for (id, line) in [
            ("pause", "pause toggle"),
            ("stop", "stop"),
            ("mute", "mute toggle"),
            ("recording", "recording toggle"),
            ("next", "next"),
            ("wallpaper:3648491942", "play 3648491942"),
            ("playlist:Night mix", "playlist - Night mix"),
            ("profile:Dual monitors", "profile Dual monitors"),
            ("playlist:a:b", "playlist - a:b"),
        ] {
            assert_eq!(action(id), Some(Action::Daemon(line.into())), "{id}");
        }
        assert_eq!(action("browser"), Some(Action::OpenApp));
        assert_eq!(action("settings"), Some(Action::OpenSettings));

        let long = format!("playlist:{}", "x".repeat(MAX_NAME_BYTES + 1));
        for bad in [
            "", "quit", "Pause", "pause ", "pause\nquit", "wallpaper:", "wallpaper:1 DP-1", "wallpaper:1\nquit", "wallpaper:/etc", "wallpaper:../1", "playlist:", "playlist: a", "playlist:a ", "playlist:a\nquit",
            "playlist:a\rquit", "playlist:../a", "profile:", "profile: a", "profile:a\tb", "profile:a\nquit", "screenshot", "nope:1", &long,
        ] {
            assert_eq!(action(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn saved_hotkeys_keep_only_valid_entries_up_to_the_cap() {
        for none in [json!(null), json!({"pause": "Ctrl+P"}), json!([]), json!("x"), json!([1, null, "pause", {}, {"id": "pause"}, {"id": "pause", "trigger": 1}, {"id": "pause", "trigger": ""}, {"id": "pause", "trigger": "P"}, {"id": "nope", "trigger": "Ctrl+P"}])] {
            assert!(parse(Some(&none)).is_empty(), "{none}");
        }
        assert!(parse(None).is_empty());

        let saved = json!([
            {"id": "pause", "trigger": "Ctrl+Alt+P"},
            {"id": "pause", "trigger": "Ctrl+Q"},
            {"id": "mute", "trigger": "alt+ctrl+p"},
            {"id": "profile:Work", "trigger": "Super+1", "extra": true}
        ]);
        assert_eq!(parse(Some(&saved)), [binding("pause", "CTRL+ALT+p"), binding("profile:Work", "LOGO+1")]);

        let mods = ["Ctrl", "Shift", "Alt"];
        let many: Vec<Json> = (0..MAX_HOTKEYS + 9)
            .map(|n| json!({"id": format!("wallpaper:{n}"), "trigger": format!("{}+F{}", mods[n / 35], (n % 35) + 1)}))
            .collect();
        assert_eq!(parse(Some(&json!(many))).len(), MAX_HOTKEYS);
    }

    #[test]
    fn descriptions_are_wallpaper_engines_names() {
        assert_eq!(description("recording", None), "Toggle audio recording");
        assert_eq!(description("browser", None), "Browse wallpapers");
        assert_eq!(description("playlist:Night mix", None), "Choose playlist: Night mix");
        assert_eq!(description("profile:Work", None), "Choose profile: Work");
        assert_eq!(description(&format!("playlist:Bad\0\n{}", "a".repeat(200)), None).chars().count(), "Choose playlist: ".len() + MAX_TITLE_CHARS);
        assert_eq!(description("wallpaper:42", None), "Choose wallpaper: 42");

        let workshop = std::env::temp_dir().join(format!("rust_lwpe_hotkey_titles_{}", std::process::id()));
        std::fs::create_dir_all(workshop.join("42")).unwrap();
        std::fs::write(workshop.join("42/project.json"), json!({"title": format!("Rain\0\n{}", "é".repeat(200))}).to_string()).unwrap();
        let title = description("wallpaper:42", Some(&workshop));
        assert!(title.starts_with("Choose wallpaper: Rainéé") && title.chars().count() == "Choose wallpaper: ".len() + MAX_TITLE_CHARS);
        let _ = std::fs::remove_dir_all(&workshop);
    }

    #[test]
    fn descriptions_strip_bidi_controls_before_truncation() {
        let name = "A\u{202E}B\u{2066}C\u{2069}D\u{200F}E\u{200E}F\u{061C}";
        let got = description(&format!("playlist:{name}"), None);
        assert_eq!(got, format!("Choose playlist: {}", "ABCDEF"));
    }

    #[test]
    fn legacy_desktop_adoption_only_accepts_exact_daemon_templates() {
        assert!(legacy_entry_belongs_to_rust_lwpe(
            "[Desktop Entry]\nType=Application\nName=rust-lwpe\nComment=Wallpaper Engine daemon\nExec=\"/usr/bin/rust-lwpe\" daemon\nNoDisplay=true\n"
        ));
        assert!(legacy_entry_belongs_to_rust_lwpe(
            "[Desktop Entry]\nType=Application\nName=rust-lwpe\nComment=Wallpaper Engine daemon\nExec=\"/home/my user/Desktop/AppImage/rustlwpe.appimage\" daemon\nNoDisplay=true\n"
        ));
        assert!(legacy_entry_belongs_to_rust_lwpe(
            "[Desktop Entry]\nType=Application\nName=rust-lwpe\nComment=Wallpaper Engine daemon\nExec=\"/home/u/rust-lwpe-x86_64.AppImage\" daemon\nNoDisplay=true\n"
        ));
        // User-customized GUI or custom launcher entries must never be overwritten.
        assert!(!legacy_entry_belongs_to_rust_lwpe(
            "[Desktop Entry]\nType=Application\nName=rust-lwpe\nIcon=rust-lwpe\nExec=\"/opt/rust-lwpe-gui\" --hidden\nNoDisplay=false\n"
        ));
        assert!(!legacy_entry_belongs_to_rust_lwpe("[Desktop Entry]\nExec=/usr/bin/firefox\n"));
        assert!(!legacy_entry_belongs_to_rust_lwpe("[Desktop Entry]\nName=rust-lwpe\nExec=/bin/true\n"));
    }

    #[test]
    fn events_are_read_from_the_portals_signals_only() {
        assert_eq!(event(&activated("/s/1", "pause")), Some(Event::Activated("/s/1".into(), "pause".into())));
        let mut released = activated("/s/1", "pause");
        released.member = Some("Deactivated".into());
        assert_eq!(event(&released), None);
        assert_eq!(event(&Message::signal("/other", SHORTCUTS, "Activated", activated("/s/1", "pause").body)), None);
        assert_eq!(event(&Message::signal(PORTAL_PATH, SHORTCUTS, "Activated", vec![s("/s/1"), s("pause")])), None);
        assert_eq!(event(&Message::signal("/r/1", REQUEST, "Response", vec![Value::U32(1), Value::dict([])])), Some(Event::Response("/r/1".into(), 1, Value::dict([]))));
        assert_eq!(event(&Message::signal("/s/1", SESSION, "Closed", vec![Value::dict([])])), Some(Event::Closed("/s/1".into())));

        assert_eq!(new_owner(&owner_changed(PORTAL, OWNER)), Some(OWNER));
        assert_eq!(new_owner(&owner_changed(PORTAL, "")), Some(""));
        assert_eq!(new_owner(&owner_changed("org.other", OWNER)), None);
        assert_eq!(new_owner(&from(":1.3", owner_changed(PORTAL, OWNER))), None);
    }

    #[test]
    fn tokens_are_path_elements_that_differ() {
        let (a, b) = (token(), token());
        assert_ne!(a, b);
        assert!(Value::path(&format!("/{a}")).is_some());
    }

    #[test]
    fn no_hotkeys_no_thread() {
        let hotkeys = start(&[], "/nonexistent".into());
        assert!(hotkeys.0.is_none());
        hotkeys.ready();
    }

    /// The next call to the stand-in bus, which must be `member`.
    fn expect(bus: &mut Connection, member: &str) -> Message {
        let call = bus.recv(WAIT).unwrap().unwrap_or_else(|| panic!("no {member}"));
        assert_eq!(call.member.as_deref(), Some(member));
        call
    }

    /// Answer a portal request named by its `handle_token`, with the answer ahead of the return.
    fn respond(bus: &mut Connection, call: &Message, code: u32, results: Value) {
        let token = call.body.last().and_then(|o| o.get("handle_token")).and_then(Value::as_str).unwrap();
        let handle = format!("{PORTAL_PATH}/request/1_9/{token}");
        bus.send(&from(OWNER, Message::signal(&handle, REQUEST, "Response", vec![Value::U32(code), results]))).unwrap();
        bus.send(&call.reply(vec![Value::Path(handle)])).unwrap();
    }

    /// Play the portal up to `BindShortcuts`, which is returned unanswered.
    fn open_session(bus: &mut Connection, session: &str) -> Message {
        let named = expect(bus, "GetNameOwner");
        bus.send(&named.reply(vec![s(OWNER)])).unwrap();
        let register = expect(bus, "Register");
        assert_eq!(register.interface.as_deref(), Some(REGISTRY));
        assert_eq!(register.body, [s(APP_ID), Value::dict([])]);
        // An older portal has no registry.
        bus.send(&register.reply_error("org.freedesktop.DBus.Error.UnknownInterface", "no")).unwrap();
        let create = expect(bus, "CreateSession");
        assert!(create.body[0].get("session_handle_token").is_some());
        respond(bus, &create, 0, Value::dict([("session_handle", s(session))]));
        let bind = expect(bus, "BindShortcuts");
        assert_eq!(bind.body[0], Value::Path(session.into()));
        assert_eq!(bind.body[2], s(""));
        bind
    }

    type Running = JoinHandle<Result<(), String>>;

    fn serve(socket: PathBuf, bindings: Vec<HotkeyBinding>) -> (Connection, Arc<Flags>, Running) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut bus = Connection::over(theirs);
        let flags = Arc::new(Flags::default());
        let shared = flags.clone();
        let service = Service { conn: Connection::over(ours), socket, bindings, owner: String::new(), entry_is_new: false };
        let thread = std::thread::spawn(move || service.run(&shared).map_err(|e| e.to_string()));
        for _ in 0..4 {
            let call = expect(&mut bus, "AddMatch");
            bus.send(&call.reply(vec![])).unwrap();
        }
        (bus, flags, thread)
    }

    /// The thread's whole life against a stand-in for the bus and the portal.
    #[test]
    fn a_press_reaches_the_daemon_and_stopping_closes_the_session() {
        let socket = std::env::temp_dir().join(format!("rust_lwpe_hotkeys_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let daemon = UnixListener::bind(&socket).unwrap();
        let bindings = vec![binding("pause", "CTRL+ALT+p"), binding("playlist:Night mix", "LOGO+n")];
        let (mut bus, flags, thread) = serve(socket.clone(), bindings.clone());

        let bind = open_session(&mut bus, "/session/a");
        assert_eq!(bind.body[1], shortcuts(&bindings, None));
        respond(&mut bus, &bind, 0, Value::dict([("shortcuts", bind.body[1].clone())]));

        // Not ours: another sender, another session, an id that was never bound.
        bus.send(&from(":1.66", activated("/session/a", "pause"))).unwrap();
        bus.send(&from(OWNER, activated("/session/b", "pause"))).unwrap();
        bus.send(&from(OWNER, activated("/session/a", "stop"))).unwrap();
        bus.send(&from(OWNER, activated("/session/a", "playlist:Night mix"))).unwrap();
        let (mut client, _) = daemon.accept().unwrap();
        let mut line = String::new();
        BufReader::new(client.try_clone().unwrap()).read_line(&mut line).unwrap();
        writeln!(client, "{{\"ok\":true}}").unwrap();
        assert_eq!(line, "playlist - Night mix\n");

        flags.stop.store(true, Ordering::Release);
        let close = expect(&mut bus, "Close");
        assert_eq!((close.path.as_deref(), close.interface.as_deref()), (Some("/session/a"), Some(SESSION)));
        assert!(!close.wants_reply());
        assert_eq!(thread.join().unwrap(), Ok(()));
        let _ = std::fs::remove_file(&socket);
    }

    #[test]
    fn a_restarted_portal_gets_the_hotkeys_again() {
        let (mut bus, flags, thread) = serve("/nonexistent".into(), vec![binding("next", "CTRL+n")]);
        let restart = |bus: &mut Connection| {
            bus.send(&owner_changed(PORTAL, "")).unwrap();
            bus.send(&owner_changed(PORTAL, OWNER)).unwrap();
        };
        // While its dialog is open: the call returned, the answer never comes.
        let bind = open_session(&mut bus, "/session/a");
        bus.send(&bind.reply(vec![Value::Path("/request/a".into())])).unwrap();
        restart(&mut bus);
        // While the hotkeys are held.
        let bind = open_session(&mut bus, "/session/b");
        respond(&mut bus, &bind, 0, Value::dict([("shortcuts", bind.body[1].clone())]));
        restart(&mut bus);
        let bind = open_session(&mut bus, "/session/c");
        respond(&mut bus, &bind, 0, Value::dict([("shortcuts", bind.body[1].clone())]));
        flags.stop.store(true, Ordering::Release);
        assert_eq!(expect(&mut bus, "Close").path.as_deref(), Some("/session/c"));
        let _ = thread.join().unwrap();
    }

    #[test]
    fn a_refused_or_ended_session_ends_the_thread() {
        let run = |answer: fn(&mut Connection, &Message)| {
            let (mut bus, _flags, thread) = serve("/nonexistent".into(), vec![binding("next", "CTRL+n")]);
            let bind = open_session(&mut bus, "/session/a");
            answer(&mut bus, &bind);
            assert_eq!(expect(&mut bus, "Close").path.as_deref(), Some("/session/a"));
            thread.join().unwrap().unwrap_err()
        };
        assert_eq!(run(|bus, bind| respond(bus, bind, 1, Value::dict([]))), "they were not allowed");
        assert_eq!(run(|bus, bind| respond(bus, bind, 2, Value::dict([]))), "BindShortcuts failed");
        let closed = run(|bus, bind| {
            respond(bus, bind, 0, Value::dict([]));
            bus.send(&from(OWNER, Message::signal("/session/a", SESSION, "Closed", vec![Value::dict([])]))).unwrap();
        });
        assert_eq!(closed, "the desktop ended the session");
    }

    #[test]
    fn a_late_portal_startup_attempts_activation_then_binds_when_owner_appears() {
        let (mut bus, flags, thread) = serve("/nonexistent".into(), vec![binding("next", "CTRL+n")]);
        let named = expect(&mut bus, "GetNameOwner");
        bus.send(&named.reply_error("org.freedesktop.DBus.Error.NameHasNoOwner", "no portal")).unwrap();
        let start = expect(&mut bus, "StartServiceByName");
        assert_eq!(start.body, [s(PORTAL), Value::U32(0)]);
        bus.send(&start.reply_error("org.freedesktop.DBus.Error.ServiceUnknown", "not activatable yet")).unwrap();
        bus.send(&owner_changed(PORTAL, OWNER)).unwrap();
        let bind = open_session(&mut bus, "/session/a");
        respond(&mut bus, &bind, 0, Value::dict([("shortcuts", bind.body[1].clone())]));
        flags.stop.store(true, Ordering::Release);
        assert_eq!(expect(&mut bus, "Close").path.as_deref(), Some("/session/a"));
        assert!(thread.join().unwrap().is_ok());
    }

    #[test]
    fn auto_activatable_portal_starts_immediately_on_first_lookup() {
        let (mut bus, flags, thread) = serve("/nonexistent".into(), vec![binding("next", "CTRL+n")]);
        let named = expect(&mut bus, "GetNameOwner");
        bus.send(&named.reply_error("org.freedesktop.DBus.Error.NameHasNoOwner", "not started")).unwrap();
        let start = expect(&mut bus, "StartServiceByName");
        bus.send(&start.reply(vec![Value::U32(1)])).unwrap();
        let bind = open_session(&mut bus, "/session/s");
        respond(&mut bus, &bind, 0, Value::dict([("shortcuts", bind.body[1].clone())]));
        flags.stop.store(true, Ordering::Release);
        assert_eq!(expect(&mut bus, "Close").path.as_deref(), Some("/session/s"));
        assert!(thread.join().unwrap().is_ok());
    }

    #[test]
    fn fatal_get_name_owner_error_propagates_instead_of_waiting() {
        let (mut bus, _flags, thread) = serve("/nonexistent".into(), vec![binding("next", "CTRL+n")]);
        let named = expect(&mut bus, "GetNameOwner");
        bus.send(&named.reply_error("org.freedesktop.DBus.Error.AccessDenied", "denied")).unwrap();
        assert_eq!(thread.join().unwrap().unwrap_err(), "org.freedesktop.DBus.Error.AccessDenied: denied");
    }
}
