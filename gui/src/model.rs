use crate::split::{self, Direction, Edit, Renumber, Side, Split, Target};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub supported: bool,
    pub path: PathBuf,
    pub sound: bool,
    pub mouse: bool,
    pub particles: bool,
    pub audio: bool,
    pub aspect: Option<f64>,
    pub align: bool,
}

pub fn parse_items(json: &str) -> Vec<Item> {
    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(json) else {
        return vec![];
    };
    arr.iter()
        .filter_map(|v| {
            let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let id = s("id");
            (!id.is_empty()).then(|| Item {
                title: if s("title").is_empty() { id.clone() } else { s("title") },
                id,
                kind: s("type"),
                supported: v.get("supported").and_then(Value::as_bool).unwrap_or(false),
                path: PathBuf::from(s("path")),
                sound: v.get("sound").and_then(Value::as_bool).unwrap_or(true),
                mouse: v.get("mouse").and_then(Value::as_bool).unwrap_or(true),
                particles: v.get("particles").and_then(Value::as_bool).unwrap_or(false),
                audio: v.get("audio").and_then(Value::as_bool).unwrap_or(false),
                aspect: v.get("aspect").and_then(Value::as_f64),
                align: v.get("align").and_then(Value::as_bool).unwrap_or(true),
            })
        })
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScreenStatus {
    pub name: String,
    pub key: String,
    pub physical_name: String,
    pub physical_key: String,
    pub split: Option<Split>,
    pub region: Option<usize>,
    pub mode: String,
    pub of: String,
    pub anchor: String,
    pub playing: Option<String>,
    pub size: Option<[f64; 2]>,
    pub playlist: Option<String>,
    pub muted: bool,
    pub screen_muted: bool,
    pub flip: bool,
    pub hdr: bool,
    pub hdr_supported: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub running: bool,
    pub playing: Option<String>,
    pub rss_kb: u64,
    pub layer: String,
    pub hdr_supported: bool,
    pub screen: Option<[f64; 2]>,
    pub screens: Vec<ScreenStatus>,
}

fn size(v: Option<&Value>) -> Option<[f64; 2]> {
    v.and_then(|s| Some([s.get(0)?.as_f64()?, s.get(1)?.as_f64()?])).filter(|[w, h]| *w > 0.0 && *h > 0.0)
}

impl Status {
    /// Screens that show their own wallpaper (the ones Play on can pick).
    pub fn own_screens(&self) -> Vec<&str> {
        self.screens.iter().filter(|s| s.anchor == s.name).map(|s| s.name.as_str()).collect()
    }

    pub fn own_playing(&self, id: &str) -> Vec<&str> {
        self.screens.iter().filter(|s| s.anchor == s.name && s.playing.as_deref() == Some(id)).map(|s| s.name.as_str()).collect()
    }

    pub fn own_following(&self, playlist: &str) -> Vec<&str> {
        self.screens.iter().filter(|s| s.anchor == s.name && s.playlist.as_deref() == Some(playlist)).map(|s| s.name.as_str()).collect()
    }

    pub fn plays(&self, id: &str) -> bool {
        self.playing.as_deref() == Some(id) || self.screens.iter().any(|s| s.playing.as_deref() == Some(id))
    }

    pub fn size_of(&self, screen: Option<&str>) -> Option<[f64; 2]> {
        screen.and_then(|n| self.screens.iter().find(|s| s.name == n)).map_or(self.screen, |s| s.size)
    }
}

pub const FLIP_LIMITATION_MSG: &str = "At least one display must be the source display and cannot be flipped.";

/// A screen's mode and the monitor it follows: as edited in settings, else as the daemon reports it.
pub fn display_mode(displays: &Value, s: &ScreenStatus) -> (String, String) {
    let saved = &displays[&s.key];
    let mode = saved["mode"].as_str().unwrap_or(&s.mode).to_string();
    let of = saved["of"].as_str().unwrap_or(&s.of).to_string();
    (mode, of)
}

pub fn display_flip(displays: &Value, s: &ScreenStatus) -> bool {
    let (mode, _) = display_mode(displays, s);
    if mode != "duplicate" {
        return false;
    }
    displays.get(&s.key).and_then(|e| e.get("flip")).and_then(Value::as_bool).unwrap_or(s.flip)
}

pub fn display_muted(displays: &Value, s: &ScreenStatus) -> bool {
    displays.get(&s.key).and_then(|e| e.get("muted")).and_then(Value::as_bool).unwrap_or(s.screen_muted)
}

pub fn can_flip_display(mode: &str) -> Result<(), &'static str> {
    if mode == "own" {
        Err(FLIP_LIMITATION_MSG)
    } else if mode != "duplicate" {
        Err("Only a duplicate (clone) display can be flipped.")
    } else {
        Ok(())
    }
}

/// How a monitor is split: as edited in settings, else as the daemon reports it.
pub fn display_split(displays: &Value, s: &ScreenStatus) -> Split {
    let (key, name) = (physical_key(s), physical_name(s));
    if let Some(split) = split::lookup_display_split(displays, key, name) {
        return split;
    }
    if displays.get(key).is_some() {
        Split::unsplit()
    } else {
        s.split.clone().unwrap_or_default()
    }
}

pub fn physical_key(s: &ScreenStatus) -> &str {
    if s.physical_key.is_empty() { &s.key } else { &s.physical_key }
}

pub fn physical_name(s: &ScreenStatus) -> &str {
    if s.physical_name.is_empty() { &s.name } else { &s.physical_name }
}

/// Connected twin physical monitor keys sharing the same plain key as `s` (in `screens` order).
pub fn twin_keys(screens: &[ScreenStatus], s: &ScreenStatus) -> Vec<String> {
    let (key, name) = (physical_key(s), physical_name(s));
    let Some(plain) = split::plain_key_of(key, name) else {
        return vec![key.to_string()];
    };
    let mut out: Vec<String> = Vec::new();
    for other in screens {
        let (ok, on) = (physical_key(other), physical_name(other));
        if split::plain_key_of(ok, on) == Some(plain) && !out.iter().any(|k| k == ok) {
            out.push(ok.to_string());
        }
    }
    if !out.iter().any(|k| k == key) {
        out.insert(0, key.to_string());
    }
    out
}

/// Edits the split of the monitor that `s` is on, and moves its regions' entries to their new numbers as the daemon does.
pub fn edit_display_split(displays: &mut Value, s: &ScreenStatus, screens: &[ScreenStatus], target: &Target, edit: &Edit) -> Result<(), String> {
    let (key, name, before) = (physical_key(s), physical_name(s), display_split(displays, s));
    let (split, moved) = before.edit(target, edit)?;
    if let Some(plain) = split::plain_key_of(key, name) {
        split::materialize_plain_displays(displays, plain, &twin_keys(screens, s));
    }
    let forms = split::lookup_key_forms(key, name);
    let follows = |i: usize| {
        forms
            .iter()
            .find_map(|f| {
                let e = displays.get(format!("{f}#{}", i + 1))?;
                let of = e.get("of").and_then(Value::as_str).map(str::to_string);
                match (e.get("mode").and_then(Value::as_str)?, of) {
                    ("own", _) => Some(None),
                    ("duplicate" | "extend", Some(of)) => Some(Some(of)),
                    _ => None,
                }
            })
            .flatten()
    };
    if let Some(r) = Renumber::new(key, name, &before, moved, follows) {
        r.displays(displays);
    }
    if !displays.is_object() {
        *displays = json!({});
    }
    split::clear_alias_splits(displays, key, name);
    let mut entry = displays.get(key).and_then(Value::as_object).cloned().unwrap_or_default();
    if !entry.contains_key("mode") {
        entry.insert("mode".into(), json!("own"));
    }
    if split.is_active() {
        entry.insert("split".into(), split.to_json());
    } else {
        entry.remove("split");
    }
    displays[key] = Value::Object(entry);
    Ok(())
}

/// One split line as the Displays settings list it.
#[derive(Clone, Debug, PartialEq)]
pub struct SplitLine {
    /// The sides that lead to it.
    pub path: Vec<usize>,
    pub direction: Direction,
    pub position: f64,
    /// The regions on its two sides, such as `#1` and `#2 to #4`.
    pub sides: [String; 2],
}

/// Every line of a split, each before the lines that divide its sides.
pub fn split_lines(split: &Split) -> Vec<SplitLine> {
    fn walk(side: &Side, path: &[usize], first: usize, out: &mut Vec<SplitLine>) {
        let Some(line) = side else { return };
        let starts = [first, first + split::count(&line.sides[0])];
        let sides = [0, 1].map(|i| match split::count(&line.sides[i]) {
            1 => format!("#{}", starts[i]),
            n => format!("#{} to #{}", starts[i], starts[i] + n - 1),
        });
        out.push(SplitLine { path: path.to_vec(), direction: line.direction, position: line.position, sides });
        for i in [0, 1] {
            walk(&line.sides[i], &[path, &[i]].concat(), starts[i], out);
        }
    }
    let mut out = Vec::new();
    walk(&split.lines(), &[], 1, &mut out);
    out
}

/// The size of the monitor that region `s` is on, from the part of it that the region takes.
pub fn monitor_size(s: &ScreenStatus) -> Option<[f64; 2]> {
    let (split, whole) = (s.split.clone().unwrap_or_default(), 1 << 14);
    let [_, _, w, h] = split.rect(s.region.unwrap_or(1).saturating_sub(1), [whole; 2]);
    s.size.map(|size| [size[0] * f64::from(whole) / f64::from(w), size[1] * f64::from(whole) / f64::from(h)])
}

fn write_display_entry(displays: &mut Value, key: &str, mode: &str, of: &str, flip: bool, muted: bool) {
    if !displays.is_object() {
        *displays = json!({});
    }
    let existing_split = displays.get(key).and_then(|e| e.get("split")).and_then(Split::from_json);
    let mut entry = Map::new();
    entry.insert("mode".into(), json!(mode));
    if mode != "own" {
        entry.insert("of".into(), json!(of));
        if mode == "duplicate" && flip {
            entry.insert("flip".into(), json!(true));
        }
    }
    if muted {
        entry.insert("muted".into(), json!(true));
    }
    if let Some(split) = existing_split {
        entry.insert("split".into(), split.to_json());
    }
    displays[key] = Value::Object(entry);
}

pub fn set_display(displays: &mut Value, key: &str, mode: &str, of: &str) {
    let muted = displays.get(key).and_then(|e| e.get("muted")).and_then(Value::as_bool).unwrap_or(false);
    let flip = mode == "duplicate" && displays.get(key).and_then(|e| e.get("flip")).and_then(Value::as_bool).unwrap_or(false);
    write_display_entry(displays, key, mode, of, flip, muted);
}

pub fn set_display_flip(displays: &mut Value, key: &str, mode: &str, of: &str, flip: bool) -> Result<(), &'static str> {
    can_flip_display(mode)?;
    let muted = displays.get(key).and_then(|e| e.get("muted")).and_then(Value::as_bool).unwrap_or(false);
    write_display_entry(displays, key, mode, of, flip, muted);
    Ok(())
}

pub fn set_display_muted(displays: &mut Value, key: &str, mode: &str, of: &str, muted: bool) {
    let flip = mode == "duplicate" && displays.get(key).and_then(|e| e.get("flip")).and_then(Value::as_bool).unwrap_or(false);
    write_display_entry(displays, key, mode, of, flip, muted);
}

pub fn parse_status(json: Option<&str>) -> Status {
    let Some(v) = json.and_then(|j| serde_json::from_str::<Value>(j).ok()).filter(|v| v.get("error").is_none()) else {
        return Status::default();
    };
    Status {
        running: true,
        playing: v.get("playing").and_then(Value::as_str).map(str::to_string),
        rss_kb: v.get("rss_kb").and_then(Value::as_u64).unwrap_or(0),
        layer: v.get("layer").and_then(Value::as_str).unwrap_or("").to_string(),
        hdr_supported: v.get("hdr_supported").and_then(Value::as_bool).unwrap_or(false),
        screen: size(v.get("screen")),
        screens: v
            .get("screens")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|s| {
                let text = |k: &str| s.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                let name = text("name");
                let key = text("key");
                let physical_name = s.get("physical_name").and_then(Value::as_str).filter(|v| !v.is_empty()).unwrap_or(&name).to_string();
                let physical_key = s.get("physical_key").and_then(Value::as_str).filter(|v| !v.is_empty()).unwrap_or(&key).to_string();
                ScreenStatus {
                    name,
                    key,
                    physical_name,
                    physical_key,
                    split: s.get("split").and_then(Split::from_json),
                    region: s.get("region").and_then(Value::as_u64).map(|n| n as usize),
                    mode: text("mode"),
                    of: text("of"),
                    anchor: text("anchor"),
                    playing: s.get("playing").and_then(Value::as_str).map(str::to_string),
                    size: size(s.get("size")),
                    playlist: s.get("playlist").and_then(Value::as_str).map(str::to_string),
                    muted: s.get("muted").and_then(Value::as_bool).unwrap_or(false),
                    screen_muted: s.get("screen_muted").and_then(Value::as_bool).unwrap_or(false),
                    flip: s.get("flip").and_then(Value::as_bool).unwrap_or(false),
                    hdr: s.get("hdr").and_then(Value::as_bool).unwrap_or(false),
                    hdr_supported: s.get("hdr_supported").and_then(Value::as_bool).unwrap_or(false),
                }
            })
            .collect(),
    }
}

pub fn playlists_dir() -> PathBuf {
    config_dir().join("playlists")
}

pub fn playlist_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().to_str()?.strip_suffix(".json").map(str::to_string))
        .collect();
    names.sort();
    names
}

/// The same rule the daemon applies: a plain file name.
pub fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && !name.starts_with('.') && !name.contains(['/', '\\']) && !name.chars().any(char::is_control)
}

/// Wallpaper Engine's playlist shape and defaults: change every 60 minutes, random order.
pub fn new_playlist(name: &str) -> Value {
    json!({"name": name, "settings": {"delay": 60, "mode": "timer", "order": "random"}, "items": []})
}

fn file_of(item: &Value) -> &str {
    item.as_str().or_else(|| item["file"].as_str()).unwrap_or("")
}

/// The Workshop id (folder name) of an entry's project.json path.
pub fn entry_id(item: &Value) -> String {
    let f = file_of(item).replace('\\', "/");
    let f = f.strip_suffix("/project.json").unwrap_or(&f);
    f.rsplit('/').next().unwrap_or(f).to_string()
}

/// Entries as objects (Wallpaper Engine also writes bare path strings); other keys stay.
fn items_mut(pl: &mut Value) -> &mut Vec<Value> {
    if !pl["items"].is_array() {
        pl["items"] = json!([]);
    }
    let items = pl["items"].as_array_mut().unwrap();
    for it in items.iter_mut().filter(|it| it.is_string()) {
        *it = json!({"file": it});
    }
    items
}

/// Time of day: the minute of the day each entry starts at.
pub fn starts(pl: &Value) -> Vec<u32> {
    let items = pl["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let n = items.len() as u32;
    (0..n).map(|i| if i == 0 { 0 } else { items[i as usize - 1]["daytimeend"].as_f64().map_or(i * 1440 / n, |e| (e * 1440.0).round() as u32) }).collect()
}

pub fn set_starts(pl: &mut Value, starts: &[u32]) {
    let items = items_mut(pl);
    let n = items.len();
    for (i, it) in items.iter_mut().enumerate() {
        match starts.get(i + 1).filter(|_| i + 1 < n) {
            Some(&m) => it["daytimeend"] = json!(m as f64 / 1440.0),
            None => _ = it.as_object_mut().map(|o| o.remove("daytimeend")),
        }
    }
}

/// Add a wallpaper folder; under Time of day it takes the second half of the last entry's span.
pub fn add_entry(pl: &mut Value, dir: &Path) {
    let mut st = starts(pl);
    st.push(st.last().map_or(0, |&l| (l + 1440) / 2 / 5 * 5));
    items_mut(pl).push(json!({"file": dir.join("project.json").display().to_string()}));
    set_starts(pl, &st);
}

/// Swap two entries; the time slots stay in place.
pub fn move_entry(pl: &mut Value, i: usize, j: usize) {
    let st = starts(pl);
    items_mut(pl).swap(i, j);
    set_starts(pl, &st);
}

pub fn remove_entry(pl: &mut Value, i: usize) {
    let mut st = starts(pl);
    st.remove(i);
    if let Some(f) = st.first_mut() {
        *f = 0;
    }
    items_mut(pl).remove(i);
    set_starts(pl, &st);
}

pub fn shapes_differ(aspect: Option<f64>, screen: Option<[f64; 2]>) -> bool {
    match (aspect, screen) {
        (Some(a), Some([w, h])) => (a - w / h).abs() > 0.001,
        _ => true,
    }
}

pub const MAX_APPLICATION_RULES: usize = 64;
pub const MAX_APPLICATION_RULE_APP_LEN: usize = 256;

/// Application rule conditions supported by the daemon (settings value and UI label).
pub const APP_CONDITIONS: [(&str, &str); 5] = [
    ("running", "Is running"),
    ("focused", "Is focused"),
    ("maximized", "Is maximized"),
    ("fullscreen", "Is fullscreen"),
    ("audio", "Is playing audio"),
];

/// Application rule actions (settings value and UI label). The `load*` ones need a `file`.
pub const APP_ACTIONS: [(&str, &str); 7] = [
    ("play", "Keep running"),
    ("mute", "Mute"),
    ("pause", "Pause"),
    ("stop", "Stop (free memory)"),
    ("loadwallpaper", "Load wallpaper"),
    ("loadplaylist", "Load playlist"),
    ("loadprofile", "Load profile"),
];

pub const MAX_APPLICATION_RULE_FILE_LEN: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplicationRule {
    pub app: String,
    pub condition: String,
    pub action: String,
    /// What a `load*` action loads: a wallpaper id or folder, a playlist or a profile. Unused by the others.
    pub file: String,
}

impl Default for ApplicationRule {
    fn default() -> Self {
        Self { app: String::new(), condition: "running".into(), action: "pause".into(), file: String::new() }
    }
}

pub fn sanitize_app_name(raw: &str) -> Option<String> {
    let s = raw.trim();
    (!s.is_empty() && s.len() <= MAX_APPLICATION_RULE_APP_LEN && !s.chars().any(char::is_control)).then(|| s.to_string())
}

/// The same check the daemon makes: whether `file` can be the target of the `load*` action `action`.
fn valid_rule_file(action: &str, file: &str) -> bool {
    !file.trim().is_empty()
        && file.len() <= MAX_APPLICATION_RULE_FILE_LEN
        && !file.chars().any(char::is_control)
        && match action {
            "loadplaylist" => valid_name(file),
            "loadprofile" => crate::profiles::valid_profile_name(file),
            _ => true,
        }
}

impl ApplicationRule {
    pub fn loads(&self) -> bool {
        self.action.starts_with("load")
    }

    /// The rule as it is saved, or None when the daemon would skip it.
    pub fn normalized(&self) -> Option<Self> {
        let app = sanitize_app_name(&self.app)?;
        let condition = APP_CONDITIONS.iter().find(|c| c.0 == self.condition.as_str())?.0.to_string();
        let action = APP_ACTIONS.iter().find(|a| a.0 == self.action.as_str())?.0.to_string();
        let file = if self.loads() { self.file.clone() } else { String::new() };
        (!self.loads() || valid_rule_file(&action, &file)).then_some(Self { app, condition, action, file })
    }

    pub fn to_json(&self) -> Option<Value> {
        let n = self.normalized()?;
        let mut rule = json!({ "app": n.app, "condition": n.condition, "action": n.action });
        if n.loads() {
            rule["file"] = n.file.into();
        }
        Some(rule)
    }
}

/// Normalize application rules: drop empty or invalid entries and cap list length.
pub fn normalize_application_rules(rules: &[ApplicationRule]) -> Vec<ApplicationRule> {
    rules.iter().filter_map(ApplicationRule::normalized).take(MAX_APPLICATION_RULES).collect()
}

pub fn parse_application_rules_json(v: Option<&Value>) -> Vec<ApplicationRule> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in arr {
        if out.len() >= MAX_APPLICATION_RULES {
            break;
        }
        let Some(obj) = entry.as_object() else { continue };
        let text = |key: &str| obj.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        let rule = ApplicationRule { app: text("app"), condition: text("condition"), action: text("action"), file: text("file") };
        out.extend(rule.normalized());
    }
    out
}

/// Wallpaper Engine's global hotkeys: settings value and its name for them.
pub const HOTKEY_ACTIONS: [(&str, &str); 7] = [
    ("pause", "Pause wallpapers"),
    ("stop", "Stop wallpapers"),
    ("mute", "Mute wallpapers"),
    ("recording", "Toggle audio recording"),
    ("next", "Next wallpaper"),
    ("browser", "Browse wallpapers"),
    ("settings", "Settings"),
];

/// Hotkeys that show one wallpaper, playlist or profile. Their id is `<value>:<target>`.
pub const HOTKEY_TARGETS: [(&str, &str); 3] = [("wallpaper", "Choose wallpaper"), ("playlist", "Choose playlist"), ("profile", "Choose profile")];

/// Most hotkeys the daemon uses.
pub const MAX_HOTKEYS: usize = 64;
pub const MAX_HOTKEY_TRIGGER_LEN: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hotkey {
    pub id: String,
    /// Its keys, such as `Ctrl+Alt+P`; while it is edited, whatever was typed.
    pub trigger: String,
}

/// The same check the daemon makes.
fn valid_hotkey_id(id: &str) -> bool {
    if HOTKEY_ACTIONS.iter().any(|a| a.0 == id) {
        return true;
    }
    match id.split_once(':') {
        Some(("wallpaper", id)) => !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit()),
        Some(("playlist" | "profile", name)) => crate::profiles::valid_profile_name(name),
        _ => false,
    }
}

/// The hotkeys as they are saved: the ones the daemon would use, each id and normalized trigger once.
pub fn normalize_hotkeys(hotkeys: &[Hotkey]) -> Vec<Hotkey> {
    let mut out: Vec<Hotkey> = Vec::new();
    for h in hotkeys {
        let Some(trigger) = crate::keys::global_trigger(&h.trigger) else { continue };
        if out.len() < MAX_HOTKEYS
            && valid_hotkey_id(&h.id)
            && !out.iter().any(|o| o.id == h.id || o.trigger == trigger)
        {
            out.push(Hotkey { id: h.id.clone(), trigger });
        }
    }
    out
}

pub fn parse_hotkeys_json(v: Option<&Value>) -> Vec<Hotkey> {
    let text = |h: &Value, key: &str| h.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let saved: Vec<Hotkey> = v.and_then(Value::as_array).into_iter().flatten().map(|h| Hotkey { id: text(h, "id"), trigger: text(h, "trigger") }).collect();
    normalize_hotkeys(&saved)
}

/// What keeps hotkey `i` from being saved or from working, or None.
pub fn hotkey_problem(hotkeys: &[Hotkey], i: usize) -> Option<&'static str> {
    let h = hotkeys.get(i)?;
    let custom = h.id.contains(':');
    if h.trigger.trim().is_empty() {
        return custom.then_some("Set its keys");
    }
    let Some(trigger) = crate::keys::global_trigger(&h.trigger) else { return Some("Needs a modifier and a key") };
    if !valid_hotkey_id(&h.id) {
        return Some("Choose a target");
    }
    let others = || hotkeys.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, o)| o);
    if others().any(|o| o.id == h.id) {
        return Some("Same target twice");
    }
    others().any(|o| crate::keys::global_trigger(&o.trigger).as_deref() == Some(trigger.as_str())).then_some("Same keys twice")
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub fix_for_kde: bool,
    pub override_wallpaper: bool,
    pub fps: f32,
    pub output: String,
    pub discrete_gpu: bool,
    pub pause_vram: bool,
    pub show_tray_icon: bool,
    pub wallpaper_engine: String,
    pub muted: bool,
    pub audio_output_device: Option<String>,
    pub playback: [String; 6],
    pub playback_screens: String,
    pub application_rules: Vec<ApplicationRule>,
    pub post_processing: String,
    pub resolution: String,
    pub msaa: String,
    pub shadows: String,
    pub pcss: bool,
    pub ssao: String,
    pub volumetrics: String,
    pub reflection: bool,
    pub process_priority: String,
    pub media_blocklist: Vec<String>,
    pub audio_input_device: String,
    pub audio_input_volume: f32,
    pub audio_input_threshold: f32,
    pub displays: Value,
    pub hotkeys: Vec<Hotkey>,
    /// The app's own keys; the daemon ignores them.
    pub keys: crate::keys::Keymap,
}

pub const MAX_MEDIA_BLOCKLIST_ENTRIES: usize = 128;
pub const MAX_MEDIA_BLOCKLIST_ENTRY_LEN: usize = 256;

/// Normalize untrusted media blocklist entries: trim, drop empty or overlong items,
/// deduplicate case-insensitively (keeping the first spelling), and cap the list length.
pub fn normalize_media_blocklist<'a>(entries: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in entries {
        if out.len() >= MAX_MEDIA_BLOCKLIST_ENTRIES {
            break;
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_MEDIA_BLOCKLIST_ENTRY_LEN {
            continue;
        }
        if seen.insert(trimmed.to_lowercase()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

pub fn parse_media_blocklist_json(v: Option<&Value>) -> Vec<String> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    normalize_media_blocklist(arr.iter().filter_map(Value::as_str))
}

pub fn parse_media_blocklist_text(text: &str) -> Vec<String> {
    normalize_media_blocklist(text.split(','))
}

pub const PLAYBACK_KEYS: [&str; 6] = ["playback_focused", "playback_maximized", "playback_fullscreen", "playback_audio", "playback_battery", "playback_sleep"];

/// Wallpaper Engine's Post-processing levels: settings value and name.
pub const POST_PROCESSING: [(&str, &str); 4] = [("disabled", "Disabled"), ("enabled", "Enabled"), ("ultra", "Ultra"), ("displayhdr", "Ultra")];

pub fn set_display_hdr(post_processing: &mut String, enabled: bool) {
    *post_processing = if enabled { "displayhdr" } else { "ultra" }.into();
}

pub fn display_hdr_status_hint(post_processing: &str, status: &Status) -> Option<&'static str> {
    if post_processing != "displayhdr" || !status.running {
        return None;
    }
    if status.hdr_supported && status.screens.iter().any(|s| s.hdr) {
        Some("Active on HDR output")
    } else {
        Some("Using Ultra SDR fallback")
    }
}

/// Wallpaper Engine's Texture resolution levels (`resolution` in `config.json`): settings value and name.
pub const TEXTURE_RESOLUTION: [(&str, &str); 3] = [("full", "High Quality"), ("half", "High Performance"), ("auto", "Automatic")];

/// Wallpaper Engine's Anti-aliasing levels (`msaa` in `config.json`): settings value and name.
pub const MSAA: [(&str, &str); 4] = [("none", "None"), ("x2", "MSAA x2"), ("x4", "MSAA x4"), ("x8", "MSAA x8")];

/// Wallpaper Engine's Shadows levels (`shadows` in `config.json`): settings value and name.
pub const SHADOW_QUALITY: [(&str, &str); 5] = [
    ("disabled", "Disabled"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("ultra", "Ultra"),
];

/// Wallpaper Engine's Volumetric lighting levels (`volumetrics` in `config.json`): settings value and name.
pub const VOLUMETRICS_QUALITY: [(&str, &str); 5] = [
    ("disabled", "Disabled"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("ultra", "Ultra"),
];

/// Wallpaper Engine's Ambient occlusion (SSAO) levels (`ssao` in `config.json`; omits `"low"`).
pub const SSAO_QUALITY: [(&str, &str); 4] = [
    ("disabled", "Disabled"),
    ("medium", "Medium"),
    ("high", "High"),
    ("ultra", "Ultra"),
];

/// Wallpaper Engine's `ui_settings_gfx_tooltip_warn_ssao` warning tooltip.
pub const SSAO_WARN_TOOLTIP: &str = "Adds ambient occlusion: subtle shading in corners and gaps that gives 3D scenes with lighting more depth. Powerful desktop graphics card recommended.";

/// Wallpaper Engine's Process priority levels (`processpriority` in `config.json`): settings value and name.
pub const PROCESS_PRIORITY: [(&str, &str); 2] = [("normal", "Normal"), ("belownormal", "Below normal")];

pub const MAX_AUDIO_OUTPUT_DEVICE_LEN: usize = 256;

/// Normalize a configured PulseAudio/PipeWire output sink name.
/// Returns `None` for empty strings, `"default"` (case-insensitive), leading `-`,
/// whitespace/control characters, or names longer than `MAX_AUDIO_OUTPUT_DEVICE_LEN`.
pub fn parse_audio_output_device(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty()
        || s.eq_ignore_ascii_case("default")
        || s.len() > MAX_AUDIO_OUTPUT_DEVICE_LEN
        || s.starts_with('-')
        || s.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    Some(s.to_string())
}

/// Parse `pactl list short sinks` output into unique, validated sink names in order.
pub fn parse_pactl_sinks(stdout: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let Some(name) = line.split('\t').nth(1) else { continue };
        let Some(valid) = parse_audio_output_device(name) else { continue };
        if !out.contains(&valid) {
            out.push(valid);
        }
    }
    out
}

/// Wallpaper Engine's Audio recording settings defaults and slider bounds (`config.json` and `scripts.js`).
pub const AUDIO_INPUT_DEFAULT_DEVICE: &str = "default";
pub const AUDIO_INPUT_DEFAULT_VOLUME: f32 = 50.0;
pub const AUDIO_INPUT_MAX_VOLUME: f32 = 200.0;
pub const AUDIO_INPUT_DEFAULT_THRESHOLD: f32 = 0.0;
pub const AUDIO_INPUT_MAX_THRESHOLD: f32 = 10.0;
const AUDIO_INPUT_MAX_DEVICE_LEN: usize = 256;

/// Validate a PulseAudio/PipeWire recording source name. Returns `"default"` for unset,
/// `"default"`, empty/whitespace, leading `'-'`, control chars, or implausibly long names.
pub fn sanitize_audio_input_device(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim) else {
        return AUDIO_INPUT_DEFAULT_DEVICE.to_string();
    };
    if s.is_empty()
        || s.eq_ignore_ascii_case(AUDIO_INPUT_DEFAULT_DEVICE)
        || s.starts_with('-')
        || s.len() > AUDIO_INPUT_MAX_DEVICE_LEN
        || s.chars().any(char::is_control)
    {
        AUDIO_INPUT_DEFAULT_DEVICE.to_string()
    } else {
        s.to_string()
    }
}

fn clamp_audio_param(v: Option<&Value>, max: f32, default: f32) -> f32 {
    v.and_then(Value::as_f64)
        .filter(|x| x.is_finite())
        .map_or(default, |x| x.clamp(0.0, f64::from(max)) as f32)
}

/// Parse unique, valid PulseAudio/PipeWire source names from `pactl list short sources`.
pub fn parse_pactl_sources(output: &str) -> Vec<String> {
    const MAX_SOURCES: usize = 256;
    let mut out = Vec::new();
    for line in output.lines() {
        if out.len() >= MAX_SOURCES {
            break;
        }
        let Some(raw) = line.split_whitespace().nth(1) else { continue };
        let name = sanitize_audio_input_device(Some(raw));
        if name != AUDIO_INPUT_DEFAULT_DEVICE && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

impl Default for Settings {
    fn default() -> Self {
        Self { fix_for_kde: false, override_wallpaper: true, fps: 30.0, output: String::new(), discrete_gpu: false, pause_vram: false, show_tray_icon: true, wallpaper_engine: String::new(), muted: true, audio_output_device: None, playback: ["play", "pause", "stop", "mute", "play", "stop"].map(String::from), playback_screens: "each".into(), application_rules: Vec::new(), post_processing: "enabled".into(), resolution: "full".into(), msaa: "none".into(), shadows: "medium".into(), pcss: false, ssao: "disabled".into(), volumetrics: "medium".into(), reflection: true, process_priority: "normal".into(), media_blocklist: Vec::new(), audio_input_device: AUDIO_INPUT_DEFAULT_DEVICE.into(), audio_input_volume: AUDIO_INPUT_DEFAULT_VOLUME, audio_input_threshold: AUDIO_INPUT_DEFAULT_THRESHOLD, displays: Value::Null, hotkeys: Vec::new(), keys: Default::default() }
    }
}

impl Settings {
    pub fn from_json(v: &Value) -> Self {
        let d = Self::default();
        Self {
            fix_for_kde: v.get("fix_for_kde").and_then(Value::as_bool).unwrap_or(d.fix_for_kde),
            override_wallpaper: v.get("override_wallpaper").and_then(Value::as_bool).unwrap_or(d.override_wallpaper),
            fps: v.get("fps").and_then(Value::as_f64).map(|x| x as f32).unwrap_or(d.fps),
            output: v.get("output").and_then(Value::as_str).unwrap_or("").to_string(),
            discrete_gpu: v.get("discrete_gpu").and_then(Value::as_bool).unwrap_or(d.discrete_gpu),
            pause_vram: v.get("pause_vram").and_then(Value::as_bool).unwrap_or(d.pause_vram),
            show_tray_icon: v.get("show_tray_icon").and_then(Value::as_bool).unwrap_or(d.show_tray_icon),
            wallpaper_engine: v.get("wallpaper_engine").and_then(Value::as_str).unwrap_or("").to_string(),
            muted: v.get("muted").and_then(Value::as_bool).unwrap_or(d.muted),
            audio_output_device: v.get("audio_output_device").and_then(Value::as_str).and_then(parse_audio_output_device),
            playback_screens: if v.get("playback_screens").and_then(Value::as_str) == Some("all") { "all".into() } else { d.playback_screens.clone() },
            application_rules: parse_application_rules_json(v.get("application_rules")),
            post_processing: v.get("post_processing").and_then(Value::as_str).filter(|p| POST_PROCESSING.iter().any(|l| l.0 == *p)).unwrap_or(&d.post_processing).to_string(),
            resolution: v.get("resolution").and_then(Value::as_str).filter(|r| TEXTURE_RESOLUTION.iter().any(|l| l.0 == *r)).unwrap_or(&d.resolution).to_string(),
            msaa: v.get("msaa").and_then(Value::as_str).filter(|m| MSAA.iter().any(|l| l.0 == *m)).unwrap_or(&d.msaa).to_string(),
            shadows: v.get("shadows").and_then(Value::as_str).filter(|s| SHADOW_QUALITY.iter().any(|l| l.0 == *s)).unwrap_or(&d.shadows).to_string(),
            pcss: v.get("pcss").and_then(Value::as_bool).unwrap_or(d.pcss),
            ssao: v.get("ssao").and_then(Value::as_str).filter(|s| SSAO_QUALITY.iter().any(|l| l.0 == *s)).unwrap_or(&d.ssao).to_string(),
            volumetrics: v.get("volumetrics").and_then(Value::as_str).filter(|s| VOLUMETRICS_QUALITY.iter().any(|l| l.0 == *s)).unwrap_or(&d.volumetrics).to_string(),
            reflection: v.get("reflection").and_then(Value::as_bool).unwrap_or(d.reflection),
            process_priority: v.get("process_priority").and_then(Value::as_str).filter(|p| PROCESS_PRIORITY.iter().any(|l| l.0 == *p)).unwrap_or(&d.process_priority).to_string(),
            media_blocklist: parse_media_blocklist_json(v.get("media_blocklist")),
            audio_input_device: sanitize_audio_input_device(v.get("audioinputdevice").and_then(Value::as_str)),
            audio_input_volume: clamp_audio_param(v.get("audioinputvolume"), AUDIO_INPUT_MAX_VOLUME, d.audio_input_volume),
            audio_input_threshold: clamp_audio_param(v.get("audioinputthreshold"), AUDIO_INPUT_MAX_THRESHOLD, d.audio_input_threshold),
            displays: v.get("displays").filter(|d| d.is_object()).cloned().unwrap_or(Value::Null),
            hotkeys: parse_hotkeys_json(v.get("hotkeys")),
            keys: crate::keys::Keymap::from_json(v.get("keys")),
            playback: {
                let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(true);
                let play = if flag("mute_fullscreen") { "mute" } else { "play" };
                let old = [
                    None,
                    None,
                    match v.get("fullscreen").and_then(Value::as_str) {
                        Some("play") => Some(play),
                        Some(m @ ("pause" | "stop")) => Some(m),
                        _ if v.get("pause_fullscreen") == Some(&Value::Bool(false)) => Some(play),
                        _ => None,
                    },
                    (!flag("auto_mute")).then_some("play"),
                    None,
                    None,
                ];
                std::array::from_fn(|i| {
                    let new = v.get(PLAYBACK_KEYS[i]).and_then(Value::as_str).filter(|m| ["play", "mute", "pause", "stop"].contains(m));
                    new.or(old[i]).map_or_else(|| d.playback[i].clone(), str::to_string)
                })
            },
        }
    }

    pub fn to_json(&self) -> Value {
        let out = self.output.trim();
        let we = self.wallpaper_engine.trim();
        json!({
            "fix_for_kde": self.fix_for_kde,
            "override_wallpaper": self.override_wallpaper,
            "fps": self.fps,
            "output": if out.is_empty() { Value::Null } else { Value::from(out) },
            "discrete_gpu": self.discrete_gpu,
            "pause_vram": self.pause_vram,
            "show_tray_icon": self.show_tray_icon,
            "wallpaper_engine": if we.is_empty() { Value::Null } else { Value::from(we) },
            "muted": self.muted,
            "audio_output_device": self.audio_output_device.as_deref().and_then(parse_audio_output_device).map_or(Value::Null, Value::from),
            "playback_focused": self.playback[0],
            "playback_maximized": self.playback[1],
            "playback_fullscreen": self.playback[2],
            "playback_audio": self.playback[3],
            "playback_battery": self.playback[4],
            "playback_sleep": self.playback[5],
            "playback_screens": self.playback_screens,
            "application_rules": self.application_rules.iter().filter_map(ApplicationRule::to_json).take(MAX_APPLICATION_RULES).collect::<Vec<_>>(),
            "post_processing": self.post_processing,
            "resolution": self.resolution,
            "msaa": self.msaa,
            "shadows": self.shadows,
            "pcss": self.pcss,
            "ssao": self.ssao,
            "volumetrics": self.volumetrics,
            "reflection": self.reflection,
            "process_priority": self.process_priority,
            "media_blocklist": normalize_media_blocklist(self.media_blocklist.iter().map(String::as_str)),
            "audioinputdevice": sanitize_audio_input_device(Some(&self.audio_input_device)),
            "audioinputvolume": clamp_audio_param(Some(&json!(self.audio_input_volume)), AUDIO_INPUT_MAX_VOLUME, AUDIO_INPUT_DEFAULT_VOLUME),
            "audioinputthreshold": (f64::from(clamp_audio_param(Some(&json!(self.audio_input_threshold)), AUDIO_INPUT_MAX_THRESHOLD, AUDIO_INPUT_DEFAULT_THRESHOLD)) * 100.0).round() / 100.0,
            "displays": self.displays,
            "hotkeys": normalize_hotkeys(&self.hotkeys).iter().map(|h| json!({ "id": h.id, "trigger": h.trigger })).collect::<Vec<_>>(),
            "keys": self.keys.to_json(),
        })
    }
}

/// Whether saving `new` over `saved` changes anything the daemon reads; the app's keys are not.
pub fn needs_restart(saved: &Settings, new: &Settings) -> bool {
    let left = Settings { keys: new.keys.clone(), application_rules: normalize_application_rules(&saved.application_rules), hotkeys: normalize_hotkeys(&saved.hotkeys), ..saved.clone() };
    let right = Settings { application_rules: normalize_application_rules(&new.application_rules), hotkeys: normalize_hotkeys(&new.hotkeys), ..new.clone() };
    left != right
}

pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"))
        .join("rust-lwpe")
}

pub fn is_wallpaper_engine_dir(dir: &Path) -> bool {
    dir.join("assets").is_dir()
}

pub fn read_json(path: &Path) -> Value {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&b)).ok())
        .unwrap_or(Value::Null)
}

pub fn write_json(path: &Path, v: &Value) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(v)?)?;
    std::fs::rename(tmp, path)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Bool,
    Slider { min: f64, max: f64, step: f64 },
    Color,
    Combo(Vec<(String, Value)>),
    Text,
    Label,
    /// Wallpaper Engine `fileType`: "image" (its default), "video" or "audio".
    File(String),
    Dir,
}

/// Picker filter like Wallpaper Engine's; upper case too because the file portal matches case-sensitively.
pub fn file_filter(file_type: &str) -> (&'static str, Vec<String>) {
    let (name, exts): (_, &[&str]) = match file_type {
        "video" => ("Videos", &["mp4", "webm", "mkv", "mov", "m4v", "avi"]),
        "audio" => ("Audio", &["mp3", "ogg", "opus", "wav", "flac", "m4a", "aac"]),
        _ => ("Images", &["png", "apng", "jpg", "jpeg", "gif", "webp", "bmp", "svg"]),
    };
    (name, exts.iter().flat_map(|e| [e.to_string(), e.to_uppercase()]).collect())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Prop {
    pub key: String,
    pub label: String,
    pub kind: Kind,
    pub default: Value,
    pub condition: Option<String>,
}

pub fn strip_html(text: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            '\u{fe0e}' | '\u{fe0f}' | '\u{200d}' => {}
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let out = [("&nbsp;", " "), ("&ensp;", " "), ("&emsp;", " "), ("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&amp;", "&")]
        .iter()
        .fold(out, |s, (from, to)| s.replace(from, to));
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn clean_label(text: &str, key: &str) -> String {
    let out = strip_html(text);
    let short = |s: &str| s.chars().count() <= 60;
    let base = match (out.is_empty(), short(&out), short(key)) {
        (false, true, _) | (false, false, false) => &out,
        (_, _, true) => key,
        _ => "",
    };
    let base = base.strip_prefix("ui_browse_properties_").or_else(|| base.strip_prefix("ui_")).unwrap_or(base);
    if base.contains(' ') || !base.contains('_') {
        return base.to_string();
    }
    let spaced = base.replace('_', " ");
    let mut cs = spaced.chars();
    cs.next().map(|c| c.to_uppercase().chain(cs).collect()).unwrap_or_default()
}

pub fn parse_props(project: &Value) -> Vec<Prop> {
    let general = project.get("general");
    let Some(map) = general.and_then(|g| g.get("properties")).and_then(Value::as_object) else {
        return vec![];
    };
    let loc = general.and_then(|g| g.get("localization")).and_then(|l| l.get("en-us"));
    let tr = |s: &str| loc.and_then(|l| l.get(s)).and_then(Value::as_str).unwrap_or(s).to_string();
    let mut props: Vec<(i64, Prop)> = map
        .iter()
        .filter_map(|(key, p)| {
            let num = |k: &str, d: f64| p.get(k).and_then(Value::as_f64).unwrap_or(d);
            let text = tr(p.get("text").and_then(Value::as_str).unwrap_or(""));
            let kind = match p.get("type").and_then(Value::as_str)? {
                "bool" => Kind::Bool,
                "color" => Kind::Color,
                "textinput" => Kind::Text,
                "text" => Kind::Label,
                "file" => Kind::File(p.get("fileType").and_then(Value::as_str).unwrap_or("image").to_string()),
                "directory" => Kind::Dir,
                "slider" => {
                    let fraction = p.get("fraction").and_then(Value::as_bool).unwrap_or(false);
                    let step = num("step", 0.0);
                    Kind::Slider { min: num("min", 0.0), max: num("max", 100.0), step: if fraction { step } else { step.max(1.0) } }
                }
                "combo" => Kind::Combo(
                    p.get("options")?
                        .as_array()?
                        .iter()
                        .filter_map(|o| Some((strip_html(&tr(o.get("label")?.as_str()?)), o.get("value")?.clone())))
                        .collect(),
                ),
                _ => return None,
            };
            let label = if kind == Kind::Label { strip_html(&text) } else { clean_label(&text, key) };
            if label.is_empty() {
                return None;
            }
            let default = match &kind {
                Kind::Label | Kind::File(_) | Kind::Dir => p.get("value").cloned().unwrap_or_else(|| "".into()),
                _ => p.get("value")?.clone(),
            };
            let condition = p.get("condition").and_then(Value::as_str).map(str::to_string);
            Some((p.get("order").and_then(Value::as_i64).unwrap_or(0), Prop { key: key.clone(), label, kind, default, condition }))
        })
        .collect();
    props.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.key.cmp(&b.1.key)));
    props.into_iter().map(|(_, p)| p).collect()
}

pub fn wallpaper_props(dir: &Path) -> Vec<Prop> {
    let proj = read_json(&dir.join("project.json"));
    let Some((dep, preset)) = proj.get("dependency").and_then(Value::as_str).zip(proj.get("preset").and_then(Value::as_object)) else {
        return parse_props(&proj);
    };
    let mut props = parse_props(&read_json(&dir.with_file_name(dep).join("project.json")));
    for p in &mut props {
        if let Some(v) = preset.get(&p.key).filter(|v| !v.is_null()) {
            p.default = v.clone();
        }
    }
    props
}

const LUT_FILTERS: [(&str, &str); 25] = [
    ("Amber", "lutx32_amber"), ("Autumn", "lutx32_sandyskyd"), ("Beach", "lutx32_beach"), ("Blueshift", "lutx32_backsea"),
    ("Color Boost", "lutx32_coloration"), ("Daisy", "lutx32_daisy"), ("Desert", "desert_4"), ("Moon Light", "lutx32_bluenavy"),
    ("Emerald", "lutx32_emeraldd"), ("Honey", "lutx32_honeyb"), ("Late Night", "80s_post-apocalyptic_action"), ("Midday Sun", "desperado"),
    ("Overcast", "lutx32_ferne"), ("Retro Handheld", "gamebob_2"), ("Color Crush", "tower"), ("Sepia Modern", "lutx32_slate"),
    ("Shadow Boost", "simple_film"), ("Studio Lighting", "lutx32_studio"), ("Sunrise", "lutx32_dusk"), ("Sunset", "setting_sun"),
    ("Toxic Green", "aliens_2"), ("Vibrant Contrast", "k23_b"), ("Wasteland", "sharp_wasteland"), ("Western", "lutx32_westernf"),
    ("Vibrant Darkness", "lutx32_adventure"),
];

pub fn layout_props(kind: &str, sound: bool, mouse: bool, particles: bool, audio: bool, position: bool, align: bool) -> Vec<Prop> {
    let combo = |opts: &[(&str, &str)]| Kind::Combo(opts.iter().map(|(l, v)| (l.to_string(), Value::from(*v))).collect());
    let prop = |key: &str, label: &str, kind: Kind, default: Value, cond: Option<&str>| Prop { key: key.into(), label: label.into(), kind, default, condition: cond.map(Into::into) };
    let slider = |key: &str, label: &str, max: f64, default: i32, cond: &str| prop(key, label, Kind::Slider { min: 0.0, max, step: 1.0 }, default.into(), Some(cond));
    let image = kind != "web";
    let mut props = vec![];
    if image && align {
        props.extend([
            prop("_scaling", "Scaling", combo(&[("Fill (crop)", "fill"), ("Fit (bars)", "fit"), ("Stretch", "stretch"), ("Center", "center"), ("Free", "free")]), "fill".into(), None),
            prop("_bars", "Bars", combo(&[("Black", "black"), ("Edge pixels", "edge")]), "black".into(), Some("_scaling == 'fit'")),
            slider("_x", "X", 100.0, 50, "_scaling == 'center' || _scaling == 'free'"),
            slider("_y", "Y", 100.0, 50, "_scaling == 'center' || _scaling == 'free'"),
            slider("_zoom", "Zoom", 200.0, 100, "_scaling == 'free'"),
        ]);
        props.extend(position.then(|| slider("_position", "Position", 100.0, 50, "_scaling == 'fill' || _scaling == 'fit'")));
    }
    props.extend((kind == "scene" && mouse).then(|| prop("_mouse", "Mouse", Kind::Bool, true.into(), None)));
    props.extend((kind == "scene" && particles).then(|| prop("_particles", "Particles", Kind::Bool, true.into(), None)));
    props.extend((kind == "scene" && audio).then(|| prop("_audio", "Audio reactive", Kind::Bool, true.into(), None)));
    props.push(prop("_sound", "Custom sound", Kind::File("audio".into()), "".into(), None));
    props.push(prop("_volume", "Volume", Kind::Slider { min: 0.0, max: 100.0, step: 1.0 }, 50.into(), (!sound).then_some("_sound != ''")));
    props.extend((kind == "scene" || kind == "video").then(|| prop("_rate", "Playback rate", Kind::Slider { min: 10.0, max: 200.0, step: 1.0 }, 100.into(), None)));
    props.push(prop("_flip", "Flip", Kind::Bool, false.into(), None));
    props.push(prop("_color", "Color", Kind::Bool, false.into(), None));
    for (key, label) in [("_brightness", "Brightness"), ("_contrast", "Contrast"), ("_saturation", "Saturation"), ("_hue", "Hue")] {
        props.push(slider(key, label, 100.0, 50, "_color == true"));
    }
    if image {
        let filters = std::iter::once(("None".to_string(), Value::from(""))).chain(LUT_FILTERS.iter().enumerate().map(|(i, (l, v))| (format!("{} {l}", i + 1), Value::from(*v))));
        props.push(prop("_filter", "Image filter", Kind::Combo(filters.collect()), "".into(), None));
        props.push(slider("_filter_amount", "Filter strength", 100.0, 100, "_filter != ''"));
    }
    props
}

pub fn condition_holds(cond: &str, values: &HashMap<String, Value>) -> bool {
    let mut toks = vec![];
    let mut rest = cond.trim_start();
    while let Some(c) = rest.chars().next() {
        let len = if c == '\'' || c == '"' {
            rest[1..].find(c).map_or(rest.len(), |i| i + 2)
        } else if c.is_alphanumeric() || c == '_' || c == '.' {
            rest.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.')).unwrap_or(rest.len())
        } else {
            ["===", "!==", "==", "!=", "&&", "||"].iter().find(|op| rest.starts_with(*op)).map_or(c.len_utf8(), |op| op.len())
        };
        toks.push(&rest[..len]);
        rest = rest[len..].trim_start();
    }
    let mut c = Cond { toks, i: 0, values };
    match c.or() {
        Some(v) if c.i == c.toks.len() => truthy(&v),
        _ => true,
    }
}

struct Cond<'a> {
    toks: Vec<&'a str>,
    i: usize,
    values: &'a HashMap<String, Value>,
}

impl Cond<'_> {
    fn eat(&mut self, ops: &[&str]) -> Option<String> {
        let t = self.toks.get(self.i).filter(|t| ops.contains(t))?.to_string();
        self.i += 1;
        Some(t)
    }

    fn or(&mut self) -> Option<Value> {
        let mut v = truthy(&self.and()?);
        while self.eat(&["||"]).is_some() {
            v |= truthy(&self.and()?);
        }
        Some(v.into())
    }

    fn and(&mut self) -> Option<Value> {
        let mut v = truthy(&self.cmp()?);
        while self.eat(&["&&"]).is_some() {
            v &= truthy(&self.cmp()?);
        }
        Some(v.into())
    }

    fn cmp(&mut self) -> Option<Value> {
        let mut v = self.unary()?;
        while let Some(op) = self.eat(&["==", "===", "!=", "!=="]) {
            let eq = loose_eq(&v, &self.unary()?);
            v = (eq == op.starts_with('=')).into();
        }
        Some(v)
    }

    fn unary(&mut self) -> Option<Value> {
        if self.eat(&["!"]).is_some() {
            return Some((!truthy(&self.unary()?)).into());
        }
        if self.eat(&["("]).is_some() {
            let v = self.or()?;
            return self.eat(&[")"]).map(|_| v);
        }
        let t = *self.toks.get(self.i)?;
        self.i += 1;
        Some(match t {
            "true" => true.into(),
            "false" => false.into(),
            _ if t.starts_with(|c: char| c.is_ascii_digit()) => serde_json::from_str(t).ok()?,
            _ if t.len() >= 2 && (t.starts_with('\'') || t.starts_with('"')) && t.ends_with(&t[..1]) => t[1..t.len() - 1].into(),
            _ => self.values.get(t.strip_suffix(".value").unwrap_or(t)).cloned().unwrap_or(Value::Null),
        })
    }
}

fn as_num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(*b as u8 as f64),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn loose_eq(a: &Value, b: &Value) -> bool {
    match (as_num(a), as_num(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

pub fn parse_color(v: &Value) -> [f32; 3] {
    let mut c = [1.0; 3];
    if let Some(s) = v.as_str() {
        for (dst, part) in c.iter_mut().zip(s.split_whitespace()) {
            *dst = part.parse::<f32>().unwrap_or(1.0).clamp(0.0, 1.0);
        }
    }
    c
}

pub fn format_color(c: [f32; 3]) -> Value {
    Value::from(format!("{:.5} {:.5} {:.5}", c[0], c[1], c[2]))
}

pub fn props_path(id: &str) -> PathBuf {
    config_dir().join("wallpapers").join(format!("{id}.json"))
}

pub fn merged_values(props: &[Prop], saved: &Value) -> HashMap<String, Value> {
    props
        .iter()
        .map(|p| (p.key.clone(), saved.get(&p.key).cloned().unwrap_or_else(|| p.default.clone())))
        .collect()
}

pub fn overrides(props: &[Prop], values: &HashMap<String, Value>) -> Value {
    let m: Map<String, Value> = props
        .iter()
        .filter_map(|p| values.get(&p.key).filter(|v| **v != p.default).map(|v| (p.key.clone(), v.clone())))
        .collect();
    Value::Object(m)
}

pub fn font_groups(chars: &[char]) -> Vec<Vec<char>> {
    let mut blocks = std::collections::BTreeMap::<u32, Vec<char>>::new();
    for &c in chars {
        let u = c as u32;
        let key = match u {
            0x1100..=0x11ff | 0x3130..=0x318f | 0xac00..=0xd7af => 0xac,
            0x2e80..=0x9fff | 0xf900..=0xfaff | 0xff00..=0xffef => 0x4e,
            _ => u >> 8,
        };
        let b = blocks.entry(key).or_default();
        if !b.contains(&c) {
            b.push(c);
        }
    }
    blocks.into_values().collect()
}

pub fn pick_font(fc_list: &str) -> Option<(String, u32)> {
    let score = |f: &str| {
        let name = f.rsplit('/').next().unwrap_or(f);
        name.contains("Sans") as i32 * 4 + name.contains("Regular") as i32 * 2
            - ["Italic", "Bold", "Condensed", "Light", "Black", "Thin", "Mono"].iter().any(|w| name.contains(w)) as i32 * 3
    };
    fc_list
        .lines()
        .filter_map(|l| {
            let (file, index) = l.split_once('|').unwrap_or((l, "0"));
            let index = index.split(',').next().and_then(|i| i.trim().parse().ok()).unwrap_or(0);
            (!file.is_empty()).then(|| (file.to_string(), index))
        })
        .max_by_key(|(f, _)| (score(f), -(f.len() as i64)))
}

pub fn round_slider(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_reads_each_screens_playlist_and_finds_own_screens_following_one() {
        let s = parse_status(Some(r#"{"screens":[
            {"name":"eDP-1","anchor":"eDP-1","playing":"1","playlist":"Mix"},
            {"name":"DP-1","anchor":"eDP-1","playing":"1","playlist":"Mix"},
            {"name":"DP-2","anchor":"DP-2","playing":"2"}]}"#));
        assert_eq!(s.screens[0].playlist.as_deref(), Some("Mix"));
        assert_eq!(s.screens[2].playlist, None);
        assert_eq!(s.own_following("Mix"), ["eDP-1"]);
    }

    #[test]
    fn playlist_names_are_the_json_files_sorted() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_pl_names_{}", std::process::id()));
        for f in ["b.json", "a b.json", "c.json.tmp", "notes.txt"] {
            write_json(&dir.join(f), &json!({})).unwrap();
        }
        assert_eq!(playlist_names(&dir), ["a b", "b"]);
        assert!(playlist_names(&dir.join("missing")).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn playlist_names_must_be_plain_file_names() {
        assert!(valid_name("Night mix 2"));
        for bad in ["", "  ", "a/b", ".x", "a\\b"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn new_playlists_use_wallpaper_engine_defaults() {
        let p = new_playlist("Mix");
        assert_eq!(p["name"], "Mix");
        assert_eq!(p["settings"]["mode"], "timer");
        assert_eq!(p["settings"]["order"], "random");
        assert_eq!(p["settings"]["delay"], 60);
        assert_eq!(p["items"], json!([]));
    }

    #[test]
    fn entries_keep_wallpaper_engine_paths_and_their_ids() {
        let mut p = json!({"items": ["C:\\Steam\\431960\\111\\project.json"], "extra": 1});
        add_entry(&mut p, Path::new("/w/431960/222"));
        assert_eq!(p["items"][1]["file"], "/w/431960/222/project.json");
        assert_eq!(p["items"][0]["file"], "C:\\Steam\\431960\\111\\project.json", "string items become objects");
        assert_eq!(p["extra"], 1, "unknown keys stay");
        let ids: Vec<String> = p["items"].as_array().unwrap().iter().map(entry_id).collect();
        assert_eq!(ids, ["111", "222"]);
    }

    #[test]
    fn time_of_day_starts_come_from_daytimeend_and_new_entries_split_the_last_span() {
        let mut p = json!({"items": [{"file": "a", "daytimeend": 0.5}, {"file": "b"}]});
        assert_eq!(starts(&p), [0, 720]);
        add_entry(&mut p, Path::new("/w/c"));
        assert_eq!(starts(&p), [0, 720, 1080]);
        assert_eq!(p["items"][1]["daytimeend"], 0.75);
        assert!(p["items"][2].get("daytimeend").is_none(), "the last entry runs to midnight");
        set_starts(&mut p, &[0, 600, 1200]);
        assert_eq!(starts(&p), [0, 600, 1200]);
    }

    #[test]
    fn moving_and_removing_entries_keep_the_time_slots() {
        let mut p = json!({"items": [{"file": "a", "daytimeend": 0.25}, {"file": "b", "daytimeend": 0.5}, {"file": "c"}]});
        move_entry(&mut p, 0, 1);
        let ids: Vec<String> = p["items"].as_array().unwrap().iter().map(entry_id).collect();
        assert_eq!(ids, ["b", "a", "c"]);
        assert_eq!(starts(&p), [0, 360, 720]);
        remove_entry(&mut p, 0);
        assert_eq!(starts(&p), [0, 720]);
        assert_eq!(entry_id(&p["items"][0]), "a");
    }

    #[test]
    fn items_parse_cli_list_json_and_skip_rows_without_id() {
        let items = parse_items(
            r#"[{"id":"1","type":"scene","title":"Rain","supported":true,"path":"/w/1"},
                {"id":"2","type":"video","title":"","supported":false,"path":"/w/2","sound":true,"mouse":false,"particles":true,"audio":true,"aspect":1.5},
                {"type":"web"}]"#,
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0], Item { id: "1".into(), kind: "scene".into(), title: "Rain".into(), supported: true, path: "/w/1".into(), sound: true, mouse: true, particles: false, audio: false, aspect: None, align: true });
        assert_eq!(items[1].title, "2");
        assert!(!items[1].supported && items[1].sound && !items[1].mouse && items[1].particles && items[1].audio && items[1].aspect == Some(1.5));
        assert!(parse_items("not json").is_empty());
    }

    #[test]
    fn status_is_stopped_when_daemon_unreachable_or_errors() {
        assert_eq!(parse_status(None), Status::default());
        assert!(!parse_status(Some(r#"{"error":"x"}"#)).running);
        let s = parse_status(Some(r#"{"playing":"42","rss_kb":5000,"layer":"bottom"}"#));
        assert!(s.running);
        assert_eq!(s.playing.as_deref(), Some("42"));
        assert_eq!(s.rss_kb, 5000);
        assert_eq!(s.layer, "bottom");
        assert_eq!(parse_status(Some(r#"{"playing":null}"#)).playing, None);
        assert_eq!((s.screen, parse_status(Some(r#"{"screen":[2560,1080]}"#)).screen), (None, Some([2560.0, 1080.0])));
    }

    #[test]
    fn status_lists_each_screen_and_which_own_screens_play_a_wallpaper() {
        let s = parse_status(Some(r#"{"playing":"42","screen":[1920,1080],"screens":[
            {"name":"eDP-1","key":"Acme A","mode":"own","of":null,"anchor":"eDP-1","playing":"42","size":[1920,1080]},
            {"name":"DP-1","key":"Acme B","mode":"duplicate","of":"Acme A","anchor":"eDP-1","playing":"42","size":[2560,1080]},
            {"name":"DP-2","key":"Acme C","mode":"own","of":null,"anchor":"DP-2","playing":"42","size":[1280,1024]}]}"#));
        assert_eq!(s.screens.len(), 3);
        assert_eq!(s.screens[1], ScreenStatus { name: "DP-1".into(), key: "Acme B".into(), physical_name: "DP-1".into(), physical_key: "Acme B".into(), split: None, region: None, mode: "duplicate".into(), of: "Acme A".into(), anchor: "eDP-1".into(), playing: Some("42".into()), size: Some([2560.0, 1080.0]), playlist: None, muted: false, screen_muted: false, flip: false, hdr: false, hdr_supported: false });
        assert_eq!(s.own_screens(), ["eDP-1", "DP-2"]);
        assert_eq!(s.own_playing("42"), ["eDP-1", "DP-2"]);
        assert!(s.own_playing("7").is_empty());
        assert!(s.plays("42") && !s.plays("7"));
        assert_eq!(s.size_of(Some("DP-2")), Some([1280.0, 1024.0]));
        assert_eq!(s.size_of(None), Some([1920.0, 1080.0]));
        assert!(parse_status(Some(r#"{"playing":null}"#)).screens.is_empty());
        let hdr = parse_status(Some(r#"{"hdr_supported":true,"screens":[{"name":"DP-1","key":"Acme A","mode":"own","anchor":"DP-1","hdr":true,"hdr_supported":true}]}"#));
        assert!(hdr.hdr_supported);
        assert!(hdr.screens[0].hdr);
        assert!(hdr.screens[0].hdr_supported);
    }

    #[test]
    fn display_mode_comes_from_settings_then_status_and_saves_per_monitor() {
        let scr = ScreenStatus { name: "DP-1".into(), key: "Acme B".into(), mode: "duplicate".into(), of: "Acme A".into(), ..Default::default() };
        let mut d = Value::Null;
        assert_eq!(display_mode(&d, &scr), ("duplicate".to_string(), "Acme A".to_string()));
        set_display(&mut d, "Acme B", "extend", "Acme A");
        assert_eq!(display_mode(&d, &scr), ("extend".to_string(), "Acme A".to_string()));
        set_display(&mut d, "Acme B", "own", "Acme A");
        assert_eq!(d, json!({"Acme B": {"mode": "own"}}));
    }

    #[test]
    fn display_flip_and_muted_preserve_flags_and_reject_source_flip() {
        let mut d = Value::Null;
        assert_eq!(set_display_flip(&mut d, "Acme A", "own", "", true), Err(FLIP_LIMITATION_MSG));
        assert!(set_display_flip(&mut d, "Acme C", "extend", "Acme A", true).is_err());
        assert_eq!(can_flip_display("duplicate"), Ok(()));
        assert_eq!(can_flip_display("own"), Err(FLIP_LIMITATION_MSG));
        assert!(can_flip_display("extend").is_err());

        set_display_flip(&mut d, "Acme B", "duplicate", "Acme A", true).unwrap();
        assert_eq!(d["Acme B"], json!({"mode": "duplicate", "of": "Acme A", "flip": true}));
        set_display_muted(&mut d, "Acme B", "duplicate", "Acme A", true);
        assert_eq!(d["Acme B"], json!({"mode": "duplicate", "of": "Acme A", "flip": true, "muted": true}));

        let s = ScreenStatus { name: "DP-1".into(), key: "Acme B".into(), mode: "duplicate".into(), of: "Acme A".into(), ..Default::default() };
        assert!(display_flip(&d, &s));
        assert!(display_muted(&d, &s));

        // Switching to own clears flip while preserving muted.
        set_display(&mut d, "Acme B", "own", "Acme A");
        assert_eq!(d["Acme B"], json!({"mode": "own", "muted": true}));
        assert!(!display_flip(&d, &s));
        assert!(display_muted(&d, &s));

        // Clearing muted omits the key.
        set_display_muted(&mut d, "Acme B", "own", "", false);
        assert_eq!(d["Acme B"], json!({"mode": "own"}));
    }

    #[test]
    fn status_parses_screen_muted_and_flip_flags() {
        let s = parse_status(Some(r#"{"playing":"42","screens":[
            {"name":"eDP-1","key":"A","mode":"own","anchor":"eDP-1","muted":true,"screen_muted":true,"flip":false},
            {"name":"DP-1","key":"B","mode":"duplicate","of":"A","anchor":"eDP-1","muted":true,"screen_muted":false,"flip":true}
        ]}"#));
        assert!(s.screens[0].muted && s.screens[0].screen_muted && !s.screens[0].flip);
        assert!(s.screens[1].muted && !s.screens[1].screen_muted && s.screens[1].flip);
    }

    #[test]
    fn split_status_parses_and_settings_preserve_split_entries() {
        let grid = Split::grid;
        let s = parse_status(Some(r#"{"playing":"42","screens":[
            {"name":"DP-1#1","key":"Acme UW#1","physical_name":"DP-1","physical_key":"Acme UW","split":{"cols":2,"rows":1},"region":1,"mode":"own","anchor":"DP-1#1"}
        ]}"#));
        assert_eq!(s.screens[0].physical_name, "DP-1");
        assert_eq!(s.screens[0].physical_key, "Acme UW");
        assert_eq!(s.screens[0].split, grid(2, 1));
        assert_eq!(s.screens[0].region, Some(1));
        let mut d = Value::Null;
        assert_eq!(display_split(&d, &s.screens[0]), Split::Grid { cols: 2, rows: 1 });
        edit_display_split(&mut d, &s.screens[0], &s.screens, &Target::Monitor, &Edit::Set(Split::Grid { cols: 3, rows: 1 })).unwrap();
        assert_eq!(d["Acme UW"], json!({"mode": "own", "split": {"cols": 3, "rows": 1}}));
        assert_eq!(display_split(&d, &s.screens[0]), Split::Grid { cols: 3, rows: 1 });
        set_display(&mut d, "Acme UW", "own", "");
        assert_eq!(d["Acme UW"], json!({"mode": "own", "split": {"cols": 3, "rows": 1}}));
        edit_display_split(&mut d, &s.screens[0], &s.screens, &Target::Monitor, &Edit::Set(Split::unsplit())).unwrap();
        assert_eq!(d["Acme UW"], json!({"mode": "own"}));
        assert_eq!(display_split(&d, &s.screens[0]), Split::unsplit());
    }

    #[test]
    fn split_lines_are_edited_in_settings_with_their_regions() {
        let lines = json!({"direction": "vertical", "position": 0.3, "second": {"direction": "horizontal", "position": 0.5}});
        let status = json!({"screens": [
            {"name": "DP-1#2", "key": "Acme UW#2", "physical_name": "DP-1", "physical_key": "Acme UW", "split": lines, "region": 2, "mode": "own", "anchor": "DP-1#2", "size": [1344, 540]}
        ]});
        let s = parse_status(Some(&status.to_string())).screens.remove(0);
        let screens = std::slice::from_ref(&s);
        let mut d = json!({"Acme UW#2": {"mode": "own", "muted": true}, "Acme UW#3": {"mode": "duplicate", "of": "Acme UW#2"}});
        let split = display_split(&d, &s);
        assert_eq!(split.to_json(), lines);
        let shown: Vec<_> = split_lines(&split).into_iter().map(|l| (l.path, l.direction, l.position, l.sides.join(" | "))).collect();
        assert_eq!(shown, [(vec![], Direction::Vertical, 0.3, "#1 | #2 to #3".to_string()), (vec![1], Direction::Horizontal, 0.5, "#2 | #3".to_string())]);
        assert!(split_lines(&Split::unsplit()).is_empty());
        let size = monitor_size(&s).unwrap();
        assert!((size[0] - 1920.0).abs() < 1.0 && (size[1] - 1080.0).abs() < 1.0, "{size:?}");

        edit_display_split(&mut d, &s, screens, &Target::Path(vec![1]), &Edit::Move(0.25)).unwrap();
        assert_eq!(d["Acme UW"]["split"]["second"]["position"], 0.25);
        edit_display_split(&mut d, &s, screens, &Target::Region(0), &Edit::Add(Direction::Horizontal, 0.5)).unwrap();
        assert_eq!(d["Acme UW#3"], json!({"mode": "own", "muted": true}));
        assert_eq!(d["Acme UW#4"], json!({"mode": "duplicate", "of": "Acme UW#3"}));
        assert!(d.get("Acme UW#2").is_none());
        set_display_muted(&mut d, "Acme UW", "own", "", true);
        assert_eq!(display_split(&d, &s).regions(), 4);
        edit_display_split(&mut d, &s, screens, &Target::Path(vec![1]), &Edit::Remove).unwrap();
        // #4 showed #3's wallpaper: joined, they are #3 as it was.
        assert_eq!(d["Acme UW#3"], json!({"mode": "own", "muted": true}));
        assert!(d.get("Acme UW#4").is_none());
        let before = d.clone();
        assert!(edit_display_split(&mut d, &s, screens, &Target::Region(7), &Edit::Remove).is_err());
        assert_eq!(d, before);
        set_display_muted(&mut d, "Acme UW#1", "own", "", true);
        edit_display_split(&mut d, &s, screens, &Target::Monitor, &Edit::Set(Split::unsplit())).unwrap();
        assert_eq!(d["Acme UW"], json!({"mode": "own", "muted": true}));
        assert!(d.get("Acme UW#1").is_none() && d.get("Acme UW#3").is_none());
    }

    #[test]
    fn edit_display_split_matches_daemon_follows_lookup_on_alternate_key_forms() {
        let grid = Split::Grid { cols: 2, rows: 1 };
        let status = json!({"screens": [
            {"name": "DP-1#1", "key": "Acme UW#1", "physical_name": "DP-1", "physical_key": "Acme UW", "split": grid.to_json(), "region": 1, "mode": "duplicate", "of": "Acme UW#2", "anchor": "DP-1#2"}
        ]});
        let s = parse_status(Some(&status.to_string())).screens.remove(0);
        let screens = std::slice::from_ref(&s);

        // #1 is stored under the alternate suffixed key form and follows #2; #2 is muted.
        let mut d = json!({
            "Acme UW": {"mode": "own", "split": grid.to_json()},
            "Acme UW (DP-1)#1": {"mode": "duplicate", "of": "Acme UW#2", "flip": true},
            "Acme UW#2": {"mode": "own", "muted": true}
        });
        edit_display_split(&mut d, &s, screens, &Target::Path(vec![]), &Edit::Remove).unwrap();
        // Because #1 followed #2 (found via the alternate key form), #2's entry promotes to Acme UW.
        assert_eq!(d, json!({"Acme UW": {"mode": "own", "muted": true}}));

        // An entry with mode="own" and a stray "of" field is NOT treated as following #2,
        // so #1 (unmuted) wins over #2 (muted), and the stray self-referencing "of" is stripped.
        let mut d_own = json!({
            "Acme UW": {"mode": "own", "split": grid.to_json()},
            "Acme UW#1": {"mode": "own", "of": "Acme UW#2"},
            "Acme UW#2": {"mode": "own", "muted": true}
        });
        edit_display_split(&mut d_own, &s, screens, &Target::Path(vec![]), &Edit::Remove).unwrap();
        assert_eq!(d_own, json!({"Acme UW": {"mode": "own"}}));
    }

    #[test]
    fn edit_display_split_uses_shared_lookup_and_clears_owned_alias_splits() {
        let grid = Split::Grid { cols: 2, rows: 1 };
        let s = ScreenStatus {
            name: "DP-1".into(),
            key: "Acme UW".into(),
            physical_name: "DP-1".into(),
            physical_key: "Acme UW".into(),
            mode: "own".into(),
            anchor: "DP-1".into(),
            ..Default::default()
        };
        // Split saved under old suffixed alias is seen by display_split, and clearing it removes alias split so it cannot resurrect.
        let mut d = json!({
            "Acme UW (DP-1)": {"mode": "own", "split": grid.to_json()}
        });
        assert_eq!(display_split(&d, &s), grid);
        edit_display_split(&mut d, &s, std::slice::from_ref(&s), &Target::Monitor, &Edit::Set(Split::unsplit())).unwrap();
        assert_eq!(display_split(&d, &s), Split::unsplit());
        assert!(d["Acme UW (DP-1)"].get("split").is_none());

        // Twin monitors sharing plain "Acme UW" split: turning DP-1 Off materializes DP-2's split and keeps DP-1 Off.
        let dp1 = ScreenStatus {
            name: "DP-1#1".into(),
            key: "Acme UW (DP-1)#1".into(),
            physical_name: "DP-1".into(),
            physical_key: "Acme UW (DP-1)".into(),
            split: Some(grid.clone()),
            region: Some(1),
            mode: "own".into(),
            anchor: "DP-1#1".into(),
            ..Default::default()
        };
        let dp2 = ScreenStatus {
            name: "DP-2#1".into(),
            key: "Acme UW (DP-2)#1".into(),
            physical_name: "DP-2".into(),
            physical_key: "Acme UW (DP-2)".into(),
            split: Some(grid.clone()),
            region: Some(1),
            mode: "own".into(),
            anchor: "DP-2#1".into(),
            ..Default::default()
        };
        let twins = vec![dp1.clone(), dp2.clone()];
        let mut d_off = json!({
            "Acme UW": {"mode": "own", "split": grid.to_json()},
            "Acme UW#1": {"mode": "duplicate", "of": "Acme UW#2", "flip": true},
            "Acme UW#2": {"mode": "own", "muted": true}
        });
        edit_display_split(&mut d_off, &dp1, &twins, &Target::Monitor, &Edit::Set(Split::unsplit())).unwrap();
        assert_eq!(display_split(&d_off, &dp1), Split::unsplit());
        assert_eq!(display_split(&d_off, &dp2), grid);
        // #1 followed #2 under plain key; after materialization, #2's mute promotes to DP-1 while DP-2 keeps its own entries.
        assert_eq!(d_off["Acme UW (DP-1)"], json!({"mode": "own", "muted": true}));
        assert_eq!(d_off["Acme UW (DP-2)"]["split"], grid.to_json());
        assert_eq!(d_off["Acme UW (DP-2)#1"], json!({"mode": "duplicate", "of": "Acme UW (DP-2)#2", "flip": true}));
        assert_eq!(d_off["Acme UW (DP-2)#2"], json!({"mode": "own", "muted": true}));
        assert!(d_off.get("Acme UW").is_none());

        // Twin plain split -> DP-1 add line at #1 shifts DP-1#2 -> DP-1#3 without touching DP-2.
        let mut d_add = json!({
            "Acme UW": {"mode": "own", "split": grid.to_json()},
            "Acme UW#1": {"mode": "own"},
            "Acme UW#2": {"mode": "own", "muted": true}
        });
        edit_display_split(&mut d_add, &dp1, &twins, &Target::Region(0), &Edit::Add(Direction::Horizontal, 0.5)).unwrap();
        assert_eq!(display_split(&d_add, &dp1).regions(), 3);
        assert_eq!(display_split(&d_add, &dp2), grid);
        assert_eq!(d_add["Acme UW (DP-1)#3"], json!({"mode": "own", "muted": true}));
        assert!(d_add.get("Acme UW (DP-1)#2").is_none());
        assert_eq!(d_add["Acme UW (DP-2)#2"], json!({"mode": "own", "muted": true}));
        assert!(d_add.get("Acme UW").is_none());
    }

    #[test]
    fn position_shows_only_when_wallpaper_and_screen_shapes_differ_or_are_unknown() {
        let hd = Some(1920.0 / 1080.0);
        assert!(!shapes_differ(hd, Some([1920.0, 1080.0])));
        assert!(!shapes_differ(hd, Some([3840.0, 2160.0])));
        assert!(shapes_differ(hd, Some([2560.0, 1080.0])));
        assert!(shapes_differ(None, Some([1920.0, 1080.0])) && shapes_differ(hd, None));
        assert!(layout_props("scene", false, false, false, false, false, true).iter().all(|p| p.key != "_position"));
        assert!(layout_props("scene", false, false, false, false, true, true).iter().any(|p| p.key == "_position"));
        let flat = layout_props("scene", false, false, false, false, true, false);
        assert!(flat.iter().all(|p| !["_scaling", "_bars", "_position", "_x", "_y", "_zoom"].contains(&p.key.as_str())));
        assert!(["_flip", "_color", "_filter"].iter().all(|k| flat.iter().any(|p| p.key == *k)));
        assert!(parse_items(r#"[{"id":"1","type":"scene"}]"#)[0].align && !parse_items(r#"[{"id":"1","type":"scene","align":false}]"#)[0].align);
    }

    #[test]
    fn file_pickers_filter_by_wallpaper_engine_file_type_in_both_cases() {
        let (name, exts) = file_filter("video");
        assert_eq!(name, "Videos");
        assert!(exts.contains(&"mp4".to_string()) && exts.contains(&"MP4".to_string()) && !exts.contains(&"png".to_string()));
        assert_eq!(file_filter("image").0, "Images");
        assert!(file_filter("image").1.contains(&"JPG".to_string()));
        assert_eq!(file_filter("audio").0, "Audio");
        assert_eq!(file_filter("something new").0, "Images");
    }

    #[test]
    fn custom_sound_option_shows_volume_once_a_file_is_set() {
        for kind in ["scene", "video", "web"] {
            let props = layout_props(kind, false, false, false, false, true, true);
            let sound = props.iter().find(|p| p.key == "_sound").unwrap();
            assert_eq!((&sound.kind, &sound.default), (&Kind::File("audio".into()), &json!("")));
            let vol = props.iter().find(|p| p.key == "_volume").unwrap();
            let vals = |v: Value| merged_values(&props, &v);
            assert!(!condition_holds(vol.condition.as_deref().unwrap(), &vals(Value::Null)));
            assert!(condition_holds(vol.condition.as_deref().unwrap(), &vals(json!({"_sound": "/m/a.mp3"}))));
        }
        assert_eq!(layout_props("video", true, false, false, false, true, true).iter().find(|p| p.key == "_volume").unwrap().condition, None);
    }

    #[test]
    fn only_key_changes_do_not_restart_the_daemon() {
        let saved = Settings::default();
        let mut s = saved.clone();
        s.keys.bind(crate::keys::Action::StartDaemon, crate::keys::Shortcut::parse("Ctrl+P").unwrap());
        assert!(!needs_restart(&saved, &s));
        s.fps = 60.0;
        assert!(needs_restart(&saved, &s));
    }

    #[test]
    fn settings_keep_the_app_keys() {
        use crate::keys::{Action, Keymap, Shortcut};
        let mut s = Settings::default();
        assert_eq!(s.keys, Keymap::default());
        s.keys.bind(Action::StopDaemon, Shortcut::parse("Ctrl+Q").unwrap());
        let j = s.to_json();
        assert_eq!(j["keys"]["stop_daemon"], json!(["Ctrl+Q"]));
        assert_eq!(Settings::from_json(&j).keys, s.keys);
    }

    #[test]
    fn application_rules_round_trip_validate_cap_and_restart_daemon() {
        let d = Settings::default();
        assert!(d.application_rules.is_empty());
        assert_eq!(d.to_json()["application_rules"], json!([]));
        assert!(Settings::from_json(&json!({"application_rules": "firefox"})).application_rules.is_empty());

        let overlong = "x".repeat(MAX_APPLICATION_RULE_APP_LEN + 1);
        let max_valid = "a".repeat(MAX_APPLICATION_RULE_APP_LEN);
        let raw = json!({"application_rules": [
            {"app": "  Firefox  ", "condition": "maximized", "action": "play"},
            {"app": "", "condition": "running", "action": "stop"},
            {"app": "bad\napp", "condition": "running", "action": "stop"},
            {"app": overlong, "condition": "running", "action": "stop"},
            {"app": max_valid, "condition": "running", "action": "mute"},
            {"app": "vlc", "condition": "audio", "action": "pause"},
            {"app": "vlc", "condition": "Audio", "action": "pause"},
            {"app": "vlc", "condition": "focused", "action": "bogus"},
            {"app": "blender", "condition": "running", "action": "stop"},
        ]});
        let loaded = Settings::from_json(&raw);
        assert_eq!(loaded.application_rules, vec![
            ApplicationRule { app: "Firefox".into(), condition: "maximized".into(), action: "play".into(), file: String::new() },
            ApplicationRule { app: max_valid.clone(), condition: "running".into(), action: "mute".into(), file: String::new() },
            ApplicationRule { app: "vlc".into(), condition: "audio".into(), action: "pause".into(), file: String::new() },
            ApplicationRule { app: "blender".into(), condition: "running".into(), action: "stop".into(), file: String::new() },
        ]);
        let j = loaded.to_json();
        assert_eq!(j["application_rules"], json!([
            {"app": "Firefox", "condition": "maximized", "action": "play"},
            {"app": max_valid, "condition": "running", "action": "mute"},
            {"app": "vlc", "condition": "audio", "action": "pause"},
            {"app": "blender", "condition": "running", "action": "stop"},
        ]));
        assert_eq!(Settings::from_json(&j), loaded);
        assert!(needs_restart(&d, &loaded));

        let with_blank = Settings { application_rules: vec![ApplicationRule::default()], ..d.clone() };
        assert!(!needs_restart(&d, &with_blank));
        assert_eq!(with_blank.to_json()["application_rules"], json!([]));

        let many: Vec<Value> = (0..MAX_APPLICATION_RULES + 8)
            .map(|i| json!({"app": format!("app{i}"), "condition": "running", "action": "pause"}))
            .collect();
        assert_eq!(Settings::from_json(&json!({"application_rules": many})).application_rules.len(), MAX_APPLICATION_RULES);
        let too_many: Vec<ApplicationRule> = (0..MAX_APPLICATION_RULES + 8)
            .map(|i| ApplicationRule { app: format!("app{i}"), condition: "running".into(), action: "pause".into(), file: String::new() })
            .collect();
        assert_eq!(Settings { application_rules: too_many, ..d }.to_json()["application_rules"].as_array().unwrap().len(), MAX_APPLICATION_RULES);
    }

    #[test]
    fn load_rules_round_trip_their_target_and_drop_invalid_ones() {
        let rule = |action: &str, file: &str| ApplicationRule { app: "obs".into(), condition: "running".into(), action: action.into(), file: file.into() };
        let with = |rules: &[ApplicationRule]| Settings { application_rules: rules.to_vec(), ..Settings::default() };
        let longest = "w".repeat(MAX_APPLICATION_RULE_FILE_LEN);
        let valid = with(&[
            rule("loadwallpaper", "3648491942"),
            rule("loadwallpaper", "/home/u/My wallpapers/rain"),
            rule("loadwallpaper", &longest),
            rule("loadplaylist", "Night mix"),
            rule("loadprofile", "Dual monitors"),
        ]);
        let j = valid.to_json();
        assert_eq!(j["application_rules"][0], json!({"app": "obs", "condition": "running", "action": "loadwallpaper", "file": "3648491942"}));
        assert_eq!(Settings::from_json(&j), valid);

        let overlong = "w".repeat(MAX_APPLICATION_RULE_FILE_LEN + 1);
        let everywhere = ["", "   ", "a\nb", "a\0b", overlong.as_str()];
        let names = ["../evil", "a/b", "a\\b", ".hidden", ".."];
        let bad = ["loadwallpaper", "loadplaylist", "loadprofile"].iter().flat_map(|a| everywhere.iter().map(move |f| (*a, *f)));
        for (action, file) in bad.chain(["loadplaylist", "loadprofile"].iter().flat_map(|a| names.iter().map(move |f| (*a, *f)))) {
            let raw = json!({"application_rules": [{"app": "obs", "condition": "running", "action": action, "file": file}]});
            assert!(Settings::from_json(&raw).application_rules.is_empty(), "{action} {file:?}");
            assert_eq!(with(&[rule(action, file)]).to_json()["application_rules"], json!([]), "{action} {file:?}");
        }
        for raw in [json!({"app": "obs", "condition": "running", "action": "loadprofile"}), json!({"app": "obs", "condition": "running", "action": "loadprofile", "file": 42})] {
            assert!(Settings::from_json(&json!({"application_rules": [raw]})).application_rules.is_empty());
        }
    }

    #[test]
    fn a_rules_target_restarts_the_daemon_only_while_its_action_loads_it() {
        let with = |action: &str, file: &str| Settings {
            application_rules: vec![ApplicationRule { app: "obs".into(), condition: "running".into(), action: action.into(), file: file.into() }],
            ..Settings::default()
        };
        assert!(needs_restart(&with("loadplaylist", "Day"), &with("loadplaylist", "Night")));
        assert!(needs_restart(&with("loadplaylist", "Day"), &with("loadprofile", "Day")));
        assert!(!needs_restart(&with("loadplaylist", "Day"), &with("loadplaylist", "Day")));
        assert!(!needs_restart(&Settings::default(), &with("loadplaylist", "")), "a rule without a target is not saved");

        // A target left over from a load action is neither saved nor a change.
        assert!(!needs_restart(&with("pause", ""), &with("pause", "Day")));
        assert_eq!(with("pause", "Day").to_json()["application_rules"], json!([{"app": "obs", "condition": "running", "action": "pause"}]));
    }

    #[test]
    fn post_processing_round_trips_and_restarts_the_daemon() {
        let d = Settings::default();
        assert_eq!(d.post_processing, "enabled");
        let s = Settings { post_processing: "ultra".into(), ..d.clone() };
        assert_eq!(s.to_json()["post_processing"], "ultra");
        assert_eq!(Settings::from_json(&s.to_json()), s);
        assert_eq!(Settings::from_json(&json!({"post_processing": "nope"})).post_processing, "enabled");
        let mut pp = "enabled".to_string();
        set_display_hdr(&mut pp, true);
        assert_eq!(Settings::from_json(&json!({"post_processing": pp})).post_processing, "displayhdr");
        set_display_hdr(&mut pp, false);
        assert_eq!(pp, "ultra");
        assert!(needs_restart(&d, &s));

        let stopped = Status { running: false, hdr_supported: true, ..Default::default() };
        assert_eq!(display_hdr_status_hint("displayhdr", &stopped), None);
        let active = Status {
            running: true,
            hdr_supported: true,
            screens: vec![ScreenStatus { hdr: true, hdr_supported: true, ..Default::default() }],
            ..Default::default()
        };
        assert_eq!(display_hdr_status_hint("ultra", &active), None);
        assert_eq!(display_hdr_status_hint("displayhdr", &active), Some("Active on HDR output"));
        let fallback_no_hdr_out = Status {
            running: true,
            hdr_supported: true,
            screens: vec![ScreenStatus { hdr: false, hdr_supported: false, ..Default::default() }],
            ..Default::default()
        };
        assert_eq!(display_hdr_status_hint("displayhdr", &fallback_no_hdr_out), Some("Using Ultra SDR fallback"));
        let fallback_no_cm = Status { running: true, hdr_supported: false, ..Default::default() };
        assert_eq!(display_hdr_status_hint("displayhdr", &fallback_no_cm), Some("Using Ultra SDR fallback"));
    }

    #[test]
    fn audio_output_device_round_trips_validates_and_restarts_the_daemon() {
        let d = Settings::default();
        assert_eq!(d.audio_output_device, None);
        assert_eq!(d.to_json()["audio_output_device"], Value::Null);
        let s = Settings { audio_output_device: Some("alsa_output.pci-0000_06_00.6.analog-stereo".into()), ..d.clone() };
        let j = s.to_json();
        assert_eq!(j["audio_output_device"], "alsa_output.pci-0000_06_00.6.analog-stereo");
        assert_eq!(Settings::from_json(&j), s);
        assert!(needs_restart(&d, &s));
        for bad in ["", "default", "Default", "--device=evil", "-d", "bad\nsink", "bad sink"] {
            assert_eq!(Settings::from_json(&json!({"audio_output_device": bad})).audio_output_device, None, "{bad:?}");
            let invalid = Settings { audio_output_device: Some(bad.into()), ..d.clone() };
            assert_eq!(invalid.to_json()["audio_output_device"], Value::Null, "{bad:?}");
        }
        assert_eq!(Settings::from_json(&json!({"audio_output_device": "a".repeat(MAX_AUDIO_OUTPUT_DEVICE_LEN + 1)})).audio_output_device, None);
        assert_eq!(Settings::from_json(&json!({"audio_output_device": 123})).audio_output_device, None);
    }

    #[test]
    fn parse_pactl_sinks_extracts_unique_valid_sink_names() {
        let out = "\
59\talsa_output.usb-HP__Inc_HyperX_Cloud_II_Wireless_0-00.analog-stereo\tPipeWire\ts16le 2ch 48000Hz\tSUSPENDED
61\talsa_output.pci-0000_06_00.6.analog-stereo\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED
112\tlwpe_hk_null\tPipeWire\tfloat32le 2ch 48000Hz\tSUSPENDED
113\tlwpe_hk_null\tPipeWire\tfloat32le 2ch 48000Hz\tSUSPENDED
114\tdefault\tPipeWire\ts16le 2ch 48000Hz\tSUSPENDED
115\t--bad-flag\tPipeWire\ts16le 2ch 48000Hz\tSUSPENDED
116\tbad name\tPipeWire\ts16le 2ch 48000Hz\tSUSPENDED
malformed line without tabs
";
        assert_eq!(
            parse_pactl_sinks(out),
            vec![
                "alsa_output.usb-HP__Inc_HyperX_Cloud_II_Wireless_0-00.analog-stereo",
                "alsa_output.pci-0000_06_00.6.analog-stereo",
                "lwpe_hk_null",
            ]
        );
        assert!(parse_pactl_sinks("").is_empty());
    }

    #[test]
    fn texture_resolution_round_trips_and_restarts_the_daemon() {
        let d = Settings::default();
        assert_eq!(d.resolution, "full");
        let s = Settings { resolution: "half".into(), ..d.clone() };
        assert_eq!(s.to_json()["resolution"], "half");
        assert_eq!(Settings::from_json(&s.to_json()), s);
        let a = Settings { resolution: "auto".into(), ..d.clone() };
        assert_eq!(a.to_json()["resolution"], "auto");
        assert_eq!(Settings::from_json(&a.to_json()), a);
        assert_eq!(Settings::from_json(&json!({"resolution": "nope"})).resolution, "full");
        assert!(needs_restart(&d, &s));
    }

    #[test]
    fn msaa_round_trips_and_restarts_the_daemon() {
        let d = Settings::default();
        assert_eq!(d.msaa, "none");
        assert_eq!(d.to_json()["msaa"], "none");
        for lvl in ["x2", "x4", "x8"] {
            let s = Settings { msaa: lvl.into(), ..d.clone() };
            assert_eq!(s.to_json()["msaa"], lvl);
            assert_eq!(Settings::from_json(&s.to_json()), s);
            assert!(needs_restart(&d, &s));
        }
        for bad in [json!("nope"), json!("X4"), json!(4)] {
            assert_eq!(Settings::from_json(&json!({"msaa": bad})).msaa, "none", "{bad}");
        }
        assert!(!needs_restart(&d, &Settings::from_json(&json!({"msaa": "none"}))));
    }

    #[test]
    fn shadows_and_pcss_round_trip_and_restart_the_daemon() {
        let d = Settings::default();
        assert_eq!(d.shadows, "medium");
        assert!(!d.pcss);
        assert_eq!(d.to_json()["shadows"], "medium");
        assert_eq!(d.to_json()["pcss"], false);
        for lvl in ["disabled", "low", "high", "ultra"] {
            let s = Settings { shadows: lvl.into(), ..d.clone() };
            assert_eq!(s.to_json()["shadows"], lvl);
            assert_eq!(Settings::from_json(&s.to_json()), s);
            assert!(needs_restart(&d, &s));
        }
        let s = Settings { shadows: "high".into(), pcss: true, ..d.clone() };
        assert_eq!(s.to_json()["pcss"], true);
        assert_eq!(Settings::from_json(&s.to_json()), s);
        assert!(needs_restart(&d, &s));
        for bad in [json!("off"), json!("HIGH"), json!(3)] {
            assert_eq!(Settings::from_json(&json!({"shadows": bad})).shadows, "medium", "{bad}");
        }
        assert!(!Settings::from_json(&json!({"pcss": "yes"})).pcss);
        assert!(!needs_restart(&d, &Settings::from_json(&json!({"shadows": "medium", "pcss": false}))));
    }

    #[test]
    fn ssao_round_trips_and_restarts_the_daemon() {
        let d = Settings::default();
        assert_eq!(d.ssao, "disabled");
        assert_eq!(d.to_json()["ssao"], "disabled");
        for lvl in ["medium", "high", "ultra"] {
            let s = Settings { ssao: lvl.into(), ..d.clone() };
            assert_eq!(s.to_json()["ssao"], lvl);
            assert_eq!(Settings::from_json(&s.to_json()), s);
            assert!(needs_restart(&d, &s));
        }
        for bad in [json!("low"), json!("off"), json!("HIGH"), json!(4)] {
            assert_eq!(Settings::from_json(&json!({"ssao": bad})).ssao, "disabled", "{bad}");
        }
        assert!(!needs_restart(&d, &Settings::from_json(&json!({"ssao": "disabled"}))));
    }

    #[test]
    fn volumetrics_round_trips_and_restarts_the_daemon() {
        let d = Settings::default();
        assert_eq!((d.volumetrics.as_str(), d.to_json()["volumetrics"].as_str()), ("medium", Some("medium")));
        for lvl in ["disabled", "low", "high", "ultra"] {
            let s = Settings { volumetrics: lvl.into(), ..d.clone() };
            assert_eq!(s.to_json()["volumetrics"], lvl);
            assert_eq!(Settings::from_json(&s.to_json()), s);
            assert!(needs_restart(&d, &s));
        }
        for bad in [json!("off"), json!("HIGH"), json!(4)] {
            assert_eq!(Settings::from_json(&json!({"volumetrics": bad})).volumetrics, "medium", "{bad}");
        }
    }

    #[test]
    fn reflection_round_trips_and_restarts_the_daemon() {
        let d = Settings::default();
        assert!(d.reflection);
        assert_eq!(d.to_json()["reflection"], true);
        let s = Settings { reflection: false, ..d.clone() };
        assert_eq!(s.to_json()["reflection"], false);
        assert_eq!(Settings::from_json(&s.to_json()), s);
        assert!(Settings::from_json(&json!({})).reflection);
        assert!(Settings::from_json(&json!({"reflection": "no"})).reflection);
        assert!(!Settings::from_json(&json!({"reflection": false})).reflection);
        assert!(needs_restart(&d, &s));
        assert!(needs_restart(&s, &d));
        assert!(!needs_restart(&d, &Settings::from_json(&json!({"reflection": true}))));
    }

    #[test]
    fn pause_vram_round_trips_and_restarts_the_daemon() {
        let d = Settings::default();
        assert!(!d.pause_vram);
        assert_eq!(d.to_json()["pause_vram"], false);
        let s = Settings { pause_vram: true, ..d.clone() };
        assert_eq!(s.to_json()["pause_vram"], true);
        assert_eq!(Settings::from_json(&s.to_json()), s);
        assert!(!Settings::from_json(&json!({"pause_vram": "yes"})).pause_vram);
        assert!(!Settings::from_json(&json!({})).pause_vram);
        assert!(needs_restart(&d, &s));
        assert!(needs_restart(&s, &d));
    }

    #[test]
    fn show_tray_icon_round_trips_and_restarts_the_daemon() {
        let d = Settings::default();
        assert!(d.show_tray_icon);
        assert_eq!(d.to_json()["show_tray_icon"], true);
        let s = Settings { show_tray_icon: false, ..d.clone() };
        assert_eq!(s.to_json()["show_tray_icon"], false);
        assert_eq!(Settings::from_json(&s.to_json()), s);
        assert!(Settings::from_json(&json!({})).show_tray_icon);
        assert!(Settings::from_json(&json!({"show_tray_icon": "no"})).show_tray_icon);
        assert!(needs_restart(&d, &s));
        assert!(needs_restart(&s, &d));
    }

    #[test]
    fn hotkeys_round_trip_and_restart_the_daemon() {
        let hotkey = |id: &str, trigger: &str| Hotkey { id: id.into(), trigger: trigger.into() };
        let d = Settings::default();
        assert!(d.hotkeys.is_empty());
        assert_eq!(d.to_json()["hotkeys"], json!([]));
        // Settings saved before hotkeys existed.
        assert_eq!(Settings::from_json(&json!({"fps": 30.0})), d);
        assert!(Settings::from_json(&json!({"hotkeys": {"pause": "Ctrl+P"}})).hotkeys.is_empty());

        let s = Settings { hotkeys: vec![hotkey("pause", "Ctrl+Alt+P"), hotkey("wallpaper:42", "Super+1"), hotkey("playlist:Night mix", "Shift+F1"), hotkey("profile:Work", "Alt+Enter")], ..d.clone() };
        assert_eq!(s.to_json()["hotkeys"][2], json!({"id": "playlist:Night mix", "trigger": "Shift+F1"}));
        assert_eq!(Settings::from_json(&s.to_json()), s);
        assert!(needs_restart(&d, &s) && needs_restart(&s, &d));

        // Rows that are not finished, or that repeat an id, are not saved and restart nothing.
        let mut edited = s.clone();
        edited.hotkeys[0].trigger = "alt+ctrl+p".into();
        for (id, trigger) in [("mute", ""), ("next", "N"), ("wallpaper:", "Ctrl+1"), ("wallpaper:a b", "Ctrl+1"), ("playlist:a\nquit", "Ctrl+1"), ("profile: a", "Ctrl+1"), ("quit", "Ctrl+1"), ("pause", "Ctrl+2"), ("stop", "Ctrl+Alt+P")] {
            edited.hotkeys.push(hotkey(id, trigger));
        }
        assert_eq!(edited.to_json(), s.to_json());
        assert!(!needs_restart(&s, &edited));

        let mods = ["Ctrl", "Shift", "Alt"];
        let many: Vec<Hotkey> = (0..MAX_HOTKEYS + 9)
            .map(|n| hotkey(&format!("wallpaper:{n}"), &format!("{}+F{}", mods[n / 35], (n % 35) + 1)))
            .collect();
        assert_eq!(normalize_hotkeys(&many).len(), MAX_HOTKEYS);
    }

    #[test]
    fn hotkey_problems_name_what_is_missing_or_repeated() {
        let list = [("pause", ""), ("mute", "M"), ("next", "Ctrl+N"), ("stop", "ctrl+n"), ("wallpaper:", "Ctrl+1"), ("profile:Work", ""), ("playlist:A", "Ctrl+2"), ("playlist:A", "Ctrl+3"), ("browser", "Ctrl+B")];
        let list: Vec<Hotkey> = list.iter().map(|(id, trigger)| Hotkey { id: id.to_string(), trigger: trigger.to_string() }).collect();
        let problems: Vec<Option<&str>> = (0..list.len() + 1).map(|i| hotkey_problem(&list, i)).collect();
        assert_eq!(
            problems,
            [
                None,
                Some("Needs a modifier and a key"),
                Some("Same keys twice"),
                Some("Same keys twice"),
                Some("Choose a target"),
                Some("Set its keys"),
                Some("Same target twice"),
                Some("Same target twice"),
                None,
                None
            ]
        );
    }

    #[test]
    fn process_priority_round_trips_and_restarts_the_daemon() {
        let d = Settings::default();
        assert_eq!(d.process_priority, "normal");
        assert_eq!(d.to_json()["process_priority"], "normal");
        let s = Settings { process_priority: "belownormal".into(), ..d.clone() };
        assert_eq!(s.to_json()["process_priority"], "belownormal");
        assert_eq!(Settings::from_json(&s.to_json()), s);
        assert_eq!(Settings::from_json(&json!({"process_priority": "below_normal"})).process_priority, "normal");
        assert_eq!(Settings::from_json(&json!({"process_priority": "nope"})).process_priority, "normal");
        assert_eq!(Settings::from_json(&json!({"process_priority": 3})).process_priority, "normal");
        assert!(needs_restart(&d, &s));
        assert!(needs_restart(&s, &d));
    }

    #[test]
    fn media_blocklist_round_trips_dedupes_caps_and_restarts_daemon() {
        let d = Settings::default();
        assert!(d.media_blocklist.is_empty());
        assert_eq!(d.to_json()["media_blocklist"], json!([]));
        assert!(Settings::from_json(&json!({"media_blocklist": "spotify"})).media_blocklist.is_empty());

        let overlong = "x".repeat(MAX_MEDIA_BLOCKLIST_ENTRY_LEN + 1);
        let raw_text = format!("  Spotify , spotify, , {overlong}, VLC ");
        assert_eq!(parse_media_blocklist_text(&raw_text), vec!["Spotify".to_string(), "VLC".to_string()]);
        let many_text = (0..MAX_MEDIA_BLOCKLIST_ENTRIES + 8).map(|i| format!("p{i}")).collect::<Vec<_>>().join(", ");
        assert_eq!(parse_media_blocklist_text(&many_text).len(), MAX_MEDIA_BLOCKLIST_ENTRIES);

        let s = Settings { media_blocklist: vec!["  Spotify ".into(), "spotify".into(), "".into(), "VLC".into()], ..d.clone() };
        let j = s.to_json();
        assert_eq!(j["media_blocklist"], json!(["Spotify", "VLC"]));
        let loaded = Settings::from_json(&j);
        assert_eq!(loaded.media_blocklist, vec!["Spotify".to_string(), "VLC".to_string()]);
        assert_eq!(Settings::from_json(&loaded.to_json()), loaded);
        assert!(needs_restart(&d, &loaded));

        let unchanged = Settings { media_blocklist: parse_media_blocklist_text("Spotify, VLC, "), ..d.clone() };
        assert!(!needs_restart(&loaded, &unchanged));
    }

    #[test]
    fn audio_recording_settings_round_trip_clamp_and_restart_the_daemon() {
        let d = Settings::default();
        assert_eq!(d.audio_input_device, "default");
        assert_eq!(d.audio_input_volume, 50.0);
        assert_eq!(d.audio_input_threshold, 0.0);

        let s = Settings {
            audio_input_device: "alsa_output.pci.monitor".into(),
            audio_input_volume: 125.0,
            audio_input_threshold: 2.5,
            ..d.clone()
        };
        let j = s.to_json();
        assert_eq!(j["audioinputdevice"], "alsa_output.pci.monitor");
        assert_eq!(j["audioinputvolume"], 125.0);
        assert_eq!(j["audioinputthreshold"], 2.5);
        assert_eq!(Settings::from_json(&j), s);
        assert!(needs_restart(&d, &s));
        assert!(needs_restart(&d, &Settings { audio_input_volume: 75.0, ..d.clone() }));
        assert!(needs_restart(&d, &Settings { audio_input_threshold: 0.5, ..d.clone() }));

        let bad = Settings::from_json(&json!({
            "audioinputdevice": "--evil",
            "audioinputvolume": 999,
            "audioinputthreshold": -1
        }));
        assert_eq!(bad.audio_input_device, "default");
        assert_eq!(bad.audio_input_volume, 200.0);
        assert_eq!(bad.audio_input_threshold, 0.0);

        let fallback = Settings::from_json(&json!({
            "audioinputdevice": "bad\nsource",
            "audioinputvolume": "nope",
            "audioinputthreshold": "nope"
        }));
        assert_eq!(fallback.audio_input_device, d.audio_input_device);
        assert_eq!(fallback.audio_input_volume, d.audio_input_volume);
        assert_eq!(fallback.audio_input_threshold, d.audio_input_threshold);

        let huge = Settings::from_json(&json!({
            "audioinputvolume": 1e300,
            "audioinputthreshold": 1e300
        }));
        assert_eq!(huge.audio_input_volume, 200.0);
        assert_eq!(huge.audio_input_threshold, 10.0);
    }

    #[test]
    fn parse_pactl_sources_extracts_unique_valid_names() {
        let sample = "\
59\talsa_output.usb.analog-stereo.monitor\tPipeWire\ts16le 2ch 48000Hz\tSUSPENDED
60\talsa_input.usb.mono-fallback\tPipeWire\ts16le 1ch 48000Hz\tSUSPENDED
61\talsa_output.usb.analog-stereo.monitor\tPipeWire\ts16le 2ch 48000Hz\tRUNNING
62\tdefault\tPipeWire\tfloat32le 2ch 48000Hz\tSUSPENDED
63\t--evil\tPipeWire\tfloat32le 2ch 48000Hz\tSUSPENDED
malformed
";
        assert_eq!(
            parse_pactl_sources(sample),
            ["alsa_output.usb.analog-stereo.monitor", "alsa_input.usb.mono-fallback"]
        );
        assert!(parse_pactl_sources("").is_empty());
    }

    #[test]
    fn settings_round_trip_matches_cli_schema() {
        let we = "/drive2/SteamLibrary/steamapps/common/wallpaper_engine";
        let s = Settings { fix_for_kde: true, fps: 60.0, output: " DP-1 ".into(), discrete_gpu: true, wallpaper_engine: we.into(), muted: false, playback: ["pause".into(), "play".into(), "mute".into(), "stop".into(), "pause".into(), "play".into()], ..Settings::default() };
        let j = s.to_json();
        assert_eq!(j["output"], "DP-1");
        assert_eq!(j["fix_for_kde"], true);
        assert_eq!(j["wallpaper_engine"], we);
        assert_eq!((&j["playback_focused"], &j["playback_maximized"], &j["playback_fullscreen"], &j["playback_audio"]), (&json!("pause"), &json!("play"), &json!("mute"), &json!("stop")));
        assert_eq!((&j["playback_battery"], &j["playback_sleep"]), (&json!("pause"), &json!("play")));
        assert!(j.get("fullscreen").is_none() && j.get("volume").is_none() && j.get("auto_mute").is_none());
        assert_eq!(Settings::from_json(&j).fps, 60.0);
        assert_eq!(Settings::from_json(&j).wallpaper_engine, we);
        assert_eq!(Settings::default().to_json()["output"], Value::Null);
        assert_eq!(Settings::default().to_json()["wallpaper_engine"], Value::Null);
        assert_eq!(Settings::default().to_json()["override_wallpaper"], true);
        assert!(!Settings::from_json(&json!({"override_wallpaper": false})).override_wallpaper);
        assert!(Settings::from_json(&json!({})).override_wallpaper);
        assert_eq!(Settings::from_json(&j), Settings { output: "DP-1".into(), ..s });
        let d = Settings::default();
        assert!(d.muted && d.playback == ["play", "pause", "stop", "mute", "play", "stop"]);
        let pb = |v: Value| Settings::from_json(&v).playback;
        assert_eq!(pb(json!({"fullscreen": "play", "auto_mute": false}))[2..4], ["mute", "play"]);
        assert_eq!(pb(json!({"fullscreen": "play", "mute_fullscreen": false}))[2], "play");
        assert_eq!(pb(json!({"pause_fullscreen": false}))[2], "mute");
        assert_eq!(pb(json!({"fullscreen": "pause", "playback_fullscreen": "play"}))[2], "play");
        assert_eq!(pb(json!({"playback_fullscreen": "bogus"}))[2], "stop");
        assert_eq!(pb(json!({"playback_sleep": "bogus"}))[5], "stop");
        assert_eq!(Settings::from_json(&Value::Null), d);
        assert_eq!((d.playback_screens.as_str(), &d.displays), ("each", &Value::Null));
        let multi = Settings { playback_screens: "all".into(), displays: json!({"Acme B": {"mode": "own"}}), ..d };
        let j = multi.to_json();
        assert_eq!((&j["playback_screens"], &j["displays"]["Acme B"]["mode"]), (&json!("all"), &json!("own")));
        assert_eq!(Settings::from_json(&j), multi);
    }

    #[test]
    fn wallpaper_engine_folder_must_contain_assets() {
        let we = std::env::temp_dir().join("rust_lwpe_gui_we_test");
        std::fs::create_dir_all(&we).unwrap();
        assert!(!is_wallpaper_engine_dir(&we));
        std::fs::create_dir_all(we.join("assets")).unwrap();
        assert!(is_wallpaper_engine_dir(&we));
        let _ = std::fs::remove_dir_all(&we);
    }

    #[test]
    fn labels_strip_html_and_localization_keys() {
        assert_eq!(clean_label("<b>Blur</b>", "blur"), "Blur");
        assert_eq!(clean_label("ui_browse_properties_scheme_color", "schemecolor"), "Scheme color");
        assert_eq!(clean_label("<img src='x'>", "audio_bars"), "Audio bars");
        assert_eq!(clean_label(&"x".repeat(80), "clock"), "clock");
        assert_eq!(clean_label("<br/>Logo<br/>Image&nbsp;&amp; more", "logo"), "Logo Image & more");
        let junk = "ahrefhttpskoficomy8y1j3ty0target_blankimgheight36styleborder0pxheight36pxsrchttpsstoragekoficom";
        assert_eq!(clean_label("<a href='https://ko-fi.com'><img src='x'></a>", junk), "");
        let long = "A label that is longer than sixty characters but still readable text";
        assert_eq!(clean_label(long, junk), long);
    }

    #[test]
    fn labels_drop_invisible_emoji_joiners() {
        assert_eq!(clean_label("<h2>🗓\u{fe0f}</a>Calendar<h2>", "calendar"), "🗓 Calendar");
        assert_eq!(clean_label("👁\u{fe0f}\u{200d}🗨\u{fe0f}Clock opacity", "opacity"), "👁🗨Clock opacity");
        assert_eq!(strip_html("⛅\u{fe0e}Cloudy"), "⛅Cloudy");
    }

    #[test]
    fn props_parse_every_wallpaper_engine_type_in_order() {
        let project: Value = serde_json::from_str(
            r#"{"general":{"localization":{"en-us":{"ui_logo":"<br/>Logo Image<br/>","ui_all":"All"}},"properties":{
                "schemecolor":{"order":0,"text":"ui_browse_properties_scheme_color","type":"color","value":"0.1 0.2 0.3"},
                "music":{"order":107,"text":"Music","type":"slider","fraction":true,"min":0,"max":1,"step":0.1,"value":0.6},
                "count":{"order":108,"text":"Count","type":"slider","min":1,"max":10,"value":3},
                "bar":{"order":106,"text":"Bar","type":"combo","value":"1","options":[{"label":"H&ensp;/&ensp;x","value":"0"},{"label":"ui_all","value":"1"}]},
                "blur":{"order":102,"text":"Blur","type":"bool","value":true},
                "url":{"order":110,"text":"Url","type":"textinput","value":"a"},
                "pub":{"order":100,"text":"<h3><b>Menu</b></h3><small>Pick one.</small>","type":"text"},
                "empty":{"order":101,"text":"<img src='x'>","type":"text"},
                "logo":{"order":5,"text":"ui_logo","type":"file","condition":"blur.value"},
                "clip":{"order":8,"text":"Clip","type":"file","fileType":"video"},
                "pics":{"order":6,"text":"Pics","type":"directory"},
                "odd":{"order":7,"text":"Odd","type":""}
            }}}"#,
        )
        .unwrap();
        let props = parse_props(&project);
        let keys: Vec<&str> = props.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, ["schemecolor", "logo", "pics", "clip", "pub", "blur", "bar", "music", "count", "url"]);
        assert_eq!(props[3].kind, Kind::File("video".into()));
        assert_eq!(props[1].label, "Logo Image");
        assert_eq!((&props[1].kind, &props[1].default, props[1].condition.as_deref()), (&Kind::File("image".into()), &json!(""), Some("blur.value")));
        assert_eq!(props[2].kind, Kind::Dir);
        assert_eq!((&props[4].kind, props[4].label.as_str()), (&Kind::Label, "Menu Pick one."));
        assert_eq!(props[6].kind, Kind::Combo(vec![("H / x".into(), json!("0")), ("All".into(), json!("1"))]));
        assert_eq!(props[7].kind, Kind::Slider { min: 0.0, max: 1.0, step: 0.1 });
        assert_eq!(props[8].kind, Kind::Slider { min: 1.0, max: 10.0, step: 1.0 });
        assert!(parse_props(&Value::Null).is_empty());
    }

    #[test]
    fn conditions_follow_javascript_rules() {
        let vals: HashMap<String, Value> =
            [("mode", json!(2)), ("on", json!(true)), ("off", json!(false)), ("s", json!("3"))].into_iter().map(|(k, v)| (k.into(), v)).collect();
        let t = |c: &str| condition_holds(c, &vals);
        assert!(t("(mode.value == 1 || mode.value == 2) && on.value"));
        assert!(!t("mode.value == 1 || mode.value == 3"));
        assert!(t("mode.value === 2 && s.value == 3 && mode.value !== 3"));
        assert!(t("!off.value && on.value == true && on.value == 1"));
        assert!(!t("!on.value || missing.value"));
        assert!(t("mode.value != 1 && off.value == false"));
        assert!(t("mode.value == ("));
    }

    #[test]
    fn colors_parse_clamp_and_format_like_wallpaper_engine() {
        assert_eq!(parse_color(&json!("0.5 2 -1")), [0.5, 1.0, 0.0]);
        assert_eq!(parse_color(&json!(3)), [1.0, 1.0, 1.0]);
        assert_eq!(format_color([1.0, 0.0, 0.5]), json!("1.00000 0.00000 0.50000"));
    }

    #[test]
    fn overrides_keep_only_changed_values_and_saved_values_win() {
        let props = vec![
            Prop { key: "a".into(), label: "A".into(), kind: Kind::Bool, default: json!(true), condition: None },
            Prop { key: "b".into(), label: "B".into(), kind: Kind::Text, default: json!("x"), condition: None },
        ];
        let mut vals = merged_values(&props, &json!({"b": "saved", "gone": 1}));
        assert_eq!(vals["a"], json!(true));
        assert_eq!(vals["b"], json!("saved"));
        vals.insert("a".into(), json!(false));
        assert_eq!(overrides(&props, &vals), json!({"a": false, "b": "saved"}));
        assert_eq!(overrides(&props, &merged_values(&props, &Value::Null)), json!({}));
    }

    #[test]
    fn layout_props_save_only_when_changed_and_bars_show_only_for_fit() {
        let props = layout_props("scene", true, true, false, false, true, true);
        let mut vals = merged_values(&props, &json!({"_scaling": "fit"}));
        assert_eq!(vals["_mouse"], json!(true));
        assert_eq!(vals["_bars"], json!("black"));
        assert!(condition_holds(props[1].condition.as_deref().unwrap(), &vals));
        vals.insert("_bars".into(), json!("edge"));
        assert_eq!(overrides(&props, &vals), json!({"_scaling": "fit", "_bars": "edge"}));
        vals.insert("_scaling".into(), json!("fill"));
        assert!(!condition_holds(props[1].condition.as_deref().unwrap(), &vals));
        assert_eq!(overrides(&props, &merged_values(&props, &Value::Null)), json!({}));
        vals.insert("_mouse".into(), json!(false));
        assert_eq!(overrides(&props, &vals)["_mouse"], json!(false));
        assert!(layout_props("video", true, false, false, false, true, true).iter().all(|p| p.key != "_mouse"));
        assert!(layout_props("video", true, false, false, false, true, true).iter().any(|p| p.key == "_volume" && p.default == json!(50)));
        assert_eq!(vals["_volume"], json!(50));
        assert!(props.iter().any(|p| p.key == "_rate" && p.default == json!(100)));
        assert!(layout_props("scene", false, true, false, false, true, true).iter().all(|p| p.key != "_volume" || p.condition.as_deref() == Some("_sound != ''")));
        assert!(layout_props("video", true, false, false, false, true, true).iter().any(|p| p.key == "_rate"));
        assert!(layout_props("scene", true, false, false, false, true, true).iter().all(|p| p.key != "_mouse"));
        assert!(layout_props("scene", false, false, true, false, true, true).iter().any(|p| p.key == "_particles" && p.default == json!(true)));
        assert!(layout_props("scene", false, false, false, false, true, true).iter().all(|p| p.key != "_particles"));
        assert!(layout_props("scene", false, false, false, true, true, true).iter().any(|p| p.key == "_audio" && p.default == json!(true)));
        assert!(layout_props("scene", false, false, false, false, true, true).iter().all(|p| p.key != "_audio"));
        assert!(layout_props("video", false, false, false, true, true, true).iter().all(|p| p.key != "_audio"));
    }

    #[test]
    fn layout_props_show_wallpaper_engine_alignment_colour_and_filter_options() {
        let keys = |kind, sound| layout_props(kind, sound, false, false, false, true, true).into_iter().map(|p| p.key).collect::<Vec<_>>();
        for k in ["_position", "_x", "_y", "_zoom", "_flip", "_color", "_brightness", "_contrast", "_saturation", "_hue", "_filter", "_filter_amount"] {
            assert!(keys("scene", false).contains(&k.to_string()) && keys("video", false).contains(&k.to_string()), "{k}");
        }
        let web = keys("web", true);
        assert_eq!(web, ["_sound", "_volume", "_flip", "_color", "_brightness", "_contrast", "_saturation", "_hue"]);
        let props = layout_props("video", false, false, false, false, true, true);
        let cond = |key: &str| props.iter().find(|p| p.key == key).unwrap().condition.clone().unwrap();
        let holds = |key: &str, v: Value| condition_holds(&cond(key), &merged_values(&props, &v));
        assert!(holds("_position", Value::Null) && !holds("_position", json!({"_scaling": "center"})));
        assert!(holds("_x", json!({"_scaling": "free"})) && !holds("_x", json!({"_scaling": "fit"})));
        assert!(holds("_zoom", json!({"_scaling": "free"})) && !holds("_zoom", json!({"_scaling": "center"})));
        assert!(!holds("_hue", Value::Null) && holds("_hue", json!({"_color": true})));
        assert!(!holds("_filter_amount", Value::Null) && holds("_filter_amount", json!({"_filter": "lutx32_amber"})));
        let Kind::Combo(filters) = &props.iter().find(|p| p.key == "_filter").unwrap().kind else { panic!() };
        assert_eq!((filters.len(), &filters[0], &filters[1]), (26, &("None".to_string(), json!("")), &("1 Amber".to_string(), json!("lutx32_amber"))));
        assert_eq!(overrides(&props, &merged_values(&props, &Value::Null)), json!({}));
    }

    #[test]
    fn presets_show_their_dependency_options_with_preset_values() {
        let ws = std::env::temp_dir().join("rust_lwpe_gui_preset_ws");
        let (dep, pre) = (ws.join("111"), ws.join("222"));
        std::fs::create_dir_all(&dep).unwrap();
        std::fs::create_dir_all(&pre).unwrap();
        std::fs::write(dep.join("project.json"), r#"{"type":"web","general":{"properties":{"clock":{"type":"bool","text":"Clock","value":false},"label":{"type":"textinput","text":"Label","value":"x"}}}}"#).unwrap();
        std::fs::write(pre.join("project.json"), r#"{"dependency":"111","preset":{"clock":true,"label":null}}"#).unwrap();
        let props = wallpaper_props(&pre);
        let get = |k: &str| props.iter().find(|p| p.key == k).unwrap().default.clone();
        assert_eq!((get("clock"), get("label")), (json!(true), json!("x")));
        assert_eq!(wallpaper_props(&dep).iter().find(|p| p.key == "clock").unwrap().default, json!(false));
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn conditions_compare_quoted_strings() {
        let vals = HashMap::from([("mode".to_string(), json!("a b"))]);
        assert!(condition_holds("mode == 'a b'", &vals));
        assert!(condition_holds("mode.value != \"x\"", &vals));
        assert!(!condition_holds("mode === 'x'", &vals));
    }

    #[test]
    fn write_json_creates_dirs_and_reads_back() {
        let p = std::env::temp_dir().join(format!("rust_lwpe_gui_{}/w/1.json", std::process::id()));
        write_json(&p, &json!({"k": 1})).unwrap();
        assert_eq!(read_json(&p), json!({"k": 1}));
        let _ = std::fs::remove_dir_all(p.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn font_groups_split_distinct_chars_by_block_with_cjk_and_hangul_each_together() {
        let chars = ['ʰ', 'ᵗ', '音', '频', '【', '산', '나', '⏲', '⛈', '🗓', '音'];
        let groups = vec![vec!['ʰ'], vec!['ᵗ'], vec!['⏲'], vec!['⛈'], vec!['音', '频', '【'], vec!['산', '나'], vec!['🗓']];
        assert_eq!(font_groups(&chars), groups);
        assert!(font_groups(&[]).is_empty());
    }

    #[test]
    fn pick_font_prefers_regular_sans_and_reads_index() {
        let list = "/f/NotoSerif-CondensedBoldItalic.ttf|0\n/f/NotoSansCJK-Bold.ttc|2\n/f/NotoSansCJK-Regular.ttc|1,0\n/f/DejaVuSans.ttf|0\n";
        assert_eq!(pick_font(list), Some(("/f/NotoSansCJK-Regular.ttc".into(), 1)));
        assert_eq!(pick_font(""), None);
    }

    #[test]
    fn slider_rounding_keeps_step_multiples_equal_to_defaults() {
        assert_eq!(round_slider(6.0 * 0.1), 0.6);
        assert_eq!(round_slider(0.6), 0.6);
        assert_eq!(round_slider(3.0), 3.0);
    }
}
