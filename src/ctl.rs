//! Controller and daemon: library discovery, the control socket, and the commands
//! the CLI sends. The CLI process exits after each command.

use crate::audio::AudioInputSettings;
use crate::engine::{Engine, SplitChange};
use crate::render::{Align, Grade, Scaling};
use crate::scene::PostProcessing;
use crate::split::{EDIT_USAGE, Edit, Split};
use crate::tex::TextureResolution;
use crate::vk::{Msaa, R};
use crate::wl::{LayerLevel, WinState};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static TERM: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    fn setpriority(which: i32, who: u32, prio: i32) -> i32;
}

const PRIO_PROCESS: i32 = 0;
const BELOW_NORMAL_NICE: i32 = 10;

/// Wallpaper Engine's Process priority setting (`processpriority` in `config.json`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProcessPriority {
    /// Normal (`"normal"`): keep the nice value the process was launched with.
    #[default]
    Normal,
    /// Below normal (`"belownormal"`): lower scheduling priority to nice 10.
    BelowNormal,
}

fn parse_nice_from_stat(stat: &str) -> Option<i32> {
    let rest = stat.rsplit_once(')')?.1;
    // After ") ", field 3 (state) is index 0, so field 19 (nice) is index 16.
    rest.split_whitespace().nth(16)?.parse().ok()
}

fn should_lower_nice(current: Option<i32>, target: i32) -> bool {
    current.is_none_or(|c| c < target)
}

impl ProcessPriority {
    pub fn parse(v: Option<&Value>) -> Self {
        match v.and_then(Value::as_str) {
            Some("belownormal") => Self::BelowNormal,
            _ => Self::Normal,
        }
    }

    /// Target nice value for `setpriority(PRIO_PROCESS, 0, prio)`.
    /// `Normal` returns `None` so we never attempt to raise priority above launch (avoiding `EPERM`).
    pub fn nice_target(self) -> Option<i32> {
        match self {
            Self::Normal => None,
            Self::BelowNormal => Some(BELOW_NORMAL_NICE),
        }
    }

    pub fn apply(self) {
        let Some(prio) = self.nice_target() else { return };
        let current = std::fs::read_to_string("/proc/self/stat").ok().and_then(|s| parse_nice_from_stat(&s));
        if !should_lower_nice(current, prio) {
            return;
        }
        // On Linux `who = 0` targets the calling thread; calling this before spawning threads or helpers
        // ensures they inherit the nice value.
        if unsafe { setpriority(PRIO_PROCESS, 0, prio) } != 0 {
            eprintln!("rust-lwpe: warning: failed to set process priority to nice {prio}: {}", std::io::Error::last_os_error());
        }
    }
}

extern "C" fn on_term(_: i32) {
    TERM.store(true, Ordering::Relaxed);
}

fn catch_term() {
    unsafe {
        signal(2, on_term);
        signal(15, on_term);
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

/// Steam Workshop folder for Wallpaper Engine (app 431960).
pub fn workshop() -> Option<PathBuf> {
    workshop_from(std::env::var_os("RUST_LWPE_WORKSHOP").map(PathBuf::from), load_settings().wallpaper_engine.as_deref(), &home())
}

fn workshop_from(env: Option<PathBuf>, wallpaper_engine: Option<&Path>, home: &Path) -> Option<PathBuf> {
    if env.is_some() {
        return env;
    }
    if let Some(we) = wallpaper_engine {
        return Some(we.parent()?.parent()?.join("workshop/content/431960"));
    }
    [".local/share/Steam", ".var/app/com.valvesoftware.Steam/.local/share/Steam", ".steam/steam"]
        .iter()
        .map(|r| home.join(r).join("steamapps/workshop/content/431960"))
        .find(|p| p.is_dir())
}

/// Wallpaper Engine's own `assets/` folder (shared textures, materials, particles).
pub fn assets() -> Option<PathBuf> {
    assets_from(std::env::var_os("RUST_LWPE_ASSETS").map(PathBuf::from), load_settings().wallpaper_engine.as_deref(), workshop())
}

fn assets_from(env: Option<PathBuf>, wallpaper_engine: Option<&Path>, workshop: Option<PathBuf>) -> Option<PathBuf> {
    if env.is_some() {
        return env;
    }
    let p = match wallpaper_engine {
        Some(we) => we.join("assets"),
        None => workshop?.join("../../../common/wallpaper_engine/assets"),
    };
    p.is_dir().then_some(p)
}

fn socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("rust-lwpe.sock")
}

pub fn autostart_file() -> PathBuf {
    config_dir().with_file_name("autostart").join("rust-lwpe.desktop")
}

fn launcher() -> PathBuf {
    std::env::var_os("APPIMAGE").map(PathBuf::from).or_else(|| std::env::current_exe().ok()).unwrap_or_else(|| "rust-lwpe".into())
}

fn autostart_entry(exe: &Path) -> String {
    let q = exe.display().to_string().replace('\\', r"\\\\").replace('"', r#"\\""#).replace('`', r"\\`").replace('$', r"\\$");
    format!("[Desktop Entry]\nType=Application\nName=rust-lwpe\nComment=Wallpaper Engine daemon\nExec=\"{q}\" daemon\nNoDisplay=true\n")
}

fn refresh_autostart(file: &Path, exe: &Path) {
    if std::fs::read_to_string(file).is_ok_and(|cur| cur != autostart_entry(exe)) {
        let _ = std::fs::write(file, autostart_entry(exe));
    }
}

const APP_ENTRY_MARKER: &str = "X-Rust-Lwpe-Managed=true";

fn app_entry(exe: &Path) -> String {
    format!("{}{APP_ENTRY_MARKER}\n", autostart_entry(exe))
}

fn app_entry_path_from(xdg_data_home: Option<std::ffi::OsString>, home: &Path) -> PathBuf {
    let data = xdg_data_home
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".local/share"));
    data.join("applications").join(format!("{}.desktop", crate::hotkeys::APP_ID))
}

/// Write the hidden desktop entry that names the daemon to the desktop portals, which refuse an app
/// without one. Returns whether the file changed. Refuses symlinks and preserves unmanaged entries.
pub fn refresh_app_entry() -> std::io::Result<bool> {
    write_app_entry(&app_entry_path_from(std::env::var_os("XDG_DATA_HOME"), &home()), &launcher())
}

fn write_app_entry(file: &Path, exe: &Path) -> std::io::Result<bool> {
    use std::io::{Error, ErrorKind, Read, Write};
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let entry = app_entry(exe);
    let legacy = autostart_entry(exe);
    let dir = file.parent().ok_or_else(|| Error::new(ErrorKind::InvalidInput, "desktop entry path has no parent"))?;
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_symlink() => return Err(Error::new(ErrorKind::PermissionDenied, "refusing symlinked applications directory")),
        Ok(m) if !m.is_dir() => return Err(Error::new(ErrorKind::PermissionDenied, "applications path is not a directory")),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => std::fs::create_dir_all(dir)?,
        Err(e) => return Err(e),
    }
    match std::fs::symlink_metadata(file) {
        Ok(m) if m.file_type().is_symlink() => return Err(Error::new(ErrorKind::PermissionDenied, "refusing symlinked desktop entry")),
        Ok(m) if !m.file_type().is_file() => return Err(Error::new(ErrorKind::PermissionDenied, "desktop entry path is not a regular file")),
        Ok(_) => {
            let f = std::fs::File::open(file)?;
            let mut cur = String::new();
            f.take(8193).read_to_string(&mut cur)?;
            if cur == entry {
                return Ok(false);
            }
            if !cur.lines().any(|l| l == APP_ENTRY_MARKER) && cur != legacy {
                eprintln!("rust-lwpe: preserving user-managed {}", file.display());
                return Ok(false);
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".rust-lwpe.desktop.{}.{seq}.tmp", std::process::id()));
    let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    if let Err(e) = out.write_all(entry.as_bytes()).and_then(|()| out.sync_all()) {
        drop(out);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(out);
    if let Err(e) = std::fs::rename(&tmp, file) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(true)
}

pub fn autostart(arg: Option<&str>) -> R<()> {
    let file = autostart_file();
    match arg {
        Some("on") => {
            std::fs::create_dir_all(file.parent().unwrap())?;
            std::fs::write(&file, autostart_entry(&launcher()))?;
        }
        Some("off") => match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        },
        None => println!("{}", if file.exists() { "on" } else { "off" }),
        Some(a) => return Err(format!("autostart takes on or off, not {a:?}").into()),
    }
    Ok(())
}

fn state_file() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".local/state")).join("rust-lwpe/current")
}

fn screens_file() -> PathBuf {
    state_file().with_file_name("screens.json")
}

/// Monitor key -> playlist name, beside screens.json.
fn playlists_file() -> PathBuf {
    state_file().with_file_name("playlists.json")
}

fn try_save_screens(file: &Path, m: &HashMap<String, String>) -> Result<(), String> {
    let encoded = serde_json::to_vec(m).map_err(|e| format!("cannot encode {}: {e}", file.display()))?;
    crate::profile::write_bytes_atomic(file, &encoded, "screens")
        .map_err(|e| format!("cannot save {}: {e}", file.display()))
}

fn try_save_state(eng: &Engine) -> Result<(), String> {
    try_save_screens(&screens_file(), &eng.saved)?;
    try_save_screens(&playlists_file(), &eng.playlists)
}

fn save_state(eng: &Engine) {
    record_recent(&recent_file(), &screens_file(), &eng.saved);
    save_screens(&screens_file(), &eng.saved);
    save_screens(&playlists_file(), &eng.playlists);
}

/// Most wallpapers kept in recent.json.
pub const MAX_RECENT: usize = 10;
/// Largest recent.json read.
const MAX_RECENT_BYTES: usize = 4096;

/// The last wallpapers shown, newest first, beside screens.json.
fn recent_file() -> PathBuf {
    state_file().with_file_name("recent.json")
}

/// Whether `play <id>` can bring the wallpaper back: [`resolve`] takes Workshop ids by number only,
/// and a wallpaper played from another folder is saved under its folder name.
pub fn valid_workshop_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())
}

/// The first [`MAX_RECENT`] different valid ids.
fn recent_list<'a>(ids: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        if out.len() == MAX_RECENT {
            break;
        }
        if valid_workshop_id(id) && !out.iter().any(|o| o == id) {
            out.push(id.to_string());
        }
    }
    out
}

fn load_recent_from(file: &Path) -> Vec<String> {
    let saved = crate::profile::read_bounded(file, MAX_RECENT_BYTES).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    recent_list(saved.as_ref().and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str))
}

pub fn load_recent() -> Vec<String> {
    load_recent_from(&recent_file())
}

/// Put the wallpapers that `next` changes in the saved `screens` file at the top of `recent`, each
/// followed by the one it replaces.
fn record_recent(recent: &Path, screens: &Path, next: &HashMap<String, String>) {
    let before: HashMap<String, String> = std::fs::read(screens).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let mut changed: Vec<&String> = next.keys().filter(|k| before.get(*k) != next.get(*k)).collect();
    if changed.is_empty() {
        return;
    }
    changed.sort();
    let old = load_recent_from(recent);
    let shown = changed.iter().filter_map(|k| next.get(*k)).chain(changed.iter().filter_map(|k| before.get(*k)));
    let list = recent_list(shown.chain(&old).map(String::as_str));
    if list != old {
        let _ = crate::profile::write_bytes_atomic(recent, &serde_json::to_vec(&list).unwrap_or_default(), "recent");
    }
}

pub fn clear_recent() {
    let _ = std::fs::remove_file(recent_file());
}

/// Monitor key -> wallpaper id. Without screens.json, the old `current` wallpaper becomes the first screen's.
pub fn load_screens(file: &Path, current: &Path, first_key: Option<&str>) -> HashMap<String, String> {
    if let Ok(b) = std::fs::read(file) {
        return serde_json::from_slice(&b).unwrap_or_default();
    }
    let mut m = HashMap::new();
    if let (Some(k), Ok(id)) = (first_key, std::fs::read_to_string(current))
        && !id.trim().is_empty()
    {
        m.insert(k.to_string(), id.trim().to_string());
        save_screens(file, &m);
    }
    m
}

pub fn save_screens(file: &Path, m: &HashMap<String, String>) {
    let _ = std::fs::create_dir_all(file.parent().unwrap_or(file));
    let _ = std::fs::write(file, serde_json::to_vec(m).unwrap_or_default());
}

pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("rust-lwpe")
}

/// Maximum number of application rules loaded from `settings.json`.
pub const MAX_APPLICATION_RULES: usize = 64;
/// Maximum byte length of an application rule's `app` pattern.
pub const MAX_APPLICATION_RULE_APP_LEN: usize = 256;
/// Maximum byte length of the `file` a `load*` application rule names.
pub const MAX_APPLICATION_RULE_FILE_LEN: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppCondition {
    Running,
    Focused,
    Maximized,
    Fullscreen,
    Audio,
}

impl AppCondition {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "running" => Some(Self::Running),
            "focused" => Some(Self::Focused),
            "maximized" => Some(Self::Maximized),
            "fullscreen" => Some(Self::Fullscreen),
            "audio" => Some(Self::Audio),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Focused => "focused",
            Self::Maximized => "maximized",
            Self::Fullscreen => "fullscreen",
            Self::Audio => "audio",
        }
    }
}

/// What a `load*` application rule shows while it matches.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum LoadTarget {
    /// A Workshop id or a wallpaper folder.
    Wallpaper(String),
    Playlist(String),
    Profile(String),
}

impl std::fmt::Display for LoadTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Wallpaper(file) => write!(f, "wallpaper {file}"),
            Self::Playlist(name) => write!(f, "playlist {name}"),
            Self::Profile(name) => write!(f, "profile {name}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleAction {
    Playback(Action),
    Load(LoadTarget),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplicationRule {
    pub app: String,
    pub condition: AppCondition,
    pub action: RuleAction,
}

pub fn sanitize_app_name(raw: &str) -> Option<String> {
    let s = raw.trim();
    (!s.is_empty() && s.len() <= MAX_APPLICATION_RULE_APP_LEN && !s.chars().any(char::is_control)).then(|| s.to_string())
}

pub fn app_matches(pattern: &str, app_id: &str) -> bool {
    let Some(p) = sanitize_app_name(pattern) else { return false };
    let id = app_id.trim();
    !id.is_empty() && id.to_lowercase().contains(&p.to_lowercase())
}

/// A rule's `action`, with the `file` that the `load*` actions need. None when either is invalid.
fn parse_rule_action(rule: &serde_json::Map<String, Value>) -> Option<RuleAction> {
    let action = rule.get("action");
    if let Some(a) = parse_action(action) {
        return Some(RuleAction::Playback(a));
    }
    let file = rule.get("file")?.as_str()?;
    if file.trim().is_empty() || file.len() > MAX_APPLICATION_RULE_FILE_LEN || file.chars().any(char::is_control) {
        return None;
    }
    let target = match action?.as_str()? {
        "loadwallpaper" => LoadTarget::Wallpaper(file.to_string()),
        "loadplaylist" if crate::playlist::valid_name(file) => LoadTarget::Playlist(file.to_string()),
        "loadprofile" if crate::profile::valid_name(file) => LoadTarget::Profile(file.to_string()),
        _ => return None,
    };
    Some(RuleAction::Load(target))
}

pub fn parse_application_rules(v: Option<&Value>) -> Vec<ApplicationRule> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in arr {
        if out.len() >= MAX_APPLICATION_RULES {
            break;
        }
        let Some(obj) = entry.as_object() else { continue };
        let Some(app) = obj.get("app").and_then(Value::as_str).and_then(sanitize_app_name) else { continue };
        let Some(condition) = obj.get("condition").and_then(Value::as_str).and_then(AppCondition::parse) else { continue };
        let Some(action) = parse_rule_action(obj) else { continue };
        out.push(ApplicationRule { app, condition, action });
    }
    out
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub fix_for_kde: bool,
    pub override_wallpaper: bool,
    pub fps: f32,
    pub output: Option<String>,
    pub discrete_gpu: bool,
    pub wallpaper_engine: Option<PathBuf>,
    pub muted: bool,
    pub audio_output_device: Option<String>,
    pub rules: Rules,
    pub application_rules: Vec<ApplicationRule>,
    pub displays: Value,
    pub playback_each: bool,
    pub post_processing: PostProcessing,
    pub resolution: TextureResolution,
    pub msaa: Msaa,
    pub shadows: crate::scene::ShadowQuality,
    pub pcss: bool,
    pub ssao: crate::scene::SsaoQuality,
    pub volumetrics: crate::scene::VolumetricsQuality,
    pub reflection: bool,
    pub process_priority: ProcessPriority,
    pub media_blocklist: Vec<String>,
    pub audio_input: AudioInputSettings,
    pub pause_vram: bool,
    pub show_tray_icon: bool,
    pub hotkeys: Vec<crate::hotkeys::HotkeyBinding>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Switch {
    Toggle,
    On,
    Off,
}

impl Switch {
    pub fn parse(arg: Option<&str>) -> Option<Self> {
        match arg {
            None | Some("toggle") => Some(Self::Toggle),
            Some("on") => Some(Self::On),
            Some("off") => Some(Self::Off),
            _ => None,
        }
    }

    pub fn apply(self, current: bool) -> bool {
        match self {
            Self::Toggle => !current,
            Self::On => true,
            Self::Off => false,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Toggle => "toggle",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Action {
    Run,
    Mute,
    Pause,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rules {
    pub focused: Action,
    pub maximized: Action,
    pub fullscreen: Action,
    pub audio: Action,
    pub battery: Action,
    pub sleep: Action,
}

impl Default for Rules {
    fn default() -> Self {
        Self { focused: Action::Run, maximized: Action::Pause, fullscreen: Action::Stop, audio: Action::Mute, battery: Action::Run, sleep: Action::Stop }
    }
}

fn parse_action(v: Option<&Value>) -> Option<Action> {
    match v?.as_str()? {
        "play" => Some(Action::Run),
        "mute" => Some(Action::Mute),
        "pause" => Some(Action::Pause),
        "stop" => Some(Action::Stop),
        _ => None,
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self { fix_for_kde: false, override_wallpaper: true, fps: 30.0, output: None, discrete_gpu: false, wallpaper_engine: None, muted: true, audio_output_device: None, rules: Rules::default(), application_rules: Vec::new(), displays: Value::Null, playback_each: true, post_processing: PostProcessing::default(), resolution: TextureResolution::default(), msaa: Msaa::default(), shadows: crate::scene::ShadowQuality::default(), pcss: false, ssao: crate::scene::SsaoQuality::default(), volumetrics: crate::scene::VolumetricsQuality::default(), reflection: true, process_priority: ProcessPriority::default(), media_blocklist: Vec::new(), audio_input: AudioInputSettings::default(), pause_vram: false, show_tray_icon: true, hotkeys: Vec::new() }
    }
}

pub fn parse_media_blocklist(v: Option<&Value>) -> Vec<String> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    crate::media::normalize_blocklist(arr.iter().filter_map(Value::as_str))
}

impl Settings {
    pub fn layer_level(&self) -> LayerLevel {
        match (self.fix_for_kde, self.override_wallpaper) {
            (true, _) => LayerLevel::Bottom,
            (false, true) => LayerLevel::Above,
            (false, false) => LayerLevel::Background,
        }
    }
}

/// A running Linux process discovered from `/proc` for `AppCondition::Running` rules.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RunningProcess {
    pub comm: String,
    pub exe: Option<String>,
}

impl RunningProcess {
    pub fn matches(&self, pattern: &str) -> bool {
        app_matches(pattern, &self.comm) || self.exe.as_deref().is_some_and(|e| app_matches(pattern, e))
    }
}

pub fn has_running_rule(app_rules: &[ApplicationRule]) -> bool {
    app_rules.iter().any(|r| r.condition == AppCondition::Running)
}

const PF_KTHREAD: u64 = 0x0020_0000;

/// Parse `(<comm>) <state> <ppid> ... <flags>` from a Linux `/proc/<pid>/stat` line.
fn parse_proc_stat(stat: &str) -> Option<(&str, char, u32, u64)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = &stat[open + 1..close];
    let mut fields = stat[close + 1..].split_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid: u32 = fields.next()?.parse().ok()?;
    // After ") ", field 3 (state) is index 0, field 4 (ppid) is index 1, so field 9 (flags) is 4 skips after ppid.
    let flags: u64 = fields.nth(4)?.parse().ok()?;
    Some((comm, state, ppid, flags))
}

fn exe_basename(target: &Path) -> Option<String> {
    let raw = target.to_str()?;
    let trimmed = raw.strip_suffix(" (deleted)").unwrap_or(raw);
    let name = Path::new(trimmed).file_name()?.to_str()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// Collect `root_pid` and all of its live descendants via `/proc/<pid>/task/*/children`, so the
/// daemon never triggers `running` rules on itself or its own helpers (`ffmpeg`, `rust-lwpe-web`, ...).
fn own_process_tree(root_pid: u32) -> HashSet<u32> {
    let mut seen = HashSet::new();
    let mut stack = vec![root_pid];
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        for task in std::fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten() {
            if let Ok(children) = std::fs::read_to_string(task.path().join("children")) {
                for child in children.split_whitespace().filter_map(|s| s.parse::<u32>().ok()) {
                    if !seen.contains(&child) {
                        stack.push(child);
                    }
                }
            }
        }
    }
    seen
}

fn scan_running_processes_in(
    proc_root: &Path,
    exclude_pids: &HashSet<u32>,
    exclude_ppid: Option<u32>,
    app_rules: &[ApplicationRule],
) -> Vec<RunningProcess> {
    let patterns: Vec<String> = app_rules
        .iter()
        .filter(|r| r.condition == AppCondition::Running)
        .filter_map(|r| sanitize_app_name(&r.app))
        .map(|s| s.to_lowercase())
        .collect();
    if patterns.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in std::fs::read_dir(proc_root).into_iter().flatten().flatten() {
        let fname = entry.file_name();
        let Some(pid_str) = fname.to_str() else { continue };
        if pid_str.is_empty() || !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = pid_str.parse::<u32>() else { continue };
        if exclude_pids.contains(&pid) {
            continue;
        }
        let dir = entry.path();
        let Ok(stat) = std::fs::read_to_string(dir.join("stat")) else { continue };
        let Some((stat_comm, state, ppid, flags)) = parse_proc_stat(&stat) else { continue };
        if matches!(state, 'Z' | 'X' | 'x' | 'I') || (flags & PF_KTHREAD) != 0 {
            continue;
        }
        if exclude_ppid.is_some_and(|p| ppid == p) {
            continue;
        }
        let comm = std::fs::read_to_string(dir.join("comm"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| stat_comm.trim().to_string());
        let exe = std::fs::read_link(dir.join("exe")).ok().and_then(|p| exe_basename(&p));
        if comm.is_empty() && exe.is_none() {
            continue;
        }
        let comm_lc = comm.to_lowercase();
        let exe_lc = exe.as_deref().map(str::to_lowercase);
        let matches_any = patterns.iter().any(|p| {
            (!comm_lc.is_empty() && comm_lc.contains(p)) || exe_lc.as_deref().is_some_and(|e| e.contains(p))
        });
        if !matches_any {
            continue;
        }
        let proc = RunningProcess { comm, exe };
        if seen.insert(proc.clone()) {
            out.push(proc);
        }
    }
    out
}

pub fn poll_running_processes(app_rules: &[ApplicationRule]) -> Vec<RunningProcess> {
    if !has_running_rule(app_rules) {
        return Vec::new();
    }
    let pid = std::process::id();
    scan_running_processes_in(Path::new("/proc"), &own_process_tree(pid), Some(pid), app_rules)
}

/// The playback action of the first rule for `condition` that matches `app`. `load*` rules are skipped.
pub fn playback_rule(app_rules: &[ApplicationRule], condition: AppCondition, app: &str) -> Option<Action> {
    app_rules.iter().find_map(|r| match r.action {
        RuleAction::Playback(a) if r.condition == condition && app_matches(&r.app, app) => Some(a),
        _ => None,
    })
}

/// The playback action of the first `"running"` rule that matches `proc` (by `comm` or `exe` basename).
fn playback_rule_proc(app_rules: &[ApplicationRule], proc: &RunningProcess) -> Option<Action> {
    app_rules.iter().find_map(|r| match r.action {
        RuleAction::Playback(a) if r.condition == AppCondition::Running && proc.matches(&r.app) => Some(a),
        _ => None,
    })
}

/// The first `load*` rule, in list order, that a window or an app playing audio meets.
///
/// `load*` rules choose what is shown and playback rules choose whether it runs, so neither hides
/// the other: a `load*` rule does not exempt a window from the global maximized or fullscreen rule,
/// and a wallpaper that a rule loaded is still muted, paused or stopped. As with playback rules,
/// maximized and fullscreen windows match while unfocused.
#[cfg(test)]
pub fn matching_load_rule<'r, 'a>(
    app_rules: &'r [ApplicationRule],
    windows: impl IntoIterator<Item = (&'a str, WinState)>,
    audio_apps: &[String],
) -> Option<&'r LoadTarget> {
    matching_load_rule_with_procs(app_rules, windows, audio_apps, &[])
}

/// [`matching_load_rule`], also matching non-window running processes for `"running"` rules.
pub fn matching_load_rule_with_procs<'r, 'a>(
    app_rules: &'r [ApplicationRule],
    windows: impl IntoIterator<Item = (&'a str, WinState)>,
    audio_apps: &[String],
    running_procs: &[RunningProcess],
) -> Option<&'r LoadTarget> {
    let first = |app: &str, meets: &dyn Fn(AppCondition) -> bool| {
        app_rules.iter().position(|r| matches!(r.action, RuleAction::Load(_)) && meets(r.condition) && app_matches(&r.app, app))
    };
    let on_window = windows.into_iter().filter_map(|(app_id, state)| {
        first(app_id, &|c| match c {
            AppCondition::Running => true,
            AppCondition::Focused => state.focused,
            AppCondition::Maximized => state.maximized,
            AppCondition::Fullscreen => state.fullscreen,
            AppCondition::Audio => false,
        })
    });
    let on_audio = audio_apps.iter().filter_map(|name| first(name, &|c| c == AppCondition::Audio));
    let on_proc = running_procs.iter().filter_map(|proc| {
        app_rules.iter().position(|r| matches!(r.action, RuleAction::Load(_)) && r.condition == AppCondition::Running && proc.matches(&r.app))
    });
    match &app_rules[on_window.chain(on_audio).chain(on_proc).min()?].action {
        RuleAction::Load(target) => Some(target),
        RuleAction::Playback(_) => None,
    }
}

/// Resolve the effective playback action for a set of mapped windows and system states.
///
/// Precedence:
/// - For each window, `state` carries raw protocol flags (`focused`, `maximized`, `fullscreen`).
///   - `focused` applies when `state.focused`; the first matching `application_rules` entry overrides `rules.focused`.
///   - `maximized` and `fullscreen` match the first applicable `application_rules` entry whenever the raw
///     flag is set (even if unfocused). Without a matching application rule, global `rules.maximized` and
///     `rules.fullscreen` only apply while `state.focused` is true.
/// - The first matching `"running"` rule for each window or headless running process adds its action on top.
/// - The first matching `"audio"` rule for each name in `audio_apps` adds its action on top, whether
///   or not that app has a window. Like `"running"`, it never lowers another result. `"play"` exempts the
///   app from the global `audio` rule earlier: `loud` does not count its streams (`sound::Listener`).
/// - System-wide rules (`audio`, `battery`, `sleep`) fold in with `Action::max`.
/// - Across all windows and conditions, the strongest action wins (`Run < Mute < Pause < Stop`).
/// - `load*` rules play no part here; see [`matching_load_rule`].
#[cfg(test)]
pub fn action_with_apps<'a>(
    rules: Rules,
    app_rules: &[ApplicationRule],
    windows: impl IntoIterator<Item = (&'a str, WinState)>,
    loud: Option<bool>,
    battery: bool,
    asleep: bool,
) -> Action {
    action_with_apps_and_audio(rules, app_rules, windows, &[], loud, battery, asleep)
}

/// [`action_with_apps`], with the names of the apps playing audio for `"audio"` rules.
#[cfg(test)]
pub fn action_with_apps_and_audio<'a>(
    rules: Rules,
    app_rules: &[ApplicationRule],
    windows: impl IntoIterator<Item = (&'a str, WinState)>,
    audio_apps: &[String],
    loud: Option<bool>,
    battery: bool,
    asleep: bool,
) -> Action {
    action_with_apps_audio_and_procs(rules, app_rules, windows, audio_apps, &[], loud, battery, asleep)
}

/// [`action_with_apps`], with audio stream names (`"audio"`) and running processes (`"running"`).
#[allow(clippy::too_many_arguments)]
pub fn action_with_apps_audio_and_procs<'a>(
    rules: Rules,
    app_rules: &[ApplicationRule],
    windows: impl IntoIterator<Item = (&'a str, WinState)>,
    audio_apps: &[String],
    running_procs: &[RunningProcess],
    loud: Option<bool>,
    battery: bool,
    asleep: bool,
) -> Action {
    let audio = match loud {
        Some(true) => rules.audio,
        None if rules.audio == Action::Mute => Action::Mute,
        _ => Action::Run,
    };
    let mut best = [(battery, rules.battery), (asleep, rules.sleep)].into_iter().filter(|w| w.0).map(|w| w.1).fold(audio, Action::max);
    for (app_id, state) in windows {
        let mut win_action = Action::Run;
        let conditions = [
            (AppCondition::Focused, state.focused, state.focused, rules.focused),
            (AppCondition::Maximized, state.maximized, state.focused, rules.maximized),
            (AppCondition::Fullscreen, state.fullscreen, state.focused, rules.fullscreen),
        ];
        for (cond, on, global_on, default) in conditions {
            if !on {
                continue;
            }
            let a = match playback_rule(app_rules, cond, app_id) {
                Some(a) => a,
                None if global_on => default,
                None => Action::Run,
            };
            win_action = win_action.max(a);
        }
        if let Some(a) = playback_rule(app_rules, AppCondition::Running, app_id) {
            win_action = win_action.max(a);
        }
        best = best.max(win_action);
    }
    for proc in running_procs {
        if let Some(a) = playback_rule_proc(app_rules, proc) {
            best = best.max(a);
        }
    }
    for name in audio_apps {
        if let Some(a) = playback_rule(app_rules, AppCondition::Audio, name) {
            best = best.max(a);
        }
    }
    best
}

#[cfg(test)]
pub fn action(rules: Rules, window: WinState, loud: Option<bool>, battery: bool, asleep: bool) -> Action {
    action_with_apps(rules, &[], [("", window)], loud, battery, asleep)
}

pub fn on_battery(power_supply: &Path) -> bool {
    let read = |p: PathBuf| std::fs::read_to_string(p).unwrap_or_default();
    let mains: Vec<String> = std::fs::read_dir(power_supply).into_iter().flatten().flatten().filter(|e| read(e.path().join("type")).trim() == "Mains").map(|e| read(e.path().join("online"))).collect();
    !mains.is_empty() && mains.iter().all(|o| o.trim() == "0")
}

const DPMS_TIMEOUT: Duration = Duration::from_millis(200);
const DPMS_MAX_BYTES: usize = 256 * 1024;

pub fn parse_hypr_dpms(json: &str) -> Option<HashMap<String, bool>> {
    let arr = serde_json::from_str::<Value>(json).ok()?.as_array()?.clone();
    let mut out = HashMap::new();
    for e in &arr {
        if let (Some(name), Some(on)) = (e.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()), e.get("dpmsStatus").and_then(Value::as_bool)) {
            out.insert(name.to_string(), !on);
        }
    }
    if !arr.is_empty() && out.is_empty() {
        return None;
    }
    Some(out)
}

pub fn parse_sway_dpms(json: &[u8]) -> Option<HashMap<String, bool>> {
    let arr = serde_json::from_slice::<Value>(json).ok()?.as_array()?.clone();
    let mut out = HashMap::new();
    for e in &arr {
        let on = e.get("dpms").and_then(Value::as_bool).or_else(|| e.get("power").and_then(Value::as_bool));
        if let (Some(name), Some(on)) = (e.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()), on) {
            out.insert(name.to_string(), !on);
        }
    }
    if !arr.is_empty() && out.is_empty() {
        return None;
    }
    Some(out)
}

fn read_bounded(s: &mut UnixStream, deadline: std::time::Instant, limit: usize, exact: bool) -> Option<Vec<u8>> {
    let cap = if exact { limit } else { limit.checked_add(1)? };
    let mut buf = Vec::with_capacity(cap.min(8192));
    let mut chunk = [0u8; 8192];
    while buf.len() < cap {
        let left = deadline.checked_duration_since(std::time::Instant::now())?;
        s.set_read_timeout(Some(left)).ok()?;
        let want = (cap - buf.len()).min(chunk.len());
        match s.read(&mut chunk[..want]) {
            Ok(0) => {
                return (!exact).then_some(buf);
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    if exact || buf.len() <= limit { Some(buf) } else { None }
}

pub fn query_hypr_dpms(sock: &Path) -> Option<HashMap<String, bool>> {
    let deadline = std::time::Instant::now() + DPMS_TIMEOUT;
    let mut s = UnixStream::connect(sock).ok()?;
    s.set_write_timeout(Some(deadline.checked_duration_since(std::time::Instant::now())?)).ok()?;
    s.write_all(b"j/monitors").ok()?;
    s.flush().ok()?;
    let buf = read_bounded(&mut s, deadline, DPMS_MAX_BYTES, false)?;
    parse_hypr_dpms(std::str::from_utf8(&buf).ok()?)
}

pub fn query_sway_dpms(sock: &Path) -> Option<HashMap<String, bool>> {
    let deadline = std::time::Instant::now() + DPMS_TIMEOUT;
    let mut s = UnixStream::connect(sock).ok()?;
    s.set_write_timeout(Some(deadline.checked_duration_since(std::time::Instant::now())?)).ok()?;
    let mut req = [0u8; 14];
    req[..6].copy_from_slice(b"i3-ipc");
    req[6..10].copy_from_slice(&0u32.to_ne_bytes());
    req[10..14].copy_from_slice(&3u32.to_ne_bytes());
    s.write_all(&req).ok()?;
    s.flush().ok()?;
    let hdr = read_bounded(&mut s, deadline, 14, true)?;
    if &hdr[..6] != b"i3-ipc" || u32::from_ne_bytes(hdr[10..14].try_into().ok()?) != 3 {
        return None;
    }
    let len = u32::from_ne_bytes(hdr[6..10].try_into().ok()?) as usize;
    if len > DPMS_MAX_BYTES {
        return None;
    }
    let body = read_bounded(&mut s, deadline, len, true)?;
    parse_sway_dpms(&body)
}

pub fn drm_asleep_state(drm: &Path, name: &str) -> Option<bool> {
    let mut states = Vec::new();
    for e in std::fs::read_dir(drm).into_iter().flatten().flatten() {
        let fname = e.file_name();
        let Some(s) = fname.to_str() else { continue };
        let Some(rest) = s.strip_prefix("card") else { continue };
        let Some((card, conn)) = rest.split_once('-') else { continue };
        if card.is_empty() || !card.bytes().all(|b| b.is_ascii_digit()) || conn != name {
            continue;
        }
        let p = e.path();
        if let Ok(st) = std::fs::read_to_string(p.join("status"))
            && st.trim() != "connected"
        {
            continue;
        }
        states.push(std::fs::read_to_string(p.join("dpms")).unwrap_or_default().trim().to_string());
    }
    (!states.is_empty()).then(|| states.iter().all(|s| matches!(s.as_str(), "Standby" | "Suspend" | "Off")))
}

pub fn drm_asleep(drm: &Path, name: &str) -> bool {
    drm_asleep_state(drm, name).unwrap_or(false)
}

fn hypr_socket_path(xdg: &Path, sig: &str) -> Option<PathBuf> {
    if sig.is_empty() || sig == "." || sig == ".." || sig.contains(['/', '\\', '\0']) {
        return None;
    }
    Some(xdg.join("hypr").join(sig).join(".socket.sock"))
}

pub fn poll_asleep_outputs(names: &[&str]) -> Option<HashMap<String, bool>> {
    let mut tried_ipc = false;
    if let (Some(xdg), Some(sig)) = (std::env::var_os("XDG_RUNTIME_DIR"), std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok())
        && let Some(sock) = hypr_socket_path(Path::new(&xdg), &sig)
        && sock.exists()
    {
        tried_ipc = true;
        if let Some(map) = query_hypr_dpms(&sock) {
            return Some(map);
        }
    } else if let Some(sock) = std::env::var_os("SWAYSOCK")
        && Path::new(&sock).exists()
    {
        tried_ipc = true;
        if let Some(map) = query_sway_dpms(Path::new(&sock)) {
            return Some(map);
        }
    }
    let drm = Path::new("/sys/class/drm");
    let mut out = HashMap::new();
    let mut matched = false;
    for &n in names {
        if let Some(asleep) = drm_asleep_state(drm, n) {
            matched = true;
            if asleep {
                out.insert(n.to_string(), true);
            }
        }
    }
    if tried_ipc && !matched { None } else { Some(out) }
}

pub fn load_settings_from(path: &Path) -> Settings {
    let Ok(bytes) = std::fs::read(path) else {
        return Settings::default();
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return Settings::default();
    };
    Settings {
        fix_for_kde: v.get("fix_for_kde").and_then(Value::as_bool).unwrap_or(false),
        override_wallpaper: v.get("override_wallpaper").and_then(Value::as_bool).unwrap_or(true),
        fps: v.get("fps").and_then(Value::as_f64).map(|x| (x as f32).clamp(1.0, 240.0)).unwrap_or(30.0),
        output: v.get("output").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        discrete_gpu: v.get("discrete_gpu").and_then(Value::as_bool).unwrap_or(false),
        wallpaper_engine: v.get("wallpaper_engine").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(PathBuf::from),
        muted: v.get("muted").and_then(Value::as_bool).unwrap_or(true),
        audio_output_device: v.get("audio_output_device").and_then(Value::as_str).and_then(crate::sound::parse_output_device),
        displays: v.get("displays").cloned().unwrap_or(Value::Null),
        playback_each: v.get("playback_screens").and_then(Value::as_str) != Some("all"),
        post_processing: PostProcessing::parse(v.get("post_processing")),
        resolution: TextureResolution::parse(v.get("resolution")),
        msaa: Msaa::parse(v.get("msaa")),
        shadows: crate::scene::ShadowQuality::parse(v.get("shadows")),
        pcss: v.get("pcss").and_then(Value::as_bool).unwrap_or(false),
        ssao: crate::scene::SsaoQuality::parse(v.get("ssao")),
        volumetrics: crate::scene::VolumetricsQuality::parse(v.get("volumetrics")),
        reflection: v.get("reflection").and_then(Value::as_bool).unwrap_or(true),
        process_priority: ProcessPriority::parse(v.get("process_priority")),
        media_blocklist: parse_media_blocklist(v.get("media_blocklist")),
        audio_input: AudioInputSettings::parse(v.get("audioinputdevice"), v.get("audioinputvolume"), v.get("audioinputthreshold")),
        pause_vram: v.get("pause_vram").and_then(Value::as_bool).unwrap_or(false),
        show_tray_icon: v.get("show_tray_icon").and_then(Value::as_bool).unwrap_or(true),
        hotkeys: crate::hotkeys::parse(v.get("hotkeys")),
        application_rules: parse_application_rules(v.get("application_rules")),
        rules: {
            let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(true);
            let play = if flag("mute_fullscreen") { Action::Mute } else { Action::Run };
            let old_fullscreen = match v.get("fullscreen").and_then(Value::as_str) {
                Some("play") => Some(play),
                Some("pause") => Some(Action::Pause),
                Some("stop") => Some(Action::Stop),
                _ if v.get("pause_fullscreen") == Some(&Value::Bool(false)) => Some(play),
                _ => None,
            };
            let d = Rules::default();
            Rules {
                focused: parse_action(v.get("playback_focused")).unwrap_or(d.focused),
                maximized: parse_action(v.get("playback_maximized")).unwrap_or(d.maximized),
                fullscreen: parse_action(v.get("playback_fullscreen")).or(old_fullscreen).unwrap_or(d.fullscreen),
                audio: parse_action(v.get("playback_audio")).unwrap_or(if flag("auto_mute") { d.audio } else { Action::Run }),
                battery: parse_action(v.get("playback_battery")).unwrap_or(d.battery),
                sleep: parse_action(v.get("playback_sleep")).unwrap_or(d.sleep),
            }
        },
    }
}

pub fn load_settings() -> Settings {
    load_settings_from(&config_dir().join("settings.json"))
}

pub fn wallpaper_props_path(id: &str) -> PathBuf {
    config_dir().join("wallpapers").join(format!("{id}.json"))
}

pub fn wallpaper_props_file(dir: &Path) -> Option<PathBuf> {
    let id = dir.file_name()?.to_str()?;
    let p = wallpaper_props_path(id);
    p.is_file().then_some(p)
}

pub fn load_wallpaper_props(dir: &Path) -> HashMap<String, Value> {
    let saved = wallpaper_props_file(dir).and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    wallpaper_props_with(dir, saved)
}

/// [`load_wallpaper_props`], with `saved` in place of the wallpaper's own options file.
pub fn wallpaper_props_with(dir: &Path, saved: Option<Value>) -> HashMap<String, Value> {
    let mut out: HashMap<String, Value> = preset(dir)
        .map(|(_, p)| p.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| match v.as_str().map(|f| dir.join(f)).filter(|f| f.is_file()) {
            Some(f) => (k, Value::from(f.to_string_lossy().trim_start_matches('/'))),
            None => (k, v),
        }))
        .into_iter()
        .flatten()
        .collect();
    if let Some(Value::Object(map)) = saved {
        out.extend(map);
    }
    out
}

pub fn volume(props: &HashMap<String, Value>) -> f32 {
    (props.get("_volume").and_then(Value::as_f64).unwrap_or(50.0) as f32 / 100.0).clamp(0.0, 1.0)
}

pub fn custom_sound(props: &HashMap<String, Value>) -> Option<PathBuf> {
    props.get("_sound").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from).filter(|p| p.is_file())
}

pub fn rate(props: &HashMap<String, Value>) -> f32 {
    (props.get("_rate").and_then(Value::as_f64).unwrap_or(100.0) as f32 / 100.0).clamp(0.1, 2.0)
}

pub fn mouse(props: &HashMap<String, Value>) -> bool {
    props.get("_mouse").and_then(Value::as_bool).unwrap_or(true)
}

pub fn audio(props: &HashMap<String, Value>) -> bool {
    props.get("_audio").and_then(Value::as_bool).unwrap_or(true)
}

pub fn scaling(props: &HashMap<String, Value>) -> (Scaling, bool, Align) {
    let mode = match props.get("_scaling").and_then(Value::as_str) {
        Some("fit") => Scaling::Fit,
        Some("stretch") => Scaling::Stretch,
        Some("center") => Scaling::Center,
        Some("free") => Scaling::Free,
        _ => Scaling::Fill,
    };
    let pct = |k: &str, max: f64, d: f32| props.get(k).and_then(Value::as_f64).map_or(d, |v| (v.clamp(0.0, max) / 100.0) as f32);
    let align = Align { pos: pct("_position", 100.0, 0.5), x: pct("_x", 100.0, 0.5), y: pct("_y", 100.0, 0.5), zoom: pct("_zoom", 200.0, 1.0) };
    (mode, props.get("_bars").and_then(Value::as_str) == Some("edge"), align)
}

pub fn grade(props: &HashMap<String, Value>, assets: Option<&Path>) -> Grade {
    let pct = |k: &str, d: f64| props.get(k).and_then(Value::as_f64).unwrap_or(d).clamp(0.0, 100.0) as f32;
    let on = |k: &str| props.get(k).and_then(Value::as_bool).unwrap_or(false);
    let color = on("_color").then(|| {
        let brightness = pct("_brightness", 50.0) / 50.0;
        let contrast = pct("_contrast", 50.0) / 50.0;
        let saturation = pct("_saturation", 50.0) / 50.0;
        [brightness * brightness, contrast.sqrt(), saturation.sqrt(), pct("_hue", 50.0) / 100.0 - 0.5]
    });
    let lut = props
        .get("_filter")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .and_then(|s| Some(assets?.join("materials/lut").join(format!("{s}.tex"))))
        .filter(|p| p.is_file())
        .map(|p| (p, pct("_filter_amount", 100.0) / 100.0));
    Grade { flip: on("_flip"), color, lut }
}

pub struct Item {
    pub id: String,
    pub kind: String,
    pub file: String,
    pub title: String,
    pub dir: PathBuf,
}

pub(crate) fn read_project(dir: &Path) -> Value {
    std::fs::read(dir.join("project.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&b)).ok())
        .unwrap_or(Value::Null)
}

fn preset(dir: &Path) -> Option<(PathBuf, serde_json::Map<String, Value>)> {
    let proj = read_project(dir);
    let dep = proj.get("dependency")?.as_str().filter(|d| !d.is_empty() && !d.contains(['/', '.']))?;
    Some((dir.with_file_name(dep), proj.get("preset")?.as_object()?.clone()))
}

pub fn content_dir(dir: &Path) -> PathBuf {
    preset(dir).map_or_else(|| dir.to_owned(), |p| p.0)
}

pub fn project_meta(dir: &Path) -> (String, String, String) {
    let proj = read_project(dir);
    let s = |p: &Value, k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let content = preset(dir).map_or_else(|| proj.clone(), |p| read_project(&p.0));
    (s(&content, "type").to_lowercase(), s(&content, "file"), s(&proj, "title"))
}

/// Title of a Workshop wallpaper, or its id when there is none.
pub fn wallpaper_title(workshop: Option<&Path>, id: &str) -> String {
    let dir = workshop.filter(|_| crate::profile::valid_wallpaper_id(id)).map(|w| w.join(id));
    dir.map(|d| project_meta(&d).2).filter(|t| !t.trim().is_empty()).unwrap_or_else(|| id.to_string())
}

impl Item {
    pub fn supported(&self) -> bool {
        match self.kind.as_str() {
            "scene" => {
                let dir = content_dir(&self.dir);
                let f = crate::scene::scene_file(&dir);
                dir.join(&f).exists() || dir.join(Path::new(&f).with_extension("pkg")).exists()
            }
            "video" => !self.file.is_empty() && content_dir(&self.dir).join(&self.file).is_file() && crate::video::available(),
            "web" => !self.file.is_empty() && content_dir(&self.dir).join(&self.file).is_file() && crate::web::helper_path().is_some(),
            _ => false,
        }
    }

    pub fn uses(&self) -> (bool, bool, Option<f32>, bool, bool) {
        match self.kind.as_str() {
            "scene" => crate::scene::Assets::open(&content_dir(&self.dir), None).map_or((false, false, None, false, false), |a| crate::scene::uses(&a)),
            "video" => {
                let (audio, size) = crate::video::streams(&content_dir(&self.dir).join(&self.file));
                (audio, false, size.map(|[w, h]| w as f32 / h as f32), false, false)
            }
            "web" => (true, false, None, false, false),
            _ => (false, false, None, false, false),
        }
    }
}

pub fn items() -> Vec<Item> {
    let Some(ws) = workshop() else { return vec![] };
    let mut out: Vec<Item> = std::fs::read_dir(ws)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| {
            let dir = e.path();
            let (kind, file, title) = project_meta(&dir);
            Item { id: e.file_name().to_string_lossy().into_owned(), kind, file, title, dir }
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Resolve `play` arguments: a Workshop id or a folder path.
pub fn resolve(arg: &str) -> R<PathBuf> {
    let p = Path::new(arg);
    if p.is_dir() {
        return Ok(p.to_owned());
    }
    if !arg.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("{arg}: not a Workshop id or folder").into());
    }
    let it = items().into_iter().find(|i| i.id == arg).ok_or_else(|| format!("{arg}: not in the Workshop folder"))?;
    if !it.supported() {
        return Err(format!("{arg}: type '{}' not supported (missing file or helper)", it.kind).into());
    }
    Ok(it.dir)
}

pub fn list(as_json: bool) {
    let items = items();
    if as_json {
        let v: Vec<Value> = items
            .iter()
            .map(|i| {
                let (sound, mouse, aspect, particles, audio) = i.uses();
                json!({"id": i.id, "type": i.kind, "title": i.title, "supported": i.supported(), "path": i.dir, "sound": sound, "mouse": mouse, "particles": particles, "audio": audio, "aspect": aspect, "align": i.kind != "scene" || aspect.is_some()})
            })
            .collect();
        println!("{}", Value::Array(v));
        return;
    }
    if items.is_empty() {
        eprintln!(
            "No wallpapers or Wallpaper Engine folder found. If it is installed somewhere else, set \"wallpaper_engine\" in {}, for example ~/.local/share/Steam/steamapps/common/wallpaper_engine",
            config_dir().join("settings.json").display()
        );
    }
    for i in &items {
        println!("{:<12} {:<8} {} {}", i.id, i.kind, if i.supported() { " " } else { "-" }, i.title);
    }
}

fn mem_kb(key: &str, file: &str) -> u64 {
    std::fs::read_to_string(format!("/proc/self/{file}"))
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with(key)).and_then(|l| l.split_whitespace().nth(1)?.parse().ok()))
        .unwrap_or(0)
}

/// Client side: send one command line, print the reply. Exit code 1 on error replies.
pub fn send(cmd: &str, as_json: bool) -> R<()> {
    let mut s = UnixStream::connect(socket_path())
        .map_err(|e| format!("daemon not reachable ({e}); start it with `systemctl --user start rust-lwpe` or `rust-lwpe daemon`"))?;
    s.set_read_timeout(Some(Duration::from_secs(60)))?;
    writeln!(s, "{cmd}")?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line)?;
    let v: Value = serde_json::from_str(&line).map_err(|_| format!("bad reply: {line}"))?;
    if as_json {
        println!("{v}");
    } else if let Some(e) = v.get("error") {
        return Err(e.as_str().unwrap_or("error").into());
    } else if cmd == "status" {
        status_lines(&v).iter().for_each(|l| println!("{l}"));
    }
    if v.get("error").is_some() {
        std::process::exit(1);
    }
    Ok(())
}

fn status_lines(v: &Value) -> Vec<String> {
    let layer = v["layer"].as_str().unwrap_or("?");
    let vram_note = if v["vram_paused"] == true { " (paused: VRAM exhausted)" } else { "" };
    let rec_note = if v["recording"] == false { " (audio recording off)" } else { "" };
    let mut out = vec![match v.get("playing").and_then(Value::as_str) {
        Some(id) => format!("playing {id} on {} ({layer})  rss {} kB  private_dirty {} kB{vram_note}{rec_note}", v["output"].as_str().unwrap_or("default screen"), v["rss_kb"], v["private_dirty_kb"]),
        None => format!("idle ({layer})  rss {} kB  private_dirty {} kB{vram_note}{rec_note}", v["rss_kb"], v["private_dirty_kb"]),
    }];
    for s in v.get("screens").and_then(Value::as_array).into_iter().flatten() {
        let (name, key) = (s["name"].as_str().unwrap_or("?"), s["key"].as_str().unwrap_or(""));
        let split_note = match (s.get("split").and_then(Split::from_json), s.get("physical_name").and_then(Value::as_str)) {
            (Some(split), Some(p)) => {
                // The regions of a grid are all the same size.
                let at = match (&split, s["region_rect"].as_array().map(Vec::as_slice)) {
                    (Split::Lines(_), Some([x, y, w, h])) => format!(", {w}x{h} at {x},{y}"),
                    _ => String::new(),
                };
                format!(" [split {} of {p}{at}]", split.format_short())
            }
            _ => String::new(),
        };
        let what = match (s["anchor"].as_str(), s["playing"].as_str()) {
            (Some(a), _) if a != name => format!("shows {a}"),
            (_, Some(id)) => match s["playlist"].as_str() {
                Some(p) => format!("playing {id} from playlist {p}"),
                None => format!("playing {id}"),
            },
            (_, None) => match s["playlist"].as_str() {
                Some(p) => format!("idle (playlist {p})"),
                None => "idle".into(),
            },
        };
        let mut flags = Vec::new();
        if s["paused"] == true {
            flags.push("paused");
        }
        if s["vram_paused"] == true {
            flags.push("VRAM exhausted");
        }
        if s["muted"] == true {
            flags.push("muted");
        }
        if s["flip"] == true {
            flags.push("flipped");
        }
        if s["hdr"] == true {
            flags.push("HDR");
        }
        let suffix = if flags.is_empty() { String::new() } else { format!(" ({})", flags.join(", ")) };
        out.push(format!("  {name} ({key}){split_note}: {what}{suffix}"));
    }
    out
}

fn parse_toggle_cmd(line: &str) -> Result<(Switch, Option<&str>), String> {
    let mut it = line.split_whitespace();
    let cmd = it.next().unwrap_or("");
    let mode = it.next().ok_or_else(|| format!("usage: {cmd} <on|off|toggle> [output]"))?;
    let toggle = Switch::parse(Some(mode)).ok_or_else(|| format!("{cmd} takes on, off or toggle, not {mode:?}"))?;
    let output = it.next();
    if let Some(extra) = it.next() {
        return Err(format!("{cmd}: unexpected argument {extra:?}"));
    }
    Ok((toggle, output))
}

/// `recording [on|off|toggle]`; it applies to every screen, so it takes no output.
fn parse_recording_cmd(line: &str) -> Result<Switch, String> {
    let mut it = line.split_whitespace().skip(1);
    let mode = it.next();
    let sw = Switch::parse(mode).ok_or_else(|| format!("recording takes on, off or toggle, not {:?}", mode.unwrap_or_default()))?;
    if let Some(extra) = it.next() {
        return Err(format!("recording: unexpected argument {extra:?}"));
    }
    Ok(sw)
}

/// `playlist <screen|-> <name>`; the name may hold spaces.
fn playlist_cmd(line: &str) -> Option<(Option<&str>, &str)> {
    let (screen, name) = line.trim().strip_prefix("playlist ")?.split_once(' ')?;
    Some(((screen != "-").then_some(screen), name.trim()))
}

/// `profile <name>`; the name may hold spaces, but untrimmed or invalid names are rejected.
fn profile_cmd(line: &str) -> Result<&str, String> {
    let raw = line.strip_suffix('\n').unwrap_or(line);
    let raw = raw.strip_suffix('\r').unwrap_or(raw);
    let name = raw
        .strip_prefix("profile ")
        .ok_or_else(|| "usage: profile <name>".to_string())?;
    if !crate::profile::valid_name(name) {
        return Err(format!("{name:?}: not a profile name"));
    }
    Ok(name)
}

fn read_settings_object(path: &Path) -> Result<Value, String> {
    match crate::profile::read_bounded(path, crate::profile::MAX_PROFILE_BYTES) {
        Ok(bytes) => {
            let body = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
            let v: Value = serde_json::from_slice(body)
                .map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
            if !v.is_object() {
                return Err(format!("invalid settings file {}: expected JSON object", path.display()));
            }
            Ok(v)
        }
        Err(_) if matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) => Ok(json!({})),
        Err(e) => Err(e),
    }
}

fn write_settings_displays(path: &Path, mut doc: Value, displays: &Value) -> Result<(), String> {
    doc["displays"] = displays.clone();
    let encoded = serde_json::to_vec_pretty(&doc).map_err(|e| format!("cannot encode settings: {e}"))?;
    if encoded.len() > crate::profile::MAX_PROFILE_BYTES {
        return Err(format!("settings file is too large (max {} KB).", crate::profile::MAX_PROFILE_BYTES / 1024));
    }
    crate::profile::write_bytes_atomic(path, &encoded, "settings")
        .map_err(|e| format!("cannot save {}: {e}", path.display()))
}

fn save_display_keys(eng: &Engine, keys: &[String]) -> Result<(), String> {
    if keys.is_empty() {
        return Ok(());
    }
    let settings_path = config_dir().join("settings.json");
    let doc = read_settings_object(&settings_path)?;
    let mut displays = doc.get("displays").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
    for key in keys {
        let (mode, flip, muted) = eng.display_entry(key);
        crate::screens::write_display_entry(&mut displays, key, &mode, flip, muted);
    }
    write_settings_displays(&settings_path, doc, &displays)
}

fn parse_pair_cmd<'a>(line: &'a str, cmd: &str) -> Result<(&'a str, &'a str), String> {
    let mut it = line.split_whitespace();
    let _ = it.next();
    let a = it.next().ok_or_else(|| format!("usage: {cmd} <from> <to>"))?;
    let b = it.next().ok_or_else(|| format!("usage: {cmd} <from> <to>"))?;
    if let Some(extra) = it.next() {
        return Err(format!("{cmd}: unexpected argument {extra:?}"));
    }
    Ok((a, b))
}

/// `split <edit> <target>`, as [`Edit::parse`] and [`crate::split::Target::parse`] read them.
fn parse_split_cmd(line: &str) -> Result<(Edit, &str), String> {
    let words: Vec<&str> = line.split_whitespace().skip(1).collect();
    match words.split_last() {
        Some((target, edit)) if !edit.is_empty() => Ok((Edit::parse(edit)?, target)),
        _ => Err(format!("usage: split <{EDIT_USAGE}> <output or region>")),
    }
}

fn split_displays(displays: &mut Value, change: &SplitChange) {
    if let Some(plain) = crate::split::plain_key_of(&change.key, &change.output) {
        crate::split::materialize_plain_displays(displays, plain, &change.twins);
    }
    // Skip renumbering when settings.json already holds the target split (e.g. GUI saved early).
    // Note: if settings.json was hand-edited to the same split shape without renumbering regions,
    // this guard intentionally avoids double-renumbering the already-written layout.
    let on_disk = crate::split::lookup_display_split(displays, &change.key, &change.output).unwrap_or_default();
    if on_disk != change.split
        && let Some(r) = &change.renumber
    {
        r.displays(displays);
    }
    crate::split::clear_alias_splits(displays, &change.key, &change.output);
    crate::screens::write_display_split(displays, &change.key, &change.split);
}

fn save_display_split(change: &SplitChange) -> Result<(), String> {
    let settings_path = config_dir().join("settings.json");
    let doc = read_settings_object(&settings_path)?;
    let mut displays = doc.get("displays").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
    split_displays(&mut displays, change);
    write_settings_displays(&settings_path, doc, &displays)
}

fn apply_profile(eng: &mut Engine, name: &str) -> Result<(), (bool, String)> {
    let profile = crate::profile::load(name).map_err(|e| (false, e))?;
    let displays_val = crate::profile::displays_to_json_with_splits(&profile.displays, &profile.splits);
    let settings_path = config_dir().join("settings.json");
    let doc = read_settings_object(&settings_path).map_err(|e| (false, e))?;
    let wallpapers_dir = config_dir().join("wallpapers");
    crate::profile::restore_options(&wallpapers_dir, &profile.options).map_err(|e| (false, e))?;
    eng.apply_profile(profile.displays, profile.splits, profile.screens, profile.playlists)
        .map_err(|e| (true, e.to_string()))?;
    write_settings_displays(&settings_path, doc, &displays_val).map_err(|e| (true, e))
}

fn instance_lock(path: &Path) -> R<std::fs::File> {
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    f.try_lock().map_err(|_| format!("another daemon is already running ({} is locked)", path.display()))?;
    Ok(f)
}

pub fn daemon(output: Option<&str>, fps: f32, layer: LayerLevel, sound: &Settings) -> R<()> {
    let path = socket_path();
    let _lock = instance_lock(&path.with_extension("lock"))?;
    if UnixStream::connect(&path).is_ok() {
        return Err(format!("another daemon is already listening on {}", path.display()).into());
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    refresh_autostart(&autostart_file(), &launcher());
    listener.set_nonblocking(true)?;
    // Started before the priority drops: the desktop app opened from the tray or by a hotkey must not
    // inherit it. Both threads sleep until told, so they do not run while the engine sets the environment.
    let tray = crate::tray::start(sound.show_tray_icon, path.clone());
    let hotkeys = crate::hotkeys::start(&sound.hotkeys, path.clone());
    sound.process_priority.apply();
    let assets = assets();
    let mut eng = Engine::new(output, layer, &sound.displays, sound.playback_each)?;
    eng.set_fps(fps);
    eng.set_application_rules(sound.application_rules.clone());
    eng.set_sound(sound.muted, sound.rules);
    eng.audio_output_device = sound.audio_output_device.clone();
    eng.post_processing = sound.post_processing;
    eng.texture_resolution = sound.resolution;
    eng.msaa = sound.msaa;
    eng.shadow_quality = sound.shadows;
    eng.shadow_pcss = sound.pcss;
    eng.ssao = sound.ssao;
    eng.volumetrics = sound.volumetrics;
    eng.reflection = sound.reflection;
    crate::media::set_blocklist(&sound.media_blocklist);
    eng.audio_input = sound.audio_input.clone();
    eng.pause_vram = sound.pause_vram;
    let infos = eng.infos();
    let first_key = crate::screens::first(&infos).map(|i| crate::screens::keys(&infos)[i].clone());
    eng.saved = load_screens(&screens_file(), &state_file(), first_key.as_deref());
    eng.playlists = std::fs::read(playlists_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    eng.restore_all(assets.as_deref());
    catch_term();
    let tray_state = |eng: &Engine| (eng.all_paused(), eng.is_muted(), eng.first().0, eng.saved.clone());
    let mut in_tray = tray_state(&eng);
    tray.changed();
    hotkeys.ready();
    let mut quit = false;
    while !quit && !TERM.load(Ordering::Relaxed) {
        let sleep = eng.tick(fps)?;
        let mut acted = false;
        if std::mem::take(&mut eng.changed) {
            save_state(&eng);
            acted = true;
        }
        while let Ok((s, _)) = listener.accept() {
            acted = true;
            let reply = handle(&mut eng, s.try_clone()?, assets.as_deref(), output, fps, layer, &mut quit);
            let mut s = s;
            let _ = writeln!(s, "{reply}");
        }
        if acted {
            let now = tray_state(&eng);
            if now != in_tray {
                in_tray = now;
                tray.changed();
            }
        }
        std::thread::sleep(sleep);
    }
    // Before the socket goes: once it is gone, a new daemon may start and needs this one's lock.
    drop(tray);
    drop(hotkeys);
    let _ = std::fs::remove_file(&path);
    Ok(())
}

fn handle(eng: &mut Engine, s: UnixStream, assets: Option<&Path>, output: Option<&str>, fps: f32, layer: LayerLevel, quit: &mut bool) -> Value {
    let _ = s.set_nonblocking(false);
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let mut line = String::new();
    if BufReader::new(s).read_line(&mut line).is_err() {
        return json!({"error": "could not read command"});
    }
    let mut it = line.split_whitespace();
    match (it.next(), it.next(), it.next()) {
        (Some("play"), Some(arg), name) => match resolve(arg).and_then(|d| eng.load(name, &d, assets)) {
            Ok(_) => {
                save_state(eng);
                json!({"ok": true, "playing": arg})
            }
            Err(e) => json!({"error": e.to_string()}),
        },
        (Some("playlist"), ..) => match playlist_cmd(&line).ok_or_else(|| "usage: playlist <screen|-> <name>".into()).and_then(|(screen, name)| eng.play_playlist(screen, name)) {
            Ok(_) => {
                save_state(eng);
                json!({"ok": true})
            }
            Err(e) => json!({"error": e.to_string()}),
        },
        (Some("profile"), ..) => match profile_cmd(&line) {
            Ok(name) => match apply_profile(eng, name) {
                Ok(()) => {
                    save_state(eng);
                    json!({"ok": true})
                }
                Err((changed, e)) => {
                    if changed {
                        save_state(eng);
                    }
                    json!({"error": e})
                }
            },
            Err(e) => json!({"error": e}),
        },
        (Some("stop"), name, None) => match eng.unload(name) {
            Ok(_) => {
                save_state(eng);
                json!({"ok": true})
            }
            Err(e) => json!({"error": e.to_string()}),
        },
        (Some("pause"), ..) => match parse_toggle_cmd(&line).and_then(|(mode, name)| eng.set_paused(name, mode).map_err(|e| e.to_string())) {
            Ok(paused) => json!({"ok": true, "paused": paused}),
            Err(e) => json!({"error": e}),
        },
        (Some("mute"), ..) => match parse_toggle_cmd(&line).and_then(|(mode, name)| eng.set_muted(name, mode).map_err(|e| e.to_string())) {
            Ok((muted, changed_keys)) => match save_display_keys(eng, &changed_keys) {
                Ok(()) => json!({"ok": true, "muted": muted}),
                Err(e) => json!({"error": e}),
            },
            Err(e) => json!({"error": e}),
        },
        (Some("recording"), ..) => match parse_recording_cmd(&line) {
            Ok(mode) => json!({"ok": true, "recording": eng.set_recording(mode)}),
            Err(e) => json!({"error": e}),
        },
        (Some("flip"), ..) => match parse_toggle_cmd(&line).and_then(|(mode, name)| {
            let screen = name.ok_or_else(|| "usage: flip <on|off|toggle> <output>".to_string())?;
            eng.set_flip(screen, mode).map_err(|e| e.to_string())
        }) {
            Ok((flipped, key)) => match save_display_keys(eng, &[key]) {
                Ok(()) => json!({"ok": true, "flip": flipped}),
                Err(e) => json!({"error": e}),
            },
            Err(e) => json!({"error": e}),
        },
        (Some("split"), ..) => match parse_split_cmd(&line).and_then(|(edit, target)| eng.edit_split(target, &edit).map_err(|e| e.to_string())) {
            Ok(change) => {
                let save_res = if change.state_changed { try_save_state(eng) } else { Ok(()) };
                match save_res.and_then(|()| save_display_split(&change)) {
                    Ok(()) => json!({"ok": true, "split": change.split.format_short()}),
                    Err(e) => json!({"error": e}),
                }
            }
            Err(e) => json!({"error": e}),
        },
        (Some("copy"), ..) => match parse_pair_cmd(&line, "copy").and_then(|(from, to)| eng.copy(from, to).map_err(|e| e.to_string())) {
            Ok(changed_keys) => match try_save_state(eng).and_then(|()| save_display_keys(eng, &changed_keys)) {
                Ok(()) => json!({"ok": true}),
                Err(e) => json!({"error": e}),
            },
            Err(e) => json!({"error": e}),
        },
        (Some("swap"), ..) => match parse_pair_cmd(&line, "swap").and_then(|(a, b)| eng.swap(a, b).map_err(|e| e.to_string())) {
            Ok(()) => match try_save_state(eng) {
                Ok(()) => json!({"ok": true}),
                Err(e) => json!({"error": e}),
            },
            Err(e) => json!({"error": e}),
        },
        (Some("next"), name, None) => match eng.next(name) {
            Ok(id) => {
                // Not set while an application rule's playlist or profile is what moved on.
                if std::mem::take(&mut eng.changed) {
                    save_state(eng);
                }
                json!({"ok": true, "playing": id})
            }
            Err(e) => json!({"error": e.to_string()}),
        },
        (Some("status"), None, None) => json!({
            "playing": eng.first().0,
            "output": output,
            "screen": eng.first().1,
            "screens": eng.status(),
            "paused": eng.all_paused(),
            "vram_paused": eng.is_vram_paused(),
            "muted": eng.is_muted(),
            "recording": eng.is_recording(),
            "hdr_supported": eng.hdr_supported(),
            "fps": fps,
            "layer": layer.as_str(),
            "pid": std::process::id(),
            "rss_kb": mem_kb("VmRSS:", "status"),
            "private_dirty_kb": mem_kb("Private_Dirty:", "smaps_rollup"),
        }),
        (Some("quit"), None, None) => {
            *quit = true;
            json!({"ok": true})
        }
        _ => json!({"error": format!("unknown command: {}", line.trim())}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    #[test]
    fn sigterm_asks_the_daemon_loop_to_end() {
        catch_term();
        assert!(!TERM.load(Ordering::Relaxed));
        unsafe { kill(std::process::id() as i32, 15) };
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(TERM.load(Ordering::Relaxed));
    }

    #[test]
    fn instance_lock_refuses_a_second_daemon_until_the_first_drops() {
        let path = std::env::temp_dir().join(format!("rust-lwpe-lock-test-{}", std::process::id()));
        let first = instance_lock(&path).unwrap();
        assert!(instance_lock(&path).is_err());
        drop(first);
        assert!(instance_lock(&path).is_ok());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn autostart_entry_quotes_the_launcher_path() {
        let e = autostart_entry(Path::new("/home/u/My Apps/rust-lwpe.AppImage"));
        assert!(e.starts_with("[Desktop Entry]\n"));
        assert!(e.contains("\nExec=\"/home/u/My Apps/rust-lwpe.AppImage\" daemon\n"));
        assert!(autostart_entry(Path::new("/a$b/x")).contains("Exec=\"/a\\\\$b/x\" daemon"));
    }

    #[test]
    fn refresh_autostart_follows_the_launcher_only_when_enabled() {
        let dir = std::env::temp_dir().join(format!("rust-lwpe-autostart-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("rust-lwpe.desktop");
        refresh_autostart(&file, Path::new("/new/rust-lwpe.AppImage"));
        assert!(!file.exists());
        std::fs::write(&file, autostart_entry(Path::new("/old/rust-lwpe.AppImage"))).unwrap();
        refresh_autostart(&file, Path::new("/new/rust-lwpe.AppImage"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), autostart_entry(Path::new("/new/rust-lwpe.AppImage")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workshop_items_classify_scene_video_web_and_broken() {
        let all = items();
        if all.is_empty() {
            return;
        }
        for it in &all {
            match it.id.as_str() {
                "1704451349" => {
                    assert_eq!(it.kind, "web");
                    assert_eq!(it.supported(), crate::web::helper_path().is_some());
                }
                "1729449664" | "2946502656" | "3172783821" | "3653696043" => {
                    assert_eq!(it.kind, "video");
                    assert_eq!(it.supported(), crate::video::available());
                }
                "921617616" => {
                    assert_eq!(it.kind, "web");
                    assert_eq!(it.supported(), crate::web::helper_path().is_some());
                }
                _ if it.kind == "scene" => assert!(it.supported(), "{} scene should be supported", it.id),
            _ => {}
            }
        }
    }

    #[test]
    fn screens_file_round_trips_and_migrates_current_once() {
        let d = std::env::temp_dir().join(format!("rust_lwpe_screens_{}", std::process::id()));
        let (file, current) = (d.join("screens.json"), d.join("current"));
        let _ = std::fs::remove_dir_all(&d);
        assert!(load_screens(&file, &current, Some("Acme X")).is_empty());
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(&current, "42\n").unwrap();
        assert!(load_screens(&file, &current, None).is_empty());
        let m = load_screens(&file, &current, Some("Acme X"));
        assert_eq!(m, HashMap::from([("Acme X".to_string(), "42".to_string())]));
        assert!(file.is_file() && current.is_file());
        let mut m = load_screens(&file, &current, Some("Other"));
        assert_eq!(m.get("Acme X").map(String::as_str), Some("42"));
        m.remove("Acme X");
        m.insert("Acme Y".into(), "7".into());
        save_screens(&file, &m);
        assert_eq!(load_screens(&file, &current, Some("Acme X")), m);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn status_prints_one_line_per_screen() {
        let v = json!({"playing": "42", "output": null, "layer": "background", "rss_kb": 1, "private_dirty_kb": 2, "screens": [
            {"name": "eDP-1", "key": "Acme A", "anchor": "eDP-1", "playing": "42"},
            {"name": "DP-1", "key": "Acme B", "anchor": "eDP-1", "playing": "42"},
            {"name": "DP-2", "key": "Acme C", "anchor": "DP-2", "playing": null},
            {"name": "DP-3", "key": "Acme D", "anchor": "DP-3", "playing": null, "playlist": "NightOnly"},
        ]});
        assert_eq!(status_lines(&v), [
            "playing 42 on default screen (background)  rss 1 kB  private_dirty 2 kB",
            "  eDP-1 (Acme A): playing 42",
            "  DP-1 (Acme B): shows eDP-1",
            "  DP-2 (Acme C): idle",
            "  DP-3 (Acme D): idle (playlist NightOnly)",
        ]);
    }

    #[test]
    fn status_formats_split_regions_and_parse_split_cmd_validates() {
        let v = json!({"playing": "42", "output": null, "layer": "background", "rss_kb": 1, "private_dirty_kb": 2, "screens": [
            {"name": "DP-1#1", "key": "Acme UW#1", "physical_name": "DP-1", "physical_key": "Acme UW", "split": {"cols": 2, "rows": 1}, "region": 1, "anchor": "DP-1#1", "playing": "42"},
        ]});
        assert_eq!(status_lines(&v)[1], "  DP-1#1 (Acme UW#1) [split 2x1 of DP-1]: playing 42");
        let lines = json!({"direction": "vertical", "position": 0.3, "second": {"direction": "horizontal", "position": 0.5}});
        let v = json!({"screens": [
            {"name": "DP-1#2", "key": "Acme UW#2", "physical_name": "DP-1", "physical_key": "Acme UW", "split": lines, "region": 2, "region_path": "/R/L", "region_rect": [576, 0, 1344, 540], "anchor": "DP-1#2"},
        ]});
        assert_eq!(status_lines(&v)[1], "  DP-1#2 (Acme UW#2) [split v30%(#1, h50%(#2, #3)) of DP-1, 1344x540 at 576,0]: idle");

        use crate::split::Direction;
        assert_eq!(parse_split_cmd("split 2x1 DP-1\n"), Ok((Edit::Set(Split::Grid { cols: 2, rows: 1 }), "DP-1")));
        assert_eq!(parse_split_cmd("split off DP-1"), Ok((Edit::Set(Split::unsplit()), "DP-1")));
        assert_eq!(parse_split_cmd("split v 0.3 DP-1#1"), Ok((Edit::Add(Direction::Vertical, 0.3), "DP-1#1")));
        assert_eq!(parse_split_cmd("split move 0.25 DP-1/R"), Ok((Edit::Move(0.25), "DP-1/R")));
        assert_eq!(parse_split_cmd("split remove DP-1#2"), Ok((Edit::Remove, "DP-1#2")));
        for bad in ["split", "split v DP-1", "split v 1.2 DP-1", "split move DP-1", "split remove"] {
            assert!(parse_split_cmd(bad).is_err(), "{bad}");
        }
        assert!(parse_split_cmd("split 5x1 DP-1").is_err());
        assert!(parse_split_cmd("split 2x1").is_err());
        assert!(parse_split_cmd("split 2x1 DP-1 extra").is_err());
    }

    #[test]
    fn a_split_edit_keeps_the_other_regions_in_settings() {
        let grid = Split::Grid { cols: 2, rows: 1 };
        let mut d = json!({"Acme UW": {"mode": "own", "split": grid.to_json()}, "Acme UW#2": {"mode": "own", "muted": true}, "Acme M": {"mode": "duplicate", "of": "Acme UW#2"}});
        let mut run = |before: &Split, line: &str| {
            let (edit, target) = parse_split_cmd(line).unwrap();
            let (name, at) = crate::split::Target::parse(target).unwrap();
            let (split, moved) = before.edit(&at, &edit).unwrap();
            let renumber = crate::split::Renumber::new("Acme UW", name, before, moved, |_| None);
            split_displays(&mut d, &SplitChange { key: "Acme UW".into(), output: name.into(), twins: Vec::new(), split: split.clone(), renumber, state_changed: false });
            (split, d.clone())
        };
        let (split, d1) = run(&grid, "split h 0.3 DP-1#1");
        assert_eq!(d1, json!({
            "Acme UW": {"mode": "own", "split": {"direction": "vertical", "position": 0.5, "first": {"direction": "horizontal", "position": 0.3}}},
            "Acme UW#3": {"mode": "own", "muted": true},
            "Acme M": {"mode": "duplicate", "of": "Acme UW#3"}
        }));
        // Re-applying the same SplitChange after settings.json already holds the new split (e.g. GUI saved early)
        // must NOT renumber a second time.
        let (_, d1_dup) = run(&grid, "split h 0.3 DP-1#1");
        assert_eq!(d1_dup, d1);
        // Without the line it is the grid it was, saved as one.
        let (split, d2) = run(&split, "split remove DP-1#2");
        assert_eq!(split, grid);
        assert_eq!(d2, json!({"Acme UW": {"mode": "own", "split": {"cols": 2, "rows": 1}}, "Acme UW#2": {"mode": "own", "muted": true}, "Acme M": {"mode": "duplicate", "of": "Acme UW#2"}}));
        let (_, d3) = run(&split, "split off DP-1");
        assert_eq!(d3, json!({"Acme UW": {"mode": "own"}, "Acme M": {"mode": "duplicate", "of": "Acme UW"}}));
    }

    #[test]
    fn twin_split_displays_materializes_plain_key_for_off_add_and_first_split() {
        let grid = Split::Grid { cols: 2, rows: 1 };
        let twins = vec!["Acme UW (DP-1)".to_string(), "Acme UW (DP-2)".to_string()];

        // Twin plain split -> DP-1 Off: DP-1 stays unsplit after parse_splits, DP-2 keeps 2x1 and its entries.
        let mut d_off = json!({
            "Acme UW": {"mode": "own", "split": grid.to_json()},
            "Acme UW#1": {"mode": "own", "muted": true},
            "Acme UW#2": {"mode": "own"}
        });
        let (next_off, moved_off) = grid.edit(&crate::split::Target::Monitor, &Edit::Set(Split::unsplit())).unwrap();
        let r_off = crate::split::Renumber::new("Acme UW (DP-1)", "DP-1", &grid, moved_off, |_| None);
        let ch_off = SplitChange { key: "Acme UW (DP-1)".into(), output: "DP-1".into(), twins: twins.clone(), split: next_off, renumber: r_off, state_changed: true };
        split_displays(&mut d_off, &ch_off);
        assert_eq!(crate::screens::parse_splits(&d_off), HashMap::from([("Acme UW (DP-2)".into(), grid.clone())]));
        assert_eq!(crate::split::lookup_display_split(&d_off, "Acme UW (DP-1)", "DP-1"), None);
        assert_eq!(crate::split::lookup_display_split(&d_off, "Acme UW (DP-2)", "DP-2"), Some(grid.clone()));
        assert_eq!(d_off["Acme UW (DP-1)"], json!({"mode": "own", "muted": true}));
        assert_eq!(d_off["Acme UW (DP-2)#1"], json!({"mode": "own", "muted": true}));
        assert!(d_off.get("Acme UW").is_none() && d_off.get("Acme UW#1").is_none() && d_off.get("Acme UW#2").is_none());
        // Re-applying after GUI saved early is a no-op (double-renumber guard).
        let snap = d_off.clone();
        split_displays(&mut d_off, &ch_off);
        assert_eq!(d_off, snap);

        // Twin plain split -> DP-1 add line at #1: DP-1's #2 shifts to #3, DP-2 keeps 2x1 and #1/#2.
        let mut d_add = json!({
            "Acme UW": {"mode": "own", "split": grid.to_json()},
            "Acme UW#1": {"mode": "own"},
            "Acme UW#2": {"mode": "own", "muted": true}
        });
        let (next_add, moved_add) = grid.edit(&crate::split::Target::Region(0), &Edit::Add(crate::split::Direction::Horizontal, 0.5)).unwrap();
        let r_add = crate::split::Renumber::new("Acme UW (DP-1)", "DP-1", &grid, moved_add, |_| None);
        let ch_add = SplitChange { key: "Acme UW (DP-1)".into(), output: "DP-1".into(), twins: twins.clone(), split: next_add.clone(), renumber: r_add, state_changed: true };
        split_displays(&mut d_add, &ch_add);
        assert_eq!(crate::screens::parse_splits(&d_add), HashMap::from([("Acme UW (DP-1)".into(), next_add), ("Acme UW (DP-2)".into(), grid.clone())]));
        assert_eq!(d_add["Acme UW (DP-1)#3"], json!({"mode": "own", "muted": true}));
        assert!(d_add.get("Acme UW (DP-1)#2").is_none());
        assert_eq!(d_add["Acme UW (DP-2)#2"], json!({"mode": "own", "muted": true}));
        assert!(d_add.get("Acme UW").is_none() && d_add.get("Acme UW#2").is_none());

        // Twin first split (1 -> 2) persists plain unsplit mute/mode onto DP-1#1 while preserving DP-2.
        let mut d_first = json!({
            "Acme UW": {"mode": "own", "muted": true}
        });
        let (next_first, moved_first) = Split::unsplit().edit(&crate::split::Target::Monitor, &Edit::Set(grid.clone())).unwrap();
        let r_first = crate::split::Renumber::new("Acme UW (DP-1)", "DP-1", &Split::unsplit(), moved_first, |_| None);
        let ch_first = SplitChange { key: "Acme UW (DP-1)".into(), output: "DP-1".into(), twins, split: next_first, renumber: r_first, state_changed: true };
        split_displays(&mut d_first, &ch_first);
        assert_eq!(d_first["Acme UW (DP-1)"], json!({"mode": "own", "split": grid.to_json()}));
        assert_eq!(d_first["Acme UW (DP-1)#1"], json!({"mode": "own", "muted": true}));
        assert_eq!(d_first["Acme UW (DP-2)"], json!({"mode": "own", "muted": true}));
        assert!(d_first.get("Acme UW").is_none());
    }

    #[test]
    fn twin_split_displays_merges_mixed_plain_and_existing_twin_entries_and_reparses() {
        let grid = Split::Grid { cols: 2, rows: 1 };
        let twins = vec!["Acme UW (DP-1)".to_string(), "Acme UW (DP-2)".to_string()];
        let mut d = json!({
            "Acme UW": {"muted": true, "split": grid.to_json()},
            "Acme UW#1": {"mode": "duplicate", "of": "Acme UW#2", "flip": true, "muted": true},
            "Acme UW#2": {"mode": "own"},
            "Acme UW (DP-2)": {"mode": "own"},
            "Acme UW (DP-2)#1": {"mode": "duplicate", "of": "Acme UW (DP-2)#2"}
        });
        let (next, moved) = grid.edit(&crate::split::Target::Region(0), &Edit::Add(crate::split::Direction::Horizontal, 0.5)).unwrap();
        let r = crate::split::Renumber::new("Acme UW (DP-1)", "DP-1", &grid, moved, |_| None);
        let ch = SplitChange { key: "Acme UW (DP-1)".into(), output: "DP-1".into(), twins, split: next.clone(), renumber: r, state_changed: true };
        split_displays(&mut d, &ch);

        // DP-2 and DP-2#1 inherit muted, flip, and split in JSON.
        assert_eq!(d["Acme UW (DP-2)"], json!({"mode": "own", "muted": true, "split": grid.to_json()}));
        assert_eq!(d["Acme UW (DP-2)#1"], json!({"mode": "duplicate", "of": "Acme UW (DP-2)#2", "flip": true, "muted": true}));
        assert_eq!(d["Acme UW (DP-2)#2"], json!({"mode": "own"}));
        assert!(d.get("Acme UW").is_none() && d.get("Acme UW#1").is_none() && d.get("Acme UW#2").is_none());

        // All inherited fields survive re-parse (simulating daemon restart).
        assert_eq!(
            crate::screens::parse_splits(&d),
            HashMap::from([("Acme UW (DP-1)".into(), next), ("Acme UW (DP-2)".into(), grid)])
        );
        let parsed_displays = crate::screens::parse_displays(&d);
        assert_eq!(parsed_displays.get("Acme UW (DP-2)"), Some(&crate::screens::Mode::Own));
        assert_eq!(
            parsed_displays.get("Acme UW (DP-2)#1"),
            Some(&crate::screens::Mode::Duplicate("Acme UW (DP-2)#2".into()))
        );
        let parsed_flips = crate::screens::parse_flips(&d);
        assert_eq!(parsed_flips.get("Acme UW (DP-2)#1"), Some(&true));
        assert_eq!(parsed_flips.get("Acme UW (DP-1)#1"), Some(&true));
        let parsed_muted = crate::screens::parse_muted(&d);
        assert_eq!(parsed_muted.get("Acme UW (DP-2)"), Some(&true));
        assert_eq!(parsed_muted.get("Acme UW (DP-2)#1"), Some(&true));
        assert_eq!(parsed_muted.get("Acme UW (DP-1)"), Some(&true));
        assert_eq!(parsed_muted.get("Acme UW (DP-1)#1"), Some(&true));
    }

    #[test]
    fn status_names_the_playlist_a_screen_follows() {
        let v = json!({"playing": "42", "output": null, "layer": "background", "rss_kb": 1, "private_dirty_kb": 2, "screens": [
            {"name": "eDP-1", "key": "Acme A", "anchor": "eDP-1", "playing": "42", "playlist": "Night mix"},
        ]});
        assert_eq!(status_lines(&v)[1], "  eDP-1 (Acme A): playing 42 from playlist Night mix");
    }

    #[test]
    fn playlist_command_takes_a_screen_or_dash_then_a_name_with_spaces() {
        assert_eq!(playlist_cmd("playlist - Night mix 2\n"), Some((None, "Night mix 2")));
        assert_eq!(playlist_cmd("playlist DP-1 a"), Some((Some("DP-1"), "a")));
        assert_eq!(playlist_cmd("playlist DP-1"), None);
        assert_eq!(playlist_cmd("play 42"), None);
    }

    #[test]
    fn profile_command_parses_and_validates_ipc_lines() {
        assert_eq!(profile_cmd("profile Work\n"), Ok("Work"));
        assert_eq!(profile_cmd("profile Dual monitors\r\n"), Ok("Dual monitors"));
        assert!(profile_cmd("profile\n").is_err());
        assert!(profile_cmd("profile \n").is_err());
        assert!(profile_cmd("profile  Work\n").is_err());
        assert!(profile_cmd("profile Work \n").is_err());
        assert!(profile_cmd("profile ../evil\n").is_err());
        assert!(profile_cmd("profile .hidden\n").is_err());
        assert!(profile_cmd("profile bad\tname\n").is_err());
    }

    #[test]
    fn settings_displays_update_preserves_other_keys_and_rejects_bad_files() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_settings_displays_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");

        // Missing file starts from an empty object.
        let doc = read_settings_object(&path).unwrap();
        let displays = json!({"Acme L": {"mode": "own"}});
        write_settings_displays(&path, doc, &displays).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["displays"], displays);

        // Existing unrelated keys stay intact when displays is updated.
        std::fs::write(&path, r#"{"fps":60,"muted":false,"displays":{"Old":{"mode":"own"}}}"#).unwrap();
        let doc = read_settings_object(&path).unwrap();
        let next = json!({"Acme L": {"mode": "own"}, "Acme M": {"mode": "extend", "of": "Acme L"}});
        write_settings_displays(&path, doc, &next).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["fps"], json!(60));
        assert_eq!(saved["muted"], json!(false));
        assert_eq!(saved["displays"], next);

        // Malformed and non-object files are rejected without clobbering.
        std::fs::write(&path, "{bad json").unwrap();
        assert!(read_settings_object(&path).is_err());
        std::fs::write(&path, "[1,2]").unwrap();
        assert!(read_settings_object(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_processing_reads_we_levels_and_defaults_to_enabled() {
        for (v, want) in [(json!("ultra"), PostProcessing::Ultra), (json!("displayhdr"), PostProcessing::DisplayHdr), (json!("disabled"), PostProcessing::Disabled), (json!("enabled"), PostProcessing::Enabled), (json!("nope"), PostProcessing::Enabled), (json!(3), PostProcessing::Enabled)] {
            assert_eq!(PostProcessing::parse(Some(&v)), want, "{v}");
        }
        assert_eq!(PostProcessing::parse(None), PostProcessing::Enabled);
    }

    #[test]
    fn status_lines_marks_hdr_screens_only_when_active() {
        let v = json!({
            "playing": "42",
            "output": "DP-1",
            "layer": "background",
            "rss_kb": 100,
            "private_dirty_kb": 50,
            "hdr_supported": true,
            "screens": [
                {"name": "DP-1", "key": "Acme A", "anchor": "DP-1", "playing": "42", "hdr": true},
                {"name": "DP-2", "key": "Acme B", "anchor": "DP-2", "playing": "42", "hdr": false},
            ]
        });
        let lines = status_lines(&v);
        assert!(lines[1].contains("(HDR)"), "expected HDR flag in {:?}", lines[1]);
        assert!(!lines[2].contains("HDR"), "unexpected HDR flag in {:?}", lines[2]);
    }

    #[test]
    fn texture_resolution_reads_we_levels_and_defaults_to_full() {
        for (v, want) in [(json!("full"), TextureResolution::Full), (json!("half"), TextureResolution::Half), (json!("auto"), TextureResolution::Auto), (json!("nope"), TextureResolution::Full), (json!(3), TextureResolution::Full)] {
            assert_eq!(TextureResolution::parse(Some(&v)), want, "{v}");
        }
        assert_eq!(TextureResolution::parse(None), TextureResolution::Full);
    }

    #[test]
    fn msaa_reads_we_levels_and_defaults_to_none() {
        for (v, want) in [
            (json!("none"), Msaa::None),
            (json!("x2"), Msaa::X2),
            (json!("x4"), Msaa::X4),
            (json!("x8"), Msaa::X8),
            (json!("nope"), Msaa::None),
            (json!(4), Msaa::None),
        ] {
            assert_eq!(Msaa::parse(Some(&v)), want, "{v}");
        }
        assert_eq!(Msaa::parse(None), Msaa::None);
        assert_eq!(Settings::default().msaa, Msaa::None);
    }

    #[test]
    fn shadows_and_pcss_read_we_levels_and_default_to_medium_plain() {
        use crate::scene::ShadowQuality;
        let dir = std::env::temp_dir().join(format!("rust_lwpe_ctl_shadows_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("settings.json");
        assert_eq!(Settings::default().shadows, ShadowQuality::Medium);
        assert!(!Settings::default().pcss);
        std::fs::write(&p, r#"{"shadows":"ultra","pcss":true}"#).unwrap();
        let s = load_settings_from(&p);
        assert_eq!(s.shadows, ShadowQuality::Ultra);
        assert!(s.pcss);
        std::fs::write(&p, r#"{"shadows":"disabled","pcss":"yes"}"#).unwrap();
        let s = load_settings_from(&p);
        assert_eq!(s.shadows, ShadowQuality::Off);
        assert!(!s.pcss);
        std::fs::write(&p, r#"{"shadows":"bogus"}"#).unwrap();
        assert_eq!(load_settings_from(&p).shadows, ShadowQuality::Medium);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ssao_reads_we_levels_and_defaults_to_disabled() {
        use crate::scene::SsaoQuality;
        let dir = std::env::temp_dir().join(format!("rust_lwpe_ctl_ssao_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("settings.json");
        assert_eq!(Settings::default().ssao, SsaoQuality::Disabled);
        assert_eq!(load_settings_from(&p).ssao, SsaoQuality::Disabled);
        for (raw, want) in [
            (r#"{"ssao":"disabled"}"#, SsaoQuality::Disabled),
            (r#"{"ssao":"low"}"#, SsaoQuality::Disabled),
            (r#"{"ssao":"medium"}"#, SsaoQuality::Medium),
            (r#"{"ssao":"high"}"#, SsaoQuality::High),
            (r#"{"ssao":"ultra"}"#, SsaoQuality::Ultra),
            (r#"{"ssao":"bogus"}"#, SsaoQuality::Disabled),
            (r#"{"ssao":4}"#, SsaoQuality::Disabled),
        ] {
            std::fs::write(&p, raw).unwrap();
            assert_eq!(load_settings_from(&p).ssao, want, "{raw}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn volumetrics_reads_we_levels_and_defaults_to_medium() {
        use crate::scene::VolumetricsQuality as Q;
        let dir = std::env::temp_dir().join(format!("rust_lwpe_ctl_volumetrics_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("settings.json");
        assert_eq!((Settings::default().volumetrics, load_settings_from(&p).volumetrics), (Q::Medium, Q::Medium));
        for (raw, want) in [("\"disabled\"", Q::Disabled), ("\"low\"", Q::Low), ("\"medium\"", Q::Medium), ("\"high\"", Q::High), ("\"ultra\"", Q::Ultra), ("\"bogus\"", Q::Medium), ("4", Q::Medium)] {
            std::fs::write(&p, format!("{{\"volumetrics\":{raw}}}")).unwrap();
            assert_eq!(load_settings_from(&p).volumetrics, want, "{raw}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflection_defaults_to_true_and_reads_json_bool() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_ctl_reflection_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("settings.json");
        assert!(Settings::default().reflection);
        assert!(load_settings_from(&p).reflection);
        std::fs::write(&p, r#"{}"#).unwrap();
        assert!(load_settings_from(&p).reflection);
        std::fs::write(&p, r#"{"reflection":false}"#).unwrap();
        assert!(!load_settings_from(&p).reflection);
        std::fs::write(&p, r#"{"reflection":true}"#).unwrap();
        assert!(load_settings_from(&p).reflection);
        std::fs::write(&p, r#"{"reflection":"no"}"#).unwrap();
        assert!(load_settings_from(&p).reflection);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn process_priority_never_raises_existing_lower_nice() {
        assert_eq!(parse_nice_from_stat("123 (rust (lwpe)) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 35 15 1"), Some(15));
        assert_eq!(parse_nice_from_stat("123 (rust-lwpe) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 20 0 1"), Some(0));
        assert_eq!(parse_nice_from_stat("bad"), None);
        assert!(should_lower_nice(None, 10));
        assert!(should_lower_nice(Some(0), 10));
        assert!(should_lower_nice(Some(9), 10));
        assert!(!should_lower_nice(Some(10), 10));
        assert!(!should_lower_nice(Some(15), 10));
    }

    #[test]
    fn process_priority_reads_we_levels_maps_nice_target_and_defaults_to_normal() {
        for (v, want) in [
            (json!("normal"), ProcessPriority::Normal),
            (json!("belownormal"), ProcessPriority::BelowNormal),
            (json!("below_normal"), ProcessPriority::Normal),
            (json!("high"), ProcessPriority::Normal),
            (json!(3), ProcessPriority::Normal),
        ] {
            assert_eq!(ProcessPriority::parse(Some(&v)), want, "{v}");
        }
        assert_eq!(ProcessPriority::parse(None), ProcessPriority::Normal);
        assert_eq!(ProcessPriority::default(), ProcessPriority::Normal);
        assert_eq!(ProcessPriority::Normal.nice_target(), None);
        assert_eq!(ProcessPriority::BelowNormal.nice_target(), Some(10));
        ProcessPriority::Normal.apply();

        let p = std::env::temp_dir().join(format!("rust_lwpe_settings_prio_test_{}.json", std::process::id()));
        for (raw, want) in [
            (r#"{}"#, ProcessPriority::Normal),
            (r#"{"process_priority":"normal"}"#, ProcessPriority::Normal),
            (r#"{"process_priority":"belownormal"}"#, ProcessPriority::BelowNormal),
            (r#"{"process_priority":"bogus"}"#, ProcessPriority::Normal),
        ] {
            std::fs::write(&p, raw).unwrap();
            assert_eq!(load_settings_from(&p).process_priority, want, "{raw}");
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn media_blocklist_parses_array_dedupes_and_enforces_limits() {
        assert!(parse_media_blocklist(None).is_empty());
        assert!(parse_media_blocklist(Some(&json!(null))).is_empty());
        assert!(parse_media_blocklist(Some(&json!("spotify"))).is_empty());
        assert!(parse_media_blocklist(Some(&json!(42))).is_empty());
        let overlong = "x".repeat(crate::media::MAX_BLOCKLIST_ENTRY_LEN + 1);
        let parsed = parse_media_blocklist(Some(&json!(["  Spotify ", "spotify", "", "   ", 12, true, overlong, "vlc"])));
        assert_eq!(parsed, vec!["Spotify".to_string(), "vlc".to_string()]);
        let many: Vec<String> = (0..crate::media::MAX_BLOCKLIST_ENTRIES + 10).map(|i| format!("app{i}")).collect();
        assert_eq!(parse_media_blocklist(Some(&json!(many))).len(), crate::media::MAX_BLOCKLIST_ENTRIES);

        let p = std::env::temp_dir().join(format!("rust_lwpe_settings_blocklist_{}.json", std::process::id()));
        std::fs::write(&p, r#"{"media_blocklist":["  Chromium ","chromium","VLC"]}"#).unwrap();
        let s = load_settings_from(&p);
        let _ = std::fs::remove_file(&p);
        assert_eq!(s.media_blocklist, vec!["Chromium".to_string(), "VLC".to_string()]);
        assert!(Settings::default().media_blocklist.is_empty());
    }

    #[test]
    fn settings_load_parses_fix_for_kde_and_clamps_fps() {
        let p = std::env::temp_dir().join("rust_lwpe_settings_test.json");
        std::fs::write(&p, r#"{"fix_for_kde":true,"fps":999,"output":"  DP-1  ","discrete_gpu":true,"wallpaper_engine":" /g/wallpaper_engine "}"#).unwrap();
        let s = load_settings_from(&p);
        let _ = std::fs::remove_file(&p);
        assert!(s.fix_for_kde);
        assert_eq!(s.layer_level(), LayerLevel::Bottom);
        assert_eq!(s.fps, 240.0);
        assert_eq!(Settings::default().layer_level(), LayerLevel::Above);
        assert_eq!(Settings { override_wallpaper: false, ..Settings::default() }.layer_level(), LayerLevel::Background);
        assert_eq!(s.output.as_deref(), Some("DP-1"));
        assert!(s.discrete_gpu);
        assert_eq!(s.wallpaper_engine, Some(PathBuf::from("/g/wallpaper_engine")));
        assert!(s.playback_each);
        assert_eq!(s.displays, Value::Null);
        assert_eq!(s.post_processing, PostProcessing::Enabled);
        assert_eq!(s.resolution, TextureResolution::Full);
        assert_eq!(s.msaa, Msaa::None);
        assert_eq!(s.process_priority, ProcessPriority::Normal);
        std::fs::write(&p, r#"{"playback_screens":"all","displays":{"Acme X":{"mode":"own"}},"override_wallpaper":false,"resolution":"half","msaa":"x4"}"#).unwrap();
        let s = load_settings_from(&p);
        assert!(!s.override_wallpaper);
        let _ = std::fs::remove_file(&p);
        assert!(!s.playback_each);
        assert_eq!(s.displays["Acme X"]["mode"], "own");
        assert_eq!(s.resolution, TextureResolution::Half);
        assert_eq!(s.msaa, Msaa::X4);
        std::fs::write(&p, r#"{"resolution":"auto"}"#).unwrap();
        let s = load_settings_from(&p);
        let _ = std::fs::remove_file(&p);
        assert_eq!(s.resolution, TextureResolution::Auto);
    }

    #[test]
    fn audio_output_device_validates_and_defaults_to_none() {
        let p = std::env::temp_dir().join(format!("rust_lwpe_settings_audio_out_{}.json", std::process::id()));
        assert_eq!(Settings::default().audio_output_device, None);
        for (raw, want) in [
            (r#"{}"#, None),
            (r#"{"audio_output_device":null}"#, None),
            (r#"{"audio_output_device":""}"#, None),
            (r#"{"audio_output_device":"default"}"#, None),
            (r#"{"audio_output_device":"Default"}"#, None),
            (r#"{"audio_output_device":"--device=evil"}"#, None),
            (r#"{"audio_output_device":"-d"}"#, None),
            (r#"{"audio_output_device":"bad\nsink"}"#, None),
            (r#"{"audio_output_device":"bad sink"}"#, None),
            (r#"{"audio_output_device":42}"#, None),
            (r#"{"audio_output_device":"  alsa_output.pci-0000_06_00.6.analog-stereo  "}"#, Some("alsa_output.pci-0000_06_00.6.analog-stereo")),
        ] {
            std::fs::write(&p, raw).unwrap();
            assert_eq!(load_settings_from(&p).audio_output_device.as_deref(), want, "{raw}");
        }
        let too_long = format!(r#"{{"audio_output_device":"{}"}}"#, "a".repeat(crate::sound::MAX_OUTPUT_DEVICE_LEN + 1));
        std::fs::write(&p, too_long).unwrap();
        assert_eq!(load_settings_from(&p).audio_output_device, None);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn settings_load_parses_and_validates_audio_input_settings() {
        let p = std::env::temp_dir().join(format!("rust_lwpe_audio_input_settings_{}.json", std::process::id()));
        std::fs::write(&p, r#"{"audioinputdevice":"alsa_output.test.monitor","audioinputvolume":120,"audioinputthreshold":3.5}"#).unwrap();
        let s = load_settings_from(&p);
        assert_eq!(s.audio_input, AudioInputSettings { device: Some("alsa_output.test.monitor".into()), volume: 120.0, threshold: 3.5 });

        std::fs::write(&p, r#"{"audioinputdevice":"--bad","audioinputvolume":500,"audioinputthreshold":-2}"#).unwrap();
        let s = load_settings_from(&p);
        assert_eq!(s.audio_input, AudioInputSettings { device: None, volume: 200.0, threshold: 0.0 });

        std::fs::write(&p, r#"{"audioinputdevice":"default"}"#).unwrap();
        let s = load_settings_from(&p);
        assert_eq!(s.audio_input, AudioInputSettings::default());

        std::fs::write(&p, r#"{}"#).unwrap();
        let s = load_settings_from(&p);
        let _ = std::fs::remove_file(&p);
        assert_eq!(s.audio_input, AudioInputSettings::default());
    }

    #[test]
    fn sound_is_muted_by_default_and_playback_rules_read_old_keys() {
        assert!(Settings::default().muted);
        assert_eq!(Settings::default().rules, Rules { focused: Action::Run, maximized: Action::Pause, fullscreen: Action::Stop, audio: Action::Mute, battery: Action::Run, sleep: Action::Stop });
        let p = std::env::temp_dir().join("rust_lwpe_settings_rules_test.json");
        for (json, want) in [
            (r#"{"playback_focused":"pause","playback_maximized":"play","playback_fullscreen":"mute","playback_audio":"stop","fullscreen":"stop"}"#, Rules { focused: Action::Pause, maximized: Action::Run, fullscreen: Action::Mute, audio: Action::Stop, battery: Action::Run, sleep: Action::Stop }),
            (r#"{"fullscreen":"play","mute_fullscreen":true,"auto_mute":false}"#, Rules { fullscreen: Action::Mute, audio: Action::Run, ..Rules::default() }),
            (r#"{"fullscreen":"play","mute_fullscreen":false}"#, Rules { fullscreen: Action::Run, ..Rules::default() }),
            (r#"{"pause_fullscreen":false}"#, Rules { fullscreen: Action::Mute, ..Rules::default() }),
            (r#"{"fullscreen":"pause","pause_fullscreen":false}"#, Rules { fullscreen: Action::Pause, ..Rules::default() }),
            (r#"{"playback_fullscreen":"play"}"#, Rules { fullscreen: Action::Run, ..Rules::default() }),
            (r#"{"playback_fullscreen":"bogus","playback_audio":"bogus","playback_sleep":"bogus"}"#, Rules::default()),
            (r#"{"playback_battery":"pause"}"#, Rules { battery: Action::Pause, ..Rules::default() }),
            (r#"{"playback_sleep":"play"}"#, Rules { sleep: Action::Run, ..Rules::default() }),
            (r#"{"playback_sleep":"mute"}"#, Rules { sleep: Action::Mute, ..Rules::default() }),
            (r#"{"playback_sleep":"pause"}"#, Rules { sleep: Action::Pause, ..Rules::default() }),
            (r#"{"playback_sleep":"stop"}"#, Rules { sleep: Action::Stop, ..Rules::default() }),
        ] {
            std::fs::write(&p, json).unwrap();
            assert_eq!(load_settings_from(&p).rules, want, "{json}");
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn application_rules_parse_validate_and_enforce_bounds() {
        assert!(parse_application_rules(None).is_empty());
        assert!(parse_application_rules(Some(&json!(null))).is_empty());
        assert!(parse_application_rules(Some(&json!("firefox"))).is_empty());
        let overlong = "x".repeat(MAX_APPLICATION_RULE_APP_LEN + 1);
        let max_valid = "a".repeat(MAX_APPLICATION_RULE_APP_LEN);
        let parsed = parse_application_rules(Some(&json!([
            {"app": "  Firefox  ", "condition": "maximized", "action": "play"},
            {"app": "", "condition": "running", "action": "stop"},
            {"app": "   ", "condition": "running", "action": "stop"},
            {"app": "bad\napp", "condition": "running", "action": "stop"},
            {"app": "bad\0app", "condition": "running", "action": "stop"},
            {"app": overlong, "condition": "running", "action": "stop"},
            {"app": max_valid, "condition": "running", "action": "mute"},
            {"app": "vlc", "condition": "Audio", "action": "pause"},
            {"app": "vlc", "condition": "bogus", "action": "pause"},
            {"app": "vlc", "condition": "focused", "action": "bogus"},
            {"app": 42, "condition": "focused", "action": "pause"},
            "not an object",
            {"app": "blender", "condition": "running", "action": "stop"},
            {"app": "mpv", "condition": "fullscreen", "action": "pause"},
        ])));
        assert_eq!(parsed, vec![
            ApplicationRule { app: "Firefox".into(), condition: AppCondition::Maximized, action: RuleAction::Playback(Action::Run) },
            ApplicationRule { app: max_valid, condition: AppCondition::Running, action: RuleAction::Playback(Action::Mute) },
            ApplicationRule { app: "blender".into(), condition: AppCondition::Running, action: RuleAction::Playback(Action::Stop) },
            ApplicationRule { app: "mpv".into(), condition: AppCondition::Fullscreen, action: RuleAction::Playback(Action::Pause) },
        ]);

        let many: Vec<Value> = (0..MAX_APPLICATION_RULES + 10)
            .map(|i| json!({"app": format!("app{i}"), "condition": "running", "action": "pause"}))
            .collect();
        assert_eq!(parse_application_rules(Some(&json!(many))).len(), MAX_APPLICATION_RULES);

        let p = std::env::temp_dir().join(format!("rust_lwpe_app_rules_{}.json", std::process::id()));
        std::fs::write(&p, r#"{"application_rules":[{"app":"steam_app_","condition":"fullscreen","action":"stop"}]}"#).unwrap();
        let s = load_settings_from(&p);
        let _ = std::fs::remove_file(&p);
        assert_eq!(s.application_rules, vec![ApplicationRule { app: "steam_app_".into(), condition: AppCondition::Fullscreen, action: RuleAction::Playback(Action::Stop) }]);
        assert!(Settings::default().application_rules.is_empty());
    }

    #[test]
    fn load_rules_parse_their_target_and_drop_invalid_ones() {
        let parse = |rule: Value| parse_application_rules(Some(&json!([rule]))).pop().map(|r| r.action);
        let load = |action: &str, file: &str| parse(json!({"app": "obs", "condition": "running", "action": action, "file": file}));
        let longest = "w".repeat(MAX_APPLICATION_RULE_FILE_LEN);
        for file in ["3648491942", "/home/u/My wallpapers/rain", longest.as_str()] {
            assert_eq!(load("loadwallpaper", file), Some(RuleAction::Load(LoadTarget::Wallpaper(file.into()))));
        }
        assert_eq!(load("loadplaylist", "Night mix"), Some(RuleAction::Load(LoadTarget::Playlist("Night mix".into()))));
        assert_eq!(load("loadprofile", "Dual monitors"), Some(RuleAction::Load(LoadTarget::Profile("Dual monitors".into()))));

        let overlong = "w".repeat(MAX_APPLICATION_RULE_FILE_LEN + 1);
        for action in ["loadwallpaper", "loadplaylist", "loadprofile"] {
            for bad in ["", "   ", "a\nb", "a\0b", overlong.as_str()] {
                assert_eq!(load(action, bad), None, "{action} {bad:?}");
            }
            assert_eq!(parse(json!({"app": "obs", "condition": "running", "action": action})), None);
            assert_eq!(parse(json!({"app": "obs", "condition": "running", "action": action, "file": 42})), None);
        }
        for action in ["loadplaylist", "loadprofile"] {
            for bad in ["../evil", "a/b", "a\\b", ".hidden", ".."] {
                assert_eq!(load(action, bad), None, "{action} {bad:?}");
            }
        }
        assert_eq!(load("LoadWallpaper", "42"), None);

        // `file` means nothing to the playback actions, even an invalid one.
        assert_eq!(load("pause", "../evil"), Some(RuleAction::Playback(Action::Pause)));
    }

    fn load_rule(app: &str, condition: AppCondition, id: &str) -> ApplicationRule {
        ApplicationRule { app: app.into(), condition, action: RuleAction::Load(LoadTarget::Wallpaper(id.into())) }
    }

    #[test]
    fn load_rules_match_each_condition_and_the_first_in_the_list_wins() {
        let ws = |focused, maximized, fullscreen| WinState { focused, maximized, fullscreen };
        let (idle, focused, maximized, fullscreen) = (ws(false, false, false), ws(true, false, false), ws(false, true, false), ws(false, false, true));
        let matched = |rules: &[ApplicationRule], windows: &[(&str, WinState)], audio: &[&str]| {
            let audio: Vec<String> = audio.iter().map(|n| n.to_string()).collect();
            matching_load_rule(rules, windows.iter().copied(), &audio).cloned()
        };
        let wallpaper = |id: &str| Some(LoadTarget::Wallpaper(id.into()));

        for (condition, meets, misses) in [
            (AppCondition::Focused, focused, maximized),
            (AppCondition::Maximized, maximized, focused),
            (AppCondition::Fullscreen, fullscreen, maximized),
        ] {
            let rules = [load_rule("mpv", condition, "1")];
            assert_eq!(matched(&rules, &[("mpv", meets)], &[]), wallpaper("1"), "{condition:?}");
            assert_eq!(matched(&rules, &[("mpv", misses)], &["mpv"]), None, "{condition:?}");
            assert_eq!(matched(&rules, &[("kitty", meets)], &[]), None, "{condition:?}");
        }
        let running = [load_rule("mpv", AppCondition::Running, "1")];
        assert_eq!(matched(&running, &[("io.MPV.Mpv", idle)], &[]), wallpaper("1"));
        assert_eq!(matched(&running, &[], &["mpv"]), None);
        let audio = [load_rule("spotify", AppCondition::Audio, "1")];
        assert_eq!(matched(&audio, &[], &["Spotify"]), wallpaper("1"));
        assert_eq!(matched(&audio, &[("spotify", focused)], &[]), None);

        // List order decides, not window order, and a rule that does not match is passed over.
        let ordered = [
            ApplicationRule { app: "game".into(), condition: AppCondition::Audio, action: RuleAction::Load(LoadTarget::Profile("Play".into())) },
            load_rule("code", AppCondition::Running, "2"),
            load_rule("mpv", AppCondition::Focused, "3"),
        ];
        assert_eq!(matched(&ordered, &[("mpv", focused), ("code", idle)], &[]), wallpaper("2"));
        assert_eq!(matched(&ordered, &[("mpv", focused), ("code", idle)], &["game"]), Some(LoadTarget::Profile("Play".into())));
        assert_eq!(matched(&ordered, &[("mpv", focused)], &[]), wallpaper("3"));
        assert_eq!(matched(&ordered, &[("mpv", idle)], &[]), None);
        assert_eq!(matched(&[], &[("mpv", focused)], &["mpv"]), None);
    }

    #[test]
    fn load_and_playback_rules_apply_independently() {
        let r = Rules::default();
        let on = WinState { focused: true, maximized: true, fullscreen: false };
        let playback = |action| ApplicationRule { app: "mpv".into(), condition: AppCondition::Maximized, action: RuleAction::Playback(action) };
        let load = load_rule("mpv", AppCondition::Maximized, "1");
        let act = |rules: &[ApplicationRule]| action_with_apps(r, rules, [("mpv", on)], Some(false), false, false);

        // A load rule neither exempts the window from the global rule nor hides a playback rule below it.
        assert_eq!(act(std::slice::from_ref(&load)), r.maximized);
        assert_eq!(act(&[load.clone(), playback(Action::Run)]), Action::Run);
        assert_eq!(act(&[load.clone(), playback(Action::Mute)]), Action::Mute);
        // Nor does a playback rule hide the load rule.
        assert_eq!(matching_load_rule(&[playback(Action::Mute), load], [("mpv", on)], &[]), Some(&LoadTarget::Wallpaper("1".into())));
        assert_eq!(matching_load_rule(&[playback(Action::Mute)], [("mpv", on)], &[]), None);
    }

    #[test]
    fn application_rule_app_matching_is_case_insensitive_and_rejects_invalid_inputs() {
        assert!(app_matches("firefox", "org.mozilla.firefox"));
        assert!(app_matches("  FIREFOX  ", "firefox.desktop"));
        assert!(app_matches("steam_app_", "Steam_App_1091500"));
        assert!(!app_matches("vlc", "org.mozilla.firefox"));
        assert!(!app_matches("firefox", ""));
        assert!(!app_matches("firefox", "   "));
        assert!(!app_matches("", "org.mozilla.firefox"));
        assert!(!app_matches("   ", "org.mozilla.firefox"));
        assert!(!app_matches("fire\nfox", "org.mozilla.firefox"));
        assert!(!app_matches("fire\0fox", "org.mozilla.firefox"));
        assert!(!app_matches(&"a".repeat(MAX_APPLICATION_RULE_APP_LEN + 1), &"a".repeat(MAX_APPLICATION_RULE_APP_LEN + 1)));
    }

    #[test]
    fn application_rules_override_global_condition_per_window_and_respect_precedence() {
        let r = Rules::default();
        let rule = |app: &str, condition: AppCondition, action: Action| ApplicationRule { app: app.into(), condition, action: RuleAction::Playback(action) };
        let ws = |focused, maximized, fullscreen| WinState { focused, maximized, fullscreen };

        // Global maximized=Pause, Firefox maximized=Run -> Run when only Firefox is maximized.
        let rules_ff = [rule("firefox", AppCondition::Maximized, Action::Run)];
        assert_eq!(action_with_apps(r, &rules_ff, [("org.mozilla.firefox", ws(true, true, false))], Some(false), false, false), Action::Run);

        // Firefox exempted, another window maximized -> global Pause wins across windows.
        assert_eq!(action_with_apps(r, &rules_ff, [("org.mozilla.firefox", ws(true, true, false)), ("code", ws(true, true, false))], Some(false), false, false), Action::Pause);

        // Global fullscreen=Stop, mpv fullscreen=Mute -> Mute overrides Stop for mpv.
        let rules_mpv = [rule("mpv", AppCondition::Fullscreen, Action::Mute)];
        assert_eq!(action_with_apps(r, &rules_mpv, [("mpv", ws(true, false, true))], Some(false), false, false), Action::Mute);

        // Running rule applies even when the window is unfocused.
        let rules_blender = [rule("blender", AppCondition::Running, Action::Stop)];
        assert_eq!(action_with_apps(r, &rules_blender, [("blender", ws(false, false, false))], Some(false), false, false), Action::Stop);
        assert_eq!(action_with_apps(r, &rules_blender, [("org.mozilla.firefox", ws(true, false, false))], Some(false), false, false), Action::Run);

        // Running rule folds with global window rules rather than disabling them.
        let rules_obs = [rule("obs", AppCondition::Running, Action::Run)];
        assert_eq!(action_with_apps(r, &rules_obs, [("com.obsproject.Studio", ws(true, false, true))], Some(false), false, false), Action::Stop);

        // Focused override applies to focused condition.
        let rules_focus = [rule("godot", AppCondition::Focused, Action::Pause)];
        assert_eq!(action_with_apps(r, &rules_focus, [("org.godotengine.Editor", ws(true, false, false))], Some(false), false, false), Action::Pause);

        // First matching rule wins for the same (window, condition), enabling specific exceptions before broad rules.
        let rules_order = [
            rule("code-insiders", AppCondition::Maximized, Action::Run),
            rule("code", AppCondition::Maximized, Action::Pause),
        ];
        assert_eq!(action_with_apps(r, &rules_order, [("code-insiders", ws(true, true, false))], Some(false), false, false), Action::Run);
        assert_eq!(action_with_apps(r, &rules_order, [("code", ws(true, true, false))], Some(false), false, false), Action::Pause);

        // System-wide rules (audio, battery, sleep) still apply alongside a "play" window override.
        assert_eq!(action_with_apps(r, &rules_ff, [("org.mozilla.firefox", ws(true, true, false))], Some(true), false, false), Action::Mute);
        assert_eq!(action_with_apps(Rules { battery: Action::Pause, ..r }, &rules_ff, [("org.mozilla.firefox", ws(true, true, false))], Some(false), true, false), Action::Pause);
        assert_eq!(action_with_apps(r, &rules_ff, [("org.mozilla.firefox", ws(true, true, false))], Some(false), false, true), Action::Stop);

        // Empty app_id never matches an application rule, so global defaults still apply.
        assert_eq!(action_with_apps(r, &rules_ff, [("", ws(true, true, false))], Some(false), false, false), Action::Pause);
    }

    #[test]
    fn audio_condition_parses_from_settings_json() {
        let parsed = parse_application_rules(Some(&json!([{"app": "vlc", "condition": "audio", "action": "pause"}])));
        assert_eq!(parsed, vec![ApplicationRule { app: "vlc".into(), condition: AppCondition::Audio, action: RuleAction::Playback(Action::Pause) }]);
        for c in [AppCondition::Running, AppCondition::Focused, AppCondition::Maximized, AppCondition::Fullscreen, AppCondition::Audio] {
            assert_eq!(AppCondition::parse(c.as_str()), Some(c));
        }
    }

    #[test]
    fn audio_rules_match_apps_playing_audio_and_the_strongest_action_wins() {
        let r = Rules::default();
        let rule = |app: &str, condition: AppCondition, action: Action| ApplicationRule { app: app.into(), condition, action: RuleAction::Playback(action) };
        let ws = |focused, maximized, fullscreen| WinState { focused, maximized, fullscreen };
        let playing = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let act = |rules: &[ApplicationRule], windows: &[(&str, WinState)], audio: &[&str], loud| {
            action_with_apps_and_audio(r, rules, windows.iter().copied(), &playing(audio), loud, false, false)
        };
        let spotify = [rule("spotify", AppCondition::Audio, Action::Pause)];

        // No window is needed, and matching is a case-insensitive substring of any name.
        assert_eq!(act(&spotify, &[], &["Spotify"], Some(false)), Action::Pause);
        assert_eq!(act(&spotify, &[], &["audio", "com.SPOTIFY.Client"], Some(false)), Action::Pause);
        assert_eq!(act(&spotify, &[], &["firefox"], Some(false)), Action::Run);
        assert_eq!(act(&spotify, &[], &[], Some(false)), Action::Run);

        // A window alone does not meet the audio condition.
        assert_eq!(act(&spotify, &[("spotify", ws(true, false, false))], &[], Some(false)), Action::Run);

        // The first matching audio rule wins for a name.
        let ordered = [rule("mpv-music", AppCondition::Audio, Action::Run), rule("mpv", AppCondition::Audio, Action::Stop)];
        assert_eq!(act(&ordered, &[], &["mpv-music"], Some(false)), Action::Run);
        assert_eq!(act(&ordered, &[], &["mpv"], Some(false)), Action::Stop);

        // Against each window condition and "running", the stronger action wins either way round.
        for (condition, window) in [
            (AppCondition::Focused, ws(true, false, false)),
            (AppCondition::Maximized, ws(false, true, false)),
            (AppCondition::Fullscreen, ws(false, false, true)),
            (AppCondition::Running, ws(false, false, false)),
        ] {
            for (on_window, on_audio) in [(Action::Stop, Action::Mute), (Action::Mute, Action::Stop), (Action::Run, Action::Pause)] {
                let both = [rule("game", condition, on_window), rule("game", AppCondition::Audio, on_audio)];
                assert_eq!(act(&both, &[("game", window)], &["game"], Some(false)), on_window.max(on_audio), "{condition:?}");
            }
        }

        // `loud` leaves out apps with a "play" rule, so here another app was heard.
        let exempt = [rule("spotify", AppCondition::Audio, Action::Run)];
        assert_eq!(act(&exempt, &[], &["spotify"], Some(true)), Action::Mute);

        // With no apps playing, the result is that of action_with_apps.
        let windows = [("spotify", ws(true, true, false))];
        for loud in [None, Some(false), Some(true)] {
            assert_eq!(act(&spotify, &windows, &[], loud), action_with_apps(r, &spotify, windows, loud, false, false));
        }
    }

    #[test]
    fn unfocused_maximized_and_fullscreen_match_only_app_rules() {
        let r = Rules::default();
        let rule = |app: &str, condition: AppCondition, action: Action| ApplicationRule { app: app.into(), condition, action: RuleAction::Playback(action) };
        let ws = |focused, maximized, fullscreen| WinState { focused, maximized, fullscreen };

        // Unfocused maximized/fullscreen with no matching app rule does not fire global rules.
        assert_eq!(action_with_apps(r, &[], [("code", ws(false, true, false))], Some(false), false, false), Action::Run);
        assert_eq!(action_with_apps(r, &[], [("mpv", ws(false, false, true))], Some(false), false, false), Action::Run);
        assert_eq!(action_with_apps(r, &[], [("mpv", ws(false, true, true))], Some(false), false, false), Action::Run);

        // Unfocused maximized/fullscreen with a matching app rule fires that app rule.
        let max_pause = [rule("mpv", AppCondition::Maximized, Action::Pause)];
        let fs_stop = [rule("mpv", AppCondition::Fullscreen, Action::Stop)];
        let fs_mute = [rule("mpv", AppCondition::Fullscreen, Action::Mute)];
        assert_eq!(action_with_apps(r, &max_pause, [("mpv", ws(false, true, false)), ("kitty", ws(true, false, false))], Some(false), false, false), Action::Pause);
        assert_eq!(action_with_apps(r, &fs_stop, [("mpv", ws(false, false, true)), ("kitty", ws(true, false, false))], Some(false), false, false), Action::Stop);
        assert_eq!(action_with_apps(r, &fs_mute, [("mpv", ws(false, false, true)), ("kitty", ws(true, false, false))], Some(false), false, false), Action::Mute);

        // Unfocused window matching a maximized app rule does not leak global fullscreen=Stop.
        assert_eq!(action_with_apps(r, &max_pause, [("mpv", ws(false, true, true))], Some(false), false, false), Action::Pause);

        // First matching rule wins while unfocused too (specific Play exception before broader Pause).
        let rules_order = [
            rule("code-insiders", AppCondition::Maximized, Action::Run),
            rule("code", AppCondition::Maximized, Action::Pause),
        ];
        assert_eq!(action_with_apps(r, &rules_order, [("code-insiders", ws(false, true, false))], Some(false), false, false), Action::Run);
        assert_eq!(action_with_apps(r, &rules_order, [("code", ws(false, true, false))], Some(false), false, false), Action::Pause);

        // Focused maximized with Play rule still exempts the app from global maximized=Pause.
        let exempt_mpv = [rule("mpv", AppCondition::Maximized, Action::Run)];
        assert_eq!(action_with_apps(r, &exempt_mpv, [("mpv", ws(true, true, false))], Some(false), false, false), Action::Run);
        assert_eq!(action_with_apps(r, &exempt_mpv, [("mpv", ws(false, true, false))], Some(false), false, false), Action::Run);
    }

    #[test]
    fn the_strongest_matching_rule_wins() {
        let r = Rules::default();
        let ws = |focused, maximized, fullscreen| WinState { focused, maximized, fullscreen };
        assert_eq!(action(r, ws(false, false, false), Some(false), false, false), Action::Run);
        assert_eq!(action(r, ws(false, true, false), Some(false), false, false), Action::Run);
        assert_eq!(action(r, ws(false, false, true), Some(false), false, false), Action::Run);
        assert_eq!(action(r, ws(true, false, false), Some(false), false, false), Action::Run);
        assert_eq!(action(r, ws(true, true, false), Some(false), false, false), Action::Pause);
        assert_eq!(action(r, ws(true, true, true), Some(true), false, false), Action::Stop);
        assert_eq!(action(r, ws(true, false, false), Some(true), false, false), Action::Mute);
        assert_eq!(action(r, ws(false, false, false), None, false, false), Action::Mute);
        assert_eq!(action(Rules { audio: Action::Pause, ..r }, ws(false, false, false), None, false, false), Action::Run);
        assert_eq!(action(Rules { audio: Action::Pause, ..r }, ws(false, false, false), Some(true), false, false), Action::Pause);
        assert_eq!(action(r, ws(false, false, false), Some(false), true, false), Action::Run);
        assert_eq!(action(Rules { battery: Action::Pause, ..r }, ws(false, false, false), Some(false), true, false), Action::Pause);
        assert_eq!(action(Rules { battery: Action::Pause, ..r }, ws(true, true, true), Some(false), true, false), Action::Stop);
        assert_eq!(action(Rules { battery: Action::Stop, ..r }, ws(false, false, false), Some(false), false, false), Action::Run);
        assert_eq!(action(r, ws(false, false, false), Some(false), false, true), Action::Stop);
        assert_eq!(action(Rules { sleep: Action::Run, ..r }, ws(false, false, false), Some(false), false, true), Action::Run);
        assert_eq!(action(Rules { sleep: Action::Mute, ..r }, ws(false, false, false), Some(false), false, true), Action::Mute);
        assert_eq!(action(Rules { sleep: Action::Pause, ..r }, ws(false, false, false), Some(false), false, true), Action::Pause);
        assert_eq!(action(Rules { sleep: Action::Pause, fullscreen: Action::Stop, ..r }, ws(true, true, true), Some(false), false, true), Action::Stop);
        assert_eq!(action(Rules { sleep: Action::Mute, battery: Action::Pause, ..r }, ws(false, false, false), Some(false), true, true), Action::Pause);
        assert_eq!(action(Rules { sleep: Action::Stop, ..r }, ws(false, false, false), Some(false), false, false), Action::Run);
    }

    #[test]
    fn parse_hypr_and_sway_dpms_handle_valid_fallback_and_bad_entries() {
        let hypr = r#"[
            {"name":"eDP-1","dpmsStatus":true},
            {"name":"DP-1","dpmsStatus":false},
            {"name":"","dpmsStatus":false},
            {"name":"DP-2"},
            {"name":"DP-3","dpmsStatus":"no"},
            {"dpmsStatus":false},
            42
        ]"#;
        assert_eq!(parse_hypr_dpms(hypr), Some(HashMap::from([("eDP-1".to_string(), false), ("DP-1".to_string(), true)])));
        assert_eq!(parse_hypr_dpms("not json"), None);
        assert_eq!(parse_hypr_dpms("{}"), None);

        let sway = br#"[
            {"name":"eDP-1","dpms":true},
            {"name":"DP-1","dpms":false,"power":true},
            {"name":"DP-2","power":false},
            {"name":"DP-3","power":true},
            {"name":"DP-4"},
            {"name":"","dpms":false},
            {"dpms":false}
        ]"#;
        assert_eq!(
            parse_sway_dpms(sway),
            Some(HashMap::from([
                ("eDP-1".to_string(), false),
                ("DP-1".to_string(), true),
                ("DP-2".to_string(), true),
                ("DP-3".to_string(), false),
            ]))
        );
        assert_eq!(parse_sway_dpms(b"nope"), None);
        assert_eq!(parse_sway_dpms(b"{}"), None);
        assert_eq!(parse_hypr_dpms(r#"[{"name":"DP-1"}]"#), None);
        assert_eq!(parse_sway_dpms(br#"[{"name":"DP-1"}]"#), None);
    }

    #[test]
    fn query_hypr_and_sway_dpms_validate_ipc_over_unix_sockets() {
        use std::io::Read;
        let dir = std::env::temp_dir().join(format!("lwpe-dpms-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let serve = |name: &str, handler: fn(UnixStream)| {
            let path = dir.join(name);
            let listener = UnixListener::bind(&path).unwrap();
            let handle = std::thread::spawn(move || {
                if let Ok((stream, _)) = listener.accept() {
                    handler(stream);
                }
            });
            (path, handle)
        };

        let (hypr_ok, h1) = serve("h.sock", |mut s| {
            let mut req = [0u8; 10];
            s.read_exact(&mut req).unwrap();
            assert_eq!(&req, b"j/monitors");
            s.write_all(br#"[{"name":"DP-1","dpmsStatus":false},{"name":"eDP-1","dpmsStatus":true}]"#).unwrap();
        });
        assert_eq!(query_hypr_dpms(&hypr_ok), Some(HashMap::from([("DP-1".to_string(), true), ("eDP-1".to_string(), false)])));
        h1.join().unwrap();

        let (hypr_big, h2) = serve("hb.sock", |mut s| {
            let mut req = [0u8; 10];
            let _ = s.read_exact(&mut req);
            let payload = vec![b' '; DPMS_MAX_BYTES + 16];
            let _ = s.write_all(&payload);
        });
        assert_eq!(query_hypr_dpms(&hypr_big), None);
        h2.join().unwrap();

        let (sway_ok, s1) = serve("s.sock", |mut s| {
            let mut req = [0u8; 14];
            s.read_exact(&mut req).unwrap();
            assert_eq!(&req[..6], b"i3-ipc");
            assert_eq!(u32::from_ne_bytes(req[6..10].try_into().unwrap()), 0);
            assert_eq!(u32::from_ne_bytes(req[10..14].try_into().unwrap()), 3);
            let body = br#"[{"name":"HDMI-A-1","power":false}]"#;
            s.write_all(b"i3-ipc").unwrap();
            s.write_all(&(body.len() as u32).to_ne_bytes()).unwrap();
            s.write_all(&3u32.to_ne_bytes()).unwrap();
            s.write_all(body).unwrap();
        });
        assert_eq!(query_sway_dpms(&sway_ok), Some(HashMap::from([("HDMI-A-1".to_string(), true)])));
        s1.join().unwrap();

        let (sway_magic, s2) = serve("sm.sock", |mut s| {
            let mut req = [0u8; 14];
            let _ = s.read_exact(&mut req);
            let _ = s.write_all(b"badmag\x00\x00\x00\x00\x03\x00\x00\x00");
        });
        assert_eq!(query_sway_dpms(&sway_magic), None);
        s2.join().unwrap();

        let (sway_type, s3) = serve("st.sock", |mut s| {
            let mut req = [0u8; 14];
            let _ = s.read_exact(&mut req);
            let mut hdr = Vec::from(&b"i3-ipc"[..]);
            hdr.extend_from_slice(&2u32.to_ne_bytes());
            hdr.extend_from_slice(&2u32.to_ne_bytes());
            hdr.extend_from_slice(b"[]");
            let _ = s.write_all(&hdr);
        });
        assert_eq!(query_sway_dpms(&sway_type), None);
        s3.join().unwrap();

        let (sway_big, s4) = serve("sb.sock", |mut s| {
            let mut req = [0u8; 14];
            let _ = s.read_exact(&mut req);
            let mut hdr = Vec::from(&b"i3-ipc"[..]);
            hdr.extend_from_slice(&((DPMS_MAX_BYTES as u32) + 1).to_ne_bytes());
            hdr.extend_from_slice(&3u32.to_ne_bytes());
            let _ = s.write_all(&hdr);
        });
        assert_eq!(query_sway_dpms(&sway_big), None);
        s4.join().unwrap();

        assert_eq!(query_hypr_dpms(&dir.join("missing.sock")), None);
        assert_eq!(query_sway_dpms(&dir.join("missing.sock")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drm_asleep_checks_matching_connected_connectors() {
        let root = std::env::temp_dir().join(format!("lwpe-drm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let conn = |dir_name: &str, status: Option<&str>, dpms: &str| {
            let d = root.join(dir_name);
            std::fs::create_dir_all(&d).unwrap();
            if let Some(st) = status {
                std::fs::write(d.join("status"), format!("{st}\n")).unwrap();
            }
            std::fs::write(d.join("dpms"), format!("{dpms}\n")).unwrap();
        };
        conn("card0-eDP-1", Some("connected"), "On");
        conn("card0-DP-1", Some("connected"), "Off");
        conn("card0-DP-10", Some("connected"), "Off");
        conn("card0-DP-2", Some("connected"), "Standby");
        conn("card0-DP-3", Some("connected"), "Suspend");
        conn("card0-DP-4", Some("disconnected"), "Off");
        conn("card0-DP-5", Some("connected"), "On");
        conn("card1-DP-5", Some("connected"), "Off");
        conn("card0-DP-6", Some("disconnected"), "On");
        conn("card1-DP-6", Some("connected"), "Off");
        conn("card0-HDMI-A-1", None, "Off");

        assert!(!drm_asleep(&root, "eDP-1"));
        assert!(drm_asleep(&root, "DP-1"));
        assert!(drm_asleep(&root, "DP-2"));
        assert!(drm_asleep(&root, "DP-3"));
        assert!(!drm_asleep(&root, "DP-4"));
        assert!(!drm_asleep(&root, "DP-5"));
        assert!(drm_asleep(&root, "DP-6"));
        assert!(drm_asleep(&root, "HDMI-A-1"));
        assert!(!drm_asleep(&root, "DP-9"));
        assert_eq!(drm_asleep_state(&root, "eDP-1"), Some(false));
        assert_eq!(drm_asleep_state(&root, "DP-1"), Some(true));
        assert_eq!(drm_asleep_state(&root, "DP-4"), None);
        assert_eq!(drm_asleep_state(&root, "DP-9"), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hypr_socket_rejects_empty_and_traversal_signatures() {
        let xdg = Path::new("/run/user/1000");
        assert_eq!(hypr_socket_path(xdg, ""), None);
        assert_eq!(hypr_socket_path(xdg, "."), None);
        assert_eq!(hypr_socket_path(xdg, ".."), None);
        assert_eq!(hypr_socket_path(xdg, "a/b"), None);
        assert_eq!(hypr_socket_path(xdg, "a\\b"), None);
        assert_eq!(hypr_socket_path(xdg, "../x"), None);
        assert_eq!(hypr_socket_path(xdg, "abc_123"), Some(PathBuf::from("/run/user/1000/hypr/abc_123/.socket.sock")));
    }

    #[test]
    fn on_battery_means_mains_power_is_present_and_off() {
        let root = std::env::temp_dir().join("rust_lwpe_power_test");
        let _ = std::fs::remove_dir_all(&root);
        let supply = |name: &str, kind: &str, online: &str| {
            let d = root.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("type"), format!("{kind}\n")).unwrap();
            std::fs::write(d.join("online"), format!("{online}\n")).unwrap();
        };
        supply("hidpp_battery_0", "Battery", "0");
        assert!(!on_battery(&root));
        supply("ACAD", "Mains", "1");
        supply("ucsi-source-psy-USBC000:001", "USB", "0");
        assert!(!on_battery(&root));
        supply("ACAD", "Mains", "0");
        assert!(on_battery(&root));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn presets_load_their_dependency_with_preset_values() {
        let ws = std::env::temp_dir().join("rust_lwpe_preset_ws");
        let (dep, pre) = (ws.join("111"), ws.join("222"));
        std::fs::create_dir_all(&dep).unwrap();
        std::fs::create_dir_all(pre.join("files")).unwrap();
        std::fs::write(dep.join("project.json"), r#"{"type":"Web","file":"index.html","title":"Dep"}"#).unwrap();
        std::fs::write(dep.join("index.html"), "").unwrap();
        std::fs::write(pre.join("files/bg.jpg"), "").unwrap();
        std::fs::write(pre.join("project.json"), r#"{"file":"","dependency":"111","title":"Mine","preset":{"mode":1,"bg":"files/bg.jpg","gone":"files/no.jpg","label":null}}"#).unwrap();
        assert_eq!(project_meta(&pre), ("web".into(), "index.html".into(), "Mine".into()));
        assert_eq!(content_dir(&pre), dep);
        assert_eq!(content_dir(&dep), dep);
        let props = load_wallpaper_props(&pre);
        assert_eq!(props["mode"], json!(1));
        assert_eq!(props["bg"], json!(pre.join("files/bg.jpg").to_string_lossy().trim_start_matches('/')));
        assert_eq!(props["gone"], json!("files/no.jpg"));
        assert!(!props.contains_key("label"));
        assert!(load_wallpaper_props(&dep).is_empty());
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn volume_is_per_wallpaper_and_defaults_to_half() {
        let props = |j: Value| j.as_object().unwrap().clone().into_iter().collect::<HashMap<_, _>>();
        assert_eq!(volume(&HashMap::new()), 0.5);
        assert_eq!(volume(&props(json!({"_volume": 80}))), 0.8);
        assert_eq!(volume(&props(json!({"_volume": 150}))), 1.0);
        assert_eq!(volume(&props(json!({"_volume": -3}))), 0.0);
    }

    #[test]
    fn playback_rate_is_a_percent_between_10_and_200() {
        let props = |j: Value| j.as_object().unwrap().clone().into_iter().collect::<HashMap<_, _>>();
        assert_eq!(rate(&HashMap::new()), 1.0);
        assert_eq!(rate(&props(json!({"_rate": 200}))), 2.0);
        assert_eq!(rate(&props(json!({"_rate": 5}))), 0.1);
        assert_eq!(rate(&props(json!({"_rate": 900}))), 2.0);
    }

    #[test]
    fn options_follow_what_each_wallpaper_uses() {
        let ws = std::env::temp_dir().join("rust_lwpe_uses_ws");
        let item = |id: &str, kind: &str, scene: Option<&str>| {
            let dir = ws.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(s) = scene {
                std::fs::write(dir.join("scene.json"), s).unwrap();
            }
            Item { id: id.into(), kind: kind.into(), file: String::new(), title: String::new(), dir }.uses()
        };
        assert_eq!(item("1", "scene", Some(r#"{"objects":[{"id":1},{"id":2,"sound":["sounds/a.mp3"]}]}"#)), (true, false, None, false, false));
        assert_eq!(item("2", "scene", Some("\u{feff}{\"general\":{\"cameraparallax\":true},\"objects\":[{\"id\":1,\"sound\":[]}]}")), (false, true, None, false, false));
        assert_eq!(item("3", "scene", Some(r#"{"objects":[{"id":1,"script":"export function cursorClick(e) {}"}]}"#)), (false, true, None, false, false));
        assert_eq!(item("7", "scene", Some(r#"{"general":{"orthogonalprojection":{"width":1000,"height":500}},"objects":[]}"#)), (false, false, Some(2.0), false, false));
        assert_eq!(item("8", "scene", Some(r#"{"objects":[{"id":1,"particle":"particles/snow.json"}]}"#)), (false, false, None, true, false));
        assert_eq!(item("9", "scene", Some(r#"{"objects":[{"id":1,"script":"engine.registerAudioBuffers(64)"}]}"#)), (false, false, None, false, true));
        assert_eq!(item("4", "scene", None), (false, false, None, false, false));
        assert_eq!(item("5", "video", None), (false, false, None, false, false));
        assert_eq!(item("6", "web", None), (true, false, None, false, false));
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn scaling_reads_wallpaper_keys_and_defaults_to_fill_black() {
        let props = |j: Value| j.as_object().unwrap().clone().into_iter().collect::<HashMap<_, _>>();
        let d = Align::default();
        assert_eq!(scaling(&HashMap::new()), (Scaling::Fill, false, d));
        assert_eq!(scaling(&props(json!({"_scaling": "fit", "_bars": "edge"}))), (Scaling::Fit, true, d));
        assert_eq!(scaling(&props(json!({"_scaling": "stretch"}))), (Scaling::Stretch, false, d));
        assert_eq!(scaling(&props(json!({"_scaling": "zoom", "_bars": 1}))), (Scaling::Fill, false, d));
        assert_eq!(scaling(&props(json!({"_scaling": "center", "_x": 0, "_y": 100}))), (Scaling::Center, false, Align { x: 0.0, y: 1.0, ..d }));
        assert_eq!(scaling(&props(json!({"_scaling": "free", "_zoom": 200, "_position": 25}))), (Scaling::Free, false, Align { zoom: 2.0, pos: 0.25, ..d }));
        assert_eq!(scaling(&props(json!({"_scaling": "free", "_zoom": 900, "_x": -5}))).2, Align { zoom: 2.0, x: 0.0, ..d });
    }

    #[test]
    fn custom_sound_is_a_file_that_exists() {
        let props = |j: Value| j.as_object().unwrap().clone().into_iter().collect::<HashMap<_, _>>();
        let f = std::env::temp_dir().join("rust_lwpe_custom_sound.mp3");
        std::fs::write(&f, b"x").unwrap();
        assert_eq!(custom_sound(&props(json!({"_sound": f.to_str().unwrap()}))), Some(f.clone()));
        assert_eq!(custom_sound(&props(json!({"_sound": ""}))), None);
        assert_eq!(custom_sound(&props(json!({"_sound": "/nonexistent/a.mp3"}))), None);
        assert_eq!(custom_sound(&props(json!({}))), None);
        let _ = std::fs::remove_file(f);
    }

    #[test]
    fn grade_reads_flip_colour_and_filter_like_wallpaper_engine() {
        let props = |j: Value| j.as_object().unwrap().clone().into_iter().collect::<HashMap<_, _>>();
        let assets = std::env::temp_dir().join("rust_lwpe_grade_assets");
        std::fs::create_dir_all(assets.join("materials/lut")).unwrap();
        std::fs::write(assets.join("materials/lut/lutx32_amber.tex"), b"x").unwrap();
        assert_eq!(grade(&HashMap::new(), Some(&assets)), Grade::default());
        assert_eq!(grade(&props(json!({"_brightness": 100})), Some(&assets)).color, None);
        let g = grade(&props(json!({"_flip": true, "_color": true, "_brightness": 100, "_contrast": 0, "_saturation": 25, "_hue": 75})), Some(&assets));
        assert_eq!((g.flip, g.color), (true, Some([4.0, 0.0, std::f32::consts::FRAC_1_SQRT_2, 0.25])));
        assert_eq!(grade(&props(json!({"_color": true})), None).color, Some([1.0, 1.0, 1.0, 0.0]));
        assert_eq!(grade(&props(json!({"_color": true, "_brightness": 25, "_contrast": 25, "_saturation": 100})), None).color, Some([0.25, std::f32::consts::FRAC_1_SQRT_2, std::f32::consts::SQRT_2, 0.0]));
        assert_eq!(grade(&props(json!({"_filter": "lutx32_amber", "_filter_amount": 40})), Some(&assets)).lut, Some((assets.join("materials/lut/lutx32_amber.tex"), 0.4)));
        assert_eq!(grade(&props(json!({"_filter": "lutx32_amber"})), Some(&assets)).lut.map(|l| l.1), Some(1.0));
        for bad in ["", "../lut/lutx32_amber", "missing"] {
            assert_eq!(grade(&props(json!({"_filter": bad})), Some(&assets)).lut, None, "{bad}");
        }
        assert_eq!(grade(&props(json!({"_filter": "lutx32_amber"})), None).lut, None);
        let _ = std::fs::remove_dir_all(&assets);
    }

    #[test]
    fn mouse_is_on_unless_the_wallpaper_turns_it_off() {
        let props = |j: Value| j.as_object().unwrap().clone().into_iter().collect::<HashMap<_, _>>();
        assert!(mouse(&HashMap::new()));
        assert!(mouse(&props(json!({"_mouse": true}))));
        assert!(!mouse(&props(json!({"_mouse": false}))));
    }

    #[test]
    fn audio_reactivity_is_on_unless_the_wallpaper_turns_it_off() {
        let props = |j: Value| j.as_object().unwrap().clone().into_iter().collect::<HashMap<_, _>>();
        assert!(audio(&HashMap::new()));
        assert!(!audio(&props(json!({"_audio": false}))));
    }

    #[test]
    fn workshop_prefers_env_then_setting_then_steam_under_home() {
        let home = std::env::temp_dir().join("rust_lwpe_home_test");
        let detected = home.join(".steam/steam/steamapps/workshop/content/431960");
        std::fs::create_dir_all(&detected).unwrap();
        let we = Path::new("/drive2/SteamLibrary/steamapps/common/wallpaper_engine");
        let env = Some(PathBuf::from("/env/431960"));
        assert_eq!(workshop_from(env, Some(we), &home), Some(PathBuf::from("/env/431960")));
        assert_eq!(workshop_from(None, Some(we), &home), Some(PathBuf::from("/drive2/SteamLibrary/steamapps/workshop/content/431960")));
        assert_eq!(workshop_from(None, None, &home), Some(detected));
        assert_eq!(workshop_from(None, None, Path::new("/nonexistent")), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn assets_come_from_env_then_picked_folder_then_workshop() {
        let lib = std::env::temp_dir().join("rust_lwpe_lib_test/steamapps");
        let we = lib.join("common/wallpaper_engine");
        let ws = lib.join("workshop/content/431960");
        std::fs::create_dir_all(we.join("assets")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let env = Some(PathBuf::from("/env/assets"));
        assert_eq!(assets_from(env, Some(&we), Some(ws.clone())), Some(PathBuf::from("/env/assets")));
        assert_eq!(assets_from(None, Some(&we), None), Some(we.join("assets")));
        assert!(assets_from(None, None, Some(ws)).is_some_and(|p| p.is_dir()));
        assert_eq!(assets_from(None, Some(Path::new("/nonexistent")), None), None);
        let _ = std::fs::remove_dir_all(lib.parent().unwrap());
    }

    #[test]
    fn toggle_parses_and_applies_on_off_and_toggle() {
        assert_eq!(Switch::parse(None), Some(Switch::Toggle));
        assert_eq!(Switch::parse(Some("toggle")), Some(Switch::Toggle));
        assert_eq!(Switch::parse(Some("on")), Some(Switch::On));
        assert_eq!(Switch::parse(Some("off")), Some(Switch::Off));
        assert_eq!(Switch::parse(Some("bogus")), None);
        assert!(Switch::Toggle.apply(false));
        assert!(!Switch::Toggle.apply(true));
        assert!(Switch::On.apply(false) && Switch::On.apply(true));
        assert!(!Switch::Off.apply(false) && !Switch::Off.apply(true));
    }

    #[test]
    fn toggle_command_parses_mode_and_optional_output() {
        assert_eq!(parse_toggle_cmd("pause toggle\n"), Ok((Switch::Toggle, None)));
        assert_eq!(parse_toggle_cmd("pause on DP-1\n"), Ok((Switch::On, Some("DP-1"))));
        assert_eq!(parse_toggle_cmd("mute off"), Ok((Switch::Off, None)));
        assert!(parse_toggle_cmd("pause bogus").is_err());
        assert!(parse_toggle_cmd("pause on DP-1 extra").is_err());
        assert!(parse_toggle_cmd("pause").is_err());
    }

    #[test]
    fn recording_command_parses_mode_and_rejects_outputs() {
        assert_eq!(parse_recording_cmd("recording\n"), Ok(Switch::Toggle));
        assert_eq!(parse_recording_cmd("recording toggle\n"), Ok(Switch::Toggle));
        assert_eq!(parse_recording_cmd("recording on\n"), Ok(Switch::On));
        assert_eq!(parse_recording_cmd("recording off"), Ok(Switch::Off));
        assert_eq!(parse_recording_cmd("recording loud"), Err("recording takes on, off or toggle, not \"loud\"".into()));
        assert_eq!(parse_recording_cmd("recording on DP-1"), Err("recording: unexpected argument \"DP-1\"".into()));
        assert_eq!(parse_recording_cmd("recording --output DP-1"), Err("recording takes on, off or toggle, not \"--output\"".into()));
    }

    #[test]
    fn status_notes_audio_recording_only_when_off() {
        let line = |extra: Value| {
            let mut v = json!({"playing": "42", "output": null, "layer": "background", "rss_kb": 1, "private_dirty_kb": 2});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            status_lines(&v).remove(0)
        };
        let base = "playing 42 on default screen (background)  rss 1 kB  private_dirty 2 kB";
        assert_eq!(line(json!({})), base, "a daemon without the field");
        assert_eq!(line(json!({"recording": true})), base);
        assert_eq!(line(json!({"recording": "false"})), base);
        assert_eq!(line(json!({"recording": 0})), base);
        assert_eq!(line(json!({"recording": false})), format!("{base} (audio recording off)"));
        assert_eq!(line(json!({"recording": false, "vram_paused": true})), format!("{base} (paused: VRAM exhausted) (audio recording off)"));
        assert_eq!(line(json!({"recording": false, "playing": null})), "idle (background)  rss 1 kB  private_dirty 2 kB (audio recording off)");
    }

    #[test]
    fn status_marks_paused_and_muted_screens_only_when_set() {
        let v = json!({"playing": "42", "output": null, "layer": "background", "rss_kb": 1, "private_dirty_kb": 2, "screens": [
            {"name": "eDP-1", "key": "Acme A", "anchor": "eDP-1", "playing": "42", "paused": false, "muted": false},
            {"name": "DP-1", "key": "Acme B", "anchor": "DP-1", "playing": "7", "paused": true, "muted": false},
            {"name": "DP-2", "key": "Acme C", "anchor": "DP-2", "playing": "8", "paused": false, "muted": true},
            {"name": "DP-3", "key": "Acme D", "anchor": "DP-3", "playing": "9", "paused": true, "muted": true},
            {"name": "DP-4", "key": "Acme E", "anchor": "eDP-1", "playing": "42", "paused": false, "muted": false, "flip": true},
        ]});
        assert_eq!(status_lines(&v), [
            "playing 42 on default screen (background)  rss 1 kB  private_dirty 2 kB",
            "  eDP-1 (Acme A): playing 42",
            "  DP-1 (Acme B): playing 7 (paused)",
            "  DP-2 (Acme C): playing 8 (muted)",
            "  DP-3 (Acme D): playing 9 (paused, muted)",
            "  DP-4 (Acme E): shows eDP-1 (flipped)",
        ]);
    }

    #[test]
    fn pause_vram_defaults_false_and_parses_booleans() {
        assert!(!Settings::default().pause_vram);
        let p = std::env::temp_dir().join(format!("rust_lwpe_settings_pause_vram_{}.json", std::process::id()));
        for (raw, want) in [
            (r#"{}"#, false),
            (r#"{"pause_vram":false}"#, false),
            (r#"{"pause_vram":true}"#, true),
            (r#"{"pause_vram":"true"}"#, false),
            (r#"{"pause_vram":1}"#, false),
        ] {
            std::fs::write(&p, raw).unwrap();
            assert_eq!(load_settings_from(&p).pause_vram, want, "{raw}");
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn show_tray_icon_defaults_true_and_parses_booleans() {
        assert!(Settings::default().show_tray_icon);
        let p = std::env::temp_dir().join(format!("rust_lwpe_settings_show_tray_icon_{}.json", std::process::id()));
        for (raw, want) in [
            (r#"{}"#, true),
            (r#"{"show_tray_icon":false}"#, false),
            (r#"{"show_tray_icon":true}"#, true),
            (r#"{"show_tray_icon":"false"}"#, true),
            (r#"{"show_tray_icon":0}"#, true),
        ] {
            std::fs::write(&p, raw).unwrap();
            assert_eq!(load_settings_from(&p).show_tray_icon, want, "{raw}");
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn hotkeys_are_none_unless_saved_and_load_from_settings() {
        assert!(Settings::default().hotkeys.is_empty());
        let p = std::env::temp_dir().join(format!("rust_lwpe_settings_hotkeys_{}.json", std::process::id()));
        for raw in [r#"{}"#, r#"{"fps":60}"#, r#"{"hotkeys":null}"#, r#"{"hotkeys":{"pause":"Ctrl+P"}}"#, r#"{"hotkeys":[{"id":"pause","trigger":""}]}"#] {
            std::fs::write(&p, raw).unwrap();
            assert!(load_settings_from(&p).hotkeys.is_empty(), "{raw}");
        }
        std::fs::write(&p, r#"{"fps":60,"hotkeys":[{"id":"pause","trigger":"Ctrl+Alt+P"},{"id":"playlist:Night mix","trigger":"Super+F5"}]}"#).unwrap();
        let loaded = load_settings_from(&p);
        let binding = |id: &str, trigger: &str| crate::hotkeys::HotkeyBinding { id: id.into(), trigger: trigger.into() };
        assert_eq!(loaded.hotkeys, [binding("pause", "CTRL+ALT+p"), binding("playlist:Night mix", "LOGO+F5")]);
        assert_eq!(loaded.fps, 60.0);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn the_app_entry_is_written_once_per_launcher() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_app_entry_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("applications/rust-lwpe.desktop");
        assert!(write_app_entry(&file, Path::new("/old/rust-lwpe")).unwrap());
        assert!(!write_app_entry(&file, Path::new("/old/rust-lwpe")).unwrap());
        assert!(write_app_entry(&file, Path::new("/new/rust-lwpe")).unwrap());
        let entry = std::fs::read_to_string(&file).unwrap();
        assert!(entry.contains("Exec=\"/new/rust-lwpe\" daemon\n") && entry.contains("NoDisplay=true\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_wallpapers_are_the_changed_ones_newest_first() {
        let d = std::env::temp_dir().join(format!("rust_lwpe_recent_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (recent, screens) = (d.join("recent.json"), d.join("screens.json"));
        let show = |pairs: &[(&str, &str)]| {
            let next: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            record_recent(&recent, &screens, &next);
            save_screens(&screens, &next);
            load_recent_from(&recent)
        };
        assert!(load_recent_from(&recent).is_empty());
        assert_eq!(show(&[("A", "1")]), ["1"]);
        assert_eq!(show(&[("A", "1"), ("B", "2")]), ["2", "1"]);
        // Nothing changed: the order stays.
        assert_eq!(show(&[("A", "1"), ("B", "2")]), ["2", "1"]);
        assert_eq!(show(&[("A", "3"), ("B", "2")]), ["3", "1", "2"]);
        // Shown again: moved, not repeated.
        assert_eq!(show(&[("A", "2"), ("B", "2")]), ["2", "3", "1"]);
        // A wallpaper from outside the Workshop folder has no id to play it by.
        assert_eq!(show(&[("A", "my folder"), ("B", "2")]), ["2", "3", "1"]);
        // Stopping a screen adds nothing.
        assert_eq!(show(&[("B", "2")]), ["2", "3", "1"]);
        // After Clear list, the next change still leads back to the wallpaper it replaced.
        std::fs::remove_file(&recent).unwrap();
        assert_eq!(show(&[("B", "4")]), ["4", "2"]);
        for id in 5..30 {
            show(&[("B", id.to_string().as_str())]);
        }
        assert_eq!(load_recent_from(&recent), ["29", "28", "27", "26", "25", "24", "23", "22", "21", "20"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn recent_file_is_read_as_untrusted_input() {
        let p = std::env::temp_dir().join(format!("rust_lwpe_recent_bad_{}.json", std::process::id()));
        for (raw, want) in [
            ("", vec![]),
            ("{}", vec![]),
            ("[1, null, [\"2\"]]", vec![]),
            (r#"["7", "7", "", "../8", "9\nquit", "-1", "a", "123456789012345678901", "10"]"#, vec!["7", "10"]),
            (r#"["1","2","3","4","5","6","7","8","9","10","11"]"#, vec!["1", "2", "3", "4", "5", "6", "7", "8", "9", "10"]),
        ] {
            std::fs::write(&p, raw).unwrap();
            assert_eq!(load_recent_from(&p), want, "{raw}");
        }
        std::fs::write(&p, format!("[\"1\"{}]", " ".repeat(MAX_RECENT_BYTES))).unwrap();
        assert!(load_recent_from(&p).is_empty());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn status_marks_vram_exhausted_only_when_set() {
        let v = json!({"playing": "42", "output": null, "layer": "background", "vram_paused": true, "rss_kb": 1, "private_dirty_kb": 2, "screens": [
            {"name": "eDP-1", "key": "Acme A", "anchor": "eDP-1", "playing": "42", "paused": false, "vram_paused": true, "muted": false},
            {"name": "DP-1", "key": "Acme B", "anchor": "DP-1", "playing": "7", "paused": true, "vram_paused": true, "muted": true},
        ]});
        assert_eq!(status_lines(&v), [
            "playing 42 on default screen (background)  rss 1 kB  private_dirty 2 kB (paused: VRAM exhausted)",
            "  eDP-1 (Acme A): playing 42 (VRAM exhausted)",
            "  DP-1 (Acme B): playing 7 (paused, VRAM exhausted, muted)",
        ]);
    }

    #[test]
    fn pair_command_parses_two_outputs_and_rejects_bad_arity() {
        assert_eq!(parse_pair_cmd("copy eDP-1 DP-1\n", "copy"), Ok(("eDP-1", "DP-1")));
        assert_eq!(parse_pair_cmd("swap DP-1 HDMI-A-1", "swap"), Ok(("DP-1", "HDMI-A-1")));
        assert!(parse_pair_cmd("copy", "copy").is_err());
        assert!(parse_pair_cmd("copy eDP-1", "copy").is_err());
        assert!(parse_pair_cmd("swap a b c", "swap").is_err());
    }

    #[test]
    fn try_save_screens_writes_atomically_and_reports_errors() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_try_save_screens_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("screens.json");
        let mut m = HashMap::new();
        m.insert("Acme A".into(), "42".into());
        assert!(try_save_screens(&file, &m).is_ok());
        assert_eq!(load_screens(&file, &dir.join("current"), None).get("Acme A").map(String::as_str), Some("42"));
        // Destination is a directory, so atomic replace fails cleanly.
        assert!(try_save_screens(&dir, &m).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_proc_stat_handles_comm_with_parens_spaces_and_flags() {
        assert_eq!(
            parse_proc_stat("123 (blender) S 1 1 1 0 -1 4194304 0 0"),
            Some(("blender", 'S', 1, 4_194_304))
        );
        assert_eq!(
            parse_proc_stat("456 (my (cool) app) R 42 42 42 0 -1 4194560 0"),
            Some(("my (cool) app", 'R', 42, 4_194_560))
        );
        assert_eq!(
            parse_proc_stat("2 (kthreadd) S 0 0 0 0 -1 2129984 0"),
            Some(("kthreadd", 'S', 0, 2_129_984))
        );
        assert_ne!(parse_proc_stat("2 (kthreadd) S 0 0 0 0 -1 2129984 0").unwrap().3 & PF_KTHREAD, 0);
        assert_eq!(parse_proc_stat("789 (defunct) Z 1 1 1 0 -1 4194304"), Some(("defunct", 'Z', 1, 4_194_304)));
        assert_eq!(parse_proc_stat("bad"), None);
        assert_eq!(parse_proc_stat("123 (unclosed S 1 1 1 0 -1 0"), None);
        assert_eq!(parse_proc_stat("123 (short) S 1 2"), None);
    }

    #[test]
    fn exe_basename_strips_path_and_deleted_suffix() {
        assert_eq!(exe_basename(Path::new("/usr/bin/blender")), Some("blender".into()));
        assert_eq!(exe_basename(Path::new("/opt/app/headless-worker (deleted)")), Some("headless-worker".into()));
        assert_eq!(exe_basename(Path::new("/usr/bin/my app (deleted)")), Some("my app".into()));
        assert_eq!(exe_basename(Path::new("/ (deleted)")), None);
        assert_eq!(exe_basename(Path::new("")), None);
    }

    #[test]
    fn scan_running_processes_matches_comm_and_exe_and_skips_zombies_kthreads_and_excluded() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("rust_lwpe_proc_scan_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sys")).unwrap();
        std::fs::write(root.join("meminfo"), "MemTotal: 1 kB\n").unwrap();

        let add = |pid: u32, comm: &str, state: char, ppid: u32, flags: u64, exe: Option<&str>| {
            let dir = root.join(pid.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            let stat_comm = &comm[..comm.len().min(15)];
            std::fs::write(dir.join("stat"), format!("{pid} ({stat_comm}) {state} {ppid} 1 1 0 -1 {flags} 0\n")).unwrap();
            std::fs::write(dir.join("comm"), format!("{stat_comm}\n")).unwrap();
            if let Some(target) = exe {
                symlink(target, dir.join("exe")).unwrap();
            }
        };

        // Live headless process matching via comm (no exe symlink, simulating EACCES on root daemon).
        add(100, "MyDaemon", 'S', 1, 4_194_304, None);
        // Live headless process with >15-char name matching via exe basename.
        add(101, "very-long-daemo", 'R', 1, 4_194_304, Some("/usr/local/bin/very-long-daemon-service"));
        // Upgraded live process with " (deleted)" exe target.
        add(102, "worker", 'S', 1, 4_194_304, Some("/usr/bin/headless-worker (deleted)"));
        // Duplicate of 100 to verify deduplication.
        add(103, "MyDaemon", 'S', 1, 4_194_304, None);
        // Unmatched live process.
        add(104, "unrelated", 'S', 1, 4_194_304, Some("/usr/bin/unrelated"));
        // Zombie, dead, idle kernel, and PF_KTHREAD kernel threads must all be skipped.
        add(200, "MyDaemon", 'Z', 1, 4_194_304, Some("/usr/bin/MyDaemon"));
        add(201, "MyDaemon", 'X', 1, 4_194_304, Some("/usr/bin/MyDaemon"));
        add(202, "MyDaemon", 'x', 1, 4_194_304, Some("/usr/bin/MyDaemon"));
        add(203, "MyDaemon", 'I', 2, 0, None);
        add(204, "MyDaemon", 'S', 2, PF_KTHREAD, None);
        // Excluded self PID and direct child of excluded PPID must be skipped.
        add(300, "MyDaemon", 'S', 1, 4_194_304, Some("/usr/bin/MyDaemon"));
        add(301, "ffmpeg", 'S', 300, 4_194_304, Some("/usr/bin/ffmpeg"));

        let rule = |app: &str, condition: AppCondition, action: Action| ApplicationRule {
            app: app.into(),
            condition,
            action: RuleAction::Playback(action),
        };
        let exclude = HashSet::from([300u32]);

        // Without any `running` rule, nothing is scanned or returned.
        let non_running = [
            rule("MyDaemon", AppCondition::Focused, Action::Pause),
            rule("worker", AppCondition::Audio, Action::Mute),
        ];
        assert!(!has_running_rule(&non_running));
        assert!(scan_running_processes_in(&root, &exclude, Some(300), &non_running).is_empty());

        let rules = [
            rule("mydaemon", AppCondition::Running, Action::Stop),
            rule("daemon-service", AppCondition::Running, Action::Pause),
            rule("headless-worker", AppCondition::Running, Action::Mute),
            rule("deleted", AppCondition::Running, Action::Stop),
            rule("ffmpeg", AppCondition::Running, Action::Stop),
        ];
        assert!(has_running_rule(&rules));
        let mut found = scan_running_processes_in(&root, &exclude, Some(300), &rules);
        found.sort_by(|a, b| a.comm.cmp(&b.comm).then_with(|| a.exe.cmp(&b.exe)));
        assert_eq!(
            found,
            vec![
                RunningProcess { comm: "MyDaemon".into(), exe: None },
                RunningProcess { comm: "very-long-daemo".into(), exe: Some("very-long-daemon-service".into()) },
                RunningProcess { comm: "worker".into(), exe: Some("headless-worker".into()) },
            ]
        );
        // Ensure "deleted" suffix never matched anything.
        assert!(!found.iter().any(|p| p.matches("deleted")));

        // Verify zombie/dead/kthread/excluded PIDs alone produce no matches.
        let only_bad_rules = [rule("ffmpeg", AppCondition::Running, Action::Stop)];
        assert!(scan_running_processes_in(&root, &exclude, Some(300), &only_bad_rules).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn headless_running_processes_drive_playback_and_load_rules_with_precedence() {
        let r = Rules::default();
        let pb = |app: &str, condition: AppCondition, action: Action| ApplicationRule {
            app: app.into(),
            condition,
            action: RuleAction::Playback(action),
        };
        let proc = |comm: &str, exe: Option<&str>| RunningProcess {
            comm: comm.into(),
            exe: exe.map(str::to_string),
        };
        let ws = |focused, maximized, fullscreen| WinState { focused, maximized, fullscreen };

        let daemon = [proc("backup-daemon", Some("backup-daemon-cli"))];

        // Matches running playback rule with no windows and no audio.
        let stop_daemon = [pb("backup-daemon", AppCondition::Running, Action::Stop)];
        assert_eq!(action_with_apps_audio_and_procs(r, &stop_daemon, [], &[], &daemon, Some(false), false, false), Action::Stop);

        // Matches via exe basename when comm is truncated.
        let truncated = [proc("my-long-tool-ru", Some("my-long-tool-runner"))];
        let pause_runner = [pb("RUNNER", AppCondition::Running, Action::Pause)];
        assert_eq!(action_with_apps_audio_and_procs(r, &pause_runner, [], &[], &truncated, Some(false), false, false), Action::Pause);

        // First matching rule wins per process (specific exe exemption before broader comm rule).
        let exempt_first = [
            pb("my-long-tool-runner", AppCondition::Running, Action::Run),
            pb("my-long-tool", AppCondition::Running, Action::Stop),
        ];
        assert_eq!(action_with_apps_audio_and_procs(r, &exempt_first, [], &[], &truncated, Some(false), false, false), Action::Run);

        // Headless running processes do not satisfy window or audio conditions.
        let focused_only = [pb("backup-daemon", AppCondition::Focused, Action::Stop)];
        let audio_only = [pb("backup-daemon", AppCondition::Audio, Action::Stop)];
        assert_eq!(action_with_apps_audio_and_procs(r, &focused_only, [], &[], &daemon, Some(false), false, false), Action::Run);
        assert_eq!(action_with_apps_audio_and_procs(r, &audio_only, [], &[], &daemon, Some(false), false, false), Action::Run);

        // A "play" running rule never weakens global window/audio/battery/sleep rules.
        let play_daemon = [pb("backup-daemon", AppCondition::Running, Action::Run)];
        assert_eq!(
            action_with_apps_audio_and_procs(r, &play_daemon, [("code", ws(true, true, false))], &[], &daemon, Some(false), false, false),
            Action::Pause
        );
        assert_eq!(
            action_with_apps_audio_and_procs(r, &play_daemon, [], &[], &daemon, Some(true), false, false),
            Action::Mute
        );

        // Load rules match headless running processes in list order alongside windows and audio.
        let load_rules = [
            ApplicationRule { app: "backup-daemon-cli".into(), condition: AppCondition::Running, action: RuleAction::Load(LoadTarget::Profile("Quiet".into())) },
            load_rule("mpv", AppCondition::Focused, "2"),
        ];
        assert_eq!(
            matching_load_rule_with_procs(&load_rules, [("mpv", ws(true, false, false))], &[], &daemon),
            Some(&LoadTarget::Profile("Quiet".into()))
        );
        // When window rule appears earlier in list order, window rule still wins.
        let win_first = [
            load_rule("mpv", AppCondition::Focused, "2"),
            load_rule("backup-daemon", AppCondition::Running, "9"),
        ];
        assert_eq!(
            matching_load_rule_with_procs(&win_first, [("mpv", ws(true, false, false))], &[], &daemon),
            Some(&LoadTarget::Wallpaper("2".into()))
        );
        assert_eq!(
            matching_load_rule_with_procs(&win_first, [], &[], &daemon),
            Some(&LoadTarget::Wallpaper("9".into()))
        );
        // Playback rule before load rule does not hide load rule, and vice versa.
        let mixed = [
            pb("backup-daemon", AppCondition::Running, Action::Mute),
            load_rule("backup-daemon", AppCondition::Running, "7"),
        ];
        assert_eq!(action_with_apps_audio_and_procs(r, &mixed, [], &[], &daemon, Some(false), false, false), Action::Mute);
        assert_eq!(matching_load_rule_with_procs(&mixed, [], &[], &daemon), Some(&LoadTarget::Wallpaper("7".into())));
    }

    #[test]
    fn poll_running_processes_sees_external_process_and_excludes_own_children() {
        let unique = format!("lwpe_t_{}", std::process::id());
        let link = std::env::temp_dir().join(&unique);
        let _ = std::fs::remove_file(&link);
        let sleep_bin = Path::new("/bin/sleep").exists().then_some("/bin/sleep").unwrap_or("/usr/bin/sleep");
        std::os::unix::fs::symlink(sleep_bin, &link).unwrap();
        let mut child = std::process::Command::new(&link).arg("30").spawn().unwrap();
        let child_pid = child.id();
        let tree = own_process_tree(std::process::id());
        let rules = [ApplicationRule {
            app: unique.clone(),
            condition: AppCondition::Running,
            action: RuleAction::Playback(Action::Pause),
        }];
        // Excluding only self (treating the spawned child as an external process) finds it in /proc.
        let found = scan_running_processes_in(Path::new("/proc"), &HashSet::from([std::process::id()]), None, &rules);
        // Excluding our own process tree skips our child helper.
        let excluded = scan_running_processes_in(Path::new("/proc"), &tree, None, &rules);
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&link);
        assert!(tree.contains(&std::process::id()));
        assert!(tree.contains(&child_pid));
        assert!(found.iter().any(|p| p.matches(&unique)), "expected {unique} in {found:?}");
        assert!(excluded.is_empty(), "own child should be excluded, got {excluded:?}");
    }

    #[test]
    fn write_app_entry_is_atomic_refuses_symlinks_and_preserves_unmanaged_files() {
        let root = std::env::temp_dir().join(format!("rust_lwpe_app_entry_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let apps = root.join("applications");
        let file = apps.join("rust-lwpe.desktop");
        let exe = Path::new("/usr/bin/rust-lwpe");

        // Relative XDG_DATA_HOME is ignored per XDG spec; absolute path is used.
        assert_eq!(app_entry_path_from(Some("relative/share".into()), Path::new("/home/u")), PathBuf::from("/home/u/.local/share/applications/rust-lwpe.desktop"));
        assert_eq!(app_entry_path_from(Some("/custom/share".into()), Path::new("/home/u")), PathBuf::from("/custom/share/applications/rust-lwpe.desktop"));

        // First write creates managed entry; second write is a no-op.
        assert!(write_app_entry(&file, exe).unwrap());
        let written = std::fs::read_to_string(&file).unwrap();
        assert!(written.contains(APP_ENTRY_MARKER));
        assert!(!write_app_entry(&file, exe).unwrap());

        // User-customized entry without marker is preserved untouched.
        let custom = "[Desktop Entry]\nType=Application\nName=My Custom\nExec=/bin/true\n";
        std::fs::write(&file, custom).unwrap();
        assert!(!write_app_entry(&file, exe).unwrap());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), custom);

        // Symlinked target file is refused.
        let outside = root.join("outside.txt");
        std::fs::write(&outside, "keep").unwrap();
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&outside, &file).unwrap();
        assert!(write_app_entry(&file, exe).is_err());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");

        // Symlinked applications directory is refused.
        let real_dir = root.join("real_apps");
        std::fs::create_dir_all(&real_dir).unwrap();
        let sym_apps = root.join("sym_apps");
        std::os::unix::fs::symlink(&real_dir, &sym_apps).unwrap();
        assert!(write_app_entry(&sym_apps.join("rust-lwpe.desktop"), exe).is_err());
        assert!(!real_dir.join("rust-lwpe.desktop").exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
