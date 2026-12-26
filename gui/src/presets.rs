//! Local wallpaper option presets: save, load, delete, and JSON/Base64 share.
//!
//! Presets live under `<config_dir>/presets/<wallpaper_id>/<name>.json` as
//! `{"name": ..., "wallpaper": ..., "properties": { ... }}`. Share/import matches
//! Wallpaper Engine's Share Preset modal (`BrowseWallpaperSharePresetModalCtrl`):
//! pretty-printed JSON objects, standard padded Base64 over UTF-8 JSON, and
//! stripping `cmd:`, `file:`, `directory:`, and `web:` shortcut values.

use crate::model;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Maximum UTF-8 byte length of a preset or wallpaper id file stem.
pub const MAX_NAME_BYTES: usize = 200;

/// Maximum UTF-8 byte length of preset JSON payloads (saved, pasted, or decoded).
pub const MAX_IMPORT_BYTES: usize = 256 * 1024;

/// Maximum Base64 byte length capable of encoding [`MAX_IMPORT_BYTES`].
pub const MAX_BASE64_BYTES: usize = MAX_IMPORT_BYTES.div_ceil(3) * 4;

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

#[derive(Clone, Debug, PartialEq)]
pub struct LocalPreset {
    pub name: String,
    pub wallpaper: String,
    pub properties: Map<String, Value>,
}

pub fn presets_dir() -> PathBuf {
    model::config_dir().join("presets")
}

/// Validates a plain preset name or wallpaper id used as a single path component.
pub fn valid_preset_name(name: &str) -> bool {
    !name.is_empty() && name == name.trim() && name.len() <= MAX_NAME_BYTES && model::valid_name(name)
}

fn preset_path(dir: &Path, wallpaper_id: &str, name: &str) -> Result<PathBuf, String> {
    if !valid_preset_name(wallpaper_id) {
        return Err(format!("{wallpaper_id:?} is not a valid wallpaper id."));
    }
    if !valid_preset_name(name) {
        return Err(format!("{name:?} cannot be a preset name."));
    }
    Ok(dir.join(wallpaper_id).join(format!("{name}.json")))
}

/// Returns only the options that differ from each property's default value.
pub fn current_overrides_map(props: &[model::Prop], values: &HashMap<String, Value>) -> Map<String, Value> {
    model::overrides(props, values).as_object().cloned().unwrap_or_default()
}

static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn write_bytes_atomic_nofollow(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent directory"))?;
    std::fs::create_dir_all(parent)?;
    let pid = std::process::id();
    let seq = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = parent.join(format!(".preset-{pid}-{seq}.tmp"));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let res = file.write_all(bytes).and_then(|()| file.sync_all()).and_then(|()| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Saves (or overwrites) a named local preset for `wallpaper_id`.
pub fn save_preset(dir: &Path, wallpaper_id: &str, name: &str, properties: &Map<String, Value>) -> Result<LocalPreset, String> {
    let name = name.trim();
    let path = preset_path(dir, wallpaper_id, name)?;
    let doc = json!({
        "name": name,
        "wallpaper": wallpaper_id,
        "properties": Value::Object(properties.clone()),
    });
    let encoded = serde_json::to_string_pretty(&doc).map_err(|e| format!("cannot encode preset: {e}"))?;
    if encoded.len() > MAX_IMPORT_BYTES {
        return Err(format!("Preset data is too large (max {} KB).", MAX_IMPORT_BYTES / 1024));
    }
    write_bytes_atomic_nofollow(&path, encoded.as_bytes()).map_err(|e| format!("cannot save {}: {e}", path.display()))?;
    Ok(LocalPreset {
        name: name.to_string(),
        wallpaper: wallpaper_id.to_string(),
        properties: properties.clone(),
    })
}

fn parse_preset_file(path: &Path, wallpaper_id: &str, name: &str) -> Result<LocalPreset, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if meta.len() > MAX_IMPORT_BYTES as u64 {
        return Err(format!("Preset file is too large (max {} KB).", MAX_IMPORT_BYTES / 1024));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let body = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let value: Value = serde_json::from_slice(body).map_err(|e| format!("Invalid preset file: {e}"))?;
    let properties = value
        .as_object()
        .and_then(|obj| obj.get("properties"))
        .and_then(Value::as_object)
        .ok_or_else(|| "Invalid preset file: missing properties object.".to_string())?
        .clone();
    Ok(LocalPreset {
        name: name.to_string(),
        wallpaper: wallpaper_id.to_string(),
        properties,
    })
}

/// Lists saved presets for a single wallpaper id, sorted by name.
pub fn list_presets(dir: &Path, wallpaper_id: &str) -> Vec<LocalPreset> {
    if !valid_preset_name(wallpaper_id) {
        return vec![];
    }
    let Ok(entries) = std::fs::read_dir(dir.join(wallpaper_id)) else {
        return vec![];
    };
    let mut out: Vec<LocalPreset> = entries
        .filter_map(|e| {
            let entry = e.ok()?;
            let file_name = entry.file_name();
            let name = file_name.to_str()?.strip_suffix(".json")?;
            if !valid_preset_name(name) || !entry.file_type().ok()?.is_file() {
                return None;
            }
            parse_preset_file(&entry.path(), wallpaper_id, name).ok()
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Lists saved presets across all wallpapers, sorted by wallpaper id then name.
pub fn list_all_presets(dir: &Path) -> Vec<LocalPreset> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut out = vec![];
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let file_name = entry.file_name();
        let Some(wallpaper_id) = file_name.to_str().filter(|id| valid_preset_name(id)) else {
            continue;
        };
        out.extend(list_presets(dir, wallpaper_id));
    }
    out.sort_by(|a, b| a.wallpaper.cmp(&b.wallpaper).then_with(|| a.name.cmp(&b.name)));
    out
}

/// Loads a named preset from disk for `wallpaper_id`.
pub fn load_preset(dir: &Path, wallpaper_id: &str, name: &str) -> Result<LocalPreset, String> {
    let name = name.trim();
    let path = preset_path(dir, wallpaper_id, name)?;
    parse_preset_file(&path, wallpaper_id, name)
}

/// Deletes a named preset for `wallpaper_id`, removing its directory when empty.
pub fn delete_preset(dir: &Path, wallpaper_id: &str, name: &str) -> Result<(), String> {
    let name = name.trim();
    let path = preset_path(dir, wallpaper_id, name)?;
    std::fs::remove_file(&path).map_err(|e| format!("cannot delete preset {name:?}: {e}"))?;
    if let Some(parent) = path.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    Ok(())
}

/// Applies `preset` on top of `props`' defaults and writes the resulting overrides
/// to `path` (or removes `path` when all values match defaults).
pub fn apply_preset_to_file(path: &Path, props: &[model::Prop], preset: &Map<String, Value>) -> Result<HashMap<String, Value>, String> {
    let values = model::merged_values(props, &Value::Object(preset.clone()));
    let ov = model::overrides(props, &values);
    if ov.as_object().is_none_or(|m| m.is_empty()) {
        if let Err(e) = std::fs::remove_file(path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("cannot remove {}: {e}", path.display()));
        }
    } else {
        model::write_json(path, &ov).map_err(|e| format!("cannot save {}: {e}", path.display()))?;
    }
    Ok(values)
}

/// Removes Wallpaper Engine user-shortcut values (`cmd:`, `file:`, `directory:`, `web:`)
/// and rust-lwpe's local `_sound` path when sharing or importing presets.
pub fn strip_user_shortcuts(map: &mut Map<String, Value>) {
    map.retain(|k, v| {
        k != "_sound"
            && !v.as_str().is_some_and(|s| {
                s.starts_with("cmd:") || s.starts_with("file:") || s.starts_with("directory:") || s.starts_with("web:")
            })
    });
}

/// Formats preset properties as pretty-printed JSON with user-shortcut values removed.
pub fn format_preset_json(properties: &Map<String, Value>) -> Result<String, String> {
    let mut clean = properties.clone();
    strip_user_shortcuts(&mut clean);
    let out = serde_json::to_string_pretty(&Value::Object(clean)).map_err(|e| format!("cannot format preset JSON: {e}"))?;
    if out.len() > MAX_IMPORT_BYTES {
        return Err(format!("Preset data is too large (max {} KB).", MAX_IMPORT_BYTES / 1024));
    }
    Ok(out)
}

/// Encodes `properties` as standard padded Base64 over the formatted UTF-8 JSON.
pub fn encode_preset_base64(properties: &Map<String, Value>) -> Result<String, String> {
    Ok(encode_base64(format_preset_json(properties)?.as_bytes()))
}

/// Standard RFC 4648 Base64 encoding with `=` padding (matches browser `btoa` for ASCII JSON).
pub fn encode_base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 { B64_ALPHABET[((n >> 6) & 0x3f) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64_ALPHABET[(n & 0x3f) as usize] as char } else { '=' });
    }
    out
}

fn b64_val(b: u8) -> Option<u32> {
    match b {
        b'A'..=b'Z' => Some((b - b'A') as u32),
        b'a'..=b'z' => Some((b - b'a' + 26) as u32),
        b'0'..=b'9' => Some((b - b'0' + 52) as u32),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Strict RFC 4648 Base64 decoding (ignores ASCII whitespace, requires `=` padding and zero pad bits).
pub fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    if input.len() > MAX_BASE64_BYTES {
        return Err(format!("Preset data is too large (max {} KB).", MAX_IMPORT_BYTES / 1024));
    }
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        return Err("Base64 input is empty.".into());
    }
    if !cleaned.len().is_multiple_of(4) {
        return Err("Invalid Base64 length.".into());
    }
    let chunks = cleaned.chunks_exact(4);
    let total = chunks.len();
    let mut out = Vec::with_capacity(total * 3);
    for (i, c) in chunks.enumerate() {
        let last = i + 1 == total;
        if c[0] == b'=' || c[1] == b'=' || (c[2] == b'=' && c[3] != b'=') || (!last && (c[2] == b'=' || c[3] == b'=')) {
            return Err("Invalid Base64 padding.".into());
        }
        let v0 = b64_val(c[0]).ok_or_else(|| "Invalid Base64 character.".to_string())?;
        let v1 = b64_val(c[1]).ok_or_else(|| "Invalid Base64 character.".to_string())?;
        let v2 = if c[2] == b'=' { 0 } else { b64_val(c[2]).ok_or_else(|| "Invalid Base64 character.".to_string())? };
        let v3 = if c[3] == b'=' { 0 } else { b64_val(c[3]).ok_or_else(|| "Invalid Base64 character.".to_string())? };
        let n = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((n >> 16) & 0xff) as u8);
        if c[2] != b'=' {
            out.push(((n >> 8) & 0xff) as u8);
        } else if (v1 & 0x0f) != 0 {
            return Err("Invalid Base64 padding.".into());
        }
        if c[3] != b'=' {
            out.push((n & 0xff) as u8);
        } else if c[2] != b'=' && (v2 & 0x03) != 0 {
            return Err("Invalid Base64 padding.".into());
        }
    }
    Ok(out)
}

/// Parses raw preset JSON text into a property map, rejecting non-objects and oversized payloads.
pub fn parse_preset_json(input: &str) -> Result<Map<String, Value>, String> {
    if input.len() > MAX_IMPORT_BYTES {
        return Err(format!("Preset JSON is too large (max {} KB).", MAX_IMPORT_BYTES / 1024));
    }
    let trimmed = input.strip_prefix('\u{feff}').unwrap_or(input).trim();
    if trimmed.is_empty() {
        return Err("Preset JSON is empty.".into());
    }
    let value: Value = serde_json::from_str(trimmed).map_err(|e| format!("Invalid JSON: {e}"))?;
    let Value::Object(mut map) = value else {
        return Err("Preset JSON must be an object (like {\"key\": value}).".into());
    };
    strip_user_shortcuts(&mut map);
    Ok(map)
}

/// Decodes Base64 preset text and parses the contained JSON object.
pub fn parse_preset_base64(input: &str) -> Result<Map<String, Value>, String> {
    let bytes = decode_base64(input)?;
    if bytes.len() > MAX_IMPORT_BYTES {
        return Err(format!("Preset data is too large (max {} KB).", MAX_IMPORT_BYTES / 1024));
    }
    let text = String::from_utf8(bytes).map_err(|_| "Base64 data is not valid UTF-8.".to_string())?;
    parse_preset_json(&text)
}

/// Parses either raw JSON or Base64-encoded JSON preset data, matching WE's Share Preset modal.
pub fn parse_preset_import(input: &str) -> Result<Map<String, Value>, String> {
    if input.len() > MAX_BASE64_BYTES {
        return Err(format!("Preset data is too large (max {} KB).", MAX_IMPORT_BYTES / 1024));
    }
    let trimmed = input.strip_prefix('\u{feff}').unwrap_or(input).trim();
    if trimmed.is_empty() {
        return Err("Preset data is empty.".into());
    }
    if trimmed.starts_with('{') {
        return parse_preset_json(trimmed);
    }
    match decode_base64(trimmed) {
        Ok(bytes) => {
            if bytes.len() > MAX_IMPORT_BYTES {
                return Err(format!("Preset data is too large (max {} KB).", MAX_IMPORT_BYTES / 1024));
            }
            match String::from_utf8(bytes) {
                Ok(text) => parse_preset_json(&text),
                Err(_) => match parse_preset_json(trimmed) {
                    Ok(map) => Ok(map),
                    Err(json_err) if json_err.starts_with("Preset JSON must be an object") => Err(json_err),
                    Err(_) => Err("Base64 data is not valid UTF-8.".into()),
                },
            }
        }
        Err(b64_err) => match parse_preset_json(trimmed) {
            Ok(map) => Ok(map),
            Err(json_err) if json_err.starts_with("Preset JSON must be an object") || json_err.starts_with("Preset JSON is too large") => Err(json_err),
            Err(_) => Err(format!("Invalid preset data: {b64_err}")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Kind, Prop};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("rust_lwpe_presets_{name}_{}", std::process::id()));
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

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn save_overwrite_load_and_delete_local_preset() {
        let tmp = TempDir::new("crud");
        let first = map(json!({"_color": true, "_brightness": 30}));
        let saved = save_preset(&tmp.0, "111", "  Night  ", &first).unwrap();
        assert_eq!(saved.name, "Night");
        assert_eq!(saved.wallpaper, "111");
        assert_eq!(list_presets(&tmp.0, "111"), vec![saved.clone()]);

        let second = map(json!({"_scaling": "fit", "_bars": "edge"}));
        let overwritten = save_preset(&tmp.0, "111", "Night", &second).unwrap();
        assert_eq!(list_presets(&tmp.0, "111").len(), 1);
        assert_eq!(load_preset(&tmp.0, "111", "Night").unwrap(), overwritten);

        let file = tmp.0.join("111/Night.json");
        let raw = model::read_json(&file);
        assert_eq!(raw["name"], "Night");
        assert_eq!(raw["wallpaper"], "111");
        assert_eq!(raw["properties"], Value::Object(second));

        delete_preset(&tmp.0, "111", "Night").unwrap();
        assert!(list_presets(&tmp.0, "111").is_empty());
        assert!(!tmp.0.join("111").exists(), "empty wallpaper folder removed");
        assert!(delete_preset(&tmp.0, "111", "Night").is_err());
    }

    #[test]
    fn rejects_invalid_preset_names_and_wallpaper_ids() {
        let tmp = TempDir::new("invalid_names");
        let props = map(json!({"_flip": true}));
        let too_long = "a".repeat(MAX_NAME_BYTES + 1);
        let bad_names = [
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
            "bad\tname",
            too_long.as_str(),
        ];
        for bad in bad_names {
            assert!(!valid_preset_name(bad), "expected invalid: {bad:?}");
            assert!(save_preset(&tmp.0, "111", bad, &props).is_err(), "save should reject {bad:?}");
            assert!(load_preset(&tmp.0, "111", bad).is_err(), "load should reject {bad:?}");
            assert!(delete_preset(&tmp.0, "111", bad).is_err(), "delete should reject {bad:?}");
        }
        assert!(save_preset(&tmp.0, "../escape", "ok", &props).is_err());
        assert!(save_preset(&tmp.0, "111/222", "ok", &props).is_err());
        assert!(list_presets(&tmp.0, "../escape").is_empty());
        assert!(valid_preset_name("Night look 2"));
        assert!(valid_preset_name("Sunset..."));
        assert!(!valid_preset_name("  untrimmed  "));
    }

    #[test]
    fn filters_presets_by_wallpaper_id_and_lists_all() {
        let tmp = TempDir::new("filter");
        save_preset(&tmp.0, "200", "Warm", &map(json!({"_filter": "lutx32_amber"}))).unwrap();
        save_preset(&tmp.0, "100", "Zebra", &map(json!({"_flip": true}))).unwrap();
        save_preset(&tmp.0, "100", "Alpha", &map(json!({"_color": true}))).unwrap();
        std::fs::write(tmp.0.join("100/bad.json"), "not json").unwrap();
        std::fs::write(tmp.0.join("100/wrong.json"), r#"{"properties":[1,2]}"#).unwrap();
        std::fs::write(tmp.0.join("100/tmp.json.tmp"), r#"{"properties":{}}"#).unwrap();

        let only_100: Vec<String> = list_presets(&tmp.0, "100").into_iter().map(|p| p.name).collect();
        assert_eq!(only_100, ["Alpha", "Zebra"]);

        let all: Vec<(String, String)> = list_all_presets(&tmp.0).into_iter().map(|p| (p.wallpaper, p.name)).collect();
        assert_eq!(all, [("100".to_string(), "Alpha".to_string()), ("100".to_string(), "Zebra".to_string()), ("200".to_string(), "Warm".to_string())]);
        assert!(list_presets(&tmp.0, "999").is_empty());
        assert!(load_preset(&tmp.0, "100", "bad").is_err());
        assert!(load_preset(&tmp.0, "100", "wrong").is_err());
    }

    #[test]
    fn apply_preset_writes_overrides_and_removes_file_on_defaults() {
        let tmp = TempDir::new("apply");
        let path = tmp.0.join("wallpapers/42.json");
        let props = vec![
            Prop { key: "speed".into(), label: "Speed".into(), kind: Kind::Slider { min: 0.0, max: 5.0, step: 1.0 }, default: json!(1), condition: None },
            Prop { key: "_flip".into(), label: "Flip".into(), kind: Kind::Bool, default: json!(false), condition: None },
        ];
        let preset = map(json!({"speed": 3, "_flip": false, "unknown_key": "ignored"}));
        let applied = apply_preset_to_file(&path, &props, &preset).unwrap();
        assert_eq!(applied["speed"], json!(3));
        assert_eq!(applied["_flip"], json!(false));
        assert_eq!(model::read_json(&path), json!({"speed": 3}));

        // Loading an empty preset resets saved overrides back to defaults and deletes the file.
        let reset = apply_preset_to_file(&path, &props, &Map::new()).unwrap();
        assert_eq!(reset["speed"], json!(1));
        assert!(!path.exists());
    }

    #[test]
    fn base64_matches_rfc4648_vectors_and_rejects_invalid_input() {
        for (plain, b64) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
            ("{}", "e30="),
        ] {
            assert_eq!(encode_base64(plain.as_bytes()), b64);
            if !b64.is_empty() {
                assert_eq!(decode_base64(b64).unwrap(), plain.as_bytes());
            }
        }
        assert_eq!(decode_base64("  Zm9v\nYmFy  ").unwrap(), b"foobar");
        for bad in ["", "   ", "abc", "ab!=", "===A", "Zm==Zm9v", "Zg=a", "Zh==", "Zm9="] {
            assert!(decode_base64(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn json_and_base64_preset_round_trip_and_strip_user_shortcuts() {
        let props = map(json!({
            "title": "Café",
            "_color": true,
            "_brightness": 65,
            "_sound": "/home/user/music.mp3",
            "run": "cmd:calc.exe",
            "pic": "file:C:/a.png",
            "dir": "directory:C:/pics",
            "url": "web:https://example.com",
        }));
        let formatted = format_preset_json(&props).unwrap();
        let b64 = encode_preset_base64(&props).unwrap();
        let from_json = parse_preset_json(&formatted).unwrap();
        let from_b64 = parse_preset_base64(&b64).unwrap();
        let auto_json = parse_preset_import(&formatted).unwrap();
        let auto_b64 = parse_preset_import(&format!("\n{b64}\n")).unwrap();
        let expected = map(json!({"title": "Café", "_color": true, "_brightness": 65}));
        assert_eq!(from_json, expected);
        assert_eq!(from_b64, expected);
        assert_eq!(auto_json, expected);
        assert_eq!(auto_b64, expected);

        let with_bom = format!("\u{feff}{formatted}");
        assert_eq!(parse_preset_import(&with_bom).unwrap(), expected);
        let bom_b64 = encode_base64(with_bom.as_bytes());
        assert_eq!(parse_preset_import(&bom_b64).unwrap(), expected);
    }

    #[test]
    fn rejects_malformed_non_object_and_oversized_imports() {
        for bad in ["", "   ", "{bad", "[1,2,3]", "\"hello\"", "1234", "true", "null", "not-base64!"] {
            assert!(parse_preset_import(bad).is_err(), "import should reject {bad:?}");
        }
        assert!(parse_preset_json("[1,2]").is_err());
        assert!(parse_preset_json("42").is_err());
        assert!(parse_preset_json("{unclosed").is_err());
        assert!(parse_preset_base64("YWJj").is_err()); // "abc"
        assert!(parse_preset_base64("WzEsMl0=").is_err()); // "[1,2]"
        assert!(parse_preset_base64("abcd").is_err()); // invalid UTF-8
        assert!(parse_preset_base64("e30=!!").is_err());

        let big_json = format!(r#"{{"k":"{}"}}"#, "x".repeat(MAX_IMPORT_BYTES));
        assert!(big_json.len() > MAX_IMPORT_BYTES);
        assert!(parse_preset_json(&big_json).is_err());
        assert!(parse_preset_import(&big_json).is_err());

        let big_b64 = encode_base64(big_json.as_bytes());
        assert!(parse_preset_base64(&big_b64).is_err());
        assert!(parse_preset_import(&big_b64).is_err());

        let huge_ws = " ".repeat(MAX_BASE64_BYTES + 1);
        assert!(decode_base64(&huge_ws).is_err());
        assert!(parse_preset_import(&huge_ws).is_err());

        // "1234" reports the non-object error rather than invalid UTF-8.
        let err_1234 = parse_preset_import("1234").unwrap_err();
        assert!(err_1234.contains("object"), "unexpected error: {err_1234}");
    }

    #[test]
    fn save_preset_checks_pretty_size_and_ignores_tmp_symlink() {
        let tmp = TempDir::new("pretty-size");
        let many: Map<String, Value> = (0..18_000).map(|i| (format!("k{i:05}"), json!(1))).collect();
        let compact = serde_json::to_vec(&json!({ "name": "Big", "wallpaper": "1", "properties": many })).unwrap();
        let pretty = serde_json::to_string_pretty(&json!({ "name": "Big", "wallpaper": "1", "properties": many })).unwrap();
        assert!(compact.len() < MAX_IMPORT_BYTES && pretty.len() > MAX_IMPORT_BYTES);
        assert!(save_preset(&tmp.0, "1", "Big", &many).is_err());

        #[cfg(unix)]
        {
            let target = tmp.0.join("victim.txt");
            std::fs::write(&target, "untouched").unwrap();
            let dir_1 = tmp.0.join("1");
            std::fs::create_dir_all(&dir_1).unwrap();
            std::os::unix::fs::symlink(&target, dir_1.join("Safe.json.tmp")).unwrap();
            save_preset(&tmp.0, "1", "Safe", &map(json!({"_flip": true}))).unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
        }
    }
}
