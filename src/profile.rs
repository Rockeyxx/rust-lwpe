//! Saved display and wallpaper profiles under `~/.config/rust-lwpe/profiles/<name>.json`.

use crate::screens::Mode;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Maximum UTF-8 byte length of a profile name used as a file stem.
pub const MAX_NAME_BYTES: usize = 200;

/// Maximum UTF-8 byte length of profile or settings JSON payloads read or written.
pub const MAX_PROFILE_BYTES: usize = 256 * 1024;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub name: String,
    pub displays: HashMap<String, Mode>,
    pub screens: HashMap<String, String>,
    pub playlists: HashMap<String, String>,
}

pub fn profiles_dir() -> PathBuf {
    crate::ctl::config_dir().join("profiles")
}

/// Validates a plain profile name used as a single path component.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name == name.trim()
        && name.len() <= MAX_NAME_BYTES
        && !name.starts_with('.')
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

fn valid_text(s: &str) -> bool {
    !s.is_empty() && !s.chars().any(char::is_control)
}

fn profile_path(dir: &Path, name: &str) -> Result<PathBuf, String> {
    if !valid_name(name) {
        return Err(format!("{name:?}: not a profile name"));
    }
    Ok(dir.join(format!("{name}.json")))
}

/// Reads a file up to `max_bytes`, failing if it exceeds the limit.
pub fn read_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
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
    Ok(buf)
}

/// Atomically writes `bytes` to `path` via a unique `create_new(true)` temporary file in the same directory.
pub fn write_bytes_atomic(path: &Path, bytes: &[u8], prefix: &str) -> std::io::Result<()> {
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

/// Encodes display modes into the `displays` JSON object shape used by `settings.json`.
pub fn displays_to_json(displays: &HashMap<String, Mode>) -> Value {
    let mut map = Map::new();
    for (key, mode) in displays {
        let entry = match mode {
            Mode::Own => json!({"mode": "own"}),
            Mode::Duplicate(of) => json!({"mode": "duplicate", "of": of}),
            Mode::Extend(of) => json!({"mode": "extend", "of": of}),
        };
        map.insert(key.clone(), entry);
    }
    Value::Object(map)
}

fn parse_displays_obj(v: &Value) -> Result<HashMap<String, Mode>, String> {
    if v.is_null() {
        return Ok(HashMap::new());
    }
    let Some(obj) = v.as_object() else {
        return Err("Invalid profile file: displays must be an object.".into());
    };
    let mut out = HashMap::with_capacity(obj.len());
    for (key, entry) in obj {
        if !valid_text(key) {
            return Err(format!("Invalid profile file: bad display key {key:?}."));
        }
        let Some(entry_obj) = entry.as_object() else {
            return Err(format!("Invalid profile file: display {key:?} must be an object."));
        };
        let mode = match entry_obj.get("mode").and_then(Value::as_str) {
            Some("own") => Mode::Own,
            Some("duplicate") => {
                let Some(of) = entry_obj.get("of").and_then(Value::as_str).filter(|s| valid_text(s)) else {
                    return Err(format!("Invalid profile file: display {key:?} missing duplicate target."));
                };
                Mode::Duplicate(of.to_string())
            }
            Some("extend") => {
                let Some(of) = entry_obj.get("of").and_then(Value::as_str).filter(|s| valid_text(s)) else {
                    return Err(format!("Invalid profile file: display {key:?} missing extend target."));
                };
                Mode::Extend(of.to_string())
            }
            _ => return Err(format!("Invalid profile file: display {key:?} has unknown mode.")),
        };
        out.insert(key.clone(), mode);
    }
    Ok(out)
}

/// Parses and validates a profile JSON payload.
pub fn parse_profile(bytes: &[u8], name: &str) -> Result<Profile, String> {
    if bytes.len() > MAX_PROFILE_BYTES {
        return Err(format!("Profile data is too large (max {} KB).", MAX_PROFILE_BYTES / 1024));
    }
    let body = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let value: Value = serde_json::from_slice(body).map_err(|e| format!("Invalid profile file: {e}"))?;
    let Some(obj) = value.as_object() else {
        return Err("Invalid profile file: expected JSON object.".into());
    };
    let displays_val = obj
        .get("displays")
        .ok_or_else(|| "Invalid profile file: missing displays object.".to_string())?;
    let displays = parse_displays_obj(displays_val)?;

    let Some(screens_obj) = obj.get("screens").and_then(Value::as_object) else {
        return Err("Invalid profile file: missing screens object.".into());
    };
    let mut screens = HashMap::with_capacity(screens_obj.len());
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
        None | Some(Value::Null) => HashMap::new(),
        Some(Value::Object(pl_obj)) => {
            let mut out = HashMap::with_capacity(pl_obj.len());
            for (key, val) in pl_obj {
                if !valid_text(key) {
                    return Err(format!("Invalid profile file: bad playlist screen key {key:?}."));
                }
                let Some(pl_name) = val
                    .as_str()
                    .filter(|s| crate::playlist::valid_name(s) && *s == s.trim() && s.len() <= MAX_NAME_BYTES)
                else {
                    return Err(format!("Invalid profile file: playlist for {key:?} has an invalid name."));
                };
                out.insert(key.clone(), pl_name.to_string());
            }
            out
        }
        Some(_) => return Err("Invalid profile file: playlists must be an object.".into()),
    };

    Ok(Profile {
        name: name.to_string(),
        displays,
        screens,
        playlists,
    })
}

pub fn load_from(dir: &Path, name: &str) -> Result<Profile, String> {
    let path = profile_path(dir, name)?;
    let bytes = read_bounded(&path, MAX_PROFILE_BYTES)?;
    parse_profile(&bytes, name)
}

pub fn load(name: &str) -> Result<Profile, String> {
    load_from(&profiles_dir(), name)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("rust_lwpe_profile_{name}_{}", std::process::id()));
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

    #[test]
    fn validates_profile_names_strictly() {
        let too_long = "a".repeat(MAX_NAME_BYTES + 1);
        for bad in [
            "",
            "   ",
            " leading",
            "trailing ",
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
            assert!(!valid_name(bad), "expected invalid: {bad:?}");
        }
        assert!(valid_name("Work"));
        assert!(valid_name("Dual monitors 2"));
        assert!(valid_name("Sunset..."));
    }

    #[test]
    fn parses_valid_profile_with_bom_and_optional_playlists() {
        let raw = "\u{feff}{\"name\":\"Work\",\"displays\":{\"Acme L\":{\"mode\":\"own\"},\"Acme M\":{\"mode\":\"extend\",\"of\":\"Acme L\"}},\"screens\":{\"Acme L\":\"111\"},\"playlists\":{\"Acme M\":\"Focus\"}}";
        let p = parse_profile(raw.as_bytes(), "Work").unwrap();
        assert_eq!(p.name, "Work");
        assert_eq!(p.displays.get("Acme L"), Some(&Mode::Own));
        assert_eq!(p.displays.get("Acme M"), Some(&Mode::Extend("Acme L".into())));
        assert_eq!(p.screens.get("Acme L").map(String::as_str), Some("111"));
        assert_eq!(p.playlists.get("Acme M").map(String::as_str), Some("Focus"));

        let no_pl = br#"{"displays":null,"screens":{}}"#;
        let p2 = parse_profile(no_pl, "Minimal").unwrap();
        assert!(p2.displays.is_empty());
        assert!(p2.screens.is_empty());
        assert!(p2.playlists.is_empty());
    }

    #[test]
    fn rejects_malformed_and_oversized_profiles() {
        let tmp = TempDir::new("bad");
        for bad in [
            br#""not object""#.as_slice(),
            br#"[1,2]"#.as_slice(),
            br#"{bad"#.as_slice(),
            br#"{"screens":{}}"#.as_slice(),
            br#"{"displays":{}}"#.as_slice(),
            br#"{"displays":[],"screens":{}}"#.as_slice(),
            br#"{"displays":{"A":{"mode":"extend"}},"screens":{}}"#.as_slice(),
            br#"{"displays":{"A":{"mode":"weird"}},"screens":{}}"#.as_slice(),
            br#"{"displays":{"A":"own"},"screens":{}}"#.as_slice(),
            br#"{"displays":{},"screens":{"A":123}}"#.as_slice(),
            br#"{"displays":{},"screens":{"A":""}}"#.as_slice(),
            br#"{"displays":{},"screens":{"A":"1\n2"}}"#.as_slice(),
            br#"{"displays":{},"screens":{},"playlists":[]}"#.as_slice(),
            br#"{"displays":{},"screens":{},"playlists":{"A":"../evil"}}"#.as_slice(),
            br#"{"displays":{},"screens":{},"playlists":{"A":".hidden"}}"#.as_slice(),
        ] {
            assert!(parse_profile(bad, "x").is_err(), "expected error for {:?}", String::from_utf8_lossy(bad));
        }

        let big = format!(r#"{{"displays":{{}},"screens":{{"A":"{}"}}}}"#, "x".repeat(MAX_PROFILE_BYTES));
        assert!(parse_profile(big.as_bytes(), "big").is_err());
        std::fs::write(tmp.0.join("big.json"), big.as_bytes()).unwrap();
        assert!(load_from(&tmp.0, "big").is_err());
        assert!(load_from(&tmp.0, "../evil").is_err());
        assert!(load_from(&tmp.0, "missing").is_err());
    }

    #[test]
    fn displays_to_json_round_trips_all_modes() {
        let mut displays = HashMap::new();
        displays.insert("Acme A".into(), Mode::Own);
        displays.insert("Acme B".into(), Mode::Duplicate("Acme A".into()));
        displays.insert("Acme C".into(), Mode::Extend("Acme A".into()));
        let val = displays_to_json(&displays);
        assert_eq!(val["Acme A"], json!({"mode": "own"}));
        assert_eq!(val["Acme B"], json!({"mode": "duplicate", "of": "Acme A"}));
        assert_eq!(val["Acme C"], json!({"mode": "extend", "of": "Acme A"}));
        assert_eq!(parse_displays_obj(&val).unwrap(), displays);
    }

    #[test]
    fn atomic_write_creates_file_and_ignores_legacy_tmp_symlink() {
        let tmp = TempDir::new("atomic");
        let path = tmp.0.join("Work.json");
        let target = tmp.0.join("victim.txt");
        std::fs::write(&target, "untouched").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, tmp.0.join("Work.json.tmp")).unwrap();

        let payload = br#"{"name":"Work","displays":{"Acme L":{"mode":"own"}},"screens":{"Acme L":"42"},"playlists":{}}"#;
        write_bytes_atomic(&path, payload, "profile").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
        let loaded = load_from(&tmp.0, "Work").unwrap();
        assert_eq!(loaded.screens.get("Acme L").map(String::as_str), Some("42"));
    }
}
