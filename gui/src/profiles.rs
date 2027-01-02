//! Saved display and wallpaper profiles under `~/.config/rust-lwpe/profiles/<name>.json`.
//!
//! Each profile captures the `displays` layout (`own` / `duplicate` / `extend`),
//! per-screen wallpaper ids (`screens`), optional per-screen playlists (`playlists`),
//! and snapshotted per-wallpaper options (`options`).

use crate::model;
use crate::split::Split;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Maximum UTF-8 byte length of a profile name used as a file stem.
pub const MAX_NAME_BYTES: usize = 200;

/// Maximum UTF-8 byte length of profile JSON payloads (read or written).
pub const MAX_PROFILE_BYTES: usize = 256 * 1024;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq)]
pub struct LocalProfile {
    pub name: String,
    pub displays: Map<String, Value>,
    pub screens: BTreeMap<String, String>,
    pub playlists: BTreeMap<String, String>,
    pub options: BTreeMap<String, Value>,
}

pub fn profiles_dir() -> PathBuf {
    model::config_dir().join("profiles")
}

pub fn wallpapers_dir() -> PathBuf {
    model::config_dir().join("wallpapers")
}

/// Validates a plain profile name used as a single path component.
pub fn valid_profile_name(name: &str) -> bool {
    !name.is_empty() && name == name.trim() && name.len() <= MAX_NAME_BYTES && model::valid_name(name)
}

/// Validates a wallpaper ID used as a single file stem under `wallpapers/`.
pub fn valid_wallpaper_id(id: &str) -> bool {
    valid_profile_name(id) && !id.contains("..")
}

fn valid_text(s: &str) -> bool {
    !s.is_empty() && !s.chars().any(char::is_control)
}

fn profile_path(dir: &Path, name: &str) -> Result<PathBuf, String> {
    if !valid_profile_name(name) {
        return Err(format!("{name:?} cannot be a profile name."));
    }
    Ok(dir.join(format!("{name}.json")))
}

fn options_path(wallpapers_dir: &Path, id: &str) -> Result<PathBuf, String> {
    if !valid_wallpaper_id(id) {
        return Err(format!("Invalid wallpaper id {id:?}."));
    }
    Ok(wallpapers_dir.join(format!("{id}.json")))
}

fn write_bytes_atomic(path: &Path, bytes: &[u8], prefix: &str) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let pid = std::process::id();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{prefix}-{pid}-{seq}.tmp"));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let res = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

pub fn read_json_bounded(path: &Path) -> Result<Value, String> {
    if !path.exists() {
        return Ok(Value::Null);
    }
    let bytes = read_bounded(path, MAX_PROFILE_BYTES)?;
    let stripped = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    Ok(serde_json::from_slice(stripped).unwrap_or(Value::Null))
}

fn read_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if let Ok(meta) = file.metadata()
        && meta.len() > max_bytes as u64
    {
        return Err(format!("Profile file is too large (max {} KB).", max_bytes / 1024));
    }
    let mut buf = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!("Profile file is too large (max {} KB).", max_bytes / 1024));
    }
    Ok(buf)
}

fn read_bounded_opt(path: &Path, max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!("Refusing to read symlink {}.", path.display()));
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(format!("{} is not a regular file.", path.display()));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        Ok(_) => {}
    }
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    if let Ok(meta) = file.metadata()
        && meta.len() > max_bytes as u64
    {
        return Err(format!("{} is too large (max {} KB).", path.display(), max_bytes / 1024));
    }
    let mut buf = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!("{} is too large (max {} KB).", path.display(), max_bytes / 1024));
    }
    Ok(Some(buf))
}

fn validate_options(v: Option<&Value>, screens: &BTreeMap<String, String>) -> Result<BTreeMap<String, Value>, String> {
    match v {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(obj)) => {
            let mut out = BTreeMap::new();
            for (id, val) in obj {
                if !valid_wallpaper_id(id) {
                    return Err(format!("Invalid profile file: bad wallpaper options id {id:?}."));
                }
                if !screens.values().any(|s| s == id) {
                    return Err(format!("Invalid profile file: options for {id:?} do not match any screen."));
                }
                if !val.is_object() {
                    return Err(format!("Invalid profile file: options for {id:?} must be a JSON object."));
                }
                out.insert(id.clone(), val.clone());
            }
            Ok(out)
        }
        Some(_) => Err("Invalid profile file: options must be an object.".into()),
    }
}

/// Reads saved `wallpapers/<id>.json` options for each distinct wallpaper ID in `screens`.
/// Missing files are skipped; invalid IDs, oversized files, invalid JSON, and non-objects fail.
pub fn snapshot_options(
    wallpapers_dir: &Path,
    screens: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, Value>, String> {
    let ids: BTreeSet<&str> = screens.values().map(String::as_str).collect();
    let mut out = BTreeMap::new();
    for id in ids {
        let path = options_path(wallpapers_dir, id)?;
        let Some(bytes) = read_bounded_opt(&path, MAX_PROFILE_BYTES)? else {
            continue;
        };
        let body = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        let val: Value = serde_json::from_slice(body)
            .map_err(|e| format!("Invalid wallpaper options for {id:?}: {e}"))?;
        if !val.is_object() {
            return Err(format!("Invalid wallpaper options for {id:?}: must be a JSON object."));
        }
        out.insert(id.to_string(), val);
    }
    Ok(out)
}

/// Atomically writes each snapshotted wallpaper options object to `wallpapers_dir/<id>.json`.
/// Validates every entry before writing any file and leaves unrelated files untouched.
pub fn restore_options(wallpapers_dir: &Path, options: &BTreeMap<String, Value>) -> Result<(), String> {
    if options.is_empty() {
        return Ok(());
    }
    let mut staged = Vec::with_capacity(options.len());
    for (id, val) in options {
        let dest = options_path(wallpapers_dir, id)?;
        if !val.is_object() {
            return Err(format!("Invalid wallpaper options for {id:?}: must be a JSON object."));
        }
        let encoded = serde_json::to_vec_pretty(val)
            .map_err(|e| format!("cannot encode options for {id:?}: {e}"))?;
        if encoded.len() > MAX_PROFILE_BYTES {
            return Err(format!("Wallpaper options for {id:?} are too large (max {} KB).", MAX_PROFILE_BYTES / 1024));
        }
        staged.push((dest, encoded));
    }
    for (dest, encoded) in staged {
        write_bytes_atomic(&dest, &encoded, "wallpaper-opt")
            .map_err(|e| format!("cannot save {}: {e}", dest.display()))?;
    }
    Ok(())
}

fn validate_displays(v: &Value) -> Result<Map<String, Value>, String> {
    if v.is_null() {
        return Ok(Map::new());
    }
    let Some(obj) = v.as_object() else {
        return Err("Invalid profile file: displays must be an object.".into());
    };
    let mut out = Map::new();
    for (key, entry) in obj {
        if !valid_text(key) {
            return Err(format!("Invalid profile file: bad display key {key:?}."));
        }
        let Some(entry_obj) = entry.as_object() else {
            return Err(format!("Invalid profile file: display {key:?} must be an object."));
        };
        let mut norm = match entry_obj.get("mode").and_then(Value::as_str) {
            Some("own") => json!({"mode": "own"}),
            Some("duplicate") => {
                let Some(of) = entry_obj.get("of").and_then(Value::as_str).filter(|s| valid_text(s)) else {
                    return Err(format!("Invalid profile file: display {key:?} missing duplicate target."));
                };
                json!({"mode": "duplicate", "of": of})
            }
            Some("extend") => {
                let Some(of) = entry_obj.get("of").and_then(Value::as_str).filter(|s| valid_text(s)) else {
                    return Err(format!("Invalid profile file: display {key:?} missing extend target."));
                };
                json!({"mode": "extend", "of": of})
            }
            _ => return Err(format!("Invalid profile file: display {key:?} has unknown mode.")),
        };
        if let Some(split_val) = entry_obj.get("split") {
            let Some(split) = Split::from_json(split_val) else {
                return Err(format!("Invalid profile file: display {key:?} has invalid split."));
            };
            norm["split"] = split.to_json();
        }
        out.insert(key.clone(), norm);
    }
    Ok(out)
}

/// Captures display layout, anchor wallpapers, and anchor playlists from live daemon screen status.
pub fn capture_from_status(
    screens: &[model::ScreenStatus],
) -> (Map<String, Value>, BTreeMap<String, String>, BTreeMap<String, String>) {
    let mut displays = Map::new();
    let mut wallpapers = BTreeMap::new();
    let mut playlists = BTreeMap::new();
    for s in screens {
        if !valid_text(&s.key) {
            continue;
        }
        let entry = match s.mode.as_str() {
            "duplicate" if valid_text(&s.of) => json!({"mode": "duplicate", "of": s.of}),
            "extend" if valid_text(&s.of) => json!({"mode": "extend", "of": s.of}),
            _ => json!({"mode": "own"}),
        };
        displays.insert(s.key.clone(), entry);
        if let Some(split) = &s.split {
            let phys_key = model::physical_key(s);
            if valid_text(phys_key) {
                let phys_entry = displays.entry(phys_key).or_insert_with(|| json!({"mode": "own"}));
                phys_entry["split"] = split.to_json();
            }
        }
        if s.anchor == s.name {
            if let Some(id) = s.playing.as_deref().filter(|id| valid_wallpaper_id(id)) {
                wallpapers.insert(s.key.clone(), id.to_string());
            }
            if let Some(pl) = s.playlist.as_deref().filter(|pl| valid_profile_name(pl)) {
                playlists.insert(s.key.clone(), pl.to_string());
            }
        }
    }
    (displays, wallpapers, playlists)
}

/// Captures display layout, wallpapers, and playlists from persisted `settings.json` and state files
/// when the daemon is not running.
pub fn capture_from_saved(
    settings_displays: &Value,
    screens_json: &Value,
    playlists_json: &Value,
) -> (Map<String, Value>, BTreeMap<String, String>, BTreeMap<String, String>) {
    let mut displays = Map::new();
    if let Some(obj) = settings_displays.as_object() {
        for (key, entry) in obj {
            if !valid_text(key) {
                continue;
            }
            let mut norm = match (entry.get("mode").and_then(Value::as_str), entry.get("of").and_then(Value::as_str)) {
                (Some("own"), _) => json!({"mode": "own"}),
                (Some("duplicate"), Some(of)) if valid_text(of) => json!({"mode": "duplicate", "of": of}),
                (Some("extend"), Some(of)) if valid_text(of) => json!({"mode": "extend", "of": of}),
                _ => continue,
            };
            if let Some(split) = entry.get("split").and_then(Split::from_json) {
                norm["split"] = split.to_json();
            }
            displays.insert(key.clone(), norm);
        }
    }
    let wallpapers = screens_json
        .as_object()
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .filter(|(k, v)| valid_text(k) && valid_wallpaper_id(v))
                .collect()
        })
        .unwrap_or_default();
    let playlists = playlists_json
        .as_object()
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .filter(|(k, v)| valid_text(k) && valid_profile_name(v))
                .collect()
        })
        .unwrap_or_default();
    (displays, wallpapers, playlists)
}

/// Short human-readable summary shown beside a profile name in the GUI list.
pub fn summary(p: &LocalProfile) -> String {
    let d = p.displays.len();
    let s = p.screens.len();
    let d_word = if d == 1 { "screen" } else { "screens" };
    let s_word = if s == 1 { "wallpaper" } else { "wallpapers" };
    let mut out = format!("{d} {d_word}, {s} {s_word}");
    if !p.playlists.is_empty() {
        let pl = p.playlists.len();
        let pl_word = if pl == 1 { "playlist" } else { "playlists" };
        out.push_str(&format!(", {pl} {pl_word}"));
    }
    if !p.options.is_empty() {
        let o = p.options.len();
        let o_word = if o == 1 { "option set" } else { "option sets" };
        out.push_str(&format!(", {o} {o_word}"));
    }
    out
}

/// Saves (or overwrites) a named profile under `dir`, snapshotting `wallpapers_dir/<id>.json`
/// for each distinct wallpaper ID referenced in `screens`.
pub fn save_profile(
    dir: &Path,
    wallpapers_dir: &Path,
    name: &str,
    displays: &Map<String, Value>,
    screens: &BTreeMap<String, String>,
    playlists: &BTreeMap<String, String>,
) -> Result<LocalProfile, String> {
    let name = name.trim();
    let path = profile_path(dir, name)?;
    let clean_displays = validate_displays(&Value::Object(displays.clone()))?;
    for (key, id) in screens {
        if !valid_text(key) || !valid_wallpaper_id(id) {
            return Err(format!("Invalid screen entry {key:?}."));
        }
    }
    for (key, pl) in playlists {
        if !valid_text(key) || !valid_profile_name(pl) {
            return Err(format!("Invalid playlist entry {key:?}."));
        }
    }
    let options = snapshot_options(wallpapers_dir, screens)?;
    let doc = json!({
        "name": name,
        "displays": Value::Object(clean_displays.clone()),
        "screens": screens,
        "playlists": playlists,
        "options": options,
    });
    let encoded = serde_json::to_string_pretty(&doc).map_err(|e| format!("cannot encode profile: {e}"))?;
    if encoded.len() > MAX_PROFILE_BYTES {
        return Err(format!("Profile data is too large (max {} KB).", MAX_PROFILE_BYTES / 1024));
    }
    write_bytes_atomic(&path, encoded.as_bytes(), "profile").map_err(|e| format!("cannot save {}: {e}", path.display()))?;
    Ok(LocalProfile {
        name: name.to_string(),
        displays: clean_displays,
        screens: screens.clone(),
        playlists: playlists.clone(),
        options,
    })
}

fn parse_profile_file(path: &Path, name: &str) -> Result<LocalProfile, String> {
    let bytes = read_bounded(path, MAX_PROFILE_BYTES)?;
    let body = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let value: Value = serde_json::from_slice(body).map_err(|e| format!("Invalid profile file: {e}"))?;
    let Some(obj) = value.as_object() else {
        return Err("Invalid profile file: expected JSON object.".into());
    };
    let displays_val = obj
        .get("displays")
        .ok_or_else(|| "Invalid profile file: missing displays object.".to_string())?;
    let displays = validate_displays(displays_val)?;

    let Some(screens_obj) = obj.get("screens").and_then(Value::as_object) else {
        return Err("Invalid profile file: missing screens object.".into());
    };
    let mut screens = BTreeMap::new();
    for (key, val) in screens_obj {
        if !valid_text(key) {
            return Err(format!("Invalid profile file: bad screen key {key:?}."));
        }
        let Some(id) = val.as_str().filter(|s| valid_wallpaper_id(s)) else {
            return Err(format!("Invalid profile file: screen {key:?} has an invalid wallpaper id."));
        };
        screens.insert(key.clone(), id.to_string());
    }

    let playlists = match obj.get("playlists") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(Value::Object(pl_obj)) => {
            let mut out = BTreeMap::new();
            for (key, val) in pl_obj {
                if !valid_text(key) {
                    return Err(format!("Invalid profile file: bad playlist screen key {key:?}."));
                }
                let Some(pl) = val.as_str().filter(|s| valid_profile_name(s)) else {
                    return Err(format!("Invalid profile file: playlist for {key:?} has an invalid name."));
                };
                out.insert(key.clone(), pl.to_string());
            }
            out
        }
        Some(_) => return Err("Invalid profile file: playlists must be an object.".into()),
    };

    let options = validate_options(obj.get("options"), &screens)?;

    Ok(LocalProfile {
        name: name.to_string(),
        displays,
        screens,
        playlists,
        options,
    })
}

/// Lists valid saved profiles under `dir`, sorted by name.
pub fn list_profiles(dir: &Path) -> Vec<LocalProfile> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut out: Vec<LocalProfile> = entries
        .filter_map(|e| {
            let entry = e.ok()?;
            let file_name = entry.file_name();
            let name = file_name.to_str()?.strip_suffix(".json")?;
            if !valid_profile_name(name) || !entry.file_type().ok()?.is_file() {
                return None;
            }
            parse_profile_file(&entry.path(), name).ok()
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Loads a single named profile from `dir`.
pub fn load_profile(dir: &Path, name: &str) -> Result<LocalProfile, String> {
    let name = name.trim();
    let path = profile_path(dir, name)?;
    parse_profile_file(&path, name)
}

/// Deletes a named profile from `dir`.
pub fn delete_profile(dir: &Path, name: &str) -> Result<(), String> {
    let name = name.trim();
    let path = profile_path(dir, name)?;
    std::fs::remove_file(&path).map_err(|e| format!("cannot delete profile {name:?}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("rust_lwpe_gui_profiles_{name}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn save_overwrite_list_load_and_delete_profile() {
        let tmp = TempDir::new("crud");
        let wallpapers = tmp.0.join("wallpapers");
        std::fs::create_dir_all(&wallpapers).unwrap();
        let displays1 = obj(json!({"Acme L": {"mode": "own"}, "Acme M": {"mode": "duplicate", "of": "Acme L"}}));
        let screens1 = BTreeMap::from([("Acme L".to_string(), "111".to_string())]);
        let playlists1 = BTreeMap::new();
        let saved = save_profile(&tmp.0, &wallpapers, "  Work  ", &displays1, &screens1, &playlists1).unwrap();
        assert_eq!(saved.name, "Work");
        assert!(saved.options.is_empty());
        assert_eq!(list_profiles(&tmp.0), vec![saved.clone()]);
        assert_eq!(load_profile(&tmp.0, "Work").unwrap(), saved);

        let displays2 = obj(json!({"Acme L": {"mode": "own"}, "Acme M": {"mode": "own"}}));
        let screens2 = BTreeMap::from([("Acme L".to_string(), "222".to_string()), ("Acme M".to_string(), "333".to_string())]);
        let playlists2 = BTreeMap::from([("Acme M".to_string(), "Focus".to_string())]);
        let overwritten = save_profile(&tmp.0, &wallpapers, "Work", &displays2, &screens2, &playlists2).unwrap();
        assert_eq!(list_profiles(&tmp.0).len(), 1);
        assert_eq!(load_profile(&tmp.0, "Work").unwrap(), overwritten);

        save_profile(&tmp.0, &wallpapers, "Alpha", &displays1, &screens1, &playlists1).unwrap();
        let names: Vec<String> = list_profiles(&tmp.0).into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["Alpha", "Work"]);

        delete_profile(&tmp.0, "Work").unwrap();
        assert_eq!(list_profiles(&tmp.0).len(), 1);
        assert!(delete_profile(&tmp.0, "Work").is_err());
    }

    #[test]
    fn rejects_invalid_profile_names() {
        let tmp = TempDir::new("names");
        let wallpapers = tmp.0.join("wallpapers");
        let displays = Map::new();
        let screens = BTreeMap::new();
        let playlists = BTreeMap::new();
        let too_long = "a".repeat(MAX_NAME_BYTES + 1);
        for bad in [
            "",
            "   ",
            ".",
            "..",
            ".hidden",
            "../evil",
            "a/b",
            "a\\b",
            "bad\0name",
            "bad\nname",
            "bad\rname",
            "bad\tname",
            too_long.as_str(),
        ] {
            assert!(!valid_profile_name(bad), "expected invalid: {bad:?}");
            assert!(save_profile(&tmp.0, &wallpapers, bad, &displays, &screens, &playlists).is_err());
            assert!(load_profile(&tmp.0, bad).is_err());
            assert!(delete_profile(&tmp.0, bad).is_err());
        }
        assert!(valid_profile_name("Dual monitors"));
        assert!(!valid_profile_name("  untrimmed  "));
    }

    #[test]
    fn rejects_malformed_and_oversized_profile_files() {
        let tmp = TempDir::new("bad");
        let wallpapers = tmp.0.join("wallpapers");
        std::fs::write(tmp.0.join("bad_json.json"), "not json").unwrap();
        std::fs::write(tmp.0.join("array.json"), "[1,2]").unwrap();
        std::fs::write(tmp.0.join("no_screens.json"), r#"{"displays":{}}"#).unwrap();
        std::fs::write(tmp.0.join("bad_display.json"), r#"{"displays":{"A":{"mode":"extend"}},"screens":{}}"#).unwrap();
        std::fs::write(tmp.0.join("bad_screen.json"), r#"{"displays":{},"screens":{"A":42}}"#).unwrap();
        std::fs::write(tmp.0.join("bad_screen_id.json"), r#"{"displays":{},"screens":{"A":"../evil"}}"#).unwrap();
        std::fs::write(tmp.0.join("bad_playlist.json"), r#"{"displays":{},"screens":{},"playlists":{"A":"../evil"}}"#).unwrap();
        std::fs::write(tmp.0.join("bad_options_type.json"), r#"{"displays":{},"screens":{},"options":[]}"#).unwrap();
        std::fs::write(tmp.0.join("bad_options_entry.json"), r#"{"displays":{},"screens":{},"options":{"111":"nope"}}"#).unwrap();
        std::fs::write(tmp.0.join("bad_options_id.json"), r#"{"displays":{},"screens":{},"options":{"../evil":{}}}"#).unwrap();
        std::fs::write(tmp.0.join("bad_options_dots.json"), r#"{"displays":{},"screens":{},"options":{"a..b":{}}}"#).unwrap();
        std::fs::write(tmp.0.join("ignored.json.tmp"), r#"{"displays":{},"screens":{}}"#).unwrap();

        let big = format!(r#"{{"displays":{{}},"screens":{{"A":"{}"}}}}"#, "x".repeat(MAX_PROFILE_BYTES));
        std::fs::write(tmp.0.join("big.json"), &big).unwrap();

        for name in [
            "bad_json",
            "array",
            "no_screens",
            "bad_display",
            "bad_screen",
            "bad_screen_id",
            "bad_playlist",
            "bad_options_type",
            "bad_options_entry",
            "bad_options_id",
            "bad_options_dots",
            "big",
            "missing",
        ] {
            assert!(load_profile(&tmp.0, name).is_err(), "{name} should fail");
        }
        assert!(list_profiles(&tmp.0).is_empty());

        let too_big_map = BTreeMap::from([("A".to_string(), "x".repeat(MAX_PROFILE_BYTES))]);
        assert!(save_profile(&tmp.0, &wallpapers, "Huge", &Map::new(), &too_big_map, &BTreeMap::new()).is_err());
    }

    #[test]
    fn snapshots_and_restores_wallpaper_options_deterministically_and_enforces_limits() {
        let tmp = TempDir::new("options");
        let profiles = tmp.0.join("profiles");
        let wallpapers = tmp.0.join("wallpapers");
        std::fs::create_dir_all(&wallpapers).unwrap();
        // Include a UTF-8 BOM on one file, omit 333.json, and keep an unrelated 999.json.
        std::fs::write(wallpapers.join("222.json"), "\u{feff}{\"z\":1,\"a\":true}").unwrap();
        std::fs::write(wallpapers.join("111.json"), r#"{"_volume":80}"#).unwrap();
        std::fs::write(wallpapers.join("999.json"), r#"{"_volume":15}"#).unwrap();

        let displays = obj(json!({"A": {"mode": "own"}, "B": {"mode": "own"}, "C": {"mode": "own"}, "D": {"mode": "own"}}));
        let screens = BTreeMap::from([
            ("A".to_string(), "222".to_string()),
            ("B".to_string(), "111".to_string()),
            ("C".to_string(), "222".to_string()), // duplicate id
            ("D".to_string(), "333".to_string()), // missing options file
        ]);
        let saved = save_profile(&profiles, &wallpapers, "Opts", &displays, &screens, &BTreeMap::new()).unwrap();
        let keys: Vec<&str> = saved.options.keys().map(String::as_str).collect();
        assert_eq!(keys, ["111", "222"]);
        assert_eq!(saved.options["111"], json!({"_volume": 80}));
        assert_eq!(saved.options["222"], json!({"a": true, "z": 1}));

        let raw1 = std::fs::read_to_string(profiles.join("Opts.json")).unwrap();
        let loaded = load_profile(&profiles, "Opts").unwrap();
        assert_eq!(loaded, saved);
        let resaved = save_profile(&profiles, &wallpapers, "Opts2", &displays, &screens, &BTreeMap::new()).unwrap();
        let raw2 = std::fs::read_to_string(profiles.join("Opts2.json")).unwrap();
        assert_eq!(raw1.replace("\"name\": \"Opts\"", "\"name\": \"Opts2\""), raw2);
        assert_eq!(resaved.options, loaded.options);

        // Old profile without "options" loads cleanly without touching existing files.
        std::fs::write(profiles.join("Legacy.json"), r#"{"name":"Legacy","displays":{},"screens":{"A":"111"}}"#).unwrap();
        let legacy = load_profile(&profiles, "Legacy").unwrap();
        assert!(legacy.options.is_empty());
        std::fs::write(wallpapers.join("111.json"), r#"{"_volume":25}"#).unwrap();
        restore_options(&wallpapers, &legacy.options).unwrap();
        assert_eq!(std::fs::read_to_string(wallpapers.join("111.json")).unwrap(), r#"{"_volume":25}"#);

        // Restoring the snapshotted profile overwrites 111.json and 222.json without touching 999.json.
        let victim = tmp.0.join("victim.json");
        std::fs::write(&victim, "untouched").unwrap();
        #[cfg(unix)]
        {
            std::fs::remove_file(wallpapers.join("222.json")).unwrap();
            std::os::unix::fs::symlink(&victim, wallpapers.join("222.json")).unwrap();
        }
        restore_options(&wallpapers, &loaded.options).unwrap();
        let r111: Value = serde_json::from_slice(&std::fs::read(wallpapers.join("111.json")).unwrap()).unwrap();
        let r222: Value = serde_json::from_slice(&std::fs::read(wallpapers.join("222.json")).unwrap()).unwrap();
        assert_eq!(r111, json!({"_volume": 80}));
        assert_eq!(r222, json!({"a": true, "z": 1}));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
        assert_eq!(std::fs::read_to_string(wallpapers.join("999.json")).unwrap(), r#"{"_volume":15}"#);

        // Invalid wallpaper options file (non-object or invalid JSON) fails on save.
        std::fs::write(wallpapers.join("333.json"), r#"[1,2]"#).unwrap();
        assert!(save_profile(&profiles, &wallpapers, "BadObj", &displays, &screens, &BTreeMap::new()).is_err());
        std::fs::write(wallpapers.join("333.json"), r#"{bad"#).unwrap();
        assert!(save_profile(&profiles, &wallpapers, "BadJson", &displays, &screens, &BTreeMap::new()).is_err());

        // Invalid wallpaper ID in screens fails on save.
        for bad in ["../evil", "a/b", "a\\b", "a..b", ".hidden", "bad\nid"] {
            let bad_screens = BTreeMap::from([("A".to_string(), bad.to_string())]);
            assert!(save_profile(&profiles, &wallpapers, "BadId", &Map::new(), &bad_screens, &BTreeMap::new()).is_err());
        }

        // Combined serialized profile payload exceeding MAX_PROFILE_BYTES is rejected.
        let half = "x".repeat(MAX_PROFILE_BYTES / 2 + 1024);
        std::fs::write(wallpapers.join("111.json"), format!(r#"{{"k":"{half}"}}"#)).unwrap();
        std::fs::write(wallpapers.join("222.json"), format!(r#"{{"k":"{half}"}}"#)).unwrap();
        let two_screens = BTreeMap::from([("A".to_string(), "111".to_string()), ("B".to_string(), "222".to_string())]);
        assert!(save_profile(&profiles, &wallpapers, "TooBig", &Map::new(), &two_screens, &BTreeMap::new()).is_err());

        // Single oversized wallpaper options file is rejected by bounded read.
        std::fs::write(wallpapers.join("111.json"), format!(r#"{{"k":"{}"}}"#, "x".repeat(MAX_PROFILE_BYTES))).unwrap();
        let one_screen = BTreeMap::from([("A".to_string(), "111".to_string())]);
        assert!(save_profile(&profiles, &wallpapers, "OneBig", &Map::new(), &one_screen, &BTreeMap::new()).is_err());

        // Invalid entry in restore_options aborts before writing any earlier entry.
        std::fs::write(wallpapers.join("111.json"), r#"{"_volume":42}"#).unwrap();
        let mut mixed = BTreeMap::new();
        mixed.insert("111".into(), json!({"_volume": 99}));
        mixed.insert("zzz".into(), json!(42));
        assert!(restore_options(&wallpapers, &mixed).is_err());
        assert_eq!(std::fs::read_to_string(wallpapers.join("111.json")).unwrap(), r#"{"_volume":42}"#);

        // Options for a wallpaper not assigned to any screen are rejected.
        let orphan_path = profiles.join("orphan.json");
        std::fs::write(&orphan_path, br#"{"displays":{},"screens":{"A":"111"},"options":{"222":{"_volume":50}}}"#).unwrap();
        assert!(parse_profile_file(&orphan_path, "orphan").is_err());

        // Symlinked wallpaper options file is rejected by snapshot_options.
        #[cfg(unix)]
        {
            let secret = tmp.0.join("secret.json");
            std::fs::write(&secret, r#"{"_volume":1}"#).unwrap();
            let link = wallpapers.join("444.json");
            std::os::unix::fs::symlink(&secret, &link).unwrap();
            let sym_screen = BTreeMap::from([("A".to_string(), "444".to_string())]);
            assert!(snapshot_options(&wallpapers, &sym_screen).is_err());
        }
    }

    #[test]
    fn atomic_write_ignores_legacy_tmp_symlink() {
        let tmp = TempDir::new("symlink");
        let wallpapers = tmp.0.join("wallpapers");
        let target = tmp.0.join("victim.txt");
        std::fs::write(&target, "untouched").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, tmp.0.join("Safe.json.tmp")).unwrap();
        save_profile(&tmp.0, &wallpapers, "Safe", &obj(json!({"A": {"mode": "own"}})), &BTreeMap::new(), &BTreeMap::new()).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
        assert!(tmp.0.join("Safe.json").is_file());
    }

    #[test]
    fn captures_from_live_status_and_saved_files() {
        let status = vec![
            model::ScreenStatus {
                name: "eDP-1".into(),
                key: "Acme L".into(),
                mode: "own".into(),
                of: String::new(),
                anchor: "eDP-1".into(),
                playing: Some("111".into()),
                size: None,
                playlist: Some("Morning".into()),
                ..Default::default()
            },
            model::ScreenStatus {
                name: "DP-1".into(),
                key: "Acme M".into(),
                mode: "duplicate".into(),
                of: "Acme L".into(),
                anchor: "eDP-1".into(),
                playing: Some("111".into()),
                size: None,
                playlist: Some("Morning".into()),
                ..Default::default()
            },
            model::ScreenStatus {
                name: "DP-2".into(),
                key: "Acme R".into(),
                mode: "own".into(),
                of: String::new(),
                anchor: "DP-2".into(),
                playing: Some("222".into()),
                size: None,
                playlist: None,
                ..Default::default()
            },
        ];
        let (displays, screens, playlists) = capture_from_status(&status);
        assert_eq!(displays["Acme L"], json!({"mode": "own"}));
        assert_eq!(displays["Acme M"], json!({"mode": "duplicate", "of": "Acme L"}));
        assert_eq!(displays["Acme R"], json!({"mode": "own"}));
        assert_eq!(screens, BTreeMap::from([("Acme L".into(), "111".into()), ("Acme R".into(), "222".into())]));
        assert_eq!(playlists, BTreeMap::from([("Acme L".into(), "Morning".into())]));

        let (d2, s2, p2) = capture_from_saved(
            &json!({"Acme L": {"mode": "own"}, "Acme M": {"mode": "extend", "of": "Acme L"}, "Bad": {"mode": "extend"}}),
            &json!({"Acme L": "999", "Bad": 12}),
            &json!({"Acme L": "Night", "Evil": "../x"}),
        );
        assert_eq!(d2.len(), 2);
        assert_eq!(s2, BTreeMap::from([("Acme L".into(), "999".into())]));
        assert_eq!(p2, BTreeMap::from([("Acme L".into(), "Night".into())]));

        // Split regions capture the physical monitor split entry, and validation preserves valid splits / rejects bad ones.
        let split_status = vec![
            model::ScreenStatus {
                name: "DP-1#1".into(),
                key: "Acme UW#1".into(),
                physical_name: "DP-1".into(),
                physical_key: "Acme UW".into(),
                split: Split::grid(2, 1),
                region: Some(1),
                mode: "own".into(),
                anchor: "DP-1#1".into(),
                playing: Some("333".into()),
                ..Default::default()
            },
            model::ScreenStatus {
                name: "DP-1#2".into(),
                key: "Acme UW#2".into(),
                physical_name: "DP-1".into(),
                physical_key: "Acme UW".into(),
                split: Split::grid(2, 1),
                region: Some(2),
                mode: "own".into(),
                anchor: "DP-1#2".into(),
                playing: Some("444".into()),
                ..Default::default()
            },
        ];
        let (ds, ss, _) = capture_from_status(&split_status);
        assert_eq!(ds["Acme UW"], json!({"mode": "own", "split": {"cols": 2, "rows": 1}}));
        assert_eq!(ss, BTreeMap::from([("Acme UW#1".into(), "333".into()), ("Acme UW#2".into(), "444".into())]));
        let validated = validate_displays(&Value::Object(ds)).unwrap();
        assert_eq!(validated["Acme UW"]["split"], json!({"cols": 2, "rows": 1}));

        // Split lines, from the daemon and from the saved settings.
        let lines = json!({"direction": "vertical", "position": 0.3, "first": {"direction": "horizontal", "position": 0.65}});
        let mut with_lines = split_status.clone();
        with_lines.iter_mut().for_each(|s| s.split = Split::from_json(&lines));
        let (ds, ..) = capture_from_status(&with_lines);
        let entry = json!({"mode": "own", "split": lines});
        assert_eq!(ds["Acme UW"], entry);
        assert_eq!(validate_displays(&Value::Object(ds)).unwrap()["Acme UW"], entry);
        assert_eq!(capture_from_saved(&json!({"Acme UW": entry}), &Value::Null, &Value::Null).0["Acme UW"], entry);
        assert!(validate_displays(&json!({"Acme UW": {"mode": "own", "split": {"direction": "vertical", "position": 2}}})).is_err());
        assert!(validate_displays(&json!({"Acme UW": {"mode": "own", "split": {"cols": 5, "rows": 1}}})).is_err());
        assert!(validate_displays(&json!({"Acme UW": {"mode": "own", "split": {"cols": 1, "rows": 1}}})).is_err());
    }

    #[test]
    fn summary_formats_counts_with_and_without_playlists() {
        let mut p = LocalProfile {
            name: "One".into(),
            displays: obj(json!({"A": {"mode": "own"}})),
            screens: BTreeMap::from([("A".into(), "1".into())]),
            playlists: BTreeMap::new(),
            options: BTreeMap::new(),
        };
        assert_eq!(summary(&p), "1 screen, 1 wallpaper");
        p.displays.insert("B".into(), json!({"mode": "own"}));
        p.screens.insert("B".into(), "2".into());
        p.playlists.insert("A".into(), "Mix".into());
        assert_eq!(summary(&p), "2 screens, 2 wallpapers, 1 playlist");
        p.options.insert("1".into(), json!({"_volume": 80}));
        assert_eq!(summary(&p), "2 screens, 2 wallpapers, 1 playlist, 1 option set");
        p.options.insert("2".into(), json!({"_flip": true}));
        assert_eq!(summary(&p), "2 screens, 2 wallpapers, 1 playlist, 2 option sets");
    }
}
