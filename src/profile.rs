//! Saved display and wallpaper profiles under `~/.config/rust-lwpe/profiles/<name>.json`.

use crate::screens::Mode;
use crate::split::Split;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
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
    pub splits: HashMap<String, Split>,
    pub screens: HashMap<String, String>,
    pub playlists: HashMap<String, String>,
    pub options: BTreeMap<String, Value>,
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

/// Validates a wallpaper ID used as a single file stem under `wallpapers/`.
pub fn valid_wallpaper_id(id: &str) -> bool {
    valid_name(id) && !id.contains("..")
}

fn valid_text(s: &str) -> bool {
    !s.is_empty() && !s.chars().any(char::is_control)
}

fn options_path(wallpapers_dir: &Path, id: &str) -> Result<PathBuf, String> {
    if !valid_wallpaper_id(id) {
        return Err(format!("Invalid wallpaper id {id:?}."));
    }
    Ok(wallpapers_dir.join(format!("{id}.json")))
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

/// Encodes display modes (and optional splits) into the `displays` JSON object shape used by `settings.json`.
pub fn displays_to_json_with_splits(displays: &HashMap<String, Mode>, splits: &HashMap<String, Split>) -> Value {
    let mut map = Map::new();
    for (key, mode) in displays {
        let mut entry = match mode {
            Mode::Own => json!({"mode": "own"}),
            Mode::Duplicate(of) => json!({"mode": "duplicate", "of": of}),
            Mode::Extend(of) => json!({"mode": "extend", "of": of}),
        };
        if let Some(split) = splits.get(key).filter(|s| s.is_active()) {
            entry["split"] = split.to_json();
        }
        map.insert(key.clone(), entry);
    }
    for (key, split) in splits {
        if split.is_active() && !map.contains_key(key) {
            map.insert(key.clone(), json!({"mode": "own", "split": split.to_json()}));
        }
    }
    Value::Object(map)
}

/// Encodes display modes into the `displays` JSON object shape used by `settings.json`.
#[cfg(test)]
pub fn displays_to_json(displays: &HashMap<String, Mode>) -> Value {
    displays_to_json_with_splits(displays, &HashMap::new())
}

fn parse_displays_obj(v: &Value) -> Result<(HashMap<String, Mode>, HashMap<String, Split>), String> {
    if v.is_null() {
        return Ok((HashMap::new(), HashMap::new()));
    }
    let Some(obj) = v.as_object() else {
        return Err("Invalid profile file: displays must be an object.".into());
    };
    let mut out = HashMap::with_capacity(obj.len());
    let mut splits = HashMap::new();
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
        if let Some(split_val) = entry_obj.get("split") {
            let Some(split) = Split::from_json(split_val) else {
                return Err(format!("Invalid profile file: display {key:?} has invalid split."));
            };
            splits.insert(key.clone(), split);
        }
        out.insert(key.clone(), mode);
    }
    Ok((out, splits))
}

fn validate_options(v: Option<&Value>, screens: &HashMap<String, String>) -> Result<BTreeMap<String, Value>, String> {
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
    let (displays, splits) = parse_displays_obj(displays_val)?;

    let Some(screens_obj) = obj.get("screens").and_then(Value::as_object) else {
        return Err("Invalid profile file: missing screens object.".into());
    };
    let mut screens = HashMap::with_capacity(screens_obj.len());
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

    let options = validate_options(obj.get("options"), &screens)?;

    Ok(Profile {
        name: name.to_string(),
        displays,
        splits,
        screens,
        playlists,
        options,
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
        assert!(p2.options.is_empty());

        let with_opts = br#"{"displays":{},"screens":{"Acme L":"111"},"options":{"111":{"_volume":80,"color":"blue"}}}"#;
        let p3 = parse_profile(with_opts, "WithOpts").unwrap();
        assert_eq!(p3.options.get("111"), Some(&json!({"_volume": 80, "color": "blue"})));

        let null_opts = br#"{"displays":{},"screens":{},"options":null}"#;
        assert!(parse_profile(null_opts, "NullOpts").unwrap().options.is_empty());
    }

    #[test]
    fn validates_wallpaper_ids_and_rejects_bad_options_entries() {
        let too_long = "1".repeat(MAX_NAME_BYTES + 1);
        for bad in [
            "",
            "   ",
            " 42",
            "42 ",
            ".",
            "..",
            ".hidden",
            "../evil",
            "a..b",
            "a/b",
            "a\\b",
            "bad\0id",
            "bad\nid",
            "bad\rid",
            "bad\tid",
            too_long.as_str(),
        ] {
            assert!(!valid_wallpaper_id(bad), "expected invalid id: {bad:?}");
        }
        assert!(valid_wallpaper_id("123456"));
        assert!(valid_wallpaper_id("my-wall_1"));

        for bad in [
            br#"{"displays":{},"screens":{"A":"../evil"}}"#.as_slice(),
            br#"{"displays":{},"screens":{"A":"a..b"}}"#.as_slice(),
            br#"{"displays":{},"screens":{"A":".hidden"}}"#.as_slice(),
            br#"{"displays":{},"screens":{},"options":[]}"#.as_slice(),
            br#"{"displays":{},"screens":{},"options":"bad"}"#.as_slice(),
            br#"{"displays":{},"screens":{},"options":{"111":[]}}"#.as_slice(),
            br#"{"displays":{},"screens":{},"options":{"111":"not obj"}}"#.as_slice(),
            br#"{"displays":{},"screens":{},"options":{"111":42}}"#.as_slice(),
            br#"{"displays":{},"screens":{},"options":{"111":null}}"#.as_slice(),
            br#"{"displays":{},"screens":{},"options":{"../evil":{}}}"#.as_slice(),
            br#"{"displays":{},"screens":{},"options":{"a/b":{}}}"#.as_slice(),
            br#"{"displays":{},"screens":{},"options":{"a\\b":{}}}"#.as_slice(),
            br#"{"displays":{},"screens":{},"options":{"a..b":{}}}"#.as_slice(),
            br#"{"displays":{},"screens":{},"options":{".hidden":{}}}"#.as_slice(),
            br#"{"displays":{},"screens":{},"options":{"bad\nid":{}}}"#.as_slice(),
        ] {
            assert!(parse_profile(bad, "x").is_err(), "expected error for {:?}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn restore_options_writes_atomically_preserves_unrelated_and_validates_all_first() {
        let tmp = TempDir::new("restore_opts");
        let wallpapers = tmp.0.join("wallpapers");
        std::fs::create_dir_all(&wallpapers).unwrap();
        std::fs::write(wallpapers.join("111.json"), r#"{"_volume":10}"#).unwrap();
        std::fs::write(wallpapers.join("999.json"), r#"{"_volume":90}"#).unwrap();

        // Empty options map leaves existing files untouched.
        restore_options(&wallpapers, &BTreeMap::new()).unwrap();
        assert_eq!(std::fs::read_to_string(wallpapers.join("111.json")).unwrap(), r#"{"_volume":10}"#);
        assert_eq!(std::fs::read_to_string(wallpapers.join("999.json")).unwrap(), r#"{"_volume":90}"#);

        // Invalid later entry aborts before writing earlier entries.
        let mut mixed = BTreeMap::new();
        mixed.insert("111".into(), json!({"_volume": 50}));
        mixed.insert("zzz".into(), json!(["not", "object"]));
        assert!(restore_options(&wallpapers, &mixed).is_err());
        assert_eq!(std::fs::read_to_string(wallpapers.join("111.json")).unwrap(), r#"{"_volume":10}"#);

        let mut bad_id = BTreeMap::new();
        bad_id.insert("111".into(), json!({"_volume": 50}));
        bad_id.insert("../evil".into(), json!({"_volume": 50}));
        assert!(restore_options(&wallpapers, &bad_id).is_err());
        assert_eq!(std::fs::read_to_string(wallpapers.join("111.json")).unwrap(), r#"{"_volume":10}"#);

        let mut oversized = BTreeMap::new();
        oversized.insert("111".into(), json!({"k": "x".repeat(MAX_PROFILE_BYTES)}));
        assert!(restore_options(&wallpapers, &oversized).is_err());
        assert_eq!(std::fs::read_to_string(wallpapers.join("111.json")).unwrap(), r#"{"_volume":10}"#);

        // Symlink at target path is replaced atomically without modifying its target.
        let victim = tmp.0.join("victim.json");
        std::fs::write(&victim, "untouched").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&victim, wallpapers.join("222.json")).unwrap();

        let mut ok_opts = BTreeMap::new();
        ok_opts.insert("111".into(), json!({"_volume": 75, "accent": "red"}));
        ok_opts.insert("222".into(), json!({"_flip": true}));
        restore_options(&wallpapers, &ok_opts).unwrap();

        let r111: Value = serde_json::from_slice(&std::fs::read(wallpapers.join("111.json")).unwrap()).unwrap();
        let r222: Value = serde_json::from_slice(&std::fs::read(wallpapers.join("222.json")).unwrap()).unwrap();
        assert_eq!(r111, json!({"_volume": 75, "accent": "red"}));
        assert_eq!(r222, json!({"_flip": true}));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
        assert_eq!(std::fs::read_to_string(wallpapers.join("999.json")).unwrap(), r#"{"_volume":90}"#);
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
            br#"{"displays":{},"screens":{"A":"111"},"options":{"222":{"_volume":50}}}"#.as_slice(),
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
        let (parsed, splits) = parse_displays_obj(&val).unwrap();
        assert_eq!(parsed, displays);
        assert!(splits.is_empty());

        let mut sp = HashMap::new();
        sp.insert("Acme A".into(), Split::Grid { cols: 2, rows: 1 });
        let val_sp = displays_to_json_with_splits(&displays, &sp);
        assert_eq!(val_sp["Acme A"], json!({"mode": "own", "split": {"cols": 2, "rows": 1}}));
        let (parsed2, splits2) = parse_displays_obj(&val_sp).unwrap();
        assert_eq!(parsed2, displays);
        assert_eq!(splits2, sp);

        // Split lines are saved beside grids, and what is out of bounds is refused.
        let lines = json!({"direction": "vertical", "position": 0.3, "second": {"direction": "horizontal", "position": 0.65}});
        sp.insert("Acme B".into(), Split::from_json(&lines).unwrap());
        sp.insert("Acme D".into(), Split::from_json(&lines).unwrap());
        let val_lines = displays_to_json_with_splits(&displays, &sp);
        assert_eq!(val_lines["Acme B"], json!({"mode": "duplicate", "of": "Acme A", "split": lines}));
        assert_eq!(val_lines["Acme D"], json!({"mode": "own", "split": lines}));
        let raw = serde_json::to_vec(&json!({"displays": val_lines, "screens": {"Acme B#3": "42"}})).unwrap();
        let p = parse_profile(&raw, "Lines").unwrap();
        assert_eq!((p.splits, p.screens["Acme B#3"].as_str()), (sp, "42"));
        for position in [json!(0), json!(1.5), json!("0.3")] {
            assert!(parse_displays_obj(&json!({"Acme A": {"mode": "own", "split": {"direction": "vertical", "position": position}}})).is_err());
        }

        assert!(parse_displays_obj(&json!({"Acme A": {"mode": "own", "split": {"cols": 5, "rows": 1}}})).is_err());
        assert!(parse_displays_obj(&json!({"Acme A": {"mode": "own", "split": {"cols": 1, "rows": 1}}})).is_err());
        assert!(parse_displays_obj(&json!({"Acme A": {"mode": "own", "split": "2x1"}})).is_err());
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
