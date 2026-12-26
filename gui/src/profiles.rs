//! Saved display and wallpaper profiles under `~/.config/rust-lwpe/profiles/<name>.json`.
//!
//! Each profile captures the `displays` layout (`own` / `duplicate` / `extend`),
//! per-screen wallpaper ids (`screens`), and optional per-screen playlists (`playlists`).

use crate::model;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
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
}

pub fn profiles_dir() -> PathBuf {
    model::config_dir().join("profiles")
}

/// Validates a plain profile name used as a single path component.
pub fn valid_profile_name(name: &str) -> bool {
    !name.is_empty() && name == name.trim() && name.len() <= MAX_NAME_BYTES && model::valid_name(name)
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

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let pid = std::process::id();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".profile-{pid}-{seq}.tmp"));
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
        let norm = match entry_obj.get("mode").and_then(Value::as_str) {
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
        if s.anchor == s.name {
            if let Some(id) = s.playing.as_deref().filter(|id| valid_text(id)) {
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
            let norm = match (entry.get("mode").and_then(Value::as_str), entry.get("of").and_then(Value::as_str)) {
                (Some("own"), _) => json!({"mode": "own"}),
                (Some("duplicate"), Some(of)) if valid_text(of) => json!({"mode": "duplicate", "of": of}),
                (Some("extend"), Some(of)) if valid_text(of) => json!({"mode": "extend", "of": of}),
                _ => continue,
            };
            displays.insert(key.clone(), norm);
        }
    }
    let wallpapers = screens_json
        .as_object()
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .filter(|(k, v)| valid_text(k) && valid_text(v))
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
    if p.playlists.is_empty() {
        format!("{d} {d_word}, {s} {s_word}")
    } else {
        let pl = p.playlists.len();
        let pl_word = if pl == 1 { "playlist" } else { "playlists" };
        format!("{d} {d_word}, {s} {s_word}, {pl} {pl_word}")
    }
}

/// Saves (or overwrites) a named profile under `dir`.
pub fn save_profile(
    dir: &Path,
    name: &str,
    displays: &Map<String, Value>,
    screens: &BTreeMap<String, String>,
    playlists: &BTreeMap<String, String>,
) -> Result<LocalProfile, String> {
    let name = name.trim();
    let path = profile_path(dir, name)?;
    let clean_displays = validate_displays(&Value::Object(displays.clone()))?;
    for (key, id) in screens {
        if !valid_text(key) || !valid_text(id) {
            return Err(format!("Invalid screen entry {key:?}."));
        }
    }
    for (key, pl) in playlists {
        if !valid_text(key) || !valid_profile_name(pl) {
            return Err(format!("Invalid playlist entry {key:?}."));
        }
    }
    let doc = json!({
        "name": name,
        "displays": Value::Object(clean_displays.clone()),
        "screens": screens,
        "playlists": playlists,
    });
    let encoded = serde_json::to_string_pretty(&doc).map_err(|e| format!("cannot encode profile: {e}"))?;
    if encoded.len() > MAX_PROFILE_BYTES {
        return Err(format!("Profile data is too large (max {} KB).", MAX_PROFILE_BYTES / 1024));
    }
    write_bytes_atomic(&path, encoded.as_bytes()).map_err(|e| format!("cannot save {}: {e}", path.display()))?;
    Ok(LocalProfile {
        name: name.to_string(),
        displays: clean_displays,
        screens: screens.clone(),
        playlists: playlists.clone(),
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
        let Some(id) = val.as_str().filter(|s| valid_text(s)) else {
            return Err(format!("Invalid profile file: screen {key:?} must map to a non-empty string."));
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

    Ok(LocalProfile {
        name: name.to_string(),
        displays,
        screens,
        playlists,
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
        let displays1 = obj(json!({"Acme L": {"mode": "own"}, "Acme M": {"mode": "duplicate", "of": "Acme L"}}));
        let screens1 = BTreeMap::from([("Acme L".to_string(), "111".to_string())]);
        let playlists1 = BTreeMap::new();
        let saved = save_profile(&tmp.0, "  Work  ", &displays1, &screens1, &playlists1).unwrap();
        assert_eq!(saved.name, "Work");
        assert_eq!(list_profiles(&tmp.0), vec![saved.clone()]);
        assert_eq!(load_profile(&tmp.0, "Work").unwrap(), saved);

        let displays2 = obj(json!({"Acme L": {"mode": "own"}, "Acme M": {"mode": "own"}}));
        let screens2 = BTreeMap::from([("Acme L".to_string(), "222".to_string()), ("Acme M".to_string(), "333".to_string())]);
        let playlists2 = BTreeMap::from([("Acme M".to_string(), "Focus".to_string())]);
        let overwritten = save_profile(&tmp.0, "Work", &displays2, &screens2, &playlists2).unwrap();
        assert_eq!(list_profiles(&tmp.0).len(), 1);
        assert_eq!(load_profile(&tmp.0, "Work").unwrap(), overwritten);

        save_profile(&tmp.0, "Alpha", &displays1, &screens1, &playlists1).unwrap();
        let names: Vec<String> = list_profiles(&tmp.0).into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["Alpha", "Work"]);

        delete_profile(&tmp.0, "Work").unwrap();
        assert_eq!(list_profiles(&tmp.0).len(), 1);
        assert!(delete_profile(&tmp.0, "Work").is_err());
    }

    #[test]
    fn rejects_invalid_profile_names() {
        let tmp = TempDir::new("names");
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
            assert!(save_profile(&tmp.0, bad, &displays, &screens, &playlists).is_err());
            assert!(load_profile(&tmp.0, bad).is_err());
            assert!(delete_profile(&tmp.0, bad).is_err());
        }
        assert!(valid_profile_name("Dual monitors"));
        assert!(!valid_profile_name("  untrimmed  "));
    }

    #[test]
    fn rejects_malformed_and_oversized_profile_files() {
        let tmp = TempDir::new("bad");
        std::fs::write(tmp.0.join("bad_json.json"), "not json").unwrap();
        std::fs::write(tmp.0.join("array.json"), "[1,2]").unwrap();
        std::fs::write(tmp.0.join("no_screens.json"), r#"{"displays":{}}"#).unwrap();
        std::fs::write(tmp.0.join("bad_display.json"), r#"{"displays":{"A":{"mode":"extend"}},"screens":{}}"#).unwrap();
        std::fs::write(tmp.0.join("bad_screen.json"), r#"{"displays":{},"screens":{"A":42}}"#).unwrap();
        std::fs::write(tmp.0.join("bad_playlist.json"), r#"{"displays":{},"screens":{},"playlists":{"A":"../evil"}}"#).unwrap();
        std::fs::write(tmp.0.join("ignored.json.tmp"), r#"{"displays":{},"screens":{}}"#).unwrap();

        let big = format!(r#"{{"displays":{{}},"screens":{{"A":"{}"}}}}"#, "x".repeat(MAX_PROFILE_BYTES));
        std::fs::write(tmp.0.join("big.json"), &big).unwrap();

        for name in ["bad_json", "array", "no_screens", "bad_display", "bad_screen", "bad_playlist", "big", "missing"] {
            assert!(load_profile(&tmp.0, name).is_err(), "{name} should fail");
        }
        assert!(list_profiles(&tmp.0).is_empty());

        let too_big_map = BTreeMap::from([("A".to_string(), "x".repeat(MAX_PROFILE_BYTES))]);
        assert!(save_profile(&tmp.0, "Huge", &Map::new(), &too_big_map, &BTreeMap::new()).is_err());
    }

    #[test]
    fn atomic_write_ignores_legacy_tmp_symlink() {
        let tmp = TempDir::new("symlink");
        let target = tmp.0.join("victim.txt");
        std::fs::write(&target, "untouched").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, tmp.0.join("Safe.json.tmp")).unwrap();
        save_profile(&tmp.0, "Safe", &obj(json!({"A": {"mode": "own"}})), &BTreeMap::new(), &BTreeMap::new()).unwrap();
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
    }

    #[test]
    fn summary_formats_counts_with_and_without_playlists() {
        let mut p = LocalProfile {
            name: "One".into(),
            displays: obj(json!({"A": {"mode": "own"}})),
            screens: BTreeMap::from([("A".into(), "1".into())]),
            playlists: BTreeMap::new(),
        };
        assert_eq!(summary(&p), "1 screen, 1 wallpaper");
        p.displays.insert("B".into(), json!({"mode": "own"}));
        p.screens.insert("B".into(), "2".into());
        p.playlists.insert("A".into(), "Mix".into());
        assert_eq!(summary(&p), "2 screens, 2 wallpapers, 1 playlist");
    }
}
