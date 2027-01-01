//! Wallpaper Engine playlists: `{name, settings, items}` files in ~/.config/rust-lwpe/playlists/<name>.json.

use crate::vk::R;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Maximum UTF-8 byte length of a local preset name or wallpaper id used as a path component.
/// Matches `gui/src/presets.rs::MAX_NAME_BYTES`.
pub const MAX_PRESET_NAME_BYTES: usize = 200;

/// Maximum byte size of a local preset JSON file (matches `gui/src/presets.rs::MAX_IMPORT_BYTES`).
pub const MAX_PRESET_FILE_BYTES: u64 = 256 * 1024;

/// Maximum number of entries read from a playlist's inline `propertyPresets` map.
pub const MAX_PROPERTY_PRESET_ENTRIES: usize = 256;

/// Maximum number of property keys kept from a single preset object.
pub const MAX_PRESET_KEYS: usize = 512;

/// Maximum UTF-8 byte length of a single property key inside a preset object.
pub const MAX_PRESET_KEY_BYTES: usize = 256;

/// Maximum byte length of each component (`boot_id` or `XDG_SESSION_ID`) in a login session id.
#[allow(dead_code)]
pub const MAX_SESSION_ID_PART_BYTES: usize = 128;

/// Maximum byte size read from or written to `logon-sessions.json`.
#[allow(dead_code)]
pub const MAX_LOGON_STATE_BYTES: usize = 64 * 1024;

/// Maximum number of `(region_key, playlist_name)` entries kept in `logon-sessions.json`.
#[allow(dead_code)]
pub const MAX_LOGON_DONE_ENTRIES: usize = 128;

#[allow(dead_code)]
const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";

/// Wallpaper Engine's playlist transitions: ids `"0"` (Fade) to `"26"` (Boilover).
pub const TRANSITION_COUNT: u8 = 27;

/// Wallpaper Engine's `transitiontime` slider: 0 to 3000 ms, 1500 by default.
pub const DEFAULT_TRANSITION_MS: u32 = 1500;
pub const MAX_TRANSITION_MS: u32 = 3000;

/// Maximum number of `transitionpool` entries read; Wallpaper Engine writes at most 27.
pub const MAX_TRANSITION_POOL_ENTRIES: usize = 64;

/// Wallpaper Engine `settings.transition`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Transition {
    /// `"none"`, and what a playlist without the key (or with an unknown value) gets.
    #[default]
    None,
    /// `"-2"`, None (reduce flicker). The old wallpaper already stays on screen until the new one
    /// draws here, so it switches like `None`.
    NoFlicker,
    /// `"random"`: one of `transitionpool` each change.
    Random,
    /// `"0"` to `"26"`.
    Effect(u8),
}

impl Transition {
    fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("-2") => Self::NoFlicker,
            Some("random") => Self::Random,
            Some(id) => transition_id(id).map_or(Self::None, Self::Effect),
            None => Self::None,
        }
    }
}

/// A transition id as Wallpaper Engine writes it: `"0"` to `"26"`, no sign or leading zero.
fn transition_id(raw: &str) -> Option<u8> {
    raw.parse::<u8>().ok().filter(|&id| id < TRANSITION_COUNT && id.to_string() == raw)
}

/// `transitionpool`: None (no array) enables all 27; an array keeps its valid ids, sorted and once each.
fn transition_pool(v: &Value) -> Option<Vec<u8>> {
    let mut ids: Vec<u8> = v.as_array()?.iter().take(MAX_TRANSITION_POOL_ENTRIES).filter_map(|id| id.as_str().and_then(transition_id)).collect();
    ids.sort_unstable();
    ids.dedup();
    Some(ids)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Timer,
    Daytime,
    DayOfWeek,
    DayNight,
    Logon,
    Never,
}

impl Mode {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("daytime") => Self::Daytime,
            Some("dayofweek") => Self::DayOfWeek,
            Some("daynight") => Self::DayNight,
            Some("logon") => Self::Logon,
            Some("never") => Self::Never,
            _ => Self::Timer,
        }
    }

    #[cfg(test)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timer => "timer",
            Self::Daytime => "daytime",
            Self::DayOfWeek => "dayofweek",
            Self::DayNight => "daynight",
            Self::Logon => "logon",
            Self::Never => "never",
        }
    }
}

/// Wallpaper Engine `daynighttiming`: how a `daynight` playlist changes wallpaper within the current group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DayNightTiming {
    #[default]
    Timer,
    Logon,
    Never,
}

impl DayNightTiming {
    fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("logon") => Self::Logon,
            Some("never") => Self::Never,
            _ => Self::Timer,
        }
    }
}

/// Wallpaper Engine `daynightsource`: what decides between day and night.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DayNightSource {
    /// The `sunrise` and `sunset` times.
    #[default]
    User,
    /// The desktop's light or dark preference (Wallpaper Engine: the Windows theme).
    Theme,
    /// Sunrise and sunset calculated for `latitude` and `longitude`.
    Location,
}

impl DayNightSource {
    fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("theme") => Self::Theme,
            Some("location") => Self::Location,
            _ => Self::User,
        }
    }
}

/// The group of a `daynight` playlist item, and the group that is showing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DayNightPeriod {
    #[default]
    Day,
    Night,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Playlist {
    /// What `play` takes: a wallpaper folder or Workshop id.
    pub items: Vec<String>,
    /// Wallpaper Engine `daytimeend`: fraction of the day each item ends at (Time of day mode).
    pub ends: Vec<Option<f64>>,
    /// Optional local preset name per item (aligned with `items` and `ends`).
    pub presets: Vec<Option<String>>,
    /// Wallpaper Engine item `tag` (aligned with `items`): `"night"` is the night group, anything else is day.
    pub tags: Vec<DayNightPeriod>,
    /// Inline Wallpaper Engine `propertyPresets` overrides keyed by normalized item arg or id.
    pub property_presets: HashMap<String, Map<String, Value>>,
    pub mode: Mode,
    pub delay_secs: u64,
    pub random: bool,
    /// Wallpaper Engine `updateonpause`: allow scheduled changes while paused.
    pub update_on_pause: bool,
    /// Wallpaper Engine `videosequence`: advance when a video finishes (parsed; engine trigger awaits VideoPlayer EOF).
    #[allow(dead_code)]
    pub video_sequence: bool,
    pub daynight_timing: DayNightTiming,
    pub daynight_source: DayNightSource,
    /// Wallpaper Engine `sunrise` and `sunset`: minutes since midnight.
    pub sunrise_mins: u16,
    pub sunset_mins: u16,
    /// `(latitude, longitude)` in degrees for `DayNightSource::Location`; east and north are positive.
    pub daynight_coords: Option<(f64, f64)>,
    pub transition: Transition,
    /// Wallpaper Engine `transitiontime`, 0 to `MAX_TRANSITION_MS`.
    pub transition_ms: u32,
    /// Wallpaper Engine `transitionpool` for `Transition::Random`: None enables all 27.
    pub transition_pool: Option<Vec<u8>>,
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\']) && !name.chars().any(char::is_control)
}

/// Validates a plain preset name or wallpaper id used as a single path component.
/// Rejects empty or untrimmed strings, `..`, `/`, `\`, leading `.`, control chars, and > 200 bytes.
pub fn valid_preset_name(name: &str) -> bool {
    !name.is_empty()
        && name == name.trim()
        && name.len() <= MAX_PRESET_NAME_BYTES
        && valid_name(name)
}

pub fn path(name: &str) -> PathBuf {
    crate::ctl::config_dir().join("playlists").join(format!("{name}.json"))
}

pub fn presets_dir() -> PathBuf {
    crate::ctl::config_dir().join("presets")
}

/// Default path to the persisted logon-session marker file (`<state_dir>/rust-lwpe/logon-sessions.json`).
#[allow(dead_code)]
pub fn logon_state_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".local/state")
        });
    base.join("rust-lwpe/logon-sessions.json")
}

#[allow(dead_code)]
fn valid_session_part(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_SESSION_ID_PART_BYTES
        && !raw.chars().any(|c| c.is_control() || c == ':')
}

#[allow(dead_code)]
fn valid_session_id(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > MAX_SESSION_ID_PART_BYTES * 2 + 1 || raw.chars().any(char::is_control) {
        return false;
    }
    match raw.split_once(':') {
        Some((boot, session)) => valid_session_part(boot) && valid_session_part(session),
        None => valid_session_part(raw),
    }
}

/// Combines a kernel `boot_id` and optional `XDG_SESSION_ID` into `"<boot_id>:<session_id>"`
/// (or `"<boot_id>"` when `XDG_SESSION_ID` is unset or invalid).
/// Returns `None` when `boot_id` is missing, empty, oversized, or contains control chars or `:`.
#[allow(dead_code)]
pub fn format_session_id(boot_id: Option<&str>, xdg_session: Option<&str>) -> Option<String> {
    let boot = boot_id?.trim();
    if !valid_session_part(boot) {
        return None;
    }
    let Some(session) = xdg_session.map(str::trim).filter(|s| valid_session_part(s)) else {
        return Some(boot.to_string());
    };
    Some(format!("{boot}:{session}"))
}

/// Current OS login session identifier, derived from `/proc/sys/kernel/random/boot_id`
/// and `XDG_SESSION_ID` when set and valid.
#[allow(dead_code)]
pub fn login_session_id() -> Option<String> {
    let boot = crate::profile::read_bounded(Path::new(BOOT_ID_PATH), MAX_SESSION_ID_PART_BYTES + 16)
        .ok()
        .and_then(|b| String::from_utf8(b).ok());
    let xdg = std::env::var("XDG_SESSION_ID").ok();
    format_session_id(boot.as_deref(), xdg.as_deref())
}

#[derive(Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
struct LogonState {
    session_id: String,
    done: Vec<(String, String)>,
}

#[allow(dead_code)]
fn read_logon_state(path: &Path) -> Option<LogonState> {
    let bytes = crate::profile::read_bounded(path, MAX_LOGON_STATE_BYTES).ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    let obj = v.as_object()?;
    let session_id = obj.get("session_id")?.as_str()?;
    if !valid_session_id(session_id) {
        return None;
    }
    let arr = obj.get("done")?.as_array()?;
    let mut done: Vec<(String, String)> = Vec::with_capacity(arr.len().min(MAX_LOGON_DONE_ENTRIES));
    for entry in arr {
        let pair = entry.as_array()?;
        if pair.len() != 2 {
            return None;
        }
        let region = pair[0].as_str()?;
        let name = pair[1].as_str()?;
        if done.len() < MAX_LOGON_DONE_ENTRIES
            && !done.iter().any(|(r, p)| r.as_str() == region && p.as_str() == name)
        {
            done.push((region.to_string(), name.to_string()));
        }
    }
    Some(LogonState { session_id: session_id.to_string(), done })
}

#[allow(dead_code)]
fn encode_logon_state(state: &LogonState) -> Option<Vec<u8>> {
    let done: Vec<Value> = state
        .done
        .iter()
        .map(|(region, name)| serde_json::json!([region, name]))
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "session_id": state.session_id,
        "done": done,
    }))
    .ok()
}

/// Returns `true` when the `logon` playlist `playlist_name` on `region_key` has not yet
/// advanced during `session_id`, or when the marker file is missing, corrupt, oversized,
/// or belongs to a different session.
#[allow(dead_code)]
pub fn should_advance_logon(path: &Path, session_id: &str, region_key: &str, playlist_name: &str) -> bool {
    let Some(state) = read_logon_state(path) else {
        return true;
    };
    if state.session_id != session_id {
        return true;
    }
    !state.done.iter().any(|(r, p)| r.as_str() == region_key && p.as_str() == playlist_name)
}

/// Records `(region_key, playlist_name)` as advanced for `session_id` in `path`.
/// Replaces any previous session's entries, caps `done` at `MAX_LOGON_DONE_ENTRIES`,
/// and writes atomically via a temporary file in the same directory. Best-effort on error.
#[allow(dead_code)]
pub fn mark_logon_done(path: &Path, session_id: &str, region_key: &str, playlist_name: &str) {
    if !valid_session_id(session_id) {
        return;
    }
    let mut state = match read_logon_state(path) {
        Some(existing) if existing.session_id == session_id => existing,
        _ => LogonState { session_id: session_id.to_string(), done: Vec::new() },
    };
    if state.done.iter().any(|(r, p)| r.as_str() == region_key && p.as_str() == playlist_name) {
        return;
    }
    while state.done.len() >= MAX_LOGON_DONE_ENTRIES {
        state.done.remove(0);
    }
    state.done.push((region_key.to_string(), playlist_name.to_string()));
    let mut encoded = encode_logon_state(&state);
    while encoded.as_ref().is_some_and(|b| b.len() > MAX_LOGON_STATE_BYTES) && state.done.len() > 1 {
        state.done.remove(0);
        encoded = encode_logon_state(&state);
    }
    let Some(bytes) = encoded.filter(|b| b.len() <= MAX_LOGON_STATE_BYTES) else {
        return;
    };
    let _ = crate::profile::write_bytes_atomic(path, &bytes, "logon");
}

pub fn load(name: &str) -> R<Playlist> {
    if !valid_name(name) {
        return Err(format!("{name:?}: not a playlist name").into());
    }
    let b = std::fs::read(path(name)).map_err(|e| format!("playlist {name}: {e}"))?;
    let v: Value = serde_json::from_slice(&b).map_err(|e| format!("playlist {name}: {e}"))?;
    Ok(parse(&v))
}

fn is_stripped_entry(k: &str, v: &Value) -> bool {
    k == "_sound"
        || v.as_str().is_some_and(|s| {
            s.starts_with("cmd:") || s.starts_with("file:") || s.starts_with("directory:") || s.starts_with("web:")
        })
}

/// Drops empty/oversized keys, Wallpaper Engine user shortcuts (`cmd:`, `file:`,
/// `directory:`, `web:`), and local `_sound` paths, matching `gui/src/presets.rs`.
fn sanitize_preset_map(raw: &Map<String, Value>) -> Map<String, Value> {
    raw.iter()
        .filter(|(k, v)| !k.is_empty() && k.len() <= MAX_PRESET_KEY_BYTES && !is_stripped_entry(k, v))
        .take(MAX_PRESET_KEYS)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Loads and validates `<presets_dir>/<id>/<name>.json`'s `properties` object.
/// Rejects invalid names, symlinks, non-regular files, and files over `MAX_PRESET_FILE_BYTES`.
pub fn load_local_preset(presets_dir: &Path, id: &str, name: &str) -> R<Map<String, Value>> {
    if !valid_preset_name(id) {
        return Err(format!("{id:?}: not a valid wallpaper id").into());
    }
    if !valid_preset_name(name) {
        return Err(format!("{name:?}: not a valid preset name").into());
    }
    let dir = presets_dir.join(id);
    let dir_meta = std::fs::symlink_metadata(&dir).map_err(|e| format!("preset dir {id}: {e}"))?;
    if !dir_meta.file_type().is_dir() {
        return Err(format!("preset dir {id}: not a regular directory").into());
    }
    let canon_dir = dir.canonicalize().map_err(|e| format!("preset dir {id}: {e}"))?;
    let file_path = dir.join(format!("{name}.json"));
    let meta = std::fs::symlink_metadata(&file_path).map_err(|e| format!("preset {id}/{name}: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!("preset {id}/{name}: not a regular file").into());
    }
    if meta.len() > MAX_PRESET_FILE_BYTES {
        return Err(format!("preset {id}/{name}: exceeds {MAX_PRESET_FILE_BYTES} bytes").into());
    }
    let file = std::fs::File::open(&file_path).map_err(|e| format!("preset {id}/{name}: {e}"))?;
    let fmeta = file.metadata().map_err(|e| format!("preset {id}/{name}: {e}"))?;
    if !fmeta.file_type().is_file() {
        return Err(format!("preset {id}/{name}: not a regular file").into());
    }
    let dir_after = std::fs::symlink_metadata(&dir).map_err(|e| format!("preset dir {id}: {e}"))?;
    let canon_file = file_path.canonicalize().map_err(|e| format!("preset {id}/{name}: {e}"))?;
    if !dir_after.file_type().is_dir() || !canon_file.starts_with(&canon_dir) {
        return Err(format!("preset {id}/{name}: path changed while opening").into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (dir_meta.dev(), dir_meta.ino()) != (dir_after.dev(), dir_after.ino())
            || (meta.dev(), meta.ino()) != (fmeta.dev(), fmeta.ino())
        {
            return Err(format!("preset {id}/{name}: changed while opening").into());
        }
    }
    if fmeta.len() > MAX_PRESET_FILE_BYTES {
        return Err(format!("preset {id}/{name}: exceeds {MAX_PRESET_FILE_BYTES} bytes").into());
    }
    let mut bytes = Vec::with_capacity(fmeta.len().min(MAX_PRESET_FILE_BYTES) as usize);
    file.take(MAX_PRESET_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("preset {id}/{name}: {e}"))?;
    if bytes.len() as u64 > MAX_PRESET_FILE_BYTES {
        return Err(format!("preset {id}/{name}: exceeds {MAX_PRESET_FILE_BYTES} bytes").into());
    }
    let body = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let value: Value = serde_json::from_slice(body).map_err(|e| format!("preset {id}/{name}: {e}"))?;
    let props = value
        .as_object()
        .and_then(|o| o.get("properties"))
        .and_then(Value::as_object)
        .ok_or_else(|| format!("preset {id}/{name}: missing properties object"))?;
    Ok(sanitize_preset_map(props))
}

/// Merges transient preset override keys onto `base` without modifying disk state.
pub fn merge_overrides(mut base: HashMap<String, Value>, preset: Option<&HashMap<String, Value>>) -> HashMap<String, Value> {
    if let Some(p) = preset {
        for (k, v) in p {
            base.insert(k.clone(), v.clone());
        }
    }
    base
}

/// Merges a named local preset from `presets_dir` onto `base` transiently.
/// On missing or invalid presets, logs a warning and returns `base` unchanged.
pub fn apply_entry_preset_from(mut base: HashMap<String, Value>, presets_dir: &Path, id: &str, preset_name: Option<&str>) -> HashMap<String, Value> {
    let Some(name) = preset_name else {
        return base;
    };
    match load_local_preset(presets_dir, id, name) {
        Ok(props) => {
            for (k, v) in props {
                base.insert(k, v);
            }
        }
        Err(e) => eprintln!("rust-lwpe: ignoring playlist preset: {e}"),
    }
    base
}

/// A project.json path (Wallpaper Engine's form, Windows paths too) or a folder becomes a folder if it exists, else its Workshop id.
fn item_arg(file: &str) -> String {
    let f = file.replace('\\', "/");
    let f = f.strip_suffix("/project.json").unwrap_or(&f).trim_end_matches('/');
    if Path::new(f).is_dir() {
        return f.to_string();
    }
    f.rsplit('/').next().unwrap_or(f).to_string()
}

pub fn parse(v: &Value) -> Playlist {
    let s = &v["settings"];
    let mut items = Vec::new();
    let mut ends = Vec::new();
    let mut presets = Vec::new();
    let mut tags = Vec::new();
    for entry in v["items"].as_array().into_iter().flatten() {
        let Some(file) = entry.as_str().or_else(|| entry["file"].as_str()) else {
            continue;
        };
        items.push(item_arg(file));
        ends.push(entry["daytimeend"].as_f64());
        presets.push(entry["preset"].as_str().filter(|p| valid_preset_name(p)).map(str::to_string));
        tags.push(match entry["tag"].as_str() {
            Some("night") => DayNightPeriod::Night,
            _ => DayNightPeriod::Day,
        });
    }
    let mut property_presets = HashMap::new();
    if let Some(pp) = v.get("propertyPresets").and_then(Value::as_object) {
        for (raw_key, val) in pp.iter().take(MAX_PROPERTY_PRESET_ENTRIES) {
            if raw_key.is_empty() {
                continue;
            }
            let Some(obj) = val.as_object() else { continue };
            let clean = sanitize_preset_map(obj);
            if !clean.is_empty() {
                property_presets.insert(item_arg(raw_key), clean);
            }
        }
    }
    Playlist {
        items,
        ends,
        presets,
        tags,
        property_presets,
        mode: Mode::parse(s["mode"].as_str()),
        delay_secs: s["delay"].as_u64().unwrap_or(60).max(1).saturating_mul(60),
        random: s["order"].as_str().unwrap_or("random") == "random",
        update_on_pause: s["updateonpause"].as_bool().unwrap_or(false),
        video_sequence: s["videosequence"].as_bool().unwrap_or(false),
        daynight_timing: DayNightTiming::parse(s["daynighttiming"].as_str()),
        daynight_source: DayNightSource::parse(s["daynightsource"].as_str()),
        sunrise_mins: minute_of_day(&s["sunrise"]).unwrap_or(7 * 60),
        sunset_mins: minute_of_day(&s["sunset"]).unwrap_or(20 * 60),
        daynight_coords: degrees(&s["latitude"], 90.0).zip(degrees(&s["longitude"], 180.0)),
        transition: Transition::parse(s["transition"].as_str()),
        transition_ms: s["transitiontime"]
            .as_f64()
            .filter(|ms| ms.is_finite())
            .map_or(DEFAULT_TRANSITION_MS, |ms| ms.clamp(0.0, MAX_TRANSITION_MS as f64) as u32),
        transition_pool: transition_pool(&s["transitionpool"]),
    }
}

/// The transition a change of wallpaper plays (`0..TRANSITION_COUNT`), or None to switch at once.
/// `r` is a random number that picks for `Transition::Random`.
pub fn resolve_transition(list: &Playlist, r: u64) -> Option<u8> {
    if list.transition_ms == 0 {
        return None;
    }
    match list.transition {
        Transition::None | Transition::NoFlicker => None,
        Transition::Effect(id) => Some(id),
        Transition::Random => match &list.transition_pool {
            None => Some((r % u64::from(TRANSITION_COUNT)) as u8),
            Some(pool) if pool.is_empty() => None,
            Some(pool) => Some(pool[(r % pool.len() as u64) as usize]),
        },
    }
}

fn minute_of_day(v: &Value) -> Option<u16> {
    v.as_u64().filter(|&m| m < 24 * 60).map(|m| m as u16)
}

fn degrees(v: &Value, limit: f64) -> Option<f64> {
    v.as_f64().filter(|d| (-limit..=limit).contains(d))
}

/// Whether `minute` is between `sunrise` and `sunset`. A sunrise later than the sunset
/// makes the day run over midnight; equal times are always day, as in Wallpaper Engine.
pub fn is_day_at(minute: u16, sunrise: u16, sunset: u16) -> bool {
    if sunrise == sunset {
        true
    } else if sunrise < sunset {
        (sunrise..sunset).contains(&minute)
    } else {
        minute >= sunrise || minute < sunset
    }
}

/// The sun on one day at one place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sun {
    /// Local sunrise and sunset in minutes since midnight.
    Times(u16, u16),
    /// It does not set.
    AlwaysUp,
    /// It does not rise.
    AlwaysDown,
}

/// Sunrise and sunset from NOAA's general solar position equations (accurate to a few minutes).
/// `None` for invalid input.
pub fn solar_sunrise_sunset(year: i32, month: u32, day: u32, lat_deg: f64, lon_deg: f64, tz_offset_mins: i32) -> Option<Sun> {
    if !(-90.0..=90.0).contains(&lat_deg) || !(-180.0..=180.0).contains(&lon_deg) {
        return None;
    }
    let leap = year.rem_euclid(4) == 0 && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0);
    let months: [u32; 12] = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let before = usize::try_from(month).ok()?.checked_sub(1)?;
    if day == 0 || day > *months.get(before)? {
        return None;
    }
    let day_of_year = months[..before].iter().sum::<u32>() + day;
    // Fraction of the year at noon, in radians.
    let days_in_year = if leap { 366.0 } else { 365.0 };
    let g = std::f64::consts::TAU / days_in_year * f64::from(day_of_year - 1);
    let eqtime = 229.18 * (0.000075 + 0.001868 * g.cos() - 0.032077 * g.sin() - 0.014615 * (2.0 * g).cos() - 0.040849 * (2.0 * g).sin());
    let decl = 0.006918 - 0.399912 * g.cos() + 0.070257 * g.sin() - 0.006758 * (2.0 * g).cos() + 0.000907 * (2.0 * g).sin()
        - 0.002697 * (3.0 * g).cos()
        + 0.00148 * (3.0 * g).sin();
    let lat = lat_deg.to_radians();
    let cos_hour_angle = 90.833_f64.to_radians().cos() / (lat.cos() * decl.cos()) - lat.tan() * decl.tan();
    if cos_hour_angle < -1.0 {
        return Some(Sun::AlwaysUp);
    }
    if cos_hour_angle > 1.0 {
        return Some(Sun::AlwaysDown);
    }
    let hour_angle = cos_hour_angle.acos().to_degrees();
    let local = |angle: f64| {
        let utc = 720.0 - 4.0 * (lon_deg + angle) - eqtime;
        (utc.round() + f64::from(tz_offset_mins)).rem_euclid(1440.0) as u16
    };
    Some(Sun::Times(local(hour_angle), local(-hour_angle)))
}

/// Reads `busctl --json=short` output of the settings portal's `color-scheme`, a `u32`
/// inside one or two variants: 1 prefers dark, 2 prefers light, 0 states no preference.
pub fn parse_portal_color_scheme(json: &str) -> Option<DayNightPeriod> {
    fn code(v: &Value) -> Option<u64> {
        match v {
            Value::Object(o) => match o.get("type").and_then(Value::as_str) {
                Some("u") => o.get("data")?.as_u64(),
                Some("v") | None => code(o.get("data")?),
                _ => None,
            },
            Value::Array(a) => code(a.first()?),
            _ => v.as_u64(),
        }
    }
    match code(&serde_json::from_str::<Value>(json).ok()?)? {
        1 => Some(DayNightPeriod::Night),
        2 => Some(DayNightPeriod::Day),
        _ => None,
    }
}

/// The desktop's light or dark preference from the settings portal:
/// `Some(Some(period))` when set, `Some(None)` when explicitly unpreferred (`0`),
/// and `None` when the portal cannot be reached or returned invalid output.
/// Blocks for up to 3 s when the portal hangs.
pub fn system_theme_period() -> Option<Option<DayNightPeriod>> {
    const MAX_REPLY_BYTES: u64 = 4096;
    let mut child = Command::new("timeout")
        .args(["--kill-after=1s", "2s", "busctl", "--user", "--json=short", "--timeout=1", "call"])
        .args(["org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop", "org.freedesktop.portal.Settings"])
        .args(["Read", "ss", "org.freedesktop.appearance", "color-scheme"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut reply = String::new();
    let read = child.stdout.take().map(|out| out.take(MAX_REPLY_BYTES + 1).read_to_string(&mut reply));
    let status = child.wait().ok()?;
    let complete = matches!(read, Some(Ok(n)) if n as u64 <= MAX_REPLY_BYTES);
    (status.success() && complete).then(|| parse_portal_color_scheme(&reply))
}

/// The items belonging to `period`'s group (empty when no item has that tag).
pub fn group_indices(list: &Playlist, period: DayNightPeriod) -> Vec<usize> {
    (0..list.items.len()).filter(|&i| list.tags.get(i).copied().unwrap_or_default() == period).collect()
}

/// Day or night at `minute`. `theme` is the desktop's preference and `sun` the calculated sunrise
/// and sunset; each counts only for its `daynightsource`. Without a preference or coordinates it is
/// day, as in Wallpaper Engine (2.9.23 `0x1400679c0`); the playlist's own times count only for `User`.
pub fn effective_period(list: &Playlist, minute: u16, theme: Option<DayNightPeriod>, sun: Option<Sun>) -> DayNightPeriod {
    let day = match (list.daynight_source, sun) {
        (DayNightSource::Theme, _) => return theme.unwrap_or(DayNightPeriod::Day),
        (DayNightSource::User, _) => is_day_at(minute, list.sunrise_mins, list.sunset_mins),
        (DayNightSource::Location, Some(Sun::Times(sunrise, sunset))) => is_day_at(minute, sunrise, sunset),
        (DayNightSource::Location, Some(Sun::AlwaysUp) | None) => true,
        (DayNightSource::Location, Some(Sun::AlwaysDown)) => false,
    };
    if day { DayNightPeriod::Day } else { DayNightPeriod::Night }
}

/// The first item to show from `period`'s group, or `None` when that group is empty.
pub fn pick_in_group(list: &Playlist, period: DayNightPeriod, r: u64) -> Option<usize> {
    let group = group_indices(list, period);
    if group.is_empty() {
        return None;
    }
    let at = if list.random { r as usize % group.len() } else { 0 };
    Some(group[at])
}

/// The item after `cur` in `period`'s group (never `cur` again when there is another one);
/// a first pick when `cur` is `None` or belongs to the other group, and `None` when `period`'s
/// group is empty.
pub fn next_in_group(list: &Playlist, cur: Option<usize>, period: DayNightPeriod, r: u64) -> Option<usize> {
    let group = group_indices(list, period);
    if group.is_empty() {
        return None;
    }
    let Some(pos) = cur.and_then(|c| group.iter().position(|&i| i == c)) else {
        let at = if list.random { r as usize % group.len() } else { 0 };
        return Some(group[at]);
    };
    let n = group.len();
    let step = if list.random && n > 1 { 1 + r as usize % (n - 1) } else { 1 };
    Some(group[(pos + step) % n])
}

/// Returns the inclusive `(start, end)` weekday range (`0` = Monday .. `6` = Sunday)
/// covered by item `idx` when `count` items share the week.
/// Matches Wallpaper Engine's `getDayOfWeekLabel` division (capped at 7 items).
pub fn weekday_range(count: usize, idx: usize) -> Option<(u8, u8)> {
    let active = count.clamp(1, 7);
    if count == 0 || idx >= active {
        return None;
    }
    let mut rem = 7usize;
    for o in 0..active {
        let start = 7 - rem;
        let span = if o + 1 < active { rem / (active - o) } else { rem };
        rem -= span;
        if o == idx {
            return Some((start as u8, (start + span - 1) as u8));
        }
    }
    None
}

impl Playlist {
    /// Whether this mode picks by clock/calendar rather than resuming the last wallpaper.
    pub fn is_scheduled(&self) -> bool {
        matches!(self.mode, Mode::Daytime | Mode::DayOfWeek)
    }

    /// Time of day: the item whose span holds `day` (0..1).
    pub fn slot(&self, day: f64) -> usize {
        let last = self.items.len().saturating_sub(1);
        self.ends[..last].iter().position(|e| e.is_some_and(|e| day < e)).unwrap_or(last)
    }

    /// Day of week: the item whose weekday span holds `weekday` (`0` = Monday .. `6` = Sunday).
    pub fn weekday_slot(&self, weekday: u8) -> usize {
        let n = self.items.len();
        if n <= 1 {
            return 0;
        }
        let day = weekday % 7;
        let active = n.min(7);
        for i in 0..active {
            if let Some((start, end)) = weekday_range(active, i)
                && (start..=end).contains(&day)
            {
                return i;
            }
        }
        active - 1
    }

    /// Item to show when starting or restoring a playlist.
    /// `startup` is true only on initial daemon restore so `logon` advances once per run.
    pub fn start_index(&self, resume: Option<usize>, startup: bool, day: f64, weekday: u8, r: u64) -> usize {
        match self.mode {
            Mode::Daytime | Mode::DayOfWeek => self.pick_at(None, day, weekday, r),
            Mode::Logon if startup => self.pick_at(resume, day, weekday, r),
            Mode::DayNight | Mode::Logon | Mode::Never | Mode::Timer => resume.unwrap_or_else(|| self.pick_at(None, day, weekday, r)),
        }
    }

    /// Whether this playlist moves on once per login session.
    pub fn advances_at_logon(&self) -> bool {
        match self.mode {
            Mode::Logon => true,
            Mode::DayNight => self.daynight_timing == DayNightTiming::Logon,
            Mode::Timer | Mode::Daytime | Mode::DayOfWeek | Mode::Never => false,
        }
    }

    /// `start_index` for a `daynight` playlist: `resume` stays while it is in `period`'s group.
    /// `startup` moves past it once per login when the timing is `logon`.
    /// Returns `None` when no item belongs to `period`'s group.
    pub fn start_in_period(&self, resume: Option<usize>, startup: bool, period: DayNightPeriod, r: u64) -> Option<usize> {
        match resume {
            Some(cur) if startup && self.advances_at_logon() => next_in_group(self, Some(cur), period, r),
            Some(cur) if group_indices(self, period).contains(&cur) => Some(cur),
            _ => pick_in_group(self, period, r),
        }
    }

    /// The item after `cur`; a `daynight` playlist stays in `period`'s group and returns `None`
    /// when that group is empty.
    pub fn next_index(&self, cur: Option<usize>, day: f64, weekday: u8, period: DayNightPeriod, r: u64) -> Option<usize> {
        if self.items.is_empty() {
            return None;
        }
        match self.mode {
            Mode::DayNight => next_in_group(self, cur, period, r),
            _ => Some(self.pick_at(cur, day, weekday, r)),
        }
    }

    /// Items to try, in order, when showing `at`: the ones after it stand in for one that
    /// does not load, those of `period`'s group first under `daynight`.
    pub fn load_order(&self, at: usize, period: DayNightPeriod) -> Vec<usize> {
        let n = self.items.len();
        let mut order: Vec<usize> = (0..n).map(|k| (at + k) % n).collect();
        if self.mode == Mode::DayNight {
            let group = group_indices(self, period);
            order.sort_by_key(|i| !group.contains(i));
        }
        order
    }

    /// Whether there is another item to change to.
    pub fn has_other_item(&self, period: DayNightPeriod) -> bool {
        match self.mode {
            Mode::DayNight => group_indices(self, period).len() > 1,
            _ => self.items.len() > 1,
        }
    }

    /// Day or night right now; `theme` is the desktop's preference, when known.
    pub fn period_now(&self, theme: Option<DayNightPeriod>) -> DayNightPeriod {
        let (year, month, day, tz_offset_mins, minute) = local_date_and_tz();
        let sun = match (self.daynight_source, self.daynight_coords) {
            (DayNightSource::Location, Some((lat, lon))) => solar_sunrise_sunset(year, month, day, lat, lon, tz_offset_mins),
            _ => None,
        };
        effective_period(self, minute, theme, sun)
    }

    /// The item to show after `cur` (None: the first one). `day` is 0..1, `weekday` is 0 (Mon)..6 (Sun). `r` is a random number.
    pub fn pick_at(&self, cur: Option<usize>, day: f64, weekday: u8, r: u64) -> usize {
        let n = self.items.len().max(1);
        match (self.mode, self.random, cur) {
            (Mode::Daytime, ..) => self.slot(day),
            (Mode::DayOfWeek, ..) => self.weekday_slot(weekday),
            (_, true, None) => r as usize % n,
            (_, true, Some(c)) if n > 1 => (c + 1 + r as usize % (n - 1)) % n,
            (_, _, Some(c)) => (c + 1) % n,
            _ => 0,
        }
    }

    pub fn index_of(&self, id: &str) -> Option<usize> {
        self.items.iter().position(|i| Path::new(i).file_name().is_some_and(|f| f == id))
    }

    pub fn due_at(&self, cur: usize, elapsed_secs: u64, day: f64, weekday: u8) -> bool {
        match self.mode {
            Mode::Timer => elapsed_secs >= self.delay_secs,
            Mode::Daytime => self.slot(day) != cur,
            Mode::DayOfWeek => self.weekday_slot(weekday) != cur,
            // The change between day and night is the engine's; this is the timer within a group.
            Mode::DayNight => self.daynight_timing == DayNightTiming::Timer && elapsed_secs >= self.delay_secs,
            Mode::Logon | Mode::Never => false,
        }
    }

    /// Local preset name configured for item `at`, if any.
    pub fn preset_at(&self, at: usize) -> Option<&str> {
        self.presets.get(at).and_then(Option::as_deref)
    }

    /// Inline `propertyPresets` map for item `at`, if present.
    pub fn property_preset_at(&self, at: usize) -> Option<&Map<String, Value>> {
        let item = self.items.get(at)?;
        self.property_presets.get(item).or_else(|| {
            let id = Path::new(item).file_name()?.to_str()?;
            self.property_presets.get(id)
        })
    }

    /// Resolves transient preset overrides for item `at`: inline `propertyPresets`
    /// followed by the local named preset file (so the explicit per-entry preset wins).
    pub fn entry_overrides_from(&self, presets_dir: &Path, at: usize, id: &str) -> Option<HashMap<String, Value>> {
        let mut delta = HashMap::new();
        if let Some(inline) = self.property_preset_at(at) {
            for (k, v) in inline {
                delta.insert(k.clone(), v.clone());
            }
        }
        let delta = apply_entry_preset_from(delta, presets_dir, id, self.preset_at(at));
        (!delta.is_empty()).then_some(delta)
    }
}

pub fn random() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new().build_hasher().finish()
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

pub fn today() -> f64 {
    day_fraction(unix_now())
}

pub fn today_weekday() -> u8 {
    weekday(unix_now())
}

struct LocalTime {
    /// Time of day, 0..1.
    day_fraction: f64,
    /// `0` = Monday .. `6` = Sunday.
    weekday: u8,
    year: i32,
    month: u32,
    day: u32,
    /// Minutes since midnight.
    minute: u16,
    /// Minutes east of UTC.
    tz_offset_mins: i32,
}

fn local_tm(unix: i64) -> Option<LocalTime> {
    #[repr(C)]
    struct Tm {
        sec: i32,
        min: i32,
        hour: i32,
        mday: i32,
        mon: i32,
        year: i32,
        wday: i32,
        _yday: i32,
        _isdst: i32,
        gmtoff: i64,
        _zone: *const u8,
    }
    unsafe extern "C" {
        fn localtime_r(t: *const i64, tm: *mut Tm) -> *mut Tm;
    }
    let mut tm = Tm {
        sec: 0,
        min: 0,
        hour: 0,
        mday: 0,
        mon: 0,
        year: 0,
        wday: 0,
        _yday: 0,
        _isdst: 0,
        gmtoff: 0,
        _zone: std::ptr::null(),
    };
    // SAFETY: both pointers are valid for the call; glibc's struct tm has this layout on 64-bit Linux.
    if unsafe { localtime_r(&unix, &mut tm) }.is_null() {
        return None;
    }
    Some(LocalTime {
        day_fraction: (tm.hour * 3600 + tm.min * 60 + tm.sec) as f64 / 86400.0,
        // glibc tm_wday: 0 = Sunday .. 6 = Saturday -> Wallpaper Engine: 0 = Monday .. 6 = Sunday.
        weekday: (tm.wday + 6).rem_euclid(7) as u8,
        year: tm.year + 1900,
        month: (tm.mon + 1) as u32,
        day: tm.mday as u32,
        minute: (tm.hour * 60 + tm.min) as u16,
        tz_offset_mins: (tm.gmtoff / 60) as i32,
    })
}

/// Local time of day as a fraction (0..1) for a Unix time.
pub fn day_fraction(unix: i64) -> f64 {
    local_tm(unix).map_or(0.0, |t| t.day_fraction)
}

/// Local weekday (`0` = Monday .. `6` = Sunday) for a Unix time.
pub fn weekday(unix: i64) -> u8 {
    local_tm(unix).map_or(0, |t| t.weekday)
}

/// Now, local: `(year, month, day, minutes east of UTC, minutes since midnight)`.
pub fn local_date_and_tz() -> (i32, u32, u32, i32, u16) {
    local_tm(unix_now()).map_or((1970, 1, 1, 0, 0), |t| (t.year, t.month, t.day, t.tz_offset_mins, t.minute))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn timer(n: usize, random: bool) -> Playlist {
        Playlist {
            items: (0..n).map(|i| i.to_string()).collect(),
            ends: vec![None; n],
            presets: vec![None; n],
            tags: vec![DayNightPeriod::Day; n],
            property_presets: HashMap::new(),
            mode: Mode::Timer,
            delay_secs: 60,
            random,
            update_on_pause: false,
            video_sequence: false,
            daynight_timing: DayNightTiming::Timer,
            daynight_source: DayNightSource::User,
            sunrise_mins: 420,
            sunset_mins: 1200,
            daynight_coords: None,
            transition: Transition::None,
            transition_ms: DEFAULT_TRANSITION_MS,
            transition_pool: None,
        }
    }

    /// A `daynight` playlist whose items are tagged by `tags`, one letter each: `d` or `n`.
    fn daynight(tags: &str, random: bool) -> Playlist {
        let mut p = timer(tags.len(), random);
        p.mode = Mode::DayNight;
        p.tags = tags.chars().map(|c| if c == 'n' { DayNightPeriod::Night } else { DayNightPeriod::Day }).collect();
        p
    }

    #[test]
    fn parses_wallpaper_engine_playlist_with_defaults() {
        let p = parse(&json!({"name": "a", "items": [
            "C:/Program Files (x86)/Steam/steamapps/workshop/content/431960/111/project.json",
            {"file": "C:\\Steam\\workshop\\content\\431960\\222\\project.json", "daytimeend": 0.25},
            {"file": "333"}
        ]}));
        assert_eq!(p.items, ["111", "222", "333"]);
        assert_eq!(p.ends, [None, Some(0.25), None]);
        assert_eq!(p.mode, Mode::Timer);
        assert!(p.random, "Wallpaper Engine's default order is random");
        assert_eq!(p.delay_secs, 3600, "default delay is 60 minutes");
        assert!(!p.update_on_pause);
        assert!(!p.video_sequence);
    }

    #[test]
    fn transitions_parse_like_wallpaper_engine_and_default_to_none() {
        let t = |v: Value| parse(&json!({"settings": {"transition": v}, "items": []})).transition;
        assert_eq!(parse(&json!({"items": []})).transition, Transition::None, "playlists without the key do not start fading");
        assert_eq!(t(json!("none")), Transition::None);
        assert_eq!(t(json!("-2")), Transition::NoFlicker);
        assert_eq!(t(json!("random")), Transition::Random);
        for id in 0..TRANSITION_COUNT {
            assert_eq!(t(json!(id.to_string())), Transition::Effect(id));
        }
        for bad in [json!("27"), json!("-1"), json!("+3"), json!("03"), json!(" 3"), json!("Random"), json!(""), json!(5), json!(null), json!(["0"])] {
            assert_eq!(t(bad.clone()), Transition::None, "{bad}");
        }
    }

    #[test]
    fn transition_time_defaults_to_1500_and_clamps_to_the_slider() {
        let ms = |v: Value| parse(&json!({"settings": {"transitiontime": v}, "items": []})).transition_ms;
        assert_eq!(parse(&json!({"items": []})).transition_ms, 1500);
        assert_eq!(ms(json!(0)), 0);
        assert_eq!(ms(json!(750)), 750);
        assert_eq!(ms(json!(3000)), 3000);
        assert_eq!(ms(json!(3001)), 3000);
        assert_eq!(ms(json!(u64::MAX)), 3000);
        assert_eq!(ms(json!(-50)), 0);
        assert_eq!(ms(json!(1234.9)), 1234);
        assert_eq!(ms(json!("1000")), 1500);
        assert_eq!(ms(json!(null)), 1500);
    }

    #[test]
    fn transition_pool_keeps_valid_ids_once_and_absent_means_all() {
        let pool = |v: Value| parse(&json!({"settings": {"transitionpool": v}, "items": []})).transition_pool;
        assert_eq!(parse(&json!({"items": []})).transition_pool, None);
        assert_eq!(pool(json!("0")), None, "not an array: all enabled");
        assert_eq!(pool(json!([])), Some(vec![]));
        assert_eq!(pool(json!(["26", "3", "3", "0", "27", "-2", 4, "x", null])), Some(vec![0, 3, 26]));
        let long: Vec<Value> = (0..200).map(|i| json!(if i < MAX_TRANSITION_POOL_ENTRIES { "x".to_string() } else { "5".to_string() })).collect();
        assert_eq!(pool(Value::Array(long)), Some(vec![]), "entries past the bound are not read");
    }

    #[test]
    fn resolve_transition_switches_at_once_unless_a_transition_runs() {
        let mut p = timer(2, false);
        assert_eq!(resolve_transition(&p, 7), None, "None");
        p.transition = Transition::NoFlicker;
        assert_eq!(resolve_transition(&p, 7), None);
        p.transition = Transition::Effect(13);
        assert_eq!(resolve_transition(&p, 7), Some(13));
        p.transition_ms = 0;
        assert_eq!(resolve_transition(&p, 7), None, "0 ms is an instant switch");
        p.transition_ms = 50;
        p.transition = Transition::Random;
        let all: std::collections::HashSet<u8> = (0..270).filter_map(|r| resolve_transition(&p, r)).collect();
        assert_eq!(all.len(), TRANSITION_COUNT as usize, "no pool: every transition");
        p.transition_pool = Some(vec![]);
        assert_eq!(resolve_transition(&p, 7), None, "empty pool: none");
        p.transition_pool = Some(vec![2, 9]);
        let picked: std::collections::HashSet<u8> = (0..10).filter_map(|r| resolve_transition(&p, r)).collect();
        assert_eq!(picked, [2, 9].into());
        assert_eq!(resolve_transition(&p, u64::MAX), Some(9));
    }

    #[test]
    fn parses_settings() {
        let p = parse(&json!({"settings": {"mode": "daytime", "order": "sorted", "delay": 0}, "items": []}));
        assert_eq!(p.mode, Mode::Daytime);
        assert!(!p.random);
        assert_eq!(p.delay_secs, 60, "delay is at least one minute");
    }

    #[test]
    fn parses_all_modes_and_boolean_settings() {
        for (raw, want) in [
            ("timer", Mode::Timer),
            ("daytime", Mode::Daytime),
            ("dayofweek", Mode::DayOfWeek),
            ("daynight", Mode::DayNight),
            ("logon", Mode::Logon),
            ("never", Mode::Never),
            ("unknown", Mode::Timer),
            ("login", Mode::Timer),
        ] {
            let p = parse(&json!({"settings": {"mode": raw}, "items": []}));
            assert_eq!(p.mode, want, "mode={raw}");
            if raw != "unknown" && raw != "login" {
                assert_eq!(p.mode.as_str(), raw);
            }
        }
        let bad = parse(&json!({
            "settings": {"mode": 42, "updateonpause": "yes", "videosequence": 1, "delay": u64::MAX},
            "items": []
        }));
        assert_eq!(bad.mode, Mode::Timer);
        assert!(!bad.update_on_pause);
        assert!(!bad.video_sequence);
        assert_eq!(bad.delay_secs, u64::MAX);

        let on = parse(&json!({
            "settings": {"mode": "timer", "updateonpause": true, "videosequence": true},
            "items": []
        }));
        assert!(on.update_on_pause);
        assert!(on.video_sequence);
    }

    #[test]
    fn weekday_ranges_match_wallpaper_engine_division() {
        assert_eq!(weekday_range(0, 0), None);
        let all: Vec<Vec<(u8, u8)>> = (1..=7)
            .map(|c| (0..c).map(|i| weekday_range(c, i).unwrap()).collect())
            .collect();
        assert_eq!(all[0], vec![(0, 6)]);
        assert_eq!(all[1], vec![(0, 2), (3, 6)]);
        assert_eq!(all[2], vec![(0, 1), (2, 3), (4, 6)]);
        assert_eq!(all[3], vec![(0, 0), (1, 2), (3, 4), (5, 6)]);
        assert_eq!(all[4], vec![(0, 0), (1, 1), (2, 2), (3, 4), (5, 6)]);
        assert_eq!(all[5], vec![(0, 0), (1, 1), (2, 2), (3, 3), (4, 4), (5, 6)]);
        assert_eq!(all[6], vec![(0, 0), (1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 6)]);
        assert_eq!(weekday_range(8, 6), Some((6, 6)));
        assert_eq!(weekday_range(8, 7), None);
    }

    #[test]
    fn dayofweek_mode_wraps_across_sunday_and_monday() {
        let mut p = timer(8, false);
        p.mode = Mode::DayOfWeek;
        assert!(p.is_scheduled());
        for d in 0..7u8 {
            assert_eq!(p.weekday_slot(d), d as usize);
            assert_eq!(p.pick_at(Some(0), 0.0, d, 0), d as usize);
            assert_eq!(p.start_index(Some(0), false, 0.0, d, 0), d as usize);
        }
        assert_eq!(p.weekday_slot(7), 0, "wraps Sunday -> Monday");
        assert!(p.due_at(6, 0, 0.0, 0), "Sunday slot rolls over to Monday");
        assert!(!p.due_at(6, 99999, 0.0, 6), "same weekday ignores timer");
        assert!(!p.due_at(0, 99999, 0.0, 7), "wrapped Monday matches slot 0");

        let mut three = timer(3, true);
        three.mode = Mode::DayOfWeek;
        let slots: Vec<usize> = (0..7u8).map(|d| three.weekday_slot(d)).collect();
        assert_eq!(slots, [0, 0, 1, 1, 2, 2, 2]);
        assert_eq!(timer(1, false).weekday_slot(5), 0);
    }

    #[test]
    fn logon_mode_advances_only_on_startup() {
        let mut p = timer(3, false);
        p.mode = Mode::Logon;
        assert!(!p.is_scheduled());
        assert_eq!(p.start_index(Some(0), true, 0.0, 0, 9), 1);
        assert_eq!(p.start_index(Some(2), true, 0.0, 0, 9), 0, "sorted logon wraps");
        assert_eq!(p.start_index(None, true, 0.0, 0, 9), 0);
        assert_eq!(p.start_index(Some(1), false, 0.0, 0, 9), 1, "non-startup resume keeps item");
        assert!(!p.due_at(0, 999_999, 0.5, 3), "logon never auto-advances on timer/clock");

        p.random = true;
        for r in 0..10 {
            let next = p.start_index(Some(1), true, 0.0, 0, r);
            assert!(next < 3 && next != 1, "r={r} next={next}");
        }
    }

    #[test]
    fn never_mode_resumes_and_never_auto_advances() {
        let mut p = timer(3, false);
        p.mode = Mode::Never;
        assert!(!p.is_scheduled());
        assert_eq!(p.start_index(Some(2), true, 0.5, 4, 0), 2);
        assert_eq!(p.start_index(None, true, 0.5, 4, 0), 0);
        assert!(!p.due_at(2, 999_999, 0.5, 4));
        assert_eq!(p.pick_at(Some(2), 0.0, 0, 0), 0, "manual next still advances");
    }

    #[test]
    fn existing_folder_items_stay_folders() {
        let dir = std::env::temp_dir().join(format!("lwpe-pl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("project.json");
        let p = parse(&json!({"items": [file.to_str().unwrap(), dir.to_str().unwrap()]}));
        assert_eq!(p.items, [dir.to_str().unwrap(); 2]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn names_are_plain_file_names() {
        assert!(valid_name("Night mix 2"));
        for bad in ["", "a/b", ".hidden", "..", "a\nb"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn load_reads_the_config_file_and_reports_missing_ones() {
        assert!(load("../x").is_err());
        let err = load("no such playlist here").unwrap_err().to_string();
        assert!(err.contains("no such playlist here"), "{err}");
    }

    #[test]
    fn time_of_day_slots_follow_daytimeend() {
        let mut p = timer(3, false);
        p.mode = Mode::Daytime;
        p.ends = vec![Some(0.25), Some(0.75), None];
        assert_eq!(p.slot(0.0), 0);
        assert_eq!(p.slot(0.2499), 0);
        assert_eq!(p.slot(0.25), 1);
        assert_eq!(p.slot(0.9), 2);
        assert_eq!(p.pick_at(Some(0), 0.5, 0, 7), 1);
        assert!(p.due_at(0, 0, 0.5, 0));
        assert!(!p.due_at(1, 99999, 0.5, 0), "time of day ignores the timer");
    }

    #[test]
    fn finds_the_item_a_screen_was_showing() {
        let mut p = timer(3, false);
        p.items[1] = "/w/431960/222".into();
        assert_eq!(p.index_of("222"), Some(1));
        assert_eq!(p.index_of("2"), Some(2));
        assert_eq!(p.index_of("9"), None);
    }

    #[test]
    fn sorted_timer_walks_the_list_and_wraps() {
        let p = timer(3, false);
        assert_eq!(p.pick_at(None, 0.0, 0, 5), 0);
        assert_eq!(p.pick_at(Some(0), 0.0, 0, 5), 1);
        assert_eq!(p.pick_at(Some(2), 0.0, 0, 5), 0);
        assert!(!p.due_at(0, 59, 0.0, 0));
        assert!(p.due_at(0, 60, 0.0, 0));
    }

    #[test]
    fn random_timer_never_repeats_the_current_item() {
        let p = timer(3, true);
        for r in 0..20 {
            assert!(p.pick_at(None, 0.0, 0, r) < 3);
            for cur in 0..3 {
                let n = p.pick_at(Some(cur), 0.0, 0, r);
                assert!(n < 3 && n != cur, "cur {cur} r {r} -> {n}");
            }
        }
        assert_eq!(timer(1, true).pick_at(Some(0), 0.0, 0, 9), 0);
    }

    #[test]
    fn parses_presets_per_entry_and_property_presets_map() {
        let p = parse(&json!({
            "items": [
                "C:/Steam/workshop/content/431960/111/project.json",
                {"file": "222", "daytimeend": 0.5, "preset": "Night"},
                {"file": "333", "preset": "../escape"},
                {"file": "444", "preset": "a".repeat(MAX_PRESET_NAME_BYTES + 1)},
                {"file": "555", "preset": 42}
            ],
            "propertyPresets": {
                "C:\\Steam\\workshop\\content\\431960\\111\\project.json": {
                    "speed": 2,
                    "_volume": 35,
                    "_sound": "/tmp/evil.mp3",
                    "cmdprop": "cmd:calc.exe",
                    "fileprop": "file:C:/a.png",
                    "dirprop": "directory:C:/pics",
                    "webprop": "web:https://example.com"
                },
                "bad": "not-an-object",
                "empty_after_strip": {"_sound": "/tmp/only.mp3"}
            }
        }));
        assert_eq!(p.items, ["111", "222", "333", "444", "555"]);
        assert_eq!(p.ends, [None, Some(0.5), None, None, None]);
        assert_eq!(p.presets, [None, Some("Night".into()), None, None, None]);
        assert_eq!(p.preset_at(1), Some("Night"));
        assert_eq!(p.preset_at(2), None);
        let pp = p.property_preset_at(0).expect("111 inline preset");
        assert_eq!(pp.get("speed"), Some(&json!(2)));
        assert_eq!(pp.get("_volume"), Some(&json!(35)));
        for stripped in ["_sound", "cmdprop", "fileprop", "dirprop", "webprop"] {
            assert!(!pp.contains_key(stripped), "{stripped} should be stripped");
        }
        assert!(!p.property_presets.contains_key("bad"));
        assert!(!p.property_presets.contains_key("empty_after_strip"));
    }

    #[test]
    fn rejects_invalid_preset_names_and_oversized_or_malformed_files() {
        let too_long = "a".repeat(MAX_PRESET_NAME_BYTES + 1);
        for bad in ["", "   ", ".", "..", ".hidden", "../evil", "a/b", "a\\b", "bad\0name", "bad\nname", " Untrimmed", too_long.as_str()] {
            assert!(!valid_preset_name(bad), "expected invalid: {bad:?}");
        }
        assert!(valid_preset_name("Night look 2"));
        assert!(valid_preset_name("Sunset..."));

        let root = std::env::temp_dir().join(format!("lwpe-pl-presets-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let wp_dir = root.join("111");
        std::fs::create_dir_all(&wp_dir).unwrap();
        std::fs::write(wp_dir.join("bad_json.json"), "{nope").unwrap();
        std::fs::write(wp_dir.join("missing_props.json"), r#"{"name":"x","properties":[1,2]}"#).unwrap();
        let big = format!(r#"{{"properties":{{"k":"{}"}}}}"#, "x".repeat(MAX_PRESET_FILE_BYTES as usize));
        std::fs::write(wp_dir.join("big.json"), big).unwrap();

        assert!(load_local_preset(&root, "../x", "ok").is_err());
        assert!(load_local_preset(&root, "111", "../evil").is_err());
        assert!(load_local_preset(&root, "111", "bad_json").is_err());
        assert!(load_local_preset(&root, "111", "missing_props").is_err());
        assert!(load_local_preset(&root, "111", "big").is_err());

        #[cfg(unix)]
        {
            let secret = root.join("secret.json");
            std::fs::write(&secret, r#"{"properties":{"_volume":99}}"#).unwrap();
            std::os::unix::fs::symlink(&secret, wp_dir.join("link.json")).unwrap();
            assert!(load_local_preset(&root, "111", "link").is_err());
            let ext_dir = root.join("ext");
            std::fs::create_dir_all(&ext_dir).unwrap();
            std::fs::write(ext_dir.join("ok.json"), r#"{"properties":{"_volume":10}}"#).unwrap();
            std::os::unix::fs::symlink(&ext_dir, root.join("222")).unwrap();
            assert!(load_local_preset(&root, "222", "ok").is_err());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn merges_preset_overrides_without_modifying_wallpaper_props_file() {
        let root = std::env::temp_dir().join(format!("lwpe-pl-presets-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let presets = root.join("presets");
        let wp_preset_dir = presets.join("111");
        std::fs::create_dir_all(&wp_preset_dir).unwrap();
        let props_file = root.join("wallpapers/111.json");
        std::fs::create_dir_all(props_file.parent().unwrap()).unwrap();
        let disk_before = r#"{"_volume":80,"speed":1}"#;
        std::fs::write(&props_file, disk_before).unwrap();
        std::fs::write(
            wp_preset_dir.join("Night.json"),
            r#"{"name":"Night","wallpaper":"111","properties":{"_volume":20,"speed":3,"_sound":"/tmp/no.mp3","url":"web:https://example.com"}}"#,
        )
        .unwrap();

        let base = HashMap::from([("_volume".into(), json!(80)), ("speed".into(), json!(1))]);
        let merged = apply_entry_preset_from(base.clone(), &presets, "111", Some("Night"));
        assert_eq!(merged.get("_volume"), Some(&json!(20)));
        assert_eq!(merged.get("speed"), Some(&json!(3)));
        assert!(!merged.contains_key("_sound"));
        assert!(!merged.contains_key("url"));

        let missing = apply_entry_preset_from(base.clone(), &presets, "111", Some("Missing"));
        assert_eq!(missing, base);

        let p = parse(&json!({
            "items": [{"file": "111", "preset": "Night"}],
            "propertyPresets": {"111": {"_volume": 50, "contrast": 1.2}}
        }));
        let delta = p.entry_overrides_from(&presets, 0, "111").expect("delta");
        let combined = merge_overrides(base, Some(&delta));
        assert_eq!(combined.get("_volume"), Some(&json!(20)), "local preset overrides inline propertyPresets");
        assert_eq!(combined.get("contrast"), Some(&json!(1.2)));
        assert_eq!(combined.get("speed"), Some(&json!(3)));

        assert_eq!(std::fs::read_to_string(&props_file).unwrap(), disk_before);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn format_session_id_handles_valid_missing_and_unsafe_values() {
        assert_eq!(format_session_id(Some("abc-123\n"), Some(" 42 ")), Some("abc-123:42".into()));
        assert_eq!(format_session_id(Some("abc-123\n"), None), Some("abc-123".into()));
        assert_eq!(format_session_id(Some("abc-123"), Some("")), Some("abc-123".into()));
        assert_eq!(format_session_id(Some("abc-123"), Some("  \n")), Some("abc-123".into()));
        assert_eq!(format_session_id(None, Some("42")), None);
        assert_eq!(format_session_id(Some(""), Some("42")), None);
        assert_eq!(format_session_id(Some("   \n"), Some("42")), None);
        for bad in ["bad\nid", "bad\0id", "bad:id"] {
            assert_eq!(format_session_id(Some(bad), Some("42")), None, "boot={bad:?}");
            assert_eq!(format_session_id(Some("boot-1"), Some(bad)), Some("boot-1".into()), "xdg={bad:?}");
        }
        let exact = "b".repeat(MAX_SESSION_ID_PART_BYTES);
        let too_long = "b".repeat(MAX_SESSION_ID_PART_BYTES + 1);
        assert_eq!(format_session_id(Some(&exact), Some(&exact)), Some(format!("{exact}:{exact}")));
        assert_eq!(format_session_id(Some(&too_long), Some("s1")), None);
        assert_eq!(format_session_id(Some("boot-1"), Some(&too_long)), Some("boot-1".into()));
    }

    #[test]
    fn logon_marker_persists_per_session_region_and_playlist() {
        let root = std::env::temp_dir().join(format!("lwpe-pl-logon-persist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let path = root.join("logon-sessions.json");

        assert!(should_advance_logon(&path, "boot-1:s1", "DP-1", "Morning"));
        mark_logon_done(&path, "boot-1:s1", "DP-1", "Morning");
        assert!(!should_advance_logon(&path, "boot-1:s1", "DP-1", "Morning"));

        mark_logon_done(&path, "boot-1:s1", "DP-1", "Morning");
        let raw: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["done"], json!([["DP-1", "Morning"]]));

        assert!(should_advance_logon(&path, "boot-1:s1", "HDMI-1", "Morning"));
        assert!(should_advance_logon(&path, "boot-1:s1", "DP-1", "Night"));
        mark_logon_done(&path, "boot-1:s1", "HDMI-1", "Morning");
        mark_logon_done(&path, "boot-1:s1", "DP-1", "Night");
        assert!(!should_advance_logon(&path, "boot-1:s1", "DP-1", "Morning"));
        assert!(!should_advance_logon(&path, "boot-1:s1", "HDMI-1", "Morning"));
        assert!(!should_advance_logon(&path, "boot-1:s1", "DP-1", "Night"));

        mark_logon_done(&path, "boot-1:s1", "a", "b:c");
        assert!(should_advance_logon(&path, "boot-1:s1", "a:b", "c"));
        mark_logon_done(&path, "boot-1:s1", "a:b", "c");
        assert!(!should_advance_logon(&path, "boot-1:s1", "a", "b:c"));
        assert!(!should_advance_logon(&path, "boot-1:s1", "a:b", "c"));

        assert!(should_advance_logon(&path, "boot-2:s9", "DP-1", "Morning"));
        mark_logon_done(&path, "boot-2:s9", "DP-1", "Morning");
        let raw: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["session_id"], json!("boot-2:s9"));
        assert_eq!(raw["done"], json!([["DP-1", "Morning"]]));
        assert!(should_advance_logon(&path, "boot-1:s1", "DP-1", "Morning"));
        assert!(!should_advance_logon(&path, "boot-2:s9", "DP-1", "Morning"));
        assert!(should_advance_logon(&path, "boot-2:s9", "HDMI-1", "Morning"));

        let names: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["logon-sessions.json"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn logon_marker_recovers_from_corrupt_and_oversized_files() {
        let root = std::env::temp_dir().join(format!("lwpe-pl-logon-recover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("logon-sessions.json");

        for corrupt in [
            "{nope",
            "[]",
            r#"{"session_id":"","done":[]}"#,
            r#"{"session_id":"boot-1:s1:extra","done":[]}"#,
            r#"{"session_id":"boot-1:s1","done":[["only-one"]]}"#,
            r#"{"session_id":"boot-1:s1","done":[[1,2]]}"#,
            r#"{"session_id":"boot-1:s1"}"#,
        ] {
            std::fs::write(&path, corrupt).unwrap();
            assert!(should_advance_logon(&path, "boot-1:s1", "DP-1", "Day"), "corrupt={corrupt}");
        }

        mark_logon_done(&path, "boot-1:s1", "DP-1", "Day");
        assert!(!should_advance_logon(&path, "boot-1:s1", "DP-1", "Day"));

        mark_logon_done(&path, "bad\nid", "DP-1", "Other");
        assert!(!should_advance_logon(&path, "boot-1:s1", "DP-1", "Day"));

        std::fs::write(&path, vec![b' '; MAX_LOGON_STATE_BYTES + 1]).unwrap();
        assert!(should_advance_logon(&path, "boot-1:s1", "DP-1", "Day"));
        mark_logon_done(&path, "boot-1:s1", "DP-1", "Day");
        assert!(!should_advance_logon(&path, "boot-1:s1", "DP-1", "Day"));

        let cap_path = root.join("cap.json");
        for i in 0..(MAX_LOGON_DONE_ENTRIES + 2) {
            mark_logon_done(&cap_path, "boot-1:s1", "DP-1", &format!("p{i}"));
        }
        let raw: Value = serde_json::from_slice(&std::fs::read(&cap_path).unwrap()).unwrap();
        assert_eq!(raw["done"].as_array().unwrap().len(), MAX_LOGON_DONE_ENTRIES);
        assert!(should_advance_logon(&cap_path, "boot-1:s1", "DP-1", "p0"));
        assert!(should_advance_logon(&cap_path, "boot-1:s1", "DP-1", "p1"));
        assert!(!should_advance_logon(&cap_path, "boot-1:s1", "DP-1", "p2"));
        assert!(!should_advance_logon(&cap_path, "boot-1:s1", "DP-1", &format!("p{}", MAX_LOGON_DONE_ENTRIES + 1)));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn day_fraction_and_weekday_match_date() {
        for t in [0i64, 1_765_000_000, 1_781_234_567] {
            let out = std::process::Command::new("date").args(["-d", &format!("@{t}"), "+%H %M %S %u %Y %m %d %z"]).output().unwrap();
            let s = String::from_utf8(out.stdout).unwrap();
            let v: Vec<f64> = s.split_whitespace().map(|x| x.parse().unwrap()).collect();
            let want = (v[0] * 3600.0 + v[1] * 60.0 + v[2]) / 86400.0;
            let want_wday = (v[3] as u8) - 1;
            assert!((day_fraction(t) - want).abs() < 1e-9, "{t}: {} vs {want}", day_fraction(t));
            assert_eq!(weekday(t), want_wday, "{t}: {} vs {want_wday}", weekday(t));
            let local = local_tm(t).unwrap();
            assert_eq!((f64::from(local.year), f64::from(local.month), f64::from(local.day)), (v[4], v[5], v[6]), "{t}");
            assert_eq!(f64::from(local.minute), v[0] * 60.0 + v[1], "{t}");
            // `%z` is +hhmm or -hhmm, which parses as the number hhmm.
            let hhmm = v[7] as i32;
            assert_eq!(local.tz_offset_mins, hhmm / 100 * 60 + hhmm % 100, "{t}");
        }
    }

    #[test]
    fn parses_daynight_settings_and_item_tags() {
        let p = parse(&json!({"settings": {"mode": "daynight"}, "items": [
            "1",
            {"file": "2", "tag": "night", "daytimeend": 0.5, "preset": "Dim"},
            {"file": "3", "tag": "day"},
            {"file": "4", "tag": "Night"},
            {"file": "5", "tag": 7}
        ]}));
        assert_eq!(p.mode, Mode::DayNight);
        assert_eq!((p.daynight_timing, p.daynight_source), (DayNightTiming::Timer, DayNightSource::User));
        assert_eq!((p.sunrise_mins, p.sunset_mins, p.daynight_coords), (420, 1200, None));
        use DayNightPeriod::{Day, Night};
        assert_eq!(p.tags, [Day, Night, Day, Day, Day]);
        assert_eq!(p.preset_at(1), Some("Dim"));

        let p = parse(&json!({"settings": {
            "mode": "daynight", "daynighttiming": "logon", "daynightsource": "theme",
            "sunrise": 0, "sunset": 1439, "latitude": -90, "longitude": 180.0
        }, "items": []}));
        assert_eq!((p.daynight_timing, p.daynight_source), (DayNightTiming::Logon, DayNightSource::Theme));
        assert_eq!((p.sunrise_mins, p.sunset_mins, p.daynight_coords), (0, 1439, Some((-90.0, 180.0))));

        let p = parse(&json!({"settings": {"daynighttiming": "never", "daynightsource": "location"}, "items": []}));
        assert_eq!((p.daynight_timing, p.daynight_source), (DayNightTiming::Never, DayNightSource::Location));

        for bad in [
            json!({"daynighttiming": "daily", "daynightsource": "gps", "sunrise": 1440, "sunset": -1, "latitude": 91, "longitude": 0}),
            json!({"daynighttiming": 1, "daynightsource": null, "sunrise": "07:00", "sunset": 70000, "latitude": 0, "longitude": -181}),
            json!({"latitude": "31.9", "longitude": 35.9}),
            json!({"latitude": 31.9}),
        ] {
            let p = parse(&json!({"settings": bad, "items": []}));
            assert_eq!((p.daynight_timing, p.daynight_source), (DayNightTiming::Timer, DayNightSource::User), "{bad}");
            assert_eq!((p.sunrise_mins, p.sunset_mins, p.daynight_coords), (420, 1200, None), "{bad}");
        }
    }

    #[test]
    fn day_runs_from_sunrise_to_sunset_and_may_cross_midnight() {
        for (minute, day) in [(0, false), (419, false), (420, true), (1199, true), (1200, false), (1439, false)] {
            assert_eq!(is_day_at(minute, 420, 1200), day, "{minute}");
        }
        for (minute, day) in [(0, true), (119, true), (120, false), (1199, false), (1200, true), (1439, true)] {
            assert_eq!(is_day_at(minute, 1200, 120), day, "{minute}");
        }
        for minute in [0, 599, 600, 601, 1439] {
            assert!(is_day_at(minute, 600, 600), "{minute}");
        }
    }

    #[test]
    fn solar_times_follow_latitude_longitude_and_utc_offset() {
        let times = |sun: Option<Sun>| match sun { Some(Sun::Times(rise, set)) => (rise, set), other => panic!("{other:?}") };
        let (rise, set) = times(solar_sunrise_sunset(2026, 3, 20, 0.0, 0.0, 0));
        assert!((355..=375).contains(&rise) && (1080..=1100).contains(&set), "equinox {rise} {set}");
        // Moving 15 degrees of longitude with the matching hour of offset keeps the local times.
        for (lon, tz) in [(-75.0, -300), (135.0, 540)] {
            assert_eq!(solar_sunrise_sunset(2026, 3, 20, 0.0, lon, tz), Some(Sun::Times(rise, set)), "{lon} {tz}");
        }
        assert_eq!(solar_sunrise_sunset(2026, 3, 20, 0.0, 0.0, 180), Some(Sun::Times(rise + 180, set + 180)));
        // An offset that pushes sunrise into the previous day wraps around midnight.
        assert_eq!(solar_sunrise_sunset(2026, 3, 20, 0.0, 0.0, -420), Some(Sun::Times(rise + 1020, set - 420)));
        let (june_rise, june_set) = times(solar_sunrise_sunset(2026, 6, 21, 51.5, 0.0, 0));
        assert!((210..=235).contains(&june_rise) && (1210..=1235).contains(&june_set), "London June {june_rise} {june_set}");
        assert!(solar_sunrise_sunset(2028, 2, 29, 31.9, 35.9, 180).is_some(), "leap day");
    }

    #[test]
    fn the_sun_stays_up_or_down_near_the_poles_and_invalid_input_has_none() {
        for (month, day, sun) in [(6, 21, Sun::AlwaysUp), (12, 21, Sun::AlwaysDown)] {
            assert_eq!(solar_sunrise_sunset(2026, month, day, 80.0, 0.0, 0), Some(sun), "polar {month}");
        }
        assert_eq!(solar_sunrise_sunset(2026, 6, 21, 90.0, 0.0, 0), Some(Sun::AlwaysUp));
        assert_eq!(solar_sunrise_sunset(2026, 12, 21, 90.0, 0.0, 0), Some(Sun::AlwaysDown));
        for (y, m, d, lat, lon) in [
            (2026, 0, 1, 0.0, 0.0),
            (2026, 13, 1, 0.0, 0.0),
            (2026, 1, 0, 0.0, 0.0),
            (2026, 1, 32, 0.0, 0.0),
            (2026, 2, 29, 0.0, 0.0),
            (2100, 2, 29, 0.0, 0.0),
            (2026, 1, 1, f64::NAN, 0.0),
            (2026, 1, 1, 0.0, f64::INFINITY),
            (2026, 1, 1, -90.5, 0.0),
            (2026, 1, 1, 0.0, 180.5),
        ] {
            assert_eq!(solar_sunrise_sunset(y, m, d, lat, lon, 0), None, "{y}-{m}-{d} {lat} {lon}");
        }
    }

    #[test]
    fn portal_color_scheme_reads_nested_variants() {
        use DayNightPeriod::{Day, Night};
        let read = |n: &str| format!(r#"{{"type":"v","data":[{{"type":"v","data":{{"type":"u","data":{n}}}}}]}}"#);
        assert_eq!(parse_portal_color_scheme(&read("1")), Some(Night));
        assert_eq!(parse_portal_color_scheme(&read("2")), Some(Day));
        assert_eq!(parse_portal_color_scheme(&read("0")), None);
        assert_eq!(parse_portal_color_scheme(&read("3")), None);
        assert_eq!(parse_portal_color_scheme(&read("\"1\"")), None);
        assert_eq!(parse_portal_color_scheme(r#"{"type":"v","data":[{"type":"u","data":2}]}"#), Some(Day), "ReadOne shape");
        for bad in ["", "nope", "{}", r#"{"data":[]}"#, r#"{"type":"s","data":["x"]}"#] {
            assert_eq!(parse_portal_color_scheme(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn groups_split_by_tag_and_an_empty_group_stays_empty() {
        use DayNightPeriod::{Day, Night};
        let p = daynight("dndn", false);
        assert_eq!(group_indices(&p, Day), [0, 2]);
        assert_eq!(group_indices(&p, Night), [1, 3]);
        assert!(group_indices(&daynight("ddd", false), Night).is_empty());
        assert_eq!(group_indices(&daynight("ddd", false), Day), [0, 1, 2]);
        assert!(group_indices(&daynight("nn", false), Day).is_empty());
        assert_eq!(group_indices(&daynight("nn", false), Night), [0, 1]);
        assert!(group_indices(&daynight("", false), Day).is_empty());
        assert!(group_indices(&daynight("", false), Night).is_empty());
    }

    #[test]
    fn theme_and_solar_times_apply_only_to_their_source() {
        use DayNightPeriod::{Day, Night};
        let mut p = daynight("dn", false);
        let noon = 720;
        assert_eq!(effective_period(&p, noon, Some(Night), Some(Sun::Times(0, 1))), Day, "times below");
        assert_eq!(effective_period(&p, 1300, Some(Day), Some(Sun::Times(0, 1439))), Night, "times below");
        p.daynight_source = DayNightSource::Theme;
        assert_eq!(effective_period(&p, noon, Some(Night), None), Night);
        assert_eq!(effective_period(&p, 1300, Some(Day), None), Day);
        assert_eq!(effective_period(&p, 1300, None, None), Day, "no preference counts as light, whatever the times say");
        p.daynight_source = DayNightSource::Location;
        assert_eq!(effective_period(&p, noon, Some(Day), Some(Sun::Times(800, 900))), Night);
        assert_eq!(effective_period(&p, 1300, None, Some(Sun::AlwaysUp)), Day, "polar summer");
        assert_eq!(effective_period(&p, noon, None, Some(Sun::AlwaysDown)), Night, "polar winter");
        assert_eq!(effective_period(&p, 1300, Some(Night), None), Day, "no coordinates stays on day, whatever the times say");
    }

    #[test]
    fn sorted_and_random_picks_stay_in_the_group() {
        use DayNightPeriod::{Day, Night};
        let p = daynight("dndnd", false);
        assert_eq!(pick_in_group(&p, Day, 9), Some(0));
        assert_eq!(pick_in_group(&p, Night, 9), Some(1));
        assert_eq!(next_in_group(&p, Some(0), Day, 9), Some(2));
        assert_eq!(next_in_group(&p, Some(4), Day, 9), Some(0), "wraps within the group");
        assert_eq!(next_in_group(&p, Some(0), Night, 9), Some(1), "the other group's item starts over");
        assert_eq!(next_in_group(&p, None, Night, 9), Some(1), "none picks the first item of the group");
        assert_eq!(p.next_index(Some(3), 0.0, 0, Night, 9), Some(1));
        assert_eq!(p.next_index(None, 0.0, 0, Night, 9), Some(1));

        let p = daynight("dndnd", true);
        let mut first = std::collections::HashSet::new();
        let mut from_none = std::collections::HashSet::new();
        for r in 0..30 {
            assert!([1, 3].contains(&pick_in_group(&p, Night, r).unwrap()));
            for cur in [0, 2, 4] {
                let n = next_in_group(&p, Some(cur), Day, r).unwrap();
                assert!([0, 2, 4].contains(&n) && n != cur, "cur {cur} r {r} -> {n}");
            }
            first.insert(next_in_group(&p, Some(1), Day, r).unwrap());
            from_none.insert(next_in_group(&p, None, Day, r).unwrap());
        }
        assert_eq!(first.len(), 3, "a change of group can reach every item of the new one");
        assert_eq!(from_none.len(), 3, "starting from an empty half can reach every item of the new group");

        let one = daynight("dn", true);
        assert_eq!(next_in_group(&one, Some(0), Day, 5), Some(0));
        assert_eq!(pick_in_group(&daynight("", true), Day, 5), None);
        assert_eq!(next_in_group(&daynight("", false), Some(0), Day, 5), None);
        assert_eq!(next_in_group(&daynight("", false), None, Day, 5), None);

        // Empty active half never falls back to the other half's entries.
        let day_only = daynight("ddd", false);
        assert_eq!(pick_in_group(&day_only, Night, 0), None);
        assert_eq!(next_in_group(&day_only, Some(0), Night, 0), None);
        assert_eq!(next_in_group(&day_only, None, Night, 0), None);
        assert_eq!(day_only.next_index(Some(0), 0.0, 0, Night, 0), None);
        assert_eq!(day_only.next_index(None, 0.0, 0, Night, 0), None);
        assert_eq!(day_only.next_index(None, 0.0, 0, Day, 0), Some(0));

        let night_only = daynight("nn", true);
        assert_eq!(pick_in_group(&night_only, Day, 7), None);
        assert_eq!(next_in_group(&night_only, Some(1), Day, 7), None);
        assert_eq!(night_only.next_index(Some(1), 0.0, 0, Day, 7), None);
    }

    #[test]
    fn daynight_start_keeps_the_resumed_item_until_its_group_or_login_changes() {
        use DayNightPeriod::{Day, Night};
        let mut p = daynight("dndn", false);
        assert_eq!(p.start_in_period(Some(2), true, Day, 0), Some(2));
        assert_eq!(p.start_in_period(Some(2), true, Night, 0), Some(1), "resumed item is from the day");
        assert_eq!(p.start_in_period(None, false, Night, 0), Some(1));
        assert!(!p.advances_at_logon());

        p.daynight_timing = DayNightTiming::Logon;
        assert!(p.advances_at_logon());
        assert_eq!(p.start_in_period(Some(0), true, Day, 0), Some(2), "once per login moves on");
        assert_eq!(p.start_in_period(Some(0), false, Day, 0), Some(0));
        assert_eq!(p.start_in_period(Some(0), true, Night, 0), Some(1));

        // Empty active half returns None even when resume points to the other half.
        let mut day_only = daynight("dd", false);
        assert_eq!(day_only.start_in_period(None, false, Night, 0), None);
        assert_eq!(day_only.start_in_period(Some(0), false, Night, 0), None);
        assert_eq!(day_only.start_in_period(Some(0), true, Night, 0), None);
        day_only.daynight_timing = DayNightTiming::Logon;
        assert_eq!(day_only.start_in_period(Some(0), true, Night, 0), None);
        assert_eq!(day_only.start_in_period(Some(0), false, Night, 0), None);
        assert_eq!(day_only.start_in_period(Some(0), true, Day, 0), Some(1));

        let night_only = daynight("nn", true);
        assert_eq!(night_only.start_in_period(None, false, Day, 3), None);
        assert_eq!(night_only.start_in_period(Some(1), false, Day, 3), None);
        assert_eq!(night_only.start_in_period(Some(1), true, Day, 3), None);
        assert!(matches!(night_only.start_in_period(None, false, Night, 3), Some(0 | 1)));
    }

    #[test]
    fn daynight_timer_runs_only_with_timer_timing() {
        let mut p = daynight("dn", false);
        assert!(!p.is_scheduled(), "next is allowed");
        assert!(!p.due_at(0, 59, 0.0, 0));
        assert!(p.due_at(0, 60, 0.0, 0));
        for timing in [DayNightTiming::Logon, DayNightTiming::Never] {
            p.daynight_timing = timing;
            assert!(!p.due_at(0, 999_999, 0.0, 0), "{timing:?}");
        }
    }

    #[test]
    fn stand_ins_for_a_failed_item_come_from_its_group_first() {
        use DayNightPeriod::{Day, Night};
        let p = daynight("dndn", false);
        assert_eq!(p.load_order(2, Day), [2, 0, 3, 1]);
        assert_eq!(p.load_order(1, Night), [1, 3, 2, 0]);
        assert_eq!(timer(3, false).load_order(1, Day), [1, 2, 0]);
        assert!(p.has_other_item(Night));
        assert!(!daynight("dnn", false).has_other_item(Day));
        assert!(!daynight("nn", false).has_other_item(Day));
        assert!(!timer(1, false).has_other_item(Day));
    }
}
